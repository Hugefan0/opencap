//! The OPC UA server settings page (`GET /opcua-server`, `PUT /opcua-server/limits`). The limits (how many sessions,
//! subscriptions and monitored items the server accepts, the intervals and queue sizes) can be changed through the
//! API by an admin with `If-Match`; the security settings (endpoint, policies, anonymous, users, certificates) are
//! settings of the node that this route leaves alone: they take the permission `node.settings` (`settings_edit`, D-762). The new
//! values are written into the `opcua_server:` block of `node.yaml`, validated by loading the new text as the engine
//! would, and take effect at the next reload (`POST /reload`, which the pending banner offers). Comments in the block are
//! lost by the rewrite, and the answer says so (`comments_lost`; the version before has them).

use std::path::Path;

use serde_json::{json, Value as Json};
use serde_yaml_ng::{Mapping, Value as Yaml};

use super::audit::{Actor, AuditLog};
use super::change::record;
use super::config_revision;
use super::loader::{load_node, node_from_text, NODE_FILE};
use super::models::OpcUaServerCfg;
use super::node_text::has_comments;
use super::store::{self, Document, Note};
use super::writer::check_if_match;
use super::writes::{ConfigWriter, Outcome, WriteFailure};
use crate::sync::lock;

/// The keys `PUT /opcua-server/limits` may set, with what each limits.
pub const LIMIT_KEYS: [&str; 11] = [
    "max_sessions",
    "max_subscriptions_per_session",
    "max_monitored_items",
    "max_monitored_items_per_subscription",
    "min_publishing_interval_ms",
    "min_sampling_interval_ms",
    "max_queue_size",
    "max_notifications_per_publish",
    "max_queued_notifications",
    "max_session_timeout_s",
    "max_references_per_browse",
];

/// The node's `opcua_server` settings as the engine loaded them (no secret is in them: users are environment
/// variable names), the keys the API may change, and the revision to send as `If-Match`.
pub fn read_settings(dir: &Path) -> Result<Json, WriteFailure> {
    let revision = config_revision(dir);
    let node = load_node(dir).map_err(|e| WriteFailure::new(409, e.to_string()))?;
    let defaults = serde_json::to_value(OpcUaServerCfg::default()).unwrap_or(Json::Null);
    Ok(json!({
        "revision": revision,
        "file": NODE_FILE,
        "settings": serde_json::to_value(&node.opcua_server).unwrap_or(Json::Null),
        "defaults": defaults,
        "editable": LIMIT_KEYS,
    }))
}

impl ConfigWriter {
    /// `PUT /opcua-server/limits`: set some limits (the body is an object of whole numbers, only [`LIMIT_KEYS`]).
    pub fn put_opcua_limits(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        body: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let Some(obj) = body.as_object().filter(|o| !o.is_empty()) else {
            return Err(WriteFailure::invalid("the body must be an object of limits", &["body"]));
        };
        for (k, v) in obj {
            if !LIMIT_KEYS.contains(&k.as_str()) {
                return Err(WriteFailure::invalid(
                    format!(
                        "{k}: not a limit the API changes; the security settings stay in {NODE_FILE} (limits: {})",
                        LIMIT_KEYS.join(", ")
                    ),
                    &["body", k],
                ));
            }
            if v.as_i64().is_none() {
                return Err(WriteFailure::invalid(format!("{k}: must be a whole number"), &["body", k]));
            }
        }
        let _g = lock(&self.lock);
        let current = config_revision(&self.dir);
        check_if_match(if_match, &current)?;
        let on = store::current(&self.dir).ok();
        let old_text = store::node_text(&self.dir).ok();
        let mut doc: Yaml = match old_text.as_deref().filter(|t| !t.trim().is_empty()) {
            Some(t) => serde_yaml_ng::from_str(t).map_err(|e| {
                WriteFailure::new(409, format!("{NODE_FILE} is not valid YAML ({e}); fix it by hand first"))
            })?,
            None => Yaml::Mapping(Mapping::new()),
        };
        if doc.is_null() {
            doc = Yaml::Mapping(Mapping::new());
        }
        let Some(root) = doc.as_mapping_mut() else {
            return Err(WriteFailure::new(409, format!("{NODE_FILE} is not a mapping; fix it by hand first")));
        };
        let section = root.entry(Yaml::from("opcua_server")).or_insert_with(|| Yaml::Mapping(Mapping::new()));
        if section.is_null() {
            *section = Yaml::Mapping(Mapping::new());
        }
        let Some(section) = section.as_mapping_mut() else {
            let why = format!("{NODE_FILE}: opcua_server is not a mapping; fix it by hand first");
            return Err(WriteFailure::new(409, why));
        };
        let mut changes = Vec::new();
        for (k, v) in obj {
            let new = v.as_i64().unwrap_or_default();
            let old = section.get(k.as_str()).and_then(Yaml::as_i64);
            if old != Some(new) {
                changes.push(json!({"path": format!("opcua_server.{k}"), "old": old, "new": new}));
            }
            section.insert(Yaml::from(k.as_str()), Yaml::from(new));
        }
        let new_text = serde_yaml_ng::to_string(&doc).map_err(|e| WriteFailure::new(500, e.to_string()))?;
        // the settings as the engine would load them
        node_from_text(&new_text).map_err(|e| WriteFailure::new(422, e.to_string()))?;
        let mut done = Outcome {
            action: "opcua_server.limits.update".into(),
            target: "opcua_server".into(),
            revision: current,
            files: Vec::new(),
            changes,
            warnings: Vec::new(),
            data: Json::Null,
            comments_lost: Vec::new(),
            references_updated: Vec::new(),
            dry_run: false,
        };
        if done.changes.is_empty() {
            return Ok(done);
        }
        let note = Note { actor, action: &done.action, target: &done.target };
        let saved = store::save(&self.dir, vec![Document::Node(&new_text)], on.as_ref(), &note)?;
        done.revision = config_revision(&self.dir);
        done.files.push(NODE_FILE.into());
        done.warnings.push("applies at the next reload (POST /api/v1/reload)".into());
        if old_text.as_deref().is_some_and(has_comments) {
            done.comments_lost.push(NODE_FILE.into());
        }
        let detail = (!done.comments_lost.is_empty()).then(|| json!({"comments_lost": done.comments_lost}));
        record(audit, actor, &done.audit_entry(detail), || {
            let _ = saved.undo();
        })?;
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("opentag-opcua-edit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn actor() -> Actor {
        Actor { who: "t".into(), role: "admin".into(), via: "api".into() }
    }

    #[test]
    fn limits_are_written_into_the_opcua_block_validated_and_audited() {
        let d = dir("put");
        fs::write(
            d.join("node.yaml"),
            "# my node\ninstance: edge-1\nopcua_server:\n  enabled: true\n  anonymous: true\n",
        )
        .unwrap();
        let w = ConfigWriter::new(&d);
        let audit = AuditLog::new(Some(d.join("audit.jsonl")));
        let rev = config_revision(&d);
        // no If-Match, a security key, a non-number and an invalid value are all refused and write nothing
        assert!(w.put_opcua_limits(&audit, &actor(), &json!({"max_sessions": 5}), None).is_err());
        let e = w.put_opcua_limits(&audit, &actor(), &json!({"anonymous": false}), Some(&rev)).unwrap_err();
        assert_eq!(e.status, 422, "{}", e.message);
        assert!(e.message.contains("anonymous"));
        assert_eq!(
            w.put_opcua_limits(&audit, &actor(), &json!({"max_sessions": "x"}), Some(&rev)).unwrap_err().status,
            422
        );
        let e = w.put_opcua_limits(&audit, &actor(), &json!({"max_queue_size": 1000}), Some(&rev)).unwrap_err();
        assert!(e.message.contains("max_queue_size"), "{}", e.message);
        assert_eq!(config_revision(&d), rev);
        // a good one
        let o = w
            .put_opcua_limits(&audit, &actor(), &json!({"max_sessions": 5, "max_queue_size": 10}), Some(&rev))
            .unwrap();
        assert_eq!(o.files, ["node.yaml"]);
        assert_eq!(o.comments_lost, ["node.yaml"], "the rewrite loses the comment and says so");
        let cfg = load_node(&d).unwrap();
        assert_eq!((cfg.opcua_server.max_sessions, cfg.opcua_server.max_queue_size), (5, 10));
        assert!(cfg.opcua_server.anonymous && cfg.instance == "edge-1", "the rest is untouched");
        assert_eq!(store::versions(&d, None, 9).unwrap().len(), 2, "the one before can be had back");
        // the same values again change nothing
        let again = w.put_opcua_limits(&audit, &actor(), &json!({"max_sessions": 5}), Some(&o.revision)).unwrap();
        assert!(again.files.is_empty());
        let read = read_settings(&d).unwrap();
        assert_eq!(read["settings"]["max_sessions"], 5);
        assert_eq!(read["defaults"]["max_sessions"], 100);
        let _ = fs::remove_dir_all(&d);
    }
}
