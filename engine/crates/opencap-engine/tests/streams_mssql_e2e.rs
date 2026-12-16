//! The SQL sink of the output streams for Microsoft SQL Server against a **real** `opencap-engine run` and a real server:
//! a stream writes a simulator counter with an `INSERT ... WHERE NOT EXISTS` keyed by the message's stable key, while the
//! database is stopped and the engine is killed. Every value is there once and in order, and a value the database refuses
//! (a CHECK) becomes a dead letter without stopping the stream.
//!
//! Ignored in the ordinary test run because it needs a server. Environment: `OPENCAP_TEST_MSSQL_HOST`, `_PORT`, `_USER`,
//! `_PASSWORD`, `_DB` (created when missing), and the shell commands `_STOP` and `_START` that stop and start it.

#![cfg(unix)]

use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::json;
use tiberius::{AuthMethod, Client, Config, EncryptionLevel};
use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncWriteCompatExt;

mod common;
use common::Node;

const TABLE: &str = "streams_e2e_counts";

/// Both tests use the one table and the first stops the server: one at a time.
static SERVER: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn var(n: &str) -> String {
    std::env::var(format!("OPENCAP_TEST_MSSQL_{n}")).unwrap_or_else(|_| panic!("OPENCAP_TEST_MSSQL_{n} is not set"))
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

/// Run `sql` on `database` and return the first column of every row as text.
fn query_in(database: &str, sql: &str) -> Result<Vec<String>, String> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let mut config = Config::new();
        config.host(var("HOST"));
        config.port(var("PORT").parse().unwrap());
        config.database(database);
        config.authentication(AuthMethod::sql_server(var("USER"), var("PASSWORD")));
        config.encryption(EncryptionLevel::Off);
        config.trust_cert();
        let tcp = TcpStream::connect(config.get_addr()).await.map_err(|e| e.to_string())?;
        let mut client = Client::connect(config, tcp.compat_write()).await.map_err(|e| e.to_string())?;
        let rows = client
            .simple_query(sql)
            .await
            .map_err(|e| e.to_string())?
            .into_first_result()
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows
            .iter()
            .map(|r| {
                r.try_get::<&str, _>(0)
                    .ok()
                    .flatten()
                    .map(str::to_string)
                    .or_else(|| r.try_get::<i64, _>(0).ok().flatten().map(|n| n.to_string()))
                    .or_else(|| r.try_get::<i32, _>(0).ok().flatten().map(|n| n.to_string()))
                    .unwrap_or_default()
            })
            .collect())
    })
}

fn query(sql: &str) -> Vec<String> {
    query_in(&var("DB"), sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn number(sql: &str) -> i64 {
    query(sql)[0].parse().unwrap()
}

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The database is open (a server that is restarting answers on master before the database has recovered).
fn answers() -> bool {
    query_in(&var("DB"), "SELECT 1").is_ok()
}

fn project() -> serde_json::Value {
    json!({"version": 2, "revision": 1, "name": "streams-mssql-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 200, "min_scan_ms": 200,
        "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"}]}]}],
    "streams": [{"id": "to-db", "select": {"include": ["Sim/S1/N"]}, "trigger": {"kind": "on_change"},
        "shape": {"kind": "template", "content_type": "json", "template": "{\"value\":{{value | json}}}"},
        "sink": {"type": "sql", "connection": "hist",
                 "statement": format!("INSERT INTO {TABLE} (k, ts, value) SELECT @P1, SYSUTCDATETIME(), CAST(@P2 AS bigint) WHERE NOT EXISTS (SELECT 1 FROM {TABLE} WHERE k = @P1)"),
                 "params": ["_key", "value"]},
        "delivery": {"retry": {"initial_ms": 100, "max_ms": 500}}}]})
}

#[test]
#[ignore = "needs a Microsoft SQL Server (OPENCAP_TEST_MSSQL_*)"]
fn a_stream_writes_every_message_once_through_an_outage_a_kill_and_a_refused_row() {
    let _one = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    query_in("master", &format!("IF DB_ID('{0}') IS NULL CREATE DATABASE [{0}]", var("DB"))).unwrap();
    query(&format!("IF OBJECT_ID('{TABLE}') IS NOT NULL DROP TABLE {TABLE}"));
    query(&format!(
        "CREATE TABLE {TABLE} (seq BIGINT IDENTITY(1,1) PRIMARY KEY, k NVARCHAR(190) NOT NULL UNIQUE, ts DATETIME2 NOT NULL, value BIGINT, CONSTRAINT not_five CHECK (value <> 5))"
    ));
    std::env::set_var("E2E_MS_USER", var("USER"));
    std::env::set_var("E2E_MS_PASSWORD", var("PASSWORD"));
    let mut node = Node::prepare("streams-mssql", project(), false);
    let yaml = node.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "connections:\n  hist: {{type: sqlserver, host: '{}', port: {}, database: '{}', user_env: E2E_MS_USER, password_env: E2E_MS_PASSWORD, tls: false}}\n",
        var("HOST"),
        var("PORT"),
        var("DB")
    ));
    std::fs::write(&yaml, text).unwrap();
    node.start();

    until("rows in the database", 60, || number(&format!("SELECT count(*) FROM {TABLE}")) >= 10);

    // the database goes away; the stream goes on and its messages wait; the engine is killed meanwhile
    sh(&var("STOP"));
    until("the server to stop", 60, || !answers());
    std::thread::sleep(Duration::from_secs(4));
    node.stop();
    node.start();
    std::thread::sleep(Duration::from_secs(3));
    sh(&var("START"));
    until("the server to answer", 180, answers);
    until("the backlog to be written", 120, || {
        query_in(&var("DB"), &format!("SELECT count(*) FROM {TABLE} WHERE value > 12"))
            .is_ok_and(|r| r[0].parse::<i64>().unwrap_or(0) >= 5)
    });

    // the first life's backlog alone satisfies the wait above on a slow server: wait for the second life's own rows (its counter
    // starts again at 1, so its values are lower than the last of the first life) before the engine is stopped and judged
    until("the restarted engine to write its own rows", 90, || {
        let seen: Vec<i64> = query_in(&var("DB"), &format!("SELECT value FROM {TABLE} ORDER BY seq"))
            .map(|r| r.iter().filter_map(|v| v.parse().ok()).collect())
            .unwrap_or_default();
        seen.windows(2).any(|w| w[1] <= w[0])
    });

    let dead = node.http("GET", "/api/v1/streams/to-db/dead", "vera", None).1;
    assert!(dead.to_string().contains("547"), "a CHECK violation (error 547) is the reason: {dead}");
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

/// The encrypted connection: SQL Server's own certificate is self-signed, so `tls: true` alone refuses it (the stream waits
/// and says why), and `trust_server_certificate: true` takes it (encrypted, the server not verified).
#[test]
#[ignore = "needs a Microsoft SQL Server (OPENCAP_TEST_MSSQL_*)"]
fn the_encrypted_connection_needs_a_certificate_it_can_verify_or_the_operators_word_for_it() {
    let _one = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    // the other test creates the database; this one may run first
    query_in("master", &format!("IF DB_ID('{0}') IS NULL CREATE DATABASE [{0}]", var("DB"))).unwrap();
    assert!(answers(), "the server runs");
    query(&format!("IF OBJECT_ID('{TABLE}') IS NOT NULL DROP TABLE {TABLE}"));
    query(&format!(
        "CREATE TABLE {TABLE} (seq BIGINT IDENTITY(1,1) PRIMARY KEY, k NVARCHAR(190) NOT NULL UNIQUE, ts DATETIME2 NOT NULL, value BIGINT)"
    ));
    std::env::set_var("E2E_MS_USER", var("USER"));
    std::env::set_var("E2E_MS_PASSWORD", var("PASSWORD"));
    let mut node = Node::prepare("streams-mssql-tls", project(), false);
    let yaml = node.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&yaml).unwrap();
    let conn = |extra: &str| {
        format!(
            "{text}connections:\n  hist: {{type: sqlserver, host: '{}', port: {}, database: '{}', user_env: E2E_MS_USER, password_env: E2E_MS_PASSWORD, tls: true{extra}}}\n",
            var("HOST"),
            var("PORT"),
            var("DB")
        )
    };
    // verified, and the certificate is self-signed: refused, and the stream says why
    std::fs::write(&yaml, conn("")).unwrap();
    node.start();
    until("the refusal to show", 60, || {
        let o = node.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1;
        o["messages"].as_u64().unwrap_or(0) >= 3
    });
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        number(&format!("SELECT count(*) FROM {TABLE}")),
        0,
        "nothing was written over a connection that was not trusted"
    );
    let st = node.http("GET", "/api/v1/streams/_status", "vera", None).1.to_string();
    assert!(st.contains("sqlserver"), "the connection's last error names SQL Server: {st}");
    node.stop();
    // trusted by the operator: encrypted, and the backlog is written
    std::fs::write(&yaml, conn(", trust_server_certificate: true")).unwrap();
    node.start();
    until("rows over the encrypted connection", 60, || number(&format!("SELECT count(*) FROM {TABLE}")) >= 5);
    node.stop();
}
