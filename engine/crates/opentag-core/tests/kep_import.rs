//! The KEPServerEX importer (`opentag-core::config::kep_import`): the pinned result for the sample export
//! (`tests/conformance/kep_import/`), and the cases the heuristics and the device mappings turn on.

mod common;

use std::path::PathBuf;

use common::repo;
use opentag_core::config::kep_import::{
    classify_pair, env_slug, import_kep, parse_device_id, same_address_csv_text, stub_sub_device_id,
};
use opentag_core::config::{DeviceDefaults, PollerConfig};
use serde_json::{json, Value};

fn defaults() -> DeviceDefaults {
    PollerConfig::default().defaults
}

fn strip_nulls(v: Value) -> Value {
    match v {
        Value::Object(o) => {
            Value::Object(o.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k, strip_nulls(v))).collect())
        }
        Value::Array(a) => Value::Array(a.into_iter().map(strip_nulls).collect()),
        other => other,
    }
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opentag-kep-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn import_text(name: &str, project: &Value) -> opentag_core::config::kep_import::ImportResult {
    let d = tmp(name);
    let f = d.join("project.json");
    std::fs::write(&f, project.to_string()).unwrap();
    let r = import_kep(&f, &defaults()).expect("import");
    let _ = std::fs::remove_dir_all(&d);
    r
}

#[test]
fn the_sample_export_gives_what_the_python_importer_gave() {
    let expected: Value = serde_json::from_str(
        &std::fs::read_to_string(repo("tests/conformance/kep_import/project_sample.expected.json")).unwrap(),
    )
    .unwrap();
    let mut r = import_kep(&repo("tests/fixtures/project_sample.json"), &defaults()).expect("import");
    let d = tmp("golden");
    let mut devices = strip_nulls(serde_json::to_value(&r.devices_file).unwrap());
    devices.as_object_mut().unwrap().remove("generated_at");
    assert_eq!(devices, expected["devices"]);
    opentag_core::config::kep_import::write_outputs_v2(&mut r, &d.join("config"), &d.join("reports")).unwrap();
    let mut summary: Value =
        serde_json::from_str(&std::fs::read_to_string(d.join("reports/import_summary.json")).unwrap()).unwrap();
    summary.as_object_mut().unwrap().remove("outputs");
    assert_eq!(summary, expected["summary_and_problems"]);
    assert_eq!(
        std::fs::read_to_string(d.join("reports/same_address.csv")).unwrap(),
        expected["same_address_csv"].as_str().unwrap()
    );
    // the files the engine loads: the import is a project
    let loaded = opentag_core::config::load_config(&d.join("config")).expect("the import loads as a project");
    assert_eq!(loaded.channels.iter().map(|c| c.devices.len()).sum::<usize>(), 10);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn an_import_never_creates_a_write_grant() {
    let r = import_kep(&repo("tests/fixtures/project_sample.json"), &defaults()).unwrap();
    for c in &r.devices_file.channels {
        for d in &c.devices {
            assert!(d.writes.is_none(), "{}", d.id);
            assert!(d.tags.iter().all(|t| t.write.is_none()), "{}", d.id);
        }
    }
}

#[test]
fn device_ids_and_slugs() {
    for (raw, host, rest) in [
        ("192.0.2.1", "192.0.2.1", ""),
        ("192.0.2.1 ", "192.0.2.1", ""),
        ("<192.0.2.1>", "192.0.2.1", ""),
        ("<192.0.2.1>.0", "192.0.2.1", ".0"),
        ("<192.0.2.1>,1,0", "192.0.2.1", ",1,0"),
        ("192.0.2.1,1,0", "192.0.2.1", ",1,0"),
        ("192.0.2.1.5", "192.0.2.1", ".5"),
        ("plc-1.example", "plc-1.example", ""),
    ] {
        assert_eq!(parse_device_id(raw), (host.to_string(), rest.to_string()), "{raw}");
    }
    assert_eq!(env_slug("Test_OPC1"), "TEST_OPC1");
    assert_eq!(env_slug("  Café --- Süd "), "CAFE_SUD");
    assert_eq!(stub_sub_device_id("SITE A", "PLC 1", true), "SUB_SITE_A_PLC");
    assert_eq!(stub_sub_device_id("SITE A", "PLC 1", false), "SUB_SITE_A_PLC_1");
    assert_eq!(stub_sub_device_id("", "", false), "SUB_SITE_DEVICE");
}

#[test]
fn same_address_pairs_are_classified_as_the_python_heuristic_did() {
    let c = |a: &str, b: &str, da: &str, db: &str| classify_pair(a, b, da, db);
    assert_eq!(c("X", "Y", "int16", "float32").0, "suspect");
    assert_eq!(c("FLOW", "flow", "int16", "int16"), ("alias", "same name".to_string()));
    assert_eq!(c("SEWAGE_LAST_DAY", "SEWAGE_LAST_DAY_1", "int16", "int16").1, "numbered copy");
    assert_eq!(c("RAW_MAX", "RAW_MAX1", "int16", "int16").1, "numbered copy");
    assert_eq!(c("PUMP_3_RFB", "PUMP3_RFB", "bool", "bool").1, "same name, other punctuation");
    assert_eq!(c("PUMP_1_CURRENT_Y", "PUMP_1_CURRENT_B", "float32", "float32").0, "suspect");
    assert_eq!(c("LEVEL_1", "LEVEL_2", "float32", "float32").1, "same name, different index");
    assert_eq!(c("EU_MAX", "LEVEL_1_MAX", "float32", "float32"), ("alias", "same signal (MAX)".to_string()));
}

fn project(driver: &str, channel: Value, device: Value) -> Value {
    let mut ch =
        json!({"common.ALLTYPES_NAME": "CH", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": driver, "devices": [device]});
    ch.as_object_mut().unwrap().extend(channel.as_object().unwrap().clone());
    json!({"project": {"channels": [ch]}})
}

fn tag(name: &str, addr: &str, ty: i64) -> Value {
    json!({"common.ALLTYPES_NAME": name, "servermain.TAG_ADDRESS": addr, "servermain.TAG_DATA_TYPE": ty})
}

/// CH-05, DEV-16, DEV-17 (D-766).
#[test]
fn the_timing_of_a_device_comes_along_except_the_connect_timeout_nobody_chose() {
    let import = |seconds: i64, delay: i64| {
        let dev = json!({"common.ALLTYPES_NAME": "D", "servermain.DEVICE_ID_STRING": "<192.0.2.5>.7",
                         "servermain.DEVICE_CONNECTION_TIMEOUT_SECONDS": seconds,
                         "servermain.DEVICE_INTER_REQUEST_DELAY_MILLISECONDS": delay,
                         "tags": [tag("T", "400001", 4)]});
        let r = import_text("timing", &project("Modbus TCP/IP Ethernet", json!({}), dev));
        let d = &r.devices_file.channels[0].devices[0];
        (d.connect_timeout_ms, d.inter_request_delay_ms, r.problems.join("\n"))
    };
    let (connect, delay, problems) = import(3, 0);
    assert_eq!((connect, delay), (None, 0));
    assert!(!problems.contains("connect_timeout_ms"), "{problems}");
    let (connect, delay, problems) = import(10, 250);
    assert_eq!((connect, delay), (Some(10_000), 250));
    assert!(problems.contains("CH/D: connect_timeout_ms=10000 from KEPServer"), "{problems}");
    let (connect, delay, problems) = import(45, 400_000);
    assert_eq!((connect, delay), (Some(30_000), 300_000), "a value out of range is brought into it");
    assert!(problems.contains("400000 ms for inter_request_delay_ms; imported as 300000"), "{problems}");
}

/// CH-14 (D-768).
#[test]
fn channels_of_one_virtual_network_come_into_one_group() {
    let import = |network: i64, transactions: i64, mode: i64| {
        let channel = json!({"servermain.CHANNEL_COMMUNICATIONS_SERIALIZATION_VIRTUAL_NETWORK": network,
                             "servermain.CHANNEL_COMMUNICATIONS_SERIALIZATION_TRANSACTIONS_PER_CYCLE": transactions,
                             "servermain.CHANNEL_COMMUNICATIONS_SERIALIZATION_NETWORK_MODE": mode});
        let dev = json!({"common.ALLTYPES_NAME": "D", "servermain.DEVICE_ID_STRING": "<192.0.2.5>.7",
                         "tags": [tag("T", "400001", 4)]});
        let r = import_text("networks", &project("Modbus TCP/IP Ethernet", channel, dev));
        let ch = &r.devices_file.channels[0];
        (ch.serialization_group.clone(), ch.transactions_per_turn, r.problems.join("\n"))
    };
    let (group, turn, problems) = import(0, 1, 0);
    assert_eq!((group, turn), (None, 1));
    assert!(!problems.contains("network"), "{problems}");
    let (group, turn, problems) = import(3, 5, 0);
    assert_eq!((group.as_deref(), turn), (Some("Network 3"), 5));
    assert!(problems.contains("channel 'CH': in virtual network 3") && !problems.contains("mode"), "{problems}");
    assert!(import(3, 5, 1).2.contains("virtual network mode 1 is not known"));
}

#[test]
fn what_each_mapped_driver_gets() {
    // Modbus: unit id from `.n`, retries = attempts - 1, scan modes
    let r = import_text(
        "modbus",
        &project(
            "Modbus TCP/IP Ethernet",
            json!({}),
            json!({"common.ALLTYPES_NAME": "D", "servermain.DEVICE_ID_STRING": "<192.0.2.5>.7",
                   "servermain.DEVICE_RETRY_ATTEMPTS": 3, "servermain.DEVICE_SCAN_MODE": 2,
                   "servermain.DEVICE_SCAN_MODE_RATE_MS": 5000, "tags": [tag("T", "400001", 4)]}),
        ),
    );
    let d = &r.devices_file.channels[0].devices[0];
    assert_eq!(
        (d.driver.as_str(), d.host.as_str(), d.port, d.retries, d.scan_ms),
        ("modbus_tcp", "192.0.2.5", 502, 2, 5000)
    );
    assert_eq!(d.params["unit_id"], 7);
    assert!(d.tags[0].scan_ms.is_none(), "all-at-scan-rate drops the tag rates");
    // DF1: station, COM port, unmapped transport, and a problem that says why it is skipped
    let r = import_text(
        "df1",
        &project(
            "Allen-Bradley DF1",
            json!({"servermain.CHANNEL_SERIAL_COMMUNICATIONS_COM_ID": 112, "servermain.CHANNEL_SERIAL_COMMUNICATIONS_BAUD_RATE": 9600,
                   "servermain.CHANNEL_SERIAL_COMMUNICATIONS_PARITY": 69}),
            json!({"common.ALLTYPES_NAME": "SLC", "servermain.DEVICE_ID_STRING": "3", "tags": [tag("N", "N7:0", 4)]}),
        ),
    );
    let d = &r.devices_file.channels[0].devices[0];
    assert_eq!(
        (d.driver.as_str(), d.host.as_str(), d.params["transport"].as_str()),
        ("ab_df1", "COM112", Some("unmapped"))
    );
    assert_eq!(
        (d.params["baudrate"].clone(), d.params["parity"].clone(), d.params["station"].clone()),
        (json!(9600), json!("E"), json!(3))
    );
    assert!(r.problems.iter().any(|p| p.contains("host and port that reach COM112")), "{:?}", r.problems);
    // OPC UA: the endpoint loses its credentials, which are never copied
    let r = import_text(
        "opcua",
        &project(
            "OPC UA Client",
            json!({"opcuaclient.CHANNEL_UA_SERVER_ENDPOINT_URL": "opc.tcp://user:secret@Host.example:4841/ua",
                   "opcuaclient.CHANNEL_AUTHENTICATION_USERNAME": "user", "opcuaclient.CHANNEL_AUTHENTICATION_PASSWORD": "secret"}),
            json!({"common.ALLTYPES_NAME": "U", "tags": [tag("T", "ns=2;s=x", 8)]}),
        ),
    );
    let d = &r.devices_file.channels[0].devices[0];
    assert_eq!(
        (d.host.as_str(), d.port, d.params["endpoint"].as_str()),
        ("host.example", 4841, Some("opc.tcp://host.example:4841/ua"))
    );
    assert_eq!(d.params["username_env"], "OPENTAG_OPCUA_CH_USER");
    assert!(!serde_json::to_string(&r.devices_file).unwrap().contains("secret"));
    assert!(r.problems.iter().any(|p| p.contains("password over security policy None")));
}

#[test]
fn what_is_left_out_says_why() {
    let mk = |driver: &str, dev: Value| import_text("excl", &project(driver, json!({}), dev));
    let r = mk("Simulator", json!({"common.ALLTYPES_NAME": "S", "tags": [tag("T", "R0", 4)]}));
    assert_eq!(r.devices_file.excluded[0].reason, "Simulator driver: no real device");
    let r = mk(
        "Modbus TCP/IP Ethernet",
        json!({"common.ALLTYPES_NAME": "D", "servermain.DEVICE_ID_STRING": "192.0.2.1", "servermain.DEVICE_DATA_COLLECTION": false, "tags": []}),
    );
    assert_eq!(r.devices_file.excluded[0].reason, "data collection disabled in KEPServer");
    let r = mk(
        "Modbus TCP/IP Ethernet",
        json!({"common.ALLTYPES_NAME": "D", "servermain.DEVICE_ID_STRING": "not a host!", "tags": []}),
    );
    assert_eq!(r.devices_file.excluded[0].reason, "no usable host in DEVICE_ID_STRING");
    let r = mk(
        "Modbus TCP/IP Ethernet",
        json!({"common.ALLTYPES_NAME": "_System", "servermain.DEVICE_ID_STRING": "192.0.2.1", "tags": []}),
    );
    assert_eq!(r.devices_file.excluded[0].reason, "device name is reserved for system tags");
}

#[test]
fn tags_are_mapped_with_their_problems() {
    let dev = json!({"common.ALLTYPES_NAME": "D", "servermain.DEVICE_ID_STRING": "192.0.2.1", "tags": [
        tag("A", "400001", 2), tag("B", "400002", 10), tag("C", "", 4), tag("D", "400004", 99), tag("A", "400009", 4),
        tag("_System", "400010", 4), tag("E", "400011", 12), tag("F", "400012", 11)],
        "tag_groups": [{"common.ALLTYPES_NAME": "G", "tags": [tag("X", "400020", 8)]}]});
    let r = import_text("tags", &project("Modbus TCP/IP Ethernet", json!({}), dev));
    let tags = &r.devices_file.channels[0].devices[0].tags;
    let names: Vec<(&str, &str, bool)> = tags.iter().map(|t| (t.name.as_str(), t.dtype.as_str(), t.enabled)).collect();
    assert_eq!(
        names,
        [
            ("A", "int16", true),
            ("B", "bcd16", true),
            ("E", "date", false),
            ("F", "bcd32", true),
            ("G.X", "float32", true)
        ],
        "D-470: Modbus reads BCD and LBCD and has no date; no address, unknown type and duplicates are skipped"
    );
    let text = r.problems.join("\n");
    assert!(!text.contains("BCD"), "a type the driver reads is not a problem\n{text}");
    for needle in [
        "Char imported as int16 (the modbus_tcp driver reads no 8-bit dtype)",
        "KEPServer Date (date) is not read by the modbus_tcp driver; imported disabled",
        "has no address",
        "unsupported KEPServer data type",
        "duplicate tag name 'A'",
    ] {
        assert!(text.contains(needle), "{needle}\n{text}");
    }
}

#[test]
fn tag_groups_are_kept_as_group_objects_with_descriptions_and_when_empty() {
    let group = |name: &str, desc: &str, tags: Value, groups: Value| json!({"common.ALLTYPES_NAME": name, "common.ALLTYPES_DESCRIPTION": desc, "tags": tags, "tag_groups": groups});
    let dev = json!({"common.ALLTYPES_NAME": "D", "servermain.DEVICE_ID_STRING": "192.0.2.1",
        "tags": [tag("LEVEL", "400001", 4), tag("Clash", "400002", 4)],
        "tag_groups": [
            group("Pump", "Feed pump", json!([tag("Speed", "400010", 8)]), json!([
                group("Motor", "", json!([tag("Temp", "400011", 8)]), json!([])),
                group("Spare", "nothing here yet", json!([]), json!([]))])),
            group("Empty", "", json!([]), json!([])),
            // a group whose only tag is skipped (no address) is still a group
            group("Later", "to be wired", json!([tag("X", "", 4)]), json!([])),
            // what the project file would refuse is left out, and said
            group("Clash", "is a tag as well", json!([tag("Y", "400020", 4)]), json!([])),
            group("_Hidden", "", json!([]), json!([])),
            group("_System", "", json!([]), json!([])),
            group("Pump", "the same group twice", json!([]), json!([]))]});
    let mut r = import_text("groups", &project("Modbus TCP/IP Ethernet", json!({}), dev));
    let d = &r.devices_file.channels[0].devices[0];
    assert_eq!(
        serde_json::to_value(&d.groups).unwrap(),
        json!([{"path": "Pump", "description": "Feed pump"}, {"path": "Pump.Motor"},
               {"path": "Pump.Spare", "description": "nothing here yet"}, {"path": "Empty"},
               {"path": "Later", "description": "to be wired"}])
    );
    let names: Vec<&str> = d.tags.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        ["LEVEL", "Clash", "Pump.Speed", "Pump.Motor.Temp", "Clash.Y"],
        "the tags are imported as before"
    );
    let text = r.problems.join("\n");
    for needle in [
        "tag group 'Clash' is not kept as a group object: 'Clash' is also the name of a tag",
        "tag group '_Hidden' is not kept as a group object: it has a segment starting with '_'",
        "tag group '_System' is not kept as a group object: it starts with the reserved word '_System'",
    ] {
        assert!(text.contains(needle), "{needle}\n{text}");
    }
    // the project that is written loads, with the empty groups in it
    let out = tmp("groups-out");
    opentag_core::config::kep_import::write_outputs_v2(&mut r, &out.join("config"), &out.join("reports")).unwrap();
    let loaded = opentag_core::config::load_config(&out.join("config")).expect("the import loads as a project");
    let dev = loaded.devices().next().unwrap();
    assert_eq!(dev.groups.len(), 5);
    assert!(
        loaded.warnings.iter().any(|w| w.contains("'Clash'") && w.contains("both a tag and a tag group")),
        "{:?}",
        loaded.warnings
    );
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn the_csv_orders_suspect_groups_of_included_devices_first_and_quotes_cells() {
    let dev = json!({"common.ALLTYPES_NAME": "D", "servermain.DEVICE_ID_STRING": "192.0.2.1", "tags": [
        tag("A_1", "400001", 4), tag("A_2, \"x\"", "400001", 4), tag("P_Y", "400002", 8), tag("P_B", "400002", 8)]});
    let r = import_text("csv", &project("Modbus TCP/IP Ethernet", json!({}), dev));
    let text = same_address_csv_text(&r.same_address);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "channel,device,address,tags,dtypes,n_tags,n_pairs,classification,reason,status");
    assert!(lines[1].contains("suspect"), "{text}");
    assert!(text.contains("\"A_1 | A_2, \"\"x\"\"\""), "{text}");
}

#[test]
fn a_file_that_is_not_an_export_is_refused() {
    let d = tmp("bad");
    for (name, body) in [("a.json", "[]"), ("b.json", "{\"project\": {}}"), ("c.json", "not json")] {
        std::fs::write(d.join(name), body).unwrap();
        assert!(import_kep(&d.join(name), &defaults()).is_err(), "{name}");
    }
    assert!(import_kep(&d.join("missing.json"), &defaults()).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

// --- the files an import writes: a project (ADR-0013) ------------------------------------------------------------

#[test]
fn the_project_output_loads_and_names_its_stubs() {
    use opentag_core::config::kep_import::write_outputs_v2;
    use opentag_core::config::loader::load_config;
    let import = || import_kep(&repo("tests/fixtures/project_sample.json"), &defaults()).expect("import");
    let d2 = tmp("v2-out");
    let mut r2 = import();
    let written = write_outputs_v2(&mut r2, &d2.join("config"), &d2.join("reports")).unwrap();
    let names: Vec<String> = written.iter().map(|p| p.file_name().unwrap().to_string_lossy().to_string()).collect();
    assert_eq!(names, ["opentag.db", ".import-base.json", "same_address.csv", "import_summary.json"]);
    let loaded = load_config(&d2.join("config")).expect("the v2 import loads");
    let project: Value = opentag_core::config::store::project(&d2.join("config")).unwrap();
    assert_eq!((project["version"].clone(), project["revision"].clone()), (json!(2), json!(1)));
    assert!(project.get("streams").is_none() && !project.to_string().contains("\"write\""), "no stream, no grant");
    assert_eq!(loaded.devices().count(), 10);
    // the summary names the stubs
    assert!(!r2.summary["outputs"]["stubs"].as_array().unwrap().is_empty());
    assert_eq!(r2.summary["outputs"]["project_json"], "written");
    // a node.yaml of the operator is kept
    let d3 = tmp("v2-keep-node");
    std::fs::create_dir_all(d3.join("config")).unwrap();
    std::fs::write(d3.join("config/node.yaml"), "instance: mine\n").unwrap();
    let mut r3 = import();
    write_outputs_v2(&mut r3, &d3.join("config"), &d3.join("reports")).unwrap();
    assert_eq!(opentag_core::config::store::node_text(&d3.join("config")).unwrap(), "instance: mine\n");
    assert_eq!(r3.summary["outputs"]["node"], "existing settings kept");
    for d in [d2, d3] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn the_v2_output_refuses_a_directory_that_has_a_config() {
    use opentag_core::config::kep_import::write_outputs_v2;
    for existing in ["project.json", "poller.yaml", "devices.json", "devices_map.yaml", "overrides.yaml"] {
        let d = tmp(&format!("v2-refuse-{existing}"));
        std::fs::create_dir_all(d.join("config")).unwrap();
        std::fs::write(d.join("config").join(existing), "{}").unwrap();
        let mut r = import_kep(&repo("tests/fixtures/project_sample.json"), &defaults()).unwrap();
        let e = write_outputs_v2(&mut r, &d.join("config"), &d.join("reports")).unwrap_err().to_string();
        assert!(e.contains(existing) && e.contains("empty directory"), "{e}");
        assert!(!d.join("config/opentag.db").exists(), "nothing was written");
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn a_bacnet_ip_channel_maps_to_bacnet_ip_devices_found_by_instance() {
    let tag = |name: &str, address: &str, kind: i64| json!({"common.ALLTYPES_NAME": name, "servermain.TAG_ADDRESS": address, "servermain.TAG_DATA_TYPE": kind});
    let device = |name: &str, id: &str| {
        json!({"common.ALLTYPES_NAME": name, "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "BACnet/IP",
               "servermain.DEVICE_ID_STRING": id,
               "tags": [tag("ZoneTemp", "AnalogInput.1.PresentValue", 8), tag("Fan", "BinaryValue.2.PresentValue COV", 1)]})
    };
    let project = json!({"project": {"channels": [{
        "common.ALLTYPES_NAME": "BMS", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "BACnet/IP",
        "bacnet.CHANNEL_IP_ADDRESS_OF_REMOTE_BBMD": "192.0.2.1",
        "devices": [device("AHU1", "1201"), device("Odd", "<192.0.2.9>.1")]}]}});
    let r = import_text("bacnet", &project);
    let channels = serde_json::to_value(&r.devices_file.channels).unwrap();
    let d = &channels[0]["devices"][0];
    assert_eq!(d["driver"], "bacnet_ip");
    assert_eq!((&d["host"], &d["port"]), (&json!("255.255.255.255"), &json!(47808)));
    assert_eq!(d["params"], json!({"device_instance": 1201, "discover": true}));
    assert_eq!(d["source"]["kep_bacnet"]["bacnet.CHANNEL_IP_ADDRESS_OF_REMOTE_BBMD"], "192.0.2.1");
    let tags: Vec<(&str, &str, &str)> = d["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t["address"].as_str().unwrap(), t["dtype"].as_str().unwrap()))
        .collect();
    assert_eq!(
        tags,
        [("ZoneTemp", "AnalogInput.1.PresentValue", "float32"), ("Fan", "BinaryValue.2.PresentValue COV", "bool")]
    );
    assert_eq!(channels[0]["devices"].as_array().unwrap().len(), 1, "a device without an instance is left out");
    assert!(r.problems.iter().any(|p| p.contains("BMS/AHU1") && p.contains("discover=true")), "{:?}", r.problems);
    let excluded = serde_json::to_string(&r.summary).unwrap();
    assert!(excluded.contains("no usable BACnet device instance"), "{excluded}");
}

#[test]
fn an_snmp_channel_maps_to_snmp_devices_without_its_secrets() {
    let tag = |name: &str, address: &str, kind: i64| json!({"common.ALLTYPES_NAME": name, "servermain.TAG_ADDRESS": address, "servermain.TAG_DATA_TYPE": kind});
    let project = json!({"project": {"channels": [{
        "common.ALLTYPES_NAME": "NET", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "SNMP",
        "devices": [{"common.ALLTYPES_NAME": "SW1", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "SNMP",
                     "servermain.DEVICE_ID_STRING": "<192.0.2.20>", "snmp.DEVICE_SNMP_VERSION": "SNMPv2c",
                     "snmp.DEVICE_COMMUNITY_NAME": "s3cret-comm", "snmp.DEVICE_PORT_NUMBER": 1161,
                     "tags": [tag("Up", "1.3.6.1.2.1.1.3.0", 5), tag("Descr", "1.3.6.1.2.1.1.1.0", 11)]}]}]}});
    let r = import_text("snmp", &project);
    let channels = serde_json::to_value(&r.devices_file.channels).unwrap();
    let d = &channels[0]["devices"][0];
    assert_eq!(
        (d["driver"].as_str(), d["host"].as_str(), d["port"].as_i64()),
        (Some("snmp"), Some("192.0.2.20"), Some(1161))
    );
    assert_eq!(d["params"], json!({"version": "2c"}));
    assert_eq!(d["tags"].as_array().unwrap().len(), 2);
    let everything = serde_json::to_string(&(&channels, &r.problems)).unwrap();
    assert!(
        !everything.contains("s3cret-comm"),
        "the community of the export must not reach the project or the report"
    );
    assert!(r.problems.iter().any(|p| p.contains("NET/SW1") && p.contains("community_env")), "{:?}", r.problems);
}

#[test]
fn a_twincat_channel_maps_to_ads_devices_by_net_id_or_address() {
    let tag = |name: &str, address: &str, kind: i64| json!({"common.ALLTYPES_NAME": name, "servermain.TAG_ADDRESS": address, "servermain.TAG_DATA_TYPE": kind});
    let project = json!({"project": {"channels": [{
        "common.ALLTYPES_NAME": "PLC", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "Beckhoff TwinCAT",
        "devices": [
            {"common.ALLTYPES_NAME": "A", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "Beckhoff TwinCAT",
             "servermain.DEVICE_ID_STRING": "<192.0.2.30.1.1>",
             "tags": [tag("Count", "MAIN.nCounter", 7), tag("Temp", "GVL.rTemp", 8)]},
            {"common.ALLTYPES_NAME": "B", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "Beckhoff TwinCAT",
             "servermain.DEVICE_ID_STRING": "192.0.2.31", "tags": [tag("X", "MAIN.x", 1)]},
            {"common.ALLTYPES_NAME": "C", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "Beckhoff TwinCAT",
             "servermain.DEVICE_ID_STRING": "plc7.example.invalid", "tags": []}]}]}});
    let r = import_text("ads", &project);
    let channels = serde_json::to_value(&r.devices_file.channels).unwrap();
    let devices = channels[0]["devices"].as_array().unwrap();
    let get = |n: &str| devices.iter().find(|d| d["name"] == n).unwrap_or_else(|| panic!("{n}: {devices:?}"));
    let a = get("A");
    assert_eq!(
        (a["driver"].as_str(), a["host"].as_str(), a["port"].as_i64()),
        (Some("ads"), Some("192.0.2.30"), Some(48898))
    );
    assert_eq!(a["params"], json!({"ams_net_id": "192.0.2.30.1.1"}));
    assert_eq!(a["tags"][0]["address"], "MAIN.nCounter");
    let b = get("B");
    assert_eq!((b["host"].as_str(), b["params"].clone()), (Some("192.0.2.31"), json!({})));
    assert!(r.problems.iter().any(|p| p.contains("PLC/A") && p.contains("AMS NetId")), "{:?}", r.problems);
    assert!(r.problems.iter().any(|p| p.contains("PLC/C") && p.contains("params.ams_net_id")), "{:?}", r.problems);
}

#[test]
fn an_iec104_channel_maps_to_iec104_devices_and_says_what_it_did_not_verify() {
    let tag = |name: &str, address: &str| json!({"common.ALLTYPES_NAME": name, "servermain.TAG_ADDRESS": address, "servermain.TAG_DATA_TYPE": 8});
    let project = json!({"project": {"channels": [{
        "common.ALLTYPES_NAME": "RTU", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "IEC 60870-5-104 Client",
        "iec_60870_5_104_master.CHANNEL_DESTINATION_HOST": "192.0.2.50",
        "iec_60870_5_104_master.CHANNEL_DESTINATION_PORT": 2405,
        "devices": [
            {"common.ALLTYPES_NAME": "S47", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "IEC 60870-5-104 Client",
             "servermain.DEVICE_ID_STRING": "47", "tags": [tag("U", "47.1001")]},
            {"common.ALLTYPES_NAME": "S0", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "IEC 60870-5-104 Client",
             "servermain.DEVICE_ID_STRING": "x", "tags": []}]}]}});
    let r = import_text("iec104", &project);
    let channels = serde_json::to_value(&r.devices_file.channels).unwrap();
    let devices = channels[0]["devices"].as_array().unwrap();
    let a = devices.iter().find(|d| d["name"] == "S47").unwrap();
    assert_eq!(
        (a["driver"].as_str(), a["host"].as_str(), a["port"].as_i64()),
        (Some("iec104"), Some("192.0.2.50"), Some(2405))
    );
    assert_eq!(a["params"], json!({"common_addresses": [47]}));
    assert!(r.problems.iter().any(|p| p.contains("RTU/S47") && p.contains("not verified")), "{:?}", r.problems);
    assert!(r.problems.iter().any(|p| p.contains("RTU/S0") && p.contains("no common address")), "{:?}", r.problems);
}

/// One IEC 104 device of a synthetic project, and its lines of the report.
fn iec104(name: &str, channel: serde_json::Value, device: serde_json::Value) -> (serde_json::Value, Vec<String>) {
    let mut ch = json!({"common.ALLTYPES_NAME": "RTU", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "IEC 60870-5-104 Client",
        "iec_60870_5_104_master.CHANNEL_DESTINATION_HOST": "192.0.2.50"});
    let mut dev = json!({"common.ALLTYPES_NAME": "S", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "IEC 60870-5-104 Client",
        "iec_60870_5_104_master.DEVICE_COMMON_ADDRESS": 3});
    for (into, from) in [(&mut ch, channel), (&mut dev, device)] {
        for (k, v) in from.as_object().unwrap() {
            into[format!("iec_60870_5_104_master.{k}")] = v.clone();
        }
    }
    ch["devices"] = json!([dev]);
    let r = import_text(name, &json!({"project": {"channels": [ch]}}));
    let channels = serde_json::to_value(&r.devices_file.channels).unwrap();
    (channels[0]["devices"][0]["params"].clone(), r.problems)
}

#[test]
fn the_link_and_the_interrogation_periods_of_an_iec104_channel_are_imported() {
    let (params, problems) = iec104(
        "iec104-link",
        json!({"CHANNEL_CONNECT_TIMEOUT": 3, "CHANNEL_COT_SIZE": 2, "CHANNEL_ORIGINATOR_ADDRESS": 7, "CHANNEL_T1_SEC": 20,
               "CHANNEL_T2_SEC": 12, "CHANNEL_T3_SEC": 25, "CHANNEL_K": 10, "CHANNEL_W": 6}),
        json!({"DEVICE_PERIODIC_GI_INTERVAL": 720, "DEVICE_PERIODIC_CI_INTERVAL": 0, "DEVICE_GI_INITIALIZATION": 2,
               "DEVICE_CI_INITIALIZATION": 2, "DEVICE_TIME_SYNC_INITIALIZATION": 0, "DEVICE_TEST_PROCEDURE": false}),
    );
    assert_eq!(
        params,
        json!({"common_addresses": [3], "originator_address": 7, "k": 10, "w": 6, "t0_s": 3, "t1_s": 20, "t2_s": 12,
               "t3_s": 25, "gi_interval_s": 43200, "counter_interval_s": 0})
    );
    assert!(!problems.iter().any(|p| p.contains("never sends") || p.contains("standard value")), "{problems:?}");
}

#[test]
fn an_iec104_setting_that_would_send_something_to_the_station_goes_into_the_report_only() {
    let (params, problems) = iec104(
        "iec104-sync",
        json!({"CHANNEL_COT_SIZE": 1}),
        json!({"DEVICE_TIME_SYNC_INITIALIZATION": 2, "DEVICE_TEST_PROCEDURE": true, "DEVICE_GI_INITIALIZATION": 0}),
    );
    assert_eq!(params, json!({"common_addresses": [3]}));
    for said in [
        "DEVICE_TIME_SYNC_INITIALIZATION",
        "DEVICE_TEST_PROCEDURE",
        "one octet",
        "no general interrogation",
        "time_zone",
    ] {
        assert!(problems.iter().any(|p| p.contains(said)), "{said}: {problems:?}");
    }
}

#[test]
fn an_iec104_setting_the_driver_would_refuse_is_left_at_its_default_and_told() {
    let (params, problems) = iec104(
        "iec104-refused",
        json!({"CHANNEL_K": 5, "CHANNEL_T1_SEC": 8, "CHANNEL_T3_SEC": 0}),
        json!({"DEVICE_PERIODIC_GI_INTERVAL": 50000}),
    );
    // w is 8 and t2 is 10 when the export does not say: above this k, and not below this t1
    assert_eq!(params, json!({"common_addresses": [3]}));
    for said in
        ["W 8 is above K 5", "T2 10 s is not below T1 8 s", "CHANNEL_T3_SEC 0", "DEVICE_PERIODIC_GI_INTERVAL 50000"]
    {
        assert!(problems.iter().any(|p| p.contains(said)), "{said}: {problems:?}");
    }
}

#[test]
fn a_bacnet_device_id_names_the_network_and_the_instance() {
    let device = |name: &str, id: &str| {
        json!({"common.ALLTYPES_NAME": name, "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "BACnet/IP",
               "servermain.DEVICE_ID_STRING": id, "tags": []})
    };
    let project = |local: serde_json::Value| {
        json!({"project": {"channels": [{
            "common.ALLTYPES_NAME": "BMS", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "BACnet/IP",
            "bacnet.CHANNEL_NETWORK_NUMBER": local,
            "devices": [device("A", "1.100"), device("B", "20.7"), device("C", "0.7"), device("D", "1.4194303")]}]}})
    };
    let params = |r: &opentag_core::config::kep_import::ImportResult| {
        let channels = serde_json::to_value(&r.devices_file.channels).unwrap();
        let of = |d: &serde_json::Value| (d["name"].as_str().unwrap().to_string(), d["params"].clone());
        channels[0]["devices"].as_array().unwrap().iter().map(of).collect::<Vec<_>>()
    };
    let r = import_text("bacnet-id", &project(json!(1)));
    assert_eq!(
        params(&r),
        [
            ("A".to_string(), json!({"device_instance": 100, "discover": true})),
            ("B".to_string(), json!({"device_instance": 7, "discover": true, "network": 20})),
        ],
        "C and D name no device"
    );
    assert!(r.problems.iter().any(|p| p.contains("BMS/B") && p.contains("network 20")), "{:?}", r.problems);
    // the channel itself is on network 20
    let r = import_text("bacnet-id-20", &project(json!(20)));
    assert_eq!(params(&r)[0].1["network"], json!(1));
    assert_eq!(params(&r)[1].1, json!({"device_instance": 7, "discover": true}));
}

#[test]
fn the_scan_mode_of_a_device_is_imported() {
    let device = |name: &str, mode: i64| {
        json!({"common.ALLTYPES_NAME": name, "servermain.DEVICE_ID_STRING": "<192.0.2.10>.1", "servermain.DEVICE_MODEL": 0,
               "servermain.DEVICE_SCAN_MODE": mode, "servermain.DEVICE_SCAN_MODE_RATE_MS": 2000,
               "tags": [{"common.ALLTYPES_NAME": "T", "servermain.TAG_ADDRESS": "400001", "servermain.TAG_DATA_TYPE": 5,
                         "servermain.TAG_SCAN_RATE_MILLISECONDS": 500}]})
    };
    let devices = vec![device("Clients", 0), device("AtMost", 1), device("AtRate", 2), device("Demand", 3)];
    let project = json!({"project": {"channels": [
        {"common.ALLTYPES_NAME": "C", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "Modbus TCP/IP Ethernet", "devices": devices}]}});
    let r = import_text("scan-mode", &project);
    let got = serde_json::to_value(&r.devices_file).unwrap();
    let of = |i: usize| {
        let d = &got["channels"][0]["devices"][i];
        (d["scan_mode"].clone(), d["tags"][0]["scan_ms"].clone())
    };
    // the tag's own rate stays, so a node that is imported reads what it read before
    assert_eq!(of(0), (json!("client"), json!(500)));
    assert_eq!(of(1), (Value::Null, json!(500)), "periodic is the default and not written");
    assert_eq!(of(2), (Value::Null, Value::Null));
    assert_eq!(of(3), (json!("demand"), json!(500)));
    let said: Vec<&String> = r.problems.iter().filter(|p| p.contains("scan_mode")).collect();
    assert!(said.len() == 1 && said[0].starts_with("C/Demand: "), "{said:?}");
}

#[test]
fn the_descriptions_of_a_channel_and_a_device_are_imported() {
    let text = "common.ALLTYPES_DESCRIPTION";
    let dev = json!({"common.ALLTYPES_NAME": "D", "servermain.DEVICE_ID_STRING": "192.0.2.1", text: "Pump station PLC",
                     "tags": [tag("LEVEL", "400001", 4)]});
    let r = import_text("described", &project("Modbus TCP/IP Ethernet", json!({text: "Intake, building 1"}), dev));
    let ch = &r.devices_file.channels[0];
    assert_eq!(ch.description.as_deref(), Some("Intake, building 1"));
    assert_eq!(ch.devices[0].description.as_deref(), Some("Pump station PLC"));

    let dev = json!({"common.ALLTYPES_NAME": "D", "servermain.DEVICE_ID_STRING": "192.0.2.1", text: "",
                     "tags": [tag("LEVEL", "400001", 4)]});
    let r = import_text("undescribed", &project("Modbus TCP/IP Ethernet", json!({}), dev));
    let ch = &r.devices_file.channels[0];
    assert_eq!((&ch.description, &ch.devices[0].description), (&None, &None), "an empty text is none");
}

/// #215: the addresses of PTC's manual (2025, pages 18 to 23) become opentag's.
#[test]
fn the_tags_of_an_iec104_device_get_opentags_addresses() {
    let tag = |name: &str, address: &str, code: i64| json!({"common.ALLTYPES_NAME": name, "servermain.TAG_ADDRESS": address, "servermain.TAG_DATA_TYPE": code});
    let project = json!({"project": {"channels": [{
        "common.ALLTYPES_NAME": "RTU", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "IEC 60870-5-104 Client",
        "iec_60870_5_104_master.CHANNEL_DESTINATION_HOST": "192.0.2.50",
        "devices": [{"common.ALLTYPES_NAME": "S", "servermain.MULTIPLE_TYPES_DEVICE_DRIVER": "IEC 60870-5-104 Client",
            "iec_60870_5_104_master.DEVICE_COMMON_ADDRESS": 3, "tags": [
                tag("U", "M_ME_FV.700.CurrentValue", -1), tag("Breaker", "M_DP.200.VALUE", 2),
                tag("Since", "M_DP.200.TIMESTAMP", -1), tag("Energy", "M_IT.800.Value", 6),
                tag("Open", "C_SC.2100.DIRECTVALUE", -1), tag("Ask", "Command.GI", 1),
                tag("Cause", "M_DP.200.COT", -1), tag("Own", "3.1001", 8)]}]}]}});
    let r = import_text("iec104-tags", &project);
    let channels = serde_json::to_value(&r.devices_file.channels).unwrap();
    let tags: Vec<_> = channels[0]["devices"][0]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            let enabled = t["enabled"].as_bool().unwrap_or(true);
            (t["name"].as_str().unwrap(), t["address"].as_str().unwrap(), t["dtype"].as_str().unwrap(), enabled)
        })
        .collect();
    assert_eq!(
        tags,
        [
            ("U", "700.NC", "float32", true),
            ("Breaker", "200.DP", "int8", true),
            ("Since", "200.DP.TIME", "date", true),
            ("Energy", "800.IT", "int32", true),
            ("Open", "C_SC.2100.DIRECTVALUE", "bool", false),
            ("Ask", "Command.GI", "bool", false),
            ("Cause", "M_DP.200.COT", "uint16", false),
            ("Own", "3.1001", "float32", true),
        ]
    );
    for said in ["2 tag(s) imported disabled, because the address is a command", "cause of transmission", "'Own'"] {
        assert!(r.problems.iter().any(|p| p.contains(said)), "{said}: {:?}", r.problems);
    }
}
