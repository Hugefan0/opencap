//! The Modbus TCP server (north) inside a real `opencap-engine run` and what the node says about it (D-610): a simulator device
//! feeds the tag store, a client (raw frames) reads it and tries to write; the status route, the summary of the north servers,
//! `/health` and `/metrics` show that the server listens, how many points it serves, the connection, the requests answered
//! and refused and the write that was refused on its own. A server whose port is taken says why, and runs once the port is free.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod common;
use common::{free_port, Node};

fn project() -> Value {
    json!({"version": 2, "revision": 1, "name": "modbus-server-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 100, "min_scan_ms": 100,
        "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"},
                 {"name": "L", "address": "CONST(12.5)", "dtype": "float32"}]}]}]})
}

fn node(name: &str, port: u16) -> Node {
    let n = Node::prepare(name, project(), false);
    let yaml = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&yaml).unwrap();
    std::fs::write(
        yaml,
        format!(
            "{text}modbus_server:\n  enabled: true\n  bind: 127.0.0.1\n  port: {port}\n  max_connections: 4\n  map:\n    - {{tag: Sim.S1.L, table: holding, address: 0, type: float32}}\n    - {{tag: Sim.S1.N, table: holding, address: 2, type: int32}}\n    - {{tag: Sim.S1.Gone, table: holding, address: 10, type: uint16}}\n"
        ),
    )
    .unwrap();
    n
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !ok() {
        assert!(t0.elapsed() < Duration::from_secs(45), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn status(n: &Node) -> Value {
    n.http("GET", "/api/v1/modbus-server/status", "vera", None).1
}

fn raw_get(n: &Node, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", n.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer t-vera\r\n\r\n").unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    raw
}

/// One request on an open connection: the PDU in, the response PDU out.
fn ask(s: &mut TcpStream, tid: u16, pdu: &[u8]) -> Vec<u8> {
    let mut f = Vec::new();
    f.extend(tid.to_be_bytes());
    f.extend([0, 0]);
    f.extend(((pdu.len() + 1) as u16).to_be_bytes());
    f.push(1);
    f.extend(pdu);
    s.write_all(&f).unwrap();
    let mut head = [0u8; 7];
    s.read_exact(&mut head).unwrap();
    assert_eq!(&head[..2], &tid.to_be_bytes());
    let mut body = vec![0u8; u16::from_be_bytes([head[4], head[5]]) as usize - 1];
    s.read_exact(&mut body).unwrap();
    body
}

fn connect(port: u16) -> TcpStream {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => {
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                return s;
            }
            Err(e) => {
                assert!(Instant::now() < until, "no Modbus server on {port}: {e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

#[test]
fn the_status_the_summary_health_and_metrics_say_what_the_server_did() {
    let port = free_port();
    let mut n = node("modbus-srv", port);
    n.start();
    wait_for("the server to listen", || status(&n)["running"] == true);
    let st = status(&n);
    assert_eq!(st["listen"], format!("127.0.0.1:{port}"));
    assert_eq!((st["points"]["mapped"].clone(), st["points"]["unresolved"].clone()), (json!(2), json!(1)));
    assert_eq!(
        st["points"]["unresolved_list"][0],
        json!({"tag": "Sim.S1.Gone", "reason": "device Sim.S1 has no tag Gone"})
    );
    assert_eq!(st["connections"]["current"], 0);

    // traffic: a read of the float (answered), a write (refused as a command), a read of an address nothing maps (refused)
    let mut c = connect(port);
    assert_eq!(ask(&mut c, 1, &[3, 0, 0, 0, 2]), [3, 4, 0x41, 0x48, 0, 0], "12.5 from the tag store");
    assert_eq!(ask(&mut c, 2, &[6, 0, 0, 0, 9]), [0x86, 1], "a write is exception 01");
    assert_eq!(ask(&mut c, 3, &[3, 1, 0xF4, 0, 1]), [0x83, 2], "nothing at address 500");
    wait_for("three requests", || {
        let r = &status(&n)["requests"];
        r["answered"].as_u64().unwrap_or(0) + r["refused"].as_u64().unwrap_or(0) == 3
    });
    let st = status(&n);
    assert_eq!(st["requests"], json!({"answered": 1, "refused": 2, "refused_commands": 1}));
    assert_eq!(st["exceptions"]["by_code"][0], json!({"code": 1, "name": "illegal function", "count": 1}));
    assert_eq!(st["connections"]["current"], 1);
    let conn = &st["connections"]["listed"][0];
    assert!(conn["peer"].as_str().unwrap().starts_with("127.0.0.1:"), "{conn}");
    assert_eq!((conn["requests"].clone(), conn["refused_commands"].clone()), (json!(3), json!(1)));
    assert_eq!(conn["bytes_in"], 12 + 12 + 12, "the three requests as they were sent");
    assert_eq!(conn["bytes_out"], 13 + 9 + 9);

    // the summary of the north servers: the OPC UA server is off, the Modbus server is up with its client
    let (code, list) = n.http("GET", "/api/v1/north-servers", "vera", None);
    assert_eq!(code, 200, "{list}");
    let items = list["items"].as_array().unwrap();
    assert_eq!(
        items.iter().map(|i| i["name"].as_str().unwrap()).collect::<Vec<_>>(),
        ["opcua", "modbus", "iec104", "dnp3"]
    );
    let modbus = &items[1];
    assert_eq!(
        (modbus["enabled"].clone(), modbus["running"].clone(), modbus["port"].clone()),
        (json!(true), json!(true), json!(port))
    );
    assert_eq!((modbus["connections"].clone(), modbus["points"].clone()), (json!(1), json!(2)));
    assert_eq!(
        (items[0]["enabled"].clone(), items[2]["enabled"].clone(), items[3]["enabled"].clone()),
        (json!(false), json!(false), json!(false))
    );
    assert_eq!(items[2]["port"], 2404, "a server that is off shows its configured port");

    // /health has the summary and /metrics the series, named like the OPC UA ones
    let (_, health) = n.try_http("GET", "/health", None, &[], None).unwrap();
    assert_eq!(health["north_servers"]["modbus"], json!({"enabled": true, "running": true, "connections": 1}));
    assert_eq!(health["north_servers"]["dnp3"], json!({"enabled": false, "running": false, "connections": 0}));
    let metrics = raw_get(&n, "/metrics");
    for series in [
        "modbus_server_connections 1",
        "modbus_server_points 2",
        "modbus_server_running 1",
        "modbus_server_requests_total{result=\"answered\"} 1",
        "modbus_server_requests_total{result=\"refused\"} 2",
        "modbus_server_refused_commands_total 1",
        "iec104_server_connections 0",
        "dnp3_server_connections 0",
    ] {
        assert!(metrics.contains(series), "{series} in /metrics:\n{metrics}");
    }

    // the client leaves: the connection is gone from the list and the gauge, the counters stay
    drop(c);
    wait_for("the connection to go", || status(&n)["connections"]["current"] == 0);
    let st = status(&n);
    assert_eq!(st["connections"]["listed"].as_array().unwrap().len(), 0);
    assert_eq!((st["connections"]["total"].clone(), st["requests"]["answered"].clone()), (json!(1), json!(1)));
    assert!(raw_get(&n, "/metrics").contains("modbus_server_connections 0"));

    // any role reads it; nobody writes it; no token is a 401
    for who in ["ada", "olga", "vera"] {
        assert_eq!(n.http("GET", "/api/v1/modbus-server/status", who, None).0, 200);
    }
    assert_eq!(n.try_http("GET", "/api/v1/modbus-server/status", None, &[], None).unwrap().0, 401);
    assert_eq!(n.http("PUT", "/api/v1/modbus-server/status", "ada", Some(&json!({}))).0, 405);
    n.stop();
}

#[test]
fn a_server_whose_port_is_taken_says_why_and_runs_when_the_port_is_free() {
    // the port is taken by this test until it lets go
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut n = node("modbus-busy", port);
    n.start();
    wait_for("the error", || status(&n)["last_error"].is_string());
    let st = status(&n);
    assert_eq!((st["enabled"].clone(), st["running"].clone()), (json!(true), json!(false)));
    let why = st["last_error"].as_str().unwrap();
    assert!(
        why.contains(&format!("127.0.0.1:{port}"))
            && (why.to_lowercase().contains("in use") || why.to_lowercase().contains("only one usage")),
        "{why}"
    );
    assert!(st["last_error_at"].is_string());
    // the same on the summary and on /health (the node says the server failed)
    let (_, list) = n.http("GET", "/api/v1/north-servers", "vera", None);
    assert_eq!(list["items"][1]["running"], false);
    assert!(list["items"][1]["last_error"].as_str().unwrap().contains(&format!("127.0.0.1:{port}")), "{list}");
    let (_, health) = n.try_http("GET", "/health", None, &[], None).unwrap();
    assert_eq!(health["north_servers"]["modbus"]["running"], false);
    assert!(raw_get(&n, "/metrics").contains("modbus_server_running 0"));

    // the port is freed: the supervisor starts the server again and the error is gone
    drop(taken);
    wait_for("the server to listen", || status(&n)["running"] == true);
    let st = status(&n);
    assert!(st["last_error"].is_null(), "a server that listens has no start error: {st}");
    let mut c = connect(port);
    assert_eq!(ask(&mut c, 1, &[3, 0, 0, 0, 2]), [3, 4, 0x41, 0x48, 0, 0]);
    n.stop();
}

#[test]
fn a_server_that_is_off_has_a_status_with_its_settings_and_zeros() {
    let n = Node::prepare("modbus-off", project(), false);
    let mut n = n;
    n.start();
    let st = status(&n);
    assert_eq!(
        (st["enabled"].clone(), st["running"].clone(), st["port"].clone()),
        (json!(false), json!(false), json!(5020))
    );
    assert_eq!(st["requests"], json!({"answered": 0, "refused": 0, "refused_commands": 0}));
    assert!(st["last_error"].is_null());
    n.stop();
}
