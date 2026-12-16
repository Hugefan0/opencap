//! Delivery for the sinks that are not MQTT (RFC 0006 §6, §7): HTTP, file, SQL, Kafka and NATS.
//!
//! One [`StreamOut`] per connection, like the MQTT link of a connection: its own SQLite outbox (agent
//! `streams-<connection>`), written by the stream sink and drained by one task, strictly in order. A [`Sender`] takes
//! one message and says *accepted*, *retry later* (the head of the queue waits, with backoff) or *rejected for good*
//! (a dead letter, and the stream goes on; when the service itself said no, the connection counts as up). The sink only appends to the outbox, so a web service that is down costs
//! disk and nothing else.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use chrono::{DateTime, Timelike, Utc};
use opencap_core::config::streams::{ConnectionCfg, FileRotate, HttpAuth, SinkSpec, StreamSpec};
use opencap_north::plugin::Outbox as SafOutbox;
use opencap_north::saf::OutMsg;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::streams_dead::{DeadLetters, Letter};
use crate::streams_sink::DeliveryStats;

/// Messages taken from the outbox in one go.
const BATCH: usize = 64;
/// How long the drain sleeps with nothing to do before it looks again (a wake-up ends it at once).
const IDLE: Duration = Duration::from_secs(30);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// -------------------------------------------------------------------------------------------------- envelope

/// What travels with the payload in the outbox row (the row's `topic` is the rendered target: path or file).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Envelope {
    pub stream: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// A Kafka sink's record key (what the shape or the sink's `key` template made); the sender hashes it to a partition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub dead_max: i64,
}

/// `[u32 big-endian length of the envelope JSON][envelope JSON][payload]`.
pub fn encode(env: &Envelope, payload: &[u8]) -> Vec<u8> {
    let head = serde_json::to_vec(env).unwrap_or_default();
    let mut out = Vec::with_capacity(4 + head.len() + payload.len());
    out.extend_from_slice(&(head.len() as u32).to_be_bytes());
    out.extend_from_slice(&head);
    out.extend_from_slice(payload);
    out
}

pub fn decode(row: &[u8]) -> Option<(Envelope, &[u8])> {
    let n = u32::from_be_bytes(row.get(..4)?.try_into().ok()?) as usize;
    let head = row.get(4..4 + n)?;
    Some((serde_json::from_slice(head).ok()?, &row[4 + n..]))
}

/// One queued message, read back for a sender.
#[derive(Debug, Clone)]
pub struct Item {
    pub id: i64,
    /// The rendered path (HTTP) or file path (file), without the connection's base.
    pub target: String,
    pub env: Envelope,
    pub payload: Vec<u8>,
    /// The key of this message: the shape's own, or `<stream>:<instance>:<row id>`.
    pub key: String,
}

#[derive(Debug)]
pub enum SendError {
    /// The sink cannot take it now: it stays at the head of the queue and is tried again.
    Retry(String),
    /// The sink will never take it: a dead letter.
    Reject(String),
    /// The service answered and said no for good (an HTTP 4xx or a redirect): a dead letter, and proof that the
    /// connection works.
    Declined(String),
}

/// Takes one message at a time. Blocking: the drain runs it on a blocking thread.
pub trait Sender: Send + Sync {
    fn send(&self, item: &Item) -> Result<(), SendError>;

    /// After a batch, before its rows are deleted from the outbox (a file is synced here).
    fn flush(&self) -> Result<(), SendError> {
        Ok(())
    }
}

// ------------------------------------------------------------------------------------------------ the queue

#[derive(Default)]
struct Health {
    connected: Option<bool>,
    last_error: Option<String>,
}

/// What a restart of the streams attaches: where dead letters go and the numbers of each stream.
#[derive(Default)]
struct Attach {
    dead: Option<Arc<DeadLetters>>,
    stats: HashMap<String, Arc<DeliveryStats>>,
}

/// One connection's outbox and its drain.
pub struct StreamOut {
    pub name: String,
    pub kind: &'static str,
    outbox: SafOutbox,
    instance: String,
    wake: Notify,
    health: Mutex<Health>,
    attach: Mutex<Attach>,
    /// Every stream of the project that sends here (enabled or not), for the sender.
    sinks: Arc<RwLock<HashMap<String, SinkSpec>>>,
    delivered: std::sync::atomic::AtomicU64,
    /// Set by the first [`StreamOut::attach`]: until then the sender does not know the streams, so nothing is sent.
    attached: std::sync::atomic::AtomicBool,
}

impl StreamOut {
    pub fn new(name: &str, kind: &'static str, outbox: SafOutbox, instance: &str) -> Arc<StreamOut> {
        Arc::new(StreamOut {
            name: name.into(),
            kind,
            outbox,
            instance: instance.into(),
            wake: Notify::new(),
            health: Mutex::new(Health::default()),
            attach: Mutex::new(Attach::default()),
            sinks: Arc::new(RwLock::new(HashMap::new())),
            delivered: std::sync::atomic::AtomicU64::new(0),
            attached: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// `None` until the first attempt.
    pub fn connected(&self) -> Option<bool> {
        lock(&self.health).connected
    }

    pub fn last_error(&self) -> Option<String> {
        lock(&self.health).last_error.clone()
    }

    pub fn delivered(&self) -> u64 {
        self.delivered.load(Ordering::Relaxed)
    }

    /// At every start or reload of the streams: the streams that send here, their numbers and the dead letters.
    pub fn attach(&self, specs: &[StreamSpec], stats: &HashMap<String, Arc<DeliveryStats>>, dead: &Arc<DeadLetters>) {
        let mine: HashMap<String, SinkSpec> =
            specs.iter().filter(|s| s.sink.connection() == self.name).map(|s| (s.id.clone(), s.sink.clone())).collect();
        let mut a = lock(&self.attach);
        a.stats = stats.iter().filter(|(id, _)| mine.contains_key(*id)).map(|(k, v)| (k.clone(), v.clone())).collect();
        a.dead = Some(dead.clone());
        *self.sinks.write().unwrap_or_else(|e| e.into_inner()) = mine;
        self.attached.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    pub fn sinks(&self) -> Arc<RwLock<HashMap<String, SinkSpec>>> {
        self.sinks.clone()
    }

    /// Queue one message. `Err`: the outbox refused it (full with `drop: newest` is the caller's rule, a disk
    /// reserve or a closed outbox is here).
    pub fn put(&self, target: &str, env: &Envelope, payload: &[u8]) -> Result<(), String> {
        let stored = lock(&self.outbox).put(target, &encode(env, payload), 1, false);
        match stored {
            Ok(0) => Err("the outbox turned the message away (disk reserve)".into()),
            Ok(_) => {
                self.wake.notify_one();
                Ok(())
            }
            Err(e) => Err(format!("the outbox cannot take the message: {e}")),
        }
    }

    pub fn full(&self) -> bool {
        lock(&self.outbox).status().full
    }

    fn ok(&self) {
        let mut h = lock(&self.health);
        if h.connected != Some(true) {
            info!(connection = %self.name, "stream.connection_up");
        }
        h.connected = Some(true);
        h.last_error = None;
    }

    fn failed(&self, why: &str) {
        let mut h = lock(&self.health);
        if h.connected != Some(false) {
            warn!(connection = %self.name, error = why, "stream.connection_down");
        }
        h.connected = Some(false);
        h.last_error = Some(why.to_string());
    }

    fn dead_letter(&self, item: &Item, why: &str) {
        warn!(stream = %item.env.stream, target = %item.target, reason = why, "stream.dead_letter");
        let (dead, stats) = {
            let a = lock(&self.attach);
            (a.dead.clone(), a.stats.get(&item.env.stream).cloned())
        };
        if let Some(dead) = dead {
            let at = DateTime::parse_from_rfc3339(&item.env.at).map_or_else(|_| Utc::now(), |t| t.with_timezone(&Utc));
            dead.add(
                &Letter {
                    stream: &item.env.stream,
                    at,
                    topic: &item.target,
                    payload: &item.payload,
                    qos: 1,
                    retain: false,
                    reason: why,
                },
                item.env.dead_max,
            );
        }
        if let Some(st) = stats {
            st.record_rejected(why);
        }
    }

    fn peek(&self) -> Vec<OutMsg> {
        let mut ob = lock(&self.outbox);
        if ob.needs_attention() {
            ob.maintain();
        }
        ob.peek_drain(BATCH).unwrap_or_default()
    }

    fn ack(&self, ids: &[i64]) {
        if ids.is_empty() {
            return;
        }
        if let Err(e) = lock(&self.outbox).ack(ids) {
            // they are sent again later: at least once
            warn!(connection = %self.name, error = %e, "stream.outbox_failed");
        }
    }

    /// Drain until `stop`. A send in progress is finished first.
    pub async fn run(self: Arc<Self>, sender: Arc<dyn Sender>, retry: (Duration, Duration), stop: CancellationToken) {
        let mut wait = retry.0;
        while !stop.is_cancelled() {
            if !self.attached.load(Ordering::Acquire) {
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = self.wake.notified() => {}
                    () = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
                continue;
            }
            let rows = self.peek();
            if rows.is_empty() {
                let nap = if lock(&self.outbox).needs_attention() { Duration::from_secs(1) } else { IDLE };
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = self.wake.notified() => {}
                    () = tokio::time::sleep(nap) => {}
                }
                continue;
            }
            let mut done: Vec<i64> = Vec::new();
            // rows the sender accepted in this batch: if the flush fails they are written again, rows that were
            // dead-lettered or are unreadable were dealt with and must not come round a second time
            let mut sent: Vec<i64> = Vec::new();
            let mut blocked = None;
            for row in rows {
                let Some((env, payload)) = decode(&row.payload) else {
                    // not a row this version wrote: it can never be sent
                    warn!(connection = %self.name, id = row.id, "stream.outbox_row_unreadable");
                    done.push(row.id);
                    continue;
                };
                let key = env.key.clone().unwrap_or_else(|| format!("{}:{}:{}", env.stream, self.instance, row.id));
                let item = Item { id: row.id, target: row.topic, payload: payload.to_vec(), env, key };
                let s = sender.clone();
                let it = item.clone();
                let result = tokio::task::spawn_blocking(move || s.send(&it))
                    .await
                    .unwrap_or_else(|e| Err(SendError::Retry(format!("the sender failed: {e}"))));
                match result {
                    Ok(()) => {
                        done.push(item.id);
                        sent.push(item.id);
                        self.ok();
                    }
                    Err(SendError::Reject(why)) => {
                        self.dead_letter(&item, &why);
                        done.push(item.id);
                    }
                    Err(SendError::Declined(why)) => {
                        self.dead_letter(&item, &why);
                        done.push(item.id);
                        self.ok();
                    }
                    Err(SendError::Retry(why)) => {
                        blocked = Some(why);
                        break;
                    }
                }
            }
            let s = sender.clone();
            if let Ok(Err(SendError::Retry(why))) = tokio::task::spawn_blocking(move || s.flush()).await {
                // what was written is not safe yet: keep it queued, it is written again
                done.retain(|id| !sent.contains(id));
                sent.clear();
                blocked = Some(why);
            }
            self.delivered.fetch_add(sent.len() as u64, Ordering::Relaxed);
            self.ack(&done);
            match blocked {
                None => wait = retry.0,
                Some(why) => {
                    self.failed(&why);
                    tokio::select! {
                        () = stop.cancelled() => break,
                        () = tokio::time::sleep(wait) => {}
                    }
                    wait = (wait * 2).min(retry.1);
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------------------------------ HTTP

/// The HTTP sink (RFC 0006 §6): a request per message to `base_url` + the rendered path.
pub struct HttpSender {
    agent: ureq::Agent,
    base: String,
    auth: HttpAuth,
    token_env: Option<String>,
    username: Option<String>,
    password_env: Option<String>,
    sinks: Arc<RwLock<HashMap<String, SinkSpec>>>,
}

impl HttpSender {
    pub fn new(cfg: &ConnectionCfg, sinks: Arc<RwLock<HashMap<String, SinkSpec>>>) -> Option<HttpSender> {
        let ConnectionCfg::Http { base_url, auth, token_env, username, password_env, timeout_ms } = cfg else {
            return None;
        };
        // the node's TLS provider (the MQTT link installs it too), and the operating system's trust store, so a
        // private CA that the node's host trusts works for HTTPS as it does for the browser
        let _ = rustls::crypto::ring::default_provider().install_default();
        let tls = if base_url.starts_with("https://") {
            let roots = rustls_native_certs::load_native_certs();
            if roots.certs.is_empty() {
                warn!(errors = roots.errors.len(), "stream.no_system_roots");
            }
            let certs: Vec<ureq::tls::Certificate<'static>> =
                roots.certs.iter().map(|c| ureq::tls::Certificate::from_der(c.as_ref()).to_owned()).collect();
            ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::Specific(Arc::new(certs))).build()
        } else {
            ureq::tls::TlsConfig::default()
        };
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_global(Some(Duration::from_millis(u64::try_from(*timeout_ms).unwrap_or(5000))))
            // an answer is judged here, and a redirect would leave the one host the stream may reach
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into();
        Some(HttpSender {
            agent,
            base: base_url.trim_end_matches('/').to_string(),
            auth: *auth,
            token_env: token_env.clone(),
            username: username.clone(),
            password_env: password_env.clone(),
            sinks,
        })
    }

    fn authorization(&self) -> Result<Option<String>, SendError> {
        let var = |name: &Option<String>| -> Result<String, SendError> {
            let n = name.as_deref().unwrap_or_default();
            std::env::var(n)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| SendError::Retry(format!("the environment variable {n} is not set")))
        };
        Ok(match self.auth {
            HttpAuth::None => None,
            HttpAuth::BearerEnv => Some(format!("Bearer {}", var(&self.token_env)?)),
            HttpAuth::BasicEnv => {
                use base64::Engine as _;
                let pair = format!("{}:{}", self.username.as_deref().unwrap_or_default(), var(&self.password_env)?);
                Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(pair)))
            }
        })
    }
}

/// What an answer means (RFC 0006 §6): 2xx accepted; 401, 403, 408, 425, 429 and 5xx wait (a wrong token or a busy
/// service is not the message's fault); any other 4xx and a redirect reject the message for good.
pub fn classify(status: u16) -> Result<(), SendError> {
    match status {
        200..=299 => Ok(()),
        401 | 403 | 408 | 425 | 429 | 500..=599 => Err(SendError::Retry(format!("HTTP {status}"))),
        300..=399 => Err(SendError::Declined(format!("HTTP {status}: redirects are not followed"))),
        _ => Err(SendError::Declined(format!("HTTP {status}"))),
    }
}

impl Sender for HttpSender {
    fn send(&self, item: &Item) -> Result<(), SendError> {
        let sink = self.sinks.read().unwrap_or_else(|e| e.into_inner()).get(&item.env.stream).cloned();
        let Some(SinkSpec::Http { method, headers, .. }) = sink else {
            return Err(SendError::Reject(format!(
                "the stream {:?} is not part of the project any more",
                item.env.stream
            )));
        };
        let url = format!("{}/{}", self.base, item.target.trim_start_matches('/'));
        let mut req = ureq::http::Request::builder().method(method.as_str()).uri(&url);
        // the stream's own and the message's headers never replace what the connection and the engine set (a shape
        // that returns an Authorization header must not add a second one)
        let reserved = |k: &str| {
            let k = k.to_ascii_lowercase();
            ["host", "content-length", "transfer-encoding", "connection", "authorization", "idempotency-key"]
                .contains(&k.as_str())
                || (k == "content-type" && item.env.content_type.is_some())
        };
        for (k, v) in headers.iter().chain(item.env.headers.iter().map(|(k, v)| (k, v))) {
            if !reserved(k) {
                req = req.header(k, v);
            }
        }
        if let Some(ct) = &item.env.content_type {
            req = req.header("Content-Type", ct);
        }
        req = req.header("Idempotency-Key", &item.key);
        if let Some(a) = self.authorization()? {
            req = req.header("Authorization", a);
        }
        let request = req
            .body(item.payload.clone())
            .map_err(|e| SendError::Reject(format!("not a valid request ({url}): {e}")))?;
        match self.agent.run(request) {
            Ok(resp) => classify(resp.status().as_u16()),
            Err(e) => Err(SendError::Retry(e.to_string())),
        }
    }
}

// ------------------------------------------------------------------------------------------------------ file

/// The file sink (RFC 0006 §6): lines appended to a file under the connection's directory, rotated by size or by
/// the hour or day, with the oldest rotated files removed past `max_files`.
pub struct FileSender {
    dir: PathBuf,
    sinks: Arc<RwLock<HashMap<String, SinkSpec>>>,
    /// Files written since the last flush.
    dirty: Mutex<Vec<std::fs::File>>,
}

impl FileSender {
    pub fn new(cfg: &ConnectionCfg, sinks: Arc<RwLock<HashMap<String, SinkSpec>>>) -> Option<FileSender> {
        let ConnectionCfg::File { directory } = cfg else { return None };
        Some(FileSender { dir: PathBuf::from(directory), sinks, dirty: Mutex::new(Vec::new()) })
    }
}

fn period(rotate: FileRotate, t: DateTime<Utc>) -> Option<String> {
    match rotate {
        FileRotate::Daily => Some(t.format("%Y%m%d").to_string()),
        FileRotate::Hourly => Some(format!("{}{:02}", t.format("%Y%m%d"), t.hour())),
        _ => None,
    }
}

/// `name.ext` -> `name.<stamp>.ext`, one that does not exist yet.
fn rotated_name(live: &Path, stamp: &str) -> PathBuf {
    let stem = live.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = live.extension().and_then(|s| s.to_str());
    let mk = |n: u32| {
        let tail = if n == 0 { String::new() } else { format!("-{n}") };
        let name = match ext {
            Some(e) => format!("{stem}.{stamp}{tail}.{e}"),
            None => format!("{stem}.{stamp}{tail}"),
        };
        live.with_file_name(name)
    };
    (0..).map(mk).find(|p| !p.exists()).expect("a free name")
}

/// `Some((stamp, n))` when `name` is a rotated copy of `<stem>.<ext>`, as [`rotated_name`] makes it:
/// `<stem>.<stamp>[-<n>].<ext>` with a stamp of digits and at most one `T` (`20261201`, `2026120114`,
/// `20261201T101500123`). Anything else in the directory, such as `<stem>.summary.<ext>` of another stream, is not ours to
/// delete. Oldest first is `(stamp, n)` order.
fn rotated_key(name: &str, stem: &str, ext: Option<&str>) -> Option<(String, u64)> {
    let rest = name.strip_prefix(stem).and_then(|r| r.strip_prefix('.'))?;
    let middle = match ext {
        Some(e) => rest.strip_suffix(e).and_then(|r| r.strip_suffix('.'))?,
        None => rest,
    };
    let (stamp, n) = match middle.split_once('-') {
        Some((st, n)) => (st, Some(n)),
        None => (middle, None),
    };
    let stamp_ok = !stamp.is_empty()
        && stamp.bytes().all(|b| b.is_ascii_digit() || b == b'T')
        && stamp.bytes().filter(|b| *b == b'T').count() <= 1
        && stamp.bytes().next().is_some_and(|b| b.is_ascii_digit());
    let n_ok = n.is_none_or(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    (stamp_ok && n_ok).then(|| (stamp.to_string(), n.and_then(|n| n.parse().ok()).unwrap_or(0)))
}

fn prune(live: &Path, max_files: usize) {
    if max_files == 0 {
        return;
    }
    let (Some(dir), Some(stem)) = (live.parent(), live.file_stem().and_then(|s| s.to_str())) else { return };
    let ext = live.extension().and_then(|s| s.to_str());
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut old: Vec<((String, u64), PathBuf)> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p != live)
        .filter_map(|p| rotated_key(p.file_name()?.to_str()?, stem, ext).map(|k| (k, p)))
        .collect();
    old.sort();
    let extra = old.len().saturating_sub(max_files);
    for (_, p) in old.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
}

impl Sender for FileSender {
    fn send(&self, item: &Item) -> Result<(), SendError> {
        let sink = self.sinks.read().unwrap_or_else(|e| e.into_inner()).get(&item.env.stream).cloned();
        let Some(SinkSpec::File { rotate, max_files, header, .. }) = sink else {
            return Err(SendError::Reject(format!(
                "the stream {:?} is not part of the project any more",
                item.env.stream
            )));
        };
        // the path was checked when it was rendered; a row from an older version is not trusted
        if crate::streams_out::unsafe_path(&item.target) {
            return Err(SendError::Reject(format!("not a path below the connection's directory: {:?}", item.target)));
        }
        let live = self.dir.join(&item.target);
        let io = |e: std::io::Error| SendError::Retry(format!("{}: {e}", live.display()));
        if let Some(parent) = live.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let mut line = item.payload.clone();
        if line.last() != Some(&b'\n') {
            line.push(b'\n');
        }
        let now = Utc::now();
        if let Ok(meta) = std::fs::metadata(&live) {
            let len = meta.len();
            let rotate_now = match rotate {
                FileRotate::Size { max_bytes } => {
                    len > 0 && len + line.len() as u64 > u64::try_from(max_bytes).unwrap_or(u64::MAX)
                }
                FileRotate::None => false,
                FileRotate::Hourly | FileRotate::Daily => meta
                    .modified()
                    .ok()
                    .is_some_and(|m| period(rotate, DateTime::<Utc>::from(m)) != period(rotate, now)),
            };
            if rotate_now && len > 0 {
                let stamp = match rotate {
                    FileRotate::Daily | FileRotate::Hourly => meta
                        .modified()
                        .map(|m| period(rotate, DateTime::<Utc>::from(m)).unwrap_or_default())
                        .unwrap_or_default(),
                    _ => now.format("%Y%m%dT%H%M%S%3f").to_string(),
                };
                // the rename is atomic: a reader sees the whole old file or the new live one
                std::fs::rename(&live, rotated_name(&live, &stamp)).map_err(io)?;
                prune(&live, usize::try_from(max_files).unwrap_or(0));
            }
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&live).map_err(io)?;
        if f.metadata().map_err(io)?.len() == 0 {
            if let Some(h) = &header {
                f.write_all(format!("{h}\n").as_bytes()).map_err(io)?;
            }
        }
        f.write_all(&line).map_err(io)?;
        lock(&self.dirty).push(f);
        Ok(())
    }

    fn flush(&self) -> Result<(), SendError> {
        let files = std::mem::take(&mut *lock(&self.dirty));
        for f in files {
            f.sync_data().map_err(|e| SendError::Retry(format!("cannot sync a file: {e}")))?;
        }
        Ok(())
    }
}

/// A target that is not a relative path below a directory.
pub(crate) fn unsafe_path(p: &str) -> bool {
    p.is_empty()
        || p.starts_with('/')
        || p.contains(['\0', '\\', ':'])
        || p.split('/').any(|seg| seg.is_empty() || seg == ".." || seg == ".")
}

/// The sender of a connection.
pub fn sender_for(cfg: &ConnectionCfg, sinks: Arc<RwLock<HashMap<String, SinkSpec>>>) -> Option<Arc<dyn Sender>> {
    match cfg {
        ConnectionCfg::Http { .. } => HttpSender::new(cfg, sinks).map(|s| Arc::new(s) as Arc<dyn Sender>),
        ConnectionCfg::File { .. } => FileSender::new(cfg, sinks).map(|s| Arc::new(s) as Arc<dyn Sender>),
        ConnectionCfg::Postgres { .. } => {
            crate::streams_pg::PgSender::new(cfg, sinks).map(|s| Arc::new(s) as Arc<dyn Sender>)
        }
        ConnectionCfg::Mysql { .. } => {
            crate::streams_mysql::MysqlSender::new(cfg, sinks).map(|s| Arc::new(s) as Arc<dyn Sender>)
        }
        ConnectionCfg::Sqlserver { .. } => {
            crate::streams_mssql::MssqlSender::new(cfg, sinks).map(|s| Arc::new(s) as Arc<dyn Sender>)
        }
        ConnectionCfg::Kafka { .. } => {
            crate::streams_kafka::KafkaSender::new(cfg, sinks).map(|s| Arc::new(s) as Arc<dyn Sender>)
        }
        ConnectionCfg::Nats { .. } => {
            crate::streams_nats::NatsSender::new(cfg, sinks).map(|s| Arc::new(s) as Arc<dyn Sender>)
        }
        ConnectionCfg::Mqtt { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencap_north::saf::StoreAndForward;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn tmp(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("opencap-out-{tag}-{}-{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn outbox(dir: &Path) -> SafOutbox {
        Arc::new(Mutex::new(StoreAndForward::open_unmetered(dir.join("o.sqlite"), 1 << 24).unwrap()))
    }

    fn spec(id: &str, sink: serde_json::Value) -> StreamSpec {
        serde_json::from_value(json!({"id": id, "select": {"include": ["P/**"]},
            "trigger": {"kind": "interval", "every_ms": 1000},
            "shape": {"kind": "template", "content_type": "text", "template": "x"}, "sink": sink}))
        .unwrap()
    }

    fn env(stream: &str) -> Envelope {
        Envelope { stream: stream.into(), at: "2026-12-01T10:00:00Z".into(), dead_max: 10, ..Default::default() }
    }

    /// A web server on a loopback port: answers each request with the next status of `statuses` (the last one
    /// repeats) and records `METHOD path | headers | body`.
    fn server(statuses: Vec<u16>) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for (n, c) in l.incoming().enumerate() {
                let Ok(mut c) = c else { break };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, want) = loop {
                    let k = c.read(&mut chunk).unwrap_or(0);
                    if k == 0 {
                        break (buf.len(), 0);
                    }
                    buf.extend_from_slice(&chunk[..k]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        break (i + 4, len);
                    }
                };
                while buf.len() < head_end + want {
                    let k = c.read(&mut chunk).unwrap_or(0);
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..k]);
                }
                let text = String::from_utf8_lossy(&buf).into_owned();
                let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
                let mut lines = head.lines();
                let first = lines.next().unwrap_or("");
                let req = first.split(' ').take(2).collect::<Vec<_>>().join(" ");
                let hs: Vec<String> = lines.map(str::to_string).collect();
                log.lock().unwrap().push(format!("{req} | {} | {body}", hs.join(";")));
                let status = statuses[n.min(statuses.len() - 1)];
                let _ = c.write_all(
                    format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
                );
            }
        });
        (format!("http://{addr}/api/"), seen)
    }

    fn http_conn(base: &str) -> ConnectionCfg {
        serde_json::from_value(json!({"type": "http", "base_url": base, "timeout_ms": 1000})).unwrap()
    }

    #[test]
    fn the_envelope_round_trips() {
        let e = Envelope { key: Some("k".into()), headers: vec![("X-A".into(), "b".into())], ..env("s") };
        let row = encode(&e, b"{\"v\":1}\n\x00\xff");
        let (back, body) = decode(&row).unwrap();
        assert_eq!((back, body), (e, &b"{\"v\":1}\n\x00\xff"[..]));
        assert!(decode(b"abc").is_none() && decode(&[0, 0, 0, 9, 1]).is_none());
    }

    #[test]
    fn answers_are_judged_as_the_rfc_says() {
        for ok in [200, 201, 204, 299] {
            assert!(classify(ok).is_ok());
        }
        for retry in [401, 403, 408, 425, 429, 500, 502, 503] {
            assert!(matches!(classify(retry), Err(SendError::Retry(_))), "{retry}");
        }
        for reject in [301, 302, 400, 404, 409, 413, 422] {
            assert!(matches!(classify(reject), Err(SendError::Declined(_))), "{reject}");
        }
    }

    #[tokio::test]
    async fn http_waits_on_a_5xx_rejects_a_4xx_and_keeps_the_order() {
        let (base, seen) = server(vec![503, 503, 200, 422, 200]);
        let dir = tmp("http");
        let out = StreamOut::new("erp", "http", outbox(&dir), "inst");
        let dead = Arc::new(DeadLetters::in_memory());
        let st = Arc::new(DeliveryStats::default());
        let specs = [spec(
            "s",
            json!({"type": "http", "connection": "erp", "path": "v1/in", "method": "PUT", "headers": {"X-Site": "a"}}),
        )];
        out.attach(&specs, &HashMap::from([("s".to_string(), st.clone())]), &dead);
        let sender = sender_for(&http_conn(&base), out.sinks()).unwrap();
        let stop = CancellationToken::new();
        let task =
            tokio::spawn(out.clone().run(sender, (Duration::from_millis(20), Duration::from_millis(40)), stop.clone()));
        for i in 0..3 {
            let mut e = env("s");
            e.content_type = Some("application/json".into());
            out.put("v1/in?n=1", &e, format!("{{\"i\":{i}}}").as_bytes()).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while lock(&out.outbox).count() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the outbox drains");
        stop.cancel();
        task.await.unwrap();
        let seen = seen.lock().unwrap().clone();
        // message 0: 503, 503, then 200; message 1: 422 (rejected, not retried); message 2: 200
        assert_eq!(seen.len(), 5, "{seen:#?}");
        assert!(seen[0].starts_with("PUT /api/v1/in?n=1 |"), "{}", seen[0]);
        let low = seen[0].to_lowercase();
        assert!(low.contains("x-site: a") && low.contains("content-type: application/json"), "{low}");
        assert!(low.contains("idempotency-key: s:inst:"), "{low}");
        assert!(
            seen[0].ends_with("| {\"i\":0}") && seen[3].ends_with("| {\"i\":1}") && seen[4].ends_with("| {\"i\":2}"),
            "{seen:#?}"
        );
        assert_eq!(out.delivered(), 2);
        assert_eq!(st.rejected.load(Ordering::Relaxed), 1);
        assert_eq!(dead.count("s"), 1);
        assert!(dead.list("s", 5)[0]["reason"].as_str().unwrap().contains("422"));
        assert_eq!(out.connected(), Some(true));
    }

    #[tokio::test]
    async fn an_answer_of_no_for_good_proves_the_connection_works() {
        // the service is down (503), then comes back answering 422 to the only message
        let (base, _seen) = server(vec![503, 422]);
        let out = StreamOut::new("erp", "http", outbox(&tmp("declined")), "inst");
        let dead = Arc::new(DeadLetters::in_memory());
        out.attach(
            &[spec("s", json!({"type": "http", "connection": "erp", "path": "p"}))],
            &HashMap::from([("s".to_string(), Arc::new(DeliveryStats::default()))]),
            &dead,
        );
        let sender = sender_for(&http_conn(&base), out.sinks()).unwrap();
        let stop = CancellationToken::new();
        let task =
            tokio::spawn(out.clone().run(sender, (Duration::from_millis(20), Duration::from_millis(40)), stop.clone()));
        out.put("p", &env("s"), b"x").unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while lock(&out.outbox).count() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the outbox drains");
        stop.cancel();
        task.await.unwrap();
        assert_eq!(dead.count("s"), 1);
        assert_eq!((out.connected(), out.last_error()), (Some(true), None));
    }

    /// Rejects the payload `bad`, writes everything else, and fails its first flush.
    struct FlushFails {
        flushes: Mutex<u32>,
        written: Mutex<Vec<String>>,
    }
    impl Sender for FlushFails {
        fn send(&self, item: &Item) -> Result<(), SendError> {
            if item.payload == b"bad" {
                return Err(SendError::Reject("no".into()));
            }
            lock(&self.written).push(String::from_utf8_lossy(&item.payload).into_owned());
            Ok(())
        }
        fn flush(&self) -> Result<(), SendError> {
            let mut n = lock(&self.flushes);
            *n += 1;
            if *n == 1 {
                Err(SendError::Retry("disk".into()))
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn a_failed_flush_writes_the_batch_again_but_dead_letters_a_rejected_row_once() {
        let out = StreamOut::new("erp", "http", outbox(&tmp("flush")), "inst");
        let dead = Arc::new(DeadLetters::in_memory());
        let st = Arc::new(DeliveryStats::default());
        out.attach(
            &[spec("s", json!({"type": "http", "connection": "erp", "path": "p"}))],
            &HashMap::from([("s".to_string(), st.clone())]),
            &dead,
        );
        let sender = Arc::new(FlushFails { flushes: Mutex::new(0), written: Mutex::new(Vec::new()) });
        let stop = CancellationToken::new();
        let task = tokio::spawn(out.clone().run(
            sender.clone(),
            (Duration::from_millis(20), Duration::from_millis(40)),
            stop.clone(),
        ));
        for body in ["a", "bad", "b"] {
            out.put("p", &env("s"), body.as_bytes()).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while lock(&out.outbox).count() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the outbox drains");
        stop.cancel();
        task.await.unwrap();
        // the first pass wrote a and b, the flush failed, the second pass wrote them again: at least once
        assert_eq!(*lock(&sender.written), ["a", "b", "a", "b"]);
        assert_eq!(dead.count("s"), 1, "the rejected row is a dead letter once, not once per pass");
        assert_eq!(st.rejected.load(Ordering::Relaxed), 1);
        assert_eq!(out.delivered(), 2, "a row counts when it is safe, not each time it is written");
    }

    #[test]
    fn a_connection_refused_is_a_retry_and_an_unknown_stream_is_a_dead_letter() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let out = StreamOut::new("erp", "http", outbox(&tmp("refused")), "i");
        let sender = HttpSender::new(&http_conn(&format!("http://127.0.0.1:{port}")), out.sinks()).unwrap();
        out.attach(
            &[spec("s", json!({"type": "http", "connection": "erp", "path": "p"}))],
            &HashMap::new(),
            &Arc::new(DeadLetters::in_memory()),
        );
        let item = |stream: &str| Item {
            id: 1,
            target: "p".into(),
            env: env(stream),
            payload: b"x".to_vec(),
            key: "k".into(),
        };
        assert!(matches!(sender.send(&item("s")), Err(SendError::Retry(_))));
        assert!(
            matches!(sender.send(&item("gone")), Err(SendError::Reject(m)) if m.contains("not part of the project"))
        );
    }

    #[test]
    fn bearer_and_basic_auth_come_from_the_environment_never_the_config() {
        let (base, seen) = server(vec![200]);
        let sinks = Arc::new(RwLock::new(HashMap::from([(
            "s".to_string(),
            serde_json::from_value::<SinkSpec>(json!({"type": "http", "connection": "c", "path": "p"})).unwrap(),
        )])));
        let item = Item { id: 1, target: "p".into(), env: env("s"), payload: b"x".to_vec(), key: "k".into() };
        let cfg = serde_json::from_value::<ConnectionCfg>(
            json!({"type": "http", "base_url": base, "auth": "bearer_env", "token_env": "OPENCAP_TEST_NO_SUCH_TOKEN_VAR"}),
        )
        .unwrap();
        let s = HttpSender::new(&cfg, sinks.clone()).unwrap();
        let e = s.send(&item).unwrap_err();
        assert!(matches!(&e, SendError::Retry(m) if m.contains("OPENCAP_TEST_NO_SUCH_TOKEN_VAR is not set")), "{e:?}");
        assert!(seen.lock().unwrap().is_empty(), "nothing was sent without the token");
        std::env::set_var("OPENCAP_TEST_TOKEN_VAR", "s3cret");
        let cfg = serde_json::from_value::<ConnectionCfg>(
            json!({"type": "http", "base_url": base, "auth": "bearer_env", "token_env": "OPENCAP_TEST_TOKEN_VAR"}),
        )
        .unwrap();
        HttpSender::new(&cfg, sinks).unwrap().send(&item).unwrap();
        assert!(seen.lock().unwrap()[0].to_lowercase().contains("authorization: bearer s3cret"));
    }

    #[test]
    fn a_header_from_a_message_cannot_add_a_second_authorization_or_key() {
        std::env::set_var("OPENCAP_TEST_TOKEN_VAR2", "real");
        let (base, seen) = server(vec![200]);
        let sinks = Arc::new(RwLock::new(HashMap::from([(
            "s".to_string(),
            serde_json::from_value::<SinkSpec>(json!({"type": "http", "connection": "c", "path": "p"})).unwrap(),
        )])));
        let mut e = env("s");
        e.content_type = Some("text/plain".into());
        e.headers = vec![
            ("Authorization".into(), "Bearer forged".into()),
            ("idempotency-key".into(), "forged".into()),
            ("Content-Type".into(), "text/forged".into()),
            ("X-Ok".into(), "1".into()),
        ];
        let item = Item { id: 1, target: "p".into(), env: e, payload: b"x".to_vec(), key: "k".into() };
        let cfg = serde_json::from_value::<ConnectionCfg>(
            json!({"type": "http", "base_url": base, "auth": "bearer_env", "token_env": "OPENCAP_TEST_TOKEN_VAR2"}),
        )
        .unwrap();
        HttpSender::new(&cfg, sinks).unwrap().send(&item).unwrap();
        let low = seen.lock().unwrap()[0].to_lowercase();
        assert_eq!(low.matches("authorization:").count(), 1, "{low}");
        assert!(low.contains("authorization: bearer real") && low.contains("idempotency-key: k"), "{low}");
        assert!(
            low.contains("content-type: text/plain") && !low.contains("forged") && low.contains("x-ok: 1"),
            "{low}"
        );
    }

    fn file_fixture(sink: serde_json::Value) -> (FileSender, PathBuf) {
        let dir = tmp("file");
        let sinks = Arc::new(RwLock::new(HashMap::from([(
            "s".to_string(),
            serde_json::from_value::<SinkSpec>(sink).unwrap(),
        )])));
        let cfg = ConnectionCfg::File { directory: dir.to_string_lossy().into_owned() };
        (FileSender::new(&cfg, sinks).unwrap(), dir)
    }

    fn put(s: &FileSender, target: &str, text: &str) -> Result<(), SendError> {
        s.send(&Item {
            id: 1,
            target: target.into(),
            env: env("s"),
            payload: text.as_bytes().to_vec(),
            key: "k".into(),
        })
    }

    #[test]
    fn a_file_gets_a_header_once_and_one_line_per_message() {
        let (s, dir) = file_fixture(json!({"type": "file", "connection": "c", "path": "a/b.csv", "header": "ts,v"}));
        put(&s, "a/b.csv", "1,2").unwrap();
        put(&s, "a/b.csv", "3,4\n").unwrap();
        s.flush().unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a/b.csv")).unwrap(), "ts,v\n1,2\n3,4\n");
    }

    #[test]
    fn a_file_rotates_by_size_atomically_and_keeps_max_files() {
        let (s, dir) = file_fixture(json!({"type": "file", "connection": "c", "path": "l.log",
                                           "rotate": {"by": "size", "max_bytes": 1024}, "max_files": 2}));
        let line = "x".repeat(399);
        for _ in 0..16 {
            put(&s, "l.log", &line).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        s.flush().unwrap();
        let mut names: Vec<String> =
            std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names.len(), 3, "the live file and two rotated ones: {names:?}");
        assert!(names.contains(&"l.log".to_string()));
        for n in &names {
            let len = std::fs::metadata(dir.join(n)).unwrap().len();
            assert!(len <= 1024, "{n} is {len} bytes");
        }
    }

    #[test]
    fn pruning_removes_only_rotated_copies_of_its_own_file_oldest_first() {
        let dir = tmp("prune");
        let touch = |n: &str| std::fs::write(dir.join(n), n).unwrap();
        for n in [
            "level.log",
            "level.20261201.log",
            "level.20261201-1.log",
            "level.20261202.log",
            "level.20261203T101500123.log",
            // not ours: another file and another stream's files that share the prefix
            "level.summary.log",
            "level.20261201.csv",
            "level.2026x.log",
            "levels.20261201.log",
            "level.-1.log",
        ] {
            touch(n);
        }
        prune(&dir.join("level.log"), 2);
        let mut left: Vec<String> =
            std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(
            left,
            [
                "level.-1.log",
                "level.20261201.csv",
                "level.20261202.log",
                "level.20261203T101500123.log",
                "level.2026x.log",
                "level.log",
                "level.summary.log",
                "levels.20261201.log"
            ],
            "the two newest rotated copies stay; -1 of the same day counts as newer than the day itself"
        );
    }

    #[test]
    fn a_file_path_cannot_leave_the_directory() {
        let (s, _dir) = file_fixture(json!({"type": "file", "connection": "c", "path": "a.txt"}));
        for bad in ["../x", "a/../../x", "/etc/passwd", "a//b", "C:/x", "a\\b", ""] {
            assert!(matches!(put(&s, bad, "x"), Err(SendError::Reject(_))), "{bad:?}");
        }
    }

    #[test]
    fn a_daily_file_starts_a_new_file_when_the_day_changes() {
        let (s, dir) =
            file_fixture(json!({"type": "file", "connection": "c", "path": "d.log", "rotate": {"by": "daily"}}));
        put(&s, "d.log", "today").unwrap();
        s.flush().unwrap();
        // make the live file look like yesterday's
        let f = std::fs::OpenOptions::new().write(true).open(dir.join("d.log")).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 86_400)).unwrap();
        drop(f);
        put(&s, "d.log", "new day").unwrap();
        s.flush().unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("d.log")).unwrap(), "new day\n");
        let rotated: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "d.log")
            .collect();
        assert_eq!(rotated.len(), 1, "{rotated:?}");
        assert_eq!(std::fs::read_to_string(dir.join(&rotated[0])).unwrap(), "today\n");
    }
}
