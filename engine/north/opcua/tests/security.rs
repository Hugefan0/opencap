//! IF-07: the security policies offered, the trust list (trusted and rejected client certificates), users and
//! anonymous, and the secrets that never reach a status or a file.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use opcua::client::{ClientBuilder, IdentityToken};
use opcua::types::{AttributeId, MessageSecurityMode, StatusCode, Variant};

use common::*;
use opencap_north_opcua::trust;

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "opencap-sec-{tag}-{}-{}",
        std::process::id(),
        opencap_core::value::now_utc().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn builder(pki: &Path) -> ClientBuilder {
    ClientBuilder::new()
        .application_name("t")
        .application_uri("urn:t")
        .product_uri("urn:t")
        .trust_server_certs(true)
        .create_sample_keypair(true)
        .pki_dir(pki)
        .session_retry_limit(0)
}

/// Make the client's certificate once (key generation is slow in a debug build) and return its DER file.
fn client_cert(pki: &Path) -> PathBuf {
    drop(builder(pki).client().unwrap());
    pki.join("own").join("cert.der")
}

/// Put a certificate into a trusted folder the way the stack names it.
fn trust_file(cert: &Path, trusted: &Path) {
    let der = std::fs::read(cert).unwrap();
    let c = opcua::crypto::X509::from_der(&der).unwrap();
    std::fs::create_dir_all(trusted).unwrap();
    std::fs::write(trusted.join(opcua::crypto::CertificateStore::cert_file_name(&c)), der).unwrap();
}

/// A session reads `Raw` under `policy`/`mode` with `identity`: `Ok(value)` or the refusal's status.
async fn read_raw(
    port: u16,
    pki: &Path,
    policy: &str,
    mode: MessageSecurityMode,
    identity: IdentityToken,
) -> Result<Variant, StatusCode> {
    let work = async {
        let mut client = builder(pki).client().unwrap();
        let url = url(port);
        let (session, event_loop) = client
            .connect_to_matching_endpoint((url.as_str(), policy, mode), identity)
            .await
            .map_err(|e| e.status())?;
        let mut handle = event_loop.spawn();
        let up = tokio::select! {
            ok = session.wait_for_connection() => if ok { None } else { Some(StatusCode::BadConnectionClosed) },
            ended = &mut handle => Some(ended.unwrap_or(StatusCode::BadInternalError)),
        };
        match up {
            None => {
                let out = read_attr(&session, &nid("SITE.PLC.Raw"), AttributeId::Value)
                    .await
                    .value
                    .ok_or(StatusCode::BadNoData);
                handle.abort();
                out
            }
            Some(status) => Err(status),
        }
    };
    tokio::time::timeout(Duration::from_secs(60), work).await.unwrap_or(Err(StatusCode::BadTimeout))
}

const SECURE: [(&str, MessageSecurityMode); 6] = [
    ("Basic256Sha256", MessageSecurityMode::Sign),
    ("Basic256Sha256", MessageSecurityMode::SignAndEncrypt),
    ("Aes128-Sha256-RsaOaep", MessageSecurityMode::Sign),
    ("Aes128-Sha256-RsaOaep", MessageSecurityMode::SignAndEncrypt),
    ("Aes256-Sha256-RsaPss", MessageSecurityMode::Sign),
    ("Aes256-Sha256-RsaPss", MessageSecurityMode::SignAndEncrypt),
];

#[tokio::test(flavor = "multi_thread")]
async fn every_secure_policy_serves_a_trusted_client_and_none_is_not_offered_unless_listed() {
    let (spki, cpki) = (scratch("srv"), scratch("cli"));
    let cert = client_cert(&cpki);
    trust_file(&cert, &spki.join("trusted"));
    let pki = spki.to_string_lossy().to_string();
    let r = rig(1, |c| {
        c.anonymous = true;
        c.pki_dir = Some(pki.clone());
        c.security_policies = vec![
            "Basic256Sha256_Sign".into(),
            "Basic256Sha256_SignAndEncrypt".into(),
            "Aes128_Sha256_RsaOaep_Sign".into(),
            "Aes128_Sha256_RsaOaep_SignAndEncrypt".into(),
            "Aes256_Sha256_RsaPss_Sign".into(),
            "Aes256_Sha256_RsaPss_SignAndEncrypt".into(),
        ];
    })
    .await;
    for (policy, mode) in SECURE {
        let v = read_raw(r.port, &cpki, policy, mode, IdentityToken::Anonymous).await;
        assert_eq!(v, Ok(Variant::from(-4i16)), "{policy} {mode:?}");
    }
    // the plain endpoint is not on offer: the server lists the six secure ones and no more
    let client = builder(&cpki).client().unwrap();
    let endpoints = client.get_server_endpoints_from_url(url(r.port)).await.unwrap();
    assert_eq!(endpoints.len(), 6);
    assert!(endpoints.iter().all(|e| e.security_mode != MessageSecurityMode::None));
    let none = read_raw(r.port, &cpki, "None", MessageSecurityMode::None, IdentityToken::Anonymous).await;
    assert!(none.is_err(), "policy None must not be served: {none:?}");
    r.stop().await;
    let _ = std::fs::remove_dir_all(&spki);
    let _ = std::fs::remove_dir_all(&cpki);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_trust_list_decides_without_a_restart_and_a_refused_certificate_waits_for_review() {
    let (spki, cpki) = (scratch("trust-s"), scratch("trust-c"));
    let _ = client_cert(&cpki);
    let pki = spki.to_string_lossy().to_string();
    let r = rig(1, |c| {
        c.pki_dir = Some(pki.clone());
        c.security_policies = vec!["Basic256Sha256_SignAndEncrypt".into()];
    })
    .await;
    let read =
        || read_raw(r.port, &cpki, "Basic256Sha256", MessageSecurityMode::SignAndEncrypt, IdentityToken::Anonymous);
    // 1. unknown: refused, and kept in rejected/ for the administrator
    let first = read().await;
    assert!(first.is_err(), "an unknown client certificate must be refused: {first:?}");
    let listed = trust::list(&spki);
    let rejected = listed["rejected"].as_array().unwrap();
    assert_eq!(rejected.len(), 1, "{listed}");
    let thumb = rejected[0]["thumbprint"].as_str().unwrap().to_string();
    assert!(listed["own"]["thumbprint"].is_string(), "the server's own certificate is generated: {listed}");
    // 2. trusted through the API function: the next session is served
    trust::trust(&spki, &thumb).unwrap();
    assert_eq!(read().await, Ok(Variant::from(-4i16)));
    // 3. withdrawn: refused again, no restart in between
    trust::reject(&spki, &thumb).unwrap();
    assert!(read().await.is_err(), "a rejected certificate must be refused");
    // 4. deleted: the next attempt is a new refusal that is listed again
    trust::remove(&spki, &thumb).unwrap();
    assert!(trust::list(&spki)["rejected"].as_array().unwrap().is_empty());
    assert!(read().await.is_err());
    assert_eq!(trust::list(&spki)["rejected"].as_array().unwrap().len(), 1);
    r.stop().await;
    let _ = std::fs::remove_dir_all(&spki);
    let _ = std::fs::remove_dir_all(&cpki);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trusted_certs_dir_without_a_pki_dir_is_honoured() {
    let (tdir, cpki) = (scratch("tdir"), scratch("tdir-c"));
    let cert = client_cert(&cpki);
    std::fs::copy(&cert, tdir.join("operator.der")).unwrap(); // any name: the server names it for the stack
    let dir = tdir.to_string_lossy().to_string();
    let own = scratch("own");
    let (c_path, k_path) = {
        // an own certificate and key made by the stack, referenced by path
        let uri = opencap_core::config::OpcUaServerCfg::default().application_uri;
        drop(builder(&own).application_uri(uri).client().unwrap());
        (own.join("own/cert.der"), own.join("private/private.pem"))
    };
    let (c_s, k_s) = (c_path.to_string_lossy().to_string(), k_path.to_string_lossy().to_string());
    let r = rig(1, |c| {
        c.trusted_certs_dir = Some(dir.clone());
        c.certificate = Some(c_s.clone());
        c.private_key = Some(k_s.clone());
        c.security_policies = vec!["Basic256Sha256_SignAndEncrypt".into()];
    })
    .await;
    let v =
        read_raw(r.port, &cpki, "Basic256Sha256", MessageSecurityMode::SignAndEncrypt, IdentityToken::Anonymous).await;
    assert_eq!(v, Ok(Variant::from(-4i16)));
    // a second client that is not in the folder is refused
    let other = scratch("tdir-other");
    let v =
        read_raw(r.port, &other, "Basic256Sha256", MessageSecurityMode::SignAndEncrypt, IdentityToken::Anonymous).await;
    assert!(v.is_err(), "{v:?}");
    r.stop().await;
    for d in [tdir, cpki, own, other] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn anonymous_and_users_are_switches_and_a_refused_login_is_counted_without_the_password() {
    let env = |n: &str| match n {
        "OPC_U" => Some("operator".to_string()),
        "OPC_P" => Some("s3cret-pw".to_string()),
        _ => None,
    };
    // anonymous off, one user from the environment
    let r = rig_env(
        1,
        |c| {
            c.anonymous = false;
            c.username_env = Some("OPC_U".into());
            c.password_env = Some("OPC_P".into());
        },
        &env,
    )
    .await;
    let cpki = scratch("users");
    let go = |id| read_raw(r.port, &cpki, "None", MessageSecurityMode::None, id);
    assert!(go(IdentityToken::Anonymous).await.is_err(), "anonymous is off");
    assert!(go(IdentityToken::UserName("operator".into(), "wrong".into())).await.is_err());
    assert!(go(IdentityToken::UserName("nobody".into(), "s3cret-pw".into())).await.is_err());
    assert_eq!(go(IdentityToken::UserName("operator".into(), "s3cret-pw".into())).await, Ok(Variant::from(-4i16)));
    let snap = r.status.snapshot();
    assert!(snap["auth_failures"].as_u64().unwrap() >= 2, "{snap}");
    let text = snap.to_string() + &opencap_core::metrics::render();
    assert!(!text.contains("s3cret-pw") && !text.contains("OPC_P\":\"s3"), "a secret leaked into the status");
    assert_eq!(snap["security"]["anonymous"], false);
    assert_eq!(snap["security"]["users"], 1);
    r.stop().await;
    // anonymous on: no user needed
    let r = rig(1, |c| c.anonymous = true).await;
    assert_eq!(
        read_raw(r.port, &cpki, "None", MessageSecurityMode::None, IdentityToken::Anonymous).await,
        Ok(Variant::from(-4i16))
    );
    r.stop().await;
    let _ = std::fs::remove_dir_all(&cpki);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_whose_environment_variable_is_missing_stops_the_start() {
    let cfg = opencap_core::config::OpcUaServerCfg {
        enabled: true,
        anonymous: false,
        username_env: Some("OPC_U".into()),
        password_env: Some("OPC_P".into()),
        ..Default::default()
    };
    let e =
        opencap_north_opcua::OpcUaNorth::new(cfg, vec![], &|_| None).err().expect("must not start without its user");
    assert!(e.contains("OPC_U"), "{e}");
}

/// A user certificate and key made by the stack (the same way a client makes its own), as DER and PEM paths.
fn user_identity(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let own = scratch(tag);
    let uri = format!("urn:user:{tag}");
    drop(builder(&own).application_uri(uri).client().unwrap());
    (own.clone(), own.join("own/cert.der"), own.join("private/private.pem"))
}

#[tokio::test(flavor = "multi_thread")]
async fn x509_users_log_in_with_a_certificate_listed_in_users_and_nobody_else_does() {
    let (spki, cpki) = (scratch("x509-s"), scratch("x509-c"));
    // the client's application certificate is trusted (the secure channel), the user certificates are a different thing
    let app = client_cert(&cpki);
    trust_file(&app, &spki.join("trusted"));
    let (alice_dir, alice_cert, alice_key) = user_identity("alice");
    let (mallory_dir, mallory_cert, mallory_key) = user_identity("mallory");
    std::fs::create_dir_all(spki.join("users")).unwrap();
    std::fs::copy(&alice_cert, spki.join("users/alice.der")).unwrap();
    let pki = spki.to_string_lossy().to_string();
    let r = rig(1, |c| {
        c.pki_dir = Some(pki.clone());
        c.anonymous = false;
        c.x509_users = true;
        c.security_policies = vec!["Basic256Sha256_SignAndEncrypt".into()];
    })
    .await;
    let login = |cert: &Path, key: &Path| {
        let id = IdentityToken::new_x509_path(cert, key).unwrap();
        read_raw(r.port, &cpki, "Basic256Sha256", MessageSecurityMode::SignAndEncrypt, id)
    };
    assert_eq!(login(&alice_cert, &alice_key).await, Ok(Variant::from(-4i16)), "a listed user logs in and reads");
    let refused = login(&mallory_cert, &mallory_key).await;
    assert!(refused.is_err(), "a certificate that is not in users/ must be refused: {refused:?}");
    let anonymous =
        read_raw(r.port, &cpki, "Basic256Sha256", MessageSecurityMode::SignAndEncrypt, IdentityToken::Anonymous).await;
    assert!(anonymous.is_err(), "anonymous is off: {anonymous:?}");
    assert!(r.status.snapshot()["auth_failures"].as_u64().unwrap_or(0) >= 1, "a refused login is counted");
    r.stop().await;
    for d in [spki, cpki, alice_dir, mallory_dir] {
        let _ = std::fs::remove_dir_all(d);
    }
}
