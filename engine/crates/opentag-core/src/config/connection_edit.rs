//! The connections of the streams through the API: `connections` of `node.yaml`, and their secrets in `opentag.ui.env`.
//!
//! An edit writes that block of the file and no other line ([`node_text`]), after the directory was loaded with it in place.
//! A secret comes in a body as plain text and is never given back: it goes into `opentag.ui.env` under a name of the web
//! UI's own, and `node.yaml` gets the name. What a body may ask for is in [`draft`]. The two files and the audit entry are
//! one change: when one of them cannot be written, all of them stay as they were.
//!
//! A typed secret always gets a name that nothing has (D-746). The engine reads the two files at any reload and at a start
//! after a power loss, so between the two writes too: the settings on disk are then the old ones, and under the old name the
//! new secret would go to the old server.

mod draft;

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Map, Value as Json};

use self::draft::{variable, Draft, Typed, SECRETS, VARIABLES};
use super::audit::{Actor, AuditLog};
use super::change::{record, Applied, Asked};
use super::config_revision;
use super::list_edit::stored;
use super::loader::{load_with_node, node_from_text, NODE_FILE};
use super::models::PollerConfig;
use super::node_text;
use super::store::{self, Document, Note, StoreError};
use super::streams::{is_slug, ConnectionCfg, StreamSpec};
use super::ui_env::{self, UiEnv, UI_ENV_FILE};
use super::writer::check_if_match;
use super::writes::{ConfigWriter, Outcome, WriteFailure};
use crate::secrets;
use crate::sync::lock;

const KEY: &str = "connections";
const PATH: &str = "/api/v1/connections";

// ------------------------------------------------------------------------------------------------------ reads

/// The node's connections: name, type, address and the streams that use each, and the folders a `file` connection can be
/// given.
pub fn read_connections(dir: &Path) -> Result<Json, WriteFailure> {
    let revision = config_revision(dir);
    let node = Node::read(dir)?.settings;
    let users = Users::read(dir)?;
    let line = |(name, c): (&String, &ConnectionCfg)| {
        let used_by = users.of(name);
        json!({"name": name, "type": c.kind(), "address": c.address(), "used_by": used_by})
    };
    let items: Vec<Json> = node.connections.iter().map(line).collect();
    Ok(json!({"revision": revision, "connections": items, "file_dirs": node.streams.file_dirs}))
}

/// One connection with its settings; `None` when there is none of that name. Of a secret it says only whether it is set and
/// who keeps it, `ui` or `environment`.
pub fn read_connection(dir: &Path, name: &str) -> Result<Option<Json>, WriteFailure> {
    let revision = config_revision(dir);
    let node = Node::read(dir)?.settings;
    let Some(connection) = node.connections.get(name) else { return Ok(None) };
    let mut out = described(name, connection, &ui_env::stored(dir).unwrap_or_default());
    out["revision"] = json!(revision);
    out["used_by"] = json!(Users::read(dir)?.of(name));
    out["file_dirs"] = json!(node.streams.file_dirs);
    Ok(Some(out))
}

/// `{name, type, settings, secrets: {password: {set, kept_by}}}`.
fn described(name: &str, connection: &ConnectionCfg, stored: &BTreeMap<String, String>) -> Json {
    let kept_by = |variable: &str| {
        let in_file = stored.get(variable).is_some_and(|value| !value.is_empty());
        secrets::of_environment(variable).map(|_| "environment").or(in_file.then_some("ui"))
    };
    let secret = |(field, variable): (&str, Option<&str>)| {
        let kept_by = variable.and_then(kept_by);
        (field.to_string(), json!({"set": kept_by.is_some(), "kept_by": kept_by}))
    };
    let secrets: Map<String, Json> = connection.secrets().into_iter().map(secret).collect();
    json!({"name": name, "type": connection.kind(), "settings": open_settings(connection), "secrets": secrets})
}

/// The settings with the defaults filled in and without the names of variables.
fn open_settings(connection: &ConnectionCfg) -> Json {
    let mut settings = json!(connection);
    for secret in SECRETS {
        settings.as_object_mut().expect("a connection is an object").shift_remove(&format!("{secret}_env"));
    }
    settings
}

/// A connection to try, saved or not: `POST /api/v1/connections/_test`.
pub struct Trial {
    pub connection: ConnectionCfg,
    /// The value of each variable the connection names, as far as it has one.
    pub secrets: BTreeMap<String, String>,
}

/// The settings of a body, checked as those of an edit. Where it names a saved connection, the secrets it leaves out are
/// those of that one.
pub fn read_trial(dir: &Path, body: &Json) -> Result<Trial, WriteFailure> {
    let body = object(body)?;
    let name = match body.get("name") {
        None | Some(Json::Null) => "test",
        Some(name) => slug(name)?,
    };
    let node = Node::read(dir)?.settings;
    let saved = node.connections.get(name).filter(|_| body.contains_key("name"));
    let draft = Draft::of(name, body, saved, &node.streams.file_dirs, &|secret| variable(name, secret))?;
    let stored = ui_env::stored(dir).unwrap_or_default();
    let typed: BTreeMap<String, String> = draft.typed.into_iter().map(|typed| (typed.variable, typed.value)).collect();
    let value = |name: &str| {
        let kept = || secrets::of_environment(name).or_else(|| stored.get(name).cloned());
        Some((name.to_string(), typed.get(name).cloned().or_else(kept)?))
    };
    let secrets = draft.connection.variables().into_iter().filter_map(value).collect();
    Ok(Trial { connection: draft.connection, secrets })
}

/// `node.yaml` as it is.
struct Node {
    text: String,
    settings: PollerConfig,
}

impl Node {
    fn read(dir: &Path) -> Result<Self, WriteFailure> {
        let by_hand = |why: String| WriteFailure::new(409, format!("{why}; fix it by hand first"));
        let text = match store::node_text(dir) {
            Err(StoreError::NotFound) => String::new(),
            read => read.map_err(|e| by_hand(format!("{NODE_FILE}: cannot read: {e}")))?,
        };
        let settings = node_from_text(&text).map_err(|e| by_hand(e.to_string()))?;
        Ok(Self { text, settings })
    }
}

/// The streams of the project, for who sends over which connection.
struct Users(Vec<StreamSpec>);

impl Users {
    fn read(dir: &Path) -> Result<Self, WriteFailure> {
        stored::<StreamSpec>(dir).map(Self)
    }

    fn of(&self, connection: &str) -> Vec<&str> {
        self.0.iter().filter(|stream| stream.sink.connection() == connection).map(|stream| stream.id.as_str()).collect()
    }
}

fn object(body: &Json) -> Result<&Map<String, Json>, WriteFailure> {
    body.as_object().ok_or_else(|| WriteFailure::invalid("the body must be a connection object", &["body"]))
}

fn slug(name: &Json) -> Result<&str, WriteFailure> {
    name.as_str()
        .filter(|name| is_slug(name, 40))
        .ok_or_else(|| WriteFailure::invalid("name: must be a slug of 1 to 40 characters [a-z0-9-]", &["body", "name"]))
}

// ------------------------------------------------------------------------------------------------------ changes

/// What an edit makes of the connection it is about.
enum To<'a> {
    Body(&'a Map<String, Json>),
    Nothing,
}

impl ConfigWriter {
    /// Add a connection. 409 when its name is taken.
    pub fn create_connection(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        body: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let body = object(body)?;
        let name = slug(body.get("name").unwrap_or(&Json::Null))?;
        let asked = Asked { audit, actor, action: "connection.create", target: name, if_match };
        self.change_connection(&asked, To::Body(body), |node| match node.connections.contains_key(name) {
            true => Err(WriteFailure::new(409, format!("a connection {name:?} exists; PUT {PATH}/{name} changes it"))),
            false => Ok(()),
        })
    }

    /// Replace the settings of a connection. A secret that the body leaves out is kept. 404 when there is none.
    pub fn replace_connection(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        name: &str,
        body: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let body = object(body)?;
        if let Some(other) = body.get("name").filter(|other| other.as_str() != Some(name)) {
            let what = format!("name: the body names {other} but the path names {name:?}; a name never changes");
            return Err(WriteFailure::invalid(what, &["body", "name"]));
        }
        let asked = Asked { audit, actor, action: "connection.update", target: name, if_match };
        self.change_connection(&asked, To::Body(body), |node| exists(node, name))
    }

    /// Delete a connection and the secrets that the web UI keeps for it. 404 when there is none, 409 while a stream uses it.
    pub fn delete_connection(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        name: &str,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let asked = Asked { audit, actor, action: "connection.delete", target: name, if_match };
        self.change_connection(&asked, To::Nothing, |node| {
            exists(node, name)?;
            let users = Users::read(&self.dir)?;
            let users = users.of(name);
            if users.is_empty() {
                return Ok(());
            }
            let message = format!("the connection {name:?} is used by {}; nothing was changed", streams_text(&users));
            let error = |id: &&str| {
                json!({"loc": ["streams", id, "sink", "connection"], "msg": "sends over it", "type": "in_use"})
            };
            Err(WriteFailure { status: 409, message, errors: users.iter().map(error).collect() })
        })
    }

    /// One change of one connection, under the rules of every change. `allowed` says whether there is something to change.
    fn change_connection(
        &self,
        asked: &Asked<'_>,
        to: To<'_>,
        allowed: impl FnOnce(&PollerConfig) -> Result<(), WriteFailure>,
    ) -> Result<Outcome, WriteFailure> {
        let _g = lock(&self.lock);
        let revision = config_revision(&self.dir);
        check_if_match(asked.if_match, &revision)?;
        let name = asked.target;
        let on = store::current(&self.dir).ok();
        let Node { text: old_text, settings: node } = Node::read(&self.dir)?;
        allowed(&node)?;
        let before = node.connections.get(name);
        let mut env =
            UiEnv::read(&self.dir).map_err(|e| WriteFailure::new(500, format!("cannot read {UI_ENV_FILE}: {e}")))?;
        let in_use = InUse { stored: env.all(), node: json!(node) };
        let draft = match to {
            To::Body(body) => {
                Some(Draft::of(name, body, before, &node.streams.file_dirs, &|secret| in_use.free(name, secret))?)
            }
            To::Nothing => None,
        };
        let after = draft.as_ref().map(|draft| &draft.connection);

        let by_hand = |why: String| WriteFailure::new(409, why);
        let mut block = node_text::block(&old_text, KEY).map_err(by_hand)?;
        match &draft {
            Some(draft) => drop(block.insert(name.into(), Json::Object(draft.settings.clone()))),
            None => drop(block.shift_remove(name)),
        }
        let new_text = if before == after {
            old_text.clone() // it says the same, in the words of whoever wrote it
        } else {
            node_text::with_block(&old_text, KEY, &block).map_err(by_hand)?
        };
        // the directory as the engine would load it
        let loaded = load_with_node(&self.dir, &new_text).map_err(|e| {
            if load_with_node(&self.dir, &old_text).is_err() {
                return by_hand(format!("the configuration does not load; fix it by hand first: {e}"));
            }
            let kinds = (before.map(ConnectionCfg::kind), after.map(ConnectionCfg::kind));
            let loc: &[&str] = if before.is_some() && kinds.0 != kinds.1 { &["body", "type"] } else { &["body"] };
            WriteFailure::invalid(e.to_string(), loc)
        })?;

        let typed = draft.as_ref().map_or(&[][..], |draft| &draft.typed);
        for Typed { secret, variable, value } in typed {
            let refused = |why: String| WriteFailure::invalid(format!("{secret}: {why}"), &["body", secret]);
            env.set(variable, value).map_err(refused)?;
        }
        let mut done = Outcome {
            action: asked.action.into(),
            target: name.into(),
            revision,
            files: Vec::new(),
            changes: changes(name, before, after, typed),
            warnings: Vec::new(),
            data: Json::Null,
            comments_lost: Vec::new(),
            references_updated: Vec::new(),
            dry_run: false,
        };
        done.data = after.map_or(Json::Null, |after| described(name, after, &env.all()));
        if new_text == old_text {
            return Ok(done); // a typed secret has a new name, so there is none
        }
        let node = json!(loaded.poller);
        let unused: Vec<String> =
            env.all().into_keys().filter(|name| name.starts_with(VARIABLES) && !names(&node, name)).collect();
        if !typed.is_empty() {
            env.write().map_err(|e| WriteFailure::new(500, format!("cannot write {UI_ENV_FILE}: {e}")))?;
        }
        if !typed.is_empty() || !unused.is_empty() {
            done.files.push(UI_ENV_FILE.into());
        }
        let undo_env = || {
            if !typed.is_empty() {
                env.undo();
            }
        };
        let note = Note { actor: asked.actor, action: asked.action, target: name };
        let saved =
            store::save(&self.dir, vec![Document::Node(&new_text)], on.as_ref(), &note).inspect_err(|_| undo_env())?;
        done.files.push(NODE_FILE.into());
        if node_text::has_comments_in(&old_text, KEY) {
            done.comments_lost.push(NODE_FILE.into());
        }
        done.revision = config_revision(&self.dir);
        done.warnings.push("applies at the next reload (POST /api/v1/reload)".into());
        let detail = (!done.comments_lost.is_empty()).then(|| json!({"comments_lost": done.comments_lost}));
        record(asked.audit, asked.actor, &done.audit_entry(detail), || {
            let _ = saved.undo();
            undo_env();
        })?;
        // last, when nothing can bring the old settings back any more
        if !unused.is_empty() {
            unused.iter().for_each(|name| env.remove(name));
            if let Err(e) = env.write() {
                done.warnings
                    .push(format!("the secrets that no connection uses any more are still in {UI_ENV_FILE}: {e}"));
            }
        }
        Ok(done)
    }
}

/// `applied` with a new connection `name` in the node's settings, saved and audited as one change with it. The
/// connection is one the engine made of settings the node has (a copy of the MQTT output): it may name a variable, which a
/// body cannot.
pub(super) fn and_connection(
    dir: &Path,
    applied: Applied,
    name: &str,
    connection: &ConnectionCfg,
) -> Result<Applied, WriteFailure> {
    let by_hand = |why: String| WriteFailure::new(409, why);
    let Node { text, settings } = Node::read(dir)?;
    if settings.connections.contains_key(name) {
        return Err(by_hand(format!("a connection {name:?} exists")));
    }
    let mut block = node_text::block(&text, KEY).map_err(by_hand)?;
    block.insert(name.into(), json!(connection));
    let node = node_text::with_block(&text, KEY, &block).map_err(by_hand)?;
    Ok(Applied {
        node: Some(node),
        node_change: json!({"path": format!("{KEY}.{name}"), "old": null, "new": open_settings(connection)}),
        comments_lost: node_text::has_comments_in(&text, KEY),
        ..applied
    })
}

/// Where the name of a variable can be taken: in `opentag.ui.env` and in `node.yaml`, both as they are.
struct InUse {
    stored: BTreeMap<String, String>,
    node: Json,
}

impl InUse {
    /// A name for the `secret` of the connection `name` that nothing has, neither the environment nor the running engine.
    fn free(&self, name: &str, secret: &str) -> String {
        let first = variable(name, secret);
        let taken =
            |name: &str| self.stored.contains_key(name) || names(&self.node, name) || secrets::value(name).is_some();
        let mut free = first.clone();
        let mut number = 1;
        while taken(&free) {
            number += 1;
            free = format!("{first}_{number}");
        }
        free
    }
}

fn exists(node: &PollerConfig, name: &str) -> Result<(), WriteFailure> {
    match node.connections.contains_key(name) {
        true => Ok(()),
        false => Err(WriteFailure::new(404, format!("no connection {name:?}"))),
    }
}

fn streams_text(ids: &[&str]) -> String {
    format!("the stream{} {}", if ids.len() == 1 { "" } else { "s" }, ids.join(", "))
}

/// Is one of the texts in `value` this one?
fn names(value: &Json, text: &str) -> bool {
    match value {
        Json::String(s) => s == text,
        Json::Array(items) => items.iter().any(|item| names(item, text)),
        Json::Object(fields) => fields.values().any(|field| names(field, text)),
        _ => false,
    }
}

/// The change for the answer and the audit log. Of a secret they say only that it is another one.
fn changes(name: &str, before: Option<&ConnectionCfg>, after: Option<&ConnectionCfg>, typed: &[Typed]) -> Vec<Json> {
    let mut changes = Vec::new();
    let settings = |connection: Option<&ConnectionCfg>| connection.map_or(Json::Null, open_settings);
    let (old, new) = (settings(before), settings(after));
    if old != new {
        changes.push(json!({"path": format!("{KEY}.{name}"), "old": old, "new": new}));
    }
    let has = |connection: Option<&ConnectionCfg>, secret: &str| {
        connection.is_some_and(|c| c.secrets().into_iter().any(|(field, name)| field == secret && name.is_some()))
    };
    for secret in SECRETS {
        let is_typed = typed.iter().any(|typed| typed.secret == secret);
        let (had, has) = (has(before, secret), has(after, secret));
        if is_typed || had != has {
            let word = |set: bool, word: &str| if set { json!(word) } else { Json::Null };
            let new = if had { "changed" } else { "set" };
            changes.push(
                json!({"path": format!("{KEY}.{name}.{secret}"), "old": word(had, "set"), "new": word(has, new)}),
            );
        }
    }
    changes
}
