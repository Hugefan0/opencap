//! The SQL sink of the output streams for Microsoft SQL Server (RFC 0006 §6), natively over TDS (no ODBC driver to install):
//! one statement per message, delivered as [`crate::streams_pg`] does for PostgreSQL.
//!
//! - The messages of a batch run in **one transaction** (`BEGIN TRANSACTION`), committed in `flush` before they leave the
//!   outbox; each message runs after a `SAVE TRANSACTION`.
//! - What the database refuses for what it is (a duplicate key, a NOT NULL, a CHECK or foreign key, a value that does not
//!   convert, is out of range or does not fit) is rolled back to the savepoint alone and becomes a dead letter; the rest
//!   of the batch goes on.
//! - A lost connection, a stopped server, a deadlock victim, a timeout, a missing table or a wrong statement **waits**.
//! - Delivery is at least once; a `MERGE` or `IF NOT EXISTS` on a unique column filled from `_key` makes it exactly once.
//! - The placeholders are `@P1`, `@P2`, ...; every parameter is sent as text (`nvarchar`), so the statement converts it
//!   (`CAST(@P2 AS datetime2)`, `CAST(@P3 AS float)`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use opencap_core::config::streams::{ConnectionCfg, SinkSpec};
use tiberius::{error::Error as TdsError, AuthMethod, Client, Config, EncryptionLevel, ToSql};
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::streams_out::{Item, SendError, Sender};
use crate::streams_pg::bind;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

struct Session {
    client: Client<Compat<TcpStream>>,
    in_tx: bool,
    pending: usize,
}

pub struct MssqlSender {
    handle: Handle,
    host: String,
    port: u16,
    database: String,
    user_env: String,
    password_env: Option<String>,
    tls: bool,
    ca_file: Option<String>,
    trust_cert: bool,
    timeout: Duration,
    sinks: Arc<RwLock<HashMap<String, SinkSpec>>>,
    session: Mutex<Option<Session>>,
    lost: Mutex<Option<String>>,
}

/// SQL Server errors that are about the message itself, not the server: the message is a dead letter.
fn refuses_row(code: u32) -> bool {
    matches!(
        code,
        220     // arithmetic overflow for the data type
        | 241   // conversion of a character string to a date and time failed
        | 242   // the conversion to datetime resulted in an out-of-range value
        | 245   // conversion failed
        | 515   // cannot insert NULL
        | 547   // a CHECK or FOREIGN KEY constraint conflicted
        | 2601  // duplicate key row in a unique index
        | 2627  // violation of a UNIQUE or PRIMARY KEY constraint
        | 2628  // string or binary data would be truncated
        | 8114  // error converting a data type
        | 8115  // arithmetic overflow converting an expression to a data type
        | 8152 // string or binary data would be truncated
    )
}

fn described(e: &TdsError) -> String {
    match e {
        TdsError::Server(s) => format!("sqlserver: {} ({}, state {})", s.message(), s.code(), s.state()),
        other => format!("sqlserver: {other}"),
    }
}

impl MssqlSender {
    pub fn new(cfg: &ConnectionCfg, sinks: Arc<RwLock<HashMap<String, SinkSpec>>>) -> Option<MssqlSender> {
        let ConnectionCfg::Sqlserver {
            host,
            port,
            database,
            user_env,
            password_env,
            tls,
            ca_file,
            trust_server_certificate,
            statement_timeout_ms,
        } = cfg
        else {
            return None;
        };
        Some(MssqlSender {
            handle: Handle::try_current().ok()?,
            host: host.clone(),
            port: *port,
            database: database.clone(),
            user_env: user_env.clone(),
            password_env: password_env.clone(),
            tls: *tls,
            ca_file: ca_file.clone(),
            trust_cert: *trust_server_certificate,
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
        let mut config = Config::new();
        config.host(&self.host);
        config.port(self.port);
        config.database(&self.database);
        config.application_name("opencap-streams");
        let password = self.password_env.as_deref().map(variable).transpose()?.unwrap_or_default();
        config.authentication(AuthMethod::sql_server(variable(&self.user_env)?, password));
        if self.tls {
            config.encryption(EncryptionLevel::Required);
            if self.trust_cert {
                config.trust_cert();
            } else if let Some(ca) = &self.ca_file {
                config.trust_cert_ca(ca.clone());
            }
        } else {
            // only the login is encrypted, with a certificate nobody checks (SQL Server makes a self-signed one); the data
            // is not encrypted at all: a server on the same machine or a closed network
            config.encryption(EncryptionLevel::Off);
            config.trust_cert();
        }
        let retry = |e: TdsError| SendError::Retry(described(&e));
        let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(config.get_addr()))
            .await
            .map_err(|_| SendError::Retry("sqlserver: the connection timed out".into()))?
            .map_err(|e| SendError::Retry(format!("sqlserver: {}:{}: {e}", self.host, self.port)))?;
        let _ = tcp.set_nodelay(true);
        let client = tokio::time::timeout(CONNECT_TIMEOUT, Client::connect(config, tcp.compat_write()))
            .await
            .map_err(|_| SendError::Retry("sqlserver: the login timed out".into()))?
            .map_err(retry)?;
        Ok(Session { client, in_tx: false, pending: 0 })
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

    /// A control statement of the transaction, as a plain batch: the transaction belongs to the connection, not to the
    /// call that began it.
    async fn batch(&self, s: &mut Session, sql: &str) -> Result<(), TdsError> {
        match tokio::time::timeout(self.timeout, async { s.client.simple_query(sql).await?.into_results().await }).await
        {
            Ok(r) => r.map(|_| ()),
            Err(_) => Err(TdsError::Io {
                kind: std::io::ErrorKind::TimedOut,
                message: format!("{} timed out", sql.split_whitespace().next().unwrap_or("the batch")),
            }),
        }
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
        let retry = |e: TdsError| SendError::Retry(described(&e));
        if !s.in_tx {
            self.batch(s, "BEGIN TRANSACTION").await.map_err(retry)?;
            s.in_tx = true;
        }
        self.batch(s, "SAVE TRANSACTION opencap_msg").await.map_err(retry)?;
        let refs: Vec<&dyn ToSql> = params.iter().map(|p| p as &dyn ToSql).collect();
        let run = tokio::time::timeout(self.timeout, s.client.execute(statement, &refs)).await;
        match run {
            Ok(Ok(_)) => {
                s.pending += 1;
                Ok(())
            }
            Ok(Err(TdsError::Server(e))) if refuses_row(e.code()) => {
                let err = TdsError::Server(e);
                // the statement failed on its own: back to the savepoint, and the message is a dead letter; a failure to
                // do even that means the transaction is gone
                match self.batch(s, "ROLLBACK TRANSACTION opencap_msg").await {
                    Ok(()) => Err(SendError::Reject(described(&err))),
                    Err(_) => Err(SendError::Retry(described(&err))),
                }
            }
            Ok(Err(e)) => Err(retry(e)),
            Err(_) => Err(SendError::Retry("sqlserver: the statement timed out".into())),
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
        match self.batch(&mut s, "COMMIT TRANSACTION").await {
            Ok(()) => {
                s.in_tx = false;
                s.pending = 0;
                *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
                Ok(())
            }
            Err(e) => Err(SendError::Retry(described(&e))),
        }
    }
}

impl Sender for MssqlSender {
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
            Err(SendError::Retry("sqlserver: the commit timed out".into()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_database_says_about_the_row_is_told_from_what_it_says_about_itself() {
        for refused in [220, 241, 242, 245, 515, 547, 2601, 2627, 2628, 8114, 8115, 8152] {
            assert!(refuses_row(refused), "{refused}");
        }
        // 208 invalid object name, 207 invalid column, 102 syntax, 1205 deadlock victim, 18456 login failed, 4060 database
        for waits in [208, 207, 102, 1205, 18456, 4060, 53, 10054] {
            assert!(!refuses_row(waits), "{waits}");
        }
    }
}
