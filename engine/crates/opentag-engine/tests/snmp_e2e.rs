//! SNMP end to end: `check` plans with no agent there, a real `opentag-engine run` reads the testkit's agent over v2c
//! with the community from an environment variable, the REST routes browse it and generate tags with the agent's names
//! and types, the project file holds no secret, and nothing but GET, GETNEXT and GETBULK reaches the agent.

use std::time::{Duration, Instant};

use opentag_testkit::{SimValue, SnmpOptions, SnmpSim};
use serde_json::{json, Value};

mod common;
use common::{until, Node};

const DEV: &str = "NET/R1";
const COMMUNITY: &str = "e2e-community-9f3a";

/// A node with these devices, which has the community in its environment.
fn node(name: &str, devices: Value) -> Node {
    let mut n = Node::prepare_channels(name, json!([{"name": "NET", "devices": devices}]));
    n.set_env("OPENTAG_E2E_SNMP_COMMUNITY", COMMUNITY);
    n
}

fn device(id: &str, host: &str, port: u16, tags: Value) -> Value {
    let (channel, name) = id.split_once('/').unwrap();
    json!({"id": id, "channel": channel, "name": name, "driver": "snmp", "host": host, "port": port,
           "params": {"community_env": "OPENTAG_E2E_SNMP_COMMUNITY"}, "scan_ms": 200, "min_scan_ms": 100,
           "timeout_ms": 500, "retries": 0, "tags": tags})
}

fn tag(name: &str, address: &str, dtype: &str) -> Value {
    json!({"name": name, "address": address, "dtype": dtype})
}

/// `check` is pure: the agent's address is a documentation network nothing answers on.
#[test]
fn check_plans_an_snmp_device_without_a_socket() {
    let tags = json!([
        tag("Up", "sysUpTime.0", "uint32"),
        tag("Name", "1.3.6.1.2.1.1.5.0", "string"),
        tag("In2", "ifInOctets.2", "uint32"),
        tag("First", "next:ifDescr", "string"),
        tag("Bad", "set:1.3.6.1.2.1.1.5.0", "string"),
    ]);
    let node = node("snmp-check", json!([device(DEV, "192.0.2.77", 161, tags)]));
    let started = Instant::now();
    let (_, text) = node.cli(&["check", "--verbose"]);
    assert!(started.elapsed() < Duration::from_secs(10), "{text}");
    assert!(text.contains("GET 1.3.6.1.2.1.1.3.0 .. 1.3.6.1.2.1.2.2.1.10.2 (3 OIDs)"), "{text}");
    assert!(text.contains("GETNEXT 1.3.6.1.2.1.2.2.1.2"), "{text}");
    assert!(text.contains("this driver only reads"), "{text}");
}

#[test]
fn a_secret_in_the_project_is_refused_at_load_time() {
    let mut dev = device(DEV, "192.0.2.77", 161, json!([tag("Up", "sysUpTime.0", "uint32")]));
    dev["params"] = json!({"community": "hunter2-community"});
    let node = node("snmp-secret", json!([dev]));
    let (_, text) = node.cli(&["check"]);
    assert!(text.contains("'community' is not allowed") && text.contains("community_env"), "{text}");
    assert!(!text.contains("hunter2-community"), "the secret must not be echoed: {text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_reads_and_browses_an_snmp_agent_and_only_reads() {
    let sim = SnmpSim::start(SnmpOptions { community: COMMUNITY.into(), ..Default::default() })
        .await
        .unwrap()
        .with_system("E2E agent", "r1");
    for i in 1..=3u32 {
        sim.set(&format!("1.3.6.1.2.1.2.2.1.2.{i}"), SimValue::text(&format!("eth{}", i - 1)));
        sim.set(&format!("1.3.6.1.2.1.2.2.1.10.{i}"), SimValue::Counter32(1000 * i));
    }
    let tags = json!([tag("Name", "sysName.0", "string"), tag("In1", "1.3.6.1.2.1.2.2.1.10.1", "uint32")]);
    let mut node = node("snmp-e2e", json!([device(DEV, "127.0.0.1", sim.port(), tags)]));
    node.start();
    until("the first read", 30, || node.value(DEV, "Name") == json!("r1") && node.value(DEV, "In1") == json!(1000));

    // a change on the agent shows at the next scan
    sim.set("1.3.6.1.2.1.2.2.1.10.1", SimValue::Counter32(2500));
    until("the change", 30, || node.value(DEV, "In1") == json!(2500));

    // browse: the folders below mib-2, then a column with one tag per row
    let (st, root) = node.http("GET", &format!("/api/v1/devices/{DEV}/browse"), "ada", None);
    assert_eq!(st, 200, "{root}");
    let folders: Vec<&str> = root["nodes"].as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap()).collect();
    assert_eq!(folders, ["system", "interfaces"]);
    let (st, all) = node.http("POST", &format!("/api/v1/devices/{DEV}/browse"), "ada", Some(&json!({"depth": 8})));
    assert_eq!(st, 200, "{all}");
    let found: Vec<Value> = all["nodes"].as_array().unwrap().iter().filter(|n| n["kind"] == "tag").cloned().collect();
    let descr = found.iter().find(|n| n["address"] == "1.3.6.1.2.1.1.1.0").unwrap();
    assert_eq!(
        (&descr["name"], &descr["dtype"], &descr["description"]),
        (&json!("sysDescr"), &json!("string"), &json!("OCTET STRING: E2E agent"))
    );
    let row = found.iter().find(|n| n["address"] == "1.3.6.1.2.1.2.2.1.10.1").unwrap();
    assert_eq!(
        (&row["name"], &row["dtype"], &row["tag"]),
        (&json!("ifInOctets_1"), &json!("uint32"), &json!("In1")),
        "an address the device has a tag for is marked (browse compares address text: numbers, as browse writes them)"
    );
    // the wizard browses a device that is not saved
    let unsaved = device("New/R2", "127.0.0.1", sim.port(), json!([]));
    let (st, u) = node.http("POST", "/api/v1/devices/browse", "ada", Some(&json!({"device": unsaved})));
    assert_eq!(st, 200, "{u}");

    // generate tags as the browse dialog does, then read them after a reload
    let generated: Vec<Value> = found
        .iter()
        .map(|n| {
            let mut t = json!({"name": n["name"], "address": n["address"], "dtype": n["dtype"]});
            if !n["description"].is_null() {
                t["description"] = n["description"].clone();
            }
            t
        })
        .collect();
    let path = format!("/api/v1/devices/{DEV}/tags:generate");
    let (st, dry) = node.http("POST", &path, "ada", Some(&json!({"tags": generated, "on_duplicate": "skip"})));
    assert_eq!((st, &dry["summary"]["invalid"]), (200, &json!(0)), "{dry}");
    let body = json!({"tags": generated, "on_duplicate": "skip", "dry_run": false});
    let (st, done) = node.change_from(dry["revision"].as_str().unwrap(), "POST", &path, Some(&body));
    assert_eq!(st, 200, "{done}");
    assert_eq!(node.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the generated tags", 30, || {
        node.value(DEV, "ifDescr_3") == json!("eth2") && node.value(DEV, "sysDescr") == json!("E2E agent")
    });
    node.stop();

    // the project file names the variable and nothing else
    let project = opentag_core::config::store::text(&node.dir.join("cfg"), "project.json").unwrap();
    assert!(project.contains("OPENTAG_E2E_SNMP_COMMUNITY"), "{project}");
    assert!(!project.contains(COMMUNITY), "the community is in the project file");

    // the command line
    let (code, read) = node.cli(&["read", DEV]);
    assert!(code == 0 && read.contains("2500"), "{read}");
    let (code, identity) = node.cli(&["identity", DEV]);
    assert!(code == 0 && identity.contains("E2E agent"), "{identity}");

    let c = sim.counters();
    assert_eq!((c.set, c.other, c.malformed), (0, 0, 0), "only reads: {c:?}");
    assert_eq!(c.wrong_community, 0, "{c:?}");
    assert!(c.get > 0 && c.get_bulk > 0, "{c:?}");
}
