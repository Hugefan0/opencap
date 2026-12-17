//! Project v2 (`project.json` + `node.yaml`, ADR-0013, #186): the loader takes the project as
//! written and only runs the finalize steps; v1 files beside it are ignored with a warning.

use std::path::{Path, PathBuf};

use opencap_core::config::loader::{NODE_FILE, PROJECT_FILE};
use opencap_core::config::{config_revision, is_v2, load_config, ConfigError};
use serde_json::{json, Value};

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opencap-v2-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn project() -> Value {
    json!({"version": 2, "revision": 4, "name": "plant-a", "title": "Plant A", "channels": [
    {"name": "Site 001", "devices": [
        {"id": "Site 001/8 PUMP", "channel": "Site 001", "name": "8 PUMP", "driver": "modbus_tcp",
         "host": "192.0.2.1", "port": 502, "publish": {"sub_device_id": "SUB_8"},
         "tags": [{"name": "FLOW_1", "address": "400045", "dtype": "float32"}]},
        {"id": "Site 001/9 PUMP", "channel": "Site 001", "name": "9 PUMP", "driver": "modbus_tcp",
         "host": "192.0.2.2", "port": 502, "publish": {"topic": "x/y", "sub_device_id": "SUB_8"}, "tags": []},
        {"id": "Site 001/COM", "channel": "Site 001", "name": "COM", "driver": "modbus_rtu",
         "host": "COM3", "port": 0, "params": {"transport": "unmapped", "com_port": "COM3"}, "tags": []}
    ]}]})
}

fn write(d: &Path, name: &str, text: impl ToString) {
    std::fs::write(d.join(name), text.to_string()).unwrap();
}

#[test]
fn a_project_is_read_as_written_and_finalized() {
    let d = dir("load");
    write(&d, PROJECT_FILE, project());
    write(&d, NODE_FILE, "instance: edge-7\nmqtt: {topic_prefix: Acme/plant-1}\n");
    // v1 files beside it are ignored: this override would disable the pump if it were applied
    write(&d, "devices.json", json!({"channels": []}));
    write(&d, "overrides.yaml", "devices:\n  Site 001/8 PUMP: {enabled: false}\n");
    write(&d, "poller.yaml", "instance: old\n");
    assert!(is_v2(&d));
    let cfg = load_config(&d).unwrap();
    assert_eq!(cfg.poller.instance, "edge-7");
    assert_eq!((cfg.project_name.as_deref(), cfg.project_title.as_str()), (Some("plant-a"), "Plant A"));
    let devs = &cfg.channels[0].devices;
    assert!(devs[0].enabled, "overrides.yaml is not applied to a project v2");
    assert_eq!(devs[0].publish.topic.as_deref(), Some("Acme/plant-1/site_001/8_pump/data"));
    assert_eq!(devs[1].publish.topic.as_deref(), Some("x/y"), "a topic set in the project is kept");
    assert!(!devs[2].enabled, "an unmapped serial line is disabled");
    assert_eq!(
        cfg.warnings,
        [
            "poller.yaml is not read: project.json and node.yaml are the configuration",
            "devices.json is not read: project.json and node.yaml are the configuration",
            "overrides.yaml is not read: project.json and node.yaml are the configuration",
            "Site 001/COM: COM3 is not mapped to a transport (transport: unmapped); device skipped. Set params.transport, host and port in project.json",
            "1 device(s) without SubDeviceId (publish.sub_device_id unset in project.json): Site 001/COM",
            "SubDeviceId 'SUB_8' is used by 2 devices: Site 001/8 PUMP, Site 001/9 PUMP",
        ]
    );
}

#[test]
fn without_node_yaml_the_node_has_its_defaults_and_poller_yaml_is_not_read() {
    let d = dir("nonode");
    write(&d, PROJECT_FILE, project());
    write(&d, "poller.yaml", "instance: from-poller\n");
    let cfg = load_config(&d).unwrap();
    assert_eq!(cfg.poller.instance, opencap_core::config::PollerConfig::default().instance);
    assert_eq!(cfg.warnings[0], "poller.yaml is not read: project.json and node.yaml are the configuration");
}

#[test]
fn naming_rules_are_errors_in_a_project() {
    let d = dir("names");
    let mut p = project();
    p["channels"][0]["name"] = json!("_Spare");
    write(&d, PROJECT_FILE, &p);
    let ConfigError::Invalid(e) = load_config(&d).unwrap_err() else { panic!("not Invalid") };
    assert!(e.starts_with("project.json: channel name '_Spare' starts with '_'"), "{e}");
    assert!(e.ends_with("names starting with '_' are reserved for system tags"), "{e}");
}

#[test]
fn bad_versions_and_documents_are_refused_with_the_path() {
    let d = dir("bad");
    for (doc, want) in [
        (json!({"version": 1, "channels": []}), "version 1, a project v2 needs \"version\": 2"),
        (json!({"channels": []}), "version None, a project v2 needs \"version\": 2"),
        (json!({"version": 2, "channels": [], "colour": "x"}), "unknown field"),
        (json!({"version": 2, "revision": -1, "channels": []}), "greater than or equal to 0"),
    ] {
        write(&d, PROJECT_FILE, doc);
        let e = load_config(&d).unwrap_err().to_string();
        assert!(e.contains("project.json") && e.contains(want), "{want}: {e}");
    }
    write(&d, PROJECT_FILE, "{nope");
    assert!(load_config(&d).unwrap_err().to_string().contains("invalid JSON"));
}

#[test]
fn the_revision_of_a_project_covers_project_json_and_node_yaml() {
    let d = dir("rev");
    write(&d, PROJECT_FILE, project());
    let a = config_revision(&d);
    write(&d, "overrides.yaml", "devices: {}\n");
    assert_eq!(config_revision(&d), a, "v1 files are not part of a project's revision");
    write(&d, NODE_FILE, "instance: n\n");
    assert_ne!(config_revision(&d), a);
}

/// RFC 0002 step 3: grants are part of the schema, validated at load, and have no effect yet.
#[test]
fn a_project_with_grants_loads_with_one_warning_per_grant_and_nothing_else_changes() {
    let d = std::env::temp_dir().join(format!("opencap-grants-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let fx: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../tests/conformance/config/valid/project_write_grants.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let with = fx["data"].to_string();
    std::fs::write(d.join("project.json"), &with).unwrap();
    std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
    let loaded = opencap_core::config::load_config(&d).expect("a project with grants loads");
    let grant_warnings: Vec<_> = loaded.warnings.iter().filter(|w| w.contains("Plant A/PLC1#SPEED_SP")).collect();
    // node.yaml says nothing about writes: the interface is not enabled here, and no build has a write path yet
    // (a build with the `writes` feature has a write path, so only the interface warning is left)
    let expected = if cfg!(feature = "writes") { 1 } else { 2 };
    assert_eq!(grant_warnings.len(), expected, "{:?}", loaded.warnings);
    assert_eq!(grant_warnings.iter().any(|w| w.contains("no write feature")), !cfg!(feature = "writes"));
    // the same project without the grant: same devices, no such warning
    let mut plain = fx["data"].clone();
    plain["channels"][0]["devices"][0]["tags"][0].as_object_mut().unwrap().remove("write");
    plain["channels"][0]["devices"][0].as_object_mut().unwrap().remove("writes");
    std::fs::write(d.join("project.json"), plain.to_string()).unwrap();
    let bare = opencap_core::config::load_config(&d).unwrap();
    assert!(bare.warnings.iter().all(|w| !w.contains("SPEED_SP")));
    assert_eq!(
        loaded.channels[0].devices[0].tags.len(),
        bare.channels[0].devices[0].tags.len(),
        "a grant changes nothing that is read"
    );
    // a grant the schema refuses stops the load
    let mut broken = fx["data"].clone();
    broken["channels"][0]["devices"][0]["tags"][0]["write"]["min"] = serde_json::Value::Null;
    std::fs::write(d.join("project.json"), broken.to_string()).unwrap();
    let e = opencap_core::config::load_config(&d).unwrap_err().to_string();
    assert!(e.contains("needs min and max"), "{e}");
    // the node's switch is validated from node.yaml
    std::fs::write(d.join("project.json"), &with).unwrap();
    std::fs::write(d.join("node.yaml"), "writes:\n  enabled: true\n  interfaces: [opcua_server]\n").unwrap();
    let e = opencap_core::config::load_config(&d).unwrap_err().to_string();
    assert!(e.contains("not in this node's writes.interfaces"), "{e}");
    let _ = std::fs::remove_dir_all(&d);
}

/// RFC 0006 P1: streams are part of the schema, checked against the node's connections at load, and run nowhere yet.
#[test]
fn streams_are_checked_against_the_nodes_connections_and_limits() {
    let d = std::env::temp_dir().join(format!("opencap-streams-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let conf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/conformance/config/valid");
    let read = |f: &str| -> Value { serde_json::from_str(&std::fs::read_to_string(conf.join(f)).unwrap()).unwrap() };
    let project = read("project_streams.json")["data"].clone();
    let node = read("node_connections.json")["data"].clone();
    write(&d, PROJECT_FILE, project.to_string());
    write(&d, NODE_FILE, serde_yaml_ng::to_string(&node).unwrap());
    let loaded = load_config(&d).expect("a project with streams loads");
    let stream_warnings: Vec<_> = loaded.warnings.iter().filter(|w| w.starts_with("stream ")).collect();
    assert!(stream_warnings.is_empty(), "streams that run are no warning: {:?}", loaded.warnings);
    // streams change nothing that is read
    let mut plain = project.clone();
    plain.as_object_mut().unwrap().remove("streams");
    write(&d, PROJECT_FILE, plain.to_string());
    let bare = load_config(&d).unwrap();
    assert_eq!(loaded.channels[0].devices.len(), bare.channels[0].devices.len());
    assert!(bare.warnings.iter().all(|w| !w.starts_with("stream ")));
    // a sink that names a connection the node does not have stops the load, and the message names both
    write(&d, PROJECT_FILE, project.to_string());
    let mut no_conn = node.clone();
    no_conn["connections"].as_object_mut().unwrap().remove("erp-broker");
    write(&d, NODE_FILE, serde_yaml_ng::to_string(&no_conn).unwrap());
    let e = load_config(&d).unwrap_err().to_string();
    assert!(
        e.contains("streams[1] (hourly-report).sink.connection")
            && e.contains("erp-broker")
            && e.contains("known: erp, exports, historian"),
        "{e}"
    );
    // more streams than the node allows
    let mut few = node.clone();
    few["streams"]["max_streams"] = json!(2);
    write(&d, NODE_FILE, serde_yaml_ng::to_string(&few).unwrap());
    let e = load_config(&d).unwrap_err().to_string();
    assert!(e.contains("max_streams"), "{e}");
    // the switch off: still loads, says so
    let mut off = node.clone();
    off["streams"]["enabled"] = json!(false);
    write(&d, NODE_FILE, serde_yaml_ng::to_string(&off).unwrap());
    assert!(load_config(&d).unwrap().warnings.iter().any(|w| w.contains("streams.enabled is false")));
    // connections are the node's: a project cannot carry them
    let mut smuggled = project.clone();
    smuggled["connections"] = node["connections"].clone();
    write(&d, PROJECT_FILE, smuggled.to_string());
    write(&d, NODE_FILE, serde_yaml_ng::to_string(&node).unwrap());
    let e = load_config(&d).unwrap_err().to_string();
    assert!(e.contains("connections") && e.contains("unknown field"), "{e}");
    std::fs::remove_dir_all(&d).unwrap();
}

/// The Kafka and NATS sinks: the fixtures' streams load against the fixtures' connections, a sink on a connection of the
/// other kind is refused with both named, and a node file written in YAML (the secrets are variable names) reads back.
#[test]
fn kafka_and_nats_streams_load_against_their_connections_and_no_other() {
    let d = std::env::temp_dir().join(format!("opencap-streams-brokers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let conf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/conformance/config/valid");
    let read = |f: &str| -> Value { serde_json::from_str(&std::fs::read_to_string(conf.join(f)).unwrap()).unwrap() };
    let project = read("project_streams_brokers.json")["data"].clone();
    let node = read("node_connections_brokers.json")["data"].clone();
    write(&d, PROJECT_FILE, project.to_string());
    write(&d, NODE_FILE, serde_yaml_ng::to_string(&node).unwrap());
    let loaded = load_config(&d).expect("a project with Kafka and NATS streams loads");
    assert_eq!(loaded.streams.len(), 3);
    assert_eq!(loaded.poller.connections.len(), 6);
    // a Kafka stream pointed at the NATS connection
    let mut wrong = project.clone();
    wrong["streams"][0]["sink"]["connection"] = json!("bus");
    write(&d, PROJECT_FILE, wrong.to_string());
    let e = load_config(&d).unwrap_err().to_string();
    assert!(
        e.contains("streams[0] (to-kafka).sink.connection")
            && e.contains("\"bus\" is a nats connection, the sink is kafka"),
        "{e}"
    );
    // and a NATS stream pointed at a Kafka connection
    let mut wrong = project.clone();
    wrong["streams"][2]["sink"]["connection"] = json!("events-kafka");
    write(&d, PROJECT_FILE, wrong.to_string());
    let e = load_config(&d).unwrap_err().to_string();
    assert!(e.contains("\"events-kafka\" is a kafka connection, the sink is nats"), "{e}");
    // a login with a literal password is not a field of the connection: the node file does not load
    write(&d, PROJECT_FILE, project.to_string());
    let mut secret = node.clone();
    secret["connections"]["secure-kafka"]["password"] = json!("hunter2");
    write(&d, NODE_FILE, serde_yaml_ng::to_string(&secret).unwrap());
    let e = load_config(&d).unwrap_err().to_string();
    assert!(e.contains("unknown field") && e.contains("password"), "{e}");
    std::fs::remove_dir_all(&d).unwrap();
}
