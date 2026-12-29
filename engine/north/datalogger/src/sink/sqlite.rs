//! A SQLite database (`docs/spec/data-logger.md` sections 3 and 5): the rows and the last outbox row go in one
//! transaction. Times and uint64 are text, booleans 0 and 1.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use rusqlite::types::Value as Sql;
use rusqlite::{params, params_from_iter, Connection, ErrorCode, OptionalExtension, TransactionBehavior};

use opentag_core::config::logger::STATE_TABLE;

use super::{blocking, create_table_sql, quoted, quoted_table, Entry, Sink, SinkError};
use crate::record::{Cell, ColType, Record};
use opentag_core::time::days;

pub struct Writer {
    path: PathBuf,
    db: Option<Connection>,
    pruner: super::Pruner,
}

fn failed(e: rusqlite::Error) -> SinkError {
    match &e {
        rusqlite::Error::SqliteFailure(f, _)
            if matches!(f.code, ErrorCode::ConstraintViolation | ErrorCode::TypeMismatch | ErrorCode::TooBig) =>
        {
            SinkError::Rejected(format!("sqlite: {e}"))
        }
        _ => SinkError::Unavailable(format!("sqlite: {e}")),
    }
}

fn sql_type(kind: ColType) -> &'static str {
    match kind {
        ColType::Time | ColType::Text | ColType::Numeric => "TEXT",
        ColType::Float => "REAL",
        ColType::Bool | ColType::Int => "INTEGER",
    }
}

fn bind(kind: ColType, cell: &Cell) -> Sql {
    let Some(text) = cell else { return Sql::Null };
    match kind {
        ColType::Float => text.parse().map_or_else(|_| Sql::Text(text.clone()), Sql::Real),
        ColType::Int => text.parse().map_or_else(|_| Sql::Text(text.clone()), Sql::Integer),
        ColType::Bool => Sql::Integer(i64::from(text == "true")),
        ColType::Time | ColType::Text | ColType::Numeric => Sql::Text(text.clone()),
    }
}

fn index_sql(r: &Record, time_column: &str) -> String {
    format!(
        "CREATE INDEX IF NOT EXISTS {} ON {} ({})",
        quoted(&format!("ix_{}_{}", r.table, time_column)),
        quoted_table(&r.table),
        quoted(time_column)
    )
}

fn insert_sql(r: &Record) -> String {
    let names: Vec<String> = r.columns.iter().map(|c| quoted(&c.name)).collect();
    let marks = vec!["?"; r.columns.len()].join(", ");
    format!("INSERT INTO {} ({}) VALUES ({marks})", quoted_table(&r.table), names.join(", "))
}

impl Writer {
    fn open(&self) -> Result<Connection, SinkError> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| SinkError::Unavailable(format!("{}: {e}", parent.display())))?;
        }
        let db = Connection::open(&self.path).map_err(failed)?;
        db.busy_timeout(Duration::from_secs(5)).map_err(failed)?;
        let _mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0)).map_err(failed)?;
        db.execute_batch(&format!(
            "PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS {STATE_TABLE} (writer TEXT PRIMARY KEY, last_id INTEGER NOT NULL)"
        ))
        .map_err(failed)?;
        Ok(db)
    }

    fn apply(db: &mut Connection, writer: &str, entries: &[Entry]) -> Result<(), SinkError> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(failed)?;
        let mut last: i64 = tx
            .query_row(&format!("SELECT last_id FROM {STATE_TABLE} WHERE writer = ?"), [writer], |r| r.get(0))
            .optional()
            .map_err(failed)?
            .unwrap_or(0);
        for e in entries {
            if e.id <= last {
                continue;
            }
            let r = &e.record;
            if r.create {
                tx.execute_batch(&create_table_sql(r, sql_type)).map_err(failed)?;
                // the time column is what retention (5a) and the history route (docs/spec/history-api.md) filter by
                if let Some(time) = r.columns.first() {
                    tx.execute_batch(&index_sql(r, &time.name)).map_err(failed)?;
                }
            }
            let mut insert = tx.prepare_cached(&insert_sql(r)).map_err(failed)?;
            for row in &r.rows {
                insert
                    .execute(params_from_iter(r.columns.iter().zip(row).map(|(c, v)| bind(c.kind, v))))
                    .map_err(failed)?;
            }
            last = e.id;
        }
        tx.execute(
            &format!(
                "INSERT INTO {STATE_TABLE} (writer, last_id) VALUES (?, ?) ON CONFLICT (writer) DO UPDATE SET last_id = excluded.last_id"
            ),
            params![writer, last],
        )
        .map_err(failed)?;
        tx.commit().map_err(failed)
    }

    fn write(&mut self, writer: &str, entries: &[Entry]) -> Result<(), SinkError> {
        let mut db = match self.db.take() {
            Some(db) => db,
            None => self.open()?,
        };
        let result = Self::apply(&mut db, writer, entries);
        // after anything but a refused row the file is opened afresh (it may have been replaced)
        if !matches!(result, Err(SinkError::Unavailable(_))) {
            self.db = Some(db);
        }
        result
    }
}

pub struct SqliteSink(Option<Writer>);

impl SqliteSink {
    pub fn new(path: PathBuf) -> Self {
        Self(Some(Writer { path, db: None, pruner: super::Pruner::default() }))
    }
}

impl Writer {
    /// Delete what the retention rules say, at most once an hour and only while the wall clock can be trusted (the
    /// pruner says). A table that does not exist yet is skipped.
    fn prune(&mut self) -> Result<(), SinkError> {
        let Some(now) = self.pruner.begin() else { return Ok(()) };
        let db = match self.db.take() {
            Some(db) => db,
            None => self.open()?,
        };
        for r in self.pruner.rules() {
            let cutoff = opentag_core::value::iso_utc(now - days(i64::from(r.days)));
            let sql = format!(
                "DELETE FROM {t} WHERE rowid IN (SELECT rowid FROM {t} WHERE {c} < ?1 LIMIT {n})",
                t = quoted_table(&r.table),
                c = quoted(&r.time_column),
                n = super::PRUNE_CHUNK
            );
            let mut total = 0;
            for _ in 0..super::PRUNE_MAX_CHUNKS {
                match db.execute(&sql, [&cutoff]) {
                    Ok(0) => break,
                    Ok(n) => total += n,
                    // no such table (yet) or column: nothing to prune
                    Err(e) if e.to_string().contains("no such") => break,
                    Err(e) => {
                        self.db = Some(db);
                        return Err(failed(e));
                    }
                }
            }
            if total > 0 {
                tracing::info!(table = %r.table, rows = total, days = r.days, "logger.pruned");
            }
        }
        self.db = Some(db);
        Ok(())
    }
}

#[async_trait]
impl Sink for SqliteSink {
    async fn write(&mut self, writer: &str, entries: &[Entry]) -> Result<(), SinkError> {
        let (writer, entries) = (writer.to_string(), entries.to_vec());
        blocking(&mut self.0, move |w| w.write(&writer, &entries)).await
    }

    fn set_retention(&mut self, rules: Vec<super::Retention>) {
        if let Some(w) = self.0.as_mut() {
            w.pruner.set_rules(rules);
        }
    }

    fn set_prune_control(&mut self, control: super::PruneControl) {
        if let Some(w) = self.0.as_mut() {
            w.pruner.set_control(control);
        }
    }

    async fn idle(&mut self) -> Result<(), SinkError> {
        blocking(&mut self.0, Writer::prune).await
    }
}
