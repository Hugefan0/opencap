//! Scan modes end to end (#111, D-769): a real `opentag-engine run`, Modbus TCP slaves behind counting proxies, and OPC UA clients of
//! the async-opcua client stack. What counts is what the slaves are asked.
//!
//! - `demand`: no request at all until `read-once`, and a node that is ready without it;
//! - `client`: the fastest of two clients, never faster than `min_scan_ms`, and `scan_ms` again when they are gone.

#![cfg(unix)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use opcua::client::{DataChangeCallback, Session};
use opcua::types::{
    AttributeId, MonitoredItemCreateRequest, MonitoringMode, MonitoringParameters, NodeId, ReadValueId,
    TimestampsToReturn,
};
use opentag_testkit::{wait::eventually, CountingProxy, ModbusSlave};
use serde_json::{json, Value};

mod common;
use common::{free_port, opcua::connect_when_ready, Node};

fn device(name: &str, port: u16, mode: &str, scan_ms: i64, min_scan_ms: i64) -> Value {
    json!({"id": format!("Plant/{name}"), "channel": "Plant", "name": name, "driver": "modbus_tcp", "host": "127.0.0.1",
           "port": port, "scan_mode": mode, "scan_ms": scan_ms, "min_scan_ms": min_scan_ms, "timeout_ms": 1000, "retries": 0,
           "params": {}, "tags": [{"name": "LEVEL", "address": "400001", "dtype": "uint16"}]})
}

fn project(devices: Vec<Value>) -> Value {
    json!({"version": 2, "revision": 1, "name": "scan-modes", "title": "Scan modes",
           "channels": [{"name": "Plant", "devices": devices}]})
}

fn status(node: &Node, device: &str) -> Value {
    node.get(&format!("/api/v1/devices/Plant%2F{device}/status"))
}

#[test]
fn check_shows_the_scan_mode_and_the_load_the_clients_can_cause() {
    let node = Node::prepare(
        "scan-check",
        project(vec![
            device("Quiet", 502, "demand", 1000, 100),
            device("PLC", 503, "client", 3000, 250),
            device("Busy", 504, "periodic", 1000, 100),
        ]),
        false,
    );
    let (_, text) = node.cli(&["check"]);
    let line = |name: &str| text.lines().find(|l| l.trim_start().starts_with(name)).unwrap_or_default();
    assert!(line("Quiet").contains(" demand ") && line("Quiet").trim_end().ends_with(" 0%"), "{text}");
    assert!(line("PLC").contains(" 3s "), "{text}");
    assert_eq!(text.matches("follow the OPC UA clients").count(), 1, "{text}");
    assert!(
        text.contains("scan_mode client: 1 tag(s) follow the OPC UA clients, at most every 250 ms (load up to "),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_on_demand_is_asked_nothing_until_somebody_reads_it() {
    let (quiet, busy) = (ModbusSlave::start().await.unwrap(), ModbusSlave::start().await.unwrap());
    quiet.set_holding(0, 42);
    let (asked, cycles) =
        (CountingProxy::start(quiet.addr()).await.unwrap(), CountingProxy::start(busy.addr()).await.unwrap());
    let mut node = Node::prepare(
        "scan-demand",
        project(vec![
            device("Quiet", asked.addr().port(), "demand", 1000, 100),
            device("Busy", cycles.addr().port(), "periodic", 100, 100),
        ]),
        false,
    );
    node.start();
    eventually("the node to be ready", 60, || node.get("/health/ready")["ready"] == json!(true)).await;
    eventually("thirty cycles of the other device", 60, || cycles.reads() >= 30).await;
    assert!(asked.frames().is_empty(), "{} requests nobody asked for", asked.frames().len());
    let st = status(&node, "Quiet");
    assert_eq!((&st["scan_mode"], &st["last_error"]), (&json!("demand"), &Value::Null), "{st}");
    assert_eq!(status(&node, "Busy")["scan_mode"], Value::Null);
    // the summary says it as well: the tree of the web UI is made from it
    let all = node.get("/api/v1/status");
    assert_eq!(all["channels"][0]["devices"][0]["scan_mode"], "demand", "{all}");

    let (code, body) = node.http("POST", "/api/v1/devices/Plant%2FQuiet/read-once", "ada", None);
    assert_eq!(code, 200, "{body}");
    assert_eq!(node.value("Plant/Quiet", "LEVEL"), json!(42));
    assert_eq!(status(&node, "Quiet")["state"], "ok");
    let (reads, more) = (asked.reads(), cycles.reads() + 30);
    assert_eq!(reads, 1);
    eventually("thirty more cycles", 60, || cycles.reads() >= more).await;
    assert_eq!(asked.reads(), 1, "one read-once is one request");
    node.stop();
}

/// A client that watches LEVEL every `ms` milliseconds.
async fn watch(s: &Arc<Session>, ms: f64) {
    let callback = DataChangeCallback::new(|_, _| {});
    let sub = s.create_subscription(Duration::from_millis(250), 100, 10, 0, 0, true, callback).await.unwrap();
    let request = MonitoredItemCreateRequest {
        item_to_monitor: ReadValueId {
            node_id: NodeId::new(2, "Plant.PLC.LEVEL"),
            attribute_id: AttributeId::Value as u32,
            ..Default::default()
        },
        monitoring_mode: MonitoringMode::Reporting,
        requested_parameters: MonitoringParameters { sampling_interval: ms, queue_size: 1, ..Default::default() },
    };
    let made = s.create_monitored_items(sub, TimestampsToReturn::Both, vec![request]).await.unwrap();
    assert!(made[0].result.status_code.is_good());
}

/// Seconds between two requests, over the next `n`.
async fn pace(wire: &CountingProxy, n: usize) -> f64 {
    let from = wire.reads();
    eventually("the next request", 60, || wire.reads() > from).await;
    let (from, t) = (wire.reads(), Instant::now());
    eventually("the requests after it", 60, || wire.reads() >= from + n).await;
    t.elapsed().as_secs_f64() / (wire.reads() - from) as f64
}

/// Waits until the device is asked every `lo` to `hi` seconds.
async fn settles(what: &str, wire: &CountingProxy, n: usize, lo: f64, hi: f64) {
    let limit = Instant::now() + Duration::from_secs(90);
    loop {
        let now = pace(wire, n).await;
        if (lo..hi).contains(&now) {
            return;
        }
        assert!(Instant::now() < limit, "{what}: every {now:.2} s");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_follows_the_faster_of_two_clients_and_goes_back_to_scan_ms() {
    let slave = ModbusSlave::start().await.unwrap();
    let wire = CountingProxy::start(slave.addr()).await.unwrap();
    let opcua = free_port();
    let mut node =
        Node::prepare("scan-client", project(vec![device("PLC", wire.addr().port(), "client", 3000, 250)]), false);
    node.add_yaml(&format!(
        "opcua_server:\n  enabled: true\n  endpoint: opc.tcp://127.0.0.1:{opcua}/opentag\n  anonymous: true\n  update_ms: 50\n  min_sampling_interval_ms: 50\n"
    ));
    node.start();
    let ((slow, _h1), (fast, _h2)) = (connect_when_ready(opcua).await, connect_when_ready(opcua).await);
    settles("nobody watches", &wire, 2, 2.5, 4.0).await;
    watch(&slow, 1000.0).await;
    settles("one client at 1 s", &wire, 4, 0.8, 1.5).await;
    // the second asks for less than the device may be asked
    watch(&fast, 50.0).await;
    settles("the faster client", &wire, 8, 0.2, 0.6).await;
    let (from, t) = (wire.reads(), Instant::now());
    eventually("a longer look", 60, || wire.reads() >= from + 20).await;
    let (reads, secs) = ((wire.reads() - from) as f64, t.elapsed().as_secs_f64());
    assert!(reads <= secs / 0.25 + 2.0, "{reads} requests in {secs:.2} s is faster than min_scan_ms");
    assert_eq!(status(&node, "PLC")["scan_mode"], "client");

    fast.disconnect().await.unwrap();
    settles("the slower client alone", &wire, 4, 0.8, 1.5).await;
    slow.disconnect().await.unwrap();
    settles("nobody watches any more", &wire, 2, 2.5, 4.0).await;
    node.stop();
}
