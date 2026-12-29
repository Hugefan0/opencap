//! IEC 104 end to end: `check` plans an `iec104` device with no station there (and refuses a write-like address), a real
//! `opentag-engine run` reads the testkit's station (values, qualities, a spontaneous change, an end of initialisation),
//! the REST routes browse the station and generate tags, a bad setting is refused at the write, and the station sees
//! nothing but interrogations (D-342).

use opentag_testkit::iec104::{Data, Point, NT};
use opentag_testkit::Iec104Sim;
use serde_json::{json, Value};

mod common;
use common::{until, Node};

const DEV: &str = "Sub/RTU";

fn device(id: &str, port: u16, tags: Value) -> Value {
    let (channel, name) = id.split_once('/').unwrap();
    json!({"id": id, "channel": channel, "name": name, "driver": "iec104", "host": "127.0.0.1", "port": port,
           "params": {"t1_s": 2, "t2_s": 0.5, "gi_timeout_s": 3, "common_addresses": [47]},
           "scan_ms": 200, "min_scan_ms": 100, "timeout_ms": 1500, "retries": 0, "tags": tags})
}

fn tag(name: &str, address: &str, dtype: &str) -> Value {
    json!({"name": name, "address": address, "dtype": dtype})
}

fn tags() -> Value {
    json!([
        tag("Volt", "47.1001.M_ME_NC_1", "float32"),
        tag("Run", "47.1002", "bool"),
        tag("Count", "47.1003.IT", "int32"),
        tag("Old", "47.1004", "float32"),
    ])
}

#[test]
fn check_plans_an_iec104_device_without_connecting() {
    // nothing listens on the device's port: planning opens no socket
    let mut list = tags().as_array().unwrap().clone();
    list.push(tag("Bad", "write:47.1001", "float32"));
    let node = Node::prepare_channels(
        "iec104-check",
        json!([{"name": "Sub", "devices": [device(DEV, 1, Value::Array(list))]}]),
    );
    let (_, text) = node.cli(&["check", "--verbose"]);
    assert!(
        text.contains("values pushed by the station, interrogation when due (4 object tags, 1 common address)"),
        "{text}"
    );
    assert!(text.contains("only reads"), "the refused write address says why: {text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_read_change_restart_and_the_wizard_routes() {
    let sim = Iec104Sim::start().await.unwrap();
    sim.set(47, 1001, Point::new(Data::Float(231.5)));
    sim.set(47, 1002, Point::new(Data::Single(true)));
    sim.set(47, 1003, Point::new(Data::Counter(42)));
    sim.set(47, 1004, Point::new(Data::Float(1.0)).with_quality(NT));
    let port = sim.port();
    let mut node =
        Node::prepare_channels("iec104-run", json!([{"name": "Sub", "devices": [device(DEV, port, tags())]}]));
    node.start();
    until("the first values", 30, || node.value(DEV, "Volt") == json!(231.5));
    assert_eq!((node.value(DEV, "Run"), node.value(DEV, "Count")), (json!(true), json!(42)));
    let (_, v) = node.http("GET", &format!("/api/v1/devices/{}/values", DEV.replace('/', "%2F")), "vera", None);
    assert_eq!(v["Old"]["quality"], "stale", "NT is stale: {v}");

    // a spontaneous change and a restart of the station (new values after the end of initialisation)
    sim.spontaneous(47, 1001, Point::new(Data::Float(232.0)));
    until("the spontaneous value", 30, || node.value(DEV, "Volt") == json!(232.0));
    sim.set(47, 1001, Point::new(Data::Float(240.0)));
    sim.restart(47);
    until("the value after the restart", 30, || node.value(DEV, "Volt") == json!(240.0));
    assert!(sim.seen().interrogations.len() >= 2);

    // the wizard: test a device that is not saved, browse it, generate its tags
    let unsaved = device("Sub/New", port, json!([{"name": "L", "address": "47.1001", "dtype": "float32"}]));
    let (st, t) = node.http("POST", "/api/v1/devices/test", "ada", Some(&unsaved));
    assert_eq!(st, 200, "{t}");
    assert_eq!((t["ok"].clone(), t["good"].clone()), (json!(true), json!(1)), "{t}");
    let mut wrong = unsaved.clone();
    wrong["params"] = json!({"common_addresses": [9], "t1_s": 2, "t2_s": 0.5, "gi_timeout_s": 3});
    wrong["tags"] = json!([{"name": "L", "address": "9.1", "dtype": "float32"}]);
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
    assert_eq!(found.len(), 4, "{b}");
    let path = format!("/api/v1/devices/{DEV}/tags:generate");
    let (_, dry) = node.http("POST", &path, "ada", Some(&json!({"tags": found})));
    assert_eq!((dry["summary"]["new"].clone(), dry["summary"]["invalid"].clone()), (json!(4), json!(0)), "{dry}");

    // over the API no device names a file of the computer that the project does not name (D-772)
    let mut files = unsaved.clone();
    files["params"] = json!({"tls": true, "ca_file": "/etc/hostname", "certificate": "a.pem", "private_key": "a.key"});
    let locked = "changes on the computer of the engine only";
    let (st, e) = node.http("POST", "/api/v1/devices/test", "ada", Some(&files));
    assert!((400..500).contains(&st) && e.to_string().contains(locked), "{st} {e}");
    let (st, e) = node.http("POST", "/api/v1/devices/browse", "ada", Some(&json!({"device": files})));
    assert!((400..500).contains(&st) && e.to_string().contains(locked), "{st} {e}");
    let (st, e) = node.change("POST", "/api/v1/channels/Sub/devices", Some(&files));
    assert!(st == 403 && e.to_string().contains(locked), "{st} {e}");

    // a setting no device can run with is refused at the write
    let body = json!({"name": "Z", "driver": "iec104", "host": "192.0.2.1", "port": 2404, "params": {"k": 4, "w": 9}});
    let (st, e) = node.change("POST", "/api/v1/channels/Sub/devices", Some(&body));
    assert_eq!(st, 422, "{e}");
    assert!(e["detail"][0]["msg"].as_str().unwrap().contains("w=9 is larger than k=4"), "{e}");

    let seen = sim.seen();
    assert_eq!(seen.forbidden, Vec::<u8>::new());
    assert!(seen.types.keys().all(|t| [100, 101].contains(t)), "{:?}", seen.types);
    assert_eq!(seen.freezes, 0);
    node.stop();
}
