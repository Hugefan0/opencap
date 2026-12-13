//! The SQL sink of the output streams for MySQL and MariaDB against a **real** `opencap-engine run` and a real server:
//! a stream writes a simulator counter with an `INSERT ... ON DUPLICATE KEY UPDATE` keyed by the message's stable key,
//! while the database is stopped and the engine is killed. Every value is there once and in order, and a value the
//! database refuses (a CHECK) becomes a dead letter without stopping the stream.
//!
//! Ignored in the ordinary test run because it needs a server. Environment: `OPENCAP_TEST_MYSQL_HOST`, `_PORT`,
//! `_USER`, `_PASSWORD`, `_DB`, and the shell commands `_STOP` and `_START` that stop and start it.

#![cfg(unix)]

use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::json;

mod common;
use common::Node;

const TABLE: &str = "streams_e2e_counts";

fn var(n: &str) -> String {
    std::env::var(format!("OPENCAP_TEST_MYSQL_{n}")).unwrap_or_else(|_| panic!("OPENCAP_TEST_MYSQL_{n} is not set"))
}

fn sh(line: &str) {
    let out = Command::new("sh").arg("-c").arg(line).output().unwrap();
    assert!(
        out.status.success(),
        "{line}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn query(sql: &str) -> Vec<String> {
    let out = Command::new("mariadb")
        .args(["-N", "-B", "--protocol=tcp", "-h", &var("HOST"), "-P", &var("PORT"), "-u", &var("USER")])
        .arg(format!("-p{}", var("PASSWORD")))
        .arg(var("DB"))
        .arg("-e")
        .arg(sql)
        .output()
        .expect("the mariadb client");
    assert!(out.status.success(), "{sql}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect()
}

fn number(sql: &str) -> i64 {
    query(sql)[0].parse().unwrap()
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(90), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn answers() -> bool {
    Command::new("mariadb")
        .args(["-N", "-B", "--protocol=tcp", "-h", &var("HOST"), "-P", &var("PORT"), "-u", &var("USER")])
        .arg(format!("-p{}", var("PASSWORD")))
        .args(["-e", "select 1"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn project() -> serde_json::Value {
    json!({"version": 2, "revision": 1, "name": "streams-mysql-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 200, "min_scan_ms": 200,
        "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"}]}]}],
    "streams": [{"id": "to-db", "select": {"include": ["Sim/S1/N"]}, "trigger": {"kind": "on_change"},
        "shape": {"kind": "template", "content_type": "json", "template": "{\"value\":{{value | json}}}"},
        "sink": {"type": "sql", "connection": "hist",
                 "statement": format!("INSERT INTO {TABLE} (k, ts, value) VALUES (?, NOW(3), CAST(? AS SIGNED)) ON DUPLICATE KEY UPDATE k = k"),
                 "params": ["_key", "value"]},
        "delivery": {"retry": {"initial_ms": 100, "max_ms": 500}}}]})
}

#[test]
#[ignore = "needs a MySQL or MariaDB server (OPENCAP_TEST_MYSQL_*)"]
fn a_stream_writes_every_message_once_through_an_outage_a_kill_and_a_refused_row() {
    query(&format!("DROP TABLE IF EXISTS {TABLE}"));
    query(&format!(
        "CREATE TABLE {TABLE} (seq BIGINT AUTO_INCREMENT PRIMARY KEY, k VARCHAR(190) NOT NULL UNIQUE, ts DATETIME(3) NOT NULL, value BIGINT, CONSTRAINT not_five CHECK (value <> 5)) ENGINE=InnoDB"
    ));
    std::env::set_var("E2E_MY_USER", var("USER"));
    std::env::set_var("E2E_MY_PASSWORD", var("PASSWORD"));
    let mut node = Node::prepare("streams-mysql", project(), false);
    let yaml = node.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "connections:\n  hist: {{type: mysql, host: '{}', port: {}, database: '{}', user_env: E2E_MY_USER, password_env: E2E_MY_PASSWORD, tls: false}}\n",
        var("HOST"),
        var("PORT"),
        var("DB")
    ));
    std::fs::write(&yaml, text).unwrap();
    node.start();

    until("rows in the database", || number(&format!("SELECT count(*) FROM {TABLE}")) >= 10);

    // the database goes away; the stream goes on and its messages wait; the engine is killed meanwhile
    sh(&var("STOP"));
    until("the server to stop", || !answers());
    std::thread::sleep(Duration::from_secs(4));
    node.stop();
    node.start();
    std::thread::sleep(Duration::from_secs(3));
    sh(&var("START"));
    until("the server to answer", answers);
    until("the backlog to be written", || number(&format!("SELECT count(*) FROM {TABLE} WHERE value > 12")) >= 5);

    let dead = node.http("GET", "/api/v1/streams/to-db/dead", "vera", None).1;
    assert!(
        dead.to_string().contains("4025") || dead.to_string().contains("3819"),
        "a CHECK violation is the reason: {dead}"
    );
    node.stop();

    let values: Vec<i64> =
        query(&format!("SELECT value FROM {TABLE} ORDER BY seq")).iter().map(|v| v.parse().unwrap()).collect();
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
            assert!(w[1] == w[0] + 1 || (w[0] == 4 && w[1] == 6), "a value is missing: {values:?}");
        }
    }
    assert!(!values.contains(&5), "the refused value was written: {values:?}");
    assert_eq!(number(&format!("SELECT count(*) - count(DISTINCT k) FROM {TABLE}")), 0);
}
