//! Going back to an older version of the configuration, and taking in documents from outside (ADR-0024).
//!
//! What an older version says about PLC writes does not come back unnoticed: when it says something else than what is in force, whoever
//! goes back has to say which of the two is to hold ([`Writes`]). Settings that only the command line changes stay as they are now.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value as Json};

use super::audit::{Actor, AuditLog};
use super::change::{each_thing, record, thing_name, through_the_model};
use super::config_revision;
use super::device_files::DeviceFiles;
use super::diff::Differences;
use super::grants::ManageGrants;
use super::loader::{load_documents, node_from_text, NODE_FILE, PROJECT_FILE};
use super::node_text;
use super::settings_edit::{locked_changes, may_change, Rights};
use super::store::{self, Document, Documents, Note, Version};
use super::writer::check_if_match;
use super::writes::{ConfigWriter, Outcome, WriteFailure};
use super::Permission;
use crate::sync::lock;

/// What holds of the write grants, the write switches of the devices and the `writes` settings after going back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writes {
    AsNow,
    AsThen,
}

/// What a version has that another has not.
pub struct Compared {
    pub project: Differences,
    pub node: Differences,
    /// The devices (`id`) and tags (`id#tag`) that allow other writes, and `writes` for the settings of the node.
    pub writes: Vec<String>,
}

fn node_json(node: Option<&String>) -> Json {
    let settings = node_text::settings(node.map_or("", String::as_str));
    settings.map_or_else(|_| json!({}), Json::Object)
}

pub fn compare(before: &Documents, after: &Documents) -> Compared {
    let none = Json::Null;
    let project = |documents: &Documents| documents.project.clone().unwrap_or(Json::Null);
    let (old, new) = (before.project.as_ref().unwrap_or(&none), after.project.as_ref().unwrap_or(&none));
    Compared {
        project: Differences::between(old, new),
        node: Differences::between(&node_json(before.node.as_ref()), &node_json(after.node.as_ref())),
        writes: other_writes(&project(before), &project(after))
            .into_iter()
            .chain(other_settings(before, after).then(|| "writes".to_string()))
            .collect(),
    }
}

fn other_settings(before: &Documents, after: &Documents) -> bool {
    node_json(before.node.as_ref())["writes"] != node_json(after.node.as_ref())["writes"]
}

/// The devices and tags of `then` that allow other writes there than they do `now`.
fn other_writes(now: &Json, then: &Json) -> BTreeSet<String> {
    let grants = grants_of(now);
    let mut others = BTreeSet::new();
    each_thing(then, |id, tag, grant| {
        let name = thing_name(id, tag);
        if grants.get(&name).unwrap_or(&Json::Null) != grant {
            others.insert(name);
        }
    });
    others
}

fn grants_of(doc: &Json) -> BTreeMap<String, Json> {
    let mut grants = BTreeMap::new();
    each_thing(doc, |id, tag, grant| {
        if !grant.is_null() {
            grants.insert(thing_name(id, tag), grant.clone());
        }
    });
    grants
}

/// `doc` with the write grants and device switches of `now`.
fn with_grants_of(now: &Json, doc: &mut Json) {
    let grants = grants_of(now);
    let put = |thing: &mut Json, key: &str, name: &str| {
        let Some(fields) = thing.as_object_mut() else { return };
        match grants.get(name) {
            Some(grant) => drop(fields.insert(key.into(), grant.clone())),
            None => drop(fields.shift_remove(key)),
        }
    };
    for channel in doc["channels"].as_array_mut().into_iter().flatten() {
        for device in channel["devices"].as_array_mut().into_iter().flatten() {
            let id = device["id"].as_str().unwrap_or_default().to_string();
            put(device, "writes", &id);
            for tag in device["tags"].as_array_mut().into_iter().flatten() {
                let name = thing_name(&id, Some(tag["name"].as_str().unwrap_or_default()));
                put(tag, "write", &name);
            }
        }
    }
}

/// Who asks, and what the audit log and the history call it.
struct Asked<'a> {
    audit: &'a AuditLog,
    actor: &'a Actor,
    rights: Rights,
    action: &'a str,
    target: String,
}

impl ConfigWriter {
    /// Make the documents of the version `id` the ones in force, as a new version. 409 with the places in `errors` when it allows
    /// other writes than now and `writes` does not say which are to hold.
    pub fn restore(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        rights: Rights,
        id: i64,
        writes: Option<Writes>,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let _g = lock(&self.lock);
        let revision = config_revision(&self.dir);
        check_if_match(if_match, &revision)?;
        let on = store::current(&self.dir)?;
        let (_, now) = store::documents(&self.dir, on.id)?;
        let gone = || WriteFailure::new(404, format!("there is no version {id} (any more)"));
        let (_, mut then) = store::documents(&self.dir, id).map_err(|e| match e {
            store::StoreError::NotFound => gone(),
            e => e.into(),
        })?;
        // a version without one of the documents says nothing about it
        then.project = then.project.or_else(|| now.project.clone());
        then.node = then.node.or_else(|| now.node.clone());
        let mut notes = Vec::new();
        let writes_differ = compare(&now, &then).writes;
        match writes {
            None if !writes_differ.is_empty() => {
                let message = format!(
                    "version {id} allows other PLC writes than the configuration in force ({}): say whether they are to be as now or as then",
                    some_of(&writes_differ)
                );
                let entry = |place: &String| json!({"loc": [place], "msg": "allows other writes", "type": "writes"});
                return Err(WriteFailure { status: 409, message, errors: writes_differ.iter().map(entry).collect() });
            }
            Some(Writes::AsNow) => {
                if let (Some(now), Some(then)) = (&now.project, &mut then.project) {
                    with_grants_of(now, then);
                }
                keep_block(&now, &mut then, "writes")?;
            }
            None | Some(Writes::AsThen) => {}
        }
        for block in locked_blocks(rights, &now, &then)? {
            keep_block(&now, &mut then, &block)?;
            notes.push(format!("{block} stays as it is now: it has settings that are not changed this way"));
        }
        let asked = Asked { audit, actor, rights, action: "config.restore", target: format!("version {id}") };
        self.replace(&asked, &on, &now, then, revision, notes)
    }

    /// Take in documents from files (`opentag-engine config import`): those that are `None` stay as they are.
    pub fn import_documents(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        rights: Rights,
        new: Documents,
    ) -> Result<Outcome, WriteFailure> {
        let _g = lock(&self.lock);
        if !store::is_there(&self.dir) {
            store::move_in(&self.dir)?;
        }
        let revision = config_revision(&self.dir);
        let on = store::current(&self.dir)?;
        let (_, now) = store::documents(&self.dir, on.id)?;
        let names = [(PROJECT_FILE, new.project.is_some()), (NODE_FILE, new.node.is_some())];
        let names: Vec<&str> = names.into_iter().filter(|(_, is)| *is).map(|(name, _)| name).collect();
        let then = Documents { project: new.project.or(now.project.clone()), node: new.node.or(now.node.clone()) };
        let asked = Asked { audit, actor, rights, action: "config.import", target: names.join(" and ") };
        self.replace(&asked, &on, &now, then, revision, Vec::new())
    }

    fn replace(
        &self,
        asked: &Asked<'_>,
        on: &Version,
        now: &Documents,
        mut then: Documents,
        revision: String,
        notes: Vec<String>,
    ) -> Result<Outcome, WriteFailure> {
        if let Some(project) = &mut then.project {
            through_the_model(project)?;
        }
        let found = compare(now, &then);
        let node = |documents: &Documents| node_from_text(documents.node.as_deref().unwrap_or_default());
        let after = node(&then).map_err(|e| WriteFailure::invalid(e.to_string(), &["version"]))?;
        let before = match node(now) {
            Ok(before) => before,
            Err(e) if !asked.rights.is_local => {
                return Err(WriteFailure::new(
                    409,
                    format!("the settings in force do not load; put them right on the computer of the engine: {e}"),
                ));
            }
            Err(_) => Default::default(),
        };
        if now.project != then.project {
            asked.rights.need(Permission::EditProject, "a change of the project")?;
            if !asked.rights.is_local {
                let files = DeviceFiles::of(now.project.as_ref().unwrap_or(&Json::Null));
                files.check_all(then.project.as_ref().unwrap_or(&Json::Null))?;
            }
        }
        if now.node != then.node {
            asked.rights.need(Permission::NodeSettings, "a change of the settings of the node")?;
            may_change(asked.rights, &before, &after, false)?;
        }
        if found.writes.iter().any(|place| place != "writes") {
            asked.rights.need(Permission::GrantWrites, "a change of what can be written")?;
            if !asked.rights.is_local && before.writes.manage_grants != ManageGrants::Api {
                let why = "writes.manage_grants leaves the write grants to the command line";
                return Err(WriteFailure::new(403, why));
            }
        }
        let project = then.project.clone().ok_or_else(super::project_doc::no_project)?;
        let loaded = load_documents(&self.dir, &project, then.node.as_deref().unwrap_or_default())
            .map_err(|e| WriteFailure::invalid(e.to_string(), &["version"]))?;
        let mut done = Outcome {
            action: asked.action.into(),
            target: asked.target.clone(),
            revision,
            files: Vec::new(),
            changes: found.project.list.into_iter().chain(found.node.list).collect(),
            warnings: notes.into_iter().chain(loaded.warnings).collect(),
            data: json!({"writes": found.writes, "more_changes": found.project.more + found.node.more}),
            comments_lost: Vec::new(),
            references_updated: Vec::new(),
            dry_run: false,
        };
        let mut documents = Vec::new();
        if now.project != then.project {
            documents.push(Document::Project(project));
            done.files.push(PROJECT_FILE.into());
        }
        if let Some(node) = then.node.as_deref().filter(|_| now.node != then.node) {
            documents.push(Document::Node(node));
            done.files.push(NODE_FILE.into());
        }
        if documents.is_empty() {
            return Ok(done);
        }
        let note = Note { actor: asked.actor, action: asked.action, target: &asked.target };
        let saved = store::save(&self.dir, documents, Some(on), &note)?;
        done.revision = config_revision(&self.dir);
        record(asked.audit, asked.actor, &done.audit_entry(Some(done.data.clone())), || {
            let _ = saved.undo();
        })?;
        Ok(done)
    }
}

fn some_of(places: &[String]) -> String {
    let more = places.len().saturating_sub(5);
    let first = places.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    if more == 0 {
        first
    } else {
        format!("{first} and {more} more")
    }
}

/// The blocks of the settings that stay as they are now. What says who can sign in stays for the command line too.
fn locked_blocks(rights: Rights, now: &Documents, then: &Documents) -> Result<BTreeSet<String>, WriteFailure> {
    let node = |documents: &Documents| {
        node_from_text(documents.node.as_deref().unwrap_or_default())
            .map_err(|e| WriteFailure::invalid(e.to_string(), &["version"]))
    };
    let Ok(before) = node(now) else { return Ok(BTreeSet::new()) };
    let block = |path: String| path.split('.').next().unwrap_or_default().to_string();
    let locked = locked_changes(&before, &node(then)?).into_iter().map(|(path, _)| block(path));
    Ok(locked.filter(|block| !rights.is_local || block == "api").collect())
}

/// The top-level `key` of the settings as it is now.
fn keep_block(now: &Documents, then: &mut Documents, key: &str) -> Result<(), WriteFailure> {
    let value = &node_json(now.node.as_ref())[key];
    let text = then.node.take().unwrap_or_default();
    if node_json(Some(&text))[key] == *value {
        then.node = Some(text);
        return Ok(());
    }
    then.node = Some(node_text::with_value(&text, key, value).map_err(|why| WriteFailure::new(409, why))?);
    Ok(())
}
