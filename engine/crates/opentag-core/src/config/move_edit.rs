//! Another name for a channel or a device, and a device in another channel (D-765).
//!
//! Every path below it changes, so everything that names one follows in the same version, or the change is refused with
//! the list of what is in the way (the rule of [`references`](super::references)):
//!
//! * alarms, derived tags, streams and log groups are rewritten, `select` entries by their text up to the name; one that
//!   would lose a tag, or stop keeping one out, refuses;
//! * the virtual devices of derived tags are below a channel, so they go with it;
//! * of the node's settings, the maps of the Modbus, IEC 104 and DNP3 servers and `sparkplug.devices` follow;
//! * a write grant never does (RFC 0002 section 14.2): a device that can be written to is refused;
//! * who has access to the station of that name has it at the new one ([`StationAccess`]).
//!
//! What is outside of the configuration cannot follow: the answer says in its warnings what other programs will see.

use serde_json::{json, Value as Json};

use super::audit::Actor;
use super::change::{thing_name, Applied};
use super::loader::node_from_text;
use super::models::{Device, PollerConfig};
use super::node_text;
use super::project_doc::{channels_mut, list_mut, locate, names};
use super::references::{has_wildcard, reference, rewrite, Moving, Renames};
use super::writes::WriteFailure;
use super::{default_topic, ids_text};

/// How the name of a channel or a device is changed.
#[derive(Clone, Copy, Default)]
pub struct Rename<'a> {
    /// Say what would happen, and change nothing.
    pub dry_run: bool,
    /// Who has access by station. `None`: the caller knows of no accounts.
    pub access: Option<&'a dyn StationAccess>,
}

/// The accounts whose access is given by station, for a channel that gets another name.
pub trait StationAccess {
    /// How many accounts have access at `old`. `Err` when it cannot move to `new`.
    fn having(&self, old: &str, new: &str) -> Result<usize, WriteFailure>;

    /// Move it, and call `record`, which writes the audit entry of the channel, before it is in force. On an `Err` nobody's access
    /// has changed.
    fn follow(
        &self,
        actor: &Actor,
        old: &str,
        new: &str,
        record: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), WriteFailure>;
}

/// Makes something else that belongs to a change, and calls what it is given to write the audit entry of the change.
pub(super) type Along<'a> = &'a dyn Fn(&dyn Fn() -> Result<(), String>) -> Result<(), WriteFailure>;

/// What a rename is about.
#[derive(Clone, Copy)]
enum What<'a> {
    Channel(&'a str),
    /// By its id.
    Device(&'a str),
}

impl<'a> What<'a> {
    /// What every path begins with, before the `/`.
    fn prefix(self) -> &'a str {
        match self {
            Self::Channel(name) => name,
            Self::Device(id) => id,
        }
    }

    fn describe(self) -> String {
        match self {
            Self::Channel(name) => format!("the channel {name:?}"),
            Self::Device(id) => format!("the device {id:?}"),
        }
    }
}

/// The rules for a new name that hold for a rename only: a name with a wildcard in it is taken for a pattern where it is
/// put into a `select`.
pub(super) fn check_name(name: &str) -> Result<(), WriteFailure> {
    if has_wildcard(name) {
        return Err(WriteFailure::invalid("'*' and '?' are not allowed in a new name", &["name"]));
    }
    Ok(())
}

/// The channel `old` is `new` from now on, with all that is in it. `node` is the text of the settings.
pub(super) fn rename_channel(doc: &mut Json, node: &str, old: &str, new: &str) -> Result<Moved, WriteFailure> {
    if channels_mut(doc).iter().any(|c| c["name"] == json!(new)) {
        return Err(WriteFailure::new(409, format!("channel {new:?} already exists")));
    }
    let ci = channels_mut(doc)
        .iter()
        .position(|c| c["name"] == json!(old))
        .ok_or_else(|| WriteFailure::new(404, format!("unknown channel {old:?}")))?;
    let moved = follow(doc, node, What::Channel(old), new)?;
    let channel = &mut channels_mut(doc)[ci];
    channel["name"] = json!(new);
    for dev in channel["devices"].as_array_mut().into_iter().flatten() {
        dev["id"] = json!(format!("{new}/{}", dev["name"].as_str().unwrap_or_default()));
        dev["channel"] = json!(new);
    }
    Ok(moved)
}

/// The device `id` is `channel/name` from now on.
pub(super) fn move_device(
    doc: &mut Json,
    node: &str,
    id: &str,
    channel: &str,
    name: &str,
) -> Result<Moved, WriteFailure> {
    let new = format!("{channel}/{name}");
    if locate(doc, &new).is_ok() {
        return Err(WriteFailure::new(409, format!("device {new:?} already exists")));
    }
    let to = channels_mut(doc)
        .iter()
        .position(|c| c["name"] == json!(channel))
        .ok_or_else(|| WriteFailure::invalid(format!("unknown channel {channel:?}"), &["channel"]))?;
    let (ci, di) = locate(doc, id)?;
    let moved = follow(doc, node, What::Device(id), &new)?;
    let dev = &mut doc["channels"][ci]["devices"][di];
    dev["id"] = json!(new);
    dev["name"] = json!(name);
    dev["channel"] = json!(channel);
    if to != ci {
        let dev = list_mut(&mut doc["channels"][ci], "devices").remove(di);
        list_mut(&mut doc["channels"][to], "devices").push(dev);
    }
    Ok(moved)
}

/// What followed a new name.
pub(super) struct Moved {
    updated: Vec<Json>,
    warnings: Vec<String>,
    /// The text of the settings, when something in them followed.
    node: Option<String>,
    comments_lost: bool,
}

impl Moved {
    pub(super) fn into_applied(self, before: Json, after: Json) -> Applied {
        Applied {
            warnings: self.warnings,
            references_updated: self.updated,
            node: self.node,
            comments_lost: self.comments_lost,
            ..Applied::changed(before, after)
        }
    }
}

/// A device whose path changes, as the project has it, and its new id.
struct Mover {
    device: Json,
    id: String,
    new_id: String,
}

fn movers(doc: &Json, old: &str, new: &str) -> Vec<Mover> {
    let devices = doc["channels"].as_array().into_iter().flatten().flat_map(|c| c["devices"].as_array()).flatten();
    devices
        .filter_map(|dev| {
            let id = dev["id"].as_str()?;
            let new_id = moved_path(id, old, new, '/').or_else(|| (id == old).then(|| new.to_string()))?;
            Some(Mover { device: dev.clone(), id: id.into(), new_id })
        })
        .collect()
}

/// `path` with `new` in the place of `old`, when it is below it.
fn moved_path(path: &str, old: &str, new: &str, separator: char) -> Option<String> {
    let rest = path.strip_prefix(old)?;
    rest.starts_with(separator).then(|| format!("{new}{rest}"))
}

/// A `select` entry after the rename, when its text names what is renamed; what follows the name may be a pattern.
fn moved_entry(entry: &str, old: &str, new: &str) -> Option<String> {
    if has_wildcard(old) {
        return None; // the text of a pattern is no name
    }
    let (head, body) = match entry.split_once(':') {
        Some(("event", _)) => return None,
        Some((kind @ ("group" | "device"), body)) => (format!("{kind}:"), body),
        _ => (String::new(), entry),
    };
    let body = moved_path(body, old, new, '/').or_else(|| (body == old).then(|| new.to_string()))?;
    Some(format!("{head}{body}"))
}

/// Put the new name wherever the project and the settings have the old one, but for the channel or the device itself.
fn follow(doc: &mut Json, node: &str, what: What<'_>, new: &str) -> Result<Moved, WriteFailure> {
    let old = what.prefix();
    let movers = movers(doc, old, new);
    let mut blocked: Vec<Json> = movers.iter().flat_map(grants_of).collect();

    // the virtual devices of the derived tags are in the channel too, and what names their tags follows with the rest
    let mut derived = Vec::new();
    for spec in doc.get_mut("derived").and_then(Json::as_array_mut).into_iter().flatten() {
        let path = spec["path"].as_str().unwrap_or_default().to_string();
        if let Some(to) = moved_path(&path, old, new, '/') {
            spec["path"] = json!(to);
            derived.push((spec["id"].as_str().unwrap_or("?").to_string(), path, to));
        }
    }
    let of_devices = movers.iter().flat_map(|m| {
        names(&m.device, "tags", "name").into_iter().map(|tag| Moving::of(&m.id, &tag, &m.new_id, tag.clone()))
    });
    let of_derived = derived.iter().filter_map(|(_, from, to)| {
        let ((id, tag), (new_id, _)) = (split_tag(from)?, split_tag(to)?);
        Some(Moving::of(id, tag, new_id, tag.to_string()))
    });
    let whole = match what {
        What::Channel(_) => "the channel",
        What::Device(_) => "the device",
    };
    let totals = totals_that_restart(doc, old);
    let found = rewrite(
        doc,
        &Renames {
            path: &|path| moved_path(path, old, new, '/'),
            entry: &|entry| moved_entry(entry, old, new),
            tags: of_devices.chain(of_derived).collect(),
            whole: Some(whole),
        },
    );
    blocked.extend(found.blocked);
    if !blocked.is_empty() {
        return Err(WriteFailure {
            status: 409,
            message: format!(
                "{} cannot get another name: {} thing(s) stand in the way; nothing was changed",
                what.describe(),
                blocked.len()
            ),
            errors: blocked,
        });
    }
    let mut updated: Vec<Json> =
        derived.iter().map(|(id, from, to)| followed("derived tag", id, "path", from, to)).collect();
    updated.extend(found.followed.updated);
    let mut warnings = found.followed.warnings;
    warnings.extend(texts_that_mention(doc, old));
    warnings.extend(totals);

    let settings = node_from_text(node).map_err(|e| WriteFailure::new(409, e.to_string()))?;
    let (text, comments_lost) = follow_in_settings(node, old, new, &mut updated)?;
    warnings.extend(seen_outside(doc, &settings, &movers, old, new));
    Ok(Moved { updated, warnings, node: text, comments_lost })
}

fn followed(kind: &str, id: &str, field: &str, from: &str, to: &str) -> Json {
    json!({"kind": kind, "id": id, "field": field, "from": from, "to": to})
}

/// `Channel/Device/Tag` as the id of the device and the name of the tag.
fn split_tag(path: &str) -> Option<(&str, &str)> {
    let (at, _) = path.match_indices('/').nth(1)?;
    Some((&path[..at], &path[at + 1..]))
}

/// The write grants of a device: each has to be taken away by whoever may, and given again under the new name.
fn grants_of(mover: &Mover) -> Vec<Json> {
    let refuse = |name: &str, field: &str, tag: Option<&str>| {
        let key = if tag.is_some() { "tags" } else { "devices" };
        let msg = format!(
            "{} has a write grant, which does not move to another name: take it away, make the change, and give it again",
            thing_name(&mover.id, tag)
        );
        reference(key, name, field, msg, "write_grant")
    };
    let has = |thing: &Json, field: &str| thing.get(field).is_some_and(|grant| !grant.is_null());
    let mut out = Vec::new();
    if has(&mover.device, "writes") {
        out.push(refuse(&mover.id, "writes", None));
    }
    for tag in mover.device["tags"].as_array().into_iter().flatten().filter(|tag| has(tag, "write")) {
        let name = tag["name"].as_str().unwrap_or_default();
        out.push(refuse(&thing_name(&mover.id, Some(name)), "write", Some(name)));
    }
    out
}

/// A template, a jq program or a script is not parsed: one that has the old name in it is looked at by a person.
fn texts_that_mention(doc: &Json, old: &str) -> Vec<String> {
    let dotted = old.replace('/', ".");
    let mentions = |stream: &&Json| {
        let texts = ["template", "program", "source"].iter().filter_map(|key| stream["shape"][*key].as_str());
        texts.into_iter().any(|text| text.contains(old) || text.contains(&dotted))
    };
    let streams = doc["streams"].as_array().into_iter().flatten().filter(mentions);
    let warning = |stream: &Json| {
        format!(
            "stream {}: the text of its shape mentions {old:?}; it was not changed, check that it still means the right thing",
            stream["id"].as_str().unwrap_or("?")
        )
    };
    streams.map(warning).collect()
}

/// The total of a totalizer is one of its rate input, by its path: under another path it starts again.
fn totals_that_restart(doc: &Json, old: &str) -> Option<String> {
    let restarts = |spec: &&Json| {
        let rate = spec["rate"].as_str().and_then(|name| spec["inputs"][name].as_str());
        spec["kind"] == "totalizer" && rate.is_some_and(|path| moved_path(path, old, "", '/').is_some())
    };
    let specs = doc["derived"].as_array().into_iter().flatten().filter(restarts);
    let ids: Vec<String> = specs.filter_map(|spec| spec["id"].as_str().map(str::to_string)).collect();
    (!ids.is_empty()).then(|| {
        format!(
            "the totals of {} start again at 0, because the path of what they add up changes: note them, and set them after the reload",
            ids_text(&ids)
        )
    })
}

/// The settings that name a tag as `<channel>.<device>.<tag>`, each a server with a map.
const MAPS: [&str; 3] = ["modbus_server", "iec104_server", "dnp3_server"];

/// The text of the settings with the new name, `None` when they do not have the old one, and whether comments were lost.
fn follow_in_settings(
    text: &str,
    old: &str,
    new: &str,
    updated: &mut Vec<Json>,
) -> Result<(Option<String>, bool), WriteFailure> {
    let cannot = |why: String| WriteFailure::new(409, why);
    let (old_dotted, new_dotted) = (old.replace('/', "."), new.replace('/', "."));
    let (mut now, mut comments_lost) = (None::<String>, false);
    for key in MAPS.into_iter().chain(["sparkplug"]) {
        let current = now.as_deref().unwrap_or(text);
        let mut block = node_text::block(current, key).map_err(cannot)?;
        let before = updated.len();
        if key == "sparkplug" {
            if let Some(devices) = block.get_mut("devices").and_then(Json::as_object_mut) {
                let renamed = std::mem::take(devices).into_iter().map(|(id, sparkplug_id)| {
                    let to = moved_path(&id, old, new, '/').or_else(|| (id == old).then(|| new.to_string()));
                    if let Some(to) = &to {
                        updated.push(followed("setting", key, "devices", &id, to));
                    }
                    (to.unwrap_or(id), sparkplug_id)
                });
                *devices = renamed.collect();
            }
        } else {
            let map = block.get_mut("map").and_then(Json::as_array_mut);
            for (i, entry) in map.into_iter().flatten().enumerate() {
                let Some(from) = entry["tag"].as_str().map(str::to_string) else { continue };
                if let Some(to) = moved_path(&from, &old_dotted, &new_dotted, '.') {
                    updated.push(followed("setting", key, &format!("map[{i}].tag"), &from, &to));
                    entry["tag"] = json!(to);
                }
            }
        }
        if updated.len() > before {
            comments_lost |= node_text::has_comments_in(current, key);
            now = Some(node_text::with_block(current, key, &block).map_err(cannot)?);
        }
    }
    Ok((now, comments_lost))
}

/// What programs outside will see, and nothing here can change for them.
fn seen_outside(doc: &Json, node: &PollerConfig, movers: &[Mover], old: &str, new: &str) -> Vec<String> {
    let (old_dotted, new_dotted) = (old.replace('/', "."), new.replace('/', "."));
    let mut out = Vec::new();
    if node.opcua_server.enabled {
        out.push(format!(
            "OPC UA clients have to be changed: the NodeIds that begin with {old_dotted:?} begin with {new_dotted:?}"
        ));
    }
    let topic = |mover: &Mover, id: &str| {
        let (channel, name) = id.split_once('/')?;
        let mut device: Device = serde_json::from_value(mover.device.clone()).ok()?;
        (device.channel, device.name) = (channel.into(), name.into());
        Some(default_topic(&device, &node.mqtt.topic_prefix))
    };
    let changes: Vec<(String, String)> = movers
        .iter()
        .filter_map(|m| Some((topic(m, &m.id)?, topic(m, &m.new_id)?)))
        .filter(|(from, to)| from != to)
        .collect();
    if let Some((from, to)) = changes.first() {
        out.push(format!(
            "MQTT subscribers have to be changed: the topics of {} device(s) are made of their names, for example {from:?} becomes {to:?} (a topic of its own stays, its status topic does not)",
            changes.len()
        ));
    }
    let unmapped = movers.iter().filter(|m| !node.sparkplug.devices.contains_key(&m.id)).count();
    if node.sparkplug.enabled && unmapped > 0 {
        out.push(format!(
            "{unmapped} device(s) are new ones for a Sparkplug host: their id is made of their name; map the old one in sparkplug.devices to keep it"
        ));
    }
    if doc["log_groups"].as_array().is_some_and(|groups| !groups.is_empty()) {
        out.push(format!("what is logged already stays under {old:?}; new rows and new points have {new:?}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_follows_the_name_it_begins_with_and_keeps_its_pattern() {
        let of = |entry: &str| moved_entry(entry, "Line 1", "Line 9");
        for (entry, to) in [
            ("Line 1/PLC/LEVEL", Some("Line 9/PLC/LEVEL")),
            ("Line 1/*/LEVEL", Some("Line 9/*/LEVEL")),
            ("group:Line 1/PLC/Pump", Some("group:Line 9/PLC/Pump")),
            ("device:Line 1/PLC", Some("device:Line 9/PLC")),
            ("Line 10/PLC/LEVEL", None),
            ("Line ?/PLC/LEVEL", None),
            ("*", None),
            ("event:Line 1/x", None),
        ] {
            assert_eq!(of(entry).as_deref(), to, "{entry}");
        }
        assert_eq!(moved_entry("device:A/B", "A/B", "A/C").as_deref(), Some("device:A/C"));
        assert_eq!(moved_entry("A/B2/x", "A/B", "A/C"), None);
        assert_eq!(moved_entry("Pu*/a/b", "Pu*", "X"), None);
    }
}
