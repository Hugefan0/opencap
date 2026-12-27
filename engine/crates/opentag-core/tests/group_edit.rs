//! Editing the tag groups of a device (`config::group_edit`, TAG-15 / API-24): what the writer does on disk, and what
//! the rest of the project does when a group is renamed, moved or deleted.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{actor, directory, project, put, with_sections, NODE};
use opentag_core::config::audit::AuditLog;
use opentag_core::config::group_edit::{get_group, list_groups};
use opentag_core::config::reader::ConfigReader;
use opentag_core::config::writes::ConfigWriter;
use opentag_core::config::{config_revision, load_config};
use serde_json::{json, Value};

const ID: &str = "Plant A/PLC1";

fn tags() -> Value {
    json!([
        {"name": "LEVEL", "address": "1", "dtype": "int16"},
        {"name": "Pump.Speed", "address": "2", "dtype": "int16"},
        {"name": "Pump.Run", "address": "3", "dtype": "int16"},
        {"name": "Pump.Motor.Temp", "address": "4", "dtype": "int16"},
        {"name": "Valve.Open", "address": "5", "dtype": "int16"}
    ])
}

fn setup_with(name: &str, extra: Value) -> (PathBuf, ConfigWriter, AuditLog) {
    let plant = json!({"version": 2, "revision": 3, "name": "p", "title": "T", "channels": [{"name": "Plant A", "devices": [
        {"id": ID, "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1", "port": 502, "tags": tags()},
        {"id": "Plant A/PLC2", "channel": "Plant A", "name": "PLC2", "driver": "simulator", "host": "192.0.2.2", "port": 502,
         "tags": [{"name": "Pump.Speed", "address": "1", "dtype": "int16"}]}]}]});
    let made = directory(&format!("group-edit-{name}"), &with_sections(plant, &extra), NODE);
    load_config(&made.0).expect("the fixture project loads");
    made
}

fn setup(name: &str) -> (PathBuf, ConfigWriter, AuditLog) {
    setup_with(name, json!({}))
}

fn device(d: &Path) -> Value {
    project(d)["channels"][0]["devices"][0].clone()
}

fn tag_names(d: &Path) -> Vec<String> {
    device(d)["tags"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
}

fn stream(id: &str, include: Value, exclude: Value) -> Value {
    json!({"id": id, "select": {"include": include, "exclude": exclude},
           "trigger": {"kind": "on_change"},
           "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
           "sink": {"type": "mqtt", "connection": "broker", "topic": "t/{{device.name | slug}}"}})
}

#[test]
fn groups_are_listed_from_names_and_objects_and_an_empty_one_survives() {
    let (d, w, audit) = setup("list");
    let rd = ConfigReader::new(d.clone());
    let list = list_groups(&rd, ID).unwrap();
    let paths: Vec<&str> = list["groups"].as_array().unwrap().iter().map(|g| g["path"].as_str().unwrap()).collect();
    assert_eq!(paths, ["Pump", "Pump.Motor", "Valve"]);
    let pump = &list["groups"][0];
    assert_eq!(
        (pump["tags"].clone(), pump["total_tags"].clone(), pump["groups"].clone()),
        (json!(2), json!(3), json!(1))
    );
    assert_eq!(
        (pump["explicit"].clone(), pump["name"].clone(), pump["parent"].clone()),
        (json!(false), json!("Pump"), json!(""))
    );
    assert_eq!(get_group(&rd, ID, "Nope").unwrap_err().status, 404);
    assert_eq!(list_groups(&rd, "Plant A/Nope").unwrap_err().status, 404);

    // an empty group, by name and parent, with a description
    let rev = config_revision(&d);
    let o = w
        .create_group(
            &audit,
            &actor(),
            ID,
            &json!({"name": "Spare", "parent": "Pump", "description": "for the second pump"}),
            Some(&rev),
        )
        .unwrap();
    assert_eq!((o.action.as_str(), o.target.as_str()), ("group.create", "Plant A/PLC1#Pump.Spare"));
    assert_eq!(o.data["group"]["explicit"], json!(true));
    assert_eq!(o.data["group"]["total_tags"], json!(0));
    assert_eq!(device(&d)["groups"], json!([{"path": "Pump.Spare", "description": "for the second pump"}]));
    assert_eq!(tag_names(&d).len(), 5, "no tag was touched");
    // it loads, and a save through the model keeps it
    let loaded = load_config(&d).unwrap();
    let dev = loaded.devices().find(|x| x.id == ID).unwrap();
    assert_eq!(dev.groups.len(), 1);
    assert_eq!(get_group(&rd, ID, "Pump.Spare").unwrap()["group"]["description"], json!("for the second pump"));

    // a second one of that path, an implied one, a tag's name and a group below a tag are refused
    for (body, why) in [
        (json!({"path": "Pump.Spare"}), "already has a tag group"),
        (json!({"path": "Pump"}), "already has a tag group"),
        (json!({"path": "LEVEL"}), "cannot be both a tag and a tag group"),
        (json!({"path": "Pump.Speed.Sub"}), "cannot be both a tag and a tag group"),
    ] {
        let e = w.create_group(&audit, &actor(), ID, &body, Some(&o.revision)).unwrap_err();
        assert_eq!(e.status, 409, "{body}: {}", e.message);
        assert!(e.message.contains(why), "{body}: {}", e.message);
    }
    for body in [
        json!({"path": "_System"}),
        json!({"path": "A..B"}),
        json!({"path": " A"}),
        json!({}),
        json!({"path": "A", "scan_ms": -5}),
        json!({"path": "A", "enabled": "no"}),
        json!({"path": "A", "colour": 1}),
    ] {
        assert_eq!(w.create_group(&audit, &actor(), ID, &body, Some(&o.revision)).unwrap_err().status, 422, "{body}");
    }
    assert_eq!(
        w.create_group(&audit, &actor(), "Plant A/Nope", &json!({"path": "A"}), Some(&o.revision)).unwrap_err().status,
        404
    );
    assert_eq!(w.create_group(&audit, &actor(), ID, &json!({"path": "A"}), None).unwrap_err().status, 428);
    assert_eq!(w.create_group(&audit, &actor(), ID, &json!({"path": "A"}), Some("\"stale\"")).unwrap_err().status, 412);
    assert_eq!(config_revision(&d), o.revision, "a refusal writes nothing");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_description_makes_the_group_an_object_and_clearing_it_keeps_the_object() {
    let (d, w, audit) = setup("desc");
    let rev = config_revision(&d);
    let o = w.update_group(&audit, &actor(), ID, "Pump", &json!({"description": "Feed pump"}), Some(&rev)).unwrap();
    assert_eq!((o.action.as_str(), o.target.as_str()), ("group.update", "Plant A/PLC1#Pump"));
    assert_eq!(device(&d)["groups"], json!([{"path": "Pump", "description": "Feed pump"}]));
    assert_eq!(o.data["tags_renamed"], json!(0));
    // the same again is not a write
    let same =
        w.update_group(&audit, &actor(), ID, "Pump", &json!({"description": "Feed pump"}), Some(&o.revision)).unwrap();
    assert!(same.files.is_empty());
    assert_eq!(same.revision, o.revision);
    let o = w.update_group(&audit, &actor(), ID, "Pump", &json!({"description": null}), Some(&o.revision)).unwrap();
    assert_eq!(device(&d)["groups"], json!([{"path": "Pump"}]));
    assert_eq!(
        w.update_group(&audit, &actor(), ID, "Nope", &json!({"description": "x"}), Some(&o.revision))
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(
        w.update_group(&audit, &actor(), ID, "Pump", &json!({"description": 5}), Some(&o.revision)).unwrap_err().status,
        422
    );
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_rename_renames_every_tag_below_in_one_audited_change() {
    let (d, w, audit) = setup("rename");
    let rev = config_revision(&d);
    let o = w.update_group(&audit, &actor(), ID, "Pump", &json!({"description": "Feed pump"}), Some(&rev)).unwrap();
    let o = w.create_group(&audit, &actor(), ID, &json!({"path": "Pump.Motor.Spare"}), Some(&o.revision)).unwrap();
    let o = w.update_group(&audit, &actor(), ID, "Pump", &json!({"name": "P101"}), Some(&o.revision)).unwrap();
    assert_eq!((o.action.as_str(), o.target.as_str()), ("group.rename", "Plant A/PLC1#Pump"));
    assert_eq!(tag_names(&d), ["LEVEL", "P101.Speed", "P101.Run", "P101.Motor.Temp", "Valve.Open"]);
    assert_eq!(
        device(&d)["groups"],
        json!([{"path": "P101", "description": "Feed pump"}, {"path": "P101.Motor.Spare"}]),
        "the group objects follow, with their descriptions"
    );
    assert_eq!(o.data["tags_renamed"], json!(3));
    assert_eq!(o.data["group"]["path"], json!("P101"));
    assert_eq!(o.files, ["project.json"]);
    // the other device's group of the same name is not this one
    assert_eq!(project(&d)["channels"][0]["devices"][1]["tags"][0]["name"], json!("Pump.Speed"));
    // the addresses, types and order of the tags are what they were
    assert_eq!(
        device(&d)["tags"][3],
        json!({"name": "P101.Motor.Temp", "address": "4", "dtype": "int16", "enabled": true})
    );
    load_config(&d).unwrap();

    // one audit entry, naming the tags before and after
    let audit_text = fs::read_to_string(d.join("audit.jsonl")).unwrap();
    let entry: Value = audit_text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .rfind(|e| e["action"] == "group.rename")
        .unwrap();
    assert_eq!(audit_text.lines().filter(|l| l.contains("group.rename")).count(), 1);
    assert_eq!(entry["target"], json!("Plant A/PLC1#Pump"));
    let text = entry.to_string();
    assert!(text.contains("Pump.Motor.Temp") && text.contains("P101.Motor.Temp"), "{text}");

    // move a group below another, and back to the device level
    let o = w.update_group(&audit, &actor(), ID, "Valve", &json!({"parent": "P101"}), Some(&o.revision)).unwrap();
    assert!(tag_names(&d).contains(&"P101.Valve.Open".to_string()));
    let o = w
        .update_group(&audit, &actor(), ID, "P101.Motor", &json!({"parent": "", "name": "Motor 1"}), Some(&o.revision))
        .unwrap();
    assert!(tag_names(&d).contains(&"Motor 1.Temp".to_string()));
    assert!(device(&d)["groups"].as_array().unwrap().contains(&json!({"path": "Motor 1.Spare"})));
    let o = w
        .update_group(&audit, &actor(), ID, "P101.Valve", &json!({"path": "Valves.Inlet"}), Some(&o.revision))
        .unwrap();
    assert!(tag_names(&d).contains(&"Valves.Inlet.Open".to_string()));

    // refusals: an existing group, a tag's name, into itself, a bad name; nothing is written
    for (body, status) in [
        (json!({"name": "Motor 1"}), 409),
        (json!({"name": "LEVEL"}), 409),
        (json!({"path": "LEVEL.Sub"}), 409),
        (json!({"parent": "P101.Sub"}), 422),
        (json!({"name": "_x"}), 422),
        (json!({"name": "a.b"}), 422),
        (json!({"path": "X", "name": "X"}), 422),
    ] {
        let e = w.update_group(&audit, &actor(), ID, "P101", &body, Some(&o.revision)).unwrap_err();
        assert_eq!(e.status, status, "{body}: {}", e.message);
    }
    assert_eq!(config_revision(&d), o.revision);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn what_names_the_tags_of_a_renamed_group_follows_it() {
    let extra = json!({
        "alarms": [{"id": "pump-run", "tag": "Plant A/PLC1/Pump.Run", "type": "digital", "state": true},
                   {"id": "level", "tag": "Plant A/PLC1/LEVEL", "type": "digital", "state": true}],
        "derived": [{"id": "d1", "path": "Derived/Calc/A", "dtype": "float64",
                     "inputs": {"a": "Plant A/PLC1/Pump.Speed", "b": "Plant A/PLC1/LEVEL", "c": "Plant A/PLC2/Pump.Speed"}, "expression": "a + b + c"}],
        "streams": [stream("s1", json!(["Plant A/PLC1/Pump.*", "group:Plant A/PLC1/Pump.Motor", "Plant A/PLC2/**"]), json!(["Plant A/PLC1/Pump.Run"])),
                    stream("s2", json!(["Plant A/**"]), json!([])),
                    stream("s3", json!(["group:Plant A/PLC1/Pump"]), json!([]))],
        "log_groups": [{"id": "wide", "select": {"include": ["Plant A/PLC1/Pump.Speed", "Plant A/PLC1/LEVEL"]},
                        "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "files", "table": "pumps",
                        "layout": "wide", "columns": {"Plant A/PLC1/Pump.Speed": "speed"}}],
    });
    let (d, w, audit) = setup_with("follow", extra);
    let rev = config_revision(&d);
    let o = w.update_group(&audit, &actor(), ID, "Pump", &json!({"name": "P101"}), Some(&rev)).unwrap();
    let f = project(&d);
    assert_eq!(f["alarms"][0]["tag"], json!("Plant A/PLC1/P101.Run"));
    assert_eq!(f["alarms"][1]["tag"], json!("Plant A/PLC1/LEVEL"));
    assert_eq!(
        f["derived"][0]["inputs"],
        json!({"a": "Plant A/PLC1/P101.Speed", "b": "Plant A/PLC1/LEVEL", "c": "Plant A/PLC2/Pump.Speed"})
    );
    assert_eq!(
        f["streams"][0]["select"],
        json!({"include": ["Plant A/PLC1/P101.*", "group:Plant A/PLC1/P101.Motor", "Plant A/PLC2/**"], "exclude": ["Plant A/PLC1/P101.Run"]})
    );
    assert_eq!(
        f["streams"][1]["select"]["include"],
        json!(["Plant A/**"]),
        "a wildcard that still reaches them is left alone"
    );
    assert_eq!(f["streams"][2]["select"]["include"], json!(["group:Plant A/PLC1/P101"]));
    assert_eq!(f["log_groups"][0]["select"]["include"], json!(["Plant A/PLC1/P101.Speed", "Plant A/PLC1/LEVEL"]));
    assert_eq!(f["log_groups"][0]["columns"], json!({"Plant A/PLC1/P101.Speed": "speed"}));
    let updated = o.data["references_updated"].as_array().unwrap();
    let fields: Vec<String> = updated
        .iter()
        .map(|u| {
            format!("{} {} {}", u["kind"].as_str().unwrap(), u["id"].as_str().unwrap(), u["field"].as_str().unwrap())
        })
        .collect();
    for want in [
        "alarm pump-run tag",
        "derived tag d1 inputs.a",
        "stream s1 select.include[0]",
        "stream s1 select.include[1]",
        "stream s1 select.exclude[0]",
        "stream s3 select.include[0]",
        "log group wide select.include[0]",
        "log group wide columns.Plant A/PLC1/Pump.Speed",
    ] {
        assert!(fields.iter().any(|f| f == want), "{want} in {fields:?}");
    }
    assert_eq!(updated.len(), 8, "{fields:?}");
    let loaded = load_config(&d).unwrap();
    assert!(loaded.warnings.iter().all(|w| !w.contains("alarm")), "{:?}", loaded.warnings);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_rename_a_selection_would_not_follow_is_refused_with_the_list() {
    let extra = json!({
        "streams": [stream("by-pattern", json!(["Plant A/PLC1/Pum*.*"]), json!([])),
                    stream("fine", json!(["Plant A/PLC1/Pump.Speed"]), json!([])),
                    stream("excluded", json!(["Plant A/**"]), json!(["**/Pump.Run"]))],
        "log_groups": [{"id": "all-pumps", "select": {"include": ["*/*/Pump.*"]},
                        "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "files", "table": "pumps"}],
    });
    let (d, w, audit) = setup_with("select", extra);
    let before = opentag_core::config::store::text(&d, "project.json").unwrap();
    let rev = config_revision(&d);
    let e = w.update_group(&audit, &actor(), ID, "Pump", &json!({"name": "P101"}), Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    assert!(e.message.contains("3 thing(s)"), "{}", e.message);
    let locs: Vec<Value> = e.errors.iter().map(|x| x["loc"].clone()).collect();
    assert_eq!(
        locs,
        [
            json!(["streams", "by-pattern", "select"]),
            json!(["streams", "excluded", "select"]),
            json!(["log_groups", "all-pumps", "select"])
        ]
    );
    assert!(e.errors[0]["msg"].as_str().unwrap().contains("would stop selecting 3 tag(s)"), "{}", e.errors[0]["msg"]);
    // an exclude that would stop covering a tag is refused too: the tag would start to be sent
    assert!(
        e.errors[1]["msg"].as_str().unwrap().contains("would no longer exclude 1 tag(s)"),
        "{}",
        e.errors[1]["msg"]
    );
    assert_eq!(e.errors[0]["type"], json!("selection"));
    assert_eq!(opentag_core::config::store::text(&d, "project.json").unwrap(), before, "nothing was written");
    assert!(
        !d.join("audit.jsonl").exists() || !fs::read_to_string(d.join("audit.jsonl")).unwrap().contains("group.rename")
    );
    // a rename the patterns do follow goes through: `Pum*.*` and `Pump.*` match the new name as they did the old
    let o = w.update_group(&audit, &actor(), ID, "Pump.Motor", &json!({"name": "Drive"}), Some(&rev)).unwrap();
    assert_eq!(o.data["tags_renamed"], json!(1));
    assert!(o.warnings.iter().all(|w| !w.contains("now also selects")), "{:?}", o.warnings);
    // a move into what an include pattern selects is what the pattern is for: it goes through, and the answer says
    // which stream now sends the tags
    let o = w.update_group(&audit, &actor(), ID, "Valve", &json!({"parent": "Pump"}), Some(&o.revision)).unwrap();
    let said: Vec<&String> = o.warnings.iter().filter(|w| w.contains("now also selects")).collect();
    assert_eq!(said.len(), 2, "{:?}", o.warnings);
    assert!(
        said[0].contains("stream by-pattern now also selects 1 tag(s) of the group (for example \"Pump.Valve.Open\")")
    );
    assert!(said[1].starts_with("log group all-pumps now also selects 1 tag(s)"));
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_write_grant_refuses_the_rename_and_goes_with_a_deleted_tag() {
    let (d, w, audit) = setup("grant");
    // the grants are put there by hand: no route of the API adds one. One is on a tag of the group `Valve`, the other
    // is on `LEVEL` and reads `Pump.Run` in an interlock.
    let mut f = project(&d);
    let grant = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 85, "max_step": 10,
                       "max_per_minute": 6, "confirm": "single", "read_back": true});
    {
        let dev = &mut f["channels"][0]["devices"][0];
        dev["driver"] = json!("modbus_tcp");
        dev["writes"] = json!({"enabled": true, "identity": {"vendor": "ACME", "serial": "1234"}});
        for (i, t) in dev["tags"].as_array_mut().unwrap().iter_mut().enumerate() {
            t["address"] = json!(format!("40010{i}"));
        }
        dev["tags"][4]["write"] = grant.clone();
        dev["tags"][0]["write"] = grant.clone();
        dev["tags"][0]["write"]["interlocks"] = json!(["Pump.Run == 1"]);
    }
    put(&d, "project.json", serde_json::to_string_pretty(&f).unwrap());
    load_config(&d).expect("the project with grants loads");
    let rev = config_revision(&d);
    let before = opentag_core::config::store::text(&d, "project.json").unwrap();
    let granted = device(&d)["tags"][4]["write"].clone();

    let e = w.update_group(&audit, &actor(), ID, "Valve", &json!({"name": "V1"}), Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409, "{}", e.message);
    assert_eq!(e.errors.len(), 1);
    assert_eq!(e.errors[0]["loc"], json!(["tags", "Valve.Open", "write"]));
    assert_eq!(e.errors[0]["type"], json!("write_grant"));
    // a grant elsewhere that reads a tag of the group in an interlock: the same refusal, for a rename and for a delete
    for e in [
        w.update_group(&audit, &actor(), ID, "Pump", &json!({"name": "P101"}), Some(&rev)).unwrap_err(),
        w.delete_group(&audit, &actor(), ID, "Pump", true, Some(&rev)).unwrap_err(),
    ] {
        assert_eq!(e.status, 409, "{}", e.message);
        assert_eq!(e.errors[0]["loc"], json!(["tags", "LEVEL", "write.interlocks"]));
        assert!(e.errors[0]["msg"].as_str().unwrap().contains("\"Pump.Run\""), "{}", e.errors[0]["msg"]);
    }
    assert_eq!(opentag_core::config::store::text(&d, "project.json").unwrap(), before);

    // a group without a granted tag renames; the description of a group with one can be set; the grants stay as they are
    let o = w.update_group(&audit, &actor(), ID, "Pump.Motor", &json!({"name": "Drive"}), Some(&rev)).unwrap();
    let o = w.update_group(&audit, &actor(), ID, "Valve", &json!({"description": "d"}), Some(&o.revision)).unwrap();
    let now = device(&d)["tags"][4]["write"].clone();
    for key in ["roles", "interfaces", "confirm", "max_per_minute", "read_back"] {
        assert_eq!(now[key], granted[key], "{key}: the grant is untouched");
    }
    assert_eq!(
        (now["min"].as_f64(), now["max"].as_f64(), now["max_step"].as_f64()),
        (Some(0.0), Some(85.0), Some(10.0))
    );
    // deleting the group takes the tag and its grant, as deleting the tag does
    let o = w.delete_group(&audit, &actor(), ID, "Valve", true, Some(&o.revision)).unwrap();
    assert_eq!(o.data["deleted"], json!({"path": "Valve", "tags": 1, "groups": 0, "write_grants": 1}));
    assert!(o.warnings.iter().any(|w| w.contains("1 write grant(s) went with the deleted tags")), "{:?}", o.warnings);
    assert!(device(&d)["tags"][0]["write"].is_object(), "the other grant is still there");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn deleting_a_group_needs_the_choice_and_nothing_that_names_it() {
    let extra = json!({
        "alarms": [{"id": "pump-run", "tag": "Plant A/PLC1/Pump.Run", "type": "digital", "state": true}],
        "streams": [stream("s1", json!(["Plant A/PLC1/Pump.Motor.*", "Plant A/**"]), json!([]))],
    });
    let (d, w, audit) = setup_with("delete", extra);
    let rev = config_revision(&d);
    let before = opentag_core::config::store::text(&d, "project.json").unwrap();
    // not empty: the choice is asked for
    let e = w.delete_group(&audit, &actor(), ID, "Valve", false, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409);
    assert!(
        e.message.contains("is not empty (1 tag(s), 0 group(s))") && e.message.contains("recursive=true"),
        "{}",
        e.message
    );
    // named by an alarm and by a stream: refused with both, also with the choice made
    let e = w.delete_group(&audit, &actor(), ID, "Pump", true, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 409);
    let locs: Vec<Value> = e.errors.iter().map(|x| x["loc"].clone()).collect();
    assert_eq!(locs, [json!(["alarms", "pump-run", "tag"]), json!(["streams", "s1", "select.include[0]"])]);
    assert_eq!(opentag_core::config::store::text(&d, "project.json").unwrap(), before);
    assert_eq!(w.delete_group(&audit, &actor(), ID, "Nope", true, Some(&rev)).unwrap_err().status, 404);

    // a wildcard that merely reaches the tags does not stand in the way
    let o = w.delete_group(&audit, &actor(), ID, "Valve", true, Some(&rev)).unwrap();
    assert_eq!((o.action.as_str(), o.target.as_str()), ("group.delete", "Plant A/PLC1#Valve"));
    assert_eq!(o.data["deleted"], json!({"path": "Valve", "tags": 1, "groups": 0, "write_grants": 0}));
    assert_eq!(tag_names(&d), ["LEVEL", "Pump.Speed", "Pump.Run", "Pump.Motor.Temp"]);

    // an empty group object goes without the choice; the device has no `groups` key afterwards
    let o = w.create_group(&audit, &actor(), ID, &json!({"path": "Spare.Sub"}), Some(&o.revision)).unwrap();
    let e = w.delete_group(&audit, &actor(), ID, "Spare", false, Some(&o.revision)).unwrap_err();
    assert!(e.message.contains("(0 tag(s), 1 group(s))"), "{}", e.message);
    let o = w.delete_group(&audit, &actor(), ID, "Spare.Sub", false, Some(&o.revision)).unwrap();
    assert!(device(&d).get("groups").is_none(), "{}", device(&d));
    assert_eq!(o.revision, config_revision(&d));
    let audit_text = fs::read_to_string(d.join("audit.jsonl")).unwrap();
    for action in ["group.create", "group.delete"] {
        assert!(audit_text.contains(action), "{action} in the audit log");
    }
    load_config(&d).unwrap();
    fs::remove_dir_all(&d).unwrap();
}

/// What `opentag-engine check` and the load say about group objects a hand-edited file may carry.
#[test]
fn a_hand_written_group_object_is_checked_at_load() {
    let (d, _w, _audit) = setup("load");
    let original = project(&d);
    let with = |groups: Value, tags: Option<Value>| -> Result<Vec<String>, String> {
        let mut f = original.clone();
        f["channels"][0]["devices"][0]["groups"] = groups;
        if let Some(t) = tags {
            f["channels"][0]["devices"][0]["tags"] = t;
        }
        put(&d, "project.json", serde_json::to_string_pretty(&f).unwrap());
        load_config(&d).map(|l| l.warnings).map_err(|e| e.to_string())
    };
    // well formed: an empty group, a described one, one below a group nothing else names
    let warnings =
        with(json!([{"path": "Spare"}, {"path": "Pump", "description": "d"}, {"path": "A.B.C"}]), None).unwrap();
    assert!(warnings.iter().all(|w| !w.contains("tag group")), "{warnings:?}");
    for (groups, why) in [
        (json!([{"path": "LEVEL"}]), "'LEVEL' is both a tag and a tag group"),
        (json!([{"path": "Pump.Speed.Raw"}]), "'Pump.Speed' is both a tag and a tag group"),
        (json!([{"path": ""}]), "a tag group needs a path"),
        (json!([{"path": ".Pump"}]), "empty segment"),
        (json!([{"path": "Pump."}]), "empty segment"),
        (json!([{"path": "A"}, {"path": "A"}]), "duplicate tag groups ['A']"),
        (json!([{"path": "_Statistics"}]), "reserved group name"),
        (json!([{"path": "A._hidden"}]), "tag group 'A._hidden' has a segment starting with '_'"),
        (json!([{"path": "A. B"}]), "in tag group 'A. B'"),
        (json!([{"path": "A.\"B\""}]), "in tag group 'A.\"B\"'"),
        (json!([{"path": "A", "colour": "red"}]), "unknown field `colour`"),
        (json!([{"description": "no path"}]), "missing field `path`"),
    ] {
        let e = with(groups.clone(), None).unwrap_err();
        assert!(e.contains(why), "{groups}: {e}");
    }
    // a tag that is also a group only because another tag lies below it loaded before group objects existed: it still
    // loads, and the load says so
    let tags = json!([{"name": "Pump", "address": "1", "dtype": "int16"}, {"name": "Pump.Speed", "address": "2", "dtype": "int16"}]);
    let warnings = with(json!([]), Some(tags)).unwrap();
    assert!(
        warnings.iter().any(|w| w.contains("Plant A/PLC1: ['Pump'] is both a tag and a tag group")),
        "{warnings:?}"
    );
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_project_without_group_objects_is_written_as_before() {
    let (d, w, audit) = setup("same");
    let rev = config_revision(&d);
    let o = w.create_group(&audit, &actor(), ID, &json!({"path": "Spare"}), Some(&rev)).unwrap();
    let o = w.delete_group(&audit, &actor(), ID, "Spare", false, Some(&o.revision)).unwrap();
    let f = project(&d);
    assert!(f["channels"][0]["devices"][0].get("groups").is_none());
    assert!(f["channels"][0]["devices"][1].get("groups").is_none());
    let names: Vec<&str> = f["channels"][0]["devices"][0]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["LEVEL", "Pump.Speed", "Pump.Run", "Pump.Motor.Temp", "Valve.Open"]);
    assert_eq!(o.revision, config_revision(&d));
    fs::remove_dir_all(&d).unwrap();
}

/// A rename or move changes the name of a tag and nothing else of it: the `array` shape and the data types of D-470 and
/// D-471 are in the file afterwards as they were, and the project still loads with them.
#[test]
fn a_rename_carries_the_array_shape_and_every_dtype_of_a_tag_through() {
    let tags = json!([
        {"name": "Curve.Points", "address": "40010", "dtype": "int16", "array": [4]},
        {"name": "Curve.Grid", "address": "40020", "dtype": "float32", "array": [2, 3]},
        {"name": "Curve.Sub.Row", "address": "40030[2]", "dtype": "uint16"},
        {"name": "Curve.Code", "address": "40040", "dtype": "bcd16"},
        {"name": "Curve.Long", "address": "40041", "dtype": "bcd32"},
        {"name": "Curve.Byte", "address": "Flags", "dtype": "uint8"},
        {"name": "Curve.Char", "address": "Trim", "dtype": "int8"},
        {"name": "Curve.When", "address": "Stamp", "dtype": "date", "array": [2]},
        {"name": "Other", "address": "40050", "dtype": "int16"}
    ]);
    let channels = json!([{"name": "Plant A", "devices": [
        {"id": ID, "channel": "Plant A", "name": "PLC1", "driver": "ab_logix", "host": "192.0.2.1", "port": 44818, "tags": tags}]}]);
    let (d, w, audit) = setup_with("arrays", json!({"channels": channels}));
    // what the file holds of each tag before, keyed by the name it will have
    let rest = |t: &Value| {
        let mut t = t.clone();
        t.as_object_mut().unwrap().remove("name");
        t.as_object_mut().unwrap().remove("enabled"); // written out by the first API write, `true` either way
        t
    };
    let before: Vec<(String, Value)> = device(&d)["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["name"].as_str().unwrap().replacen("Curve", "Line 1.Profile", 1), rest(t)))
        .collect();
    let rev = config_revision(&d);
    let o = w.update_group(&audit, &actor(), ID, "Curve", &json!({"path": "Line 1.Profile"}), Some(&rev)).unwrap();
    assert_eq!(o.body()["data"]["tags_renamed"], 8);
    let after: Vec<(String, Value)> = device(&d)["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["name"].as_str().unwrap().to_string(), rest(t)))
        .collect();
    assert_eq!(after, before);
    assert_eq!(after[1].0, "Line 1.Profile.Grid");
    assert_eq!(after[1].1["array"], json!([2, 3]));
    assert_eq!(after[7].1, json!({"address": "Stamp", "dtype": "date", "array": [2]}));
    // and the model reads them back as arrays and as the new types
    let loaded = load_config(&d).unwrap();
    let dev = loaded.devices().find(|x| x.id == ID).unwrap();
    let tag = |n: &str| dev.tags.iter().find(|t| t.name == n).unwrap_or_else(|| panic!("no tag {n}"));
    assert_eq!(tag("Line 1.Profile.Points").array, Some(vec![4]));
    assert_eq!(tag("Line 1.Profile.Grid").array, Some(vec![2, 3]));
    assert_eq!(tag("Line 1.Profile.When").dtype.as_str(), "date");
    assert_eq!(tag("Line 1.Profile.Code").dtype.as_str(), "bcd16");
    assert_eq!(tag("Line 1.Profile.Byte").dtype.as_str(), "uint8");
    assert_eq!(tag("Line 1.Profile.Char").dtype.as_str(), "int8");
    fs::remove_dir_all(&d).unwrap();
}

/// The KEPServerEX tag CSV has a row per tag and none per group: the group path is in the `Tag Name`, so an export and
/// an import of a device with group objects keep the names, and the group objects stay where they are.
#[test]
fn the_tag_csv_keeps_group_paths_in_the_names_and_leaves_group_objects_alone() {
    use opentag_core::config::kep_csv::{parse_kep_csv, render_kep_csv};
    use opentag_core::config::{DType, Tag};
    fn no_check(_: &str, _: &Tag) -> Option<String> {
        None
    }
    let (d, w, audit) = setup("csv");
    let rev = config_revision(&d);
    w.create_group(&audit, &actor(), ID, &json!({"path": "Spare", "description": "kept"}), Some(&rev)).unwrap();
    let loaded = load_config(&d).unwrap();
    let dev = loaded.devices().find(|x| x.id == ID).unwrap().clone();
    let text = render_kep_csv(&dev.tags);
    assert!(text.contains("\r\nPump.Motor.Temp,"), "{text}");
    assert!(!text.contains("Spare"), "a group has no row of its own: {text}");
    let read = parse_kep_csv(&text, "simulator", None, &no_check);
    assert!(read.errors.is_empty(), "{:?}", read.errors);
    let names = |tags: &[Tag]| tags.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&read.tags), names(&dev.tags));
    // the tags of the file next to the device's group objects are a device the project accepts
    let mut again = dev.clone();
    again.tags = read.tags;
    again.validate().unwrap();
    assert_eq!(again.groups, dev.groups);
    // a row named like a group object is reported when the device is checked, as any tag of that name is
    again.tags.push(Tag::new("Spare", "9", DType::Int16));
    let e = again.validate().unwrap_err();
    assert!(e.contains("Spare"), "{e}");
    fs::remove_dir_all(&d).unwrap();
}
