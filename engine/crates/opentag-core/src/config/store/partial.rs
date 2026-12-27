//! The project for a change of one device: that device is whole, and of the others only what the change could depend on.
//!
//! Every rule of a project is about one device at a time, or about the settings of the devices, or about a tag that something else
//! names. So the tags of a device are left out unless
//!
//! - it is the device that is changed,
//! - an alarm, a derived tag, a stream or a log group names one of its tags, or
//! - one of its tags can be written, for the rules of the write grants.
//!
//! What is left of the others stays as it is. If a change touches it after all, or is refused, it is made again with the whole
//! project ([`change`](crate::config::change)): this is a faster way to the same answer and never another answer.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value as Json};

use super::{file, hashes, is_there, newest, open, Objects, Result, StoreError, Version};
use crate::sync::lock;

/// What is known of a device without looking at its tags.
struct Known {
    id: String,
    /// The device without its tags. `None`: it has a tag that can be written, so it is never without them.
    outline: Option<Json>,
}

/// By the name of the device's object, which says all there is to say about it.
type Outlines = HashMap<String, Arc<Known>>;

fn outlines() -> &'static Mutex<Outlines> {
    static OUTLINES: OnceLock<Mutex<Outlines>> = OnceLock::new();
    OUTLINES.get_or_init(Mutex::default)
}
/// More than the devices of any project; then those of old versions go.
const MANY: usize = 50_000;

pub struct Partial {
    pub version: Version,
    pub doc: Json,
    /// The devices without their tags, by their id: the name of the object, and what is in `doc` of it.
    without_tags: HashMap<String, (String, Arc<Known>)>,
}

impl Partial {
    /// The project with `whole` as the device that has all its tags. `None` where that is not worth it or not possible.
    pub fn of(dir: &Path, whole: &str) -> Result<Option<Self>> {
        if !is_there(dir) {
            return Ok(None);
        }
        let mut db = open(&file(dir), false)?;
        let db = db.transaction()?;
        let version = newest(&db)?;
        let objects = Objects(&db);
        let project = objects.root(&version.root)?.project.ok_or(StoreError::NotFound)?;
        let mut doc = objects.json(&project)?;
        let named = devices_named(&doc);
        let mut without_tags = HashMap::new();
        let Some(channels) = doc.get_mut("channels").and_then(Json::as_array_mut) else { return Ok(None) };
        for channel in channels {
            let mut body = objects.json(channel.as_str().unwrap_or_default())?;
            let Some(devices) = body.get_mut("devices") else { return Ok(None) };
            let mut list = Vec::new();
            for name in hashes(devices)? {
                let known = known(&objects, name)?;
                let outline = known.outline.clone().filter(|_| known.id != whole && !named.contains(&known.id));
                list.push(match outline {
                    Some(outline) => {
                        if without_tags.insert(known.id.clone(), (name.to_string(), known)).is_some() {
                            return Ok(None); // two devices with one id: the whole project says so
                        }
                        outline
                    }
                    None => objects.json(name)?,
                });
            }
            *devices = Json::Array(list);
            *channel = body;
        }
        Ok(Some(Self { version, doc, without_tags }))
    }

    /// `doc` as it is after the change, with the devices that have no tags here as the names of what they are. `None` when the
    /// change did something to one of those: then it has to be made with the whole project.
    pub fn whole_again(&self, mut doc: Json) -> Option<Json> {
        let mut found = 0;
        for channel in doc.get_mut("channels").and_then(Json::as_array_mut).into_iter().flatten() {
            for device in channel.get_mut("devices").and_then(Json::as_array_mut).into_iter().flatten() {
                let Some((name, known)) = device["id"].as_str().and_then(|id| self.without_tags.get(id)) else {
                    continue;
                };
                if known.outline.as_ref() != Some(device) {
                    return None;
                }
                *device = json!(name);
                found += 1;
            }
        }
        (found == self.without_tags.len()).then_some(doc)
    }
}

fn known(objects: &Objects<'_>, name: &str) -> Result<Arc<Known>> {
    if let Some(known) = lock(outlines()).get(name) {
        return Ok(known.clone());
    }
    let mut device = objects.json(name)?;
    let id = device["id"].as_str().unwrap_or_default().to_string();
    let written = |thing: &Json| thing.get("write").is_some_and(|grant| !grant.is_null());
    let is_written = device["tags"].as_array().is_none_or(|tags| tags.iter().any(written));
    let outline = (!is_written && !id.is_empty()).then(|| {
        device["tags"] = json!([]);
        device
    });
    let known = Arc::new(Known { id, outline });
    let mut all = lock(outlines());
    if all.len() >= MANY {
        all.clear();
    }
    all.insert(name.to_string(), known.clone());
    Ok(known)
}

/// The ids of the devices that a text outside the channels names: `Channel/Device/Tag`, with or without `group:` and the like in
/// front. One too many costs a little time; so every text is looked at, whatever it is for.
fn devices_named(doc: &Json) -> HashSet<String> {
    fn look(value: &Json, found: &mut HashSet<String>) {
        match value {
            Json::String(text) => {
                for (i, _) in text.match_indices('/') {
                    // a tag path can stand in an expression: the device ends at the second `/`, and begins anywhere before
                    let rest = &text[i + 1..];
                    let end = rest.find('/').map_or(text.len(), |end| i + 1 + end);
                    found.insert(text[..end].to_string());
                    let from = text[..i].rfind([':', '"', '\'', '{', '[', '(']).map_or(0, |at| at + 1);
                    found.insert(text[from..end].to_string());
                }
            }
            Json::Array(list) => list.iter().for_each(|v| look(v, found)),
            Json::Object(map) => map.values().for_each(|v| look(v, found)),
            _ => {}
        }
    }
    let mut found = HashSet::new();
    let sections = doc.as_object().into_iter().flatten().filter(|(key, _)| *key != "channels");
    sections.for_each(|(_, value)| look(value, &mut found));
    found
}
