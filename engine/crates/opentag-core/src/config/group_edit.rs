//! Editing the tag groups of a device through the API (TAG-15, API-24; D-480, D-482): list, read, create, set the
//! description, rename or move, delete.
//!
//! A group's path is the dotted prefix of the names of its tags (`groups`), so **renaming or moving a group renames
//! every tag below it**. That is one change: one revision, one audit entry, and the rest of the project follows in the
//! same write, or the change is refused with the list of what stands in its way (409, nothing written):
//!
//! * an alarm's `tag`, a derived tag's input, a column of a wide log group and an entry of a stream's or log group's
//!   `select` that name a tag of the group (or the group, `group:Channel/Device/Group`) are rewritten;
//! * a `select` that reaches the tags only through a wildcard that does not follow the new name is **not** guessed at:
//!   when the stream or log group would select different tags of the group afterwards, the rename is refused;
//! * a tag with a write grant is refused: no route of the API adds, changes or drops a grant (RFC 0002 §14.2), and a
//!   grant that moved to another name would be both. So is a grant elsewhere on the device whose interlock reads a
//!   tag of the group: following the name would change that grant.
//!
//! Deleting a group that has tags or groups in it needs `recursive`; anything of the project that names the group or
//! one of its tags refuses the delete (the import's `Protect` rule, applied to what is named, not to what a wildcard
//! happens to reach). The tags' write grants go with the tags, as they do when a tag or a device is deleted.
//!
//! Every change follows the rules of all of them ([`change`](super::change)).

use serde_json::{json, Map, Value as Json};

use super::audit::{Actor, AuditLog};
use super::change::{About, Applied, Asked};
use super::groups::{self, ancestors, is_under};
use super::loader::{from_json, PROJECT_FILE};
use super::models::{name_faults, Device};
use super::project_doc::{device_mut, list_mut, names};
use super::reader::{ConfigReader, ReadError};
use super::references::{delete_check, follow_rename, tag_grants, Subject};
use super::writes::{ConfigWriter, Outcome, WriteFailure};

/// The fields the group list can be sorted by (`?sort=`).
pub const GROUP_SORT: [&str; 5] = ["path", "name", "tags", "total_tags", "groups"];

// ------------------------------------------------------------------------------------------------------ reads

fn device_model(rd: &ConfigReader, id: &str) -> Result<(Device, Json), ReadError> {
    let d = rd.get_device(id)?;
    let dev: Device = from_json(d["device"].clone()).map_err(|e| ReadError {
        status: 409,
        message: format!("{PROJECT_FILE}: device {id:?} cannot be read: {e}"),
        errors: Vec::new(),
    })?;
    Ok((dev, d["revision"].clone()))
}

/// `GET /devices/{id}/groups`: every group of the device (implied by a tag name or a group object), with its counts.
pub fn list_groups(rd: &ConfigReader, id: &str) -> Result<Json, ReadError> {
    let (dev, revision) = device_model(rd, id)?;
    let list: Vec<Json> =
        groups::group_infos(&dev).iter().map(|g| serde_json::to_value(g).unwrap_or(Json::Null)).collect();
    Ok(json!({"groups": list, "revision": revision}))
}

/// `GET /devices/{id}/groups/{path}`: one group. 404 when the device has none of that path.
pub fn get_group(rd: &ConfigReader, id: &str, path: &str) -> Result<Json, ReadError> {
    let (dev, revision) = device_model(rd, id)?;
    match groups::group_info(&dev, path) {
        Some(g) => Ok(json!({"group": g, "revision": revision})),
        None => Err(ReadError {
            status: 404,
            message: format!("device {id:?} has no tag group {path:?}"),
            errors: Vec::new(),
        }),
    }
}

// ----------------------------------------------------------------------------------------------- request body

const KEYS: [&str; 6] = ["path", "name", "parent", "description", "enabled", "scan_ms"];

fn body_object(body: &Json) -> Result<&Map<String, Json>, WriteFailure> {
    let obj = body.as_object().ok_or_else(|| WriteFailure::invalid("a tag group must be a JSON object", &[]))?;
    if let Some(k) = obj.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(WriteFailure::invalid(
            format!("{k}: not a tag group field (path, name, parent, description, enabled, scan_ms)"),
            &[k.as_str()],
        ));
    }
    Ok(obj)
}

fn text<'a>(obj: &'a Map<String, Json>, key: &str) -> Result<Option<&'a str>, WriteFailure> {
    match obj.get(key) {
        None => Ok(None),
        Some(Json::String(s)) => Ok(Some(s)),
        Some(_) => Err(WriteFailure::invalid(format!("{key} must be a string"), &[key])),
    }
}

/// The path a body names: `path`, or `name` under `parent`. For an update the missing half comes from `current`.
fn body_path(obj: &Map<String, Json>, current: Option<&str>) -> Result<Option<String>, WriteFailure> {
    let (path, name, parent) = (text(obj, "path")?, text(obj, "name")?, text(obj, "parent")?);
    if let Some(p) = path {
        if name.is_some() || parent.is_some() {
            return Err(WriteFailure::invalid("send path, or name (with an optional parent), not both", &["path"]));
        }
        return Ok(Some(p.to_string()));
    }
    if name.is_none() && parent.is_none() {
        return Ok(None);
    }
    let name = match (name, current) {
        (Some(n), _) => n,
        (None, Some(c)) => groups::leaf(c),
        (None, None) => return Err(WriteFailure::invalid("name is required", &["name"])),
    };
    if name.contains('.') {
        return Err(WriteFailure::invalid(
            "a group name has no '.': the dots separate the groups of a path (send path, or name and parent)",
            &["name"],
        ));
    }
    let parent = parent.unwrap_or_else(|| current.map_or("", groups::parent));
    Ok(Some(if parent.is_empty() { name.to_string() } else { format!("{parent}.{name}") }))
}

/// The naming rules of a new path (the loader would refuse it too; here the answer names the field).
fn check_path(path: &str, loc: &str) -> Result<(), WriteFailure> {
    if let Some(fault) = groups::path_fault(path) {
        return Err(WriteFailure::invalid(fault, &[loc]));
    }
    for seg in path.split('.') {
        if let Some(fault) = name_faults(seg, "tag group segment", false).into_iter().next() {
            return Err(WriteFailure::invalid(format!("{fault} (in tag group {path:?})"), &[loc]));
        }
        if seg.starts_with('_') {
            return Err(WriteFailure::invalid(
                format!("tag group {path:?} has a segment starting with '_': such names are reserved for system tags"),
                &[loc],
            ));
        }
    }
    Ok(())
}

/// `description` of a body: absent = leave it, `null` or `""` = none, a string = that text.
fn description_of(obj: &Map<String, Json>) -> Result<Option<Option<String>>, WriteFailure> {
    match obj.get("description") {
        None => Ok(None),
        Some(Json::Null) => Ok(Some(None)),
        Some(Json::String(s)) if s.chars().any(|c| c.is_control() && c != '\n' && c != '\t') => {
            Err(WriteFailure::invalid("description must not contain control characters", &["description"]))
        }
        Some(Json::String(s)) => Ok(Some(Some(s.clone()).filter(|s| !s.is_empty()))),
        Some(_) => Err(WriteFailure::invalid("description must be a string or null", &["description"])),
    }
}

/// What a body says about the group itself: each is `None` when the body leaves it alone.
#[derive(Default)]
struct Props {
    description: Option<Option<String>>,
    /// The group's switch (D-511).
    enabled: Option<bool>,
    /// The group's scan rate (D-512): `Some(None)` clears it. 0 clears it too, as 0 means "none" for a tag.
    scan_ms: Option<Option<i64>>,
}

fn props_of(obj: &Map<String, Json>) -> Result<Props, WriteFailure> {
    let enabled = match obj.get("enabled") {
        None => None,
        Some(Json::Bool(b)) => Some(*b),
        Some(_) => return Err(WriteFailure::invalid("enabled must be true or false", &["enabled"])),
    };
    // the bounds of a tag's rate: not negative, 0 is "none" (`device_limits::tag_scan_fault`)
    let scan_ms = match obj.get("scan_ms") {
        None => None,
        Some(Json::Null) => Some(None),
        Some(v) => match v.as_i64() {
            Some(n) if n < 0 => {
                return Err(WriteFailure::invalid(
                    format!("a group's scan rate cannot be negative (got {n})"),
                    &["scan_ms"],
                ))
            }
            Some(n) => Some(Some(n).filter(|n| *n != 0)),
            None => {
                return Err(WriteFailure::invalid(
                    "scan_ms must be a whole number of milliseconds or null",
                    &["scan_ms"],
                ))
            }
        },
    };
    Ok(Props { description: description_of(obj)?, enabled, scan_ms })
}

// ------------------------------------------------------------------------------------------- the device's JSON

/// Does the device have a group at `path` (an object, or a tag or an object below it)?
fn exists(dev: &Json, path: &str) -> bool {
    names(dev, "tags", "name").iter().any(|t| is_under(t, path))
        || names(dev, "groups", "path").iter().any(|g| g == path || is_under(g, path))
}

/// The tag whose name is `path` or one of the groups `path` is in: a name cannot be both.
fn tag_clash(dev: &Json, path: &str) -> Option<String> {
    let tags = names(dev, "tags", "name");
    std::iter::once(path).chain(ancestors(path)).find(|p| tags.iter().any(|t| t == p)).map(str::to_string)
}

/// The group as the list route shows it (`null` when the device does not parse as a model: the load reports that).
fn info(dev: &Json, path: &str) -> Json {
    from_json::<Device>(dev.clone())
        .ok()
        .and_then(|d| groups::group_info(&d, path))
        .and_then(|g| serde_json::to_value(g).ok())
        .unwrap_or(Json::Null)
}

/// What the audit entry keeps of a group: its path, what its object says and the names of the tags in and below it.
fn state(dev: &Json, path: &str) -> Json {
    let mut v = json!({"path": path, "tags": names(dev, "tags", "name").into_iter().filter(|t| is_under(t, path)).collect::<Vec<_>>()});
    let object = dev["groups"].as_array().into_iter().flatten().find(|g| g["path"] == json!(path));
    for key in ["description", "enabled", "scan_ms"] {
        if let Some(d) = object.and_then(|g| g.get(key)).filter(|d| !d.is_null()) {
            v[key] = d.clone();
        }
    }
    v
}

/// Put what a body says into the group's object. A group that came from names becomes an object when it is given
/// something to say (a description, a switch that is off, a rate); a value that is the default leaves the key out.
fn set_props(dev: &mut Json, path: &str, props: &Props) {
    let says_something = props.description.as_ref().is_some_and(Option::is_some)
        || props.enabled == Some(false)
        || props.scan_ms.as_ref().is_some_and(Option::is_some);
    if !dev["groups"].is_array() {
        if !says_something {
            return;
        }
        dev["groups"] = json!([]);
    }
    let list = dev["groups"].as_array_mut().expect("groups is an array");
    if !list.iter().any(|g| g["path"] == json!(path)) {
        if !says_something {
            return;
        }
        list.push(json!({"path": path}));
    }
    let object = list.iter_mut().find(|g| g["path"] == json!(path)).and_then(Json::as_object_mut).expect("just found");
    let mut put = |key: &str, value: Option<Json>| match value {
        Some(v) => {
            object.insert(key.into(), v);
        }
        None => {
            object.shift_remove(key);
        }
    };
    if let Some(d) = &props.description {
        put("description", d.as_ref().map(|d| json!(d)));
    }
    if let Some(e) = props.enabled {
        put("enabled", (!e).then(|| json!(false)));
    }
    if let Some(r) = &props.scan_ms {
        put("scan_ms", r.map(|r| json!(r)));
    }
}

// ------------------------------------------------------------------------------------------------------- writes

impl ConfigWriter {
    /// `POST /devices/{id}/groups`: a group object, empty until tags are named into it. The body gives `path`
    /// (`Pump.Motor`) or `name` with an optional `parent`, and an optional `description`, `enabled` (D-511) and
    /// `scan_ms` (D-512). 409 when the device has a group or a tag of that path.
    pub fn create_group(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        body: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let obj = body_object(body)?;
        let path = body_path(obj, None)?
            .ok_or_else(|| WriteFailure::invalid("path is required (or name, with an optional parent)", &["path"]))?;
        check_path(&path, if obj.contains_key("path") { "path" } else { "name" })?;
        let props = props_of(obj)?;
        let target = format!("{id}#{path}");
        self.change_devices(
            &Asked { audit, actor, action: "group.create", target: &target, if_match },
            About::Device(id),
            |doc| {
                let dev = device_mut(doc, id)?;
                if exists(dev, &path) {
                    return Err(WriteFailure::new(
                        409,
                        format!("device {id:?} already has a tag group {path:?} (PATCH sets its description)"),
                    ));
                }
                if let Some(tag) = tag_clash(dev, &path) {
                    return Err(WriteFailure::new(
                        409,
                        format!("device {id:?} has a tag {tag:?}: a name cannot be both a tag and a tag group"),
                    ));
                }
                // a group made on purpose is an object, whatever it says
                list_mut(dev, "groups").push(json!({"path": path}));
                set_props(dev, &path, &props);
                let group = list_mut(dev, "groups").last().cloned().unwrap_or(Json::Null);
                Ok(Applied { data: json!({"group": info(dev, &path)}), ..Applied::added(group) })
            },
        )
    }

    /// `PATCH /devices/{id}/groups/{path}`: set the `description` (`null` clears it), the switch `enabled` and the
    /// rate `scan_ms` (`null` or 0 clears it), rename the group (`name`), move
    /// it (`parent`, `""` for the device level) or both (`path`). A new path renames every tag of the group and
    /// everything below it in this one change; see the module documentation for what follows and what refuses.
    pub fn update_group(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        path: &str,
        body: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let obj = body_object(body)?;
        let new_path = body_path(obj, Some(path))?.filter(|p| p != path);
        if let Some(p) = &new_path {
            let loc = if obj.contains_key("path") {
                "path"
            } else if obj.contains_key("name") {
                "name"
            } else {
                "parent"
            };
            check_path(p, loc)?;
            if is_under(p, path) {
                return Err(WriteFailure::invalid(
                    format!("the tag group {path:?} cannot be moved into itself"),
                    &[loc],
                ));
            }
        }
        let props = props_of(obj)?;
        let action = if new_path.is_some() { "group.rename" } else { "group.update" };
        let target = format!("{id}#{path}");
        self.change_devices(&Asked { audit, actor, action, target: &target, if_match }, About::Device(id), |doc| {
            let dev = &*device_mut(doc, id)?;
            if !exists(dev, path) {
                return Err(WriteFailure::new(404, format!("device {id:?} has no tag group {path:?}")));
            }
            let before = state(dev, path);
            let (mut updated, mut warnings, mut renamed, mut now) = (Vec::new(), Vec::new(), 0usize, path.to_string());
            if let Some(new) = &new_path {
                if exists(dev, new) {
                    return Err(WriteFailure::new(409, format!("device {id:?} already has a tag group {new:?}")));
                }
                if let Some(tag) = tag_clash(dev, new) {
                    return Err(WriteFailure::new(
                        409,
                        format!("device {id:?} has a tag {tag:?}: a name cannot be both a tag and a tag group"),
                    ));
                }
                let followed = follow_rename(doc, id, &Subject::Group(path), new)?;
                (updated, warnings) = (followed.updated, followed.warnings);
                let dev = device_mut(doc, id)?;
                for (list, key) in [("tags", "name"), ("groups", "path")] {
                    // `get_mut`, not an index: indexing a missing key for writing would put a `null` there
                    for item in dev.get_mut(list).and_then(Json::as_array_mut).into_iter().flatten() {
                        let Some(name) = item[key].as_str().map(str::to_string) else { continue };
                        if is_under(&name, path) || (list == "groups" && name == path) {
                            item[key] = json!(format!("{new}{}", &name[path.len()..]));
                            renamed += usize::from(list == "tags");
                        }
                    }
                }
                now = new.clone();
            }
            let dev = device_mut(doc, id)?;
            set_props(dev, &now, &props);
            let after = state(dev, &now);
            let data = json!({"group": info(dev, &now), "tags_renamed": renamed, "references_updated": updated});
            Ok(Applied { before, after, data, warnings, references_updated: Vec::new() })
        })
    }

    /// `DELETE /devices/{id}/groups/{path}`: the group object goes. A group with tags or groups in it is refused (409)
    /// unless `recursive`, which deletes them with it. Anything of the project that names the group or one of its
    /// tags refuses the delete (409 with the list).
    pub fn delete_group(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        path: &str,
        recursive: bool,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let target = format!("{id}#{path}");
        self.change_devices(&Asked { audit, actor, action: "group.delete", target: &target, if_match }, About::Device(id), |doc| {
            let dev = &*device_mut(doc, id)?;
            if !exists(dev, path) {
                return Err(WriteFailure::new(404, format!("device {id:?} has no tag group {path:?}")));
            }
            let inside = |name: &str| is_under(name, path);
            let tags: Vec<Json> =
                dev["tags"].as_array().into_iter().flatten().filter(|t| t["name"].as_str().is_some_and(inside)).cloned().collect();
            let below = from_json::<Device>(dev.clone())
                .map(|d| groups::group_infos(&d).iter().filter(|g| inside(&g.path)).count())
                .unwrap_or_else(|_| names(dev, "groups", "path").iter().filter(|g| inside(g)).count());
            if (!tags.is_empty() || below > 0) && !recursive {
                return Err(WriteFailure::new(
                    409,
                    format!(
                        "the tag group {path:?} of {id} is not empty ({} tag(s), {below} group(s)): ?recursive=true deletes them with it",
                        tags.len()
                    ),
                ));
            }
            let warnings = delete_check(doc, id, &Subject::Group(path), &tags)?;
            let dev = device_mut(doc, id)?;
            let objects: Vec<Json> = dev["groups"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|g| g["path"].as_str().is_some_and(|p| p == path || inside(p)))
                .cloned()
                .collect();
            if let Some(list) = dev.get_mut("tags").and_then(Json::as_array_mut) {
                list.retain(|t| !t["name"].as_str().is_some_and(inside));
            }
            if let Some(list) = dev.get_mut("groups").and_then(Json::as_array_mut) {
                list.retain(|g| !g["path"].as_str().is_some_and(|p| p == path || inside(p)));
            }
            let data = json!({"deleted": {"path": path, "tags": tags.len(), "groups": below,
                                          "write_grants": tag_grants(&tags)}});
            let before = json!({"path": path, "groups": objects, "tags": tags});
            Ok(Applied { before, after: Json::Null, data, warnings, references_updated: Vec::new() })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_names_the_path_whole_or_as_name_and_parent() {
        let path = |body: Json, current: Option<&str>| body_path(body.as_object().unwrap(), current);
        assert_eq!(path(json!({"path": "A.B"}), None).unwrap().as_deref(), Some("A.B"));
        assert_eq!(path(json!({"name": "B", "parent": "A"}), None).unwrap().as_deref(), Some("A.B"));
        assert_eq!(path(json!({"name": "B"}), None).unwrap().as_deref(), Some("B"));
        // an update fills the other half from the group it changes
        assert_eq!(path(json!({"name": "C"}), Some("A.B")).unwrap().as_deref(), Some("A.C"));
        assert_eq!(path(json!({"parent": "X.Y"}), Some("A.B")).unwrap().as_deref(), Some("X.Y.B"));
        assert_eq!(path(json!({"parent": ""}), Some("A.B")).unwrap().as_deref(), Some("B"));
        assert_eq!(path(json!({"description": "d"}), Some("A.B")).unwrap(), None);
        for bad in
            [json!({"path": "A", "name": "A"}), json!({"name": "A.B"}), json!({"parent": "A"}), json!({"path": 5})]
        {
            assert_eq!(path(bad.clone(), None).unwrap_err().status, 422, "{bad}");
        }
        assert!(body_object(&json!({"path": "A", "colour": true})).unwrap_err().message.contains("colour"));
    }

    #[test]
    fn a_new_path_keeps_the_naming_rules() {
        assert!(check_path("Pump.Motor 1", "path").is_ok());
        for (bad, why) in [
            ("", "needs a path"),
            ("A..B", "empty segment"),
            ("A. B", "leading or trailing whitespace"),
            ("A.\"B\"", "contains '\"'"),
            ("_Spare", "reserved for system tags"),
            ("A._x", "reserved for system tags"),
        ] {
            let e = check_path(bad, "path").unwrap_err();
            assert_eq!(e.status, 422);
            assert!(e.message.contains(why), "{bad:?}: {}", e.message);
            assert_eq!(e.errors[0]["loc"], json!(["path"]));
        }
    }
}
