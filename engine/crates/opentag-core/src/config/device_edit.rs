//! Channels and devices through the API: create, change, delete, under the rules of every change
//! ([`change`](super::change)).
//!
//! A new or changed device must have settings a device can run with, its driver must accept its parameters and be able to
//! read its tags; every fault is reported with its field. What names a tag that goes (an alarm, a stream, a log group, a
//! derived tag) refuses the change with the list (D-515). Another name, or another channel for a device, is a change of
//! every path below it: [`move_edit`](super::move_edit).

use std::collections::HashSet;

use serde_json::{json, Map, Value as Json};

use super::audit::{Actor, AuditLog};
use super::change::{not_recorded, About, Applied, Asked, How};
use super::device_limits;
use super::move_edit::{check_name, move_device, rename_channel, Rename};
use super::project_doc::{channels_mut, list_mut, locate, merge_patch, names};
use super::references::{drop_check, tag_grants, tags_and_grants};
use super::serialization;
use super::store::{self, StoreError};
use super::timing;
use super::writes::{ConfigWriter, Outcome, WriteFailure};

fn object<'a>(body: &'a Json, what: &str) -> Result<&'a Map<String, Json>, WriteFailure> {
    body.as_object().ok_or_else(|| WriteFailure::invalid(format!("{what} must be a JSON object"), &[]))
}

/// The name in the body of a `what` (channel, device).
fn name_in(body: &Map<String, Json>, what: &str) -> Result<String, WriteFailure> {
    match body.get("name").and_then(Json::as_str) {
        Some(n) if n.contains('/') => Err(WriteFailure::invalid(
            format!("'/' is not allowed in a {what} name (device ids are '<channel>/<device>')"),
            &["name"],
        )),
        Some(n) if !n.trim().is_empty() => Ok(n.to_string()),
        _ => Err(WriteFailure::invalid(format!("{what} name is required"), &["name"])),
    }
}

/// The channel and the name in the body, when the device `id` is not there now.
fn place_in(body: &Map<String, Json>, id: &str) -> Option<(String, String)> {
    let (channel, name) = id.split_once('/')?;
    let of = |key: &str, now: &str| body.get(key).and_then(Json::as_str).unwrap_or(now).to_string();
    let place = (of("channel", channel), of("name", name));
    (place != (channel.to_string(), name.to_string())).then_some(place)
}

fn not_empty(body: &Map<String, Json>, key: &str) -> Result<(), WriteFailure> {
    match body.get(key).and_then(Json::as_str) {
        Some(v) if v.trim().is_empty() => Err(WriteFailure::invalid(format!("{key} must not be empty"), &[key])),
        _ => Ok(()),
    }
}

/// The channel settings a write sets or changes must be in range (D-766).
fn channel_settings(new: &Json, old: Option<&Json>) -> Result<(), WriteFailure> {
    if let Some((field, why)) = timing::faults(&timing::CHANNEL_RANGES, new, old).first() {
        return Err(WriteFailure::invalid(why, &[field]));
    }
    match serialization::edit_fault(new, old) {
        Some(why) => Err(WriteFailure::invalid(why, &[serialization::GROUP])),
        None => Ok(()),
    }
}

/// The device of a body as the project stores it: with its id, its channel and its list of tags.
fn placed(mut dev: Map<String, Json>, id: &str, channel: &str) -> Json {
    dev.entry("tags").or_insert_with(|| json!([]));
    dev.insert("id".into(), json!(id));
    dev.insert("channel".into(), json!(channel));
    Json::Object(dev)
}

fn find_channel(doc: &mut Json, name: &str) -> Result<usize, WriteFailure> {
    channels_mut(doc)
        .iter()
        .position(|c| c["name"] == json!(name))
        .ok_or_else(|| WriteFailure::new(404, format!("unknown channel {name:?}")))
}

/// A replacement device (PUT): the grants the old device had (its `writes`, the `write` of each tag it still names)
/// are carried over where the body does not mention them. The API cannot add, change or drop a grant, so an
/// editor that does not know about them does not lose them (and is not refused for it).
fn keep_grants(old: &Json, body: &Json) -> Json {
    let mut new = body.clone();
    let Some(o) = new.as_object_mut() else { return new };
    if let (false, Some(w)) = (o.contains_key("writes"), old.get("writes").filter(|w| !w.is_null())) {
        o.insert("writes".into(), w.clone());
    }
    for tag in o.get_mut("tags").and_then(Json::as_array_mut).into_iter().flatten() {
        let Some(tag) = tag.as_object_mut().filter(|t| !t.contains_key("write")) else { continue };
        let name = tag.get("name").cloned().unwrap_or(Json::Null);
        let was = old["tags"].as_array().into_iter().flatten().find(|t| t["name"] == name);
        if let Some(grant) = was.map(|t| &t["write"]).filter(|w| !w.is_null()) {
            tag.insert("write".into(), grant.clone());
        }
    }
    new
}

impl ConfigWriter {
    // -------------------------------------------------------------------------------------------- devices

    pub fn create_device(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        channel: &str,
        body: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let dev = object(body, "device")?;
        if dev.get("channel").is_some_and(|c| c != &json!(channel)) {
            return Err(WriteFailure::invalid(
                format!("channel comes from the URL: must be {channel:?}"),
                &["channel"],
            ));
        }
        let name = name_in(dev, "device")?;
        not_empty(dev, "host")?;
        let id = format!("{channel}/{name}");
        if dev.get("id").is_some_and(|v| v != &json!(id)) {
            return Err(WriteFailure::invalid(format!("the id is derived from channel and name: {id:?}"), &["id"]));
        }
        let dev = placed(dev.clone(), &id, channel);
        self.change_devices(
            &Asked { audit, actor, action: "device.create", target: &id, if_match },
            About::Device(&id),
            |doc| {
                if locate(doc, &id).is_ok() {
                    return Err(WriteFailure::new(409, format!("device {id:?} already exists")));
                }
                let ci = find_channel(doc, channel)?;
                list_mut(&mut doc["channels"][ci], "devices").push(dev.clone());
                self.check_new_device(&dev, channel, &[])?;
                Ok(Applied::added(dev.clone()))
            },
        )
    }

    /// `PUT` (`partial` false: the body replaces the device) or `PATCH` (a merge patch). With another name or another
    /// channel in the body the device moves there, see [`move_edit`](super::move_edit).
    pub fn update_device(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        body: &Json,
        partial: bool,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        self.update_device_as(Rename::default(), audit, actor, id, body, partial, if_match)
    }

    /// [`Self::update_device`], or what it would do.
    #[allow(clippy::too_many_arguments)] // the arguments of every change, and how
    pub fn update_device_as(
        &self,
        how: Rename<'_>,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        body: &Json,
        partial: bool,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let fields = object(body, "device")?;
        let place = place_in(fields, id);
        if let Some((_, name)) = place.as_ref().filter(|_| fields.contains_key("name")) {
            check_name(&name_in(fields, "device")?)?;
            if let Some(why) = device_limits::name_fault(name) {
                return Err(WriteFailure::invalid(why, &["name"]));
            }
        }
        let (action, about) = match &place {
            Some(_) => ("device.rename", About::Anything),
            None => ("device.update", About::Device(id)),
        };
        let how = How { dry_run: how.dry_run, along: None };
        self.change_devices_as(how, &Asked { audit, actor, action, target: id, if_match }, about, |doc| {
            let (ci, di) = locate(doc, id)?;
            let old = doc["channels"][ci]["devices"][di].clone();
            let mut new = if partial {
                let mut merged = old.clone();
                merge_patch(&mut merged, body);
                merged
            } else {
                keep_grants(&old, body)
            };
            let dev = new.as_object_mut().expect("a merged device is an object");
            if dev.get("id").is_some_and(|v| v != &json!(id)) {
                return Err(WriteFailure::invalid(format!("the id is derived from channel and name: {id:?}"), &["id"]));
            }
            if place.is_some() {
                // first what else the body has, under the name the device has now
                for key in ["channel", "name"] {
                    dev.insert(key.into(), old[key].clone());
                }
            }
            dev.entry("channel").or_insert_with(|| old["channel"].clone());
            dev.entry("name").or_insert_with(|| old["name"].clone());
            dev.insert("id".into(), json!(id));
            name_in(dev, "device")?;
            not_empty(dev, "host")?;
            dev.entry("tags").or_insert_with(|| json!([]));
            let channel = doc["channels"][ci]["name"].as_str().unwrap_or_default().to_string();
            self.check_device(&new, Some(&old), &channel, &[])?;
            doc["channels"][ci]["devices"][di] = new.clone();
            // a body that leaves a tag out drops it: refused while something names it (D-515)
            let kept: HashSet<String> = names(&new, "tags", "name").into_iter().collect();
            let omitted: Vec<&Json> = old["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|t| t["name"].as_str().is_some_and(|name| !kept.contains(name)))
                .collect();
            let grants = tag_grants(omitted.iter().copied());
            let omitted: Vec<String> = omitted.iter().filter_map(|t| t["name"].as_str().map(str::to_string)).collect();
            let lead = format!("device {id:?} cannot be changed so: its new body leaves out {} tag(s)", omitted.len());
            let mut warnings = drop_check(doc, &[(id.to_string(), omitted)], true, &lead, grants)?;
            let Some((channel, name)) = &place else {
                return Ok(Applied { warnings, ..Applied::changed(old, new) });
            };
            let moved = move_device(doc, &self.node_text()?, id, channel, name)?;
            let (ci, di) = locate(doc, &format!("{channel}/{name}"))?;
            let mut applied = moved.into_applied(old, doc["channels"][ci]["devices"][di].clone());
            warnings.append(&mut applied.warnings);
            Ok(Applied { warnings, ..applied })
        })
    }

    /// The text of the node's settings; empty when it has none.
    fn node_text(&self) -> Result<String, WriteFailure> {
        match store::node_text(&self.dir) {
            Err(StoreError::NotFound) => Ok(String::new()),
            text => Ok(text?),
        }
    }

    /// `DELETE /devices/{id}`. Refused (409, `detail` lists each) while an alarm, a derived tag, a column or a literal
    /// `select` entry of a stream or log group names a tag of the device (D-515): the rule of a single tag's delete
    /// (D-513), over every tag at once. The device's own grants go with it.
    pub fn delete_device(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        self.change_devices(
            &Asked { audit, actor, action: "device.delete", target: id, if_match },
            About::Device(id),
            |doc| {
                let (ci, di) = locate(doc, id)?;
                let (tags, grants) = tags_and_grants(&doc["channels"][ci]["devices"][di]);
                let lead = format!("device {id:?} cannot be deleted");
                let warnings = drop_check(doc, &[(id.to_string(), tags)], false, &lead, grants)?;
                let removed = list_mut(&mut doc["channels"][ci], "devices").remove(di);
                Ok(Applied { warnings, ..Applied::removed(removed) })
            },
        )
    }

    // -------------------------------------------------------------------------------------------- channels

    /// `POST /channels`: a channel, with the devices its body has.
    pub fn create_channel(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        body: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let mut channel = object(body, "channel")?.clone();
        let name = name_in(&channel, "channel")?;
        let devices = channel.remove("devices").unwrap_or_else(|| json!([]));
        let devices =
            devices.as_array().ok_or_else(|| WriteFailure::invalid("devices must be a list", &["devices"]))?;
        let mut stored = Vec::new();
        for (i, dev) in devices.iter().enumerate() {
            let dev =
                dev.as_object().ok_or_else(|| WriteFailure::invalid("a device must be a JSON object", &["devices"]))?;
            let at = |field: &str, message: String| WriteFailure::invalid(message, &["devices", &i.to_string(), field]);
            let dev_name = dev.get("name").and_then(Json::as_str).filter(|n| !n.trim().is_empty() && !n.contains('/'));
            let dev_name = dev_name.ok_or_else(|| at("name", "device name is required (no '/')".into()))?;
            let id = format!("{name}/{dev_name}");
            if dev.get("id").is_some_and(|v| v != &json!(id)) || dev.get("channel").is_some_and(|v| v != &json!(name)) {
                return Err(at("id", format!("device id must be {id:?}")));
            }
            stored.push(placed(dev.clone(), &id, &name));
        }
        channel.insert("devices".into(), Json::Array(stored));
        let channel = Json::Object(channel);
        channel_settings(&channel, None)?;
        self.change_devices(
            &Asked { audit, actor, action: "channel.create", target: &name, if_match },
            About::Anything,
            |doc| {
                if find_channel(doc, &name).is_ok() {
                    return Err(WriteFailure::new(409, format!("channel {name:?} already exists")));
                }
                channels_mut(doc).push(channel.clone());
                for (i, dev) in channel["devices"].as_array().into_iter().flatten().enumerate() {
                    self.check_new_device(dev, &name, &["devices".to_string(), i.to_string()])?;
                }
                Ok(Applied::added(channel.clone()))
            },
        )
    }

    /// `PATCH /channels/{name}`: switch a channel on or off, describe it, change its settings (`null` takes one away), or give
    /// it another name (see [`move_edit`](super::move_edit)).
    pub fn update_channel(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        name: &str,
        patch: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        self.update_channel_as(Rename::default(), audit, actor, name, patch, if_match)
    }

    /// [`Self::update_channel`] with the accounts that have access to the station, or what it would do.
    pub fn update_channel_as(
        &self,
        how: Rename<'_>,
        audit: &AuditLog,
        actor: &Actor,
        name: &str,
        patch: &Json,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let patch = object(patch, "channel")?;
        let setting = |k: &str| {
            matches!(k, "description" | serialization::GROUP) || timing::CHANNEL_RANGES.iter().any(|(key, _)| *key == k)
        };
        if let Some(k) = patch.keys().find(|k| !matches!(k.as_str(), "name" | "enabled") && !setting(k)) {
            return Err(WriteFailure::invalid(
                format!("{k}: not a channel setting (use the device endpoints for devices)"),
                &[k.as_str()],
            ));
        }
        let new_name = match patch.contains_key("name") {
            true => Some(name_in(patch, "channel")?).filter(|new| new != name),
            false => None,
        };
        let enabled = match patch.get("enabled") {
            None => None,
            Some(Json::Null) => Some(true), // merge patch: null removes the key, the default is enabled
            Some(Json::Bool(b)) => Some(*b),
            Some(_) => return Err(WriteFailure::invalid("Input should be a valid boolean", &["enabled"])),
        };
        if patch.get("description").is_some_and(|d| !d.is_string() && !d.is_null()) {
            return Err(WriteFailure::invalid("Input should be a valid string", &["description"]));
        }
        let mut along = None;
        let mut has_access = 0;
        if let Some(new) = &new_name {
            check_name(new)?;
            if let Some(access) = how.access {
                has_access = access.having(name, new)?;
                along = (has_access > 0).then_some(access);
            }
        }
        let follow = |record: &dyn Fn() -> Result<(), String>| match (along, &new_name) {
            (Some(access), Some(new)) => access.follow(actor, name, new, record),
            _ => record().map_err(not_recorded),
        };
        let action = if new_name.is_some() { "channel.rename" } else { "channel.update" };
        self.change_devices_as(
            How { dry_run: how.dry_run, along: Some(&follow) },
            &Asked { audit, actor, action, target: name, if_match },
            About::Anything,
            |doc| {
                let ci = find_channel(doc, name)?;
                let channel = &mut doc["channels"][ci];
                // the audit entry and the answer show the channel's own settings, not its devices
                let own = |c: &Json| {
                    let fields = c.as_object().into_iter().flatten().filter(|(k, _)| *k != "devices");
                    Json::Object(fields.map(|(k, v)| (k.clone(), v.clone())).collect())
                };
                let before = own(channel);
                if let Some(e) = enabled {
                    channel["enabled"] = json!(e);
                }
                let settings = patch.iter().filter(|(k, _)| setting(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
                merge_patch(channel, &Json::Object(settings));
                channel_settings(channel, Some(&before))?;
                let Some(new) = &new_name else { return Ok(Applied::changed(before, own(channel))) };
                let moved = rename_channel(doc, &self.node_text()?, name, new)?;
                let mut applied = moved.into_applied(before, own(&doc["channels"][ci]));
                if has_access > 0 {
                    applied.warnings.push(format!(
                        "{has_access} account(s) have access to this station: it goes with the name, and whoever is signed in as one signs in again"
                    ));
                }
                Ok(applied)
            },
        )
    }

    /// `DELETE /channels/{name}`: the same refusal as a device's delete, over every tag of every device in it (D-515).
    pub fn delete_channel(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        name: &str,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        self.change_devices(
            &Asked { audit, actor, action: "channel.delete", target: name, if_match },
            About::Anything,
            |doc| {
                let ci = find_channel(doc, name)?;
                let (mut dropped, mut grants) = (Vec::new(), 0);
                for dev in doc["channels"][ci]["devices"].as_array().into_iter().flatten() {
                    let (tags, g) = tags_and_grants(dev);
                    grants += g;
                    dropped.push((dev["id"].as_str().unwrap_or_default().to_string(), tags));
                }
                let lead = format!("channel {name:?} cannot be deleted");
                let warnings = drop_check(doc, &dropped, false, &lead, grants)?;
                Ok(Applied { warnings, ..Applied::removed(channels_mut(doc).remove(ci)) })
            },
        )
    }

    // -------------------------------------------------------------------------------------------- checks

    /// A device that was not there: its settings, and the tags it comes with go through the driver's planner as a tag
    /// write's do (422, field `tags`). `at` is where the device is in the request body.
    fn check_new_device(&self, dev: &Json, channel: &str, at: &[String]) -> Result<(), WriteFailure> {
        self.check_device(dev, None, channel, at)?;
        let tags = names(dev, "tags", "name");
        self.check_tags(dev, channel, &tags.iter().map(String::as_str).collect())
    }

    /// The settings of a device a write makes or changes (`old` = `None`: a new device) must be ones a device can run
    /// with, and its driver must accept it. `at` is where the device is in the request body. Every fault is reported.
    fn check_device(&self, new: &Json, old: Option<&Json>, channel: &str, at: &[String]) -> Result<(), WriteFailure> {
        let mut faults: Vec<(&str, String)> = device_limits::setting_faults(new, old);
        if old.is_none() {
            if let Some(why) = new["name"].as_str().and_then(device_limits::name_fault) {
                faults.insert(0, ("name", why));
            }
        }
        let driver_input_changed =
            old.is_none_or(|o| ["driver", "params", "host", "port"].iter().any(|k| o.get(k) != new.get(k)));
        if faults.is_empty() && driver_input_changed {
            if let Some(check) = &self.device_check {
                let mut dev = new.clone();
                if let Some(o) = dev.as_object_mut() {
                    o.entry("channel").or_insert_with(|| json!(channel));
                    o.entry("tags").or_insert_with(|| json!([]));
                }
                if let Some(why) = check(&dev) {
                    faults.push(("params", why));
                }
            }
        }
        let old_tags = old.and_then(|o| o["tags"].as_array());
        let mut tag_faults: Vec<(String, String)> = Vec::new();
        for tag in new["tags"].as_array().into_iter().flatten() {
            let Some(why) = device_limits::tag_scan_fault(tag) else { continue };
            // a value the project already had does not stand in the way of another change
            if !old_tags.is_some_and(|t| t.contains(tag)) {
                tag_faults.push((tag["name"].as_str().unwrap_or_default().to_string(), why));
            }
        }
        if faults.is_empty() && tag_faults.is_empty() {
            return Ok(());
        }
        let loc =
            |tail: &[&str]| -> Vec<String> { at.iter().cloned().chain(tail.iter().map(|s| s.to_string())).collect() };
        let mut errors: Vec<Json> =
            faults.iter().map(|(f, m)| json!({"loc": loc(&[f]), "msg": m, "type": "value_error"})).collect();
        errors
            .extend(tag_faults.iter().map(|(n, m)| json!({"loc": loc(&["tags", n]), "msg": m, "type": "value_error"})));
        let message = errors.iter().filter_map(|e| e["msg"].as_str()).collect::<Vec<_>>().join("; ");
        Err(WriteFailure { status: 422, message, errors })
    }
}
