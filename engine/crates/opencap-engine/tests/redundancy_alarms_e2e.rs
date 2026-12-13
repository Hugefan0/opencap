//! RFC 0003 phase R5: the alarm state of the active node is copied to the standby, so that after a takeover what was
//! acknowledged stays acknowledged. Two real `opencap-engine run` processes with the same project (a simulator tag that
//! sits above its limit): an operator acknowledges the alarm on the active node; the standby shows it acknowledged; the
//! active node is killed; the survivor evaluates the same value and the alarm is NOT raised again.

#![cfg(unix)]

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod common;
use common::Node;

const SECRET: &str = "pair-secret-for-tests";

fn free_udp() -> u16 {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn project() -> Value {
    json!({"version": 2, "revision": 1, "name": "pair-alarms-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 200, "min_scan_ms": 200,
        "tags": [{"name": "STUCK", "address": "CONST(99)", "dtype": "float32"},
                 {"name": "LEVEL", "address": "CONST(10)", "dtype": "float32"}]}]}],
    "alarms": [{"id": "stuck", "tag": "Sim/S1/STUCK", "type": "limit", "limits": {"hihi": {"value": 95}}},
               {"id": "level", "tag": "Sim/S1/LEVEL", "type": "limit", "limits": {"hi": {"value": 80}}}]})
}

fn node(name: &str, primary: bool, mine: u16, theirs: u16) -> Node {
    let mut n = Node::prepare(name, project(), false);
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

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out after {secs} s waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn alarm(n: &Node, key: &str) -> Option<Value> {
    let (code, body) = n.http("GET", "/api/v1/alarms", "vera", None);
    assert_eq!(code, 200, "{body}");
    body["items"].as_array().unwrap().iter().find(|a| a["key"] == key).cloned()
}

fn status(n: &Node) -> Value {
    n.http("GET", "/api/v1/redundancy", "vera", None).1["status"].clone()
}

#[test]
fn an_alarm_acknowledged_on_the_active_node_stays_acknowledged_after_a_takeover() {
    let (pa, pb) = (free_udp(), free_udp());
    let mut a = node("alarm-a", true, pa, pb);
    let mut b = node("alarm-b", false, pb, pa);
    a.start();
    b.start();
    until("a active, b standby", 30, || (role(&a), role(&b)) == ("active".into(), "standby".into()));

    // the alarm is raised on the active node; the standby does not evaluate and shows nothing yet or what it was told
    until("the alarm on a", 20, || alarm(&a, "stuck:hihi").is_some_and(|x| x["state"] == "active"));
    // an operator acknowledges it on the active node
    let (code, acked) =
        a.http("POST", "/api/v1/alarms/stuck:hihi/ack", "olga", Some(&json!({"comment": "known fault"})));
    assert_eq!(code, 200, "{acked}");
    let occurrence = acked["occurrence"].clone();

    // the standby has the same alarm, acknowledged by the same person, without having evaluated anything
    until("the copy on b", 20, || alarm(&b, "stuck:hihi").is_some_and(|x| x["state"] == "acknowledged"));
    let copy = alarm(&b, "stuck:hihi").unwrap();
    assert_eq!(
        (&copy["ack_by"], &copy["comment"], &copy["occurrence"]),
        (&json!("olga"), &json!("known fault"), &occurrence),
        "{copy}"
    );
    assert!(status(&b)["alarm_syncs"].as_u64().unwrap() >= 1, "{}", status(&b));
    assert!(status(&b)["alarm_sync_error"].is_null());
    assert_eq!(status(&a)["alarm_syncs"], json!(0), "the active node copies nothing");
    // a condition that never fired is not invented: the level alarm is not standing on either node
    assert!(alarm(&a, "level:hi").is_none() && alarm(&b, "level:hi").is_none());
    // the standby's own history is its own: it wrote no event for the copy
    let (_, hist) = b.http("GET", "/api/v1/alarms/history?limit=100", "vera", None);
    assert!(hist["items"].as_array().is_none_or(Vec::is_empty), "a copy is not an event: {hist}");

    // the active node dies: the survivor takes over and evaluates the same value
    a.stop();
    until("b to take over", 20, || role(&b) == "active");
    std::thread::sleep(Duration::from_secs(4));
    let after = alarm(&b, "stuck:hihi").expect("the alarm still stands on the new active node");
    assert_eq!(after["state"], json!("acknowledged"), "it was not raised again: {after}");
    assert_eq!((&after["ack_by"], &after["occurrence"]), (&json!("olga"), &occurrence), "{after}");
    let (_, hist) = b.http("GET", "/api/v1/alarms/history?limit=100&key=stuck:hihi", "vera", None);
    let events: Vec<&str> =
        hist["items"].as_array().map_or(vec![], |v| v.iter().filter_map(|e| e["event"].as_str()).collect());
    assert!(!events.contains(&"activated"), "no new activation on the survivor: {events:?}");

    // the returning node stands by and copies the survivor's state (an acknowledgement made there reaches it)
    a.start();
    until("a to stand by", 20, || role(&a) == "standby");
    let (code, _) = b.http("POST", "/api/v1/alarms/stuck:hihi/ack", "olga", None);
    assert!(code == 200 || code == 409, "acknowledging twice is refused politely: {code}");
    until("a to hold the same state", 20, || alarm(&a, "stuck:hihi").is_some_and(|x| x["state"] == "acknowledged"));
}
