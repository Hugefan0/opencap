//! MQTT link to the broker (Python `opencap.north.mqtt`), on rumqttc.
//!
//! `publish()` only appends to the SQLite outbox and wakes the drainer: it never waits on
//! the network. `run()` is the connect loop:
//!
//! 1. connect (backoff 1 s, 2 s, 4 s ... 30 s between failed attempts; reset after a
//!    successful connect), with the LWT `<topic_prefix>/poller/<slug(instance)>/status` =
//!    `offline` (retained, QoS 1);
//! 2. publish `online` (retained, QoS 1) directly, not through the outbox;
//! 3. drain the outbox strictly in id order with a **sliding window**: up to `mqtt.max_inflight` messages are
//!    handed to rumqttc (which writes them in order) and not yet acknowledged; every PUBACK frees a slot, which is
//!    refilled at once with the next rows (`StoreAndForward::peek_after`). A row is deleted only when it and every
//!    row before it has been acknowledged, in ONE `ack()` call per wake-up, so an acknowledgement that overtakes
//!    another waits and the outbox stays a contiguous run of rows;
//! 4. on any connection problem the session ends and the loop goes back to 1. Everything in flight is forgotten
//!    (clean session) and the next session starts again from the oldest row that was not deleted: QoS 1 = at
//!    least once, and up to `max_inflight` messages the broker already holds can arrive a second time. A session
//!    also fails when the OLDEST message in flight has waited for its PUBACK longer than `ack_timeout_s`.
//!
//! Each connection uses a NEW rumqttc client and event loop (clean session): in-flight
//! state is never reused; the outbox is the only source of truth. PUBACKs are matched
//! to rows through the packet ids rumqttc reports for each outgoing publish: its `Outgoing::Publish` events come in
//! the order the requests were written (`Pipe`).
//!
//! `mqtt_published_total` counts outbox messages acknowledged by the broker; the link's
//! own `online`/`offline` messages are not counted.

use std::collections::{HashMap, VecDeque};
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use base64::Engine as _;
use rumqttc::{
    AsyncClient, ClientError, Event, EventLoop, LastWill, MqttOptions, Outgoing, Packet, QoS, TlsConfiguration, Transport,
};
use tokio::sync::mpsc::{self, error::TryRecvError};
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use opencap_core::config::{slug, MqttCfg};
use opencap_core::metrics::METRICS;
use prometheus::{Histogram, IntCounter, IntGauge};

use crate::saf::{OutMsg, StoreAndForward};

pub const ONLINE: &[u8] = b"online";
pub const OFFLINE: &[u8] = b"offline";

/// `<prefix>/poller/<slug(instance)>/status`; `prefix` is `mqtt.topic_prefix` (D-028).
pub fn lwt_topic(instance: &str, prefix: &str) -> String {
    format!("{prefix}/poller/{}/status", slug(instance))
}

/// Connection options for `cfg`'s broker under `client_id`: keep-alive, clean session,
/// credentials (password from `password_env`) and TLS. Each agent adds its own Will and limits
/// (the MQTT link here, the Sparkplug edge node in `engine/north/sparkplug`).
pub fn client_options(cfg: &MqttCfg, client_id: &str) -> Result<MqttOptions, String> {
    let port = u16::try_from(cfg.port).map_err(|_| format!("bad MQTT port {}", cfg.port))?;
    let mut mo = MqttOptions::new(client_id.to_string(), cfg.host.clone(), port);
    mo.set_keep_alive(Duration::from_secs(cfg.keepalive_s.max(1) as u64));
    mo.set_clean_session(true);
    if let Some(user) = &cfg.username {
        let password = cfg.password_env.as_ref().and_then(|e| std::env::var(e).ok()).unwrap_or_default();
        mo.set_credentials(user.clone(), password);
    }
    if cfg.tls {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let tls = match &cfg.ca_file {
            Some(path) => {
                let ca = std::fs::read(path).map_err(|e| format!("cannot read ca_file {path}: {e}"))?;
                TlsConfiguration::Simple { ca, alpn: None, client_auth: None }
            }
            None => TlsConfiguration::default(),
        };
        mo.set_transport(Transport::Tls(tls));
    }
    Ok(mo)
}

/// Network options every opencap MQTT connection uses: `TCP_NODELAY`, and a connect timeout in seconds when given.
///
/// rumqttc leaves Nagle's algorithm on. Against a broker that does the same (Mosquitto's default) the last PUBACKs of a
/// burst wait for the client's delayed ACK, about 40 ms, and a stop-and-wait drain then sends one window per 40 ms; a
/// stream of small QoS 0 packets is held back the same way. Small packets go out at once instead.
pub fn set_nodelay(el: &mut EventLoop, connect_timeout_s: Option<f64>) {
    let mut net = el.network_options();
    if let Some(t) = connect_timeout_s {
        net.set_connection_timeout(t.ceil().max(1.0) as u64);
    }
    net.set_tcp_nodelay(true);
    el.set_network_options(net);
}

/// Reject topics a broker would refuse; such a row would block the outbox forever.
pub fn check_topic(topic: &str) -> Result<(), String> {
    if topic.is_empty() {
        return Err("MQTT topic must be a non-empty string".into());
    }
    if topic.contains('+') || topic.contains('#') || topic.contains('\0') {
        return Err(format!("invalid MQTT publish topic {topic:?} (wildcard or NUL)"));
    }
    if topic.starts_with('$') {
        return Err(format!("invalid MQTT publish topic {topic:?} (leading '$' is reserved)"));
    }
    if topic.len() > 65535 {
        return Err("MQTT topic longer than 65535 bytes".into());
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct LinkOptions {
    pub backoff_min_s: f64,
    pub backoff_max_s: f64,
    pub ack_timeout_s: f64,
    pub connect_timeout_s: f64,
    /// Largest MQTT packet we send or accept (MQTT's own limit is 256 MiB).
    pub max_packet_size: usize,
    /// Publish `online` / `offline` on the node's status topic and leave it as the will. The node's own link does;
    /// a link of an output stream's connection (RFC 0006) belongs to somebody else's broker and does not.
    pub status_topic: bool,
}

impl Default for LinkOptions {
    fn default() -> Self {
        Self {
            backoff_min_s: 1.0,
            backoff_max_s: 30.0,
            ack_timeout_s: 30.0,
            connect_timeout_s: 10.0,
            max_packet_size: 268_435_455,
            status_topic: true,
        }
    }
}

#[derive(Debug)]
enum LinkEvent {
    Sent(u16),
    Acked(u16),
    Lost(String),
}

enum Ended {
    Stopped,
}

/// The link's series of `mqtt_inflight`, `mqtt_ack_seconds` and `mqtt_resent_total`, resolved once (`agent` is the
/// outbox's: `mqtt`, `streams-<connection>`).
struct LinkMetrics {
    inflight: IntGauge,
    ack_seconds: Histogram,
    resent: IntCounter,
}

impl LinkMetrics {
    fn new(agent: &str) -> Self {
        let agent = if agent.is_empty() { "mqtt" } else { agent };
        Self {
            inflight: METRICS.mqtt_inflight.with_label_values(&[agent]),
            ack_seconds: METRICS.mqtt_ack_seconds.with_label_values(&[agent]),
            resent: METRICS.mqtt_resent.with_label_values(&[agent]),
        }
    }
}

pub struct MqttLink {
    cfg: MqttCfg,
    /// A user name is configured but its password is not available (`password_env` empty or unset): the broker would
    /// refuse every connection, so nothing is queued for it (see [`credentials_missing`]).
    no_credentials: bool,
    /// Messages not queued for that reason.
    skipped_no_credentials: AtomicU64,
    pub lwt_topic: String,
    pub client_id: String,
    saf: Arc<StdMutex<StoreAndForward>>,
    opts: LinkOptions,
    wake: Notify,
    stop_signal: Notify,
    connected: AtomicBool,
    stopping: AtomicBool,
    established: AtomicBool,
    /// Successful connections so far.
    pub connects: AtomicU64,
    last_error: StdMutex<Option<String>>,
    tap: Option<StdMutex<std::fs::File>>,
    /// Messages of non-durable streams (RFC 0006 §7 `durable: false`): a bounded in-memory queue sent ahead of the
    /// outbox, lost when the process stops or the connection breaks while they are in flight.
    volatile: StdMutex<(VecDeque<OutMsg>, usize)>,
    metrics: LinkMetrics,
}

fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn qos_of(q: i64) -> QoS {
    match q {
        0 => QoS::AtMostOnce,
        2 => QoS::ExactlyOnce,
        _ => QoS::AtLeastOnce,
    }
}

/// True when `cfg` names a user but the password is not there: `username` is set and the variable `password_env` names is
/// unset or empty. A broker without a user name (anonymous, as in the demo) is not affected. The environment is read when
/// the link is built, so a password set later takes effect at the next start (D-028: the link is built once).
pub fn credentials_missing(cfg: &MqttCfg) -> bool {
    credentials_missing_with(cfg, &|name| std::env::var(name).ok())
}

pub fn credentials_missing_with(cfg: &MqttCfg, env: &dyn Fn(&str) -> Option<String>) -> bool {
    let named = cfg.username.as_deref().is_some_and(|u| !u.is_empty());
    named && !cfg.password_env.as_deref().filter(|e| !e.is_empty()).and_then(env).is_some_and(|p| !p.is_empty())
}

impl MqttLink {
    pub fn new(cfg: MqttCfg, instance: &str, saf: Arc<StdMutex<StoreAndForward>>, opts: LinkOptions) -> Self {
        // Test instrumentation (conformance suite): every message handed to the link is also
        // appended to this file, as JSON lines, BEFORE it enters the outbox.
        let tap = std::env::var_os("OPENCAP_PUBLISH_TAP")
            .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok().map(StdMutex::new));
        let no_credentials = credentials_missing(&cfg);
        let metrics = LinkMetrics::new(lock(&saf).agent());
        if no_credentials {
            warn!(
                host = %cfg.host,
                port = cfg.port,
                username = cfg.username.as_deref().unwrap_or_default(),
                password_env = cfg.password_env.as_deref().unwrap_or_default(),
                "mqtt_credentials_missing: a user name is set but its password is not; nothing is queued for MQTT until it is (set the variable and restart)"
            );
        }
        Self {
            no_credentials,
            skipped_no_credentials: AtomicU64::new(0),
            client_id: cfg.client_id.clone().unwrap_or_else(|| instance.to_string()),
            lwt_topic: lwt_topic(instance, &cfg.topic_prefix),
            cfg,
            saf,
            opts,
            wake: Notify::new(),
            stop_signal: Notify::new(),
            connected: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            established: AtomicBool::new(false),
            connects: AtomicU64::new(0),
            last_error: StdMutex::new(None),
            tap,
            volatile: StdMutex::new((VecDeque::new(), 0)),
            metrics,
        }
    }

    /// Messages that were not queued because the MQTT credentials are missing (zero when they are not).
    pub fn skipped_no_credentials(&self) -> u64 {
        self.skipped_no_credentials.load(Ordering::Relaxed)
    }

    /// Count a message that is not queued; true when that is the case.
    fn skip_without_credentials(&self) -> bool {
        if self.no_credentials {
            self.skipped_no_credentials.fetch_add(1, Ordering::Relaxed);
        }
        self.no_credentials
    }

    /// Why a message can never be sent (an invalid topic, a packet over the link's limit), or `None`. The link
    /// drops such a message at send time; a stream checks first so it can keep it as a dead letter.
    pub fn reject_reason(&self, topic: &str, payload: &[u8]) -> Option<String> {
        if let Err(e) = check_topic(topic) {
            return Some(e);
        }
        if !rumqttc::valid_topic(topic) {
            return Some("rejected by the MQTT client: not a valid topic".into());
        }
        if topic.len() + payload.len() + 16 > self.opts.max_packet_size {
            return Some(format!("payload too large: the packet limit is {} bytes", self.opts.max_packet_size));
        }
        None
    }

    /// Queue a message of a non-durable stream in memory, ahead of the outbox. At most `max_bytes` wait: when full,
    /// `drop_newest` refuses this message, otherwise the oldest are dropped to make room. Returns how many were
    /// dropped. Never waits on the network.
    pub fn publish_volatile(
        &self,
        topic: &str,
        payload: &[u8],
        qos: i64,
        retain: bool,
        max_bytes: usize,
        drop_newest: bool,
    ) -> Result<usize, String> {
        check_topic(topic)?;
        if self.skip_without_credentials() {
            return Ok(0);
        }
        let size = topic.len() + payload.len();
        let mut dropped = 0;
        {
            let mut q = lock(&self.volatile);
            if size > max_bytes {
                return Err(format!("the message ({size} bytes) is larger than the memory queue ({max_bytes} bytes)"));
            }
            while q.1 + size > max_bytes {
                if drop_newest {
                    return Err("the memory queue is full (drop: newest)".into());
                }
                let Some(old) = q.0.pop_front() else { break };
                q.1 -= old.topic.len() + old.payload.len();
                dropped += 1;
            }
            q.0.push_back(OutMsg { id: -1, topic: topic.to_string(), payload: payload.to_vec(), qos, retain });
            q.1 += size;
        }
        self.wake.notify_one();
        Ok(dropped)
    }

    /// Messages and bytes waiting in the memory queue of non-durable streams.
    pub fn volatile_backlog(&self) -> (usize, usize) {
        let q = lock(&self.volatile);
        (q.0.len(), q.1)
    }

    fn take_volatile(&self, n: usize) -> Vec<OutMsg> {
        let mut q = lock(&self.volatile);
        let n = n.min(q.0.len());
        let out: Vec<OutMsg> = q.0.drain(..n).collect();
        q.1 -= out.iter().map(|m| m.topic.len() + m.payload.len()).sum::<usize>();
        out
    }

    /// Messages kept in flight: `mqtt.max_inflight`, held to its range.
    fn max_inflight(&self) -> usize {
        let range = opencap_core::config::MQTT_MAX_INFLIGHT_RANGE;
        self.cfg.max_inflight.clamp(*range.start(), *range.end()) as usize
    }

    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn is_secure(&self) -> bool {
        self.cfg.tls
    }

    pub fn last_error(&self) -> Option<String> {
        lock(&self.last_error).clone()
    }

    pub fn saf(&self) -> &Arc<StdMutex<StoreAndForward>> {
        &self.saf
    }

    /// Queue a message (outbox first). Never waits on the network.
    pub fn publish(&self, topic: &str, payload: &[u8], retain: bool) -> Result<(), String> {
        check_topic(topic)?;
        if self.skip_without_credentials() {
            return Ok(());
        }
        if let Some(tap) = &self.tap {
            let line = serde_json::json!({
                "topic": topic,
                "payload_b64": base64::engine::general_purpose::STANDARD.encode(payload),
            });
            let mut f = lock(tap);
            let _ = f.write_all(format!("{line}\n").as_bytes());
        }
        lock(&self.saf).put(topic, payload, self.cfg.qos, retain).map_err(|e| e.to_string())?;
        self.wake.notify_one();
        Ok(())
    }

    /// Queue a message with its own QoS (outbox first). Never waits on the network.
    pub fn publish_qos(&self, topic: &str, payload: &[u8], qos: i64, retain: bool) -> Result<(), String> {
        check_topic(topic)?;
        if self.skip_without_credentials() {
            return Ok(());
        }
        lock(&self.saf).put(topic, payload, qos, retain).map_err(|e| e.to_string())?;
        self.wake.notify_one();
        Ok(())
    }

    /// Connect / reconnect until `stop()`.
    pub async fn run(self: Arc<Self>) {
        let mut backoff = self.opts.backoff_min_s;
        let mut failures = 0u32;
        while !self.stopping.load(Ordering::SeqCst) {
            match self.session().await {
                Ok(Ended::Stopped) => break,
                Err(e) => *lock(&self.last_error) = Some(e),
            }
            if self.stopping.load(Ordering::SeqCst) {
                break;
            }
            let queued = lock(&self.saf).count();
            let err = self.last_error().unwrap_or_default();
            if self.established.load(Ordering::SeqCst) {
                backoff = self.opts.backoff_min_s;
                failures = 0;
                warn!(host = %self.cfg.host, port = self.cfg.port, error = %err, queued, "mqtt_disconnected");
            } else {
                failures += 1;
                if failures == 1 {
                    warn!(host = %self.cfg.host, port = self.cfg.port, error = %err, retry_in_s = backoff,
                          attempt = failures, queued, "mqtt_connect_failed");
                } else {
                    debug!(host = %self.cfg.host, port = self.cfg.port, error = %err, retry_in_s = backoff,
                           attempt = failures, queued, "mqtt_connect_failed");
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs_f64(backoff)) => {}
                _ = self.stop_signal.notified() => {}
            }
            if !self.established.load(Ordering::SeqCst) {
                backoff = (backoff * 2.0).min(self.opts.backoff_max_s);
            }
        }
    }

    /// Publish `offline` (retained) if connected, disconnect cleanly and end `run()`.
    /// Messages still in the outbox stay there for the next start. The caller awaits the
    /// `run()` task afterwards.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.stop_signal.notify_one();
        self.wake.notify_one();
    }

    fn mqtt_options(&self) -> Result<MqttOptions, String> {
        let mut mo = client_options(&self.cfg, &self.client_id)?;
        if self.opts.status_topic {
            mo.set_last_will(LastWill::new(self.lwt_topic.clone(), OFFLINE.to_vec(), QoS::AtLeastOnce, true));
        }
        mo.set_inflight(self.max_inflight() as u16);
        mo.set_max_packet_size(self.opts.max_packet_size, self.opts.max_packet_size);
        Ok(mo)
    }

    /// One connection, from CONNECT until it breaks.
    async fn session(&self) -> Result<Ended, String> {
        self.established.store(false, Ordering::SeqCst);
        let mo = self.mqtt_options()?;
        // the request channel holds the slots not yet written, and a few more: handing a message over never waits
        let (client, mut el) = AsyncClient::new(mo, self.max_inflight() + 8);
        set_nodelay(&mut el, Some(self.opts.connect_timeout_s));
        let connect_timeout = Duration::from_secs_f64(self.opts.connect_timeout_s + 1.0);
        let connack = tokio::time::timeout(connect_timeout, async {
            loop {
                match el.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => return Ok(()),
                    Ok(_) => continue,
                    Err(e) => return Err(e.to_string()),
                }
            }
        })
        .await;
        match connack {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("Operation timed out".into()),
        }
        self.established.store(true, Ordering::SeqCst);
        self.connected.store(true, Ordering::SeqCst);
        self.connects.fetch_add(1, Ordering::SeqCst);
        *lock(&self.last_error) = None;
        info!(host = %self.cfg.host, port = self.cfg.port, client_id = %self.client_id, tls = self.is_secure(),
              queued = lock(&self.saf).count(), "mqtt_connected");

        let (tx, mut rx) = mpsc::unbounded_channel::<LinkEvent>();
        let poller = tokio::spawn(async move {
            loop {
                let ev = match el.poll().await {
                    Ok(Event::Outgoing(Outgoing::Publish(pkid))) => LinkEvent::Sent(pkid),
                    Ok(Event::Incoming(Packet::PubAck(a))) => LinkEvent::Acked(a.pkid),
                    Ok(Event::Incoming(Packet::PubComp(a))) => LinkEvent::Acked(a.pkid),
                    Ok(_) => continue,
                    Err(e) => {
                        let _ = tx.send(LinkEvent::Lost(e.to_string()));
                        return;
                    }
                };
                if tx.send(ev).is_err() {
                    return;
                }
            }
        });
        let result = self.online_then_drain(&client, &mut rx).await;
        self.connected.store(false, Ordering::SeqCst);
        if matches!(result, Ok(Ended::Stopped)) {
            let _ = client.try_disconnect();
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                while let Some(ev) = rx.recv().await {
                    if matches!(ev, LinkEvent::Lost(_)) {
                        break;
                    }
                }
            })
            .await;
        }
        poller.abort();
        result
    }

    async fn online_then_drain(
        &self,
        client: &AsyncClient,
        rx: &mut mpsc::UnboundedReceiver<LinkEvent>,
    ) -> Result<Ended, String> {
        let mut pipe = Pipe::new(self.max_inflight());
        pipe.ack_seconds = Some(self.metrics.ack_seconds.clone());
        let result = self.drain(client, rx, &mut pipe).await;
        // what is still in flight is forgotten (clean session) and goes out again with the next session
        let again = pipe.rows_in_flight();
        if again > 0 {
            self.metrics.resent.inc_by(again as u64);
            debug!(rows = again, "mqtt_in_flight_at_session_end");
        }
        self.metrics.inflight.set(0);
        result
    }

    /// The session's work: `online`, then the outbox through the window, until it breaks or the link is stopped.
    async fn drain(
        &self,
        client: &AsyncClient,
        rx: &mut mpsc::UnboundedReceiver<LinkEvent>,
        pipe: &mut Pipe,
    ) -> Result<Ended, String> {
        let ack_timeout = Duration::from_secs_f64(self.opts.ack_timeout_s);
        if self.opts.status_topic {
            let online =
                OutMsg { id: -1, topic: self.lwt_topic.clone(), payload: ONLINE.to_vec(), qos: 1, retain: true };
            self.submit(client, pipe, &online).await?;
        }
        let mut event: Option<LinkEvent> = None;
        loop {
            // what the broker has said so far, and the rows that are now safe: one transaction for all of them
            let (failure, deleted) = self.collect(pipe, rx, event.take())?;
            if let Some(e) = failure {
                return Err(e);
            }
            if pipe.oldest_unacked().is_some_and(|t| t.elapsed() >= ack_timeout) {
                return Err("Operation timed out".into());
            }
            if self.stopping.load(Ordering::SeqCst) {
                return Ok(self.shut_down(client, rx, pipe).await);
            }
            // refill the free slots: the rows after the last one handed over, then the volatile messages
            let free = pipe.free();
            let (handed, attend) = if free == 0 {
                (0, false)
            } else {
                match self.refill(client, pipe, free).await {
                    Ok(x) => x,
                    Err(e) => {
                        // the connection went while sending: the rows already acknowledged are still deleted
                        let _ = self.collect(pipe, rx, None);
                        return Err(e);
                    }
                }
            };
            if handed > 0 || deleted > 0 {
                continue; // the broker may have answered meanwhile
            }
            // nothing to send and nothing new from the broker: wait for either
            let deadline = pipe.oldest_unacked().map(|t| t + ack_timeout);
            let recheck = async {
                // a paused or unavailable outbox has nothing to wake this loop: look again every second
                if attend {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let expiry = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                // a new message matters only while a slot is free; a stop matters always
                _ = self.wake.notified(), if free > 0 => {}
                _ = self.stop_signal.notified() => {}
                _ = recheck => {}
                _ = expiry => {}
                ev = rx.recv() => {
                    event = Some(ev.unwrap_or_else(|| LinkEvent::Lost("event loop ended".into())));
                }
            }
        }
    }

    /// Take the events rumqttc has reported (`first`, then whatever is in the channel) and delete the rows the broker
    /// has acknowledged in order. Returns the first failure the events reported, and how many slots were deleted.
    fn collect(
        &self,
        pipe: &mut Pipe,
        rx: &mut mpsc::UnboundedReceiver<LinkEvent>,
        first: Option<LinkEvent>,
    ) -> Result<(Option<String>, usize), String> {
        let mut failure = first.and_then(|ev| pipe.on_event(ev));
        while failure.is_none() {
            match rx.try_recv() {
                Ok(ev) => failure = pipe.on_event(ev),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => failure = Some("event loop ended".into()),
            }
        }
        let done = pipe.pop_acked();
        self.delete_acked(&done)?;
        self.metrics.inflight.set(pipe.unacked as i64);
        Ok((failure, done.len()))
    }

    /// Hand the next messages to the client: up to `free` of them, the outbox rows first. Returns how many, and whether
    /// the outbox needs a look again without a message to wake it (paused, file unavailable).
    async fn refill(&self, client: &AsyncClient, pipe: &mut Pipe, free: usize) -> Result<(usize, bool), String> {
        let (mut batch, attend) = {
            let mut saf = lock(&self.saf);
            (saf.peek_after(pipe.cursor, free).map_err(|e| e.to_string())?, saf.needs_attention())
        };
        let room = free - batch.len();
        if room > 0 {
            batch.extend(self.take_volatile(room));
        }
        for m in &batch {
            self.submit(client, pipe, m).await?;
        }
        self.metrics.inflight.set(pipe.unacked as i64);
        Ok((batch.len(), attend))
    }

    /// Give one message to the client and keep a slot for it. A message that can never be sent (too large, a topic the
    /// client refuses) would block the outbox for ever: it takes a slot that is already done, and is deleted in its
    /// turn. Messages with id < 0 are the link's own (online/offline) and not in the outbox.
    async fn submit(&self, client: &AsyncClient, pipe: &mut Pipe, m: &OutMsg) -> Result<(), String> {
        let now = Instant::now();
        if m.id >= 0 {
            pipe.cursor = m.id;
        }
        if m.topic.len() + m.payload.len() + 16 > self.opts.max_packet_size {
            error!(id = m.id, topic = %m.topic, error = "payload too large", "mqtt_message_rejected");
            pipe.push_rejected(m.id, now);
            return Ok(());
        }
        match client.publish(m.topic.clone(), qos_of(m.qos), m.retain, m.payload.clone()).await {
            Ok(()) => pipe.push(m.id, m.qos == 0, now),
            Err(ClientError::Request(_)) | Err(ClientError::TryRequest(_)) if !rumqttc::valid_topic(&m.topic) => {
                error!(id = m.id, topic = %m.topic, error = "rejected by the MQTT client", "mqtt_message_rejected");
                pipe.push_rejected(m.id, now);
            }
            // same error for a closed event loop: the connection is gone, keep the row
            Err(_) => return Err("connection lost while sending".into()),
        }
        Ok(())
    }

    /// The link is stopping: give what is in flight a moment to be acknowledged (the rows stay in the outbox if it is
    /// not), say `offline` and end. Best effort, two seconds at most.
    async fn shut_down(
        &self,
        client: &AsyncClient,
        rx: &mut mpsc::UnboundedReceiver<LinkEvent>,
        pipe: &mut Pipe,
    ) -> Ended {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut offline_sent = !self.opts.status_topic;
        let mut event = None;
        while let Ok((None, _)) = self.collect(pipe, rx, event.take()) {
            if !offline_sent && pipe.free() > 0 {
                let offline =
                    OutMsg { id: -1, topic: self.lwt_topic.clone(), payload: OFFLINE.to_vec(), qos: 1, retain: true };
                if self.submit(client, pipe, &offline).await.is_err() {
                    break;
                }
                offline_sent = true;
            }
            if (offline_sent && pipe.is_empty()) || Instant::now() >= deadline {
                break;
            }
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(ev)) => event = Some(ev),
                _ => break,
            }
        }
        Ended::Stopped
    }

    /// Delete the rows the broker acknowledged (in order); count them. Ids below 0 are not in the outbox.
    fn delete_acked(&self, ids: &[i64]) -> Result<(), String> {
        if !ids.is_empty() {
            lock(&self.saf).ack(ids).map_err(|e| e.to_string())?;
            METRICS.mqtt_published.inc_by(ids.len() as u64);
        }
        Ok(())
    }
}

/// One message handed to the client, in the order it was handed over.
struct Slot {
    seq: u64,
    /// The outbox id; below 0 for a message that is not in the outbox (the link's own, a non-durable stream's).
    id: i64,
    /// QoS 0: nothing to wait for once it is written.
    qos0: bool,
    /// The event loop has written it (`Outgoing::Publish`); a message refused locally never is.
    sent: bool,
    pkid: Option<u16>,
    acked: bool,
    /// When it was handed over.
    at: Instant,
}

/// What the drain has handed to rumqttc and not yet deleted: a window of `max` slots in send order.
///
/// rumqttc reports `Outgoing::Publish(pkid)` for each publish in the order it wrote them, so the n-th event belongs to
/// the n-th message handed over that has not had one; `PubAck(pkid)` then names it. An acknowledgement marks its slot;
/// only the contiguous run of acknowledged slots at the front leaves the window (and the outbox), so a PUBACK that
/// overtakes another waits. The window holds at most `max` slots, acknowledged or not, which is what keeps rumqttc's
/// packet ids (1 to `max`, in turn) from meeting a message still in flight.
struct Pipe {
    slots: VecDeque<Slot>,
    /// `seq` of the front slot, and of the next one to be added.
    first_seq: u64,
    next_seq: u64,
    /// `seq` of the first slot that may still wait for its `Outgoing::Publish`.
    scan_seq: u64,
    by_pkid: HashMap<u16, u64>,
    /// Slots not acknowledged yet.
    unacked: usize,
    /// The id of the last outbox row handed to the client: the next refill continues after it.
    cursor: i64,
    max: usize,
    /// `mqtt_ack_seconds` of the link, when there is one.
    ack_seconds: Option<Histogram>,
}

impl Pipe {
    fn new(max: usize) -> Self {
        Self {
            slots: VecDeque::with_capacity(max),
            first_seq: 0,
            next_seq: 0,
            scan_seq: 0,
            by_pkid: HashMap::new(),
            unacked: 0,
            cursor: 0,
            max,
            ack_seconds: None,
        }
    }

    fn free(&self) -> usize {
        self.max.saturating_sub(self.slots.len())
    }

    fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Rows of the outbox in the window, acknowledged or not: all of them are sent again by the next session.
    fn rows_in_flight(&self) -> usize {
        self.slots.iter().filter(|s| s.id >= 0).count()
    }

    fn push(&mut self, id: i64, qos0: bool, now: Instant) {
        self.slots.push_back(Slot { seq: self.next_seq, id, qos0, sent: false, pkid: None, acked: false, at: now });
        self.next_seq += 1;
        self.unacked += 1;
    }

    /// A slot that is done on arrival: the message was refused and will never be sent.
    fn push_rejected(&mut self, id: i64, now: Instant) {
        self.slots.push_back(Slot {
            seq: self.next_seq,
            id,
            qos0: false,
            sent: true,
            pkid: None,
            acked: true,
            at: now,
        });
        self.next_seq += 1;
    }

    fn on_event(&mut self, ev: LinkEvent) -> Option<String> {
        match ev {
            LinkEvent::Sent(pkid) => self.sent(pkid),
            LinkEvent::Acked(pkid) => self.acked(pkid),
            LinkEvent::Lost(e) => return Some(e),
        }
        None
    }

    /// rumqttc wrote the next message (`pkid` 0 for QoS 0).
    fn sent(&mut self, pkid: u16) {
        let mut at = self.scan_seq.saturating_sub(self.first_seq) as usize;
        while self.slots.get(at).is_some_and(|s| s.sent) {
            at += 1;
        }
        let Some(slot) = self.slots.get_mut(at) else { return };
        slot.sent = true;
        if slot.qos0 {
            slot.acked = true;
            self.unacked -= 1;
        } else {
            slot.pkid = Some(pkid);
            self.by_pkid.insert(pkid, slot.seq);
        }
        self.scan_seq = slot.seq + 1;
    }

    /// The broker acknowledged `pkid` (PUBACK, or PUBCOMP for QoS 2). One it does not know is ignored.
    fn acked(&mut self, pkid: u16) {
        let Some(seq) = self.by_pkid.remove(&pkid) else { return };
        if let Some(slot) = seq.checked_sub(self.first_seq).and_then(|i| self.slots.get_mut(i as usize)) {
            if !slot.acked {
                slot.acked = true;
                self.unacked -= 1;
                if let Some(h) = &self.ack_seconds {
                    h.observe(slot.at.elapsed().as_secs_f64());
                }
            }
        }
    }

    /// Take the acknowledged slots off the front, in order; their outbox ids (below 0 are not in the outbox).
    fn pop_acked(&mut self) -> Vec<i64> {
        let mut ids = Vec::new();
        while self.slots.front().is_some_and(|s| s.acked) {
            if let Some(s) = self.slots.pop_front() {
                if s.id >= 0 {
                    ids.push(s.id);
                }
                self.first_seq = s.seq + 1;
            }
        }
        ids
    }

    /// When the oldest slot still waiting for its acknowledgement was handed over.
    fn oldest_unacked(&self) -> Option<Instant> {
        self.slots.iter().find(|s| !s.acked).map(|s| s.at)
    }
}

#[cfg(test)]
mod pipe_tests {
    use super::*;

    fn now() -> Instant {
        Instant::now()
    }

    /// `n` QoS 1 slots with outbox ids 10, 11, ... handed over and written with packet ids 1, 2, ...
    fn sent(n: usize, max: usize) -> Pipe {
        let mut p = Pipe::new(max);
        for i in 0..n {
            p.push(10 + i as i64, false, now());
        }
        for i in 0..n {
            p.sent(1 + i as u16);
        }
        p
    }

    #[test]
    fn acknowledgements_in_order_leave_the_window_as_they_come() {
        let mut p = sent(4, 8);
        assert_eq!((p.free(), p.unacked), (4, 4));
        p.acked(1);
        p.acked(2);
        assert_eq!(p.pop_acked(), [10, 11]);
        assert_eq!((p.free(), p.unacked), (6, 2));
        p.acked(3);
        p.acked(4);
        assert_eq!(p.pop_acked(), [12, 13]);
        assert!(p.is_empty() && p.pop_acked().is_empty());
    }

    #[test]
    fn an_acknowledgement_that_overtakes_another_waits_for_it() {
        let mut p = sent(5, 8);
        p.acked(3);
        p.acked(2);
        p.acked(5);
        assert!(p.pop_acked().is_empty(), "packet 1 is still out: nothing may be deleted");
        // the acknowledged slots keep their place in the window: it does not open before the gap closes
        assert_eq!((p.free(), p.unacked), (3, 2));
        p.acked(1);
        assert_eq!(p.pop_acked(), [10, 11, 12], "the run up to the next gap");
        assert_eq!(p.rows_in_flight(), 2);
        p.acked(4);
        assert_eq!(p.pop_acked(), [13, 14]);
        assert!(p.is_empty());
    }

    #[test]
    fn the_window_never_holds_more_than_its_size_acknowledged_slots_included() {
        let mut p = sent(3, 3);
        assert_eq!(p.free(), 0);
        p.acked(2);
        p.acked(3);
        assert_eq!(p.free(), 0, "slot 1 is out, so 2 and 3 stay: packet ids cannot meet a message in flight");
        p.acked(1);
        p.pop_acked();
        assert_eq!(p.free(), 3);
    }

    #[test]
    fn an_unknown_or_repeated_acknowledgement_is_ignored() {
        let mut p = sent(2, 4);
        p.acked(9);
        p.acked(1);
        p.acked(1);
        assert_eq!(p.unacked, 1);
        assert_eq!(p.pop_acked(), [10]);
        p.acked(1);
        assert_eq!((p.unacked, p.rows_in_flight()), (1, 1));
    }

    #[test]
    fn a_qos0_message_is_done_when_it_is_written_and_a_refused_one_never_waits_for_an_event() {
        let mut p = Pipe::new(8);
        p.push(1, false, now());
        p.push_rejected(2, now());
        p.push(3, true, now()); // QoS 0
        p.push(4, false, now());
        // events come in write order: the refused message has none
        p.sent(7);
        p.sent(0);
        p.sent(8);
        assert_eq!(p.unacked, 2, "slot 1 and slot 4");
        assert!(p.pop_acked().is_empty());
        p.acked(7);
        assert_eq!(p.pop_acked(), [1, 2, 3]);
        p.acked(8);
        assert_eq!(p.pop_acked(), [4]);
    }

    #[test]
    fn a_packet_id_can_be_used_again_once_it_is_acknowledged() {
        let mut p = Pipe::new(2);
        p.push(1, false, now());
        p.push(2, false, now());
        p.sent(1);
        p.sent(2);
        p.acked(1);
        assert_eq!(p.pop_acked(), [1]);
        p.push(3, false, now());
        p.sent(1); // the id comes round again
        p.acked(2);
        assert!(p.pop_acked().len() == 1);
        p.acked(1);
        assert_eq!(p.pop_acked(), [3]);
        assert!(p.is_empty());
    }

    #[test]
    fn messages_outside_the_outbox_take_a_slot_but_are_never_deleted_from_it() {
        let mut p = Pipe::new(4);
        p.push(-1, false, now()); // online
        p.push(5, false, now());
        p.sent(1);
        p.sent(2);
        p.acked(2);
        assert!(p.pop_acked().is_empty());
        p.acked(1);
        assert_eq!(p.pop_acked(), [5]);
        assert_eq!(p.rows_in_flight(), 0);
    }

    #[test]
    fn the_oldest_message_still_waiting_is_the_one_that_times_out() {
        let t0 = now();
        let mut p = Pipe::new(4);
        p.push(1, false, t0);
        p.push(2, false, t0 + Duration::from_secs(5));
        p.sent(1);
        p.sent(2);
        assert_eq!(p.oldest_unacked(), Some(t0));
        p.acked(1);
        p.pop_acked();
        assert_eq!(p.oldest_unacked(), Some(t0 + Duration::from_secs(5)));
        p.acked(2);
        p.pop_acked();
        assert_eq!(p.oldest_unacked(), None);
    }

    #[test]
    fn a_lost_connection_is_a_failure_and_acknowledgements_are_not() {
        let mut p = sent(1, 2);
        assert_eq!(p.on_event(LinkEvent::Acked(1)), None);
        assert_eq!(p.on_event(LinkEvent::Lost("reset".into())), Some("reset".into()));
    }
}

#[cfg(test)]
mod volatile_tests {
    use super::*;

    fn link() -> MqttLink {
        let dir = std::env::temp_dir().join(format!(
            "opencap-volatile-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let saf = StoreAndForward::open(dir.join("o.sqlite"), 1 << 20).unwrap();
        MqttLink::new(
            serde_json::from_value(serde_json::json!({})).expect("MqttCfg defaults"),
            "t",
            Arc::new(StdMutex::new(saf)),
            LinkOptions { max_packet_size: 1000, ..LinkOptions::default() },
        )
    }

    #[test]
    fn the_memory_queue_drops_the_oldest_to_make_room() {
        let l = link();
        // 3 messages of 10 + 40 bytes in a queue of 120 bytes: the third makes the first go
        let payload = [b'x'; 40];
        assert_eq!(l.publish_volatile("topic/aaa", &payload, 1, false, 120, false), Ok(0));
        assert_eq!(l.publish_volatile("topic/bbb", &payload, 1, false, 120, false), Ok(0));
        assert_eq!(l.publish_volatile("topic/ccc", &payload, 1, false, 120, false), Ok(1));
        assert_eq!(l.volatile_backlog(), (2, 98));
        let taken = l.take_volatile(10);
        assert_eq!(taken.iter().map(|m| m.topic.as_str()).collect::<Vec<_>>(), ["topic/bbb", "topic/ccc"]);
        assert_eq!(l.volatile_backlog(), (0, 0));
        // nothing reached the outbox
        assert_eq!(l.saf().lock().unwrap().count(), 0);
    }

    #[test]
    fn drop_newest_refuses_and_a_message_over_the_queue_is_an_error() {
        let l = link();
        let payload = [b'x'; 40];
        assert!(l.publish_volatile("topic/aaa", &payload, 1, false, 120, true).is_ok());
        assert!(l.publish_volatile("topic/bbb", &payload, 1, false, 120, true).is_ok());
        let e = l.publish_volatile("topic/ccc", &payload, 1, false, 120, true).unwrap_err();
        assert!(e.contains("drop: newest"), "{e}");
        assert_eq!(l.volatile_backlog().0, 2);
        let e = l.publish_volatile("topic/ddd", &[0u8; 500], 1, false, 120, false).unwrap_err();
        assert!(e.contains("larger than the memory queue"), "{e}");
    }

    #[test]
    fn what_can_never_be_sent_has_a_reason() {
        let l = link();
        assert!(l.reject_reason("plant/level", b"{}").is_none());
        assert!(l.reject_reason("plant/#", b"{}").unwrap().contains("wildcard"));
        assert!(l.reject_reason("", b"{}").is_some());
        assert!(l.reject_reason("plant/level", &[0u8; 2000]).unwrap().contains("payload too large"));
    }
}

#[cfg(test)]
mod credential_tests {
    use super::*;

    fn cfg(user: Option<&str>, env: Option<&str>) -> MqttCfg {
        let mut c: MqttCfg = serde_json::from_value(serde_json::json!({})).expect("defaults");
        c.username = user.map(String::from);
        c.password_env = env.map(String::from);
        c
    }

    #[test]
    fn only_a_user_without_a_password_counts_as_missing() {
        let set = |n: &str| (n == "PW").then(|| "secret".to_string());
        let empty = |n: &str| (n == "PW").then(String::new);
        let none = |_: &str| None;
        // anonymous broker: never missing
        assert!(!credentials_missing_with(&cfg(None, Some("PW")), &none));
        assert!(!credentials_missing_with(&cfg(Some(""), Some("PW")), &none));
        // user and password
        assert!(!credentials_missing_with(&cfg(Some("u"), Some("PW")), &set));
        // user, password variable unset / empty / not named
        assert!(credentials_missing_with(&cfg(Some("u"), Some("PW")), &none));
        assert!(credentials_missing_with(&cfg(Some("u"), Some("PW")), &empty));
        assert!(credentials_missing_with(&cfg(Some("u"), None), &set));
        assert!(credentials_missing_with(&cfg(Some("u"), Some("")), &set));
    }

    fn link_with(user: Option<&str>) -> MqttLink {
        let dir = std::env::temp_dir().join(format!(
            "opencap-creds-{}-{:?}-{}",
            std::process::id(),
            std::thread::current().id(),
            user.is_some()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let saf = StoreAndForward::open(dir.join("o.sqlite"), 1 << 20).unwrap();
        let mut cfg = cfg(user, Some("OPENCAP_TEST_MQTT_PASSWORD_NEVER_SET"));
        cfg.client_id = Some("t".into());
        MqttLink::new(cfg, "t", Arc::new(StdMutex::new(saf)), LinkOptions::default())
    }

    #[test]
    fn a_user_without_a_password_queues_nothing_and_an_anonymous_broker_queues_as_before() {
        let l = link_with(Some("operator"));
        assert_eq!(l.publish("a/b", b"x", false), Ok(()));
        assert_eq!(l.publish_qos("a/c", b"x", 1, false), Ok(()));
        assert_eq!(l.publish_volatile("a/d", b"x", 1, false, 1000, false), Ok(0));
        assert_eq!(l.saf().lock().unwrap().count(), 0, "the outbox stays empty");
        assert_eq!(l.volatile_backlog(), (0, 0), "so does the memory queue");
        assert_eq!(l.skipped_no_credentials(), 3);
        assert!(l.publish("bad/+", b"x", false).is_err(), "an invalid topic is still an error");

        let anon = link_with(None);
        assert_eq!(anon.publish("a/b", b"x", false), Ok(()));
        assert_eq!(anon.saf().lock().unwrap().count(), 1);
        assert_eq!(anon.skipped_no_credentials(), 0);
    }
}
