//! Where a stream's messages go (RFC 0006 §10): each message is put into the outbox of the stream's connection, and
//! the connection's MQTT link or its drain ([`super::out`]) sends it, so a broker or service that is away costs nothing
//! but disk. The sink only appends: it never waits on the network, so a slow service cannot slow a stream's trigger.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use opentag_core::config::streams::{DeliverySpec, DropPolicy, ShapeSpec, SinkSpec, StreamSpec};
use opentag_core::sync::lock;
use opentag_core::time::{Digits, Timestamp};
use opentag_north::mqtt::MqttLink;
use opentag_streams::engine::MessageSink;
use opentag_streams::shape::Message;
use tracing::warn;

use super::dead::{DeadLetters, Letter};
use super::out::{Envelope, StreamOut};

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
    pub paused: AtomicBool,
    last_error: Mutex<Option<String>>,
}

impl DeliveryStats {
    pub fn last_error(&self) -> Option<String> {
        lock(&self.last_error).clone()
    }

    /// The sink refused a message for good (it is a dead letter, kept by the sink's drain).
    pub fn record_rejected(&self, why: &str) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
        *lock(&self.last_error) = Some(format!("dead letter: {why}"));
    }

    fn fail(&self, why: String) {
        self.refused.fetch_add(1, Ordering::Relaxed);
        *lock(&self.last_error) = Some(why);
    }
}

/// A token bucket: `rate` messages a second, a burst of one second's worth (at least one message).
struct Bucket {
    rate: f64,
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn new(messages_per_s: f64) -> Bucket {
        let rate = messages_per_s.max(0.001);
        Bucket { rate, tokens: rate.max(1.0), at: Instant::now() }
    }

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

/// Where a route sends: the MQTT link of its connection, or the outbox and drain of any other kind.
enum Via {
    Mqtt { link: Arc<MqttLink>, qos: i64, retain: bool },
    Out { out: Arc<StreamOut>, content_type: Option<&'static str> },
}

struct Route {
    via: Via,
    /// The sink's topic, path or subject, for a message that names none.
    target: String,
    delivery: DeliverySpec,
    dead: Arc<DeadLetters>,
    limiter: Option<Mutex<Bucket>>,
    stats: Arc<DeliveryStats>,
}

/// Routes each stream's messages to the link of its connection.
pub struct RoutingSink {
    routes: HashMap<String, Route>,
}

impl RoutingSink {
    /// One route for every stream in `specs` whose connection has a link in `links` or `outs`. A stream without a link is
    /// left out (its messages are counted by the engine and go nowhere); the caller reports it.
    pub fn new(
        specs: &[StreamSpec],
        links: &HashMap<String, Arc<MqttLink>>,
        outs: &HashMap<String, Arc<StreamOut>>,
        dead: &Arc<DeadLetters>,
    ) -> (RoutingSink, HashMap<String, Arc<DeliveryStats>>) {
        let mut routes = HashMap::new();
        let mut stats = HashMap::new();
        for s in specs.iter().filter(|s| s.enabled) {
            let connection = s.sink.connection();
            let via = match &s.sink {
                SinkSpec::Mqtt(sink) => links.get(connection).map(|link| Via::Mqtt {
                    link: link.clone(),
                    qos: i64::from(sink.qos),
                    retain: sink.retain,
                }),
                _ => {
                    outs.get(connection).map(|out| Via::Out { out: out.clone(), content_type: content_type(&s.shape) })
                }
            };
            let Some(via) = via else { continue };
            let route = Route {
                via,
                target: s.sink.target().to_string(),
                delivery: s.delivery.clone(),
                dead: dead.clone(),
                limiter: s.delivery.rate_limit.as_ref().map(|r| Mutex::new(Bucket::new(r.messages_per_s))),
                stats: Arc::default(),
            };
            stats.insert(s.id.clone(), route.stats.clone());
            routes.insert(s.id.clone(), route);
        }
        for out in outs.values() {
            out.attach(specs, &stats, dead);
        }
        (RoutingSink { routes }, stats)
    }

    /// One message through the stream's own route (its link, QoS and retain flag), bypassing a pause and the rate
    /// limit: what an operator asked for by hand. `Err` when the stream has no route (it is not running).
    pub fn test_publish(&self, stream: &str, topic: &str, key: Option<&str>, payload: &[u8]) -> Result<(), String> {
        let r = self.routes.get(stream).ok_or_else(|| format!("the stream {stream:?} is not running"))?;
        match &r.via {
            Via::Mqtt { link, qos, retain } => link.publish_qos(topic, payload, *qos, *retain),
            Via::Out { out, content_type } => {
                let env = Envelope {
                    stream: stream.into(),
                    at: rfc3339(Timestamp::now()),
                    record_key: key.map(str::to_string),
                    content_type: content_type.map(str::to_string),
                    dead_max: r.delivery.dead_max,
                    ..Default::default()
                };
                out.put(topic, &env, payload)
            }
        }
    }
}

/// What the messages of a shape are. A script and a `jq` program say it with each message.
fn content_type(shape: &ShapeSpec) -> Option<&'static str> {
    match shape {
        ShapeSpec::Template { content_type, .. } | ShapeSpec::Fields { content_type, .. } => Some(content_type.mime()),
        _ => None,
    }
}

fn rfc3339(at: Timestamp) -> String {
    at.rfc3339(Digits::Millis)
}

impl MessageSink for RoutingSink {
    fn deliver(&self, stream: &str, at: Timestamp, message: Message) {
        let Some(route) = self.routes.get(stream) else { return };
        if !route.lets_through() {
            return;
        }
        // the shaper renders the topic from the stream's template; a message that names none uses the stream's
        let target = message.topic.as_deref().unwrap_or(&route.target);
        match &route.via {
            Via::Out { out, .. } => route.to_outbox(out, stream, at, target, &message),
            Via::Mqtt { link, qos, retain } => {
                route.to_link(link, (*qos, *retain), stream, at, target, &message.payload)
            }
        }
    }
}

impl Route {
    /// Not paused, and within the rate limit.
    fn lets_through(&self) -> bool {
        if self.stats.paused.load(Ordering::Relaxed) {
            self.stats.paused_dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let within = self.limiter.as_ref().is_none_or(|l| lock(l).take());
        if !within {
            self.stats.rate_limited.fetch_add(1, Ordering::Relaxed);
        }
        within
    }

    fn to_outbox(&self, out: &StreamOut, stream: &str, at: Timestamp, target: &str, message: &Message) {
        if self.turned_away(|| out.full()) {
            return;
        }
        let env = Envelope {
            stream: stream.into(),
            at: rfc3339(at),
            key: message.key.clone(),
            record_key: message.record_key.clone(),
            headers: message.headers.clone(),
            content_type: message.content_type.clone(),
            dead_max: self.delivery.dead_max,
        };
        self.queued(stream, out.put(target, &env, &message.payload));
    }

    fn to_link(
        &self,
        link: &MqttLink,
        (qos, retain): (i64, bool),
        stream: &str,
        at: Timestamp,
        topic: &str,
        payload: &[u8],
    ) {
        // a message that can never be sent is a dead letter: kept, counted, and the stream goes on
        if let Some(why) = link.reject_reason(topic, payload) {
            warn!(stream, topic, reason = %why, "stream.dead_letter");
            self.dead.add(&Letter { stream, at, topic, payload, qos, retain, reason: &why }, self.delivery.dead_max);
            self.stats.record_rejected(&why);
        } else if !self.delivery.durable {
            // it waits in memory, not in the outbox
            let max_bytes = usize::try_from(self.delivery.max_bytes).unwrap_or(usize::MAX);
            match link.publish_volatile(topic, payload, qos, retain, max_bytes, self.drops_newest()) {
                Ok(dropped) => {
                    self.stats.queued.fetch_add(1, Ordering::Relaxed);
                    self.stats.ring_dropped.fetch_add(dropped as u64, Ordering::Relaxed);
                }
                Err(e) => self.stats.fail(e),
            }
        } else if !self.turned_away(|| lock(link.saf()).status().full) {
            self.queued(stream, link.publish_qos(topic, payload, qos, retain));
        }
    }

    fn drops_newest(&self) -> bool {
        self.delivery.drop == DropPolicy::Newest
    }

    /// `drop: newest` on a full outbox.
    fn turned_away(&self, full: impl FnOnce() -> bool) -> bool {
        let away = self.drops_newest() && full();
        if away {
            self.stats.fail("the outbox is full (drop: newest)".into());
        }
        away
    }

    /// Count what the outbox did with a message.
    fn queued(&self, stream: &str, put: Result<(), String>) {
        match put {
            Ok(()) => {
                self.stats.queued.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                warn!(stream, error = %e, "stream.message_refused");
                self.stats.fail(e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentag_north::mqtt::LinkOptions;
    use opentag_north::saf::StoreAndForward;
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
        let dir = std::env::temp_dir().join(format!("opentag-sink-{tag}-{}", std::process::id()));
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
            sink.deliver("s", Timestamp::now(), msg("plant/big", 2000 + i));
        }
        sink.deliver("s", Timestamp::now(), msg("plant/ok", 10));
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
        sink.routes.get_mut("s").unwrap().delivery.max_bytes = 3 * (9 + 100);
        for _ in 0..5 {
            sink.deliver("s", Timestamp::now(), msg("plant/ram", 100));
        }
        let st = &stats["s"];
        assert_eq!((st.queued.load(Ordering::Relaxed), st.ring_dropped.load(Ordering::Relaxed)), (5, 2));
        assert_eq!(l.volatile_backlog().0, 3);
        assert_eq!(l.saf().lock().unwrap().count(), 0, "nothing went to the outbox");
    }
}
