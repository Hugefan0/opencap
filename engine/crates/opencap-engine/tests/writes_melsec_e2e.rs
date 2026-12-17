//! The MELSEC MC write path on the wire (RFC 0002 phase 3, D-592): a real `opencap-engine run` polls a simulated MELSEC PLC
//! (the MC protocol, 3E binary frame, over TCP) through a counting proxy that parses the 3E frames, and writes go through
//! the REST routes. The proxy records every request by command, so "zero write commands" is measured on the wire: with any
//! single layer off, `non_read_frames()` stays empty; with all of them on, exactly the granted commands appear. Built and
//! run only with `--features writes`; loopback only; nothing here reaches a real PLC.
#![cfg(feature = "writes")]

use std::time::{Duration, Instant};

use opencap_testkit::proxy::MC_WRITE;
use opencap_testkit::{CountingProxy, McBehaviour, McSim};
use serde_json::{json, Value};

mod common;
use common::Node;

const DEV: &str = "Plant/MC1";
const D: u8 = 0xA8;
const M: u8 = 0x90;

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
    /// the device's pinned identity matches what the PLC reports (read CPU model)
    right_identity: bool,
}

impl Setup {
    fn all_on() -> Self {
        Setup {
            node_writes: true,
            kill_file: false,
            device_writes: true,
            no_grant: None,
            admin_only: None,
            right_identity: true,
        }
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
        tag("STATUS", "D200", "uint16", json!({}), Value::Null),
        tag(
            "SP_INT",
            "D100",
            "int16",
            json!({}),
            grant("SP_INT", json!({"min": 0, "max": 1000, "max_step": 2000, "interlocks": ["STATUS == 1"]})),
        ),
        tag("SP_STEP", "D103", "int16", json!({}), grant("SP_STEP", json!({"min": 0, "max": 1000, "max_step": 10}))),
        tag(
            "SP_FLOAT",
            "D110",
            "float32",
            json!({}),
            grant("SP_FLOAT", json!({"min": -100, "max": 100, "max_step": 500})),
        ),
        tag(
            "SP_DWORD",
            "D120",
            "uint32",
            json!({}),
            grant("SP_DWORD", json!({"min": 0, "max": 4_000_000_000u64, "max_step": 4_000_000_000u64})),
        ),
        tag(
            "SP_SCALED",
            "D130",
            "uint16",
            json!({"scale": {"type": "linear", "raw_lo": 0, "raw_hi": 1000, "eng_lo": 0, "eng_hi": 100}}),
            grant("SP_SCALED", json!({"min": 0, "max": 100, "max_step": 100})),
        ),
        tag("RUN_CMD", "M10", "bool", json!({}), grant("RUN_CMD", json!({"confirm": "single"}))),
        tag("BIT_IN_WORD", "D140.3", "bool", json!({}), grant("BIT_IN_WORD", json!({}))),
        tag("INPUT", "X10", "bool", json!({}), grant("INPUT", json!({}))),
        tag(
            "TWO_P",
            "D150",
            "uint16",
            json!({}),
            grant("TWO_P", json!({"min": 0, "max": 1000, "max_step": 2000, "confirm": "two_person"})),
        ),
    ];
    let pin = if s.right_identity { json!({"cpu_type": "Q03UDVCPU"}) } else { json!({"cpu_type": "L26CPU"}) };
    json!({"version": 2, "revision": 1, "name": "mc-e2e", "title": "MELSEC MC writes", "channels": [{"name": "Plant", "devices": [
        {"id": DEV, "channel": "Plant", "name": "MC1", "driver": "melsec_mc", "host": "127.0.0.1", "port": port,
         "scan_ms": 1000, "min_scan_ms": 100, "timeout_ms": 500, "retries": 0,
         "publish": {"sub_device_id": "MC1"}, "params": {"plc_type": "Q", "protocol": "tcp"},
         "writes": {"enabled": s.device_writes, "identity": pin},
         "tags": tags}]}]})
}

struct Rig {
    plc: McSim,
    proxy: CountingProxy,
    node: Node,
}

async fn rig(name: &str, s: Setup) -> Rig {
    let plc = McSim::start().await.unwrap();
    plc.set_word(D, 100, 100);
    plc.set_word(D, 200, 1); // STATUS = 1
    let proxy = CountingProxy::start_mc(plc.addr()).await.unwrap();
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
    Rig { plc, proxy, node }
}

/// A write request whose reply is not needed beyond status and reason.
fn ask(r: &Rig, who: &str, tag: &str, value: Value) -> (u16, Value) {
    static KEY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let k = KEY.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    r.node.request(who, &format!("c{k}"), DEV, tag, value)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_layer_alone_keeps_write_commands_off_the_wire() {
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
        (
            "identity",
            Setup { right_identity: false, ..Setup::all_on() },
            "olga",
            "SP_INT",
            json!(500),
            403,
            "write.identity",
        ),
        ("viewer", Setup::all_on(), "vera", "SP_INT", json!(500), 403, ""),
        ("type", Setup::all_on(), "olga", "SP_INT", json!("500"), 422, "write.type"),
        ("range", Setup::all_on(), "olga", "SP_INT", json!(1001), 422, "write.range"),
        ("step", Setup::all_on(), "olga", "SP_STEP", json!(500), 422, "write.step"),
        ("scaled range", Setup::all_on(), "olga", "SP_SCALED", json!(100.5), 422, "write.range"),
        ("bit in a word", Setup::all_on(), "olga", "BIT_IN_WORD", json!(true), 422, "write.bit_in_word"),
        ("input device", Setup::all_on(), "olga", "INPUT", json!(true), 422, "write.bit_in_word"),
    ];
    for (name, setup, who, tag, value, status, reason) in cases {
        let r = rig(&format!("mc-{}", name.replace(' ', "-")), setup).await;
        let (code, body) = ask(&r, who, tag, value);
        assert_eq!(code, status, "{name}: {body}");
        if !reason.is_empty() {
            assert_eq!(body["reason"], reason, "{name}: {body}");
        }
        assert!(r.proxy.reads() > 0, "{name}: the engine is polling through the proxy");
        assert!(r.proxy.non_read_frames().is_empty(), "{name}: write commands went out: {:?}", r.proxy.mc_commands());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interlock_that_is_false_keeps_the_command_off_the_wire() {
    let r = rig("mc-interlock", Setup::all_on()).await;
    r.plc.set_word(D, 200, 0); // STATUS != 1
    let t0 = Instant::now();
    while r.node.value(DEV, "STATUS") != json!(0) {
        assert!(t0.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (code, body) = ask(&r, "olga", "SP_INT", json!(500));
    assert_eq!((code, body["reason"].clone()), (422, json!("write.interlock")), "{body}");
    assert!(r.proxy.non_read_frames().is_empty());
    // and it goes through once it holds
    r.plc.set_word(D, 200, 1);
    while r.node.value(DEV, "STATUS") != json!(1) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(ask(&r, "olga", "SP_INT", json!(500)).0, 200);
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_every_layer_on_exactly_the_granted_commands_appear() {
    let r = rig("mc-all-on", Setup::all_on()).await;
    assert!(r.proxy.non_read_frames().is_empty(), "polling alone sends no write");

    // a word
    let (code, body) = ask(&r, "olga", "SP_INT", json!(500));
    assert_eq!((code, body["state"].clone()), (200, json!("written")), "{body}");
    assert_eq!(body["result"]["wire_status"], "MC 1401 ok");
    assert_eq!(body["result"]["read_back"]["matches"], json!(true));
    assert_eq!(r.plc.word(D, 100), 500);
    assert_eq!(r.node.value(DEV, "SP_INT"), json!(500), "the poll reads back what was written");
    assert_eq!(r.proxy.mc_commands().iter().filter(|c| c.0 == 0x1401).count(), 1);

    // a float32, two words (first word low)
    let (code, body) = ask(&r, "olga", "SP_FLOAT", json!(1.5));
    assert_eq!((code, body["state"].clone()), (200, json!("written")), "{body}");
    assert_eq!((r.plc.word(D, 110), r.plc.word(D, 111)), (0x0000, 0x3FC0));

    // a uint32
    let (code, body) = ask(&r, "olga", "SP_DWORD", json!(70000));
    assert_eq!((code, body["state"].clone()), (200, json!("written")), "{body}");
    assert_eq!((r.plc.word(D, 120), r.plc.word(D, 121)), (70000u32 as u16, (70000u32 >> 16) as u16));

    // inverse scaling: 25.0 engineering units is raw 250
    let (code, body) = ask(&r, "olga", "SP_SCALED", json!(25.0));
    assert_eq!((code, body["state"].clone()), (200, json!("written")), "{body}");
    assert_eq!(r.plc.word(D, 130), 250);

    // a bit, with the confirmation step: a preview sends nothing
    let writes = |r: &Rig| r.proxy.non_read_frames().len();
    assert_eq!(writes(&r), 4);
    let (code, p) = ask(&r, "olga", "RUN_CMD", json!(true));
    assert_eq!((code, p["state"].clone()), (200, json!("previewed")), "{p}");
    assert_eq!(writes(&r), 4, "a preview is not a write");
    let (id, token) = (p["request_id"].as_str().unwrap().to_string(), p["token"].as_str().unwrap().to_string());
    let (code, done) = r.node.http(
        "POST",
        &format!("/api/v1/writes/{id}/confirm"),
        "olga",
        Some(&json!({"token": token, "value": true})),
    );
    assert_eq!((code, done["state"].clone()), (200, json!("written")), "{done}");
    assert!(r.plc.bit(M, 10) && !r.plc.bit(M, 9) && !r.plc.bit(M, 11));
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE; 5], "five writes, five commands");
    // the exact commands: four word writes then one bit write
    let wire: Vec<(u16, u16)> = r.proxy.mc_commands().into_iter().filter(|c| c.0 == 0x1401).collect();
    assert_eq!(wire, [(0x1401, 0), (0x1401, 0), (0x1401, 0), (0x1401, 0), (0x1401, 1)]);
    assert_eq!(r.proxy.mc_commands().iter().filter(|c| ![0x0401, 0x0101, 0x1401].contains(&c.0)).count(), 0);

    // what the grant lists but the driver cannot write stays off the wire
    assert_eq!(ask(&r, "olga", "BIT_IN_WORD", json!(true)).1["reason"], "write.bit_in_word");
    assert_eq!(ask(&r, "olga", "INPUT", json!(true)).1["reason"], "write.bit_in_word");
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE; 5], "five writes, five commands");

    // the pinned identity was read from the PLC (read CPU model) and is in the audit line
    assert!(r.node.audit_verify());
    let done: Vec<Value> = r.node.audit_lines().into_iter().filter(|l| l["action"] == "write.done").collect();
    assert_eq!(done.len(), 5);
    assert!(done.iter().all(|l| l["detail"]["outcome"] == "written" && l["who"] == "olga"));
    assert!(done.iter().all(|l| l["detail"]["device"]["observed_identity"]["cpu_type"] == "Q03UDVCPU"
        && l["detail"]["device"]["pinned_identity"]["cpu_type"] == "Q03UDVCPU"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejection_a_lost_answer_and_a_silent_plc_are_one_command_each_and_never_retried() {
    let r = rig("mc-outcomes", Setup::all_on()).await;
    r.plc.set_behaviour(McBehaviour::RejectWrites(0xC05C));
    let (code, body) = ask(&r, "olga", "SP_INT", json!(300));
    assert_eq!((code, body["reason"].clone()), (502, json!("write.device_rejected")), "{body}");
    assert!(body["detail"].as_str().unwrap().contains("0xC05C"), "{body}");
    assert_eq!(r.plc.word(D, 100), 100, "the PLC kept its value");
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE]);

    // the PLC took the value and the answer never came: the read-back settles it
    r.plc.set_behaviour(McBehaviour::SwallowWriteReplies);
    let (code, body) = ask(&r, "olga", "SP_INT", json!(400));
    assert_eq!((code, body["state"].clone()), (200, json!("written")), "{body}");
    assert_eq!(body["result"]["wire_status"], "unknown, confirmed by the read-back");
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE; 2], "one command per attempt, no retry");

    // the PLC never took it: the outcome stays unknown, not failed
    r.plc.set_behaviour(McBehaviour::DiscardWrites);
    let (code, body) = ask(&r, "olga", "SP_INT", json!(450));
    assert_eq!((code, body["state"].clone()), (200, json!("unknown")), "no answer is unknown, not failed: {body}");
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE; 3], "still one command per attempt");
    assert_eq!(r.plc.word(D, 100), 400);

    // the PLC answers "done" and keeps its value: the read-back is a mismatch
    r.plc.set_behaviour(McBehaviour::AcknowledgeWithoutStoring);
    let (code, body) = ask(&r, "olga", "SP_INT", json!(450));
    assert_eq!((code, body["state"].clone()), (200, json!("read_back_mismatch")), "{body}");
    assert_eq!(body["result"]["read_back"]["matches"], json!(false), "{body}");
    assert_eq!(body["result"]["read_back"]["value"], json!(400), "{body}");
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE; 4]);
    assert_eq!(r.plc.word(D, 100), 400);

    r.plc.set_behaviour(McBehaviour::Normal);
    let t0 = Instant::now();
    while r.node.value(DEV, "SP_INT") != json!(400) {
        assert!(t0.elapsed() < Duration::from_secs(20), "the poll did not recover");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE; 4], "polling again sent no write");
    // the audit says what each one was, in order, for failures as well as successes
    let lines = r.node.audit_lines();
    let outcomes: Vec<&str> = lines
        .iter()
        .filter(|l| l["action"] == "write.done")
        .map(|l| l["detail"]["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["failed", "written", "unknown", "read_back_mismatch"]);
    assert!(lines.iter().filter(|l| l["action"] == "write.sending").count() == 4, "a sending line before every frame");
    assert!(r.node.audit_verify());
}

/// Over every combination of six layers (the node, the kill switch, the device, the tag's grant, the role, the identity
/// pin): a command is on the wire **if and only if** all six are on, and then it is exactly one 1401.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_the_wire_a_command_appears_if_and_only_if_every_layer_is_on() {
    for mask in 0u32..64 {
        let on = |i: u32| mask & (1 << i) != 0;
        let setup = Setup {
            node_writes: on(0),
            kill_file: !on(1),
            device_writes: on(2),
            no_grant: (!on(3)).then_some("SP_INT"),
            admin_only: (!on(4)).then_some("SP_INT"),
            right_identity: on(5),
        };
        let r = rig(&format!("mc-combo-{mask}"), setup).await;
        let (code, body) = ask(&r, "olga", "SP_INT", json!(500));
        let all_on = mask == 63;
        assert_eq!(code == 200, all_on, "mask {mask:06b}: {code} {body}");
        let want: &[u8] = if all_on { &[MC_WRITE] } else { &[] };
        assert_eq!(r.proxy.non_read_frames(), want, "mask {mask:06b}");
        assert_eq!(r.plc.word(D, 100) == 500, all_on, "mask {mask:06b}");
    }
}

/// The kill switch: an operator pulls it, nothing goes out, a restart does not undo it, only deleting the file on the node
/// does; two-person approval; and an audit chain that verifies and names who did what.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_person_the_kill_switch_across_a_restart_and_the_audit() {
    let mut r = rig("mc-full", Setup::all_on()).await;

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
    assert_eq!(r.plc.word(D, 150), 321);
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE]);

    // the kill switch
    assert_eq!(r.node.http("POST", "/api/v1/writes/off", "omar", Some(&json!({"reason": "e2e"}))).0, 200);
    assert_eq!(ask(&r, "olga", "SP_INT", json!(500)).1["reason"], "write.killswitch");
    r.node.stop();
    r.node.start();
    assert_eq!(ask(&r, "olga", "SP_INT", json!(500)).1["reason"], "write.killswitch");
    assert_eq!(ask(&r, "ada", "SP_INT", json!(500)).1["reason"], "write.killswitch", "not even an admin");
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE], "nothing went out after the kill switch");
    assert_eq!(r.plc.word(D, 100), 100);
    std::fs::remove_file(r.node.dir.join("cfg/writes.disabled")).unwrap();
    let t0 = Instant::now();
    while r.node.value(DEV, "SP_INT") != json!(100) {
        assert!(t0.elapsed() < Duration::from_secs(20), "the device was not read again after the restart");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(ask(&r, "olga", "SP_INT", json!(500)).0, 200);
    assert_eq!(r.proxy.non_read_frames(), [MC_WRITE; 2]);

    assert!(r.node.audit_verify());
    let lines = r.node.audit_lines();
    let has = |a: &str| lines.iter().any(|l| l["action"] == a);
    for a in ["write.request", "write.sending", "write.done", "write.refused", "write.killswitch"] {
        assert!(has(a), "no {a} line");
    }
    assert!(lines
        .iter()
        .any(|l| l["action"] == "write.done" && l["who"] == "olga" && l["detail"]["approver"] == "omar"));
}
