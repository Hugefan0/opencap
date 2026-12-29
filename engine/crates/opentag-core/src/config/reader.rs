//! Read side of the configuration API (`/api/v1`): the resources of the project (`project.json`: channels, devices,
//! tags; each device carries its publish settings) built from the files of a config directory. Every answer
//! carries the `revision`.
//!
//! Nothing here writes. `status` of an error is the HTTP status the API answers with.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value as Json};

use super::browse::Browse;
use super::cache::DirCache;
use super::history_tags::HistoryTags;
use super::loader::{is_v2, load_project, ConfigError, PROJECT_FILE};
use super::logger_edit::history_sources;
use super::writes::WriteFailure;
use super::{config_revision, groups, store, with_scripts, KNOWN_DRIVERS, V2_FILES};
use super::{Channel, DType, Device, ProjectV2};
use crate::chunks::{Chunks, InJsonString};
use crate::pyfmt::py_repr_str as r;
use crate::time::{Digits, Zone};

/// A failed read: the HTTP status, a message, and for a 422 one `{loc, msg, type}` per fault.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadError {
    pub status: u16,
    pub message: String,
    pub errors: Vec<Json>,
}

impl ReadError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status, message: message.into(), errors: Vec::new() }
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, message)
    }
}

impl From<WriteFailure> for ReadError {
    fn from(f: WriteFailure) -> Self {
        Self { status: f.status, message: f.message, errors: f.errors }
    }
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub const MAX_LIMIT: usize = 10_000;
pub const CHANNEL_SORT: [&str; 3] = ["name", "enabled", "devices"];
pub const DEVICE_SORT: [&str; 8] = ["id", "channel", "name", "driver", "host", "port", "enabled", "tags"];
pub const TAG_SORT: [&str; 6] = ["name", "address", "dtype", "scan_ms", "enabled", "description"];

/// `q`, `sort`, `order`, `limit`, `offset` of the list routes (API-17, API-18).
#[derive(Debug, Clone, Default)]
pub struct CollectionQuery {
    pub q: Option<String>,
    pub sort: Option<String>,
    pub descending: bool,
    pub limit: Option<usize>,
    pub offset: usize,
}

#[derive(Debug)]
pub struct Page {
    pub items: Vec<Json>,
    pub total: usize,
    pub limit: Option<usize>,
    pub offset: usize,
}

/// `A2` before `A10`, without case: runs of digits compare as numbers.
fn natural(text: &str) -> Vec<(u8, u64, String)> {
    let lower = text.to_lowercase();
    let mut out = Vec::new();
    let mut chars = lower.chars().peekable();
    while let Some(&c) = chars.peek() {
        let digit = c.is_ascii_digit();
        let mut run = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_ascii_digit() != digit {
                break;
            }
            run.push(c);
            chars.next();
        }
        out.push(if digit { (0, run.parse().unwrap_or(u64::MAX), String::new()) } else { (1, 0, run) });
    }
    out
}

fn compare(a: &Json, b: &Json) -> std::cmp::Ordering {
    match (a, b) {
        (Json::String(x), Json::String(y)) => natural(x).cmp(&natural(y)),
        (Json::Number(x), Json::Number(y)) => x.as_f64().partial_cmp(&y.as_f64()).unwrap_or(std::cmp::Ordering::Equal),
        (Json::Bool(x), Json::Bool(y)) => x.cmp(y),
        _ => std::cmp::Ordering::Equal,
    }
}

/// Filter, sort, then page `items`; 422 for a `sort` field the collection does not offer.
pub fn apply_query(mut items: Vec<Json>, query: &CollectionQuery, sort_fields: &[&str]) -> Result<Page, ReadError> {
    if let Some(sort) = query.sort.as_deref().filter(|s| !sort_fields.contains(s)) {
        let _ = sort;
        return Err(ReadError {
            status: 422,
            message: "cannot sort by that field".into(),
            errors: vec![
                json!({"loc": ["query", "sort"], "msg": format!("sort must be one of {}", sort_fields.join(", ")), "type": "enum"}),
            ],
        });
    }
    if let Some(q) = query.q.as_deref().filter(|q| !q.is_empty()) {
        let needle = q.to_lowercase();
        items.retain(|i| {
            ["name", "description"]
                .iter()
                .any(|f| i.get(f).and_then(Json::as_str).is_some_and(|s| s.to_lowercase().contains(&needle)))
        });
    }
    if let Some(sort) = query.sort.as_deref() {
        let (mut present, missing): (Vec<Json>, Vec<Json>) =
            items.into_iter().partition(|i| i.get(sort).is_some_and(|v| !v.is_null()));
        present.sort_by(|a, b| {
            let o = compare(&a[sort], &b[sort]);
            if query.descending {
                o.reverse()
            } else {
                o
            }
        });
        present.extend(missing);
        items = present;
    }
    let total = items.len();
    let page: Vec<Json> = match query.limit {
        None => items.into_iter().skip(query.offset).collect(),
        Some(n) => items.into_iter().skip(query.offset).take(n).collect(),
    };
    Ok(Page { items: page, total, limit: query.limit, offset: query.offset })
}

/// `v` without its `null` keys, at any depth: an option that is not set is left out of the files and the answers.
pub(crate) fn without_nulls(v: Json) -> Json {
    match v {
        Json::Object(o) => {
            Json::Object(o.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k, without_nulls(v))).collect())
        }
        Json::Array(a) => Json::Array(a.into_iter().map(without_nulls).collect()),
        other => other,
    }
}

#[derive(Clone)]
struct State {
    revision: String,
    /// The project as loaded (`None`: not a project v2, read as empty); shared, never changed. The typed model, not a JSON
    /// tree: at 200,000 tags it is several times smaller (D-655).
    project: Option<Arc<ProjectV2>>,
}

pub struct ConfigReader {
    dir: PathBuf,
    /// The parsed project while the files are unchanged (D-655): a read is no longer a parse of the whole project.
    parsed: DirCache<State>,
    /// The warnings of `load_config`, or why it fails.
    validity: DirCache<Result<Vec<String>, String>>,
    history: DirCache<Arc<HistoryTags>>,
    browse: DirCache<Arc<Browse>>,
}

impl ConfigReader {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            parsed: DirCache::default(),
            validity: DirCache::default(),
            history: DirCache::default(),
            browse: DirCache::default(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn revision(&self) -> String {
        config_revision(&self.dir)
    }

    /// The project's channels; a directory without `project.json` reads as an empty project (the summary says why it
    /// does not load).
    fn state(&self) -> Result<State, ReadError> {
        self.parsed.get_or(&self.dir, || self.parse())
    }

    fn parse(&self) -> Result<State, ReadError> {
        let invalid = |e: ConfigError| ReadError::new(409, format!("{PROJECT_FILE} is invalid: {e}"));
        if let Some(now) = store::in_force(&self.dir).map_err(invalid)? {
            return Ok(State { revision: with_scripts(&self.dir, &now.revision), project: now.project });
        }
        let revision = self.revision();
        if !is_v2(&self.dir) {
            return Ok(State { revision, project: None });
        }
        let project = load_project(&self.dir).map_err(invalid)?;
        Ok(State { revision, project: Some(Arc::new(project)) })
    }

    fn channels(state: &State) -> &[Channel] {
        state.project.as_deref().map_or(&[], |p| p.channels.as_slice())
    }

    /// A device as the API shows it: the stored model, defaults filled in, no `null` keys.
    fn device_json(dev: &Device) -> Result<Json, ReadError> {
        serde_json::to_value(dev).map(without_nulls).map_err(|e| ReadError::new(500, e.to_string()))
    }

    fn device_summary(dev: &Device) -> Json {
        let mut out = json!({
            "id": dev.id, "channel": dev.channel, "name": dev.name, "driver": dev.driver,
            "host": dev.host, "port": dev.port, "enabled": dev.enabled,
            "scan_ms": dev.scan_ms, "tags": dev.tags.len(), "sub_device_id": dev.publish.sub_device_id,
        });
        if let Some(d) = &dev.description {
            out["description"] = json!(d);
        }
        out
    }

    /// What a channel says of itself (D-778): the settings it has in the project, the drivers of its devices, and how many
    /// tags are configured under it and how many of those are switched on, by themselves and by their groups. Whether
    /// the channel or the device is enabled does not count. A walk over flags, nothing is copied.
    fn channel_summary(channel: &Channel) -> Map<String, Json> {
        let drivers: BTreeSet<&str> = channel.devices.iter().map(|d| d.driver.as_str()).collect();
        let tags: usize = channel.devices.iter().map(|d| d.tags.len()).sum();
        let enabled: usize = channel.devices.iter().map(groups::enabled_tags).sum();
        let mut out = match json!(channel.settings()) {
            Json::Object(settings) => settings,
            _ => Map::new(),
        };
        out.insert("enabled".into(), json!(channel.enabled));
        out.insert("drivers".into(), json!(drivers));
        out.insert("tags".into(), json!(tags));
        out.insert("tags_enabled".into(), json!(enabled));
        out
    }

    pub fn list_channels(&self) -> Result<Json, ReadError> {
        let st = self.state()?;
        let channels: Vec<Json> = Self::channels(&st)
            .iter()
            .map(|c| {
                let mut out = Self::channel_summary(c);
                out.insert("devices".into(), json!(c.devices.len()));
                Json::Object(out)
            })
            .collect();
        Ok(json!({"channels": channels, "revision": st.revision}))
    }

    pub fn get_channel(&self, name: &str) -> Result<Json, ReadError> {
        let st = self.state()?;
        for c in Self::channels(&st) {
            if c.name == name {
                let devices: Vec<Json> = c.devices.iter().map(Self::device_summary).collect();
                let mut out = Self::channel_summary(c);
                out.insert("devices".into(), json!(devices));
                out.insert("revision".into(), json!(st.revision));
                return Ok(Json::Object(out));
            }
        }
        Err(ReadError::not_found(format!("unknown channel {}", r(name))))
    }

    /// Every device, or one channel's.
    pub fn list_devices(&self, channel: Option<&str>) -> Result<Json, ReadError> {
        let st = self.state()?;
        let devices: Vec<Json> = Self::channels(&st)
            .iter()
            .filter(|c| channel.is_none_or(|n| c.name == n))
            .flat_map(|c| c.devices.iter())
            .map(Self::device_summary)
            .collect();
        Ok(json!({"devices": devices, "revision": st.revision}))
    }

    pub fn get_device(&self, id: &str) -> Result<Json, ReadError> {
        let st = self.state()?;
        for c in Self::channels(&st) {
            for d in &c.devices {
                if d.id == id {
                    return Ok(json!({"device": Self::device_json(d)?, "revision": st.revision}));
                }
            }
        }
        Err(ReadError::not_found(format!("unknown device {}", r(id))))
    }

    /// The device without its tags and groups, to look at a tag that it does not have yet.
    pub fn device_without_tags(&self, id: &str) -> Result<Json, ReadError> {
        let st = self.state()?;
        let found = Self::channels(&st).iter().flat_map(|c| &c.devices).find(|d| d.id == id);
        let device = found.ok_or_else(|| ReadError::not_found(format!("unknown device {}", r(id))))?;
        let mut bare =
            Device::new(&device.id, &device.channel, &device.name, &device.driver, &device.host, device.port, vec![]);
        bare.params = device.params.clone();
        bare.scan_ms = device.scan_ms;
        Self::device_json(&bare)
    }

    pub fn get_tag(&self, id: &str, tag: &str) -> Result<Json, ReadError> {
        let dev = self.get_device(id)?;
        for t in dev["device"]["tags"].as_array().into_iter().flatten() {
            if t["name"] == tag {
                return Ok(json!({"tag": t, "revision": dev["revision"]}));
            }
        }
        Err(ReadError::not_found(format!("device {} has no tag {}", r(id), r(tag))))
    }

    /// The tags with the log groups that write them where they can be read back.
    pub fn history_tags(&self) -> Result<Arc<HistoryTags>, ReadError> {
        self.history.get_or(&self.dir, || {
            let State { revision, project } = self.state()?;
            Ok(Arc::new(HistoryTags::new(revision, project, &history_sources(&self.dir)?)))
        })
    }

    /// The channels, devices, groups and tags, to look through a level at a time.
    pub fn browse(&self) -> Result<Arc<Browse>, ReadError> {
        self.browse.get_or(&self.dir, || {
            let State { revision, project } = self.state()?;
            Ok(Arc::new(Browse::new(revision, project)))
        })
    }

    /// The config files' texts: a backup, or a body for a later import. The document as text, and its revision.
    pub fn export(&self) -> Result<(String, Chunks), ReadError> {
        let failed = |e: &dyn std::fmt::Display| ReadError::new(500, e.to_string());
        let mut files = Chunks::new();
        for name in V2_FILES {
            // written apart: one that cannot be read is left out, and leaves nothing of itself behind
            let mut text = Chunks::new();
            if store::write_text(&self.dir, name, &mut InJsonString(&mut text)).is_ok() {
                let comma = if files.is_empty() { "" } else { "," };
                write!(files, "{comma}{}:\"", json!(name)).map_err(|e| failed(&e))?;
                files.append(text);
                write!(files, "\"").map_err(|e| failed(&e))?;
            }
        }
        let revision = self.revision();
        let head =
            json!({"format": "opentag-config", "version": 1, "opentag": crate::FIRM_VERSION, "revision": revision});
        let head = head.to_string();
        let mut document = Chunks::new();
        write!(document, "{},\"files\":{{", &head[..head.len() - 1]).map_err(|e| failed(&e))?;
        document.append(files);
        write!(document, "}}}}").map_err(|e| failed(&e))?;
        Ok((revision, document))
    }

    /// `GET /api/v1/project/status`: the files, whether they load, and the counts.
    pub fn summary(&self) -> Result<Json, ReadError> {
        let st = self.state().unwrap_or_else(|_| State { revision: self.revision(), project: None });
        let names: &[&str] = &V2_FILES;
        let mut files = BTreeMap::new();
        for name in names {
            let entry = match std::fs::metadata(self.dir.join(name)) {
                Ok(m) => {
                    let modified = m.modified().ok().map(|t| Zone::UTC.at(t.into()).rfc3339(Digits::Secs));
                    json!({"exists": true, "bytes": m.len(), "modified": modified})
                }
                Err(_) => json!({"exists": false}),
            };
            files.insert((*name).to_string(), entry);
        }
        let (valid, error, warnings) =
            match super::cache::from_loaded(&self.validity, &self.dir, |l| l.warnings.clone()) {
                Ok(w) => (true, Json::Null, w),
                Err(e) => (false, Json::String(e.lines().next().unwrap_or_default().to_string()), Vec::new()),
            };
        let channels = Self::channels(&st);
        let tags: usize = channels.iter().flat_map(|c| c.devices.iter()).map(|d| d.tags.len()).sum();
        Ok(json!({
            "revision": st.revision, "config_dir": self.dir.display().to_string(), "files": files,
            "valid": valid, "error": error, "errors": [], "warnings": warnings,
            "counts": {"channels": channels.len(),
                       "devices": channels.iter().map(|c| c.devices.len()).sum::<usize>(),
                       "tags": tags, "excluded": st.project.as_deref().map_or(0, |p| p.excluded.len())},
            "drivers": KNOWN_DRIVERS,
            "dtypes": DType::ALL,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opentag-reader-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn devices() -> Json {
        let tag = |n: &str| json!({"name": n, "address": "400001", "dtype": "int16"});
        let dev = |ch: &str, n: &str, host: &str, tags: Vec<Json>| json!({"id": format!("{ch}/{n}"), "channel": ch, "name": n, "driver": "modbus_tcp", "host": host, "port": 502, "tags": tags});
        json!({"channels": [
            {"name": "Site 2", "devices": [dev("Site 2", "PLC10", "192.0.2.2", vec![tag("A"), tag("B")]), dev("Site 2", "PLC9", "192.0.2.3", vec![])]},
            {"name": "Site 10", "enabled": false, "devices": [dev("Site 10", "P", "192.0.2.4", vec![tag("T")])]},
        ]})
    }

    #[test]
    fn a_directory_without_a_project_reads_as_empty_and_an_invalid_project_is_409() {
        let d = dir("bad");
        let rd = ConfigReader::new(&d);
        assert_eq!(rd.list_channels().unwrap()["channels"], json!([]));
        assert_eq!(rd.summary().unwrap()["valid"], false);
        std::fs::write(d.join(PROJECT_FILE), "{nope").unwrap();
        let e = rd.list_channels().unwrap_err();
        assert_eq!(e.status, 409);
        assert!(e.message.starts_with("project.json is invalid:"), "{}", e.message);
        assert_eq!(rd.summary().unwrap()["valid"], false);
    }

    #[test]
    fn a_project_reads_with_its_publish_settings() {
        let d = dir("v2");
        let mut p = devices();
        p["version"] = json!(2);
        p["channels"][0]["devices"][0]["publish"] = json!({"sub_device_id": "SUB_V2"});
        std::fs::write(d.join(PROJECT_FILE), p.to_string()).unwrap();
        let rd = ConfigReader::new(&d);
        let list = rd.list_devices(None).unwrap();
        assert_eq!(list["devices"][0]["sub_device_id"], "SUB_V2");
        let dev = rd.get_device("Site 2/PLC10").unwrap();
        assert!(dev.get("map_entry").is_none() && dev.get("override").is_none());
        assert!(rd.summary().unwrap()["files"].get(PROJECT_FILE).is_some());
    }

    /// From the database piece by piece, and from the files: always what the two texts are in one document.
    #[test]
    fn the_export_is_the_two_texts_in_a_document() {
        let d = dir("export");
        let mut p = devices();
        p["version"] = json!(2);
        p["title"] = json!("a \"quote\", a \\ and a\nline, é");
        std::fs::write(d.join(PROJECT_FILE), p.to_string()).unwrap();
        let export = || {
            let (revision, document) = ConfigReader::new(&d).export().unwrap();
            let mut files = Map::new();
            for name in V2_FILES {
                if let Ok(text) = store::text(&d, name) {
                    files.insert(name.to_string(), json!(text));
                }
            }
            let expected = json!({"format": "opentag-config", "version": 1, "opentag": crate::FIRM_VERSION,
                                  "revision": config_revision(&d), "files": files});
            assert_eq!(String::from_utf8(document.into_vec()).unwrap(), expected.to_string());
            assert_eq!(revision, config_revision(&d));
            files.len()
        };
        assert_eq!(export(), 1, "a project and no settings");
        std::fs::write(d.join("node.yaml"), "instance: \"n\"   # a comment\n").unwrap();
        assert_eq!(export(), 2);
        store::move_in(&d).unwrap();
        assert!(store::is_there(&d));
        assert_eq!(export(), 2, "from the database");
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!(export(), 0, "nothing at all");
    }

    #[test]
    fn collection_queries_filter_sort_and_page() {
        let items: Vec<Json> = ["A10", "a2", "B1", "A1"].iter().map(|n| json!({"name": n, "port": n.len()})).collect();
        let q = |sort: &str, desc: bool, limit: Option<usize>, offset: usize, text: Option<&str>| CollectionQuery {
            q: text.map(str::to_string),
            sort: Some(sort.to_string()).filter(|s| !s.is_empty()),
            descending: desc,
            limit,
            offset,
        };
        let names = |p: &Page| p.items.iter().map(|i| i["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let p = apply_query(items.clone(), &q("port", false, None, 0, None), &CHANNEL_SORT).unwrap_err();
        assert_eq!(p.status, 422, "port is not a channel sort field");
        assert_eq!(p.errors[0]["loc"], json!(["query", "sort"]));
        let p = apply_query(items.clone(), &q("name", false, None, 0, None), &CHANNEL_SORT).unwrap();
        assert_eq!(names(&p), ["A1", "a2", "A10", "B1"], "natural order, no case");
        let p = apply_query(items.clone(), &q("name", true, Some(2), 1, None), &CHANNEL_SORT).unwrap();
        assert_eq!((names(&p), p.total, p.limit, p.offset), (vec!["A10".to_string(), "a2".to_string()], 4, Some(2), 1));
        let p = apply_query(items, &q("", false, None, 0, Some("A1")), &CHANNEL_SORT).unwrap();
        assert_eq!((names(&p), p.total), (vec!["A10".to_string(), "A1".to_string()], 2), "substring, input order");
    }
}
