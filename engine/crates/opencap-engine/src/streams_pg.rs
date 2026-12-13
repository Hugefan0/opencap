//! The SQL sink of the output streams (RFC 0006 §6): one statement per message on a PostgreSQL connection.
//!
//! Delivery, with the outbox in front of it:
//!
//! - The drain gives the sender a batch of messages and then calls [`Sender::flush`]. The sender runs the whole batch
//!   in **one transaction** and commits it in `flush`, so the rows of a batch appear together or not at all, and a
//!   batch costs one commit, not one per message.
//! - Each message runs under its own `SAVEPOINT`: a message the database refuses for what it is (SQLSTATE class 22
//!   data or 23 constraint) is rolled back alone and becomes a dead letter; the rest of the batch goes on.
//! - A lost connection, a stopped server, a timeout or a statement that is wrong (a missing table, a syntax error)
//!   keeps the message at the head of the outbox and is tried again; the cause shows in the connection's status.
//!   What was in the open transaction when the connection was lost is written again: delivery is **at least once**
//!   (a crash between the commit and the outbox delete repeats a batch), and `$n` can be `_key`, the message's stable
//!   key, so a statement with `ON CONFLICT (key) DO NOTHING` makes it exactly once.
//! - Every parameter is sent as text; the statement casts it (`$1::timestamptz`, `$2::double precision`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use opencap_core::config::streams::{ConnectionCfg, SinkSpec};
use opencap_datalogger::sink::postgres::{described, refuses_rows, tls_connector};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio_postgres::config::SslMode;
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{Client, Config, NoTls, Statement};

use crate::streams_out::{Item, SendError, Sender};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

struct Session {
    client: Client,
    connection: tokio::task::JoinHandle<()>,
    /// Statements prepared on this connection, by their text.
    prepared: HashMap<String, Statement>,
    /// A transaction is open and holds `pending` messages.
    in_tx: bool,
    pending: usize,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

pub struct PgSender {
    handle: Handle,
    host: String,
    port: u16,
    database: String,
    user_env: String,
    password_env: Option<String>,
    tls: bool,
    ca_file: Option<String>,
    statement_timeout_ms: i64,
    sinks: Arc<RwLock<HashMap<String, SinkSpec>>>,
    session: Mutex<Option<Session>>,
    /// The connection was lost with messages in the open transaction: the batch must be written again.
    lost: Mutex<Option<String>>,
}

impl PgSender {
    /// Call from inside the runtime: the sender keeps its handle to drive the database client from the drain's
    /// blocking threads.
    pub fn new(cfg: &ConnectionCfg, sinks: Arc<RwLock<HashMap<String, SinkSpec>>>) -> Option<PgSender> {
        let ConnectionCfg::Postgres {
            host,
            port,
            database,
            user_env,
            password_env,
            tls,
            ca_file,
            statement_timeout_ms,
        } = cfg
        else {
            return None;
        };
        // the node's TLS provider (the MQTT link and the HTTP sink install it too)
        let _ = rustls::crypto::ring::default_provider().install_default();
        Some(PgSender {
            handle: Handle::try_current().ok()?,
            host: host.clone(),
            port: *port,
            database: database.clone(),
            user_env: user_env.clone(),
            password_env: password_env.clone(),
            tls: *tls,
            ca_file: ca_file.clone(),
            statement_timeout_ms: *statement_timeout_ms,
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
        config
            .host(&self.host)
            .port(self.port)
            .dbname(&self.database)
            .user(variable(&self.user_env)?)
            .connect_timeout(CONNECT_TIMEOUT)
            .application_name("opencap-streams");
        if let Some(name) = &self.password_env {
            config.password(variable(name)?);
        }
        let retry = |e: tokio_postgres::Error| SendError::Retry(described(&e));
        if self.tls {
            config.ssl_mode(SslMode::Require);
            let connector = tls_connector(self.ca_file.as_deref()).map_err(|e| SendError::Retry(e.to_string()))?;
            let (client, connection) = config.connect(connector).await.map_err(retry)?;
            Ok(Session {
                client,
                connection: tokio::spawn(async move { drop(connection.await) }),
                prepared: HashMap::new(),
                in_tx: false,
                pending: 0,
            })
        } else {
            config.ssl_mode(SslMode::Disable);
            let (client, connection) = config.connect(NoTls).await.map_err(retry)?;
            Ok(Session {
                client,
                connection: tokio::spawn(async move { drop(connection.await) }),
                prepared: HashMap::new(),
                in_tx: false,
                pending: 0,
            })
        }
    }

    /// The session, made when there is none or the last one is closed. A closed session that held messages makes
    /// the batch be written again (`lost`).
    async fn session(&self, slot: &mut Option<Session>) -> Result<(), SendError> {
        if let Some(s) = slot.as_ref() {
            if s.client.is_closed() {
                let lost = slot.take().filter(|s| s.pending > 0).map(|s| s.pending);
                if let Some(n) = lost {
                    *self.lost.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(format!("the connection was lost with {n} messages not yet committed"));
                }
            }
        }
        if slot.is_none() {
            *slot = Some(self.connect().await?);
        }
        Ok(())
    }

    async fn run(&self, item: &Item, spec: (&str, &[String])) -> Result<(), SendError> {
        let (statement, names) = spec;
        let params = bind(item, names)?;
        let mut taken = self.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        let result = self.run_on(&mut taken, statement, &params).await;
        // after a refused message the connection is fine; after anything else it is made anew
        let keep = !matches!(&result, Err(SendError::Retry(_)));
        if keep {
            *self.session.lock().unwrap_or_else(|e| e.into_inner()) = taken;
        } else if let Some(s) = taken {
            if s.pending > 0 {
                *self.lost.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(format!("the connection was dropped with {} messages not yet committed", s.pending));
            }
        }
        result
    }

    async fn run_on(
        &self,
        slot: &mut Option<Session>,
        statement: &str,
        params: &[Option<String>],
    ) -> Result<(), SendError> {
        self.session(slot).await?;
        let s = slot.as_mut().expect("a session");
        let retry = |e: tokio_postgres::Error| SendError::Retry(described(&e));
        if !s.in_tx {
            s.client
                .batch_execute(&format!("BEGIN; SET LOCAL statement_timeout = {}", self.statement_timeout_ms))
                .await
                .map_err(retry)?;
            s.in_tx = true;
        }
        let prepared = match s.prepared.get(statement) {
            Some(p) => p.clone(),
            None => {
                let types = vec![Type::TEXT; params.len()];
                let p = s.client.prepare_typed(statement, &types).await.map_err(retry)?;
                s.prepared.insert(statement.to_string(), p.clone());
                p
            }
        };
        s.client.batch_execute("SAVEPOINT opencap_msg").await.map_err(retry)?;
        let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
        match s.client.execute(&prepared, &refs).await {
            Ok(_) => {
                s.client.batch_execute("RELEASE SAVEPOINT opencap_msg").await.map_err(retry)?;
                s.pending += 1;
                Ok(())
            }
            Err(e) => {
                let refused = e.code().is_some_and(|c| refuses_rows(c.code()));
                // the transaction is aborted until the savepoint is rolled back; a failure to do even that means the
                // connection is gone
                if s.client.batch_execute("ROLLBACK TO SAVEPOINT opencap_msg").await.is_err() {
                    return Err(retry(e));
                }
                if refused {
                    Err(SendError::Reject(described(&e)))
                } else {
                    Err(retry(e))
                }
            }
        }
    }

    async fn commit(&self) -> Result<(), SendError> {
        let lost = self.lost.lock().unwrap_or_else(|e| e.into_inner()).take();
        let taken = self.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(mut s) = taken else {
            return match lost {
                Some(why) => Err(SendError::Retry(why)),
                None => Ok(()),
            };
        };
        if let Some(why) = lost {
            // the earlier messages of this batch are not in this session: all of them are written again
            drop(s);
            return Err(SendError::Retry(why));
        }
        if !s.in_tx {
            *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
            return Ok(());
        }
        match s.client.batch_execute("COMMIT").await {
            Ok(()) => {
                s.in_tx = false;
                s.pending = 0;
                *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
                Ok(())
            }
            // a deferred constraint speaks up here, and a lost connection: the batch is written again
            Err(e) => Err(SendError::Retry(described(&e))),
        }
    }
}

impl Sender for PgSender {
    fn send(&self, item: &Item) -> Result<(), SendError> {
        let sink = self.sinks.read().unwrap_or_else(|e| e.into_inner()).get(&item.env.stream).cloned();
        let Some(SinkSpec::Sql { statement, params, .. }) = sink else {
            return Err(SendError::Reject(format!(
                "the stream {:?} is not part of the project any more",
                item.env.stream
            )));
        };
        self.handle.block_on(self.run(item, (&statement, &params)))
    }

    fn flush(&self) -> Result<(), SendError> {
        self.handle.block_on(tokio::time::timeout(Duration::from_secs(60), self.commit())).unwrap_or_else(|_| {
            *self.session.lock().unwrap_or_else(|e| e.into_inner()) = None;
            Err(SendError::Retry("postgres: the commit timed out".into()))
        })
    }
}

/// The text of each parameter: a field of the shaped JSON object (`a.b` reaches into an object), or one of `_key`,
/// `_stream`, `_at`. A missing field or a message that is not a JSON object is refused for good: the message can never
/// fit this statement.
pub fn bind(item: &Item, names: &[String]) -> Result<Vec<Option<String>>, SendError> {
    let needs_body = names.iter().any(|n| !n.starts_with('_'));
    let body: Value = if needs_body {
        match serde_json::from_slice(&item.payload) {
            Ok(v @ Value::Object(_)) => v,
            Ok(_) => return Err(SendError::Reject("the shaped message is not a JSON object".into())),
            Err(e) => return Err(SendError::Reject(format!("the shaped message is not JSON: {e}"))),
        }
    } else {
        Value::Null
    };
    names
        .iter()
        .map(|name| match name.as_str() {
            "_key" => Ok(Some(item.key.clone())),
            "_stream" => Ok(Some(item.env.stream.clone())),
            "_at" => Ok(Some(item.env.at.clone())),
            path => {
                let mut v = &body;
                for part in path.split('.') {
                    v = v
                        .get(part)
                        .ok_or_else(|| SendError::Reject(format!("the shaped message has no field {path:?}")))?;
                }
                Ok(match v {
                    Value::Null => None,
                    Value::String(s) => Some(s.clone()),
                    Value::Bool(b) => Some(b.to_string()),
                    Value::Number(n) => Some(n.to_string()),
                    other => Some(other.to_string()),
                })
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams_out::Envelope;

    fn item(payload: &str) -> Item {
        Item {
            id: 7,
            target: "sql".into(),
            env: Envelope {
                stream: "to-db".into(),
                at: "2026-12-01T10:00:00.200Z".into(),
                dead_max: 10,
                ..Default::default()
            },
            payload: payload.as_bytes().to_vec(),
            key: "to-db:node:7".into(),
        }
    }

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parameters_are_fields_of_the_shaped_object_or_the_messages_own_names() {
        let it = item(r#"{"tag":"Plant/P1/LEVEL","value":12.5,"ok":true,"gone":null,"q":{"a":[1,2]},"s":{"n":"x"}}"#);
        let got = bind(&it, &names(&["tag", "value", "ok", "gone", "q", "s.n", "_key", "_stream", "_at"])).unwrap();
        assert_eq!(
            got,
            vec![
                Some("Plant/P1/LEVEL".to_string()),
                Some("12.5".to_string()),
                Some("true".to_string()),
                None,
                Some(r#"{"a":[1,2]}"#.to_string()),
                Some("x".to_string()),
                Some("to-db:node:7".to_string()),
                Some("to-db".to_string()),
                Some("2026-12-01T10:00:00.200Z".to_string()),
            ]
        );
    }

    #[test]
    fn a_message_that_cannot_fit_the_statement_is_refused_for_good() {
        let reject = |payload: &str, n: &[&str]| matches!(bind(&item(payload), &names(n)), Err(SendError::Reject(_)));
        assert!(reject("not json", &["a"]));
        assert!(reject("[1,2]", &["a"]));
        assert!(reject(r#"{"a":1}"#, &["b"]));
        assert!(reject(r#"{"a":1}"#, &["a.b"]));
        // the message's own names need no body
        assert!(bind(&item("not json"), &names(&["_key"])).is_ok());
    }
}
