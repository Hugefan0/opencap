//! The services a stream can send to, one file each. MQTT is not here: the link of `opentag-north` sends those messages.
//!
//! **To add one:** its connection and its sink in the configuration (`opentag_core::config::streams`), what its target may be
//! (`opentag_streams::shape`), a file here with a [`Sender`], and its line in [`sender_for`]. A sender takes one message at a
//! time and says what the answer of the service means for it ([`SendError`]); the order, the pauses, the outbox and the dead
//! letters are the drain's. It also has a [`probe`](Sender::probe) for a connection that somebody tries before it is used. A
//! database is a [`sql::Database`], and [`sql::SqlSender`] is its sender. What a sender says of an error may have the user name
//! or the password in it, which is taken out for all of them in one place ([`Discreet`]).

mod file;
mod http;
mod kafka;
mod mssql;
mod mysql;
mod nats;
mod postgres;
mod sql;
mod tls;
#[cfg(test)]
mod tls_tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use opentag_core::config::streams::{ConnectionCfg, SinkSpec};
use opentag_core::secrets;
use tokio::runtime::Handle;

use super::out::{Item, SendError, Sender};
use sql::SqlSender;

/// The user name, the password and the token of a connection, by the name of their variable. A sender keeps what it was made
/// with for as long as it runs: a secret that changes later may be the one of another server, which the configuration on disk
/// names already and the running one does not (D-745). An empty one counts as missing.
#[derive(Clone, Default)]
pub struct Secrets(Arc<BTreeMap<String, String>>);

impl Secrets {
    pub fn of(values: BTreeMap<String, String>) -> Self {
        Self(Arc::new(values))
    }

    /// What the node has now for the variables that `connection` names.
    pub fn of_node(connection: &ConnectionCfg) -> Self {
        let value = |name: &str| Some((name.to_string(), secrets::value(name)?));
        Self::of(connection.variables().into_iter().filter_map(value).collect())
    }

    /// A message waits for one that is missing: the variable is the operator's to set.
    pub fn get(&self, name: &str) -> Result<String, String> {
        let value = self.0.get(name).filter(|value| !value.is_empty()).cloned();
        value.ok_or_else(|| format!("the environment variable {name} is not set"))
    }

    /// [`get`](Self::get) for a setting that the configuration's check has made sure of.
    fn required(&self, name: &Option<String>) -> Result<String, String> {
        self.get(name.as_deref().unwrap_or_default())
    }

    /// `text` with none of the secrets in it: servers and libraries repeat what they were given. A short one counts only where
    /// it is not a part of a word, or the letters that are missing would tell it.
    pub fn out_of(&self, text: &str) -> String {
        let mut words: Vec<String> =
            self.0.values().filter(|s| !s.is_empty()).flat_map(|s| [s.clone(), s.escape_debug().to_string()]).collect();
        // the longest first: one may be a part of another
        words.sort_by_key(|word| std::cmp::Reverse(word.len()));
        words.iter().fold(text.to_string(), |text, word| without(word, &text))
    }
}

/// How many characters a secret has that is taken out of the middle of a word too.
const LONG_SECRET: usize = 8;

fn without(secret: &str, text: &str) -> String {
    let long = secret.chars().count() >= LONG_SECRET;
    let mut clean = String::with_capacity(text.len());
    let mut done = 0;
    for (at, _) in text.match_indices(secret) {
        let end = at + secret.len();
        let in_a_word = |next: Option<char>, edge: Option<char>| {
            next.is_some_and(char::is_alphanumeric) && edge.is_some_and(char::is_alphanumeric)
        };
        if long
            || !in_a_word(text[..at].chars().next_back(), secret.chars().next())
                && !in_a_word(text[end..].chars().next(), secret.chars().next_back())
        {
            clean += &text[done..at];
            clean += "***";
            done = end;
        }
    }
    clean + &text[done..]
}

/// A sender that keeps the secrets of its connection to itself. Its texts go into the log, into the dead letters and to
/// everybody who may read the status.
struct Discreet {
    sender: Arc<dyn Sender>,
    secrets: Secrets,
    kind: &'static str,
}

impl Discreet {
    fn clean(&self, text: String) -> String {
        // the kind in front is the engine's own word, and a user is often called like his database
        match text.strip_prefix(self.kind).filter(|rest| rest.starts_with(": ")) {
            Some(rest) => format!("{}{}", self.kind, self.secrets.out_of(rest)),
            None => self.secrets.out_of(&text),
        }
    }
}

impl Sender for Discreet {
    fn send(&self, item: &Item, sink: &SinkSpec) -> Result<(), SendError> {
        self.sender.send(item, sink).map_err(|e| match e {
            SendError::Retry(why) => SendError::Retry(self.clean(why)),
            SendError::Reject(why) => SendError::Reject(self.clean(why)),
            SendError::Declined(why) => SendError::Declined(self.clean(why)),
        })
    }

    fn flush(&self) -> Result<(), String> {
        self.sender.flush().map_err(|why| self.clean(why))
    }

    fn probe(&self, limit: Duration) -> Result<String, String> {
        self.sender.probe(limit).map(|found| self.clean(found)).map_err(|why| self.clean(why))
    }
}

/// The sender of a connection; `None` for MQTT.
pub fn sender_for(connection: &ConnectionCfg, secrets: &Secrets) -> Option<Arc<dyn Sender>> {
    let sender = plain_sender_for(connection, secrets.clone())?;
    Some(Arc::new(Discreet { sender, secrets: secrets.clone(), kind: connection.kind() }))
}

fn plain_sender_for(connection: &ConnectionCfg, secrets: Secrets) -> Option<Arc<dyn Sender>> {
    // the TLS of the whole node; the MQTT link installs it too, and the first one counts
    let _ = rustls::crypto::ring::default_provider().install_default();
    Some(match connection {
        ConnectionCfg::Mqtt(_) => return None,
        ConnectionCfg::Http(c) => Arc::new(http::HttpSender::new(c, secrets)),
        ConnectionCfg::Postgres(c) => Arc::new(SqlSender::new(postgres::Postgres(c.clone(), secrets))),
        ConnectionCfg::Mysql(c) => Arc::new(SqlSender::new(mysql::Mysql(c.clone(), secrets))),
        ConnectionCfg::Sqlserver(c) => Arc::new(SqlSender::new(mssql::SqlServer(c.clone(), secrets))),
        ConnectionCfg::Kafka(c) => Arc::new(kafka::KafkaSender::new(c, secrets)),
        ConnectionCfg::Nats(c) => Arc::new(nats::NatsSender::new(c, secrets)),
        ConnectionCfg::File(c) => Arc::new(file::FileSender::new(c)),
    })
}

/// Wait for a client that is asynchronous, on a thread that may block, and not for longer than `limit`.
pub fn wait<T>(limit: Duration, work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    Handle::current()
        .block_on(async { tokio::time::timeout(limit, work).await })
        .unwrap_or_else(|_| Err(no_answer(limit)))
}

pub fn no_answer(limit: Duration) -> String {
    format!("there was no answer within {} seconds", limit.as_secs_f32())
}

/// An error and what is behind it, as one line: many clients say no more than "connection error" at the top.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut line = error.to_string();
    let mut next = error.source();
    while let Some(cause) = next {
        let text = cause.to_string();
        if !line.contains(&text) {
            line.push_str(": ");
            line.push_str(&text);
        }
        next = cause.source();
    }
    line
}

/// A timeout of the configuration.
fn millis(ms: i64) -> Duration {
    Duration::from_millis(ms.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A connection of each kind that has a sender, to nowhere.
    fn connections() -> Vec<ConnectionCfg> {
        [
            json!({"type": "http", "base_url": "http://127.0.0.1:1"}),
            json!({"type": "postgres", "host": "127.0.0.1", "port": 1, "database": "d", "user_env": "U"}),
            json!({"type": "mysql", "host": "127.0.0.1", "port": 1, "database": "d", "user_env": "U"}),
            json!({"type": "sqlserver", "host": "127.0.0.1", "port": 1, "database": "d", "user_env": "U"}),
            json!({"type": "kafka", "brokers": ["127.0.0.1:1"]}),
            json!({"type": "nats", "servers": ["nats://127.0.0.1:1"]}),
            json!({"type": "file", "directory": "/nowhere"}),
        ]
        .map(|c| serde_json::from_value(c).unwrap())
        .into()
    }

    #[test]
    fn every_connection_but_mqtt_has_a_sender_and_it_takes_no_message_of_another_sink() {
        let mqtt = serde_json::from_value(json!({"type": "mqtt", "connection": "c", "topic": "t"})).unwrap();
        for connection in connections() {
            let sender = sender_for(&connection, &Secrets::default())
                .unwrap_or_else(|| panic!("{} has no sender", connection.kind()));
            match sender.send(&Item::sample("t", b"{}"), &mqtt) {
                Err(SendError::Reject(why)) => assert!(why.contains("not part of the project"), "{why}"),
                other => panic!("{}: {other:?}", connection.kind()),
            }
        }
        let broker = serde_json::from_value(json!({"type": "mqtt", "host": "127.0.0.1"})).unwrap();
        assert!(sender_for(&broker, &Secrets::default()).is_none());
    }

    #[test]
    fn a_connection_keeps_the_secrets_that_the_node_had_when_it_was_opened() {
        let connection = json!({"type": "postgres", "host": "127.0.0.1", "database": "d", "user_env": "OPENTAG_TEST_EMPTY_VAR",
                                "password_env": "OPENTAG_TEST_FULL_VAR"});
        std::env::set_var("OPENTAG_TEST_EMPTY_VAR", "");
        std::env::set_var("OPENTAG_TEST_FULL_VAR", "of this server");
        let node = Secrets::of_node(&serde_json::from_value(connection).unwrap());
        std::env::set_var("OPENTAG_TEST_FULL_VAR", "of the next server");
        assert_eq!(node.required(&Some("OPENTAG_TEST_FULL_VAR".into())).as_deref(), Ok("of this server"));
        let missing = |name: &str| format!("the environment variable {name} is not set");
        assert_eq!(node.get("OPENTAG_TEST_EMPTY_VAR"), Err(missing("OPENTAG_TEST_EMPTY_VAR")));
        assert_eq!(node.get("PATH"), Err(missing("PATH")), "a variable that the connection does not name");
    }

    #[test]
    fn no_secret_is_in_the_text() {
        let text = r#"login of "the-user" with "s3cret-and-more" and "a\"b" failed, too: xs3cret-and-morex"#;
        let secrets = |values: &[&str]| Secrets::of(values.iter().map(|v| (v.to_string(), v.to_string())).collect());
        let clean = secrets(&["s3cret", "s3cret-and-more", "the-user", "a\"b", ""]).out_of(text);
        assert_eq!(clean, r#"login of "***" with "***" and "***" failed, too: x***x"#);
        // a short one is no part of another word, whatever it is made of
        let clean = secrets(&["a", "in"]).out_of("cannot log in as \"a\": again a timeout inside of 5 s, a");
        assert_eq!(clean, "cannot log *** as \"***\": again *** timeout inside of 5 s, ***");
        assert_eq!(secrets(&["-x-"]).out_of("a-x-b"), "a***b");
    }

    #[test]
    fn a_server_that_repeats_the_user_name_does_not_tell_it_to_everybody() {
        use std::io::{Read, Write};
        // a PostgreSQL that refuses every login in its usual words
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let mut client = client.unwrap();
                let _ = client.read(&mut [0; 1024]);
                let says = b"SFATAL\0C28P01\0Mpassword authentication failed for user \"postgres\"\0\0";
                let mut answer = vec![b'E'];
                answer.extend((says.len() as u32 + 4).to_be_bytes());
                answer.extend(says);
                let _ = client.write_all(&answer);
            }
        });
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let _guard = rt.enter();
        let connection = json!({"type": "postgres", "host": "127.0.0.1", "port": port, "database": "d", "tls": false,
                                "user_env": "U", "password_env": "P"});
        let secrets = Secrets::of([("U".into(), "postgres".into()), ("P".into(), "s3cret".into())].into());
        let sender = sender_for(&serde_json::from_value(connection).unwrap(), &secrets).unwrap();
        let sink = json!({"type": "sql", "connection": "c", "statement": "INSERT INTO t VALUES (1)"});
        let sent = sender.send(&Item::sample("t", b"{}"), &serde_json::from_value(sink).unwrap()).unwrap_err();
        for text in [sent.into_text(), sender.probe(Duration::from_secs(5)).unwrap_err()] {
            assert!(text.starts_with("postgres: ") && text.contains("failed for user \"***\""), "{text}");
        }
    }

    #[test]
    fn an_error_is_shown_with_its_causes_and_none_of_them_twice() {
        #[derive(Debug)]
        struct E(&'static str, Option<Box<E>>);
        impl std::fmt::Display for E {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.0)
            }
        }
        impl std::error::Error for E {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.1.as_deref().map(|e| e as _)
            }
        }
        let refused = E("io", Some(Box::new(E("connection refused", None))));
        let e = E("connection error: io", Some(Box::new(refused)));
        assert_eq!(with_causes(&e), "connection error: io: connection refused");
    }
}
