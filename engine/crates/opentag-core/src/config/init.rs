//! `opentag-engine init`: a database with a project that has no channels, and the node's settings. Secrets are never
//! written: the password of the broker is named by an environment variable.

use std::fs;
use std::path::{Path, PathBuf};

use super::loader::{load_config, LEGACY_FILES, NODE_FILE, PROJECT_FILE};
use super::models::ProjectV2;
use super::reader::without_nulls;
use super::store::{self, Documents, Note, DB_FILE};

/// The file that shows that `dir` holds a configuration already, one of the refused old layout included.
pub fn existing(dir: &Path) -> Option<&'static str> {
    [DB_FILE, PROJECT_FILE, NODE_FILE].into_iter().chain(LEGACY_FILES).find(|name| dir.join(name).exists())
}

/// What `init` writes into `dir` (created when missing): the database, loaded back before the call returns.
/// A directory that holds any configuration file is refused, nothing is written.
pub fn init(dir: &Path, instance: &str, title: &str) -> Result<Vec<PathBuf>, String> {
    if let Some(name) = existing(dir) {
        return Err(format!(
            "{} already holds a configuration ({name} exists); init writes a new project into an empty directory",
            dir.display()
        ));
    }
    if instance.is_empty() || !instance.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(format!("the instance name {instance:?} must be letters, digits, '-', '_' or '.'"));
    }
    let project = ProjectV2 {
        version: 2,
        revision: 1,
        generated_from: None,
        generated_at: None,
        name: None,
        title: title.to_string(),
        channels: Vec::new(),
        excluded: Vec::new(),
        streams: Vec::new(),
        derived: Vec::new(),
        alarms: Vec::new(),
        log_groups: Vec::new(),
    };
    project.validate()?;
    let node = format!(
        "# What differs per node. Secrets are never stored here: only the NAMES of environment variables.\n\
         instance: {instance}\n\
         \n\
         mqtt:\n\
         \x20 host: localhost\n\
         \x20 port: 1883\n\
         \x20 password_env: OPENTAG_MQTT_PASSWORD\n\
         \n\
         saf:\n\
         \x20 path: data/saf.sqlite\n\
         \n\
         api:\n\
         \x20 bind: 127.0.0.1\n\
         \x20 port: 8080\n\
         \x20 audit_log: data/audit.jsonl\n"
    );
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let project = serde_json::to_value(&project).map_err(|e| e.to_string())?;
    let documents = Documents { project: Some(without_nulls(project)), node: Some(node) };
    let actor = store::system("cli");
    let note = Note { actor: &actor, action: "config.init", target: instance };
    store::make(dir, &documents, &note).map_err(|e| format!("cannot write into {}: {e}", dir.display()))?;
    // what was written must load as the engine will load it
    if let Err(e) = load_config(dir) {
        let _ = fs::remove_file(store::file(dir));
        return Err(format!("the new configuration does not load: {e}"));
    }
    Ok(vec![store::file(dir)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_writes_a_project_that_loads_and_refuses_a_second_time() {
        let d = std::env::temp_dir().join(format!("opentag-init-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let files = init(&d.join("cfg"), "plant-1", "Plant").unwrap();
        assert_eq!(files, [d.join("cfg/opentag.db")]);
        let loaded = load_config(&d.join("cfg")).unwrap();
        assert!(loaded.channels.is_empty());
        let text = store::node_text(&d.join("cfg")).unwrap();
        assert!(text.contains("password_env: ") && !text.contains("password:"), "{text}");
        assert!(!text.contains("token"), "people sign in with accounts (RFC 0005): {text}");
        let before = fs::read(d.join("cfg/opentag.db")).unwrap();
        let e = init(&d.join("cfg"), "other", "").unwrap_err();
        assert!(e.contains("already holds a configuration"), "{e}");
        assert_eq!(fs::read(d.join("cfg/opentag.db")).unwrap(), before);
        assert!(init(&d.join("bad"), "no spaces", "").is_err() && !d.join("bad").exists());
        fs::remove_dir_all(&d).unwrap();
    }
}
