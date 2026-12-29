//! Clock steps (NTP jump, manual change, DST): nothing here runs the engine under a stepped clock (no libfaketime), so this
//! is the next best thing: a source audit that fails when wall-clock time enters the code whose timing must not follow it.
//!
//! The rule: leases, heartbeats, takeover, give-back, the witness table and the alarm delays and rate windows run on the
//! monotonic clock (`Instant`, `tokio::time`, `opentag_core::value::mono`). The wall clock (`Timestamp::now`, `now_utc`,
//! `SystemTime`) may label a record or a status, never decide a duration. Each use below is a label; a new one fails this
//! test until it is read and added, with the reason, to the list.

use opentag_testkit::guard::{self, Source};

/// The sources below `prefix` name the wall clock only where `labels` says: a file, and what is in the line.
fn audit(files: &[Source], prefix: &str, labels: &[(&str, &[&str])]) {
    let files: Vec<&Source> = files.iter().filter(|f| f.name.starts_with(prefix)).collect();
    assert!(!files.is_empty(), "nothing is called {prefix}");
    for (name, _) in labels {
        assert!(files.iter().any(|f| f.name == format!("{prefix}{name}")), "nothing is called {prefix}{name}");
    }
    let mut unexpected = Vec::new();
    for f in files {
        let known = labels.iter().filter(|(name, _)| f.name == format!("{prefix}{name}")).flat_map(|(_, lines)| *lines);
        let known: Vec<&&str> = known.collect();
        for (n, line) in f.code.lines().enumerate() {
            let reads =
                ["Timestamp::now", "now_utc()", "SystemTime", "UNIX_EPOCH"].iter().any(|clock| line.contains(clock));
            if reads && !known.iter().any(|k| line.contains(**k)) {
                unexpected.push(format!("  {}:{}: {}", f.name, n + 1, line.trim()));
            }
        }
    }
    assert!(
        unexpected.is_empty(),
        "wall-clock time in code that must run on the monotonic clock; read it, then list it in tests/clock_audit.rs with the reason:\n{}",
        unexpected.join("\n")
    );
}

#[test]
fn the_redundancy_pair_keeps_time_with_the_monotonic_clock() {
    audit(
        &guard::sources(env!("CARGO_MANIFEST_DIR")),
        "redundancy",
        &[
            // shown on the status page: when the standby last copied the project and the alarms
            ("/task.rs", &["*at = Some(Timestamp::now()"]),
            // shown there too: the last connection over TLS (a certificate is valid by the wall clock as well, which rustls reads)
            ("/link.rs", &["status.tls_ok_at = Some(Timestamp::now()"]),
            // the time a file of the project was written, to see whether it changed
            ("/copy.rs", &["type Stamp = ", "use std::time::", "SystemTime::UNIX_EPOCH"]),
        ],
    );
}

#[test]
fn alarm_delays_and_windows_use_the_monotonic_clock() {
    // `Now { ms: mono(), utc: now_utc() }`: `ms` decides, `utc` is the timestamp of the record
    audit(&guard::sources_in("north"), "north/alarms/src/", &[("service.rs", &["utc: now_utc()"])]);
}

#[test]
fn derived_tags_are_due_and_windows_age_by_the_monotonic_clock() {
    // The time on the wall comes in as `DerivedTask`'s `clock`: it stamps the values, integrates the totalizers (which skip a
    // stretch that is negative or longer than ten periods), and tells a window on the clock (`window_align`, D-774) when to
    // turn. When a tag is evaluated and when a sample is too old is decided with `Instant` and `DerivedState::mono`.
    audit(
        &guard::sources_in("north"),
        "north/streams/src/derived",
        &[
            // the time of an error, and the time of the dummy inputs of a draft
            (
                ".rs",
                &[
                    "stats.fail(Timestamp::now(), ",
                    "ts: Some(Timestamp::now()) }",
                    "set.evaluate(0, &probe, Timestamp::now())",
                ],
            ),
            // the time in the file and in the status
            ("/state.rs", &["me.save(Timestamp::now())"]),
            // the same; it is also the only way to know how long the engine was off
            ("/window_file.rs", &["me.save(Timestamp::now())"]),
        ],
    );
}

#[test]
fn the_data_logger_stamps_records_with_the_wall_clock_and_the_retention_cutoff_goes_through_the_guard() {
    audit(
        &guard::sources_in("north"),
        "north/datalogger/src/",
        &[
            // record, status and error times
            (
                "engine.rs",
                &[
                    "c.last_row = Some(iso_utc(Timestamp::now()))",
                    "running.group.changed(d, &values, now, Timestamp::now())",
                    "running.group.tick(&values, now, Timestamp::now())",
                ],
            ),
            ("destination.rs", &["iso_utc(Timestamp::now())"]),
            // the retention cutoff (`retain_days`) was the one wall-clock decision (docs/known-gaps.md, "Clock steps"): it is
            // now `now - days` with `now` from `sink::prune`, which refuses a pass when the wall clock has moved against the
            // monotonic clock by more than `logger.prune_step_limit_s`. `SystemClock::wall` is the only place the wall clock
            // is read for it; no sink reads it for a cutoff.
            ("sink/prune.rs", &["Timestamp::now()"]),
            // a CSV file is closed after `max_age_s` by the wall clock: a step closes it early or late and deletes nothing;
            // its retention is the guard's
            ("sink/csv.rs", &["Self::with_clock(dir, rotation, Timestamp::now)"]),
        ],
    );
}

/// The retention cutoff of the logger, run with an injected clock: a wall clock that jumps forward between two passes
/// makes the next pass refuse (and count it) instead of deleting rows that are younger than `retain_days`.
#[tokio::test]
async fn a_forward_jump_of_the_wall_clock_does_not_make_the_logger_delete_young_rows() {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use opentag_core::time::{days, Digits, Span, Timestamp};
    use opentag_datalogger::sink::sqlite::SqliteSink;
    use opentag_datalogger::sink::{Clock, Entry, PruneControl, PruneGuard, PruneStats, Retention, Sink};
    use opentag_datalogger::{ColType, Column, Record};

    struct Injected(Mutex<(Timestamp, Duration)>);
    impl Clock for Injected {
        fn wall(&self) -> Timestamp {
            self.0.lock().unwrap().0
        }
        fn mono(&self) -> Duration {
            self.0.lock().unwrap().1
        }
    }
    let t0 = Timestamp::utc(2026, 12, 3, 12, 0, 0).unwrap();
    let clock = Arc::new(Injected(Mutex::new((t0, Duration::from_secs(1000)))));
    let hour = Duration::from_secs(3600);
    let row = |id: i64, name: &str, ago: Span| Entry {
        id,
        record: Record {
            group: "g".into(),
            table: "t".into(),
            create: true,
            columns: vec![Column::new("time", ColType::Time), Column::new("tag", ColType::Text)],
            rows: vec![vec![Some((t0 - ago).rfc3339(Digits::Micros)), Some(name.to_string())]],
        },
    };
    let dir = std::env::temp_dir().join(format!("opentag-clock-audit-{}", std::process::id()));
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
    sink.write("w", &[row(1, "old", days(5)), row(2, "young", Span::from_hours(10))]).await.unwrap();
    sink.idle().await.unwrap();
    assert_eq!(left(), ["young"], "a pass on a steady clock deletes what is older than retain_days");

    // the clock jumps three days forward while an hour goes by on the monotonic clock
    {
        let mut c = clock.0.lock().unwrap();
        c.0 += days(3) + Span::from_hours(1);
        c.1 += hour;
    }
    sink.idle().await.unwrap();
    assert_eq!(left(), ["young"], "by the stepped clock the young row is 82 hours old; it must not be deleted");
    assert_eq!(stats.skipped(), 1, "the refused pass is counted");
    assert_eq!(stats.to_json()["holding"], true);
    let _ = std::fs::remove_dir_all(&dir);
}
