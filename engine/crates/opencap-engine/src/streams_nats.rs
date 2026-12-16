//! The NATS sink of the output streams (RFC 0006 §6): one JetStream message per stream message.
//!
//! Delivery, with the outbox in front of it:
//!
//! - A message leaves the outbox only after the JetStream **stream that stores it has acknowledged it** (`PublishAck`).
//!   There is no plain core publish: it has no answer, so the outbox could not tell a delivered message from a lost one
//!   (D-561). A subject that no stream captures gets no answer at all ("no responders"), which waits like a stopped server.
//! - Each message is published and acknowledged before the next one goes out, so the stream stores them in the outbox's
//!   order, and a failure at message *n* leaves *n* at the head of the outbox and everything before it acknowledged.
//! - A message with no key of its own carries `Nats-Msg-Id: <stream>:<instance>:<outbox row id>@<frame time>`, the same at every retry:
//!   the server drops a repeat inside its duplicate window (two minutes by default), so a message whose acknowledgement was
//!   lost is not stored twice. A key the shape chose is sent as `Opencap-Key` and takes no part in this (a script's key is
//!   rarely unique, and the server would silently discard the second message of a pair).
//! - What waits: a server that is away, a timeout, a refused login, a subject no stream stores, a full or failing stream.
//!   What is rejected for good (a dead letter): a message the server's `max_payload` or the stream's `max_msg_size` cannot take.
//! - TLS (rustls with ring, certificates verified against `ca_file` or the system's authorities), a token or a user and
//!   password from environment variables. The credentials are read at each connect and never stored or logged.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_nats::jetstream::{self, context::PublishErrorKind, ErrorCode};
use async_nats::{ConnectOptions, Event, HeaderMap};
use opencap_core::config::streams::{nats_subject_ok, ConnectionCfg, NatsAuth, SinkSpec};
use tokio::runtime::Handle;

use crate::streams_out::{Item, SendError, Sender};

#[derive(Clone)]
struct Session {
    client: async_nats::Client,
    js: jetstream::Context,
}

pub struct NatsSender {
    handle: Handle,
    servers: Vec<String>,
    tls: bool,
    ca_file: Option<String>,
    auth: NatsAuth,
    token_env: Option<String>,
    user_env: Option<String>,
    password_env: Option<String>,
    timeout: Duration,
    sinks: Arc<RwLock<HashMap<String, SinkSpec>>>,
    session: Mutex<Option<Session>>,
    /// The last thing the server complained about (an authorization violation, a permissions violation): the reason a
    /// publish that gets no answer is given.
    server_said: Arc<Mutex<Option<String>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl NatsSender {
    /// Call from inside the runtime: the sender keeps its handle to drive the client from the drain's blocking threads.
    pub fn new(cfg: &ConnectionCfg, sinks: Arc<RwLock<HashMap<String, SinkSpec>>>) -> Option<NatsSender> {
        let ConnectionCfg::Nats { servers, tls, ca_file, auth, token_env, user_env, password_env, timeout_ms } = cfg
        else {
            return None;
        };
        // the node's TLS provider (the MQTT link and the other sinks install it too)
        let _ = rustls::crypto::ring::default_provider().install_default();
        Some(NatsSender {
            handle: Handle::try_current().ok()?,
            servers: servers.clone(),
            tls: *tls || servers.iter().all(|s| s.starts_with("tls://")),
            ca_file: ca_file.clone(),
            auth: *auth,
            token_env: token_env.clone(),
            user_env: user_env.clone(),
            password_env: password_env.clone(),
            timeout: Duration::from_millis(u64::try_from(*timeout_ms).unwrap_or(5000)),
            sinks,
            session: Mutex::new(None),
            server_said: Arc::new(Mutex::new(None)),
        })
    }

    fn variable(name: &Option<String>) -> Result<String, SendError> {
        let n = name.as_deref().unwrap_or_default();
        std::env::var(n)
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| SendError::Retry(format!("the environment variable {n} is not set")))
    }

    async fn connect(&self) -> Result<Session, SendError> {
        let said = self.server_said.clone();
        let mut opts = ConnectOptions::new()
            .name("opencap")
            .connection_timeout(self.timeout)
            .request_timeout(Some(self.timeout))
            .event_callback(move |event| {
                let said = said.clone();
                async move {
                    match event {
                        Event::ServerError(e) => *lock(&said) = Some(e.to_string()),
                        Event::Connected => *lock(&said) = None,
                        _ => {}
                    }
                }
            });
        if self.tls {
            opts = opts.require_tls(true);
            if let Some(ca) = &self.ca_file {
                opts = opts.add_root_certificates(PathBuf::from(ca));
            }
        }
        opts = match self.auth {
            NatsAuth::None => opts,
            NatsAuth::TokenEnv => opts.token(Self::variable(&self.token_env)?),
            NatsAuth::UserEnv => {
                opts.user_and_password(Self::variable(&self.user_env)?, Self::variable(&self.password_env)?)
            }
        };
        let client = tokio::time::timeout(self.timeout + Duration::from_secs(1), opts.connect(self.servers.clone()))
            .await
            .map_err(|_| SendError::Retry(format!("nats: no connection to {} in time", self.servers.join(", "))))?
            .map_err(|e| {
                SendError::Retry(format!("nats: cannot connect to {}: {}", self.servers.join(", "), chain(&e)))
            })?;
        let js = jetstream::ContextBuilder::new().timeout(self.timeout).build(client.clone());
        Ok(Session { client, js })
    }

    async fn session(&self) -> Result<Session, SendError> {
        if let Some(s) = lock(&self.session).clone() {
            // the client reconnects by itself; while it has not, the message waits and the drain tries again, instead of
            // every message holding the drain for a whole timeout
            return match s.client.connection_state() {
                async_nats::connection::State::Connected => Ok(s),
                _ => Err(SendError::Retry(self.not_connected())),
            };
        }
        let s = self.connect().await?;
        *lock(&self.session) = Some(s.clone());
        Ok(s)
    }

    fn not_connected(&self) -> String {
        match lock(&self.server_said).clone() {
            Some(said) => format!("nats: not connected to {} (the server said: {said})", self.servers.join(", ")),
            None => format!("nats: not connected to {}", self.servers.join(", ")),
        }
    }

    async fn publish(&self, item: &Item, subject: &str) -> Result<(), SendError> {
        let s = self.session().await?;
        let headers = headers_of(item);
        let size = item.payload.len() + subject.len() + headers_size(&headers);
        let limit = s.client.server_info().max_payload;
        if limit > 0 && size > limit {
            // the server would close the connection over a message this large: it can never be sent
            return Err(SendError::Reject(format!(
                "the message is {size} bytes, more than the server's max_payload of {limit}"
            )));
        }
        let sent = s.js.publish_with_headers(subject.to_string(), headers, item.payload.clone().into()).await;
        let result = match sent {
            Ok(ack) => ack.await,
            Err(e) => Err(e),
        };
        match result {
            // `duplicate`: the server already has this message (an earlier attempt whose answer was lost)
            Ok(_) => Ok(()),
            Err(e) => {
                let err = classify(&e);
                if matches!(err, SendError::Retry(_)) {
                    // a lost or timed-out answer: the next message starts from a fresh look at the connection
                    if matches!(e.kind(), PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe) {
                        if let Some(said) = lock(&self.server_said).clone() {
                            return Err(SendError::Retry(format!("{} (the server said: {said})", reason(&err))));
                        }
                    }
                }
                Err(err)
            }
        }
    }
}

fn reason(e: &SendError) -> &str {
    match e {
        SendError::Retry(m) | SendError::Reject(m) | SendError::Declined(m) => m,
    }
}

/// An error with its causes, as one line.
fn chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        let t = c.to_string();
        if !out.contains(&t) {
            out.push_str(": ");
            out.push_str(&t);
        }
        cur = c.source();
    }
    out
}

/// What an answer of the server means for the message.
fn classify(e: &jetstream::context::PublishError) -> SendError {
    let why = chain(e);
    match e.kind() {
        PublishErrorKind::StreamNotFound => SendError::Retry(
            "nats: no JetStream stream stores this subject (create one, or change the stream's subject); the message waits".into(),
        ),
        PublishErrorKind::TimedOut => SendError::Retry("nats: no acknowledgement in time".into()),
        PublishErrorKind::Other => {
            let code = std::error::Error::source(e)
                .and_then(|s| s.downcast_ref::<jetstream::Error>())
                .map(jetstream::Error::error_code);
            match code {
                Some(c) if refuses_message(c) => SendError::Reject(format!("nats: {why}")),
                _ => SendError::Retry(format!("nats: {why}")),
            }
        }
        _ => SendError::Retry(format!("nats: {why}")),
    }
}

/// The JetStream errors that are about the message and not about the server: it is larger than the stream allows, or its
/// headers are.
fn refuses_message(c: ErrorCode) -> bool {
    c == ErrorCode::STREAM_MESSAGE_EXCEEDS_MAXIMUM || c == ErrorCode::STREAM_HEADER_EXCEEDS_MAXIMUM
}

/// The headers of a message: its own (a script's), the content type, `Nats-Msg-Id` for de-duplication and the key a shape
/// chose. The `Nats-` headers of a message are not passed on: they are the server's own commands (`Nats-Rollup: all`
/// purges a subject, `Nats-Expected-*` change what the server accepts).
fn headers_of(item: &Item) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in &item.env.headers {
        let bad = k.is_empty()
            || k.chars().any(|c| c.is_control() || c.is_whitespace() || c == ':')
            || v.chars().any(char::is_control)
            || k.to_ascii_lowercase().starts_with("nats-")
            || k.eq_ignore_ascii_case("content-type")
            || k.eq_ignore_ascii_case("opencap-key");
        if !bad {
            h.append(k.as_str(), v.as_str());
        }
    }
    if let Some(ct) = item.env.content_type.as_deref().filter(|c| !c.chars().any(char::is_control)) {
        h.insert("Content-Type", ct);
    }
    match &item.env.key {
        Some(k) if !k.chars().any(char::is_control) => h.insert("Opencap-Key", k.as_str()),
        Some(_) => {}
        // the key is generated: stable across retries and restarts (it is in the row), and unique to the message even if the outbox
        // file was made again and its row numbers started over (the frame's time, to the millisecond, is part of it)
        None => h.insert("Nats-Msg-Id", format!("{}@{}", item.key, item.env.at).as_str()),
    }
    h
}

fn headers_size(h: &HeaderMap) -> usize {
    // "NATS/1.0\r\n" and the closing blank line, then "Name: value\r\n" for each
    16 + h
        .iter()
        .map(|(k, vs)| vs.iter().map(|v| k.to_string().len() + v.as_str().len() + 4).sum::<usize>())
        .sum::<usize>()
}

impl Sender for NatsSender {
    fn send(&self, item: &Item) -> Result<(), SendError> {
        let sink = self.sinks.read().unwrap_or_else(|e| e.into_inner()).get(&item.env.stream).cloned();
        let Some(SinkSpec::Nats { .. }) = sink else {
            return Err(SendError::Reject(format!(
                "the stream {:?} is not part of the project any more",
                item.env.stream
            )));
        };
        // checked when the subject was rendered; a row from an older version is not trusted
        if !nats_subject_ok(&item.target) {
            return Err(SendError::Reject(format!("not a subject a message can be published to: {:?}", item.target)));
        }
        let r = self
            .handle
            .block_on(async { tokio::time::timeout(self.timeout * 3, self.publish(item, &item.target)).await });
        let r = r.unwrap_or_else(|_| Err(SendError::Retry("nats: the publish did not finish in time".into())));
        if matches!(r, Err(SendError::Retry(_))) {
            // start from a new connection when the old one is in doubt; the client would reconnect by itself, but a session
            // that has seen a timeout is not worth keeping
            *lock(&self.session) = None;
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams_out::Envelope;

    fn item(env: Envelope) -> Item {
        Item { id: 7, target: "plant.a".into(), env, payload: b"{}".to_vec(), key: "s:node:7".into() }
    }

    fn env() -> Envelope {
        Envelope { stream: "s".into(), at: "2026-12-01T10:00:00Z".into(), dead_max: 10, ..Default::default() }
    }

    fn get(h: &HeaderMap, name: &str) -> Option<String> {
        h.get(name).map(|v| v.as_str().to_string())
    }

    #[test]
    fn a_generated_key_is_the_message_id_and_a_shapes_key_is_not() {
        let h = headers_of(&item(env()));
        assert_eq!(get(&h, "Nats-Msg-Id").as_deref(), Some("s:node:7@2026-12-01T10:00:00Z"));
        assert!(h.get("Opencap-Key").is_none());
        let h = headers_of(&item(Envelope { key: Some("Plant A/PLC1/RUN".into()), ..env() }));
        assert!(h.get("Nats-Msg-Id").is_none(), "a key that is not unique must not make the server drop messages");
        assert_eq!(get(&h, "Opencap-Key").as_deref(), Some("Plant A/PLC1/RUN"));
    }

    #[test]
    fn a_message_cannot_send_the_servers_own_headers() {
        let e = Envelope {
            content_type: Some("application/json".into()),
            headers: vec![
                ("Nats-Rollup".into(), "all".into()),
                ("nats-expected-last-sequence".into(), "1".into()),
                ("Nats-Msg-Id".into(), "forged".into()),
                ("Content-Type".into(), "text/forged".into()),
                ("Opencap-Key".into(), "forged".into()),
                ("X-Site".into(), "plant-a".into()),
                ("bad name".into(), "x".into()),
                ("X-Line".into(), "a\r\nb".into()),
            ],
            ..env()
        };
        let h = headers_of(&item(e));
        assert!(h.get("Nats-Rollup").is_none() && h.get("nats-expected-last-sequence").is_none());
        assert_eq!(get(&h, "Nats-Msg-Id").as_deref(), Some("s:node:7@2026-12-01T10:00:00Z"));
        assert_eq!(get(&h, "Content-Type").as_deref(), Some("application/json"));
        assert!(h.get("Opencap-Key").is_none());
        assert_eq!(get(&h, "X-Site").as_deref(), Some("plant-a"));
        assert!(h.get("X-Line").is_none() && h.get("bad name").is_none());
    }

    #[test]
    fn what_the_server_says_about_the_message_and_what_about_itself() {
        use async_nats::jetstream::context::PublishError;
        let kinds = |k| classify(&PublishError::new(k));
        assert!(
            matches!(kinds(PublishErrorKind::StreamNotFound), SendError::Retry(m) if m.contains("no JetStream stream"))
        );
        assert!(matches!(kinds(PublishErrorKind::TimedOut), SendError::Retry(_)));
        assert!(matches!(kinds(PublishErrorKind::BrokenPipe), SendError::Retry(_)));
        assert!(matches!(kinds(PublishErrorKind::MaxAckPending), SendError::Retry(_)));
        assert!(refuses_message(ErrorCode::STREAM_MESSAGE_EXCEEDS_MAXIMUM));
        assert!(refuses_message(ErrorCode::STREAM_HEADER_EXCEEDS_MAXIMUM));
        for waits in [
            ErrorCode::STREAM_STORE_FAILED,
            ErrorCode::INSUFFICIENT_RESOURCES,
            ErrorCode::STORAGE_RESOURCES_EXCEEDED,
            ErrorCode::CLUSTER_NOT_AVAILABLE,
            ErrorCode::CLUSTER_NOT_LEADER,
            ErrorCode::STREAM_SEALED,
            ErrorCode::STREAM_NOT_FOUND,
        ] {
            assert!(!refuses_message(waits), "{waits:?}");
        }
    }

    #[test]
    fn a_stream_that_is_not_in_the_project_any_more_is_a_dead_letter() {
        let cfg: ConnectionCfg =
            serde_json::from_value(serde_json::json!({"type": "nats", "servers": ["nats://127.0.0.1:1"]})).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _guard = rt.enter();
        let sender = NatsSender::new(&cfg, Arc::new(RwLock::new(HashMap::new()))).unwrap();
        assert!(
            matches!(sender.send(&item(env())), Err(SendError::Reject(m)) if m.contains("not part of the project"))
        );
    }

    #[test]
    fn a_server_that_is_away_is_a_retry_and_a_bad_subject_a_dead_letter() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let cfg: ConnectionCfg = serde_json::from_value(
            serde_json::json!({"type": "nats", "servers": [format!("nats://127.0.0.1:{port}")], "timeout_ms": 500}),
        )
        .unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let _guard = rt.enter();
        let sinks = Arc::new(RwLock::new(HashMap::from([(
            "s".to_string(),
            serde_json::from_value::<SinkSpec>(
                serde_json::json!({"type": "nats", "connection": "c", "subject": "plant.a"}),
            )
            .unwrap(),
        )])));
        let sender = NatsSender::new(&cfg, sinks).unwrap();
        let e = sender.send(&item(env())).unwrap_err();
        assert!(matches!(&e, SendError::Retry(m) if m.contains("nats")), "{e:?}");
        let mut bad = item(env());
        for subject in ["a.*", "a.>", "$JS.API.STREAM.DELETE.X", "a..b", "a b", ".a", ""] {
            bad.target = subject.into();
            assert!(matches!(sender.send(&bad), Err(SendError::Reject(_))), "{subject:?}");
        }
    }

    #[test]
    fn the_credentials_come_from_the_environment_and_a_missing_one_waits() {
        let cfg: ConnectionCfg =
            serde_json::from_value(serde_json::json!({"type": "nats", "servers": ["tls://127.0.0.1:1"],
            "auth": "token_env", "token_env": "OPENCAP_TEST_NO_SUCH_NATS_TOKEN", "timeout_ms": 500}))
            .unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let _guard = rt.enter();
        let sinks = Arc::new(RwLock::new(HashMap::from([(
            "s".to_string(),
            serde_json::from_value::<SinkSpec>(
                serde_json::json!({"type": "nats", "connection": "c", "subject": "plant.a"}),
            )
            .unwrap(),
        )])));
        let sender = NatsSender::new(&cfg, sinks).unwrap();
        let e = sender.send(&item(env())).unwrap_err();
        assert!(matches!(&e, SendError::Retry(m) if m.contains("OPENCAP_TEST_NO_SUCH_NATS_TOKEN is not set")), "{e:?}");
    }
}
