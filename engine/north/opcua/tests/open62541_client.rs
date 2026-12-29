//! The OPC UA server against open62541's client, a stack that shares no code with async-opcua (IF-06 acceptance names
//! Eclipse Milo, open62541 and asyncua; this is the open62541 one, D-522).
//!
//! The client is the scenario client of `tests/scada/open62541-client/` (open62541 v1.4.22, MPL-2.0, built by the
//! `build.sh` next to it, a separate process that is never linked). It browses, reads, subscribes and tries to write;
//! each test judges the one JSON line it prints.
//!
//! Where the binary is: `OPENTAG_OPEN62541_CLIENT`, else the build directory of the script. Without it the tests print
//! that they are skipped and pass, unless `OPENTAG_REQUIRE_OPCUA_PEER` is set: `.github/workflows/opcua-clients.yml`
//! builds the client and sets it, so the peer is never silently missing in CI.

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use base64::Engine as _;
use serde_json::Value as Json;

use opentag_core::value::Value;

use common::writer::{Plant, CLIENT_URI, WRITES};
use common::*;

fn binary() -> Option<PathBuf> {
    let path = std::env::var_os("OPENTAG_OPEN62541_CLIENT").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../tests/scada/open62541-client/build/scada_l1_open62541")
    });
    if cfg!(unix) && path.is_file() {
        return Some(path);
    }
    assert!(
        std::env::var_os("OPENTAG_REQUIRE_OPCUA_PEER").is_none(),
        "OPENTAG_REQUIRE_OPCUA_PEER is set and the open62541 client is not built at {} (tests/scada/open62541-client/build.sh)",
        path.display()
    );
    eprintln!("skipped: the open62541 client is not built (tests/scada/open62541-client/build.sh)");
    None
}

/// Runs one scenario against the server on `port` and returns its `result` object.
async fn run(bin: PathBuf, port: u16, scenario: &str, extra: Vec<(String, String)>) -> Json {
    let plain = [("policy".to_string(), "None".to_string()), ("mode".into(), "None".into())];
    run_as(bin, port, scenario, plain.into_iter().chain(extra).collect()).await
}

/// As [`run`], over the connection that `extra` says.
async fn run_as(bin: PathBuf, port: u16, scenario: &str, extra: Vec<(String, String)>) -> Json {
    let scenario = scenario.to_string();
    let out = tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(bin);
        cmd.args(["--scenario", &scenario, "--endpoint", &url(port)]);
        for (k, v) in extra {
            cmd.arg(format!("--{k}")).arg(v);
        }
        cmd.output().expect("the open62541 client did not start")
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout.lines().rev().find(|l| l.starts_with('{')).unwrap_or_else(|| {
        panic!("no JSON from the client (status {:?}): {stdout}\n{}", out.status, String::from_utf8_lossy(&out.stderr))
    });
    let v: Json = serde_json::from_str(last).unwrap_or_else(|e| panic!("bad JSON {last}: {e}"));
    assert!(v["result"]["error"].is_null(), "client error: {last}\n{}", String::from_utf8_lossy(&out.stderr));
    v["result"].clone()
}

fn nodes_file(tag: &str, ids: &[&str]) -> (String, String) {
    let path = std::env::temp_dir().join(format!("opentag-o62541-{}-{tag}.txt", std::process::id()));
    std::fs::write(&path, ids.join("\n")).unwrap();
    ("nodes".into(), path.to_string_lossy().into_owned())
}

const BAD_NODE_ID_UNKNOWN: &str = "0x80340000";
const BAD_NOT_WRITABLE: &str = "0x803B0000";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open62541_browses_reads_subscribes_and_is_refused_writes() {
    let Some(bin) = binary() else { return };
    let mut rig = rig(3, |_| {}).await;
    let port = rig.port;

    // browse: channel, device, group and tags are all there, as objects and variables
    let r = run(bin.clone(), port, "browse", vec![]).await;
    let nodes = r["nodes"].as_array().expect("nodes");
    let ids: Vec<&str> = nodes.iter().map(|n| n["id"].as_str().unwrap()).collect();
    for want in
        ["ns=2;s=SITE", "ns=2;s=SITE.PLC", "ns=2;s=SITE.PLC.Level", "ns=2;s=SITE.PLC.Raw", "ns=2;s=SITE.PLC.G.T0000"]
    {
        assert!(ids.contains(&want), "{want} is not browsable: {ids:?}");
    }
    let variables = nodes.iter().filter(|n| n["class"] == 2).count();
    assert!(variables >= 5, "3 grouped tags, Level and Raw (and their properties): {ids:?}");

    // read: scaled and raw values, read-only access levels, the description
    let (k, v) = nodes_file("read", &["ns=2;s=SITE.PLC.Level", "ns=2;s=SITE.PLC.Raw", "ns=2;s=SITE.PLC.Nope"]);
    let r = run(bin.clone(), port, "read", vec![(k, v)]).await;
    let n = r["nodes"].as_array().unwrap();
    assert_eq!(n[0]["status"], "0x00000000");
    assert_eq!(n[0]["value"].as_f64(), Some(500.0), "the store's value, served as it is: {}", n[0]);
    assert_eq!(n[0]["description"], "Tank level");
    assert_eq!(n[1]["value"].as_i64(), Some(-4), "{}", n[1]);
    for item in n.iter().take(2) {
        assert_eq!(item["accessLevel"].as_u64(), Some(1), "CurrentRead only: {}", item);
        assert_eq!(item["userAccessLevel"].as_u64(), Some(1), "CurrentRead only: {}", item);
        assert!(item["source_ts"].is_string(), "{}", item);
    }
    assert_eq!(n[2]["status"], BAD_NODE_ID_UNKNOWN, "{}", n[2]);

    // subscribe: the first value arrives and a later change is notified (the test moves both values)
    let writer = rig.writers.remove(0);
    let ticker = tokio::spawn(async move {
        for i in 1..=200i64 {
            let level = good(Value::Int(500 + i));
            let raw = good(Value::Int(-4 - i));
            writer.update([("Level", &level), ("Raw", &raw)]);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let (k, v) = nodes_file("sub", &["ns=2;s=SITE.PLC.Level", "ns=2;s=SITE.PLC.Raw"]);
    let r = run(bin.clone(), port, "subscribe", vec![(k, v), ("timeout".into(), "20".into())]).await;
    ticker.abort();
    assert_eq!(r["created_ok"], 2, "{r}");
    assert_eq!(r["initial"], 2, "{r}");
    assert_eq!(r["changed"], 2, "both values were seen to change: {r}");

    // write: refused with BadNotWritable and the value is unchanged
    let r = run(bin.clone(), port, "write", vec![("node".into(), "ns=2;s=SITE.PLC.Raw".into())]).await;
    assert_eq!(r["status"], BAD_NOT_WRITABLE, "{r}");
    assert_eq!(r["service_fault"], false, "{r}");
    assert_ne!(r["after"].as_i64(), Some(7), "the write must not reach the value: {r}");
    let r = run(bin, port, "write", vec![("node".into(), "ns=2;s=SITE.PLC.Level".into())]).await;
    assert_eq!(r["status"], BAD_NOT_WRITABLE, "{r}");

    rig.stop().await;
}

/// Dynamic tags (TAG-13, D-650) through open62541's client: a NodeId the project does not hold is read, subscribed to and refused
/// a write; the same NodeId on a device that has the feature off is unknown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open62541_reads_and_subscribes_to_a_dynamic_tag_and_is_refused_a_write() {
    let Some(bin) = binary() else { return };
    let c = common::dynamic_rig::ctx(common::dynamic_rig::on(10, 60)).await;
    let port = c.rig.port;
    let (k, v) =
        nodes_file("dyn-read", &["ns=2;s=SITE.PLC.40005", "ns=2;s=SITE.PLC.40006@Short", "ns=2;s=SITE.OFF.40005"]);
    let r = run(bin.clone(), port, "read", vec![(k, v)]).await;
    let n = r["nodes"].as_array().unwrap();
    assert_eq!(n[0]["status"], "0x00000000", "{}", n[0]);
    assert_eq!(n[0]["value"].as_i64(), Some(5), "{}", n[0]);
    assert_eq!(n[1]["value"].as_i64(), Some(6), "{}", n[1]);
    for item in n.iter().take(2) {
        assert_eq!(item["accessLevel"].as_u64(), Some(1), "CurrentRead only: {item}");
    }
    assert_eq!(n[2]["status"], BAD_NODE_ID_UNKNOWN, "a device with the feature off: {}", n[2]);

    let bump = c.bump.clone();
    let ticker = tokio::spawn(async move {
        for i in 1..=200i64 {
            bump.store(i, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let (k, v) = nodes_file("dyn-sub", &["ns=2;s=SITE.PLC.40010"]);
    let r = run(bin.clone(), port, "subscribe", vec![(k, v), ("timeout".into(), "20".into())]).await;
    ticker.abort();
    assert_eq!(r["created_ok"], 1, "{r}");
    assert_eq!(r["initial"], 1, "{r}");
    assert_eq!(r["changed"], 1, "the value was seen to change: {r}");

    let r = run(bin, port, "write", vec![("node".into(), "ns=2;s=SITE.PLC.40005".into())]).await;
    assert_eq!(r["status"], BAD_NOT_WRITABLE, "{r}");
    assert_ne!(r["after"].as_i64(), Some(7), "the write must not reach the value: {r}");
    c.stop().await;
}

/// A tag with a write grant (RFC 0002 phase 2) through open62541's client: the user with the role writes it over an encrypted
/// connection. Without the role, without the encryption and on every other tag it is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open62541_writes_a_granted_tag_and_is_refused_elsewhere() {
    let Some(bin) = binary() else { return };
    let plant = Plant::start("open62541", true).await;
    // OpenSSL does not read a PEM file with the line ends of this one
    let pem = std::fs::read_to_string(plant.keys.join("private/private.pem")).unwrap();
    let body: String = pem.split(['\r', '\n']).filter(|line| !line.starts_with("-----")).collect();
    let der = plant.keys.join("private.der");
    std::fs::write(&der, base64::engine::general_purpose::STANDARD.decode(body).unwrap()).unwrap();
    let [certificate, key] = [plant.keys.join("own/cert.der"), der].map(|path| path.to_string_lossy().into_owned());
    for (mode, user, tag, status) in WRITES {
        let node = ("node".to_string(), format!("ns=2;s=SITE.PLC.{tag}"));
        let r = if mode == "None" {
            run(bin.clone(), plant.rig.port, "write", vec![node]).await
        } else {
            let login = [
                ("policy", "Basic256Sha256"),
                ("mode", mode),
                ("user", user),
                ("password", "pw"),
                ("cert", &certificate),
                ("key", &key),
                ("app-uri", CLIENT_URI),
            ];
            let extra = login.map(|(k, v)| (k.to_string(), v.to_string())).into_iter().chain([node]).collect();
            run_as(bin.clone(), plant.rig.port, "write", extra).await
        };
        plant.judge(&r, (mode, user, tag, status));
    }
    plant.rig.stop().await;
}
