//! RFC 0003 phase R4: the OPC UA server of a pair. Both nodes serve; a client that follows the **ServiceLevel** (200 on the
//! active node, 100 on a standby) finds the right one at any time. Two real `opencap-engine run` processes, one OPC UA
//! client (the async-opcua client stack) reading `Server/ServiceLevel` and a tag from each endpoint.

#![cfg(unix)]

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use opcua::client::{ClientBuilder, IdentityToken};
use opcua::types::{AttributeId, MessageSecurityMode, NodeId, ReadValueId, StatusCode, TimestampsToReturn, Variant};
use serde_json::{json, Value};

mod common;
use common::Node;

const SECRET: &str = "pair-secret-for-tests";

fn free_udp() -> u16 {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn free_tcp() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn project() -> Value {
    json!({"version": 2, "revision": 1, "name": "pair-opcua-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 100, "min_scan_ms": 100,
        "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"}]}]}]})
}

fn node(name: &str, primary: bool, mine: u16, theirs: u16, opcua: u16) -> Node {
    let mut n = Node::prepare(name, project(), false);
    let yaml = n.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "redundancy:\n  enabled: true\n  pair: plant-a\n  priority: {}\n  peer: 127.0.0.1:{theirs}\n  listen: 127.0.0.1:{mine}\n  secret_env: PAIR_SECRET\n  heartbeat_ms: 200\n  takeover_ms: 1000\n  witness: {{kind: none, i_accept_split_brain: true}}\nopcua_server:\n  enabled: true\n  endpoint: opc.tcp://127.0.0.1:{opcua}/opencap\n  anonymous: true\n  update_ms: 50\n",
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

/// `(ServiceLevel, status of the tag Sim.S1.N)` as one OPC UA session on `port` reads them; `None` when it cannot connect.
async fn read(port: u16) -> Option<(u8, StatusCode)> {
    let mut client = ClientBuilder::new()
        .application_name("t")
        .application_uri("urn:t")
        .product_uri("urn:t")
        .trust_server_certs(true)
        .create_sample_keypair(false)
        .session_retry_limit(0)
        .client()
        .ok()?;
    let url = format!("opc.tcp://127.0.0.1:{port}/opencap");
    let (session, event_loop) = client
        .connect_to_matching_endpoint((url.as_str(), "None", MessageSecurityMode::None), IdentityToken::Anonymous)
        .await
        .ok()?;
    let handle = event_loop.spawn();
    tokio::time::timeout(Duration::from_secs(10), session.wait_for_connection()).await.ok()?;
    let rv = |id: NodeId| ReadValueId { node_id: id, attribute_id: AttributeId::Value as u32, ..Default::default() };
    let r = session
        .read(&[rv(NodeId::new(0, 2267u32)), rv(NodeId::new(2, "Sim.S1.N"))], TimestampsToReturn::Neither, 0.0)
        .await
        .ok()?;
    let level = match r[0].value {
        Some(Variant::Byte(b)) => b,
        _ => return None,
    };
    let tag = r[1].status.unwrap_or(StatusCode::Good);
    let _ = session.disconnect().await;
    handle.abort();
    Some((level, tag))
}

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out after {secs} s waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn both_nodes_serve_and_the_service_level_says_which_one_is_active() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (pa, pb, oa, ob) = (free_udp(), free_udp(), free_tcp(), free_tcp());
    let mut a = node("ua-a", true, pa, pb, oa);
    let mut b = node("ua-b", false, pb, pa, ob);
    a.start();
    b.start();
    until("a active, b standby", 30, || (role(&a), role(&b)) == ("active".into(), "standby".into()));

    // the active node says 200 and has live values; the standby is reachable, says 100 and has none
    until("the service levels", 20, || {
        rt.block_on(async { (read(oa).await.map(|r| r.0), read(ob).await.map(|r| r.0)) }) == (Some(200), Some(100))
    });
    let (la, ta) = rt.block_on(read(oa)).unwrap();
    let (lb, tb) = rt.block_on(read(ob)).unwrap();
    assert_eq!((la, lb), (200, 100));
    assert_eq!(ta, StatusCode::Good, "the active node's tag is good");
    assert_ne!(tb, StatusCode::Good, "the standby has no live value ({tb})");

    // the active node dies: the standby's ServiceLevel rises and its values turn good: a client that follows the
    // ServiceLevel moves over without having to start anything
    a.stop();
    until("b to be the 200 server with a good tag", 30, || {
        rt.block_on(read(ob)).is_some_and(|(l, t)| l == 200 && t == StatusCode::Good)
    });
    assert!(rt.block_on(read(oa)).is_none(), "the dead node serves nothing");

    // the old active returns: it serves at once, at the standby's level, and no restart of b was needed
    a.start();
    until("a to serve as the standby", 30, || rt.block_on(read(oa)).is_some_and(|(l, _)| l == 100));
    assert_eq!(rt.block_on(read(ob)).unwrap().0, 200);
}
