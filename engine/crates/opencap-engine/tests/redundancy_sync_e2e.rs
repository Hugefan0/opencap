//! RFC 0003 phase R3: the standby copies the project of the active node. Two real `opencap-engine run` processes with
//! different projects at the start (unit ids 1 and 2 on a Modbus slave that logs who asked): the standby ends with the active
//! node's project, follows an edit made through the active node's API, refuses an edit of its own, keeps its running project
//! when it is sent one that does not load, and after a takeover polls with the **copied** project (unit id 1).

#![cfg(unix)]

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use opencap_testkit::ModbusSlave;
use serde_json::{json, Value};

mod common;
use common::Node;

const SECRET: &str = "pair-secret-for-tests";

fn free_udp() -> u16 {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn project(modbus: u16, unit: u8, tag: &str) -> Value {
    json!({"version": 2, "revision": 1, "name": "pair-sync-e2e", "channels": [{"name": "Plant", "devices": [
        {"id": "Plant/PLC1", "channel": "Plant", "name": "PLC1", "driver": "modbus_tcp", "host": "127.0.0.1", "port": modbus,
         "scan_ms": 100, "min_scan_ms": 100, "timeout_ms": 500, "retries": 0, "params": {"unit_id": unit},
         "tags": [{"name": tag, "address": "400001", "dtype": "uint16"}]}]}]})
}

fn node(name: &str, modbus: u16, unit: u8, tag: &str, primary: bool, mine: u16, theirs: u16) -> Node {
    let mut n = Node::prepare(name, project(modbus, unit, tag), false);
    let yaml = n.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "redundancy:\n  enabled: true\n  pair: plant-a\n  priority: {}\n  peer: 127.0.0.1:{theirs}\n  listen: 127.0.0.1:{mine}\n  secret_env: PAIR_SECRET\n  heartbeat_ms: 200\n  takeover_ms: 1000\n  witness: {{kind: none, i_accept_split_brain: true}}\n",
        if primary { "primary" } else { "secondary" }
    ));
    std::fs::write(&yaml, text).unwrap();
    n.set_env("PAIR_SECRET", SECRET);
    n
}

fn health(n: &Node) -> Value {
    n.try_http("GET", "/health", None, &[], None).map(|(_, v)| v).unwrap_or(Value::Null)
}

fn role(n: &Node) -> String {
    health(n)["role"].as_str().unwrap_or("?").to_string()
}

fn status(n: &Node) -> Value {
    n.http("GET", "/api/v1/redundancy", "vera", None).1["status"].clone()
}

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) -> Duration {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out after {secs} s waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
    t.elapsed()
}

fn project_file(n: &Node) -> String {
    std::fs::read_to_string(n.dir.join("cfg/project.json")).unwrap()
}

fn tag_names(n: &Node) -> Vec<String> {
    let (_, v) = n.http("GET", "/api/v1/devices/Plant%2FPLC1", "vera", None);
    let _ = v;
    let p: Value = serde_json::from_str(&project_file(n)).unwrap();
    let mut names = Vec::new();
    for c in p["channels"].as_array().unwrap() {
        for d in c["devices"].as_array().unwrap() {
            for t in d["tags"].as_array().unwrap() {
                names.push(format!("{}/{}", c["name"].as_str().unwrap(), t["name"].as_str().unwrap()));
            }
        }
    }
    names.sort();
    names
}

#[test]
fn the_standby_copies_the_project_of_the_active_follows_its_edits_and_refuses_its_own() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let slave = rt.block_on(ModbusSlave::start()).unwrap();
    let modbus = slave.addr().port();
    let (pa, pb) = (free_udp(), free_udp());
    // different projects at the start: a has unit 1 and the tag LEVEL, b has unit 2 and the tag OTHER
    let mut a = node("sync-a", modbus, 1, "LEVEL", true, pa, pb);
    let mut b = node("sync-b", modbus, 2, "OTHER", false, pb, pa);
    a.start();
    b.start();
    until("a active and b standby", 30, || (role(&a), role(&b)) == ("active".into(), "standby".into()));

    // the standby has the active node's project: the same files, the same revision, its old one kept aside
    until("b to have a's project", 20, || project_file(&a) == project_file(&b));
    assert_eq!(tag_names(&b), ["Plant/LEVEL"]);
    assert!(b.dir.join("cfg/project.json.pre-sync").exists(), "b's own project is kept as project.json.pre-sync");
    until("equal revisions", 10, || {
        let (sa, sb) = (status(&a), status(&b));
        sa["project_rev"].is_string() && sa["project_rev"] == sb["project_rev"]
    });
    assert!(status(&b)["project_syncs"].as_u64().unwrap() >= 1, "{}", status(&b));
    assert!(status(&b)["project_synced_at"].is_string());
    assert!(status(&b)["project_sync_error"].is_null());
    assert_eq!(status(&a)["project_syncs"], json!(0), "the active node copies nothing");
    assert!(polls_of(&slave, 2).is_empty(), "the standby never polled, with its own project or the copy");

    // an edit through the active node's API reaches the standby
    let rev = a.http("GET", "/api/v1/project/status", "vera", None).1["revision"].as_str().unwrap().to_string();
    let (code, body) = a
        .try_http(
            "POST",
            "/api/v1/channels",
            Some("ada"),
            &[("If-Match", rev.clone())],
            Some(&json!({"name": "Extra", "devices": []})),
        )
        .unwrap();
    assert_eq!(code, 201, "{body}");
    until("b to follow the edit", 20, || project_file(&a) == project_file(&b) && project_file(&b).contains("Extra"));

    // and the standby refuses an edit of its own, saying where to make it
    let rev_b = b.http("GET", "/api/v1/project/status", "vera", None).1["revision"].as_str().unwrap().to_string();
    let (code, body) = b
        .try_http(
            "POST",
            "/api/v1/channels",
            Some("ada"),
            &[("If-Match", rev_b)],
            Some(&json!({"name": "Mine", "devices": []})),
        )
        .unwrap();
    assert_eq!(code, 409, "{body}");
    assert!(body["detail"].as_str().unwrap().contains("127.0.0.1"), "it names the active node: {body}");
    assert!(!project_file(&b).contains("Mine"));
    // a per-node control is not an edit: a standby can still read, reload and look at its outboxes
    assert_eq!(b.try_http("POST", "/api/v1/reload", Some("ada"), &[], None).unwrap().0, 200);
    assert_eq!(b.try_http("GET", "/api/v1/project", Some("vera"), &[], None).unwrap().0, 200);

    // a project that does not load on the standby is refused and the one that runs stays: the active node's
    // project.json is made unloadable (its own running copy is untouched)
    let before = project_file(&b);
    let mut broken: Value = serde_json::from_str(&project_file(&a)).unwrap();
    broken["channels"][0]["devices"][0]["driver"] = json!("no_such_driver");
    std::fs::write(a.dir.join("cfg/project.json"), broken.to_string()).unwrap();
    until("b to report the refusal", 20, || status(&b)["project_sync_error"].is_string());
    assert_eq!(project_file(&b), before, "a project that does not load never replaces the one that runs");
    assert_eq!(role(&b), "standby");
    // the active node's project is repaired: b follows again and the error clears
    std::fs::write(a.dir.join("cfg/project.json"), before.clone()).unwrap();
    until("b to be clean again", 40, || {
        status(&b)["project_sync_error"].is_null() && status(&b)["project_rev"] == status(&a)["project_rev"]
    });

    // the active node dies: b takes over and polls with the COPIED project: unit id 1, not its own 2
    a.stop();
    until("b to take over", 20, || role(&b) == "active");
    until("b to poll", 10, || !polls_of(&slave, 1).is_empty());
    assert!(polls_of(&slave, 2).is_empty(), "b polls with the copied project (unit 1), not its own");
    // a returns: it stands by and now copies from b (same project, nothing to do), and edits go to b
    a.start();
    until("a to stand by", 20, || role(&a) == "standby");
    let rev = b.http("GET", "/api/v1/project/status", "vera", None).1["revision"].as_str().unwrap().to_string();
    let (code, _) = b
        .try_http(
            "POST",
            "/api/v1/channels",
            Some("ada"),
            &[("If-Match", rev)],
            Some(&json!({"name": "FromB", "devices": []})),
        )
        .unwrap();
    assert_eq!(code, 201, "the new active node takes edits");
    until("a to follow b", 20, || project_file(&a).contains("FromB"));
}

fn polls_of(slave: &ModbusSlave, unit: u8) -> Vec<Instant> {
    slave.requests().into_iter().filter(|(_, u)| *u == unit).map(|(t, _)| t).collect()
}
