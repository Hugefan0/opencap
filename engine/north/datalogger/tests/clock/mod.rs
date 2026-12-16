//! A wall clock and a monotonic clock the test moves by hand, for the retention guard (`sink::prune`). Shared by the tests
//! that prune (`retention.rs`, `postgres.rs`, `odbc.rs`, `odbc_pg.rs`).
#![allow(dead_code)] // each test file uses part of it

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};

use opencap_datalogger::sink::{Clock, PruneControl, PruneGuard, PruneStats};

/// `pass` moves both clocks (time going by); `step_wall` moves only the wall clock (an NTP step, a manual change).
pub struct ManualClock {
    wall: Mutex<DateTime<Utc>>,
    mono: Mutex<Duration>,
}

impl ManualClock {
    pub fn new(wall: DateTime<Utc>) -> Arc<ManualClock> {
        Arc::new(ManualClock { wall: Mutex::new(wall), mono: Mutex::new(Duration::from_secs(1000)) })
    }

    pub fn pass(&self, d: Duration) {
        *self.wall.lock().unwrap() += chrono::Duration::from_std(d).unwrap();
        *self.mono.lock().unwrap() += d;
    }

    pub fn step_wall(&self, d: chrono::Duration) {
        *self.wall.lock().unwrap() += d;
    }
}

impl Clock for ManualClock {
    fn wall(&self) -> DateTime<Utc> {
        *self.wall.lock().unwrap()
    }

    fn mono(&self) -> Duration {
        *self.mono.lock().unwrap()
    }
}

pub const HOUR: Duration = Duration::from_secs(3600);

/// The true time of the tests: 2026-12-03 12:00 UTC.
pub fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 3, 12, 0, 0).unwrap()
}

/// A guard on `clock` with a step limit of an hour and a hold of a day, and the numbers it feeds.
pub fn control(clock: &Arc<ManualClock>) -> (PruneControl, Arc<PruneStats>) {
    let guard = PruneGuard::with_hold(clock.clone(), HOUR, HOUR * 24);
    let stats = Arc::new(PruneStats::default());
    (PruneControl::new(guard, stats.clone()), stats)
}
