//! The persisted state of totalizers (docs/spec/derived-tags.md section 2.4, D-571).
//!
//! A totalizer that persists keeps its total in a small JSON file, `derived-state.json` next to the outbox. The
//! [`Persister`] replaces it as a whole ([`opentag_core::files::replace`]) on an interval and once more at a clean
//! shutdown, and only when what would be written changed. The file is read once, when the engine starts.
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
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opentag_core::time::Timestamp;
use serde_json::{json, Value as Json};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use opentag_core::config::derived::{DerivedKind, DerivedSpec};
use opentag_core::files;
use opentag_core::sync::lock;

use super::{totalizer_fingerprint, TotState, TotalStore};
use crate::state_file;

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
    pub last_saved: Option<Timestamp>,
    /// The last write that failed (cleared by the next that works).
    pub last_error: Option<String>,
    /// Why the file at start could not be used, when it could not.
    pub problem: Option<String>,
}

impl PersistStatus {
    pub fn to_json(&self) -> Json {
        json!({"running": self.running, "file": self.file.as_ref().map(|p| p.display().to_string()), "interval_s": self.interval_s,
               "restored": self.restored,
               "last_saved": self.last_saved.map(opentag_core::value::iso_utc),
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
            let mut g = lock(totals);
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
            let (moved, problem) = state_file::set_aside(path, &why, "the totals start at 0");
            error!(file = %path.display(), reason = %why, moved, "derived.state_corrupt");
            Loaded { restored: 0, problem: Some(problem) }
        }
    }
}

/// The entries of a state file, and a note for each one that was skipped.
fn parse(raw: &[u8]) -> Result<(BTreeMap<String, TotState>, Vec<String>), String> {
    let doc = state_file::parse(raw, FORMAT)?;
    let totals = doc.get("totals").and_then(Json::as_object).ok_or("no totals object")?;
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
    let g = lock(totals);
    g.iter()
        .filter(|(_, s)| s.persist && s.total.is_finite())
        .map(|(id, s)| (id.clone(), json!({"total": s.total, "reset_high": s.last_reset, "fp": s.fp})))
        .collect()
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
    let g = lock(totals);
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
    let mut g = lock(totals);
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
        *lock(&self.last) = Some(body(&self.totals));
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write the file if the totals that persist differ from what was last written. `Ok(true)` when it wrote.
    pub fn save(&self, now: Timestamp) -> std::io::Result<bool> {
        let current = body(&self.totals);
        {
            let last = lock(&self.last);
            if last.as_ref() == Some(&current) {
                return Ok(false);
            }
        }
        let doc = json!({"format": FORMAT, "saved_at": opentag_core::value::iso_utc(now), "totals": current});
        let text = format!("{}\n", serde_json::to_string_pretty(&doc).unwrap_or_default());
        let result = files::replace(&self.path, &text);
        let mut st = lock(&self.status);
        match &result {
            Ok(()) => {
                *lock(&self.last) = Some(current);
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
                    let _ = tokio::task::spawn_blocking(move || me.save(Timestamp::now())).await;
                }
            }
        }
        let me = self.clone();
        let _ = tokio::task::spawn_blocking(move || me.save(Timestamp::now())).await;
    }
}
