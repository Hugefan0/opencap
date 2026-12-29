//! What a reload would change: the configuration on disk against the one that runs (`GET /api/v1/project/pending`).

use std::collections::BTreeSet;
use std::sync::Mutex;

use serde_json::{json, Map, Value};

use opentag_core::config::streams::ConnectionCfg;
use opentag_core::config::{config_revision, load_config, ui_env, Channel, LoadedConfig};
use opentag_core::secrets;
use opentag_core::sync::{lock, rlock};

use super::Poller;

/// The parts of `node.yaml` a reload does not apply, or not entirely: they need a restart.
const NEED_A_RESTART: [&str; 7] = ["instance", "log_level", "mqtt", "saf", "api", "runtime", "redundancy"];

/// The last answer with the revisions, on disk and running, that it is for, and the connections whose secret waited for a reload.
#[derive(Default)]
pub(super) struct Pending(Mutex<Option<(State, Value)>>);

type State = ([String; 2], Vec<String>);

impl Poller {
    /// `{available, revision, disk_valid, error, channels: {added, removed, changed}, poller_changed, connections_changed,
    /// restart_needed, pending_reload}`. Files whose bytes changed but whose content did not (a comment) are not pending. Files
    /// that do not load are: a reload would fail and keep the configuration that runs. Another value in the file of the secrets is
    /// a change of its connection; the revision says nothing about it.
    pub(super) fn config_status_json(&self) -> Value {
        let revisions = [config_revision(&self.config_dir), self.loaded_revision()];
        let state = (revisions, self.waiting_for_a_secret());
        if let Some((_, answer)) = lock(&self.pending.0).as_ref().filter(|(for_, _)| *for_ == state) {
            return answer.clone();
        }
        let ([disk, running], waiting) = &state;
        let mut answer = json!({"available": true, "revision": disk, "disk_valid": true, "error": null,
            "channels": {"added": [], "removed": [], "changed": []}, "poller_changed": [],
            "connections_changed": [], "restart_needed": [], "pending_reload": false});
        if disk != running {
            match load_config(&self.config_dir) {
                Err(e) => {
                    answer["disk_valid"] = json!(false);
                    answer["error"] = json!(e.to_string().lines().next().unwrap_or_default());
                    answer["pending_reload"] = json!(true);
                }
                Ok(new) => compare(&rlock(&self.loaded), &new, &mut answer),
            }
        }
        if !waiting.is_empty() {
            answer["pending_reload"] = json!(true);
            let mut add = |list: &str, name: &str| {
                let list = answer[list].as_array_mut().expect("a list");
                if !list.contains(&json!(name)) {
                    list.push(json!(name));
                }
            };
            add("poller_changed", "connections");
            waiting.iter().for_each(|name| add("connections_changed", name));
        }
        *lock(&self.pending.0) = Some((state, answer.clone()));
        answer
    }

    /// The connections that are loaded and have another secret after a reload.
    fn waiting_for_a_secret(&self) -> Vec<String> {
        let Some(stored) = ui_env::stored(&self.config_dir) else { return Vec::new() };
        let waiting = secrets::waiting(&stored);
        if waiting.is_empty() {
            return Vec::new();
        }
        let loaded = rlock(&self.loaded);
        let waits = |c: &ConnectionCfg| c.variables().iter().any(|v| waiting.contains(*v));
        loaded.poller.connections.iter().filter(|(_, c)| waits(c)).map(|(name, _)| name.clone()).collect()
    }
}

fn compare(running: &LoadedConfig, disk: &LoadedConfig, answer: &mut Value) {
    fn find<'a>(channels: &'a [Channel], name: &str) -> Option<&'a Channel> {
        channels.iter().find(|c| c.name == name)
    }
    let (old, new) = (&running.channels, &disk.channels);
    let names = |channels: &[Channel], wanted: &dyn Fn(&Channel) -> bool| -> Vec<String> {
        channels.iter().filter(|c| wanted(c)).map(|c| c.name.clone()).collect()
    };
    let added = names(new, &|c| find(old, &c.name).is_none());
    let removed = names(old, &|c| find(new, &c.name).is_none());
    let changed = names(new, &|c| find(old, &c.name).is_some_and(|o| o != c));
    let (node, new_node) = (json!(running.poller), json!(disk.poller));
    // of both: a section that says nothing is left out, such as `connections` before the first one is made
    let sections: BTreeSet<&String> =
        [&node, &new_node].into_iter().filter_map(Value::as_object).flat_map(Map::keys).collect();
    let node_changed: Vec<&String> = sections.into_iter().filter(|name| node.get(name) != new_node.get(name)).collect();
    let (used, wanted) = (&running.poller.connections, &disk.poller.connections);
    let connections: Vec<&String> =
        used.iter().filter(|(name, c)| wanted.get(*name).is_some_and(|w| w != *c)).map(|(name, _)| name).collect();
    let restart: Vec<&&String> = node_changed.iter().filter(|name| NEED_A_RESTART.contains(&name.as_str())).collect();
    // What a reload applies besides the channels (D-685, D-736). Every field has a name here, so a new part of the project does
    // not compile until somebody decides whether it waits for a reload.
    let LoadedConfig {
        poller: _,
        channels: _,
        excluded: _,
        warnings: _,
        project_name,
        project_title,
        derived,
        alarms,
        log_groups,
        streams,
    } = running;
    let rest_changed = (project_name, project_title) != (&disk.project_name, &disk.project_title)
        || *derived != disk.derived
        || *alarms != disk.alarms
        || *log_groups != disk.log_groups
        || *streams != disk.streams;
    let pending =
        [&added, &removed, &changed].iter().any(|names| !names.is_empty()) || !node_changed.is_empty() || rest_changed;
    answer["pending_reload"] = json!(pending);
    answer["restart_needed"] = json!(restart);
    answer["poller_changed"] = json!(node_changed);
    answer["connections_changed"] = json!(connections);
    answer["channels"] = json!({"added": added, "removed": removed, "changed": changed});
}
