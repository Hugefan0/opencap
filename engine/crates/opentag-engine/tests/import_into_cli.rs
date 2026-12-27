//! `opentag-engine import-kep --into <dir> [--dry-run]` on the sanitised real-shape export (D-412): the
//! three-way merge from the command line, and crash safety: killing the import at any moment leaves a project that loads
//! and is either the old revision or the new one, never a half-written file and never a new base with an old project.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_opentag-engine");

fn repo(p: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").join(p)
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opentag-import-cli-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn export() -> Value {
    let raw = fs::read(repo("tests/fixtures/kep_real_shape.json")).unwrap();
    serde_json::from_slice(raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw)).unwrap()
}

/// The export with one device's host changed in KEPServerEX and one device added.
fn changed_export() -> Value {
    let mut e = export();
    let chans = e["project"]["channels"].as_array_mut().unwrap();
    let ch = chans.iter_mut().find(|c| c["devices"].as_array().is_some_and(|d| d.len() == 3)).unwrap();
    let devs = ch["devices"].as_array_mut().unwrap();
    devs[0]["servermain.DEVICE_ID_STRING"] = json!("192.0.2.222");
    let mut added = devs[1].clone();
    added["common.ALLTYPES_NAME"] = json!("ADDED_BY_KEP");
    devs.push(added);
    e
}

fn run(args: &[&str], cwd: &Path) -> (i32, String, String) {
    let out = Command::new(BIN).args(args).current_dir(cwd).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| (e.file_name().to_string_lossy().to_string(), fs::read(e.path()).unwrap()))
        .collect();
    v.sort();
    v
}

fn new_project(root: &Path) -> PathBuf {
    let src = root.join("export-1.json");
    fs::write(&src, serde_json::to_vec(&export()).unwrap()).unwrap();
    let cfg = root.join("config");
    let (code, out, err) = run(
        &[
            "import-kep",
            src.to_str().unwrap(),
            "-c",
            cfg.to_str().unwrap(),
            "--reports",
            root.join("r1").to_str().unwrap(),
        ],
        root,
    );
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(cfg.join(".import-base.json").is_file());
    cfg
}

#[test]
fn the_command_line_merges_dry_runs_and_refuses() {
    let root = tmp("cli");
    let cfg = new_project(&root);
    let next = root.join("export-2.json");
    fs::write(&next, serde_json::to_vec(&changed_export()).unwrap()).unwrap();
    let (next_s, cfg_s, rep_s) = (next.to_str().unwrap(), cfg.to_str().unwrap(), root.join("r2"));
    let rep_s = rep_s.to_str().unwrap();

    // the operator confirms a SubDeviceId by hand
    let mut p: Value = serde_json::from_str(&opentag_core::config::store::text(&cfg, "project.json").unwrap()).unwrap();
    p["channels"][0]["devices"][0]["publish"]["sub_device_id"] = json!("CONFIRMED_BY_ME");
    store_project(&cfg, &p);

    let before = files(&cfg);
    let (code, out, err) = run(&["import-kep", next_s, "--into", cfg_s, "--dry-run", "--reports", rep_s], &root);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("merge into the project") && out.contains("dry run: nothing was written"), "{out}");
    assert!(out.contains("devices +1"), "{out}");
    assert_eq!(files(&cfg), before, "a dry run writes nothing");
    assert!(!root.join("r2").exists(), "and no report either");

    let (code, out, err) = run(&["import-kep", next_s, "--into", cfg_s, "--reports", rep_s], &root);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("wrote project.json, .import-base.json"), "{out}");
    assert!(root.join("r2/import_summary.json").is_file());
    let after: Value = serde_json::from_str(&opentag_core::config::store::text(&cfg, "project.json").unwrap()).unwrap();
    assert_eq!(after["channels"][0]["devices"][0]["publish"]["sub_device_id"], "CONFIRMED_BY_ME");
    assert!(after.to_string().contains("ADDED_BY_KEP") && after.to_string().contains("192.0.2.222"));
    assert_eq!(after["revision"], json!(p["revision"].as_i64().unwrap() + 1));
    let versions = opentag_core::config::store::versions(&cfg, None, 9).unwrap();
    assert_eq!(versions[0].action, "config.import_kep");
    assert!(versions.len() >= 2, "the project before can be had back");

    // again: nothing to write
    let (code, out, _) = run(&["import-kep", next_s, "--into", cfg_s, "--reports", rep_s], &root);
    assert_eq!(code, 0);
    assert!(out.contains("nothing to write"), "{out}");

    // refusals
    let empty = root.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let (code, _, err) = run(&["import-kep", next_s, "--into", empty.to_str().unwrap()], &root);
    assert_ne!(code, 0);
    assert!(err.contains("has no project"), "{err}");
    let (code, _, err) = run(&["import-kep", next_s, "--dry-run"], &root);
    assert_ne!(code, 0);
    assert!(err.contains("--into"), "{err}");
    let (code, _, err) = run(&["import-kep", next_s, "-c", cfg_s], &root);
    assert_ne!(code, 0);
    assert!(err.contains("--into"), "a project v2 as the plain target points at --into: {err}");
}

/// The computer lost its power in the middle of an entry, say, and the import is the next to write one.
#[test]
fn an_unfinished_audit_entry_that_the_import_cuts_off_is_told() {
    let root = tmp("unfinished");
    let cfg = new_project(&root);
    let next = root.join("export-2.json");
    fs::write(&next, serde_json::to_vec(&changed_export()).unwrap()).unwrap();
    let audit = root.join("data").join("audit.jsonl");
    fs::create_dir_all(audit.parent().unwrap()).unwrap();
    fs::write(&audit, r#"{"action":"tag.create","target":"HALF_AN_ENTRY"#).unwrap();

    let import = ["import-kep", next.to_str().unwrap(), "--into", cfg.to_str().unwrap()];
    let (code, out, err) = run(&import, &root);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(err.contains("audit.unfinished_line_removed") && err.contains("HALF_AN_ENTRY"), "{err}");
    let kept = fs::read_to_string(&audit).unwrap();
    assert!(kept.contains("config.import") && !kept.contains("HALF_AN_ENTRY"), "{kept}");
    let (code, out, err) = run(&["audit-verify", "--config", cfg.to_str().unwrap()], &root);
    assert_eq!(code, 0, "{out}\n{err}");
}

#[test]
fn a_conflict_makes_the_dry_run_exit_2_and_keeps_yours() {
    let root = tmp("conflict");
    let cfg = new_project(&root);
    let mut p: Value = serde_json::from_str(&opentag_core::config::store::text(&cfg, "project.json").unwrap()).unwrap();
    // find the device the changed export touches, and change its host as the operator
    let target = {
        let e = changed_export();
        let ch = e["project"]["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["devices"].as_array().is_some_and(|d| d.len() == 4))
            .unwrap();
        format!(
            "{}/{}",
            ch["common.ALLTYPES_NAME"].as_str().unwrap(),
            ch["devices"][0]["common.ALLTYPES_NAME"].as_str().unwrap()
        )
    };
    for c in p["channels"].as_array_mut().unwrap() {
        for d in c["devices"].as_array_mut().unwrap() {
            if d["id"] == json!(target) {
                d["host"] = json!("10.200.0.1");
            }
        }
    }
    store_project(&cfg, &p);
    let next = root.join("export-2.json");
    fs::write(&next, serde_json::to_vec(&changed_export()).unwrap()).unwrap();
    let (code, out, err) =
        run(&["import-kep", next.to_str().unwrap(), "--into", cfg.to_str().unwrap(), "--dry-run"], &root);
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(out.contains("field") && out.contains("10.200.0.1") && out.contains("192.0.2.222"), "{out}");
    let (code, out, _) = run(
        &[
            "import-kep",
            next.to_str().unwrap(),
            "--into",
            cfg.to_str().unwrap(),
            "--prefer",
            "import",
            "--reports",
            root.join("r").to_str().unwrap(),
        ],
        &root,
    );
    assert_eq!(code, 0, "{out}");
    assert!(opentag_core::config::store::text(&cfg, "project.json").unwrap().contains("192.0.2.222"));
}

fn store_project(dir: &Path, project: &Value) {
    use opentag_core::config::store;
    drop(store::import(dir, "project.json", &project.to_string(), &store::system("test")).unwrap());
}

fn parsed_project(dir: &Path) -> Value {
    opentag_core::config::store::project(dir).unwrap()
}

fn parsed(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap())
        .unwrap_or_else(|e| panic!("{} is not JSON: {e}", path.display()))
}

fn without_stamps(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.remove("generated_at");
        o.remove("imported_at");
        o.remove("generated_from");
    }
    v
}

fn copy_dir(from: &Path, to: &Path) {
    let _ = fs::remove_dir_all(to);
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap().flatten() {
        if e.path().is_file() {
            fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// Kill the import at many moments: the project is always one of the two revisions, loads, and the base never gets ahead.
#[test]
fn killing_an_import_at_any_moment_leaves_a_whole_old_or_new_revision() {
    let root = tmp("crash");
    let pristine = new_project(&root);
    let next = root.join("export-2.json");
    fs::write(&next, serde_json::to_vec(&changed_export()).unwrap()).unwrap();
    let next_s = next.to_str().unwrap().to_string();

    // what the old and the new revision look like
    let old_project = without_stamps(parsed_project(&pristine));
    let old_base = without_stamps(parsed(&pristine.join(".import-base.json")));
    let done = root.join("done");
    copy_dir(&pristine, &done);
    let started = std::time::Instant::now();
    let (code, out, err) = run(
        &["import-kep", &next_s, "--into", done.to_str().unwrap(), "--reports", root.join("rd").to_str().unwrap()],
        &root,
    );
    let whole = started.elapsed();
    assert_eq!(code, 0, "{out}\n{err}");
    let new_project = without_stamps(parsed_project(&done));
    let new_base = without_stamps(parsed(&done.join(".import-base.json")));
    assert_ne!(old_project, new_project);
    assert_ne!(old_base, new_base);

    let work = root.join("work");
    let mut seen = std::collections::BTreeMap::<&str, u32>::new();
    for i in 0..40u64 {
        copy_dir(&pristine, &work);
        let mut child = Command::new(BIN)
            .args([
                "import-kep",
                &next_s,
                "--into",
                work.to_str().unwrap(),
                "--reports",
                root.join("rk").to_str().unwrap(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // from "not even started" to "long finished"
        std::thread::sleep(Duration::from_micros((whole.as_micros() as u64 * i) / 34));
        let _ = child.kill();
        let _ = child.wait();

        let p = without_stamps(parsed_project(&work));
        let b = without_stamps(parsed(&work.join(".import-base.json")));
        let project_is_new = if p == new_project {
            true
        } else {
            assert_eq!(p, old_project, "run {i}: project.json is neither the old nor the new revision");
            false
        };
        let base_is_new = if b == new_base {
            true
        } else {
            assert_eq!(b, old_base, "run {i}: the base is neither the old nor the new one");
            false
        };
        assert!(project_is_new || !base_is_new, "run {i}: a new base next to an old project");
        opentag_core::config::load_config(&work).unwrap_or_else(|e| panic!("run {i}: the project does not load: {e}"));
        *seen
            .entry(match (project_is_new, base_is_new) {
                (false, false) => "old",
                (true, false) => "project only",
                (true, true) => "new",
                _ => unreachable!(),
            })
            .or_default() += 1;
        // and what is left can be imported again to the end
        let (code, out, err) = run(
            &["import-kep", &next_s, "--into", work.to_str().unwrap(), "--reports", root.join("rk").to_str().unwrap()],
            &root,
        );
        assert_eq!(code, 0, "run {i}: {out}\n{err}");
        assert_eq!(without_stamps(parsed_project(&work)), new_project, "run {i}: the retry reaches the new revision");
    }
    println!("kill points reached: {seen:?}");
    assert!(seen.len() >= 2, "the kills landed on one state only, the test proves little: {seen:?}");
}
