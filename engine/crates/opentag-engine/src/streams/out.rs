//! Delivery for the sinks that are not MQTT (RFC 0006 §6, §7): HTTP, file, SQL, Kafka and NATS.
//!
//! One [`StreamOut`] per connection, like the MQTT link of a connection: its own SQLite outbox (agent
//! `streams-<connection>`), written by the streams' sink and drained by one task, strictly in order. A [`Sender`] takes
//! one message and says *accepted*, *retry later* (the head of the queue waits, with backoff) or *rejected for good*
//! (a dead letter, and the stream goes on; when the service itself said no, the connection counts as up). The streams' sink
//! only appends to the outbox, so a web service that is down costs disk and nothing else.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opentag_core::config::streams::{SinkSpec, StreamSpec};
use opentag_core::sync::lock;
use opentag_core::time::Timestamp;
use opentag_north::plugin::Outbox;
use opentag_north::saf::OutMsg;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::dead::{DeadLetters, Letter};
use super::route::DeliveryStats;

/// Messages taken from the outbox in one go.
const BATCH: usize = 64;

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
fn encode(env: &Envelope, payload: &[u8]) -> Vec<u8> {
    let head = serde_json::to_vec(env).unwrap_or_default();
    let mut out = Vec::with_capacity(4 + head.len() + payload.len());
    out.extend_from_slice(&(head.len() as u32).to_be_bytes());
    out.extend_from_slice(&head);
    out.extend_from_slice(payload);
    out
}

fn decode(row: &[u8]) -> Option<(Envelope, &[u8])> {
    let n = u32::from_be_bytes(row.get(..4)?.try_into().ok()?) as usize;
    let head = row.get(4..4 + n)?;
    Some((serde_json::from_slice(head).ok()?, &row[4 + n..]))
}

// --------------------------------------------------------------------------------------- a message and its sender

/// One queued message, read back for a sender.
#[derive(Debug)]
pub struct Item {
    /// The rendered path (HTTP), file, topic or subject, without the connection's base.
    pub target: String,
    pub env: Envelope,
    pub payload: Vec<u8>,
    /// The key of this message: the shape's own, or `<stream>:<instance>:<row id>`.
    pub key: String,
}

impl Item {
    /// `None`: not a row this version wrote.
    fn read(row: OutMsg, instance: &str) -> Option<Item> {
        let (env, payload) = decode(&row.payload)?;
        let key = env.key.clone().unwrap_or_else(|| format!("{}:{instance}:{}", env.stream, row.id));
        Some(Item { target: row.topic, payload: payload.to_vec(), key, env })
    }

    /// The refusal of a message whose stream is not in the project any more, or sends somewhere else now.
    pub fn orphaned(&self) -> SendError {
        SendError::Reject(format!("the stream {:?} is not part of the project any more", self.env.stream))
    }

    /// A message of the stream `s`, for the tests of the senders.
    #[cfg(test)]
    pub fn sample(target: &str, payload: &[u8]) -> Item {
        let env =
            Envelope { stream: "s".into(), at: "2026-12-01T10:00:00.250Z".into(), dead_max: 10, ..Default::default() };
        Item { target: target.into(), env, payload: payload.to_vec(), key: "s:node:7".into() }
    }
}

#[derive(Debug, PartialEq)]
pub enum SendError {
    /// The sink cannot take it now: it stays at the head of the queue and is tried again.
    Retry(String),
    /// The sink will never take it: a dead letter.
    Reject(String),
    /// The service answered and said no for good (an HTTP 4xx or a redirect): a dead letter, and proof that the
    /// connection works.
    Declined(String),
}

impl SendError {
    pub fn into_text(self) -> String {
        match self {
            Self::Retry(why) | Self::Reject(why) | Self::Declined(why) => why,
        }
    }
}

/// Takes one message at a time. Both methods run on a blocking thread of the runtime, one after the other; a sender whose
/// client is asynchronous waits for it there with `Handle::current().block_on`.
pub trait Sender: Send + Sync {
    /// Send `item` to `sink`, the sink of its stream.
    fn send(&self, item: &Item, sink: &SinkSpec) -> Result<(), SendError>;

    /// After a batch, before its rows are deleted from the outbox (a file is synced here, a transaction committed). `Err`:
    /// what was sent since the last flush is not safe, and is sent again.
    fn flush(&self) -> Result<(), String> {
        Ok(())
    }

    /// Is the service there, and does it take the login? For a connection that somebody tries: no data is sent and nothing is
    /// changed. `Ok` says what was found, `Err` what is wrong, both for a person; there is an answer after `limit`.
    fn probe(&self, _limit: Duration) -> Result<String, String> {
        Err("a connection of this kind cannot be tried".into())
    }
}

// ------------------------------------------------------------------------------------------------ the queue

#[derive(Default)]
struct Health {
    connected: Option<bool>,
    last_error: Option<String>,
}

/// What a start or a reload of the streams attaches.
struct Attached {
    dead: Arc<DeadLetters>,
    /// The numbers of each running stream that sends here.
    stats: HashMap<String, Arc<DeliveryStats>>,
    /// The sink of every stream of the project that sends here, running or not.
    sinks: HashMap<String, Arc<SinkSpec>>,
}

/// One connection's outbox and its drain.
pub struct StreamOut {
    name: String,
    pub kind: &'static str,
    outbox: Outbox,
    instance: String,
    wake: Notify,
    health: Mutex<Health>,
    /// `None` until the first [`StreamOut::attach`]: nothing is sent before the streams are known.
    attached: Mutex<Option<Attached>>,
    delivered: AtomicU64,
}

impl StreamOut {
    /// The outbox of the connection `name`, of the type `kind`.
    pub fn new(name: &str, kind: &'static str, outbox: Outbox, instance: &str) -> Arc<StreamOut> {
        Arc::new(StreamOut {
            name: name.into(),
            kind,
            outbox,
            instance: instance.into(),
            wake: Notify::new(),
            health: Mutex::default(),
            attached: Mutex::new(None),
            delivered: AtomicU64::new(0),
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
        // as the sender runs it: a `table` is its statement for this kind of database (D-684)
        let sinks: HashMap<_, _> = specs
            .iter()
            .filter(|s| s.sink.connection() == self.name)
            .map(|s| (s.id.clone(), Arc::new(opentag_streams::table::resolved_sink(s, self.kind))))
            .collect();
        let stats =
            stats.iter().filter(|(id, _)| sinks.contains_key(*id)).map(|(k, v)| (k.clone(), v.clone())).collect();
        *lock(&self.attached) = Some(Attached { dead: dead.clone(), stats, sinks });
        self.wake.notify_one();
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
        *h = Health { connected: Some(true), last_error: None };
    }

    fn failed(&self, why: String) {
        let mut h = lock(&self.health);
        if h.connected != Some(false) {
            warn!(connection = %self.name, error = why, "stream.connection_down");
        }
        *h = Health { connected: Some(false), last_error: Some(why) };
    }

    fn dead_letter(&self, item: &Item, why: &str) {
        warn!(stream = %item.env.stream, target = %item.target, reason = why, "stream.dead_letter");
        let Some((dead, stats)) =
            lock(&self.attached).as_ref().map(|a| (a.dead.clone(), a.stats.get(&item.env.stream).cloned()))
        else {
            return;
        };
        let at = Timestamp::parse(&item.env.at).unwrap_or_else(|_| Timestamp::now());
        let letter = Letter {
            stream: &item.env.stream,
            at,
            topic: &item.target,
            payload: &item.payload,
            qos: 1,
            retain: false,
            reason: why,
        };
        dead.add(&letter, item.env.dead_max);
        if let Some(stats) = stats {
            stats.record_rejected(why);
        }
    }

    // ---------------------------------------------------------------------------------------------- the drain

    /// Drain until `stop`, with a pause after a failure that grows from `retry.0` to `retry.1`. The message in hand is
    /// finished first.
    pub async fn run(self: Arc<Self>, sender: Arc<dyn Sender>, retry: (Duration, Duration), stop: CancellationToken) {
        let mut pause = retry.0;
        while !stop.is_cancelled() {
            let rows = self.peek();
            if rows.is_empty() {
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = self.wake.notified() => {}
                    () = tokio::time::sleep(self.nap()) => {}
                }
                continue;
            }
            match self.send_batch(&sender, rows, &stop).await {
                Ok(()) => pause = retry.0,
                Err(why) => {
                    self.failed(why);
                    // a new message does not make the service come back sooner
                    tokio::select! {
                        () = stop.cancelled() => break,
                        () = tokio::time::sleep(pause) => {}
                    }
                    pause = (pause * 2).min(retry.1);
                }
            }
        }
    }

    /// The next messages, the oldest first.
    fn peek(&self) -> Vec<OutMsg> {
        if lock(&self.attached).is_none() {
            return Vec::new();
        }
        let mut outbox = lock(&self.outbox);
        if outbox.needs_attention() {
            outbox.maintain();
        }
        outbox.peek_drain(BATCH).unwrap_or_default()
    }

    /// How long to sleep with nothing to send; a wake-up ends it at once.
    fn nap(&self) -> Duration {
        if lock(&self.attached).is_none() {
            Duration::from_millis(100)
        } else if lock(&self.outbox).needs_attention() {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(30)
        }
    }

    /// Send `rows` in order and delete from the outbox what is dealt with. `Err`: why the rest of them wait.
    async fn send_batch(
        &self,
        sender: &Arc<dyn Sender>,
        rows: Vec<OutMsg>,
        stop: &CancellationToken,
    ) -> Result<(), String> {
        // what the sender accepted is safe once it has flushed; what became a dead letter or cannot be read is dealt with
        // whatever happens, and must not come round a second time
        let (mut sent, mut done) = (Vec::new(), Vec::new());
        let mut waits = Ok(());
        for row in rows {
            if stop.is_cancelled() {
                break;
            }
            let id = row.id;
            let Some(item) = Item::read(row, &self.instance) else {
                warn!(connection = %self.name, id, "stream.outbox_row_unreadable");
                done.push(id);
                continue;
            };
            let item = Arc::new(item);
            match self.send(sender, &item).await {
                Ok(()) => {
                    sent.push(id);
                    self.ok();
                }
                Err(SendError::Reject(why)) => {
                    self.dead_letter(&item, &why);
                    done.push(id);
                }
                Err(SendError::Declined(why)) => {
                    self.dead_letter(&item, &why);
                    done.push(id);
                    self.ok();
                }
                Err(SendError::Retry(why)) => {
                    waits = Err(why);
                    break;
                }
            }
        }
        let s = sender.clone();
        let flushed = tokio::task::spawn_blocking(move || s.flush()).await;
        match flushed.unwrap_or_else(|e| Err(format!("the sender failed: {e}"))) {
            Ok(()) => {
                self.delivered.fetch_add(sent.len() as u64, Ordering::Relaxed);
                done.append(&mut sent);
            }
            // a message that waits already has the reason: this is what follows from it
            Err(why) => waits = waits.and(Err(why)),
        }
        self.ack(&done);
        waits
    }

    async fn send(&self, sender: &Arc<dyn Sender>, item: &Arc<Item>) -> Result<(), SendError> {
        let sink = lock(&self.attached).as_ref().and_then(|a| a.sinks.get(&item.env.stream).cloned());
        let Some(sink) = sink else { return Err(item.orphaned()) };
        let (sender, item) = (sender.clone(), item.clone());
        tokio::task::spawn_blocking(move || sender.send(&item, &sink))
            .await
            .unwrap_or_else(|e| Err(SendError::Retry(format!("the sender failed: {e}"))))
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
}

#[cfg(test)]
mod tests {
    use opentag_testkit::wait::eventually;
    use serde_json::json;

    use super::*;
    use crate::streams::samples::Drain;

    fn drain() -> Drain {
        Drain::new("http", json!({"type": "http", "connection": "erp", "path": "p"}))
    }

    #[test]
    fn the_envelope_round_trips() {
        let e =
            Envelope { key: Some("k".into()), headers: vec![("X-A".into(), "b".into())], ..Item::sample("", b"").env };
        let row = encode(&e, b"{\"v\":1}\n\x00\xff");
        let (back, body) = decode(&row).unwrap();
        assert_eq!((back, body), (e, &b"{\"v\":1}\n\x00\xff"[..]));
        assert!(decode(b"abc").is_none() && decode(&[0, 0, 0, 9, 1]).is_none());
    }

    /// Rejects the payload `bad`, writes everything else, and fails its first flush.
    #[derive(Default)]
    struct FlushFails {
        flushes: Mutex<u32>,
        written: Mutex<Vec<String>>,
    }

    impl Sender for FlushFails {
        fn send(&self, item: &Item, _: &SinkSpec) -> Result<(), SendError> {
            if item.payload == b"bad" {
                return Err(SendError::Reject("no".into()));
            }
            lock(&self.written).push(String::from_utf8_lossy(&item.payload).into_owned());
            Ok(())
        }

        fn flush(&self) -> Result<(), String> {
            let mut n = lock(&self.flushes);
            *n += 1;
            if *n == 1 {
                return Err("disk".into());
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_failed_flush_writes_the_batch_again_but_dead_letters_a_rejected_row_once() {
        let d = drain();
        d.queue(&["a", "bad", "b"]);
        let sender = Arc::new(FlushFails::default());
        d.empty(sender.clone()).await;
        // the first pass wrote a and b, the flush failed, the second pass wrote them again: at least once
        assert_eq!(*lock(&sender.written), ["a", "b", "a", "b"]);
        assert_eq!(d.dead.count("s"), 1, "the rejected row is a dead letter once, not once per pass");
        assert_eq!(d.stats.rejected.load(Ordering::Relaxed), 1);
        assert_eq!(d.out.delivered(), 2, "a row counts when it is safe, not each time it is written");
    }

    #[tokio::test]
    async fn a_flush_that_panics_is_one_that_failed() {
        struct Panics(FlushFails);
        impl Sender for Panics {
            fn send(&self, item: &Item, sink: &SinkSpec) -> Result<(), SendError> {
                self.0.send(item, sink)
            }

            fn flush(&self) -> Result<(), String> {
                self.0.flush().unwrap();
                Ok(())
            }
        }
        let d = drain();
        d.queue(&["a"]);
        let sender = Arc::new(Panics(FlushFails::default()));
        d.empty(sender.clone()).await;
        assert_eq!(*lock(&sender.0.written), ["a", "a"], "it was not deleted before it was safe");
    }

    #[tokio::test]
    async fn the_reason_a_message_waits_is_not_covered_by_what_follows_from_it() {
        struct Down;
        impl Sender for Down {
            fn send(&self, _: &Item, _: &SinkSpec) -> Result<(), SendError> {
                Err(SendError::Retry("the table does not exist".into()))
            }

            fn flush(&self) -> Result<(), String> {
                Err("the connection was dropped".into())
            }
        }
        let d = drain();
        d.queue(&["a"]);
        let stop = CancellationToken::new();
        let task =
            tokio::spawn(d.out.clone().run(Arc::new(Down), (Duration::from_secs(60), Duration::MAX), stop.clone()));
        eventually("a failure", 10, || d.out.last_error().is_some()).await;
        assert_eq!(d.out.last_error().as_deref(), Some("the table does not exist"));
        stop.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_stop_ends_a_batch_after_the_message_in_hand_which_is_not_sent_again() {
        struct Stops(FlushFails, CancellationToken);
        impl Sender for Stops {
            fn send(&self, item: &Item, sink: &SinkSpec) -> Result<(), SendError> {
                self.1.cancel();
                self.0.send(item, sink)
            }
        }
        let d = drain();
        d.queue(&["a", "b", "c"]);
        let stop = CancellationToken::new();
        let sender = Arc::new(Stops(FlushFails::default(), stop.clone()));
        d.out.clone().run(sender.clone(), (Duration::ZERO, Duration::ZERO), stop).await;
        assert_eq!(*lock(&sender.0.written), ["a"]);
        assert_eq!((lock(&d.outbox).count(), d.out.delivered()), (2, 1));
    }

    #[tokio::test]
    async fn a_message_of_a_stream_that_is_gone_is_a_dead_letter_and_a_row_nobody_can_read_is_dropped() {
        let d = drain();
        let gone = Envelope { stream: "gone".into(), ..Item::sample("", b"").env };
        d.put(&gone, "x");
        lock(&d.outbox).put("p", b"not an envelope", 1, false).unwrap();
        d.queue(&["a"]);
        let sender = Arc::new(FlushFails { flushes: Mutex::new(1), ..Default::default() });
        d.empty(sender.clone()).await;
        assert_eq!(*lock(&sender.written), ["a"]);
        let letters = d.dead.list("gone", 5);
        assert!(letters[0]["reason"].as_str().unwrap().contains("not part of the project"), "{letters:?}");
        assert_eq!((d.dead.count("s"), d.out.delivered()), (0, 1));
    }
}
