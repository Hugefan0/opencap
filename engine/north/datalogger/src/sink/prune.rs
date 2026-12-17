//! Retention housekeeping shared by every sink (`retain_days`, docs/spec/data-logger.md section 5a): when a pass is due,
//! which wall-clock time it may use for its cutoff, and what the status shows of it.
//!
//! The cutoff of a pass is `now - days`, and `now` is the wall clock, which can be stepped (NTP, a manual change, a VM
//! resume). A clock that jumps far forward would make the next pass delete rows that are younger than `retain_days` by the
//! true time, and a deleted row cannot be brought back. So the wall clock is **checked against the monotonic clock**
//! ([`PruneGuard`]): between two passes both must have moved by the same amount, within `prune_step_limit_s`. When they
//! have not, the pass is refused (and counted, logged and shown in the status) and the same check is made an hour later
//! against the same reference, so a step that stays is refused every time, until the clock is put right (then the
//! passes go on) or [`HOLD`] has gone by (then the new clock is taken as the truth). Keeping rows is recoverable;
//! deleting the wrong ones is not.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{json, Value as Json};
use tracing::warn;

use super::Retention;
use opencap_core::value::iso_utc;

/// How often a sink prunes (at most).
pub const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// The default of `logger.prune_step_limit_s`: how far the wall clock may move against the monotonic clock between two
/// passes.
pub const DEFAULT_STEP_LIMIT: Duration = Duration::from_secs(3600);
/// How long a step that stays is refused before the new clock is taken as the truth (monotonic time, from the first
/// refused pass).
pub const HOLD: Duration = Duration::from_secs(24 * 3600);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The two clocks a pass looks at. The engine uses [`SystemClock`]; a test injects its own and steps the wall clock
/// without moving the monotonic one.
pub trait Clock: Send + Sync {
    /// The wall clock: what the cutoff is made of.
    fn wall(&self) -> DateTime<Utc>;
    /// A monotonic clock: time since some origin that never goes back and does not follow a step of the wall clock.
    fn mono(&self) -> Duration;
}

pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self { origin: Instant::now() }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn wall(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn mono(&self) -> Duration {
        self.origin.elapsed()
    }
}

/// What the guard says about a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Prune with this wall-clock time. `accepted_step` is set when the clock had moved and the [`HOLD`] ran out, so
    /// the new clock is the truth from now on: the size of the step.
    Allowed { now: DateTime<Utc>, accepted_step: Option<chrono::Duration> },
    /// Do not prune: the wall clock has moved against the monotonic clock by `drift` (positive: forward) since the last
    /// pass. `held` is how long this has been refused.
    Skipped { now: DateTime<Utc>, drift: chrono::Duration, held: Duration },
}

#[derive(Debug, Clone, Copy)]
struct Reference {
    wall: DateTime<Utc>,
    mono: Duration,
}

#[derive(Debug, Default)]
struct GuardState {
    /// The wall and monotonic time of the last pass that was allowed (or the first look).
    reference: Option<Reference>,
    /// The monotonic time of the first refused pass of a step that stays.
    holding_since: Option<Duration>,
}

/// Refuses a pass when the wall clock has stepped. One per process (see [`PruneGuard::process`]) so that a reload of the
/// configuration, which builds new sinks, does not forget what it has seen.
pub struct PruneGuard {
    clock: Arc<dyn Clock>,
    step_limit_s: AtomicU64,
    hold: Duration,
    state: Mutex<GuardState>,
}

impl PruneGuard {
    pub fn new(clock: Arc<dyn Clock>, step_limit: Duration) -> Arc<PruneGuard> {
        Self::with_hold(clock, step_limit, HOLD)
    }

    /// With a hold of its own (tests).
    pub fn with_hold(clock: Arc<dyn Clock>, step_limit: Duration, hold: Duration) -> Arc<PruneGuard> {
        Arc::new(PruneGuard {
            clock,
            step_limit_s: AtomicU64::new(step_limit.as_secs()),
            hold,
            state: Mutex::new(GuardState::default()),
        })
    }

    /// The guard of the process, on the system clocks.
    pub fn process() -> Arc<PruneGuard> {
        static GUARD: OnceLock<Arc<PruneGuard>> = OnceLock::new();
        GUARD.get_or_init(|| PruneGuard::new(Arc::new(SystemClock::new()), DEFAULT_STEP_LIMIT)).clone()
    }

    pub fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    pub fn step_limit(&self) -> Duration {
        Duration::from_secs(self.step_limit_s.load(Ordering::Relaxed))
    }

    /// The node's `logger.prune_step_limit_s`.
    pub fn set_step_limit(&self, limit: Duration) {
        self.step_limit_s.store(limit.as_secs(), Ordering::Relaxed);
    }

    /// May a pass use the wall clock now? The first look has nothing to compare with and is allowed.
    pub fn check(&self) -> Verdict {
        let now = self.clock.wall();
        let mono = self.clock.mono();
        let here = Reference { wall: now, mono };
        let mut st = lock(&self.state);
        let Some(last) = st.reference else {
            st.reference = Some(here);
            return Verdict::Allowed { now, accepted_step: None };
        };
        let ran = chrono::Duration::from_std(mono.saturating_sub(last.mono)).unwrap_or(chrono::Duration::MAX);
        let drift = (now - last.wall).checked_sub(&ran).unwrap_or(chrono::Duration::MAX);
        let limit = chrono::Duration::from_std(self.step_limit()).unwrap_or(chrono::Duration::MAX);
        if drift.abs() <= limit {
            st.reference = Some(here);
            st.holding_since = None;
            return Verdict::Allowed { now, accepted_step: None };
        }
        let since = *st.holding_since.get_or_insert(mono);
        let held = mono.saturating_sub(since);
        if held >= self.hold {
            st.reference = Some(here);
            st.holding_since = None;
            return Verdict::Allowed { now, accepted_step: Some(drift) };
        }
        Verdict::Skipped { now, drift, held }
    }
}

/// What a destination's status shows of its retention. Shared between the sink (which counts) and the destination
/// (which reports).
#[derive(Debug, Default)]
pub struct PruneStats {
    rules: AtomicUsize,
    passes: AtomicU64,
    skipped: AtomicU64,
    step_limit_s: AtomicU64,
    holding: AtomicBool,
    last_pass: Mutex<Option<String>>,
    last_skip: Mutex<Option<(String, f64)>>,
}

impl PruneStats {
    pub fn skipped(&self) -> u64 {
        self.skipped.load(Ordering::Relaxed)
    }

    pub fn passes(&self) -> u64 {
        self.passes.load(Ordering::Relaxed)
    }

    pub fn to_json(&self) -> Json {
        let last_skip = lock(&self.last_skip).clone();
        json!({
            "rules": self.rules.load(Ordering::Relaxed),
            "passes": self.passes(),
            "skipped": self.skipped(),
            "last_pass": lock(&self.last_pass).clone(),
            "last_skip": last_skip.map(|(time, drift_s)| json!({"time": time, "drift_s": drift_s})),
            "holding": self.holding.load(Ordering::Relaxed),
            "step_limit_s": self.step_limit_s.load(Ordering::Relaxed),
        })
    }
}

/// The guard and the numbers a sink uses; the destination makes them and hands them over.
#[derive(Clone)]
pub struct PruneControl {
    pub guard: Arc<PruneGuard>,
    pub stats: Arc<PruneStats>,
}

impl PruneControl {
    pub fn new(guard: Arc<PruneGuard>, stats: Arc<PruneStats>) -> Self {
        Self { guard, stats }
    }
}

impl Default for PruneControl {
    /// The guard of the process and numbers nobody reads.
    fn default() -> Self {
        Self { guard: PruneGuard::process(), stats: Arc::new(PruneStats::default()) }
    }
}

/// The retention of one sink: its rules, and the decision whether a pass runs now.
#[derive(Default)]
pub struct Pruner {
    rules: Vec<Retention>,
    control: PruneControl,
    /// The monotonic time of the last attempt, allowed or refused.
    last_attempt: Option<Duration>,
}

impl Pruner {
    pub fn set_rules(&mut self, rules: Vec<Retention>) {
        self.control.stats.rules.store(rules.len(), Ordering::Relaxed);
        self.rules = rules;
    }

    pub fn set_control(&mut self, control: PruneControl) {
        control.stats.rules.store(self.rules.len(), Ordering::Relaxed);
        control.stats.step_limit_s.store(control.guard.step_limit().as_secs(), Ordering::Relaxed);
        self.control = control;
    }

    pub fn rules(&self) -> &[Retention] {
        &self.rules
    }

    /// `Some(now)`: a pass is due (rules exist, an hour has gone by) and the wall clock may be used for its cutoff.
    /// `None`: nothing to do now; a refused pass is counted and logged here.
    pub fn begin(&mut self) -> Option<DateTime<Utc>> {
        if self.rules.is_empty() {
            return None;
        }
        let guard = &self.control.guard;
        let stats = &self.control.stats;
        let mono = guard.clock().mono();
        if self.last_attempt.is_some_and(|t| mono.saturating_sub(t) < PRUNE_EVERY) {
            return None;
        }
        self.last_attempt = Some(mono);
        stats.step_limit_s.store(guard.step_limit().as_secs(), Ordering::Relaxed);
        match guard.check() {
            Verdict::Allowed { now, accepted_step } => {
                if let Some(step) = accepted_step {
                    // the clock stayed away for the whole hold: it is the truth now and retention goes on
                    warn!(drift_s = step.num_seconds(), hold_s = HOLD.as_secs(), "logger.prune_clock_accepted");
                }
                stats.holding.store(false, Ordering::Relaxed);
                stats.passes.fetch_add(1, Ordering::Relaxed);
                *lock(&stats.last_pass) = Some(iso_utc(now));
                Some(now)
            }
            Verdict::Skipped { now, drift, held } => {
                stats.holding.store(true, Ordering::Relaxed);
                stats.skipped.fetch_add(1, Ordering::Relaxed);
                *lock(&stats.last_skip) = Some((iso_utc(now), drift.num_milliseconds() as f64 / 1000.0));
                // the wall clock moved against the monotonic clock: no row is deleted until it is back within the limit
                warn!(
                    drift_s = drift.num_seconds(),
                    held_s = held.as_secs(),
                    limit_s = guard.step_limit().as_secs(),
                    "logger.prune_skipped"
                );
                None
            }
        }
    }
}
