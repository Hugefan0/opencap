//! How a change to `project.json` is made, whatever it changes: the `If-Match` revision (428 / 412), one lock, the edit of
//! the document, the whole directory loaded with the new project in place, an atomic write that keeps
//! `project.json.bak`, an audit entry. A step that fails leaves the files as they were, and a change that cannot be
//! audited is not made.
//!
//! What is changed is in the `*_edit` modules: each gives its edit of the document to [`ConfigWriter::change_devices`]
//! or, for one of the lists of the project, implements [`ListItem`](super::list_edit::ListItem).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value as Json};

use super::audit::{Actor, AuditLog, Change};
use super::config_revision;
use super::loader::{self, from_json, LoadedConfig, NODE_FILE, PROJECT_FILE};
use super::models::DevicesFile;
use super::project_doc;
use super::reader::without_nulls;
use super::writer::{check_if_match, write_files};
use super::writes::{ConfigWriter, Outcome, WriteFailure};
use crate::sync::lock;

/// Who asks for a change, what the audit log calls it, and the revision it was made against.
pub(super) struct Asked<'a> {
    pub(super) audit: &'a AuditLog,
    pub(super) actor: &'a Actor,
    pub(super) action: &'a str,
    pub(super) target: &'a str,
    pub(super) if_match: Option<&'a str>,
}

/// What an edit did to the document.
pub(super) struct Applied {
    pub(super) before: Json,
    pub(super) after: Json,
    /// The `data` of the answer.
    pub(super) data: Json,
    pub(super) warnings: Vec<String>,
    /// What a rename rewrote elsewhere in the project: `{kind, id, field, from, to}` (the answer's
    /// `references_updated`, and a second change of the audit entry).
    pub(super) references_updated: Vec<Json>,
}

impl Applied {
    /// `before` is now `after`, which is the answer too.
    pub(super) fn changed(before: Json, after: Json) -> Self {
        Self { before, data: after.clone(), after, warnings: Vec::new(), references_updated: Vec::new() }
    }

    /// There is something new.
    pub(super) fn added(after: Json) -> Self {
        Self::changed(Json::Null, after)
    }

    /// `before` is gone.
    pub(super) fn removed(before: Json) -> Self {
        Self::changed(before, Json::Null)
    }
}

impl ConfigWriter {
    /// A change to the channels, devices and tags, and to what names them in the rest of the project. No write grant
    /// comes, changes or goes with it (RFC 0002 section 14.2).
    pub(super) fn change_devices(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        action: &str,
        target: &str,
        if_match: Option<&str>,
        edit: impl FnOnce(&mut Json) -> Result<Applied, WriteFailure>,
    ) -> Result<Outcome, WriteFailure> {
        self.change(
            &Asked { audit, actor, action, target, if_match },
            String::new(),
            |doc| {
                let grants = Grants::of(doc);
                let applied = edit(doc)?;
                grants.check_unchanged(doc)?;
                through_the_model(doc)?;
                Ok(applied)
            },
            |text| self.load_with(text, "channels", ""),
        )
    }

    /// One change: `edit` makes it in the document, `load` says whether the engine would start with the new text. `place`
    /// is where the change is, for the audit entry.
    pub(super) fn change(
        &self,
        asked: &Asked<'_>,
        place: String,
        edit: impl FnOnce(&mut Json) -> Result<Applied, WriteFailure>,
        load: impl FnOnce(&str) -> Result<LoadedConfig, WriteFailure>,
    ) -> Result<Outcome, WriteFailure> {
        let _g = lock(&self.lock);
        let current = config_revision(&self.dir);
        check_if_match(asked.if_match, &current)?;
        let (old_text, mut doc) = project_doc::read(&self.dir)?;
        let Applied { before, after, data, warnings: notes, references_updated } = edit(&mut doc)?;
        let new_text = project_doc::text(doc);
        let mut warnings = load(&new_text)?.warnings;
        warnings.extend(notes);
        let mut done = Outcome {
            action: asked.action.into(),
            target: asked.target.into(),
            revision: current,
            files: Vec::new(),
            changes: Vec::new(),
            warnings,
            data,
            comments_lost: Vec::new(),
            references_updated,
        };
        if new_text == old_text {
            return Ok(done);
        }
        write_files(&self.dir, &[(PROJECT_FILE, &new_text)])?;
        done.revision = config_revision(&self.dir);
        done.files.push(PROJECT_FILE.into());
        done.changes.push(json!({"path": place, "old": before, "new": after}));
        if !done.references_updated.is_empty() {
            done.changes.push(json!({"path": "references", "old": Json::Null, "new": done.references_updated}));
        }
        record(asked.audit, asked.actor, &done.audit_entry(None), || {
            let _ = write_files(&self.dir, &[(PROJECT_FILE, &old_text)]);
        })?;
        Ok(done)
    }

    /// The directory as the engine would load it with `project` as the text of its `project.json`; 422 when it would
    /// not, with the place in the entry `id` of the list `key` that the message names.
    pub(super) fn load_with(&self, project: &str, key: &str, id: &str) -> Result<LoadedConfig, WriteFailure> {
        // the person at the API needs what is wrong, not where the node keeps its files
        let node = self.dir.join(NODE_FILE).display().to_string();
        loader::load_with(&self.dir, project).map_err(|e| refused_in(key, e.to_string().replace(&node, NODE_FILE), id))
    }
}

/// Write the audit entry of a change whose files are written already. A change that cannot be audited is not made: `undo`
/// puts the files back, and the answer is 503.
pub(super) fn record(audit: &AuditLog, actor: &Actor, entry: &Change, undo: impl FnOnce()) -> Result<(), WriteFailure> {
    audit.record(actor, entry).map(drop).map_err(|e| {
        undo();
        WriteFailure::new(503, format!("the audit log cannot be written, so the change was not made: {e}"))
    })
}

/// The channels as the model writes them; a device or a tag the model refuses is a 422 that names the field.
pub(super) fn through_the_model(doc: &mut Json) -> Result<(), WriteFailure> {
    let devices = json!({
        "version": 1,
        "channels": doc.get_mut("channels").map(Json::take).unwrap_or_else(|| json!([])),
        "excluded": doc.get("excluded").cloned().unwrap_or_else(|| json!([])),
    });
    let model: DevicesFile = from_json(devices).map_err(|e| WriteFailure::invalid(e, &[PROJECT_FILE]))?;
    let mut dumped = serde_json::to_value(&model).map_err(|e| WriteFailure::new(500, e.to_string()))?;
    doc["channels"] = without_nulls(dumped["channels"].take());
    Ok(())
}

/// The write grants of a project: device id → its `writes`, `device id#tag` → the tag's `write`.
///
/// RFC 0002 §14.2: an edit of something else adds, changes or drops no grant. What does is [`grant_edit`](super::grant_edit).
/// Deleting a device, tag or channel takes its grants with it.
struct Grants(BTreeMap<String, Json>);

impl Grants {
    fn of(doc: &Json) -> Self {
        let mut grants = BTreeMap::new();
        each_thing(doc, |id, tag, grant| {
            if !grant.is_null() {
                grants.insert(thing_name(id, tag), grant.clone());
            }
        });
        Self(grants)
    }

    fn check_unchanged(&self, new: &Json) -> Result<(), WriteFailure> {
        let after = Self::of(new).0;
        if let Some((key, _)) = after.iter().find(|(key, grant)| self.0.get(*key) != Some(grant)) {
            return Err(WriteFailure::invalid(
                format!(
                    "{key}: this change cannot add or change a write grant; use the route of the grant (/writes of a device, /write-grants of a tag)"
                ),
                &["body"],
            ));
        }
        // a grant that is gone goes with its device or tag; one of those that is still there lost it
        let gone: BTreeSet<&String> = self.0.keys().filter(|key| !after.contains_key(*key)).collect();
        let mut stripped = None;
        if !gone.is_empty() {
            each_thing(new, |id, tag, _| {
                let name = thing_name(id, tag);
                if stripped.is_none() && gone.contains(&name) {
                    stripped = Some(name);
                }
            });
        }
        match stripped {
            Some(key) => Err(WriteFailure::invalid(
                format!("{key}: this change cannot remove a write grant; use the route of the grant (/writes of a device, /write-grants of a tag)"),
                &["body"],
            )),
            None => Ok(()),
        }
    }
}

fn thing_name(device: &str, tag: Option<&str>) -> String {
    tag.map_or_else(|| device.to_string(), |tag| format!("{device}#{tag}"))
}

/// Every device (no tag) and tag of the project, with its grant (`null` where it has none).
fn each_thing(doc: &Json, mut f: impl FnMut(&str, Option<&str>, &Json)) {
    let devices = doc["channels"].as_array().into_iter().flatten().flat_map(|c| c["devices"].as_array());
    for dev in devices.flatten() {
        let id = dev["id"].as_str().unwrap_or_default();
        f(id, None, &dev["writes"]);
        for tag in dev["tags"].as_array().into_iter().flatten() {
            f(id, Some(tag["name"].as_str().unwrap_or_default()), &tag["write"]);
        }
    }
}

/// A 422 whose `loc` is the place in the entry `id` of the list `key` that a load message names.
pub(super) fn refused_in(key: &str, message: String, id: &str) -> WriteFailure {
    let loc = loc_in(key, &message, id);
    WriteFailure { status: 422, errors: vec![json!({"loc": loc, "msg": message, "type": "value_error"})], message }
}

/// `streams[1] (id).select.include[0]: msg` -> `["streams", "id", "select", "include", 0]`. Without an id (a change of the
/// channels, where a message names the device in its text) it is the list alone.
fn loc_in(key: &str, message: &str, id: &str) -> Vec<Json> {
    let mut loc = vec![json!(key)];
    if !id.is_empty() {
        loc.push(json!(id));
    }
    let Some(start) = message.find(&format!("{key}[")) else { return loc };
    let rest = &message[start..];
    let Some(close) = rest.find(')') else { return loc };
    let path = rest[close + 1..].split(':').next().unwrap_or("");
    let mut word = String::new();
    let flush = |word: &mut String, loc: &mut Vec<Json>| {
        if !word.is_empty() {
            loc.push(json!(std::mem::take(word)));
        }
    };
    let mut chars = path.chars();
    while let Some(c) = chars.next() {
        match c {
            '.' => flush(&mut word, &mut loc),
            '[' => {
                flush(&mut word, &mut loc);
                // a number, or a name (that may have dots of its own)
                let index: String = chars.by_ref().take_while(|c| *c != ']').collect();
                loc.push(index.parse::<u64>().map(|n| json!(n)).unwrap_or_else(|_| json!(index)));
            }
            c => word.push(c),
        }
    }
    flush(&mut word, &mut loc);
    loc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_load_message_says_where_in_the_entry_it_is() {
        let loc = |m: &str| Json::Array(loc_in("streams", m, "s1"));
        assert_eq!(
            loc("streams[0] (s1).select.include[2]: is empty"),
            json!(["streams", "s1", "select", "include", 2])
        );
        assert_eq!(
            loc("project.json: streams[3] (s1).sink.connection: no connection named \"x\" in node.yaml (known: a)"),
            json!(["streams", "s1", "sink", "connection"])
        );
        assert_eq!(
            loc("streams[0] (s1).trigger.triggers[1].every_ms: 10 ms is below the floor"),
            json!(["streams", "s1", "trigger", "triggers", 1, "every_ms"])
        );
        assert_eq!(loc("something else"), json!(["streams", "s1"]));
        assert_eq!(
            Json::Array(loc_in("derived", "derived[0] (d1).inputs.x: unknown tag", "d1")),
            json!(["derived", "d1", "inputs", "x"])
        );
        assert_eq!(
            Json::Array(loc_in("log_groups", "log_groups[0] (g).columns[Pump.Speed].name: is empty", "g")),
            json!(["log_groups", "g", "columns", "Pump.Speed", "name"])
        );
    }
}
