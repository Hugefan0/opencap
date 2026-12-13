//! The SQL sink of the output streams against a **real** `opencap-engine run` and a real PostgreSQL: a stream writes a
//! simulator counter with `INSERT ... ON CONFLICT (key) DO NOTHING` keyed by the message's stable key, while the
//! database is stopped, crashed and the engine is killed. Every value is there once and in order, and a value the
//! database refuses (a CHECK) becomes a dead letter without stopping the stream.
//!
//! Ignored in the ordinary test run because it needs a server (see `logger_pg_e2e.rs` for how CI provides one).

#![cfg(unix)]

use std::time::{Duration, Instant};

use serde_json::json;

mod common;
use common::Node;

#[path = "../../../north/datalogger/tests/pg/mod.rs"]
mod pg;
use pg::Pg;

const TABLE: &str = "streams_e2e_counts";

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(90), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn number(pg: &Pg, sql: &str) -> i64 {
    pg.query(sql)[0].parse().unwrap()
}

fn project() -> serde_json::Value {
    json!({"version": 2, "revision": 1, "name": "streams-pg-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 200, "min_scan_ms": 200,
        "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"}]}]}],
    "streams": [{"id": "to-db", "select": {"include": ["Sim/S1/N"]}, "trigger": {"kind": "on_change"},
        "shape": {"kind": "template", "content_type": "json", "template": "{\"ts\":\"{{at | iso}}\",\"value\":{{value | json}}}"},
        "sink": {"type": "sql", "connection": "hist",
                 "statement": format!("INSERT INTO {TABLE} (key, ts, value) VALUES ($1, $2::timestamptz, $3::bigint) ON CONFLICT (key) DO NOTHING"),
                 "params": ["_key", "ts", "value"]},
        "delivery": {"retry": {"initial_ms": 100, "max_ms": 500}}}]})
}

#[test]
#[ignore = "needs a PostgreSQL server (CI job: data logger against PostgreSQL)"]
fn a_stream_writes_every_message_once_through_outages_crashes_and_a_refused_row() {
    let mut server = Pg::from_env_or_local("streams");
    server.query(&format!("DROP TABLE IF EXISTS {TABLE}"));
    // the database refuses the value 5: that message is a dead letter, the others go on
    server.query(&format!(
        "CREATE TABLE {TABLE} (seq bigserial, key text PRIMARY KEY, ts timestamptz NOT NULL, value bigint CHECK (value <> 5))"
    ));
    std::env::set_var("E2E_PG_USER", &server.user);
    let password = match &server.password {
        Some(p) => {
            std::env::set_var("E2E_PG_PASSWORD", p);
            ", password_env: E2E_PG_PASSWORD"
        }
        None => "",
    };
    let mut node = Node::prepare("streams-pg", project(), false);
    let yaml = node.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "connections:\n  hist: {{type: postgres, host: '{}', port: {}, database: '{}', user_env: E2E_PG_USER{password}, tls: false}}\n",
        server.host, server.port, server.database
    ));
    std::fs::write(&yaml, text).unwrap();
    node.start();

    until("rows in the database", || number(&server, &format!("SELECT count(*) FROM {TABLE}")) >= 10);
    let status = node.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1;
    assert_eq!(status["kind"], "streams", "{status}");

    // the database is gone; the stream goes on and its messages wait; the engine is killed meanwhile
    server.stop();
    std::thread::sleep(Duration::from_secs(4));
    node.stop();
    node.start();
    std::thread::sleep(Duration::from_secs(3));
    // the server dies without a clean shutdown, and comes back
    server.start();
    until("the backlog to be written", || {
        number(&server, &format!("SELECT count(*) FROM {TABLE} WHERE value > 12")) >= 5
    });
    server.crash();
    std::thread::sleep(Duration::from_secs(2));
    server.start();
    until("rows after the crash", || {
        let n = number(&server, &format!("SELECT max(seq) FROM {TABLE}"));
        std::thread::sleep(Duration::from_millis(1500));
        number(&server, &format!("SELECT max(seq) FROM {TABLE}")) > n
    });
    // the stream's own account of it: the refused messages are dead letters, with the database's reason
    let dead = node.http("GET", "/api/v1/streams/to-db/dead", "vera", None).1;
    assert!(dead.to_string().contains("23514"), "a CHECK violation (SQLSTATE 23514) is the reason: {dead}");
    node.stop();

    let values: Vec<i64> =
        server.query(&format!("SELECT value FROM {TABLE} ORDER BY seq")).iter().map(|v| v.parse().unwrap()).collect();
    // the counter runs from 1 in each life of the engine; the refused 5 is missing from each life
    let mut runs: Vec<Vec<i64>> = vec![Vec::new()];
    for v in &values {
        if runs.last().unwrap().last().is_some_and(|last| v <= last) {
            runs.push(Vec::new());
        }
        runs.last_mut().unwrap().push(*v);
    }
    assert_eq!(runs.len(), 2, "one run per life of the engine, nothing written twice: {values:?}");
    for run in &runs {
        for w in run.windows(2) {
            let gap_is_the_refused_five = w[0] == 4 && w[1] == 6;
            assert!(w[1] == w[0] + 1 || gap_is_the_refused_five, "a value is missing: {values:?}");
        }
    }
    assert!(!values.contains(&5), "the refused value was written: {values:?}");
    assert_eq!(number(&server, &format!("SELECT count(*) - count(DISTINCT key) FROM {TABLE}")), 0);
}
