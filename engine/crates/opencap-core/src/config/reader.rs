//! Read side of the configuration API (`/api/v1`): the resources of the project (`project.json`: channels, devices,
//! tags; each device carries its publish settings) built from the files of a config directory. Every answer
//! carries the `revision`.
//!
//! Nothing here writes. `status` of an error is the HTTP status the API answers with.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value as Json};

use super::loader::{is_v2, load_config, load_project, PROJECT_FILE};
use super::{config_revision, KNOWN_DRIVERS, V2_FILES};
use crate::pyfmt::py_repr_str as r;

/// A failed read: the HTTP status, a message, and pydantic-style `{loc, msg, type}` errors (422).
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

/// Python `model_dump(mode="json", exclude_none=True)`: no `null` keys, at any depth.
pub(crate) fn without_nulls(v: Json) -> Json {
    match v {
        Json::Object(o) => {
            Json::Object(o.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k, without_nulls(v))).collect())
        }
        Json::Array(a) => Json::Array(a.into_iter().map(without_nulls).collect()),
        other => other,
    }
}

struct State {
    revision: String,
    /// `{"version", "channels": [...], "excluded": [...]}` of the project.
    devices: Json,
}

pub struct ConfigReader {
    dir: PathBuf,
}

impl ConfigReader {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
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
        let revision = self.revision();
        if !is_v2(&self.dir) {
            return Ok(State { revision, devices: json!({"version": 1, "channels": [], "excluded": []}) });
        }
        let project = load_project(&self.dir.join(PROJECT_FILE))
            .map_err(|e| ReadError::new(409, format!("{PROJECT_FILE} is invalid: {e}")))?;
        let mut devices =
            without_nulls(serde_json::to_value(&project).map_err(|e| ReadError::new(500, e.to_string()))?);
        if let Some(o) = devices.as_object_mut() {
            for key in ["revision", "name", "title", "generated_from", "generated_at"] {
                o.remove(key);
            }
        }
        Ok(State { revision, devices })
    }

    fn channels(state: &State) -> Vec<&Json> {
        state.devices["channels"].as_array().map(|a| a.iter().collect()).unwrap_or_default()
    }

    fn device_summary(dev: &Json) -> Json {
        json!({
            "id": dev["id"], "channel": dev["channel"], "name": dev["name"], "driver": dev["driver"],
            "host": dev["host"], "port": dev["port"], "enabled": dev.get("enabled").unwrap_or(&Json::Bool(true)),
            "scan_ms": dev["scan_ms"], "tags": dev["tags"].as_array().map_or(0, Vec::len), "sub_device_id": dev["publish"]["sub_device_id"],
        })
    }

    pub fn list_channels(&self) -> Result<Json, ReadError> {
        let st = self.state()?;
        let channels: Vec<Json> = Self::channels(&st)
            .iter()
            .map(|c| {
                json!({"name": c["name"], "enabled": c.get("enabled").unwrap_or(&Json::Bool(true)),
                       "devices": c["devices"].as_array().map_or(0, Vec::len)})
            })
            .collect();
        Ok(json!({"channels": channels, "revision": st.revision}))
    }

    pub fn get_channel(&self, name: &str) -> Result<Json, ReadError> {
        let st = self.state()?;
        for c in Self::channels(&st) {
            if c["name"] == name {
                let devices: Vec<Json> =
                    c["devices"].as_array().into_iter().flatten().map(Self::device_summary).collect();
                return Ok(json!({"name": name, "enabled": c.get("enabled").unwrap_or(&Json::Bool(true)),
                                 "devices": devices, "revision": st.revision}));
            }
        }
        Err(ReadError::not_found(format!("unknown channel {}", r(name))))
    }

    /// Every device, or one channel's.
    pub fn list_devices(&self, channel: Option<&str>) -> Result<Json, ReadError> {
        let st = self.state()?;
        let devices: Vec<Json> = Self::channels(&st)
            .iter()
            .filter(|c| channel.is_none_or(|n| c["name"] == n))
            .flat_map(|c| c["devices"].as_array().into_iter().flatten())
            .map(Self::device_summary)
            .collect();
        Ok(json!({"devices": devices, "revision": st.revision}))
    }

    pub fn get_device(&self, id: &str) -> Result<Json, ReadError> {
        let st = self.state()?;
        for c in Self::channels(&st) {
            for d in c["devices"].as_array().into_iter().flatten() {
                if d["id"] == id {
                    return Ok(json!({"device": d, "revision": st.revision}));
                }
            }
        }
        Err(ReadError::not_found(format!("unknown device {}", r(id))))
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

    /// The config files' texts: a backup, or a body for a later import.
    pub fn export(&self) -> Result<Json, ReadError> {
        let names: &[&str] = &V2_FILES;
        let mut files = Map::new();
        for name in names {
            if let Ok(bytes) = std::fs::read(self.dir.join(name)) {
                let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).into_owned();
                files.insert((*name).to_string(), Json::String(text));
            }
        }
        Ok(
            json!({"format": "opencap-config", "version": 1, "opencap": crate::FIRM_VERSION, "revision": self.revision(), "files": files}),
        )
    }

    /// `GET /api/v1/project/status`: the files, whether they load, and the counts.
    pub fn summary(&self) -> Result<Json, ReadError> {
        let st = self
            .state()
            .unwrap_or_else(|_| State { revision: self.revision(), devices: json!({"channels": [], "excluded": []}) });
        let names: &[&str] = &V2_FILES;
        let mut files = BTreeMap::new();
        for name in names {
            let entry = match std::fs::metadata(self.dir.join(name)) {
                Ok(m) => {
                    let modified = m.modified().ok().map(|t| {
                        chrono::DateTime::<chrono::Utc>::from(t).format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
                    });
                    json!({"exists": true, "bytes": m.len(), "modified": modified})
                }
                Err(_) => json!({"exists": false}),
            };
            files.insert((*name).to_string(), entry);
        }
        let (valid, error, warnings) = match load_config(&self.dir) {
            Ok(l) => (true, Json::Null, l.warnings),
            Err(e) => (false, Json::String(e.to_string().lines().next().unwrap_or_default().to_string()), Vec::new()),
        };
        let channels = Self::channels(&st);
        let tags: usize = channels
            .iter()
            .flat_map(|c| c["devices"].as_array().into_iter().flatten())
            .map(|d| d["tags"].as_array().map_or(0, Vec::len))
            .sum();
        Ok(json!({
            "revision": st.revision, "config_dir": self.dir.display().to_string(), "files": files,
            "valid": valid, "error": error, "errors": [], "warnings": warnings,
            "counts": {"channels": channels.len(),
                       "devices": channels.iter().map(|c| c["devices"].as_array().map_or(0, Vec::len)).sum::<usize>(),
                       "tags": tags, "excluded": st.devices["excluded"].as_array().map_or(0, Vec::len)},
            "drivers": KNOWN_DRIVERS,
            "dtypes": ["bool", "int16", "uint16", "int32", "uint32", "int64", "uint64", "float32", "float64", "string"],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opencap-reader-{name}-{}", std::process::id()));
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
