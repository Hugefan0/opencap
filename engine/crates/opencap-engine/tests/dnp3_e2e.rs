//! DNP3 end to end: `opencap-engine check` plans a `dnp3` device with nothing to connect to; a real
//! `opencap-engine run` against the testkit's outstation serves values with event times over REST, keeps an old event
//! time good while polls succeed, reports an event buffer overflow in the event log, and answers the wizard's routes
//! (test connection, browse an unsaved device, generate the browsed tags). The outstation sees no write.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;
use std::time::{Duration, Instant};

use opencap_testkit::dnp3::{Type, ONLINE};
use opencap_testkit::Dnp3Outstation;
use serde_json::{json, Value};

mod common;
use common::Node;

const DEV: &str = "Sub/RTU";
/// 2026-01-02 03:04:05.678 UTC
const OLD_MS: u64 = 1_767_323_045_678;

fn device(id: &str, port: u16, tags: Value) -> Value {
    let (channel, name) = id.split_once('/').unwrap();
    json!({"id": id, "channel": channel, "name": name, "driver": "dnp3", "host": "127.0.0.1", "port": port,
           "scan_ms": 200, "min_scan_ms": 100, "timeout_ms": 1500, "retries": 0, "tags": tags})
}

/// The node with these channels as its project (and the harness's `node.yaml` without its `writes:` section).
fn node(name: &str, devices: Value) -> Node {
    let node = Node::prepare(name, json!({"version": 2, "revision": 1, "name": "x", "channels": []}), false);
    let cfg = node.dir.join("cfg");
    let yaml = std::fs::read_to_string(cfg.join("node.yaml")).unwrap();
    let yaml: String = yaml.lines().take_while(|l| !l.starts_with("writes:")).map(|l| format!("{l}\n")).collect();
    std::fs::write(cfg.join("node.yaml"), yaml).unwrap();
    std::fs::write(
        cfg.join("project.json"),
        json!({"version": 2, "revision": 1, "name": "x", "channels": devices}).to_string(),
    )
    .unwrap();
    node
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !ok() {
        assert!(t0.elapsed() < Duration::from_secs(30), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn values(node: &Node) -> Value {
    node.http("GET", &format!("/api/v1/devices/{}/values", DEV.replace('/', "%2F")), "vera", None).1
}

fn tags() -> Value {
    json!([
        {"name": "Level", "address": "AI:0", "dtype": "float32"},
        {"name": "Run", "address": "BI:0", "dtype": "bool"},
        {"name": "Energy", "address": "20.0.0.Value", "dtype": "uint32"},
    ])
}

#[test]
fn check_plans_a_dnp3_device_without_connecting() {
    // nothing listens on the device's port: planning opens no socket
    let mut list = tags().as_array().unwrap().clone();
    list.push(json!({"name": "Bad", "address": "41.1.0.Value", "dtype": "int32"}));
    let node = node("dnp3-check", json!([{"name": "Sub", "devices": [device(DEV, 1, Value::Array(list))]}]));
    let out = Command::new(env!("CARGO_BIN_EXE_opencap-engine"))
        .args(["check", "--verbose", "--config"])
        .arg(node.dir.join("cfg"))
        .current_dir(&node.dir)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("event poll, integrity poll when due (3 point tags)"), "{text}");
    assert!(text.contains("read-only"), "the refused control address says why: {text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_read_events_overflow_and_the_wizard_routes() {
    let outstation = Dnp3Outstation::start(4, 3).await.unwrap();
    outstation.set(Type::Analog, 0, 40.0, ONLINE);
    outstation.configure(Type::Analog, 0, 5, 7, 2);
    outstation.set(Type::Binary, 0, 0.0, ONLINE);
    outstation.set(Type::Counter, 0, 7.0, ONLINE);
    let port = outstation.port();
    let mut node = node("dnp3-run", json!([{"name": "Sub", "devices": [device(DEV, port, tags())]}]));
    node.start();
    wait_for("the first values", || node.value(DEV, "Level") == json!(40.0));
    assert_eq!((node.value(DEV, "Run"), node.value(DEV, "Energy")), (json!(false), json!(7)));

    // an event carries the outstation's time; an old one does not make a value that is still polled stale
    outstation.change(Type::Analog, 0, 41.5, ONLINE, OLD_MS);
    wait_for("the event", || node.value(DEV, "Level") == json!(41.5));
    let polls = outstation.seen().reads.len();
    wait_for("many more polls", || outstation.seen().reads.len() > polls + 8);
    let v = values(&node);
    assert_eq!(v["Level"]["quality"], "good", "{v}");
    assert!(v["Level"]["source_ts"].as_str().unwrap().starts_with("2026-01-02T03:04:05.678"), "{v}");

    // the outstation drops events: a device event in the log, and an integrity poll
    outstation.set_event_limit(2);
    for i in 0..8 {
        outstation.change(Type::Counter, 0, f64::from(100 + i), ONLINE, OLD_MS + i as u64);
    }
    let events = || node.http("GET", "/api/v1/events?source=dnp3&severity=warning", "vera", None).1;
    wait_for("the overflow event", || {
        events()["items"].as_array().is_some_and(|a| a.iter().any(|e| e["event"] == "dnp3.event_buffer_overflow"))
    });
    let e = events()["items"].as_array().unwrap().iter().find(|e| e["event"] == "dnp3.event_buffer_overflow").cloned();
    let e = e.unwrap();
    assert_eq!((e["device"].clone(), e["severity"].clone()), (json!(DEV), json!("warning")), "{e}");
    wait_for("the last count", || node.value(DEV, "Energy") == json!(107));

    // the wizard: test a device that is not saved, browse it, generate its tags
    let unsaved = device("Sub/New", port, json!([{"name": "L", "address": "AI:0", "dtype": "float32"}]));
    let (st, t) = node.http("POST", "/api/v1/devices/test", "ada", Some(&unsaved));
    assert_eq!(st, 200, "{t}");
    assert_eq!((t["ok"].clone(), t["good"].clone()), (json!(true), json!(1)), "{t}");
    let mut wrong = unsaved.clone();
    wrong["params"] = json!({"outstation_address": 9});
    let (_, t) = node.http("POST", "/api/v1/devices/test", "ada", Some(&wrong));
    assert_eq!(t["ok"], json!(false), "{t}");
    let (st, b) = node.http("POST", "/api/v1/devices/browse", "ada", Some(&json!({"device": unsaved, "depth": 2})));
    assert_eq!(st, 200, "{b}");
    let found: Vec<Value> = b["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["kind"] == "tag")
        .map(|n| json!({"name": format!("Found.{}", n["name"].as_str().unwrap()), "address": n["address"], "dtype": n["dtype"]}))
        .collect();
    assert_eq!(found.len(), 3, "{b}");
    let path = format!("/api/v1/devices/{DEV}/tags:generate");
    let (_, dry) = node.http("POST", &path, "ada", Some(&json!({"tags": found})));
    assert_eq!((dry["summary"]["new"].clone(), dry["summary"]["invalid"].clone()), (json!(3), json!(0)), "{dry}");

    // a setting no device can run with is refused at the write: no port, or link addresses the driver refuses
    let refused = |port: u16, params: Value| {
        let (_, status) = node.http("GET", "/api/v1/project/status", "vera", None);
        let rev = format!("\"{}\"", status["revision"].as_str().unwrap());
        let body = json!({"name": "Z", "driver": "dnp3", "host": "192.0.2.1", "port": port, "params": params});
        let (st, e) = node
            .try_http("POST", "/api/v1/channels/Sub/devices", Some("ada"), &[("If-Match", rev)], Some(&body))
            .unwrap();
        assert_eq!(st, 422, "{e}");
        e["detail"][0].clone()
    };
    assert_eq!(refused(0, json!({}))["loc"], json!(["port"]));
    let e = refused(20000, json!({"master_address": 4}));
    assert_eq!(e["loc"], json!(["params"]), "{e}");
    assert!(e["msg"].as_str().unwrap().contains("must differ"), "{e}");

    let seen = outstation.seen();
    assert_eq!(seen.forbidden, Vec::<u8>::new());
    assert!(seen.functions.keys().all(|f| matches!(f, 0x00 | 0x01)), "{:?}", seen.functions);
    node.stop();
}

// ---- the DNP3 outstation (north) in the engine, and what the node says about it (D-610)

fn server_node(name: &str, port: u16, enabled: bool) -> Node {
    let project = json!({"version": 2, "revision": 1, "name": "dnp3-srv", "channels": [{"name": "Sim", "devices": [
        {"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator", "host": "sim", "port": 0,
         "scan_ms": 100, "min_scan_ms": 100,
         "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"}, {"name": "L", "address": "CONST(12.5)", "dtype": "float32"}]}]}]});
    let n = Node::prepare(name, project, false);
    let yaml = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&yaml).unwrap();
    let text: String = text.lines().take_while(|l| !l.starts_with("writes:")).map(|l| format!("{l}\n")).collect();
    std::fs::write(
        yaml,
        format!(
            "{text}dnp3_server:\n  enabled: {enabled}\n  bind: 127.0.0.1\n  port: {port}\n  outstation_address: 10\n  master_addresses: [1]\n  map:\n    - {{tag: Sim.S1.L, type: analog_input, index: 0}}\n    - {{tag: Sim.S1.N, type: counter, index: 0}}\n    - {{tag: Sim.S1.Gone, type: analog_input, index: 5}}\n"
        ),
    )
    .unwrap();
    n
}

fn server_status(n: &Node) -> Value {
    n.http("GET", "/api/v1/dnp3-server/status", "vera", None).1
}

fn raw_get(n: &Node, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", n.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer t-vera\r\n\r\n").unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    raw
}

/// A frame from master 1 to outstation 10: `control`, then the transport segment of an application fragment (if any).
fn frame(control: u8, user_data: Vec<u8>) -> Vec<u8> {
    opencap_dnp3::link::encode(&opencap_dnp3::link::Frame { control, dest: 10, src: 1, data: user_data }).unwrap()
}

/// Read what the outstation sends until `quiet` has passed with nothing more.
fn drain(s: &mut TcpStream, quiet: Duration) -> Vec<u8> {
    s.set_read_timeout(Some(quiet)).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    while let Ok(n) = s.read(&mut buf) {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    out
}

#[test]
fn the_outstation_reports_its_status_after_traffic() {
    let port = common::free_port();
    let mut n = server_node("dnp3-srv", port, true);
    n.start();
    wait_for("the outstation to listen", || server_status(&n)["running"] == true);
    let st = server_status(&n);
    assert_eq!(st["listen"], format!("127.0.0.1:{port}"));
    assert_eq!((st["points"]["mapped"].clone(), st["points"]["unresolved"].clone()), (json!(2), json!(1)));
    assert_eq!(st["points"]["unresolved_list"][0]["reason"], "device Sim.S1 has no tag Gone");
    assert_eq!((st["outstation_address"].clone(), st["master_addresses"].clone()), (json!(10), json!([1])));

    let mut s = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    // a link frame (request link status) is answered; so are an integrity poll and, as a command, a WRITE of the time that
    // is refused with an IIN (the outstation never sets the clock)
    s.write_all(&frame(0xC9, vec![])).unwrap();
    assert_eq!(drain(&mut s, Duration::from_millis(300))[3] & 0x0F, 0x0B, "LINK_STATUS");
    let mut seq = 0u8;
    let read = opencap_dnp3::transport::segment(&[0xC0, 0x01, 0x3C, 0x01, 0x06], &mut seq).remove(0);
    s.write_all(&frame(0xC4, read)).unwrap();
    assert!(!drain(&mut s, Duration::from_millis(300)).is_empty(), "the response to the class 0 poll");
    let write = opencap_dnp3::transport::segment(
        &[0xC1, 0x02, 0x32, 0x01, 0x07, 0x01, 0x00, 0x68, 0xE5, 0xCF, 0x8B, 0x01],
        &mut seq,
    )
    .remove(0);
    s.write_all(&frame(0xC4, write)).unwrap();
    assert!(!drain(&mut s, Duration::from_millis(300)).is_empty(), "the refusal is a response");
    wait_for("the three requests", || {
        let r = &server_status(&n)["requests"];
        r["answered"].as_u64().unwrap_or(0) + r["refused"].as_u64().unwrap_or(0) == 3
    });
    let st = server_status(&n);
    assert_eq!(st["requests"], json!({"answered": 2, "refused": 1, "refused_commands": 1}));
    assert_eq!(st["refused_by_function"][0]["code"], 2, "WRITE");
    assert_eq!((st["link_replies"].clone(), st["reads"].clone()), (json!(1), json!(1)));
    assert_eq!(st["connections"]["current"], 1);
    let conn = &st["connections"]["listed"][0];
    assert_eq!(conn["master"], 1, "the master's link address");
    assert!(conn["bytes_in"].as_u64().unwrap() > 0 && conn["bytes_out"].as_u64().unwrap() > 0);
    assert!(conn["event_buffer"].is_u64(), "{conn}");

    let (_, list) = n.http("GET", "/api/v1/north-servers", "vera", None);
    assert_eq!(list["items"][3]["name"], "dnp3");
    assert_eq!(
        (
            list["items"][3]["running"].clone(),
            list["items"][3]["connections"].clone(),
            list["items"][3]["port"].clone()
        ),
        (json!(true), json!(1), json!(port))
    );
    let (_, health) = n.try_http("GET", "/health", None, &[], None).unwrap();
    assert_eq!(health["north_servers"]["dnp3"], json!({"enabled": true, "running": true, "connections": 1}));
    let metrics = raw_get(&n, "/metrics");
    for series in [
        "dnp3_server_connections 1",
        "dnp3_server_points 2",
        "dnp3_server_requests_total{result=\"answered\"} 2",
        "dnp3_server_requests_total{result=\"refused\"} 1",
        "dnp3_server_refused_commands_total 1",
    ] {
        assert!(metrics.contains(series), "{series} in /metrics:\n{metrics}");
    }
    drop(s);
    wait_for("the connection to go", || server_status(&n)["connections"]["current"] == 0);
    assert!(raw_get(&n, "/metrics").contains("dnp3_server_connections 0"));
    n.stop();
}

#[test]
fn an_outstation_whose_port_is_taken_says_why_and_a_disabled_one_has_its_settings() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut n = server_node("dnp3-busy", port, true);
    n.start();
    wait_for("the error", || server_status(&n)["last_error"].is_string());
    let st = server_status(&n);
    assert_eq!(st["running"], false);
    assert!(st["last_error"].as_str().unwrap().contains(&format!("127.0.0.1:{port}")), "{st}");
    n.stop();

    let mut off = server_node("dnp3-off", 20001, false);
    off.start();
    let st = server_status(&off);
    assert_eq!(
        (st["enabled"].clone(), st["running"].clone(), st["port"].clone()),
        (json!(false), json!(false), json!(20001))
    );
    assert_eq!(st["requests"]["answered"], 0);
    off.stop();
}
