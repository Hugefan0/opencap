//! The ODBC sink against a real PostgreSQL server through the `psqlodbc` driver (docs/spec/data-logger.md sections 1a, 3
//! and 5): the same guarantees as the native PostgreSQL destination in `postgres.rs`, and the DSN path (a data source name
//! of an `odbc.ini`, with user and password from environment variables). Built only with `--features odbc`; ignored in
//! the ordinary test run because it needs a server and the driver (`apt install unixodbc odbc-postgresql`); the CI job
//! `data logger against PostgreSQL` runs it with `-- --ignored`.
#![cfg(feature = "odbc")]

use std::sync::Arc;

use opencap_core::config::logger::{DestinationCfg, OdbcDialect, OdbcTextEncoding};
use opencap_datalogger::sink::{self, Entry, Env, Retention, SinkError};
use opencap_datalogger::{Cell, ColType, Column, Record};

mod clock;
use clock::{control, t0, ManualClock, HOUR};
mod pg;
use pg::Pg;

const DRIVER: &str = "PostgreSQL Unicode";

/// An `odbc.ini` for this run only: unixODBC reads the file named by `ODBCINI`, which is set before the first connection.
fn data_source(pg: &Pg) {
    let dir = std::env::temp_dir().join(format!("opencap-odbc-pg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ini = dir.join("odbc.ini");
    std::fs::write(
        &ini,
        format!(
            "[opencap_pg]\nDriver = {DRIVER}\nServername = {}\nPort = {}\nDatabase = {}\nSSLMode = disable\n",
            pg.host, pg.port, pg.database
        ),
    )
    .unwrap();
    std::env::set_var("ODBCINI", &ini);
}

fn login(pg: &Pg) -> Env {
    let (user, password) = (pg.user.clone(), pg.password.clone());
    Arc::new(move |name| match name {
        "T_USER" => Some(user.clone()),
        "T_PASSWORD" => password.clone(),
        _ => None,
    })
}

fn by_dsn(pg: &Pg, batch_rows: i64) -> (DestinationCfg, Env) {
    let cfg = DestinationCfg::Odbc {
        dsn: Some("opencap_pg".into()),
        connection_string_env: None,
        user_env: Some("T_USER".into()),
        password_env: pg.password.as_ref().map(|_| "T_PASSWORD".into()),
        dialect: OdbcDialect::Auto,
        text_encoding: OdbcTextEncoding::Auto,
        login_timeout_s: 10,
        query_timeout_s: 30,
        batch_rows: Some(batch_rows),
        at_least_once: false,
    };
    (cfg, login(pg))
}

fn record(table: &str, rows: Vec<Vec<Option<&str>>>) -> Record {
    Record {
        group: "g".into(),
        table: table.into(),
        create: true,
        columns: vec![
            Column::new("time", ColType::Time),
            Column::new("name", ColType::Text),
            Column::new("value", ColType::Float),
            Column::new("Run", ColType::Bool),
            Column::new("count", ColType::Int),
            Column::new("big", ColType::Numeric),
        ],
        rows: rows.into_iter().map(|r| r.into_iter().map(|c| c.map(str::to_string) as Cell).collect()).collect(),
    }
}

fn entry(id: i64, table: &str, name: &str) -> Entry {
    let row = vec![
        Some("2026-12-03T10:00:00.123456Z"),
        Some(name),
        Some("1.5"),
        Some("true"),
        Some("-9223372036854775808"),
        Some("18446744073709551615"),
    ];
    Entry { id, record: record(table, vec![row]) }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a PostgreSQL server and psqlodbc (CI job: data logger against PostgreSQL)"]
async fn typed_rows_once_in_order_refused_rows_and_a_stopped_server() {
    let mut server = Pg::from_env_or_local("odbc");
    data_source(&server);
    for t in ["logger_sink", "logger_checked", "public.logger_schema"] {
        server.query(&format!("DROP TABLE IF EXISTS {t}"));
    }
    server.query("DROP TABLE IF EXISTS opencap_logger_state");
    let (cfg, env) = by_dsn(&server, 500);
    let mut s = sink::open(&cfg, env);

    // types, NULLs, quoting, 2500 rows in array inserts of 500, and a retry of the same firings
    let mut many = entry(2, "logger_sink", "many");
    many.record.rows = (0..2500)
        .map(|i| {
            let mut row = many.record.rows[0].clone();
            row[4] = Some(i.to_string());
            row
        })
        .collect();
    let nulls = Entry {
        id: 3,
        record: record(
            "logger_sink",
            vec![vec![Some("2026-12-03T10:00:01Z"), Some("it's \"x\"; --"), None, None, None, None]],
        ),
    };
    let batch = [entry(1, "logger_sink", "first"), many, nulls];
    s.write("w", &batch).await.unwrap();
    s.write("w", &batch).await.unwrap();
    assert_eq!(server.query("SELECT count(*) FROM logger_sink"), ["2502"]);
    assert_eq!(
        server.query(
            "SELECT value, \"Run\", count, big, extract(microseconds FROM time) FROM logger_sink WHERE name = 'first'"
        ),
        ["1.5|t|-9223372036854775808|18446744073709551615|123456"]
    );
    // the time is UTC whatever the zone of the session
    assert_eq!(
        server.query(
            "SELECT to_char(time AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') FROM logger_sink WHERE name = 'first'"
        ),
        ["2026-12-03 10:00:00"]
    );
    assert_eq!(server.query("SELECT name FROM logger_sink WHERE value IS NULL AND count IS NULL"), ["it's \"x\"; --"]);
    assert_eq!(server.query("SELECT count(*) FROM logger_sink WHERE name = 'many'"), ["2500"]);
    assert_eq!(server.query("SELECT writer, last_id FROM opencap_logger_state"), ["w|3"]);
    s.write("w", &[entry(4, "public.logger_schema", "s")]).await.unwrap();
    assert_eq!(server.query("SELECT count(*) FROM public.logger_schema"), ["1"]);

    // a constraint refuses a row: the whole batch is rolled back and it is not "unavailable"
    server.query(
        "CREATE TABLE logger_checked (time timestamptz, name text CHECK (name <> 'bad'), value double precision, \
         \"Run\" boolean, count bigint, big numeric(20,0))",
    );
    let batch = [entry(5, "logger_checked", "ok"), entry(6, "logger_checked", "bad")];
    let e = s.write("w", &batch).await.unwrap_err();
    assert!(matches!(e, SinkError::Rejected(_)), "{e:?}");
    assert_eq!(server.query("SELECT count(*) FROM logger_checked"), ["0"]);
    assert_eq!(server.query("SELECT last_id FROM opencap_logger_state"), ["4"]);
    s.write("w", &batch[..1]).await.unwrap();

    // a refused row in the middle of an array fails the whole firing and the position does not move (this driver fails the
    // whole array, which is why the default of `batch_rows` is long for PostgreSQL)
    let mut middle = entry(6, "logger_checked", "a");
    middle.record.rows = ["a", "b", "bad", "c"]
        .iter()
        .map(|t| {
            let mut row = middle.record.rows[0].clone();
            row[1] = Some((*t).to_string());
            row
        })
        .collect();
    let e = s.write("w", &[middle]).await.unwrap_err();
    assert!(matches!(e, SinkError::Rejected(_)), "{e:?}");
    assert_eq!(server.query("SELECT count(*) FROM logger_checked"), ["1"]);
    assert_eq!(server.query("SELECT last_id FROM opencap_logger_state"), ["5"]);

    // text that is not ASCII arrives whole, a surrogate pair included (UTF-8, the default here: psqlodbc converts wide text
    // with the C library's locale, which a Rust process never sets)
    let names = ["Pumpe Gr\u{f6}\u{df}e", "\u{6e29}\u{5ea6}", "tank \u{1f642}"];
    let mut text = entry(6, "logger_checked", "x");
    text.record.rows = names
        .iter()
        .map(|n| {
            let mut row = text.record.rows[0].clone();
            row[1] = Some((*n).to_string());
            row
        })
        .collect();
    s.write("w", &[text]).await.unwrap();
    assert_eq!(server.query("SELECT name FROM logger_checked WHERE name <> 'ok' ORDER BY name").len(), 3);
    for n in names {
        assert_eq!(server.query(&format!("SELECT count(*) FROM logger_checked WHERE name = '{n}'")), ["1"], "{n}");
    }
    assert_eq!(server.query("SELECT last_id FROM opencap_logger_state"), ["6"]);

    // a missing table that may not be created waits for the table
    let mut missing = entry(7, "logger_nowhere", "a");
    missing.record.create = false;
    let e = s.write("w", &[missing]).await.unwrap_err();
    assert!(matches!(e, SinkError::Unavailable(_)), "{e:?}");

    // the server stops and comes back: unavailable meanwhile, and the same sink goes on afterwards
    server.stop();
    let late = [entry(7, "logger_checked", "late")];
    assert!(matches!(s.write("w", &late).await, Err(SinkError::Unavailable(_))));
    assert!(matches!(s.write("w", &late).await, Err(SinkError::Unavailable(_))));
    server.start();
    s.write("w", &late).await.unwrap();
    assert_eq!(
        server.query("SELECT name FROM logger_checked WHERE name IN ('late', 'ok') ORDER BY name"),
        ["late", "ok"]
    );
    assert_eq!(server.query("SELECT last_id FROM opencap_logger_state"), ["7"]);

    // a variable that is not set is "unavailable": the rows wait, and the message names the variable
    let (cfg, _) = by_dsn(&server, 500);
    let mut unset = sink::open(&cfg, Arc::new(|_| None));
    let e = unset.write("w", &late).await.unwrap_err();
    assert!(matches!(&e, SinkError::Unavailable(m) if m.contains("T_USER")), "{e:?}");

    a_connection_string_from_the_environment_and_one_row_a_statement(&server).await;
}

/// Two ways to the same server: a whole connection string from the environment, and a one-row-a-statement driver
/// setting. The state table is shared, so a second destination with another writer name keeps its own position. (Run at
/// the end of the test above, not as a test of its own: both use the one server and its state table.)
async fn a_connection_string_from_the_environment_and_one_row_a_statement(server: &Pg) {
    server.query("DROP TABLE IF EXISTS logger_cs");
    let mut cs = format!(
        "Driver={{{DRIVER}}};Servername={};Port={};Database={};SSLMode=disable;UID={};",
        server.host, server.port, server.database, server.user
    );
    if let Some(p) = &server.password {
        cs.push_str(&format!("PWD={p};"));
    }
    let cfg = DestinationCfg::Odbc {
        dsn: None,
        connection_string_env: Some("T_CS".into()),
        user_env: None,
        password_env: None,
        dialect: OdbcDialect::Postgres,
        text_encoding: OdbcTextEncoding::Utf8,
        login_timeout_s: 10,
        query_timeout_s: 30,
        batch_rows: Some(1),
        at_least_once: false,
    };
    let env: Env = Arc::new(move |name| (name == "T_CS").then(|| cs.clone()));
    let mut s = sink::open(&cfg, env.clone());
    let mut e = entry(1, "logger_cs", "a");
    e.record.rows = vec![e.record.rows[0].clone(); 7];
    s.write("one", &[e]).await.unwrap();
    assert_eq!(server.query("SELECT count(*) FROM logger_cs"), ["7"]);

    let mut other = sink::open(&cfg, env);
    other.write("two", &[entry(1, "logger_cs", "b")]).await.unwrap();
    assert_eq!(server.query("SELECT count(*) FROM logger_cs"), ["8"]);
    assert_eq!(
        server.query("SELECT writer, last_id FROM opencap_logger_state ORDER BY writer"),
        ["one|1", "two|1", "w|7"]
    );
}

/// `retain_days` through psqlodbc: the PostgreSQL DELETE of the dialect (`ctid` in chunks, the cutoff cast to
/// `timestamptz`) on a real server, a table that is not there, and a pass refused while the wall clock has stepped.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a PostgreSQL server and psqlodbc (CI job: data logger against PostgreSQL)"]
async fn odbc_prunes_old_rows_in_chunks_and_not_on_a_stepped_clock() {
    use chrono::Duration as Span;
    let server = Pg::from_env_or_local("odbcprune");
    data_source(&server);
    for t in ["odbc_prune_t", "odbc_prune_other"] {
        server.query(&format!("DROP TABLE IF EXISTS {t}"));
    }
    let clock = ManualClock::new(t0());
    let (ctl, stats) = control(&clock);
    let (cfg, env) = by_dsn(&server, 500);
    let mut s = sink::open(&cfg, env);
    s.set_prune_control(ctl);
    s.set_retention(vec![
        Retention { table: "odbc_prune_t".into(), time_column: "time".into(), days: 1 },
        Retention { table: "odbc_prune_missing".into(), time_column: "time".into(), days: 1 },
    ]);
    // the writer's name belongs to this run: the state table remembers each writer's position
    let writer = format!("odbcprune-{}", std::process::id());
    let aged = |id: i64, table: &str, name: &str, ago: Span| {
        let mut e = entry(id, table, name);
        e.record.rows[0][0] = Some((t0() - ago).to_rfc3339_opts(chrono::SecondsFormat::Micros, true));
        e
    };
    // the first pass: the tables are not there yet, which is not an error
    s.idle().await.unwrap();
    assert_eq!(stats.passes(), 1);
    clock.pass(HOUR);

    let mut many = aged(1, "odbc_prune_t", "old", Span::days(5));
    many.record.rows = vec![many.record.rows[0].clone(); 25_000];
    s.write(
        &writer,
        &[
            many,
            aged(2, "odbc_prune_t", "young", Span::hours(10)),
            aged(3, "odbc_prune_other", "ancient", Span::days(900)),
        ],
    )
    .await
    .unwrap();
    assert_eq!(server.query("SELECT count(*) FROM odbc_prune_t"), ["25001"]);

    clock.step_wall(Span::days(30));
    clock.pass(HOUR);
    s.idle().await.unwrap();
    assert_eq!(server.query("SELECT count(*) FROM odbc_prune_t"), ["25001"], "a stepped clock deletes nothing");
    assert_eq!((stats.passes(), stats.skipped()), (1, 1));

    clock.step_wall(-Span::days(30));
    clock.pass(HOUR);
    s.idle().await.unwrap();
    assert_eq!(server.query("SELECT name FROM odbc_prune_t"), ["young"]);
    assert_eq!(server.query("SELECT name FROM odbc_prune_other"), ["ancient"]);
    assert_eq!((stats.passes(), stats.skipped()), (2, 1));
}
