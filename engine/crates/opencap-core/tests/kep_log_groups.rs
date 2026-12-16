//! KEPServerEX Data Logger log groups in the import (D-572). `tests/fixtures/kep_log_groups.json` is **synthetic**: it
//! was built from the keys of the one real (sanitised) log group in `tests/fixtures/kep_real_shape.json`, with the
//! variations a project can have (triggers, units, aliases, system tags, an excluded device, deadbands, secrets). The
//! shape of the keys is real; the meaning of the code numbers is not verified beyond that one group.

use std::fs;
use std::path::{Path, PathBuf};

use opencap_core::config::audit::{Actor, AuditLog};
use opencap_core::config::import_project::BASE_FILE;
use opencap_core::config::kep_import::{import_kep, v2_from_import, write_outputs_v2};
use opencap_core::config::logger::LogTrigger;
use opencap_core::config::writes::ConfigWriter;
use opencap_core::config::{config_revision, load_config, PollerConfig};
use serde_json::{json, Value};

fn repo(p: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").join(p)
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opencap-kep-log-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn actor() -> Actor {
    Actor { who: "ops".into(), role: "admin".into(), via: "api".into() }
}

fn defaults() -> opencap_core::config::DeviceDefaults {
    PollerConfig::default().defaults
}

fn synthetic() -> Value {
    let raw = fs::read(repo("tests/fixtures/kep_log_groups.json")).unwrap();
    serde_json::from_slice(raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw)).unwrap()
}

fn import_value(dir: &Path, export: &Value, name: &str) -> opencap_core::config::kep_import::ImportResult {
    let src = dir.join(name);
    fs::write(&src, serde_json::to_vec(export).unwrap()).unwrap();
    import_kep(&src, &defaults()).unwrap()
}

fn groups_of(export: &mut Value) -> &mut Vec<Value> {
    export["project"]["_datalogger"][0]["log_groups"].as_array_mut().unwrap()
}

fn group_named<'a>(export: &'a mut Value, name: &str) -> &'a mut Value {
    groups_of(export)
        .iter_mut()
        .find(|g| g["common.ALLTYPES_NAME"] == name)
        .unwrap_or_else(|| panic!("no log group {name}"))
}

fn project(cfg: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(cfg.join("project.json")).unwrap()).unwrap()
}

fn save(cfg: &Path, p: &Value) {
    fs::write(cfg.join("project.json"), serde_json::to_string_pretty(p).unwrap()).unwrap();
}

fn log_group<'a>(p: &'a Value, id: &str) -> Option<&'a Value> {
    p["log_groups"].as_array()?.iter().find(|g| g["id"] == id)
}

fn all_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            all_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

// ------------------------------------------------------------------------------------------------ the import

#[test]
fn a_log_group_becomes_a_disabled_opencap_group_with_its_tags_trigger_table_and_destination() {
    let d = tmp("made");
    let r = import_value(&d, &synthetic(), "export.json");
    let v2 = v2_from_import(&r);
    let by_id = |id: &str| v2.project.log_groups.iter().find(|g| g.id == id).unwrap_or_else(|| panic!("no group {id}"));
    assert_eq!(
        v2.project.log_groups.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
        ["tanks-1s", "pumps-on-change", "both-slow", "both-fast", "cond", "two-triggers", "tanks-1s-2"],
        "in the order of the export; the group with no tag that was kept is not made; a second `tanks-1s` is numbered"
    );
    assert!(v2.project.log_groups.iter().all(|g| !g.enabled), "an import never starts logging");

    let tanks = by_id("tanks-1s");
    assert_eq!(tanks.name.as_deref(), Some("Tanks 1s"));
    assert_eq!(
        tanks.select.include,
        [
            "Plant B/PLC2/Tanks.LEVEL",
            "Plant B/PLC2/Tanks.TEMP",
            "SITE MODBUS/Device1/FLOW_1",
            "SITE MODBUS/Device1/PUMP_1_CURRENT_Y"
        ],
        "the tag group is dot-joined, the alias is followed, and the same tag twice is once"
    );
    assert_eq!((tanks.table.as_str(), tanks.destination.as_str()), ("plant_log", "kep-dsn-1"));
    assert_eq!(tanks.trigger, LogTrigger::Interval { every_ms: 1000 });
    assert!(tanks.create_table && tanks.columns.is_empty());

    // on change only
    assert_eq!(by_id("pumps-on-change").trigger, LogTrigger::OnChange { deadband: 0.0, heartbeat_ms: None });
    assert_eq!(by_id("pumps-on-change").table, "Pumps_on_change", "a table name opencap does not accept is replaced");
    // an interval and a data change together: a heartbeat when the interval allows one, else the interval
    assert_eq!(by_id("both-slow").trigger, LogTrigger::OnChange { deadband: 0.0, heartbeat_ms: Some(5000) });
    assert_eq!(by_id("both-fast").trigger, LogTrigger::Interval { every_ms: 500 });
    // no usable trigger: the placeholder is the update rate, and the report says so
    assert_eq!(by_id("cond").trigger, LogTrigger::Interval { every_ms: 2000 });
    // the first trigger of two
    assert_eq!(by_id("two-triggers").trigger, LogTrigger::Interval { every_ms: 2000 });
    assert_eq!(by_id("tanks-1s-2").trigger, LogTrigger::Interval { every_ms: 3_600_000 });
    // a data source is a destination, shared by the groups that shared it
    let dest: Vec<&str> = v2.project.log_groups.iter().map(|g| g.destination.as_str()).collect();
    assert_eq!(dest, ["kep-dsn-1", "kep-dsn-1", "kep-dsn-2", "kep-dsn-2", "kep-dsn-1", "kep-dsn-1", "kep-dsn-1"]);
    // every group is valid as a project's
    opencap_core::config::logger::validate_log_groups(&v2.project.log_groups).unwrap();
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn the_report_says_what_was_not_carried_over_and_what_the_node_file_needs() {
    let d = tmp("report");
    let r = import_value(&d, &synthetic(), "export.json");
    let l = &r.summary["log_groups"];
    assert_eq!((l["found"].clone(), l["imported"].clone()), (json!(8), json!(7)));
    assert_eq!(l["items"], json!({"total": 19, "mapped": 12, "unresolved": 7}));
    // the group with nothing to log is listed with why
    let skipped = &l["skipped"][0];
    assert_eq!(skipped["name"], "Nothing here");
    let why: Vec<String> =
        skipped["unresolved"].as_array().unwrap().iter().map(|u| u["reason"].as_str().unwrap().to_string()).collect();
    assert!(why[0].contains("was not imported (Simulator driver: no real device)"), "{why:?}");
    assert!(why[1].contains("no channel and device"), "{why:?}");
    // each item that could not be mapped says why
    let tanks = l["groups"].as_array().unwrap().iter().find(|g| g["id"] == "tanks-1s").unwrap();
    let reasons: String = tanks["unresolved"].to_string();
    for needle in ["no tag \\\"NOPE\\\"", "a system tag", "an Advanced Tag", "was not imported (Simulator"] {
        assert!(reasons.contains(needle), "{needle} in {reasons}");
    }
    let carried: String = tanks["not_carried_over"].to_string();
    assert!(carried.contains("a deadband on 1 log item(s)"), "{carried}");
    assert!(carried.contains("the table format (code 1) and the column mapping of 2 item(s)"), "{carried}");
    assert!(carried.contains("timestamps in local time"), "{carried}");
    assert_eq!(
        tanks["column_map"]["Plant B/PLC2/Tanks.LEVEL"], "LEVEL_VALUE",
        "the value columns are kept for a wide table by hand"
    );
    let cond = l["groups"].as_array().unwrap().iter().find(|g| g["id"] == "cond").unwrap();
    assert!(cond["not_carried_over"].to_string().contains("a monitor item"), "{cond}");
    // the properties that are not read are listed by name, never by value
    assert!(tanks["other_properties_not_read"].to_string().contains("LOG_GROUP_STORE_AND_FORWARD_STORAGE_DIRECTORY"));
    // the destinations the node needs
    let dests = l["destinations_needed"].as_array().unwrap();
    assert_eq!(dests.iter().map(|d| d["name"].as_str().unwrap()).collect::<Vec<_>>(), ["kep-dsn-1", "kep-dsn-2"]);
    let yaml = dests[0]["node_yaml"].as_str().unwrap();
    assert!(yaml.contains("type: odbc") && yaml.contains("user_env: OPENCAP_KEP_DSN_1_USER"), "{yaml}");
    assert!(yaml.contains("dsn: <the data source name KEPServerEX used>"), "{yaml}");
    // the importer's problem list and the console text carry it too
    assert!(r
        .problems
        .iter()
        .any(|p| p.contains("not imported: no log item names a tag") || p.contains("was not imported")));
    assert!(r.problems.iter().any(|p| p.contains("only code 0 = milliseconds is verified")));
    let text = r.summary_text();
    assert!(text.contains("log groups: 7 of 8 imported, disabled"), "{text}");
    assert!(text.contains("kep-dsn-1, kep-dsn-2"), "{text}");
    assert!(
        !text.contains("not imported: Data Logger"),
        "a converted Data Logger is not listed as not imported: {text}"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn no_credential_and_no_data_source_name_reaches_an_output() {
    let d = tmp("secrets");
    let mut r = import_value(&d, &synthetic(), "export.json");
    let text = r.summary_text();
    let cfg = d.join("config");
    write_outputs_v2(&mut r, &cfg, &d.join("reports")).unwrap();
    let mut files = Vec::new();
    all_files(&cfg, &mut files);
    all_files(&d.join("reports"), &mut files);
    assert!(files.len() >= 4, "{files:?}");
    for f in files {
        if f.file_name().is_some_and(|n| n == "export.json") {
            continue;
        }
        let t = fs::read_to_string(&f).unwrap().to_lowercase();
        // the DSN, its user and its password, and the path of the store-and-forward directory, are all canaries
        assert!(!t.contains("canary"), "{} leaks a secret of the export", f.display());
    }
    assert!(!text.to_lowercase().contains("canary"));
    assert!(
        fs::read_to_string(cfg.join(BASE_FILE)).unwrap().contains("kep-dsn-1"),
        "the base holds the groups, not the secrets"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn the_project_with_its_log_groups_loads_and_a_group_needs_its_destination_before_it_can_run() {
    let d = tmp("load");
    let mut r = import_value(&d, &synthetic(), "export.json");
    let cfg = d.join("config");
    write_outputs_v2(&mut r, &cfg, &d.join("reports")).unwrap();
    // the node file has no destination: the groups are disabled, so the project loads
    let loaded = load_config(&cfg).expect("an import with log groups loads");
    assert_eq!(loaded.log_groups.len(), 7);
    // enabling a group without its destination is refused, naming the destination
    let mut groups = loaded.log_groups.clone();
    groups[0].enabled = true;
    let e = opencap_core::config::logger::check_log_groups(&groups, &loaded.poller.logger).unwrap_err();
    assert!(e.contains("no destination named \"kep-dsn-1\""), "{e}");
    // with the destination of the report's node.yaml hint it is accepted
    let mut node = loaded.poller.clone();
    node.logger = serde_yaml_ng::from_str(
        "destinations:\n  kep-dsn-1:\n    type: odbc\n    dsn: PlantHistorian\n    user_env: OPENCAP_KEP_DSN_1_USER\n    password_env: OPENCAP_KEP_DSN_1_PASSWORD\n",
    )
    .unwrap();
    opencap_core::config::logger::check_log_groups(&groups, &node.logger).unwrap();
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn the_real_shaped_export_has_one_log_group_whose_items_are_not_in_the_reduced_project() {
    // the sanitiser reduced the export to a few devices; the group's items name channels that are no longer there
    let r = import_kep(&repo("tests/fixtures/kep_real_shape.json"), &defaults()).unwrap();
    let l = &r.summary["log_groups"];
    assert_eq!((l["found"].clone(), l["imported"].clone()), (json!(1), json!(0)));
    assert_eq!(l["items"], json!({"total": 7, "mapped": 0, "unresolved": 7}));
    assert_eq!(l["skipped"][0]["reason"], "no log item names a tag that the import kept");
    assert!(r.log_groups.is_empty());
    assert_eq!(r.summary["not_imported"]["data_logger"]["converted"], false);
    // and the console still says so
    assert!(r.summary_text().contains("Data Logger (1 log groups, 7 log items)"), "{}", r.summary_text());
}

// ---------------------------------------------------------------------------------------- importing again

struct World {
    dir: PathBuf,
    cfg: PathBuf,
    w: ConfigWriter,
    audit: AuditLog,
}

fn world(name: &str, export: &Value) -> World {
    let dir = tmp(name);
    let mut r = import_value(&dir, export, "export-1.json");
    let cfg = dir.join("config");
    write_outputs_v2(&mut r, &cfg, &dir.join("reports")).unwrap();
    let audit = AuditLog::new(Some(dir.join("audit.jsonl")));
    World { w: ConfigWriter::new(&cfg), cfg, audit, dir }
}

fn bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}

#[test]
fn the_same_export_again_changes_nothing_and_the_base_remembers_the_groups() {
    let export = synthetic();
    let x = world("same", &export);
    assert!(fs::read_to_string(x.cfg.join(BASE_FILE)).unwrap().contains("\"log_groups\""));
    let rev = config_revision(&x.cfg);
    let r = x.w.import_dry_run(&bytes(&export), Some("plant.json")).unwrap();
    assert_eq!(r["merge"]["project_changes"], false, "{r}");
    assert_eq!(r["merge"]["conflicts_total"], 0);
    assert_eq!(r["merge"]["log_groups"], json!({"added": [], "updated": [], "kept_yours": []}));
    let a = x.w.import_now(&x.audit, &actor(), &bytes(&export), Some("plant.json"), Some(&rev)).unwrap();
    assert_eq!(a["files"], json!([]));
    assert_eq!(config_revision(&x.cfg), rev);
    let _ = fs::remove_dir_all(&x.dir);
}

#[test]
fn a_reimport_adds_new_groups_updates_untouched_ones_keeps_yours_and_never_removes_one() {
    let export = synthetic();
    let x = world("merge", &export);
    // the operator defines the destination in the node file, enables and edits one group, deletes one, adds one of their own
    fs::write(
        x.cfg.join("node.yaml"),
        "logger:\n  destinations:\n    kep-dsn-1:\n      type: odbc\n      dsn: PlantHistorian\n      user_env: OPENCAP_KEP_DSN_1_USER\n",
    )
    .unwrap();
    let mut p = project(&x.cfg);
    {
        let g = p["log_groups"].as_array_mut().unwrap();
        let tanks = g.iter_mut().find(|g| g["id"] == "tanks-1s").unwrap();
        tanks["enabled"] = json!(true);
        tanks["table"] = json!("my_tanks");
        g.retain(|g| g["id"] != "cond");
        g.push(json!({"id": "mine", "select": {"include": ["SITE MODBUS/Device1/RUN"]},
                      "trigger": {"kind": "interval", "every_ms": 5000}, "destination": "kep-dsn-1", "table": "mine", "enabled": false}));
    }
    save(&x.cfg, &p);

    // the export: the table of `tanks-1s` changed too (a conflict), `both-fast` got a slower interval, which makes it an on-change group with a heartbeat (untouched by the
    // operator: taken), `cond` changed (the operator deleted it: not added again), `two-triggers` is gone from the export
    // (kept), and a new group `New one` arrives (added)
    let mut next = export.clone();
    group_named(&mut next, "Tanks 1s")["datalogger.LOG_GROUP_TABLE_NAME"] = json!("their_tanks");
    group_named(&mut next, "Both fast")["trigger_groups"][0]["triggers"][0]["datalogger.TRIGGER_STATIC_INTERVAL"] =
        json!(2000);
    group_named(&mut next, "Cond")["datalogger.LOG_GROUP_TABLE_NAME"] = json!("cond2");
    groups_of(&mut next).retain(|g| g["common.ALLTYPES_NAME"] != "Two triggers");
    let mut fresh = group_named(&mut next, "Both slow").clone();
    fresh["common.ALLTYPES_NAME"] = json!("New one");
    fresh["datalogger.LOG_GROUP_TABLE_NAME"] = json!("fresh");
    groups_of(&mut next).push(fresh);

    let rev = config_revision(&x.cfg);
    let dry = x.w.import_dry_run(&bytes(&next), Some("plant.json")).unwrap();
    let lg = &dry["merge"]["log_groups"];
    assert_eq!(lg["added"], json!(["new-one"]), "{dry}");
    assert_eq!(lg["updated"], json!(["both-fast"]));
    assert_eq!(lg["kept_yours"], json!(["tanks-1s"]));
    let conflicts = dry["merge"]["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(
        (conflicts[0]["path"].clone(), conflicts[0]["kept"].clone()),
        (json!("log_groups/tanks-1s"), json!("yours"))
    );
    let notes = dry["merge"]["notes"].to_string();
    assert!(notes.contains("removed by you after the last import"), "{notes}");
    assert!(notes.contains("no longer in the export"), "{notes}");

    let a = x.w.import_now(&x.audit, &actor(), &bytes(&next), Some("plant.json"), Some(&rev)).unwrap();
    assert_eq!(a["applied"], true);
    let p = project(&x.cfg);
    assert_eq!(log_group(&p, "tanks-1s").unwrap()["table"], "my_tanks", "your edit stays");
    assert_eq!(log_group(&p, "tanks-1s").unwrap()["enabled"], true);
    assert_eq!(
        log_group(&p, "both-fast").unwrap()["trigger"],
        json!({"kind": "on_change", "heartbeat_ms": 2000}),
        "the export's change to what you did not touch"
    );
    assert!(log_group(&p, "cond").is_none(), "what you removed is not added again");
    assert!(log_group(&p, "two-triggers").is_some(), "an import never removes a log group");
    assert!(log_group(&p, "mine").is_some(), "yours stay");
    let fresh = log_group(&p, "new-one").unwrap();
    assert_eq!((fresh["enabled"].clone(), fresh["table"].clone()), (json!(false), json!("fresh")));
    assert_eq!(p["revision"], 2);
    // the audit entry counts them
    let line = fs::read_to_string(x.dir.join("audit.jsonl")).unwrap();
    assert!(line.contains("\"log_groups_added\":1") && line.contains("\"log_groups_updated\":1"), "{line}");
    // a second run of the same export is quiet: the new base knows the groups
    let again = x.w.import_dry_run(&bytes(&next), None).unwrap();
    assert_eq!(again["merge"]["log_groups"]["added"], json!([]));
    // the base is now this export: the export has not changed since, so yours stays and nothing is in conflict
    assert_eq!(again["merge"]["conflicts_total"], 0);
    assert_eq!(again["merge"]["project_changes"], false);
    let _ = fs::remove_dir_all(&x.dir);
}

#[test]
fn prefer_import_takes_the_exports_log_group_for_a_conflict_and_says_so() {
    let export = synthetic();
    let x = world("prefer", &export);
    let mut p = project(&x.cfg);
    log_group_mut(&mut p, "tanks-1s")["table"] = json!("my_tanks");
    save(&x.cfg, &p);
    let mut next = export.clone();
    group_named(&mut next, "Tanks 1s")["datalogger.LOG_GROUP_TABLE_NAME"] = json!("their_tanks");
    let rev = config_revision(&x.cfg);
    let a =
        x.w.import_now_with(
            &x.audit,
            &actor(),
            &bytes(&next),
            None,
            Some(&rev),
            opencap_core::config::import_merge::Prefer::Import,
        )
        .unwrap();
    assert_eq!(a["merge"]["conflicts"][0]["kept"], "import");
    assert_eq!(log_group(&project(&x.cfg), "tanks-1s").unwrap()["table"], "their_tanks");
    let _ = fs::remove_dir_all(&x.dir);
}

fn log_group_mut<'a>(p: &'a mut Value, id: &str) -> &'a mut Value {
    p["log_groups"].as_array_mut().unwrap().iter_mut().find(|g| g["id"] == id).unwrap()
}

#[test]
fn a_project_without_a_base_gets_the_groups_it_lacks_and_keeps_the_ones_it_has() {
    let export = synthetic();
    let x = world("nobase", &export);
    let mut p = project(&x.cfg);
    log_group_mut(&mut p, "both-slow")["table"] = json!("edited");
    p["log_groups"].as_array_mut().unwrap().retain(|g| g["id"] != "cond");
    save(&x.cfg, &p);
    fs::remove_file(x.cfg.join(BASE_FILE)).unwrap();
    let rev = config_revision(&x.cfg);
    let r = x.w.import_dry_run(&bytes(&export), None).unwrap();
    assert_eq!(r["merge"]["base"], "missing");
    // with no record of an earlier import nothing says that you removed `cond` on purpose: it comes back, disabled
    assert_eq!(r["merge"]["log_groups"]["added"], json!(["cond"]), "{r}");
    assert_eq!(r["merge"]["log_groups"]["kept_yours"], json!(["both-slow"]));
    assert!(r["merge"]["notes"].to_string().contains("no earlier import to compare with"), "{r}");
    x.w.import_now(&x.audit, &actor(), &bytes(&export), None, Some(&rev)).unwrap();
    let p = project(&x.cfg);
    assert_eq!(log_group(&p, "both-slow").unwrap()["table"], "edited");
    assert!(log_group(&p, "cond").is_some());
    let _ = fs::remove_dir_all(&x.dir);
}

#[test]
fn a_staged_import_carries_its_log_groups_to_the_apply() {
    // a project that has devices but no log group yet, then the export with groups, reviewed and applied
    let mut plain = synthetic();
    plain["project"].as_object_mut().unwrap().remove("_datalogger");
    let x = world("staged", &plain);
    assert!(project(&x.cfg).get("log_groups").is_none());
    let export = synthetic();
    let staged = x.w.stage_import(&bytes(&export), Some("plant.json"), "ops").unwrap();
    assert_eq!(staged["merge"]["log_groups"]["added"].as_array().unwrap().len(), 7, "{staged}");
    let id = staged["import_id"].as_str().unwrap().to_string();
    let rev = staged["revision"].as_str().unwrap().to_string();
    let staged_text = fs::read_to_string(x.cfg.join(".import-staging").join(&id).join("staged.json")).unwrap();
    assert!(!staged_text.to_lowercase().contains("canary"), "nothing secret is staged");
    let applied = x.w.apply_staged(&x.audit, &actor(), &id, Some(&rev)).unwrap();
    assert_eq!(applied["applied"], true);
    let p = project(&x.cfg);
    assert_eq!(p["log_groups"].as_array().unwrap().len(), 7);
    assert!(p["log_groups"].as_array().unwrap().iter().all(|g| g["enabled"] == false));
    load_config(&x.cfg).expect("the project with the added groups loads");
    let _ = fs::remove_dir_all(&x.dir);
}

#[test]
fn groups_that_do_not_fit_the_project_are_left_out_with_the_reason() {
    // the project already has a wide group on a table the import's narrow group would share
    let export = synthetic();
    let mut plain = export.clone();
    plain["project"].as_object_mut().unwrap().remove("_datalogger");
    let x = world("clash", &plain);
    let mut p = project(&x.cfg);
    p["log_groups"] = json!([{"id": "wide-mine", "select": {"include": ["SITE MODBUS/Device1/RUN"]},
                              "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "kep-dsn-1",
                              "table": "plant_log", "layout": "wide", "enabled": false}]);
    save(&x.cfg, &p);
    let r = x.w.import_dry_run(&bytes(&export), None).unwrap();
    assert_eq!(r["merge"]["log_groups"]["added"], json!([]), "{r}");
    assert!(r["merge"]["notes"].to_string().contains("were not merged"), "{r}");
    let _ = fs::remove_dir_all(&x.dir);
}
