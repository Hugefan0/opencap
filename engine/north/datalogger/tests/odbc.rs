//! The ODBC sink (docs/spec/data-logger.md sections 1a and 5) against SQLite through the system's ODBC driver manager and
//! the SQLite3 driver (`apt install unixodbc libsqliteodbc`). Built only with `--features odbc`. The database file is read
//! back with rusqlite, so what is checked does not depend on the driver under test. PostgreSQL through ODBC is in
//! `odbc_pg.rs`.
#![cfg(feature = "odbc")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use opencap_core::config::logger::{DestinationCfg, OdbcDialect, OdbcTextEncoding};
use opencap_datalogger::sink::{self, Entry, Env, Retention, SinkError};
use opencap_datalogger::{Cell, ColType, Column, Record};

mod clock;
use clock::{control, t0, ManualClock, HOUR};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("opencap-odbc-{}-{name}", std::process::id()));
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

/// A destination for a SQLite file through the SQLite3 ODBC driver; the connection string is in the environment.
fn destination(db: &Path, batch_rows: Option<i64>) -> (DestinationCfg, Env) {
    let cfg = DestinationCfg::Odbc {
        dsn: None,
        connection_string_env: Some("T_ODBC".into()),
        user_env: None,
        password_env: None,
        dialect: OdbcDialect::Auto,
        text_encoding: OdbcTextEncoding::Auto,
        login_timeout_s: 10,
        query_timeout_s: 30,
        batch_rows,
        at_least_once: false,
    };
    let cs = format!("Driver={{SQLite3}};Database={};", db.display());
    let env: Env = Arc::new(move |name| (name == "T_ODBC").then(|| cs.clone()));
    (cfg, env)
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
                cell("2026-12-03T10:00:00.123456Z"),
                cell(name),
                cell(value),
                cell("true"),
                cell("18446744073709551615"),
            ]],
        },
    }
}

fn rows(db: &Path, sql: &str) -> Vec<String> {
    let c = rusqlite::Connection::open(db).unwrap();
    let mut s = c.prepare(sql).unwrap();
    let out = s.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn odbc_writes_typed_rows_once_and_tells_refused_rows_apart() {
    let d = Dir::new("sqlite");
    let db = d.0.join("log.sqlite");
    let (cfg, env) = destination(&db, Some(500));
    let mut s = sink::open(&cfg, env);

    // typed rows, NULLs, and a retry of the same firings (a lost answer): written once
    let first = [entry(1, "t", "a", "1.5"), entry(2, "t", "b", "")];
    s.write("w", &first).await.unwrap();
    s.write("w", &first).await.unwrap();
    assert_eq!(
        rows(&db, "SELECT tag || '|' || ifnull(value, 'null') || '|' || \"on\" || '|' || big || '|' || typeof(value) || '|' || time FROM t ORDER BY rowid"),
        [
            "a|1.5|1|18446744073709551615|real|2026-12-03T10:00:00.123456Z",
            "b|null|1|18446744073709551615|null|2026-12-03T10:00:00.123456Z"
        ]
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
    let e = s.write("w", &batch).await.unwrap_err();
    assert!(matches!(e, SinkError::Rejected(_)), "{e:?}");
    assert!(rows(&db, "SELECT tag FROM u").is_empty());
    assert_eq!(rows(&db, "SELECT writer || ':' || last_id FROM opencap_logger_state"), ["w:2"]);
    s.write("w", &batch[..1]).await.unwrap();
    assert_eq!(rows(&db, "SELECT tag FROM u"), ["ok"]);

    // a missing table that may not be created is unavailable: the rows wait for it
    let mut missing = entry(5, "nowhere", "a", "1");
    missing.record.create = false;
    let e = s.write("w", &[missing]).await.unwrap_err();
    assert!(matches!(e, SinkError::Unavailable(_)), "{e:?}");
    assert_eq!(rows(&db, "SELECT writer || ':' || last_id FROM opencap_logger_state"), ["w:3"]);
}

/// The array insert goes in chunks of `batch_rows`: a firing of 23 rows is whole at 1, 4, 500 and the default, and
/// a text with quotes, a semicolon and a long value goes in as data.
#[tokio::test(flavor = "multi_thread")]
async fn odbc_writes_every_row_whatever_the_batch_size() {
    // `None` is the default of the dialect, found from the driver (500 for SQLite)
    for batch_rows in [Some(1), Some(4), Some(500), None] {
        let d = Dir::new(&format!("batch{}", batch_rows.unwrap_or(0)));
        let db = d.0.join("log.sqlite");
        let (cfg, env) = destination(&db, batch_rows);
        let mut s = sink::open(&cfg, env);
        let mut e = entry(1, "t", "many", "2.5");
        e.record.rows = (0..23)
            .map(|i| {
                let mut row = e.record.rows[0].clone();
                row[1] = Some(format!("tag{i}"));
                row
            })
            .collect();
        let long = "x".repeat(5000);
        e.record.rows[3][1] = Some(format!("it's \"x\"; -- {long}"));
        s.write("w", &[e]).await.unwrap();
        assert_eq!(rows(&db, "SELECT CAST(count(*) AS TEXT) FROM t"), ["23"], "batch_rows {batch_rows:?}");
        assert_eq!(
            rows(
                &db,
                "SELECT CAST(count(*) AS TEXT) FROM t WHERE tag LIKE 'it''s \"x\"; -- xxx%' AND length(tag) > 5000"
            ),
            ["1"]
        );
        assert_eq!(rows(&db, "SELECT tag FROM t ORDER BY rowid LIMIT 1"), ["tag0"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn odbc_destination_that_cannot_connect_is_unavailable_with_the_reason() {
    let d = Dir::new("down");
    let (cfg, _) = destination(&d.0.join("no/such/dir/log.sqlite"), None);

    // the variable is not set: the rows wait, and the message names it
    let mut s = sink::open(&cfg, Arc::new(|_| None));
    let e = s.write("w", &[entry(1, "t", "a", "1")]).await.unwrap_err();
    assert!(matches!(&e, SinkError::Unavailable(m) if m.contains("T_ODBC")), "{e:?}");

    // a driver that is not installed
    let mut s = sink::open(&cfg, Arc::new(|_| Some("Driver={No Such Driver};".to_string())));
    let e = s.write("w", &[entry(1, "t", "a", "1")]).await.unwrap_err();
    assert!(matches!(e, SinkError::Unavailable(_)), "{e:?}");

    // a database that cannot be opened
    let (cfg, env) = destination(&d.0.join("no/such/dir/log.sqlite"), None);
    let mut s = sink::open(&cfg, env);
    let e = s.write("w", &[entry(1, "t", "a", "1")]).await.unwrap_err();
    assert!(matches!(e, SinkError::Unavailable(_)), "{e:?}");
}

/// A refused row in the middle of an array fails the whole array with this driver: nothing of the firing is kept and the
/// position does not move. (The default of `batch_rows` is long only for drivers shown to do this, see
/// `odbc_dialect::default_batch_rows`.)
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_row_in_the_middle_of_an_array_fails_the_whole_firing() {
    let d = Dir::new("middle");
    let db = d.0.join("log.sqlite");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE u (time TEXT, tag TEXT CHECK (tag <> 'bad'), value REAL, \"on\" INTEGER, big TEXT)",
        )
        .unwrap();
    let (cfg, env) = destination(&db, Some(500));
    let mut s = sink::open(&cfg, env);
    let mut e = entry(1, "u", "a", "1");
    e.record.rows = ["a", "b", "bad", "c", "d"]
        .iter()
        .map(|t| {
            let mut row = e.record.rows[0].clone();
            row[1] = Some((*t).to_string());
            row
        })
        .collect();
    let err = s.write("w", &[e.clone()]).await.unwrap_err();
    assert!(matches!(err, SinkError::Rejected(_)), "{err:?}");
    assert!(rows(&db, "SELECT tag FROM u").is_empty(), "rows of a refused firing are kept");
    assert!(rows(&db, "SELECT last_id FROM opencap_logger_state").is_empty(), "the position moved");
    // the same firing without the bad row goes in whole
    e.record.rows.remove(2);
    s.write("w", &[e]).await.unwrap();
    assert_eq!(rows(&db, "SELECT group_concat(tag, '') FROM u"), ["abcd"]);
}

/// Text arrives whole as UTF-8 and as UTF-16, whatever the locale of the process: accents, CJK, a character outside the first plane (a surrogate
/// pair), and a value with a NUL-free but awkward mix of quotes.
#[tokio::test(flavor = "multi_thread")]
async fn text_that_is_not_ascii_arrives_whole() {
    let d = Dir::new("unicode");
    let names = [
        "Pumpe Gr\u{f6}\u{df}e",
        "\u{6e29}\u{5ea6}\u{30bb}\u{30f3}\u{30b5}\u{30fc}",
        "tank \u{1f642} 'q' \"d\"",
        "\u{e9}",
    ];
    let mut e = entry(1, "t", "x", "1");
    e.record.rows = names
        .iter()
        .map(|n| {
            let mut row = e.record.rows[0].clone();
            row[1] = Some((*n).to_string());
            row
        })
        .collect();
    // both encodings, and the default, which is UTF-8 here
    for encoding in [OdbcTextEncoding::Auto, OdbcTextEncoding::Utf8, OdbcTextEncoding::Utf16] {
        let db = d.0.join(format!("{encoding:?}.sqlite"));
        let (mut cfg, env) = destination(&db, None);
        if let DestinationCfg::Odbc { text_encoding, .. } = &mut cfg {
            *text_encoding = encoding;
        }
        sink::open(&cfg, env).write("w", &[e.clone()]).await.unwrap();
        assert_eq!(rows(&db, "SELECT tag FROM t ORDER BY rowid"), names, "{encoding:?}");
    }
}

/// A one-row entry whose time is `ago` before the true time of the test (`t0`).
fn aged(id: i64, table: &str, name: &str, ago: chrono::Duration) -> Entry {
    let mut e = entry(id, table, name, "1");
    e.record.rows[0][0] = Some((t0() - ago).to_rfc3339_opts(chrono::SecondsFormat::Micros, true));
    e
}

/// `retain_days` through the driver (SQLite3 ODBC): the DELETE of the dialect, in chunks of 10 000 rows, a table without
/// a rule and a table that is not there left alone, and a pass refused while the wall clock has stepped.
#[tokio::test(flavor = "multi_thread")]
async fn odbc_prunes_old_rows_in_chunks_and_not_on_a_stepped_clock() {
    use chrono::Duration as Span;
    let d = Dir::new("prune");
    let db = d.0.join("log.sqlite");
    let clock = ManualClock::new(t0());
    let (ctl, stats) = control(&clock);
    let (cfg, env) = destination(&db, Some(500));
    let mut s = sink::open(&cfg, env);
    s.set_prune_control(ctl);
    s.set_retention(vec![
        Retention { table: "t".into(), time_column: "time".into(), days: 1 },
        Retention { table: "not_yet".into(), time_column: "time".into(), days: 1 },
    ]);
    // the first pass finds no table at all: nothing to do, and no error
    s.idle().await.unwrap();
    assert_eq!(stats.passes(), 1);
    clock.pass(HOUR);
    // 25 000 old rows (three chunks of at most 10 000), one young row, and a table with no rule
    let mut many = aged(1, "t", "old", Span::days(5));
    many.record.rows = vec![many.record.rows[0].clone(); 25_000];
    s.write("w", &[many, aged(2, "t", "young", Span::hours(10)), aged(3, "other", "ancient", Span::days(900))])
        .await
        .unwrap();
    assert_eq!(rows(&db, "SELECT CAST(count(*) AS TEXT) FROM t"), ["25001"]);

    // a month ahead in a moment: nothing is deleted and the refusal is counted
    clock.step_wall(Span::days(30));
    clock.pass(HOUR);
    s.idle().await.unwrap();
    assert_eq!(rows(&db, "SELECT CAST(count(*) AS TEXT) FROM t"), ["25001"], "a stepped clock deletes nothing");
    assert_eq!((stats.passes(), stats.skipped()), (1, 1));

    // the clock is right again: the old rows go, the young one and the other table stay, the missing table is no error
    clock.step_wall(-Span::days(30));
    clock.pass(HOUR);
    s.idle().await.unwrap();
    assert_eq!(rows(&db, "SELECT tag FROM t"), ["young"]);
    assert_eq!(rows(&db, "SELECT tag FROM other"), ["ancient"]);
    assert_eq!((stats.passes(), stats.skipped()), (2, 1));
}
