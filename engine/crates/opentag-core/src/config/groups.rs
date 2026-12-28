//! Tag groups of a device (TAG-14, TAG-15, API-24; D-480).
//!
//! The dotted tag name is the path: `Pump.Motor.Speed` lives in the groups `Pump` and `Pump.Motor`, and the OPC UA
//! NodeId and the payload name of a tag are made from that name, so nothing here changes them. A group **exists** when
//! one of these holds:
//!
//! * a tag name has it as a proper dotted prefix (the group is *implied*, as it always was);
//! * the device has a [`TagGroup`] object with that path (the group is *explicit*: it can be empty and has a
//!   description);
//! * an explicit group lies below it (its ancestors are implied).
//!
//! This module is the pure part: the rules a device's group objects must keep, and the list of a device's groups with
//! their counts. The edits are in `group_edit`.

use indexmap::IndexMap;

use super::models::{reserved_word, Channel, Device, TagGroup, RESERVED_GROUP, RESERVED_TAG_GROUPS};
use crate::pyfmt::{py_repr_list, py_repr_str};

/// The proper dotted prefixes of a name, shortest first: `A.B.T` -> `A`, `A.B`.
pub fn ancestors(name: &str) -> impl Iterator<Item = &str> {
    name.match_indices('.').map(move |(i, _)| &name[..i])
}

/// The part after the last dot (the whole path when it has none).
pub fn leaf(path: &str) -> &str {
    path.rsplit_once('.').map_or(path, |(_, l)| l)
}

/// The part before the last dot (empty at the device level).
pub fn parent(path: &str) -> &str {
    path.rsplit_once('.').map_or("", |(p, _)| p)
}

/// Is `name` (a tag name or a group path) inside the group `group`?
pub fn is_under(name: &str, group: &str) -> bool {
    name.len() > group.len() + 1 && name.starts_with(group) && name.as_bytes()[group.len()] == b'.'
}

/// What is wrong with the form of a group path, `None` when it is well formed. The naming rules of each segment
/// (whitespace, quotes, a leading `_`) are the tags' and are reported with them (`name_rule_problems`).
pub fn path_fault(path: &str) -> Option<String> {
    if path.is_empty() {
        return Some("a tag group needs a path".into());
    }
    if path.split('.').any(str::is_empty) {
        return Some(format!(
            "tag group {}: the path has an empty segment (a leading, trailing or doubled '.')",
            py_repr_str(path)
        ));
    }
    None
}

/// The rules of a device's group objects (run by `Device::validate`): a well-formed path, no path twice, no reserved
/// folder name, and no path that is also a tag or lies below one.
pub fn validate_groups(dev: &Device) -> Result<(), String> {
    if dev.groups.is_empty() {
        return Ok(());
    }
    let mut seen = std::collections::HashSet::new();
    let mut dupes: Vec<String> = Vec::new();
    for g in &dev.groups {
        if let Some(fault) = path_fault(&g.path) {
            return Err(format!("{}: {fault}", dev.id));
        }
        // a rate may be 0 (the group sets none) but not negative, as for a tag (D-512)
        if let Some(v) = g.scan_ms.filter(|v| *v < 0) {
            return Err(format!(
                "{}: tag group {}: a scan rate cannot be negative (got {v})",
                dev.id,
                py_repr_str(&g.path)
            ));
        }
        if !seen.insert(g.path.as_str()) {
            dupes.push(g.path.clone());
        }
        let first = g.path.split('.').next().unwrap_or("");
        if let Some(word) = reserved_word(first, &RESERVED_TAG_GROUPS) {
            let why = if word == RESERVED_GROUP {
                "the per-device diagnostics folder of the OPC UA server, D-046"
            } else {
                "system-tag folder, docs/spec/system-tags.md 3.2"
            };
            return Err(format!(
                "{}: tag group {} uses the reserved group name {} ({why})",
                dev.id,
                py_repr_str(&g.path),
                py_repr_str(word)
            ));
        }
    }
    dupes.sort();
    dupes.dedup();
    if !dupes.is_empty() {
        return Err(format!("{}: duplicate tag groups {}", dev.id, py_repr_list(&dupes)));
    }
    let tags: std::collections::HashSet<&str> = dev.tags.iter().map(|t| t.name.as_str()).collect();
    for g in &dev.groups {
        if let Some(tag) = std::iter::once(g.path.as_str()).chain(ancestors(&g.path)).find(|p| tags.contains(p)) {
            return Err(format!(
                "{}: {} is both a tag and a tag group (tag group {})",
                dev.id,
                py_repr_str(tag),
                py_repr_str(&g.path)
            ));
        }
    }
    // D-511: a tag that is not read cannot carry a write grant (the rule for a tag with `enabled: false`); say which
    // group switched it off, since the tag itself says `enabled`
    if dev.groups.iter().any(|g| !g.enabled) {
        let by_path: ByPath = dev.groups.iter().map(|g| (g.path.as_str(), g)).collect();
        for t in dev.tags.iter().filter(|t| t.write.is_some()) {
            if let Some(off) = disabled_by(&by_path, &t.name) {
                return Err(format!(
                    "{}#{}: write: only an enabled tag can be written, and the tag group {} is disabled",
                    dev.id,
                    t.name,
                    py_repr_str(off)
                ));
            }
        }
    }
    Ok(())
}

type ByPath<'a> = std::collections::HashMap<&'a str, &'a TagGroup>;

/// The outermost disabled group above the tag (or group) `name`, `None` when every group above it is enabled.
pub fn disabled_by<'a>(by_path: &ByPath<'a>, name: &str) -> Option<&'a str> {
    ancestors(name).find_map(|a| by_path.get(a).filter(|g| !g.enabled).map(|g| g.path.as_str()))
}

/// How many tags of the device are switched on, by themselves and by the groups above them.
pub fn enabled_tags(dev: &Device) -> usize {
    let on = dev.tags.iter().filter(|t| t.enabled);
    if dev.groups.iter().all(|g| g.enabled) {
        return on.count();
    }
    let by_path: ByPath = dev.groups.iter().map(|g| (g.path.as_str(), g)).collect();
    on.filter(|t| disabled_by(&by_path, &t.name).is_none()).count()
}

/// The nearest group above `name` that sets a scan rate, with its path (0 and absent set none).
pub fn rate_from<'a>(by_path: &ByPath<'a>, name: &str) -> Option<(i64, &'a str)> {
    let up: Vec<&str> = ancestors(name).collect();
    up.iter()
        .rev()
        .find_map(|a| by_path.get(a).and_then(|g| g.scan_ms.filter(|v| *v != 0).map(|v| (v, g.path.as_str()))))
}

/// Does any group object of the device carry a switch or a rate? (Otherwise [`fold_device`] has nothing to do.)
fn has_effect(dev: &Device) -> bool {
    dev.groups.iter().any(|g| !g.enabled || g.scan_ms.is_some_and(|v| v != 0))
}

/// The tags of the device as the engine reads them (D-511, D-512): a tag under a disabled group gets `enabled: false`,
/// and a tag with no scan rate of its own (absent or 0) gets the rate of the nearest group above it that sets one.
/// Everything that asks whether a tag is read, and how often, then asks the tag, exactly as for a tag that says it
/// itself: the planner's scan classes, the subscriptions of the push path, the tag store, the northbound interfaces,
/// the checks. The group objects stay on the device (the OPC UA folders). Files are never written from this view.
pub fn fold_device(dev: &mut Device) {
    if !has_effect(dev) {
        return;
    }
    let groups = dev.groups.clone();
    let by_path: ByPath = groups.iter().map(|g| (g.path.as_str(), g)).collect();
    for t in &mut dev.tags {
        if disabled_by(&by_path, &t.name).is_some() {
            t.enabled = false;
        }
        if t.scan_ms.is_none_or(|v| v == 0) {
            if let Some((ms, _)) = rate_from(&by_path, &t.name) {
                t.scan_ms = Some(ms);
            }
        }
    }
}

/// What the group objects of a device do (D-511, D-512), for `check`: `(disabled groups, tags they switch off, groups
/// that set a scan rate)`. Counted from the group objects, so it holds for a device that was folded too.
pub fn group_effects(dev: &Device) -> (usize, usize, usize) {
    let by_path: ByPath = dev.groups.iter().map(|g| (g.path.as_str(), g)).collect();
    let off = dev.groups.iter().filter(|g| !g.enabled).count();
    let tags = if off == 0 { 0 } else { dev.tags.iter().filter(|t| disabled_by(&by_path, &t.name).is_some()).count() };
    (off, tags, dev.groups.iter().filter(|g| g.scan_ms.is_some_and(|v| v != 0)).count())
}

/// [`fold_device`] over a list of channels.
pub fn fold_channels(channels: &[Channel]) -> Vec<Channel> {
    channels
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.devices.iter_mut().for_each(fold_device);
            c
        })
        .collect()
}

/// Tag names that are also a group because another tag lies below them (`Pump` next to `Pump.Speed`), in file order.
/// Such a project loaded before group objects existed, so this is a warning, not an error: the OPC UA server gives
/// the tag a node and leaves out the tags below it. (A group *object* with the name of a tag is an error.)
pub fn tag_group_clashes(dev: &Device) -> Vec<String> {
    let groups: std::collections::HashSet<&str> = dev.tags.iter().flat_map(|t| ancestors(&t.name)).collect();
    if groups.is_empty() {
        return Vec::new();
    }
    dev.tags.iter().filter(|t| groups.contains(t.name.as_str())).map(|t| t.name.clone()).collect()
}

/// The load warning for [`tag_group_clashes`], one line per device.
pub fn clash_warnings(channels: &[Channel]) -> Vec<String> {
    channels
        .iter()
        .flat_map(|c| c.devices.iter())
        .filter_map(|d| {
            let names = tag_group_clashes(d);
            (!names.is_empty()).then(|| {
                format!(
                    "{}: {} {} both a tag and a tag group; the OPC UA server leaves out the tags below such a name. Rename the tag or the group",
                    d.id,
                    py_repr_list(&names),
                    if names.len() == 1 { "is" } else { "are" }
                )
            })
        })
        .collect()
}

/// One group of a device, as the API lists it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GroupInfo {
    pub path: String,
    /// The last segment of the path.
    pub name: String,
    /// The path of the group it is in (empty at the device level).
    pub parent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The device has a group object for it (otherwise the group exists only through the names below it).
    pub explicit: bool,
    /// Tags directly in the group.
    pub tags: usize,
    /// Tags in the group and in every group below it.
    pub total_tags: usize,
    /// Groups directly in the group.
    pub groups: usize,
    /// The group's own switch (D-511): `false` stops the tags in and below it from being read.
    pub enabled: bool,
    /// The group's own scan rate, when it sets one (D-512).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan_ms: Option<i64>,
    /// `enabled` of the group and of every group above it: whether its tags are read, device and channel aside.
    pub effective_enabled: bool,
    /// The rate its tags without one of their own get: this group's, else the nearest group above that sets one.
    /// Absent: the device's `scan_ms`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_scan_ms: Option<i64>,
}

/// Every group of the device, implied and explicit, in the order the file first names them (a group always after the
/// group it is in).
pub fn group_infos(dev: &Device) -> Vec<GroupInfo> {
    let mut out: IndexMap<String, GroupInfo> = IndexMap::new();
    fn slot<'a>(out: &'a mut IndexMap<String, GroupInfo>, path: &str) -> &'a mut GroupInfo {
        if !out.contains_key(path) {
            if !parent(path).is_empty() {
                slot(out, parent(path)).groups += 1;
            }
            out.insert(
                path.to_string(),
                GroupInfo {
                    path: path.to_string(),
                    name: leaf(path).to_string(),
                    parent: parent(path).to_string(),
                    description: None,
                    explicit: false,
                    tags: 0,
                    total_tags: 0,
                    groups: 0,
                    enabled: true,
                    scan_ms: None,
                    effective_enabled: true,
                    effective_scan_ms: None,
                },
            );
        }
        out.get_mut(path).expect("just inserted")
    }
    for tag in &dev.tags {
        for g in ancestors(&tag.name) {
            slot(&mut out, g).total_tags += 1;
        }
        if !parent(&tag.name).is_empty() {
            slot(&mut out, parent(&tag.name)).tags += 1;
        }
    }
    for g in &dev.groups {
        if path_fault(&g.path).is_some() {
            continue;
        }
        let info = slot(&mut out, &g.path);
        info.explicit = true;
        info.description = g.description.clone().filter(|d| !d.is_empty());
        info.enabled = g.enabled;
        info.scan_ms = g.scan_ms.filter(|v| *v != 0);
    }
    let by_path: ByPath = dev.groups.iter().map(|g| (g.path.as_str(), g)).collect();
    for info in out.values_mut() {
        info.effective_enabled = info.enabled && disabled_by(&by_path, &info.path).is_none();
        info.effective_scan_ms = info.scan_ms.or_else(|| rate_from(&by_path, &info.path).map(|(v, _)| v));
    }
    out.into_values().collect()
}

/// The group at `path`, `None` when the device has no such group.
pub fn group_info(dev: &Device, path: &str) -> Option<GroupInfo> {
    group_infos(dev).into_iter().find(|g| g.path == path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DType, Tag};

    fn device(tags: &[&str], groups: &[(&str, Option<&str>)]) -> Device {
        let tags = tags.iter().map(|n| Tag::new(n, "400001", DType::Int16)).collect();
        let mut d = Device::new("Plant A/PLC1", "Plant A", "PLC1", "modbus_tcp", "192.0.2.1", 502, tags);
        d.groups =
            groups.iter().map(|(p, d)| TagGroup { description: d.map(str::to_string), ..TagGroup::new(p) }).collect();
        d
    }

    #[test]
    fn names_split_into_groups() {
        assert_eq!(ancestors("A.B.T").collect::<Vec<_>>(), ["A", "A.B"]);
        assert_eq!(ancestors("T").count(), 0);
        assert_eq!((leaf("A.B"), parent("A.B"), leaf("A"), parent("A")), ("B", "A", "A", ""));
        assert!(is_under("A.B", "A") && is_under("A.B.C", "A") && !is_under("A", "A") && !is_under("AB.C", "A"));
        assert!(!is_under("A.", "A.") && is_under("A.B.C", "A.B"));
    }

    #[test]
    fn a_device_without_group_objects_is_valid_and_serialized_as_before() {
        let d = device(&["Pump.Speed", "Level"], &[]);
        assert!(d.validate().is_ok());
        let text = serde_json::to_string(&d).unwrap();
        assert!(!text.contains("groups"), "{text}");
        let back: Device = serde_json::from_str(&text).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn an_empty_group_and_a_description_survive_a_round_trip() {
        let d = device(&["Pump.Speed"], &[("Spare", None), ("Pump", Some("Raw water pump")), ("Pump.Motor", None)]);
        d.validate().unwrap();
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(
            v["groups"],
            serde_json::json!([{"path": "Spare"}, {"path": "Pump", "description": "Raw water pump"}, {"path": "Pump.Motor"}])
        );
        let back: Device = serde_json::from_value(v).unwrap();
        assert_eq!(back.groups, d.groups);
    }

    #[test]
    fn malformed_colliding_and_reserved_group_objects_are_refused() {
        let bad = |tags: &[&str], groups: &[(&str, Option<&str>)]| device(tags, groups).validate().unwrap_err();
        assert!(bad(&[], &[("", None)]).contains("a tag group needs a path"));
        for path in [".A", "A.", "A..B"] {
            assert!(bad(&[], &[(path, None)]).contains("empty segment"), "{path}");
        }
        assert!(bad(&[], &[("A", None), ("B", None), ("A", Some("x"))]).contains("duplicate tag groups ['A']"));
        let e = bad(&["Pump"], &[("Pump", None)]);
        assert!(e.contains("Plant A/PLC1: 'Pump' is both a tag and a tag group"), "{e}");
        // a group below a tag makes the tag a group too
        let e = bad(&["Pump"], &[("Pump.Motor", None)]);
        assert!(e.contains("'Pump' is both a tag and a tag group (tag group 'Pump.Motor')"), "{e}");
        assert!(bad(&[], &[("_System", None)]).contains("reserved group name '_System'"));
        assert!(bad(&[], &[("_statistics.X", None)]).contains("reserved group name '_Statistics'"));
        // an unknown key in a group object is refused like everywhere else in the project
        let e = serde_json::from_value::<TagGroup>(serde_json::json!({"path": "A", "colour": "red"})).unwrap_err();
        assert!(e.to_string().contains("unknown field"), "{e}");
    }

    #[test]
    fn a_tag_that_is_also_an_implied_group_is_a_warning_not_an_error() {
        let d = device(&["Pump", "Pump.Speed", "Level"], &[]);
        assert!(d.validate().is_ok(), "such a project loaded before and still does");
        assert_eq!(tag_group_clashes(&d), ["Pump"]);
        let ch = Channel {
            name: "Plant A".into(),
            enabled: true,
            description: None,
            devices: vec![d, device(&["A.B"], &[])],
        };
        let w = clash_warnings(&[ch]);
        assert_eq!(w.len(), 1);
        assert!(w[0].starts_with("Plant A/PLC1: ['Pump'] is both a tag and a tag group"), "{w:?}");
    }

    #[test]
    fn the_groups_of_a_device_come_from_names_and_objects_together() {
        let d = device(
            &["Pump.Motor.Speed", "Pump.Motor.Current", "Pump.Run", "Level"],
            &[("Pump", Some("Raw water pump")), ("Spare.Deep", None)],
        );
        let g = group_infos(&d);
        let row = |p: &str| g.iter().find(|x| x.path == p).unwrap().clone();
        assert_eq!(
            g.iter().map(|x| x.path.as_str()).collect::<Vec<_>>(),
            ["Pump", "Pump.Motor", "Spare", "Spare.Deep"]
        );
        let pump = row("Pump");
        assert_eq!((pump.tags, pump.total_tags, pump.groups, pump.explicit), (1, 3, 1, true));
        assert_eq!(pump.description.as_deref(), Some("Raw water pump"));
        let motor = row("Pump.Motor");
        assert_eq!(
            (motor.name.as_str(), motor.parent.as_str(), motor.tags, motor.total_tags, motor.explicit),
            ("Motor", "Pump", 2, 2, false)
        );
        // an empty group exists, and so does the group above it
        assert_eq!((row("Spare").explicit, row("Spare").groups, row("Spare.Deep").explicit), (false, 1, true));
        assert_eq!(row("Spare.Deep").total_tags, 0);
        assert!(group_info(&d, "Nope").is_none());
    }
}
