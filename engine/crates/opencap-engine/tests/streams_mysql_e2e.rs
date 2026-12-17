//! The SQL sink of the output streams for MySQL and MariaDB against a **real** `opencap-engine run` and a real server:
//! a stream writes a simulator counter with an `INSERT ... ON DUPLICATE KEY UPDATE` keyed by the message's stable key,
//! while the database is stopped and the engine is killed. Every value is there once and in order, and a value the
//! database refuses (a CHECK) becomes a dead letter without stopping the stream.
//!
//! Ignored in the ordinary test run because it needs a server. Environment: `OPENCAP_TEST_MYSQL_HOST`, `_PORT`,
//! `_USER`, `_PASSWORD`, `_DB`, and the shell commands `_STOP` and `_START` that stop and start it.
//!
//! The second test is about **TLS** (`tls: true`, D-602) and needs a server that has it: `tests/scada/mariadb-tls-server.sh start
//! <dir>` starts one (an unprivileged `mariadbd` with a throwaway authority, a user that the server accepts only over TLS) and
//! writes `<dir>/env` with `OPENCAP_TEST_MYSQL_TLS_*`. Without `OPENCAP_TEST_MYSQL_TLS_CA` that test says so and passes (it skips).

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

// ------------------------------------------------------------------------------------------------------------ TLS (D-602)

fn tls_var(n: &str) -> String {
    std::env::var(format!("OPENCAP_TEST_MYSQL_TLS_{n}"))
        .unwrap_or_else(|_| panic!("OPENCAP_TEST_MYSQL_TLS_{n} is not set"))
}

/// A query as the administrator, over plain TCP (the user the engine logs in as is accepted only over TLS).
fn admin(sql: &str) -> Vec<String> {
    let out = Command::new("mariadb")
        .args(["-N", "-B", "--protocol=tcp", "--skip-ssl", "-h", "127.0.0.1", "-P", &tls_var("PORT")])
        .args(["-u", &tls_var("ADMIN_USER")])
        .arg(format!("-p{}", tls_var("PASSWORD")))
        .arg(tls_var("DB"))
        .arg("-e")
        .arg(sql)
        .output()
        .expect("the mariadb client");
    assert!(out.status.success(), "{sql}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect()
}

fn tls_project(table: &str) -> serde_json::Value {
    let mut p = project();
    p["streams"][0]["sink"]["statement"] = json!(format!(
        "INSERT INTO {table} (k, ts, value) VALUES (?, NOW(3), CAST(? AS SIGNED)) ON DUPLICATE KEY UPDATE k = k"
    ));
    p
}

/// What a connection's settings (`fields`, written in the flow style of `node.yaml`) do against the TLS server, with the engine
/// connecting to `host`: the rows that reach the table, or the reason the stream gives for waiting.
enum Expect {
    Rows,
    /// no row, and the stream's last error contains this text (lower case)
    Refused(&'static str),
}

fn tls_case(name: &str, host: &str, fields: &str, expect: Expect) {
    let table = format!("streams_e2e_tls_{}", name.replace('-', "_"));
    admin(&format!("DROP TABLE IF EXISTS {table}"));
    admin(&format!(
        "CREATE TABLE {table} (seq BIGINT AUTO_INCREMENT PRIMARY KEY, k VARCHAR(190) NOT NULL UNIQUE, ts DATETIME(3) NOT NULL, value BIGINT) ENGINE=InnoDB"
    ));
    std::env::set_var("E2E_MYTLS_USER", tls_var("USER"));
    std::env::set_var("E2E_MYTLS_PASSWORD", tls_var("PASSWORD"));
    let mut node = Node::prepare(&format!("streams-mysql-tls-{name}"), tls_project(&table), false);
    let yaml = node.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "connections:\n  hist: {{type: mysql, host: '{host}', port: {}, database: '{}', user_env: E2E_MYTLS_USER, password_env: E2E_MYTLS_PASSWORD, {fields}}}\n",
        tls_var("PORT"),
        tls_var("DB")
    ));
    std::fs::write(&yaml, text).unwrap();
    node.start();
    let rows = || admin(&format!("SELECT count(*) FROM {table}"))[0].parse::<i64>().unwrap();
    // why the connection of the stream waits: the connection's status (`GET /api/v1/streams/_status`)
    let last_error = |n: &Node| {
        let status = n.http("GET", "/api/v1/streams/_status", "vera", None).1;
        status["connections"]
            .as_array()
            .and_then(|c| c.iter().find(|c| c["name"] == "hist"))
            .and_then(|c| c["last_error"].as_str())
            .unwrap_or_default()
            .to_lowercase()
    };
    match expect {
        Expect::Rows => {
            until(&format!("{name}: rows in the table"), || rows() >= 5);
            // in order, and once each
            let values: Vec<i64> =
                admin(&format!("SELECT value FROM {table} ORDER BY seq")).iter().map(|v| v.parse().unwrap()).collect();
            assert!(values.windows(2).all(|w| w[1] == w[0] + 1), "{name}: {values:?}");
            assert_eq!(admin(&format!("SELECT count(*) - count(DISTINCT k) FROM {table}"))[0], "0");
        }
        Expect::Refused(why) => {
            let t = Instant::now();
            while !last_error(&node).contains(why) {
                assert!(
                    t.elapsed() < Duration::from_secs(40),
                    "{name}: the connection never said {why:?}; its status: {}",
                    node.http("GET", "/api/v1/streams/_status", "vera", None).1
                );
                std::thread::sleep(Duration::from_millis(250));
            }
            // it keeps trying (several seconds, several attempts) and nothing is ever written
            std::thread::sleep(Duration::from_secs(4));
            assert_eq!(rows(), 0, "{name}: a row was written through a connection that should have been refused");
            assert!(last_error(&node).contains(why), "{name}: {}", last_error(&node));
        }
    }
    node.stop();
    admin(&format!("DROP TABLE IF EXISTS {table}"));
}

#[test]
#[ignore = "needs a MariaDB with TLS (tests/scada/mariadb-tls-server.sh, OPENCAP_TEST_MYSQL_TLS_*)"]
fn tls_is_verified_against_a_ca_file_or_the_system_and_trusted_only_on_request() {
    if std::env::var_os("OPENCAP_TEST_MYSQL_TLS_CA").is_none() {
        eprintln!(
            "skipped: OPENCAP_TEST_MYSQL_TLS_CA is not set (no MariaDB with TLS: tests/scada/mariadb-tls-server.sh)"
        );
        return;
    }
    let (ca, other) = (tls_var("CA"), tls_var("OTHER_CA"));
    let host = tls_var("HOST"); // `localhost`: the name the server's certificate has
                                // the default is TLS, verified against the operating system's authorities, which do not include the test's
    tls_case("system-roots", &host, "tls: true", Expect::Refused("unknownissuer"));
    tls_case("default-is-tls", &host, "", Expect::Refused("unknownissuer"));
    // another authority than the one that signed the server's certificate
    tls_case("other-ca", &host, &format!("tls: true, ca_file: '{other}'"), Expect::Refused("unknownissuer"));
    // the right one
    tls_case("ca-file", &host, &format!("tls: true, ca_file: '{ca}'"), Expect::Rows);
    // the right one, but for a name the certificate does not have (it names `localhost` and the engine is told 127.0.0.1)
    tls_case("wrong-name", "127.0.0.1", &format!("tls: true, ca_file: '{ca}'"), Expect::Refused("not valid for name"));
    // encrypted and not verified, on request: any authority, any name
    tls_case("trust", "127.0.0.1", "tls: true, trust_server_certificate: true", Expect::Rows);
    // a file that is not an authority is said so
    tls_case("bad-ca-file", &host, "tls: true, ca_file: '/no/such/ca.pem'", Expect::Refused("ca_file /no/such/ca.pem"));
    // the server accepts this user only over TLS: plain TCP is refused by the server, which is what makes the rows above an encrypted channel
    tls_case("plain-refused", &host, "tls: false", Expect::Refused("access denied"));
}
