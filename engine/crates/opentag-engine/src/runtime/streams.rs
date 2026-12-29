//! The output streams (RFC 0006): the agent that builds the project's streams and runs them, what an operator can do with one,
//! and what the API, the system tags and `/metrics` show of them.

mod links;
pub(super) mod trial;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use opentag_core::time::{Digits, Timestamp};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tracing::{info, warn};

use opentag_api::{StreamFailure, StreamOp};
use opentag_core::config::streams::StreamSpec;
use opentag_core::config::{PollerConfig, PublishFormat};
use opentag_core::metrics::METRICS;
use opentag_core::sync::{lock, rlock};
use opentag_core::system_tags::{NorthState, StreamState};
use opentag_core::value::iso_utc;
use opentag_north::plugin::Outbox;
use opentag_north_sparkplug::node as sparkplug;
use opentag_streams::catalog::Catalog;
use opentag_streams::engine::{parse_event_line, StreamStats, StreamsPlugin, KIND};
use opentag_streams::script_state::ScriptEnv;
use opentag_streams::shape::ShapeLimits;
use opentag_streams::trigger::EventObs;

use self::links::{LinkState, Links};
use super::agent::{NorthAgent, Slot};
use super::{mqtt, outboxes, Poller};
use crate::streams::dead::DeadLetters;
use crate::streams::route::{DeliveryStats, RoutingSink};

#[derive(Default)]
pub(super) struct StreamsAgent {
    slot: Slot,
    started: Mutex<Started>,
    links: Links,
    /// Streams an operator paused: kept across a reload, not across a restart.
    paused: Mutex<HashSet<String>>,
    seen: Mutex<HashMap<String, Seen>>,
}

/// The streams of the project as they were started last.
struct Started {
    /// Why no stream runs, when that is no fault of a stream: they are switched off, there is none, or the node is a standby.
    idle: Option<String>,
    /// In the project's order.
    streams: Vec<Stream>,
    /// Where the streams that run deliver to; a test message takes the same way.
    sink: Option<Arc<RoutingSink>>,
    /// The messages a sink can never send.
    dead: Option<Arc<DeadLetters>>,
}

/// A stream of the project with what it shows while it runs.
struct Stream {
    id: String,
    enabled: bool,
    connection: String,
    /// Why it could not be built.
    problem: Option<String>,
    /// How many tags its trigger selects.
    selected: Option<usize>,
    stats: Option<Arc<StreamStats>>,
    delivery: Option<Arc<DeliveryStats>>,
}

/// What is remembered of a stream from one look at it to the next.
#[derive(Default)]
struct Seen {
    /// The messages it had published, over the last minute.
    published: VecDeque<(Instant, u64)>,
    faulted: bool,
}

impl Seen {
    /// Messages a second over the last minute.
    fn rate(&mut self, now: Instant, published: u64) -> f64 {
        self.published.push_back((now, published));
        while self.published.front().is_some_and(|(at, _)| now.duration_since(*at) > Duration::from_secs(60)) {
            self.published.pop_front();
        }
        let Some((first, before)) = self.published.front() else { return 0.0 };
        let seconds = now.duration_since(*first).as_secs_f64();
        // a reload starts the numbers over
        if seconds >= 1.0 && published >= *before {
            (published - before) as f64 / seconds
        } else {
            0.0
        }
    }
}

impl Default for Started {
    fn default() -> Self {
        let idle = Some("the streams have not started yet".into());
        Self { idle, streams: Vec::new(), sink: None, dead: None }
    }
}

impl Started {
    fn new(specs: &[StreamSpec], enabled: bool) -> Self {
        let idle = if specs.is_empty() {
            Some("the project defines no stream")
        } else if specs.iter().all(|s| !s.enabled) {
            Some("no stream is enabled")
        } else if !enabled {
            Some("streams.enabled is false in node.yaml")
        } else {
            None
        };
        let stream = |spec: &StreamSpec| Stream {
            id: spec.id.clone(),
            enabled: spec.enabled,
            connection: spec.sink.connection().to_string(),
            problem: None,
            selected: None,
            stats: None,
            delivery: None,
        };
        Started { idle: idle.map(String::from), streams: specs.iter().map(stream).collect(), sink: None, dead: None }
    }

    /// The streams stop. What they did shows until they start again, and a pause set now holds then.
    fn end(&mut self) {
        self.idle = Some("the streams are stopped".into());
        self.sink = None;
    }

    fn stream(&self, id: &str) -> Option<&Stream> {
        self.streams.iter().find(|s| s.id == id)
    }

    /// The connection of a stream, while streams run.
    fn connection(&self, stream: &Stream) -> Option<String> {
        self.idle.is_none().then(|| stream.connection.clone())
    }
}

impl Stream {
    fn paused(&self) -> bool {
        self.delivery.as_ref().is_some_and(|d| d.paused.load(Relaxed))
    }

    /// Its line of `GET /api/v1/streams/_status`.
    fn status_json(&self, all: &Started) -> Value {
        let state = match (self.enabled, &self.problem, &all.idle) {
            (false, ..) => "disabled",
            (_, Some(_), _) => "error",
            (_, _, Some(_)) => "idle",
            _ if self.paused() => "paused",
            _ => "running",
        };
        let mut out = json!({"id": self.id, "state": state});
        if let Some(st) = &self.stats {
            out["frames"] = json!(st.get(&st.frames));
            out["messages"] = json!(st.get(&st.messages));
            out["skipped"] = json!(st.get(&st.skipped));
            out["filtered"] = json!(st.get(&st.filtered));
            out["errors"] = json!(st.get(&st.errors));
            if let Some((at, why)) = st.last_error() {
                out["last_error"] = json!({"at": at.rfc3339(Digits::Secs), "message": why});
            }
        }
        if let Some(n) = self.selected {
            out["selected_tags"] = json!(n);
        }
        if let Some(d) = &self.delivery {
            out["queued"] = json!(d.queued.load(Relaxed));
            out["rate_limited"] = json!(d.rate_limited.load(Relaxed));
            out["refused"] = json!(d.refused.load(Relaxed));
            out["paused_dropped"] = json!(d.paused_dropped.load(Relaxed));
            out["rejected"] = json!(d.rejected.load(Relaxed));
            out["ring_dropped"] = json!(d.ring_dropped.load(Relaxed));
            if let Some(dead) = &all.dead {
                out["dead_letters"] = json!(dead.count(&self.id));
            }
            if let Some(why) = d.last_error() {
                out["delivery_error"] = json!(why);
            }
        }
        if let Some(connection) = all.connection(self) {
            out["connection"] = json!(connection);
        }
        if let Some(why) = &self.problem {
            out["reason"] = json!(why);
        }
        out
    }

    /// What the system tags say about it; `link` is its connection's, while one is open.
    fn state(&self, idle: bool, link: Option<&LinkState>) -> StreamState {
        let mut out = StreamState { id: self.id.clone(), ..Default::default() };
        if let Some(st) = &self.stats {
            out.frames = st.get(&st.frames);
            out.messages = st.get(&st.messages);
            out.skipped = st.get(&st.skipped);
            out.filtered = st.get(&st.filtered);
            out.errors = st.get(&st.errors);
            if let Some((at, why)) = st.last_error() {
                out.last_error = Some(why);
                out.last_error_time = Some(iso_utc(at));
            }
        }
        if let Some(d) = &self.delivery {
            out.published = d.queued.load(Relaxed);
            out.rate_limited = d.rate_limited.load(Relaxed);
            out.paused_dropped = d.paused_dropped.load(Relaxed);
            out.rejected = d.rejected.load(Relaxed);
            out.dropped = d.refused.load(Relaxed) + out.rate_limited + d.ring_dropped.load(Relaxed);
            out.last_error = out.last_error.or_else(|| d.last_error());
        }
        if self.problem.is_some() {
            out.last_error = self.problem.clone();
        }
        if let Some(link) = link {
            out.outbox_messages = link.outbox.messages;
            out.outbox_bytes = link.outbox.bytes;
            out.lag_s = link.outbox.oldest_age_s.unwrap_or(0.0);
        }
        out.state = match () {
            _ if !self.enabled => "disabled",
            _ if self.problem.is_some() => "faulted",
            _ if idle => "idle",
            _ if self.paused() => "paused",
            _ if link.is_none_or(|l| !l.connected) => "connecting",
            _ if out.outbox_messages > 0 => "backlog",
            _ => "ok",
        }
        .into();
        out
    }
}

#[async_trait]
impl NorthAgent for StreamsAgent {
    fn name(&self) -> &'static str {
        KIND
    }

    fn slot(&self) -> &Slot {
        &self.slot
    }

    fn is_witness(&self) -> bool {
        true
    }

    /// Build the project's streams over the tags that run. Nothing runs while `streams.enabled` is false or no stream is
    /// enabled. A stream that cannot be built is listed with its reason and the others run.
    async fn start(&self, engine: &Poller) {
        let mut run = self.slot.restart().await;
        let (specs, node) = {
            let l = rlock(&engine.loaded);
            (l.streams.clone(), l.poller.clone())
        };
        let mut started = Started::new(&specs, node.streams.enabled);
        if started.idle.is_some() {
            *lock(&self.started) = started;
            // what is left in the outbox of a connection that nothing uses any more must not go on being sent
            self.links.close_all().await;
            return;
        }
        let events = engine_events();
        self.links.open(&specs, &node).await;
        let (mqtt, outs) = self.links.by_kind();
        let dir = Path::new(&node.streams.outbox_dir);
        let dead = Arc::new(DeadLetters::open(dir));
        let (sink, mut delivery) = RoutingSink::new(&specs, &mqtt, &outs, &dead);
        for id in &*lock(&self.paused) {
            if let Some(d) = delivery.get(id) {
                d.paused.store(true, Relaxed);
            }
        }
        let sink = Arc::new(sink);
        // script files come from the project directory; the state of a script that persists is kept next to the outbox and
        // written as often as the totalizers' file (D-571)
        let env = ScriptEnv {
            project_dir: Some(engine.config_dir.clone()),
            state_dir: Some(dir.join("script-state")),
            flush_every: Some(Duration::from_secs(node.derived.persist_interval_s.max(1))),
        };
        let plugin = StreamsPlugin::build_in(
            &specs,
            catalog(engine, &specs, &node),
            sink.clone(),
            Arc::new(Timestamp::now),
            Some(events),
            ShapeLimits::from_node(&node.streams.script),
            env,
        );
        let mut stats: HashMap<_, _> = plugin.stats().into_iter().collect();
        let mut selected: HashMap<_, _> = plugin.selected().into_iter().collect();
        for p in plugin.problems() {
            warn!(stream = %p.stream, error = %p.message, "stream.not_running");
        }
        let mut problems: HashMap<_, _> =
            plugin.problems().iter().map(|p| (p.stream.clone(), p.message.clone())).collect();
        for s in &mut started.streams {
            s.problem = problems.remove(&s.id);
            s.selected = selected.remove(&s.id);
            s.stats = stats.remove(&s.id);
            s.delivery = delivery.remove(&s.id);
        }
        started.sink = Some(sink);
        started.dead = Some(dead);
        *lock(&self.started) = started;
        run.spawn(Box::new(plugin), engine.north_context(KIND));
    }

    async fn stop(&self) {
        // first: a stream whose connection is closed here has no fault
        lock(&self.started).end();
        self.stop_task().await;
        self.links.close_all().await;
    }

    fn outboxes(&self) -> Vec<(String, Outbox)> {
        self.links.outboxes()
    }

    fn folders(&self, _cfg: &PollerConfig) -> Vec<NorthState> {
        let folder = |(name, connected): (String, bool)| {
            let folder = NorthState::new(links::agent_name(&name), KIND);
            NorthState { connected, ..folder }
        };
        self.links.connected().into_iter().map(folder).collect()
    }
}

/// The tags the streams can select. The connections of the streams have to be open: each has a folder of its own.
fn catalog(engine: &Poller, specs: &[StreamSpec], node: &PollerConfig) -> Catalog {
    let channels = engine.channels_and_derived();
    let catalog = Catalog::from_channels(&channels);
    if !specs.iter().any(|s| s.enabled && s.select.wants_system()) {
        return catalog;
    }
    let tags = engine.node_folder_tags(node, specs);
    catalog.with_system_tags(&channels).with_node_tags(tags.iter().map(|(path, value)| (path.as_str(), value.dtype())))
}

/// The events of the engine a stream can be triggered by, read from the lines of the event log.
fn engine_events() -> broadcast::Receiver<EventObs> {
    let (tx, rx) = broadcast::channel(256);
    let mut lines = opentag_core::eventlog::global().subscribe_events();
    tokio::spawn(async move {
        loop {
            match lines.recv().await {
                Ok(line) => {
                    if let Some(event) = parse_event_line(&line, Timestamp::now()) {
                        if tx.send(event).is_err() {
                            break; // the streams are gone (a reload built new ones)
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    rx
}

impl StreamsAgent {
    /// Every stream of the project with its numbers and its state: the system tags, `/metrics` and the API. A stream that
    /// cannot deliver any more, or can again, is an event (`stream.faulted`, `stream.recovered`); the system tags ask once a
    /// second.
    pub fn states(&self) -> Vec<StreamState> {
        let links = self.links.states();
        let started = lock(&self.started);
        let mut seen = lock(&self.seen);
        let (now, idle) = (Instant::now(), started.idle.is_some());
        let mut out = Vec::with_capacity(started.streams.len());
        for s in &started.streams {
            let link = links.get(&s.connection).filter(|_| !idle);
            let seen = seen.entry(s.id.clone()).or_default();
            let mut state = s.state(idle, link);
            state.rate_per_s = seen.rate(now, state.published);
            // a pause hides the state, not the fault: a paused stream whose broker is away is still faulted; one that must not
            // run has none, and has not recovered from the one it had
            let runs = s.enabled && !idle;
            let connected = link.is_some_and(|l| l.connected);
            let faulted = runs && (s.problem.is_some() || !connected);
            if faulted && !seen.faulted {
                let why = state.last_error.clone().or_else(|| link.and_then(|l| l.last_error.clone()));
                let reason = why.as_deref().unwrap_or("");
                warn!(stream = %s.id, state = %state.state, reason, "stream.faulted");
            } else if seen.faulted && runs && !faulted {
                info!(stream = %s.id, state = %state.state, "stream.recovered");
            }
            seen.faulted = faulted;
            out.push(state);
        }
        seen.retain(|id, _| started.stream(id).is_some());
        out
    }

    /// Set the gauges of `/metrics`.
    pub fn refresh_metrics(&self) {
        let int = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let counts = &METRICS.stream_count;
        counts.reset();
        for s in &lock(&self.started).streams {
            let set = |counter: &str, n: u64| counts.with_label_values(&[s.id.as_str(), counter]).set(int(n));
            if let Some(st) = &s.stats {
                set("frames", st.get(&st.frames));
                set("messages", st.get(&st.messages));
                set("skipped", st.get(&st.skipped));
                set("filtered", st.get(&st.filtered));
                set("errors", st.get(&st.errors));
            }
            if let Some(d) = &s.delivery {
                set("queued", d.queued.load(Relaxed));
                set("rate_limited", d.rate_limited.load(Relaxed));
                set("refused", d.refused.load(Relaxed));
                set("paused_dropped", d.paused_dropped.load(Relaxed));
                set("rejected", d.rejected.load(Relaxed));
                set("ring_dropped", d.ring_dropped.load(Relaxed));
            }
        }
        let g = &METRICS.stream;
        g.reset();
        for st in self.states() {
            let stream = [st.id.as_str()];
            g.published.with_label_values(&stream).set(int(st.published));
            g.dropped.with_label_values(&stream).set(int(st.dropped));
            g.skipped.with_label_values(&stream).set(int(st.skipped));
            g.script_errors.with_label_values(&stream).set(int(st.errors));
            g.rejected.with_label_values(&stream).set(int(st.rejected));
            g.outbox_messages.with_label_values(&stream).set(int(st.outbox_messages));
            g.outbox_bytes.with_label_values(&stream).set(int(st.outbox_bytes));
            g.lag_seconds.with_label_values(&stream).set(st.lag_s);
            g.rate_per_second.with_label_values(&stream).set(st.rate_per_s);
            g.state.with_label_values(&[st.id.as_str(), st.state.as_str()]).set(1);
        }
    }

    /// `GET /api/v1/streams/{id}/metrics`.
    pub fn metrics_json(&self, id: &str) -> Option<Value> {
        let st = self.states().into_iter().find(|s| s.id == id)?;
        let connection = {
            let started = lock(&self.started);
            started.connection(started.stream(id)?)
        };
        Some(json!({
            "id": st.id, "state": st.state, "connection": connection,
            "frames": st.frames, "messages": st.messages, "published": st.published, "dropped": st.dropped,
            "rate_limited": st.rate_limited, "paused_dropped": st.paused_dropped, "skipped": st.skipped,
            "filtered": st.filtered, "script_errors": st.errors, "rejected": st.rejected,
            "lag_s": st.lag_s, "outbox_messages": st.outbox_messages, "outbox_bytes": st.outbox_bytes,
            "rate_per_s": st.rate_per_s, "last_error": st.last_error, "last_error_time": st.last_error_time,
        }))
    }

    /// `GET /api/v1/streams/{id}/outbox`: the outbox of its connection, which other streams may share, and its dead letters.
    pub fn outbox_json(&self, id: &str, limit: usize) -> Option<Value> {
        let (connection, dead) = {
            let started = lock(&self.started);
            (started.connection(started.stream(id)?), started.dead.clone())
        };
        let outbox = connection.as_ref().and_then(|name| {
            let link = self.links.states().remove(name)?;
            Some(outboxes::status_json(KIND, &link.outbox))
        });
        let file = dead.as_ref().and_then(|d| d.path.clone());
        let (count, items) = dead_letters(dead.as_deref(), id, limit);
        Some(json!({"stream": id, "connection": connection, "outbox": outbox,
                    "dead_letters": {"count": count, "items": items}, "dead_letters_file": file}))
    }

    /// `GET /api/v1/streams/{id}/dead`.
    pub fn dead_json(&self, id: &str, limit: usize) -> Option<Value> {
        let dead = {
            let started = lock(&self.started);
            started.stream(id)?;
            started.dead.clone()
        };
        let (count, items) = dead_letters(dead.as_deref(), id, limit);
        Some(json!({"stream": id, "count": count, "items": items}))
    }

    /// Pause, resume or test a stream or delete its dead letters, once `audit` has recorded what is about to be done.
    pub fn control(
        &self,
        id: &str,
        op: &StreamOp,
        audit: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, StreamFailure> {
        use StreamFailure as Fail;
        let (delivery, sink, dead) = {
            let started = lock(&self.started);
            let stream = started.stream(id).ok_or(Fail::NotFound)?;
            (stream.delivery.clone(), started.sink.clone(), started.dead.clone())
        };
        let not_running = || {
            Fail::Unavailable(format!(
                "the stream {id:?} is not running (disabled, not built, or streams are off): fix that and reload"
            ))
        };
        match op {
            StreamOp::ClearDead => {
                let dead = dead.ok_or_else(|| {
                    Fail::Unavailable("no stream runs on this node, so there are no dead letters".into())
                })?;
                audit(&json!({"stream": id, "action": op.name(), "dead_letters": dead.count(id)}))
                    .map_err(Fail::Audit)?;
                Ok(json!({"stream": id, "deleted": dead.clear(id)}))
            }
            StreamOp::Pause | StreamOp::Resume => {
                let delivery = delivery.ok_or_else(not_running)?;
                let pause = *op == StreamOp::Pause;
                audit(&json!({"stream": id, "action": op.name()})).map_err(Fail::Audit)?;
                if pause {
                    lock(&self.paused).insert(id.to_string());
                } else {
                    lock(&self.paused).remove(id);
                }
                delivery.paused.store(pause, Relaxed);
                Ok(json!({"stream": id, "paused": pause}))
            }
            StreamOp::TestPublish { topic, key, payload } => {
                let sink = delivery.and(sink).ok_or_else(not_running)?;
                audit(&json!({"stream": id, "action": op.name(), "topic": topic, "bytes": payload.len()}))
                    .map_err(Fail::Audit)?;
                sink.test_publish(id, topic, key.as_deref(), payload).map_err(Fail::Invalid)?;
                Ok(json!({"stream": id, "topic": topic, "bytes": payload.len(), "queued": true}))
            }
        }
    }
}

/// How many dead letters a stream has, and the newest `limit` of them.
fn dead_letters(dead: Option<&DeadLetters>, id: &str, limit: usize) -> (u64, Vec<Value>) {
    dead.map_or((0, Vec::new()), |d| (d.count(id), d.list(id, limit)))
}

impl Poller {
    /// `GET /api/v1/streams/_status`.
    pub(super) fn streams_json(&self) -> Value {
        let mut out = {
            let started = lock(&self.streams.started);
            let streams: Vec<Value> = started.streams.iter().map(|s| s.status_json(&started)).collect();
            json!({"running": started.idle.is_none(), "reason": started.idle, "streams": streams})
        };
        out["connections"] = json!(self.streams.links.status_json());
        out["builtin"] = json!(self.builtin_streams());
        out
    }

    /// The outputs that exist without a stream definition (RFC 0006 section 8), as read-only entries beside the user's streams:
    /// `_default`, the MQTT agent with its SubDevice JSON and IoT Gateway JSON formats, and `_sparkplug` when it is enabled.
    /// Their bytes are the old agents' own, so they are reported, never run through the generic engine.
    fn builtin_streams(&self) -> Vec<Value> {
        let (subdevice, iotgw, has_sparkplug) = {
            let loaded = rlock(&self.loaded);
            let devices = loaded.channels.iter().filter(|c| self.runs(c)).flat_map(|c| &c.devices);
            let formats: Vec<PublishFormat> =
                devices.filter(|d| d.enabled && d.publish.enabled).map(|d| d.publish.format).collect();
            let count = |format: PublishFormat| formats.iter().filter(|f| **f == format).count();
            let sparkplug = loaded.poller.sparkplug.enabled;
            (count(PublishFormat::SubdeviceJson), count(PublishFormat::IotgwJson), sparkplug)
        };
        let state = |connected: bool| if connected { "running" } else { "waiting" };
        let queued = |name: &str| self.open_outbox(name).map(|(_, _, outbox)| lock(&outbox).status().messages);
        let link = self.mqtt.link();
        let published = if link.is_some() { METRICS.mqtt_published.get() } else { 0 };
        let mut out = vec![json!({
            "id": "_default", "preset": if iotgw > 0 && subdevice == 0 { "iotgw_json" } else { "subdevice_json" },
            "presets": {"subdevice_json": subdevice, "iotgw_json": iotgw}, "sink": "mqtt", "connection": "mqtt",
            "state": state(link.is_some_and(|l| l.connected())), "messages": published, "queued": queued(mqtt::AGENT),
        })];
        if has_sparkplug {
            out.push(json!({
                "id": "_sparkplug", "preset": "sparkplug_b", "sink": "mqtt", "connection": "mqtt",
                "state": state(sparkplug::connected()), "messages": sparkplug::published(),
                "queued": queued(sparkplug::KIND),
            }));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::tests::Rig;
    use opentag_testkit::wait::eventually;

    /// No stream runs on a standby, which is no fault of a stream: it is idle, the page says why, and the log does not say
    /// that it cannot deliver.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_streams_of_a_node_that_becomes_the_standby_are_idle_and_not_faulted() {
        assert!(lock(&StreamsAgent::default().started).idle.is_some(), "a node that starts as the standby runs none");

        let project = json!({"version": 2, "revision": 1, "name": "rig", "channels": [{"name": "Sim", "devices": [
                {"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator", "host": "sim", "port": 0,
                 "scan_ms": 100, "min_scan_ms": 100,
                 "tags": [{"name": "N", "address": "SINE(60000, 20, 95)", "dtype": "float32"}]}]}],
            "streams": [{"id": "to-file", "select": {"include": ["Sim/**"]},
                "trigger": {"kind": "interval", "every_ms": 200},
                "shape": {"kind": "template", "content_type": "csv", "template": "{{value}}"},
                "sink": {"type": "file", "connection": "exports", "path": "n.csv"}}]});
        let node = |dir: &str| {
            format!(
                "streams: {{outbox_dir: \"{dir}/streams\"}}\n\
                 connections: {{exports: {{type: file, directory: \"{dir}/exports\"}}}}\n"
            )
        };
        let rig = Rig::start("streams-standby", &project, node).await;
        let engine = &rig.poller;
        let state = || engine.streams.states().remove(0).state;
        eventually("the stream to deliver", 20, || state() == "ok").await;

        engine.set_active(false).await;
        assert_eq!(state(), "idle");
        assert!(!lock(&engine.streams.seen)["to-file"].faulted, "a stream that must not run has no fault");
        let status = engine.streams_json();
        assert_eq!(
            (&status["running"], &status["reason"], &status["streams"][0]["state"]),
            (&json!(false), &json!("the streams are stopped"), &json!("idle")),
            "{status}"
        );
        // its connection is closed, so a test message has no way; a pause is for when the streams run again
        let control = |op| engine.streams.control("to-file", &op, &mut |_| Ok(()));
        let test = StreamOp::TestPublish { topic: "n.csv".into(), key: None, payload: b"1".to_vec() };
        assert!(matches!(control(test), Err(StreamFailure::Unavailable(_))));
        control(StreamOp::Pause).expect("a pause on a standby");

        engine.set_active(true).await;
        eventually("the stream to be paused", 20, || state() == "paused").await;
        control(StreamOp::Resume).expect("the end of the pause");
        eventually("the stream to deliver again", 20, || state() == "ok").await;
        rig.finish().await;
    }

    /// The deleted connection of the last stream is gone too: nothing sends what is left in its outbox any more.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reload_that_leaves_no_stream_closes_the_connections() {
        let mut project = json!({"version": 2, "revision": 1, "name": "rig", "channels": [],
            "streams": [{"id": "to-erp", "select": {"include": ["Sim/**"]}, "trigger": {"kind": "on_change"},
                "shape": {"kind": "template", "template": "{{value}}"},
                "sink": {"type": "http", "connection": "erp", "path": "/v"}}]});
        let node = |dir: &str| {
            format!(
                "streams: {{outbox_dir: \"{dir}/streams\"}}\n\
                 connections: {{erp: {{type: http, base_url: \"http://127.0.0.1:1\"}}}}\n"
            )
        };
        let rig = Rig::start("streams-last", &project, node).await;
        let engine = &rig.poller;
        let open = || engine.streams.links.connected().len();
        assert_eq!(open(), 1);
        project["streams"][0]["enabled"] = json!(false);
        std::fs::write(engine.config_dir.join("project.json"), project.to_string()).unwrap();
        engine.reload().await.expect("a reload");
        assert_eq!(open(), 0);
        rig.finish().await;
    }

    /// The one test of this crate with a file of secrets: what is kept of it is one for the process.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_is_opened_again_when_only_its_secret_changed() {
        let project = json!({"version": 2, "revision": 1, "name": "rig", "channels": [],
            "streams": [{"id": "to-erp", "select": {"include": ["Sim/**"]}, "trigger": {"kind": "on_change"},
                "shape": {"kind": "template", "template": "{{value}}"},
                "sink": {"type": "http", "connection": "erp", "path": "/v"}}]});
        let node = |dir: &str| {
            format!(
                "streams: {{outbox_dir: \"{dir}/streams\"}}\n\
                 connections: {{erp: {{type: http, base_url: \"http://127.0.0.1:1\", auth: bearer_env, \
                 token_env: OPENTAG_CONN_ERP_TOKEN}}}}\n"
            )
        };
        let rig = Rig::start("streams-secret", &project, node).await;
        let engine = &rig.poller;
        let link = || engine.streams.links.by_kind().1["erp"].clone();
        let type_in = |token: &str| {
            let text = format!("OPENTAG_CONN_ERP_TOKEN={token}\n");
            std::fs::write(engine.config_dir.join("opentag.ui.env"), text).unwrap();
        };
        let first = link();
        engine.reload().await.expect("a reload");
        assert!(Arc::ptr_eq(&first, &link()), "nothing has changed");
        assert_eq!(engine.config_status_json()["pending_reload"], false);

        type_in("one");
        let status = engine.config_status_json();
        assert_eq!((&status["pending_reload"], &status["poller_changed"]), (&json!(true), &json!(["connections"])));
        assert_eq!(status["connections_changed"], json!(["erp"]));
        assert!(Arc::ptr_eq(&first, &link()), "it waits for the reload");
        engine.reload().await.expect("a reload");
        let second = link();
        assert!(!Arc::ptr_eq(&first, &second), "the connection logs in with the new secret");
        assert_eq!(engine.config_status_json()["pending_reload"], false);

        let yaml = engine.config_dir.join("node.yaml");
        let as_it_was = std::fs::read_to_string(&yaml).unwrap();
        std::fs::write(&yaml, as_it_was.replace("127.0.0.1:1", "127.0.0.1:2")).unwrap();
        let status = engine.config_status_json();
        assert_eq!(status["connections_changed"], json!(["erp"]), "it runs with the address of before: {status}");
        std::fs::write(&yaml, as_it_was).unwrap();

        type_in("one");
        engine.reload().await.expect("a reload");
        assert!(Arc::ptr_eq(&second, &link()), "the same secret again");
        rig.finish().await;
    }
}
