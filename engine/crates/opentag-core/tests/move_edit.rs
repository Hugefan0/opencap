//! Another name for a channel or a device, and a device in another channel: what names a path below it follows in the same
//! version, or nothing changes (D-765).

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{actor, audited, broken_audit, directory, project, project_text, put, with_sections};
use opentag_core::config::audit::AuditLog;
use opentag_core::config::move_edit::Rename;
use opentag_core::config::writes::{ConfigWriter, Outcome, WriteFailure};
use opentag_core::config::{config_revision, load_config, store};
use serde_json::{json, Value};

const A: &str = "Plant A/PLC1";
const B: &str = "Plant B/PLC2";

const SETTINGS: &str = "# my node
instance: t
connections:
  broker: {type: mqtt, host: 192.0.2.31}
logger:
  destinations:
    files: {type: csv, directory: data/logs}
# for the control room
modbus_server:
  enabled: true
  map:
    - {tag: Plant A.PLC1.Pump.Speed, table: holding, address: 0, type: int16} # the pump
    - {tag: Plant B.PLC2.Y, table: holding, address: 10, type: int16}
opcua_server:
  enabled: true
  anonymous: true
sparkplug:
  enabled: true
  devices:
    Plant A/PLC1: pump-house
";

fn tag(name: &str, n: u32) -> Value {
    json!({"name": name, "address": n.to_string(), "dtype": "int16"})
}

fn stream(id: &str, include: Value, exclude: Value) -> Value {
    json!({"id": id, "select": {"include": include, "exclude": exclude}, "trigger": {"kind": "on_change"},
           "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
           "sink": {"type": "mqtt", "connection": "broker", "topic": "t/{{device.name | slug}}"}})
}

/// Everything that can name a tag, once for `Plant A` and with a pattern that has its name.
fn named() -> Value {
    json!({
        "alarms": [{"id": "a1", "tag": "Plant A/PLC1/Pump.Speed", "type": "digital", "state": true},
                   {"id": "a2", "tag": "Plant B/PLC2/Y", "type": "digital", "state": true}],
        "derived": [
            {"id": "sum", "path": "Plant A/Calc/SUM", "dtype": "float64", "kind": "totalizer", "per": "hour", "rate": "a",
             "inputs": {"a": "Plant A/PLC1/LEVEL"}},
            {"id": "twice", "path": "Derived/Calc/TWICE", "dtype": "float64", "inputs": {"s": "Plant A/Calc/SUM"},
             "expression": "s * 2"}],
        "streams": [stream("all", json!(["Plant A/**", "group:Plant A/PLC1/Pump", "device:Plant A/PLC1"]),
                           json!(["Plant A/PLC1/Spare"]))],
        "log_groups": [{"id": "wide", "select": {"include": ["Plant A/PLC1/Spare"]},
                        "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "files", "table": "w",
                        "layout": "wide", "columns": {"Plant A/PLC1/Spare": "spare"}}]
    })
}

fn setup(name: &str, extra: &Value) -> (PathBuf, ConfigWriter, AuditLog) {
    let dev = |channel: &str, n: &str, tags: Vec<Value>| {
        json!({"id": format!("{channel}/{n}"), "channel": channel, "name": n, "driver": "simulator",
               "host": "192.0.2.1", "port": 502, "tags": tags})
    };
    let plants = json!({"version": 2, "revision": 3, "name": "p", "title": "T", "channels": [
        {"name": "Plant A", "devices": [dev("Plant A", "PLC1",
            vec![tag("LEVEL", 1), tag("Pump.Speed", 2), tag("Pump.Run", 3), tag("Spare", 4)])]},
        {"name": "Plant B", "devices": [dev("Plant B", "PLC2", vec![tag("Z", 1), tag("Y", 2)])]}]});
    let made = directory(&format!("move-{name}"), &with_sections(plants, extra), SETTINGS);
    load_config(&made.0).expect("the fixture project loads");
    made
}

/// All a refusal may not touch.
fn state(d: &Path) -> (String, String, Vec<String>) {
    (project_text(d), store::node_text(d).unwrap(), audited(d))
}

fn locs(e: &WriteFailure) -> Vec<String> {
    e.errors.iter().map(|x| x["loc"].to_string()).collect()
}

fn has(warnings: &[String], what: &str) -> bool {
    warnings.iter().any(|w| w.contains(what))
}

fn rename_channel(w: &ConfigWriter, d: &Path, log: &AuditLog, from: &str, to: &str) -> Result<Outcome, WriteFailure> {
    w.update_channel(log, &actor(), from, &json!({"name": to}), Some(&config_revision(d)))
}

fn patch(w: &ConfigWriter, d: &Path, log: &AuditLog, id: &str, body: &Value) -> Result<Outcome, WriteFailure> {
    w.update_device(log, &actor(), id, body, true, Some(&config_revision(d)))
}

#[test]
fn everything_that_names_a_tag_of_a_channel_follows_its_new_name_in_one_version() {
    let (d, w, log) = setup("channel", &named());
    let versions = store::versions(&d, None, 9).unwrap().len();
    let done = rename_channel(&w, &d, &log, "Plant A", "North").unwrap();
    assert_eq!((done.action.as_str(), &done.data), ("channel.rename", &json!({"name": "North"})));
    assert_eq!(done.files, ["project.json", "node.yaml"]);
    assert_eq!(
        store::versions(&d, None, 9).unwrap().len(),
        versions + 1,
        "the project and the settings are one version"
    );

    let (text, node) = (project_text(&d), store::node_text(&d).unwrap());
    assert!(!text.contains("Plant A") && !node.contains("Plant A"), "nothing has the old name\n{text}\n{node}");
    let now = project(&d);
    let dev = &now["channels"][0]["devices"][0];
    assert_eq!((&dev["id"], &dev["channel"], &dev["name"]), (&json!("North/PLC1"), &json!("North"), &json!("PLC1")));
    assert_eq!(now["derived"][0]["path"], "North/Calc/SUM", "a virtual device is in the channel too");
    assert_eq!(now["derived"][1]["inputs"]["s"], "North/Calc/SUM");
    assert_eq!(
        now["streams"][0]["select"]["include"],
        json!(["North/**", "group:North/PLC1/Pump", "device:North/PLC1"])
    );
    assert_eq!(now["log_groups"][0]["columns"], json!({"North/PLC1/Spare": "spare"}));
    // what is about another channel stays, and so does the rest of the settings
    assert_eq!(now["alarms"][1]["tag"], "Plant B/PLC2/Y");
    assert!(node.contains("tag: North.PLC1.Pump.Speed") && node.contains("tag: Plant B.PLC2.Y"), "{node}");
    assert!(node.contains("North/PLC1: pump-house"), "{node}");
    assert!(node.starts_with("# my node\n") && node.contains("# for the control room"), "{node}");
    assert_eq!(done.comments_lost, ["node.yaml"], "the comment in the map is gone");

    let kinds = |kind: &str| done.references_updated.iter().filter(|r| r["kind"] == kind).count();
    assert_eq!((kinds("alarm"), kinds("derived tag"), kinds("setting")), (1, 3, 2), "{:?}", done.references_updated);
    for what in [
        "\"Plant A\" begin with \"North\"",
        "opentag/plant_a/plc1/data",
        "the totals of sum start again",
        "what is logged",
    ] {
        assert!(has(&done.warnings, what), "{what}: {:?}", done.warnings);
    }
    assert!(!has(&done.warnings, "Sparkplug host"), "its id is mapped: {:?}", done.warnings);
    assert_eq!(audited(&d), ["channel.rename"]);
    load_config(&d).expect("the engine loads it");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_device_moves_to_another_channel_with_the_rest_of_the_change() {
    let (d, w, log) = setup("device", &json!({"alarms": named()["alarms"], "log_groups": named()["log_groups"]}));
    let body = json!({"channel": "Plant B", "name": "PLC9", "host": "192.0.2.77"});
    let done = patch(&w, &d, &log, A, &body).unwrap();
    assert_eq!((done.action.as_str(), done.target.as_str()), ("device.rename", A));
    let now = project(&d);
    assert_eq!(now["channels"][0]["devices"], json!([]));
    let dev = &now["channels"][1]["devices"][1];
    assert_eq!((&dev["id"], &dev["host"]), (&json!("Plant B/PLC9"), &json!("192.0.2.77")));
    assert_eq!(dev["tags"].as_array().unwrap().len(), 4);
    assert_eq!(now["alarms"][0]["tag"], "Plant B/PLC9/Pump.Speed");
    let node = store::node_text(&d).unwrap();
    assert!(node.contains("tag: Plant B.PLC9.Pump.Speed") && node.contains("Plant B/PLC9: pump-house"), "{node}");
    load_config(&d).expect("the engine loads it");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_dry_run_says_what_the_change_says_and_changes_nothing() {
    let (d, w, log) = setup("dry-run", &named());
    let (before, revision) = (state(&d), config_revision(&d));
    let dry = Rename { dry_run: true, access: None };
    let body = json!({"name": "North"});
    let told = w.update_channel_as(dry, &log, &actor(), "Plant A", &body, Some(&revision)).unwrap();
    assert_eq!(state(&d), before);
    assert_eq!((told.revision.as_str(), &told.body()["dry_run"]), (revision.as_str(), &json!(true)));
    let done = rename_channel(&w, &d, &log, "Plant A", "North").unwrap();
    assert_eq!(done.body()["dry_run"], Value::Null);
    assert_eq!((told.changes, told.warnings, told.files), (done.changes, done.warnings, done.files));
    // what would be refused is refused
    let revision = config_revision(&d);
    let taken = json!({"name": "Plant B"});
    let e = w.update_channel_as(dry, &log, &actor(), "North", &taken, Some(&revision)).unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_name_that_is_taken_or_cannot_be_one_changes_nothing() {
    let (d, w, log) = setup("names", &json!({}));
    let before = state(&d);
    for (to, status) in [("Plant B", 409), ("", 422), ("a/b", 422), ("a.b", 422), ("_System", 422), ("Li*ne", 422)] {
        let e = rename_channel(&w, &d, &log, "Plant A", to).unwrap_err();
        assert_eq!(e.status, status, "{to:?}: {}", e.message);
    }
    for (body, status) in [
        (json!({"name": "PLC2", "channel": "Plant B"}), 409),
        (json!({"channel": "Plant C"}), 422),
        (json!({"name": "a/b"}), 422),
        (json!({"name": "status"}), 422),
        (json!({"name": "PLC?"}), 422),
        (json!({"name": 7}), 422),
        (json!({"channel": 7}), 422),
        (json!({"id": "Plant A/PLC9"}), 422),
    ] {
        let e = patch(&w, &d, &log, A, &body).unwrap_err();
        assert_eq!(e.status, status, "{body}: {}", e.message);
    }
    assert_eq!(rename_channel(&w, &d, &log, "Plant C", "North").unwrap_err().status, 404);
    assert_eq!(state(&d), before);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_selection_that_would_lose_a_tag_or_let_one_out_stops_it() {
    let streams = json!({"streams": [
        stream("lost", json!(["Plant ?/PLC1/**"]), json!([])),
        stream("let-out", json!(["**"]), json!(["Plant ?/PLC1/Spare"])),
        stream("fine", json!(["*/PLC1/**"]), json!([]))]});
    let (d, w, log) = setup("selections", &streams);
    let before = state(&d);
    let e = rename_channel(&w, &d, &log, "Plant A", "North").unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    assert_eq!(locs(&e), [r#"["streams","lost","select"]"#, r#"["streams","let-out","select"]"#]);
    assert_eq!(state(&d), before);
    // a name that the patterns reach is fine, and one that a pattern newly reaches is told
    assert!(rename_channel(&w, &d, &log, "Plant A", "Plant C").is_ok());
    let done = patch(&w, &d, &log, B, &json!({"name": "PLC1"})).unwrap();
    assert!(has(&done.warnings, "stream fine now also selects 2 tag(s) of the device"), "{:?}", done.warnings);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_write_grant_never_moves() {
    let (d, w, log) = setup("grants", &json!({}));
    let mut f = project(&d);
    let dev = &mut f["channels"][0]["devices"][0];
    dev["driver"] = json!("modbus_tcp");
    dev["writes"] = json!({"enabled": true, "identity": {"vendor": "ACME", "serial": "1234"}});
    for (i, t) in dev["tags"].as_array_mut().unwrap().iter_mut().enumerate() {
        t["address"] = json!(format!("40010{i}"));
    }
    dev["tags"][0]["write"] = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 85, "max_step": 10,
                                     "max_per_minute": 6, "confirm": "single", "read_back": true});
    put(&d, "project.json", serde_json::to_string_pretty(&f).unwrap());
    load_config(&d).expect("the project with grants loads");
    let before = state(&d);
    let places = [r#"["devices","Plant A/PLC1","writes"]"#, r#"["tags","Plant A/PLC1#LEVEL","write"]"#];
    for e in [
        rename_channel(&w, &d, &log, "Plant A", "North").unwrap_err(),
        patch(&w, &d, &log, A, &json!({"name": "PLC9"})).unwrap_err(),
        patch(&w, &d, &log, A, &json!({"channel": "Plant B"})).unwrap_err(),
    ] {
        assert_eq!((e.status, locs(&e)), (409, places.map(String::from).to_vec()), "{}", e.message);
    }
    // nor does one come with it
    let e = patch(&w, &d, &log, B, &json!({"name": "PLC9", "writes": {"enabled": true}})).unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    assert_eq!(state(&d), before);
    // a device beside it can be renamed
    patch(&w, &d, &log, B, &json!({"name": "PLC9"})).unwrap();
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_rename_that_cannot_be_recorded_is_not_made() {
    let (d, w, _) = setup("unrecorded", &named());
    let before = state(&d);
    let e = rename_channel(&w, &d, &broken_audit(&d), "Plant A", "North").unwrap_err();
    assert_eq!(e.status, 503, "{}", e.message);
    assert_eq!(state(&d), before, "neither the project nor the settings");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_text_with_the_old_name_is_told_and_not_changed() {
    let mut s = stream("text", json!(["Plant A/PLC1/LEVEL"]), json!([]));
    s["shape"]["template"] = json!("{\"plant\":\"Plant A\",\"v\":{{value | json}}}");
    let (d, w, log) = setup("texts", &json!({"streams": [s]}));
    let done = rename_channel(&w, &d, &log, "Plant A", "North").unwrap();
    assert!(has(&done.warnings, "stream text: the text of its shape mentions \"Plant A\""), "{:?}", done.warnings);
    assert!(project(&d)["streams"][0]["shape"]["template"].as_str().unwrap().contains("Plant A"));
    fs::remove_dir_all(&d).unwrap();
}
