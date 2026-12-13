//! The file sinks (docs/spec/data-logger.md sections 5 and 6): rows are written once and in order, refused rows are
//! told apart from an unavailable destination, CSV files rotate by rename and survive a crash.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};

use opencap_datalogger::sink::csv::{CsvSink, Rotation};
use opencap_datalogger::sink::sqlite::SqliteSink;
use opencap_datalogger::sink::{Entry, Sink, SinkError};
use opencap_datalogger::{Cell, ColType, Column, Record};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("opencap-logger-sink-{}-{name}", std::process::id()));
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

fn entry(id: i64, table: &str, name: &str, value: &str) -> Entry {
    let cell = |s: &str| -> Cell { (!s.is_empty()).then(|| s.to_string()) };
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
                Column::new("on", ColType::Bool),
                Column::new("big", ColType::Numeric),
            ],
            rows: vec![vec![
                cell("2026-12-03T10:00:00.000000Z"),
                cell(name),
                cell(value),
                cell("true"),
                cell("18446744073709551615"),
            ]],
        },
    }
}

fn clock() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 3, 10, 30, 0).unwrap()
}

fn csv(dir: &Path, max_bytes: u64, keep_files: usize) -> CsvSink {
    CsvSink::with_clock(dir.into(), Rotation { max_bytes, max_age_s: 0, keep_files }, clock)
}

fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".csv"))
        .collect();
    names.sort();
    names
}

/// The `tag` column of every data line of the files, oldest file first.
fn tags(dir: &Path, order: &[&str]) -> Vec<String> {
    order
        .iter()
        .flat_map(|f| {
            fs::read_to_string(dir.join(f))
                .unwrap()
                .lines()
                .skip(1)
                .map(|l| l.split(',').nth(1).unwrap().to_string())
                .collect::<Vec<_>>()
        })
        .collect()
}

#[tokio::test]
async fn csv_appends_once_quotes_and_marks_null() {
    let d = Dir::new("csv");
    let mut s = csv(&d.0, 1 << 20, 0);
    let first = [entry(1, "t", "a,\"b\"", "1.5"), entry(2, "t", "c", "")];
    s.write("w1", &first).await.unwrap();
    s.write("w1", &first).await.unwrap(); // a retry after an unseen success writes nothing
    let text = fs::read_to_string(d.0.join("t.csv")).unwrap();
    assert_eq!(
        text,
        "time,tag,value,on,big\n\
         2026-12-03T10:00:00.000000Z,\"a,\"\"b\"\"\",1.5,true,18446744073709551615\n\
         2026-12-03T10:00:00.000000Z,c,,true,18446744073709551615\n"
    );
    // another outbox starts its ids again and is not taken for this one
    s.write("w2", &[entry(1, "t", "d", "2")]).await.unwrap();
    assert_eq!(fs::read_to_string(d.0.join("t.csv")).unwrap().lines().count(), 4);
}

#[tokio::test]
async fn csv_rotates_by_rename_keeps_order_and_prunes() {
    let d = Dir::new("rotate");
    let mut s = csv(&d.0, 60, 0); // a file with one row is full
    for i in 1..=4 {
        s.write("w", &[entry(i, "t", &format!("n{i}"), "1")]).await.unwrap();
    }
    let names = files(&d.0);
    assert_eq!(
        names,
        ["t-20261203T103000Z-2.csv", "t-20261203T103000Z-3.csv", "t-20261203T103000Z.csv", "t.csv"],
        "full files are renamed; an existing name is never taken"
    );
    let order = ["t-20261203T103000Z.csv", "t-20261203T103000Z-2.csv", "t-20261203T103000Z-3.csv", "t.csv"];
    assert_eq!(tags(&d.0, &order), ["n1", "n2", "n3", "n4"]);
    for f in &names {
        assert!(fs::read_to_string(d.0.join(f)).unwrap().starts_with("time,tag,"), "{f} has its header");
    }
    // new columns start a new file
    let mut s = csv(&d.0, 1 << 20, 2);
    let mut other = entry(5, "t", "n5", "1");
    other.record.columns[1].name = "name".into();
    s.write("w", &[other]).await.unwrap();
    assert!(fs::read_to_string(d.0.join("t.csv")).unwrap().starts_with("time,name,"));
    assert_eq!(files(&d.0).len(), 3, "two finished files are kept, and the current one: {:?}", files(&d.0));
}

#[tokio::test]
async fn csv_recovers_from_a_crash_and_never_destroys_a_file_it_does_not_know() {
    let d = Dir::new("crash");
    fs::write(d.0.join("u.csv"), "somebody else's\n").unwrap();
    {
        let mut s = csv(&d.0, 1 << 20, 0);
        s.write("w", &[entry(1, "t", "a", "1"), entry(2, "u", "x", "1")]).await.unwrap();
    }
    assert_eq!(fs::read_to_string(d.0.join("u-20261203T103000Z.csv")).unwrap(), "somebody else's\n");
    // a crash left half a line that was never recorded as written
    let mut text = fs::read_to_string(d.0.join("t.csv")).unwrap();
    text.push_str("2026-12-03T10:00:00.000000Z,b,2,tr");
    fs::write(d.0.join("t.csv"), text).unwrap();
    let mut s = csv(&d.0, 1 << 20, 0);
    s.write("w", &[entry(2, "u", "x", "1"), entry(3, "t", "b", "2")]).await.unwrap();
    assert_eq!(tags(&d.0, &["t.csv"]), ["a", "b"]);
    assert_eq!(tags(&d.0, &["u.csv"]), ["x"], "entry 2 was written before the crash");
}

#[tokio::test]
async fn csv_reports_an_unusable_directory_as_unavailable_and_then_catches_up() {
    let d = Dir::new("unusable");
    let target = d.0.join("logs");
    fs::write(&target, "a file where the directory should be").unwrap();
    let mut s = csv(&target, 1 << 20, 0);
    let e = [entry(1, "t", "a", "1")];
    assert!(matches!(s.write("w", &e).await, Err(SinkError::Unavailable(_))));
    fs::remove_file(&target).unwrap();
    s.write("w", &e).await.unwrap();
    assert_eq!(tags(&target, &["t.csv"]), ["a"]);
}

fn rows(db: &Path, sql: &str) -> Vec<String> {
    let c = rusqlite::Connection::open(db).unwrap();
    let mut s = c.prepare(sql).unwrap();
    let out = s.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect();
    out
}

#[tokio::test]
async fn sqlite_writes_typed_rows_once_and_tells_refused_rows_apart() {
    let d = Dir::new("sqlite");
    let db = d.0.join("sub/log.sqlite");
    let mut s = SqliteSink::new(db.clone());
    let first = [entry(1, "t", "a", "1.5"), entry(2, "t", "b", "")];
    s.write("w", &first).await.unwrap();
    s.write("w", &first).await.unwrap();
    assert_eq!(
        rows(&db, "SELECT tag || '|' || ifnull(value, 'null') || '|' || \"on\" || '|' || big || '|' || typeof(value) FROM t ORDER BY rowid"),
        ["a|1.5|1|18446744073709551615|real", "b|null|1|18446744073709551615|null"]
    );
    assert_eq!(rows(&db, "SELECT writer || ':' || last_id FROM opencap_logger_state"), ["w:2"]);

    // a constraint refuses one row: nothing of the batch is kept and it is not "unavailable"
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE u (time TEXT, tag TEXT CHECK (tag <> 'bad'), value REAL, \"on\" INTEGER, big TEXT)",
        )
        .unwrap();
    let batch = [entry(3, "u", "ok", "1"), entry(4, "u", "bad", "1")];
    assert!(matches!(s.write("w", &batch).await, Err(SinkError::Rejected(_))));
    assert!(rows(&db, "SELECT tag FROM u").is_empty());
    s.write("w", &batch[..1]).await.unwrap();
    assert_eq!(rows(&db, "SELECT tag FROM u"), ["ok"]);

    // a missing table that may not be created is unavailable: the rows wait for it
    let mut missing = entry(5, "nowhere", "a", "1");
    missing.record.create = false;
    assert!(matches!(s.write("w", &[missing]).await, Err(SinkError::Unavailable(_))));
    assert_eq!(rows(&db, "SELECT writer || ':' || last_id FROM opencap_logger_state"), ["w:3"]);
}

/// A one-row entry stamped `days_ago` days before now.
fn aged(id: i64, table: &str, name: &str, days_ago: i64) -> Entry {
    let mut e = entry(id, table, name, "1");
    let t = Utc::now() - chrono::Duration::days(days_ago);
    e.record.rows[0][0] = Some(t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true));
    e
}

#[tokio::test]
async fn sqlite_prunes_rows_older_than_the_retention_once_an_hour_and_skips_a_missing_table() {
    use opencap_datalogger::sink::Retention;
    let d = Dir::new("prune");
    let db = d.0.join("log.sqlite");
    let mut s = SqliteSink::new(db.clone());
    s.set_retention(vec![
        Retention { table: "t".into(), time_column: "time".into(), days: 30 },
        Retention { table: "not_yet".into(), time_column: "time".into(), days: 30 },
        Retention { table: "kept".into(), time_column: "time".into(), days: 1 },
    ]);
    // nothing to prune before the file exists
    s.idle().await.unwrap();
    let batch = [aged(1, "t", "old", 100), aged(2, "t", "edge", 29), aged(3, "t", "new", 0), aged(4, "kept", "x", 50)];
    s.write("w", &batch).await.unwrap();
    // the first idle ran before the table existed and counts as this hour's pass: a second one does nothing
    s.idle().await.unwrap();
    assert_eq!(rows(&db, "SELECT tag FROM t ORDER BY rowid"), ["old", "edge", "new"]);
}

#[tokio::test]
async fn sqlite_prune_deletes_old_rows_and_only_from_tables_with_a_rule() {
    use opencap_datalogger::sink::Retention;
    let d = Dir::new("prune2");
    let db = d.0.join("log.sqlite");
    let mut s = SqliteSink::new(db.clone());
    let batch =
        [aged(1, "t", "old", 100), aged(2, "t", "edge", 29), aged(3, "t", "new", 0), aged(4, "other", "x", 500)];
    s.write("w", &batch).await.unwrap();
    s.set_retention(vec![Retention { table: "t".into(), time_column: "time".into(), days: 30 }]);
    s.idle().await.unwrap();
    assert_eq!(rows(&db, "SELECT tag FROM t ORDER BY rowid"), ["edge", "new"]);
    assert_eq!(rows(&db, "SELECT tag FROM other"), ["x"], "a table without a rule is never touched");
    // a later row that is already too old is deleted by the next pass, an hour on (not before)
    s.write("w", &[aged(5, "t", "late", 90)]).await.unwrap();
    s.idle().await.unwrap();
    assert_eq!(rows(&db, "SELECT tag FROM t ORDER BY rowid"), ["edge", "new", "late"]);
}
