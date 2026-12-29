//! The lists of `project.json` whose entries the API edits as a whole: streams, derived tags, alarm definitions, log
//! groups.
//!
//! A list is an `impl` of [`ListItem`] for the type of its entries. Reading it, the rules of a body, create, replace,
//! patch and delete are the same for all of them and come with it, under the rules of every change
//! ([`change`](super::change)); so do its routes (`routes::lists` in `opentag-api`). An entry can never carry a write
//! grant: no model of a list has a field for one.

use std::path::Path;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value as Json};

use super::audit::{Actor, AuditLog};
use super::cache;
use super::change::{refused_in, About, Applied, Asked};
use super::config_revision;
use super::loader::{from_json, is_v2, LoadedConfig, PROJECT_FILE};
use super::project_doc::{list_mut, merge_patch};
use super::writes::{ConfigWriter, Outcome, WriteFailure};

/// The type of the entries of a list of `project.json`.
pub trait ListItem: Serialize + DeserializeOwned {
    /// The key of the list in `project.json`.
    const KEY: &'static str;
    /// The key of the list in the answer of the API.
    const ANSWER: &'static str = Self::KEY;
    /// Where the API has the list.
    const PATH: &'static str;
    /// What the audit log calls an entry: `stream` in `stream.create`.
    const AUDIT: &'static str;
    /// What a message calls an entry: `derived tag`.
    const NOUN: &'static str;

    fn id(&self) -> &str;

    /// The rules that need only this entry. `at` is what the message calls it (`streams[0]`).
    fn validate(&self, at: &str) -> Result<(), String>;

    /// What is wrong with the entry `id` in the project it was put into, beyond what stops the project from loading.
    fn problem_in(_project: &LoadedConfig, _id: &str) -> Option<String> {
        None
    }

    /// What stands in the way of deleting the entry at `at`.
    fn needed_by(_list: &[Json], _at: usize) -> Option<String> {
        None
    }
}

fn article(noun: &str) -> &'static str {
    if noun.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    }
}

// ------------------------------------------------------------------------------------------------------ reads

/// The entries of the project in `dir`; none where there is no project.
pub fn stored<T: ListItem>(dir: &Path) -> Result<Vec<T>, WriteFailure> {
    if !is_v2(dir) {
        return Ok(Vec::new());
    }
    let project = cache::project_sections(dir)?;
    let Some(list) = project.get(T::KEY) else { return Ok(Vec::new()) };
    from_json(list.clone())
        .map_err(|e| WriteFailure::new(409, format!("{PROJECT_FILE}: {}: {e}; fix it by hand first", T::KEY)))
}

/// The list as the API answers it, the defaults of every entry filled in (what the UI edits):
/// `{revision, supported, total, <list>}`. `supported` is false where there is no project to edit.
pub fn read_list<T: ListItem>(dir: &Path) -> Result<Json, WriteFailure> {
    let revision = config_revision(dir);
    let list: Vec<Json> =
        stored::<T>(dir)?.iter().map(|item| serde_json::to_value(item).unwrap_or(Json::Null)).collect();
    Ok(json!({"revision": revision, "supported": is_v2(dir), "total": list.len(), T::ANSWER: list}))
}

/// One entry with the revision it was read at, `None` when there is no such id.
pub fn read_one<T: ListItem>(dir: &Path, id: &str) -> Result<Option<(String, T)>, WriteFailure> {
    let revision = config_revision(dir);
    Ok(stored::<T>(dir)?.into_iter().find(|item| item.id() == id).map(|item| (revision, item)))
}

/// What the merge patch `patch` makes of an entry: `null` gives a field its default back.
pub fn patched<T: ListItem>(item: &T, patch: &Json) -> Json {
    let mut merged = serde_json::to_value(item).unwrap_or(Json::Null);
    merge_patch(&mut merged, patch);
    merged
}

// ------------------------------------------------------------------------------------------------------ changes

/// A body as a validated entry. The id of the path is the entry's; a body may leave it out, not contradict it.
fn parse<T: ListItem>(body: &Json, path_id: Option<&str>) -> Result<T, WriteFailure> {
    let mut body = body.clone();
    let Some(obj) = body.as_object_mut() else {
        let what = format!("the body must be {} {} object", article(T::NOUN), T::NOUN);
        return Err(WriteFailure::invalid(what, &["body"]));
    };
    if let Some(id) = path_id {
        same_id(obj.get("id"), id, "body")?;
        obj.insert("id".into(), json!(id));
    }
    let item: T = from_json(body).map_err(|e| {
        let field = e.split(':').next().unwrap_or("");
        let loc: Vec<&str> = std::iter::once("body").chain(field.split('.').filter(|p| !p.is_empty())).collect();
        WriteFailure::invalid(e.clone(), &loc)
    })?;
    item.validate(&format!("{}[0]", T::KEY)).map_err(|e| refused_in(T::KEY, e, item.id()))?;
    Ok(item)
}

fn same_id(named: Option<&Json>, id: &str, by: &str) -> Result<(), WriteFailure> {
    match named {
        Some(other) if other.as_str() != Some(id) => {
            Err(WriteFailure::invalid(format!("id: the {by} names {other} but the path names {id:?}"), &["body", "id"]))
        }
        _ => Ok(()),
    }
}

fn position(list: &[Json], id: &str) -> Option<usize> {
    list.iter().position(|item| item.get("id").and_then(Json::as_str) == Some(id))
}

/// Where the entry `id` is; 404 when there is none.
fn find<T: ListItem>(list: &[Json], id: &str) -> Result<usize, WriteFailure> {
    position(list, id).ok_or_else(|| WriteFailure::new(404, format!("no {} {id:?}", T::NOUN)))
}

fn to_json<T: ListItem>(item: &T) -> Result<Json, WriteFailure> {
    serde_json::to_value(item).map_err(|e| WriteFailure::new(500, e.to_string()))
}

impl ConfigWriter {
    /// Add an entry. 409 when its id is taken.
    pub fn create_item<T: ListItem>(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        body: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        self.create_item_and::<T>(audit, actor, body, if_match, Ok)
    }

    /// The same for an entry that needs a change of the node's settings: `also` puts it into what is saved.
    pub(super) fn create_item_and<T: ListItem>(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        body: &Json,
        if_match: Option<&str>,
        also: impl Fn(Applied) -> Result<Applied, WriteFailure>,
    ) -> Result<Outcome, WriteFailure> {
        let new = parse::<T>(body, None)?;
        self.change_list::<T>(audit, actor, "create", new.id(), if_match, |list| {
            let id = new.id();
            if position(list, id).is_some() {
                let what = format!("{} {} {id:?} exists", article(T::NOUN), T::NOUN);
                return Err(WriteFailure::new(409, format!("{what}; PUT {}/{id} replaces it", T::PATH)));
            }
            let new = to_json(&new)?;
            list.push(new.clone());
            also(Applied::added(new))
        })
    }

    /// Replace an entry, in its place in the list. 404 when there is none.
    pub fn replace_item<T: ListItem>(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        body: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let new = to_json(&parse::<T>(body, Some(id))?)?;
        self.change_list::<T>(audit, actor, "update", id, if_match, |list| {
            let at = find::<T>(list, id)?;
            Ok(Applied::changed(std::mem::replace(&mut list[at], new.clone()), new.clone()))
        })
    }

    /// Change some fields of an entry: a JSON merge patch (RFC 7386) of it as the API shows it, defaults included.
    pub fn patch_item<T: ListItem>(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        patch: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        if !patch.is_object() {
            return Err(WriteFailure::invalid("the body must be a merge patch object", &["body"]));
        }
        same_id(patch.get("id"), id, "patch")?;
        self.change_list::<T>(audit, actor, "update", id, if_match, |list| {
            let at = find::<T>(list, id)?;
            // an entry that does not parse is patched as it stands: the patch may be what repairs it
            let merged = match from_json::<T>(list[at].clone()) {
                Ok(item) => patched(&item, patch),
                Err(_) => {
                    let mut raw = list[at].clone();
                    merge_patch(&mut raw, patch);
                    raw
                }
            };
            let new = to_json(&parse::<T>(&merged, Some(id))?)?;
            Ok(Applied::changed(std::mem::replace(&mut list[at], new.clone()), new))
        })
    }

    /// Delete an entry. 404 when there is none, 409 while another needs it.
    pub fn delete_item<T: ListItem>(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        self.change_list::<T>(audit, actor, "delete", id, if_match, |list| {
            let at = find::<T>(list, id)?;
            if let Some(why) = T::needed_by(list, at) {
                return Err(WriteFailure::new(409, why));
            }
            Ok(Applied::removed(list.remove(at)))
        })
    }

    /// One change to the list of `T`; the list leaves the file with its last entry.
    fn change_list<T: ListItem>(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        verb: &str,
        id: &str,
        if_match: Option<&str>,
        edit: impl Fn(&mut Vec<Json>) -> Result<Applied, WriteFailure>,
    ) -> Result<Outcome, WriteFailure> {
        let action = format!("{}.{verb}", T::AUDIT);
        self.change(
            &Asked { audit, actor, action: &action, target: id, if_match },
            About::Anything,
            format!("{}[{id}]", T::KEY),
            |doc| {
                let list = list_mut(doc, T::KEY);
                let applied = edit(list)?;
                if list.is_empty() {
                    doc.as_object_mut().expect("a project is an object").shift_remove(T::KEY);
                }
                Ok(applied)
            },
            |doc| {
                let project = self.load_with(doc, T::KEY, id)?;
                match T::problem_in(&project, id) {
                    Some(why) => Err(refused_in(T::KEY, why, id)),
                    None => Ok(project),
                }
            },
        )
    }
}
