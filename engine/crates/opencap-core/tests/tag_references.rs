//! Renaming and deleting one tag looks at what names it (D-512): the rule of the group routes, for one tag.

use std::fs;
use std::path::{Path, PathBuf};

use opencap_core::config::audit::{Actor, AuditLog};
use opencap_core::config::writes::ConfigWriter;
use opencap_core::config::{config_revision, load_config};
use serde_json::{json, Value};

const ID: &str = "Plant A/PLC1";

fn stream(id: &str, include: Value, exclude: Value) -> Value {
    json!({"id": id, "select": {"include": include, "exclude": exclude},
           "trigger": {"kind": "on_change"},
           "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
           "sink": {"type": "mqtt", "connection": "broker", "topic": "t/{{device.name | slug}}"}})
}

fn setup(name: &str, extra: Value) -> (PathBuf, ConfigWriter, AuditLog) {
    let d = std::env::temp_dir().join(format!("opencap-tag-refs-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    let mut project = json!({"version": 2, "revision": 3, "name": "p", "title": "T", "channels": [{"name": "Plant A", "devices": [
        {"id": ID, "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1", "port": 502, "tags": [
            {"name": "LEVEL", "address": "1", "dtype": "int16"},
            {"name": "Pump.Speed", "address": "2", "dtype": "int16"},
            {"name": "Pump.Run", "address": "3", "dtype": "int16"},
            {"name": "Spare", "address": "4", "dtype": "int16"}]}]}]});
    for (k, v) in extra.as_object().unwrap() {
        project[k] = v.clone();
    }
    fs::write(d.join("project.json"), serde_json::to_string_pretty(&project).unwrap()).unwrap();
    let node = "instance: t\nconnections:\n  broker:\n    type: mqtt\n    host: 192.0.2.31\nlogger:\n  destinations:\n    files:\n      type: csv\n      directory: data/logs\n";
    fs::write(d.join("node.yaml"), node).unwrap();
    load_config(&d).expect("the fixture project loads");
    let audit = AuditLog::new(Some(d.join("audit.jsonl")));
    (d.clone(), ConfigWriter::new(d), audit)
}

fn actor() -> Actor {
    Actor { who: "ops".into(), role: "admin".into(), via: "api".into() }
}

fn file(d: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(d.join("project.json")).unwrap()).unwrap()
}

fn everything() -> Value {
    json!({
        "alarms": [{"id": "a1", "tag": "Plant A/PLC1/Pump.Speed", "type": "digital", "state": true}],
        "derived": [{"id": "d1", "path": "Derived/Calc/A", "dtype": "float64",
                     "inputs": {"a": "Plant A/PLC1/Pump.Speed", "b": "Plant A/PLC1/LEVEL"}, "expression": "a + b"}],
        "streams": [stream("lit", json!(["Plant A/PLC1/Pump.Speed", "Plant A/PLC1/LEVEL"]), json!(["Plant A/PLC1/Pump.Speed"])),
                    stream("pat", json!(["Plant A/PLC1/Pump.*"]), json!([])),
                    stream("grp", json!(["group:Plant A/PLC1/Pump"]), json!([]))],
        "log_groups": [{"id": "wide", "select": {"include": ["Plant A/PLC1/Pump.Speed"]},
                        "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "files", "table": "w",
                        "layout": "wide", "columns": {"Plant A/PLC1/Pump.Speed": "speed"}}]
    })
}

#[test]
fn a_rename_rewrites_every_kind_of_literal_reference_and_leaves_the_patterns_alone() {
    let (d, w, audit) = setup("rename", everything());
    let rev = config_revision(&d);
    let o = w.update_tag(&audit, &actor(), ID, "Pump.Speed", &json!({"name": "Speed2"}), true, Some(&rev)).unwrap();
    let f = file(&d);
    let me = "Plant A/PLC1/Speed2";
    assert_eq!(f["alarms"][0]["tag"], me);
    assert_eq!(f["derived"][0]["inputs"], json!({"a": me, "b": "Plant A/PLC1/LEVEL"}));
    // include and exclude entries of a stream, the select and the column of a log group
    assert_eq!(f["streams"][0]["select"]["include"], json!([me, "Plant A/PLC1/LEVEL"]));
    assert_eq!(f["streams"][0]["select"]["exclude"], json!([me]));
    assert_eq!(f["log_groups"][0]["select"]["include"], json!([me]));
    assert_eq!(f["log_groups"][0]["columns"], json!({me: "speed"}));
    // patterns are not rewritten
    assert_eq!(f["streams"][1]["select"]["include"], json!(["Plant A/PLC1/Pump.*"]));
    assert_eq!(f["streams"][2]["select"]["include"], json!(["group:Plant A/PLC1/Pump"]));
    let kinds: Vec<(String, String)> = o
        .references_updated
        .iter()
        .map(|u| (u["kind"].as_str().unwrap().to_string(), u["field"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(kinds.len(), 6, "{kinds:?}");
    for want in [
        ("alarm", "tag"),
        ("derived tag", "inputs.a"),
        ("stream", "select.include[0]"),
        ("stream", "select.exclude[0]"),
        ("log group", "columns.Plant A/PLC1/Pump.Speed"),
        ("log group", "select.include[0]"),
    ] {
        assert!(kinds.contains(&(want.0.to_string(), want.1.to_string())), "{want:?} in {kinds:?}");
    }
    // the patterns: the tag left `Pump.*` and the group of `group:Plant A/PLC1/Pump`, said in notices
    let w1 = o.warnings.join("\n");
    assert!(w1.contains("stream pat no longer selects the tag"), "{w1}");
    assert!(w1.contains("stream grp no longer selects the tag"), "{w1}");
    // the project loads with the new name and nothing dangling
    let loaded = load_config(&d).unwrap();
    assert!(loaded.warnings.iter().all(|x| !x.contains("a1")), "{:?}", loaded.warnings);
    // the audit entry has the tag and the references
    let line: Value =
        serde_json::from_str(fs::read_to_string(d.join("audit.jsonl")).unwrap().lines().last().unwrap()).unwrap();
    assert_eq!(line["changes"][1]["path"], "references");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_rename_into_a_pattern_or_out_of_an_exclude_is_a_notice() {
    let extra = json!({"streams": [
        stream("pat", json!(["Plant A/PLC1/Pump.*"]), json!([])),
        stream("ex", json!(["Plant A/PLC1/*"]), json!(["Plant A/PLC1/S*"]))]});
    let (d, w, audit) = setup("pattern", extra);
    let rev = config_revision(&d);
    // `Spare` is excluded by `S*`; `Pump.Spare` is reached by `Pump.*` (gained) and no longer excluded
    let o = w.update_tag(&audit, &actor(), ID, "Spare", &json!({"name": "Pump.Spare"}), true, Some(&rev)).unwrap();
    let said = o.warnings.join("\n");
    assert!(said.contains("stream pat now also selects the tag \"Pump.Spare\""), "{said}");
    assert!(o.references_updated.is_empty());
    fs::remove_dir_all(&d).unwrap();
}

fn with_grants(d: &Path) {
    let mut f = file(d);
    let grant = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 85, "max_step": 10,
                       "max_per_minute": 6, "confirm": "single", "read_back": true});
    let dev = &mut f["channels"][0]["devices"][0];
    dev["driver"] = json!("modbus_tcp");
    dev["writes"] = json!({"enabled": true, "identity": {"vendor": "ACME", "serial": "1234"}});
    for (i, t) in dev["tags"].as_array_mut().unwrap().iter_mut().enumerate() {
        t["address"] = json!(format!("40010{i}"));
    }
    dev["tags"][3]["write"] = grant.clone(); // Spare has a grant
    dev["tags"][0]["write"] = grant;
    dev["tags"][0]["write"]["interlocks"] = json!(["Pump.Run == 1"]); // LEVEL reads Pump.Run
    fs::write(d.join("project.json"), serde_json::to_string_pretty(&f).unwrap()).unwrap();
    load_config(d).expect("the project with grants loads");
}

#[test]
fn a_write_grant_stops_a_rename_and_an_interlock_that_reads_the_tag_does_too() {
    let (d, w, audit) = setup("grant", json!({}));
    with_grants(&d);
    let rev = config_revision(&d);
    let before = fs::read(d.join("project.json")).unwrap();
    // the tag has a grant
    let e = w.update_tag(&audit, &actor(), ID, "Spare", &json!({"name": "Spare2"}), true, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    assert_eq!(e.errors[0]["loc"], json!(["tags", "Spare", "write"]));
    assert_eq!(e.errors[0]["type"], "write_grant");
    // PUT too
    let e = w
        .update_tag(
            &audit,
            &actor(),
            ID,
            "Spare",
            &json!({"name": "Spare2", "address": "400103", "dtype": "int16"}),
            false,
            Some(&rev),
        )
        .unwrap_err();
    assert_eq!(e.status, 409);
    // another grant reads the tag in an interlock: refused for a rename and for a delete
    for e in [
        w.update_tag(&audit, &actor(), ID, "Pump.Run", &json!({"name": "Pump.Go"}), true, Some(&rev)).unwrap_err(),
        w.delete_tag(&audit, &actor(), ID, "Pump.Run", Some(&rev)).unwrap_err(),
        w.delete_tags(&audit, &actor(), ID, &["Pump.Run".to_string(), "Pump.Speed".to_string()], Some(&rev))
            .unwrap_err(),
    ] {
        assert_eq!(e.status, 409, "{}", e.message);
        assert_eq!(e.errors[0]["loc"], json!(["tags", "LEVEL", "write.interlocks"]));
    }
    assert_eq!(fs::read(d.join("project.json")).unwrap(), before, "nothing was written");
    // a tag with a grant can still be deleted; the grant goes with it, as it always did
    let o = w.delete_tag(&audit, &actor(), ID, "Spare", Some(&rev)).unwrap();
    assert!(o.warnings.iter().any(|x| x.contains("1 write grant(s) went with the deleted tags")), "{:?}", o.warnings);
    // an unrelated field of a granted tag, and the rename of a tag no grant knows, are not in the way
    let rev = config_revision(&d);
    w.update_tag(&audit, &actor(), ID, "Pump.Speed", &json!({"name": "Pump.Rpm"}), true, Some(&rev)).unwrap();
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_delete_is_refused_while_a_literal_names_the_tag_and_a_pattern_does_not_count() {
    let (d, w, audit) = setup("delete", everything());
    let rev = config_revision(&d);
    let before = fs::read(d.join("project.json")).unwrap();
    let e = w.delete_tag(&audit, &actor(), ID, "Pump.Speed", Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409);
    let locs: Vec<String> = e.errors.iter().map(|x| x["loc"].to_string()).collect();
    assert_eq!(
        locs,
        [
            r#"["alarms","a1","tag"]"#,
            r#"["derived","d1","inputs.a"]"#,
            r#"["streams","lit","select.include[0]"]"#,
            r#"["streams","lit","select.exclude[0]"]"#,
            r#"["log_groups","wide","columns.Plant A/PLC1/Pump.Speed"]"#,
            r#"["log_groups","wide","select.include[0]"]"#,
        ]
    );
    assert!(e.errors.iter().all(|x| x["type"] == "reference"));
    assert!(e.message.contains("cannot be deleted") && e.message.contains("nothing was changed"), "{}", e.message);
    assert_eq!(fs::read(d.join("project.json")).unwrap(), before);
    // `Pump.Run` is only reached by `Pump.*` and the group: it goes
    w.delete_tag(&audit, &actor(), ID, "Pump.Run", Some(&rev)).unwrap();
    // a tag nothing names goes, and so does the whole list
    let rev = config_revision(&d);
    let o = w.delete_tags(&audit, &actor(), ID, &["Spare".to_string()], Some(&rev)).unwrap();
    assert_eq!(o.action, "tag.delete");
    // once the references are gone, the tag can be
    let mut f = file(&d);
    f["alarms"] = json!([]);
    f["derived"] = json!([]);
    f["streams"] = json!([]);
    f["log_groups"] = json!([]);
    fs::write(d.join("project.json"), serde_json::to_string_pretty(&f).unwrap()).unwrap();
    let rev = config_revision(&d);
    w.delete_tag(&audit, &actor(), ID, "Pump.Speed", Some(&rev)).unwrap();
    fs::remove_dir_all(&d).unwrap();
}

/// The tags of a log group's conditions (its `condition` trigger and its `run` window) follow a rename and stand in the way
/// of a delete, like every other literal reference.
#[test]
fn a_log_groups_condition_tags_follow_a_rename_and_refuse_a_delete() {
    let extra = json!({"log_groups": [{
        "id": "gated", "select": {"include": ["Plant A/PLC1/LEVEL"]}, "destination": "files", "table": "g",
        "trigger": {"kind": "condition", "mode": "while_true", "every_ms": 1000, "when": {"and": [
            {"tag": "Plant A/PLC1/Pump.Speed", "op": ">", "value": 10},
            {"tag": "Plant A/PLC1/Spare", "op": "==", "value": 1}]}},
        "run": {"start": {"tag": "Plant A/PLC1/Pump.Run", "op": "==", "value": true},
                "stop": {"or": [{"tag": "Plant A/PLC1/Pump.Speed", "op": "<", "value": 1},
                                {"tag": "Plant A/PLC1/LEVEL", "op": ">=", "value": 99}]}}}]});
    let (d, w, audit) = setup("conditions", extra);
    let rev = config_revision(&d);
    // a delete names every place
    let e = w.delete_tag(&audit, &actor(), ID, "Pump.Speed", Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409);
    let locs: Vec<String> = e.errors.iter().map(|x| x["loc"].to_string()).collect();
    assert_eq!(
        locs,
        [r#"["log_groups","gated","trigger.when.and[0].tag"]"#, r#"["log_groups","gated","run.stop.or[0].tag"]"#,]
    );
    let e = w.delete_tag(&audit, &actor(), ID, "Pump.Run", Some(&rev)).unwrap_err();
    assert_eq!(e.errors[0]["loc"], json!(["log_groups", "gated", "run.start.tag"]));
    // a rename rewrites each of them, and the project still loads
    let o = w.update_tag(&audit, &actor(), ID, "Pump.Speed", &json!({"name": "Rpm"}), true, Some(&rev)).unwrap();
    let f = file(&d);
    assert_eq!(f["log_groups"][0]["trigger"]["when"]["and"][0]["tag"], "Plant A/PLC1/Rpm");
    assert_eq!(f["log_groups"][0]["trigger"]["when"]["and"][1]["tag"], "Plant A/PLC1/Spare");
    assert_eq!(f["log_groups"][0]["run"]["stop"]["or"][0]["tag"], "Plant A/PLC1/Rpm");
    let fields: Vec<&str> = o.references_updated.iter().map(|u| u["field"].as_str().unwrap()).collect();
    assert_eq!(fields, ["trigger.when.and[0].tag", "run.stop.or[0].tag"]);
    let rev = config_revision(&d);
    w.update_tag(&audit, &actor(), ID, "Pump.Run", &json!({"name": "Go"}), true, Some(&rev)).unwrap();
    assert_eq!(file(&d)["log_groups"][0]["run"]["start"]["tag"], "Plant A/PLC1/Go");
    load_config(&d).expect("the project loads with the new names");
    fs::remove_dir_all(&d).unwrap();
}
