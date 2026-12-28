//! The samples of the windows that persist, across a restart (docs/spec/derived-tags.md section 2.5, D-774).
//!
//! A window with `"persist": true` goes on after a restart with the samples it had. They are in a JSON file beside the totals,
//! `derived-state.windows.json`, as **ages** at the time the file was written, because the monotonic clock of a window begins
//! anew with every start. When the file is read, the time since then is added to every age.
//!
//! * **The time the engine was off is a gap, and nothing is made up for it.** What became older than the window meanwhile has
//!   left it, as if the engine had run without a good reading. So an average, a minimum or a maximum is that of the samples there
//!   are, a count and a sum are low by the ones that were never taken, and a rate is measured across the gap, which is right for a
//!   counter that went on counting.
//! * **The length of the gap comes from the clock on the wall,** the only one that runs while the engine is off. If that clock is
//!   behind the file, nobody can tell how old the samples are, and the windows start empty.
//! * **Bounded in size:** `MAX_KEPT_WINDOW_SAMPLES` over the node, checked when the project is loaded.
//! * **Bounded in writes:** the file is written every `window_persist_interval_s` and at a clean stop, only when something changed,
//!   and a large file less often: on average at most [`BYTES_PER_SECOND`].

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value as Json};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use opentag_core::config::derived::DerivedSpec;
use opentag_core::files;
use opentag_core::sync::lock;
use opentag_core::value::{iso_utc, Quality};

use super::state::{Loaded, PersistStatus};
use super::window::{Acc, Held, WinOut};
use super::{fingerprint_of, new_window, quality_named, DerivedState, WinEntry};
use crate::state_file;

/// The version of the file's layout.
pub const FORMAT: i64 = 1;
/// What writing the file may cost a disk on average. The largest file (3 MB) is written about every three minutes.
pub const BYTES_PER_SECOND: u64 = 16 * 1024;
/// A clock that was set back by less than this between the last write and the start does not cost the samples.
const CLOCK_SLACK_MS: i64 = 10_000;

/// What moves the times of a window between its clocks and the ages in the file.
#[derive(Clone, Copy)]
struct Times {
    mono: i64,
    wall: i64,
    /// `began` is a time on the wall: the window follows the clock.
    on_the_clock: bool,
}

impl Times {
    fn began(self) -> i64 {
        if self.on_the_clock {
            self.wall
        } else {
            self.mono
        }
    }
}

// ------------------------------------------------------------------------------------------------- the form of a window

fn sample_json(at: i64, (t, v): (i64, f64)) -> Json {
    json!([at - t, v])
}

fn end_json(e: WinOut) -> Json {
    match e {
        WinOut::Value(v) => json!({"value": v}),
        WinOut::Bad(q) => json!({"quality": q.as_str()}),
    }
}

fn held_json(h: &Held, now: Times) -> Json {
    let mut out = Map::new();
    if !h.ring.is_empty() {
        out.insert("samples".into(), h.ring.iter().map(|s| sample_json(now.mono, *s)).collect());
    }
    if let Some(q) = h.ring_bad {
        out.insert("bad".into(), json!(q.as_str()));
    }
    if let Some(start) = h.start {
        out.insert("began".into(), json!(now.began() - start));
        let mut acc = Map::new();
        if let (Some(first), Some(last)) = (h.acc.first, h.acc.last) {
            acc.insert("n".into(), json!(h.acc.n));
            acc.insert("sum".into(), json!(h.acc.sum));
            acc.insert("min".into(), json!(h.acc.min));
            acc.insert("max".into(), json!(h.acc.max));
            acc.insert("first".into(), sample_json(now.mono, first));
            acc.insert("last".into(), sample_json(now.mono, last));
        }
        if let Some(q) = h.acc.last_bad {
            acc.insert("bad".into(), json!(q.as_str()));
        }
        out.insert("open".into(), Json::Object(acc));
    }
    if let Some(e) = h.ended {
        out.insert("ended".into(), end_json(e));
    }
    Json::Object(out)
}

fn quality(e: &Json) -> Option<Quality> {
    e.as_str().and_then(|q| quality_named(q).ok())
}

/// A sample from the file; `at` is when the file was written, by the clock of the samples now.
fn sample(at: i64, e: &Json) -> Option<(i64, f64)> {
    let age = e.get(0)?.as_i64().filter(|a| *a >= 0)?;
    Some((at.checked_sub(age)?, e.get(1)?.as_f64()?))
}

/// The window of an entry, or `None` when a part of it cannot be read. `saved` is the time of the file on the clocks of now.
fn held_of(e: &Json, saved: Times) -> Option<Held> {
    let mut held = Held::NOTHING;
    if let Some(list) = e.get("samples") {
        held.ring = list.as_array()?.iter().map(|s| sample(saved.mono, s)).collect::<Option<VecDeque<_>>>()?;
        if held.ring.iter().zip(held.ring.iter().skip(1)).any(|(a, b)| a.0 > b.0) {
            return None;
        }
    }
    if let Some(q) = e.get("bad") {
        held.ring_bad = Some(quality(q)?);
    }
    if let Some(age) = e.get("began") {
        held.start = Some(saved.began().checked_sub(age.as_i64()?)?);
        let open = e.get("open")?;
        if let Some(n) = open.get("n") {
            let number = |k: &str| open.get(k).and_then(Json::as_f64);
            held.acc = Acc {
                n: n.as_u64()?,
                sum: number("sum")?,
                min: number("min")?,
                max: number("max")?,
                first: Some(sample(saved.mono, open.get("first")?)?),
                last: Some(sample(saved.mono, open.get("last")?)?),
                last_bad: None,
            };
        }
        if let Some(q) = open.get("bad") {
            held.acc.last_bad = Some(quality(q)?);
        }
    }
    if let Some(ended) = e.get("ended") {
        held.ended = Some(match ended.get("value") {
            Some(v) => WinOut::Value(v.as_f64()?),
            None => WinOut::Bad(quality(ended.get("quality")?)?),
        });
    }
    Some(held)
}

// ------------------------------------------------------------------------------------------------- reading

/// Read the windows of `specs` from `path` into `state`. A missing file is a first start, and nothing here stops the engine.
pub fn load_into(path: &Path, specs: &[DerivedSpec], state: &DerivedState, now: DateTime<Utc>) -> Loaded {
    let raw = match std::fs::read(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Loaded { restored: 0, problem: None },
        Err(e) => return unusable(path, format!("the file {} cannot be read: {e}", path.display())),
    };
    let saved = state_file::parse(&raw, FORMAT).and_then(|doc| {
        let at = doc.get("saved_at").and_then(Json::as_str).and_then(|t| DateTime::parse_from_rfc3339(t).ok());
        let windows = doc.get("windows").and_then(Json::as_object).cloned();
        Ok((at.ok_or("no time it was saved at")?.timestamp_millis(), windows.ok_or("no windows object")?))
    });
    let (saved_at, windows) = match saved {
        Ok(s) => s,
        Err(why) => return unusable(path, state_file::set_aside(path, &why, "the windows start empty").1),
    };
    let off = now.timestamp_millis() - saved_at;
    if off < -CLOCK_SLACK_MS {
        return unusable(
            path,
            format!(
                "the clock of this computer is {} s behind the time in {}, so nobody can tell how old its samples are",
                -off / 1000,
                path.display()
            ),
        );
    }
    let mono_now = (state.mono)();
    let mut restored = 0;
    let mut skipped = Vec::new();
    for spec in specs.iter().filter(|s| s.keeps_window()) {
        let Some(entry) = windows.get(&spec.id) else { continue };
        let paths: Vec<String> = spec.inputs.values().cloned().collect();
        let fp = fingerprint_of(spec, &paths);
        if entry.get("fp").and_then(Json::as_str) != Some(fp.as_str()) {
            continue; // the definition was changed while the engine was off: a new window, as after a reload
        }
        let mut window = new_window(spec);
        let saved = Times { mono: mono_now - off.max(0), wall: saved_at, on_the_clock: window.follows_the_clock() };
        let Some(held) = held_of(entry, saved) else {
            skipped.push(spec.id.as_str());
            continue;
        };
        window.restore(held);
        restored += usize::from(window.has_samples_at(mono_now));
        lock(&state.windows).entry(spec.id.clone()).or_insert(WinEntry { fp, window, keep: true });
    }
    info!(file = %path.display(), restored, off_s = off.max(0) / 1000, "derived.windows_restored");
    if skipped.is_empty() {
        return Loaded { restored, problem: None };
    }
    let problem = format!("some windows in {} cannot be read and start empty: {}", path.display(), skipped.join(", "));
    Loaded { restored, ..unusable(path, problem) }
}

fn unusable(path: &Path, problem: String) -> Loaded {
    warn!(file = %path.display(), problem = %problem, "derived.windows_unusable");
    Loaded { restored: 0, problem: Some(problem) }
}

// ------------------------------------------------------------------------------------------------- writing

/// What the file has: of each window the fingerprint, whether it follows the clock, and what it holds.
type Kept = BTreeMap<String, (String, bool, Held)>;

/// Writes the file of the windows.
pub struct WindowFile {
    path: PathBuf,
    state: DerivedState,
    /// What was written last: windows that did not change are not written again.
    last: Mutex<Option<Kept>>,
    status: Arc<Mutex<PersistStatus>>,
}

impl WindowFile {
    pub fn new(path: PathBuf, state: DerivedState, status: Arc<Mutex<PersistStatus>>) -> WindowFile {
        WindowFile { path, state, last: Mutex::new(None), status }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write the file if a window changed since the last time. The bytes written, 0 when nothing was.
    pub fn save(&self, now: DateTime<Utc>) -> std::io::Result<u64> {
        // the windows are copied under the lock and turned into text without it: the tags go on
        let (kept, mono) = {
            let g = lock(&self.state.windows);
            let kept: Kept = g
                .iter()
                .filter(|(_, e)| e.keep)
                .map(|(id, e)| (id.clone(), (e.fp.clone(), e.window.follows_the_clock(), e.window.content().clone())))
                .collect();
            (kept, (self.state.mono)())
        };
        if lock(&self.last).as_ref() == Some(&kept) {
            return Ok(0);
        }
        let windows: Map<String, Json> = kept
            .iter()
            .map(|(id, (fp, on_the_clock, held))| {
                let times = Times { mono, wall: now.timestamp_millis(), on_the_clock: *on_the_clock };
                let mut e = held_json(held, times);
                e["fp"] = json!(fp);
                (id.clone(), e)
            })
            .collect();
        // no indentation: this file can be large, and nobody edits it
        let text = format!("{}\n", json!({"format": FORMAT, "saved_at": iso_utc(now), "windows": windows}));
        let result = files::replace(&self.path, &text);
        let mut status = lock(&self.status);
        match &result {
            Ok(()) => {
                *lock(&self.last) = Some(kept);
                status.last_saved = Some(now);
                status.last_error = None;
            }
            Err(e) => {
                // logged when it starts to fail, not at every interval
                if status.last_error.is_none() {
                    error!(file = %self.path.display(), error = %e, "derived.windows_write_failed");
                }
                status.last_error = Some(format!("{}: {e}", self.path.display()));
            }
        }
        result.map(|()| text.len() as u64)
    }

    /// Save every `interval`, a large file less often, until `stop`, then once more (the clean shutdown).
    pub async fn run(self: Arc<Self>, interval: Duration, stop: CancellationToken) {
        let mut pause = interval;
        loop {
            let last = tokio::select! {
                () = stop.cancelled() => true,
                () = tokio::time::sleep(pause) => false,
            };
            let me = self.clone();
            // an fsync does not belong on an executor thread
            let written = tokio::task::spawn_blocking(move || me.save(Utc::now())).await;
            if last {
                return;
            }
            pause = pause_after(interval, written.ok().and_then(Result::ok).unwrap_or(0));
        }
    }
}

/// How long to wait after a write of so many bytes.
fn pause_after(interval: Duration, bytes: u64) -> Duration {
    interval.max(Duration::from_secs(bytes / BYTES_PER_SECOND))
}

#[cfg(test)]
mod tests;
