//! Tags through the API: create (one, several, or those a template or a browse proposes), change, delete, under the rules
//! of every change ([`change`](super::change)).
//!
//! The driver plans the tags a write touches: an address it cannot read is a 422 that names the tag. A rename carries
//! what names the tag with it, and a delete is refused while something does ([`references`](super::references)).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value as Json};

use super::audit::{Actor, AuditLog};
use super::change::{About, Applied, Asked};
use super::config_revision;
use super::device_limits;
use super::loader::from_json;
use super::models::Tag;
use super::project_doc::{self, device_mut, list_mut, locate, merge_patch, names};
use super::references::{delete_check, follow_rename, Subject};
use super::writes::{ConfigWriter, Outcome, WriteFailure};
use crate::sync::lock;

/// What `tags:generate` does with a tag the device already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDuplicate {
    /// Refuse the whole change (409), nothing is written.
    Fail,
    /// Keep the existing tag, leave the new one out.
    Skip,
    /// Put the new tag in the old one's place.
    Replace,
}

impl OnDuplicate {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "fail" => Some(Self::Fail),
            "skip" => Some(Self::Skip),
            "replace" => Some(Self::Replace),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Skip => "skip",
            Self::Replace => "replace",
        }
    }
}

/// One proposed tag and what generating it would do.
#[derive(Debug, Clone)]
pub struct GeneratedRow {
    pub tag: Json,
    /// `new`, `replace` (an existing tag of this name would be replaced), `duplicate` (the device has the name
    /// and it is kept, or refused with `on_duplicate: fail`) or `invalid` (the driver cannot plan it).
    pub status: &'static str,
    pub reason: Option<String>,
}

impl GeneratedRow {
    /// Would the tag be in the project afterwards?
    fn goes_in(&self) -> bool {
        matches!(self.status, "new" | "replace")
    }

    fn name(&self) -> &str {
        name_of(&self.tag)
    }
}

/// The classification of a batch of proposed tags against a device (the dry run of `tags:generate`).
#[derive(Debug)]
pub struct GeneratePreview {
    pub rows: Vec<GeneratedRow>,
    pub revision: String,
}

fn name_of(tag: &Json) -> &str {
    tag["name"].as_str().unwrap_or_default()
}

fn no_tag(id: &str, name: &str) -> WriteFailure {
    WriteFailure::new(404, format!("device {id:?} has no tag {name:?}"))
}

/// Where the tag `name` is in `tags`, those of the device `id`.
fn position(tags: &[Json], id: &str, name: &str) -> Result<usize, WriteFailure> {
    tags.iter().position(|t| t["name"].as_str() == Some(name)).ok_or_else(|| no_tag(id, name))
}

/// Where every tag of `tags` is: a change of thousands of tags looks each up once.
fn positions(tags: &[Json]) -> HashMap<String, usize> {
    // of two tags with one name the first is the one, as in `position`
    tags.iter().enumerate().rev().map(|(i, t)| (name_of(t).to_string(), i)).collect()
}

/// The names of a request as a set; 422 when it has one twice.
fn no_repeats<'a>(names: impl IntoIterator<Item = &'a str>, loc: &[&str]) -> Result<HashSet<&'a str>, WriteFailure> {
    let mut seen = HashSet::new();
    match names.into_iter().find(|n| !seen.insert(*n)) {
        Some(d) => Err(WriteFailure::invalid(format!("duplicate tag names in the request: {d:?}"), loc)),
        None => Ok(seen),
    }
}

/// A tag has a name and an address, and a scan rate the write sets or changes (`old` = `None`: a new tag) cannot be
/// negative. `at` is where the tag is in the request body.
fn checked(tag: &Json, old: Option<&Json>, at: &[&str]) -> Result<(), WriteFailure> {
    let refuse = |key: &str, why: String| {
        let loc: Vec<&str> = at.iter().copied().chain([key]).collect();
        Err(WriteFailure::invalid(why, &loc))
    };
    let fields = tag.as_object().ok_or_else(|| WriteFailure::invalid("a tag must be a JSON object", &[]))?;
    for key in ["name", "address"] {
        match fields.get(key).and_then(Json::as_str) {
            Some(v) if !v.trim().is_empty() => {}
            Some(_) => return refuse(key, format!("{key} must not be empty")),
            None => return refuse(key, format!("{key} is required")),
        }
    }
    if old.is_some_and(|o| o.get("scan_ms") == tag.get("scan_ms")) {
        return Ok(());
    }
    device_limits::tag_scan_fault(tag).map_or(Ok(()), |why| refuse("scan_ms", why))
}

/// What is wrong with a tag before its driver looks at it; `None`: nothing.
pub fn draft_fault(tag: &Json) -> Option<String> {
    checked(tag, None, &[]).err().map(|e| e.message).or_else(|| from_json::<Tag>(tag.clone()).err())
}

/// `tag` with the merge patch `patch`; a field set to `null` is gone.
fn patched(tag: &Json, patch: &Json) -> Json {
    let mut new = tag.clone();
    merge_patch(&mut new, patch);
    without_null_fields(new)
}

fn without_null_fields(mut tag: Json) -> Json {
    if let Some(fields) = tag.as_object_mut() {
        fields.retain(|_, v| !v.is_null());
    }
    tag
}

impl ConfigWriter {
    /// `tags` of `dev` (a device object of the new document) must plan without `bad_config`.
    pub(super) fn check_tags(&self, dev: &Json, channel: &str, tags: &HashSet<&str>) -> Result<(), WriteFailure> {
        match self.unplanned(dev, channel).into_iter().find(|(name, _)| tags.contains(name.as_str())) {
            Some((name, why)) => Err(WriteFailure::invalid(format!("tag {name:?}: {why}"), &["tags", &name])),
            None => Ok(()),
        }
    }

    /// The tags of `dev` its driver cannot plan, with the reasons.
    fn unplanned(&self, dev: &Json, channel: &str) -> Vec<(String, String)> {
        let Some(check) = &self.tag_check else { return Vec::new() };
        let mut dev = dev.clone();
        if let Some(o) = dev.as_object_mut() {
            o.entry("channel").or_insert_with(|| json!(channel));
        }
        check(&dev)
    }

    /// The tags `tags` of the device `id` of the edited document must plan.
    fn check_tags_in(&self, doc: &Json, id: &str, tags: &HashSet<&str>) -> Result<(), WriteFailure> {
        let (ci, di) = locate(doc, id)?;
        let channel = &doc["channels"][ci];
        self.check_tags(&channel["devices"][di], channel["name"].as_str().unwrap_or_default(), tags)
    }

    // -------------------------------------------------------------------------------------------- create

    /// `POST /devices/{id}/tags`: one tag (an object) or several (a list). A name the device has is 409.
    pub fn create_tags(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        body: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let tags: &[Json] = body.as_array().map_or(std::slice::from_ref(body), Vec::as_slice);
        if tags.is_empty() {
            return Err(WriteFailure::invalid("no tags in the request", &[]));
        }
        for (i, tag) in tags.iter().enumerate() {
            let index = i.to_string();
            let at: &[&str] = if body.is_array() { &[&index] } else { &[] };
            checked(tag, None, at)?;
        }
        let new = no_repeats(tags.iter().map(name_of), &["name"])?;
        let target = match tags {
            [tag] => format!("{id}#{}", name_of(tag)),
            _ => format!("{id} ({} tags)", tags.len()),
        };
        self.change_devices(
            &Asked { audit, actor, action: "tag.create", target: &target, if_match },
            About::Device(id),
            |doc| {
                let dev = device_mut(doc, id)?;
                let existing: HashSet<String> = names(dev, "tags", "name").into_iter().collect();
                let clash: Vec<&str> = tags.iter().map(name_of).filter(|n| existing.contains(*n)).collect();
                if !clash.is_empty() {
                    return Err(WriteFailure::new(409, format!("device {id:?} already has tag(s) {clash:?}")));
                }
                list_mut(dev, "tags").extend(tags.iter().cloned());
                self.check_tags_in(doc, id, &new)?;
                Ok(Applied::added(body.clone()))
            },
        )
    }

    // -------------------------------------------------------------------------------------------- change

    /// `PUT` (the body replaces the tag, its name kept unless the body names another) or `PATCH` (merge
    /// patch). A rename carries the rest of the project with it (D-512): an alarm's tag, a derived tag's input, a
    /// column of a log group and a literal `select` entry that name the tag get the new name in the same write (the
    /// answer's `references_updated`); a pattern that reaches the tag is not rewritten and a warning says when the new
    /// name enters or leaves it; a tag with a write grant, or one an interlock reads, is refused (409 with the list).
    #[allow(clippy::too_many_arguments)] // the audit pair, the target, the body and the two flags of one change
    pub fn update_tag(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        tag: &str,
        body: &Json,
        partial: bool,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let Some(fields) = body.as_object() else {
            return Err(WriteFailure::invalid("tag must be a JSON object", &[]));
        };
        let target = format!("{id}#{tag}");
        self.change_devices(
            &Asked { audit, actor, action: "tag.update", target: &target, if_match },
            About::Device(id),
            |doc| {
                let tags = list_mut(device_mut(doc, id)?, "tags");
                let at = position(tags, id, tag)?;
                let old = tags[at].clone();
                let new = if partial {
                    patched(&old, body)
                } else {
                    let mut new = fields.clone();
                    new.entry("name").or_insert_with(|| json!(tag));
                    // the API cannot touch a grant: a replacement that does not mention it keeps it
                    if !new.contains_key("write") {
                        new.insert("write".into(), old["write"].clone());
                    }
                    without_null_fields(Json::Object(new))
                };
                checked(&new, Some(&old), &[])?;
                let name = name_of(&new).to_string();
                let mut applied = Applied::changed(old, new.clone());
                if name != tag {
                    if position(tags, id, &name).is_ok() {
                        return Err(WriteFailure::new(409, format!("device {id:?} already has a tag {name:?}")));
                    }
                    // what names the tag follows it, or the change is refused with the list
                    let followed = follow_rename(doc, id, &Subject::Tag(tag), &name)?;
                    applied.warnings = followed.warnings;
                    applied.references_updated = followed.updated;
                }
                list_mut(device_mut(doc, id)?, "tags")[at] = new;
                self.check_tags_in(doc, id, &HashSet::from([name.as_str()]))?;
                Ok(applied)
            },
        )
    }

    /// `PATCH /devices/{id}/tags`, the body a list of merge patches each naming its tag (`{"name": "T1", "enabled":
    /// false}`): all of them in one write. A tag cannot be renamed here, and a name the device does not have is 404.
    pub fn update_tags(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        patches: &[Json],
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        if patches.is_empty() {
            return Err(WriteFailure::invalid("no tags in the request", &[]));
        }
        let mut named: HashSet<&str> = HashSet::new();
        for (i, patch) in patches.iter().enumerate() {
            let refuse = |why: String| Err(WriteFailure::invalid(why, &[&i.to_string(), "name"]));
            match name_of(patch) {
                "" => return refuse("every patch names its tag in \"name\"".into()),
                name if !named.insert(name) => return refuse(format!("duplicate tag names in the request: {name:?}")),
                _ => {}
            }
        }
        let target = format!("{id} ({} tags)", patches.len());
        self.change_devices(
            &Asked { audit, actor, action: "tag.update", target: &target, if_match },
            About::Device(id),
            |doc| {
                let tags = list_mut(device_mut(doc, id)?, "tags");
                let at = positions(tags);
                let (mut before, mut after) = (Vec::new(), Vec::new());
                for patch in patches {
                    let at = *at.get(name_of(patch)).ok_or_else(|| no_tag(id, name_of(patch)))?;
                    let new = patched(&tags[at], patch);
                    checked(&new, Some(&tags[at]), &[])?;
                    after.push(new.clone());
                    before.push(std::mem::replace(&mut tags[at], new));
                }
                self.check_tags_in(doc, id, &named)?;
                Ok(Applied::changed(Json::Array(before), Json::Array(after)))
            },
        )
    }

    // -------------------------------------------------------------------------------------------- delete

    /// `DELETE /devices/{id}/tags/{tag}`. Refused (409, `detail` lists each) while an alarm, a derived tag, a column
    /// or a literal `select` entry of a stream or log group, or an interlock of a write grant names the tag (D-512):
    /// the same rule as for a tag group, so a reference is never left dangling. A pattern that merely reaches the tag
    /// does not refuse. The tag's own write grant goes with it.
    pub fn delete_tag(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        tag: &str,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let target = format!("{id}#{tag}");
        self.change_devices(
            &Asked { audit, actor, action: "tag.delete", target: &target, if_match },
            About::Device(id),
            |doc| {
                let tags = list_mut(device_mut(doc, id)?, "tags");
                let at = position(tags, id, tag)?;
                let gone = tags[at].clone();
                let warnings = delete_check(doc, id, &Subject::Tag(tag), std::slice::from_ref(&gone))?;
                list_mut(device_mut(doc, id)?, "tags").remove(at);
                Ok(Applied { warnings, ..Applied::removed(gone) })
            },
        )
    }

    /// `DELETE /devices/{id}/tags`, the body a list of tag names: all of them go in one write (and one audit entry). A
    /// name the device does not have is 404 and nothing is removed.
    pub fn delete_tags(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        tags: &[String],
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        if tags.is_empty() {
            return Err(WriteFailure::invalid("no tag names in the request", &[]));
        }
        let named = no_repeats(tags.iter().map(String::as_str), &["name"])?;
        let target = format!("{id} ({} tags)", tags.len());
        self.change_devices(
            &Asked { audit, actor, action: "tag.delete", target: &target, if_match },
            About::Device(id),
            |doc| {
                let of_device = list_mut(device_mut(doc, id)?, "tags");
                let gone: Vec<Json> = of_device.iter().filter(|t| named.contains(name_of(t))).cloned().collect();
                let found: HashSet<&str> = gone.iter().map(name_of).collect();
                let missing: Vec<&String> = tags.iter().filter(|n| !found.contains(n.as_str())).collect();
                if !missing.is_empty() {
                    return Err(WriteFailure::new(404, format!("device {id:?} has no tag(s) {missing:?}")));
                }
                let warnings = delete_check(doc, id, &Subject::Tags(tags), &gone)?;
                list_mut(device_mut(doc, id)?, "tags").retain(|t| !named.contains(name_of(t)));
                Ok(Applied { warnings, ..Applied::removed(Json::Array(gone)) })
            },
        )
    }

    // -------------------------------------------------------------------------------------------- generate

    /// Tags proposed for a device (from a template or a browse), classified, with the revision a following
    /// `generate_tags` must send in `If-Match`. Writes nothing.
    pub fn preview_generated(
        &self,
        id: &str,
        tags: &[Json],
        on_duplicate: OnDuplicate,
    ) -> Result<GeneratePreview, WriteFailure> {
        let _g = lock(&self.lock);
        let revision = config_revision(&self.dir);
        let doc = project_doc::read(&self.dir)?;
        Ok(GeneratePreview { rows: self.classify(&doc, id, tags, on_duplicate)?, revision })
    }

    /// `POST /devices/{id}/tags:generate` with `dry_run=false`: add the valid proposed tags in one audited change.
    /// An invalid tag is left out and reported; a duplicate follows `on_duplicate` (`Fail` refuses everything).
    pub fn generate_tags(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        tags: &[Json],
        on_duplicate: OnDuplicate,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        if tags.is_empty() {
            return Err(WriteFailure::invalid("no tags in the request", &[]));
        }
        no_repeats(tags.iter().filter_map(|t| t["name"].as_str()), &["name"])?;
        let target = format!("{id} ({} tags generated)", tags.len());
        self.change_devices(
            &Asked { audit, actor, action: "tag.generate", target: &target, if_match },
            About::Device(id),
            |doc| {
                let rows = self.classify(doc, id, tags, on_duplicate)?;
                let of = |status: &str| -> Vec<&str> {
                    rows.iter().filter(|r| r.status == status).map(GeneratedRow::name).collect()
                };
                let clash = of("duplicate");
                if on_duplicate == OnDuplicate::Fail && !clash.is_empty() {
                    return Err(WriteFailure::new(
                        409,
                        format!(
                            "device {id:?} already has tag(s) {clash:?} (on_duplicate: skip or replace changes this)"
                        ),
                    ));
                }
                let list = list_mut(device_mut(doc, id)?, "tags");
                let at = positions(list);
                for row in rows.iter().filter(|r| r.goes_in()) {
                    match at.get(row.name()) {
                        Some(&at) => list[at] = row.tag.clone(),
                        None => list.push(row.tag.clone()),
                    }
                }
                let invalid: Vec<Json> = rows
                    .iter()
                    .filter(|r| r.status == "invalid")
                    .map(|r| json!({"name": r.name(), "reason": r.reason}))
                    .collect();
                let data = json!({"added": of("new"), "replaced": of("replace"), "skipped": clash, "invalid": invalid});
                let written = rows.iter().filter(|r| r.goes_in()).map(|r| r.tag.clone()).collect();
                Ok(Applied { data, ..Applied::added(Json::Array(written)) })
            },
        )
    }

    /// Sort proposed `tags` against the device `id`: which are new, which the device has, and which its driver cannot plan
    /// or the tag model refuses. Pure; writes nothing.
    fn classify(
        &self,
        doc: &Json,
        id: &str,
        tags: &[Json],
        on_duplicate: OnDuplicate,
    ) -> Result<Vec<GeneratedRow>, WriteFailure> {
        let (ci, di) = locate(doc, id)?;
        let dev = &doc["channels"][ci]["devices"][di];
        let existing: HashSet<String> = names(dev, "tags", "name").into_iter().collect();
        let mut rows: Vec<GeneratedRow> = tags
            .iter()
            .map(|tag| {
                let refused = draft_fault(tag);
                let there = existing.contains(name_of(tag)).then(|| format!("the device has a tag {:?}", name_of(tag)));
                let (status, reason) = match (refused, there) {
                    (Some(why), _) => ("invalid", Some(why)),
                    (None, None) => ("new", None),
                    (None, why) if on_duplicate == OnDuplicate::Replace => ("replace", why),
                    (None, why) => ("duplicate", why),
                };
                GeneratedRow { tag: tag.clone(), status, reason }
            })
            .collect();
        // the tags that would be written, planned together with what stays
        let adding: HashSet<&str> = rows.iter().filter(|r| r.goes_in()).map(GeneratedRow::name).collect();
        if adding.is_empty() {
            return Ok(rows);
        }
        let mut candidate = dev.clone();
        let planned = list_mut(&mut candidate, "tags");
        planned.retain(|t| !adding.contains(name_of(t)));
        planned.extend(rows.iter().filter(|r| r.goes_in()).map(|r| r.tag.clone()));
        let channel = doc["channels"][ci]["name"].as_str().unwrap_or_default();
        let bad: HashMap<String, String> = self.unplanned(&candidate, channel).into_iter().collect();
        for row in rows.iter_mut().filter(|r| r.goes_in()) {
            if let Some(why) = bad.get(row.name()) {
                row.reason = Some(why.clone());
                row.status = "invalid";
            }
        }
        Ok(rows)
    }
}
