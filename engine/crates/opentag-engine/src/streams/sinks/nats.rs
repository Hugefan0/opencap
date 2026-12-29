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
//!   lost is not stored twice. A key the shape chose is sent as `OpenTag-Key` and takes no part in this (a script's key is
//!   rarely unique, and the server would silently discard the second message of a pair).
//! - What waits: a server that is away, a timeout, a refused login, a subject no stream stores, a full or failing stream.
//!   What is rejected for good (a dead letter): a message the server's `max_payload` or the stream's `max_msg_size` cannot take.
//! - TLS (rustls with ring, certificates verified against `ca_file` or the system's authorities, a certificate of the engine's
//!   own for a server that asks for one). The login is a token, a user and password or the seed of an NKey from environment
//!   variables, or a credentials file, which is read when the connection is opened (D-801). None of it is stored or logged.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_nats::connection::State;
use async_nats::jetstream::{self, context::PublishErrorKind, ErrorCode};
use async_nats::{ConnectErrorKind, ConnectOptions, Event, HeaderMap};
use opentag_core::config::streams::{nats_subject_ok, NatsAuth, NatsConnection, SinkSpec};
use opentag_core::sync::lock;
use rustls::pki_types::{pem::PemObject, CertificateDer};
use tokio::runtime::Handle;

use super::tls::{explained, Tls};
use super::{millis, wait, with_causes, Secrets};
use crate::streams::out::{Item, SendError, Sender};

#[derive(Clone)]
struct Session {
    client: async_nats::Client,
    js: jetstream::Context,
}

pub struct NatsSender {
    cfg: NatsConnection,
    timeout: Duration,
    secrets: Secrets,
    session: Mutex<Option<Session>>,
    /// The last thing the server complained about (an authorization violation, a permissions violation): the reason a
    /// publish that gets no answer is given.
    server_said: Arc<Mutex<Option<String>>>,
}

impl NatsSender {
    pub fn new(cfg: &NatsConnection, secrets: Secrets) -> NatsSender {
        NatsSender {
            cfg: cfg.clone(),
            timeout: millis(cfg.timeout_ms),
            secrets,
            session: Mutex::default(),
            server_said: Arc::default(),
        }
    }

    async fn publish(&self, item: &Item) -> Result<(), SendError> {
        let subject = &item.target;
        let session = self.session().await.map_err(SendError::Retry)?;
        let headers = headers_of(item);
        let size = item.payload.len() + subject.len() + headers_size(&headers);
        let limit = session.client.server_info().max_payload;
        if limit > 0 && size > limit {
            // the server would close the connection over a message this large: it can never be sent
            return Err(SendError::Reject(format!(
                "the message is {size} bytes, more than the server's max_payload of {limit}"
            )));
        }
        let acknowledged = async {
            session.js.publish_with_headers(subject.clone(), headers, item.payload.clone().into()).await?.await
        };
        match acknowledged.await {
            // `duplicate`: the server already has this message (an earlier attempt whose answer was lost)
            Ok(_) => Ok(()),
            Err(e) => Err(match classify(&e) {
                SendError::Retry(why)
                    if matches!(e.kind(), PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe) =>
                {
                    SendError::Retry(self.with_what_the_server_said(why))
                }
                other => other,
            }),
        }
    }

    async fn session(&self) -> Result<Session, String> {
        let open = lock(&self.session).clone();
        if let Some(session) = open {
            // the client reconnects by itself; while it has not, the message waits and the drain tries again, instead of
            // every message holding the drain for a whole timeout
            return match session.client.connection_state() {
                State::Connected => Ok(session),
                _ => Err(self.with_what_the_server_said(format!("nats: not connected to {}", self.servers()))),
            };
        }
        let session = self.connect().await?;
        *lock(&self.session) = Some(session.clone());
        Ok(session)
    }

    async fn connect(&self) -> Result<Session, String> {
        let cfg = &self.cfg;
        let said = self.server_said.clone();
        let mut options = ConnectOptions::new()
            .name("opentag")
            .connection_timeout(self.timeout)
            .request_timeout(Some(self.timeout))
            .event_callback(move |event| {
                match event {
                    Event::ServerError(e) => *lock(&said) = Some(e.to_string()),
                    Event::Connected => *lock(&said) = None,
                    _ => {}
                }
                std::future::ready(())
            });
        if cfg.encrypted() {
            options = with_tls(options.require_tls(true), cfg).map_err(|why| format!("nats: {why}"))?;
        }
        options = match cfg.auth {
            NatsAuth::None => options,
            NatsAuth::TokenEnv => options.token(self.secrets.required(&cfg.token_env)?),
            NatsAuth::UserEnv => {
                let (user, password) =
                    (self.secrets.required(&cfg.user_env)?, self.secrets.required(&cfg.password_env)?);
                options.user_and_password(user, password)
            }
            NatsAuth::NkeyEnv => options.nkey(self.secrets.required(&cfg.nkey_env)?.trim().to_string()),
            NatsAuth::CredsFile => {
                let path = cfg.creds_file.as_deref().unwrap_or_default();
                let creds = opentag_tls::secret_text("creds_file", path, "NATS credentials")
                    .map_err(|why| format!("nats: {why}"))?;
                // the error of the library may repeat what it could not read
                options.credentials(&creds).map_err(|_| {
                    format!("nats: creds_file {path}: not a credentials file (a user's JWT and the seed that belongs to it)")
                })?
            }
        };
        let connecting = options.connect(cfg.servers.clone());
        let client = tokio::time::timeout(self.timeout + Duration::from_secs(1), connecting)
            .await
            .map_err(|_| format!("nats: no connection to {} in time", self.servers()))?
            .map_err(|e| match (e.kind(), &cfg.nkey_env) {
                // the client could not sign: a server that refuses the login is an authorization violation
                (ConnectErrorKind::Authentication, Some(name)) => {
                    format!("nats: the value of {name} is not the seed of an NKey (SU...)")
                }
                _ => format!(
                    "nats: cannot connect to {}: {}",
                    self.servers(),
                    explained(with_causes(&e), self.ended(&e))
                ),
            })?;
        let js = jetstream::ContextBuilder::new().timeout(self.timeout).build(client.clone());
        Ok(Session { client, js })
    }

    /// How the operating system says that an encrypted connection ended.
    fn ended(&self, e: &(dyn std::error::Error + 'static)) -> Option<std::io::ErrorKind> {
        let causes = std::iter::successors(Some(e), |e| e.source());
        let io = causes.filter_map(|e| e.downcast_ref::<std::io::Error>()).last();
        io.filter(|_| self.cfg.encrypted()).map(std::io::Error::kind)
    }

    fn servers(&self) -> String {
        self.cfg.servers.join(", ")
    }

    fn with_what_the_server_said(&self, why: String) -> String {
        match &*lock(&self.server_said) {
            Some(said) => format!("{why} (the server said: {said})"),
            None => why,
        }
    }
}

impl Sender for NatsSender {
    fn send(&self, item: &Item, sink: &SinkSpec) -> Result<(), SendError> {
        let SinkSpec::Nats(_) = sink else { return Err(item.orphaned()) };
        // checked when the subject was rendered; a row from an older version is not trusted
        if !nats_subject_ok(&item.target) {
            return Err(SendError::Reject(format!("not a subject a message can be published to: {:?}", item.target)));
        }
        let sent = Handle::current()
            .block_on(async { tokio::time::timeout(self.timeout * 3, self.publish(item)).await })
            .unwrap_or_else(|_| Err(SendError::Retry("nats: the publish did not finish in time".into())));
        if matches!(sent, Err(SendError::Retry(_))) {
            // start from a new connection when the old one is in doubt; the client would reconnect by itself, but a session
            // that has seen a timeout is not worth keeping
            *lock(&self.session) = None;
        }
        sent
    }

    /// Logs in, which the server answers, and leaves.
    fn probe(&self, limit: Duration) -> Result<String, String> {
        let work = async {
            let client = self.connect().await?.client;
            client.flush().await.map_err(|e| with_causes(&e))?;
            client.drain().await.map_err(|e| with_causes(&e))
        };
        wait(limit, work).map_err(|why| self.with_what_the_server_said(why))?;
        Ok("the server answers and lets the engine in".into())
    }
}

/// Whom the client trusts and the certificate it shows. The files are read here once before the client gets them: it would
/// repeat in its error what it could not read.
fn with_tls(options: ConnectOptions, cfg: &NatsConnection) -> Result<ConnectOptions, String> {
    let tls = Tls {
        ca_file: cfg.ca_file.clone(),
        trust: cfg.trust_server_certificate,
        certificate: cfg.certificate.clone(),
        private_key: cfg.private_key.clone(),
    };
    let own = tls.identity()?.is_some();
    tls.authorities()?;
    if tls.trust || own {
        return Ok(options.tls_client_config(tls.client_config()?));
    }
    let Some(ca) = &tls.ca_file else { return Ok(options) };
    // with a finished configuration the client reads the authorities of the system too, and stops when one of them cannot be
    // read: only where it is needed. It takes the names of PEM files.
    if CertificateDer::pem_file_iter(ca).is_ok_and(|mut found| found.next().is_some()) {
        Ok(options.add_root_certificates(PathBuf::from(ca)))
    } else {
        Ok(options.tls_client_config(tls.client_config()?))
    }
}

/// What an answer of the server means for the message.
fn classify(e: &jetstream::context::PublishError) -> SendError {
    let why = with_causes(e);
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
            || k.eq_ignore_ascii_case("opentag-key");
        if !bad {
            h.append(k.as_str(), v.as_str());
        }
    }
    if let Some(ct) = item.env.content_type.as_deref().filter(|c| !c.chars().any(char::is_control)) {
        h.insert("Content-Type", ct);
    }
    match &item.env.key {
        Some(k) if !k.chars().any(char::is_control) => h.insert("OpenTag-Key", k.as_str()),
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::streams::out::Envelope;
    use crate::streams::samples::read;

    fn item(env: Envelope) -> Item {
        Item { env, ..Item::sample("plant.a", b"{}") }
    }

    fn env() -> Envelope {
        Item::sample("", b"").env
    }

    fn sink() -> SinkSpec {
        read(json!({"type": "nats", "connection": "c", "subject": "plant.a"}))
    }

    fn get(h: &HeaderMap, name: &str) -> Option<String> {
        h.get(name).map(|v| v.as_str().to_string())
    }

    #[test]
    fn a_generated_key_is_the_message_id_and_a_shapes_key_is_not() {
        let h = headers_of(&item(env()));
        assert_eq!(get(&h, "Nats-Msg-Id").as_deref(), Some("s:node:7@2026-12-01T10:00:00.250Z"));
        assert!(h.get("OpenTag-Key").is_none());
        let h = headers_of(&item(Envelope { key: Some("Plant A/PLC1/RUN".into()), ..env() }));
        assert!(h.get("Nats-Msg-Id").is_none(), "a key that is not unique must not make the server drop messages");
        assert_eq!(get(&h, "OpenTag-Key").as_deref(), Some("Plant A/PLC1/RUN"));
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
                ("OpenTag-Key".into(), "forged".into()),
                ("X-Site".into(), "plant-a".into()),
                ("bad name".into(), "x".into()),
                ("X-Line".into(), "a\r\nb".into()),
            ],
            ..env()
        };
        let h = headers_of(&item(e));
        assert!(h.get("Nats-Rollup").is_none() && h.get("nats-expected-last-sequence").is_none());
        assert_eq!(get(&h, "Nats-Msg-Id").as_deref(), Some("s:node:7@2026-12-01T10:00:00.250Z"));
        assert_eq!(get(&h, "Content-Type").as_deref(), Some("application/json"));
        assert!(h.get("OpenTag-Key").is_none());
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
    fn a_server_that_is_away_is_a_retry_and_a_bad_subject_a_dead_letter() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let _guard = rt.enter();
        let cfg = read(json!({"servers": ["nats://127.0.0.1:1"], "timeout_ms": 500}));
        let sender = NatsSender::new(&cfg, Secrets::default());
        let e = sender.send(&item(env()), &sink()).unwrap_err();
        assert!(matches!(&e, SendError::Retry(m) if m.contains("nats")), "{e:?}");
        for subject in ["a.*", "a.>", "$JS.API.STREAM.DELETE.X", "a..b", "a b", ".a", ""] {
            let bad = Item::sample(subject, b"{}");
            assert!(matches!(sender.send(&bad, &sink()), Err(SendError::Reject(_))), "{subject:?}");
        }
    }

    #[test]
    fn the_credentials_come_from_the_environment_and_a_missing_one_waits() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let _guard = rt.enter();
        let cfg = read(json!({"servers": ["tls://127.0.0.1:1"],
            "auth": "token_env", "token_env": "OPENTAG_TEST_NO_SUCH_NATS_TOKEN", "timeout_ms": 500}));
        let e = NatsSender::new(&cfg, Secrets::default()).send(&item(env()), &sink()).unwrap_err();
        assert!(matches!(&e, SendError::Retry(m) if m.contains("OPENTAG_TEST_NO_SUCH_NATS_TOKEN is not set")), "{e:?}");
    }
}
