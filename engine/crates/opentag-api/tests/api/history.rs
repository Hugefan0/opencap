//! `GET /api/v1/history` (docs/spec/history-api.md) over HTTP: which group is read, the checks that make every answer
//! bounded, raw rows, buckets with known data, paging, and the roles. The engine is faked, but the reads go through the
//! real SQLite reader of `opentag-datalogger`.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use opentag_api::{EngineView, HistoryFailure, HistoryRequest};
use opentag_datalogger::history::{self, Agg, Error, Query};
use serde_json::{json, Value};

use crate::client::{detail, put_document, Api, Dir, ADMIN, OPERATOR, VIEWER};
use crate::engine::Engine;

struct Reader;

impl EngineView for Reader {
    fn logger_history(&self, r: &HistoryRequest) -> Result<Value, HistoryFailure> {
        let q = Query {
            path: r.path.clone().into(),
            table: r.table.clone(),
            columns: r.columns.clone(),
            tag: r.tag.clone(),
            from: r.from,
            to: r.to,
            interval_s: r.interval_s,
            aggs: r.aggs.iter().filter_map(|a| Agg::parse(a)).collect(),
            limit: r.limit,
            cursor: r.cursor.clone(),
            before: r.before,
            silent_s: r.silent_s,
        };
        history::read(&q).map_err(|e| match e {
            Error::BadCursor => HistoryFailure::BadCursor,
            Error::Unavailable(m) => HistoryFailure::Unavailable(m),
            Error::Timeout => HistoryFailure::Timeout,
        })
    }
}

fn project() -> Value {
    let group = |id: &str, include: Value, dest: &str, table: &str| {
        json!({"id": id, "select": {"include": include}, "trigger": {"kind": "interval", "every_ms": 1000},
               "destination": dest, "table": table})
    };
    json!({"version": 2, "revision": 1, "channels": [{"name": "Plant A", "devices": [
    {"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1", "port": 1,
     "tags": [{"name": "LEVEL", "address": "1", "dtype": "float32"}, {"name": "FLOW", "address": "2", "dtype": "float32"},
              {"name": "TEMP", "address": "3", "dtype": "float32"}, {"name": "PRESS", "address": "4", "dtype": "float32"}]}]}],
    "log_groups": [
        {"id": "tanks", "select": {"include": ["Plant A/PLC1/LEVEL", "Plant A/PLC1/FLOW"]},
         "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "lite", "table": "plant", "retain_days": 30},
        group("flow-copy", json!(["Plant A/PLC1/FLOW"]), "lite2", "flowcopy"),
        {"id": "wide", "select": {"include": ["Plant A/PLC1/TEMP"]}, "layout": "wide",
         "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "lite", "table": "wide_t"},
        group("pg", json!(["Plant A/PLC1/PRESS"]), "historian", "press"),
        {"id": "off", "enabled": false, "select": {"include": ["Plant A/PLC1/TEMP"]},
         "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "lite", "table": "plant"},
    ]})
}

fn node(d: &Path) -> String {
    format!(
        "instance: t
logger:
  destinations:
    lite: {{type: sqlite, path: '{}'}}
    lite2: {{type: sqlite, path: '{}'}}
    historian: {{type: postgres, host: 192.0.2.20, database: plant, user_env: PG_USER, password_env: PG_PASSWORD}}
",
        d.join("h.sqlite").display(),
        d.join("h2.sqlite").display()
    )
}

const TAG: &str = "Plant%20A%2FPLC1%2FLEVEL";

/// The project, with a file that has LEVEL = 1..=12 every 10 s from 10:00:00 (2026-03-01), and FLOW = 100 + n at the same
/// times.
fn logged() -> Dir {
    let d = Dir::with_project(&project(), "");
    put_document(&d, "node.yaml", node(&d));
    let db = rusqlite::Connection::open(d.join("h.sqlite")).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; CREATE TABLE plant (time TEXT, tag TEXT, value REAL, text TEXT, quality TEXT);
         CREATE INDEX ix_plant_time ON plant (time)",
    )
    .unwrap();
    for i in 0..12 {
        let t = format!("2026-03-01T10:{:02}:{:02}.000000Z", i / 6, (i % 6) * 10);
        for (tag, v) in [("Plant A/PLC1/LEVEL", f64::from(i + 1)), ("Plant A/PLC1/FLOW", 101.0 + f64::from(i))] {
            db.execute("INSERT INTO plant VALUES (?, ?, ?, NULL, 'good')", rusqlite::params![t, tag, v]).unwrap();
        }
    }
    db.execute(
        "INSERT INTO plant VALUES ('2026-03-01T10:02:00.000000Z', 'Plant A/PLC1/LEVEL', NULL, 'on', 'good')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO plant VALUES ('2026-03-01T10:02:10.000000Z', 'Plant A/PLC1/LEVEL', NULL, NULL, 'bad_comm')",
        [],
    )
    .unwrap();
    d
}

fn setup() -> (Dir, Api) {
    let d = logged();
    let a = Api::of(Arc::new(Reader), &d);
    (d, a)
}

fn range(extra: &str) -> String {
    format!("/api/v1/history?tag={TAG}&from=2026-03-01T10:00:00Z&to=2026-03-01T11:00:00Z{extra}")
}

/// `path` is refused with this status and a text that says `needle`.
async fn refused(a: &Api, path: &str, status: u16, needle: &str) {
    let refusal = a.get(path).by(VIEWER).await.expect(status);
    assert!(detail(&refusal).contains(needle), "{path}: {refusal} does not say {needle:?}");
}

/// Every item of `list`, over all pages of 5, and the number of pages.
async fn all_pages(a: &Api, query: &str, list: &str) -> (Vec<Value>, usize) {
    let (mut items, mut pages, mut cursor) = (Vec::new(), 0, String::new());
    loop {
        let page = a.read(&range(&format!("{query}&limit=5{cursor}"))).await;
        let part = page[list].as_array().unwrap();
        assert!(part.len() <= 5);
        items.extend(part.iter().cloned());
        pages += 1;
        match page["next_cursor"].as_str() {
            Some(next) => cursor = format!("&cursor={}", next.replace('~', "%7E")),
            None => return (items, pages),
        }
    }
}

#[tokio::test]
async fn every_role_reads_and_nobody_else_does() {
    let (_d, a) = setup();
    a.get(&range("")).await.expect(401);
    a.get(&range("")).in_session("gone").await.expect(401);
    for who in [VIEWER, OPERATOR, ADMIN] {
        a.get(&range("")).by(who).await.expect(200);
    }
}

#[tokio::test]
async fn raw_rows_carry_value_text_and_quality_and_say_where_they_came_from() {
    let (_d, a) = setup();
    let b = a.read(&range("")).await;
    assert_eq!((&b["logger"], &b["table"], &b["retain_days"]), (&json!("tanks"), &json!("plant"), &json!(30)));
    assert_eq!(b["tag"], "Plant A/PLC1/LEVEL");
    let rows = b["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 14);
    assert_eq!(rows[0], json!({"time": "2026-03-01T10:00:00.000000Z", "value": 1.0, "text": null, "quality": "good"}));
    assert_eq!(
        rows[12],
        json!({"time": "2026-03-01T10:02:00.000000Z", "value": null, "text": "on", "quality": "good"})
    );
    assert_eq!(rows[13]["quality"], "bad_comm");
    assert_eq!(b["next_cursor"], Value::Null);
    assert_eq!(b["limit"], 1000);
    // the same tag in a range with no rows, and another tag that the group logs
    let none = a.read(&format!("/api/v1/history?tag={TAG}&from=2025-01-01T00:00:00Z&to=2025-01-02T00:00:00Z")).await;
    assert_eq!(none["rows"], json!([]));
    let flow = a.read(&range("&logger=tanks").replace("LEVEL", "FLOW")).await;
    assert_eq!(flow["rows"].as_array().unwrap().len(), 12);
    // an offset in the time is converted: 12:00+02:00 is 10:00Z
    let off = format!("/api/v1/history?tag={TAG}&from=2026-03-01T12:00:10%2B02:00&to=2026-03-01T12:00:30%2B02:00");
    let off = a.read(&off).await;
    let v: Vec<f64> = off["rows"].as_array().unwrap().iter().map(|r| r["value"].as_f64().unwrap()).collect();
    assert_eq!(v, [2.0, 3.0]);
}

#[tokio::test]
async fn raw_rows_page_with_a_cursor() {
    let (_d, a) = setup();
    let (rows, pages) = all_pages(&a, "", "rows").await;
    assert_eq!((rows.len(), pages), (14, 3));
    assert_eq!(json!(rows), a.read(&range("")).await["rows"], "each row once, in order");
}

#[tokio::test]
async fn buckets_have_the_numbers_of_their_rows() {
    let (_d, a) = setup();
    let b = a.read(&range("&interval=1m&agg=min,max,avg,first,last,count")).await;
    assert_eq!((&b["interval_s"], &b["agg"]), (&json!(60), &json!(["min", "max", "avg", "first", "last", "count"])));
    let list = b["buckets"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(
        list[0],
        json!({"start": "2026-03-01T10:00:00.000000Z", "min": 1.0, "max": 6.0, "avg": 3.5, "first": 1.0, "last": 6.0,
               "count": 6, "not_good": 0})
    );
    assert_eq!(list[1]["avg"], 9.5);
    // 10:02 has a text row and a bad row: no numbers, one not good
    assert_eq!(list[2]["count"], 0);
    assert_eq!(list[2]["min"], Value::Null);
    assert_eq!(list[2]["not_good"], 1);
    // the default aggregates, and 30 s buckets: 10:00:00 holds 1, 2, 3 and so on
    let d30 = a.read(&range("&interval=30s")).await;
    let first = &d30["buckets"][0];
    assert_eq!(
        (&first["min"], &first["max"], &first["avg"], &first["count"]),
        (&json!(1.0), &json!(3.0), &json!(2.0), &json!(3))
    );
    assert!(first.get("first").is_none());
    // a day long bucket holds all of it
    let day = a.read(&range("&interval=1d&agg=count,avg")).await;
    assert_eq!(day["buckets"].as_array().unwrap().len(), 1);
    assert_eq!(day["buckets"][0]["count"], 12);
    assert_eq!(day["buckets"][0]["avg"], 6.5);
    assert_eq!(day["buckets"][0]["start"], "2026-03-01T00:00:00.000000Z");
}

#[tokio::test]
async fn bucket_pages_follow_next_cursor() {
    let (_d, a) = setup();
    let (buckets, _) = all_pages(&a, "&interval=10s&agg=count", "buckets").await;
    // 14 rows at 10 s steps: 14 buckets, the last two without numbers; the range ends an hour later
    assert_eq!(buckets.len(), 14);
    assert_eq!(buckets[0]["start"], "2026-03-01T10:00:00.000000Z");
    assert_eq!(buckets[13]["start"], "2026-03-01T10:02:10.000000Z");
}

#[tokio::test]
async fn unbounded_or_malformed_requests_are_a_400_that_says_what_to_change() {
    let (_d, a) = setup();
    let base = format!("/api/v1/history?tag={TAG}");
    let (f, t) = ("from=2026-03-01T10:00:00Z", "to=2026-03-01T11:00:00Z");
    for (path, needle) in [
        (format!("/api/v1/history?{f}&{t}"), "tag is required"),
        (format!("{base}&{t}"), "from is required"),
        (format!("{base}&{f}"), "to is required"),
        (format!("{base}&from=yesterday&{t}"), "not an RFC 3339 time"),
        (format!("{base}&{t}&to=2026-03-01T09:00:00Z"), "from is required"),
        (format!("{base}&from=2026-03-01T11:00:00Z&to=2026-03-01T10:00:00Z"), "earlier than to"),
        (format!("{base}&from=2026-03-01T10:00:00Z&to=2026-03-01T10:00:00Z"), "earlier than to"),
        (format!("{base}&from=2024-01-01T00:00:00Z&to=2026-01-01T00:00:00Z"), "at most 366 days"),
        (range("&interval=0s"), "not a duration"),
        (range("&interval=1500ms"), "not a duration"),
        (range("&interval=abc"), "not a duration"),
        (range("&interval=5"), "not a duration"),
        (range("&interval=400d"), "at most 366d"),
        (range("&agg=min"), "give interval too"),
        (range("&silent=soon"), "silent: \"soon\" is not a duration"),
        (format!("{base}&from=2026-01-01T00:00:00Z&to=2026-01-31T00:00:00Z&silent=8m"), "at most 5000 stretches"),
        (range("&interval=1m&agg=median"), "not one of"),
        (range("&limit=0"), "between 1 and 10000"),
        (range("&limit=10001"), "between 1 and 10000"),
        (range("&limit=x"), "between 1 and 10000"),
        (range("&interval=1m&limit=5001"), "between 1 and 5000"),
        (range("&cursor=nonsense"), "cursor"),
        (range("&interval=1m&cursor=nonsense"), "cursor"),
        // 100 000 buckets are allowed, more are not: a year at 1 s, and 100 800 s at 1 s
        (format!("{base}&from=2026-01-01T00:00:00Z&to=2026-12-01T00:00:00Z&interval=1s"), "buckets"),
        (format!("{base}&from=2026-01-01T00:00:00Z&to=2026-01-02T04:00:00Z&interval=1s"), "use a longer interval"),
    ] {
        refused(&a, &path, 400, needle).await;
    }
    a.read(&format!("{base}&from=2026-01-01T00:00:00Z&to=2026-01-02T03:00:00Z&interval=1s&limit=5000")).await;
}

#[tokio::test]
async fn the_group_is_found_or_named_and_only_sqlite_narrow_groups_can_be_read() {
    let (_d, a) = setup();
    // FLOW is logged by two SQLite groups: name one
    let flow = range("").replace("LEVEL", "FLOW");
    refused(&a, &flow, 400, "logger=<id>").await;
    assert_eq!(a.read(&format!("{flow}&logger=tanks")).await["rows"].as_array().unwrap().len(), 12);
    // the other group has its own file, with no table yet: an empty answer, not an error
    let other = a.read(&format!("{flow}&logger=flow-copy")).await;
    assert_eq!((&other["rows"], &other["table"]), (&json!([]), &json!("flowcopy")));
    // TEMP: a wide group and a disabled group; PRESS: a PostgreSQL group; a tag no group selects
    let temp = range("").replace("LEVEL", "TEMP");
    refused(&a, &temp, 404, "selects").await;
    refused(&a, &format!("{temp}&logger=wide"), 400, "wide layout").await;
    let press = range("").replace("LEVEL", "PRESS");
    refused(&a, &press, 404, "selects").await;
    refused(&a, &format!("{press}&logger=pg"), 400, "only SQLite").await;
    refused(&a, &range("&logger=nope"), 404, "no log group").await;
    // a named group is read even when disabled (its rows are still there)
    assert_eq!(a.read(&format!("{temp}&logger=off")).await["rows"], json!([]));
}

#[tokio::test]
async fn a_group_that_selects_by_device_or_by_group_of_tags_is_found() {
    let mut project = project();
    let tags = project["channels"][0]["devices"][0]["tags"].as_array_mut().unwrap();
    tags.push(json!({"name": "Pump.Speed", "address": "5", "dtype": "float32"}));
    project["log_groups"] = json!([
        {"id": "pumps", "select": {"include": ["group:Plant A/*/Pump"]}, "table": "plant",
         "trigger": {"kind": "on_change"}, "destination": "lite"},
        {"id": "plc", "select": {"include": ["device:Plant A/PLC1"], "exclude": ["**/Pump.*"]}, "table": "plant",
         "trigger": {"kind": "on_change"}, "destination": "lite"},
    ]);
    let d = logged();
    put_document(&d, "project.json", project.to_string());
    let a = Api::of(Arc::new(Reader), &d);
    assert_eq!(a.read(&range("").replace("LEVEL", "Pump.Speed")).await["logger"], "pumps");
    let level = a.read(&range("&before=true&interval=1m&agg=last,quality")).await;
    assert_eq!((&level["logger"], &level["before"]), (&json!("plc"), &Value::Null));
    let ended: Vec<&Value> = level["buckets"].as_array().unwrap().iter().map(|b| &b["quality"]).collect();
    assert_eq!(ended, ["good", "good", "bad_comm"]);
}

#[tokio::test]
async fn the_stretches_without_a_row_of_any_tag_are_there_when_they_are_asked_for() {
    let (_d, a) = setup();
    // the last row of the file is one of 10:02:10
    let silent = a.read(&range("&silent=5m")).await["silent"].clone();
    assert_eq!(silent, json!([{"from": "2026-03-01T10:02:10.000000Z", "to": null}]));
    assert_eq!(a.read(&range("")).await.get("silent"), None);
}

#[tokio::test]
async fn the_tags_that_can_be_read_back_are_listed_with_what_their_groups_do() {
    let (_d, a) = setup();
    a.get("/api/v1/history/tags").await.expect(401);
    for token in [VIEWER, OPERATOR, ADMIN] {
        a.get("/api/v1/history/tags").by(token).await.expect(200);
    }
    let list = a.read("/api/v1/history/tags").await;
    // TEMP only by the group that is switched off (its rows are still there), PRESS by none that can be read
    let tags: Vec<_> = list["tags"].as_array().unwrap().iter().map(|t| (&t["tag"], &t["groups"])).collect();
    assert_eq!(
        tags,
        [
            (&json!("Plant A/PLC1/LEVEL"), &json!(["tanks"])),
            (&json!("Plant A/PLC1/FLOW"), &json!(["tanks", "flow-copy"])),
            (&json!("Plant A/PLC1/TEMP"), &json!(["off"])),
        ]
    );
    assert_eq!(list["tags"][0]["enabled"], true);
    let groups = list["groups"].as_array().unwrap();
    assert_eq!(
        groups[0],
        json!({"id": "tanks", "name": null, "enabled": true, "retain_days": 30, "writes": "interval", "every_ms": 1000,
               "heartbeat_ms": null, "deadband": null, "run_window": false, "quality": "any"})
    );
    let enabled: Vec<_> = groups.iter().map(|g| (g["id"].as_str().unwrap(), g["enabled"] == true)).collect();
    assert_eq!(enabled, [("tanks", true), ("flow-copy", true), ("off", false)]);
    assert!(list["now"].as_str().unwrap() > "2026-01-01T00:00:00.000000Z");
}

#[tokio::test]
async fn the_list_of_the_tags_is_searched_and_paged_as_the_others() {
    let (_d, a) = setup();
    let paths = |list: &Value| -> Vec<String> {
        list["tags"].as_array().unwrap().iter().map(|t| t["tag"].as_str().unwrap()[13..].to_string()).collect()
    };
    let list = a.read("/api/v1/history/tags?limit=1&offset=1").await;
    assert_eq!(
        (paths(&list), &list["total"], &list["limit"], &list["offset"]),
        (vec!["FLOW".into()], &json!(3), &json!(1), &json!(1))
    );
    let found = a.read("/api/v1/history/tags?q=plc1/l").await;
    assert_eq!((paths(&found), &found["total"], &found["limit"]), (vec!["LEVEL".into()], &json!(1), &json!(1000)));
    // also those that nothing writes, and one tag by its path
    let all = a.read("/api/v1/history/tags?all=true").await;
    assert_eq!(paths(&all), ["LEVEL", "FLOW", "TEMP", "PRESS"]);
    let one = a.read(&format!("/api/v1/history/tags?all=true&tag={}", TAG.replace("LEVEL", "PRESS"))).await;
    assert_eq!((paths(&one), &one["tags"][0]["groups"]), (vec!["PRESS".into()], &json!([])));
    for wrong in ["limit=0", "limit=10001", "limit=x", "offset=-1"] {
        a.get(&format!("/api/v1/history/tags?{wrong}")).by(VIEWER).await.expect(422);
    }
}

#[tokio::test]
async fn an_engine_without_history_says_so() {
    let d = logged();
    let a = Api::of(Arc::new(Engine::default()), &d);
    a.get(&range("")).by(VIEWER).await.expect(503);
}

/// Counts how many reads run at once.
#[derive(Default)]
struct Slow {
    running: AtomicUsize,
    most: AtomicUsize,
}

impl EngineView for Slow {
    fn logger_history(&self, _: &HistoryRequest) -> Result<Value, HistoryFailure> {
        let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(running, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(30));
        self.running.fetch_sub(1, Ordering::SeqCst);
        Ok(json!({"rows": [], "next_cursor": null}))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_more_than_half_the_cores_read_the_history_at_once() {
    let slow = Arc::new(Slow::default());
    let d = logged();
    let a = Arc::new(Api::of(slow.clone(), &d));
    a.session(VIEWER).await; // one for all of them
    let reads: Vec<_> = (0..24)
        .map(|n| {
            let a = a.clone();
            tokio::spawn(async move { a.read(&range(&format!("&limit={}", n + 1))).await })
        })
        .collect();
    for read in reads {
        read.await.unwrap();
    }
    let half = (std::thread::available_parallelism().unwrap().get() / 2).max(1);
    let most = slow.most.load(Ordering::SeqCst);
    assert!((1..=half).contains(&most), "{most} at once, on {} cores", 2 * half);
}
