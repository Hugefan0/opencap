//! The SQL sink of the output streams for MySQL and MariaDB (RFC 0006 §6): one statement per message, delivered as
//! [`crate::streams_pg`] does for PostgreSQL.
//!
//! - The messages of a batch run in **one transaction**, committed in `flush` before they leave the outbox; each
//!   message runs under a `SAVEPOINT`.
//! - What the database refuses for what it is (a duplicate key, a NOT NULL, a value out of range or too long, a CHECK,
//!   a foreign key) is rolled back alone and becomes a dead letter; the rest of the batch goes on.
//! - A lost connection, a stopped server, a deadlock (the server rolled the transaction back), a timeout, a missing
//!   table or a wrong statement **waits**: the message stays at the head of the outbox and is tried again.
//! - Delivery is at least once; `INSERT ... ON DUPLICATE KEY UPDATE` (or `INSERT IGNORE`) on a unique column filled
//!   from `_key` makes it exactly once.
//! - **No TLS yet**: the library's TLS support bundles a CA list under a licence the project's gate has not accepted, so a MySQL
//!   connection is plain TCP (`tls: false` must be set on purpose; use a closed network or a tunnel).
//! - The placeholders are `?`; every parameter is sent as text, so the statement casts it (`CAST(? AS DATETIME(3))`).
//!   Run the database in strict mode (`STRICT_TRANS_TABLES`, the default of MySQL 5.7 and later) so that a value that
//!   does not fit is refused instead of changed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Error, OptsBuilder, Params, Value};
use opencap_core::config::streams::{ConnectionCfg, SinkSpec};
use tokio::runtime::Handle;

use crate::streams_out::{Item, SendError, Sender};
use crate::streams_pg::bind;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

struct Session {
    conn: Conn,
    in_tx: bool,
    pending: usize,
}

pub struct MysqlSender {
    handle: Handle,
    host: String,
    port: u16,
    database: String,
    user_env: String,
    password_env: Option<String>,
    tls: bool,
    timeout: Duration,
    sinks: Arc<RwLock<HashMap<String, SinkSpec>>>,
    session: Mutex<Option<Session>>,
    lost: Mutex<Option<String>>,
}

/// SQL errors that are about the message itself, not the server: the message is a dead letter.
fn refuses_row(code: u16) -> bool {
    matches!(
        code,
        1048   // column cannot be null
        | 1062 // duplicate entry
        | 1263 // data truncated (null into NOT NULL)
        | 1264 // out of range
        | 1265 // data truncated
        | 1292 // incorrect datetime value
        | 1366 // incorrect value for a column
        | 1406 // data too long
        | 1451 | 1452 // foreign key
        | 3819 | 4025 // check constraint
    )
}

fn described(e: &Error) -> String {
    match e {
        Error::Server(s) => format!("mysql: {} ({}, SQLSTATE {})", s.message, s.code, s.state),
        other => format!("mysql: {other}"),
    }
}

impl MysqlSender {
    pub fn new(cfg: &ConnectionCfg, sinks: Arc<RwLock<HashMap<String, SinkSpec>>>) -> Option<MysqlSender> {
        let ConnectionCfg::Mysql { host, port, database, user_env, password_env, tls, statement_timeout_ms, .. } = cfg
        else {
            return None;
        };
        let _ = rustls::crypto::ring::default_provider().install_default();
        Some(MysqlSender {
            handle: Handle::try_current().ok()?,
            host: host.clone(),
            port: *port,
            database: database.clone(),
            user_env: user_env.clone(),
            password_env: password_env.clone(),
            tls: *tls,
            timeout: Duration::from_millis(u64::try_from(*statement_timeout_ms).unwrap_or(30_000)),
            sinks,
            session: Mutex::new(None),
            lost: Mutex::new(None),
        })
    }

    async fn connect(&self) -> Result<Session, SendError> {
        let variable = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| SendError::Retry(format!("the environment variable {name} is not set")))
        };
        let mut opts = OptsBuilder::default()
            .ip_or_hostname(self.host.clone())
            .tcp_port(self.port)
            .db_name(Some(self.database.clone()))
            .user(Some(variable(&self.user_env)?))
            // the statement text and the parameters are ours; a prepared statement cache is not needed
            .stmt_cache_size(0);
        if let Some(name) = &self.password_env {
            opts = opts.pass(Some(variable(name)?));
        }
        if self.tls {
            // refused when the project is loaded; a node that was handed such a connection anyway does not connect
            return Err(SendError::Retry(
                "mysql: TLS is not built into this version (connections.<name>.tls: false is the setting)".into(),
            ));
        }
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, Conn::new(opts))
            .await
            .map_err(|_| SendError::Retry("mysql: the connection timed out".into()))?
            .map_err(|e| SendError::Retry(described(&e)))?;
        Ok(Session { conn, in_tx: false, pending: 0 })
    }

    fn note_lost(&self, pending: usize) {
        if pending > 0 {
            *self.lost.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(format!("the connection was dropped with {pending} messages not yet committed"));
        }
    }

    async fn run(&self, item: &Item, statement: &str, names: &[String]) -> Result<(), SendError> {
        let params = bind(item, names)?;
        let mut taken = self.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        let result = self.run_on(&mut taken, statement, &params).await;
        // after a refused message the connection is fine; after anything else it is made anew
        match (&result, taken) {
            (Err(SendError::Retry(_)), Some(s)) => self.note_lost(s.pending),
            (_, kept) => *self.session.lock().unwrap_or_else(|e| e.into_inner()) = kept,
        }
        result
    }

    async fn run_on(
        &self,
        slot: &mut Option<Session>,
        statement: &str,
        params: &[Option<String>],
    ) -> Result<(), SendError> {
        if slot.is_none() {
            *slot = Some(self.connect().await?);
        }
        let s = slot.as_mut().expect("a session");
        let retry = |e: Error| SendError::Retry(described(&e));
        let limit = self.timeout;
        let timed = |what: &'static str| move |_| SendError::Retry(format!("mysql: {what} timed out"));
        if !s.in_tx {
            tokio::time::timeout(limit, s.conn.query_drop("START TRANSACTION"))
                .await
                .map_err(timed("START TRANSACTION"))?
                .map_err(retry)?;
            s.in_tx = true;
        }
        tokio::time::timeout(limit, s.conn.query_drop("SAVEPOINT opencap_msg"))
            .await
            .map_err(timed("SAVEPOINT"))?
            .map_err(retry)?;
        let values: Vec<Value> =
            params.iter().map(|p| p.as_ref().map_or(Value::NULL, |t| Value::Bytes(t.clone().into_bytes()))).collect();
        let run = tokio::time::timeout(limit, s.conn.exec_drop(statement, Params::Positional(values))).await;
        match run {
            Ok(Ok(())) => {
                s.pending += 1;
                Ok(())
            }
            Ok(Err(Error::Server(e))) if refuses_row(e.code) => {
                // the statement failed on its own: back to the savepoint, and the message is a dead letter
                match tokio::time::timeout(limit, s.conn.query_drop("ROLLBACK TO SAVEPOINT opencap_msg")).await {
                    Ok(Ok(())) => Err(SendError::Reject(described(&Error::Server(e)))),
                    _ => Err(SendError::Retry(described(&Error::Server(e)))),
                }
            }
            Ok(Err(e)) => {
                // a wrong statement, a missing table, a deadlock: roll back to the savepoint if the server still has
                // the transaction; the caller drops the session on a retry anyway
                Err(retry(e))
            }
            Err(_) => Err(SendError::Retry("mysql: the statement timed out".into())),
        }
    }

    async fn commit(&self) -> Result<(), SendError> {
        let lost = self.lost.lock().unwrap_or_else(|e| e.into_inner()).take();
        let taken = self.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(mut s) = taken else {
            return lost.map_or(Ok(()), |why| Err(SendError::Retry(why)));
        };
        if let Some(why) = lost {
            return Err(SendError::Retry(why));
        }
        if !s.in_tx {
            *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
            return Ok(());
        }
        match tokio::time::timeout(self.timeout, s.conn.query_drop("COMMIT")).await {
            Ok(Ok(())) => {
                s.in_tx = false;
                s.pending = 0;
                *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
                Ok(())
            }
            Ok(Err(e)) => Err(SendError::Retry(described(&e))),
            Err(_) => Err(SendError::Retry("mysql: the commit timed out".into())),
        }
    }
}

impl Sender for MysqlSender {
    fn send(&self, item: &Item) -> Result<(), SendError> {
        let sink = self.sinks.read().unwrap_or_else(|e| e.into_inner()).get(&item.env.stream).cloned();
        let Some(SinkSpec::Sql { statement, params, .. }) = sink else {
            return Err(SendError::Reject(format!(
                "the stream {:?} is not part of the project any more",
                item.env.stream
            )));
        };
        self.handle.block_on(self.run(item, &statement, &params))
    }

    fn flush(&self) -> Result<(), SendError> {
        self.handle.block_on(tokio::time::timeout(Duration::from_secs(60), self.commit())).unwrap_or_else(|_| {
            *self.session.lock().unwrap_or_else(|e| e.into_inner()) = None;
            Err(SendError::Retry("mysql: the commit timed out".into()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_database_says_about_the_row_is_told_from_what_it_says_about_itself() {
        for refused in [1048, 1062, 1264, 1292, 1366, 1406, 1451, 1452, 3819, 4025] {
            assert!(refuses_row(refused), "{refused}");
        }
        // 1146 no such table, 1054 unknown column, 1064 syntax, 1205 lock wait, 1213 deadlock, 2006 gone away
        for waits in [1146, 1054, 1064, 1205, 1213, 2006, 1045, 1049] {
            assert!(!refuses_row(waits), "{waits}");
        }
    }
}
