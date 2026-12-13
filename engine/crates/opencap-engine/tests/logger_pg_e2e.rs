//! The acceptance test of the data logger (docs/spec/data-logger.md section 5) against a **real** `opencap-engine run`
//! and a real PostgreSQL: the database is stopped while the engine logs a simulator counter, the engine is killed and
//! started again while it is still down, the database is started again, and every row is there, in order, once.
//!
//! Ignored in the ordinary test run because it needs a server; the CI job `data logger against PostgreSQL` runs it
//! with `-- --ignored` against its service container.

#![cfg(unix)]

use std::time::{Duration, Instant};

use serde_json::json;

mod common;
use common::Node;

#[path = "../../../north/datalogger/tests/pg/mod.rs"]
mod pg;
use pg::Pg;

/// Both tests stop the server: one at a time, whatever the test harness does with threads.
static SERVER: std::sync::Mutex<()> = std::sync::Mutex::new(());

const COUNTS: &str = "logger_e2e_counts";
const ROWS: &str = "logger_e2e_rows";

fn project() -> serde_json::Value {
    let tags = json!([
        // 1, 2, 3, ... one per read, from 1 again after a restart
        {"name": "N", "address": "COUNTER", "dtype": "int32"},
        {"name": "LEVEL", "address": "CONST(12.5)", "dtype": "float64"},
    ]);
    json!({"version": 2, "revision": 1, "name": "logger-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 200, "min_scan_ms": 200, "tags": tags}]}],
    "log_groups": [
        // every value of the counter, into a table whose serial column records the order of insertion
        {"id": "counts", "select": {"include": ["Sim/S1/N"]}, "trigger": {"kind": "on_change"}, "destination": "plant",
         "table": COUNTS, "layout": "wide", "create_table": false},
        {"id": "rows", "select": {"include": ["Sim/S1/*"]}, "trigger": {"kind": "interval", "every_ms": 250},
         "destination": "plant", "table": ROWS},
    ]})
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(60), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn number(pg: &Pg, sql: &str) -> i64 {
    pg.query(sql)[0].parse().unwrap()
}

#[test]
#[ignore = "needs a PostgreSQL server (CI job: data logger against PostgreSQL)"]
fn no_row_is_lost_and_order_is_kept_across_a_database_outage_and_a_killed_engine() {
    let _one = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let mut server = Pg::from_env_or_local("e2e");
    for t in [COUNTS, ROWS, "opencap_logger_state"] {
        server.query(&format!("DROP TABLE IF EXISTS {t}"));
    }
    server.query(&format!("CREATE TABLE {COUNTS} (seq bigserial, time timestamptz NOT NULL, n bigint)"));
    // the engine takes the credentials from its environment, which it inherits
    std::env::set_var("E2E_PG_USER", &server.user);
    let password = match &server.password {
        Some(p) => {
            std::env::set_var("E2E_PG_PASSWORD", p);
            ", password_env: E2E_PG_PASSWORD"
        }
        None => "",
    };
    let mut node = Node::prepare("logger-pg", project(), false);
    let yaml = node.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "logger:\n  destinations:\n    plant: {{type: postgres, host: '{}', port: {}, database: '{}', user_env: E2E_PG_USER{password}, tls: false}}\n",
        server.host, server.port, server.database
    ));
    std::fs::write(&yaml, text).unwrap();
    node.start();

    until("rows in the database", || number(&server, &format!("SELECT count(*) FROM {COUNTS}")) >= 10);

    // the database goes away; the engine goes on
    let before = number(&server, &format!("SELECT count(*) FROM {COUNTS}"));
    server.stop();
    let down = chrono::Utc::now();
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(node.http("GET", "/health", "vera", None).0, 200, "polling goes on without the database");
    // and the engine is killed during the outage: what was queued is on disk
    node.stop();
    node.start();
    std::thread::sleep(Duration::from_secs(4));
    let up = chrono::Utc::now();
    server.start();

    until("the backlog to be written", || {
        number(&server, &format!("SELECT count(*) FROM {COUNTS} WHERE time > '{}'", up.to_rfc3339())) >= 5
    });
    node.stop();

    // in the order of insertion the counter runs 1.. without a gap or a repeat, and once more from the start after the
    // restart of the engine
    let values: Vec<i64> =
        server.query(&format!("SELECT n FROM {COUNTS} ORDER BY seq")).iter().map(|v| v.parse().unwrap()).collect();
    let mut runs: Vec<Vec<i64>> = vec![Vec::new()];
    for v in &values {
        if runs.last().unwrap().last().is_some_and(|last| v <= last) {
            runs.push(Vec::new());
        }
        runs.last_mut().unwrap().push(*v);
    }
    assert_eq!(runs.len(), 2, "one run per life of the engine, nothing written twice: {values:?}");
    for run in &runs {
        // the logger may see the device's second read first, never a later one
        assert!(run[0] <= 2, "{values:?}");
        assert!(run.windows(2).all(|w| w[1] == w[0] + 1), "a value is missing: {values:?}");
    }
    // the first life made rows through the whole outage until it was killed: far more than were in before
    assert!(runs[0].len() as i64 >= before + 15, "{before} before the outage, {} in the first run", runs[0].len());
    // times only move forward in the order of insertion
    assert_eq!(
        number(
            &server,
            &format!(
                "SELECT count(*) FROM (SELECT time < lag(time) OVER (ORDER BY seq) AS back FROM {COUNTS}) t WHERE back"
            )
        ),
        0
    );

    // the interval group: rows from during the outage arrived, none twice
    let during = number(
        &server,
        &format!("SELECT count(*) FROM {ROWS} WHERE time > '{}' AND time < '{}'", down.to_rfc3339(), up.to_rfc3339()),
    );
    assert!(during >= 40, "rows made while the database was down: {during}");
    assert_eq!(
        number(&server, &format!("SELECT count(*) - count(DISTINCT (time, tag)) FROM {ROWS}")),
        0,
        "no row twice"
    );
    assert_eq!(server.query(&format!("SELECT DISTINCT value FROM {ROWS} WHERE tag = 'Sim/S1/LEVEL'")), ["12.5"]);
}

/// Crash consistency against a real server: the connection is cut, the server crashes (no clean shutdown, recovery at
/// the next start) and the engine is killed, in turn and repeatedly, while the logger writes a counter. In the order of
/// insertion each life of the engine's counter runs without a gap or a repeat: nothing is lost or written twice, however
/// the batch in flight ended (the rows and the logger's position are one transaction).
#[test]
#[ignore = "needs a PostgreSQL server (CI job: data logger against PostgreSQL)"]
fn connection_resets_server_crashes_and_engine_kills_lose_and_repeat_no_row() {
    let _one = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let mut server = Pg::from_env_or_local("crash");
    let table = "logger_crash_counts";
    for t in [table, "opencap_logger_state"] {
        server.query(&format!("DROP TABLE IF EXISTS {t}"));
    }
    server.query(&format!("CREATE TABLE {table} (seq bigserial, time timestamptz NOT NULL, n bigint)"));
    std::env::set_var("E2E_PG_USER", &server.user);
    let password = match &server.password {
        Some(p) => {
            std::env::set_var("E2E_PG_PASSWORD", p);
            ", password_env: E2E_PG_PASSWORD"
        }
        None => "",
    };
    let mut p = project();
    p["log_groups"] = json!([{"id": "counts", "select": {"include": ["Sim/S1/N"]}, "trigger": {"kind": "on_change"},
        "destination": "plant", "table": table, "layout": "wide", "create_table": false}]);
    let mut node = Node::prepare("logger-pg-crash", p, false);
    let yaml = node.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "logger:\n  destinations:\n    plant: {{type: postgres, host: '{}', port: {}, database: '{}', user_env: E2E_PG_USER{password}, tls: false}}\n",
        server.host, server.port, server.database
    ));
    std::fs::write(&yaml, text).unwrap();

    let mut lives = 0;
    node.start();
    lives += 1;
    until("rows in the database", || number(&server, &format!("SELECT count(*) FROM {table}")) >= 5);
    for cycle in 0..6u64 {
        std::thread::sleep(Duration::from_millis(700 + (cycle * 397) % 900));
        match cycle % 3 {
            0 => server.kill_connections(),
            1 => {
                server.crash();
                std::thread::sleep(Duration::from_secs(2));
                server.start();
            }
            _ => {
                node.stop();
                node.start();
                lives += 1;
            }
        }
        let n = number(&server, &format!("SELECT count(*) FROM {table}"));
        until("the logger to write again", || number(&server, &format!("SELECT count(*) FROM {table}")) > n);
    }
    node.stop();

    let values: Vec<i64> =
        server.query(&format!("SELECT n FROM {table} ORDER BY seq")).iter().map(|v| v.parse().unwrap()).collect();
    let mut runs: Vec<Vec<i64>> = vec![Vec::new()];
    for v in &values {
        if runs.last().unwrap().last().is_some_and(|last| v <= last) {
            runs.push(Vec::new());
        }
        runs.last_mut().unwrap().push(*v);
    }
    assert_eq!(runs.len(), lives, "one run per life of the engine, nothing written twice: {values:?}");
    for run in &runs {
        assert!(run.windows(2).all(|w| w[1] == w[0] + 1), "a value is missing or repeated: {values:?}");
    }
    assert_eq!(
        number(
            &server,
            &format!(
                "SELECT count(*) FROM (SELECT time < lag(time) OVER (ORDER BY seq) AS back FROM {table}) t WHERE back"
            )
        ),
        0,
        "times only move forward"
    );
}
