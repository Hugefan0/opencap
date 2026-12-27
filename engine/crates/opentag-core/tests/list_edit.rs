//! The lists of a project through the writer (`config::list_edit`): what an edit does on disk is the same for each of
//! them; what is special to one is at the end. The HTTP side (roles, headers, status codes) is in `opentag-api`.

mod common;

use std::fs;
use std::path::PathBuf;

use common::{actor, audited, broken_audit, directory, project, project_before, project_text, put};
use opentag_core::config::alarm_edit::read_alarms;
use opentag_core::config::alarms::AlarmSpec;
use opentag_core::config::audit::AuditLog;
use opentag_core::config::connection_edit::read_connections;
use opentag_core::config::derived::DerivedSpec;
use opentag_core::config::list_edit::{read_list, read_one, ListItem};
use opentag_core::config::logger::LogGroup;
use opentag_core::config::logger_edit::{history_sources, read_destinations};
use opentag_core::config::streams::StreamSpec;
use opentag_core::config::writes::{ConfigWriter, Outcome, WriteFailure};
use opentag_core::config::{config_revision, load_config};
use serde_json::{json, Value};

const NODE: &str = "# the node
instance: t
connections:
  historian: {type: mqtt, host: 192.0.2.30}
  other: {type: mqtt, host: 192.0.2.31}
logger:
  destinations:
    files: {type: csv, directory: data/logs}
    db: {type: sqlite, path: data/log.db}
";

fn setup(name: &str) -> (PathBuf, ConfigWriter, AuditLog) {
    let plant = json!({"version": 2, "title": "T", "channels": [{"name": "Plant A", "devices": [
        {"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1", "port": 502,
         "tags": [{"name": "FLOW_1", "address": "1", "dtype": "int16"}, {"name": "FLOW_2", "address": "2", "dtype": "int16"}]}]}],
        "revision": 3, "name": "p"});
    directory(&format!("list-edit-{name}"), &plant, NODE)
}

fn stream(id: &str) -> Value {
    json!({"id": id, "select": {"include": ["Plant A/**"]}, "trigger": {"kind": "interval", "every_ms": 1000},
           "shape": {"kind": "jq", "program": ".samples"}, "sink": {"type": "mqtt", "connection": "historian", "topic": "t"}})
}

fn derived_from(id: &str, path: &str, input: &str) -> Value {
    json!({"id": id, "path": path, "dtype": "float64", "inputs": {"a": input}, "expression": "a * 2"})
}

fn derived(id: &str) -> Value {
    derived_from(id, &format!("Derived/Calc/{id}"), "Plant A/PLC1/FLOW_1")
}

fn alarm(id: &str) -> Value {
    json!({"id": id, "tag": "Plant A/PLC1/FLOW_1", "type": "limit", "limits": {"hi": {"value": 80}}})
}

fn log_group(id: &str) -> Value {
    json!({"id": id, "select": {"include": ["Plant A/PLC1/*"]}, "trigger": {"kind": "interval", "every_ms": 1000},
           "destination": "files", "table": format!("t_{id}")})
}

/// `$check::<T>(entry)` for every list a project has; a new list gets its line here.
macro_rules! every_list {
    ($check:ident) => {{
        $check::<StreamSpec>(stream);
        $check::<DerivedSpec>(derived);
        $check::<AlarmSpec>(alarm);
        $check::<LogGroup>(log_group);
    }};
}

fn refused(r: Result<Outcome, WriteFailure>, status: u16) -> WriteFailure {
    let e = r.map(|o| (o.action, o.target)).unwrap_err();
    assert_eq!(e.status, status, "{}", e.message);
    e
}

fn ids<T: ListItem>(d: &std::path::Path) -> Vec<String> {
    let list = read_list::<T>(d).unwrap();
    list[T::ANSWER].as_array().unwrap().iter().map(|item| item["id"].as_str().unwrap().to_string()).collect()
}

fn round_trip<T: ListItem>(entry: fn(&str) -> Value) {
    let (d, w, audit) = setup(&format!("round-trip-{}", T::KEY));
    let (before, text) = (project(&d), project_text(&d));
    assert_eq!(read_list::<T>(&d).unwrap()["total"], 0);

    let rev = config_revision(&d);
    let made = w.create_item::<T>(&audit, &actor(), &entry("a"), Some(&rev)).unwrap();
    assert_eq!((made.action, made.target.as_str()), (format!("{}.create", T::AUDIT), "a"));
    assert_eq!(made.files, ["project.json"]);
    assert_eq!(made.changes[0]["path"], json!(format!("{}[a]", T::KEY)));
    assert_eq!((&made.changes[0]["old"], &made.changes[0]["new"]), (&Value::Null, &made.data));
    assert_ne!(made.revision, rev);
    assert_eq!(made.revision, config_revision(&d));
    // the rest of the project is as it was, the old file is kept and the engine loads the new one
    let mut rest = project(&d);
    let keys: Vec<&String> = rest.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["version", "title", "channels", "revision", "name", T::KEY], "the keys keep their order");
    rest.as_object_mut().unwrap().shift_remove(T::KEY);
    assert_eq!(rest, before);
    assert_eq!(project_before(&d).to_string(), serde_json::from_str::<Value>(&text).unwrap().to_string());
    load_config(&d).unwrap();

    // the list has the entry with its defaults, and so has a read of the one
    let list = read_list::<T>(&d).unwrap();
    assert_eq!(
        (&list["supported"], &list["total"], &list["revision"]),
        (&json!(true), &json!(1), &json!(made.revision))
    );
    assert_eq!(list[T::ANSWER][0], made.data);
    let (read_at, one) = read_one::<T>(&d, "a").unwrap().unwrap();
    assert_eq!((read_at, one.id()), (made.revision.clone(), "a"));
    assert!(read_one::<T>(&d, "zzz").unwrap().is_none());

    // a change keeps the place in the list
    let second = w.create_item::<T>(&audit, &actor(), &entry("b"), Some(&made.revision)).unwrap();
    let off = json!({"enabled": false});
    let patched = w.patch_item::<T>(&audit, &actor(), "a", &off, Some(&second.revision)).unwrap();
    assert_eq!(patched.action, format!("{}.update", T::AUDIT));
    assert_eq!((&patched.changes[0]["old"], &patched.changes[0]["new"]["enabled"]), (&made.data, &json!(false)));
    assert_eq!(ids::<T>(&d), ["a", "b"]);
    // the same again is no change: no revision, no audit entry; the answer still has the entry
    let mut same = entry("a");
    same["enabled"] = json!(false);
    let same = w.replace_item::<T>(&audit, &actor(), "a", &same, Some(&patched.revision)).unwrap();
    assert!(same.files.is_empty() && same.changes.is_empty());
    assert_eq!((same.revision, same.data), (patched.revision.clone(), patched.data));
    // `null` gives a field its default back
    let on = w.patch_item::<T>(&audit, &actor(), "a", &json!({"enabled": null}), Some(&patched.revision)).unwrap();
    assert_eq!(on.data, made.data);

    // the list leaves the file with its last entry
    let gone = w.delete_item::<T>(&audit, &actor(), "a", Some(&on.revision)).unwrap();
    assert_eq!((&gone.changes[0]["old"], &gone.changes[0]["new"]), (&made.data, &Value::Null));
    assert_eq!(ids::<T>(&d), ["b"]);
    w.delete_item::<T>(&audit, &actor(), "b", Some(&gone.revision)).unwrap();
    assert_eq!(project(&d), before);
    let log: Vec<String> = ["create", "create", "update", "update", "delete", "delete"]
        .iter()
        .map(|verb| format!("{}.{verb}", T::AUDIT))
        .collect();
    assert_eq!(audited(&d), log);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn an_entry_is_created_changed_and_deleted_and_the_rest_of_the_project_stays_as_it_was() {
    every_list!(round_trip);
}

fn refusals<T: ListItem>(entry: fn(&str) -> Value) {
    let (d, w, audit) = setup(&format!("refusals-{}", T::KEY));
    let rev = config_revision(&d);
    let revision = w.create_item::<T>(&audit, &actor(), &entry("a"), Some(&rev)).unwrap().revision;
    let before = project_text(&d);
    for (header, status) in [(None, 428), (Some("0000"), 412)] {
        refused(w.create_item::<T>(&audit, &actor(), &entry("b"), header), status);
        refused(w.replace_item::<T>(&audit, &actor(), "a", &entry("a"), header), status);
        refused(w.patch_item::<T>(&audit, &actor(), "a", &json!({}), header), status);
        refused(w.delete_item::<T>(&audit, &actor(), "a", header), status);
    }
    let rev = Some(revision.as_str());
    let e = refused(w.create_item::<T>(&audit, &actor(), &entry("a"), rev), 409);
    assert!(e.message.ends_with(&format!("{} \"a\" exists; PUT {}/a replaces it", T::NOUN, T::PATH)), "{}", e.message);
    for e in [
        refused(w.replace_item::<T>(&audit, &actor(), "z", &entry("z"), rev), 404),
        refused(w.patch_item::<T>(&audit, &actor(), "z", &json!({}), rev), 404),
        refused(w.delete_item::<T>(&audit, &actor(), "z", rev), 404),
    ] {
        assert_eq!(e.message, format!("no {} \"z\"", T::NOUN));
    }
    // a body that is not an entry, or another one
    let e = refused(w.create_item::<T>(&audit, &actor(), &json!([1]), rev), 422);
    assert_eq!(e.errors[0]["loc"], json!(["body"]));
    refused(w.patch_item::<T>(&audit, &actor(), "a", &json!([1]), rev), 422);
    for e in [
        refused(w.replace_item::<T>(&audit, &actor(), "a", &entry("b"), rev), 422),
        refused(w.patch_item::<T>(&audit, &actor(), "a", &json!({"id": "b"}), rev), 422),
    ] {
        assert!(e.message.ends_with("names \"b\" but the path names \"a\""), "{}", e.message);
        assert_eq!(e.errors[0]["loc"], json!(["body", "id"]));
    }
    // an entry has no field for a write grant, so none can come in with one
    let mut smuggled = entry("b");
    smuggled["write"] = json!({"roles": ["operator"], "interfaces": ["rest"]});
    let e = refused(w.create_item::<T>(&audit, &actor(), &smuggled, rev), 422);
    assert!(e.message.contains("unknown field `write`"), "{}", e.message);
    // a change that cannot be audited is not made
    refused(w.create_item::<T>(&broken_audit(&d), &actor(), &entry("b"), rev), 503);
    refused(w.delete_item::<T>(&broken_audit(&d), &actor(), "a", rev), 503);
    assert_eq!(project_text(&d), before);
    assert_eq!(config_revision(&d), revision);
    assert_eq!(audited(&d).len(), 1);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_refused_change_writes_nothing_and_says_what_is_wrong() {
    every_list!(refusals);
}

fn repair<T: ListItem>(entry: fn(&str) -> Value) {
    let (d, w, audit) = setup(&format!("repair-{}", T::KEY));
    // an entry someone broke by hand
    let mut p = project(&d);
    p[T::KEY] = json!([entry("a")]);
    p[T::KEY][0]["no_such_field"] = json!(1);
    put(&d, "project.json", p.to_string());
    let e = read_list::<T>(&d).unwrap_err();
    assert_eq!(e.status, 409);
    assert!(e.message.starts_with(&format!("project.json: {}: ", T::KEY)), "{}", e.message);
    assert!(e.message.ends_with("; fix it by hand first"), "{}", e.message);
    // a patch that leaves it broken is refused, one that repairs it is not
    let rev = config_revision(&d);
    refused(w.patch_item::<T>(&audit, &actor(), "a", &json!({"enabled": false}), Some(&rev)), 422);
    w.patch_item::<T>(&audit, &actor(), "a", &json!({"no_such_field": null}), Some(&rev)).unwrap();
    load_config(&d).unwrap();
    assert_eq!(ids::<T>(&d), ["a"]);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_patch_can_repair_an_entry_that_does_not_parse() {
    every_list!(repair);
}

fn without_a_project<T: ListItem>(entry: fn(&str) -> Value) {
    let (d, w, audit) = setup(&format!("no-project-{}", T::KEY));
    fs::remove_file(d.join("opentag.db")).unwrap();
    let list = read_list::<T>(&d).unwrap();
    assert_eq!((&list["supported"], &list["total"], &list[T::ANSWER]), (&json!(false), &json!(0), &json!([])));
    assert!(read_one::<T>(&d, "a").unwrap().is_none());
    let e = refused(w.create_item::<T>(&audit, &actor(), &entry("a"), Some(&config_revision(&d))), 409);
    assert!(e.message.starts_with("there is no project here"), "{}", e.message);
    assert!(!d.join("project.json").exists() && !d.join("opentag.db").exists());
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn without_a_project_the_lists_are_empty_and_nothing_can_be_added() {
    every_list!(without_a_project);
}

// ------------------------------------------------------------------------------------------------------ streams

#[test]
fn a_stream_needs_a_connection_of_the_node_and_the_connections_say_who_uses_them() {
    let (d, w, audit) = setup("connections");
    let rev = config_revision(&d);
    let mut lost = stream("x");
    lost["sink"]["connection"] = json!("nowhere");
    let e = refused(w.create_item::<StreamSpec>(&audit, &actor(), &lost, Some(&rev)), 422);
    assert_eq!(e.errors[0]["loc"], json!(["streams", "x", "sink", "connection"]), "{}", e.message);
    // the message names the files, not where they are
    assert!(!e.message.contains(&d.display().to_string()), "{}", e.message);
    // a host belongs to the node: a stream cannot bring its own
    let mut smuggled = stream("y");
    smuggled["sink"]["host"] = json!("203.0.113.9");
    let e = refused(w.create_item::<StreamSpec>(&audit, &actor(), &smuggled, Some(&rev)), 422);
    assert!(e.message.contains("unknown field"), "{}", e.message);
    w.create_item::<StreamSpec>(&audit, &actor(), &stream("a"), Some(&rev)).unwrap();
    assert_eq!(
        read_connections(&d).unwrap()["connections"],
        json!([{"name": "historian", "type": "mqtt", "address": "192.0.2.30:1883", "used_by": ["a"]},
               {"name": "other", "type": "mqtt", "address": "192.0.2.31:1883", "used_by": []}])
    );
    fs::remove_dir_all(&d).unwrap();
}

// ------------------------------------------------------------------------------------------------------ derived tags

#[test]
fn a_derived_tag_is_checked_against_the_tags_and_the_other_derived_tags() {
    let (d, w, audit) = setup("derived");
    let rev = config_revision(&d);
    let create = |id: &str, path: &str, input: &str, rev: &str| {
        w.create_item::<DerivedSpec>(&audit, &actor(), &derived_from(id, path, input), Some(rev))
    };
    let e = refused(create("x", "Derived/Calc/X", "Plant A/PLC1/NOPE", &rev), 422);
    assert_eq!(e.errors[0]["loc"], json!(["derived", "x", "inputs", "a"]), "{:?}", e.errors);
    let e = refused(create("x", "Plant A/PLC1/NEW", "Plant A/PLC1/FLOW_1", &rev), 422);
    assert!(e.message.contains("is a device of the project"), "{}", e.message);
    let e = refused(create("x", "Derived/Calc/X", "Derived/Calc/X", &rev), 422);
    assert!(e.message.contains("cycle"), "{}", e.message);
    // an expression tag needs an expression, and an input a name that can stand in one
    let mut none = derived("x");
    none.as_object_mut().unwrap().remove("expression");
    refused(w.create_item::<DerivedSpec>(&audit, &actor(), &none, Some(&rev)), 422);
    let reserved =
        json!({"id": "x", "path": "D/C/T", "dtype": "float64", "inputs": {"class": "A/B/C"}, "expression": "1"});
    let e = refused(w.create_item::<DerivedSpec>(&audit, &actor(), &reserved, Some(&rev)), 422);
    assert_eq!(e.errors[0]["loc"], json!(["derived", "x", "inputs", "class"]), "{:?}", e.errors);

    // b reads a: a cannot be made to read b, and cannot go before it
    let o = create("a", "Derived/Calc/A", "Plant A/PLC1/FLOW_1", &rev).unwrap();
    let o = create("b", "Derived/Calc/B", "Derived/Calc/A", &o.revision).unwrap();
    let round = derived_from("a", "Derived/Calc/A", "Derived/Calc/B");
    let e = refused(w.replace_item::<DerivedSpec>(&audit, &actor(), "a", &round, Some(&o.revision)), 422);
    assert!(e.message.contains("derived tags form a cycle: a -> b -> a"), "{}", e.message);
    let e = refused(w.delete_item::<DerivedSpec>(&audit, &actor(), "a", Some(&o.revision)), 409);
    assert_eq!(e.message, "derived tag \"a\" is an input of b; delete or change those first");
    let o = w.delete_item::<DerivedSpec>(&audit, &actor(), "b", Some(&o.revision)).unwrap();
    w.delete_item::<DerivedSpec>(&audit, &actor(), "a", Some(&o.revision)).unwrap();
    fs::remove_dir_all(&d).unwrap();
}

// ------------------------------------------------------------------------------------------------------ alarms

#[test]
fn an_alarm_needs_a_tag_that_fits_and_one_that_lost_its_tag_is_reported() {
    let (d, w, audit) = setup("alarms");
    let rev = config_revision(&d);
    let mut text = alarm("t");
    text["type"] = json!("digital");
    text["state"] = json!("open");
    text.as_object_mut().unwrap().remove("limits");
    let mut nowhere = alarm("n");
    nowhere["tag"] = json!("Plant A/PLC1/NOPE");
    for (bad, id, why) in [(nowhere, "n", "has no tag \"NOPE\""), (text, "t", "is not a text tag")] {
        let e = refused(w.create_item::<AlarmSpec>(&audit, &actor(), &bad, Some(&rev)), 422);
        assert!(e.message.contains(why), "{}", e.message);
        assert_eq!(e.errors[0]["loc"], json!(["alarms", id, "tag"]));
    }
    w.create_item::<AlarmSpec>(&audit, &actor(), &alarm("a"), Some(&rev)).unwrap();
    assert_eq!(read_alarms(&d).unwrap()["problems"], json!([]));
    // the tag goes by hand: the alarm stays in the list, with what is wrong
    put(&d, "project.json", project_text(&d).replace("\"name\":\"FLOW_1\"", "\"name\":\"OTHER\""));
    let list = read_alarms(&d).unwrap();
    assert_eq!((&list["total"], &list["problems"][0]["id"]), (&json!(1), &json!("a")), "{list}");
    fs::remove_dir_all(&d).unwrap();
}

// ------------------------------------------------------------------------------------------------------ log groups

#[test]
fn a_log_group_needs_a_destination_of_the_node_and_the_destinations_say_who_uses_them() {
    let (d, w, audit) = setup("log-groups");
    let rev = config_revision(&d);
    let mut lost = log_group("x");
    lost["destination"] = json!("nowhere");
    let e = refused(w.create_item::<LogGroup>(&audit, &actor(), &lost, Some(&rev)), 422);
    assert_eq!(e.errors[0]["loc"], json!(["log_groups", "x", "destination"]), "{}", e.message);
    let mut kept = log_group("a");
    kept["destination"] = json!("db");
    w.create_item::<LogGroup>(&audit, &actor(), &kept, Some(&rev)).unwrap();
    let list = read_destinations(&d).unwrap();
    let used: Vec<(&Value, &Value)> =
        list["destinations"].as_array().unwrap().iter().map(|d| (&d["name"], &d["used_by"])).collect();
    assert_eq!(used, [(&json!("db"), &json!(["a"])), (&json!("files"), &json!([]))]);
    let sources = history_sources(&d).unwrap();
    assert_eq!((sources.len(), sources[0].kind, sources[0].path.as_deref()), (1, "sqlite", Some("data/log.db")));
    fs::remove_dir_all(&d).unwrap();
}
