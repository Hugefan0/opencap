//! The address space of a project, one level at a time (`GET /api/v1/browse`, UI-08, D-775): channels, devices, groups and tags,
//! with the derived tags where they appear and, when asked for, the system tags of the running node. A request walks one level,
//! or searches; nothing but the project itself is kept, which is shared.

use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{json, Value as Json};

use super::derived::{virtual_channels, DRIVER as DERIVED};
use super::groups::is_under;
use super::history_tags::is_read;
use super::models::RESERVED_DEVICE_NAMES as SYSTEM_FOLDERS;
use super::{Channel, Device, ProjectV2, Stations};

/// The entries of a page: by default.
const PAGE: usize = 500;

/// What is asked.
#[derive(Debug, Clone, Default)]
pub struct BrowseQuery {
    /// Empty: the channels. `Channel`, `Channel/Device`, `Channel/Device/Group.Inner`, and a folder of system tags at any of them:
    /// `Channel/Device/_System`.
    pub path: String,
    /// Only the tags with this in their path or description, from all levels below `path`.
    pub q: Option<String>,
    /// All tags below `path`, whatever their level.
    pub all: bool,
    /// Only what is of these stations; `None`: all there is.
    pub only: Option<&'static Stations>,
    pub limit: Option<usize>,
    pub offset: usize,
}

/// A system tag of the running node: its path (`Channel.Device._System._Error`) and dtype.
pub type SystemTag = (String, &'static str);

/// The system tags that a request can be about begin with this. A search or a list of all looks at the levels below too.
pub fn system_prefixes(query: &BrowseQuery) -> Vec<String> {
    let at = At::new(&query.path);
    let base = at.dotted();
    if let Some(folder) = at.system {
        return vec![format!("{base}{folder}.")];
    }
    if query.lists_tags() {
        return vec![base];
    }
    if at.group.is_some() {
        return Vec::new();
    }
    SYSTEM_FOLDERS.iter().map(|folder| format!("{base}{folder}.")).collect()
}

impl BrowseQuery {
    fn needle(&self) -> Option<String> {
        self.q.as_deref().map(str::trim).filter(|q| !q.is_empty()).map(str::to_lowercase)
    }

    fn lists_tags(&self) -> bool {
        self.all || self.needle().is_some()
    }
}

/// Where a path is.
#[derive(Debug, Default, PartialEq)]
struct At<'a> {
    channel: Option<&'a str>,
    device: Option<&'a str>,
    /// The name of a group may have a `/` in it, that of a channel and a device not.
    group: Option<&'a str>,
    /// `_System` or `_Statistics` with what follows it, below whichever of the others there are.
    system: Option<&'a str>,
}

impl<'a> At<'a> {
    fn new(path: &'a str) -> Self {
        let mut at = Self::default();
        for (level, part) in path.splitn(3, '/').filter(|part| !part.is_empty()).enumerate() {
            let is_system = SYSTEM_FOLDERS.iter().any(|folder| part == *folder || is_under(part, folder));
            match level {
                _ if at.system.is_some() => at.group = Some(part),
                _ if is_system => at.system = Some(part),
                0 => at.channel = Some(part),
                1 => at.device = Some(part),
                _ => at.group = Some(part),
            }
        }
        at
    }

    /// The beginning of the paths of the system tags here: `Channel.Device.`.
    fn dotted(&self) -> String {
        [self.channel, self.device].into_iter().flatten().map(|name| format!("{name}.")).collect()
    }

    /// The beginning of the paths of what is below here, as browse writes them.
    fn slashed(&self) -> String {
        [self.channel, self.device].into_iter().flatten().map(|name| format!("{name}/")).collect()
    }
}

/// One page of what was found: it counts all and keeps those of the page.
struct Found {
    offset: usize,
    limit: usize,
    total: usize,
    items: Vec<Json>,
}

impl Found {
    fn add(&mut self, item: impl FnOnce() -> Json) {
        if self.total >= self.offset && self.items.len() < self.limit {
            self.items.push(item());
        }
        self.total += 1;
    }
}

#[derive(Debug)]
pub struct Browse {
    revision: String,
    project: Option<Arc<ProjectV2>>,
    /// The derived tags, in the channels they appear in, which can be channels of the project.
    derived: Vec<Channel>,
}

impl Browse {
    pub fn new(revision: String, project: Option<Arc<ProjectV2>>) -> Self {
        let derived = project.as_deref().map_or_else(Vec::new, |p| virtual_channels(&p.derived));
        Self { revision, project, derived }
    }

    fn channels(&self) -> impl Iterator<Item = &Channel> {
        self.project.iter().flat_map(|p| p.channels.iter()).chain(&self.derived)
    }

    /// `{path, items, total, limit, offset, revision}`, or `None` when nothing is at the path. `system`: the system tags that
    /// [`system_prefixes`] names, none when they are not wanted.
    pub fn page(&self, query: &BrowseQuery, system: &[SystemTag]) -> Option<Json> {
        let at = At::new(&query.path);
        let sees = |channel: &str| query.only.is_none_or(|only| only.show(channel));
        if at.channel.is_some_and(|name| !sees(name))
            || (at.channel.is_none() && at.system.is_some() && query.only.is_some())
        {
            return None;
        }
        let limit = query.limit.unwrap_or(PAGE);
        let mut found = Found { offset: query.offset, limit, total: 0, items: Vec::new() };
        let here = || self.channels().filter(|c| sees(&c.name) && at.channel.is_none_or(|name| c.name == name));
        if at.channel.is_some() && here().next().is_none() {
            return None;
        }
        let devices = || {
            here()
                .flat_map(|c| c.devices.iter().map(move |d| (c, d)))
                .filter(|(_, d)| at.device.is_none_or(|name| d.name == name))
        };
        if at.device.is_some() && devices().next().is_none() {
            return None;
        }
        if at.system.is_some() && at.group.is_some() {
            return None;
        }
        if query.lists_tags() {
            let needle = query.needle();
            let has = |text: &str| needle.as_deref().is_none_or(|needle| text.to_lowercase().contains(needle));
            if at.system.is_none() {
                for (channel, device) in devices() {
                    for tag in device.tags.iter().filter(|t| at.group.is_none_or(|group| is_under(&t.name, group))) {
                        // most searches do not match, so the path is put together only once
                        let path = format!("{}/{}", device.id, tag.name);
                        if has(&path) || tag.description.as_deref().is_some_and(has) {
                            found.add(|| tag_json(channel, device, tag, path));
                        }
                    }
                }
            }
            for (path, dtype) in system.iter().filter(|(path, _)| has(path) && self.shows(path, query.only)) {
                found.add(|| system_json(path, dtype));
            }
        } else if let Some(folder) = at.system {
            system_level(&mut found, &at, folder, system)?;
        } else {
            match (at.channel, at.device) {
                (None, _) => {
                    let mut by_name: IndexMap<&str, Vec<&Channel>> = IndexMap::new();
                    for channel in here() {
                        by_name.entry(&channel.name).or_default().push(channel);
                    }
                    for (name, parts) in by_name {
                        found.add(|| channel_json(name, &parts));
                    }
                }
                (Some(_), None) => devices().for_each(|(channel, device)| found.add(|| device_json(channel, device))),
                (Some(_), Some(_)) => group_level(&mut found, devices().next()?, at.group)?,
            }
            if at.group.is_none() && (at.channel.is_some() || query.only.is_none()) {
                for folder in SYSTEM_FOLDERS {
                    let below = format!("{}{folder}.", at.dotted());
                    let tags = system.iter().filter(|(path, _)| path.starts_with(&below)).count();
                    if tags > 0 {
                        found.add(|| folder_json(folder, format!("{}{folder}", at.slashed()), tags));
                    }
                }
            }
        }
        Some(
            json!({"path": query.path, "items": found.items, "total": found.total, "limit": limit, "offset": query.offset,
                    "revision": self.revision}),
        )
    }

    /// Whether somebody who sees only some stations sees this system tag: those of the node are of no station.
    fn shows(&self, path: &str, only: Option<&Stations>) -> bool {
        let Some(only) = only else { return true };
        // the name of a channel can have a dot in it, so the path is not taken apart; it is compared with the names there are
        self.channels().any(|c| {
            only.show(&c.name) && is_under(path, &c.name) && {
                let rest = &path[c.name.len() + 1..];
                SYSTEM_FOLDERS.iter().any(|folder| is_under(rest, folder))
                    || c.devices.iter().any(|d| is_under(rest, &d.name))
            }
        })
    }
}

fn channel_json(name: &str, parts: &[&Channel]) -> Json {
    let devices = || parts.iter().flat_map(|c| c.devices.iter());
    json!({"kind": "channel", "name": name, "path": name, "enabled": parts.iter().any(|c| c.enabled),
           "devices": devices().count(), "tags": devices().map(|d| d.tags.len()).sum::<usize>()})
}

fn device_json(channel: &Channel, device: &Device) -> Json {
    json!({"kind": "device", "name": device.name, "path": device.id, "driver": device.driver,
           "enabled": channel.enabled && device.enabled, "tags": device.tags.len()})
}

fn tag_json(channel: &Channel, device: &Device, tag: &super::Tag, path: String) -> Json {
    let mut item = json!({"kind": "tag", "name": tag.name.rsplit_once('.').map_or(&*tag.name, |(_, leaf)| leaf), "path": path,
                          "dtype": tag.dtype, "enabled": channel.enabled && is_read(device, tag)});
    if device.driver != DERIVED {
        item["address"] = json!(tag.address);
    }
    if let Some(text) = tag.description.as_deref().filter(|text| !text.is_empty()) {
        item["description"] = json!(text);
    }
    item
}

fn system_json(path: &str, dtype: &str) -> Json {
    let name = path.rsplit_once('.').map_or(path, |(_, leaf)| leaf);
    json!({"kind": "tag", "name": name, "path": path, "dtype": dtype, "enabled": true, "system": true})
}

fn folder_json(name: &str, path: String, tags: usize) -> Json {
    json!({"kind": "group", "name": name, "path": path, "tags": tags, "system": true})
}

/// The groups directly in `group` (or in the device) and then its tags; `None` when there is no such group.
fn group_level(found: &mut Found, (channel, device): (&Channel, &Device), group: Option<&str>) -> Option<()> {
    let below = |name: &str| match group {
        None => Some(0),
        Some(group) => is_under(name, group).then_some(group.len() + 1),
    };
    let mut groups: IndexMap<&str, usize> = IndexMap::new();
    let mut exists = group.is_none();
    for object in &device.groups {
        exists |= Some(object.path.as_str()) == group;
        if let Some(start) = below(&object.path) {
            exists = true;
            groups.entry(object.path[start..].split('.').next().unwrap_or_default()).or_default();
        }
    }
    let mut tags = Vec::new();
    for tag in &device.tags {
        let Some(start) = below(&tag.name) else { continue };
        exists = true;
        match tag.name[start..].split_once('.') {
            Some((inner, _)) => *groups.entry(inner).or_default() += 1,
            None => tags.push(tag),
        }
    }
    let above = group.map_or_else(String::new, |group| format!("{group}."));
    for (name, tags) in groups {
        found.add(
            || json!({"kind": "group", "name": name, "path": format!("{}/{above}{name}", device.id), "tags": tags}),
        );
    }
    for tag in tags {
        found.add(|| tag_json(channel, device, tag, format!("{}/{}", device.id, tag.name)));
    }
    exists.then_some(())
}

/// The folders directly in a folder of system tags, and then its tags.
fn system_level(found: &mut Found, at: &At, folder: &str, system: &[SystemTag]) -> Option<()> {
    let above = format!("{}{folder}.", at.dotted());
    let mut folders: IndexMap<&str, usize> = IndexMap::new();
    let mut tags = Vec::new();
    for (path, dtype) in system {
        let Some(rest) = path.strip_prefix(&above) else { continue };
        match rest.split_once('.') {
            Some((inner, _)) => *folders.entry(inner).or_default() += 1,
            None => tags.push((path, dtype)),
        }
    }
    if folders.is_empty() && tags.is_empty() {
        return None;
    }
    for (name, count) in folders {
        found.add(|| folder_json(name, format!("{}{folder}.{name}", at.slashed()), count));
    }
    for (path, dtype) in tags {
        found.add(|| system_json(path, dtype));
    }
    Some(())
}

#[cfg(test)]
mod tests;
