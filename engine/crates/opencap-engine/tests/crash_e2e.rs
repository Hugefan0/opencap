//! Crash consistency against a **real** `opencap-engine run`: the engine is killed (SIGKILL, no clean shutdown) over and
//! over, at times that fall in the middle of an outbox write, a drain or a database transaction, and what is left on
//! disk is checked: both SQLite files pass `integrity_check`, no row was written twice, no row is out of order, and a
//! backlog that was queued before a kill is delivered after it. No broker or database server is needed.
//!
//! `Node::stop` kills the child (SIGKILL), so every `stop` here is a crash.

use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{json, Value};

mod common;
use common::Node;

const AGENT: &str = "logger-db";

fn project() -> Value {
    json!({"version": 2, "revision": 1, "name": "crash-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 100, "min_scan_ms": 100,
        "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"}]}]}],
    "log_groups": [{"id": "counts", "select": {"include": ["Sim/S1/N"]},
        "trigger": {"kind": "interval", "every_ms": 100}, "destination": "db", "table": "counts"}]})
}

fn node(name: &str, destination: &str) -> Node {
    let node = Node::prepare(name, project(), false);
    let yaml = node.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "logger:\n  outbox_dir: '{}'\n  destinations:\n    db: {{type: sqlite, path: '{}'}}\n",
        node.dir.join("outbox").display(),
        node.dir.join(destination).display(),
    ));
    std::fs::write(&yaml, text).unwrap();
    node
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(90), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn backlog(n: &Node) -> u64 {
    let (code, body) = n.http("GET", &format!("/api/v1/north/{AGENT}/outbox"), "vera", None);
    assert_eq!(code, 200, "{body}");
    body["messages"].as_u64().unwrap_or(0)
}

fn written(n: &Node) -> u64 {
    let (_, s) = n.http("GET", "/api/v1/logger/status", "vera", None);
    s["destinations"]
        .as_array()
        .and_then(|d| d.iter().find(|d| d["name"] == "db"))
        .map_or(0, |d| d["written_rows"].as_u64().unwrap_or(0))
}

/// A small deterministic spread of delays (no `rand` dependency): the kill lands at a different point of each cycle.
fn delay_ms(cycle: u64) -> u64 {
    120 + (cycle.wrapping_mul(2_654_435_761) % 900)
}

fn integrity(path: &Path) {
    let db = Connection::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let r: String = db.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
    assert_eq!(r, "ok", "{} is damaged: {r}", path.display());
}

/// The logged table after the crashes: returns its row count. Rows are `(time, tag)`; one tag is logged, so a time must
/// appear once (exactly-once) and, in insertion order, must not go back (in-order delivery).
fn check_rows(path: &Path) -> usize {
    let db = Connection::open(path).unwrap();
    // a kill can land after the file was created and before the table was: nothing was committed yet, which is not damage
    // (a Windows runner starts the engine slowly enough for this to happen in the first cycles)
    let has_table: i64 = db
        .query_row("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'counts'", [], |r| r.get(0))
        .unwrap();
    if has_table == 0 {
        return 0;
    }
    let rows: Vec<String> = db
        .prepare("SELECT time FROM counts ORDER BY rowid")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut seen = std::collections::HashSet::new();
    for (i, t) in rows.iter().enumerate() {
        assert!(seen.insert(t.clone()), "row {i} ({t}) was written twice");
        if i > 0 {
            assert!(rows[i - 1] < *t, "row {i} ({t}) is out of order after {}", rows[i - 1]);
        }
    }
    rows.len()
}

#[test]
fn a_backlog_drained_through_repeated_crashes_is_written_exactly_once_and_in_order() {
    let mut n = node("crash-drain", "blocker/x.sqlite");
    // the database cannot be opened: the rows collect in the outbox
    std::fs::write(n.dir.join("blocker"), "not a directory").unwrap();
    n.start();
    until("a backlog", || backlog(&n) >= 60);
    n.stop();

    // the database works again; the node is killed again and again while it drains and logs
    std::fs::remove_file(n.dir.join("blocker")).unwrap();
    std::fs::create_dir(n.dir.join("blocker")).unwrap();
    for cycle in 0..10 {
        n.start();
        std::thread::sleep(Duration::from_millis(delay_ms(cycle)));
        n.stop();
    }
    // a last run, killed after it has caught up: whatever was queued before the first crash must be there
    n.start();
    until("the outbox to be drained", || backlog(&n) <= 5 && written(&n) > 0);
    n.stop();

    integrity(&n.dir.join("outbox/db.sqlite"));
    integrity(&n.dir.join("blocker/x.sqlite"));
    let rows = check_rows(&n.dir.join("blocker/x.sqlite"));
    assert!(rows >= 60, "the 60 rows queued before the first crash were not all written: {rows}");
}

#[test]
fn crashes_while_a_working_destination_is_written_leave_no_duplicate_and_no_damage() {
    let mut n = node("crash-live", "log.sqlite");
    let mut best = 0;
    for cycle in 0..12 {
        n.start();
        std::thread::sleep(Duration::from_millis(delay_ms(cycle)));
        n.stop();
        // after every crash, both files can be opened, are sound and hold no duplicate row
        if n.dir.join("outbox/db.sqlite").exists() {
            integrity(&n.dir.join("outbox/db.sqlite"));
        }
        if n.dir.join("log.sqlite").exists() {
            integrity(&n.dir.join("log.sqlite"));
            let rows = check_rows(&n.dir.join("log.sqlite"));
            assert!(rows >= best, "cycle {cycle}: rows went from {best} to {rows}; a crash lost committed rows");
            best = rows;
        }
    }
    assert!(best > 0, "nothing was logged in 12 cycles");
}

/// A stream to an MQTT broker that is away: the node is killed repeatedly while its outbox fills, then the broker
/// comes up. Every message queued before the last crash must arrive (QoS 1, at least once), none may be a corrupt
/// payload, and the order of the first delivery must be the order of the source times.
#[test]
fn a_stream_outbox_filled_through_repeated_crashes_is_delivered_when_the_broker_returns() {
    use common::minibroker::MiniBroker;
    let port = common::free_port();
    let mut p = project();
    p.as_object_mut().unwrap().remove("log_groups");
    p["streams"] = json!([{"id": "to-hist", "select": {"include": ["Sim/S1/N"]},
        "trigger": {"kind": "interval", "every_ms": 100},
        "shape": {"kind": "template", "content_type": "json", "template": "{\"at\":\"{{at | iso}}\"}"},
        "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/n", "qos": 1},
        "delivery": {"retry": {"initial_ms": 100, "max_ms": 500}}}]);
    let mut n = Node::prepare("crash-stream", p, false);
    let cfg = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("{text}connections:\n  hist: {{type: mqtt, host: 127.0.0.1, port: {port}}}\n"))
        .unwrap();

    // no broker: each run queues about ten messages, and is killed
    for cycle in 0..6 {
        n.start();
        std::thread::sleep(Duration::from_millis(600 + delay_ms(cycle) / 3));
        n.stop();
    }
    let outbox = n.dir.join("data/outbox/hist.sqlite");
    integrity(&outbox);
    let queued: i64 = Connection::open(&outbox)
        .unwrap()
        .query_row("SELECT count(*) FROM outbox", [], |r| r.get(0))
        .unwrap_or_else(|_| panic!("no `outbox` table in {}", outbox.display()));
    assert!(queued >= 20, "only {queued} messages were queued in 6 runs");

    let broker = MiniBroker::start(port);
    n.start();
    until("the backlog to be delivered", || broker.published().len() as i64 >= queued);
    n.stop();

    let got: Vec<String> = broker
        .published()
        .iter()
        .map(|m| {
            serde_json::from_slice::<Value>(&m.payload).expect("a whole payload")["at"].as_str().unwrap().to_string()
        })
        .collect();
    let mut first = std::collections::HashSet::new();
    let order: Vec<&String> = got.iter().filter(|t| first.insert((*t).clone())).collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "first deliveries are out of order: {order:?}");
    assert!(first.len() as i64 >= queued, "{} distinct messages arrived of {queued} queued", first.len());
}

/// A north agent whose task ends is started again, and the node says so meanwhile: the OPC UA server cannot take its
/// port (another program has it), the node stays up and `degraded` with the agent named in `north_failed`, and once the
/// port is free the server comes up without a restart of the node.
#[test]
fn a_north_agent_that_fails_is_reported_and_started_again_when_it_can_run() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut p = project();
    p.as_object_mut().unwrap().remove("log_groups");
    let mut n = Node::prepare("supervise", p, false);
    let cfg = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(
        &cfg,
        format!(
            "{text}opcua_server:\n  enabled: true\n  endpoint: opc.tcp://127.0.0.1:{port}/opencap\n  anonymous: true\n"
        ),
    )
    .unwrap();
    n.start();
    let health = |n: &Node| n.try_http("GET", "/health", None, &[], None).unwrap().1;

    until("the failed agent to be reported", || health(&n)["north_failed"] == json!(["opcua"]));
    let h = health(&n);
    assert_eq!(h["status"], "degraded", "{h}");
    assert_eq!(n.try_http("GET", "/health/ready", None, &[], None).unwrap().0, 200, "polling goes on");
    until("a restart attempt", || health(&n)["north_restarts"].as_u64().unwrap_or(0) >= 1);

    drop(taken); // the port is free
    until("the server to be running again", || {
        let h = health(&n);
        h["north_failed"] == json!([]) && h["status"] == "ok"
    });
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(), "the OPC UA server listens");
}

/// Under systemd with `WatchdogSec=` the engine sends `WATCHDOG=1` at half the time while it is alive.
#[cfg(unix)]
#[test]
fn the_engine_pings_the_systemd_watchdog_while_it_is_alive() {
    use std::os::unix::net::UnixDatagram;
    let mut p = project();
    p.as_object_mut().unwrap().remove("log_groups");
    let mut n = Node::prepare("watchdog", p, false);
    let sock = n.dir.join("notify.sock");
    let server = UnixDatagram::bind(&sock).unwrap();
    server.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    n.set_env("NOTIFY_SOCKET", sock.to_str().unwrap());
    n.set_env("WATCHDOG_USEC", "2000000"); // 2 s: a ping every second
    n.start();
    let mut pings = 0;
    let t = Instant::now();
    let mut buf = [0u8; 256];
    while pings < 3 {
        assert!(t.elapsed() < Duration::from_secs(20), "only {pings} pings");
        let len = server.recv(&mut buf).expect("a datagram");
        if String::from_utf8_lossy(&buf[..len]) == "WATCHDOG=1" {
            pings += 1;
        }
    }
}
