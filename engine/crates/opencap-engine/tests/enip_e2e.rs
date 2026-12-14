//! EtherNet/IP end to end: `check` plans with no device there, a real `opencap-engine run` reads the testkit's generic
//! EtherNet/IP device (assembly bytes, bits, attributes, strings), a change in the device shows at the next scan, refused
//! attributes get a quality, the project file holds no secret (the protocol has none), and nothing but Get_Attribute_Single
//! and Get_Attributes_All reaches the device.

use std::time::{Duration, Instant};

use opencap_testkit::{EnipOptions, EnipSim};
use serde_json::{json, Value};

mod common;
use common::Node;

const DEV: &str = "IO/D1";

/// The node with these channels as its project (and the harness's `node.yaml` without its `writes:` section).
fn project_node(name: &str, devices: Value) -> Node {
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

fn device(id: &str, host: &str, port: u16, tags: Value) -> Value {
    let (channel, name) = id.split_once('/').unwrap();
    json!({"id": id, "channel": channel, "name": name, "driver": "enip", "host": host, "port": port,
           "params": {}, "scan_ms": 200, "min_scan_ms": 100, "timeout_ms": 1000, "retries": 0, "tags": tags})
}

fn tag(name: &str, address: &str, dtype: &str) -> Value {
    json!({"name": name, "address": address, "dtype": dtype})
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !ok() {
        assert!(t0.elapsed() < Duration::from_secs(30), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run(node: &Node, args: &[&str]) -> (bool, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_opencap-engine"))
        .args(args)
        .arg("--config")
        .arg(node.dir.join("cfg"))
        .current_dir(&node.dir)
        .output()
        .unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

async fn drive() -> EnipSim {
    let sim = EnipSim::start(EnipOptions::default()).await.unwrap();
    let mut a = vec![0u8; 16];
    a[0..2].copy_from_slice(&0x0083u16.to_le_bytes());
    a[2..6].copy_from_slice(&1450.5f32.to_le_bytes());
    a[6..10].copy_from_slice(&777u32.to_le_bytes());
    a[12] = 0b0000_0100;
    sim.set_assembly(100, &a);
    sim.set_attribute(0x0F, 7, 1, &[5, b'P', b'u', b'm', b'p', b'1']);
    sim
}

/// `check` is pure: the device's address is a documentation network nothing answers on.
#[test]
fn check_plans_an_enip_device_without_a_socket() {
    let tags = json!([
        tag("Status", "asm:100", "uint16"),
        tag("Speed", "asm:100+2", "float32"),
        tag("Fault", "asm:100+12.2", "bool"),
        tag("Name", "attr:0x0F/7/1", "string"),
        tag("Bad", "write:asm:100", "uint16"),
    ]);
    let node = project_node("enip-check", json!([{"name": "IO", "devices": [device(DEV, "192.0.2.77", 44818, tags)]}]));
    let started = Instant::now();
    let (_, text) = run(&node, &["check", "--verbose"]);
    assert!(started.elapsed() < Duration::from_secs(10), "{text}");
    assert!(text.contains("Get_Attribute_Single 0x04/100/3 (3 tags, 13 bytes)"), "{text}");
    assert!(text.contains("Get_Attribute_Single 0x0f/7/1"), "{text}");
    assert!(text.contains("read-only"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_reads_an_ethernet_ip_device_and_only_reads() {
    let sim = drive().await;
    let tags = json!([
        tag("Status", "asm:100", "uint16"),
        tag("Speed", "asm:100+2", "float32"),
        tag("Count", "asm:100+6", "uint32"),
        tag("Fault", "asm:100+12.2", "bool"),
        tag("Name", "attr:0x0F/7/1", "string"),
        tag("Missing", "attr:0x0F/7/9", "uint16"),
    ]);
    let mut node =
        project_node("enip-e2e", json!([{"name": "IO", "devices": [device(DEV, "127.0.0.1", sim.port(), tags)]}]));
    node.start();
    wait_for("the first read", || {
        node.value(DEV, "Status") == json!(0x83)
            && node.value(DEV, "Speed") == json!(1450.5)
            && node.value(DEV, "Fault") == json!(true)
            && node.value(DEV, "Name") == json!("Pump1")
    });
    assert_eq!(node.value(DEV, "Count"), json!(777));

    // a change in the device shows at the next scan
    let mut a = vec![0u8; 16];
    a[6..10].copy_from_slice(&900u32.to_le_bytes());
    sim.set_assembly(100, &a);
    wait_for("the change", || node.value(DEV, "Count") == json!(900));

    // an attribute the device does not have is a configuration problem, not a reason to stop reading the others
    let (st, vals) = node.http("GET", &format!("/api/v1/devices/{DEV}/values"), "ada", None);
    assert_eq!(st, 200, "{vals}");
    assert!(vals.to_string().contains("bad_config"), "{vals}");
    node.stop();

    // the project file has no secret to hold
    let project = std::fs::read_to_string(node.dir.join("cfg").join("project.json")).unwrap();
    assert!(!project.contains("password") && !project.contains("secret"), "{project}");

    // the command line
    // `read` exits with an error because of the tag the device does not have; the others are read
    let (_, read) = run(&node, &["read", DEV]);
    assert!(read.contains("900") && read.contains("Missing") && read.contains("bad_config"), "{read}");
    let (ok, identity) = run(&node, &["identity", DEV]);
    assert!(ok && identity.contains("PowerFlex 525"), "{identity}");

    let c = sim.counters();
    assert_eq!(c.not_reads(), 0, "only reads reach the device: {c:?}");
    assert_eq!(c.bad_session, 0, "{c:?}");
    assert_eq!(sim.services().keys().copied().collect::<Vec<_>>(), [0x01, 0x0E], "services seen: {:?}", sim.services());
    assert!(sim.commands().keys().all(|k| [0x65, 0x66, 0x6F].contains(k)), "{:?}", sim.commands());
}
