//! Staged imports: the KEPServerEX import wizard's API (#33; the Python `api/imports.py` and `config/store.py`).
//!
//! ```text
//! POST   /api/v1/project/import?stage=true            upload, run the importer, keep its output, answer the report
//! GET    /api/v1/project/import/{import_id}           the staged report again
//! POST   /api/v1/project/import/{import_id}/apply     write it (If-Match = the report's revision)
//! DELETE /api/v1/project/import/{import_id}           discard it
//! ```
//!
//! **Privacy** (D-010): staging lives under the config directory in `.import-staging/` (directory 0700, files 0600
//! on Unix), never in the system temp directory. The uploaded export exists only while the importer reads it (a 0600
//! copy inside the staging directory) and is deleted before the report is returned; what stays is the importer's
//! output, which holds environment-variable names instead of credentials. A staged import goes when it is applied or
//! discarded, or [`TTL_S`] after it was made (checked on every call).
//!
//! **Never a write grant.** The importer produces a v1 `devices.json` (tags have no `write` block), the map stubs and
//! an overrides template; nothing here can create a grant (RFC 0002 section 14).
//!
//! **v1 and project v2.** Into a v1 config the import replaces `devices.json` and appends stubs to
//! `devices_map.yaml`. Into a project v2 it is the three-way merge of [`import_project`](super::import_project)
//! (D-412): the same routes, the report has a `merge` section, and applying writes `project.json` and the recorded
//! base. The opencap export format (`GET /api/v1/project`) is not accepted yet (422).

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value as Json};

use super::audit::{Actor, AuditLog};
use super::config_revision;
use super::import_merge::Prefer;
use super::kep_import::{import_kep, v2_from_import, ImportResult, V2Import};
use super::loader::NODE_FILE;
use super::models::{DevicesFile, PollerConfig};
use super::reader::without_nulls;
use super::writer::check_if_match;
use super::writes::{ConfigWriter, WriteFailure};

pub const STAGING_DIR: &str = ".import-staging";
pub const STAGED_FILE: &str = "staged.json";
/// How long a staged import is kept.
pub const TTL_S: i64 = 3600;
const MAX_CHANGES: usize = 200;
const MAX_TEXT_DIFF_LINES: usize = 400;
const SAME_ADDRESS_ROWS: usize = 500;

// ---------------------------------------------------------------------------------------------------- diffs

fn keyed(items: &[Json]) -> Option<Map<String, Json>> {
    if items.is_empty() || !items.iter().all(Json::is_object) {
        return None;
    }
    // `path` keys the tag group objects of a device (TAG-15)
    for key in ["id", "name", "path"] {
        if items.iter().all(|i| i.get(key).is_some()) {
            let names: Vec<String> = items.iter().map(|i| str_of(&i[key])).collect();
            let set: std::collections::HashSet<&String> = names.iter().collect();
            if set.len() == names.len() {
                return Some(names.into_iter().zip(items.iter().cloned()).collect());
            }
        }
    }
    None
}

fn str_of(v: &Json) -> String {
    match v {
        Json::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Leaf-level differences as `[{"path": "tags/FLOW_1/scan_ms", "old": 100, "new": 1000}]`; a missing side is null.
/// Objects recurse; lists of named objects are matched by id or name.
pub fn changes(old: &Json, new: &Json, path: &str, out: &mut Vec<Json>) {
    if let (Json::Object(o), Json::Object(n)) = (old, new) {
        let keys: Vec<&String> = o.keys().chain(n.keys().filter(|k| !o.contains_key(*k))).collect();
        for key in keys {
            let sub = if path.is_empty() { key.clone() } else { format!("{path}/{key}") };
            match (o.get(key), n.get(key)) {
                (Some(a), None) => out.push(json!({"path": sub, "old": a, "new": Json::Null})),
                (None, Some(b)) => out.push(json!({"path": sub, "old": Json::Null, "new": b})),
                (Some(a), Some(b)) => changes(a, b, &sub, out),
                (None, None) => {}
            }
        }
        return;
    }
    if let (Json::Array(o), Json::Array(n)) = (old, new) {
        if o != n {
            if let (Some(ko), Some(kn)) = (keyed(o), keyed(n)) {
                changes(&Json::Object(ko), &Json::Object(kn), path, out);
                return;
            }
        }
    }
    if old != new {
        out.push(json!({"path": path, "old": old, "new": new}));
    }
}

fn devices_of(df: &Json) -> Vec<(String, Json)> {
    df["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| c["devices"].as_array().into_iter().flatten())
        .map(|d| (str_of(&d["id"]), d.clone()))
        .collect()
}

fn dev_row(id: &str, d: &Json) -> Json {
    json!({"id": id, "driver": d.get("driver"), "host": d.get("host"), "tags": d["tags"].as_array().map_or(0, Vec::len)})
}

fn without_key(v: &Json, key: &str) -> Json {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove(key);
    }
    v
}

/// What replacing `devices.json` `old` with `new` changes, by channel, device and tag (the report the wizard shows).
pub fn devices_file_diff(old: &Json, new: &Json) -> Json {
    let by_name = |df: &Json| -> Vec<(String, Json)> {
        df["channels"].as_array().into_iter().flatten().map(|c| (str_of(&c["name"]), c.clone())).collect()
    };
    let (old_ch, new_ch) = (by_name(old), by_name(new));
    let (old_dev, new_dev) = (devices_of(old), devices_of(new));
    fn find<'a>(v: &'a [(String, Json)], k: &str) -> Option<&'a Json> {
        v.iter().find(|(n, _)| n == k).map(|(_, j)| j)
    }
    let added: Vec<Json> =
        new_dev.iter().filter(|(i, _)| find(&old_dev, i).is_none()).map(|(i, d)| dev_row(i, d)).collect();
    let removed: Vec<Json> =
        old_dev.iter().filter(|(i, _)| find(&new_dev, i).is_none()).map(|(i, d)| dev_row(i, d)).collect();
    let tag_count = |rows: &[Json]| rows.iter().map(|r| r["tags"].as_u64().unwrap_or(0)).sum::<u64>();
    let (mut t_added, mut t_removed, mut t_changed) = (tag_count(&added), tag_count(&removed), 0u64);
    let mut changed = Vec::new();
    for (id, nd) in &new_dev {
        let Some(od) = find(&old_dev, id) else { continue };
        if od == nd {
            continue;
        }
        let mut fields = Vec::new();
        changes(&without_key(od, "tags"), &without_key(nd, "tags"), "", &mut fields);
        let tags = |d: &Json| -> Vec<(String, Json)> {
            d["tags"].as_array().into_iter().flatten().map(|t| (str_of(&t["name"]), t.clone())).collect()
        };
        let (ot, nt) = (tags(od), tags(nd));
        let tags_added: Vec<&String> = nt.iter().map(|(n, _)| n).filter(|n| find(&ot, n).is_none()).collect();
        let tags_removed: Vec<&String> = ot.iter().map(|(n, _)| n).filter(|n| find(&nt, n).is_none()).collect();
        let mut tags_changed = Vec::new();
        for (n, t) in &nt {
            if let Some(o) = find(&ot, n) {
                if o != t {
                    let mut ch = Vec::new();
                    changes(o, t, "", &mut ch);
                    tags_changed.push(json!({"name": n, "changes": ch}));
                }
            }
        }
        t_added += tags_added.len() as u64;
        t_removed += tags_removed.len() as u64;
        t_changed += tags_changed.len() as u64;
        let total = tags_changed.len();
        fields.truncate(MAX_CHANGES);
        tags_changed.truncate(MAX_CHANGES);
        changed.push(json!({"id": id, "fields": fields, "tags_added": tags_added, "tags_removed": tags_removed,
                            "tags_changed": tags_changed, "tags_changed_total": total}));
    }
    let ch_names = |v: &[(String, Json)]| v.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    let channels_added: Vec<String> = ch_names(&new_ch).into_iter().filter(|n| find(&old_ch, n).is_none()).collect();
    let channels_removed: Vec<String> = ch_names(&old_ch).into_iter().filter(|n| find(&new_ch, n).is_none()).collect();
    let channels_changed: Vec<String> = new_ch
        .iter()
        .filter(|(n, c)| find(&old_ch, n).is_some_and(|o| without_key(o, "devices") != without_key(c, "devices")))
        .map(|(n, _)| n.clone())
        .collect();
    let excl = |df: &Json| -> std::collections::BTreeSet<(String, String)> {
        df["excluded"].as_array().into_iter().flatten().map(|e| (str_of(&e["channel"]), str_of(&e["device"]))).collect()
    };
    let (eo, en) = (excl(old), excl(new));
    json!({
        "summary": {
            "channels": {"added": channels_added.len(), "removed": channels_removed.len(), "changed": channels_changed.len()},
            "devices": {"added": added.len(), "removed": removed.len(), "changed": changed.len(),
                        "unchanged": new_dev.len() - added.len() - changed.len()},
            "tags": {"added": t_added, "removed": t_removed, "changed": t_changed},
            "excluded": {"added": en.difference(&eo).count(), "removed": eo.difference(&en).count()},
        },
        "channels_added": channels_added, "channels_removed": channels_removed, "channels_changed": channels_changed,
        "devices_added": added, "devices_removed": removed, "devices_changed": changed,
        "unchanged": old == new,
    })
}

// ---------------------------------------------------------------------------------------------- the staging

pub(super) fn now_s() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(super) fn iso(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).map_or_else(String::new, |d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn is_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn new_id() -> String {
    use std::fmt::Write;
    let mut b = [0u8; 16];
    if getrandom_fill(&mut b).is_err() {
        // never reached on a platform with a random source; fall back to time and pid, which is still unguessable
        // enough for an hour-long admin-only token behind the API's own authentication
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        b.copy_from_slice(&(t ^ ((std::process::id() as u128) << 64)).to_le_bytes());
    }
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

fn getrandom_fill(b: &mut [u8]) -> Result<(), ()> {
    use ring::rand::SecureRandom;
    ring::rand::SystemRandom::new().fill(b).map_err(|_| ())
}

#[cfg(unix)]
pub(super) fn private(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}
#[cfg(not(unix))]
pub(super) fn private(_: &Path, _: u32) {}

fn safe_filename(name: Option<&str>) -> String {
    let base = Path::new(name.unwrap_or("project.json"))
        .file_name()
        .map_or_else(|| "project.json".into(), |n| n.to_string_lossy().to_string());
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ' ' | '-') { c } else { '_' })
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == ' ' || c == '.').to_string();
    let cleaned = if cleaned.is_empty() { "project.json".to_string() } else { cleaned };
    cleaned.chars().take(100).collect()
}

fn gone() -> WriteFailure {
    WriteFailure::new(404, "unknown or expired import: upload the project again")
}

/// Remove expired staged imports (and leftovers without a readable `staged.json`).
pub fn sweep(config_dir: &Path) {
    let root = config_dir.join(STAGING_DIR);
    let Ok(rd) = fs::read_dir(&root) else { return };
    let now = now_s();
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        let expires = fs::read_to_string(p.join(STAGED_FILE))
            .ok()
            .and_then(|t| serde_json::from_str::<Json>(&t).ok())
            .and_then(|d| d["expires"].as_i64())
            .or_else(|| {
                // being made right now, or a crash left it: judge by the directory's age
                fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64 + TTL_S)
            });
        if expires.is_none_or(|x| now >= x) {
            let _ = fs::remove_dir_all(&p);
        }
    }
}

pub(super) fn staged_dir(config_dir: &Path, id: &str) -> Result<PathBuf, WriteFailure> {
    if !is_id(id) {
        return Err(gone());
    }
    Ok(config_dir.join(STAGING_DIR).join(id))
}

pub(super) fn load_staged(config_dir: &Path, id: &str) -> Result<Json, WriteFailure> {
    sweep(config_dir);
    let p = staged_dir(config_dir, id)?.join(STAGED_FILE);
    let text = fs::read_to_string(p).map_err(|_| gone())?;
    serde_json::from_str(&text).map_err(|_| gone())
}

/// What a KEP import brings, in the form that is staged and applied.
pub(super) struct Kep {
    pub(super) devices_file: DevicesFile,
    pub(super) summary: Json,
    pub(super) problems: Vec<String>,
    pub(super) excluded: Json,
    pub(super) same_address: Json,
    pub(super) filename: String,
    /// The same import as a project v2 (what a merge into a project works with).
    pub(super) v2: Option<V2Import>,
}

pub(super) fn invalid(message: impl Into<String>) -> WriteFailure {
    WriteFailure::invalid(message, &[])
}

/// Is this upload a KEPServerEX project (a JSON object with a top-level `project` object)? Anything else is refused
/// with a message that says what is accepted.
fn classify(raw: &[u8]) -> Result<(), WriteFailure> {
    let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
    let doc: Json = serde_json::from_slice(raw).map_err(|e| invalid(format!("the upload is not JSON: {e}")))?;
    if doc.get("project").is_some_and(Json::is_object) {
        return Ok(());
    }
    if doc.get("format").is_some() && doc.get("files").is_some() {
        return Err(invalid("an opencap export cannot be imported through the API yet: restore its files by hand, or import a KEPServerEX project.json"));
    }
    Err(invalid("expected a KEPServerEX project.json (a top-level 'project' object)"))
}

impl ConfigWriter {
    /// Run the importer on the upload. The upload is written to a private temporary file inside `work` (so its name
    /// is the one the summary shows), read once, and removed before this returns.
    pub(super) fn run_importer(&self, raw: &[u8], filename: Option<&str>, work: &Path) -> Result<Kep, WriteFailure> {
        classify(raw)?;
        let defaults = fs::read_to_string(self.dir.join(NODE_FILE))
            .ok()
            .and_then(|t| serde_yaml_ng::from_str::<Json>(&t).ok())
            .and_then(|j| super::loader::from_json::<PollerConfig>(if j.is_null() { json!({}) } else { j }).ok())
            .map_or_else(|| PollerConfig::default().defaults, |p| p.defaults);
        let name = safe_filename(filename);
        let tmp = work.join(format!("upload-{}", new_id()));
        fs::create_dir_all(&tmp).map_err(|e| WriteFailure::new(500, e.to_string()))?;
        private(&tmp, 0o700);
        let path = tmp.join(&name);
        let result = (|| {
            fs::write(&path, raw).map_err(|e| WriteFailure::new(500, e.to_string()))?;
            private(&path, 0o600);
            import_kep(&path, &defaults).map_err(|e| invalid(format!("KEPServer import failed: {e}")))
        })();
        let _ = fs::remove_dir_all(&tmp);
        let result = result?;
        let v2 = v2_from_import(&result);
        let ImportResult { devices_file, same_address, summary, problems, log_groups: _ } = result;
        let rows: Vec<Json> = same_address
            .iter()
            .take(SAME_ADDRESS_ROWS)
            .map(|r| {
                json!({"channel": r.channel, "device": r.device, "device_id": r.device_id, "address": r.address,
                       "tags": r.tags, "dtypes": r.dtypes, "n_pairs": r.n_pairs, "classification": r.classification,
                       "reason": r.reason, "included": r.included})
            })
            .collect();
        let excluded = serde_json::to_value(&devices_file.excluded).unwrap_or(Json::Null);
        Ok(Kep {
            devices_file,
            summary,
            problems,
            excluded,
            same_address: Json::Array(rows),
            filename: name,
            v2: Some(v2),
        })
    }

    /// `POST /project/import?stage=true`: run the importer, keep its output, answer the report with an `import_id`.
    pub fn stage_import(&self, raw: &[u8], filename: Option<&str>, who: &str) -> Result<Json, WriteFailure> {
        self.stage_import_with(raw, filename, who, Prefer::Yours)
    }

    /// [`stage_import`](Self::stage_import) with the side that wins a field conflict .
    pub fn stage_import_with(
        &self,
        raw: &[u8],
        filename: Option<&str>,
        who: &str,
        prefer: Prefer,
    ) -> Result<Json, WriteFailure> {
        self.require_project()?;
        sweep(&self.dir);
        let root = self.dir.join(STAGING_DIR);
        fs::create_dir_all(&root).map_err(|e| {
            WriteFailure::new(503, format!("imports are staged in the config directory, which is not writable: {e}"))
        })?;
        private(&root, 0o700);
        let id = new_id();
        let work = root.join(&id);
        fs::create_dir_all(&work).map_err(|e| WriteFailure::new(503, e.to_string()))?;
        private(&work, 0o700);
        let made = (|| {
            let kep = self.run_importer(raw, filename, &work)?;
            let mut report = self.project_dry_run(&kep, prefer)?;
            let now = now_s();
            for (k, v) in [
                ("import_id", json!(id)),
                ("staged", json!(true)),
                ("applied", json!(false)),
                ("created_at", json!(iso(now))),
                ("expires_at", json!(iso(now + TTL_S))),
            ] {
                report[k] = v;
            }
            let staged = json!({"kind": "kepserver", "filename": kep.filename,
                "format": "project_v2", "prefer": prefer.name(),
                "base_fingerprint": super::import_project::base_fingerprint(&self.dir),
                "devices_file": without_nulls(serde_json::to_value(&kep.devices_file).map_err(|e| WriteFailure::new(500, e.to_string()))?),
                "summary": kep.summary, "problems": kep.problems,
                "log_groups": without_nulls(serde_json::to_value(kep.v2.as_ref().map(|v| &v.project.log_groups)).unwrap_or(Json::Null))});
            let doc = json!({"created": now, "expires": now + TTL_S, "who": who, "report": report, "staged": staged});
            let path = work.join(STAGED_FILE);
            fs::write(&path, doc.to_string()).map_err(|e| WriteFailure::new(503, e.to_string()))?;
            private(&path, 0o600);
            Ok(report)
        })();
        if made.is_err() {
            let _ = fs::remove_dir_all(&work);
        }
        made
    }

    /// `GET /project/import/{id}`.
    pub fn staged_report(&self, id: &str) -> Result<Json, WriteFailure> {
        // the report keeps the revision it was made against: that is the `If-Match` of the apply
        Ok(load_staged(&self.dir, id)?["report"].clone())
    }

    /// `DELETE /project/import/{id}`.
    pub fn discard_staged(&self, id: &str) -> Result<(), WriteFailure> {
        sweep(&self.dir);
        let dir = staged_dir(&self.dir, id)?;
        if !dir.is_dir() {
            return Err(gone());
        }
        fs::remove_dir_all(&dir).map_err(|e| WriteFailure::new(500, e.to_string()))
    }

    /// `POST /project/import/{id}/apply`: write what was staged (the normal atomic write, a new revision, an audit
    /// entry); the staging goes.
    pub fn apply_staged(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        if_match: Option<&str>,
    ) -> Result<Json, WriteFailure> {
        let doc = load_staged(&self.dir, id)?;
        let staged = &doc["staged"];
        let devices_file: DevicesFile = super::loader::from_json(staged["devices_file"].clone())
            .map_err(|e| WriteFailure::new(500, format!("the staged import is damaged: {e}")))?;
        if staged["format"].as_str() != Some("project_v2") {
            return Err(WriteFailure::new(
                409,
                "this staged import was made by an older version; upload the export again",
            ));
        }
        // the log groups a staged import made travel with it; one staged before they existed has none
        let log_groups: Vec<super::logger::LogGroup> = super::loader::from_json(
            staged.get("log_groups").filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([])),
        )
        .map_err(|e| WriteFailure::new(500, format!("the staged import is damaged: {e}")))?;
        let v2 = Some(v2_from_import(&ImportResult {
            devices_file: devices_file.clone(),
            same_address: Vec::new(),
            summary: Json::Null,
            problems: Vec::new(),
            log_groups,
        }));
        let kep = Kep {
            v2,
            devices_file,
            summary: staged["summary"].clone(),
            problems: staged["problems"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p.as_str().map(String::from))
                .collect(),
            excluded: Json::Null,
            same_address: Json::Null,
            filename: staged["filename"].as_str().unwrap_or("project.json").to_string(),
        };
        let prefer = staged["prefer"].as_str().and_then(Prefer::parse).unwrap_or_default();
        let fp = staged["base_fingerprint"].as_str().map(str::to_string);
        let mut report = self.write_project_import(audit, actor, &kep, prefer, if_match, fp.as_deref())?;
        let _ = fs::remove_dir_all(staged_dir(&self.dir, id)?);
        report["import_id"] = json!(id);
        report["staged"] = json!(false);
        Ok(report)
    }

    /// `POST /project/import?dry_run=false`: run and write in one call.
    pub fn import_now(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        raw: &[u8],
        filename: Option<&str>,
        if_match: Option<&str>,
    ) -> Result<Json, WriteFailure> {
        self.import_now_with(audit, actor, raw, filename, if_match, Prefer::Yours)
    }

    /// [`import_now`](Self::import_now) with the side that wins a field conflict (a project v2).
    pub fn import_now_with(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        raw: &[u8],
        filename: Option<&str>,
        if_match: Option<&str>,
        prefer: Prefer,
    ) -> Result<Json, WriteFailure> {
        check_if_match(if_match, &config_revision(&self.dir))?;
        sweep(&self.dir);
        let work = self.dir.join(STAGING_DIR).join(format!("tmp-{}", new_id()));
        fs::create_dir_all(&work).map_err(|e| WriteFailure::new(503, e.to_string()))?;
        private(&work, 0o700);
        let kep = self.run_importer(raw, filename, &work);
        let _ = fs::remove_dir_all(&work);
        self.write_project_import(audit, actor, &kep?, prefer, if_match, None)
    }

    /// `POST /project/import` without `stage` and with `dry_run` (the default): the report, nothing kept.
    pub fn import_dry_run(&self, raw: &[u8], filename: Option<&str>) -> Result<Json, WriteFailure> {
        self.import_dry_run_with(raw, filename, Prefer::Yours)
    }

    /// [`import_dry_run`](Self::import_dry_run) with the side that wins a field conflict (a project v2).
    pub fn import_dry_run_with(
        &self,
        raw: &[u8],
        filename: Option<&str>,
        prefer: Prefer,
    ) -> Result<Json, WriteFailure> {
        sweep(&self.dir);
        let work = self.dir.join(STAGING_DIR).join(format!("tmp-{}", new_id()));
        fs::create_dir_all(&work).map_err(|e| WriteFailure::new(503, e.to_string()))?;
        private(&work, 0o700);
        let kep = self.run_importer(raw, filename, &work);
        let _ = fs::remove_dir_all(&work);
        self.project_dry_run(&kep?, prefer)
    }
}

// ------------------------------------------------------------------------------------------------ text diffs

/// A unified diff of a text file (for a report that shows what a YAML file would become).
pub fn text_diff(old: Option<&str>, new: Option<&str>, name: &str) -> Json {
    let (o, n) = (old.unwrap_or(""), new.unwrap_or(""));
    let a: Vec<&str> = o.split_inclusive('\n').collect();
    let b: Vec<&str> = n.split_inclusive('\n').collect();
    let (mut lo, mut hi_a, mut hi_b) = (0, a.len(), b.len());
    while lo < hi_a && lo < hi_b && a[lo] == b[lo] {
        lo += 1;
    }
    while hi_a > lo && hi_b > lo && a[hi_a - 1] == b[hi_b - 1] {
        hi_a -= 1;
        hi_b -= 1;
    }
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("--- {}\n", if old.is_some() { format!("{name} (current)") } else { "/dev/null".into() }));
    lines.push(format!("+++ {}\n", if new.is_some() { format!("{name} (imported)") } else { "/dev/null".into() }));
    lines.push(format!("@@ -{},{} +{},{} @@\n", lo + 1, hi_a - lo, lo + 1, hi_b - lo));
    let nl = |s: &str| if s.ends_with('\n') { s.to_string() } else { format!("{s}\n") };
    lines.extend(a[lo..hi_a].iter().map(|l| format!("-{}", nl(l))));
    lines.extend(b[lo..hi_b].iter().map(|l| format!("+{}", nl(l))));
    let total = lines.len();
    lines.truncate(MAX_TEXT_DIFF_LINES);
    json!({"unchanged": old == new, "created": old.is_none() && new.is_some(), "diff": lines.concat(),
           "truncated": total.saturating_sub(MAX_TEXT_DIFF_LINES)})
}
