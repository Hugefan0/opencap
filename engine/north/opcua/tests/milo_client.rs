//! The OPC UA server against Eclipse Milo's client, the stack of Ignition's OPC UA connection (level L1 of
//! `docs/architecture/scada-compatibility.md`, D-581). Milo shares no code with async-opcua.
//!
//! The client is the scenario client of `tests/scada/milo-client/` (Milo 0.6.16, EPL-2.0, a Java program in a separate
//! process, never linked or shipped; `mvn -B -q -f tests/scada/milo-client/pom.xml package`). It connects with the
//! policy `None` and with `Basic256Sha256` `SignAndEncrypt` (a trusted client certificate and a user name), browses
//! with continuation points, translates browse paths, reads, subscribes and tries to write. Each scenario prints one
//! JSON line; this test judges it and prints one report, `milo-report: {...}`, which the CI job also writes to the file
//! named by `OPENTAG_MILO_REPORT`.
//!
//! Where the pieces are: `OPENTAG_MILO_CLIENT` (the jar, else the Maven build directory of `tests/scada/milo-client`)
//! and `OPENTAG_JAVA` (else `java` on the path). Without them the test prints that it is skipped and passes, unless
//! `OPENTAG_REQUIRE_OPCUA_PEER` is set: `.github/workflows/opcua-clients.yml` builds the client and sets it, so the
//! peer is never silently missing in CI.

mod common;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use opcua::client::ClientBuilder;
use serde_json::{json, Value as Json};

use common::writer::{Plant, CLIENT_URI, WRITES};
use common::*;
use opentag_core::value::Value;

const USER: &str = "scada";
const PASSWORD: &str = "s3cret-for-milo";
const BAD_NODE_ID_UNKNOWN: &str = "0x80340000";
const BAD_NODE_ID_INVALID: &str = "0x80330000";
const BAD_NOT_WRITABLE: &str = "0x803B0000";
const BAD_NO_MATCH: &str = "0x806F0000";

struct Milo {
    java: String,
    jar: PathBuf,
}

fn milo() -> Option<Milo> {
    let java = std::env::var("OPENTAG_JAVA").unwrap_or_else(|_| "java".into());
    let jar = std::env::var_os("OPENTAG_MILO_CLIENT").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../tests/scada/milo-client/target/scada-l1-milo-client.jar")
    });
    let runs = Command::new(&java).arg("-version").output().is_ok_and(|o| o.status.success());
    if runs && jar.is_file() {
        return Some(Milo { java, jar });
    }
    assert!(
        std::env::var_os("OPENTAG_REQUIRE_OPCUA_PEER").is_none(),
        "OPENTAG_REQUIRE_OPCUA_PEER is set and the Milo client is not usable (java: {java} runs: {runs}; jar: {}; \
         build it with mvn -B -q -f tests/scada/milo-client/pom.xml package)",
        jar.display()
    );
    eprintln!("skipped: java or the Milo client jar is missing (tests/scada/milo-client)");
    None
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opentag-milo-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A client certificate and key made the way the stack makes its own; returns the folder (`own/cert.der`,
/// `private/private.pem`).
fn client_pki(tag: &str, uri: &str) -> PathBuf {
    let pki = scratch(tag);
    drop(
        ClientBuilder::new()
            .application_name("milo test client")
            .application_uri(uri)
            .product_uri(uri)
            .create_sample_keypair(true)
            .pki_dir(&pki)
            .client()
            .unwrap(),
    );
    pki
}

/// What a scenario is asked to connect with.
#[derive(Clone)]
enum Login<'a> {
    /// policy None, anonymous
    Plain,
    /// Basic256Sha256 SignAndEncrypt, the user, the certificate in this client PKI folder
    Secure(&'a Path, &'a str),
    /// this security mode, this user of [`Plant`], the certificate in this folder
    User(&'a str, &'a str, &'a Path),
}

impl Login<'_> {
    fn args(&self) -> Vec<String> {
        match self {
            Login::Plain => ["--policy", "None", "--mode", "None", "--anonymous", "true"].map(String::from).to_vec(),
            Login::Secure(pki, uri) => [
                "--policy".to_string(),
                "Basic256Sha256".into(),
                "--mode".into(),
                "SignAndEncrypt".into(),
                "--user".into(),
                USER.into(),
                "--password".into(),
                PASSWORD.into(),
                "--cert".into(),
                pki.join("own/cert.der").to_string_lossy().into_owned(),
                "--key".into(),
                pki.join("private/private.pem").to_string_lossy().into_owned(),
                "--app-uri".into(),
                (*uri).into(),
            ]
            .to_vec(),
            Login::User(mode, user, pki) => {
                let mut args = Login::Secure(pki, CLIENT_URI).args();
                args[3] = (*mode).into();
                (args[5], args[7]) = ((*user).into(), "pw".into());
                args
            }
        }
    }
}

/// One scenario of the Milo client; returns its `result` object.
async fn run(m: &Milo, port: u16, scenario: &str, login: &Login<'_>, extra: &[(&str, String)]) -> Json {
    let mut cmd = Command::new(&m.java);
    cmd.arg("-jar")
        .arg(&m.jar)
        .args(["--scenario", scenario, "--endpoint", &url(port), "--ns", "2"])
        .args(login.args());
    for (k, v) in extra {
        cmd.arg(format!("--{k}")).arg(v);
    }
    let out = tokio::task::spawn_blocking(move || cmd.output().expect("java did not start")).await.unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout.lines().rev().find(|l| l.starts_with("{\"result\"")).unwrap_or_else(|| {
        panic!("no result from Milo (status {:?}): {stdout}\n{}", out.status, String::from_utf8_lossy(&out.stderr))
    });
    let v: Json = serde_json::from_str(last).unwrap_or_else(|e| panic!("bad JSON {last}: {e}"));
    assert!(
        v["result"]["error"].is_null(),
        "Milo reported an error in {scenario}: {last}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    v["result"].clone()
}

/// A text file with one entry a line, the way the client reads its lists; returns its path.
fn list_file(tag: &str, lines: &[&str]) -> String {
    let path = std::env::temp_dir().join(format!("opentag-milo-{}-{tag}.txt", std::process::id()));
    std::fs::write(&path, lines.join("\n")).unwrap();
    path.to_string_lossy().into_owned()
}

/// The data type of a read result, `ns=0;i=11` and `i=11` being the same node.
fn datatype(node: &Json) -> String {
    node["datatype"].as_str().unwrap_or_default().trim_start_matches("ns=0;").to_string()
}

fn env_users(name: &str) -> Option<String> {
    match name {
        "MILO_TEST_USER" => Some(USER.into()),
        "MILO_TEST_PASSWORD" => Some(PASSWORD.into()),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn milo_connects_browses_reads_subscribes_and_is_refused_writes() {
    let Some(m) = milo() else { return };
    const URI: &str = "urn:opentag:test:milo";
    let (cpki, stranger) = (client_pki("client", URI), client_pki("stranger", "urn:opentag:test:stranger"));
    let spki = scratch("server");
    // the client certificate is trusted by copying it in, as an administrator does
    let der = std::fs::read(cpki.join("own/cert.der")).unwrap();
    let cert = opcua::crypto::X509::from_der(&der).unwrap();
    std::fs::create_dir_all(spki.join("trusted")).unwrap();
    std::fs::write(spki.join("trusted").join(opcua::crypto::CertificateStore::cert_file_name(&cert)), der).unwrap();

    let pki = spki.to_string_lossy().into_owned();
    let mut rig = rig_env(
        3,
        |c| {
            c.anonymous = true;
            c.username_env = Some("MILO_TEST_USER".into());
            c.password_env = Some("MILO_TEST_PASSWORD".into());
            c.pki_dir = Some(pki.clone());
            c.security_policies = vec!["None".into(), "Basic256Sha256_SignAndEncrypt".into()];
        },
        &env_users,
    )
    .await;
    let port = rig.port;
    let (plain, secure) = (Login::Plain, Login::Secure(&cpki, URI));
    let mut report = json!({ "client": "Eclipse Milo 0.6.16", "server": url(port) });

    // endpoints: None and Basic256Sha256 SignAndEncrypt, with anonymous and user name tokens
    let r = run(&m, port, "endpoints", &plain, &[]).await;
    let eps = r["endpoints"].as_array().expect("endpoints");
    let policies: Vec<(String, i64)> =
        eps.iter().map(|e| (e["policy"].as_str().unwrap().to_string(), e["mode"].as_i64().unwrap())).collect();
    assert_eq!(eps.len(), 2, "{policies:?}");
    assert!(policies.contains(&("http://opcfoundation.org/UA/SecurityPolicy#None".into(), 1)), "{policies:?}");
    assert!(
        policies.contains(&("http://opcfoundation.org/UA/SecurityPolicy#Basic256Sha256".into(), 3)),
        "{policies:?}"
    );
    for e in eps {
        let tokens: Vec<i64> = e["tokens"].as_array().unwrap().iter().filter_map(Json::as_i64).collect();
        assert!(tokens.contains(&0) && tokens.contains(&1), "anonymous and user name tokens on {e}");
    }
    assert!(
        eps.iter().any(|e| e["mode"] == 3 && e["server_cert"] == true),
        "the secure endpoint carries the server certificate"
    );
    report["endpoints"] = json!(policies);

    // connect: anonymous on both endpoints, the user with the right password on the secure one, never a wrong
    // password; a certificate nobody trusted is refused on the secure endpoint and fine on the plain one
    let r = run(&m, port, "connect", &secure, &[]).await;
    let attempts = r["attempts"].as_array().expect("attempts");
    let ok = |mode: i64, token: &str| {
        attempts.iter().find(|a| a["mode"] == mode && a["token"] == token).unwrap_or_else(|| panic!("{attempts:?}"))
            ["ok"]
            == true
    };
    assert!(ok(1, "anonymous") && ok(3, "anonymous"), "{attempts:?}");
    assert!(ok(3, "username"), "the user logs in on the secure endpoint: {attempts:?}");
    assert!(!ok(1, "bad_password") && !ok(3, "bad_password"), "a wrong password is refused: {attempts:?}");
    report["connect"] = json!(attempts);
    let r = run(&m, port, "connect", &Login::Secure(&stranger, "urn:opentag:test:stranger"), &[]).await;
    let attempts = r["attempts"].as_array().unwrap();
    let ok = |mode: i64, token: &str| {
        attempts.iter().find(|a| a["mode"] == mode && a["token"] == token).unwrap_or_else(|| panic!("{attempts:?}"))
            ["ok"]
            == true
    };
    assert!(ok(1, "anonymous"), "{attempts:?}");
    assert!(
        !ok(3, "anonymous") && !ok(3, "username"),
        "a certificate that is not in the trust list must be refused: {attempts:?}"
    );
    report["untrusted_certificate_refused"] = json!(true);
    assert!(
        std::fs::read_dir(spki.join("rejected")).is_ok_and(|d| d.count() >= 1),
        "its certificate waits in rejected/"
    );

    // browse, paged two references at a time (continuation points)
    let r = run(&m, port, "browse", &plain, &[("max-refs", "2".into())]).await;
    let ids: Vec<&str> = r["nodes"].as_array().unwrap().iter().map(|n| n["id"].as_str().unwrap()).collect();
    for want in
        ["ns=2;s=SITE", "ns=2;s=SITE.PLC", "ns=2;s=SITE.PLC.Level", "ns=2;s=SITE.PLC.Raw", "ns=2;s=SITE.PLC.G.T0000"]
    {
        assert!(ids.contains(&want), "{want} is not browsable: {ids:?}");
    }
    assert!(r["browse_calls"].as_u64().unwrap() > ids.len() as u64 / 2, "the pages were followed: {r}");
    report["browse"] = json!({ "nodes": ids.len(), "calls": r["browse_calls"] });

    // translate browse paths
    let paths = list_file("paths", &["SITE/PLC/Level", "SITE/PLC/G/T0001", "SITE/PLC/Nope"]);
    let r = run(&m, port, "translate", &plain, &[("paths", paths)]).await;
    let res = r["results"].as_array().unwrap();
    assert_eq!(res[0]["targets"], json!(["ns=2;s=SITE.PLC.Level"]), "{r}");
    assert_eq!(res[1]["targets"], json!(["ns=2;s=SITE.PLC.G.T0001"]), "{r}");
    assert_eq!(res[2]["status"], BAD_NO_MATCH, "{r}");
    report["translate"] = json!("ok");

    // read over the secure channel with the user: value, access level, range, units, description
    let nodes = list_file("read", &["ns=2;s=SITE.PLC.Level", "ns=2;s=SITE.PLC.Raw", "ns=2;s=SITE.PLC.Nope"]);
    let r = run(&m, port, "read", &secure, &[("nodes", nodes)]).await;
    let n = r["nodes"].as_array().unwrap();
    assert_eq!(n[0]["status"], "0x00000000");
    assert_eq!(n[0]["value"].as_f64(), Some(500.0), "the store's value, served as it is: {}", n[0]);
    assert_eq!(datatype(&n[0]), "i=11", "Double: {}", n[0]);
    assert_eq!(n[0]["description"], "Tank level");
    assert_eq!(n[0]["euRange"], json!({"low": 0.0, "high": 100.0}), "{}", n[0]);
    assert_eq!(n[0]["engineeringUnits"]["display"], "%", "{}", n[0]);
    assert_eq!(n[1]["value"].as_i64(), Some(-4), "{}", n[1]);
    assert_eq!(datatype(&n[1]), "i=4", "Int16: {}", n[1]);
    for item in n.iter().take(2) {
        assert_eq!(item["accessLevel"].as_u64(), Some(1), "CurrentRead only: {item}");
        assert_eq!(item["userAccessLevel"].as_u64(), Some(1), "CurrentRead only: {item}");
        assert!(item["source_ts"].is_string(), "{item}");
    }
    assert_eq!(n[2]["status"], BAD_NODE_ID_UNKNOWN, "{}", n[2]);
    report["read"] = json!({ "level": n[0]["value"], "raw": n[1]["value"] });

    // subscribe over the secure channel, both values change
    let writer = rig.writers.remove(0);
    let ticker = tokio::spawn(async move {
        for i in 1..=300i64 {
            let level = good(Value::Int(500 + i));
            let raw = good(Value::Int(-4 - i));
            writer.update([("Level", &level), ("Raw", &raw)]);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let nodes = list_file("sub", &["ns=2;s=SITE.PLC.Level", "ns=2;s=SITE.PLC.Raw"]);
    let r = run(&m, port, "subscribe", &secure, &[("nodes", nodes), ("timeout", "25".into())]).await;
    ticker.abort();
    assert_eq!(r["created_ok"], 2, "{r}");
    assert_eq!(r["initial"], 2, "{r}");
    assert_eq!(r["changed"], 2, "both values were seen to change: {r}");
    report["subscribe"] = json!({ "notifications": r["notifications"], "changed": r["changed"] });

    // writes: refused with BadNotWritable on both channels, the value stays
    for (name, login) in [("plain", &plain), ("secure", &secure)] {
        let r = run(&m, port, "write", login, &[("node", "ns=2;s=SITE.PLC.Raw".into())]).await;
        assert_eq!(r["status"], BAD_NOT_WRITABLE, "{name}: {r}");
        assert_eq!(r["service_fault"], false, "{name}: {r}");
        assert_ne!(r["after"].as_i64(), Some(7), "{name}: the write must not reach the value: {r}");
        report[format!("write_{name}")] = json!(r["status"]);
    }

    println!("milo-report: {report}");
    if let Some(path) = std::env::var_os("OPENTAG_MILO_REPORT") {
        std::fs::write(path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    }
    rig.stop().await;
    for d in [cpki, stranger, spki] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Dynamic tags (TAG-13, D-650) through Milo, the stack of Ignition's OPC UA connection: a NodeId the project does not hold is
/// read, subscribed to and refused a write; the same NodeId on a device that has the feature off is unknown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn milo_reads_and_subscribes_to_a_dynamic_tag_and_is_refused_a_write() {
    let Some(m) = milo() else { return };
    let c = common::dynamic_rig::ctx(common::dynamic_rig::on(10, 60)).await;
    let port = c.rig.port;
    let plain = Login::Plain;
    // read: the value of the address in its default type and in a type of the NodeId; the other device has no such node
    let nodes = list_file(
        "dyn-read",
        &["ns=2;s=SITE.PLC.40005", "ns=2;s=SITE.PLC.40006@Short", "ns=2;s=SITE.OFF.40005", "ns=2;s=SITE.PLC.nonsense"],
    );
    let r = run(&m, port, "read", &plain, &[("nodes", nodes)]).await;
    let n = r["nodes"].as_array().unwrap();
    assert_eq!(n[0]["status"], "0x00000000", "{}", n[0]);
    assert_eq!(n[0]["value"].as_i64(), Some(5), "{}", n[0]);
    assert_eq!(datatype(&n[0]), "i=5", "UInt16: {}", n[0]);
    assert_eq!(n[1]["value"].as_i64(), Some(6), "{}", n[1]);
    assert_eq!(datatype(&n[1]), "i=4", "Int16: {}", n[1]);
    for item in n.iter().take(2) {
        assert_eq!(item["accessLevel"].as_u64(), Some(1), "CurrentRead only: {item}");
        assert_eq!(item["userAccessLevel"].as_u64(), Some(1), "CurrentRead only: {item}");
    }
    assert_eq!(n[2]["status"], BAD_NODE_ID_UNKNOWN, "a device with the feature off: {}", n[2]);
    assert_eq!(
        n[3]["status"], BAD_NODE_ID_INVALID,
        "an address the driver does not plan is BadNodeIdInvalid: {}",
        n[3]
    );
    assert_eq!(c.reg.count(), 2);

    // subscribe: the first value arrives and a later change is notified
    let bump = c.bump.clone();
    let ticker = tokio::spawn(async move {
        for i in 1..=300i64 {
            bump.store(i, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let nodes = list_file("dyn-sub", &["ns=2;s=SITE.PLC.40010"]);
    let r = run(&m, port, "subscribe", &plain, &[("nodes", nodes), ("timeout", "25".into())]).await;
    ticker.abort();
    assert_eq!(r["created_ok"], 1, "{r}");
    assert_eq!(r["initial"], 1, "{r}");
    assert_eq!(r["changed"], 1, "the value was seen to change: {r}");

    // a write: BadNotWritable, the tag made by an earlier read or not
    for node in ["ns=2;s=SITE.PLC.40005", "ns=2;s=SITE.PLC.40099x"] {
        let r = run(&m, port, "write", &plain, &[("node", node.into())]).await;
        if node.ends_with("40005") {
            assert_eq!(r["status"], BAD_NOT_WRITABLE, "{r}");
            assert_eq!(r["service_fault"], false, "{r}");
            assert_ne!(r["after"].as_i64(), Some(7), "the write must not reach the value: {r}");
        } else {
            assert_ne!(r["status"], "0x00000000", "{r}");
        }
    }
    c.stop().await;
}

/// The `events` scenario: the client signals `ready` once it has subscribed and refreshed; `during` runs then (the test
/// changes the alarms), and the result comes when the client's listening time is over.
async fn run_events(
    m: &Milo,
    port: u16,
    login: &Login<'_>,
    extra: &[(&str, String)],
    during: impl std::future::Future<Output = ()>,
) -> Json {
    let mut cmd = Command::new(&m.java);
    cmd.arg("-jar")
        .arg(&m.jar)
        .args(["--scenario", "events", "--endpoint", &url(port), "--ns", "2"])
        .args(login.args());
    for (k, v) in extra {
        cmd.arg(format!("--{k}")).arg(v);
    }
    let mut child = cmd.stdout(Stdio::piped()).spawn().expect("java did not start");
    let stdout = child.stdout.take().unwrap();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let reader = std::thread::spawn(move || {
        let mut ready_tx = Some(ready_tx);
        let mut lines = Vec::new();
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.starts_with("{\"event\":\"ready\"") {
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(());
                }
            }
            lines.push(line);
        }
        lines
    });
    tokio::time::timeout(Duration::from_secs(90), ready_rx)
        .await
        .expect("the Milo client did not get ready in time")
        .expect("the Milo client ended before it was ready");
    during.await;
    let lines = tokio::task::spawn_blocking(move || reader.join().unwrap()).await.unwrap();
    let status = tokio::task::spawn_blocking(move || child.wait().unwrap()).await.unwrap();
    let last = lines.iter().rev().find(|l| l.starts_with("{\"result\"")).unwrap_or_else(|| {
        panic!("no result from Milo (status {status:?}): {lines:?}");
    });
    let v: Json = serde_json::from_str(last).unwrap_or_else(|e| panic!("bad JSON {last}: {e}"));
    assert!(v["result"]["error"].is_null(), "Milo reported an error in events: {last}");
    v["result"].clone()
}

fn is_type(event: &Json, suffix: &str) -> bool {
    event["EventType"].as_str().is_some_and(|t| t.ends_with(suffix))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn milo_gets_an_alarm_that_went_active_before_it_connected_by_condition_refresh_and_the_changes_after() {
    let Some(m) = milo() else { return };
    const URI: &str = "urn:opentag:test:milo-events";
    let cpki = client_pki("events-client", URI);
    let spki = scratch("events-server");
    let der = std::fs::read(cpki.join("own/cert.der")).unwrap();
    let cert = opcua::crypto::X509::from_der(&der).unwrap();
    std::fs::create_dir_all(spki.join("trusted")).unwrap();
    std::fs::write(spki.join("trusted").join(opcua::crypto::CertificateStore::cert_file_name(&cert)), der).unwrap();
    let dir = Dir::new("milo-events");
    let service = open_alarms(&dir, 1);

    let pki = spki.to_string_lossy().into_owned();
    let rig = rig_full(
        1,
        |c| {
            c.username_env = Some("MILO_TEST_USER".into());
            c.password_env = Some("MILO_TEST_PASSWORD".into());
            c.pki_dir = Some(pki.clone());
            c.security_policies = vec!["Basic256Sha256_SignAndEncrypt".into()];
        },
        &env_users,
        Some(service.clone()),
    )
    .await;
    // the alarm is active, and nobody has acknowledged it, before the client exists
    level(&service, 85.0, 1);
    let secure = Login::Secure(&cpki, URI);

    let svc = service.clone();
    let r = run_events(
        &m,
        rig.port,
        &secure,
        &[("refresh", "true".into()), ("live", "5".into()), ("timeout", "30".into())],
        async move {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            ack(&svc, "level:hi", 2);
            tokio::time::sleep(Duration::from_millis(1200)).await;
            level(&svc, 10.0, 3);
            tokio::time::sleep(Duration::from_millis(500)).await;
        },
    )
    .await;
    assert_eq!(r["created"], "0x00000000", "the event item: {r}");
    assert_eq!(r["refresh"], "0x00000000", "ConditionRefresh: {r}");
    assert_eq!(r["refresh_end_seen"], true, "{r}");
    let ev = r["events"].as_array().expect("events");
    assert!(ev.iter().all(|e| e["fields"] == 13), "every selected field came back, the ConditionId included: {r}");
    // RefreshStart, the alarm as it stood, RefreshEnd; then the acknowledgement, then the clearing
    assert!(is_type(&ev[0], "i=2787"), "RefreshStartEvent first: {r}");
    assert!(is_type(&ev[1], "i=2915"), "AlarmConditionType: {r}");
    assert_eq!(ev[1]["ConditionName"], "level:hi", "{r}");
    assert_eq!(ev[1]["ConditionId"], "ns=2;s=Alarms.level:hi", "{r}");
    assert_eq!(ev[1]["SourceName"], "SITE/PLC/Level", "{r}");
    assert_eq!(ev[1]["Severity"], 700, "{r}");
    assert_eq!(
        (&ev[1]["Retain"], &ev[1]["ActiveState/Id"], &ev[1]["AckedState/Id"]),
        (&json!(true), &json!(true), &json!(false)),
        "{r}"
    );
    assert!(is_type(&ev[2], "i=2788"), "RefreshEndEvent: {r}");
    assert_eq!(ev.len(), 5, "the refresh (3), the acknowledgement, the clearing: {r}");
    assert_eq!(
        (&ev[3]["AckedState/Id"], &ev[3]["ActiveState/Id"], &ev[3]["ClientUserId"]),
        (&json!(true), &json!(true), &json!("operator1")),
        "{r}"
    );
    assert_eq!((&ev[4]["Retain"], &ev[4]["ActiveState/Id"]), (&json!(false), &json!(false)), "{r}");
    println!("milo-events-report: {}", json!({"events": ev.len(), "refresh": r["refresh"], "first": ev[1]}));

    rig.stop().await;
    for d in [cpki, spki] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// A tag with a write grant (RFC 0002 phase 2) through Milo, the stack of Ignition's OPC UA connection: the user with the role writes
/// it over an encrypted connection. Without the role, without the encryption and on every other tag it is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn milo_writes_a_granted_tag_and_is_refused_elsewhere() {
    let Some(m) = milo() else { return };
    let plant = Plant::start("milo", true).await;
    for (mode, user, tag, status) in WRITES {
        let login = if mode == "None" { Login::Plain } else { Login::User(mode, user, &plant.keys) };
        let r = run(&m, plant.rig.port, "write", &login, &[("node", format!("ns=2;s=SITE.PLC.{tag}"))]).await;
        plant.judge(&r, (mode, user, tag, status));
    }
    plant.rig.stop().await;
}
