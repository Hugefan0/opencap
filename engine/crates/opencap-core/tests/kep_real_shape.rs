//! The importer on a reduced, anonymised copy of a real KEPServerEX export (`tests/fixtures/kep_real_shape.json`,
//! made by `scripts/sanitize_kep_export.py`): every driver type of the real project, serial DF1, ControlLogix
//! symbolic and data-table, Micro800, OPC UA client items, an alias, tag groups, a log group, the opaque
//! `*_HASHED_LEGACY_BLOB` containers and the BOM. Secrets in the fixture are `CANARY_*` strings: no output may
//! ever contain one.

use std::path::{Path, PathBuf};

use opencap_core::config::kep_import::{import_kep, write_outputs_v2};
use opencap_core::config::{DeviceDefaults, PollerConfig};
use serde_json::{json, Value};

fn repo(p: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").join(p)
}

fn defaults() -> DeviceDefaults {
    PollerConfig::default().defaults
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opencap-kep-real-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn fixture() -> PathBuf {
    repo("tests/fixtures/kep_real_shape.json")
}

fn run(dir: &Path) -> (Value, Vec<String>) {
    let mut r = import_kep(&fixture(), &defaults()).expect("import");
    write_outputs_v2(&mut r, &dir.join("config"), &dir.join("reports")).unwrap();
    let mut summary: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("reports/import_summary.json")).unwrap()).unwrap();
    let problems = summary["problems"].as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect();
    summary.as_object_mut().unwrap().remove("outputs");
    (summary, problems)
}

fn strings(v: &Value, out: &mut Vec<(String, String)>, key: &str) {
    match v {
        Value::Object(o) => o.iter().for_each(|(k, x)| strings(x, out, k)),
        Value::Array(a) => a.iter().for_each(|x| strings(x, out, key)),
        Value::String(s) => out.push((key.to_string(), s.clone())),
        _ => {}
    }
}

fn all_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            all_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

#[test]
fn the_fixture_is_anonymous_and_keeps_the_structure() {
    let bytes = std::fs::read(fixture()).unwrap();
    assert_eq!(&bytes[..3], b"\xEF\xBB\xBF", "KEPServerEX writes a BOM and the fixture keeps it");
    assert!(bytes.len() < 400_000, "a few hundred KB at most, got {}", bytes.len());
    let text = String::from_utf8(bytes[3..].to_vec()).unwrap();
    let doc: Value = serde_json::from_str(&text).unwrap();
    let mut strs = Vec::new();
    strings(&doc, &mut strs, "");

    // secrets are canaries or empty, never a value
    let secret_key = |k: &str| ["PASSWORD", "USERNAME", "CLIENT_ID", "APPKEY", "_DSN"].iter().any(|s| k.ends_with(s));
    let mut canaries = 0;
    for (k, v) in &strs {
        if secret_key(k) && !v.is_empty() {
            assert!(v.starts_with("CANARY_"), "{k} = {v:?} is not a canary");
        }
        if v.starts_with("CANARY_") {
            canaries += 1;
        }
    }
    assert!(canaries >= 8, "the fixture must carry canary secrets so the leak tests are not vacuous: {canaries}");

    // hosts are synthetic 10.77.x.y / 10.78.x.y; no other IPv4 anywhere
    let ip = regex::Regex::new(r"\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}").unwrap();
    for (k, v) in &strs {
        if k == "servermain.TAG_ADDRESS" {
            continue; // Modbus "40909.12" style addresses are not hosts
        }
        for m in ip.find_iter(v) {
            assert!(m.as_str().starts_with("10.77.") || m.as_str().starts_with("10.78."), "{k}: {}", m.as_str());
        }
    }
    // no hash-like run
    let hex = regex::Regex::new(r"[0-9a-fA-F]{24,}").unwrap();
    assert!(strs.iter().all(|(_, v)| !hex.is_match(v)), "a long hex string");
    // names (channels, devices, tags, groups, aliases) and descriptions are synthetic words only
    let word = regex::Regex::new(r"[^\W\d_]+").unwrap();
    let ok = |w: &str| {
        let u = w.to_uppercase();
        matches!(u.as_str(), "TEST" | "DEVICE" | "TAG" | "TAGS" | "VALUE" | "VALUES" | "GROUP")
            || (u.starts_with('Q') && u.chars().all(|c| c.is_ascii_uppercase() || c == '\u{dc}' || c == 'Ü'))
    };
    let mut named_strs = Vec::new();
    strings(&doc["project"]["channels"], &mut named_strs, "");
    strings(&doc["project"]["aliases"], &mut named_strs, "");
    for (k, v) in &named_strs {
        let channel_scope = k == "servermain.TAG_ADDRESS" || k == "servermain.ALIAS_MAPPED_TO";
        let named = k == "common.ALLTYPES_NAME" || k == "common.ALLTYPES_DESCRIPTION";
        if !(channel_scope || named) {
            continue;
        }
        // names of the singleton containers and the phonebook stay as KEPServerEX writes them
        if k.ends_with("DESCRIPTION") && v.starts_with("The unique") || v.starts_with('_') || v == "Phonebook" {
            continue;
        }
        if matches!(v.as_str(), "AutoResetGroup" | "Area1" | "LogGroup1" | "Log Items" | "Column Mappings" | "Triggers")
            || v.ends_with("_data")
        {
            continue;
        }
        if k == "servermain.TAG_ADDRESS" {
            // PLC syntax stays; symbolic words are synthetic, protocol words are short
            for w in word.find_iter(v) {
                assert!(
                    ok(w.as_str())
                        || w.as_str().len() <= 2
                        || ["DBX", "DBB", "DBW", "DBD", "ns", "s"].contains(&w.as_str()),
                    "address word {:?}",
                    w.as_str()
                );
            }
            continue;
        }
        for w in word.find_iter(v) {
            assert!(ok(w.as_str()), "{k}: word {:?} is not synthetic", w.as_str());
        }
    }
}

#[test]
fn counts_exclusions_and_problems_are_stable() {
    let d = tmp("golden");
    let (summary, problems) = run(&d);
    let mut doc = summary.clone();
    doc["problems"] = json!(problems);
    let golden = repo("tests/conformance/kep_import/real_shape.expected.json");
    if std::env::var("OPENCAP_UPDATE_GOLDEN").is_ok() {
        std::fs::write(&golden, format!("{}\n", serde_json::to_string_pretty(&doc).unwrap())).unwrap();
    }
    let expected: Value = serde_json::from_str(&std::fs::read_to_string(&golden).unwrap()).unwrap();
    assert_eq!(doc, expected);

    // and the numbers that matter, spelled out
    assert_eq!(summary["source"]["channels"], 27);
    assert_eq!(summary["source"]["devices"], 31);
    assert_eq!(summary["source"]["tags"], 391);
    assert_eq!(summary["included"]["devices"], 27);
    assert_eq!(summary["excluded"]["devices"], 4);
    let by_reason = summary["excluded"]["by_reason"].as_object().unwrap();
    for reason in
        ["MQTT Client driver: not a PLC", "Simulator driver: no real device", "data collection disabled in KEPServer"]
    {
        assert!(by_reason.contains_key(reason), "{reason}");
    }
    assert_eq!(summary["excluded"]["channels_without_devices"].as_array().unwrap().len(), 1);
    // every driver type of the real project that opencap maps is present
    let drivers: Vec<&str> = summary["included"]["by_driver"].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(drivers, ["ab_df1", "ab_logix", "ab_pccc", "melsec_mc", "modbus_tcp", "opcua_client", "s7"]);
    assert!(summary["included"]["micro800"]["devices"].as_i64().unwrap() >= 5);
    // what is not converted is said so, never dropped silently
    let ni = &summary["not_imported"];
    assert_eq!(ni["aliases"]["count"], 1);
    assert_eq!(ni["advanced_tags"]["opaque_blobs"], 2);
    assert_eq!(ni["custom_alarms"]["opaque_blobs"], 2);
    assert_eq!(ni["data_logger"]["log_items"], 7);
    // the one log group of the real export is read (its keys are the real ones); its items name channels that the
    // sanitiser reduced away, so it is skipped, with the reason (D-572)
    assert_eq!(
        (summary["log_groups"]["found"].clone(), summary["log_groups"]["imported"].clone()),
        (json!(1), json!(0))
    );
    // the serial DF1 devices wait for a transport, host and port
    assert!(problems.iter().any(|p| p.contains("DF1 on COM") && p.contains("transport, host and port")));
    // every excluded device and every problem is attributed to a device, a channel or a log group
    assert!(
        problems.iter().all(|p| p.contains('/')
            || p.starts_with("channel ")
            || p.starts_with("stub ")
            || p.starts_with("log group ")),
        "{problems:#?}"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn no_secret_reaches_an_output_or_the_report_text() {
    let d = tmp("leak");
    let mut r = import_kep(&fixture(), &defaults()).expect("import");
    let text = r.summary_text();
    write_outputs_v2(&mut r, &d.join("config"), &d.join("reports")).unwrap();
    let mut files = Vec::new();
    all_files(&d, &mut files);
    assert!(files.len() >= 5);
    for f in files {
        let t = std::fs::read_to_string(&f).unwrap().to_lowercase();
        assert!(!t.contains("canary"), "{} leaks a secret", f.display());
        assert!(!t.contains("password\":\""), "{}", f.display());
    }
    assert!(!text.to_lowercase().contains("canary"));
    // the OPC UA device is told which environment variables to set instead
    let devices = std::fs::read_to_string(d.join("config/project.json")).unwrap();
    assert!(devices.contains("\"username_env\": \"OPENCAP_OPCUA_"), "the OPC UA devices name environment variables");
    // the import never creates a write grant
    assert!(!devices.contains("\"write\":{") && !devices.contains("\"write\": {"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_imported_directory_loads_as_a_project() {
    let d = tmp("load");
    let _ = run(&d);
    let loaded = opencap_core::config::load_config(&d.join("config")).expect("the import loads");
    assert_eq!(loaded.channels.iter().map(|c| c.devices.len()).sum::<usize>(), 27);
    // one device whose name has a space and one with a plus sign survived into ids
    let ids: Vec<String> = loaded.channels.iter().flat_map(|c| c.devices.iter().map(|x| x.id.clone())).collect();
    assert!(ids.iter().any(|i| i.contains('+')), "{ids:?}");
    assert!(ids.iter().any(|i| i.contains(' ')));
    let _ = std::fs::remove_dir_all(&d);
}
