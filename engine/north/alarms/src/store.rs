//! Alarm state and history in SQLite (`docs/spec/alarms.md` section 6), a file next to the outbox. A change and its
//! history row are one transaction (WAL, `synchronous=FULL`). The history doubles as the outbox of the MQTT events:
//! a row is `published = 0` until its message is in the MQTT link's own outbox, and unpublished rows are never pruned.

use std::path::{Path, PathBuf};

use rusqlite::{params, params_from_iter, types::Value as Sql, Connection, Row};
use serde_json::Value as Json;

use opentag_core::config::alarms::ConditionKind;
use opentag_core::config::Stations;

use crate::machine::{AlarmState, Event};
use crate::record::{HistoryRow, Record};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS alarm_state (
    key TEXT PRIMARY KEY, alarm TEXT NOT NULL, condition TEXT NOT NULL, tag TEXT NOT NULL, state TEXT NOT NULL,
    severity INTEGER NOT NULL, message TEXT NOT NULL, value TEXT NOT NULL, quality TEXT NOT NULL,
    occurrence INTEGER NOT NULL, active_since TEXT, cleared_at TEXT, ack_by TEXT, ack_at TEXT, comment TEXT,
    last_change TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS alarm_history (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, event TEXT NOT NULL, who TEXT, published INTEGER NOT NULL,
    key TEXT NOT NULL, alarm TEXT NOT NULL, condition TEXT NOT NULL, tag TEXT NOT NULL, state TEXT NOT NULL,
    severity INTEGER NOT NULL, message TEXT NOT NULL, value TEXT NOT NULL, quality TEXT NOT NULL,
    occurrence INTEGER NOT NULL, active_since TEXT, cleared_at TEXT, ack_by TEXT, ack_at TEXT, comment TEXT,
    last_change TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS alarm_history_time ON alarm_history (last_change);
CREATE INDEX IF NOT EXISTS alarm_history_key ON alarm_history (alarm, key);
CREATE INDEX IF NOT EXISTS alarm_history_unpublished ON alarm_history (seq) WHERE published = 0;
";
const COLUMNS: &str = "key, alarm, condition, tag, state, severity, message, value, quality, occurrence, \
                       active_since, cleared_at, ack_by, ack_at, comment, last_change";
const MARKS: &str = "?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?";
/// Pruning waits for this many rows over the limit, so that it is not done at every change.
const PRUNE_SLACK: i64 = 500;
pub const MAX_HISTORY_PAGE: usize = 1000;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("cannot create {0}: {1}")]
    Directory(PathBuf, std::io::Error),
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("the alarm file holds a row this version cannot read: {0}")]
    Row(String),
}

/// One condition's new state, and what the history says about it.
#[derive(Debug, Clone)]
pub struct Write {
    pub record: Record,
    /// `None`: the record changed without an event (a new severity or message from the definition).
    pub event: Option<Event>,
    pub who: Option<String>,
    /// Drop the state (a removed or disabled condition).
    pub delete: bool,
}

#[derive(Debug, Clone, Default)]
pub struct HistoryQuery {
    /// ISO-8601 UTC text with milliseconds, inclusive.
    pub from: Option<String>,
    pub to: Option<String>,
    pub alarm: Option<String>,
    pub key: Option<String>,
    /// Substring of the tag path, ASCII case ignored.
    pub tag: Option<String>,
    /// Only the alarms of tags of these stations; `None`: all there are.
    pub only: Option<&'static Stations>,
    pub events: Vec<Event>,
    pub min_severity: Option<i64>,
    /// 1 to [`MAX_HISTORY_PAGE`]; 0 means 100.
    pub limit: usize,
    /// Only rows with a smaller `seq`.
    pub before: Option<i64>,
}

pub struct Store {
    db: Connection,
    max_history: i64,
    history_rows: i64,
}

fn bad_row(what: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, what.to_string().into())
}

/// The record in the columns of [`COLUMNS`], starting at column `at`.
fn record(r: &Row<'_>, at: usize) -> rusqlite::Result<Record> {
    let condition: String = r.get(at + 2)?;
    let state: String = r.get(at + 4)?;
    let value: String = r.get(at + 7)?;
    Ok(Record {
        key: r.get(at)?,
        alarm: r.get(at + 1)?,
        condition: ConditionKind::parse(&condition).ok_or_else(|| bad_row(&condition))?,
        tag: r.get(at + 3)?,
        state: AlarmState::parse(&state).ok_or_else(|| bad_row(&state))?,
        severity: r.get(at + 5)?,
        message: r.get(at + 6)?,
        value: serde_json::from_str(&value).unwrap_or(Json::Null),
        quality: r.get(at + 8)?,
        occurrence: r.get::<_, i64>(at + 9)?.max(0) as u64,
        active_since: r.get(at + 10)?,
        cleared_at: r.get(at + 11)?,
        ack_by: r.get(at + 12)?,
        ack_at: r.get(at + 13)?,
        comment: r.get(at + 14)?,
        last_change: r.get(at + 15)?,
    })
}

fn values(r: &Record) -> Vec<Sql> {
    let text = |s: &str| Sql::Text(s.to_string());
    let opt = |s: &Option<String>| s.as_ref().map_or(Sql::Null, |s| Sql::Text(s.clone()));
    vec![
        text(&r.key),
        text(&r.alarm),
        text(r.condition.as_str()),
        text(&r.tag),
        text(r.state.as_str()),
        Sql::Integer(r.severity),
        text(&r.message),
        Sql::Text(r.value.to_string()),
        text(&r.quality),
        Sql::Integer(i64::try_from(r.occurrence).unwrap_or(i64::MAX)),
        opt(&r.active_since),
        opt(&r.cleared_at),
        opt(&r.ack_by),
        opt(&r.ack_at),
        opt(&r.comment),
        text(&r.last_change),
    ]
}

fn history_row(r: &Row<'_>) -> rusqlite::Result<HistoryRow> {
    let event: String = r.get(1)?;
    Ok(HistoryRow {
        seq: r.get(0)?,
        event: Event::parse(&event).ok_or_else(|| bad_row(&event))?,
        who: r.get(2)?,
        record: record(r, 3)?,
    })
}

impl Store {
    pub fn open(path: &Path, max_history: i64) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| StoreError::Directory(parent.to_path_buf(), e))?;
        }
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let _mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        db.execute_batch("PRAGMA synchronous=FULL")?;
        db.execute_batch(SCHEMA)?;
        let history_rows = db.query_row("SELECT COUNT(*) FROM alarm_history", [], |r| r.get(0))?;
        Ok(Self { db, max_history, history_rows })
    }

    pub fn set_max_history(&mut self, rows: i64) {
        self.max_history = rows;
    }

    pub fn states(&self) -> Result<Vec<Record>, StoreError> {
        let mut stmt = self.db.prepare(&format!("SELECT {COLUMNS} FROM alarm_state ORDER BY key"))?;
        let rows = stmt.query_map([], |r| record(r, 0))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Apply the changes in one transaction; the history rows written, in order. `publish`: the events wait to be
    /// published (else they are marked sent at once).
    pub fn apply(&mut self, writes: &[Write], publish: bool) -> Result<Vec<HistoryRow>, StoreError> {
        if writes.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.db.transaction()?;
        let mut out = Vec::new();
        for w in writes {
            if w.delete {
                tx.execute("DELETE FROM alarm_state WHERE key = ?", [&w.record.key])?;
            } else {
                tx.prepare_cached(&format!("INSERT OR REPLACE INTO alarm_state ({COLUMNS}) VALUES ({MARKS})"))?
                    .execute(params_from_iter(values(&w.record)))?;
            }
            if let Some(event) = w.event {
                let mut v = vec![
                    Sql::Text(event.as_str().into()),
                    w.who.clone().map_or(Sql::Null, Sql::Text),
                    Sql::Integer(i64::from(!publish)),
                ];
                v.extend(values(&w.record));
                tx.prepare_cached(&format!(
                    "INSERT INTO alarm_history (event, who, published, {COLUMNS}) VALUES (?,?,?,{MARKS})"
                ))?
                .execute(params_from_iter(v))?;
                out.push(HistoryRow {
                    seq: tx.last_insert_rowid(),
                    event,
                    who: w.who.clone(),
                    record: w.record.clone(),
                });
            }
        }
        tx.commit()?;
        self.history_rows += out.len() as i64;
        if self.history_rows > self.max_history + PRUNE_SLACK.min(self.max_history / 10) {
            self.prune()?;
        }
        Ok(out)
    }

    /// Drop the oldest published rows down to the limit.
    fn prune(&mut self) -> Result<(), StoreError> {
        let excess = self.history_rows - self.max_history;
        if excess <= 0 {
            return Ok(());
        }
        let n = self.db.execute(
            "DELETE FROM alarm_history WHERE seq IN
             (SELECT seq FROM alarm_history WHERE published = 1 ORDER BY seq LIMIT ?)",
            [excess],
        )?;
        self.history_rows -= n as i64;
        Ok(())
    }

    /// The rows newest first, and the cursor of the next page (`before`).
    pub fn history(&self, q: &HistoryQuery) -> Result<(Vec<HistoryRow>, Option<i64>), StoreError> {
        let mut wheres: Vec<String> = Vec::new();
        let mut args: Vec<Sql> = Vec::new();
        let mut push = |cond: &str, v: Sql| {
            wheres.push(cond.to_string());
            args.push(v);
        };
        if let Some(v) = &q.from {
            push("last_change >= ?", Sql::Text(v.clone()));
        }
        if let Some(v) = &q.to {
            push("last_change <= ?", Sql::Text(v.clone()));
        }
        if let Some(v) = &q.alarm {
            push("alarm = ?", Sql::Text(v.clone()));
        }
        if let Some(v) = &q.key {
            push("key = ?", Sql::Text(v.clone()));
        }
        if let Some(v) = &q.tag {
            push("instr(lower(tag), lower(?)) > 0", Sql::Text(v.clone()));
        }
        if let Some(v) = q.min_severity {
            push("severity >= ?", Sql::Integer(v));
        }
        if let Some(v) = q.before {
            push("seq < ?", Sql::Integer(v));
        }
        if !q.events.is_empty() {
            let marks = vec!["?"; q.events.len()].join(",");
            wheres.push(format!("event IN ({marks})"));
            args.extend(q.events.iter().map(|e| Sql::Text(e.as_str().into())));
        }
        if let Some(only) = q.only {
            // the station is what stands before the first `/`
            let marks = vec!["?"; only.names().count()].join(",");
            wheres.push(format!("substr(tag, 1, instr(tag, '/') - 1) IN ({marks})"));
            args.extend(only.names().map(|name| Sql::Text(name.into())));
        }
        let limit = if q.limit == 0 { 100 } else { q.limit.min(MAX_HISTORY_PAGE) };
        let filter = if wheres.is_empty() { String::new() } else { format!("WHERE {}", wheres.join(" AND ")) };
        args.push(Sql::Integer(limit as i64 + 1));
        let mut stmt = self.db.prepare(&format!(
            "SELECT seq, event, who, {COLUMNS} FROM alarm_history {filter} ORDER BY seq DESC LIMIT ?"
        ))?;
        let mut rows = stmt.query_map(params_from_iter(args), history_row)?.collect::<Result<Vec<_>, _>>()?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = if more { rows.last().map(|r| r.seq) } else { None };
        Ok((rows, next))
    }

    /// The oldest rows still waiting to be published, oldest first.
    pub fn unpublished(&self, limit: usize) -> Result<Vec<HistoryRow>, StoreError> {
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT seq, event, who, {COLUMNS} FROM alarm_history WHERE published = 0 ORDER BY seq LIMIT ?"
        ))?;
        let rows = stmt.query_map([limit as i64], history_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Every row up to `seq` has been handed over.
    pub fn mark_published(&mut self, seq: i64) -> Result<(), StoreError> {
        self.db.execute("UPDATE alarm_history SET published = 1 WHERE published = 0 AND seq <= ?", params![seq])?;
        Ok(())
    }
}
