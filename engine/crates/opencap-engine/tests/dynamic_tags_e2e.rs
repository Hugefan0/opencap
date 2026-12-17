//! Dynamic tags end to end (TAG-13, D-650, #118): a real `opencap-engine run`, a Modbus TCP slave behind a counting proxy and the
//! simulator, and an OPC UA client (the async-opcua client stack) that reads `ns=2;s=Channel.Device.<address>[@type]`, a NodeId the
//! project does not hold.
//!
//! - the value the client gets is the register of the slave, and the tag is the device's own `dynamic_tags` setting at work
//!   (`max`, `idle_s`);
//! - the tag is runtime only: `project.json` has the same SHA-256 after use and after a reload, `/dynamic-tags` lists the tag and
//!   `/values` does not;
//! - a device that has the feature off is not asked anything: zero requests reach its slave however often a client asks;
//! - a dynamic tag is never written: a write request for its key is refused as an unknown tag.

#![cfg(unix)]

use std::time::{Duration, Instant};

use opcua::client::{ClientBuilder, IdentityToken, Session};
use opcua::types::{AttributeId, MessageSecurityMode, NodeId, ReadValueId, StatusCode, TimestampsToReturn, Variant};
use opencap_testkit::{CountingProxy, ModbusSlave};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

mod common;
use common::{free_port, Node};

const PLC1: &str = "Plant/PLC1";
const PLC2: &str = "Plant/PLC2";

fn project(port1: u16, port2: u16) -> Value {
    json!({"version": 2, "revision": 1, "name": "dynamic-e2e", "title": "Dynamic tags", "channels": [
        {"name": "Plant", "devices": [
            {"id": PLC1, "channel": "Plant", "name": "PLC1", "driver": "modbus_tcp", "host": "127.0.0.1", "port": port1,
             "scan_ms": 200, "min_scan_ms": 100, "timeout_ms": 500, "retries": 0, "params": {},
             "writes": {"enabled": true, "identity": "none"},
             "dynamic_tags": {"enabled": true, "max": 3, "idle_s": 5},
             "tags": [{"name": "STATUS", "address": "400040", "dtype": "uint16"}]},
            // the feature is off, and the only tag is disabled: this device is never asked anything
            {"id": PLC2, "channel": "Plant", "name": "PLC2", "driver": "modbus_tcp", "host": "127.0.0.1", "port": port2,
             "scan_ms": 200, "min_scan_ms": 100, "timeout_ms": 500, "retries": 0, "params": {},
             "tags": [{"name": "OFFLINE", "address": "400001", "dtype": "uint16", "enabled": false}]}]},
        {"name": "Sim", "devices": [
            {"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator", "host": "sim", "port": 0,
             "scan_ms": 200, "min_scan_ms": 100, "params": {},
             "dynamic_tags": {"enabled": true, "max": 5, "idle_s": 5},
             "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"}]}]}]})
}

fn sha(node: &Node) -> String {
    let bytes = std::fs::read(node.dir.join("cfg/project.json")).unwrap();
    format!("{:x}", Sha256::digest(bytes))
}

async fn connect(port: u16) -> (std::sync::Arc<Session>, tokio::task::JoinHandle<StatusCode>) {
    let mut client = ClientBuilder::new()
        .application_name("t")
        .application_uri("urn:t")
        .product_uri("urn:t")
        .trust_server_certs(true)
        .create_sample_keypair(false)
        .session_retry_limit(0)
        .client()
        .unwrap();
    let url = format!("opc.tcp://127.0.0.1:{port}/opencap");
    let (session, event_loop) = client
        .connect_to_matching_endpoint((url.as_str(), "None", MessageSecurityMode::None), IdentityToken::Anonymous)
        .await
        .expect("connect");
    let handle = event_loop.spawn();
    assert!(tokio::time::timeout(Duration::from_secs(10), session.wait_for_connection()).await.unwrap());
    (session, handle)
}

async fn read(s: &Session, node: &str) -> (StatusCode, Option<Variant>) {
    let rv = ReadValueId {
        node_id: NodeId::new(2, node.to_string()),
        attribute_id: AttributeId::Value as u32,
        ..Default::default()
    };
    let dv = s.read(&[rv], TimestampsToReturn::Both, 0.0).await.unwrap().remove(0);
    (dv.status(), dv.value)
}

fn path(device: &str, suffix: &str) -> String {
    format!("/api/v1/devices/{}/{suffix}", device.replace('/', "%2F"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_reads_a_register_nobody_configured_and_the_project_stays_what_it_was() {
    let (slave1, slave2) = (ModbusSlave::start().await.unwrap(), ModbusSlave::start().await.unwrap());
    slave1.set_holding(4, 1234); // 400005
    slave1.set_holding(5, 77); // 400006
    slave1.set_holding(39, 1); // STATUS
    let proxy1 = CountingProxy::start(slave1.addr()).await.unwrap();
    let proxy2 = CountingProxy::start(slave2.addr()).await.unwrap();
    let opcua = free_port();
    let mut node = Node::prepare("dynamic", project(proxy1.addr().port(), proxy2.addr().port()), true);
    {
        let yaml = node.dir.join("cfg/node.yaml");
        let mut text = std::fs::read_to_string(&yaml).unwrap();
        text.push_str(&format!(
            "opcua_server:\n  enabled: true\n  endpoint: opc.tcp://127.0.0.1:{opcua}/opencap\n  anonymous: true\n  dynamic_tags_anonymous: true\n  update_ms: 50\n"
        ));
        std::fs::write(&yaml, text).unwrap();
    }
    node.start();
    let t0 = Instant::now();
    while node.value(PLC1, "STATUS") != json!(1) {
        assert!(t0.elapsed() < Duration::from_secs(20), "the device was not read");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let before = sha(&node);
    let reads_before = proxy1.reads();

    let (s, _h) = connect(opcua).await;
    // the value is the register of the slave, in the type the address implies, and in another spelling of it
    let (status, value) = read(&s, "Plant.PLC1.400005").await;
    assert_eq!((status, value), (StatusCode::Good, Some(Variant::UInt16(1234))));
    let (status, value) = read(&s, "Plant.PLC1.400006@Short").await;
    assert_eq!((status, value), (StatusCode::Good, Some(Variant::Int16(77))));
    // the simulator serves a dynamic tag too (its default type is float64)
    let (status, value) = read(&s, "Sim.S1.CONST(42)").await;
    assert_eq!((status, value), (StatusCode::Good, Some(Variant::Double(42.0))));
    // an address the driver refuses, and one the device cannot name at all
    assert_eq!(read(&s, "Plant.PLC1.nonsense").await.0, StatusCode::BadNodeIdInvalid);
    assert_eq!(read(&s, "Plant.PLC1.500001").await.0, StatusCode::BadNodeIdInvalid);
    // the cap of the device is 3: the third tag is the last
    assert_eq!(read(&s, "Plant.PLC1.400007").await.0, StatusCode::Good);
    assert_eq!(read(&s, "Plant.PLC1.400008").await.0, StatusCode::BadResourceUnavailable);

    // the tags are on the wire only because a client holds them: the device was asked for them
    assert!(proxy1.reads() > reads_before);
    // `/dynamic-tags` lists them with their values; `/values` does not know them
    let (code, body) = node.http("GET", &path(PLC1, "dynamic-tags"), "vera", None);
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        (body["enabled"].clone(), body["max"].clone(), body["count"].clone()),
        (json!(true), json!(3), json!(3))
    );
    let items = body["items"].as_array().unwrap();
    let tag = items.iter().find(|t| t["key"] == "400005@uint16").expect("the tag is listed");
    assert_eq!(
        (tag["address"].clone(), tag["dtype"].clone(), tag["value"].clone()),
        (json!("400005"), json!("uint16"), json!(1234))
    );
    assert_eq!(tag["quality"], "good");
    let (_, values) = node.http("GET", &path(PLC1, "values"), "vera", None);
    assert_eq!(values.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["STATUS"], "{values}");
    // a device with the feature off has no such list
    assert_eq!(node.http("GET", &path(PLC2, "dynamic-tags"), "vera", None).0, 404);
    // the status of the server counts them
    let (_, status) = node.http("GET", "/api/v1/opcua-server/status", "vera", None);
    assert!(status["dynamic_tags"]["current"].as_u64().unwrap() >= 4, "{status}");
    assert!(status["dynamic_tags"]["refused"]["cap"].as_u64().unwrap() >= 1, "{status}");

    // a dynamic tag cannot be written: the write path knows the tags of the project only
    for key in ["400005@uint16", "400005"] {
        let (code, body) = node.request("olga", &format!("dyn-{key}"), PLC1, key, json!(5));
        assert_eq!((code, body["reason"].clone()), (404, json!("write.unknown_tag")), "{key}: {body}");
    }
    assert_eq!(slave1.holding(4), 1234, "nothing was written");
    assert!(proxy1.non_read_frames().is_empty(), "no write frame reached the device: {:?}", proxy1.non_read_frames());

    // a device that has the feature off is asked nothing, however often a client asks
    for _ in 0..3 {
        assert_eq!(read(&s, "Plant.PLC2.400001").await.0, StatusCode::BadNodeIdUnknown);
        assert_eq!(read(&s, "Plant.PLC2.400001@Word").await.0, StatusCode::BadNodeIdUnknown);
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(proxy2.frames().is_empty(), "the device with the feature off saw {} requests", proxy2.frames().len());
    assert!(slave2.requests().is_empty());

    // the project file is what it was, before and after a reload (one that changes nothing leaves the server and its tags alone)
    assert_eq!(sha(&node), before, "using dynamic tags changed project.json");
    assert_eq!(node.http("POST", "/api/v1/reload", "ada", None).0, 200);
    assert_eq!(sha(&node), before, "a reload changed project.json");

    // a tag nobody holds is dropped after idle_s (5 s here): the device is not read for it any more
    let (_, body) = node.http("GET", &path(PLC1, "dynamic-tags"), "vera", None);
    assert!(body["count"].as_u64().unwrap() <= 3, "{body}");
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let (_, body) = node.http("GET", &path(PLC1, "dynamic-tags"), "vera", None);
        if body["count"] == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "the idle tags were not dropped: {body}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (_, values) = node.http("GET", &path(PLC1, "values"), "vera", None);
    assert_eq!(values.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["STATUS"]);
    assert_eq!(sha(&node), before);
    let _ = s.disconnect().await;
    node.stop();
}
