//! Channels, devices and tags through the writer (`config::device_edit`, `config::tag_edit`): what an edit does on disk.
//! The HTTP side is in `opentag-api`; renames and deletes of a tag that others name are in `tag_references.rs`, those of
//! a tag group in `group_edit.rs`.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use common::{actor, audited, broken_audit, directory, project, project_text, put};
use opentag_core::config::audit::AuditLog;
use opentag_core::config::config_revision;
use opentag_core::config::tag_edit::OnDuplicate;
use opentag_core::config::writes::{ConfigWriter, DeviceCheck, TagCheck, WriteFailure};
use serde_json::{json, Value as Json};

fn plant() -> Json {
    json!({"version": 2, "revision": 1, "channels": [{"name": "Site 001", "devices": [
        {"id": "Site 001/PUMP", "channel": "Site 001", "name": "PUMP", "driver": "simulator", "host": "192.0.2.1", "port": 502,
         "tags": [{"name": "T1", "address": "1", "dtype": "int16"}]}]}]})
}

fn setup(name: &str) -> (PathBuf, ConfigWriter, AuditLog) {
    directory(&format!("project-edit-{name}"), &plant(), "instance: t\n")
}

/// [`setup`] with a write grant on the tag.
fn setup_with_grant(name: &str) -> (PathBuf, ConfigWriter, AuditLog) {
    let mut plant = plant();
    plant["channels"][0]["devices"][0]["tags"][0]["write"] =
        json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 10});
    directory(&format!("project-edit-{name}"), &plant, "instance: t\n")
}

/// A project is edited through the API (D-228), in `project.json` and with `If-Match`, a version of its own and an audit line.
#[test]
fn a_project_v2_is_edited_in_project_json_with_the_other_sections_kept() {
    let mut plant = plant();
    let channels = plant.as_object_mut().unwrap().shift_remove("channels").unwrap();
    for (key, section) in
        [("title", json!("Plant")), ("channels", channels), ("alarms", json!([])), ("name", json!("p"))]
    {
        plant[key] = section;
    }
    let (d, w, audit) = directory("project-edit-sections", &plant, "instance: t\n");
    let rev = config_revision(&d);
    // a stale revision and a missing one are refused, nothing is written
    let channel = json!({"name": "B", "devices": []});
    assert_eq!(w.create_channel(&audit, &actor(), &channel, Some("stale")).unwrap_err().status, 412);
    assert_eq!(w.create_channel(&audit, &actor(), &channel, None).unwrap_err().status, 428);
    let o = w.create_channel(&audit, &actor(), &channel, Some(&rev)).unwrap();
    assert_eq!(o.files, ["project.json"]);
    assert_eq!(opentag_core::config::store::versions(&d, None, 9).unwrap().len(), 2);
    // every other section is as it was, and in its place
    let after = project(&d);
    let keys: Vec<&String> = after.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["version", "revision", "title", "channels", "alarms", "name"]);
    assert_eq!((&after["title"], &after["alarms"], &after["name"]), (&json!("Plant"), &json!([]), &json!("p")));
    assert_eq!(after["channels"].as_array().unwrap().len(), 2);
    // a device and a tag
    let dev = json!({"id": "B/NEW", "channel": "B", "name": "NEW", "driver": "simulator", "host": "h", "port": 1, "tags": []});
    let o = w.create_device(&audit, &actor(), "B", &dev, Some(&o.revision)).unwrap();
    let tag = json!({"name": "X", "address": "2", "dtype": "int16"});
    let o = w.create_tags(&audit, &actor(), "B/NEW", &tag, Some(&o.revision)).unwrap();
    let o = w.delete_device(&audit, &actor(), "B/NEW", Some(&o.revision)).unwrap();
    assert_eq!(project(&d)["channels"][1]["devices"], json!([]));
    // an invalid change is a 422 and writes nothing
    let before = project_text(&d);
    let bad = json!({"name": "X", "address": "2", "dtype": "no_such_type"});
    let e = w.create_tags(&audit, &actor(), "Site 001/PUMP", &bad, Some(&o.revision)).unwrap_err();
    assert_eq!(e.status, 422, "{e:?}");
    assert_eq!(project_text(&d), before);
    assert_eq!(audited(&d), ["channel.create", "device.create", "tag.create", "device.delete"]);
    fs::remove_dir_all(&d).unwrap();
}

/// RFC 0002 §14.2: an edit of something else cannot add, change or drop a grant.
#[test]
fn an_edit_of_a_device_or_a_tag_cannot_add_change_or_drop_a_grant() {
    let (d, w, audit) = setup("no-grant");
    let rev = config_revision(&d);
    let dev = json!({"id": "Site 001/NEW", "channel": "Site 001", "name": "NEW", "driver": "simulator", "host": "h", "port": 1,
        "writes": {"enabled": true, "identity": "none"}, "tags": []});
    let grant = json!({"name": "G", "address": "2", "dtype": "int16",
        "write": {"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 10}});
    for e in [
        w.create_device(&audit, &actor(), "Site 001", &dev, Some(&rev)).unwrap_err(),
        w.create_tags(&audit, &actor(), "Site 001/PUMP", &grant, Some(&rev)).unwrap_err(),
        w.update_tag(&audit, &actor(), "Site 001/PUMP", "T1", &grant, true, Some(&rev)).unwrap_err(),
    ] {
        assert_eq!(e.status, 422, "{e:?}");
        assert!(e.message.contains("cannot add or change a write grant"), "{e:?}");
    }
    fs::remove_dir_all(&d).unwrap();

    // a grant that is already there stays when the tag is edited with it, and may not be dropped by an edit
    let (d, w, audit) = setup_with_grant("keep-grant");
    let rev = config_revision(&d);
    let with = json!({"name": "T1", "address": "9", "dtype": "int16",
        "write": {"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 10}});
    let o = w.update_tag(&audit, &actor(), "Site 001/PUMP", "T1", &with, true, Some(&rev)).unwrap();
    assert!(project_text(&d).contains("\"address\":\"9\""));
    let without = json!({"name": "T1", "address": "9", "dtype": "int16"});
    // a PUT that does not mention the grant keeps it (an editor that does not know grants is not refused)
    let put = w
        .update_tag(
            &audit,
            &actor(),
            "Site 001/PUMP",
            "T1",
            &json!({"address": "8", "dtype": "int16"}),
            false,
            Some(&o.revision),
        )
        .unwrap();
    let text = project_text(&d);
    assert!(text.contains("\"address\":\"8\"") && text.contains("\"write\""), "{text}");
    let dev_put = json!({"id": "Site 001/PUMP", "channel": "Site 001", "name": "PUMP", "driver": "simulator", "host": "192.0.2.2", "port": 502,
        "tags": [{"name": "T1", "address": "8", "dtype": "int16"}]});
    let dp = w.update_device(&audit, &actor(), "Site 001/PUMP", &dev_put, false, Some(&put.revision)).unwrap();
    assert!(project_text(&d).contains("\"write\""), "a device PUT keeps the tag grants");
    // a patch that does not mention the grant leaves it alone
    let patched = w.update_tag(&audit, &actor(), "Site 001/PUMP", "T1", &without, true, Some(&dp.revision)).unwrap();
    assert!(project_text(&d).contains("\"write\""));
    // dropping it on purpose is refused
    let dropped = json!({"name": "T1", "address": "9", "dtype": "int16", "write": null});
    let e =
        w.update_tag(&audit, &actor(), "Site 001/PUMP", "T1", &dropped, false, Some(&patched.revision)).unwrap_err();
    assert_eq!(e.status, 422, "{e:?}");
    assert!(e.message.contains("cannot remove a write grant"), "{e:?}");
    // deleting the device takes its grants with it
    w.delete_device(&audit, &actor(), "Site 001/PUMP", Some(&patched.revision)).unwrap();
    assert!(!project_text(&d).contains("\"write\""));
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_tag_the_driver_cannot_plan_is_refused_and_nothing_is_stored() {
    let (d, w, audit) = setup("tagcheck");
    let w = w.with_tag_check(Arc::new(|dev: &Json| {
        assert_eq!(dev["channel"], "Site 001", "the checker sees the channel");
        dev["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["address"] == json!("BAD"))
            .map(|t| (t["name"].as_str().unwrap().to_string(), "cannot parse address".to_string()))
            .collect()
    }));
    let id = "Site 001/PUMP";
    let before = project_text(&d);
    let rev = config_revision(&d);
    let bad = json!({"name": "B1", "address": "BAD", "dtype": "int16"});
    let e = w.create_tags(&audit, &actor(), id, &bad, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 422);
    assert!(e.message.contains("B1") && e.message.contains("cannot parse address"), "{}", e.message);
    let e = w.create_tags(&audit, &actor(), id, &json!([bad.clone()]), Some(&rev)).unwrap_err();
    assert_eq!(e.status, 422);
    let good = w
        .create_tags(&audit, &actor(), id, &json!({"name": "G1", "address": "2", "dtype": "int16"}), Some(&rev))
        .unwrap();
    let e = w.update_tag(&audit, &actor(), id, "G1", &json!({"address": "BAD"}), true, Some(&good.revision));
    assert_eq!(e.unwrap_err().status, 422);
    assert!(project_text(&d).contains("G1"));
    assert!(!project_text(&d).contains("BAD"));
    assert_ne!(before, project_text(&d), "only the good tag was stored");
    let lines = audit.tail(20, 0, &Default::default()).len();
    assert_eq!(lines, 1, "refused writes leave no audit line");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn many_tags_are_deleted_or_patched_in_one_write() {
    let (d, w, audit) = setup("bulktags");
    let id = "Site 001/PUMP";
    let t = |n: &str| json!({"name": n, "address": "2", "dtype": "int16"});
    let rev = config_revision(&d);
    let made = w.create_tags(&audit, &actor(), id, &json!([t("A"), t("B"), t("C"), t("D")]), Some(&rev)).unwrap();
    // patch three at once: one revision, one audit entry
    let p = w
        .update_tags(
            &audit,
            &actor(),
            id,
            &[
                json!({"name": "A", "enabled": false}),
                json!({"name": "B", "enabled": false}),
                json!({"name": "C", "scan_ms": 250}),
            ],
            Some(&made.revision),
        )
        .unwrap();
    assert_eq!(p.target, "Site 001/PUMP (3 tags)");
    assert_eq!(p.data[0]["enabled"], json!(false));
    assert_eq!(p.data[2]["scan_ms"], json!(250));
    let doc: Json = project(&d);
    let tags = doc["channels"][0]["devices"][0]["tags"].as_array().unwrap().clone();
    assert!(tags.iter().any(|x| x["name"] == "B" && x["enabled"] == json!(false)));
    // refusals leave the files alone: a missing tag, a nameless patch, a repeated name, an empty list
    let bad = |patches: Vec<Json>, status: u16| {
        assert_eq!(w.update_tags(&audit, &actor(), id, &patches, Some(&p.revision)).unwrap_err().status, status);
    };
    bad(vec![json!({"name": "A", "enabled": true}), json!({"name": "Z", "enabled": true})], 404);
    bad(vec![json!({"enabled": true})], 422);
    bad(vec![json!({"name": "A"}), json!({"name": "A"})], 422);
    bad(vec![], 422);
    assert_eq!(config_revision(&d), p.revision);
    // delete: all or nothing
    let names = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(w.delete_tags(&audit, &actor(), id, &names(&["A", "Z"]), Some(&p.revision)).unwrap_err().status, 404);
    assert_eq!(w.delete_tags(&audit, &actor(), id, &names(&["A", "A"]), Some(&p.revision)).unwrap_err().status, 422);
    assert_eq!(w.delete_tags(&audit, &actor(), id, &[], Some(&p.revision)).unwrap_err().status, 422);
    assert_eq!(config_revision(&d), p.revision);
    let rev = config_revision(&d);
    let del = w.delete_tags(&audit, &actor(), id, &names(&["A", "B"]), Some(&rev)).unwrap();
    assert_eq!(del.target, "Site 001/PUMP (2 tags)");
    assert_eq!(del.files, ["project.json"]);
    let text = project_text(&d);
    assert!(
        !text.contains("\"A\"") && !text.contains("\"B\"") && text.contains("\"C\"") && text.contains("\"D\""),
        "{text}"
    );
    fs::remove_dir_all(&d).unwrap();
}

/// A change that cannot be audited leaves the project as it was; a refused one writes nothing.
#[test]
fn a_delete_that_fails_leaves_the_project_as_it_was() {
    let (d, w, _) = setup("delundo");
    let before = project_text(&d);
    // the audit log cannot be written: nothing stays changed
    let broken = broken_audit(&d);
    let rev = config_revision(&d);
    let e = w.delete_device(&broken, &actor(), "Site 001/PUMP", Some(&rev)).unwrap_err();
    assert_eq!(e.status, 503);
    assert_eq!(project_text(&d), before);
    assert_eq!(config_revision(&d), rev);
    // a precondition that fails, an unknown device: refused, nothing written
    let audit = AuditLog::new(Some(d.join("audit.jsonl")));
    assert_eq!(w.delete_device(&audit, &actor(), "Site 001/PUMP", None).unwrap_err().status, 428);
    assert_eq!(w.delete_device(&audit, &actor(), "Site 001/PUMP", Some("0000")).unwrap_err().status, 412);
    assert_eq!(w.delete_device(&audit, &actor(), "Site 001/NOPE", Some(&rev)).unwrap_err().status, 404);
    assert_eq!(project_text(&d), before);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn an_unwritable_audit_log_undoes_the_change() {
    let (d, w, _) = setup("audit");
    let audit = broken_audit(&d);
    let rev = config_revision(&d);
    let before = project_text(&d);
    let e = w.create_channel(&audit, &actor(), &json!({"name": "B"}), Some(&rev)).unwrap_err();
    assert_eq!(e.status, 503);
    assert_eq!(project_text(&d), before);
    fs::remove_dir_all(&d).unwrap();
}

fn checked(name: &str) -> (PathBuf, ConfigWriter, AuditLog) {
    let (d, _w, audit) = setup(name);
    // a planner that refuses addresses starting with "bad"
    let check: TagCheck = Arc::new(|dev| {
        dev["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t["address"].as_str().is_some_and(|a| a.starts_with("bad")))
            .map(|t| (t["name"].as_str().unwrap_or_default().to_string(), "the driver cannot read it".to_string()))
            .collect()
    });
    (d.clone(), ConfigWriter::new(d).with_tag_check(check), audit)
}

fn proposed() -> Vec<Json> {
    vec![
        json!({"name": "T1", "address": "9", "dtype": "int16"}),
        json!({"name": "T2", "address": "2", "dtype": "int16"}),
        json!({"name": "T3", "address": "bad3", "dtype": "int16"}),
        json!({"name": "T4", "address": "4", "dtype": "nope"}),
    ]
}

#[test]
fn a_generate_preview_sorts_new_duplicate_and_invalid_tags_and_writes_nothing() {
    let (d, w, _audit) = checked("genprev");
    let before = project_text(&d);
    let p = w.preview_generated("Site 001/PUMP", &proposed(), OnDuplicate::Skip).unwrap();
    let st: Vec<&str> = p.rows.iter().map(|r| r.status).collect();
    assert_eq!(st, ["duplicate", "new", "invalid", "invalid"]);
    assert!(p.rows[2].reason.as_deref().unwrap().contains("driver cannot read"));
    assert!(p.rows[3].reason.is_some(), "an unknown dtype is the model's refusal");
    let p = w.preview_generated("Site 001/PUMP", &proposed(), OnDuplicate::Replace).unwrap();
    assert_eq!(p.rows[0].status, "replace");
    assert_eq!(p.revision, config_revision(&d));
    assert_eq!(project_text(&d), before);
    assert_eq!(w.preview_generated("Nope/X", &proposed(), OnDuplicate::Skip).unwrap_err().status, 404);
}

#[test]
fn generating_adds_only_the_valid_tags_in_one_audited_change() {
    let (d, w, audit) = checked("genapply");
    let rev = config_revision(&d);
    let out = w.generate_tags(&audit, &actor(), "Site 001/PUMP", &proposed(), OnDuplicate::Skip, Some(&rev)).unwrap();
    assert_eq!(out.data["added"], json!(["T2"]));
    assert_eq!(out.data["skipped"], json!(["T1"]));
    assert_eq!(out.data["invalid"].as_array().unwrap().len(), 2);
    let doc: Json = project(&d);
    let names: Vec<&str> = doc["channels"][0]["devices"][0]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["T1", "T2"]);
    assert_eq!(doc["channels"][0]["devices"][0]["tags"][0]["address"], "1", "skip keeps the existing tag");
    let log = fs::read_to_string(d.join("audit.jsonl")).unwrap();
    assert!(log.contains("tag.generate"), "{log}");
    assert_eq!(log.lines().count(), 1, "one audit line for the whole batch");
}

#[test]
fn replace_keeps_the_position_and_fail_refuses_everything() {
    let (d, w, audit) = checked("genreplace");
    let rev = config_revision(&d);
    let e = w
        .generate_tags(&audit, &actor(), "Site 001/PUMP", &proposed()[..2], OnDuplicate::Fail, Some(&rev))
        .unwrap_err();
    assert_eq!(e.status, 409);
    let doc: Json = project(&d);
    assert_eq!(doc["channels"][0]["devices"][0]["tags"].as_array().unwrap().len(), 1, "nothing was written");
    let out =
        w.generate_tags(&audit, &actor(), "Site 001/PUMP", &proposed()[..2], OnDuplicate::Replace, Some(&rev)).unwrap();
    assert_eq!(out.data["replaced"], json!(["T1"]));
    let doc: Json = project(&d);
    assert_eq!(doc["channels"][0]["devices"][0]["tags"][0]["address"], "9");
    assert_eq!(doc["channels"][0]["devices"][0]["tags"][1]["name"], "T2");
}

#[test]
fn generating_needs_the_current_revision_and_refuses_repeated_names() {
    let (d, w, audit) = checked("genrev");
    let e = w.generate_tags(&audit, &actor(), "Site 001/PUMP", &proposed(), OnDuplicate::Skip, None).unwrap_err();
    assert_eq!(e.status, 428);
    let e =
        w.generate_tags(&audit, &actor(), "Site 001/PUMP", &proposed(), OnDuplicate::Skip, Some("stale")).unwrap_err();
    assert_eq!(e.status, 412);
    let rev = config_revision(&d);
    let twice = vec![proposed()[1].clone(), proposed()[1].clone()];
    let e = w.generate_tags(&audit, &actor(), "Site 001/PUMP", &twice, OnDuplicate::Skip, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 422);
}

#[test]
fn a_new_device_or_channel_with_a_tag_the_driver_cannot_plan_is_refused_and_nothing_is_stored() {
    let (d, w, audit) = checked("createplan");
    let before = project_text(&d);
    let dev = |tags: Json| json!({"name": "NEW", "driver": "simulator", "host": "192.0.2.9", "port": 1, "tags": tags});
    let rev = config_revision(&d);
    let bad = json!([{"name": "Good", "address": "1", "dtype": "int16"}, {"name": "Bad", "address": "bad9", "dtype": "int16"}]);
    let e = w.create_device(&audit, &actor(), "Site 001", &dev(bad.clone()), Some(&rev)).unwrap_err();
    assert_eq!(e.status, 422);
    assert_eq!(e.errors[0]["loc"], json!(["tags", "Bad"]), "{:?}", e.errors);
    let chan = json!({"name": "C2", "devices": [dev(bad)]});
    assert_eq!(w.create_channel(&audit, &actor(), &chan, Some(&rev)).unwrap_err().status, 422);
    assert_eq!(project_text(&d), before, "nothing was written");
    let good = json!({"name": "C2", "devices": [dev(json!([{"name": "Good", "address": "1", "dtype": "int16"}]))]});
    assert!(w.create_channel(&audit, &actor(), &good, Some(&rev)).is_ok());
}

fn refusing_params(name: &str) -> (PathBuf, ConfigWriter, AuditLog) {
    let (d, _w, audit) = setup(name);
    // a driver that refuses the parameter `bad`
    let check: DeviceCheck = Arc::new(|dev| dev["params"].get("bad").map(|_| "param bad: not one".to_string()));
    (d.clone(), ConfigWriter::new(d).with_device_check(check), audit)
}

fn locs(e: &WriteFailure) -> Vec<Json> {
    e.errors.iter().map(|x| x["loc"].clone()).collect()
}

#[test]
fn a_new_device_or_channel_with_settings_nothing_can_run_with_is_refused_field_by_field() {
    let (d, w, audit) = refusing_params("limits");
    let before = project_text(&d);
    let rev = config_revision(&d);
    let dev = json!({"name": "NEW", "driver": "modbus_tcp", "host": "192.0.2.9", "port": 70000, "scan_ms": -5,
                     "timeout_ms": 0, "retries": -1, "tags": [{"name": "T", "address": "400001", "dtype": "int16", "scan_ms": -1}]});
    let e = w.create_device(&audit, &actor(), "Site 001", &dev, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 422);
    assert_eq!(
        locs(&e),
        [json!(["port"]), json!(["scan_ms"]), json!(["timeout_ms"]), json!(["retries"]), json!(["tags", "T"])]
    );
    let chan = json!({"name": "C2", "devices": [dev]});
    let e = w.create_channel(&audit, &actor(), &chan, Some(&rev)).unwrap_err();
    assert_eq!(e.errors[0]["loc"], json!(["devices", "0", "port"]));
    // a name the REST paths use, and parameters the driver does not accept
    let dev = json!({"name": "browse", "driver": "simulator", "host": "h", "port": 0});
    let e = w.create_device(&audit, &actor(), "Site 001", &dev, Some(&rev)).unwrap_err();
    assert_eq!(locs(&e), [json!(["name"])]);
    let dev = json!({"name": "NEW", "driver": "simulator", "host": "h", "port": 0, "params": {"bad": 1}});
    let e = w.create_device(&audit, &actor(), "Site 001", &dev, Some(&rev)).unwrap_err();
    assert_eq!(locs(&e), [json!(["params"])]);
    assert_eq!(project_text(&d), before, "nothing was written");
    let good =
        json!({"name": "NEW", "driver": "simulator", "host": "h", "port": 0, "demote_after": 0, "min_scan_ms": 0});
    assert!(w.create_device(&audit, &actor(), "Site 001", &good, Some(&rev)).is_ok());
}

#[test]
fn an_update_cannot_set_such_a_value_but_a_file_that_has_one_can_still_be_changed() {
    let (d, w, audit) = refusing_params("limitsupd");
    // a value already in the file (edited by hand, or imported)
    let mut p = project(&d);
    p["channels"][0]["devices"][0]["timeout_ms"] = json!(0);
    put(&d, "project.json", p.to_string());
    let rev = config_revision(&d);
    let patch = |body: Json, rev: &str| w.update_device(&audit, &actor(), "Site 001/PUMP", &body, true, Some(rev));
    let e = patch(json!({"retries": -2}), &rev).unwrap_err();
    assert_eq!(locs(&e), [json!(["retries"])]);
    let e = patch(json!({"params": {"bad": true}}), &rev).unwrap_err();
    assert_eq!(locs(&e), [json!(["params"])]);
    let out = patch(json!({"host": "192.0.2.77"}), &rev).expect("an unrelated change is not blocked by the old value");
    let out = patch(json!({"timeout_ms": 1500}), &out.revision).expect("and it can be repaired");
    let e = patch(json!({"timeout_ms": 0}), &out.revision).unwrap_err();
    assert_eq!(locs(&e), [json!(["timeout_ms"])]);
    // tag writes
    let e = w
        .update_tag(&audit, &actor(), "Site 001/PUMP", "T1", &json!({"scan_ms": -1}), true, Some(&out.revision))
        .unwrap_err();
    assert_eq!(locs(&e), [json!(["scan_ms"])]);
    let e = w
        .create_tags(
            &audit,
            &actor(),
            "Site 001/PUMP",
            &json!({"name": "T2", "address": "2", "dtype": "int16", "scan_ms": -1}),
            Some(&out.revision),
        )
        .unwrap_err();
    assert_eq!(locs(&e), [json!(["scan_ms"])]);
    let p = w
        .preview_generated(
            "Site 001/PUMP",
            &[json!({"name": "T3", "address": "3", "dtype": "int16", "scan_ms": -1})],
            OnDuplicate::Skip,
        )
        .unwrap();
    assert_eq!(p.rows[0].status, "invalid");
}

const WRITES_ON: &str = "instance: t\nwrites: {enabled: true, interfaces: [rest]}\n";

/// D-757: an admin gives, changes and takes away the grant of one tag and the switch of a device, audited like every change.
#[test]
fn a_grant_has_its_own_change() {
    let (d, w, audit) = directory("project-edit-give-grant", &plant(), WRITES_ON);
    let (id, rev) = ("Site 001/PUMP", config_revision(&d));
    let grant = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 2, "allowed": [0, 1, 2],
        "labels": [{"value": 0, "label": "Stopped"}, {"value": 1, "label": "Slow"}, {"value": 2, "label": "Fast"}]});
    let on = json!({"enabled": true, "identity": "none"});
    let set = |grant: Option<&Json>, rev: Option<&str>| w.set_tag_grant(&audit, &actor(), id, "T1", grant, rev);

    assert_eq!(set(Some(&grant), None).unwrap_err().status, 428);
    assert_eq!(set(Some(&grant), Some("stale")).unwrap_err().status, 412);
    let one = w.set_device_writes(&audit, &actor(), id, Some(&on), Some(&rev)).unwrap();
    let two = set(Some(&grant), Some(&one.revision)).unwrap();
    let device = project(&d)["channels"][0]["devices"][0].clone();
    assert_eq!(device["writes"], on);
    assert_eq!(device["tags"][0]["write"]["labels"], grant["labels"]);
    assert_eq!((&two.changes[0]["old"], &two.changes[0]["new"]["max"]), (&json!(null), &json!(2)));

    // refused, and nothing is written
    let before = project_text(&d);
    let no_range = json!({"roles": ["operator"], "interfaces": ["rest"]});
    let not_here = json!({"roles": ["operator"], "interfaces": ["opcua_server"], "min": 0, "max": 2});
    for bad in [&no_range, &not_here, &json!([]), &json!({"tags": "*"})] {
        assert_eq!(set(Some(bad), Some(&two.revision)).unwrap_err().status, 422, "{bad}");
    }
    let no_tag = w.set_tag_grant(&audit, &actor(), id, "T9", Some(&grant), Some(&two.revision)).unwrap_err();
    let no_device = w.set_device_writes(&audit, &actor(), "Site 001/NO", Some(&on), Some(&two.revision)).unwrap_err();
    assert_eq!((no_tag.status, no_device.status), (404, 404));
    assert_eq!(set(Some(&grant), Some(&two.revision)).unwrap().files, [""; 0], "the same again changes nothing");
    let unheard = w.set_tag_grant(&broken_audit(&d), &actor(), id, "T1", None, Some(&two.revision)).unwrap_err();
    assert_eq!(unheard.status, 503);
    assert_eq!(project_text(&d), before);

    let three = set(None, Some(&two.revision)).unwrap();
    w.set_device_writes(&audit, &actor(), id, None, Some(&three.revision)).unwrap();
    assert!(!project_text(&d).contains("\"write"));
    let actions = audited(&d);
    for action in ["device_writes.set", "write_grant.set", "write_grant.remove", "device_writes.remove"] {
        assert_eq!(actions.iter().filter(|a| *a == action).count(), 1, "{action}: {actions:?}");
    }
    fs::remove_dir_all(&d).unwrap();
}

/// The node decides whether the API gives grants at all; taking one away is always possible.
#[test]
fn a_node_can_keep_its_grants_out_of_the_api() {
    let mut plant = plant();
    let grant = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 10});
    plant["channels"][0]["devices"][0]["tags"][0]["write"] = grant.clone();
    let by_file = "instance: t\nwrites: {enabled: true, interfaces: [rest], manage_grants: file}\n";
    for (name, node, why) in [("off", "instance: t\n", "writes are off"), ("file", by_file, "manage_grants: file")] {
        let (d, w, audit) = directory(&format!("project-edit-locked-{name}"), &plant, node);
        let (rev, before) = (config_revision(&d), project_text(&d));
        let more = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 99});
        let on = json!({"enabled": true, "identity": "none"});
        for refused in [
            w.set_tag_grant(&audit, &actor(), "Site 001/PUMP", "T1", Some(&more), Some(&rev)).unwrap_err(),
            w.set_device_writes(&audit, &actor(), "Site 001/PUMP", Some(&on), Some(&rev)).unwrap_err(),
        ] {
            assert_eq!(refused.status, 409);
            assert!(refused.message.contains(why), "{refused:?}");
        }
        assert_eq!(project_text(&d), before);
        w.set_tag_grant(&audit, &actor(), "Site 001/PUMP", "T1", None, Some(&rev)).unwrap();
        assert!(!project_text(&d).contains("\"write\""));
        fs::remove_dir_all(&d).unwrap();
    }
}

/// D-772: over the API a device names no file of the computer that the project does not name already.
#[test]
fn an_edit_brings_no_new_path_of_a_certificate_or_a_key() {
    let files = json!({"tls": true, "ca_file": "/etc/opentag/ca.pem", "certificate": "/etc/opentag/a.pem",
                       "private_key": "/etc/opentag/a.key"});
    let rtu = |name: &str, params: Json| {
        json!({"id": format!("Site 001/{name}"), "channel": "Site 001", "name": name, "driver": "iec104",
               "host": "192.0.2.7", "port": 19998, "params": params, "tags": []})
    };
    let mut plant = plant();
    plant["channels"][0]["devices"].as_array_mut().unwrap().push(rtu("RTU", files.clone()));
    let (d, w, audit) = directory("project-edit-files", &plant, "instance: t\n");
    let before = project_text(&d);
    let rev = config_revision(&d);
    let refused = |e: WriteFailure, param: &str| {
        assert_eq!((e.status, &e.errors[0]["loc"]), (403, &json!(["body", "params", param])), "{e:?}");
        assert!(e.message.contains("opentag-engine config import") && e.message.contains(param), "{}", e.message);
    };
    let mut other = files.clone();
    other["private_key"] = json!("/etc/shadow");
    let change = |body: Json, rev: &str| w.update_device(&audit, &actor(), "Site 001/RTU", &body, true, Some(rev));
    refused(change(json!({"params": other}), &rev).unwrap_err(), "private_key");
    refused(
        w.create_device(&audit, &actor(), "Site 001", &rtu("NEW", other.clone()), Some(&rev)).unwrap_err(),
        "private_key",
    );
    let channel = json!({"name": "C2", "devices": [{"name": "NEW", "driver": "iec104", "host": "192.0.2.8", "port": 2404,
                         "params": {"ca_file": "x.pem"}, "tags": []}]});
    refused(w.create_channel(&audit, &actor(), &channel, Some(&rev)).unwrap_err(), "ca_file");
    // a driver that was another one, with the parameters it had
    let body = json!({"driver": "iec104", "params": {"certificate": "b.pem"}});
    let e = w.update_device(&audit, &actor(), "Site 001/PUMP", &body, true, Some(&rev)).unwrap_err();
    refused(e, "certificate");
    assert_eq!(project_text(&d), before, "nothing was written");
    // what the project names already is copied, and everything else about the device changes as ever
    let o = w.create_device(&audit, &actor(), "Site 001", &rtu("COPY", files.clone()), Some(&rev)).unwrap();
    let mut slower = files.clone();
    slower["t1_s"] = json!(20);
    let o = change(json!({"params": slower}), &o.revision).unwrap();
    let none = json!({"tls": false, "ca_file": null, "certificate": null, "private_key": null, "t1_s": null});
    let o = change(json!({"params": none}), &o.revision).unwrap();
    assert_eq!(project(&d)["channels"][0]["devices"][1]["params"]["tls"], json!(false));
    assert!(project(&d)["channels"][0]["devices"][1]["params"]["private_key"].is_null());
    // the copy names them still
    change(json!({"params": files}), &o.revision).unwrap();
}
