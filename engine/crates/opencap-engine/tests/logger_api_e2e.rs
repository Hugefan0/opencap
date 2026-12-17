//! The logger API (docs/spec/data-logger.md section 8) against a **real** `opencap-engine run` with simulator devices:
//! log groups are created through the API, a reload starts them, and the status and the backlog show a SQLite
//! destination that writes, a CSV destination that writes files and a destination that cannot be written to and whose
//! firings wait in the outbox. No server is needed (the PostgreSQL acceptance test is `logger_pg_e2e.rs`).

use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod common;
use common::Node;

fn project() -> Value {
    let tags = json!([
        // 1, 2, 3, ... one per read
        {"name": "N", "address": "COUNTER", "dtype": "int32"},
        {"name": "LEVEL", "address": "CONST(12.5)", "dtype": "float64"},
    ]);
    json!({"version": 2, "revision": 1, "name": "logger-api-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 200, "min_scan_ms": 200, "tags": tags}]}]})
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(45), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// The value of a tag now (the tag path as `Channel/Device/Tag`), once the engine serves one.
fn until_value(n: &Node, tag: &str) -> i64 {
    let (dev, name) = tag.rsplit_once('/').unwrap();
    let mut value = None;
    until("the counter to have a value", || {
        let (code, body) = n.http("GET", &format!("/api/v1/devices/{}/values", dev.replace('/', "%2F")), "vera", None);
        value = (code == 200).then(|| body[name]["value"].as_i64()).flatten();
        value.is_some()
    });
    value.unwrap()
}

fn get(n: &Node, path: &str) -> Value {
    let (code, body) = n.http("GET", path, "vera", None);
    assert_eq!(code, 200, "{path}: {body}");
    body
}

/// A change of the config with the revision it was made against.
fn change(n: &Node, method: &str, path: &str, revision: &str, body: Option<&Value>) -> (u16, Value) {
    n.try_http(method, path, Some("ada"), &[("If-Match", format!("\"{revision}\""))], body).expect("http")
}

fn destination(n: &Node, name: &str) -> Value {
    get(n, "/api/v1/logger/status")["destinations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == name)
        .cloned()
        .unwrap_or(Value::Null)
}

fn group(n: &Node, id: &str) -> Value {
    get(n, "/api/v1/logger/status")["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn groups_are_made_through_the_api_and_the_status_and_backlog_show_them_run() {
    let mut node = Node::prepare("logger-api", project(), false);
    let dir = node.dir.clone();
    let yaml = dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "logger:\n  outbox_dir: '{outbox}'\n  destinations:\n    db: {{type: sqlite, path: '{db}'}}\n    files: {{type: csv, directory: '{csv}'}}\n    broken: {{type: sqlite, path: '{nowhere}'}}\n",
        outbox = dir.join("outbox").display(),
        db = dir.join("log.sqlite").display(),
        csv = dir.join("csv").display(),
        // a file where its directory should be: the database can never be opened
        nowhere = dir.join("blocker/x.sqlite").display(),
    ));
    std::fs::write(dir.join("blocker"), "not a directory").unwrap();
    std::fs::write(&yaml, text).unwrap();
    node.start();

    // nothing is logged before a group exists; the destinations are open
    let s = get(&node, "/api/v1/logger/status");
    assert_eq!(s["running"], true, "{s}");
    assert_eq!(s["groups"], json!([]));
    let names: Vec<&str> = s["destinations"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["broken", "db", "files"]);
    let list = get(&node, "/api/v1/logger/destinations");
    let files = list["destinations"].as_array().unwrap().iter().find(|d| d["name"] == "files").unwrap();
    assert_eq!((files["type"].clone(), files["used_by"].clone()), (json!("csv"), json!([])));

    // three groups through the API, each against the revision the last one made
    let mut revision = get(&node, "/api/v1/logger/groups")["revision"].as_str().unwrap().to_string();
    let groups = [
        json!({"id": "counts", "name": "Counter", "select": {"include": ["Sim/S1/N"]},
               "trigger": {"kind": "interval", "every_ms": 250}, "destination": "db", "table": "counts"}),
        json!({"id": "levels", "select": {"include": ["Sim/S1/LEVEL"]}, "trigger": {"kind": "on_change"},
               "destination": "files", "table": "levels", "layout": "wide", "columns": {"Sim/S1/LEVEL": "level"}}),
        json!({"id": "lost", "select": {"include": ["Sim/S1/*"]}, "trigger": {"kind": "interval", "every_ms": 250},
               "destination": "broken", "table": "lost"}),
    ];
    for g in &groups {
        let (code, body) = change(&node, "POST", "/api/v1/logger/groups", &revision, Some(g));
        assert_eq!(code, 201, "{body}");
        revision = body["revision"].as_str().unwrap().to_string();
    }
    // a refused group changes nothing
    let bad = json!({"id": "bad", "select": {"include": ["*"]}, "trigger": {"kind": "on_change"},
                     "destination": "nowhere", "table": "t"});
    assert_eq!(change(&node, "POST", "/api/v1/logger/groups", &revision, Some(&bad)).0, 422);
    assert_eq!(get(&node, "/api/v1/logger/groups")["total"], 3);

    // the running logger is the one loaded before: a reload starts the groups
    assert_eq!(group(&node, "counts"), Value::Null);
    let (code, body) = node.http("POST", "/api/v1/reload", "ada", None);
    assert_eq!(code, 200, "{body}");

    until("the counter group to write", || group(&node, "counts")["rows"].as_u64().unwrap_or(0) >= 3);
    // a group's rows are counted when they are made; the destination opens its file and writes them a moment later
    until("the database destination to write", || destination(&node, "db")["written_rows"].as_u64().unwrap_or(0) >= 3);
    until("the CSV destination to write", || destination(&node, "files")["written_rows"].as_u64().unwrap_or(0) >= 1);
    until("the broken destination to queue", || destination(&node, "broken")["queued"].as_u64().unwrap_or(0) >= 6);

    // a group: where it writes, how many tags, how much it has made
    let counts = group(&node, "counts");
    assert_eq!((&counts["destination"], &counts["enabled"], &counts["tags"]), (&json!("db"), &json!(true), &json!(1)));
    assert!(counts["last_row"].is_string(), "{counts}");
    assert_eq!(counts["error"], Value::Null);

    // a destination: connected and written, or not connected, with the reason and a backlog
    let db = destination(&node, "db");
    assert_eq!((&db["type"], &db["connected"]), (&json!("sqlite"), &json!(true)), "{db}");
    assert!(db["written_rows"].as_u64().unwrap() >= 3, "{db}");
    let broken = destination(&node, "broken");
    assert_eq!(broken["connected"], false, "{broken}");
    assert!(broken["last_error"]["message"].is_string(), "{broken}");
    assert!(broken["oldest_age_s"].as_f64().is_some(), "{broken}");

    let backlog = get(&node, "/api/v1/logger/destinations/broken/backlog?limit=5");
    let items = backlog["items"].as_array().unwrap();
    assert_eq!(items.len(), 5, "{backlog}");
    assert!(items.iter().all(|i| i["group"] == "lost" && i["table"] == "lost" && i["rows"].as_u64() == Some(2)));
    let ids: Vec<i64> = items.iter().map(|i| i["id"].as_i64().unwrap()).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "oldest first: {ids:?}");
    assert!(items[0]["time"].is_string(), "{backlog}");
    assert_eq!(backlog["status"]["name"], "broken");
    // an empty backlog of a working destination, and a destination that does not exist
    assert_eq!(get(&node, "/api/v1/logger/destinations/files/backlog")["destination"], "files");
    assert_eq!(node.http("GET", "/api/v1/logger/destinations/nope/backlog", "vera", None).0, 404);

    // the CSV file is on disk with its header and a row
    let csv = std::fs::read_to_string(dir.join("csv/levels.csv")).unwrap();
    let mut lines = csv.lines();
    assert_eq!(lines.next(), Some("time,level"), "{csv}");
    assert!(lines.next().is_some_and(|l| l.ends_with(",12.5")), "{csv}");

    // the audit log has the three creations, in order, and verifies
    let actions: Vec<String> = node
        .audit_lines()
        .iter()
        .filter_map(|l| l["action"].as_str().map(str::to_string))
        .filter(|a| a.starts_with("logger."))
        .collect();
    assert_eq!(actions, ["logger.group.create"; 3]);
    assert!(node.audit_verify());

    // a group removed by the API stops at the next reload; what it queued stays for its destination
    let revision = get(&node, "/api/v1/logger/groups")["revision"].as_str().unwrap().to_string();
    let (code, body) = change(&node, "DELETE", "/api/v1/logger/groups/lost", &revision, None);
    assert_eq!(code, 200, "{body}");
    assert_eq!(node.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the group to be gone", || group(&node, "lost") == Value::Null);
    let queued = destination(&node, "broken")["queued"].as_u64().unwrap();
    assert!(queued >= 3, "the rows already queued are kept");
}

/// A condition trigger and a run window through the API and a reload, over a simulator counter that rises by one a read:
/// the edge of `N >= 3` is logged once, and a group whose window opens at `N >= 6` starts logging then and keeps on.
#[test]
fn a_condition_trigger_and_a_run_window_work_in_a_real_engine() {
    let mut node = Node::prepare("logger-conditions", project(), false);
    let dir = node.dir.clone();
    let yaml = dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!(
        "logger:\n  outbox_dir: '{}'\n  destinations:\n    db: {{type: sqlite, path: '{}'}}\n",
        dir.join("outbox").display(),
        dir.join("log.sqlite").display()
    ));
    std::fs::write(&yaml, text).unwrap();
    node.start();

    let mut revision = get(&node, "/api/v1/logger/groups")["revision"].as_str().unwrap().to_string();
    // The counter rises by one a read (200 ms) from the moment the node starts, and a condition that is already true when the
    // group is loaded has no edge to log. How far the counter is by then depends on how fast the machine makes the three
    // groups and reloads (a Windows runner was past `N >= 3` before the logger had the group, and the edge never came), so the
    // thresholds are 4 s and 8 s of counting ahead of where it is now, which is more than the changes take.
    let n_now = until_value(&node, "Sim/S1/N");
    let (edge_at, window_at) = (n_now + 20, n_now + 40);
    let groups = [
        json!({"id": "edge", "select": {"include": ["Sim/S1/LEVEL"]}, "destination": "db", "table": "edge",
               "trigger": {"kind": "condition", "when": {"tag": "Sim/S1/N", "op": ">=", "value": edge_at}}}),
        json!({"id": "late", "select": {"include": ["Sim/S1/N"]}, "destination": "db", "table": "late",
               "trigger": {"kind": "interval", "every_ms": 250},
               "run": {"start": {"tag": "Sim/S1/N", "op": ">=", "value": window_at}}}),
        // a condition on a tag that is not there: reported, and the others run
        json!({"id": "nowhere", "select": {"include": ["Sim/S1/N"]}, "destination": "db", "table": "nowhere",
               "trigger": {"kind": "condition", "when": {"tag": "Sim/S1/GONE", "op": "==", "value": 1}}}),
    ];
    for g in &groups {
        let (code, body) = change(&node, "POST", "/api/v1/logger/groups", &revision, Some(g));
        assert_eq!(code, 201, "{body}");
        revision = body["revision"].as_str().unwrap().to_string();
    }
    assert_eq!(node.http("POST", "/api/v1/reload", "ada", None).0, 200);

    // at least one: the exact count is asserted below, where a count of two says so (waiting for exactly one timed out for 45 s
    // on a slow Windows runner, with nothing to say what the count was)
    until("the edge to be logged", || group(&node, "edge")["firings"].as_u64().unwrap_or(0) >= 1);
    until("the window to open", || group(&node, "late")["active"] == json!(true));
    until("rows inside the window", || group(&node, "late")["firings"].as_u64().unwrap_or(0) >= 2);
    let edge = group(&node, "edge");
    assert_eq!((&edge["condition"], &edge["active"]), (&json!(true), &json!(null)), "{edge}");
    assert!(
        group(&node, "nowhere")["error"].as_str().is_some_and(|e| e.contains("Sim/S1/GONE")),
        "{}",
        group(&node, "nowhere")
    );
    // the counter keeps rising and stays above 3: no second edge
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(group(&node, "edge")["firings"], 1, "{}", group(&node, "edge"));
    until("the database to have the rows", || destination(&node, "db")["queued"].as_u64() == Some(0));
    let db = rusqlite::Connection::open(dir.join("log.sqlite")).unwrap();
    let count = |t: &str| db.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(count("edge"), 1);
    let late = count("late");
    assert!(late >= 2, "{late}");
    // nothing from the window before N reached 6: the first row of `late` is a 6 or more
    let first: f64 = db.query_row("SELECT value FROM late ORDER BY rowid LIMIT 1", [], |r| r.get(0)).unwrap();
    assert!(first >= 6.0, "{first}");
}
