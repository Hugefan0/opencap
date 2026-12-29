//! Reading a SQLite destination back (docs/spec/history-api.md): raw rows, buckets computed in SQL from data whose
//! answer is known, paging by cursor, and a writer that goes on while history is read.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use opentag_core::time::{Digits, Span, Timestamp};
use serde_json::{json, Value};

use opentag_datalogger::history::{self, Agg, Error, Query};
use opentag_datalogger::sink::sqlite::SqliteSink;
use opentag_datalogger::sink::{Entry, Sink};
use opentag_datalogger::{Cell, ColType, Column, Record};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("opentag-history-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn at(h: u8, m: u8, s: u8) -> Timestamp {
    Timestamp::utc(2026, 3, 1, h, m, s).unwrap()
}

fn stamp(t: Timestamp) -> String {
    t.rfc3339(Digits::Micros)
}

/// One narrow row: (time, tag, value, text, quality).
type Row = (Timestamp, &'static str, Option<f64>, Option<&'static str>, &'static str);

fn entry(id: i64, rows: &[Row]) -> Entry {
    let cell = |s: Option<String>| -> Cell { s };
    Entry {
        id,
        record: Record {
            group: "g".into(),
            table: "plant".into(),
            create: true,
            columns: vec![
                Column::new("time", ColType::Time),
                Column::new("tag", ColType::Text),
                Column::new("value", ColType::Float),
                Column::new("text", ColType::Text),
                Column::new("quality", ColType::Text),
            ],
            rows: rows
                .iter()
                .map(|(t, tag, v, text, q)| {
                    vec![
                        cell(Some(stamp(*t))),
                        cell(Some(tag.to_string())),
                        cell(v.map(|v| v.to_string())),
                        cell(text.map(str::to_string)),
                        cell(Some(q.to_string())),
                    ]
                })
                .collect(),
        },
    }
}

async fn fill(db: &Path, rows: &[Row]) {
    let mut s = SqliteSink::new(db.to_path_buf());
    let entries: Vec<Entry> =
        rows.iter().enumerate().map(|(i, r)| entry(i as i64 + 1, std::slice::from_ref(r))).collect();
    s.write("w", &entries).await.unwrap();
}

fn query(db: &Path, from: Timestamp, to: Timestamp) -> Query {
    Query {
        path: db.to_path_buf(),
        table: "plant".into(),
        columns: ["time", "tag", "value", "text", "quality"].map(String::from),
        tag: "P/D/LEVEL".into(),
        from,
        to,
        interval_s: None,
        aggs: vec![],
        limit: 1000,
        cursor: None,
        before: false,
        silent_s: None,
    }
}

/// LEVEL every 10 s from 10:00:00 to 10:01:50 with the value 1..=12, plus other tags and a few special rows.
fn data() -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for i in 0..12u32 {
        rows.push((
            at(10, 0, 0) + Span::from_secs(i64::from(i) * 10),
            "P/D/LEVEL",
            Some(f64::from(i + 1)),
            None,
            "good",
        ));
        rows.push((at(10, 0, 0) + Span::from_secs(i64::from(i) * 10), "P/D/OTHER", Some(1000.0), None, "good"));
    }
    rows
}

#[tokio::test]
async fn raw_rows_come_back_in_time_order_with_text_and_quality() {
    let d = Dir::new("raw");
    let db = d.0.join("h.sqlite");
    let mut rows = data();
    rows.push((at(10, 2, 0), "P/D/LEVEL", None, None, "bad_comm"));
    rows.push((at(10, 2, 10), "P/D/LEVEL", None, Some("running"), "good"));
    fill(&db, &rows).await;

    let all = history::read(&query(&db, at(10, 0, 0), at(10, 3, 0))).unwrap();
    let list = all["rows"].as_array().unwrap();
    assert_eq!(list.len(), 14);
    assert_eq!(all["next_cursor"], Value::Null);
    assert_eq!(list[0], json!({"time": "2026-03-01T10:00:00.000000Z", "value": 1.0, "text": null, "quality": "good"}));
    assert_eq!(
        list[12],
        json!({"time": "2026-03-01T10:02:00.000000Z", "value": null, "text": null, "quality": "bad_comm"})
    );
    assert_eq!(list[13]["text"], "running");

    // from is inclusive, to is exclusive
    let some = history::read(&query(&db, at(10, 0, 10), at(10, 0, 30))).unwrap();
    let values: Vec<f64> = some["rows"].as_array().unwrap().iter().map(|r| r["value"].as_f64().unwrap()).collect();
    assert_eq!(values, [2.0, 3.0]);
}

#[tokio::test]
async fn raw_rows_page_by_cursor_without_gaps_or_repeats() {
    let d = Dir::new("page");
    let db = d.0.join("h.sqlite");
    // five rows at one instant: the cursor must tell them apart
    let mut rows = data();
    for i in 0..5 {
        rows.push((at(10, 5, 0), "P/D/LEVEL", Some(100.0 + f64::from(i)), None, "good"));
    }
    fill(&db, &rows).await;

    let mut q = query(&db, at(10, 0, 0), at(10, 10, 0));
    q.limit = 4;
    let mut seen: Vec<f64> = Vec::new();
    let mut pages = 0;
    loop {
        let page = history::read(&q).unwrap();
        pages += 1;
        let list = page["rows"].as_array().unwrap();
        assert!(list.len() <= 4);
        seen.extend(list.iter().map(|r| r["value"].as_f64().unwrap()));
        match page["next_cursor"].as_str() {
            Some(c) => q.cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!(pages, 5);
    let want: Vec<f64> = (1..=12).map(f64::from).chain((100..105).map(f64::from)).collect();
    assert_eq!(seen, want);

    // a cursor that is not ours
    q.cursor = Some("nonsense".into());
    assert!(matches!(history::read(&q), Err(Error::BadCursor)));
}

#[tokio::test]
async fn buckets_are_computed_in_sql_and_the_numbers_are_exact() {
    let d = Dir::new("buckets");
    let db = d.0.join("h.sqlite");
    let mut rows = data();
    // a bucket whose rows are all bad, and one with a bad row among good ones
    rows.push((at(10, 3, 0), "P/D/LEVEL", None, None, "bad_comm"));
    rows.push((at(10, 4, 5), "P/D/LEVEL", Some(7.0), None, "good"));
    rows.push((at(10, 4, 20), "P/D/LEVEL", None, None, "stale"));
    rows.push((at(10, 4, 40), "P/D/LEVEL", Some(9.0), None, "good"));
    fill(&db, &rows).await;

    let mut q = query(&db, at(10, 0, 0), at(10, 5, 0));
    q.interval_s = Some(60);
    q.aggs = vec![Agg::Min, Agg::Max, Agg::Avg, Agg::First, Agg::Last, Agg::Count];
    let out = history::read(&q).unwrap();
    let b = out["buckets"].as_array().unwrap();
    // 10:00 holds 1..=6, 10:01 holds 7..=12, 10:03 only a bad row, 10:04 two good and one stale; 10:02 has no rows
    let starts: Vec<&str> = b.iter().map(|x| x["start"].as_str().unwrap()).collect();
    assert_eq!(
        starts,
        [
            "2026-03-01T10:00:00.000000Z",
            "2026-03-01T10:01:00.000000Z",
            "2026-03-01T10:03:00.000000Z",
            "2026-03-01T10:04:00.000000Z"
        ]
    );
    assert_eq!(
        b[0],
        json!({"start": "2026-03-01T10:00:00.000000Z", "min": 1.0, "max": 6.0, "avg": 3.5, "first": 1.0, "last": 6.0,
               "count": 6, "not_good": 0})
    );
    assert_eq!(
        b[1],
        json!({"start": "2026-03-01T10:01:00.000000Z", "min": 7.0, "max": 12.0, "avg": 9.5, "first": 7.0, "last": 12.0,
               "count": 6, "not_good": 0})
    );
    assert_eq!(
        b[2],
        json!({"start": "2026-03-01T10:03:00.000000Z", "min": null, "max": null, "avg": null, "first": null,
               "last": null, "count": 0, "not_good": 1})
    );
    assert_eq!(
        b[3],
        json!({"start": "2026-03-01T10:04:00.000000Z", "min": 7.0, "max": 9.0, "avg": 8.0, "first": 7.0, "last": 9.0,
               "count": 2, "not_good": 1})
    );
    assert_eq!(out["next_cursor"], Value::Null);

    // only the aggregates asked for, and an interval that does not divide the range: buckets align to the epoch
    q.aggs = vec![Agg::Max, Agg::Count];
    q.interval_s = Some(45);
    q.from = at(10, 0, 30);
    q.to = at(10, 2, 0);
    let out = history::read(&q).unwrap();
    let b = out["buckets"].as_array().unwrap();
    // buckets are aligned to the Unix epoch, so the first one starts at or before `from`
    let epoch = at(10, 0, 30).unix_secs();
    let first = epoch - epoch % 45;
    assert_eq!(b[0]["start"], stamp(Timestamp::from_unix(first, 0).unwrap()));
    assert!(b[0].get("min").is_none() && b[0].get("avg").is_none());
    let counted: i64 = b.iter().map(|x| x["count"].as_i64().unwrap()).sum();
    // LEVEL rows at 10:00:30 .. 10:01:50 : 9 of them
    assert_eq!(counted, 9);
}

#[tokio::test]
async fn a_bucket_says_with_which_quality_it_ended() {
    let d = Dir::new("ended");
    let db = d.0.join("h.sqlite");
    let mut rows = data();
    rows.push((at(10, 1, 55), "P/D/LEVEL", None, None, "bad_comm"));
    rows.push((at(10, 3, 0), "P/D/LEVEL", None, None, "stale"));
    rows.push((at(10, 3, 30), "P/D/LEVEL", Some(5.0), None, "good"));
    fill(&db, &rows).await;
    let mut q = query(&db, at(10, 0, 0), at(10, 5, 0));
    q.interval_s = Some(60);
    q.aggs = vec![Agg::Last, Agg::Quality];
    let out = history::read(&q).unwrap();
    let ended: Vec<_> = out["buckets"].as_array().unwrap().iter().map(|b| (&b["last"], &b["quality"])).collect();
    assert_eq!(
        ended,
        [(&json!(6.0), &json!("good")), (&json!(12.0), &json!("bad_comm")), (&json!(5.0), &json!("good"))]
    );
}

/// The logger writes a value that is not a finite number as an empty one of good quality.
#[tokio::test]
async fn a_bucket_whose_last_row_has_no_number_does_not_end_with_the_one_before() {
    let d = Dir::new("no-number");
    let db = d.0.join("h.sqlite");
    let mut rows = data();
    rows.push((at(10, 0, 55), "P/D/LEVEL", None, None, "good"));
    fill(&db, &rows).await;
    let mut q = query(&db, at(10, 0, 0), at(10, 2, 0));
    q.interval_s = Some(60);
    q.aggs = vec![Agg::Last, Agg::End, Agg::Quality];
    let out = history::read(&q).unwrap();
    let b = out["buckets"].as_array().unwrap();
    assert_eq!((&b[0]["last"], &b[0]["end"], &b[0]["quality"]), (&json!(6.0), &Value::Null, &json!("good")));
    assert_eq!((&b[1]["last"], &b[1]["end"], &b[1]["quality"]), (&json!(12.0), &json!(12.0), &json!("good")));
    q.aggs = vec![Agg::End];
    assert_eq!(history::read(&q).unwrap()["buckets"][1], json!({"start": b[1]["start"], "end": 12.0, "not_good": 0}));
}

#[tokio::test]
async fn the_last_row_before_the_range_is_there_when_it_is_asked_for() {
    let d = Dir::new("before");
    let db = d.0.join("h.sqlite");
    let mut q = query(&db, at(10, 1, 5), at(10, 1, 15));
    q.before = true;
    assert_eq!(history::read(&q).unwrap()["before"], Value::Null, "nothing is logged yet");
    let mut rows = data();
    rows.push((at(10, 1, 4), "P/D/OTHER", Some(1.0), None, "good"));
    fill(&db, &rows).await;

    let held = json!({"time": "2026-03-01T10:01:00.000000Z", "value": 7.0, "text": null, "quality": "good"});
    let page = history::read(&q).unwrap();
    assert_eq!((&page["before"], &page["rows"][0]["value"]), (&held, &json!(8.0)));
    q.interval_s = Some(5);
    q.aggs = vec![Agg::Last];
    assert_eq!(history::read(&q).unwrap()["before"], held, "with buckets too");
    // the range begins with the first row
    q.from = at(10, 0, 0);
    assert_eq!(history::read(&q).unwrap()["before"], Value::Null);
    q.before = false;
    assert!(history::read(&q).unwrap().get("before").is_none());
}

#[tokio::test]
async fn bucket_pages_cover_a_bounded_stretch_and_follow_next_cursor() {
    let d = Dir::new("bucket-pages");
    let db = d.0.join("h.sqlite");
    fill(&db, &data()).await;

    let mut q = query(&db, at(10, 0, 0), at(10, 2, 0));
    q.interval_s = Some(10);
    q.aggs = vec![Agg::Count, Agg::First];
    q.limit = 5;
    let mut firsts: Vec<f64> = Vec::new();
    let mut pages = 0;
    loop {
        let page = history::read(&q).unwrap();
        pages += 1;
        let b = page["buckets"].as_array().unwrap();
        assert!(b.len() <= 5);
        firsts.extend(b.iter().map(|x| x["first"].as_f64().unwrap()));
        match page["next_cursor"].as_str() {
            Some(c) => q.cursor = Some(c.to_string()),
            None => break,
        }
    }
    // 12 buckets of 10 s at 5 a page: 3 pages (5, 5, 2)
    assert_eq!(pages, 3);
    assert_eq!(firsts, (1..=12).map(f64::from).collect::<Vec<_>>());
    q.cursor = Some("b1~x".into());
    assert!(matches!(history::read(&q), Err(Error::BadCursor)));
}

#[tokio::test]
async fn a_file_or_table_that_does_not_exist_yet_is_an_empty_answer() {
    let d = Dir::new("empty");
    let q = query(&d.0.join("none.sqlite"), at(10, 0, 0), at(11, 0, 0));
    assert_eq!(history::read(&q).unwrap()["rows"], json!([]));
    // a file with another table
    let db = d.0.join("other.sqlite");
    rusqlite::Connection::open(&db).unwrap().execute_batch("CREATE TABLE x (a)").unwrap();
    assert_eq!(history::read(&query(&db, at(10, 0, 0), at(11, 0, 0))).unwrap()["rows"], json!([]));
    let mut b = query(&db, at(10, 0, 0), at(11, 0, 0));
    b.interval_s = Some(60);
    assert_eq!(history::read(&b).unwrap()["buckets"], json!([]));
}

/// The logger goes on writing while a reader reads over and over: every write succeeds, none waits for a reader, and the
/// reader sees the rows that were committed so far.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logging_continues_while_history_is_read() {
    let d = Dir::new("concurrent");
    let db = d.0.join("h.sqlite");
    // a table with some history already, so the first reads have something to scan
    let base: Vec<Row> =
        (0..2000).map(|i| (at(0, 0, 0) + Span::from_secs(i), "P/D/LEVEL", Some(i as f64), None, "good")).collect();
    fill(&db, &base).await;

    // a reader that does not come to its end: whoever waited for readers would never get to write
    let mut reader = rusqlite::Connection::open(&db).unwrap();
    let reading = reader.transaction().unwrap();
    let seen = || reading.query_row("SELECT count(*) FROM plant", [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(seen(), 2000);

    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let readers: Vec<_> = (0..3)
        .map(|n| {
            let (stop, reads, db) = (stop.clone(), reads.clone(), db.clone());
            std::thread::spawn(move || {
                let mut last_count = 0;
                while !stop.load(Ordering::Relaxed) {
                    let mut q = query(&db, at(0, 0, 0), at(23, 0, 0));
                    if n == 0 {
                        q.interval_s = Some(60);
                        q.aggs = vec![Agg::Count];
                        let out = history::read(&q).unwrap();
                        let c: i64 =
                            out["buckets"].as_array().unwrap().iter().map(|b| b["count"].as_i64().unwrap()).sum();
                        assert!(c >= last_count, "rows do not disappear");
                        last_count = c;
                    } else {
                        q.limit = 5000;
                        history::read(&q).unwrap();
                    }
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();

    // for two seconds, and longer where the disk takes long for each commit
    let mut sink = SqliteSink::new(db.clone());
    let started = Instant::now();
    let mut written = 0;
    while started.elapsed() < Duration::from_secs(2) || written < 20 || reads.load(Ordering::Relaxed) < 3 {
        assert!(started.elapsed() < Duration::from_secs(120), "{written} rows, {reads:?} reads");
        let id = 10_000 + written;
        let t = at(12, 0, 0) + Span::from_millis(id);
        let e = entry(id, &[(t, "P/D/LEVEL", Some(1.0), None, "good")]);
        sink.write("w2", &[e]).await.expect("a write is never refused because of a reader");
        written += 1;
    }
    assert_eq!(seen(), 2000, "this one still reads what was there when it began");
    stop.store(true, Ordering::Relaxed);
    readers.into_iter().for_each(|h| h.join().unwrap());
    let total = history::read(&{
        let mut q = query(&db, at(0, 0, 0), at(23, 0, 0));
        q.limit = 10_000;
        q
    })
    .unwrap();
    assert_eq!(total["rows"].as_array().unwrap().len() as i64, 2000 + written);
}

/// The heartbeat of an on-change group is one of the group: a tag that stays as it is has no row while others have some.
#[tokio::test]
async fn a_stretch_is_silent_when_no_tag_of_the_table_has_a_row() {
    let d = Dir::new("silent");
    let db = d.0.join("h.sqlite");
    let mut rows = data(); // every 10 s from 10:00:00 to 10:01:50
    rows.retain(|r| r.1 != "P/D/LEVEL" || r.0 <= at(10, 0, 20));
    rows.push((at(10, 10, 0), "P/D/OTHER", Some(1.0), None, "good"));
    rows.push((at(10, 10, 30), "P/D/OTHER", Some(2.0), None, "good"));
    fill(&db, &rows).await;
    let mut q = query(&db, at(10, 0, 30), at(10, 20, 0));
    q.silent_s = Some(40);
    let stretch = |from: Timestamp, to: Option<Timestamp>| json!({"from": stamp(from), "to": to.map(stamp)});
    let (stop, end) = (stretch(at(10, 1, 50), Some(at(10, 10, 0))), stretch(at(10, 10, 30), None));
    let out = history::read(&q).unwrap();
    assert_eq!((&out["rows"], &out["silent"]), (&json!([]), &json!([stop, end])));
    // what began before the range counts from its last row there; what is no longer than was asked is none
    q.from = at(10, 5, 0);
    assert_eq!(history::read(&q).unwrap()["silent"], json!([stop, end]));
    q.to = at(10, 11, 0);
    assert_eq!(history::read(&q).unwrap()["silent"], json!([stop]));
    q.silent_s = Some(490);
    assert_eq!(history::read(&q).unwrap()["silent"], json!([]));
    // buckets too, and nothing was silent before anything was logged
    q = Query { interval_s: Some(60), silent_s: Some(40), ..query(&db, at(9, 0, 0), at(10, 2, 0)) };
    assert_eq!(history::read(&q).unwrap()["silent"], json!([]));
    q.table = "none".into();
    assert_eq!(history::read(&q).unwrap()["silent"], json!([]));
    q.silent_s = None;
    assert_eq!(history::read(&q).unwrap().get("silent"), None);
}

/// The table has no index on the tag: among 200 000 rows of others the last one of the tag is not looked for any further.
#[tokio::test]
async fn an_answer_says_when_the_last_row_before_the_range_was_not_found_for_the_number_of_the_others() {
    let d = Dir::new("look-back");
    let db = d.0.join("h.sqlite");
    fill(&db, &data()[..2]).await; // LEVEL and OTHER at 10:00:00
    let write = |count: u32| {
        let rows = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1) \
                    INSERT INTO plant (time, tag, value, quality) \
                    SELECT strftime('%Y-%m-%dT%H:%M:%S.000000Z', '2026-03-01 11:00:00', '+' || (i / 100) || ' seconds'), \
                           'P/D/OTHER', 1.0, 'good' FROM n";
        rusqlite::Connection::open(&db).unwrap().execute(rows, [count]).unwrap();
    };
    let mut q = query(&db, at(20, 0, 0), at(21, 0, 0));
    q.before = true;
    write(199_998);
    let found = history::read(&q).unwrap();
    assert_eq!((&found["before"]["value"], &found["before_looked_to"]), (&json!(1.0), &Value::Null));
    write(1);
    let given_up = history::read(&q).unwrap();
    assert_eq!((&given_up["before"], &given_up["before_looked_to"]), (&Value::Null, &json!(stamp(at(10, 0, 0)))));
    // a tag that has no row at all in a small table: that is known
    q = Query { from: at(9, 0, 0), before: true, ..query(&db, at(9, 0, 0), at(9, 30, 0)) };
    let none = history::read(&q).unwrap();
    assert_eq!((&none["before"], &none["before_looked_to"]), (&Value::Null, &Value::Null));
}
