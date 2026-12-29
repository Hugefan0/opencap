//! Any database with an ODBC driver (`docs/spec/data-logger.md` section 1a), through the system's driver manager
//! (unixODBC, or odbc32 on Windows). The rows and the last outbox row go in one transaction, as for SQLite and
//! PostgreSQL, so a lost connection or a stopped server loses and repeats nothing. A driver without transactions is
//! refused unless `at_least_once` says a repeat after a crash is acceptable.
//!
//! The SQL that differs between databases is in `odbc_dialect.rs`. Every value is sent as text. The DSN comes from the
//! node's settings; the user and the password, or a whole connection string, from environment variables only.

use std::borrow::Cow;
use std::collections::HashSet;

use async_trait::async_trait;
use odbc_api::sys::TransactionCapable;
use odbc_api::{BindParamDesc, Connection, ConnectionOptions, Cursor, Error as OdbcError, IntoParameter};

use opentag_core::config::logger::{DestinationCfg, OdbcDialect, OdbcTextEncoding};
use opentag_core::time::{days, Timestamp};

use super::odbc_dialect::{self as sql, Create};
use super::{blocking, Entry, Env, Pruner, Retention, Sink, SinkError};
use crate::record::{ColType, Record};

/// The driver's explanation on one line; the diagnostic of odbc-api spans several.
fn described(e: &OdbcError) -> String {
    format!("odbc: {}", e.to_string().split_whitespace().collect::<Vec<_>>().join(" "))
}

/// The SQLSTATE and the driver's own error code of a diagnostic.
fn sqlstate(e: &OdbcError) -> Option<(String, i32)> {
    match e {
        OdbcError::Diagnostics { record, .. } => {
            Some((String::from_utf8_lossy(&record.state.0).into_owned(), record.native_error))
        }
        _ => None,
    }
}

fn unavailable(e: OdbcError) -> SinkError {
    SinkError::Unavailable(described(&e))
}

/// A statement that wrote rows: SQLSTATE class 22 or 23 means the rows themselves are refused.
fn insert_failed(dialect: OdbcDialect, e: OdbcError) -> SinkError {
    match sqlstate(&e) {
        Some((state, native)) if sql::refuses_rows(dialect, &state, native) => SinkError::Rejected(described(&e)),
        _ => unavailable(e),
    }
}

struct Params {
    dsn: Option<String>,
    connection_string_env: Option<String>,
    user_env: Option<String>,
    password_env: Option<String>,
    dialect: OdbcDialect,
    text_encoding: OdbcTextEncoding,
    login_timeout_s: u32,
    query_timeout_s: usize,
    batch_rows: Option<usize>,
    at_least_once: bool,
}

impl Params {
    fn of(cfg: &DestinationCfg) -> Option<Params> {
        let DestinationCfg::Odbc {
            dsn,
            connection_string_env,
            user_env,
            password_env,
            dialect,
            text_encoding,
            login_timeout_s,
            query_timeout_s,
            batch_rows,
            at_least_once,
        } = cfg
        else {
            return None;
        };
        Some(Params {
            dsn: dsn.clone(),
            connection_string_env: connection_string_env.clone(),
            user_env: user_env.clone(),
            password_env: password_env.clone(),
            dialect: *dialect,
            text_encoding: *text_encoding,
            login_timeout_s: u32::try_from(*login_timeout_s).unwrap_or(10),
            query_timeout_s: usize::try_from(*query_timeout_s).unwrap_or(30),
            batch_rows: batch_rows.and_then(|n| usize::try_from(n).ok()).map(|n| n.max(1)),
            at_least_once: *at_least_once,
        })
    }
}

struct Link {
    conn: Connection<'static>,
    dialect: OdbcDialect,
    transactional: bool,
    /// Rows in one array insert: the node's setting, or the default of the dialect.
    batch_rows: usize,
    /// Tables this connection has already made sure of.
    ensured: HashSet<String>,
}

impl Link {
    fn commit(&self) -> Result<(), OdbcError> {
        if self.transactional {
            self.conn.commit()?;
        }
        Ok(())
    }

    /// After a failure: the connection is clean for the next statement, or gone.
    fn rollback(&self) {
        if self.transactional {
            drop(self.conn.rollback());
        }
    }
}

pub struct Writer {
    p: Params,
    env: Env,
    link: Option<Link>,
    pruner: Pruner,
}

impl Writer {
    fn variable(&self, name: &str) -> Result<String, SinkError> {
        (self.env)(name)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| SinkError::Unavailable(format!("the environment variable {name} is not set")))
    }

    fn connect(&self) -> Result<Link, SinkError> {
        let env = odbc_api::environment().map_err(unavailable)?;
        let options = ConnectionOptions { login_timeout_sec: Some(self.p.login_timeout_s), packet_size: None };
        let conn = match (&self.p.connection_string_env, &self.p.dsn) {
            // the whole string, login included, is the operator's
            (Some(name), _) => env.connect_with_connection_string(&self.variable(name)?, options),
            // a DSN is connected by name with the user and the password as arguments of their own (SQLConnect): no
            // connection string, so nothing in a value can add a keyword, and no quoting for the driver manager to
            // get wrong. Empty: the DSN's own.
            (None, Some(dsn)) => {
                let user = self.p.user_env.as_deref().map(|n| self.variable(n)).transpose()?.unwrap_or_default();
                let password =
                    self.p.password_env.as_deref().map(|n| self.variable(n)).transpose()?.unwrap_or_default();
                env.connect(dsn, &user, &password, options)
            }
            (None, None) => return Err(SinkError::Unavailable("odbc: neither a dsn nor a connection string".into())),
        }
        .map_err(unavailable)?;
        let transactional = !matches!(conn.transaction_capable().map_err(unavailable)?, TransactionCapable::NONE);
        if !transactional && !self.p.at_least_once {
            return Err(SinkError::Unavailable(
                "odbc: the driver has no transactions, so the rows and the position cannot be written together; \
                 set at_least_once: true to accept that a crash can repeat the rows of one firing"
                    .into(),
            ));
        }
        if transactional {
            conn.set_autocommit(false).map_err(unavailable)?;
        }
        let dialect = match self.p.dialect {
            OdbcDialect::Auto => sql::detect(&conn.database_management_system_name().map_err(unavailable)?),
            fixed => fixed,
        };
        let batch_rows = self.p.batch_rows.unwrap_or_else(|| sql::default_batch_rows(dialect));
        let mut link = Link { conn, dialect, transactional, batch_rows, ensured: HashSet::new() };
        for statement in sql::session_setup(dialect) {
            self.run(&link, statement)?;
        }
        self.make(&mut link, &sql::create_state(dialect), None)?;
        Ok(link)
    }

    /// Run a data definition statement on its own: some drivers refuse DDL inside a transaction, and some commit what
    /// came before it.
    fn run(&self, link: &Link, statement: &str) -> Result<(), SinkError> {
        if link.transactional {
            link.conn.set_autocommit(true).map_err(unavailable)?;
        }
        let done = link.conn.execute(statement, (), Some(self.p.query_timeout_s)).map_err(unavailable);
        if link.transactional {
            link.conn.set_autocommit(false).map_err(unavailable)?;
        }
        done.map(drop)
    }

    /// Make a table when it is missing; `ensured` remembers a table of a record.
    fn make(&self, link: &mut Link, create: &Create, table: Option<&str>) -> Result<(), SinkError> {
        match create {
            Create::IfMissing(statement) => self.run(link, statement)?,
            Create::Probe { probe, create } => {
                match link.conn.execute(probe, (), Some(self.p.query_timeout_s)) {
                    Ok(_) => {}
                    Err(e) if sqlstate(&e).is_some_and(|(state, _)| state == sql::NO_TABLE) => {
                        // the failed probe may have left the transaction unusable
                        link.rollback();
                        self.run(link, create)?;
                    }
                    Err(e) => return Err(unavailable(e)),
                }
            }
        }
        // DDL may commit by itself (MySQL, Oracle); a probe opened a transaction: end it before the rows begin
        link.commit().map_err(unavailable)?;
        if let Some(t) = table {
            link.ensured.insert(t.to_string());
        }
        Ok(())
    }

    /// The last outbox row this destination has written for `writer`, if any.
    fn read_last(&self, link: &Link, writer: &str) -> Result<Option<i64>, SinkError> {
        let statement = sql::select_state(link.dialect);
        let cursor = link
            .conn
            .execute(&statement, (&writer.into_parameter(),), Some(self.p.query_timeout_s))
            .map_err(unavailable)?;
        let Some(mut cursor) = cursor else { return Ok(None) };
        let Some(mut row) = cursor.next_row().map_err(unavailable)? else { return Ok(None) };
        let mut text = Vec::new();
        if !row.get_text(1, &mut text).map_err(unavailable)? {
            return Ok(None);
        }
        String::from_utf8_lossy(&text)
            .trim()
            .parse()
            .map(Some)
            .map_err(|_| SinkError::Unavailable("odbc: the state table holds a position that is not a number".into()))
    }

    fn save_last(&self, link: &Link, writer: &str, previous: Option<i64>, last: i64) -> Result<(), SinkError> {
        let t = Some(self.p.query_timeout_s);
        let who = writer.into_parameter();
        match previous {
            Some(_) => link.conn.execute(&sql::update_state(link.dialect), (&last, &who), t),
            None => link.conn.execute(&sql::insert_state(link.dialect), (&who, &last), t),
        }
        .map_err(unavailable)?;
        Ok(())
    }

    /// One firing: its rows as array inserts of `batch_rows` (the node's setting, or the default of the dialect).
    fn insert_record(&self, link: &Link, r: &Record) -> Result<(), SinkError> {
        if r.rows.is_empty() {
            return Ok(());
        }
        let d = link.dialect;
        if let Some(max) = sql::max_text_bytes(d) {
            let too_long = r
                .rows
                .iter()
                .flat_map(|row| r.columns.iter().zip(row))
                .find(|(c, cell)| c.kind == ColType::Text && cell.as_deref().is_some_and(|v| v.len() > max));
            if let Some((c, _)) = too_long {
                return Err(SinkError::Rejected(format!(
                    "odbc: a value of column {} is longer than the {max} bytes the text column of this database holds",
                    c.name
                )));
            }
        }
        let mut prepared = link.conn.prepare(&sql::insert_sql(d, r)).map_err(unavailable)?;
        prepared.set_query_timeout_sec(self.p.query_timeout_s).map_err(unavailable)?;
        let columns = r.columns.len();
        // Text goes as UTF-16 (SQL_C_WCHAR) or UTF-8 (SQL_C_CHAR) as `wide_text` says. Times and numbers are ASCII, narrow.
        let text_wide = sql::wide_text(d, self.p.text_encoding);
        let wide: Vec<bool> = r.columns.iter().map(|c| text_wide && c.kind == ColType::Text).collect();
        for chunk in r.rows.chunks(link.batch_rows) {
            let rows: Vec<Vec<Option<Cow<str>>>> = chunk
                .iter()
                .map(|row| {
                    r.columns
                        .iter()
                        .zip(row)
                        .map(|(c, cell)| cell.as_deref().map(|v| sql::value(d, c.kind, v)))
                        .collect()
                })
                .collect();
            // each buffer is as long as the longest value of its column in this chunk
            let longest: Vec<usize> = (0..columns)
                .map(|i| {
                    let size = |v: &str| if wide[i] { v.encode_utf16().count() } else { v.len() };
                    rows.iter().filter_map(|row| row[i].as_deref()).map(size).max().unwrap_or(0).max(1)
                })
                .collect();
            let descriptions = (0..columns).map(|i| {
                if wide[i] {
                    BindParamDesc::wide_text(longest[i])
                } else {
                    BindParamDesc::text(longest[i])
                }
            });
            let mut inserter = prepared.column_inserter(rows.len(), descriptions).map_err(unavailable)?;
            for i in 0..columns {
                let column = inserter.column_mut(i);
                let lost =
                    || SinkError::Unavailable("odbc: a parameter buffer is not the kind that was asked for".into());
                if wide[i] {
                    let mut buffer = column.as_wide_text().ok_or_else(lost)?;
                    for (row, cells) in rows.iter().enumerate() {
                        let units: Option<Vec<u16>> = cells[i].as_deref().map(|v| v.encode_utf16().collect());
                        buffer.set_cell(row, units.as_deref());
                    }
                } else {
                    let mut buffer = column.as_text().ok_or_else(lost)?;
                    for (row, cells) in rows.iter().enumerate() {
                        buffer.set_cell(row, cells[i].as_deref().map(str::as_bytes));
                    }
                }
            }
            inserter.set_num_rows(rows.len());
            inserter.execute().map_err(|e| insert_failed(d, e))?;
        }
        Ok(())
    }

    fn apply(&self, link: &mut Link, writer: &str, entries: &[Entry]) -> Result<(), SinkError> {
        let previous = self.read_last(link, writer)?;
        link.commit().map_err(unavailable)?;
        let last = previous.unwrap_or(0);
        let todo: Vec<&Entry> = entries.iter().filter(|e| e.id > last).collect();
        let Some(newest) = todo.last().map(|e| e.id) else { return Ok(()) };
        // tables first, each in a transaction of its own: DDL can commit what came before it
        for e in &todo {
            let r = &e.record;
            if r.create && !link.ensured.contains(&r.table) {
                self.make(link, &sql::create_table(link.dialect, r), Some(&r.table))?;
            }
        }
        let mut position = previous;
        for e in &todo {
            self.insert_record(link, &e.record)?;
            if !link.transactional {
                // `at_least_once`: nothing holds the rows and the position together, and each array insert has already
                // committed. Save the position after every firing, so a failure repeats at most the one being written
                // (and a firing that is refused later in the batch does not make the earlier ones be written twice).
                self.save_last(link, writer, position, e.id)?;
                position = Some(e.id);
            }
        }
        if link.transactional {
            self.save_last(link, writer, previous, newest)?;
        }
        // a deferred constraint speaks up here
        link.commit().map_err(|e| insert_failed(link.dialect, e))
    }

    fn write(&mut self, writer: &str, entries: &[Entry]) -> Result<(), SinkError> {
        let mut link = match self.link.take() {
            Some(l) if !l.conn.is_dead().unwrap_or(false) => l,
            _ => self.connect()?,
        };
        let result = self.apply(&mut link, writer, entries);
        if result.is_err() {
            link.rollback();
        }
        // after an outage the connection is made anew (and the tables looked at again: one may have been dropped); after a
        // success or a refused row it is kept
        if !matches!(result, Err(SinkError::Unavailable(_))) {
            self.link = Some(link);
        }
        result
    }
}

impl Writer {
    /// `retain_days`: delete the rows of a table older than the cutoff of its rule, in chunks of `PRUNE_CHUNK` where the
    /// dialect can bound a DELETE (`sql::prune_sql`), each chunk its own transaction. At most once an hour and only while
    /// the wall clock can be trusted (the pruner says). A table or column that is not there (yet) is skipped.
    fn prune(&mut self) -> Result<(), SinkError> {
        let Some(now) = self.pruner.begin() else { return Ok(()) };
        let link = match self.link.take() {
            Some(l) if !l.conn.is_dead().unwrap_or(false) => l,
            _ => self.connect()?,
        };
        let mut result = Ok(());
        for r in self.pruner.rules() {
            match self.prune_table(&link, r, now) {
                Ok(0) => {}
                Ok(total) => tracing::info!(table = %r.table, rows = total, days = r.days, "logger.pruned"),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        if result.is_err() {
            link.rollback();
        }
        // after an error the connection is made anew
        if result.is_ok() {
            self.link = Some(link);
        }
        result
    }

    fn prune_table(&self, link: &Link, r: &Retention, now: Timestamp) -> Result<u64, SinkError> {
        let cutoff = sql::cutoff(link.dialect, now - days(i64::from(r.days)));
        let delete = sql::prune_sql(link.dialect, &r.table, &r.time_column, super::PRUNE_CHUNK);
        let mut total = 0u64;
        for _ in 0..super::PRUNE_MAX_CHUNKS {
            let mut statement = link.conn.prepare(&delete.sql).map_err(unavailable)?;
            statement.set_query_timeout_sec(self.p.query_timeout_s).map_err(unavailable)?;
            if let Err(e) = statement.execute((&cutoff.as_str().into_parameter(),)) {
                let missing = sqlstate(&e).map(|(state, _)| state);
                if sql::nothing_to_prune(missing.as_deref(), &e.to_string()) {
                    // the failed statement may have left the transaction unusable
                    link.rollback();
                    return Ok(total);
                }
                return Err(unavailable(e));
            }
            let deleted = statement.row_count().map_err(unavailable)?;
            link.commit().map_err(unavailable)?;
            match deleted {
                Some(0) | None => break,
                Some(n) => total += n as u64,
            }
            if !delete.bounded {
                break;
            }
        }
        Ok(total)
    }
}

pub struct OdbcSink(Option<Writer>);

/// The sink of an ODBC destination; nothing is connected until the first write.
pub fn open(cfg: &DestinationCfg, env: Env) -> Box<dyn Sink> {
    match Params::of(cfg) {
        Some(p) => Box::new(OdbcSink(Some(Writer { p, env, link: None, pruner: Pruner::default() }))),
        None => Box::new(super::Unavailable("not an ODBC destination")),
    }
}

#[async_trait]
impl Sink for OdbcSink {
    async fn write(&mut self, writer: &str, entries: &[Entry]) -> Result<(), SinkError> {
        let (writer, entries) = (writer.to_string(), entries.to_vec());
        blocking(&mut self.0, move |w| w.write(&writer, &entries)).await
    }

    fn set_retention(&mut self, rules: Vec<Retention>) {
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
