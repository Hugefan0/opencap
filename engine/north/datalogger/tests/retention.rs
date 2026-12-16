//! Retention (`retain_days`, docs/spec/data-logger.md section 5a) with an injected clock: the passes of the SQLite and
//! CSV sinks and of the running logger, and the guard that refuses a pass when the wall clock has stepped. The wall
//! clock and the monotonic clock are two numbers the test moves by hand, so a jump of days takes no time. ODBC is in
//! `odbc.rs` and `odbc_pg.rs`, PostgreSQL in `postgres.rs` (both need a driver or a server).

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;

use opencap_core::config::logger::{LogGroup, LoggerNodeCfg};
use opencap_core::config::{Channel, DType, Device, Tag};
use opencap_core::store::TagStore;
use opencap_datalogger::sink::csv::{CsvSink, Rotation};
use opencap_datalogger::sink::sqlite::SqliteSink;
use opencap_datalogger::sink::{Entry, PruneGuard, Retention, Sink, Verdict};
use opencap_datalogger::{Backoff, Cell, ColType, Column, LoggerPlugin, Record};
use opencap_north::plugin::{self, DeviceStatusReader, NorthContext};

mod clock;
use clock::{control, t0, ManualClock, HOUR};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("opencap-logger-retention-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn time_cell(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// A one-row entry of `table` made `ago` before `t0`.
fn entry(id: i64, table: &str, name: &str, ago: chrono::Duration) -> Entry {
    let cell = |s: String| -> Cell { Some(s) };
    Entry {
        id,
        record: Record {
            group: "g".into(),
            table: table.into(),
            create: true,
            columns: vec![
                Column::new("time", ColType::Time),
                Column::new("tag", ColType::Text),
                Column::new("value", ColType::Float),
            ],
            rows: vec![vec![cell(time_cell(t0() - ago)), cell(name.into()), cell("1".into())]],
        },
    }
}

fn rule(table: &str, days: u32) -> Retention {
    Retention { table: table.into(), time_column: "time".into(), days }
}

fn tags(db: &Path, table: &str) -> Vec<String> {
    let c = rusqlite::Connection::open(db).unwrap();
    let mut s = c.prepare(&format!("SELECT tag FROM {table} ORDER BY rowid")).unwrap();
    let out = s.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect();
    out
}

#[test]
fn the_guard_allows_the_first_look_and_the_ordinary_passing_of_time() {
    let clock = ManualClock::new(t0());
    let guard = PruneGuard::with_hold(clock.clone(), HOUR, HOUR * 24);
    assert!(matches!(guard.check(), Verdict::Allowed { accepted_step: None, .. }), "nothing to compare with yet");
    clock.pass(HOUR * 5);
    assert!(matches!(guard.check(), Verdict::Allowed { accepted_step: None, .. }));
    // a step inside the limit (an NTP correction of half an hour) is not a step
    clock.step_wall(chrono::Duration::minutes(30));
    clock.pass(HOUR);
    assert!(matches!(guard.check(), Verdict::Allowed { .. }));
    // beyond it, either way
    clock.step_wall(chrono::Duration::hours(2));
    clock.pass(HOUR);
    let Verdict::Skipped { drift, .. } = guard.check() else { panic!("a forward step is refused") };
    assert_eq!(drift, chrono::Duration::hours(2));
    let back = ManualClock::new(t0());
    let guard = PruneGuard::with_hold(back.clone(), HOUR, HOUR * 24);
    guard.check();
    back.step_wall(chrono::Duration::hours(-3));
    back.pass(HOUR);
    let Verdict::Skipped { drift, .. } = guard.check() else { panic!("a backward step is refused too") };
    assert_eq!(drift, chrono::Duration::hours(-3));
}

#[tokio::test]
async fn a_clock_that_jumps_forward_deletes_nothing_until_it_is_back_or_the_hold_is_over() {
    let d = Dir::new("sqlite-guard");
    let db = d.0.join("log.sqlite");
    let clock = ManualClock::new(t0());
    let (ctl, stats) = control(&clock);
    let mut s = SqliteSink::new(db.clone());
    s.set_retention(vec![rule("t", 1)]);
    s.set_prune_control(ctl);
    let day = chrono::Duration::days(1);
    let hours = chrono::Duration::hours;
    // five days old (really old) and ten hours old (really young)
    s.write("w", &[entry(1, "t", "old", day * 5), entry(2, "t", "young", hours(10))]).await.unwrap();

    // the first pass: nothing to compare the clock with, so it counts
    s.idle().await.unwrap();
    assert_eq!(tags(&db, "t"), ["young"]);
    assert_eq!((stats.passes(), stats.skipped()), (1, 0));
    // not due again before an hour
    clock.pass(Duration::from_secs(600));
    s.idle().await.unwrap();
    assert_eq!(stats.passes(), 1, "at most once an hour");

    // the wall clock jumps two days ahead; by it the young row is 58 hours old and would be deleted
    clock.step_wall(day * 2);
    clock.pass(HOUR);
    s.idle().await.unwrap();
    assert_eq!(tags(&db, "t"), ["young"], "a pass on a stepped clock deletes nothing");
    assert_eq!((stats.passes(), stats.skipped()), (1, 1));
    let status = stats.to_json();
    assert_eq!(status["holding"], true);
    assert_eq!(status["last_skip"]["drift_s"], (day * 2).num_seconds() as f64);
    assert_eq!(status["step_limit_s"], 3600);

    // the step stays: the next hour is refused too, because it is compared with the last good pass, not the last look
    clock.pass(HOUR);
    s.idle().await.unwrap();
    assert_eq!(tags(&db, "t"), ["young"]);
    assert_eq!(stats.skipped(), 2);

    // the clock is put right: the passes go on, with the true time
    clock.step_wall(-day * 2);
    clock.pass(HOUR);
    s.write("w", &[entry(3, "t", "day-old", hours(30))]).await.unwrap();
    s.idle().await.unwrap();
    assert_eq!(tags(&db, "t"), ["young"], "the row that is 30 hours old by the true time is deleted now");
    assert_eq!((stats.passes(), stats.skipped()), (2, 2));
    assert_eq!(stats.to_json()["holding"], false);

    // a step that stays for the whole hold is taken as the truth
    clock.step_wall(day * 3);
    for hour in 1..=25 {
        clock.pass(HOUR);
        s.idle().await.unwrap();
        // refused every hour for 24 hours, counted from the first refusal; the pass after that is let through
        let expect = if hour < 25 { vec!["young"] } else { vec![] as Vec<&str> };
        assert_eq!(tags(&db, "t"), expect, "hour {hour} of the hold");
    }
    assert_eq!((stats.passes(), stats.skipped()), (3, 2 + 24));
}

#[tokio::test]
async fn a_backward_step_and_a_step_inside_the_limit() {
    let d = Dir::new("sqlite-back");
    let db = d.0.join("log.sqlite");
    let clock = ManualClock::new(t0());
    let (ctl, stats) = control(&clock);
    let mut s = SqliteSink::new(db.clone());
    s.set_retention(vec![rule("t", 1)]);
    s.set_prune_control(ctl);
    s.write("w", &[entry(1, "t", "old", chrono::Duration::days(5))]).await.unwrap();
    s.idle().await.unwrap();
    assert!(tags(&db, "t").is_empty());
    // NTP corrects the clock by 20 minutes: inside the limit
    s.write("w", &[entry(2, "t", "old2", chrono::Duration::days(5))]).await.unwrap();
    clock.step_wall(chrono::Duration::minutes(-20));
    clock.pass(HOUR);
    s.idle().await.unwrap();
    assert!(tags(&db, "t").is_empty());
    assert_eq!((stats.passes(), stats.skipped()), (2, 0));
    // the clock goes back by 5 hours: refused (a later step forward again must not look like a jump either)
    s.write("w", &[entry(3, "t", "old3", chrono::Duration::days(5))]).await.unwrap();
    clock.step_wall(chrono::Duration::hours(-5));
    clock.pass(HOUR);
    s.idle().await.unwrap();
    assert_eq!(tags(&db, "t"), ["old3"]);
    assert_eq!(stats.skipped(), 1);
    assert!(stats.to_json()["last_skip"]["drift_s"].as_f64().unwrap() < 0.0);
}

#[cfg(unix)]
fn write_file(dir: &Path, name: &str, text: &str) {
    fs::write(dir.join(name), text).unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut n: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    n.sort();
    n
}

#[cfg(unix)]
const HEADER: &str = "time,tag,value\n";

// a link out of the directory needs a Unix file system (a Windows runner may not create symbolic links)
#[cfg(unix)]
#[tokio::test]
async fn csv_deletes_finished_files_whose_last_record_is_too_old_and_nothing_else() {
    let d = Dir::new("csv-files");
    let dir = d.0.join("logs");
    fs::create_dir_all(&dir).unwrap();
    // now is 2026-12-03 12:00 and `t` keeps 7 days: the cutoff is 2026-11-26 12:00
    write_file(
        &dir,
        "t-20261101T100000Z.csv",
        &format!("{HEADER}2026-11-01T10:00:00.000000Z,a,1\n2026-11-02T10:00:00.000000Z,b,2\n"),
    );
    // old by its name, young by its last record (a long file): kept
    write_file(
        &dir,
        "t-20261110T000000Z.csv",
        &format!("{HEADER}2026-11-10T00:00:00.000000Z,a,1\n2026-12-01T00:00:00.000000Z,b,2\n"),
    );
    // a number is added to a name that was taken
    write_file(
        &dir,
        "t-20261120T000000Z-2.csv",
        &format!("{HEADER}2026-11-20T00:00:00.000000Z,a,1\n2026-11-25T23:00:00.000000Z,b,2\n"),
    );
    // the last record's text holds a line that looks like an old record: only the quoting says where a record ends
    write_file(
        &dir,
        "t-20261101T000000Z-3.csv",
        &format!("{HEADER}2026-11-01T00:00:00.000000Z,a,1\n2026-12-02T00:00:00.000000Z,\"two\n2020-01-01T00:00:00.000000Z,lines\",1\n"),
    );
    // ... and one whose quoted text looks like a young record while the real last record is old
    write_file(
        &dir,
        "t-20261102T000000Z-4.csv",
        &format!("{HEADER}2026-11-02T00:00:00.000000Z,\"x\n2030-01-01T00:00:00.000000Z,y\",1\n"),
    );
    // nothing was ever logged in it
    write_file(&dir, "t-20261001T000000Z.csv", HEADER);
    // a record that is not a time: kept, we cannot say how old it is
    write_file(&dir, "t-20261002T000000Z.csv", &format!("{HEADER}yesterday,a,1\n"));
    // the current file, however old its rows
    write_file(&dir, "t.csv", &format!("{HEADER}2026-01-01T00:00:00.000000Z,a,1\n"));
    // another table, which has no rule
    write_file(&dir, "u-20260101T000000Z.csv", &format!("{HEADER}2026-01-01T00:00:00.000000Z,a,1\n"));
    // names that are not a finished file of `t`
    for n in [
        "t-notes.csv",
        "t-2026.csv",
        "t-20261001T000000Z-x.csv",
        "t-20261001T000000Z.csv.bak",
        "tt-20260101T000000Z.csv",
    ] {
        write_file(&dir, n, &format!("{HEADER}2026-01-01T00:00:00.000000Z,a,1\n"));
    }
    // a directory with such a name, and a link out of the directory to an old file
    fs::create_dir(dir.join("t-20260101T000000Z.csv")).unwrap();
    let outside = d.0.join("outside.csv");
    fs::write(&outside, format!("{HEADER}2026-01-01T00:00:00.000000Z,a,1\n")).unwrap();
    symlink(&outside, dir.join("t-20260102T000000Z.csv")).unwrap();

    let clock = ManualClock::new(t0());
    let (ctl, stats) = control(&clock);
    let mut s = CsvSink::new(dir.clone(), Rotation { max_bytes: 1 << 20, max_age_s: 0, keep_files: 0 });
    s.set_retention(vec![rule("t", 7)]);
    s.set_prune_control(ctl);
    s.idle().await.unwrap();

    assert_eq!(
        names(&dir),
        [
            "t-2026.csv",
            "t-20260101T000000Z.csv",
            "t-20260102T000000Z.csv",
            "t-20261001T000000Z-x.csv",
            "t-20261001T000000Z.csv.bak",
            "t-20261002T000000Z.csv",
            "t-20261101T000000Z-3.csv",
            "t-20261110T000000Z.csv",
            "t-notes.csv",
            "t.csv",
            "tt-20260101T000000Z.csv",
            "u-20260101T000000Z.csv",
        ],
        "gone: the three finished files of `t` whose last record is older than the cutoff, and the one with no record"
    );
    assert!(fs::read_to_string(&outside).unwrap().contains("2026-01-01"), "a link is never followed");
    assert_eq!(stats.passes(), 1);
}

#[tokio::test]
async fn csv_never_deletes_the_file_being_written_and_follows_the_guard() {
    let d = Dir::new("csv-flow");
    let dir = d.0.join("logs");
    let clock = ManualClock::new(t0());
    let (ctl, stats) = control(&clock);
    fn written_at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 3, 10, 30, 0).unwrap()
    }
    // a file with one row is full: every entry is a file of its own
    let mut s = CsvSink::with_clock(dir.clone(), Rotation { max_bytes: 40, max_age_s: 0, keep_files: 0 }, written_at);
    s.set_retention(vec![rule("t", 7)]);
    s.set_prune_control(ctl);
    let ago = chrono::Duration::hours(2);
    for i in 1..=4 {
        s.write("w", &[entry(i, "t", &format!("n{i}"), ago)]).await.unwrap();
    }
    let before = names(&dir);
    assert_eq!(before.iter().filter(|n| n.starts_with("t-")).count(), 3);
    assert!(before.contains(&"t.csv".to_string()));
    // an hour later nothing is old enough
    clock.pass(HOUR);
    s.idle().await.unwrap();
    assert_eq!(names(&dir), before);

    // the clock jumps a month ahead: every row would be old, but a stepped clock deletes nothing
    clock.step_wall(chrono::Duration::days(30));
    clock.pass(HOUR);
    s.idle().await.unwrap();
    assert_eq!(names(&dir), before, "the guard refused the pass");
    assert_eq!(stats.skipped(), 1);

    // the clock is right again and a week and a half have passed: the finished files go, the current one stays
    clock.step_wall(chrono::Duration::days(-30));
    clock.pass(HOUR * 24 * 10);
    s.idle().await.unwrap();
    let after = names(&dir);
    assert!(after.contains(&"t.csv".to_string()), "{after:?}");
    assert!(!after.iter().any(|n| n.starts_with("t-2")), "{after:?}");
    assert!(after.contains(&".state.json".to_string()));
    // the writer goes on after a pass
    s.write("w", &[entry(5, "t", "n5", ago)]).await.unwrap();
    assert!(fs::read_to_string(dir.join("t.csv")).unwrap().contains("n5"));
}

fn channels() -> Vec<Channel> {
    let tags = vec![Tag::new("N", "a", DType::Int32)];
    vec![Channel {
        name: "P".into(),
        enabled: true,
        devices: vec![Device::new("P/D", "P", "D", "simulator", "192.0.2.1", 1, tags)],
    }]
}

#[tokio::test(flavor = "multi_thread")]
async fn the_running_logger_prunes_and_shows_a_refused_pass_in_its_status() {
    let d = Dir::new("engine");
    let node: LoggerNodeCfg = serde_json::from_value(json!({"destinations": {
        "db": {"type": "sqlite", "path": d.0.join("out/log.sqlite")}}}))
    .unwrap();
    let groups: Vec<LogGroup> = serde_json::from_value(json!([{
        "id": "n", "select": {"include": ["P/D/N"]}, "trigger": {"kind": "on_change"}, "destination": "db",
        "table": "n", "retain_days": 1}]))
    .unwrap();
    // the table exists with an old and a young row, as if the logger had been running
    fs::create_dir_all(d.0.join("out")).unwrap();
    let db = d.0.join("out/log.sqlite");
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch("CREATE TABLE n (time TEXT, tag TEXT, value REAL, text TEXT, quality TEXT)").unwrap();
    for (time, tag) in [(t0() - chrono::Duration::days(5), "old"), (t0() - chrono::Duration::hours(10), "young")] {
        c.execute("INSERT INTO n (time, tag) VALUES (?, ?)", [time_cell(time), tag.into()]).unwrap();
    }
    drop(c);

    let clock = ManualClock::new(t0());
    let guard = PruneGuard::with_hold(clock.clone(), Duration::from_secs(3600), HOUR * 24);
    let (plugin, status) = LoggerPlugin::build(&node, &d.0.join("outbox"), &groups, &channels(), Arc::new(|_| None));
    let plugin = plugin
        .with_backoff(Backoff { first: Duration::from_millis(20), most: Duration::from_millis(100) })
        .with_prune_guard(guard);
    let destination = status.destination("db").unwrap().clone();
    destination.set_idle_every(Duration::from_millis(20));
    let store = Arc::new(TagStore::new());
    let _writer = store.register(&channels()[0].devices[0]);
    let ctx = NorthContext::new("datalogger", store.reader(), DeviceStatusReader::new(|_| None));
    let task = plugin::spawn(Box::new(plugin), ctx);

    let retention = || status.destinations()[0]["retention"].clone();
    let until = |what: &'static str, ok: &dyn Fn() -> bool| {
        let t = std::time::Instant::now();
        while !ok() {
            assert!(t.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    until("the first pass", &|| retention()["passes"] == 1 && tags(&db, "n") == ["young"]);
    assert_eq!(retention()["rules"], 1);
    assert_eq!(retention()["skipped"], 0);

    // a month ahead in a moment: refused, shown, and the young row stays
    clock.step_wall(chrono::Duration::days(30));
    clock.pass(HOUR);
    until("the refused pass", &|| retention()["skipped"] == 1);
    assert_eq!(tags(&db, "n"), ["young"]);
    assert_eq!(retention()["holding"], true);
    assert_eq!(retention()["last_skip"]["drift_s"], 30.0 * 86400.0);
    assert_eq!(retention()["passes"], 1);
    task.stop(Duration::from_secs(5)).await;
}
