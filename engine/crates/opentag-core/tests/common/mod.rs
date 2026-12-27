//! What the tests of project edits share: a config directory of their own, its writer and audit log, and who asks.
#![allow(dead_code)] // every test file uses its part

use std::fs;
use std::path::{Path, PathBuf};

use opentag_core::config::audit::{Actor, AuditLog};
use opentag_core::config::writes::ConfigWriter;
use serde_json::Value;

/// The settings of a node with a broker for streams and a directory for log groups.
pub const NODE: &str = "instance: t
connections:
  broker: {type: mqtt, host: 192.0.2.31}
logger:
  destinations:
    files: {type: csv, directory: data/logs}
";

/// Give the node this `project.json` or `node.yaml`: the file while it has files, a new version once it has its database.
pub fn put(dir: &Path, name: &str, text: impl AsRef<str>) {
    use opentag_core::config::store;
    if store::is_there(dir) {
        drop(store::import(dir, name, text.as_ref(), &store::system("test")).unwrap());
    } else {
        std::fs::write(dir.join(name), text.as_ref()).unwrap();
    }
}

pub fn actor() -> Actor {
    Actor { who: "ops".into(), role: "admin".into(), via: "api".into() }
}

/// A file of the repository, by its path from the root.
pub fn repo(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").join(path)
}

/// An empty directory for the test `name` (one an earlier run left behind is emptied).
pub fn empty_directory(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opentag-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// A config directory with this project and these node settings.
pub fn directory(name: &str, project: &Value, node: &str) -> (PathBuf, ConfigWriter, AuditLog) {
    let d = empty_directory(name);
    fs::write(d.join("project.json"), serde_json::to_string_pretty(project).unwrap()).unwrap();
    fs::write(d.join("node.yaml"), node).unwrap();
    opentag_core::config::store::move_in(&d).unwrap();
    let audit = AuditLog::new(Some(d.join("audit.jsonl")));
    (d.clone(), ConfigWriter::new(d), audit)
}

/// `project` with the sections of `extra` (alarms, streams, ...) put in.
pub fn with_sections(mut project: Value, extra: &Value) -> Value {
    for (key, section) in extra.as_object().unwrap() {
        project[key] = section.clone();
    }
    project
}

/// An audit log that cannot be written: its parent directory is a file.
pub fn broken_audit(d: &Path) -> AuditLog {
    let file = d.join("not-a-directory");
    fs::write(&file, "x").unwrap();
    AuditLog::new(Some(file.join("audit.jsonl")))
}

pub fn project_text(d: &Path) -> String {
    opentag_core::config::store::text(d, "project.json").unwrap()
}

/// The project as it is on disk.
pub fn project(d: &Path) -> Value {
    serde_json::from_str(&project_text(d)).unwrap()
}

/// The project as it was before the last change.
pub fn project_before(d: &Path) -> Value {
    use opentag_core::config::store;
    let before = store::versions(d, None, 2).unwrap()[1].id;
    store::documents(d, before).unwrap().1.project.unwrap()
}

/// The `action` of every entry of the audit log, oldest first.
pub fn audited(d: &Path) -> Vec<String> {
    let text = fs::read_to_string(d.join("audit.jsonl")).unwrap_or_default();
    let action = |line: &str| serde_json::from_str::<Value>(line).unwrap()["action"].as_str().unwrap().to_string();
    text.lines().map(action).collect()
}
