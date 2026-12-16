//! What of a project names a tag, and what a rename or a delete of that tag, or of a group of tags, does to it
//! (D-482 for groups, D-512 for a single tag; the module was the middle of `group_edit` before).
//!
//! The things that name a tag by its path `Channel/Device/Tag.Name` are an alarm's `tag`, the inputs of a derived tag,
//! the columns of a wide log group, the `select` lists of streams and log groups (a literal path, a `group:` entry, or
//! a pattern), the tags of the conditions of a log group (its `condition` trigger and its `run` window), and, inside the
//! devices themselves, the interlocks of a write grant. The rule for all of them is the one
//! the group routes always had: **a reference either follows the change or the change is refused with the list, and is
//! never left dangling silently.**
//!
//! * a rename rewrites what names the tag literally (an alarm's `tag`, an input, a column, a literal `select` entry);
//! * what reaches the tag through a pattern is not rewritten: for a group the change is refused when a stream or a log
//!   group would stop selecting a tag (or start selecting one an `exclude` kept out), for a single tag the answer says
//!   it in a warning (the person named that one tag and sees the notice; a group rename can change hundreds of
//!   selections at once and is the only place a slip would go unseen);
//! * a tag with a write grant is never renamed, and a grant that reads the tag in an interlock is never changed: no
//!   route of the API changes a write grant (RFC 0002 section 14.2), and a grant that followed a name would be one
//!   dropped here and added there;
//! * a delete is refused while anything names the tag literally (a pattern that merely reaches it does not refuse);
//!   there is no `force`. The tag's own write grant goes with it, as it always did.
//!
//! The scan is on the project's JSON, so it reads a project the model would refuse as well.

use std::fs;

use serde_json::{json, Map, Value as Json};

use super::audit::{Actor, AuditLog, Change};
use super::config_revision;
use super::groups::{ancestors, is_under};
use super::loader::{from_json, PROJECT_FILE};
use super::models::DevicesFile;
use super::reader::without_nulls;
use super::stream_edit::read_project;
use super::streams::path_pattern_matches;
use super::writer::{check_if_match, write_files};
use super::writes::{check_grants_unchanged, devices_json_text, ConfigWriter, Outcome, WriteFailure};

/// What a change is about: a group of tags (every tag whose name lies below its path), one tag, or a list of tags
/// (a delete of several).
#[derive(Debug, Clone, Copy)]
pub(super) enum Subject<'a> {
    Group(&'a str),
    Tag(&'a str),
    Tags(&'a [String]),
}

impl Subject<'_> {
    /// Is the tag named `name` one the change is about?
    pub(super) fn holds(&self, name: &str) -> bool {
        match self {
            Self::Group(g) => is_under(name, g),
            Self::Tag(t) => name == *t,
            Self::Tags(l) => l.iter().any(|t| t == name),
        }
    }

    /// The new name of the tag `name` after the subject was renamed to `new`.
    fn renamed(&self, name: &str, new: &str) -> String {
        match self {
            Self::Group(old) => format!("{new}{}", &name[old.len()..]),
            _ => new.to_string(),
        }
    }

    /// `the tag group "Pump"`, `the tag "Pump.Speed"`: for the sentence of a refusal.
    fn describe(&self) -> String {
        match self {
            Self::Group(g) => format!("the tag group {g:?}"),
            Self::Tag(t) => format!("the tag {t:?}"),
            Self::Tags(l) => format!("{} tag(s)", l.len()),
        }
    }

    /// A pattern that would stop selecting a tag refuses a group rename and is a notice for a tag's.
    fn refuses_a_changed_selection(&self) -> bool {
        matches!(self, Self::Group(_))
    }

    /// The text a stream's shape is looked at for.
    fn mention(&self, name: &str) -> bool {
        match self {
            Self::Group(g) => name.contains(&format!("{g}.")),
            Self::Tag(t) => name.contains(t),
            Self::Tags(l) => l.iter().any(|t| name.contains(t.as_str())),
        }
    }
}

// ------------------------------------------------------------------------------------------- the device's JSON

pub(super) fn locate(doc: &Json, id: &str) -> Result<(usize, usize), WriteFailure> {
    doc["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .find_map(|(ci, c)| c["devices"].as_array()?.iter().position(|d| d["id"] == json!(id)).map(|di| (ci, di)))
        .ok_or_else(|| WriteFailure::new(404, format!("unknown device {id:?}")))
}

pub(super) fn names(dev: &Json, list: &str, key: &str) -> Vec<String> {
    dev[list].as_array().into_iter().flatten().filter_map(|t| t[key].as_str().map(str::to_string)).collect()
}

// --------------------------------------------------------------------------------------------------- references

const SECTIONS: [(&str, &str); 4] =
    [("alarms", "alarm"), ("derived", "derived tag"), ("streams", "stream"), ("log_groups", "log group")];

fn spec_id(spec: &Json) -> String {
    spec.get("id").and_then(Json::as_str).unwrap_or("?").to_string()
}

fn has_wildcard(s: &str) -> bool {
    s.contains(['*', '?'])
}

/// Does one `select` entry select the tag `tag` of the device `id`? The rules of RFC 0006 section 3 for a configured
/// tag: a path pattern, `group:` over the groups the tag is in, `device:` over the device; an `event:` selects no tag.
pub(super) fn entry_selects(entry: &str, id: &str, tag: &str) -> bool {
    if entry.starts_with("event:") {
        return false;
    }
    if let Some(p) = entry.strip_prefix("device:") {
        return path_pattern_matches(p, id);
    }
    if let Some(p) = entry.strip_prefix("group:") {
        return ancestors(tag).any(|g| path_pattern_matches(p, &format!("{id}/{g}")));
    }
    path_pattern_matches(entry, &format!("{id}/{tag}"))
}

fn selects(include: &[String], exclude: &[String], id: &str, tag: &str) -> bool {
    include.iter().any(|e| entry_selects(e, id, tag)) && !exclude.iter().any(|e| entry_selects(e, id, tag))
}

/// `(is a group: entry, what follows "Channel/Device/")` of an entry that names this device literally.
fn entry_rest<'a>(entry: &'a str, id: &str) -> Option<(bool, &'a str)> {
    if entry.starts_with("event:") || entry.starts_with("device:") || has_wildcard(id) {
        return None;
    }
    let (group, body) = match entry.strip_prefix("group:") {
        Some(b) => (true, b),
        None => (false, entry),
    };
    body.strip_prefix(id)?.strip_prefix('/').map(|rest| (group, rest))
}

/// Does the entry name the subject (a group of the device or something in it, a tag) by its text, not through a
/// wildcard?
pub(super) fn entry_names(entry: &str, id: &str, subject: &Subject) -> bool {
    match (entry_rest(entry, id), subject) {
        (Some((true, rest)), Subject::Group(g)) => rest == *g || is_under(rest, g),
        (Some((false, rest)), _) => subject.holds(rest),
        _ => false,
    }
}

/// The entry after the subject was renamed to `new`, when its text names it.
pub(super) fn entry_renamed(entry: &str, id: &str, subject: &Subject, new: &str) -> Option<String> {
    let old = match subject {
        Subject::Group(g) | Subject::Tag(g) => *g,
        Subject::Tags(_) => return None,
    };
    if has_wildcard(old) || !entry_names(entry, id, subject) {
        return None;
    }
    let (_, rest) = entry_rest(entry, id)?;
    let head = &entry[..entry.len() - rest.len()];
    Some(format!("{head}{new}{}", &rest[old.len()..]))
}

/// Where a log group names tags in its conditions: the `condition` trigger's `when` and the `run` window's `start` and
/// `stop`, each `{tag, ...}` or `{and|or: [{tag, ...}, {tag, ...}]}`.
const CONDITIONS: [(&str, &str); 3] =
    [("trigger.when", "/trigger/when"), ("run.start", "/run/start"), ("run.stop", "/run/stop")];

/// Every term of the conditions of a log group (JSON): the field of its tag (`trigger.when.and[1].tag`) and the term.
fn visit_condition_terms(spec: &mut Json, mut f: impl FnMut(&str, &mut Json)) {
    for (field, pointer) in CONDITIONS {
        let Some(cond) = spec.pointer_mut(pointer) else { continue };
        if cond.get("tag").is_some() {
            f(&format!("{field}.tag"), cond);
        }
        for word in ["and", "or"] {
            if let Some(list) = cond.get_mut(word).and_then(Json::as_array_mut) {
                for (i, term) in list.iter_mut().enumerate() {
                    f(&format!("{field}.{word}[{i}].tag"), term);
                }
            }
        }
    }
}

/// The tags of the conditions of a log group (JSON), with their fields.
fn condition_tags(spec: &Json) -> Vec<(String, String)> {
    let mut copy = spec.clone();
    let mut out = Vec::new();
    visit_condition_terms(&mut copy, |field, term| {
        if let Some(t) = term["tag"].as_str() {
            out.push((field.to_string(), t.to_string()));
        }
    });
    out
}

fn strings(v: &Json) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|s| s.as_str().map(str::to_string)).collect()
}

fn reference(key: &str, id: &str, field: &str, msg: String, kind: &str) -> Json {
    json!({"loc": [key, id, field], "msg": msg, "type": kind})
}

/// The texts of a stream's shape (a template, a jq program, a script source) are not parsed: a tag named in one is
/// found by eye. A text that mentions the subject is reported, never changed.
pub(super) fn shape_mentions(doc: &Json, subject: &Subject, warnings: &mut Vec<String>) {
    for s in doc["streams"].as_array().into_iter().flatten() {
        let shape = &s["shape"];
        let hit = ["template", "program", "source"]
            .iter()
            .any(|k| shape.get(*k).and_then(Json::as_str).is_some_and(|t| subject.mention(t)));
        if hit {
            let what = match subject {
                Subject::Group(g) => format!("{:?}", format!("{g}.")),
                Subject::Tag(t) => format!("{t:?}"),
                Subject::Tags(_) => "a deleted tag's name".to_string(),
            };
            warnings.push(format!(
                "stream {}: the text of its shape mentions {what}; it was not changed, check that it still names the tags it means",
                spec_id(s)
            ));
        }
    }
}

/// The write grants of the device, on tags outside the subject, whose interlocks read a tag of it: a grant is out of
/// the API's reach, so each stands in the way of a rename and of a delete.
pub(super) fn interlock_readers(doc: &Json, id: &str, subject: &Subject, verb: &str) -> Vec<Json> {
    let mut out = Vec::new();
    let Ok((ci, di)) = locate(doc, id) else { return out };
    for t in doc["channels"][ci]["devices"][di]["tags"].as_array().into_iter().flatten() {
        let name = t["name"].as_str().unwrap_or_default();
        if subject.holds(name) {
            continue;
        }
        for text in t["write"]["interlocks"].as_array().into_iter().flatten().filter_map(Json::as_str) {
            for term in super::grants::parse_interlock(text).unwrap_or_default() {
                if subject.holds(term.tag) {
                    out.push(reference(
                        "tags",
                        name,
                        "write.interlocks",
                        format!(
                            "the write grant of tag {name:?} reads {:?} in an interlock, and no route of the API changes a write grant: {verb} it in project.json on the node",
                            term.tag
                        ),
                        "write_grant",
                    ));
                }
            }
        }
    }
    out
}

pub(super) struct Followed {
    pub(super) updated: Vec<Json>,
    pub(super) warnings: Vec<String>,
}

/// Make the rest of the project follow the rename of the subject (a group, or one tag) of the device `id` to `new`.
/// On success `doc` has the new names everywhere; otherwise the answer is the 409 with everything that stands in the
/// way, and `doc` must be thrown away. The tags themselves are renamed by the caller.
pub(super) fn follow_rename(doc: &mut Json, id: &str, subject: &Subject, new: &str) -> Result<Followed, WriteFailure> {
    if matches!(subject, Subject::Tags(_)) {
        return Err(WriteFailure::new(500, "a list of tags is not renamed"));
    }
    let tags: Vec<String> = match locate(doc, id) {
        Ok((ci, di)) => names(&doc["channels"][ci]["devices"][di], "tags", "name")
            .into_iter()
            .filter(|t| subject.holds(t))
            .collect(),
        Err(_) => Vec::new(),
    };
    let mut blocked: Vec<Json> = Vec::new();
    let mut updated: Vec<Json> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let renamed = |name: &str| subject.renamed(name, new);
    // write grants: out of the API's reach (RFC 0002 section 14.2)
    if let Ok((ci, di)) = locate(doc, id) {
        for t in doc["channels"][ci]["devices"][di]["tags"].as_array().into_iter().flatten() {
            let name = t["name"].as_str().unwrap_or_default();
            if subject.holds(name) && t.get("write").is_some_and(|w| !w.is_null()) {
                blocked.push(reference(
                    "tags",
                    name,
                    "write",
                    format!("tag {name:?} has a write grant, and no route of the API moves a write grant: rename it in project.json on the node"),
                    "write_grant",
                ));
            }
        }
    }
    blocked.extend(interlock_readers(doc, id, subject, "rename"));
    // exact paths `Channel/Device/Tag`
    let moved = |path: &str| -> Option<String> {
        let rest = path.strip_prefix(id)?.strip_prefix('/')?;
        subject.holds(rest).then(|| format!("{id}/{}", renamed(rest)))
    };
    let mut note = |kind: &str, spec: &str, field: String, from: &str, to: &str| {
        updated.push(json!({"kind": kind, "id": spec, "field": field, "from": from, "to": to}));
    };
    for (key, label) in SECTIONS {
        let Some(list) = doc.get_mut(key).and_then(Json::as_array_mut) else { continue };
        for spec in list {
            let sid = spec_id(spec);
            if key == "alarms" {
                if let Some((from, to)) = spec["tag"].as_str().and_then(|t| moved(t).map(|n| (t.to_string(), n))) {
                    note(label, &sid, "tag".into(), &from, &to);
                    spec["tag"] = json!(to);
                }
            }
            if let Some(inputs) = spec.get_mut("inputs").and_then(Json::as_object_mut) {
                for (name, v) in inputs.iter_mut() {
                    if let Some((from, to)) = v.as_str().and_then(|t| moved(t).map(|n| (t.to_string(), n))) {
                        note(label, &sid, format!("inputs.{name}"), &from, &to);
                        *v = json!(to);
                    }
                }
            }
            if key == "log_groups" {
                visit_condition_terms(spec, |field, term| {
                    if let Some((from, to)) = term["tag"].as_str().and_then(|t| moved(t).map(|n| (t.to_string(), n))) {
                        note(label, &sid, field.to_string(), &from, &to);
                        term["tag"] = json!(to);
                    }
                });
            }
            if let Some(columns) = spec.get_mut("columns").and_then(Json::as_object_mut) {
                let keys: Vec<String> = columns.keys().cloned().collect();
                let mut out = Map::new();
                for k in keys {
                    let v = columns.remove(&k).unwrap_or(Json::Null);
                    match moved(&k) {
                        Some(to) => {
                            note(label, &sid, format!("columns.{k}"), &k, &to);
                            out.insert(to, v);
                        }
                        None => {
                            out.insert(k, v);
                        }
                    }
                }
                *columns = out;
            }
            if spec.get("select").is_some_and(Json::is_object) {
                let (inc, exc) = (strings(&spec["select"]["include"]), strings(&spec["select"]["exclude"]));
                let rewrite = |list: &[String]| -> Vec<String> {
                    list.iter().map(|e| entry_renamed(e, id, subject, new).unwrap_or_else(|| e.clone())).collect()
                };
                let (inc2, exc2) = (rewrite(&inc), rewrite(&exc));
                // What the selection may not do by itself: drop a tag it sends now, or start sending one an `exclude`
                // kept out. A wildcard that does not follow the new name is not guessed at: a group rename is refused,
                // a single tag's rename says so. A tag that an `include` pattern newly reaches is what a pattern is
                // for, as when a tag is created there: the answer says so.
                let (mut lost, mut unexcluded, mut gained): (Vec<&String>, Vec<&String>, Vec<&String>) =
                    Default::default();
                for t in &tags {
                    let now = renamed(t);
                    match (selects(&inc, &exc, id, t), selects(&inc2, &exc2, id, &now)) {
                        (true, false) => lost.push(t),
                        (false, true) if exc.iter().any(|e| entry_selects(e, id, t)) => unexcluded.push(t),
                        (false, true) => gained.push(t),
                        _ => {}
                    }
                }
                if !lost.is_empty() || !unexcluded.is_empty() {
                    if subject.refuses_a_changed_selection() {
                        let part = |n: &[&String], what: &str| {
                            if n.is_empty() {
                                String::new()
                            } else {
                                format!(" would {what} {} tag(s) of the group (for example {:?})", n.len(), n[0])
                            }
                        };
                        blocked.push(reference(
                            key,
                            &sid,
                            "select",
                            format!(
                                "{label} {sid}{}{}{}: its select reaches them through a pattern that does not follow the new name; change the select first",
                                part(&lost, "stop selecting"),
                                if !lost.is_empty() && !unexcluded.is_empty() { " and" } else { "" },
                                part(&unexcluded, "no longer exclude"),
                            ),
                            "selection",
                        ));
                        continue;
                    }
                    if !lost.is_empty() {
                        warnings.push(format!(
                            "{label} {sid} no longer selects the tag: its select reaches {:?} through a pattern that does not match the new name {new:?}",
                            lost[0]
                        ));
                    }
                    if !unexcluded.is_empty() {
                        warnings.push(format!(
                            "{label} {sid} now selects the tag {new:?}: an exclude pattern that kept {:?} out does not match the new name",
                            unexcluded[0]
                        ));
                    }
                }
                if !gained.is_empty() {
                    let what = if matches!(subject, Subject::Group(_)) {
                        format!("{} tag(s) of the group (for example {:?})", gained.len(), renamed(gained[0]))
                    } else {
                        format!("the tag {new:?}")
                    };
                    warnings.push(format!(
                        "{label} {sid} now also selects {what}: a pattern of its select reaches the new name"
                    ));
                }
                for (field, before, after) in [("include", &inc, &inc2), ("exclude", &exc, &exc2)] {
                    if before == after {
                        continue;
                    }
                    for (i, (from, to)) in before.iter().zip(after).enumerate().filter(|(_, (a, b))| a != b) {
                        note(label, &sid, format!("select.{field}[{i}]"), from, to);
                    }
                    spec["select"][field] = json!(after);
                }
            }
        }
    }
    shape_mentions(doc, subject, &mut warnings);
    if !blocked.is_empty() {
        return Err(WriteFailure {
            status: 409,
            message: format!(
                "{} of {id} cannot be renamed: {} thing(s) of the project stand in the way; nothing was changed",
                subject.describe(),
                blocked.len()
            ),
            errors: blocked,
        });
    }
    Ok(Followed { updated, warnings })
}

/// What of the project names the subject (a group or a tag in it, a tag, some tags) of the device `id`: each is a
/// reason not to delete it.
pub(super) fn named_by(doc: &Json, id: &str, subject: &Subject) -> Vec<Json> {
    let mut out = Vec::new();
    let exact = |path: &str| path.strip_prefix(id).and_then(|r| r.strip_prefix('/')).is_some_and(|r| subject.holds(r));
    for (key, label) in SECTIONS {
        for spec in doc[key].as_array().into_iter().flatten() {
            let sid = spec_id(spec);
            let mut hit = |field: String, value: &str| {
                out.push(reference(key, &sid, &field, format!("{label} {sid} names {value:?} ({field})"), "reference"));
            };
            if key == "alarms" {
                if let Some(t) = spec["tag"].as_str().filter(|t| exact(t)) {
                    hit("tag".into(), t);
                }
            }
            for (name, v) in spec.get("inputs").and_then(Json::as_object).into_iter().flatten() {
                if let Some(t) = v.as_str().filter(|t| exact(t)) {
                    hit(format!("inputs.{name}"), t);
                }
            }
            if key == "log_groups" {
                for (field, t) in condition_tags(spec) {
                    if exact(&t) {
                        hit(field, &t);
                    }
                }
            }
            for k in spec.get("columns").and_then(Json::as_object).into_iter().flat_map(|c| c.keys()) {
                if exact(k) {
                    hit(format!("columns.{k}"), k);
                }
            }
            for field in ["include", "exclude"] {
                for (i, e) in strings(&spec["select"][field]).iter().enumerate() {
                    if entry_names(e, id, subject) {
                        hit(format!("select.{field}[{i}]"), e);
                    }
                }
            }
        }
    }
    out
}

/// The 409 for a delete: everything that names the subject, interlocks of write grants included, or `None`.
pub(super) fn delete_blockers(doc: &Json, id: &str, subject: &Subject) -> Option<WriteFailure> {
    let mut blocked = interlock_readers(doc, id, subject, "change");
    blocked.extend(named_by(doc, id, subject));
    if blocked.is_empty() {
        return None;
    }
    Some(WriteFailure {
        status: 409,
        message: format!(
            "{} of {id} cannot be deleted: {} thing(s) of the project name {}; nothing was changed",
            subject.describe(),
            blocked.len(),
            if matches!(subject, Subject::Group(_)) { "it or its tags" } else { "it" }
        ),
        errors: blocked,
    })
}

/// What of the project stands in the way of a change that drops tags in bulk (D-515): the delete of a device, the
/// delete of a channel, a replacement of a device whose body leaves tags out. `dropped` is, per device id, the names
/// of the tags the change removes; `doc` is the project as the change leaves it. The rule is the single tag's
/// (`delete_blockers`): anything that names a dropped tag literally refuses the change, with the list. `survives` says
/// whether the device stays (a replacement), because then an interlock of a tag that stays is one more reader; when
/// the whole device goes, its grants and their interlocks go with it and a tag read by another dropped tag is no
/// reference (the same as `delete_tags` with the tags that read each other in the list).
pub(super) fn drop_blockers(
    doc: &Json,
    dropped: &[(String, Vec<String>)],
    survives: bool,
    lead: &str,
) -> Option<WriteFailure> {
    let mut blocked = Vec::new();
    for (id, tags) in dropped.iter().filter(|(_, t)| !t.is_empty()) {
        let subject = Subject::Tags(tags);
        if survives {
            blocked.extend(interlock_readers(doc, id, &subject, "change"));
        }
        blocked.extend(named_by(doc, id, &subject));
    }
    if blocked.is_empty() {
        return None;
    }
    Some(WriteFailure {
        status: 409,
        message: format!("{lead}: {} thing(s) of the project name its tags; nothing was changed", blocked.len()),
        errors: blocked,
    })
}

/// The refusal of `drop_blockers`, or the warnings of a change that goes ahead: a stream's shape text that mentions
/// a dropped tag, and the write grants that go with the tags (`grants`, counted by the caller).
pub(super) fn drop_check(
    doc: &Json,
    dropped: &[(String, Vec<String>)],
    survives: bool,
    lead: &str,
    grants: usize,
) -> Result<Vec<String>, WriteFailure> {
    if let Some(refusal) = drop_blockers(doc, dropped, survives, lead) {
        return Err(refusal);
    }
    let mut warnings = Vec::new();
    for (_, tags) in dropped.iter().filter(|(_, t)| !t.is_empty()) {
        shape_mentions(doc, &Subject::Tags(tags), &mut warnings);
    }
    let mut seen = std::collections::HashSet::new();
    warnings.retain(|w| seen.insert(w.clone()));
    if grants > 0 {
        warnings.push(format!("{grants} write grant(s) went with the deleted tags"));
    }
    Ok(warnings)
}

/// The tag names of a device JSON, and how many write grants it carries (those of its tags, and its own `writes`).
pub(super) fn tags_and_grants(dev: &Json) -> (Vec<String>, usize) {
    let tags = names(dev, "tags", "name");
    let grants =
        dev["tags"].as_array().into_iter().flatten().filter(|t| t.get("write").is_some_and(|w| !w.is_null())).count()
            + usize::from(dev.get("writes").is_some_and(|w| !w.is_null()));
    (tags, grants)
}

// ------------------------------------------------------------------------------------------------------- writes

pub(super) struct Applied {
    pub(super) before: Json,
    pub(super) after: Json,
    pub(super) data: Json,
    pub(super) warnings: Vec<String>,
    /// What a rename rewrote elsewhere in the project: `{kind, id, field, from, to}` (the answer's
    /// `references_updated`, and a second change of the audit entry).
    pub(super) references_updated: Vec<Json>,
}

impl ConfigWriter {
    /// One change that may touch the devices and the lists that name their tags (`alarms`, `derived`, `streams`,
    /// `log_groups`) together: `apply` edits the whole project document.
    pub(super) fn run_project(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        action: &str,
        target: &str,
        if_match: Option<&str>,
        apply: impl FnOnce(&mut Json) -> Result<Applied, WriteFailure>,
    ) -> Result<Outcome, WriteFailure> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = config_revision(&self.dir);
        check_if_match(if_match, &current)?;
        self.require_project()?;
        let old_doc = read_project(&self.dir)?;
        if !old_doc.is_object() {
            return Err(WriteFailure::new(409, format!("{PROJECT_FILE} is not an object; fix it by hand first")));
        }
        let mut doc = old_doc.clone();
        let Applied { before, after, data, warnings: mut notes, references_updated } = apply(&mut doc)?;
        check_grants_unchanged(&old_doc, &doc)?;
        // the channels go through the model, as every write of a device or tag does
        let devices = json!({"version": 1, "channels": doc.get("channels").cloned().unwrap_or_else(|| json!([])),
                             "excluded": doc.get("excluded").cloned().unwrap_or_else(|| json!([]))});
        let model: DevicesFile = from_json(devices).map_err(|e| WriteFailure::invalid(e, &[PROJECT_FILE]))?;
        let dumped = without_nulls(serde_json::to_value(&model).map_err(|e| WriteFailure::new(500, e.to_string()))?);
        doc["channels"] = dumped["channels"].clone();
        let new_text = devices_json_text(&doc);
        let mut warnings = self.probe_project("channels", &new_text, "")?;
        warnings.append(&mut notes);
        let outcome = |revision: String, files: Vec<String>, changes: Vec<Json>| Outcome {
            action: action.into(),
            target: target.into(),
            revision,
            files,
            changes,
            warnings: warnings.clone(),
            data: data.clone(),
            comments_lost: Vec::new(),
            references_updated: references_updated.clone(),
        };
        let old_text = fs::read_to_string(self.dir.join(PROJECT_FILE)).ok();
        if old_text.as_deref() == Some(new_text.as_str()) {
            return Ok(outcome(current, Vec::new(), Vec::new()));
        }
        write_files(&self.dir, &[(PROJECT_FILE, &new_text)])?;
        let revision = config_revision(&self.dir);
        let mut changes = vec![json!({"path": "", "old": before, "new": after})];
        if !references_updated.is_empty() {
            changes.push(json!({"path": "references", "old": Json::Null, "new": references_updated}));
        }
        let files = vec![PROJECT_FILE.to_string()];
        let entry = Change {
            action: action.into(),
            target: target.into(),
            revision: Some(revision.clone()),
            files: Some(files.clone()),
            changes: Some(changes.clone()),
            detail: None,
        };
        if let Err(e) = audit.record(actor, &entry) {
            // an unaudited change is not made: put the old file back
            let restore = old_text.unwrap_or_else(|| devices_json_text(&old_doc));
            let _ = write_files(&self.dir, &[(PROJECT_FILE, &restore)]);
            return Err(WriteFailure::new(
                503,
                format!("the audit log cannot be written, so the change was not made: {e}"),
            ));
        }
        Ok(outcome(revision, files, changes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "Plant A/PLC1";

    #[test]
    fn a_select_entry_is_matched_as_a_stream_resolves_it() {
        let sel = |e: &str, tag: &str| entry_selects(e, ID, tag);
        assert!(sel("Plant A/PLC1/Pump.Speed", "Pump.Speed") && !sel("Plant A/PLC1/Pump.Speed", "Pump.Run"));
        assert!(sel("Plant A/PLC1/Pump.*", "Pump.Speed") && sel("**", "Pump.Speed") && sel("*/*/*", "Pump.Speed"));
        assert!(sel("group:Plant A/PLC1/Pump", "Pump.Motor.Speed") && !sel("group:Plant A/PLC1/Pump", "Pumps.X"));
        assert!(
            sel("group:Plant A/PLC1/Pump.Motor", "Pump.Motor.Speed")
                && !sel("group:Plant A/PLC1/Pump.Motor", "Pump.Run")
        );
        assert!(!sel("group:Plant A/PLC1/Pump", "Pump"), "a tag is not in the group of its own name");
        assert!(sel("device:Plant A/*", "Anything") && !sel("device:Plant B/*", "Anything"));
        assert!(!sel("event:device_status_changed", "Pump.Speed"));
    }

    #[test]
    fn an_entry_that_names_the_group_follows_its_new_name() {
        let g = Subject::Group("Pump");
        let r = |e: &str| entry_renamed(e, ID, &g, "P101");
        assert_eq!(r("Plant A/PLC1/Pump.Speed").as_deref(), Some("Plant A/PLC1/P101.Speed"));
        assert_eq!(r("Plant A/PLC1/Pump.Motor.*").as_deref(), Some("Plant A/PLC1/P101.Motor.*"));
        assert_eq!(r("group:Plant A/PLC1/Pump").as_deref(), Some("group:Plant A/PLC1/P101"));
        assert_eq!(r("group:Plant A/PLC1/Pump.Motor").as_deref(), Some("group:Plant A/PLC1/P101.Motor"));
        // not this group, not this device, or only reached through a wildcard: left as it is
        for other in [
            "Plant A/PLC1/Pumps.Speed",
            "Plant A/PLC1/Pump",
            "Plant A/PLC2/Pump.Speed",
            "Plant A/PLC1/Pum*",
            "*/*/Pump.*",
            "device:Plant A/PLC1",
            "event:device_status_changed",
            "group:Plant A/PLC1/Pum?",
        ] {
            assert_eq!(r(other), None, "{other}");
        }
        let motor = Subject::Group("Pump.Motor");
        assert!(
            entry_names("Plant A/PLC1/Pump.Motor.*", ID, &motor) && !entry_names("Plant A/PLC1/Pump.*", ID, &motor)
        );
    }

    #[test]
    fn an_entry_that_names_one_tag_follows_its_new_name_and_nothing_else_does() {
        let t = Subject::Tag("Pump.Speed");
        let r = |e: &str| entry_renamed(e, ID, &t, "Pump.Rpm");
        assert_eq!(r("Plant A/PLC1/Pump.Speed").as_deref(), Some("Plant A/PLC1/Pump.Rpm"));
        for other in [
            "Plant A/PLC1/Pump.Speed2",
            "Plant A/PLC1/Pump.*",
            "Plant A/PLC2/Pump.Speed",
            "group:Plant A/PLC1/Pump",
            "group:Plant A/PLC1/Pump.Speed",
            "device:Plant A/PLC1",
            "event:device_status_changed",
        ] {
            assert_eq!(r(other), None, "{other}");
            assert!(!entry_names(other, ID, &t) || other.ends_with("Pump.Speed"), "{other}");
        }
        // a name with a wildcard character is not rewritten as if it were text
        assert_eq!(entry_renamed("Plant A/PLC1/Pu*", ID, &Subject::Tag("Pu*"), "X"), None);
        let some = ["A".to_string(), "B.C".to_string()];
        assert!(entry_names("Plant A/PLC1/B.C", ID, &Subject::Tags(&some)));
        assert!(!entry_names("Plant A/PLC1/B", ID, &Subject::Tags(&some)));
    }
}
