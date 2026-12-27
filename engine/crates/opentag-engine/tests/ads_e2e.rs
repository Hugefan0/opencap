//! ADS end to end: `check` plans with no PLC there, a real `opentag-engine run` reads the testkit's TwinCAT device by symbol
//! name and by index group and offset, the REST routes browse the symbol table and generate tags with the PLC's names and
//! types, the project file holds no secret (ADS has none), and nothing but ReadDeviceInfo, Read and ReadState reaches the PLC.

use std::time::{Duration, Instant};

use opentag_testkit::ads::*;
use opentag_testkit::{AdsOptions, AdsSim, SimField, SimSymbol, SimType};
use serde_json::{json, Value};

mod common;
use common::{until, Node};

const DEV: &str = "PLC/T1";

fn device(id: &str, host: &str, port: u16, tags: Value) -> Value {
    let (channel, name) = id.split_once('/').unwrap();
    json!({"id": id, "channel": channel, "name": name, "driver": "ads", "host": host, "port": port,
           "params": {"ams_net_id": "127.0.0.1.1.1"}, "scan_ms": 200, "min_scan_ms": 100,
           "timeout_ms": 1000, "retries": 0, "tags": tags})
}

fn tag(name: &str, address: &str, dtype: &str) -> Value {
    json!({"name": name, "address": address, "dtype": dtype})
}

async fn plc() -> AdsSim {
    let sim = AdsSim::start(AdsOptions::default()).await.unwrap();
    let g = GROUP_DATA;
    sim.add_symbol(SimSymbol::new("MAIN.nCounter", "UDINT", g, 0, 4, ADST_UINT32).comment("scan counter"));
    sim.add_symbol(SimSymbol::new("MAIN.rTemp", "REAL", g, 4, 4, ADST_REAL32));
    sim.add_symbol(SimSymbol::new("MAIN.stPump", "ST_Pump", g, 16, 8, ADST_BIGTYPE));
    sim.add_symbol(SimSymbol::new("GVL.sName", "STRING(20)", g, 48, 21, ADST_STRING));
    sim.add_type(SimType::structure(
        "ST_Pump",
        8,
        vec![SimField::new("rSpeed", "REAL", 0, 4, ADST_REAL32), SimField::new("nStarts", "UINT", 4, 2, ADST_UINT16)],
    ));
    sim.set_u32(g, 0, 777);
    sim.set_f32(g, 4, 21.5);
    sim.set_f32(g, 16, 1450.0);
    sim.set_u16(g, 20, 12);
    sim.set_string(g, 48, "Line 1", 21);
    sim.set_memory(GROUP_MEMORY, 0, &[0; 32]);
    sim.set_u16(GROUP_MEMORY, 10, 0x1234);
    sim
}

/// `check` is pure: the PLC's address is a documentation network nothing answers on.
#[test]
fn check_plans_an_ads_device_without_a_socket() {
    let tags = json!([
        tag("Counter", "MAIN.nCounter", "uint32"),
        tag("Speed", "MAIN.stPump.rSpeed", "float32"),
        tag("W", "0x4020:10", "uint16"),
        tag("W2", "%MW12", "uint16"),
        tag("Bad", "write:MAIN.nCounter", "uint32"),
    ]);
    let node = Node::prepare_channels(
        "ads-check",
        json!([{"name": "PLC", "devices": [device(DEV, "192.0.2.77", 48898, tags)]}]),
    );
    let started = Instant::now();
    let (_, text) = node.cli(&["check", "--verbose"]);
    assert!(started.elapsed() < Duration::from_secs(10), "{text}");
    assert!(text.contains("Read symbols MAIN.nCounter .. MAIN.stPump.rSpeed (2 symbols)"), "{text}");
    assert!(text.contains("Read 0x4020:10..14 (4 bytes)"), "{text}");
    assert!(text.contains("write:"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_reads_and_browses_a_twincat_device_and_only_reads() {
    let sim = plc().await;
    let tags = json!([
        tag("Counter", "MAIN.nCounter", "uint32"),
        tag("Speed", "MAIN.stPump.rSpeed", "float32"),
        tag("Word", "0x4020:10", "uint16"),
    ]);
    let mut node = Node::prepare_channels(
        "ads-e2e",
        json!([{"name": "PLC", "devices": [device(DEV, "127.0.0.1", sim.port(), tags)]}]),
    );
    node.start();
    until("the first read", 30, || {
        node.value(DEV, "Counter") == json!(777)
            && node.value(DEV, "Speed") == json!(1450.0)
            && node.value(DEV, "Word") == json!(0x1234)
    });

    // a change in the PLC shows at the next scan
    sim.set_u32(GROUP_DATA, 0, 900);
    until("the change", 30, || node.value(DEV, "Counter") == json!(900));

    // browse: the programs, then everything with its type and comment
    let (st, root) = node.http("GET", &format!("/api/v1/devices/{DEV}/browse"), "ada", None);
    assert_eq!(st, 200, "{root}");
    let folders: Vec<&str> = root["nodes"].as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap()).collect();
    assert!(folders.contains(&"MAIN") && folders.contains(&"GVL"), "{root}");
    let (st, all) = node.http("POST", &format!("/api/v1/devices/{DEV}/browse"), "ada", Some(&json!({"depth": 8})));
    assert_eq!(st, 200, "{all}");
    let found: Vec<Value> = all["nodes"].as_array().unwrap().iter().filter(|n| n["kind"] == "tag").cloned().collect();
    let counter = found.iter().find(|n| n["address"] == "MAIN.nCounter").unwrap_or_else(|| panic!("{all}"));
    assert_eq!((&counter["dtype"], &counter["description"]), (&json!("uint32"), &json!("UDINT: scan counter")));
    assert_eq!(counter["tag"], json!("Counter"), "an address the device has a tag for is marked");
    let speed = found.iter().find(|n| n["address"] == "MAIN.stPump.rSpeed").unwrap_or_else(|| panic!("{all}"));
    assert_eq!(speed["dtype"], json!("float32"));
    // the wizard browses a device that is not saved
    let unsaved = device("New/T2", "127.0.0.1", sim.port(), json!([]));
    let (st, u) = node.http("POST", "/api/v1/devices/browse", "ada", Some(&json!({"device": unsaved})));
    assert_eq!(st, 200, "{u}");

    // generate tags as the browse dialog does, then read them after a reload
    let generated: Vec<Value> = found
        .iter()
        .filter(|n| n["tag"].is_null())
        .map(|n| json!({"name": n["name"], "address": n["address"], "dtype": n["dtype"]}))
        .collect();
    assert!(generated.len() >= 3, "{generated:?}");
    let path = format!("/api/v1/devices/{DEV}/tags:generate");
    let (st, dry) = node.http("POST", &path, "ada", Some(&json!({"tags": generated, "on_duplicate": "skip"})));
    assert_eq!((st, &dry["summary"]["invalid"]), (200, &json!(0)), "{dry}");
    let body = json!({"tags": generated, "on_duplicate": "skip", "dry_run": false});
    let (st, done) = node.change_from(dry["revision"].as_str().unwrap(), "POST", &path, Some(&body));
    assert_eq!(st, 200, "{done}");
    assert_eq!(node.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the generated tags", 30, || {
        let name =
            generated.iter().find(|t| t["address"] == "GVL.sName").unwrap()["name"].as_str().unwrap().to_string();
        node.value(DEV, &name) == json!("Line 1")
    });
    node.stop();

    // the project file has no secret to hold: only the NetId
    let project = opentag_core::config::store::text(&node.dir.join("cfg"), "project.json").unwrap();
    assert!(project.contains("127.0.0.1.1.1"), "{project}");

    // the command line
    let (code, read) = node.cli(&["read", DEV]);
    assert!(code == 0 && read.contains("900"), "{read}");
    let (code, identity) = node.cli(&["identity", DEV]);
    assert!(code == 0 && identity.contains("Beckhoff") && identity.contains("Plc30 App"), "{identity}");

    let c = sim.counters();
    assert_eq!(c.not_reads(), 0, "only reads reach the PLC: {c:?}");
    assert_eq!(c.misrouted, 0, "{c:?}");
    assert!(c.read > 0 && c.device_info > 0 && c.read_state > 0, "{c:?}");
    assert!(sim.requests().iter().all(|r| [1, 2, 4].contains(&r.command)), "{:?}", sim.requests());
}
