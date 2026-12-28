//! The running logger over a real tag store: firings reach their destination, nothing is lost while it cannot be
//! written or while the logger is stopped, order is kept, and a refused row does not block the rest.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use opentag_core::config::logger::{LogGroup, LoggerNodeCfg};
use opentag_core::config::{Channel, DType, Device, Tag};
use opentag_core::store::{DeviceWriter, TagStore};
use opentag_core::value::{now_utc, TagValue, Value};
use opentag_datalogger::{Backoff, LoggerPlugin, LoggerStatus};
use opentag_north::plugin::{self, DeviceStatusReader, NorthContext, NorthHandle};
use opentag_testkit::wait::eventually;

fn device() -> Device {
    let tags = vec![Tag::new("N", "a", DType::Int32), Tag::new("LEVEL", "b", DType::Float64)];
    Device::new("P/D", "P", "D", "simulator", "192.0.2.1", 1, tags)
}

fn channels() -> Vec<Channel> {
    vec![Channel { name: "P".into(), enabled: true, description: None, devices: vec![device()] }]
}

struct Rig {
    dir: PathBuf,
    store: Arc<TagStore>,
    writer: DeviceWriter,
    node: LoggerNodeCfg,
    groups: Vec<LogGroup>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Rig {
    fn new(name: &str, groups: serde_json::Value) -> Rig {
        let dir = std::env::temp_dir().join(format!("opentag-logger-engine-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let node: LoggerNodeCfg = serde_json::from_value(json!({"destinations": {
            "db": {"type": "sqlite", "path": dir.join("out/log.sqlite")}}}))
        .unwrap();
        let groups: Vec<LogGroup> = serde_json::from_value(groups).unwrap();
        opentag_core::config::logger::validate_log_groups(&groups).unwrap();
        let store = Arc::new(TagStore::new());
        let writer = store.register(&device());
        Rig { dir, store, writer, node, groups }
    }

    fn start(&self) -> (NorthHandle, Arc<LoggerStatus>) {
        let (plugin, status) =
            LoggerPlugin::build(&self.node, &self.dir.join("outbox"), &self.groups, &channels(), Arc::new(|_| None));
        let plugin =
            plugin.with_backoff(Backoff { first: Duration::from_millis(20), most: Duration::from_millis(100) });
        let ctx = NorthContext::new("datalogger", self.store.reader(), DeviceStatusReader::new(|_| None));
        (plugin::spawn(Box::new(plugin), ctx), status)
    }

    fn set(&self, tag: &str, v: Value) {
        self.writer.update([(tag, &TagValue::good(v, now_utc()))]);
    }

    fn database(&self) -> PathBuf {
        self.dir.join("out/log.sqlite")
    }
}

fn column(db: &Path, sql: &str) -> Vec<i64> {
    let Ok(c) = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Vec::new();
    };
    let Ok(mut s) = c.prepare(sql) else { return Vec::new() };
    let Ok(rows) = s.query_map([], |r| r.get::<_, i64>(0)) else { return Vec::new() };
    rows.filter_map(Result::ok).collect()
}

fn counter_group() -> serde_json::Value {
    json!([{"id": "n", "select": {"include": ["P/D/N"]}, "trigger": {"kind": "on_change"}, "destination": "db",
            "table": "n", "layout": "wide"}])
}

/// Write 1, 2, 3 ... and wait for each to be queued, so that every value is one firing.
async fn count(rig: &Rig, status: &LoggerStatus, values: std::ops::RangeInclusive<i64>) {
    for i in values {
        let before = status.groups()[0]["firings"].as_u64().unwrap();
        rig.set("N", Value::Int(i));
        eventually("the firing", 20, || status.groups()[0]["firings"].as_u64().unwrap() > before).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_lost_while_the_destination_is_unusable_or_the_logger_stopped_and_order_is_kept() {
    let rig = Rig::new("outage", counter_group());
    // the destination's directory cannot be made: a file is in the way
    std::fs::write(rig.dir.join("out"), "in the way").unwrap();
    let (task, status) = rig.start();
    count(&rig, &status, 1..=150).await;
    let db = status.destination("db").unwrap().clone();
    eventually("the outage to be seen", 20, || db.connected() == Some(false)).await;
    assert_eq!(db.queued(), 150, "every firing waits");
    // the logger stops during the outage (a reload or a restart) and starts again
    task.stop(Duration::from_secs(5)).await;
    drop((status, db));
    let (task, status) = rig.start();
    let db = status.destination("db").unwrap().clone();
    assert!(db.queued() >= 150, "the outbox carried over");
    // the new logger logs the current value once more as its first row
    eventually("the first value again", 20, || db.queued() == 151).await;
    count(&rig, &status, 151..=160).await;
    std::fs::remove_file(rig.dir.join("out")).unwrap();
    eventually("the backlog to drain", 20, || db.queued() == 0).await;
    assert_eq!(db.connected(), Some(true));
    let mut want: Vec<i64> = (1..=150).collect();
    want.push(150);
    want.extend(151..=160);
    assert_eq!(column(&rig.database(), "SELECT n FROM n ORDER BY rowid"), want, "all of them, in order, once");
    // counted right after the rows have left the outbox
    eventually("the count of the written rows", 20, || db.status()["written_firings"] == 161).await;
    task.stop(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interval_group_logs_rows_and_a_refused_row_is_put_aside() {
    let rig = Rig::new(
        "interval",
        json!([{"id": "all", "select": {"include": ["P/D/*"]}, "trigger": {"kind": "interval", "every_ms": 100},
                "destination": "db", "table": "rows"}]),
    );
    std::fs::create_dir_all(rig.dir.join("out")).unwrap();
    rusqlite::Connection::open(rig.database())
        .unwrap()
        .execute_batch(
            "CREATE TABLE rows (time TEXT, tag TEXT, value REAL CHECK (value IS NULL OR value < 100), text TEXT, quality TEXT)",
        )
        .unwrap();
    let (task, status) = rig.start();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(status.groups()[0]["firings"], 0, "nothing is logged before a first reading");
    rig.set("N", Value::Int(7));
    rig.set("LEVEL", Value::Float(1.5));
    let db = status.destination("db").unwrap().clone();
    eventually("two firings in the table", 20, || column(&rig.database(), "SELECT COUNT(*) FROM rows")[0] >= 4).await;
    rig.set("LEVEL", Value::Float(500.0));
    eventually("a refused firing", 20, || db.rejected_total() >= 1).await;
    rig.set("LEVEL", Value::Float(2.5));
    let good = column(&rig.database(), "SELECT COUNT(*) FROM rows")[0];
    eventually("rows again after the refused ones", 20, || {
        column(&rig.database(), "SELECT COUNT(*) FROM rows")[0] > good
    })
    .await;
    let rejected = std::fs::read_to_string(rig.dir.join("outbox/db.rejected.jsonl")).unwrap();
    assert!(rejected.contains("500") && rejected.contains("CHECK"), "{rejected}");
    task.stop(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_that_cannot_work_is_reported() {
    let mut rig = Rig::new(
        "problems",
        json!([{"id": "none", "select": {"include": ["Nowhere/**"]}, "trigger": {"kind": "on_change"}, "destination": "db",
                "table": "a"},
               {"id": "off", "enabled": false, "select": {"include": ["P/D/*"]}, "trigger": {"kind": "on_change"},
                "destination": "db", "table": "b", "time_column": "ts"}]),
    );
    rig.node.outbox_max_bytes = 1 << 20;
    let (task, status) = rig.start();
    let groups = status.groups();
    assert_eq!((&groups[0]["id"], &groups[0]["error"]), (&json!("none"), &json!("no tag matches the selection")));
    assert_eq!((&groups[1]["enabled"], &groups[1]["tags"]), (&json!(false), &json!(0)));
    assert_eq!(status.destinations()[0]["type"], "sqlite");
    task.stop(Duration::from_secs(5)).await;
}

fn group_status(status: &LoggerStatus, id: &str) -> serde_json::Value {
    status.groups().into_iter().find(|g| g["id"] == id).unwrap()
}

fn firings(status: &LoggerStatus, id: &str) -> u64 {
    group_status(status, id)["firings"].as_u64().unwrap()
}

/// Condition triggers and a run window over a real tag store and a real SQLite destination (docs/spec/data-logger.md
/// sections 4a and 4b): a row per rising edge, rows each period while a condition holds, a group that runs only while its
/// window is open, and what the status shows of them.
#[tokio::test(flavor = "multi_thread")]
async fn condition_triggers_and_a_run_window_log_when_their_conditions_say_so() {
    let n = |op: &str, value: i64| json!({"tag": "P/D/N", "op": op, "value": value});
    let rig = Rig::new(
        "conditions",
        json!([
            {"id": "edge", "select": {"include": ["P/D/LEVEL"]}, "destination": "db", "table": "edge",
             "trigger": {"kind": "condition", "when": n(">=", 10)}},
            {"id": "gated", "select": {"include": ["P/D/LEVEL"]}, "destination": "db", "table": "gated",
             "trigger": {"kind": "interval", "every_ms": 100}, "run": {"start": n(">", 100)}},
            {"id": "during", "select": {"include": ["P/D/LEVEL"]}, "destination": "db", "table": "during",
             "trigger": {"kind": "condition", "mode": "while_true", "every_ms": 100, "when": n("==", 55)}}
        ]),
    );
    let (task, status) = rig.start();
    rig.set("LEVEL", Value::Float(1.5));
    rig.set("N", Value::Int(1));
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(group_status(&status, "edge")["condition"], false);
    assert_eq!(group_status(&status, "gated")["active"], false);
    assert_eq!(group_status(&status, "gated")["condition"], json!(null), "an interval group has no condition");
    assert_eq!(group_status(&status, "during")["active"], json!(null), "and no window");
    assert_eq!((firings(&status, "edge"), firings(&status, "gated"), firings(&status, "during")), (0, 0, 0));

    // a row on each rising edge, none while it stays true or when it falls
    rig.set("N", Value::Int(10));
    eventually("the first edge", 20, || firings(&status, "edge") == 1).await;
    assert_eq!(group_status(&status, "edge")["condition"], true);
    rig.set("N", Value::Int(11));
    tokio::time::sleep(Duration::from_millis(150)).await;
    rig.set("N", Value::Int(2));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(firings(&status, "edge"), 1);
    rig.set("N", Value::Int(12));
    eventually("the second edge", 20, || firings(&status, "edge") == 2).await;
    // the logger reads the store when it is told of a change: a step is awaited before the next one, as a poll is
    rig.set("N", Value::Int(0));
    eventually("the condition to fall", 20, || group_status(&status, "edge")["condition"] == false).await;

    // a window: nothing while it is closed, a row a period while it is open, nothing again once it closes
    assert_eq!(firings(&status, "gated"), 0);
    rig.set("N", Value::Int(200));
    eventually("the window to open", 20, || group_status(&status, "gated")["active"] == true).await;
    eventually("rows while it is open", 20, || firings(&status, "gated") >= 3).await;
    rig.set("N", Value::Int(0));
    eventually("the window to close", 20, || group_status(&status, "gated")["active"] == false).await;
    eventually("the edge condition to fall", 20, || group_status(&status, "edge")["condition"] == false).await;
    let stopped = firings(&status, "gated");
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(firings(&status, "gated"), stopped, "a closed window logs nothing");

    // while_true: one row at once, then one a period, until the condition falls
    rig.set("N", Value::Int(55));
    eventually("the row at the edge", 20, || firings(&status, "during") >= 1).await;
    eventually("rows each period", 20, || firings(&status, "during") >= 3).await;
    rig.set("N", Value::Int(0));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let stopped = firings(&status, "during");
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(firings(&status, "during"), stopped);

    let db = status.destination("db").unwrap().clone();
    eventually("the backlog to drain", 20, || db.queued() == 0).await;
    // 2 edges (10 and 12), then 200 and 55 each rose from 0 as well
    assert_eq!(column(&rig.database(), "SELECT COUNT(*) FROM edge")[0], 4);
    assert_eq!(firings(&status, "edge"), 4);
    assert_eq!(column(&rig.database(), "SELECT COUNT(*) FROM gated")[0] as u64, firings(&status, "gated"));
    assert_eq!(column(&rig.database(), "SELECT COUNT(*) FROM during")[0] as u64, firings(&status, "during"));
    task.stop(Duration::from_secs(5)).await;
}
