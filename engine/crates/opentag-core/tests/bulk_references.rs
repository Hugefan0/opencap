//! A device or a channel is not deleted, and a device is not replaced by a body that leaves a tag out, while something
//! of the project names that tag (D-515): the rule of a single tag's delete (D-513), over every tag at once.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{actor, directory, project, put, with_sections, NODE};
use opentag_core::config::audit::AuditLog;
use opentag_core::config::writes::ConfigWriter;
use opentag_core::config::{config_revision, load_config};
use serde_json::{json, Value};

const A: &str = "Plant A/PLC1";
const B: &str = "Plant B/PLC2";

fn stream(id: &str, include: Value) -> Value {
    json!({"id": id, "select": {"include": include, "exclude": []}, "trigger": {"kind": "on_change"},
           "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
           "sink": {"type": "mqtt", "connection": "broker", "topic": "t/{{device.name | slug}}"}})
}

fn tag(name: &str, n: u32) -> Value {
    json!({"name": name, "address": n.to_string(), "dtype": "int16"})
}

/// Two channels, one device each; `extra` sets sections of the project (alarms, derived, streams, log_groups).
fn setup(name: &str, extra: Value) -> (PathBuf, ConfigWriter, AuditLog) {
    let dev = |channel: &str, n: &str, tags: Vec<Value>| {
        json!({"id": format!("{channel}/{n}"), "channel": channel, "name": n, "driver": "simulator",
               "host": "192.0.2.1", "port": 502, "tags": tags})
    };
    let plants = json!({"version": 2, "revision": 3, "name": "p", "title": "T", "channels": [
        {"name": "Plant A", "devices": [dev("Plant A", "PLC1",
            vec![tag("LEVEL", 1), tag("Pump.Speed", 2), tag("Pump.Run", 3), tag("Spare", 4)])]},
        {"name": "Plant B", "devices": [dev("Plant B", "PLC2", vec![tag("Z", 1), tag("Y", 2)])]}]});
    let made = directory(&format!("bulk-refs-{name}"), &with_sections(plants, &extra), NODE);
    load_config(&made.0).expect("the fixture project loads");
    made
}

/// What a refusal may not touch: the project file and the audit log (which may not exist yet).
fn state(d: &Path) -> (String, Option<Vec<u8>>) {
    (opentag_core::config::store::text(d, "project.json").unwrap(), fs::read(d.join("audit.jsonl")).ok())
}

fn locs(e: &opentag_core::config::writes::WriteFailure) -> Vec<String> {
    e.errors.iter().map(|x| x["loc"].to_string()).collect()
}

fn device_body(d: &Path, id: &str) -> Value {
    let f = project(d);
    f["channels"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["devices"].as_array().unwrap().iter())
        .find(|x| x["id"] == id)
        .unwrap()
        .clone()
}

fn one_of_each_in_a() -> Value {
    json!({
        "alarms": [{"id": "a1", "tag": "Plant A/PLC1/Pump.Speed", "type": "digital", "state": true}],
        "derived": [{"id": "d1", "path": "Derived/Calc/A", "dtype": "float64",
                     "inputs": {"a": "Plant A/PLC1/LEVEL"}, "expression": "a + 1"}],
        "streams": [stream("lit", json!(["Plant A/PLC1/Pump.Run"])),
                    stream("pat", json!(["Plant A/PLC1/*", "group:Plant A/PLC1/Pump", "device:Plant A/*"]))],
        "log_groups": [{"id": "wide", "select": {"include": ["Plant A/PLC1/Spare"]},
                        "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "files", "table": "w",
                        "layout": "wide", "columns": {"Plant A/PLC1/Spare": "spare"}}]
    })
}

#[test]
fn a_device_is_not_deleted_while_an_alarm_a_derived_input_a_column_or_a_select_entry_names_a_tag() {
    let (d, w, audit) = setup("device", one_of_each_in_a());
    let rev = config_revision(&d);
    let before = state(&d);
    let e = w.delete_device(&audit, &actor(), A, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    assert_eq!(
        locs(&e),
        [
            r#"["alarms","a1","tag"]"#,
            r#"["derived","d1","inputs.a"]"#,
            r#"["streams","lit","select.include[0]"]"#,
            r#"["log_groups","wide","columns.Plant A/PLC1/Spare"]"#,
            r#"["log_groups","wide","select.include[0]"]"#,
        ]
    );
    assert!(e.errors.iter().all(|x| x["type"] == "reference"));
    assert!(e.errors[0]["msg"].as_str().unwrap().contains("\"Plant A/PLC1/Pump.Speed\""));
    assert!(e.message.contains("cannot be deleted") && e.message.contains("nothing was changed"), "{}", e.message);
    assert_eq!(state(&d), before, "a refused delete writes neither the project nor the audit log");
    // the other channel's device is not named by anything
    w.delete_device(&audit, &actor(), B, Some(&rev)).unwrap();
    assert!(project(&d)["channels"][1]["devices"].as_array().unwrap().is_empty());
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn each_kind_of_reference_alone_refuses_and_a_pattern_alone_does_not() {
    for (kind, extra, loc) in [
        (
            "alarm",
            json!({"alarms": [{"id": "a1", "tag": "Plant A/PLC1/Spare", "type": "digital", "state": true}]}),
            r#"["alarms","a1","tag"]"#,
        ),
        (
            "derived",
            json!({"derived": [{"id": "d1", "path": "Derived/Calc/A", "dtype": "float64",
                                "inputs": {"a": "Plant A/PLC1/Spare"}, "expression": "a"}]}),
            r#"["derived","d1","inputs.a"]"#,
        ),
        (
            "select",
            json!({"streams": [stream("lit", json!(["Plant A/PLC1/Spare"]))]}),
            r#"["streams","lit","select.include[0]"]"#,
        ),
    ] {
        let (d, w, audit) = setup(kind, extra);
        let rev = config_revision(&d);
        let e = w.delete_device(&audit, &actor(), A, Some(&rev)).unwrap_err();
        assert_eq!((e.status, locs(&e)), (409, vec![loc.to_string()]), "{kind}");
        fs::remove_dir_all(&d).unwrap();
    }
    // patterns, the `group:` and `device:` forms and a literal of another device do not count
    let extra = json!({"streams": [stream("pat", json!(["Plant A/PLC1/*", "group:Plant A/PLC1/Pump", "device:Plant A/*",
                                                         "Plant B/PLC2/Z"]))]});
    let (d, w, audit) = setup("patterns", extra);
    let rev = config_revision(&d);
    let o = w.delete_device(&audit, &actor(), A, Some(&rev)).unwrap();
    assert_eq!((o.action.as_str(), o.target.as_str()), ("device.delete", A));
    assert_eq!(o.files, ["project.json"]);
    assert_eq!(o.changes[0]["old"]["id"], A, "the audit change is the device as it was");
    let f = project(&d);
    assert!(f["channels"][0]["devices"].as_array().unwrap().is_empty());
    assert_eq!(f["streams"][0]["select"]["include"][0], "Plant A/PLC1/*", "a pattern is left as it is");
    let last: Value =
        serde_json::from_str(fs::read_to_string(d.join("audit.jsonl")).unwrap().lines().last().unwrap()).unwrap();
    assert_eq!((last["action"].as_str(), last["target"].as_str()), (Some("device.delete"), Some(A)));
    load_config(&d).expect("the project without the device loads");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_channel_is_not_deleted_while_a_tag_of_any_device_in_it_is_named() {
    let extra = json!({
        "alarms": [{"id": "a1", "tag": "Plant B/PLC2/Y", "type": "digital", "state": true}],
        "streams": [stream("lit", json!(["Plant A/PLC1/Spare"]))]});
    let (d, w, audit) = setup("channel", extra);
    let rev = config_revision(&d);
    let before = state(&d);
    // Plant A: a stream names Spare
    let e = w.delete_channel(&audit, &actor(), "Plant A", Some(&rev)).unwrap_err();
    assert_eq!((e.status, locs(&e)), (409, vec![r#"["streams","lit","select.include[0]"]"#.to_string()]));
    assert!(e.message.starts_with("channel \"Plant A\" cannot be deleted"), "{}", e.message);
    // Plant B: an alarm names Y
    let e = w.delete_channel(&audit, &actor(), "Plant B", Some(&rev)).unwrap_err();
    assert_eq!((e.status, locs(&e)), (409, vec![r#"["alarms","a1","tag"]"#.to_string()]));
    assert_eq!(state(&d), before, "a refused delete writes neither the project nor the audit log");
    // a channel with a second device: the list names the references of both
    let mut f = project(&d);
    f["channels"][0]["devices"].as_array_mut().unwrap().push(json!({"id": "Plant A/PLC3", "channel": "Plant A",
        "name": "PLC3", "driver": "simulator", "host": "192.0.2.3", "port": 502, "tags": [tag("Q", 1)]}));
    f["alarms"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "a2", "tag": "Plant A/PLC3/Q", "type": "digital", "state": true}));
    put(&d, "project.json", serde_json::to_string_pretty(&f).unwrap());
    let rev = config_revision(&d);
    let e = w.delete_channel(&audit, &actor(), "Plant A", Some(&rev)).unwrap_err();
    // in the order of the devices: PLC1's reference, then PLC3's
    assert_eq!(locs(&e), [r#"["streams","lit","select.include[0]"]"#, r#"["alarms","a2","tag"]"#]);
    assert!(e.message.contains("2 thing(s)"), "{}", e.message);
    // an unknown channel is still 404
    assert_eq!(w.delete_channel(&audit, &actor(), "Nope", Some(&rev)).unwrap_err().status, 404);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_channel_nothing_refers_to_is_deleted_as_before() {
    let (d, w, audit) = setup(
        "channel-free",
        json!({"alarms": [{"id": "a1", "tag": "Plant B/PLC2/Y", "type": "digital", "state": true}]}),
    );
    let rev = config_revision(&d);
    let o = w.delete_channel(&audit, &actor(), "Plant A", Some(&rev)).unwrap();
    assert_eq!((o.action.as_str(), o.target.as_str()), ("channel.delete", "Plant A"));
    assert_eq!(o.changes[0]["old"]["name"], "Plant A");
    assert_eq!(project(&d)["channels"].as_array().unwrap().len(), 1);
    load_config(&d).unwrap();
    // once the alarm is gone the other channel goes too
    let mut f = project(&d);
    f["alarms"] = json!([]);
    put(&d, "project.json", serde_json::to_string_pretty(&f).unwrap());
    let rev = config_revision(&d);
    w.delete_channel(&audit, &actor(), "Plant B", Some(&rev)).unwrap();
    assert!(project(&d)["channels"].as_array().unwrap().is_empty());
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_replacement_that_leaves_out_a_named_tag_is_refused_and_one_that_keeps_it_is_not() {
    let (d, w, audit) = setup("put", one_of_each_in_a());
    let rev = config_revision(&d);
    let before = state(&d);
    let mut body = device_body(&d, A);
    // leaves out Pump.Speed (an alarm) and Spare (a column and a select) and Pump.Run (a literal select entry)
    body["tags"] = json!([tag("LEVEL", 1)]);
    let e = w.update_device(&audit, &actor(), A, &body, false, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    assert_eq!(
        locs(&e),
        [
            r#"["alarms","a1","tag"]"#,
            r#"["streams","lit","select.include[0]"]"#,
            r#"["log_groups","wide","columns.Plant A/PLC1/Spare"]"#,
            r#"["log_groups","wide","select.include[0]"]"#,
        ],
        "LEVEL is kept, so the derived input that names it is no reason"
    );
    assert!(e.message.contains("leaves out 3 tag(s)") && e.message.contains("nothing was changed"), "{}", e.message);
    assert_eq!(state(&d), before, "a refused replacement writes neither the project nor the audit log");
    // a merge patch that replaces the tag list is the same change
    let e = w.update_device(&audit, &actor(), A, &json!({"tags": [tag("LEVEL", 1)]}), true, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409);
    assert_eq!(state(&d), before);
    // a body that keeps every named tag is accepted, whatever else it changes or leaves out
    let mut body = device_body(&d, A);
    body["host"] = json!("192.0.2.9");
    body["tags"] = json!([tag("LEVEL", 1), tag("Pump.Speed", 2), tag("Pump.Run", 3), tag("Spare", 4), tag("Fresh", 5)]);
    let o = w.update_device(&audit, &actor(), A, &body, false, Some(&rev)).unwrap();
    assert_eq!(o.action, "device.update");
    assert_eq!(project(&d)["channels"][0]["devices"][0]["host"], "192.0.2.9");
    // a tag nothing names may be left out; the ones that are named may not
    let rev = config_revision(&d);
    let mut f = project(&d);
    f["alarms"] = json!([]);
    f["streams"] = json!([]);
    f["log_groups"] = json!([]);
    put(&d, "project.json", serde_json::to_string_pretty(&f).unwrap());
    let rev2 = config_revision(&d);
    assert_ne!(rev, rev2);
    let mut body = device_body(&d, A);
    body["tags"] = json!([tag("LEVEL", 1), tag("Pump.Speed", 2)]);
    w.update_device(&audit, &actor(), A, &body, false, Some(&rev2)).unwrap();
    let names: Vec<String> = project(&d)["channels"][0]["devices"][0]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["LEVEL", "Pump.Speed"]);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn renaming_a_tag_by_a_replacement_is_a_drop_of_the_old_name() {
    let (d, w, audit) = setup(
        "put-rename",
        json!({"alarms": [{"id": "a1", "tag": "Plant B/PLC2/Y", "type": "digital", "state": true}]}),
    );
    let rev = config_revision(&d);
    let before = state(&d);
    let mut body = device_body(&d, B);
    body["tags"] = json!([tag("Z", 1), tag("Y2", 2)]);
    let e = w.update_device(&audit, &actor(), B, &body, false, Some(&rev)).unwrap_err();
    assert_eq!((e.status, locs(&e)), (409, vec![r#"["alarms","a1","tag"]"#.to_string()]));
    assert_eq!(state(&d), before);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn the_id_a_tag_path_is_built_from_cannot_be_changed_by_a_device_or_channel_write() {
    let (d, w, audit) =
        setup("ids", json!({"alarms": [{"id": "a1", "tag": "Plant B/PLC2/Y", "type": "digital", "state": true}]}));
    let rev = config_revision(&d);
    let before = state(&d);
    for (body, partial) in
        [(json!({"name": "PLC9"}), true), (json!({"channel": "Plant A"}), true), (json!({"id": "Plant B/PLC9"}), true)]
    {
        let e = w.update_device(&audit, &actor(), B, &body, partial, Some(&rev)).unwrap_err();
        assert!(e.status == 409 || e.status == 422, "{body}: {} {}", e.status, e.message);
    }
    let mut put = device_body(&d, B);
    put["name"] = json!("PLC9");
    put.as_object_mut().unwrap().remove("id");
    let e = w.update_device(&audit, &actor(), B, &put, false, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    assert!(e.message.contains("not implemented"), "{}", e.message);
    let e = w.update_channel(&audit, &actor(), "Plant B", &json!({"name": "Plant C"}), Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    assert_eq!(state(&d), before);
    fs::remove_dir_all(&d).unwrap();
}

/// Grants on a modbus device, as `tag_references.rs` has them: `LEVEL`'s interlock reads `Pump.Run`.
fn with_grants(d: &Path) {
    let mut f = project(d);
    let grant = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 85, "max_step": 10,
                       "max_per_minute": 6, "confirm": "single", "read_back": true});
    let dev = &mut f["channels"][0]["devices"][0];
    dev["driver"] = json!("modbus_tcp");
    dev["writes"] = json!({"enabled": true, "identity": {"vendor": "ACME", "serial": "1234"}});
    for (i, t) in dev["tags"].as_array_mut().unwrap().iter_mut().enumerate() {
        t["address"] = json!(format!("40010{i}"));
    }
    dev["tags"][3]["write"] = grant.clone(); // Spare
    dev["tags"][0]["write"] = grant; // LEVEL
    dev["tags"][0]["write"]["interlocks"] = json!(["Pump.Run == 1", "Spare == 0"]);
    put(d, "project.json", serde_json::to_string_pretty(&f).unwrap());
    load_config(d).expect("the project with grants loads");
}

#[test]
fn an_interlock_of_a_tag_that_stays_stops_a_replacement_and_tags_that_read_each_other_go_together() {
    let (d, w, audit) = setup("interlock", json!({}));
    with_grants(&d);
    let rev = config_revision(&d);
    let before = state(&d);
    // LEVEL stays and its interlock reads Pump.Run
    let mut body = device_body(&d, A);
    body["tags"] = json!([body["tags"][0].clone(), body["tags"][1].clone(), body["tags"][3].clone()]);
    let e = w.update_device(&audit, &actor(), A, &body, false, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    assert_eq!(locs(&e), [r#"["tags","LEVEL","write.interlocks"]"#]);
    assert_eq!(e.errors[0]["type"], "write_grant");
    assert_eq!(state(&d), before);
    // LEVEL (the reader) goes with the tags it reads: nothing left to stand in the way, and its grant goes with it
    let mut body = device_body(&d, A);
    body["tags"] = json!([body["tags"][1].clone()]);
    let o = w.update_device(&audit, &actor(), A, &body, false, Some(&rev)).unwrap();
    assert!(o.warnings.iter().any(|x| x.contains("2 write grant(s) went with the deleted tags")), "{:?}", o.warnings);
    fs::remove_dir_all(&d).unwrap();

    // the whole device: its tags' interlocks read each other and nothing outside, so it goes, grants and all
    let (d, w, audit) = setup("interlock-device", json!({}));
    with_grants(&d);
    let rev = config_revision(&d);
    let o = w.delete_device(&audit, &actor(), A, Some(&rev)).unwrap();
    assert!(
        o.warnings.iter().any(|x| x.contains("3 write grant(s) went with the deleted tags")),
        "two tag grants and the device's own: {:?}",
        o.warnings
    );
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_derived_tag_that_reads_tags_of_the_deleted_device_is_outside_it_and_refuses() {
    // d1 reads two tags of the device and its own path is under another device name: it is a thing outside the
    // device, and the delete of the device is refused for each of its inputs, as `delete_tags` of both would be
    let extra = json!({"derived": [{"id": "d1", "path": "Derived/Calc/A", "dtype": "float64",
                                   "inputs": {"a": "Plant A/PLC1/LEVEL", "b": "Plant A/PLC1/Spare"}, "expression": "a+b"}]});
    let (d, w, audit) = setup("inside", extra);
    let rev = config_revision(&d);
    let both = ["LEVEL".to_string(), "Spare".to_string()];
    let e1 = w.delete_tags(&audit, &actor(), A, &both, Some(&rev)).unwrap_err();
    let e2 = w.delete_device(&audit, &actor(), A, Some(&rev)).unwrap_err();
    assert_eq!(locs(&e1), locs(&e2));
    assert_eq!(locs(&e2), [r#"["derived","d1","inputs.a"]"#, r#"["derived","d1","inputs.b"]"#]);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_shape_text_that_mentions_a_deleted_tag_is_a_warning_once() {
    let mut s = stream("txt", json!(["Plant B/PLC2/Z"]));
    s["select"]["include"] = json!(["Plant B/PLC2/*"]);
    s["shape"]["template"] = json!("{\"v\":\"Spare\", \"w\":\"Pump.Run\"}");
    let (d, w, audit) = setup("shape", json!({"streams": [s]}));
    let rev = config_revision(&d);
    let o = w.delete_device(&audit, &actor(), A, Some(&rev)).unwrap();
    let said: Vec<&String> = o.warnings.iter().filter(|x| x.contains("stream txt")).collect();
    assert_eq!(said.len(), 1, "{:?}", o.warnings);
    fs::remove_dir_all(&d).unwrap();
}
