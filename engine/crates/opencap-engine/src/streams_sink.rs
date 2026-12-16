//! Where a stream's messages go (RFC 0006 §10): each message is put into the outbox of the stream's connection and
//! the connection's MQTT link sends it, so a broker that is away costs nothing but disk. The sink only appends: it
//! never waits on the network, so a slow broker cannot slow a stream's trigger.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Utc};
use opencap_core::config::streams::{DropPolicy, StreamSpec};
use opencap_north::mqtt::MqttLink;
use opencap_streams::engine::MessageSink;
use opencap_streams::shape::Message;
use tracing::warn;

use crate::streams_dead::DeadLetters;
use crate::streams_out::{Envelope, StreamOut};

/// What the sink did for one stream.
#[derive(Default)]
pub struct DeliveryStats {
    /// Messages put into the outbox.
    pub queued: AtomicU64,
    /// Messages dropped by the stream's `rate_limit`.
    pub rate_limited: AtomicU64,
    /// Messages the outbox or the topic refused (including `drop: newest` on a full outbox).
    pub refused: AtomicU64,
    /// Messages dropped while the stream was paused.
    pub paused_dropped: AtomicU64,
    /// Messages the sink can never send (an invalid topic, a packet over the limit): kept as dead letters.
    pub rejected: AtomicU64,
    /// Messages of a non-durable stream dropped from its memory queue to make room (`drop: oldest`).
    pub ring_dropped: AtomicU64,
    /// A paused stream sends nothing: what it makes is dropped and counted.
    pub paused: std::sync::atomic::AtomicBool,
    last_error: Mutex<Option<String>>,
}

impl DeliveryStats {
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The sink refused a message for good (it is a dead letter, kept by the sink's drain).
    pub fn record_rejected(&self, why: &str) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("dead letter: {why}"));
    }

    fn fail(&self, why: String) {
        self.refused.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
    }
}

/// A token bucket: `rate` messages a second, a burst of one second's worth (at least one message).
struct Bucket {
    rate: f64,
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn take(&mut self) -> bool {
        let now = Instant::now();
        let burst = self.rate.max(1.0);
        self.tokens = (self.tokens + now.duration_since(self.at).as_secs_f64() * self.rate).min(burst);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Where a route sends: the MQTT link of its connection, or the outbox and drain of an HTTP or file connection.
enum Via {
    Mqtt(Arc<MqttLink>),
    Out { out: Arc<StreamOut>, content_type: Option<&'static str> },
}

struct Route {
    via: Via,
    topic: String,
    qos: i64,
    retain: bool,
    drop_newest: bool,
    /// `delivery.durable: false`: the message waits in memory, not in the outbox.
    durable: bool,
    max_bytes: usize,
    dead_max: i64,
    dead: Arc<DeadLetters>,
    limiter: Option<Mutex<Bucket>>,
    stats: Arc<DeliveryStats>,
}

/// Routes each stream's messages to the link of its connection.
pub struct RoutingSink {
    routes: HashMap<String, Route>,
}

/// The route of a stream that sends through the outbox and drain of an HTTP, file, SQL, Kafka or NATS connection.
fn out_route(out: &Arc<StreamOut>, target: &str, s: &StreamSpec) -> (Via, String, i64, bool) {
    use opencap_core::config::streams::{ContentType, ShapeSpec};
    let content_type = match &s.shape {
        ShapeSpec::Template { content_type, .. } => Some(match content_type {
            ContentType::Json => "application/json",
            ContentType::Csv => "text/csv",
            ContentType::Text => "text/plain",
        }),
        _ => None,
    };
    (Via::Out { out: out.clone(), content_type }, target.to_string(), 1, false)
}

impl RoutingSink {
    /// One route for every stream in `specs` whose connection has a link in `links`. A stream without a link is
    /// left out (its messages are counted by the engine and go nowhere); the caller reports it.
    pub fn new(
        specs: &[StreamSpec],
        links: &HashMap<String, Arc<MqttLink>>,
        outs: &HashMap<String, Arc<StreamOut>>,
        dead: &Arc<DeadLetters>,
    ) -> (RoutingSink, HashMap<String, Arc<DeliveryStats>>) {
        use opencap_core::config::streams::SinkSpec;
        let mut routes = HashMap::new();
        let mut stats = HashMap::new();
        for s in specs.iter().filter(|s| s.enabled) {
            let (via, topic, qos, retain) = match &s.sink {
                SinkSpec::Mqtt { connection, topic, qos, retain } => {
                    let Some(link) = links.get(connection) else { continue };
                    (Via::Mqtt(link.clone()), topic.clone(), i64::from(*qos), *retain)
                }
                SinkSpec::Http { connection, path, .. } | SinkSpec::File { connection, path, .. } => {
                    let Some(out) = outs.get(connection) else { continue };
                    out_route(out, path, s)
                }
                SinkSpec::Sql { connection, .. } => {
                    let Some(out) = outs.get(connection) else { continue };
                    out_route(out, "sql", s)
                }
                SinkSpec::Kafka { connection, topic, .. } => {
                    let Some(out) = outs.get(connection) else { continue };
                    out_route(out, topic, s)
                }
                SinkSpec::Nats { connection, subject } => {
                    let Some(out) = outs.get(connection) else { continue };
                    out_route(out, subject, s)
                }
            };
            let st = Arc::new(DeliveryStats::default());
            stats.insert(s.id.clone(), st.clone());
            routes.insert(
                s.id.clone(),
                Route {
                    via,
                    topic,
                    qos,
                    retain,
                    drop_newest: s.delivery.drop == DropPolicy::Newest,
                    durable: s.delivery.durable,
                    max_bytes: usize::try_from(s.delivery.max_bytes).unwrap_or(usize::MAX),
                    dead_max: s.delivery.dead_max,
                    dead: dead.clone(),
                    limiter: s.delivery.rate_limit.as_ref().map(|r| {
                        let rate = r.messages_per_s.max(0.001);
                        Mutex::new(Bucket { rate, tokens: rate.max(1.0), at: Instant::now() })
                    }),
                    stats: st,
                },
            );
        }
        for out in outs.values() {
            out.attach(specs, &stats, dead);
        }
        (RoutingSink { routes }, stats)
    }
}

impl RoutingSink {
    /// One message through the stream's own route (its link, QoS and retain flag), bypassing a pause and the rate
    /// limit: what an operator asked for by hand. `Err` when the stream has no route (it is not running).
    pub fn test_publish(&self, stream: &str, topic: &str, key: Option<&str>, payload: &[u8]) -> Result<(), String> {
        let r = self.routes.get(stream).ok_or_else(|| format!("the stream {stream:?} is not running"))?;
        match &r.via {
            Via::Mqtt(link) => link.publish_qos(topic, payload, r.qos, r.retain),
            Via::Out { out, content_type } => {
                let env = Envelope {
                    stream: stream.into(),
                    at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    record_key: key.map(str::to_string),
                    content_type: content_type.map(str::to_string),
                    dead_max: r.dead_max,
                    ..Default::default()
                };
                out.put(topic, &env, payload)
            }
        }
    }
}

impl MessageSink for RoutingSink {
    fn deliver(&self, stream: &str, at: DateTime<Utc>, message: Message) {
        let Some(r) = self.routes.get(stream) else { return };
        if r.stats.paused.load(Ordering::Relaxed) {
            r.stats.paused_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Some(l) = &r.limiter {
            if !l.lock().unwrap_or_else(|e| e.into_inner()).take() {
                r.stats.rate_limited.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        // the shaper renders the topic from the stream's template; a message that names none uses the stream's
        let topic = message.topic.as_deref().unwrap_or(&r.topic);
        let link = match &r.via {
            Via::Mqtt(link) => link,
            Via::Out { out, content_type } => {
                if r.drop_newest && out.full() {
                    r.stats.fail("the outbox is full (drop: newest)".into());
                    return;
                }
                let env = Envelope {
                    stream: stream.into(),
                    at: at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    key: message.key.clone(),
                    record_key: message.record_key.clone(),
                    headers: message.headers.clone(),
                    content_type: message.content_type.clone().or_else(|| content_type.map(str::to_string)),
                    dead_max: r.dead_max,
                };
                match out.put(topic, &env, &message.payload) {
                    Ok(()) => {
                        r.stats.queued.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        warn!(stream, error = %e, "stream.message_refused");
                        r.stats.fail(e);
                    }
                }
                return;
            }
        };
        // a message that can never be sent is a dead letter: kept, counted, and the stream goes on
        if let Some(why) = link.reject_reason(topic, &message.payload) {
            warn!(stream, topic, reason = %why, "stream.dead_letter");
            r.dead.add(
                &crate::streams_dead::Letter {
                    stream,
                    at,
                    topic,
                    payload: &message.payload,
                    qos: r.qos,
                    retain: r.retain,
                    reason: &why,
                },
                r.dead_max,
            );
            r.stats.rejected.fetch_add(1, Ordering::Relaxed);
            *r.stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("dead letter: {why}"));
            return;
        }
        if !r.durable {
            match link.publish_volatile(topic, &message.payload, r.qos, r.retain, r.max_bytes, r.drop_newest) {
                Ok(dropped) => {
                    r.stats.queued.fetch_add(1, Ordering::Relaxed);
                    r.stats.ring_dropped.fetch_add(dropped as u64, Ordering::Relaxed);
                }
                Err(e) => r.stats.fail(e),
            }
            return;
        }
        if r.drop_newest && lock_full(link) {
            r.stats.fail("the outbox is full (drop: newest)".into());
            return;
        }
        match link.publish_qos(topic, &message.payload, r.qos, r.retain) {
            Ok(()) => {
                r.stats.queued.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                warn!(stream, error = %e, "stream.message_refused");
                r.stats.fail(e);
            }
        }
    }
}

fn lock_full(link: &MqttLink) -> bool {
    link.saf().lock().unwrap_or_else(|e| e.into_inner()).status().full
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencap_north::mqtt::LinkOptions;
    use opencap_north::saf::StoreAndForward;
    use serde_json::json;

    fn spec(extra: serde_json::Value) -> StreamSpec {
        let mut v = json!({"id": "s", "select": {"include": ["P/**"]},
            "trigger": {"kind": "interval", "every_ms": 1000},
            "shape": {"kind": "template", "content_type": "json", "template": "{}"},
            "sink": {"type": "mqtt", "connection": "c", "topic": "plant/data", "qos": 1}});
        v["delivery"] = extra;
        serde_json::from_value(v).unwrap()
    }

    fn link(tag: &str) -> Arc<MqttLink> {
        let dir = std::env::temp_dir().join(format!("opencap-sink-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let saf = StoreAndForward::open(dir.join("o.sqlite"), 1 << 20).unwrap();
        Arc::new(MqttLink::new(
            serde_json::from_value(json!({})).unwrap(),
            "t",
            Arc::new(Mutex::new(saf)),
            LinkOptions { max_packet_size: 1000, ..LinkOptions::default() },
        ))
    }

    fn msg(topic: &str, bytes: usize) -> Message {
        Message { payload: vec![b'x'; bytes], topic: Some(topic.into()), ..Message::default() }
    }

    #[test]
    fn a_message_the_link_can_never_send_is_a_dead_letter_and_the_next_one_goes() {
        let l = link("dead");
        let dead = Arc::new(DeadLetters::in_memory());
        let links = HashMap::from([("c".to_string(), l.clone())]);
        let (sink, stats) = RoutingSink::new(&[spec(json!({"dead_max": 2}))], &links, &HashMap::new(), &dead);
        let st = &stats["s"];
        for i in 0..4 {
            sink.deliver("s", Utc::now(), msg("plant/big", 2000 + i));
        }
        sink.deliver("s", Utc::now(), msg("plant/ok", 10));
        assert_eq!((st.rejected.load(Ordering::Relaxed), st.queued.load(Ordering::Relaxed)), (4, 1));
        assert_eq!(dead.count("s"), 2, "only dead_max are kept");
        let rows = dead.list("s", 10);
        assert!(rows[0]["reason"].as_str().unwrap().contains("payload too large"), "{rows:?}");
        assert_eq!(rows[0]["bytes"], 2003);
        assert!(st.last_error().unwrap().contains("dead letter"));
        assert_eq!(l.saf().lock().unwrap().count(), 1, "the dead letters never reached the outbox");
    }

    #[test]
    fn a_non_durable_stream_queues_in_memory_and_counts_what_it_drops() {
        let l = link("ring");
        let dead = Arc::new(DeadLetters::in_memory());
        let links = HashMap::from([("c".to_string(), l.clone())]);
        // max_bytes has a floor of 1 MiB in the config, so build the route's cap by hand for the test
        let (mut sink, stats) = RoutingSink::new(&[spec(json!({"durable": false}))], &links, &HashMap::new(), &dead);
        sink.routes.get_mut("s").unwrap().max_bytes = 3 * (9 + 100);
        for _ in 0..5 {
            sink.deliver("s", Utc::now(), msg("plant/ram", 100));
        }
        let st = &stats["s"];
        assert_eq!((st.queued.load(Ordering::Relaxed), st.ring_dropped.load(Ordering::Relaxed)), (5, 2));
        assert_eq!(l.volatile_backlog().0, 3);
        assert_eq!(l.saf().lock().unwrap().count(), 0, "nothing went to the outbox");
    }
}
