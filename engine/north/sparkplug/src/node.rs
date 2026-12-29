//! The Sparkplug B 3.0 edge node (#51, docs/spec/payload-sparkplug.md §8): one north plugin,
//! one MQTT session at a time, built on the codec in this crate.
//!
//! - **Session.** CONNECT with NDEATH as the Will (QoS 1, bdSeq of this CONNECT), subscribe to
//!   NCMD, DCMD and, with a primary host, its STATE topic.
//! - **Births.** NBIRTH and every DBIRTH once connected, and with a primary host only while its
//!   STATE says online. NCMD `Node Control/Rebirth` repeats them. Every other command is rejected
//!   and counted (ADR-0008).
//! - **Data.** Report by exception from the tag store's change batches: a metric is sent when its
//!   quality changes or its value moves beyond the device's `publish.deadband`. DDATA metrics
//!   carry the alias only. A device that goes offline or demoted gets DDEATH, and DBIRTH when it
//!   is back.
//! - **Primary host offline or broker lost.** The changes are kept in the agent's outbox as
//!   historical DDATA (ADR-0011). When the host STATE says offline the session ends (NDEATH,
//!   disconnect) and the node reconnects with the next bdSeq. After the next births the outbox is
//!   replayed (D-641): a few rows at a time, no faster than `sparkplug.replay_rate`, in order, with `is_historical`
//!   set and new `seq` numbers taken when a row is handed over; a row is deleted only once the connection has
//!   written it.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use opentag_core::config::{Device, MqttCfg, PollerConfig, SPARKPLUG_REPLAY_RATE_MAX};
use opentag_core::health::State;
use opentag_core::metrics::METRICS;
use opentag_core::store::{Change, Snapshot};
use opentag_core::sync::lock;
use opentag_core::time::Timestamp;
use opentag_core::value::{Quality, TagValue, Value};
use opentag_north::mqtt::{client_options, password_of, set_nodelay};
use opentag_north::pipe::{LinkEvent, Pipe};
use opentag_north::plugin::{NorthContext, NorthError, NorthPlugin, Outbox};
use prometheus::{IntCounterVec, Opts};
use rumqttc::{AsyncClient, Event, EventLoop, LastWill, Outgoing, Packet, QoS};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::command::classify;
use crate::datatype::datatype_for;
use crate::message::{
    birth_metric, data_metric, dbirth, ddata, ddeath, decode_payload, encode_payload, metric_name, nbirth, ndeath,
    AliasAllocator, BdSeq, NodeAliases, Sample, Seq, TagMeta,
};
use crate::proto::payload::Metric;
use crate::proto::{DataType, Payload};
use crate::state::HostState;
use crate::topic::{MessageType, Topic};

/// `NorthPlugin::kind` and the agent name.
pub const KIND: &str = "sparkplug";
/// `sparkplug.replay_rate` when the config does not say (a guess: the right value is what the host can consume).
pub const DEFAULT_REPLAY_RATE: u32 = 1000;
/// How many messages the replay may have handed to the connection and not yet written: rumqttc's request channel.
const WINDOW: usize = 256;
/// How long a publish may wait for room in the request channel before the session counts as lost.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Incoming publishes (commands, STATE) waiting for the node; more are dropped, the pump never waits for the node.
const INCOMING: usize = 4096;
/// The node metric with the software version (alias right after the two required ones).
pub const VERSION_METRIC: &str = "Node Info/Version";

struct Metrics {
    /// agent, type (NBIRTH, DDATA, ..., `historical` for drained DDATA)
    messages: IntCounterVec,
    /// agent, reason (`read_only`, `not_true`)
    rejected: IntCounterVec,
}

static CONNECTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PUBLISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the edge node holds an MQTT session to the broker (for the `_System._North` tags).
pub fn connected() -> bool {
    CONNECTED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Sparkplug messages the node has published since the process started.
pub fn published() -> u64 {
    PUBLISHED.load(std::sync::atomic::Ordering::Relaxed)
}

static M: LazyLock<Metrics> = LazyLock::new(|| {
    let counter = |name: &str, help: &str, labels: &[&str]| {
        let c = IntCounterVec::new(Opts::new(name, help), labels).expect("metric");
        METRICS.registry.register(Box::new(c.clone())).expect("register");
        c
    };
    Metrics {
        messages: counter("sparkplug_messages_total", "Sparkplug messages published by type", &["agent", "type"]),
        rejected: counter(
            "sparkplug_commands_rejected_total",
            "NCMD/DCMD metrics not executed (read-only, ADR-0008)",
            &["agent", "reason"],
        ),
    }
});

/// One tag as a metric of its device.
#[derive(Debug, Clone)]
pub struct NodeMetric {
    pub tag: String,
    pub meta: TagMeta,
}

/// One opentag device as a Sparkplug device.
#[derive(Debug, Clone)]
pub struct NodeDevice {
    pub id: String,
    pub sparkplug_id: String,
    pub deadband: f64,
    pub metrics: Vec<NodeMetric>,
}

/// Everything the edge node needs, resolved from the config.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub group: String,
    pub edge: String,
    pub primary_host: Option<String>,
    pub client_id: String,
    pub mqtt: MqttCfg,
    pub version: String,
    pub aliases: NodeAliases,
    pub version_alias: u64,
    pub devices: Vec<NodeDevice>,
    pub reconnect_min: Duration,
    pub reconnect_max: Duration,
    /// Retry delay after the session ended because the primary host is offline.
    pub host_retry: Duration,
    /// Historical messages handed to the connection per second while the outbox is replayed; 0 is unlimited.
    pub replay_rate: u32,
}

impl NodeConfig {
    /// From a validated config and the enabled devices, in config order (aliases follow it).
    pub fn build(poller: &PollerConfig, devices: &[Device], version: &str) -> Result<Self, String> {
        let sp = &poller.sparkplug;
        let mut alloc = AliasAllocator::default();
        let aliases = alloc.node();
        let version_alias = alloc.alloc();
        let mut out = Vec::new();
        for d in devices.iter().filter(|d| d.enabled) {
            let mut metrics = Vec::new();
            for t in d.tags.iter().filter(|t| t.enabled) {
                // an array tag is born with the array datatype of its element type (D-471)
                let array = opentag_core::config::arrays::tag_dims(&d.driver, t).ok().flatten().is_some();
                let datatype = datatype_for(
                    t.scale_dtype().unwrap_or(t.dtype),
                    t.scale.is_some() && t.scale_dtype().is_none(),
                    array,
                )
                .map_err(|e| format!("{} {}: {e}", d.id, t.name))?;
                let meta = TagMeta {
                    name: metric_name(&t.name),
                    alias: alloc.alloc(),
                    datatype,
                    units: t.scale.as_ref().and_then(|s| s.units.clone()),
                    eng_range: t.scale.as_ref().map(|s| (s.eng_lo, s.eng_hi)),
                };
                metrics.push(NodeMetric { tag: t.name.clone(), meta });
            }
            out.push(NodeDevice {
                id: d.id.clone(),
                sparkplug_id: sp.device_id(d),
                deadband: d.publish.deadband,
                metrics,
            });
        }
        let client_id = sp.client_id.clone().unwrap_or_else(|| {
            format!("{}-sparkplug", poller.mqtt.client_id.clone().unwrap_or_else(|| poller.instance.clone()))
        });
        Ok(NodeConfig {
            group: sp.group_id.clone(),
            edge: sp.edge_node_id.clone().unwrap_or_else(|| poller.instance.clone()),
            primary_host: sp.primary_host_id.clone(),
            client_id,
            mqtt: poller.mqtt.clone(),
            version: version.to_string(),
            aliases,
            version_alias,
            devices: out,
            reconnect_min: Duration::from_secs(1),
            reconnect_max: Duration::from_secs(30),
            host_retry: Duration::from_secs(2),
            replay_rate: u32::try_from(sp.replay_rate.clamp(0, SPARKPLUG_REPLAY_RATE_MAX))
                .unwrap_or(DEFAULT_REPLAY_RATE),
        })
    }

    fn node_topic(&self, kind: MessageType) -> String {
        Topic::node(&self.group, kind, &self.edge).expect("validated ids").to_string()
    }

    fn device_topic(&self, kind: MessageType, dev: &NodeDevice) -> String {
        Topic::device(&self.group, kind, &self.edge, &dev.sparkplug_id).expect("validated ids").to_string()
    }
}

/// The plugin.
pub struct SparkplugNode {
    cfg: NodeConfig,
}

impl SparkplugNode {
    pub fn new(cfg: NodeConfig) -> Self {
        SparkplugNode { cfg }
    }
}

fn now_ms() -> u64 {
    Timestamp::now().unix_millis().max(0) as u64
}

fn ts_ms(tv: &TagValue) -> u64 {
    tv.source_ts.or(tv.server_ts).map(|t| t.unix_millis().max(0) as u64).unwrap_or_else(now_ms)
}

/// The value last reported for a metric (the report-by-exception baseline).
#[derive(Debug, Clone, PartialEq)]
struct Reported {
    value: Option<Value>,
    quality: Quality,
}

fn moved(old: &Reported, new: &TagValue, deadband: f64) -> bool {
    if old.quality != new.quality {
        return true;
    }
    match (&old.value, &new.value) {
        (None, None) => false,
        (Some(a), Some(b)) => match (a.as_f64().filter(|x| x.is_finite()), b.as_f64().filter(|x| x.is_finite())) {
            (Some(x), Some(y)) if !matches!(a, Value::Bool(_)) => (y - x).abs() > deadband,
            _ => a != b,
        },
        _ => true,
    }
}

/// A metric for `tv`; a value the datatype cannot carry is sent as null, bad_decode.
fn metric(meta: &TagMeta, tv: Option<&TagValue>, birth: bool, with_quality: bool) -> Metric {
    let never = TagValue::new(None, Quality::Stale, None);
    let tv = tv.unwrap_or(&never);
    let build = |value: Option<&Value>, quality: Quality| {
        let s = Sample { value, quality, ts_ms: ts_ms(tv) };
        if birth {
            birth_metric(meta, &s)
        } else {
            data_metric(meta.alias, meta.datatype, &s, with_quality)
        }
    };
    build(tv.value.as_ref(), tv.quality).unwrap_or_else(|_| build(None, Quality::BadDecode).expect("null encodes"))
}

/// A publish the broker sent us (a command or a STATE message).
struct Incoming {
    topic: String,
    payload: Vec<u8>,
}

/// The replay of the outbox: when it may hand over more, and how fast.
struct Replay {
    /// The outbox had nothing after the cursor at the last look; the next one-second tick looks again.
    idle: bool,
    tokens: f64,
    at: Instant,
}

impl Replay {
    fn new(rate: u32) -> Self {
        Replay { idle: false, tokens: burst(rate), at: Instant::now() }
    }

    /// How many messages may be handed over now, at most `free`.
    fn allow(&mut self, free: usize, rate: u32) -> usize {
        if rate == 0 {
            return free;
        }
        let now = Instant::now();
        self.tokens = (self.tokens + f64::from(rate) * now.duration_since(self.at).as_secs_f64()).min(burst(rate));
        self.at = now;
        (self.tokens.floor() as usize).min(free)
    }
}

/// A tenth of a second of the rate (at least one message): the most the replay hands over at once after a pause.
fn burst(rate: u32) -> f64 {
    (f64::from(rate) / 10.0).max(1.0)
}

/// One MQTT session.
struct Session {
    client: AsyncClient,
    incoming: mpsc::Receiver<Incoming>,
    /// What the event loop wrote or lost, in order; never bounded, so the event loop never waits for the node.
    link: mpsc::UnboundedReceiver<LinkEvent>,
    pump: JoinHandle<()>,
    bd_seq: u8,
    seq: Seq,
    born: bool,
    host: Option<HostState>,
    alive: HashSet<usize>,
    /// Every message handed to the client (QoS 0) until it is written; the outbox rows among them are deleted as
    /// the contiguous written prefix.
    pipe: Pipe,
    replay: Replay,
}

async fn pump(mut el: EventLoop, tx: mpsc::Sender<Incoming>, link: mpsc::UnboundedSender<LinkEvent>) {
    let mut dropped = 0u64;
    loop {
        match el.poll().await {
            Ok(Event::Incoming(Packet::Publish(p))) => {
                match tx.try_send(Incoming { topic: p.topic.clone(), payload: p.payload.to_vec() }) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => return,
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        dropped += 1;
                        if dropped == 1 || dropped % 1000 == 0 {
                            warn!(dropped, "sparkplug.incoming_dropped");
                        }
                    }
                }
            }
            Ok(Event::Outgoing(Outgoing::Publish(pkid))) => {
                if link.send(LinkEvent::Sent(pkid)).is_err() {
                    return;
                }
            }
            Ok(_) => {}
            Err(e) => {
                let _ = link.send(LinkEvent::Lost(e.to_string()));
                return;
            }
        }
    }
}

/// Why a session ended.
enum End {
    Lost(String),
    HostOffline,
}

struct Runner {
    cfg: NodeConfig,
    /// What it logs in with each time.
    password: Option<String>,
    agent: String,
    store: opentag_core::store::TagStoreReader,
    status: opentag_north::plugin::DeviceStatusReader,
    outbox: Outbox,
    by_device: HashMap<String, usize>,
    by_tag: Vec<HashMap<String, usize>>,
    /// per device, per metric: what the host last got (None: nothing yet this baseline)
    reported: Vec<Vec<Option<Reported>>>,
    bd: BdSeq,
}

impl Runner {
    fn count(&self, kind: &str) {
        M.messages.with_label_values(&[&self.agent, kind]).inc();
        PUBLISHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    async fn connect(&mut self) -> Result<Session, String> {
        let bd_seq = self.bd.connect();
        let mut mo = client_options(&self.cfg.mqtt, &self.cfg.client_id, self.password.as_deref())?;
        let will = encode_payload(&ndeath(now_ms(), bd_seq));
        mo.set_last_will(LastWill::new(self.cfg.node_topic(MessageType::NDeath), will, QoS::AtLeastOnce, false));
        let (client, mut el) = AsyncClient::new(mo, 256);
        set_nodelay(&mut el, None);
        let connack = tokio::time::timeout(Duration::from_secs(10), async {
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
            Err(_) => return Err("no CONNACK within 10 s".into()),
        }
        let (tx, rx) = mpsc::channel(INCOMING);
        let (link_tx, link_rx) = mpsc::unbounded_channel();
        let pump = tokio::spawn(pump(el, tx, link_tx));
        let mut subs = vec![
            self.cfg.node_topic(MessageType::NCmd),
            format!("{}/{}/DCMD/{}/+", crate::topic::NAMESPACE, self.cfg.group, self.cfg.edge),
        ];
        if let Some(host) = &self.cfg.primary_host {
            subs.push(Topic::state(host).expect("validated").to_string());
        }
        for t in subs {
            client.subscribe(t, QoS::AtLeastOnce).await.map_err(|e| e.to_string())?;
        }
        info!(agent = %self.agent, bd_seq, client_id = %self.cfg.client_id, "sparkplug.session_started");
        Ok(Session {
            client,
            incoming: rx,
            link: link_rx,
            pump,
            bd_seq,
            seq: Seq::default(),
            born: false,
            host: None,
            alive: HashSet::new(),
            pipe: Pipe::new(WINDOW),
            replay: Replay::new(self.cfg.replay_rate),
        })
    }

    /// Hand one message to the client. QoS 0 (all but NDEATH) joins the pipe: the event loop reports when it wrote it.
    /// `row` is the outbox id of a replayed message, or -1.
    async fn send(
        &self,
        s: &mut Session,
        topic: String,
        payload: &Payload,
        kind: &str,
        row: i64,
    ) -> Result<(), String> {
        let qos = if kind == "NDEATH" { QoS::AtLeastOnce } else { QoS::AtMostOnce };
        let queued = s.client.publish(topic, qos, false, encode_payload(payload));
        match tokio::time::timeout(SEND_TIMEOUT, queued).await {
            Ok(r) => r.map_err(|e| e.to_string())?,
            Err(_) => return Err("the connection took no message for 10 s".into()),
        }
        if qos == QoS::AtMostOnce {
            s.pipe.push(row, true, Instant::now());
        }
        self.count(kind);
        Ok(())
    }

    async fn publish(&self, s: &mut Session, topic: String, payload: &Payload, kind: &str) -> Result<(), String> {
        self.send(s, topic, payload, kind, -1).await
    }

    fn snapshot(&self, i: usize) -> Snapshot {
        self.store.snapshot(&self.cfg.devices[i].id)
    }

    async fn dbirth(&mut self, s: &mut Session, i: usize) -> Result<(), String> {
        let snap = self.snapshot(i);
        let dev = &self.cfg.devices[i];
        let mut metrics = Vec::with_capacity(dev.metrics.len());
        for (k, m) in dev.metrics.iter().enumerate() {
            let tv = snap.get(&m.tag);
            metrics.push(metric(&m.meta, tv, true, true));
            self.reported[i][k] = tv.map(|tv| Reported { value: tv.value.clone(), quality: tv.quality });
        }
        let seq = s.seq.next_seq();
        self.publish(s, self.cfg.device_topic(MessageType::DBirth, dev), &dbirth(now_ms(), seq, metrics), "DBIRTH")
            .await?;
        s.alive.insert(i);
        Ok(())
    }

    /// NBIRTH, every DBIRTH, then the held DATA (historical, new seq).
    async fn births(&mut self, s: &mut Session) -> Result<(), String> {
        s.seq.birth();
        let ts = now_ms();
        let version = Metric {
            name: Some(VERSION_METRIC.into()),
            alias: Some(self.cfg.version_alias),
            timestamp: Some(ts),
            datatype: Some(DataType::String as u32),
            value: Some(crate::proto::payload::metric::Value::StringValue(self.cfg.version.clone())),
            ..Default::default()
        };
        let birth = nbirth(ts, s.bd_seq, self.cfg.aliases, vec![version]);
        self.publish(s, self.cfg.node_topic(MessageType::NBirth), &birth, "NBIRTH").await?;
        s.alive.clear();
        for i in 0..self.cfg.devices.len() {
            self.dbirth(s, i).await?;
        }
        s.born = true;
        info!(agent = %self.agent, bd_seq = s.bd_seq, devices = self.cfg.devices.len(), "sparkplug.born");
        // the held history follows, a few messages at a time (the replay never waits inside this call)
        s.replay.idle = false;
        self.replay_step(s).await
    }

    /// Delete the outbox rows the event loop has written, as the contiguous prefix of what was handed over, in one
    /// transaction; keep the gauge.
    fn reap(&mut self, s: &mut Session) -> Result<(), String> {
        let done = s.pipe.pop_acked();
        if !done.is_empty() {
            lock(&self.outbox).ack(&done).map_err(|e| e.to_string())?;
        }
        METRICS.mqtt_inflight.with_label_values(&[&self.agent]).set(s.pipe.rows_in_flight() as i64);
        Ok(())
    }

    /// What the event loop reported (`first`, then whatever else is waiting): written messages leave the pipe and the
    /// outbox. Returns the reason when the connection is lost; the written prefix is deleted first.
    fn collect(&mut self, s: &mut Session, first: Option<LinkEvent>) -> Result<Option<String>, String> {
        let mut failure = first.and_then(|ev| s.pipe.on_event(ev));
        while failure.is_none() {
            match s.link.try_recv() {
                Ok(ev) => failure = s.pipe.on_event(ev),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => failure = Some("event loop stopped".into()),
            }
        }
        self.reap(s)?;
        Ok(failure)
    }

    /// Hand the next rows of the outbox to the connection: only after the births, only into free room of the
    /// window, no faster than `replay_rate`, and at most one window per call. The seq is taken here, from the counter
    /// the live messages use, so the order on the wire is the order of the seq.
    async fn replay_step(&mut self, s: &mut Session) -> Result<(), String> {
        if !s.born || s.replay.idle {
            return Ok(());
        }
        let free = s.pipe.free();
        if free == 0 {
            return Ok(());
        }
        let n = s.replay.allow(free, self.cfg.replay_rate);
        if n == 0 {
            return Ok(());
        }
        let batch = {
            let mut ob = lock(&self.outbox);
            ob.peek_after(s.pipe.cursor, n).map_err(|e| e.to_string())?
        };
        if batch.len() < n {
            s.replay.idle = true;
        }
        if self.cfg.replay_rate > 0 {
            s.replay.tokens -= batch.len() as f64;
        }
        for msg in batch {
            s.pipe.cursor = msg.id;
            match decode_payload(&msg.payload) {
                Ok(mut p) => {
                    p.seq = Some(u64::from(s.seq.next_seq()));
                    self.send(s, msg.topic, &p, "historical", msg.id).await?;
                }
                // a row that is no payload can never be sent: it is deleted in its turn
                Err(_) => s.pipe.push_rejected(msg.id, Instant::now()),
            }
        }
        self.reap(s)
    }

    /// An event of the event loop: the written rows are deleted and the replay goes on. Some(reason): lost.
    async fn on_link(&mut self, s: &mut Session, ev: LinkEvent) -> Result<Option<String>, String> {
        if let Some(why) = self.collect(s, Some(ev))? {
            return Ok(Some(why));
        }
        self.replay_step(s).await?;
        Ok(None)
    }

    /// The changed metrics of device `i` among `values`; updates the baseline.
    fn changes<'a>(
        &mut self,
        i: usize,
        values: impl Iterator<Item = (&'a str, &'a TagValue)>,
        historical: bool,
    ) -> Vec<Metric> {
        let dev = &self.cfg.devices[i];
        let mut out = Vec::new();
        for (tag, tv) in values {
            let Some(&k) = self.by_tag[i].get(tag) else { continue };
            let quality_changed = self.reported[i][k].as_ref().is_none_or(|r| r.quality != tv.quality);
            if self.reported[i][k].as_ref().is_some_and(|r| !moved(r, tv, dev.deadband)) {
                continue;
            }
            let mut m = metric(&dev.metrics[k].meta, Some(tv), false, quality_changed);
            if historical {
                m.is_historical = Some(true);
            }
            out.push(m);
            self.reported[i][k] = Some(Reported { value: tv.value.clone(), quality: tv.quality });
        }
        out
    }

    async fn on_values(
        &mut self,
        s: Option<&mut Session>,
        i: usize,
        snap_or_batch: Vec<(String, TagValue)>,
    ) -> Result<(), String> {
        let online = s.as_ref().is_some_and(|s| s.born && s.alive.contains(&i));
        let offline_buffer = s.as_ref().is_none_or(|s| !s.born);
        if !online && !offline_buffer {
            // device is dead in a live session: its DBIRTH will carry the current values
            for (tag, tv) in &snap_or_batch {
                if let Some(&k) = self.by_tag[i].get(tag.as_str()) {
                    self.reported[i][k] = Some(Reported { value: tv.value.clone(), quality: tv.quality });
                }
            }
            return Ok(());
        }
        let metrics = self.changes(i, snap_or_batch.iter().map(|(t, v)| (t.as_str(), v)), !online);
        if metrics.is_empty() {
            return Ok(());
        }
        let topic = self.cfg.device_topic(MessageType::DData, &self.cfg.devices[i]);
        match s {
            Some(s) if online => {
                let seq = s.seq.next_seq();
                self.publish(s, topic, &ddata(now_ms(), seq, metrics), "DDATA").await
            }
            _ => {
                let p = Payload { timestamp: Some(now_ms()), metrics, seq: None, uuid: None, body: None };
                let mut ob = lock(&self.outbox);
                ob.put(&topic, &encode_payload(&p), 0, false).map(drop).map_err(|e| e.to_string())
            }
        }
    }

    async fn on_change(&mut self, s: Option<&mut Session>, change: Change) -> Result<(), String> {
        match change {
            Change::Batch(b) => {
                let Some(&i) = self.by_device.get(b.device_name()) else { return Ok(()) };
                let values: Vec<(String, TagValue)> = b.iter().map(|(t, v)| (t.to_string(), v.clone())).collect();
                self.on_values(s, i, values).await
            }
            Change::Lagged(_) => {
                let mut s = s;
                for i in 0..self.cfg.devices.len() {
                    let snap = self.snapshot(i);
                    let values: Vec<(String, TagValue)> =
                        snap.iter().map(|(t, v)| (t.to_string(), v.clone())).collect();
                    self.on_values(s.as_deref_mut(), i, values).await?;
                }
                Ok(())
            }
        }
    }

    /// Returns Some(end) when the session must end.
    async fn on_mqtt(&mut self, s: &mut Session, msg: Incoming) -> Result<Option<End>, String> {
        let Incoming { topic, payload } = msg;
        let Ok(parsed) = Topic::parse(&topic) else { return Ok(None) };
        if let Topic::State { host_id } = &parsed {
            if Some(host_id) != self.cfg.primary_host.as_ref() {
                return Ok(None);
            }
            let Ok(state) = HostState::parse(&payload) else {
                warn!(agent = %self.agent, topic = %topic, "sparkplug.state_invalid");
                return Ok(None);
            };
            if !state.supersedes(s.host.as_ref()) {
                return Ok(None);
            }
            s.host = Some(state);
            if !state.online {
                info!(agent = %self.agent, host = %host_id, "sparkplug.host_offline");
                return Ok(Some(End::HostOffline));
            }
            if !s.born {
                self.births(s).await?;
            }
            return Ok(None);
        }
        match classify(&parsed, &payload, Some(self.cfg.aliases.rebirth)) {
            Ok(d) => {
                for r in &d.rejected {
                    let reason = if r.reason == crate::command::READ_ONLY { "read_only" } else { "not_true" };
                    M.rejected.with_label_values(&[&self.agent, reason]).inc();
                    warn!(agent = %self.agent, topic = %topic, metric = %r.metric, reason = r.reason, "sparkplug.command_rejected");
                }
                if d.rebirth && s.born {
                    info!(agent = %self.agent, "sparkplug.rebirth");
                    self.births(s).await?;
                }
            }
            Err(e) => warn!(agent = %self.agent, topic = %topic, error = %e, "sparkplug.command_invalid"),
        }
        Ok(None)
    }

    /// DDEATH for devices that went offline/demoted, DBIRTH for those that came back.
    async fn on_tick(&mut self, s: &mut Session) -> Result<(), String> {
        if !s.born {
            return Ok(());
        }
        // a backlog that was held (paused, or the outbox file was away) goes out as soon as it may
        s.replay.idle = false;
        if let Some(why) = self.collect(s, None)? {
            return Err(why);
        }
        self.replay_step(s).await?;
        for i in 0..self.cfg.devices.len() {
            let state = self.status.get(&self.cfg.devices[i].id).map(|h| h.state);
            let down = matches!(state, Some(State::Offline | State::Demoted));
            if down && s.alive.remove(&i) {
                let seq = s.seq.next_seq();
                let topic = self.cfg.device_topic(MessageType::DDeath, &self.cfg.devices[i]);
                self.publish(s, topic, &ddeath(now_ms(), seq), "DDEATH").await?;
            } else if !down && !s.alive.contains(&i) {
                self.dbirth(s, i).await?;
            }
        }
        Ok(())
    }

    async fn close(&mut self, mut s: Session, graceful: bool) {
        if graceful {
            let death = ndeath(now_ms(), s.bd_seq);
            let topic = self.cfg.node_topic(MessageType::NDeath);
            // behind whatever was handed over before: the event loop writes in the order it was given
            let _ = tokio::time::timeout(Duration::from_secs(2), self.send(&mut s, topic, &death, "NDEATH", -1)).await;
            let _ = tokio::time::timeout(Duration::from_secs(1), s.client.disconnect()).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut s.pump).await;
        }
        s.pump.abort();
        // what the event loop wrote is deleted; what it did not write stays in the outbox
        let _ = self.collect(&mut s, None);
        let again = s.pipe.rows_in_flight();
        if again > 0 {
            METRICS.mqtt_resent.with_label_values(&[&self.agent]).inc_by(again as u64);
            debug!(agent = %self.agent, rows = again, "sparkplug.replay_unwritten_at_session_end");
        }
        METRICS.mqtt_inflight.with_label_values(&[&self.agent]).set(0);
    }
}

/// What a session has to say next: an incoming publish or an event of the event loop (`None`: that channel is closed).
enum Heard {
    Publish(Option<Incoming>),
    Link(Option<LinkEvent>),
}

async fn next_heard(s: &mut Option<Session>) -> Heard {
    match s {
        Some(s) => tokio::select! {
            m = s.incoming.recv() => Heard::Publish(m),
            ev = s.link.recv() => Heard::Link(ev),
        },
        None => std::future::pending().await,
    }
}

#[async_trait]
impl NorthPlugin for SparkplugNode {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn run(self: Box<Self>, ctx: NorthContext) -> Result<(), NorthError> {
        let NorthContext { agent, store, mut events, outbox, status, shutdown, .. } = ctx;
        let outbox = outbox.ok_or_else(|| NorthError::Config("the Sparkplug edge node needs its outbox".into()))?;
        let cfg = self.cfg;
        let by_device = cfg.devices.iter().enumerate().map(|(i, d)| (d.id.clone(), i)).collect();
        let by_tag = cfg
            .devices
            .iter()
            .map(|d| d.metrics.iter().enumerate().map(|(k, m)| (m.tag.clone(), k)).collect())
            .collect();
        let reported = cfg.devices.iter().map(|d| vec![None; d.metrics.len()]).collect();
        let password = password_of(&cfg.mqtt);
        let mut r =
            Runner { cfg, password, agent, store, status, outbox, by_device, by_tag, reported, bd: BdSeq::default() };
        let mut session: Option<Session> = None;
        let mut retry_at = tokio::time::Instant::now();
        let mut backoff = r.cfg.reconnect_min;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        // the replay's own clock: it runs only while there is something to replay
        let mut replay_tick = tokio::time::interval(Duration::from_millis(10));
        replay_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            if session.is_none() && tokio::time::Instant::now() >= retry_at {
                match r.connect().await {
                    Ok(mut s) => {
                        backoff = r.cfg.reconnect_min;
                        if r.cfg.primary_host.is_none() {
                            if let Err(e) = r.births(&mut s).await {
                                warn!(agent = %r.agent, error = %e, "sparkplug.birth_failed");
                            }
                        }
                        session = Some(s);
                        CONNECTED.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(e) => {
                        warn!(agent = %r.agent, error = %e, retry_s = backoff.as_secs_f64(), "sparkplug.connect_failed");
                        retry_at = tokio::time::Instant::now() + backoff;
                        backoff = (backoff * 2).min(r.cfg.reconnect_max);
                    }
                }
            }
            let mut end: Option<End> = None;
            let replaying = session.as_ref().is_some_and(|s| s.born && !s.replay.idle);
            tokio::select! {
                _ = shutdown.cancelled() => {
                    CONNECTED.store(false, std::sync::atomic::Ordering::Relaxed);
                    if let Some(s) = session.take() {
                        r.close(s, true).await;
                    }
                    return Ok(());
                }
                change = events.recv() => match change {
                    Some(c) => if let Err(e) = r.on_change(session.as_mut(), c).await {
                        end = Some(End::Lost(e));
                    },
                    None => return Ok(()),
                },
                heard = next_heard(&mut session) => {
                    let s = session.as_mut().expect("a session");
                    match heard {
                        Heard::Publish(Some(m)) => match r.on_mqtt(s, m).await {
                            Ok(e) => end = e,
                            Err(e) => end = Some(End::Lost(e)),
                        },
                        Heard::Publish(None) => end = Some(End::Lost("event loop stopped".into())),
                        Heard::Link(ev) => {
                            let ev = ev.unwrap_or_else(|| LinkEvent::Lost("event loop stopped".into()));
                            match r.on_link(s, ev).await {
                                Ok(None) => {}
                                Ok(Some(why)) => end = Some(End::Lost(why)),
                                Err(e) => end = Some(End::Lost(e)),
                            }
                        }
                    }
                },
                _ = replay_tick.tick(), if replaying => if let Some(s) = session.as_mut() {
                    if let Err(e) = r.replay_step(s).await {
                        end = Some(End::Lost(e));
                    }
                },
                _ = tick.tick() => if let Some(s) = session.as_mut() {
                    if let Err(e) = r.on_tick(s).await {
                        end = Some(End::Lost(e));
                    }
                },
            }
            // only take the session when it ended (Option::zip would take it on every turn)
            if let Some(why) = end {
                if let Some(s) = session.take() {
                    CONNECTED.store(false, std::sync::atomic::Ordering::Relaxed);
                    match why {
                        End::HostOffline => {
                            r.close(s, true).await;
                            retry_at = tokio::time::Instant::now() + r.cfg.host_retry;
                        }
                        End::Lost(e) => {
                            warn!(agent = %r.agent, error = %e, "sparkplug.session_lost");
                            r.close(s, false).await;
                            retry_at = tokio::time::Instant::now() + backoff;
                            backoff = (backoff * 2).min(r.cfg.reconnect_max);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tv(v: Value, q: Quality) -> TagValue {
        TagValue::new(Some(v), q, Some(Timestamp::now()))
    }

    #[test]
    fn report_by_exception() {
        let r = |v: Value, q| Reported { value: Some(v), quality: q };
        assert!(!moved(&r(Value::Float(1.0), Quality::Good), &tv(Value::Float(1.4), Quality::Good), 0.5));
        assert!(moved(&r(Value::Float(1.0), Quality::Good), &tv(Value::Float(1.6), Quality::Good), 0.5));
        assert!(moved(&r(Value::Float(1.0), Quality::Good), &tv(Value::Float(1.0), Quality::BadComm), 0.5));
        assert!(moved(&r(Value::Bool(true), Quality::Good), &tv(Value::Bool(false), Quality::Good), 5.0));
        assert!(!moved(&r(Value::Str("a".into()), Quality::Good), &tv(Value::Str("a".into()), Quality::Good), 0.0));
        assert!(moved(&r(Value::Int(1), Quality::Good), &tv(Value::Int(2), Quality::Good), 0.0));
    }

    #[test]
    fn an_array_tag_is_born_with_the_array_datatype() {
        use opentag_core::config::{DType, Tag};
        let tags = vec![
            Tag::new("Row", "40010[4]", DType::Int16),
            Tag { array: Some(vec![2, 3]), ..Tag::new("Grid", "40020", DType::Float32) },
            Tag::new("One", "40040", DType::Int16),
        ];
        let dev = Device::new("S/P", "S", "P", "modbus_tcp", "192.0.2.1", 502, tags);
        let node = NodeConfig::build(&PollerConfig::default(), &[dev], "t").unwrap();
        let types: Vec<DataType> = node.devices[0].metrics.iter().map(|m| m.meta.datatype).collect();
        assert_eq!(types, vec![DataType::Int16Array, DataType::FloatArray, DataType::Int16]);
        // the value of the array metric is the packed elements
        let list = Value::List(vec![Value::Int(1), Value::Int(-2), Value::Int(3), Value::Int(4)]);
        let m = metric(&node.devices[0].metrics[0].meta, Some(&tv(list, Quality::Good)), true, true);
        assert_eq!(m.value, Some(crate::proto::payload::metric::Value::BytesValue(vec![1, 0, 0xFE, 0xFF, 3, 0, 4, 0])));
    }

    #[test]
    fn the_replay_rate_comes_from_the_config() {
        let dev = Device::new("S/P", "S", "P", "modbus_tcp", "192.0.2.1", 502, vec![]);
        let mut poller = PollerConfig::default();
        assert_eq!(
            NodeConfig::build(&poller, std::slice::from_ref(&dev), "t").unwrap().replay_rate,
            DEFAULT_REPLAY_RATE
        );
        poller.sparkplug.replay_rate = 0;
        assert_eq!(NodeConfig::build(&poller, std::slice::from_ref(&dev), "t").unwrap().replay_rate, 0);
        poller.sparkplug.replay_rate = 250;
        assert_eq!(NodeConfig::build(&poller, &[dev], "t").unwrap().replay_rate, 250);
    }

    #[test]
    fn a_value_the_datatype_cannot_carry_is_null_bad_decode() {
        let meta = TagMeta { name: "N".into(), alias: 9, datatype: DataType::Int16, units: None, eng_range: None };
        let m = metric(&meta, Some(&tv(Value::Int(70_000), Quality::Good)), true, true);
        assert_eq!(m.is_null, Some(true));
        let q = m.properties.unwrap().values[0].value.clone();
        assert_eq!(q, Some(crate::proto::payload::property_value::Value::IntValue(0)));
    }
}
