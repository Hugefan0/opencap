//! The persisted state of totalizers (docs/spec/derived-tags.md section 2.4, D-571).
//!
//! A totalizer that persists keeps its total in a small JSON file, `derived-state.json` next to the outbox. The
//! [`Persister`] writes it **atomically** (a temporary file in the same directory, `fsync`, rename over the old file,
//! `fsync` of the directory) on an interval and once more at a clean shutdown, and only when what would be written
//! changed. The file is read once, when the engine starts.
//!
//! * **What is kept:** per totalizer id, the `total`, whether its reset input was high at the last evaluation (so a
//!   reset input held high across a restart is not a new rising edge) and a *fingerprint* of what the total counts (the
//!   rate input's path and its unit). The time of the last evaluation and the last rate are **not** kept: the stretch
//!   the engine was down is not integrated, as a gap of any other kind.
//! * **The recorded risk:** a crash (power loss, `kill -9`) loses what accumulated since the last write, at most one
//!   `persist_interval_s` (10 s by default). A clean stop loses nothing. A total is also lost to a restart *of the
//!   whole disk*: back the file up if the total is a figure of record.
//! * **A file that cannot be read** (not JSON, not this format, a total that is not a number) is never an error that
//!   stops the engine: it is moved aside to `<file>.corrupt`, the totals start at 0 and the reason is in the log and
//!   in `GET /api/v1/derived/_state`. An entry that is unreadable is skipped; the others are kept.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value as Json};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use opencap_core::config::derived::{DerivedKind, DerivedSpec};

use super::{totalizer_fingerprint, TotState, TotalStore};

/// The version of the file's layout.
pub const FORMAT: i64 = 1;

/// What the API shows of the persistence.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PersistStatus {
    /// A writer is running (the project has a totalizer that persists).
    pub running: bool,
    pub file: Option<PathBuf>,
    pub interval_s: u64,
    /// How many totals were read from the file at start.
    pub restored: usize,
    pub last_saved: Option<DateTime<Utc>>,
    /// The last write that failed (cleared by the next that works).
    pub last_error: Option<String>,
    /// Why the file at start could not be used, when it could not.
    pub problem: Option<String>,
}

impl PersistStatus {
    pub fn to_json(&self) -> Json {
        json!({"running": self.running, "file": self.file.as_ref().map(|p| p.display().to_string()), "interval_s": self.interval_s,
               "restored": self.restored,
               "last_saved": self.last_saved.map(opencap_core::value::iso_utc),
               "last_error": self.last_error, "problem": self.problem})
    }
}

/// The result of reading the state file at start.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub restored: usize,
    /// Why the file (or an entry of it) could not be used.
    pub problem: Option<String>,
}

/// Read `path` into `totals`. A missing file is a first start. Never fails: see the module notes.
pub fn load_into(path: &Path, totals: &TotalStore) -> Loaded {
    let raw = match std::fs::read(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Loaded { restored: 0, problem: None },
        Err(e) => {
            let problem = format!("the state file {} cannot be read: {e}; the totals start at 0", path.display());
            error!(file = %path.display(), error = %e, "derived.state_unreadable");
            return Loaded { restored: 0, problem: Some(problem) };
        }
    };
    match parse(&raw) {
        Ok((entries, skipped)) => {
            let restored = entries.len();
            let mut g = totals.lock().unwrap_or_else(|e| e.into_inner());
            for (id, st) in entries {
                g.insert(id, st);
            }
            let problem = (!skipped.is_empty()).then(|| {
                format!(
                    "{} entr{} of the state file could not be read ({}); their totals start at 0",
                    skipped.len(),
                    if skipped.len() == 1 { "y" } else { "ies" },
                    skipped.join("; ")
                )
            });
            if let Some(p) = &problem {
                warn!(file = %path.display(), problem = %p, "derived.state_partly_unreadable");
            }
            info!(file = %path.display(), restored, "derived.state_restored");
            Loaded { restored, problem }
        }
        Err(why) => {
            let aside = aside_name(path);
            let moved = std::fs::rename(path, &aside).is_ok();
            let problem = format!(
                "the state file {} cannot be used ({why}); {} the totals start at 0",
                path.display(),
                if moved {
                    format!("it was moved to {};", aside.display())
                } else {
                    "it could not be moved aside;".into()
                }
            );
            error!(file = %path.display(), reason = %why, moved, "derived.state_corrupt");
            Loaded { restored: 0, problem: Some(problem) }
        }
    }
}

fn aside_name(path: &Path) -> PathBuf {
    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    path.with_file_name(format!("{name}.corrupt"))
}

/// The entries of a state file, and a note for each one that was skipped.
fn parse(raw: &[u8]) -> Result<(BTreeMap<String, TotState>, Vec<String>), String> {
    let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
    let doc: Json = serde_json::from_slice(raw).map_err(|e| format!("not JSON: {e}"))?;
    let obj = doc.as_object().ok_or("not a JSON object")?;
    match obj.get("format").and_then(Json::as_i64) {
        Some(FORMAT) => {}
        Some(other) => return Err(format!("format {other}, this version reads {FORMAT}")),
        None => return Err("no format number".into()),
    }
    let totals = obj.get("totals").and_then(Json::as_object).ok_or("no totals object")?;
    let mut out = BTreeMap::new();
    let mut skipped = Vec::new();
    for (id, e) in totals {
        let total = e.get("total").and_then(Json::as_f64).filter(|t| t.is_finite());
        let fp = e.get("fp").and_then(Json::as_str);
        match (total, fp) {
            (Some(total), Some(fp)) => {
                let last_reset = e.get("reset_high").and_then(Json::as_bool).unwrap_or(false);
                out.insert(
                    id.clone(),
                    TotState {
                        total,
                        last_reset,
                        fp: fp.to_string(),
                        persist: true,
                        from_file: true,
                        ..Default::default()
                    },
                );
            }
            _ => skipped.push(format!("{id}: no finite total or no fingerprint")),
        }
    }
    Ok((out, skipped))
}

/// The text of the state file for the totals that persist (`saved_at` is part of the file, not of the comparison).
fn body(totals: &TotalStore) -> BTreeMap<String, Json> {
    let g = totals.lock().unwrap_or_else(|e| e.into_inner());
    g.iter()
        .filter(|(_, s)| s.persist && s.total.is_finite())
        .map(|(id, s)| (id.clone(), json!({"total": s.total, "reset_high": s.last_reset, "fp": s.fp})))
        .collect()
}

/// Write `text` to `path` so that a reader sees the old file or the new one, never half of it, and a crash after this
/// returns finds the new one on disk.
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let tmp = dir.join(format!(".{name}.tmp"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    #[cfg(unix)]
    {
        // the rename itself is only durable once the directory is
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

/// What [`reset_total`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct Reset {
    /// The total before (0 when the totalizer had no state yet).
    pub previous: f64,
    /// The total now.
    pub total: f64,
}

/// The total the state holds for the totalizer `spec` (0 when it has none yet, or has the total of another definition).
pub fn current_total(totals: &TotalStore, spec: &DerivedSpec) -> f64 {
    let g = totals.lock().unwrap_or_else(|e| e.into_inner());
    g.get(&spec.id).filter(|s| s.fp == totalizer_fingerprint(spec)).map_or(0.0, |s| s.total)
}

/// Put the total of the totalizer `spec` back to `value` (0 for a reset) in `totals`, the store the running tags and the
/// state file's writer share (D-601). The next evaluation of the tag starts counting from this moment: the stretch since its last
/// evaluation is not added to the new total, so the tag shows `value` exactly. A reset input that is high stays high (its next
/// rising edge, not the level, resets). The state is the one the tag keeps across a reload, so a total set here is kept by
/// a reload; whether it is also kept across a restart is the writer's: [`Persister::save`] writes it when the totalizer persists.
///
/// An error for a tag that is not a totalizer and for a value that is not a finite number (nothing is changed).
pub fn reset_total(totals: &TotalStore, spec: &DerivedSpec, value: f64) -> Result<Reset, String> {
    if spec.kind != DerivedKind::Totalizer {
        return Err(format!("the derived tag {:?} is not a totalizer", spec.id));
    }
    if !value.is_finite() {
        return Err("the new total must be a finite number".into());
    }
    let fp = totalizer_fingerprint(spec);
    let mut g = totals.lock().unwrap_or_else(|e| e.into_inner());
    let s = g.entry(spec.id.clone()).or_default();
    if s.fp != fp {
        // no state yet, or the total of another definition (which the next evaluation would drop)
        *s = TotState { fp, ..Default::default() };
    }
    let previous = s.total;
    s.total = value;
    s.last_t = None;
    s.last_rate = None;
    s.persist = spec.persists();
    s.from_file = false;
    Ok(Reset { previous, total: value })
}

/// Writes the state file of one node.
pub struct Persister {
    path: PathBuf,
    totals: TotalStore,
    /// The `totals` object last written (or read): an unchanged state is not written again.
    last: Mutex<Option<BTreeMap<String, Json>>>,
    status: Arc<Mutex<PersistStatus>>,
}

impl Persister {
    pub fn new(path: PathBuf, totals: TotalStore, status: Arc<Mutex<PersistStatus>>) -> Persister {
        Persister { path, totals, last: Mutex::new(None), status }
    }

    /// Treat the file's present content as written (right after [`load_into`]): the first interval writes only a change.
    pub fn assume_written(&self) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(body(&self.totals));
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write the file if the totals that persist differ from what was last written. `Ok(true)` when it wrote.
    pub fn save(&self, now: DateTime<Utc>) -> std::io::Result<bool> {
        let current = body(&self.totals);
        {
            let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            if last.as_ref() == Some(&current) {
                return Ok(false);
            }
        }
        let doc = json!({"format": FORMAT, "saved_at": opencap_core::value::iso_utc(now), "totals": current});
        let text = format!("{}\n", serde_json::to_string_pretty(&doc).unwrap_or_default());
        let result = write_atomic(&self.path, &text);
        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        match &result {
            Ok(()) => {
                *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(current);
                st.last_saved = Some(now);
                st.last_error = None;
            }
            Err(e) => {
                // logged when it starts to fail, not at every interval
                if st.last_error.is_none() {
                    error!(file = %self.path.display(), error = %e, "derived.state_write_failed");
                }
                st.last_error = Some(format!("{}: {e}", self.path.display()));
            }
        }
        result.map(|()| true)
    }

    /// Save every `interval` until `stop`, then once more (the clean shutdown).
    pub async fn run(self: Arc<Self>, interval: Duration, stop: CancellationToken) {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await; // the first tick is now
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                _ = tick.tick() => {
                    let me = self.clone();
                    // an fsync does not belong on an executor thread
                    let _ = tokio::task::spawn_blocking(move || me.save(Utc::now())).await;
                }
            }
        }
        let me = self.clone();
        let _ = tokio::task::spawn_blocking(move || me.save(Utc::now())).await;
    }
}
