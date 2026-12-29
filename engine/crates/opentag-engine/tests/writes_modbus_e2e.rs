//! The write path on the wire (RFC 0002 phase 1, step 5): a real `opentag-engine run` polls a Modbus TCP slave through a
//! counting proxy, and writes go through the REST routes. The proxy counts every request by function code, so
//! "zero write frames" is measured on the wire: with any single layer off, `non_read_frames()` stays empty; with all of
//! them on, exactly the granted frames appear. Loopback only. Left out of a build without the
//! feature `writes`, which is on by default (D-420).
#![cfg(feature = "writes")]

use std::time::{Duration, Instant};

use opentag_testkit::wait::eventually;
use opentag_testkit::{CountingProxy, ModbusSlave, SlaveBehaviour};
use serde_json::{json, Value};

mod common;
use common::Node;

const DEV: &str = "Plant/PLC1";

/// What a case may change in the project before the engine starts.
#[derive(Clone)]
struct Setup {
    node_writes: bool,
    kill_file: bool,
    device_writes: bool,
    /// the tag that has no grant at all
    no_grant: Option<&'static str>,
    /// a tag whose grant lists only `admin`
    admin_only: Option<&'static str>,
}

impl Setup {
    fn all_on() -> Self {
        Setup { node_writes: true, kill_file: false, device_writes: true, no_grant: None, admin_only: None }
    }
}

fn project(port: u16, s: &Setup) -> Value {
    let grant = |tag: &str, extra: Value| -> Value {
        if s.no_grant == Some(tag) {
            return Value::Null;
        }
        let roles = if s.admin_only == Some(tag) { json!(["admin"]) } else { json!(["operator", "admin"]) };
        let mut g = json!({"roles": roles, "interfaces": ["rest"], "confirm": "none"});
        for (k, v) in extra.as_object().unwrap() {
            g[k] = v.clone();
        }
        g
    };
    let tag = |name: &str, address: &str, dtype: &str, extra: Value, g: Value| -> Value {
        let mut t = json!({"name": name, "address": address, "dtype": dtype});
        for (k, v) in extra.as_object().unwrap() {
            t[k] = v.clone();
        }
        if !g.is_null() {
            t["write"] = g;
        }
        t
    };
    let tags = vec![
        tag("STATUS", "400040", "uint16", json!({}), Value::Null),
        tag(
            "SP_INT",
            "400001",
            "int16",
            json!({}),
            grant("SP_INT", json!({"min": 0, "max": 1000, "max_step": 2000, "interlocks": ["STATUS == 1"]})),
        ),
        tag(
            "SP_FLOAT",
            "400010",
            "float32",
            json!({}),
            grant("SP_FLOAT", json!({"min": -100, "max": 100, "max_step": 500})),
        ),
        tag(
            "SP_SCALED",
            "400020",
            "uint16",
            json!({"scale": {"type": "linear", "raw_lo": 0, "raw_hi": 1000, "eng_lo": 0, "eng_hi": 100}}),
            grant("SP_SCALED", json!({"min": 0, "max": 100, "max_step": 100})),
        ),
        tag("RUN_CMD", "000005", "bool", json!({}), grant("RUN_CMD", json!({"confirm": "single"}))),
        tag("BIT_IN_WORD", "400030.3", "bool", json!({}), grant("BIT_IN_WORD", json!({}))),
        tag("DISCRETE", "100001", "bool", json!({}), grant("DISCRETE", json!({}))),
        // the full flow: a second person must approve; a maintenance window must be open
        tag(
            "TWO_P",
            "400050",
            "uint16",
            json!({}),
            grant("TWO_P", json!({"min": 0, "max": 1000, "max_step": 2000, "confirm": "two_person"})),
        ),
        tag(
            "MAINT",
            "400060",
            "uint16",
            json!({}),
            grant("MAINT", json!({"min": 0, "max": 1000, "max_step": 2000, "maintenance_only": true})),
        ),
    ];
    json!({"version": 2, "revision": 1, "name": "modbus-e2e", "title": "Modbus writes", "channels": [{"name": "Plant", "devices": [
        {"id": DEV, "channel": "Plant", "name": "PLC1", "driver": "modbus_tcp", "host": "127.0.0.1", "port": port,
         "scan_ms": 1000, "min_scan_ms": 100, "timeout_ms": 500, "retries": 0,
         "publish": {"sub_device_id": "PLC1"}, "params": {},
         "writes": {"enabled": s.device_writes, "identity": "none"},
         "tags": tags}]}]})
}

struct Rig {
    slave: ModbusSlave,
    proxy: CountingProxy,
    node: Node,
}

async fn rig(name: &str, s: Setup) -> Rig {
    let slave = ModbusSlave::start().await.unwrap();
    slave.set_holding(0, 100);
    slave.set_holding(39, 1); // STATUS = 1
    let proxy = CountingProxy::start(slave.addr()).await.unwrap();
    let node = Node::prepare(name, project(proxy.addr().port(), &s), s.node_writes);
    if s.kill_file {
        std::fs::write(node.dir.join("cfg/writes.disabled"), "test").unwrap();
    }
    let mut node = node;
    node.start();
    let t0 = Instant::now();
    // wait for a good read of a tag through the proxy
    while node.value(DEV, "SP_INT") != json!(100) {
        assert!(t0.elapsed() < Duration::from_secs(20), "the device was not read");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Rig { slave, proxy, node }
}

/// A write request whose reply is not needed beyond status and reason.
fn ask(r: &Rig, who: &str, tag: &str, value: Value) -> (u16, Value) {
    static KEY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let k = KEY.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    r.node.request(who, &format!("m{k}"), DEV, tag, value)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_layer_alone_keeps_write_frames_off_the_wire() {
    let cases: Vec<(&str, Setup, &str, &str, Value, u16, &str)> = vec![
        (
            "node",
            Setup { node_writes: false, ..Setup::all_on() },
            "olga",
            "SP_INT",
            json!(500),
            403,
            "write.node_disabled",
        ),
        ("kill", Setup { kill_file: true, ..Setup::all_on() }, "olga", "SP_INT", json!(500), 403, "write.killswitch"),
        (
            "device",
            Setup { device_writes: false, ..Setup::all_on() },
            "olga",
            "SP_INT",
            json!(500),
            403,
            "write.device_disabled",
        ),
        (
            "grant",
            Setup { no_grant: Some("SP_INT"), ..Setup::all_on() },
            "olga",
            "SP_INT",
            json!(500),
            403,
            "write.no_grant",
        ),
        (
            "role",
            Setup { admin_only: Some("SP_INT"), ..Setup::all_on() },
            "olga",
            "SP_INT",
            json!(500),
            403,
            "write.role",
        ),
        ("viewer", Setup::all_on(), "vera", "SP_INT", json!(500), 403, ""),
        ("type", Setup::all_on(), "olga", "SP_INT", json!("500"), 422, "write.type"),
        ("range", Setup::all_on(), "olga", "SP_INT", json!(1001), 422, "write.range"),
        ("scaled range", Setup::all_on(), "olga", "SP_SCALED", json!(100.5), 422, "write.range"),
        ("bit in a word", Setup::all_on(), "olga", "BIT_IN_WORD", json!(true), 422, "write.bit_in_word"),
        ("discrete input", Setup::all_on(), "olga", "DISCRETE", json!(true), 422, "write.bit_in_word"),
    ];
    for (name, setup, who, tag, value, status, reason) in cases {
        let r = rig(&format!("mb-{}", name.replace(' ', "-")), setup).await;
        let (code, body) = ask(&r, who, tag, value);
        assert_eq!(code, status, "{name}: {body}");
        if !reason.is_empty() {
            assert_eq!(body["reason"], reason, "{name}: {body}");
        }
        assert!(r.proxy.reads() > 0, "{name}: the engine is polling through the proxy");
        assert!(r.proxy.non_read_frames().is_empty(), "{name}: write frames went out: {:?}", r.proxy.non_read_frames());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interlock_that_is_false_keeps_the_frame_off_the_wire() {
    let r = rig("mb-interlock", Setup::all_on()).await;
    r.slave.set_holding(39, 0); // STATUS != 1
    let t0 = Instant::now();
    while r.node.value(DEV, "STATUS") != json!(0) {
        assert!(t0.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (code, body) = ask(&r, "olga", "SP_INT", json!(500));
    assert_eq!((code, body["reason"].clone()), (422, json!("write.interlock")), "{body}");
    assert!(r.proxy.non_read_frames().is_empty());
    // and it goes through once it holds
    r.slave.set_holding(39, 1);
    while r.node.value(DEV, "STATUS") != json!(1) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(ask(&r, "olga", "SP_INT", json!(500)).0, 200);
    assert_eq!(r.proxy.non_read_frames(), [6]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_every_layer_on_exactly_the_granted_frames_appear() {
    let r = rig("mb-all-on", Setup::all_on()).await;
    assert!(r.proxy.non_read_frames().is_empty(), "polling alone sends no write");

    // FC06 for an int16
    let (code, body) = ask(&r, "olga", "SP_INT", json!(500));
    assert_eq!((code, body["state"].clone()), (200, json!("written")), "{body}");
    assert_eq!(body["result"]["wire_status"], "FC06 ok");
    assert_eq!(body["result"]["read_back"]["matches"], json!(true));
    assert_eq!(r.slave.holding(0), 500);
    assert_eq!(r.node.value(DEV, "SP_INT"), json!(500), "the poll reads back what was written");
    assert_eq!(r.proxy.non_read_frames(), [6]);

    // FC16 for a float32, two registers (first word low)
    let (code, body) = ask(&r, "olga", "SP_FLOAT", json!(1.5));
    assert_eq!((code, body["state"].clone()), (200, json!("written")), "{body}");
    assert_eq!((r.slave.holding(9), r.slave.holding(10)), (0x0000, 0x3FC0));
    assert_eq!(r.proxy.non_read_frames(), [6, 16]);

    // inverse scaling: 25.0 engineering units is raw 250
    let (code, body) = ask(&r, "olga", "SP_SCALED", json!(25.0));
    assert_eq!((code, body["state"].clone()), (200, json!("written")), "{body}");
    assert_eq!(r.slave.holding(19), 250);
    assert_eq!(r.proxy.non_read_frames(), [6, 16, 6]);

    // FC05 for a coil, with the confirmation step: a preview sends nothing
    let (code, p) = ask(&r, "olga", "RUN_CMD", json!(true));
    assert_eq!((code, p["state"].clone()), (200, json!("previewed")), "{p}");
    assert_eq!(r.proxy.non_read_frames(), [6, 16, 6], "a preview is not a write");
    let (id, token) = (p["request_id"].as_str().unwrap().to_string(), p["token"].as_str().unwrap().to_string());
    let (code, done) = r.node.http(
        "POST",
        &format!("/api/v1/writes/{id}/confirm"),
        "olga",
        Some(&json!({"token": token, "value": true})),
    );
    assert_eq!((code, done["state"].clone()), (200, json!("written")), "{done}");
    assert!(r.slave.coil(4));
    assert_eq!(r.proxy.non_read_frames(), [6, 16, 6, 5]);

    // what the grant lists but the driver cannot write stays off the wire
    assert_eq!(ask(&r, "olga", "BIT_IN_WORD", json!(true)).1["reason"], "write.bit_in_word");
    assert_eq!(ask(&r, "olga", "DISCRETE", json!(true)).1["reason"], "write.bit_in_word");
    assert_eq!(r.proxy.non_read_frames(), [6, 16, 6, 5], "four writes, four frames");

    // the audit: one request, one sending, one done per write, chained
    assert!(r.node.audit_verify());
    let done: Vec<Value> = r.node.audit_lines().into_iter().filter(|l| l["action"] == "write.done").collect();
    assert_eq!(done.len(), 4);
    assert!(done.iter().all(|l| l["detail"]["outcome"] == "written" && l["who"] == "olga"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejection_and_a_lost_answer_are_one_frame_each_and_never_retried() {
    let r = rig("mb-outcomes", Setup::all_on()).await;
    r.slave.set_behaviour(SlaveBehaviour::RejectWrites(2));
    let (code, body) = ask(&r, "olga", "SP_INT", json!(300));
    assert_eq!((code, body["reason"].clone()), (502, json!("write.device_rejected")), "{body}");
    assert_eq!(r.slave.holding(0), 100, "the slave kept its value");
    assert_eq!(r.proxy.non_read_frames(), [6]);

    // the device took the value and the answer never came: the read-back settles it
    r.slave.set_behaviour(SlaveBehaviour::SwallowWriteReplies);
    let (code, body) = ask(&r, "olga", "SP_INT", json!(400));
    assert_eq!((code, body["state"].clone()), (200, json!("written")), "{body}");
    assert_eq!(body["result"]["wire_status"], "unknown, confirmed by the read-back");
    assert_eq!(r.proxy.non_read_frames(), [6, 6], "one frame per attempt, no retry");
    // so it does when a gateway says that it heard nothing of the device
    r.slave.set_behaviour(SlaveBehaviour::StoreAndAnswerWith(0x0B));
    let (code, body) = ask(&r, "olga", "SP_INT", json!(420));
    assert_eq!((code, body["state"].clone()), (200, json!("written")), "{body}");
    assert_eq!(body["result"]["wire_status"], "unknown, confirmed by the read-back");
    assert!(body["result"]["note"].as_str().unwrap().contains("exception 11"), "{body}");
    // the device never took it: the outcome stays unknown, not failed
    r.slave.set_behaviour(SlaveBehaviour::DiscardWrites);
    let (code, body) = ask(&r, "olga", "SP_INT", json!(450));
    assert_eq!((code, body["state"].clone()), (200, json!("unknown")), "no answer is unknown, not failed: {body}");
    assert_eq!(r.proxy.non_read_frames(), [6, 6, 6, 6], "still one frame per attempt");
    assert_eq!(r.slave.holding(0), 420);
    r.slave.set_behaviour(SlaveBehaviour::Normal);
    let t0 = Instant::now();
    while r.node.value(DEV, "SP_INT") != json!(420) {
        assert!(t0.elapsed() < Duration::from_secs(20), "the poll did not recover");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(r.proxy.non_read_frames(), [6, 6, 6, 6]);
    let lines = r.node.audit_lines();
    let outcomes: Vec<&str> = lines
        .iter()
        .filter(|l| l["action"] == "write.done")
        .map(|l| l["detail"]["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["failed", "written", "written", "unknown"]);
    assert!(r.node.audit_verify());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoami_tells_a_client_whether_to_show_write_controls() {
    let r = rig("mb-whoami", Setup::all_on()).await;
    let w = |who: &str| r.node.http("GET", "/api/v1/whoami", who, None).1["writes"].clone();
    assert_eq!(
        w("olga"),
        json!({"built": true, "enabled": true, "kill_switch": false, "interfaces": ["rest"], "can_write": true, "can_maintain": false})
    );
    assert_eq!(w("ada")["can_maintain"], json!(true));
    assert_eq!(w("vera")["can_write"], json!(false), "a viewer never writes");
    r.node.http("POST", "/api/v1/writes/off", "olga", Some(&json!({"reason": "test"})));
    assert_eq!(w("olga")["kill_switch"], json!(true));
    assert_eq!(w("olga")["can_write"], json!(false));
    // a node that does not enable writes
    let off = rig("mb-whoami-off", Setup { node_writes: false, ..Setup::all_on() }).await;
    let w = off.node.http("GET", "/api/v1/whoami", "ada", None).1["writes"].clone();
    assert_eq!(
        (w["built"].clone(), w["enabled"].clone(), w["can_write"].clone()),
        (json!(true), json!(false), json!(false))
    );
}

/// Over every combination of five layers (the node, the kill switch, the device, the tag's grant, the role): a frame is
/// on the wire **if and only if** all five are on, and then it is exactly one FC06.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_the_wire_a_frame_appears_if_and_only_if_every_layer_is_on() {
    for mask in 0u32..32 {
        let on = |i: u32| mask & (1 << i) != 0;
        let setup = Setup {
            node_writes: on(0),
            kill_file: !on(1),
            device_writes: on(2),
            no_grant: (!on(3)).then_some("SP_INT"),
            admin_only: (!on(4)).then_some("SP_INT"),
        };
        let r = rig(&format!("mb-combo-{mask}"), setup).await;
        let (code, body) = ask(&r, "olga", "SP_INT", json!(500));
        let all_on = mask == 31;
        assert_eq!(code == 200, all_on, "mask {mask:05b}: {code} {body}");
        let want: &[u8] = if all_on { &[6] } else { &[] };
        assert_eq!(r.proxy.non_read_frames(), want, "mask {mask:05b}");
        assert_eq!(r.slave.holding(0) == 500, all_on, "mask {mask:05b}");
    }
}

/// A project v2 whose grants were written by hand, driven to the end on the wire: two-person (the requester cannot approve),
/// a maintenance window (closed, too long, not an operator's, then 8 h), the kill switch that a restart does not undo, and
/// an audit chain that verifies. Every write is one counted frame; everything refused is none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_full_v2_path_two_person_maintenance_kill_switch_and_audit() {
    let mut r = rig("mb-full", Setup::all_on()).await;

    // two-person: pending sends nothing; the requester cannot approve; another principal can
    let (code, p) = ask(&r, "olga", "TWO_P", json!(321));
    assert_eq!((code, p["state"].clone()), (202, json!("pending")), "{p}");
    let id = p["request_id"].as_str().unwrap().to_string();
    assert!(r.proxy.non_read_frames().is_empty(), "a pending request is not on the wire");
    let approve = |r: &Rig, who: &str| r.node.http("POST", &format!("/api/v1/writes/{id}/approve"), who, None);
    assert_eq!(approve(&r, "olga").1["reason"], "write.same_principal");
    assert_eq!(approve(&r, "vera").0, 403, "a viewer cannot approve");
    assert!(r.proxy.non_read_frames().is_empty());
    let (code, done) = approve(&r, "omar");
    assert_eq!(
        (code, done["state"].clone(), done["approver"].clone()),
        (200, json!("written"), json!("omar")),
        "{done}"
    );
    assert_eq!(r.slave.holding(49), 321);
    assert_eq!(r.proxy.non_read_frames(), [6]);

    // maintenance_only: closed, an operator cannot open, 8.5 h is too long, 8 h works, closing shuts it again
    assert_eq!(ask(&r, "ada", "MAINT", json!(5)).1["reason"], "write.maintenance_closed");
    let win = |r: &Rig, who: &str, hours: f64| {
        r.node.http(
            "POST",
            "/api/v1/writes/maintenance",
            who,
            Some(&json!({"device": DEV, "hours": hours, "reason": "e2e"})),
        )
    };
    assert_eq!(win(&r, "olga", 1.0).0, 403);
    assert_eq!(win(&r, "ada", 8.5).0, 422);
    assert_eq!(
        ask(&r, "ada", "MAINT", json!(5)).1["reason"],
        "write.maintenance_closed",
        "a refused window opens nothing"
    );
    assert_eq!(r.proxy.non_read_frames(), [6]);
    assert_eq!(win(&r, "ada", 8.0).0, 200);
    let (code, done) = ask(&r, "olga", "MAINT", json!(5));
    assert_eq!((code, done["state"].clone()), (200, json!("written")), "{done}");
    assert_eq!(r.slave.holding(59), 5);
    assert_eq!(r.proxy.non_read_frames(), [6, 6]);
    let closed = r.node.http("POST", "/api/v1/writes/maintenance/close", "ada", Some(&json!({"device": DEV})));
    assert_eq!(closed.0, 200, "{}", closed.1);
    assert_eq!(ask(&r, "olga", "MAINT", json!(6)).1["reason"], "write.maintenance_closed");

    // the kill switch: an operator pulls it, nothing goes out, a restart does not undo it, only the file does
    assert_eq!(r.node.http("POST", "/api/v1/writes/off", "omar", Some(&json!({"reason": "e2e"}))).0, 200);
    assert_eq!(ask(&r, "olga", "SP_INT", json!(500)).1["reason"], "write.killswitch");
    r.node.stop();
    r.node.start();
    assert_eq!(ask(&r, "olga", "SP_INT", json!(500)).1["reason"], "write.killswitch");
    assert_eq!(ask(&r, "ada", "SP_INT", json!(500)).1["reason"], "write.killswitch", "not even an admin");
    assert_eq!(r.proxy.non_read_frames(), [6, 6], "nothing went out after the kill switch");
    assert_eq!(r.slave.holding(0), 100);
    std::fs::remove_file(r.node.dir.join("cfg/writes.disabled")).unwrap();
    assert_eq!(ask(&r, "olga", "SP_INT", json!(500)).0, 200);
    assert_eq!(r.proxy.non_read_frames(), [6, 6, 6]);

    // the audit chain covers all of it, and names who did what
    assert!(r.node.audit_verify());
    let lines = r.node.audit_lines();
    let has = |a: &str| lines.iter().any(|l| l["action"] == a);
    for a in
        ["write.request", "write.sending", "write.done", "write.refused", "write.maintenance_open", "write.killswitch"]
    {
        assert!(has(a), "no {a} line");
    }
    assert!(lines
        .iter()
        .any(|l| l["action"] == "write.done" && l["who"] == "olga" && l["detail"]["approver"] == "omar"));
}

/// The device goes on over its alternate (DEV-18, D-767). While another PLC answers there no write frame goes out; when it is
/// the pinned one, reached another way, the write does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_path_switch_only_the_pinned_plc_is_written() {
    let (first, second) = (ModbusSlave::start().await.unwrap(), ModbusSlave::start().await.unwrap());
    for (slave, value) in [(&first, 100), (&second, 200)] {
        slave.set_holding(0, value);
        slave.set_holding(39, 1);
    }
    first.set_identity(&[(0, "ACME"), (1, "PLC-A")]);
    second.set_identity(&[(0, "ACME"), (1, "PLC-B")]);
    let proxy = CountingProxy::start(second.addr()).await.unwrap();
    let mut project = project(first.addr().port(), &Setup::all_on());
    let device = &mut project["channels"][0]["devices"][0];
    device["hosts"] = json!([{"host": "127.0.0.1", "port": proxy.addr().port()}]);
    device["writes"]["identity"] = json!({"vendor": "ACME", "product_code": "PLC-A"});
    let mut node = Node::prepare("mb-paths", project, true);
    node.start();
    eventually("the first PLC is read", 20, || node.value(DEV, "SP_INT") == json!(100)).await;
    let (code, body) = node.request("olga", "p1", DEV, "SP_INT", json!(500));
    assert_eq!(code, 200, "{body}");
    assert_eq!(first.holding(0), 500);

    first.hold();
    drop(first);
    eventually("the second PLC is read", 20, || node.value(DEV, "SP_INT") == json!(200)).await;
    let (code, body) = node.request("olga", "p2", DEV, "SP_INT", json!(501));
    assert_ne!(code, 200, "{body}");
    assert_eq!(body["reason"], "write.identity", "{body}");
    let writes = || proxy.non_read_frames().into_iter().filter(|code| [5, 6, 15, 16, 22].contains(code)).count();
    assert_eq!((writes(), second.holding(0)), (0, 200));

    second.set_identity(&[(0, "ACME"), (1, "PLC-A")]);
    let (code, body) = node.request("olga", "p3", DEV, "SP_INT", json!(501));
    assert_eq!(code, 200, "{body}");
    assert_eq!((writes(), second.holding(0)), (1, 501));
}
