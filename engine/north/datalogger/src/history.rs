//! Reading logged values back from a SQLite destination (`docs/spec/history-api.md`, D-690 to D-695).
//!
//! The reader opens its **own read-only connection** for every call. The writer keeps the file in WAL mode, so a reader
//! never blocks it and the writer never blocks a reader: a read sees the file as it was when its statement began. Nothing
//! here writes, creates or alters anything. A statement that runs longer than [`READ_TIMEOUT`] is interrupted, so a
//! read never holds a snapshot (which would keep the WAL from being checkpointed) for long.
//!
//! Only the narrow layout is read: one row per tag and firing with `time`, `tag`, `value`, `text` and `quality`.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use opentag_core::time::{Digits, Span, Timestamp};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::{json, Value};

use crate::sink::{quoted, quoted_table};

/// The longest one statement may run.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// How many rows (of all tags) before the range are looked at for the last one of the tag.
const LOOK_BACK_ROWS: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agg {
    Min,
    Max,
    Avg,
    First,
    Last,
    Count,
    /// The value of the last row, null when that row has none.
    End,
    /// The quality of the last row, whether it has a value or not: with `End` what holds after the bucket.
    Quality,
}

impl Agg {
    pub fn parse(name: &str) -> Option<Agg> {
        Some(match name {
            "min" => Agg::Min,
            "max" => Agg::Max,
            "avg" => Agg::Avg,
            "first" => Agg::First,
            "last" => Agg::Last,
            "count" => Agg::Count,
            "end" => Agg::End,
            "quality" => Agg::Quality,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Agg::Min => "min",
            Agg::Max => "max",
            Agg::Avg => "avg",
            Agg::First => "first",
            Agg::Last => "last",
            Agg::Count => "count",
            Agg::End => "end",
            Agg::Quality => "quality",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Query {
    pub path: PathBuf,
    /// The group's table (SQLite has no schemas).
    pub table: String,
    /// The group's column names: time, tag, value, text, quality.
    pub columns: [String; 5],
    pub tag: String,
    /// The range `from <= time < to`, both as the logger writes times (UTC, microseconds, `Z`).
    pub from: Timestamp,
    pub to: Timestamp,
    /// Some: downsample into buckets of this many whole seconds, aligned to the Unix epoch.
    pub interval_s: Option<i64>,
    pub aggs: Vec<Agg>,
    pub limit: usize,
    pub cursor: Option<String>,
    /// Also the last row before `from`: what held when the range began.
    pub before: bool,
    /// Some: also the stretches of more than this many seconds in which the table got no row of any tag.
    pub silent_s: Option<i64>,
}

#[derive(Debug)]
pub enum Error {
    /// The cursor is not one this route made for this request.
    BadCursor,
    /// The file or table cannot be read now.
    Unavailable(String),
    /// The statement ran longer than [`READ_TIMEOUT`].
    Timeout,
}

fn text(t: Timestamp) -> String {
    t.rfc3339(Digits::Micros)
}

fn failed(e: rusqlite::Error) -> Error {
    match &e {
        rusqlite::Error::SqliteFailure(f, _) if f.code == ErrorCode::OperationInterrupted => Error::Timeout,
        _ => Error::Unavailable(format!("sqlite: {e}")),
    }
}

/// A table or file that is not there yet means nothing has been logged yet.
fn nothing_yet(e: &rusqlite::Error) -> bool {
    match e {
        rusqlite::Error::SqliteFailure(f, msg) => {
            f.code == ErrorCode::CannotOpen || msg.as_deref().is_some_and(|m| m.contains("no such table"))
        }
        _ => false,
    }
}

fn open(path: &PathBuf) -> Result<Connection, rusqlite::Error> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(Duration::from_secs(1))?;
    db.execute_batch("PRAGMA query_only = 1")?;
    Ok(db)
}

fn num(v: ValueRef<'_>) -> Option<f64> {
    match v {
        ValueRef::Real(f) => Some(f),
        ValueRef::Integer(i) => Some(i as f64),
        _ => None,
    }
}

fn txt(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        _ => None,
    }
}

/// Read one page. The answer: `{"rows": [...]}` or `{"buckets": [...]}`, and `"next_cursor"` (null on the last page); with
/// `before` also `"before"`, a row or null, and `"before_looked_to"`, where the search for it was given up; and with `silent_s` also `"silent"`, a list of `{from, to}`.
pub fn read(q: &Query) -> Result<Value, Error> {
    let empty = |key: &str| {
        let mut page = json!({ key: [], "next_cursor": Value::Null });
        if q.before {
            page["before"] = Value::Null;
            page["before_looked_to"] = Value::Null;
        }
        if q.silent_s.is_some() {
            page["silent"] = json!([]);
        }
        Ok(page)
    };
    let key = if q.interval_s.is_some() { "buckets" } else { "rows" };
    if !q.path.exists() {
        return empty(key);
    }
    let db = match open(&q.path) {
        Ok(db) => db,
        Err(e) if nothing_yet(&e) => return empty(key),
        Err(e) => return Err(failed(e)),
    };
    // the watchdog: dropping `done` ends it
    let (done, wait) = mpsc::channel::<()>();
    let handle = db.get_interrupt_handle();
    let dog = std::thread::spawn(move || {
        if wait.recv_timeout(READ_TIMEOUT) == Err(mpsc::RecvTimeoutError::Timeout) {
            handle.interrupt();
        }
    });
    let page = match q.interval_s {
        None => raw(&db, q),
        Some(i) => buckets(&db, q, i),
    };
    let result = page.and_then(|mut page| {
        if q.before {
            (page["before"], page["before_looked_to"]) = before(&db, q)?;
        }
        if let Some(longest_s) = q.silent_s {
            page["silent"] = silent(&db, q, longest_s)?;
        }
        Ok(page)
    });
    drop(done);
    let _ = dog.join();
    match result {
        Err(Error::Unavailable(m)) if m.contains("no such table") => empty(key),
        other => other,
    }
}

fn raw(db: &Connection, q: &Query) -> Result<Value, Error> {
    let [t, tag, value, txt_col, quality] = q.columns.each_ref().map(|c| quoted(c));
    let table = quoted_table(&q.table);
    let after = match &q.cursor {
        None => None,
        Some(c) => Some(decode_row_cursor(c).ok_or(Error::BadCursor)?),
    };
    let mut sql = format!(
        "SELECT rowid, {t}, {value}, {txt_col}, {quality} FROM {table} WHERE {tag} = ?1 AND {t} >= ?2 AND {t} < ?3"
    );
    let mut args: Vec<rusqlite::types::Value> = vec![q.tag.clone().into(), text(q.from).into(), text(q.to).into()];
    if let Some((time, id)) = &after {
        sql.push_str(&format!(" AND ({t} > ?4 OR ({t} = ?4 AND rowid > ?5))"));
        args.push(time.clone().into());
        args.push((*id).into());
    }
    sql.push_str(&format!(" ORDER BY {t}, rowid LIMIT {}", q.limit + 1));
    let mut stmt = db.prepare(&sql).map_err(failed)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(args)).map_err(failed)?;
    let mut out = Vec::new();
    let mut last: Option<(String, i64)> = None;
    let mut more = false;
    while let Some(r) = rows.next().map_err(failed)? {
        if out.len() == q.limit {
            more = true;
            break;
        }
        let id: i64 = r.get(0).map_err(failed)?;
        let time = txt(r.get_ref(1).map_err(failed)?).unwrap_or_default();
        out.push(shown(r)?);
        last = Some((time, id));
    }
    let next = if more { last.map(|(t, id)| encode_row_cursor(&t, id)) } else { None };
    Ok(json!({"rows": out, "next_cursor": next}))
}

/// A row whose columns 1 to 4 are time, value, text and quality.
fn shown(r: &rusqlite::Row<'_>) -> Result<Value, Error> {
    let column = |at: usize| r.get_ref(at).map_err(failed);
    Ok(json!({"time": txt(column(1)?), "value": num(column(2)?), "text": txt(column(3)?), "quality": txt(column(4)?)}))
}

/// The last row of the tag before the range. The table has an index on the time and none on the tag, so it is looked for
/// from the range backwards, and not without end: the second one is the time of the last row that was looked at when there are
/// more of them.
fn before(db: &Connection, q: &Query) -> Result<(Value, Value), Error> {
    let [t, tag, value, txt_col, quality] = q.columns.each_ref().map(|c| quoted(c));
    let table = quoted_table(&q.table);
    let sql = format!(
        "SELECT {tag}, {t}, {value}, {txt_col}, {quality} FROM {table} WHERE {t} < ?1 \
         ORDER BY {t} DESC, rowid DESC LIMIT {LOOK_BACK_ROWS}"
    );
    let mut stmt = db.prepare(&sql).map_err(failed)?;
    let mut rows = stmt.query([text(q.from)]).map_err(failed)?;
    let mut looked = 0;
    while let Some(r) = rows.next().map_err(failed)? {
        if matches!(r.get_ref(0).map_err(failed)?, ValueRef::Text(name) if name == q.tag.as_bytes()) {
            return Ok((shown(r)?, Value::Null));
        }
        looked += 1;
        if looked == LOOK_BACK_ROWS {
            return Ok((Value::Null, json!(txt(r.get_ref(1).map_err(failed)?))));
        }
    }
    Ok((Value::Null, Value::Null))
}

/// The stretches of more than `longest_s` in which the table got no row of any tag. The first may begin before the range, with
/// the last row there; the last has no end when no row came up to the end of the range. Of the rows only the index of the time
/// is looked at, at most twice in each `longest_s`.
fn silent(db: &Connection, q: &Query, longest_s: i64) -> Result<Value, Error> {
    let (t, table) = (quoted(&q.columns[0]), quoted_table(&q.table));
    let time = |sql: String, from: &str, to: &str| -> Result<Option<String>, Error> {
        let mut stmt = db.prepare_cached(&sql).map_err(failed)?;
        stmt.query_row([from, to], |r| Ok(txt(r.get_ref(0)?))).map_err(failed)
    };
    let (from, to) = (text(q.from), text(q.to));
    let mut at = time(format!("SELECT max({t}) FROM {table} WHERE {t} < ?1 AND {t} < ?2"), &from, &to)?;
    if at.is_none() {
        at = time(format!("SELECT min({t}) FROM {table} WHERE {t} >= ?1 AND {t} < ?2"), &from, &to)?;
    }
    let mut out = Vec::new();
    while let Some(row) = at.take() {
        let Ok(began) = Timestamp::parse(&row) else { break };
        let reach = text(began + Span::from_secs(longest_s));
        if reach >= to {
            break;
        }
        at = time(format!("SELECT max({t}) FROM {table} WHERE {t} > ?1 AND {t} <= ?2"), &row, &reach)?;
        if at.is_none() {
            at = time(format!("SELECT min({t}) FROM {table} WHERE {t} > ?1 AND {t} < ?2"), &reach, &to)?;
            out.push(json!({"from": row, "to": at}));
        }
    }
    Ok(json!(out))
}

fn encode_row_cursor(time: &str, id: i64) -> String {
    format!("r1~{time}~{id}")
}

fn decode_row_cursor(c: &str) -> Option<(String, i64)> {
    let rest = c.strip_prefix("r1~")?;
    let (time, id) = rest.rsplit_once('~')?;
    Timestamp::parse(time).ok()?;
    Some((time.to_string(), id.parse().ok()?))
}

fn buckets(db: &Connection, q: &Query, interval_s: i64) -> Result<Value, Error> {
    let [t, tag, value, _, quality] = q.columns.each_ref().map(|c| quoted(c));
    let table = quoted_table(&q.table);
    // a page covers at most `limit` buckets of time, so one statement reads a bounded part of the table
    let mut from = q.from;
    if let Some(c) = &q.cursor {
        let epoch: i64 = c.strip_prefix("b1~").and_then(|s| s.parse().ok()).ok_or(Error::BadCursor)?;
        let at = Timestamp::from_unix(epoch, 0).ok_or(Error::BadCursor)?;
        from = from.max(at);
    }
    let first = from.unix_secs().div_euclid(interval_s) * interval_s;
    let end = first.saturating_add(interval_s.saturating_mul(q.limit as i64));
    let more = end < q.to.unix_secs() || (end == q.to.unix_secs() && q.to.nanos() >= 1000);
    let to = if more { Timestamp::from_unix(end, 0).unwrap_or(q.to) } else { q.to };
    // the times are all of one length, so the last row is the greatest text that begins with its time; after the time 1 when it
    // has no number, and its quality
    let ended = if q.aggs.contains(&Agg::Quality) || q.aggs.contains(&Agg::End) {
        ", substr(max(t || (v IS NULL) || coalesce(q, '')), length(max(t)) + 1)"
    } else {
        ""
    };
    let sql = format!(
        "WITH r AS (SELECT CAST(strftime('%s', {t}) AS INTEGER) / ?4 * ?4 AS b, {value} AS v, {quality} AS q, {t} AS t, rowid AS id \
                    FROM {table} WHERE {tag} = ?1 AND {t} >= ?2 AND {t} < ?3), \
              w AS (SELECT b, v, q, t, \
                           ROW_NUMBER() OVER (PARTITION BY b ORDER BY (v IS NULL), t, id) AS a, \
                           ROW_NUMBER() OVER (PARTITION BY b ORDER BY (v IS NULL), t DESC, id DESC) AS d FROM r) \
         SELECT b, min(v), max(v), avg(v), count(v), max(CASE WHEN a = 1 THEN v END), max(CASE WHEN d = 1 THEN v END), \
                sum(q IS NOT 'good'){ended} FROM w GROUP BY b ORDER BY b"
    );
    let mut stmt = db.prepare(&sql).map_err(failed)?;
    let mut rows = stmt.query(rusqlite::params![q.tag, text(from), text(to), interval_s]).map_err(failed)?;
    let mut out = Vec::new();
    while let Some(r) = rows.next().map_err(failed)? {
        let start: i64 = r.get(0).map_err(failed)?;
        let ended = if ended.is_empty() { None } else { txt(r.get_ref(8).map_err(failed)?) };
        let mut b = serde_json::Map::new();
        b.insert("start".into(), json!(text(Timestamp::from_unix(start, 0).unwrap_or_default())));
        for agg in &q.aggs {
            let v = match agg {
                Agg::Min => num(r.get_ref(1).map_err(failed)?).map(Value::from),
                Agg::Max => num(r.get_ref(2).map_err(failed)?).map(Value::from),
                Agg::Avg => num(r.get_ref(3).map_err(failed)?).map(Value::from),
                Agg::Count => Some(Value::from(r.get::<_, i64>(4).map_err(failed)?)),
                Agg::First => num(r.get_ref(5).map_err(failed)?).map(Value::from),
                Agg::Last => num(r.get_ref(6).map_err(failed)?).map(Value::from),
                Agg::End => match &ended {
                    Some(ended) if ended.starts_with('0') => num(r.get_ref(6).map_err(failed)?).map(Value::from),
                    _ => None,
                },
                Agg::Quality => ended.as_deref().and_then(|ended| ended.get(1..)).map(Value::from),
            };
            b.insert(agg.name().into(), v.unwrap_or(Value::Null));
        }
        b.insert("not_good".into(), json!(r.get::<_, i64>(7).map_err(failed)?));
        out.push(Value::Object(b));
    }
    let next = more.then(|| format!("b1~{end}"));
    Ok(json!({"buckets": out, "next_cursor": next}))
}
