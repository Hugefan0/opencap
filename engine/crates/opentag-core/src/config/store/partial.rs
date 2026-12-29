//! The project for a change of one device: that device is whole, and of the others only what the change could depend on.
//!
//! Every rule of a project is about one device at a time, or about the settings of the devices, or about a tag that something else
//! names. So a device has all its tags only if
//!
//! - it is the device that is changed,
//! - one of its tags can be written, for the rules of the write grants, or
//! - the engine warns of it, so that the change is answered with the same warnings;
//!
//! and any other device has those that an alarm, a derived tag, a stream or a log group names.
//!
//! The tags that are left out are not checked with the change, so they have to be good already: this is done only on top of a
//! version that is known to load as a whole ([`loads`]). Then what is saved loads too, and the next change can be made on top of
//! it (D-792).
//!
//! What is left of the others stays as it is. If a change touches it after all, or is refused, it is made again with the whole
//! project ([`change`](crate::config::change)): this is a faster way to the same answer and never another answer.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value as Json};

use super::{file, hashes, is_there, newest, open, Objects, Result, StoreError, Version};
use crate::sync::lock;

/// What is known of a device without looking at its tags.
pub(super) struct Known {
    id: String,
    /// The device without its tags. `None`: it has a tag that can be written, so it is never without them.
    outline: Option<Json>,
    /// It with the tags that were named last time, and how they were.
    named: Mutex<Option<(BTreeSet<String>, Json)>>,
}

impl Known {
    /// The device with the tags that are named and no others.
    fn with_named(&self, objects: &Objects<'_>, name: &str, named: &Named) -> Result<Option<Json>> {
        let Some(outline) = &self.outline else { return Ok(None) };
        let Some(rests) = named.get(&self.id) else { return Ok(Some(outline.clone())) };
        let mut last = lock(&self.named);
        if let Some((_, device)) = last.as_ref().filter(|(of, _)| of == rests) {
            return Ok(Some(device.clone()));
        }
        let mut device = objects.json(name)?;
        if let Some(tags) = device["tags"].as_array_mut() {
            tags.retain(|tag| {
                let tag = tag["name"].as_str().unwrap_or_default();
                rests.iter().any(|rest| rest.starts_with(tag))
            });
        }
        *last = Some((rests.clone(), device.clone()));
        Ok(Some(device))
    }
}

/// By the name of the device's object, which says all there is to say about it.
type Outlines = HashMap<String, Arc<Known>>;

fn outlines() -> &'static Mutex<Outlines> {
    static OUTLINES: OnceLock<Mutex<Outlines>> = OnceLock::new();
    OUTLINES.get_or_init(Mutex::default)
}
/// More than the devices of any project; then those of old versions go.
const MANY: usize = 50_000;

/// A version that loads, by its revision, with the warnings of its load.
struct Loads {
    revision: String,
    warnings: Arc<Vec<String>>,
}

fn loading() -> &'static Mutex<HashMap<PathBuf, Loads>> {
    static LOADING: OnceLock<Mutex<HashMap<PathBuf, Loads>>> = OnceLock::new();
    LOADING.get_or_init(Mutex::default)
}

/// The documents of `dir` with this revision (of the database, without the scripts) were loaded as a whole, and with these warnings.
/// It is kept in memory only: another process, which may be another version of the engine, finds out for itself.
pub fn loads(dir: &Path, revision: &str, warnings: &[String]) {
    let known = Loads { revision: revision.into(), warnings: Arc::new(warnings.to_vec()) };
    lock(loading()).insert(dir.to_path_buf(), known);
}

/// More text of warnings than this is not looked through for devices with each change.
const MUCH: usize = 64 * 1024;

pub struct Partial {
    pub version: Version,
    pub doc: Json,
    /// The warnings the whole project of this version loads with.
    pub warnings: Arc<Vec<String>>,
    /// The devices without all their tags, by their id: the name of the object, and what is in `doc` of it.
    pub(super) without_tags: HashMap<String, (String, Json)>,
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
        let good = lock(loading()).get(dir).filter(|l| l.revision == version.revision()).map(|l| l.warnings.clone());
        let Some(warnings) = good.filter(|all| all.iter().map(String::len).sum::<usize>() <= MUCH) else {
            return Ok(None);
        };
        let warned = |id: &str| warnings.iter().any(|text| text.contains(id));
        let objects = Objects(&db);
        let project = objects.root(&version.root)?.project.ok_or(StoreError::NotFound)?;
        let mut doc = objects.json(&project)?;
        let named = named(&doc);
        let mut without_tags = HashMap::new();
        let Some(channels) = doc.get_mut("channels").and_then(Json::as_array_mut) else { return Ok(None) };
        for channel in channels {
            let mut body = objects.json(channel.as_str().unwrap_or_default())?;
            let Some(devices) = body.get_mut("devices") else { return Ok(None) };
            let mut list = Vec::new();
            for name in hashes(devices)? {
                let known = known(&objects, name)?;
                let needed = known.id == whole || warned(&known.id);
                let outline = if needed { None } else { known.with_named(&objects, name, &named)? };
                list.push(match outline {
                    Some(outline) => {
                        if without_tags.insert(known.id.clone(), (name.to_string(), outline.clone())).is_some() {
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
        Ok(Some(Self { version, doc, warnings, without_tags }))
    }

    /// `doc` as it is after the change, with the devices that have no tags here as the names of what they are. `None` when the
    /// change did something to one of those: then it has to be made with the whole project.
    pub fn whole_again(&self, mut doc: Json) -> Option<Json> {
        let mut found = 0;
        for channel in doc.get_mut("channels").and_then(Json::as_array_mut).into_iter().flatten() {
            for device in channel.get_mut("devices").and_then(Json::as_array_mut).into_iter().flatten() {
                let Some((name, outline)) = device["id"].as_str().and_then(|id| self.without_tags.get(id)) else {
                    continue;
                };
                if outline != device {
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
    let known = Arc::new(Known { id, outline, named: Mutex::default() });
    let mut all = lock(outlines());
    if all.len() >= MANY {
        all.clear();
    }
    all.insert(name.to_string(), known.clone());
    Ok(known)
}

/// By the id of a device, what follows it in the texts that name one of its tags. The text of a tag begins with its name.
type Named = HashMap<String, BTreeSet<String>>;

/// What the texts outside the channels name: `Channel/Device/Tag`, with or without `group:` and the like in front. One too many
/// costs a little time; so every text is looked at, whatever it is for.
fn named(doc: &Json) -> Named {
    fn look(value: &Json, found: &mut Named) {
        match value {
            Json::String(text) => {
                for (i, _) in text.match_indices('/') {
                    // a tag path can stand in an expression: the device ends at the second `/`, and begins anywhere before
                    let Some(end) = text[i + 1..].find('/').map(|end| i + 1 + end) else { continue };
                    let from = text[..i].rfind([':', '"', '\'', '{', '[', '(']).map_or(0, |at| at + 1);
                    for id in [&text[..end], &text[from..end]] {
                        found.entry(id.to_string()).or_default().insert(text[end + 1..].to_string());
                    }
                }
            }
            Json::Array(list) => list.iter().for_each(|v| look(v, found)),
            Json::Object(map) => map.iter().for_each(|(key, v)| {
                look(&Json::String(key.clone()), found); // the columns of a log group
                look(v, found);
            }),
            _ => {}
        }
    }
    let mut found = Named::new();
    let sections = doc.as_object().into_iter().flatten().filter(|(key, _)| *key != "channels");
    sections.for_each(|(_, value)| look(value, &mut found));
    found
}
