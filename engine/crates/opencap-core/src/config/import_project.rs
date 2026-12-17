//! Importing a KEPServerEX export into an existing project v2 (D-412; ADR-0013 steps 2 and 3): the three-way merge of
//! [`import_merge`](super::import_merge) wired to the project, its recorded base and the normal write path.
//!
//! * **theirs** is the new import as a project (`kep_import::v2_from_import`), **ours** the `project.json` on disk,
//!   **base** the result of the last import, kept in `config/.import-base.json` ([`BASE_FILE`]).
//! * **Where the base lives, and what is in it.** Next to `project.json`, not inside it: the project file is what the
//!   operator edits and what the API validates, the base is the importer's own memory. It holds the channels, devices
//!   and tags of the last import exactly as the importer produced them (hosts, addresses, the stub SubDeviceIds, the
//!   *names* of the environment variables that carry credentials, never a credential: the importer never reads one)
//!   and the excluded list. It is written `0600` on Unix, is outside [`config_revision`](super::config_revision) (the
//!   revision covers `project.json` and `node.yaml`) and is replaced as a whole on every applied import; deleting it
//!   only makes the next import a "no previous import" one (the project wins everywhere).
//! * **Streams, derived tags, alarms, log groups, the project's name and title, the node file and every write grant are
//!   not part of an import and are never read for writing**: the new `project.json` is the old document with `channels`,
//!   `excluded`, `revision` (+1) and `generated_*` replaced. Devices that did not change keep their text.
//! * **Writing** is the normal one: `If-Match` (428/412), one lock, the new file validated by loading the whole directory
//!   with it in place, an atomic write that keeps `project.json.bak`, an audit entry (`config.import_kep`); an unaudited
//!   or half-written import is put back. The base is written after the project and the project is put back when that
//!   fails, so a crash can leave a base that is one import behind (the next import then reports more conflicts, it never
//!   loses an edit) but never a new base with an old project.

use std::fs;
use std::io::Write as _;
use std::path::Path;

use serde_json::{json, Value as Json};

use super::audit::{Actor, AuditLog, Change};
use super::config_revision;
use super::import_merge::{merge_import_with, MergeOptions, Merged, Prefer, Protect, Side};
use super::import_stage::{iso, now_s, Kep};
use super::loader::{from_json, PROJECT_FILE};
use super::models::{Channel, ExcludedDevice, ProjectV2};
use super::reader::without_nulls;
use super::writer::{check_if_match, write_files};
use super::writes::{devices_json_text, ConfigWriter, WriteFailure};

/// The importer's memory: the last import, as it was written.
pub const BASE_FILE: &str = ".import-base.json";
const BASE_FORMAT: i64 = 1;
const MAX_CONFLICTS: usize = 500;
const MAX_CHANGES: usize = 200;

/// What the recorded base says.
#[derive(Debug, Clone)]
pub enum BaseState {
    /// No `.import-base.json`: the project was not made by an import, or the file was deleted.
    Missing,
    /// It is there and cannot be read: treated as missing (the project wins), with a warning.
    Unreadable(String),
    Found(ImportBase),
}

#[derive(Debug, Clone)]
pub struct ImportBase {
    pub imported_at: String,
    pub generated_from: Option<String>,
    pub channels: Vec<Channel>,
    pub excluded: Vec<ExcludedDevice>,
    /// The log groups the last import made (D-572); a base from before that has none.
    pub log_groups: Vec<super::logger::LogGroup>,
}

impl BaseState {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Unreadable(_) => "unreadable",
            Self::Found(_) => "recorded",
        }
    }
}

/// The text of `.import-base.json` for an import result.
pub fn base_text(
    channels: &[Channel],
    excluded: &[ExcludedDevice],
    generated_from: Option<&str>,
    at: &str,
    log_groups: &[super::logger::LogGroup],
) -> String {
    let doc = without_nulls(json!({
        "format": BASE_FORMAT,
        "note": "The last KEPServerEX import, kept so that the next one can be merged with the project (three-way merge, ADR-0013). Written by opencap; do not edit. Deleting it makes the next import keep the project as it is.",
        "imported_at": at,
        "generated_from": generated_from,
        "channels": channels,
        "excluded": excluded,
        "log_groups": log_groups,
    }));
    devices_json_text(&doc)
}

pub fn read_base(dir: &Path) -> BaseState {
    let path = dir.join(BASE_FILE);
    let raw = match fs::read(&path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BaseState::Missing,
        Err(e) => return BaseState::Unreadable(e.to_string()),
    };
    let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw);
    let doc: Json = match serde_json::from_slice(raw) {
        Ok(d) => d,
        Err(e) => return BaseState::Unreadable(e.to_string()),
    };
    if doc.get("format").and_then(Json::as_i64) != Some(BASE_FORMAT) {
        return BaseState::Unreadable("a format this version does not know".into());
    }
    let channels = from_json::<Vec<Channel>>(doc["channels"].clone());
    let excluded = from_json::<Vec<ExcludedDevice>>(doc.get("excluded").cloned().unwrap_or_else(|| json!([])));
    // an older base has no log groups; one that cannot be read is treated as having none
    let log_groups =
        from_json::<Vec<super::logger::LogGroup>>(doc.get("log_groups").cloned().unwrap_or_else(|| json!([])))
            .unwrap_or_default();
    match (channels, excluded) {
        (Ok(channels), Ok(excluded)) => BaseState::Found(ImportBase {
            imported_at: doc["imported_at"].as_str().unwrap_or_default().to_string(),
            generated_from: doc["generated_from"].as_str().map(str::to_string),
            channels,
            excluded,
            log_groups,
        }),
        (Err(e), _) | (_, Err(e)) => BaseState::Unreadable(e),
    }
}

/// Write the base next to the project: a temporary file, then a rename, `0600` on Unix.
pub fn write_base(dir: &Path, text: &str) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!("{BASE_FILE}.{}-{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let result = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, dir.join(BASE_FILE))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn sha(text: Option<&str>) -> String {
    match text {
        None => "none".into(),
        Some(t) => ring::digest::digest(&ring::digest::SHA256, t.as_bytes())
            .as_ref()
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect(),
    }
}

/// A fingerprint of the base on disk, kept with a staged import: an apply refuses a base that changed since the review.
pub(super) fn base_fingerprint(dir: &Path) -> String {
    sha(fs::read_to_string(dir.join(BASE_FILE)).ok().as_deref())
}

fn to_json<T: serde::Serialize>(v: &T) -> Json {
    without_nulls(serde_json::to_value(v).unwrap_or(Json::Null))
}

/// `merged` where it differs from the raw document, the raw text where it does not (so an import that changes one
/// device does not reformat the others).
fn keep_unchanged(raw_channels: &[Json], merged: &[Channel]) -> Vec<Json> {
    let find_ch = |name: &str| raw_channels.iter().find(|c| c.get("name").and_then(Json::as_str) == Some(name));
    merged
        .iter()
        .map(|c| {
            let m = to_json(c);
            let Some(raw) = find_ch(&c.name) else { return m };
            if from_json::<Channel>(raw.clone()).map(|r| to_json(&r)).is_ok_and(|r| r == m) {
                return raw.clone();
            }
            // device by device
            let raw_devs = raw.get("devices").and_then(Json::as_array).cloned().unwrap_or_default();
            let devs: Vec<Json> = c
                .devices
                .iter()
                .map(|d| {
                    let dm = to_json(d);
                    let found = raw_devs.iter().find(|r| r.get("id").and_then(Json::as_str) == Some(d.id.as_str()));
                    match found {
                        Some(r)
                            if from_json::<super::models::Device>(r.clone())
                                .map(|x| to_json(&x))
                                .is_ok_and(|x| x == dm) =>
                        {
                            r.clone()
                        }
                        _ => dm,
                    }
                })
                .collect();
            let mut out = m;
            out["devices"] = Json::Array(devs);
            out
        })
        .collect()
}

/// `merged` log groups, the raw text of those that did not change (so an import does not reformat what it did not touch).
fn keep_unchanged_groups(raw: &[Json], merged: &[super::logger::LogGroup]) -> Vec<Json> {
    merged
        .iter()
        .map(|g| {
            let m = to_json(g);
            raw.iter()
                .find(|r| r.get("id").and_then(Json::as_str) == Some(g.id.as_str()))
                .filter(|r| {
                    from_json::<super::logger::LogGroup>((*r).clone()).map(|x| to_json(&x)).is_ok_and(|x| x == m)
                })
                .cloned()
                .unwrap_or(m)
        })
        .collect()
}

/// Everything an import into a project works out before anything is written.
pub(super) struct Plan {
    pub merged: Merged,
    pub base: BaseState,
    pub prefer: Prefer,
    pub old_text: String,
    pub new_text: String,
    pub project_changed: bool,
    pub old_base_text: Option<String>,
    pub new_base_text: String,
    pub base_changed: bool,
    pub ours_doc: Json,
    pub merged_doc: Json,
    pub warnings: Vec<String>,
    pub stubs_added: Vec<String>,
    pub log_groups: super::kep_logger::LogMerge,
}

fn base_body(text: &str) -> Json {
    // the part of the base that matters for "did it change": everything but when, and under which file name, it was imported
    let mut v: Json = serde_json::from_str(text).unwrap_or(Json::Null);
    if let Some(o) = v.as_object_mut() {
        o.remove("imported_at");
        o.remove("generated_from"); // the name of the file the export came as
    }
    v
}

impl ConfigWriter {
    /// The merge of `kep` into the project on disk, the new `project.json` text and the new base. Writes nothing.
    pub(super) fn plan_project_import(&self, kep: &Kep, prefer: Prefer) -> Result<Plan, WriteFailure> {
        let v2 = kep.v2.as_ref().ok_or_else(|| WriteFailure::new(500, "the import has no project form"))?;
        let old_text = fs::read_to_string(self.dir.join(PROJECT_FILE))
            .map_err(|e| WriteFailure::new(503, format!("cannot read {PROJECT_FILE}: {e}")))?;
        let old_doc: Json = serde_json::from_str(old_text.strip_prefix('\u{feff}').unwrap_or(&old_text))
            .map_err(|e| WriteFailure::new(409, format!("{PROJECT_FILE} is invalid; fix it by hand first: {e}")))?;
        let project: ProjectV2 = from_json(old_doc.clone())
            .map_err(|e| WriteFailure::new(409, format!("{PROJECT_FILE} is invalid; fix it by hand first: {e}")))?;
        let base = read_base(&self.dir);
        let mut warnings = Vec::new();
        if let BaseState::Unreadable(why) = &base {
            warnings.push(format!(
                "{BASE_FILE} cannot be read ({why}): treated as if there were no previous import, so the project is kept as it is"
            ));
        }
        let protect = Protect::from_project(&old_doc, &project.channels);
        let base_side = match &base {
            BaseState::Found(b) => Some(Side { channels: &b.channels, excluded: &b.excluded }),
            _ => None,
        };
        let mut merged = merge_import_with(
            base_side,
            Side { channels: &project.channels, excluded: &project.excluded },
            Side { channels: &v2.project.channels, excluded: &v2.project.excluded },
            &MergeOptions { prefer, protect: Some(&protect) },
        );

        let ours_doc = json!({"channels": project.channels.iter().map(to_json).collect::<Vec<_>>(),
                              "excluded": project.excluded.iter().map(to_json).collect::<Vec<_>>()});
        let merged_doc = json!({"channels": merged.channels.iter().map(to_json).collect::<Vec<_>>(),
                                "excluded": merged.excluded.iter().map(to_json).collect::<Vec<_>>()});
        // the log groups: added, never removed (D-572)
        let base_logs = match &base {
            BaseState::Found(b) => Some(b.log_groups.as_slice()),
            _ => None,
        };
        let log_merge =
            super::kep_logger::merge_log_groups(base_logs, &project.log_groups, &v2.project.log_groups, prefer);
        merged.conflicts.extend(log_merge.conflicts.iter().cloned());
        merged.notes.extend(log_merge.notes.iter().cloned());
        let logs_changed = log_merge.merged != project.log_groups;
        let project_changed = ours_doc != merged_doc || logs_changed;
        let mut new_doc = old_doc.clone();
        if project_changed {
            let raw_channels = old_doc.get("channels").and_then(Json::as_array).cloned().unwrap_or_default();
            if let Some(o) = new_doc.as_object_mut() {
                o.insert("channels".into(), Json::Array(keep_unchanged(&raw_channels, &merged.channels)));
                o.insert("excluded".into(), merged_doc["excluded"].clone());
                if logs_changed {
                    let raw = old_doc.get("log_groups").and_then(Json::as_array).cloned().unwrap_or_default();
                    let groups = keep_unchanged_groups(&raw, &log_merge.merged);
                    if groups.is_empty() {
                        o.remove("log_groups");
                    } else {
                        o.insert("log_groups".into(), Json::Array(groups));
                    }
                }
                o.insert("revision".into(), json!(project.revision + 1));
                for (k, v) in
                    [("generated_from", &v2.project.generated_from), ("generated_at", &v2.project.generated_at)]
                {
                    match v {
                        Some(v) => o.insert(k.into(), json!(v)),
                        None => o.remove(k),
                    };
                }
            }
        }
        let new_text = if project_changed { devices_json_text(&without_nulls(new_doc)) } else { old_text.clone() };
        if project_changed && merged.errors.is_empty() {
            warnings.extend(self.probe_project("channels", &new_text, "project")?);
        }
        let old_base_text = fs::read_to_string(self.dir.join(BASE_FILE)).ok();
        let at = iso(now_s());
        let mut new_base_text = base_text(
            &v2.project.channels,
            &v2.project.excluded,
            v2.project.generated_from.as_deref(),
            &at,
            &v2.project.log_groups,
        );
        let base_changed = match &old_base_text {
            None => true,
            Some(old) => base_body(old) != base_body(&new_base_text),
        };
        if !base_changed {
            // the same import again: keep the file (and its time) as it is
            if let Some(old) = &old_base_text {
                new_base_text.clone_from(old);
            }
        }
        let stubs_added: Vec<String> =
            v2.stubs.iter().filter(|s| merged.summary.devices_added.contains(s)).cloned().collect();
        Ok(Plan {
            merged,
            base,
            prefer,
            old_text,
            new_text,
            project_changed,
            old_base_text,
            new_base_text,
            base_changed,
            ours_doc,
            merged_doc,
            warnings,
            stubs_added,
            log_groups: log_merge,
        })
    }

    /// The report of an import into a project (nothing written): what the merge brings, what it keeps and what it
    /// could not decide.
    pub(super) fn project_report(&self, kep: &Kep, plan: &Plan, dry_run: bool) -> Json {
        let m = &plan.merged;
        let by_kind = |k: &str| m.conflicts.iter().filter(|c| c.kind == k).count();
        let mut files = Vec::new();
        if plan.project_changed {
            files.push(PROJECT_FILE);
        }
        if plan.base_changed {
            files.push(BASE_FILE);
        }
        let s = &m.summary;
        json!({
            "kind": "kepserver", "format": "project_v2", "dry_run": dry_run, "revision": config_revision(&self.dir),
            "devices_json": super::import_stage::devices_file_diff(&plan.ours_doc, &plan.merged_doc),
            "devices_map": {"stubs_added": plan.stubs_added, "created": false, "status": "project v2: the stub SubDeviceIds are in project.json", "side_file": Json::Null},
            "overrides": {"created": false},
            "text": {},
            "files": files,
            "warnings": plan.warnings,
            "import_summary": kep.summary, "problems": kep.problems, "excluded_devices": kep.excluded,
            "same_address": kep.same_address,
            "merge": {
                "base": plan.base.name(),
                "base_imported_at": match &plan.base { BaseState::Found(b) => json!(b.imported_at), _ => Json::Null },
                "prefer": plan.prefer.name(),
                "project_changes": plan.project_changed,
                "base_recorded": plan.base_changed,
                "summary": {
                    "devices_added": s.devices_added, "devices_removed": s.devices_removed,
                    "devices_changed": s.devices_changed, "devices_kept_yours": s.devices_kept_yours,
                    "channels_added": s.channels_added, "channels_removed": s.channels_removed,
                    "tags_added": s.tags_added, "tags_removed": s.tags_removed, "tags_changed": s.tags_changed,
                    "excluded_added": s.excluded_added, "excluded_removed": s.excluded_removed,
                },
                "log_groups": {"added": plan.log_groups.added, "updated": plan.log_groups.updated,
                               "kept_yours": plan.log_groups.kept_yours},
                "conflicts_total": m.conflicts.len(),
                "conflicts_by_kind": {"field": by_kind("field"), "removed_by_import": by_kind("removed_by_import"),
                                      "removed_by_you": by_kind("removed_by_you")},
                "conflicts": m.conflicts.iter().take(MAX_CONFLICTS).map(super::import_merge::Conflict::to_json).collect::<Vec<_>>(),
                "renames": m.renames.iter().map(super::import_merge::Rename::to_json).collect::<Vec<_>>(),
                "notes": m.notes, "errors": m.errors,
                "excluded": m.excluded.len(),
            },
        })
    }

    /// Run the importer and merge: the report, nothing written (`dry_run`), or staged by the caller.
    pub(super) fn project_dry_run(&self, kep: &Kep, prefer: Prefer) -> Result<Json, WriteFailure> {
        let plan = self.plan_project_import(kep, prefer)?;
        Ok(self.project_report(kep, &plan, true))
    }

    /// Write the import into the project: the merge, the new `project.json` (one revision), the new base, an audit
    /// entry; any failure puts the old files back.
    pub(super) fn write_project_import(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        kep: &Kep,
        prefer: Prefer,
        if_match: Option<&str>,
        staged_base: Option<&str>,
    ) -> Result<Json, WriteFailure> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = config_revision(&self.dir);
        check_if_match(if_match, &current)?;
        if let Some(fp) = staged_base {
            if fp != base_fingerprint(&self.dir) {
                return Err(WriteFailure::new(
                    412,
                    "the recorded import base changed since this import was reviewed; upload the export again",
                ));
            }
        }
        let plan = self.plan_project_import(kep, prefer)?;
        if !plan.merged.errors.is_empty() {
            return Err(WriteFailure::invalid(
                format!("the merge is not safe to write: {}", plan.merged.errors.join("; ")),
                &["body"],
            ));
        }
        let mut report = self.project_report(kep, &plan, false);
        report["applied"] = json!(true);
        if !plan.project_changed && !plan.base_changed {
            report["files"] = json!([]);
            report["revision"] = json!(current);
            return Ok(report);
        }
        let files_written: Vec<String> =
            report["files"].as_array().into_iter().flatten().filter_map(|f| f.as_str().map(str::to_string)).collect();
        let put_back = |dir: &Path| {
            if plan.project_changed {
                let _ = write_files(dir, &[(PROJECT_FILE, plan.old_text.as_str())]);
            }
            if plan.base_changed {
                match &plan.old_base_text {
                    Some(t) => {
                        let _ = write_base(dir, t);
                    }
                    None => {
                        let _ = fs::remove_file(dir.join(BASE_FILE));
                    }
                }
            }
        };
        if plan.project_changed {
            write_files(&self.dir, &[(PROJECT_FILE, plan.new_text.as_str())])?;
        }
        if plan.base_changed {
            if let Err(e) = write_base(&self.dir, &plan.new_base_text) {
                put_back(&self.dir);
                return Err(WriteFailure::new(500, format!("could not record the import base ({BASE_FILE}): {e}")));
            }
        }
        let revision = config_revision(&self.dir);
        let s = &plan.merged.summary;
        let mut changes: Vec<Json> = Vec::new();
        for id in &s.devices_added {
            changes.push(json!({"path": format!("devices/{id}"), "old": Json::Null, "new": "added"}));
        }
        for id in &s.devices_removed {
            changes.push(json!({"path": format!("devices/{id}"), "old": "present", "new": Json::Null}));
        }
        for id in &s.devices_changed {
            changes.push(
                json!({"path": format!("devices/{id}"), "old": "imported earlier", "new": "changed by the import"}),
            );
        }
        changes.truncate(MAX_CHANGES);
        let entry = Change {
            action: "config.import_kep".into(),
            target: kep.filename.clone(),
            revision: Some(revision.clone()),
            files: Some(files_written),
            changes: Some(changes),
            detail: Some(json!({
                "kind": "kepserver", "format": "project_v2", "prefer": prefer.name(), "base": plan.base.name(),
                "devices_added": s.devices_added.len(), "devices_removed": s.devices_removed.len(),
                "devices_changed": s.devices_changed.len(), "tags_added": s.tags_added, "tags_removed": s.tags_removed,
                "tags_changed": s.tags_changed, "conflicts": plan.merged.conflicts.len(),
                "renames": plan.merged.renames.len(), "stubs_added": plan.stubs_added, "problems": kep.problems.len(),
                "log_groups_added": plan.log_groups.added.len(), "log_groups_updated": plan.log_groups.updated.len(),
            })),
        };
        if let Err(e) = audit.record(actor, &entry) {
            put_back(&self.dir);
            return Err(WriteFailure::new(
                503,
                format!("the audit log cannot be written, so the change was not made: {e}"),
            ));
        }
        report["revision"] = json!(revision);
        Ok(report)
    }
}

/// A summary line per kind of change for the command line.
pub fn summary_lines(report: &Json) -> Vec<String> {
    let m = &report["merge"];
    let s = &m["summary"];
    let n = |k: &str| s[k].as_array().map_or(0, Vec::len);
    let t = |k: &str| s[k].as_u64().unwrap_or(0);
    let mut out = vec![
        format!(
            "merge into the project (base: {}; on a conflict {} wins): devices +{} -{} ~{}, tags +{} -{} ~{}, {} kept as they are",
            m["base"].as_str().unwrap_or("?"),
            m["prefer"].as_str().unwrap_or("yours"),
            n("devices_added"),
            n("devices_removed"),
            n("devices_changed"),
            t("tags_added"),
            t("tags_removed"),
            t("tags_changed"),
            n("devices_kept_yours"),
        ),
        format!(
            "conflicts: {} ({} field, {} dropped by the export but yours, {} removed by you but changed by the export)",
            m["conflicts_total"],
            m["conflicts_by_kind"]["field"],
            m["conflicts_by_kind"]["removed_by_import"],
            m["conflicts_by_kind"]["removed_by_you"]
        ),
    ];
    for c in m["conflicts"].as_array().into_iter().flatten().take(20) {
        out.push(format!(
            "  {} {}: yours {} / import {}{}",
            c["kind"].as_str().unwrap_or(""),
            c["path"].as_str().unwrap_or(""),
            c["ours"],
            c["theirs"],
            c["note"].as_str().map(|n| format!(" ({n})")).unwrap_or_default()
        ));
    }
    let lg = |k: &str| m["log_groups"][k].as_array().map_or(0, Vec::len);
    if lg("added") + lg("updated") + lg("kept_yours") > 0 {
        out.push(format!(
            "log groups (added disabled, never removed): +{} ~{}, {} kept as they are",
            lg("added"),
            lg("updated"),
            lg("kept_yours")
        ));
    }
    for r in m["renames"].as_array().into_iter().flatten() {
        out.push(format!(
            "  probable rename: {} -> {} ({} of {} addresses the same)",
            r["from"].as_str().unwrap_or(""),
            r["to"].as_str().unwrap_or(""),
            r["tags_matching"],
            r["tags_to"]
        ));
    }
    for n in m["notes"].as_array().into_iter().flatten() {
        out.push(format!("  note: {}", n.as_str().unwrap_or("")));
    }
    for e in m["errors"].as_array().into_iter().flatten() {
        out.push(format!("  ERROR: {}", e.as_str().unwrap_or("")));
    }
    out
}
