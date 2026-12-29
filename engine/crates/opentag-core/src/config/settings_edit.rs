//! The settings of the node, changed through the API or on the command line (ADR-0024): one by one, or as the text they are written in.
//!
//! Whoever may do that over the network is not somebody who can log on to the computer, so some settings change on the command line only
//! ([`Locked`]): where the accounts and the audit log are, the names of the variables that secrets are in, the files and folders the
//! engine works with, and where a secret that is set is sent to. The `writes` block takes the permission `writes.switch`.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value as Json};

use super::audit::Actor;
use super::change::{record, Asked};
use super::config_revision;
use super::diff::Differences;
use super::grants::ManageGrants;
use super::loader::{load_with_node, node_from_text, NODE_FILE};
use super::models::PollerConfig;
use super::node_text;
use super::store::{self, Document, Note, StoreError};
use super::writer::check_if_match;
use super::writes::{ConfigWriter, Outcome, WriteFailure};
use super::{Permission, Permissions};
use crate::secrets;
use crate::sync::lock;

const SCHEMA: &str = include_str!("../../../../../schema/node.schema.json");

/// What somebody may do to the configuration.
#[derive(Debug, Clone, Copy)]
pub struct Rights {
    pub may: Permissions,
    /// On the computer of the engine: nothing is locked.
    pub is_local: bool,
}

impl Rights {
    pub const COMMAND_LINE: Self = Self { may: Permissions::ALL, is_local: true };

    pub(super) fn need(self, permission: Permission, what: &str) -> Result<(), WriteFailure> {
        if self.may.has(permission) {
            return Ok(());
        }
        Err(WriteFailure::new(403, format!("{what} needs the permission {}", permission.as_str())))
    }
}

/// Why a setting does not change with the others over the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locked {
    Accounts,
    /// The connections have a page and routes of their own, which take care of their secrets.
    Connection,
    Destination,
    Secret,
    File,
    /// Of a server that a secret goes to.
    Address,
    /// PLC writes are turned on with the password once more ([`ConfigWriter::switch_writes_on`]).
    Password,
    /// The node leaves its write grants to the command line, so nobody takes that back over the API.
    Grants,
}

impl Locked {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accounts => "accounts",
            Self::Connection => "connection",
            Self::Destination => "destination",
            Self::Secret => "secret",
            Self::File => "file",
            Self::Address => "address",
            Self::Password => "password",
            Self::Grants => "grants",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Accounts => "it says who can sign in, what they may write, or where that is recorded",
            Self::Connection => "a connection is changed with /api/v1/connections",
            Self::Destination => "it says where the data logger writes, and with which secrets",
            Self::Secret => "it names a secret of the computer",
            Self::File => "it names a file or a folder of the computer",
            Self::Address => "a secret that is set would go to another server",
            Self::Password => "PLC writes are turned on with /api/v1/writes/on and the password",
            Self::Grants => "the write grants of this node are left to the command line",
        }
    }
}

const ACCOUNTS: [&str; 5] = ["tokens", "token_env", "users_file", "manage_users", "audit_log"];
const FILES: [&str; 11] = [
    "ca_file",
    "certificate",
    "dir",
    "file_dirs",
    "outbox",
    "outbox_dir",
    "path",
    "pki_dir",
    "private_key",
    "state_file",
    "trusted_certs_dir",
];
/// Where `mqtt` sends its password, and whether it does.
const MQTT_ADDRESS: [&str; 4] = ["host", "port", "tls", "username"];

/// Why the setting at `path` is locked, with the settings as they are `now`.
fn locked(path: &str, now: &PollerConfig) -> Option<Locked> {
    let mut parts = path.split('.');
    let (block, second) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    let last = path.rsplit('.').find(|part| part.parse::<usize>().is_err()).unwrap_or_default();
    let mqtt_has_a_secret = || now.mqtt.password_env.as_deref().is_some_and(|name| secrets::value(name).is_some());
    match (block, second) {
        ("api", second) if ACCOUNTS.contains(&second) => Some(Locked::Accounts),
        ("opcua_server", "x509_write_roles") => Some(Locked::Accounts),
        ("opcua_server", _) if last == "write_role" => Some(Locked::Accounts),
        ("connections", _) => Some(Locked::Connection),
        ("logger", "destinations") => Some(Locked::Destination),
        _ if last.ends_with("_env") => Some(Locked::Secret),
        _ if FILES.contains(&last) => Some(Locked::File),
        ("mqtt", second) if MQTT_ADDRESS.contains(&second) && mqtt_has_a_secret() => Some(Locked::Address),
        ("writes", "enabled") if !now.writes.enabled => Some(Locked::Password),
        ("writes", "manage_grants") if now.writes.manage_grants == ManageGrants::File => Some(Locked::Grants),
        _ => None,
    }
}

/// Every value of `settings` by its path.
fn leaves(path: String, value: &Json, out: &mut BTreeMap<String, Json>) {
    let below = |key: &str| if path.is_empty() { key.to_string() } else { format!("{path}.{key}") };
    match value {
        Json::Object(map) if !map.is_empty() => map.iter().for_each(|(key, value)| leaves(below(key), value, out)),
        Json::Array(list) if !list.is_empty() => {
            list.iter().enumerate().for_each(|(i, value)| leaves(below(&i.to_string()), value, out));
        }
        value => drop(out.insert(path, value.clone())),
    }
}

/// The settings that are different and locked.
pub(super) fn locked_changes(before: &PollerConfig, after: &PollerConfig) -> Vec<(String, Locked)> {
    let (mut old, mut new) = (BTreeMap::new(), BTreeMap::new());
    leaves(String::new(), &json!(before), &mut old);
    leaves(String::new(), &json!(after), &mut new);
    let differs = |path: &&String| old.get(*path).unwrap_or(&Json::Null) != new.get(*path).unwrap_or(&Json::Null);
    let mut paths: Vec<&String> = old.keys().chain(new.keys()).filter(differs).collect();
    paths.sort();
    paths.dedup();
    paths.into_iter().filter_map(|path| Some((path.clone(), locked(path, before)?))).collect()
}

fn settings_of(text: &str) -> Result<Json, WriteFailure> {
    node_text::settings(text).map(Json::Object).map_err(|e| WriteFailure::invalid(e, &["body"]))
}

fn model(text: &str) -> Result<PollerConfig, WriteFailure> {
    node_from_text(text).map_err(|e| WriteFailure::invalid(e.to_string(), &["body"]))
}

// ------------------------------------------------------------------------------------------------ reading

fn node_text_now(dir: &std::path::Path) -> Result<String, WriteFailure> {
    match store::node_text(dir) {
        Err(StoreError::NotFound) => Ok(String::new()),
        text => Ok(text?),
    }
}

/// The settings as they are written, and every setting there is: `{path, title, about, kind, choices, default, value, locked}`. The
/// value is `null` where the default is in force.
pub fn read_settings(dir: &std::path::Path) -> Result<Json, WriteFailure> {
    let revision = config_revision(dir);
    let text = node_text_now(dir)?;
    // settings that do not load can still be read, to be put right
    let settings = settings_of(&text).unwrap_or_else(|_| json!({}));
    let problem = node_from_text(&text).err().map(|e| e.to_string());
    let now = node_from_text(&text).unwrap_or_default();
    let schema: Json = serde_json::from_str(SCHEMA).map_err(|e| WriteFailure::new(500, e.to_string()))?;
    let mut fields = Vec::new();
    fields_of(&schema, &schema, "", &settings, &now, &mut fields);
    Ok(json!({"revision": revision, "text": text, "problem": problem, "settings": fields}))
}

fn resolved<'a>(schema: &'a Json, node: &'a Json) -> &'a Json {
    let target = node["$ref"].as_str().and_then(|r| r.strip_prefix("#/$defs/"));
    target.map_or(node, |name| &schema["$defs"][name])
}

fn fields_of(schema: &Json, node: &Json, path: &str, value: &Json, now: &PollerConfig, out: &mut Vec<Json>) {
    for (key, field) in node["properties"].as_object().into_iter().flatten() {
        let path = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
        let value = &value[key];
        let target = resolved(schema, field);
        if target["properties"].is_object() {
            fields_of(schema, target, &path, value, now, out);
            continue;
        }
        // `X or null` is an X that can be left out
        let either = field["anyOf"].as_array().into_iter().flatten().find(|one| one["type"] != "null");
        let one = resolved(schema, either.unwrap_or(target));
        let about = field["description"].as_str().or_else(|| one["description"].as_str());
        let items = resolved(schema, &one["items"])["type"].as_str();
        let kind = match (one["type"].as_str(), items) {
            (Some("array"), Some(items @ ("string" | "integer"))) => format!("list of {items}"),
            (Some(plain @ ("string" | "integer" | "number" | "boolean")), _) => plain.into(),
            _ => "other".into(), // a table or a map: in the text
        };
        out.push(json!({
            "path": path, "title": field["title"], "about": about, "kind": kind, "choices": one["enum"], "least": one["minimum"],
            "most": one["maximum"], "default": field["default"], "value": value,
            "locked": locked(&path, now).map(Locked::as_str),
        }));
    }
}

// ------------------------------------------------------------------------------------------------ changing

/// A value as somebody types it on the command line: YAML.
pub fn value_of(text: &str) -> Result<Json, String> {
    serde_yaml_ng::from_str(text).map_err(|e| format!("{text:?} is not YAML: {e}"))
}

/// What the settings are to be.
#[derive(Clone)]
pub enum NewSettings<'a> {
    Text(&'a str),
    /// The values by their paths; `null` goes back to the default.
    Values(&'a Map<String, Json>),
}

const SWITCH_ON: &str = "writes.switch_on";

impl ConfigWriter {
    pub fn change_settings(
        &self,
        audit: &super::audit::AuditLog,
        actor: &Actor,
        rights: Rights,
        new: &NewSettings<'_>,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        rights.need(Permission::NodeSettings, "a change of the settings of the node")?;
        self.save_settings(
            &Asked { audit, actor, action: "node.settings.update", target: NODE_FILE, if_match },
            rights,
            |_| Ok(new.clone()),
        )
    }

    /// Turn PLC writes on for the node. Which tags can be written, and by whom, is for their grants to say. Where the settings leave out
    /// who may ask and where grants are made, both get the API. Over the API the caller has asked for the password once more.
    pub fn switch_writes_on(
        &self,
        audit: &super::audit::AuditLog,
        actor: &Actor,
        rights: Rights,
    ) -> Result<Outcome, WriteFailure> {
        rights.need(Permission::SwitchWrites, "turning PLC writes on")?;
        // whoever turns them on has not looked at the rest of the configuration, so no revision is asked for
        let revision = config_revision(&self.dir);
        let asked = Asked { audit, actor, action: SWITCH_ON, target: "node", if_match: Some(&revision) };
        let mut on = Map::new();
        self.save_settings(&asked, rights, |now| {
            on.insert("writes.enabled".into(), json!(true));
            if now["writes"]["interfaces"].as_array().is_none_or(Vec::is_empty) {
                on.insert("writes.interfaces".into(), json!(["rest"]));
            }
            if now["writes"]["manage_grants"].is_null() {
                on.insert("writes.manage_grants".into(), json!("api"));
            }
            Ok(NewSettings::Values(&on))
        })
    }

    fn save_settings<'a>(
        &self,
        asked: &Asked<'_>,
        rights: Rights,
        new: impl FnOnce(&Json) -> Result<NewSettings<'a>, WriteFailure>,
    ) -> Result<Outcome, WriteFailure> {
        let _g = lock(&self.lock);
        let revision = config_revision(&self.dir);
        check_if_match(asked.if_match, &revision)?;
        let on = store::current(&self.dir).ok();
        let old = node_text_now(&self.dir)?;
        let new = new(&settings_of(&old).unwrap_or_else(|_| json!({})))?;
        let (new, lost) = match new {
            NewSettings::Text(text) => (text.to_string(), false),
            NewSettings::Values(values) => with_values(&old, values)?,
        };
        let mut done = Outcome {
            action: asked.action.into(),
            target: asked.target.into(),
            revision,
            files: Vec::new(),
            changes: Vec::new(),
            warnings: Vec::new(),
            data: Json::Null,
            comments_lost: Vec::new(),
            references_updated: Vec::new(),
            dry_run: false,
        };
        if new == old {
            return Ok(done);
        }
        let after = model(&new)?;
        let before = match node_from_text(&old) {
            Ok(before) => before,
            // what does not load cannot be compared, so nobody could say whether something locked is another now
            Err(e) if !rights.is_local => {
                let why =
                    format!("the settings of the node do not load; put them right on the computer of the engine: {e}");
                return Err(WriteFailure::new(409, why));
            }
            Err(_) => PollerConfig::default(),
        };
        may_change(rights, &before, &after, asked.action == SWITCH_ON)?;
        let loaded = load_with_node(&self.dir, &new).map_err(|e| WriteFailure::invalid(e.to_string(), &["body"]))?;
        let found = Differences::between(&settings_of(&old).unwrap_or_else(|_| json!({})), &settings_of(&new)?);
        done.changes = found.list;
        done.warnings = loaded.warnings;
        if lost {
            done.comments_lost.push(NODE_FILE.into());
        }
        let note = Note { actor: asked.actor, action: asked.action, target: asked.target };
        let saved = store::save(&self.dir, vec![Document::Node(&new)], on.as_ref(), &note)?;
        done.revision = config_revision(&self.dir);
        done.files.push(NODE_FILE.into());
        let detail = lost.then(|| json!({"comments_lost": [NODE_FILE]}));
        record(asked.audit, asked.actor, &done.audit_entry(detail), || {
            let _ = saved.undo();
        })?;
        Ok(done)
    }
}

/// 403 for the first setting that somebody with these `rights` cannot change. `with_password`: they typed it once more to turn writes on.
pub(super) fn may_change(
    rights: Rights,
    before: &PollerConfig,
    after: &PollerConfig,
    with_password: bool,
) -> Result<(), WriteFailure> {
    if before.writes != after.writes {
        rights.need(Permission::SwitchWrites, "a change of the writes settings")?;
    }
    if rights.is_local {
        return Ok(());
    }
    let is_locked = |(_, why): &(String, Locked)| !(with_password && *why == Locked::Password);
    match locked_changes(before, after).into_iter().find(is_locked) {
        None => Ok(()),
        Some((path, why)) => {
            let message = match why {
                Locked::Password | Locked::Connection => format!("{path} is not changed here: {}", why.text()),
                _ => format!("{path} changes on the computer of the engine only: {}", why.text()),
            };
            let errors = vec![json!({"loc": ["body", path], "msg": message, "type": "locked"})];
            Err(WriteFailure { status: 403, message, errors })
        }
    }
}

/// `text` with these values, and whether comments are gone. Only the blocks that they are in are written again.
fn with_values(text: &str, values: &Map<String, Json>) -> Result<(String, bool), WriteFailure> {
    let refused = |why: String| WriteFailure::new(409, why);
    let (mut text, mut lost) = (text.to_string(), false);
    for (path, value) in values {
        let wrong = |why: &str| WriteFailure::invalid(format!("{path}: {why}"), &["body", path]);
        let mut keys = path.split('.');
        let top = keys.next().filter(|key| !key.is_empty()).ok_or_else(|| wrong("there is no such setting"))?;
        let keys: Vec<&str> = keys.collect();
        let mut block = node_text::settings(&text).map_err(refused)?.shift_remove(top).unwrap_or(Json::Null);
        set(&mut block, &keys, value).map_err(|()| wrong("there is no such setting"))?;
        let new = node_text::with_value(&text, top, &block).map_err(refused)?;
        lost |= new != text && node_text::has_comments_in(&text, top);
        text = new;
    }
    Ok((text, lost))
}

/// Put `value` at `keys` of `block`. A mapping that is empty then goes too.
fn set(block: &mut Json, keys: &[&str], value: &Json) -> Result<(), ()> {
    let Some((key, rest)) = keys.split_first() else {
        *block = value.clone();
        return Ok(());
    };
    if block.is_null() {
        *block = json!({});
    }
    let map = block.as_object_mut().ok_or(())?;
    let below = map.entry(*key).or_insert(Json::Null);
    set(below, rest, value)?;
    if below.is_null() {
        map.shift_remove(*key);
    }
    if map.is_empty() {
        *block = Json::Null;
    }
    Ok(())
}
