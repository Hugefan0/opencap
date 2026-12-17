//! Clock steps (NTP jump, manual change, DST): nothing here runs the engine under a stepped clock (no libfaketime), so this
//! is the next best thing: a source audit that fails when wall-clock time enters the code whose timing must not follow it.
//!
//! The rule: leases, heartbeats, takeover, give-back, the witness table and the alarm delays and rate windows run on the
//! monotonic clock (`Instant`, `tokio::time`, `opencap_core::value::mono`). The wall clock (`Utc::now`, `now_utc`,
//! `SystemTime`) may label a record or a status, never decide a duration. Each use below is a label; a new one fails this
//! test until it is read and added, with the reason, to the list.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Lines of non-test code that name a wall-clock source.
fn wall_clock_lines(file: &Path) -> Vec<String> {
    let src = std::fs::read_to_string(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    // everything before the unit tests of the file
    let code = src.split("#[cfg(test)]").next().unwrap_or(&src);
    code.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("//"))
        .filter(|l| {
            l.contains("Utc::now") || l.contains("now_utc()") || l.contains("SystemTime") || l.contains("UNIX_EPOCH")
        })
        .map(String::from)
        .collect()
}

fn audit(file: &str, allowed: &[&str]) {
    let path = root().join(file);
    let found = wall_clock_lines(&path);
    let unexpected: Vec<&String> = found.iter().filter(|l| !allowed.iter().any(|a| l.contains(a))).collect();
    assert!(
        unexpected.is_empty(),
        "{file}: wall-clock time in code that must run on the monotonic clock; read it, then list it in tests/clock_audit.rs with the reason:\n{}",
        unexpected.iter().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn the_redundancy_pair_keeps_time_with_the_monotonic_clock() {
    // two labels shown on the status page: when the standby last copied the alarms and the project
    audit(
        "crates/opencap-engine/src/redundancy.rs",
        &["alarm_synced_at = Some(chrono::Utc::now()", "project_synced_at = Some(chrono::Utc::now()"],
    );
    // the witness table's leases are `Instant`s
    audit("crates/opencap-engine/src/witness.rs", &[]);
}

#[test]
fn alarm_delays_and_windows_use_the_monotonic_clock() {
    // `Now { ms: mono(), utc: now_utc() }`: `ms` decides, `utc` is the timestamp of the record
    audit("north/alarms/src/service.rs", &["utc: now_utc()"]);
    for f in ["machine.rs", "monitor.rs", "record.rs", "store.rs", "engine.rs"] {
        let p = format!("north/alarms/src/{f}");
        if root().join(&p).exists() {
            audit(&p, &[]);
        }
    }
}

#[test]
fn the_data_logger_stamps_records_with_the_wall_clock_and_the_retention_cutoff_goes_through_the_guard() {
    // record, status and error times
    audit(
        "north/datalogger/src/engine.rs",
        &[
            "c.last_row = Some(iso_utc(Utc::now()))",
            "running.group.changed(d, &values, now, Utc::now())",
            "running.group.tick(&values, now, Utc::now())",
        ],
    );
    audit("north/datalogger/src/destination.rs", &["iso_utc(Utc::now())"]);
    // the retention cutoff (`retain_days`) was the one wall-clock decision (docs/known-gaps.md, "Clock steps"): it is now
    // `now - days` with `now` from `sink::prune`, which refuses a pass when the wall clock has moved against the monotonic
    // clock by more than `logger.prune_step_limit_s`. `SystemClock::wall` is the only place the wall clock is read for it;
    // no sink reads it for a cutoff.
    audit("north/datalogger/src/sink/prune.rs", &["Utc::now()"]);
    for sink in ["sqlite.rs", "postgres.rs", "odbc.rs", "odbc_dialect.rs", "mod.rs"] {
        audit(&format!("north/datalogger/src/sink/{sink}"), &[]);
    }
    // a CSV file is closed after `max_age_s` by the wall clock: a step closes it early or late and deletes nothing; its
    // retention is the guard's
    audit("north/datalogger/src/sink/csv.rs", &["Self::with_clock(dir, rotation, Utc::now)"]);
}

/// The retention cutoff of the logger, run with an injected clock: a wall clock that jumps forward between two passes
/// makes the next pass refuse (and count it) instead of deleting rows that are younger than `retain_days`.
#[tokio::test]
async fn a_forward_jump_of_the_wall_clock_does_not_make_the_logger_delete_young_rows() {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use chrono::{DateTime, TimeZone, Utc};
    use opencap_datalogger::sink::sqlite::SqliteSink;
    use opencap_datalogger::sink::{Clock, Entry, PruneControl, PruneGuard, PruneStats, Retention, Sink};
    use opencap_datalogger::{ColType, Column, Record};

    struct Injected(Mutex<(DateTime<Utc>, Duration)>);
    impl Clock for Injected {
        fn wall(&self) -> DateTime<Utc> {
            self.0.lock().unwrap().0
        }
        fn mono(&self) -> Duration {
            self.0.lock().unwrap().1
        }
    }
    let t0 = Utc.with_ymd_and_hms(2026, 12, 3, 12, 0, 0).unwrap();
    let clock = Arc::new(Injected(Mutex::new((t0, Duration::from_secs(1000)))));
    let hour = Duration::from_secs(3600);
    let row = |id: i64, name: &str, ago: chrono::Duration| Entry {
        id,
        record: Record {
            group: "g".into(),
            table: "t".into(),
            create: true,
            columns: vec![Column::new("time", ColType::Time), Column::new("tag", ColType::Text)],
            rows: vec![vec![
                Some((t0 - ago).to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
                Some(name.to_string()),
            ]],
        },
    };
    let dir = std::env::temp_dir().join(format!("opencap-clock-audit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("log.sqlite");
    let left = || -> Vec<String> {
        let c = rusqlite::Connection::open(&db).unwrap();
        let mut s = c.prepare("SELECT tag FROM t ORDER BY rowid").unwrap();
        let rows = s.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect();
        rows
    };

    let stats = Arc::new(PruneStats::default());
    let mut sink = SqliteSink::new(db.clone());
    sink.set_retention(vec![Retention { table: "t".into(), time_column: "time".into(), days: 1 }]);
    sink.set_prune_control(PruneControl::new(PruneGuard::new(clock.clone(), hour), stats.clone()));
    sink.write("w", &[row(1, "old", chrono::Duration::days(5)), row(2, "young", chrono::Duration::hours(10))])
        .await
        .unwrap();
    sink.idle().await.unwrap();
    assert_eq!(left(), ["young"], "a pass on a steady clock deletes what is older than retain_days");

    // the clock jumps three days forward while an hour goes by on the monotonic clock
    {
        let mut c = clock.0.lock().unwrap();
        c.0 += chrono::Duration::days(3) + chrono::Duration::hours(1);
        c.1 += hour;
    }
    sink.idle().await.unwrap();
    assert_eq!(left(), ["young"], "by the stepped clock the young row is 82 hours old; it must not be deleted");
    assert_eq!(stats.skipped(), 1, "the refused pass is counted");
    assert_eq!(stats.to_json()["holding"], true);
    let _ = std::fs::remove_dir_all(&dir);
}
