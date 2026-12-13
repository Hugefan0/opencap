//! A pair of real `opencap-engine run` processes (RFC 0003, phase R1, no witness) polling one Modbus slave: each node
//! has its own unit id, so the slave's request log says which node polled and when. Loopback only.
//!
//! Checked on the wire, not in the engines' own account: only the active node polls, a killed active is replaced within
//! 15 s and the slave never sees two pollers in the same moment, a node that comes back stands by, a frozen active that
//! wakes up finds the higher epoch and stops polling again, and a datagram that is not signed with the pair's secret
//! changes nothing.

#![cfg(unix)]

use std::net::UdpSocket;
use std::process::Command;
use std::time::{Duration, Instant};

use opencap_testkit::ModbusSlave;
use serde_json::{json, Value};

mod common;
use common::Node;

const SECRET: &str = "pair-secret-for-tests";

fn project(port: u16, unit: u8) -> Value {
    json!({"version": 2, "revision": 1, "name": "pair-e2e", "channels": [{"name": "Plant", "devices": [
        {"id": "Plant/PLC1", "channel": "Plant", "name": "PLC1", "driver": "modbus_tcp", "host": "127.0.0.1", "port": port,
         "scan_ms": 100, "min_scan_ms": 100, "timeout_ms": 500, "retries": 0, "params": {"unit_id": unit},
         "tags": [{"name": "N", "address": "400001", "dtype": "uint16"}]}]}]})
}

fn free_udp() -> u16 {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A node of the pair `plant-a`: `mine` is its redundancy port, `theirs` the other node's.
fn node(name: &str, unit: u8, modbus: u16, primary: bool, mine: u16, theirs: u16, secret: &str) -> Node {
    let mut n = Node::prepare(name, project(modbus, unit), false);
    let yaml = n.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "redundancy:\n  enabled: true\n  pair: plant-a\n  priority: {}\n  peer: 127.0.0.1:{theirs}\n  listen: 127.0.0.1:{mine}\n  secret_env: PAIR_SECRET\n  heartbeat_ms: 200\n  takeover_ms: 1000\n  witness: {{kind: none, i_accept_split_brain: true}}\n  project_sync: false\n",
        if primary { "primary" } else { "secondary" }
    ));
    std::fs::write(&yaml, text).unwrap();
    n.set_env("PAIR_SECRET", secret);
    n
}

fn health(n: &Node) -> Value {
    n.try_http("GET", "/health", None, &[], None).map(|(_, v)| v).unwrap_or(Value::Null)
}

fn pair(n: &Node) -> Value {
    n.http("GET", "/api/v1/redundancy", "vera", None).1
}

fn role(n: &Node) -> String {
    health(n)["role"].as_str().unwrap_or("?").to_string()
}

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) -> Duration {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out after {secs} s waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
    t.elapsed()
}

fn polls(slave: &ModbusSlave, unit: u8) -> Vec<Instant> {
    slave.requests().into_iter().filter(|(_, u)| *u == unit).map(|(t, _)| t).collect()
}

fn signal(n: &Node, sig: &str) {
    let pid = n.child.as_ref().expect("a running node").id();
    assert!(Command::new("kill").args([&format!("-{sig}"), &pid.to_string()]).status().unwrap().success());
}

#[test]
fn only_the_active_node_polls_a_killed_active_is_replaced_in_time_and_the_returning_node_stands_by() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let slave = rt.block_on(ModbusSlave::start()).unwrap();
    let modbus = slave.addr().port();
    let (pa, pb) = (free_udp(), free_udp());
    let mut a = node("pair-a", 1, modbus, true, pa, pb, SECRET);
    let mut b = node("pair-b", 2, modbus, false, pb, pa, SECRET);
    a.start();
    b.start();

    // R-07: both started together: exactly one is active, and it is the primary
    until("a to be active and b to stand by", 20, || (role(&a), role(&b)) == ("active".into(), "standby".into()));
    std::thread::sleep(Duration::from_secs(2));
    assert!(!polls(&slave, 1).is_empty(), "the active node polls");
    assert!(polls(&slave, 2).is_empty(), "the standby sends no request to the PLC");
    // the standby is ready to serve, says what it is, and reports the pair
    assert_eq!(b.try_http("GET", "/health/ready", None, &[], None).unwrap().0, 200);
    let st = pair(&b);
    assert_eq!((st["enabled"].clone(), st["status"]["role"].clone()), (json!(true), json!("standby")), "{st}");
    assert_eq!(st["status"]["peer_role"], json!("active"), "{st}");
    assert_eq!(health(&a)["pair_ok"], json!(true));
    let epoch = health(&a)["epoch"].as_u64().unwrap();

    // R-01: the active is killed: the standby polls within 15 s, and the slave never sees both
    a.stop();
    let took = until("b to take over", 15, || role(&b) == "active");
    until("b to poll", 15, || !polls(&slave, 2).is_empty());
    assert!(took < Duration::from_secs(5), "takeover_ms is 1 s, took {took:?}");
    let last_a = polls(&slave, 1).into_iter().max().unwrap();
    let first_b = polls(&slave, 2).into_iter().min().unwrap();
    assert!(last_a < first_b, "the two nodes never polled at the same time");
    assert!(health(&b)["epoch"].as_u64().unwrap() > epoch, "a takeover raises the epoch");

    // the old active returns: it stands by (no give-back by itself) and polls nothing
    let before = polls(&slave, 1).len();
    a.start();
    until("a to stand by", 20, || role(&a) == "standby");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(polls(&slave, 1).len(), before, "the returning node did not poll");
    assert_eq!(role(&b), "active");
    assert_eq!(health(&a)["epoch"], health(&b)["epoch"], "the pair agrees on the epoch");
}

#[test]
fn a_frozen_active_that_wakes_up_finds_the_higher_epoch_and_stops_polling() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let slave = rt.block_on(ModbusSlave::start()).unwrap();
    let modbus = slave.addr().port();
    let (pa, pb) = (free_udp(), free_udp());
    let mut a = node("pair-frozen-a", 1, modbus, true, pa, pb, SECRET);
    let mut b = node("pair-frozen-b", 2, modbus, false, pb, pa, SECRET);
    a.start();
    b.start();
    until("a active, b standby", 20, || (role(&a), role(&b)) == ("active".into(), "standby".into()));

    // a is frozen (a paused VM): b takes over
    signal(&a, "STOP");
    until("b to take over", 15, || role(&b) == "active");
    until("b to poll", 15, || !polls(&slave, 2).is_empty());
    let epoch_b = health(&b)["epoch"].as_u64().unwrap();

    // a wakes up still believing it is active: without a witness both poll for a moment, until its first heartbeat
    // from b shows the higher epoch (the documented cost of `witness: none`); then a stands by and stays quiet
    signal(&a, "CONT");
    until("a to demote itself", 15, || role(&a) == "standby");
    let healed = Instant::now();
    std::thread::sleep(Duration::from_secs(2));
    let late: Vec<_> = polls(&slave, 1).into_iter().filter(|t| *t > healed + Duration::from_millis(500)).collect();
    assert!(late.is_empty(), "after it demoted, a sent {} more requests", late.len());
    assert_eq!(role(&b), "active");
    assert_eq!(health(&a)["epoch"].as_u64().unwrap(), epoch_b, "a follows the higher epoch");
    assert!(pair(&a)["status"]["demotions"].as_u64().unwrap() >= 1, "{}", pair(&a));
}

#[test]
fn a_datagram_that_is_not_signed_with_the_pairs_secret_changes_nothing() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let slave = rt.block_on(ModbusSlave::start()).unwrap();
    let modbus = slave.addr().port();
    let (pa, pb) = (free_udp(), free_udp());
    let mut a = node("pair-forged-a", 1, modbus, true, pa, pb, SECRET);
    // the peer of a has another secret: its heartbeats are refused, so a is alone and goes active by itself
    let mut b = node("pair-forged-b", 2, modbus, false, pb, pa, "another-secret");
    a.start();
    b.start();
    until("a to be active", 20, || role(&a) == "active");
    until("a to have refused something", 20, || pair(&a)["status"]["rejected_bad_mac"].as_u64().unwrap_or(0) > 0);
    // a forged takeover: an active at a huge epoch from an address that does not know the secret
    let forger = UdpSocket::bind("127.0.0.1:0").unwrap();
    let forged = br#"{"v":1,"pair":"plant-a","node":"evil","boot":1,"seq":1,"role":"active","epoch":999999,"priority":"secondary","ready":true,"version":"x"}
0000000000000000000000000000000000000000000000000000000000000000"#;
    for _ in 0..5 {
        forger.send_to(forged, format!("127.0.0.1:{pa}")).unwrap();
    }
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(role(&a), "active", "a forged heartbeat did not demote the active node");
    assert!(health(&a)["epoch"].as_u64().unwrap() < 100, "{}", health(&a));
    assert!(pair(&a)["status"]["rejected_bad_mac"].as_u64().unwrap() >= 5);
    a.stop();
    b.stop();
}
