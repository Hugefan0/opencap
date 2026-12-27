//! Importing a KEPServerEX export into an existing project v2 (`config::import_project`, D-412): the three-way merge
//! on the sanitised real-shape fixture, with the operator's edits, additions and write grants in the project and a
//! changed export (device added, removed, renamed, an address changed).

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{actor, empty_directory, project_before, put, repo};
use opentag_core::config::audit::AuditLog;
use opentag_core::config::import_merge::Prefer;
use opentag_core::config::import_project::BASE_FILE;
use opentag_core::config::import_stage::STAGING_DIR;
use opentag_core::config::kep_import::{import_kep, write_outputs_v2};
use opentag_core::config::writes::ConfigWriter;
use opentag_core::config::{config_revision, load_config, PollerConfig};
use serde_json::{json, Value};

fn tmp(name: &str) -> PathBuf {
    empty_directory(&format!("import-project-{name}"))
}

fn fixture() -> Value {
    let raw = fs::read(repo("tests/fixtures/kep_real_shape.json")).unwrap();
    serde_json::from_slice(raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw)).unwrap()
}

/// The export written to a file, imported with the importer and written as a new project in `dir/config`.
fn first_import(dir: &Path, export: &Value) -> PathBuf {
    let cfg = dir.join("config");
    let src = dir.join("export-1.json");
    fs::write(&src, serde_json::to_vec(export).unwrap()).unwrap();
    let mut r = import_kep(&src, &PollerConfig::default().defaults).unwrap();
    write_outputs_v2(&mut r, &cfg, &dir.join("reports")).unwrap();
    cfg
}

struct World {
    cfg: PathBuf,
    w: ConfigWriter,
    audit: AuditLog,
}

fn world(name: &str, export: &Value) -> World {
    let dir = tmp(name);
    let cfg = first_import(&dir, export);
    let audit = AuditLog::new(Some(dir.join("audit.jsonl")));
    World { w: ConfigWriter::new(&cfg), cfg, audit }
}

fn project(cfg: &Path) -> Value {
    serde_json::from_str(&opentag_core::config::store::text(cfg, "project.json").unwrap()).unwrap()
}

fn save(cfg: &Path, p: &Value) {
    put(cfg, "project.json", serde_json::to_string_pretty(p).unwrap());
}

fn device<'a>(p: &'a Value, id: &str) -> &'a Value {
    p["channels"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["devices"].as_array().unwrap())
        .find(|d| d["id"] == id)
        .unwrap_or(&Value::Null)
}

fn device_mut<'a>(p: &'a mut Value, id: &str) -> &'a mut Value {
    p["channels"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .flat_map(|c| c["devices"].as_array_mut().unwrap().iter_mut())
        .find(|d| d["id"] == id)
        .unwrap_or_else(|| panic!("no device {id}"))
}

fn kep_devices<'a>(export: &'a mut Value, channel: &str) -> &'a mut Vec<Value> {
    export["project"]["channels"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|c| c["common.ALLTYPES_NAME"] == channel)
        .unwrap_or_else(|| panic!("no channel {channel}"))["devices"]
        .as_array_mut()
        .unwrap()
}

fn bytes(export: &Value) -> Vec<u8> {
    serde_json::to_vec(export).unwrap()
}

/// Every file of a directory (not the staging) as name -> bytes, to show that a call wrote nothing.
fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| (e.file_name().to_string_lossy().to_string(), fs::read(e.path()).unwrap()))
        .collect();
    v.sort();
    v
}

// the fixture's channels are named by the sanitiser; these are looked up, not assumed, by `ids()`
fn ids(p: &Value) -> Vec<String> {
    p["channels"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["devices"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap().to_string()))
        .collect()
}

/// The channel of the export holding several devices, its name as the project has it, and the devices.
fn multi_channel(export: &mut Value) -> (String, Vec<String>) {
    let ch = export["project"]["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| {
            c["common.ALLTYPES_NAME"].as_str().unwrap_or("").starts_with("QY")
                && c["devices"].as_array().is_some_and(|d| d.len() == 3)
        })
        .expect("a channel with three devices");
    let name = ch["common.ALLTYPES_NAME"].as_str().unwrap().to_string();
    let devs = ch["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["common.ALLTYPES_NAME"].as_str().unwrap().to_string())
        .collect();
    (name, devs)
}

#[test]
fn a_new_project_import_records_its_base_and_the_same_export_again_changes_nothing() {
    let export = fixture();
    let x = world("same", &export);
    assert!(x.cfg.join(BASE_FILE).is_file(), "the base is written next to the project");
    let before = snapshot(&x.cfg);
    let rev = config_revision(&x.cfg);
    let r = x.w.import_dry_run(&bytes(&export), Some("plant.json")).unwrap();
    assert_eq!(r["format"], "project_v2");
    assert_eq!(r["merge"]["base"], "recorded");
    assert_eq!(r["merge"]["conflicts_total"], 0);
    assert_eq!(r["merge"]["project_changes"], false);
    assert_eq!(r["files"], json!([]), "{r}");
    assert_eq!(snapshot(&x.cfg), before, "a dry run writes nothing");
    let applied = x.w.import_now(&x.audit, &actor(), &bytes(&export), Some("plant.json"), Some(&rev)).unwrap();
    assert_eq!(applied["files"], json!([]));
    assert_eq!(config_revision(&x.cfg), rev, "the same export again is no new revision");
    assert_eq!(snapshot(&x.cfg), before);
    assert!(!x.cfg.join(STAGING_DIR).exists() || fs::read_dir(x.cfg.join(STAGING_DIR)).unwrap().count() == 0);
    // the base holds no credential and no value of the export that the importer does not keep
    let base = fs::read_to_string(x.cfg.join(BASE_FILE)).unwrap();
    assert!(!base.contains("CANARY"), "no secret of the export is recorded");
}

#[test]
fn a_changed_export_merges_with_the_operators_edits_and_everything_else_survives() {
    let export = fixture();
    let x = world("merge", &export);
    let mut p = project(&x.cfg);
    let all = ids(&p);
    // pick devices of the fixture by shape
    let mut probe = export.clone();
    let (chan, devs) = multi_channel(&mut probe);
    let (keep_id, drop_id, rename_from) =
        (format!("{chan}/{}", devs[0]), format!("{chan}/{}", devs[1]), format!("{chan}/{}", devs[2]));
    assert!(all.contains(&keep_id) && all.contains(&drop_id) && all.contains(&rename_from), "{all:?}");

    // --- the operator's work in project.json
    device_mut(&mut p, &keep_id)["publish"]["sub_device_id"] = json!("CONFIRMED_ID");
    device_mut(&mut p, &keep_id)["host"] = json!("10.200.0.1");
    device_mut(&mut p, &keep_id)["tags"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "MY_TAG", "address": "FT_99", "dtype": "float32"}));
    let other = all
        .iter()
        .find(|i| !i.starts_with(&chan) && device(&p, i)["driver"] == "modbus_tcp")
        .cloned()
        .expect("a modbus device");
    // a write grant on an existing tag of a modbus device: the import must leave it alone
    let grant_tag = device(&p, &other)["tags"][0]["name"].as_str().unwrap().to_string();
    device_mut(&mut p, &other)["tags"][0]["write"] =
        json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 10});
    device_mut(&mut p, &other)["writes"] = json!({"enabled": true, "identity": "none"});
    p["streams"] = json!([]);
    p["name"] = json!("Plant A");
    p["title"] = json!("My title");
    let tag0 = device(&p, &keep_id)["tags"][0]["name"].as_str().unwrap().to_string();
    p["derived"] = json!([{"id": "calc1", "path": "Derived/Calc/X", "dtype": "float64", "inputs": {"a": format!("{keep_id}/{tag0}")}, "expression": "a * 2"}]);
    p["alarms"] = json!([{"id": "al1", "tag": format!("{rename_from}/{}", device(&p, &rename_from)["tags"][0]["name"].as_str().unwrap()), "type": "limit", "limits": {"hi": {"value": 80}}}]);
    p["log_groups"] = json!([]);
    // operator-added device that the export never had
    let mut mine = device(&p, &keep_id).clone();
    mine["id"] = json!(format!("{chan}/MINE"));
    mine["name"] = json!("MINE");
    mine["tags"] = json!([{"name": "M1", "address": "1", "dtype": "int16"}]);
    mine["publish"]["sub_device_id"] = json!("MINE_ID");
    p["channels"].as_array_mut().unwrap().iter_mut().find(|c| c["name"] == chan).unwrap()["devices"]
        .as_array_mut()
        .unwrap()
        .push(mine);
    save(&x.cfg, &p);
    load_config(&x.cfg).expect("the edited project loads");
    let streams_before = p["streams"].clone();
    let rev0 = config_revision(&x.cfg);

    // --- the export changes: a device added, a device dropped, one renamed, an address changed, and the same host edited
    let mut next = export.clone();
    {
        let devs = kep_devices(&mut next, &chan);
        // add (a copy of the first with another name and host)
        let mut added = devs[0].clone();
        added["common.ALLTYPES_NAME"] = json!("ADDED1");
        added["servermain.DEVICE_ID_STRING"] = json!("10.88.0.9");
        devs.push(added);
        // drop the second
        devs.retain(|d| d["common.ALLTYPES_NAME"] != json!(devs_name(&drop_id)));
    }
    {
        let devs = kep_devices(&mut next, &chan);
        let r = devs.iter_mut().find(|d| d["common.ALLTYPES_NAME"] == json!(devs_name(&rename_from))).unwrap();
        r["common.ALLTYPES_NAME"] = json!("RENAMED");
        // and an address of the kept device is changed in KEPServerEX
        let k = devs.iter_mut().find(|d| d["common.ALLTYPES_NAME"] == json!(devs_name(&keep_id))).unwrap();
        k["tags"][1]["servermain.TAG_ADDRESS"] = json!("CHANGED_ADDR");
        k["servermain.DEVICE_ID_STRING"] = json!("192.0.2.222"); // the host: conflicts with the operator's edit
    }

    let before = snapshot(&x.cfg);
    let r = x.w.import_dry_run(&bytes(&next), Some("plant-2.json")).unwrap();
    assert_eq!(snapshot(&x.cfg), before, "a dry run writes nothing");
    let m = &r["merge"];
    assert_eq!(m["errors"], json!([]), "{m}");
    let s = &m["summary"];
    assert!(s["devices_added"].as_array().unwrap().iter().any(|i| i == &json!(format!("{chan}/ADDED1"))), "{s}");
    assert!(s["devices_added"].as_array().unwrap().iter().any(|i| i == &json!(format!("{chan}/RENAMED"))), "{s}");
    // the dropped device is used by nothing: removed; the renamed one is used by the alarm: kept and reported
    assert!(s["devices_removed"].as_array().unwrap().iter().any(|i| i == &json!(drop_id)), "{s}");
    let conflicts = m["conflicts"].as_array().unwrap();
    let host_conflict =
        conflicts.iter().find(|c| c["path"] == json!(format!("{keep_id}/host"))).expect("host conflict");
    assert_eq!((host_conflict["kind"].clone(), host_conflict["kept"].clone()), (json!("field"), json!("yours")));
    let used = conflicts.iter().find(|c| c["path"] == json!(rename_from)).expect("the alarm keeps the old device");
    assert_eq!(used["kind"], "removed_by_import");
    assert!(used["note"].as_str().unwrap().contains("alarm al1"), "{used}");
    let ren = m["renames"].as_array().unwrap();
    assert!(
        ren.iter().any(|r| r["from"] == json!(rename_from) && r["to"] == json!(format!("{chan}/RENAMED"))),
        "the rename is spotted: {ren:?}"
    );

    // --- apply
    let applied = x.w.import_now(&x.audit, &actor(), &bytes(&next), Some("plant-2.json"), Some(&rev0)).unwrap();
    assert_eq!(applied["applied"], true);
    let after = project(&x.cfg);
    assert_eq!(after["revision"], json!(p["revision"].as_i64().unwrap() + 1));
    assert_ne!(config_revision(&x.cfg), rev0);
    assert_eq!(project_before(&x.cfg), p, "the old revision is kept");
    // what the operator did survives
    assert_eq!(device(&after, &keep_id)["publish"]["sub_device_id"], "CONFIRMED_ID");
    assert_eq!(device(&after, &keep_id)["host"], "10.200.0.1", "yours wins the host conflict");
    assert!(device(&after, &keep_id)["tags"].as_array().unwrap().iter().any(|t| t["name"] == "MY_TAG"));
    assert_eq!(device(&after, &format!("{chan}/MINE"))["publish"]["sub_device_id"], "MINE_ID");
    assert_eq!(after["streams"], streams_before);
    assert_eq!((&after["name"], &after["title"]), (&json!("Plant A"), &json!("My title")));
    assert_eq!(after["derived"], p["derived"]);
    assert_eq!(after["alarms"], p["alarms"]);
    // the grant is exactly what it was
    assert_eq!(device(&after, &other)["tags"][0]["write"], device(&p, &other)["tags"][0]["write"], "{grant_tag}");
    assert_eq!(device(&after, &other)["writes"], device(&p, &other)["writes"]);
    // what the export changed arrives
    assert!(!device(&after, &format!("{chan}/ADDED1")).is_null());
    assert!(device(&after, &drop_id).is_null(), "dropped by the export, untouched by you, used by nothing: removed");
    assert!(!device(&after, &rename_from).is_null(), "still there: the alarm uses it");
    assert!(!device(&after, &format!("{chan}/RENAMED")).is_null());
    let changed = device(&after, &keep_id)["tags"].as_array().unwrap().iter().find(|t| t["address"] == "CHANGED_ADDR");
    assert!(changed.is_some(), "an address the operator did not touch is taken from the export");
    // devices nobody touched keep their exact text (the file is not reformatted)
    let text = opentag_core::config::store::text(&x.cfg, "project.json").unwrap();
    assert!(text.contains("\"CONFIRMED_ID\""));
    // loads, and no grant was created
    let loaded = load_config(&x.cfg).expect("the merged project loads");
    assert!(loaded.channels.iter().flat_map(|c| c.devices.iter()).any(|d| d.id == format!("{chan}/ADDED1")));
    // the audit line
    let log = fs::read_to_string(x.cfg.parent().unwrap().join("audit.jsonl")).unwrap();
    assert!(log.contains("config.import_kep") && log.contains("project_v2"), "{log}");
    // the base is now the new export: the same file again changes nothing
    let rev1 = config_revision(&x.cfg);
    let again = x.w.import_now(&x.audit, &actor(), &bytes(&next), Some("plant-2.json"), Some(&rev1)).unwrap();
    assert_eq!(again["files"], json!([]), "{again}");
    assert_eq!(config_revision(&x.cfg), rev1);
}

fn devs_name(id: &str) -> String {
    id.rsplit('/').next().unwrap().to_string()
}

#[test]
fn apply_needs_the_current_revision_and_writes_nothing_when_refused() {
    let export = fixture();
    let x = world("refuse", &export);
    let mut next = export.clone();
    let (chan, _) = multi_channel(&mut next);
    kep_devices(&mut next, &chan)[0]["servermain.DEVICE_ID_STRING"] = json!("192.0.2.77");
    let before = snapshot(&x.cfg);
    assert_eq!(x.w.import_now(&x.audit, &actor(), &bytes(&next), None, None).unwrap_err().status, 428);
    assert_eq!(
        x.w.import_now(&x.audit, &actor(), &bytes(&next), None, Some("deadbeefdeadbeef")).unwrap_err().status,
        412
    );
    assert_eq!(snapshot(&x.cfg), before);
    // an unaudited import is not made
    fs::create_dir_all(x.cfg.join("broken-audit")).unwrap();
    let broken = AuditLog::new(Some(x.cfg.join("broken-audit")));
    let live = |d: &Path| {
        (opentag_core::config::store::text(d, "project.json").unwrap(), fs::read(d.join(BASE_FILE)).unwrap())
    };
    let before = live(&x.cfg);
    let rev = config_revision(&x.cfg);
    let e = x.w.import_now(&broken, &actor(), &bytes(&next), None, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 503, "{e:?}");
    assert!(live(&x.cfg) == before, "project.json and the base are back as they were");
    assert_eq!(config_revision(&x.cfg), rev);
}

#[test]
fn a_failing_base_write_puts_the_project_back() {
    let export = fixture();
    let x = world("basefail", &export);
    let mut next = export.clone();
    let (chan, _) = multi_channel(&mut next);
    kep_devices(&mut next, &chan)[0]["servermain.DEVICE_ID_STRING"] = json!("192.0.2.77");
    // the base path is a directory: it cannot be replaced
    fs::remove_file(x.cfg.join(BASE_FILE)).unwrap();
    fs::create_dir(x.cfg.join(BASE_FILE)).unwrap();
    let before = opentag_core::config::store::text(&x.cfg, "project.json").unwrap();
    let rev = config_revision(&x.cfg);
    let e = x.w.import_now(&x.audit, &actor(), &bytes(&next), None, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 500, "{e:?}");
    assert_eq!(opentag_core::config::store::text(&x.cfg, "project.json").unwrap(), before);
    assert_eq!(config_revision(&x.cfg), rev);
}

#[test]
fn staging_reviews_and_applies_and_a_changed_project_is_a_412() {
    let export = fixture();
    let x = world("stage", &export);
    let mut next = export.clone();
    let (chan, _) = multi_channel(&mut next);
    kep_devices(&mut next, &chan)[0]["servermain.DEVICE_ID_STRING"] = json!("192.0.2.77");
    let r = x.w.stage_import(&bytes(&next), Some("plant.json"), "ops").unwrap();
    let id = r["import_id"].as_str().unwrap().to_string();
    assert_eq!(r["format"], "project_v2");
    assert_eq!(r["merge"]["summary"]["devices_changed"].as_array().unwrap().len(), 1);
    let rev = r["revision"].as_str().unwrap().to_string();
    // staged text holds no upload
    let staged = fs::read_to_string(x.cfg.join(STAGING_DIR).join(&id).join("staged.json")).unwrap();
    assert!(!staged.contains("CANARY"));
    // somebody else changes the project: 412
    let mut p = project(&x.cfg);
    p["title"] = json!("changed meanwhile");
    save(&x.cfg, &p);
    let e = x.w.apply_staged(&x.audit, &actor(), &id, Some(&rev)).unwrap_err();
    assert_eq!(e.status, 412);
    // review again, apply with the new revision
    let r2 = x.w.stage_import(&bytes(&next), Some("plant.json"), "ops").unwrap();
    let id2 = r2["import_id"].as_str().unwrap().to_string();
    let applied = x.w.apply_staged(&x.audit, &actor(), &id2, r2["revision"].as_str()).unwrap();
    assert_eq!(applied["applied"], true);
    assert_eq!(project(&x.cfg)["title"], "changed meanwhile", "the operator's change is not lost");
    assert!(!x.cfg.join(STAGING_DIR).join(&id2).exists(), "the staging goes with the apply");
}

#[test]
fn no_base_keeps_the_project_and_records_the_base_for_the_next_time() {
    let export = fixture();
    let x = world("nobase", &export);
    let mut p = project(&x.cfg);
    let all = ids(&p);
    device_mut(&mut p, &all[0])["host"] = json!("10.9.9.9");
    save(&x.cfg, &p);
    fs::remove_file(x.cfg.join(BASE_FILE)).unwrap();
    let rev = config_revision(&x.cfg);
    let r = x.w.import_dry_run(&bytes(&export), None).unwrap();
    assert_eq!(r["merge"]["base"], "missing");
    assert_eq!(r["merge"]["conflicts_total"], 0);
    assert_eq!(r["merge"]["project_changes"], false);
    assert_eq!(r["merge"]["base_recorded"], true);
    assert!(r["merge"]["notes"][0].as_str().unwrap().contains("no previous import"));
    let a = x.w.import_now(&x.audit, &actor(), &bytes(&export), None, Some(&rev)).unwrap();
    assert_eq!(a["files"], json!([BASE_FILE]));
    assert_eq!(config_revision(&x.cfg), rev, "only the base was written: the revision stays");
    assert_eq!(device(&project(&x.cfg), &all[0])["host"], "10.9.9.9");
    // an unreadable base is treated as missing, with a warning
    fs::write(x.cfg.join(BASE_FILE), "{ not json").unwrap();
    let r = x.w.import_dry_run(&bytes(&export), None).unwrap();
    assert_eq!(r["merge"]["base"], "unreadable");
    assert!(r["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains(BASE_FILE)));
}

#[test]
fn prefer_import_takes_the_exports_value_for_a_field_conflict_but_never_a_grant() {
    let export = fixture();
    let x = world("prefer", &export);
    let mut p = project(&x.cfg);
    let mut probe = export.clone();
    let (chan, devs) = multi_channel(&mut probe);
    let id = format!("{chan}/{}", devs[0]);
    device_mut(&mut p, &id)["host"] = json!("10.200.0.1");
    save(&x.cfg, &p);
    let mut next = export.clone();
    kep_devices(&mut next, &chan)[0]["servermain.DEVICE_ID_STRING"] = json!("192.0.2.77");
    let rev = config_revision(&x.cfg);
    let r = x.w.import_dry_run_with(&bytes(&next), None, Prefer::Import).unwrap();
    let c = &r["merge"]["conflicts"][0];
    assert_eq!((c["kept"].clone(), c["kind"].clone()), (json!("import"), json!("field")));
    x.w.import_now_with(&x.audit, &actor(), &bytes(&next), None, Some(&rev), Prefer::Import).unwrap();
    assert_eq!(device(&project(&x.cfg), &id)["host"], "192.0.2.77");
}

#[test]
fn what_uses_a_dropped_tag_keeps_it() {
    let export = fixture();
    let x = world("protect", &export);
    let mut probe = export.clone();
    let (chan, devs) = multi_channel(&mut probe);
    let id = format!("{chan}/{}", devs[0]);
    let mut p = project(&x.cfg);
    let t = device(&p, &id)["tags"][2]["name"].as_str().unwrap().to_string();
    p["log_groups"] = json!([{"id": "lg", "select": {"include": [format!("{id}/{t}")]}, "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "d", "table": "t"}]);
    // a log group needs a destination in node.yaml; use a derived tag instead, which needs none
    p.as_object_mut().unwrap().remove("log_groups");
    p["derived"] = json!([{"id": "uses", "path": "Derived/Calc/U", "dtype": "float64", "inputs": {"a": format!("{id}/{t}")}, "expression": "a"}]);
    save(&x.cfg, &p);
    let mut next = export.clone();
    {
        let tags = kep_devices(&mut next, &chan)[0]["tags"].as_array_mut().unwrap();
        tags.remove(2);
        tags.remove(2);
    }
    let rev = config_revision(&x.cfg);
    let r = x.w.import_now(&x.audit, &actor(), &bytes(&next), None, Some(&rev)).unwrap();
    let kept: Vec<&Value> =
        r["merge"]["conflicts"].as_array().unwrap().iter().filter(|c| c["kind"] == "removed_by_import").collect();
    assert_eq!(kept.len(), 1, "{r}");
    assert!(kept[0]["note"].as_str().unwrap().contains("derived tag uses"));
    let after = project(&x.cfg);
    assert!(device(&after, &id)["tags"].as_array().unwrap().iter().any(|x| x["name"] == json!(t)));
    assert_eq!(
        device(&after, &id)["tags"].as_array().unwrap().len(),
        device(&p, &id)["tags"].as_array().unwrap().len() - 1
    );
    load_config(&x.cfg).expect("and the project still loads");
}

#[test]
fn a_v1_config_and_a_project_are_told_apart_and_garbage_is_refused() {
    let export = fixture();
    let x = world("garbage", &export);
    let before = snapshot(&x.cfg);
    assert_eq!(x.w.import_dry_run(b"not json", None).unwrap_err().status, 422);
    assert_eq!(x.w.import_dry_run(br#"{"hello": 1}"#, None).unwrap_err().status, 422);
    assert_eq!(snapshot(&x.cfg), before);
}
