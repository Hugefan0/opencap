//! Subscriptions (`update_mode: subscribe`, D-461) over secured sessions against opentag's own OPC UA server
//! (D-503): Basic256Sha256 and the two Aes policies with SignAndEncrypt, a user name and password, the
//! certificate trust flow of both ends, a wrong password, the renewal of the secure channel's token while a
//! subscription is live, a link that is cut or goes silent, and a server that restarts.
//!
//! Both ends are async-opcua 0.19; the independent peer is `open62541_peer.rs`. Every server binds port 0 and every
//! wait is on a condition. The certificates are made once per test run in the temporary directory.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use opentag_core::time::{Span, Timestamp};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use opentag_core::config::{DType, Device, OpcUaServerCfg, OpcUaUserCfg, Tag};
use opentag_core::health::{HealthStatus, State};
use opentag_core::store::{DeviceWriter, TagStore};
use opentag_core::value::{mono, now_utc, Quality, TagValue, Value};
use opentag_driver_opcua_client::{keys, EnvFn};
use opentag_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opentag_north_opcua::{trust, OpcUaNorth};
use opentag_testkit::wait::eventually;

use common::*;

const USER: &str = "operator";
const PASSWORD: &str = "pa55-Word-Test";
const CLIENT_URI: &str = "urn:opentag:test:subscriber";

/// The two certificates and their keys, made once: key generation is slow in a debug build.
struct Certs {
    server_cert: PathBuf,
    server_key: PathBuf,
    client_cert: PathBuf,
    client_key: PathBuf,
}

fn certs() -> &'static Certs {
    static CERTS: OnceLock<Certs> = OnceLock::new();
    CERTS.get_or_init(|| {
        let dir = scratch("certs");
        let c = Certs {
            server_cert: dir.join("server.der"),
            server_key: dir.join("server.pem"),
            client_cert: dir.join("client.der"),
            client_key: dir.join("client.pem"),
        };
        let server_uri = OpcUaServerCfg::default().application_uri;
        keys::ensure_keypair(&c.server_cert.to_string_lossy(), &c.server_key.to_string_lossy(), &server_uri, None)
            .unwrap();
        keys::ensure_keypair(&c.client_cert.to_string_lossy(), &c.client_key.to_string_lossy(), CLIENT_URI, None)
            .unwrap();
        c
    })
}

/// Put a certificate into a trusted folder the way the stack names it.
fn trust_file(cert: &Path, trusted: &Path) {
    let der = std::fs::read(cert).unwrap();
    let c = opcua::crypto::X509::from_der(&der).unwrap();
    std::fs::create_dir_all(trusted).unwrap();
    std::fs::write(trusted.join(opcua::crypto::CertificateStore::cert_file_name(&c)), der).unwrap();
}

fn server_env(n: &str) -> Option<String> {
    match n {
        "UA_TEST_USER" => Some(USER.into()),
        "UA_TEST_PASSWORD" => Some(PASSWORD.into()),
        _ => None,
    }
}

/// A secured server: no anonymous access, one user, the listed policies, and the client certificate trusted unless
/// the test says otherwise.
struct Server {
    port: u16,
    pki: PathBuf,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Result<(), String>>,
    writer: DeviceWriter,
    status: opentag_north_opcua::OpcUaStatus,
}

const NAMES: [&str; 2] = ["Pv", "Count"];

async fn serve(policies: &[&str], pki: &Path, trust_client: bool) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    start(listener, policies, pki, trust_client, None).await
}

/// The server and a relay in front of it. A client's session goes to the port the server's endpoints name, which is
/// the port it listens on, so the server listens on 127.0.0.2 and the relay takes the same port on 127.0.0.1.
async fn serve_behind_proxy(policies: &[&str], pki: &Path) -> (Server, Proxy) {
    for _ in 0..50 {
        let listener = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let Ok(front) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await else { continue };
        let proxy = Proxy::on(front, listener.local_addr().unwrap()).await;
        return (start(listener, policies, pki, true, None).await, proxy);
    }
    panic!("no port is free on both 127.0.0.1 and 127.0.0.2");
}

async fn start(
    listener: tokio::net::TcpListener,
    policies: &[&str],
    pki: &Path,
    trust_client: bool,
    named_port: Option<u16>,
) -> Server {
    let own = OwnPair { cert: &certs().server_cert, key: &certs().server_key };
    start_as(own, listener, policies, pki, trust_client, named_port).await
}

/// The certificate and the key a server shows.
struct OwnPair {
    cert: &'static Path,
    key: &'static Path,
}

async fn start_as(
    own: OwnPair,
    listener: tokio::net::TcpListener,
    policies: &[&str],
    pki: &Path,
    trust_client: bool,
    named_port: Option<u16>,
) -> Server {
    let port = listener.local_addr().unwrap().port();
    let c = certs();
    if trust_client {
        trust_file(&c.client_cert, &pki.join("trusted"));
    }
    let tags: Vec<Tag> =
        NAMES.iter().enumerate().map(|(i, n)| Tag::new(n, &format!("{}", 40001 + i), DType::Int32)).collect();
    let dev = Device::new("SITE/PLC", "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags);
    let store = Arc::new(TagStore::with_options(64, None));
    let writer = store.register(&dev);
    let t0 = now_utc();
    let initial: Vec<(String, TagValue)> = NAMES
        .iter()
        .enumerate()
        .map(|(i, n)| (n.to_string(), TagValue::new(Some(Value::Int(i as i64)), Quality::Good, Some(t0))))
        .collect();
    writer.update(initial.iter().map(|(n, tv)| (n.as_str(), tv)));
    let cfg = OpcUaServerCfg {
        enabled: true,
        endpoint: format!("opc.tcp://127.0.0.1:{}/opentag", named_port.unwrap_or(port)),
        anonymous: false,
        users: vec![OpcUaUserCfg {
            username_env: "UA_TEST_USER".into(),
            password_env: "UA_TEST_PASSWORD".into(),
            write_role: None,
        }],
        security_policies: policies.iter().map(|p| p.to_string()).collect(),
        pki_dir: Some(pki.to_string_lossy().to_string()),
        certificate: Some(own.cert.to_string_lossy().to_string()),
        private_key: Some(own.key.to_string_lossy().to_string()),
        update_ms: 10,
        min_publishing_interval_ms: 20,
        min_sampling_interval_ms: 0,
        ..OpcUaServerCfg::default()
    };
    let north = OpcUaNorth::new(cfg, vec![dev], &server_env).unwrap().with_listener(listener);
    let status = north.status();
    let st = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("opcua", store.reader(), st);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let task = tokio::spawn(async move { Box::new(north).run(ctx).await.map_err(|e| e.to_string()) });
    Server { port, pki: pki.to_path_buf(), shutdown, task, writer, status }
}

impl Server {
    fn set(&self, tag: &str, v: i64, ts: Timestamp) {
        self.writer.update([(tag, &TagValue::new(Some(Value::Int(v)), Quality::Good, Some(ts)))]);
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

/// The same server again on the port the test stopped, with the same certificate store. Only the bind is retried.
async fn serve_again(port: u16, policies: &[&str], pki: &Path) -> Server {
    let mut last = None;
    for _ in 0..50 {
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => return start(listener, policies, pki, true, None).await,
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("port {port} did not come free again: {last:?}");
}

fn node(name: &str) -> String {
    format!("ns=2;s=SITE.PLC.{name}")
}

/// What the client's own certificate store holds: where, and the paths of its certificate and key.
struct ClientPki {
    dir: PathBuf,
}

impl ClientPki {
    fn new(trust_server: bool) -> Self {
        let dir = scratch("client-pki");
        if trust_server {
            trust_file(&certs().server_cert, &dir.join("trusted"));
        }
        Self { dir }
    }
}

/// A subscribing device that reaches `port` under `policy` with SignAndEncrypt and the test user.
fn device(port: u16, pki: &ClientPki, policy: &str, mode: &str, params: serde_json::Value) -> Device {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let name = format!("SEC{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let tags = NAMES.iter().map(|n| Tag::new(n, &node(n), DType::Int32)).collect();
    let mut d = Device::new(&format!("S/{name}"), "S", &name, "opcua_client", "127.0.0.1", i64::from(port), tags);
    let c = certs();
    d.timeout_ms = 5000;
    d.scan_ms = 200; // a failed connect is tried again at the scan rate
    d.min_scan_ms = 1;
    d.demote_for_ms = 500; // a device that failed three times is tried again after this
    let base = json!({
        "endpoint": format!("opc.tcp://127.0.0.1:{port}/opentag"),
        "pki_dir": pki.dir.to_string_lossy(),
        "update_mode": "subscribe",
        "publishing_interval_ms": 50,
        "sampling_interval_ms": 0,
        "security_policy": policy,
        "message_mode": mode,
        "application_uri": CLIENT_URI,
        "certificate": c.client_cert.to_string_lossy(),
        "private_key": c.client_key.to_string_lossy(),
        "username_env": "UA_CLIENT_USER",
        "password_env": "UA_CLIENT_PASSWORD",
    });
    for (k, v) in base.as_object().unwrap().iter().chain(params.as_object().unwrap()) {
        d.params.insert(k.clone(), v.clone());
    }
    d
}

fn client_env(password: &'static str) -> EnvFn {
    Arc::new(move |n| match n {
        "UA_CLIENT_USER" => Some(USER.into()),
        "UA_CLIENT_PASSWORD" => Some(password.into()),
        _ => None,
    })
}

async fn initial_values(c: &Client) {
    eventually("the initial values", 30.0, || c.int("Pv") == Some(0) && c.int("Count") == Some(1)).await;
}

/// Five changes of `Pv`, each with its own source time, arrive in order; returns what the store saw.
async fn five_changes_in_order(s: &Server, c: &Client, first: i64) {
    let mut rx = c.store.subscribe("order");
    let t0 = now_utc();
    for i in 1..=5i64 {
        s.set("Pv", first + i, t0 + Span::from_millis(i));
        // pacing of the stimulus: the server takes its values every 10 ms
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    eventually("the last change", 30.0, || c.int("Pv") == Some(first + 5)).await;
    let mut seen = Vec::new();
    changes_of(&mut rx, "Pv", &mut seen);
    let got: Vec<(Option<Value>, Option<Timestamp>)> = seen.iter().map(|tv| (tv.value.clone(), tv.source_ts)).collect();
    let want: Vec<(Option<Value>, Option<Timestamp>)> =
        (1..=5).map(|i| (Some(Value::Int(first + i)), Some(t0 + Span::from_millis(i)))).collect();
    assert_eq!(got, want, "every change once, in order, each with its own source time");
}

#[tokio::test(flavor = "multi_thread")]
async fn basic256sha256_sign_and_encrypt_with_a_user_delivers_values_in_order() {
    let spki = scratch("srv");
    let s = serve(&["Basic256Sha256_SignAndEncrypt"], &spki, true).await;
    let c = Client::start_with_env(
        device(s.port, &ClientPki::new(true), "Basic256Sha256", "SignAndEncrypt", json!({})),
        client_env(PASSWORD),
    );
    c.subscribed().await;
    initial_values(&c).await;
    let push = c.push();
    assert_eq!((push.subscribed_tags, push.refused.len()), (2, 0), "{push:?}");
    five_changes_in_order(&s, &c, 100).await;
    assert_eq!(c.push().overflow, 0);
    // the session really is the secured one: the server counts it and the user's login, not an anonymous one
    let snap = s.status.snapshot();
    assert_eq!(snap["security"]["anonymous"], false, "{snap}");
    assert_eq!(snap["auth_failures"], 0, "{snap}");
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_aes_policies_and_a_signed_only_channel_deliver_values_too() {
    let spki = scratch("srv-aes");
    let policies =
        ["Basic256Sha256_Sign", "Aes128_Sha256_RsaOaep_SignAndEncrypt", "Aes256_Sha256_RsaPss_SignAndEncrypt"];
    let s = serve(&policies, &spki, true).await;
    let mut first = 10;
    for (policy, mode) in [
        ("Aes128_Sha256_RsaOaep", "SignAndEncrypt"),
        ("Aes256_Sha256_RsaPss", "SignAndEncrypt"),
        ("Basic256Sha256", "Sign"),
    ] {
        let c = Client::start_with_env(
            device(s.port, &ClientPki::new(true), policy, mode, json!({})),
            client_env(PASSWORD),
        );
        c.subscribed().await;
        initial_values_or_later(&c, first).await;
        five_changes_in_order(&s, &c, first + 100).await;
        c.worker.stop().await;
        first += 1000;
    }
    s.stop().await;
}

/// The first client sees 0 and 1; later ones start after the earlier changes: the value the server has now.
async fn initial_values_or_later(c: &Client, last_base: i64) {
    if last_base == 10 {
        initial_values(c).await;
    } else {
        eventually("the current values", 30.0, || c.int("Pv").is_some() && c.int("Count") == Some(1)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_certificate_that_is_not_trusted_is_refused_with_the_reason_until_it_is_trusted() {
    let (spki, cpki) = (scratch("srv-trust"), ClientPki::new(false));
    let s = serve(&["Basic256Sha256_SignAndEncrypt"], &spki, true).await;
    let c = Client::start_with_env(
        device(s.port, &cpki, "Basic256Sha256", "SignAndEncrypt", json!({})),
        client_env(PASSWORD),
    );
    // fail closed: no session, no subscription, a reason that names the certificate, the tags are bad
    eventually("the refusal", 30.0, || c.last_error().is_some()).await;
    let why = c.last_error().unwrap();
    assert!(why.contains("connect failed") && why.contains("rejected") && why.contains("trusted"), "{why}");
    assert!(!c.push().live);
    assert_ne!(c.get("Pv").quality, Quality::Good);
    // the stack keeps the refused certificate for the administrator
    eventually("the rejected certificate", 20.0, || {
        std::fs::read_dir(cpki.dir.join("rejected")).map(|d| d.count() > 0).unwrap_or(false)
    })
    .await;
    // the administrator trusts it (moves it from rejected/ to trusted/): the next attempt of the same worker works, no restart
    let rejected: Vec<_> = std::fs::read_dir(cpki.dir.join("rejected")).unwrap().flatten().collect();
    std::fs::rename(rejected[0].path(), {
        std::fs::create_dir_all(cpki.dir.join("trusted")).unwrap();
        cpki.dir.join("trusted").join(rejected[0].file_name())
    })
    .unwrap();
    c.subscribed().await;
    initial_values(&c).await;
    c.worker.stop().await;

    // `trust_server_certs: true` accepts a certificate that is not in `trusted/`
    let open = ClientPki::new(false);
    let c = Client::start_with_env(
        device(s.port, &open, "Basic256Sha256", "SignAndEncrypt", json!({"trust_server_certs": true})),
        client_env(PASSWORD),
    );
    c.subscribed().await;
    initial_values(&c).await;
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_certificate_the_server_does_not_trust_is_refused_and_works_once_the_administrator_trusts_it() {
    let spki = scratch("srv-client-trust");
    let s = serve(&["Basic256Sha256_SignAndEncrypt"], &spki, false).await;
    let c = Client::start_with_env(
        device(s.port, &ClientPki::new(true), "Basic256Sha256", "SignAndEncrypt", json!({})),
        client_env(PASSWORD),
    );
    eventually("the refusal", 30.0, || c.last_error().is_some()).await;
    assert!(c.last_error().unwrap().contains("connect failed"), "{:?}", c.last_error());
    assert!(!c.push().live);
    // the server listed the certificate for review
    let listed = trust::list(&s.pki);
    let rejected = listed["rejected"].as_array().unwrap();
    assert_eq!(rejected.len(), 1, "{listed}");
    let thumb = rejected[0]["thumbprint"].as_str().unwrap().to_string();
    // trusted through the server's own function, no restart of either end: the worker's next attempt works
    trust::trust(&s.pki, &thumb).unwrap();
    c.subscribed().await;
    initial_values(&c).await;
    five_changes_in_order(&s, &c, 200).await;
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_password_fails_cleanly_names_the_refusal_keeps_the_secret_out_and_recovers_when_corrected() {
    let spki = scratch("srv-pw");
    let s = serve(&["Basic256Sha256_SignAndEncrypt"], &spki, true).await;
    let password = Arc::new(Mutex::new("not-the-password".to_string()));
    let pw = password.clone();
    let env: EnvFn = Arc::new(move |n| match n {
        "UA_CLIENT_USER" => Some(USER.into()),
        "UA_CLIENT_PASSWORD" => Some(pw.lock().unwrap().clone()),
        _ => None,
    });
    let c = Client::start_with_env(
        device(s.port, &ClientPki::new(true), "Basic256Sha256", "SignAndEncrypt", json!({})),
        env,
    );
    eventually("the refusals", 30.0, || s.status.snapshot()["auth_failures"].as_u64().unwrap_or(0) >= 2).await;
    let why = c.last_error().unwrap();
    assert!(why.contains("connect failed"), "{why}");
    assert!(why.contains("BadIdentityTokenRejected") || why.contains("BadUserAccessDenied"), "{why}");
    assert!(!why.contains("not-the-password") && !why.contains(PASSWORD), "the password is in the error: {why}");
    assert!(!c.push().live);
    assert_ne!(c.get("Pv").quality, Quality::Good);
    // the operator corrects the password: the worker's next attempt works
    *password.lock().unwrap() = PASSWORD.to_string();
    c.subscribed().await;
    initial_values(&c).await;
    eventually("state ok", 20.0, || c.worker.device_status(&c.dev.id).unwrap().state == State::Ok).await;
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_secure_channels_token_is_renewed_while_the_subscription_lives_and_no_value_is_lost() {
    let spki = scratch("srv-renew");
    let (s, proxy) = serve_behind_proxy(&["Basic256Sha256_SignAndEncrypt"], &spki).await;
    // a token that lives 2 s is renewed after 1.5 s
    let c = Client::start_with_env(
        device(
            proxy.port,
            &ClientPki::new(true),
            "Basic256Sha256",
            "SignAndEncrypt",
            json!({"channel_lifetime_ms": 2000}),
        ),
        client_env(PASSWORD),
    );
    c.subscribed().await;
    initial_values(&c).await;
    let connections = proxy.accepted();
    let opened = proxy.open_secure_channels();
    let mut rx = c.store.subscribe("renewal");
    // values keep changing across at least three renewals (the channel opened once; each later request renews)
    let mut sent = Vec::new();
    let mut n = 0i64;
    let deadline = mono() + 60.0;
    while proxy.open_secure_channels() < opened + 3 {
        assert!(mono() < deadline, "no renewal: {} OpenSecureChannel requests", proxy.open_secure_channels());
        n += 1;
        s.set("Pv", 1000 + n, now_utc());
        sent.push(1000 + n);
        eventually("the change across the renewals", 20.0, || c.int("Pv") == Some(1000 + n)).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // one connection the whole time: the renewals were in place, the session and the subscription were kept
    assert_eq!(proxy.accepted(), connections, "the client reconnected instead of renewing");
    let status = c.worker.device_status(&c.dev.id).unwrap();
    assert_eq!((status.state, status.errors), (State::Ok, 0), "{status:?}");
    assert!(c.push().live);
    let mut seen = Vec::new();
    changes_of(&mut rx, "Pv", &mut seen);
    let values: Vec<i64> = seen
        .iter()
        .filter_map(|tv| match tv.value {
            Some(Value::Int(v)) => Some(v),
            _ => None,
        })
        .collect();
    assert_eq!(values, sent, "every value once, in order, across the renewals");
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_link_gives_a_new_session_and_subscription_with_the_last_value_and_nothing_twice() {
    let spki = scratch("srv-cut");
    let (s, proxy) = serve_behind_proxy(&["Aes256_Sha256_RsaPss_SignAndEncrypt"], &spki).await;
    let c = Client::start_with_env(
        device(proxy.port, &ClientPki::new(true), "Aes256_Sha256_RsaPss", "SignAndEncrypt", json!({})),
        client_env(PASSWORD),
    );
    c.subscribed().await;
    initial_values(&c).await;
    s.set("Pv", 7, now_utc());
    eventually("a change", 20.0, || c.int("Pv") == Some(7)).await;
    let mut rx = c.store.subscribe("cut");

    // the link goes away and the server stays: the client's session is over, the server's lingers until it times out
    proxy.refuse(true);
    proxy.cut();
    eventually("the loss to be noticed", 20.0, || !c.push().live).await;
    s.set("Pv", 8, now_utc()); // changes while nobody listens
    s.set("Pv", 9, now_utc());
    tokio::time::sleep(Duration::from_millis(300)).await; // (the link stays down a while: the stimulus)
    proxy.refuse(false);
    c.subscribed().await;
    eventually("the value of the new subscription", 30.0, || c.int("Pv") == Some(9)).await;
    s.set("Pv", 10, now_utc());
    eventually("a change on the new subscription", 20.0, || c.int("Pv") == Some(10)).await;

    let mut seen = Vec::new();
    changes_of(&mut rx, "Pv", &mut seen);
    let values: Vec<i64> = seen
        .iter()
        .filter_map(|tv| match (&tv.value, tv.quality) {
            (Some(Value::Int(v)), Quality::Good) => Some(*v),
            _ => None,
        })
        .collect();
    // the last value before the cut is not repeated, the value that was current on return arrives once, then the change
    assert_eq!(values, vec![9, 10], "{values:?}");
    assert!(proxy.accepted() >= 2);
    eventually("state ok", 20.0, || c.worker.device_status(&c.dev.id).unwrap().state == State::Ok).await;

    // a second cut with no change meanwhile: the new subscription reports the same value again, which is no change
    let connections = proxy.accepted();
    proxy.cut();
    eventually("the client to connect again", 30.0, || proxy.accepted() > connections).await;
    c.subscribed().await;
    s.set("Pv", 11, now_utc());
    // well inside the 15 s the keep-alive watchdog needs: the stack reconnecting by itself once stalled the subscription for that long
    eventually("the next change", 8.0, || c.int("Pv") == Some(11)).await;
    let mut seen = Vec::new();
    changes_of(&mut rx, "Pv", &mut seen);
    let again: Vec<i64> = seen
        .iter()
        .filter_map(|tv| match (&tv.value, tv.quality) {
            (Some(Value::Int(v)), Quality::Good) => Some(*v),
            _ => None,
        })
        .collect();
    assert_eq!(again, vec![11], "an unchanged value was delivered again after the resubscription: {again:?}");
    c.worker.stop().await;
    s.stop().await;
}

/// The server's session times out while the link stays open and silent: the old session is gone when traffic
/// resumes, and the client has its own timeout by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_the_server_dropped_behind_a_silent_link_is_replaced_and_values_flow_again() {
    let spki = scratch("srv-hold");
    let (s, proxy) = serve_behind_proxy(&["Basic256Sha256_SignAndEncrypt"], &spki).await;
    // a keep-alive every 300 ms: silence is noticed after two of them and the 1 s timeout
    let mut dev = device(
        proxy.port,
        &ClientPki::new(true),
        "Basic256Sha256",
        "SignAndEncrypt",
        json!({"keepalive_ms": 300, "publishing_interval_ms": 100, "session_timeout_ms": 1000}),
    );
    dev.timeout_ms = 1000;
    let c = Client::start_with_env(dev, client_env(PASSWORD));
    c.subscribed().await;
    initial_values(&c).await;
    eventually("the server to count the session", 30.0, || s.status.snapshot()["sessions"]["current"] == 1).await;
    let sessions_before = 1;
    let _ = sessions_before;

    proxy.hold(true);
    eventually("the silence to be noticed", 30.0, || !c.push().live).await;
    s.set("Pv", 31, now_utc());
    // the server drops the session that nobody uses any more (requested timeout: 1 s)
    eventually("the server to drop the session", 30.0, || s.status.snapshot()["sessions"]["current"] == 0).await;
    proxy.cut();
    proxy.hold(false);
    c.subscribed().await;
    eventually("the value that changed meanwhile", 30.0, || c.int("Pv") == Some(31)).await;
    s.set("Pv", 32, now_utc());
    eventually("a change", 20.0, || c.int("Pv") == Some(32)).await;
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_secured_server_gets_its_subscription_again_with_its_current_values_once() {
    let spki = scratch("srv-restart");
    let policies = ["Basic256Sha256_SignAndEncrypt"];
    let s = serve(&policies, &spki, true).await;
    let port = s.port;
    let c = Client::start_with_env(
        device(port, &ClientPki::new(true), "Basic256Sha256", "SignAndEncrypt", json!({})),
        client_env(PASSWORD),
    );
    c.subscribed().await;
    initial_values(&c).await;
    s.set("Pv", 5, now_utc());
    eventually("a change", 20.0, || c.int("Pv") == Some(5)).await;

    s.stop().await;
    eventually("bad_comm without a server", 30.0, || c.get("Pv").quality == Quality::BadComm).await;
    assert_eq!(c.get("Pv").value, Some(Value::Int(5)), "the last value is kept");
    assert!(!c.push().live);
    let mut rx = c.store.subscribe("restart");

    let s = serve_again(port, &policies, &spki).await;
    // the new server starts from 0 and 1; a final value set at once is the one that must not be lost
    s.set("Pv", 77, now_utc());
    c.subscribed().await;
    eventually("the new server's final value", 30.0, || c.int("Pv") == Some(77)).await;
    let before = c.push().updates;
    s.set("Pv", 78, now_utc());
    eventually("a change from the new subscription", 20.0, || c.int("Pv") == Some(78)).await;
    assert!(c.push().updates > before);
    eventually("state ok", 20.0, || c.worker.device_status(&c.dev.id).unwrap().state == State::Ok).await;

    let mut seen = Vec::new();
    changes_of(&mut rx, "Pv", &mut seen);
    let good: Vec<i64> = seen
        .iter()
        .filter_map(|tv| match (&tv.value, tv.quality) {
            (Some(Value::Int(v)), Quality::Good) => Some(*v),
            _ => None,
        })
        .collect();
    // no value twice in a row, the last one is the server's last
    assert!(good.windows(2).all(|w| w[0] != w[1]), "a value was delivered twice: {good:?}");
    assert_eq!(good.last(), Some(&78), "{good:?}");
    assert!(good.contains(&77) || good.contains(&0), "{good:?}");
    c.worker.stop().await;
    s.stop().await;
}

// ---- a private key with a password, and a pinned server (D-802, D-803)

const KEY_PASSWORD: &str = "key-Pa55-Test";
const POLICIES: [&str; 1] = ["Basic256Sha256_SignAndEncrypt"];

fn secured(port: u16, pki: &ClientPki, params: serde_json::Value) -> Device {
    device(port, pki, "Basic256Sha256", "SignAndEncrypt", params)
}

/// The refusal that says `what`; nothing was read.
async fn refused(c: &Client, what: &str) -> String {
    eventually(what, 30.0, || c.last_error().is_some_and(|e| e.contains(what))).await;
    assert!(!c.push().live);
    assert_ne!(c.get("Pv").quality, Quality::Good);
    c.last_error().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_key_with_a_password_is_made_and_read_and_nothing_connects_without_the_right_password() {
    let s = serve(&POLICIES, &scratch("srv-key"), true).await;
    let pki = ClientPki::new(true);
    let (cert, key) = (pki.dir.join("mine/cert.der"), pki.dir.join("mine/key.pem"));
    let own = json!({
        "certificate": cert.to_string_lossy(), "private_key": key.to_string_lossy(), "private_key_password_env": "UA_KEY",
    });
    let password = Arc::new(Mutex::new(None::<&str>));
    let pw = password.clone();
    let env: EnvFn = Arc::new(move |n| match n {
        "UA_KEY" => pw.lock().unwrap().map(str::to_string),
        other => client_env(PASSWORD)(other),
    });
    let c = Client::start_with_env(secured(s.port, &pki, own), env);
    refused(&c, "private_key_password_env: environment variable UA_KEY is not set").await;
    assert!(!cert.exists() && !key.exists(), "no key is made without the password");

    *password.lock().unwrap() = Some(KEY_PASSWORD);
    eventually("the pair", 60.0, || cert.exists()).await;
    let text = std::fs::read_to_string(&key).unwrap();
    assert!(text.starts_with("-----BEGIN ENCRYPTED PRIVATE KEY-----"), "{}", text.lines().next().unwrap());
    trust_file(&cert, &s.pki.join("trusted"));
    let _ = std::fs::remove_dir_all(s.pki.join("rejected"));
    std::fs::create_dir_all(s.pki.join("rejected")).unwrap();
    c.subscribed().await;
    initial_values(&c).await;
    c.worker.stop().await;

    // the same key with another password: no connection, and neither password is in the error
    let own = json!({
        "certificate": cert.to_string_lossy(), "private_key": key.to_string_lossy(), "private_key_password_env": "UA_KEY",
    });
    let env: EnvFn = Arc::new(|n| if n == "UA_KEY" { Some("not-the-one".into()) } else { client_env(PASSWORD)(n) });
    let c = Client::start_with_env(secured(s.port, &pki, own), env);
    let why = refused(&c, "the password in private_key_password_env does not open it").await;
    assert!(why.contains("key.pem") && !why.contains("not-the-one") && !why.contains(KEY_PASSWORD), "{why}");
    assert_eq!(std::fs::read_to_string(&key).unwrap(), text, "the key was not touched");
    c.worker.stop().await;
    s.stop().await;
}

fn pin(file: &Path) -> serde_json::Value {
    json!({"server_certificate": file.to_string_lossy()})
}

fn as_pem(der: &Path, to: &Path) {
    use base64::Engine as _;
    let text = base64::engine::general_purpose::STANDARD.encode(std::fs::read(der).unwrap());
    let lines: Vec<&str> = text.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect();
    let pem = format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"));
    std::fs::write(to, pem).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_server_needs_no_trusted_folder_and_is_not_put_into_it() {
    let s = serve(&POLICIES, &scratch("srv-pin"), true).await;
    let pki = ClientPki::new(false);
    let pem = pki.dir.join("server.crt");
    as_pem(&certs().server_cert, &pem);
    // whoever refused it before it was pinned
    trust_file(&certs().server_cert, &pki.dir.join("rejected"));
    for file in [&certs().server_cert, &pem] {
        let c = Client::start_with_env(secured(s.port, &pki, pin(file)), client_env(PASSWORD));
        c.subscribed().await;
        initial_values(&c).await;
        c.worker.stop().await;
    }
    assert_eq!(std::fs::read_dir(pki.dir.join("trusted")).unwrap().count(), 0, "other devices do not trust it by that");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_with_another_certificate_than_the_pinned_one_is_refused_whoever_trusts_it() {
    let s = serve(&POLICIES, &scratch("srv-pin-other"), true).await;
    // in the trusted folder, and any certificate would do: the pin counts
    let pki = ClientPki::new(true);
    let params = json!({"server_certificate": certs().client_cert.to_string_lossy(), "trust_server_certs": true});
    let c = Client::start_with_env(secured(s.port, &pki, params), client_env(PASSWORD));
    let why = refused(&c, "the server shows another certificate than server_certificate pins").await;
    for file in [&certs().server_cert, &certs().client_cert] {
        let der = std::fs::read(file).unwrap();
        let thumbprint = opcua::crypto::X509::from_der(&der).unwrap().thumbprint().as_hex_string();
        assert!(why.contains(&thumbprint), "{why}");
    }
    c.worker.stop().await;

    let missing = pki.dir.join("missing.pem");
    let c = Client::start_with_env(secured(s.port, &pki, pin(&missing)), client_env(PASSWORD));
    refused(&c, &format!("server_certificate {}: ", missing.display())).await;
    c.worker.stop().await;
    let c = Client::start_with_env(secured(s.port, &pki, pin(&certs().client_key)), client_env(PASSWORD));
    refused(&c, "not a certificate (PEM or DER)").await;
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_only_shows_the_endpoints_of_the_pinned_one_gets_no_session() {
    let (s, proxy) = serve_behind_proxy(&POLICIES, &scratch("srv-pin-real")).await;
    // another server, with a certificate and a key of its own, takes the connection of the session
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let there = listener.local_addr().unwrap();
    let c = certs();
    let theirs = OwnPair { cert: &c.client_cert, key: &c.client_key };
    let other = start_as(theirs, listener, &POLICIES, &scratch("srv-pin-false"), true, Some(proxy.port)).await;
    proxy.every_second_to(there);
    let c = Client::start_with_env(
        secured(proxy.port, &ClientPki::new(true), pin(&certs().server_cert)),
        client_env(PASSWORD),
    );
    refused(&c, "connect failed").await;
    eventually("several attempts", 60.0, || proxy.accepted() >= 6).await;
    assert!(!c.push().live && c.int("Pv").is_none(), "{:?}", c.last_error());
    c.worker.stop().await;
    s.stop().await;
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pin_that_security_policy_none_cannot_check_is_refused_before_a_connection() {
    let proxy = Proxy::start(1).await;
    let mut d = device(proxy.port, &ClientPki::new(false), "None", "None", pin(&certs().server_cert));
    for key in ["username_env", "password_env"] {
        d.params.remove(key);
    }
    let c = Client::start_with_env(d, client_env(PASSWORD));
    let why = refused(&c, "server_certificate cannot be checked with security_policy None").await;
    assert!(why.contains("remove server_certificate"), "{why}");
    assert_eq!(proxy.accepted(), 0);
    c.worker.stop().await;
}

/// On one thread, so that the log is this test's own.
#[tokio::test]
async fn a_key_without_a_password_is_read_as_before_and_the_log_says_that_the_password_protects_nothing() {
    let s = serve(&POLICIES, &scratch("srv-open-key"), true).await;
    let log = opentag_testkit::log::capture();
    let dev = secured(s.port, &ClientPki::new(true), json!({"private_key_password_env": "UA_KEY"}));
    let id = dev.id.clone();
    let env: EnvFn = Arc::new(|n| if n == "UA_KEY" { Some(KEY_PASSWORD.into()) } else { client_env(PASSWORD)(n) });
    let c = Client::start_with_env(dev, env);
    c.subscribed().await;
    initial_values(&c).await;
    c.worker.stop().await;
    let warned = log.of("opcua_client.private_key_not_encrypted");
    assert!(!warned.is_empty() && warned[0]["device"] == id, "{}", log.text());
    assert!(!log.text().contains(KEY_PASSWORD) && !log.text().contains(PASSWORD));
    s.stop().await;
}
