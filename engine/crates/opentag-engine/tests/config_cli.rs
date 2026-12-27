//! `opentag-engine config` against a real engine (ADR-0024): what it shows, changes, brings in and goes back to, and that the audit log
//! of the running engine has it. Simulator devices only.

use std::fs;

use opentag_testkit::wait::until;
use serde_json::json;

mod common;
use common::Node;

fn channels() -> serde_json::Value {
    let tag = json!({"name": "a", "address": "RAMP(1000,0,100,1)", "dtype": "float32"});
    json!([{"name": "Line", "devices": [{"id": "Line/PLC", "channel": "Line", "name": "PLC", "driver": "simulator", "host": "127.0.0.1", "port": 502, "tags": [tag]}]}])
}

fn ok(n: &Node, args: &[&str]) -> String {
    let (code, said) = n.cli(args);
    assert_eq!(code, 0, "{args:?}: {said}");
    said
}

#[test]
fn settings_change_on_the_command_line_and_the_running_engine_records_it() {
    let mut n = Node::prepare_channels("config-cli", channels());
    n.start();
    assert_eq!(ok(&n, &["config", "get", "mqtt.port"]).trim(), "1");
    ok(&n, &["config", "set", "log_level", "DEBUG"]);
    assert_eq!(ok(&n, &["config", "get", "log_level"]).trim(), "DEBUG");
    assert_ne!(n.cli(&["config", "set", "mqtt.port", "many"]).0, 0, "what the engine would not start with is refused");
    ok(&n, &["config", "unset", "log_level"]);
    until("the audit log to have both", 15, || {
        n.audit_lines().iter().filter(|l| l["action"] == "node.settings.update" && l["via"] == "cli").count() == 2
    });
    assert!(n.audit_verify());
    assert!(ok(&n, &["config", "history"]).contains("node.settings.update"));
}

#[test]
fn a_configuration_goes_out_as_files_comes_back_in_and_goes_back_a_version() {
    let mut n = Node::prepare_channels("config-files", channels());
    n.start();
    let out = n.dir.join("out");
    let path = out.to_str().unwrap();
    ok(&n, &["config", "export", "--out", path]);
    assert_ne!(n.cli(&["config", "export", "--out", path]).0, 0, "files that are there are not overwritten");
    let first = n.versions()[0].id;
    let project = fs::read_to_string(out.join("project.json")).unwrap();
    fs::write(out.join("project.json"), project.replace("\"Line\"", "\"Hall\"")).unwrap();
    ok(&n, &["config", "import", out.join("project.json").to_str().unwrap()]);
    assert!(ok(&n, &["config", "show", "project.json"]).contains("Hall"));
    ok(&n, &["config", "restore", &first.to_string()]);
    let now = ok(&n, &["config", "show", "project.json"]);
    assert!(now.contains("Line") && !now.contains("Hall"), "{now}");
    assert_eq!(n.versions().len(), 3, "going back is a version too");
}
