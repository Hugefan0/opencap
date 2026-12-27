//! The live values: what goes over the WebSocket of [`routes::live`](crate::routes::live) once it is open.
//!
//! Protocol `opentag.v1`, JSON text frames:
//!
//! ```text
//! client  {"subscribe": {"devices": ["<channel>/<device>", ...],
//!                        "tags": [{"device": "<channel>/<device>", "tag": "<name>"}, ...]}}
//!         each subscribe replaces the one before; an empty one stops everything
//! server  {"type":"subscribed","devices","tags","conflate_ms"}      the ack, then for each device:
//!         {"type":"snapshot","device","version","changes":[{tag,value,quality,source_ts}]}
//!         {"type":"changes","device","version","changes":[...]}     only what changed
//!         {"type":"unavailable","device","detail"}                  not polled; stays subscribed
//!         {"type":"error","detail"}                                 a message it could not use
//! ```
//!
//! One [`LiveHub`] looks at the change counters every 50 ms: a device whose counter moved, and whose last message left at
//! least 250 ms ago, is compared once with the state last sent, and the batch is offered to everyone who subscribed. The
//! queue of a connection is bounded: one that falls behind loses it and gets fresh snapshots, not a backlog. Nothing here
//! waits on a PLC.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use indexmap::{IndexMap, IndexSet};
use serde_json::{json, Map, Value};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tracing::{debug, info};

use opentag_core::config::Stations;
use opentag_core::sync::lock;

use crate::view::EngineView;

/// The longest message of a client; a connection that sends a longer one ends.
pub(crate) const MAX_MESSAGE: usize = 1024 * 1024;
const MAX_SUBSCRIBE_ITEMS: usize = 100_000;
const NOT_POLLED: &str = "not polled: unknown device, its channel is disabled or not selected, \
                          or the change is not reloaded yet";
const SUBSCRIBE_HELP: &str =
    r#"{"subscribe": {"devices": ["<channel>/<device>"], "tags": [{"device": "...", "tag": "..."}]}}"#;

#[derive(Debug, Clone)]
pub struct LiveCfg {
    /// At most one message per device and connection in this time.
    pub conflate: Duration,
    /// How often the hub looks at the change counters.
    pub tick: Duration,
    pub max_queue_bytes: usize,
    pub max_connections: usize,
}

impl Default for LiveCfg {
    fn default() -> Self {
        Self {
            conflate: Duration::from_millis(250),
            tick: Duration::from_millis(50),
            max_queue_bytes: 4 * 1024 * 1024,
            max_connections: 256,
        }
    }
}

/// `{"tag": name, "value", "quality", "source_ts"}`.
fn change(name: &str, tv: &Value) -> Value {
    let mut m = Map::new();
    m.insert("tag".into(), name.into());
    if let Value::Object(o) = tv {
        m.extend(o.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    Value::Object(m)
}

fn encode(v: &Value) -> String {
    v.to_string()
}

// --- the subscribe message -------------------------------------------------------------------

/// What a client asks for, in its order.
#[derive(Debug, Default, PartialEq)]
struct Asked {
    /// All tags of these.
    devices: IndexSet<String>,
    /// These tags of others.
    tags: IndexMap<String, HashSet<String>>,
}

/// What a client gets of each device: these tags, or all of them.
type Subs = HashMap<String, Option<HashSet<String>>>;

/// A subscribe message, or the error text.
fn parse_subscribe(text: &str) -> Result<Asked, String> {
    let help = |what: String| format!("{what}; expected {SUBSCRIBE_HELP}");
    let v: Value = serde_json::from_str(text).map_err(|e| help(format!("message: {e}")))?;
    let sub = v.get("subscribe").and_then(Value::as_object).ok_or_else(|| help("subscribe: Field required".into()))?;
    let mut asked = Asked::default();
    for d in sub.get("devices").map_or(Ok(&Vec::new()), |d| {
        d.as_array().ok_or_else(|| help("subscribe.devices: Input should be a valid list".into()))
    })? {
        let d = d.as_str().ok_or_else(|| help("subscribe.devices: Input should be a valid string".into()))?;
        asked.devices.insert(d.to_string());
    }
    let mut items = asked.devices.len();
    for r in sub.get("tags").map_or(Ok(&Vec::new()), |t| {
        t.as_array().ok_or_else(|| help("subscribe.tags: Input should be a valid list".into()))
    })? {
        let device = r
            .get("device")
            .and_then(Value::as_str)
            .ok_or_else(|| help("subscribe.tags.device: Field required".into()))?;
        let tag =
            r.get("tag").and_then(Value::as_str).ok_or_else(|| help("subscribe.tags.tag: Field required".into()))?;
        items += 1;
        if !asked.devices.contains(device) {
            asked.tags.entry(device.to_string()).or_default().insert(tag.to_string());
        }
    }
    if items > MAX_SUBSCRIBE_ITEMS {
        return Err(format!("at most {MAX_SUBSCRIBE_ITEMS} devices and tags per subscribe"));
    }
    Ok(asked)
}

impl Asked {
    /// The ack: what the client gets from now on, the tags of a device sorted.
    fn ack(&self, conflate: Duration) -> Value {
        let mut tags: Vec<Value> = Vec::new();
        for (device, names) in &self.tags {
            let mut names: Vec<&String> = names.iter().collect();
            names.sort();
            tags.extend(names.into_iter().map(|name| json!({"device": device, "tag": name})));
        }
        json!({"type": "subscribed", "devices": self.devices, "tags": tags, "conflate_ms": conflate.as_millis() as u64})
    }

    fn subs(self) -> Subs {
        let whole = self.devices.into_iter().map(|device| (device, None));
        whole.chain(self.tags.into_iter().map(|(device, names)| (device, Some(names)))).collect()
    }
}

// --- hub -------------------------------------------------------------------------------------

struct Feed {
    clients: HashSet<u64>,
    seen: Option<u64>,
    version: u64,
    values: Map<String, Value>,
    polled: bool,
    last_sent: Option<Instant>,
}

impl Feed {
    fn new() -> Self {
        Self { clients: HashSet::new(), seen: None, version: 0, values: Map::new(), polled: false, last_sent: None }
    }

    fn snapshot_text(&self, device: &str, names: Option<&HashSet<String>>) -> String {
        let changes: Vec<Value> = self
            .values
            .iter()
            .filter(|(n, _)| names.is_none_or(|s| s.contains(*n)))
            .map(|(n, tv)| change(n, tv))
            .collect();
        let mut msg = json!({"type": "snapshot", "device": device, "version": self.version, "changes": changes});
        if let Some(names) = names {
            let mut missing: Vec<&String> = names.iter().filter(|n| !self.values.contains_key(*n)).collect();
            if !missing.is_empty() {
                missing.sort();
                msg["missing"] = json!(missing);
            }
        }
        encode(&msg)
    }
}

/// The devices whose next message is a snapshot, first come first served.
#[derive(Default)]
struct Pending {
    order: VecDeque<String>,
    names: HashSet<String>,
}

impl Pending {
    fn of(devices: impl Iterator<Item = String>) -> Self {
        let order: VecDeque<String> = devices.collect();
        Self { names: order.iter().cloned().collect(), order }
    }

    fn has(&self, device: &str) -> bool {
        self.names.contains(device)
    }

    fn add(&mut self, device: &str) {
        if self.names.insert(device.to_string()) {
            self.order.push_back(device.to_string());
        }
    }

    fn next(&mut self) -> Option<String> {
        let device = self.order.pop_front()?;
        self.names.remove(&device);
        Some(device)
    }
}

#[derive(Default)]
struct ClientState {
    /// Acks and errors, sent first.
    control: VecDeque<String>,
    pending: Pending,
    /// (device, encoded batch).
    queue: VecDeque<(String, String)>,
    queued_bytes: usize,
}

struct Client {
    id: u64,
    name: String,
    /// It gets the values of these stations only; `None`: of all.
    only: Option<&'static Stations>,
    subs: Mutex<Subs>,
    st: Mutex<ClientState>,
    wake: Notify,
}

impl Client {
    fn sees(&self, device: &str) -> bool {
        self.only.is_none_or(|only| only.show(device))
    }

    fn offer(&self, hub: &LiveHub, device: &str, text: String) {
        let subs = lock(&self.subs).len();
        let mut st = lock(&self.st);
        if st.pending.has(device) {
            return; // its snapshot is not sent yet and will hold this
        }
        if st.queued_bytes + text.len() > hub.cfg.max_queue_bytes || st.queue.len() >= 16 + 4 * subs {
            // fell behind: drop the backlog, send fresh snapshots instead
            st.queue.clear();
            st.queued_bytes = 0;
            st.pending = Pending::of(lock(&self.subs).keys().cloned());
            info!(who = %self.name, devices = subs, "live_client_resync");
        } else {
            st.queued_bytes += text.len();
            st.queue.push_back((device.to_string(), text));
        }
        drop(st);
        self.wake.notify_one();
    }

    /// The device's next message is a snapshot (or `unavailable`); older batches go.
    fn resync(&self, device: &str) {
        let mut st = lock(&self.st);
        st.queue.retain(|(d, _)| d != device);
        st.queued_bytes = st.queue.iter().map(|(_, t)| t.len()).sum();
        st.pending.add(device);
        drop(st);
        self.wake.notify_one();
    }

    fn restart(&self) {
        let devices = Pending::of(lock(&self.subs).keys().cloned());
        let mut st = lock(&self.st);
        st.queue.clear();
        st.queued_bytes = 0;
        st.pending = devices;
        drop(st);
        self.wake.notify_one();
    }

    fn say(&self, msg: &Value) {
        lock(&self.st).control.push_back(encode(msg));
        self.wake.notify_one();
    }

    /// The next frame to send, if any. Never holds the client's lock while asking the hub.
    fn next(&self, hub: &LiveHub) -> Option<String> {
        loop {
            let device = {
                let mut st = lock(&self.st);
                if let Some(t) = st.control.pop_front() {
                    return Some(t);
                }
                let Some(device) = st.pending.next() else {
                    let (_, batch) = st.queue.pop_front()?;
                    st.queued_bytes -= batch.len();
                    return Some(batch);
                };
                device
            };
            if let Some(text) = hub.message_for(self, &device) {
                return Some(text);
            }
        }
    }
}

struct Inner {
    clients: HashMap<u64, Arc<Client>>,
    feeds: HashMap<String, Feed>,
    ticker: Option<JoinHandle<()>>,
}

pub(crate) struct LiveHub {
    view: Arc<dyn EngineView>,
    cfg: LiveCfg,
    inner: Mutex<Inner>,
    next_id: AtomicU64,
    /// One for each connection that may be open.
    places: Arc<Semaphore>,
}

impl LiveHub {
    pub fn new(view: Arc<dyn EngineView>, cfg: LiveCfg) -> Arc<Self> {
        Arc::new(Self {
            view,
            places: Arc::new(Semaphore::new(cfg.max_connections)),
            cfg,
            inner: Mutex::new(Inner { clients: HashMap::new(), feeds: HashMap::new(), ticker: None }),
            next_id: AtomicU64::new(1),
        })
    }

    /// The place of one more connection, held as long as it is open; `None` when all are taken.
    pub fn place(&self) -> Option<OwnedSemaphorePermit> {
        self.places.clone().try_acquire_owned().ok()
    }

    pub fn max_connections(&self) -> usize {
        self.cfg.max_connections
    }

    fn attach(self: &Arc<Self>, name: &str, only: Option<&'static Stations>) -> Arc<Client> {
        let client = Arc::new(Client {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            name: name.to_string(),
            only,
            subs: Mutex::new(HashMap::new()),
            st: Mutex::new(ClientState::default()),
            wake: Notify::new(),
        });
        let mut inner = lock(&self.inner);
        inner.clients.insert(client.id, client.clone());
        if inner.ticker.is_none() {
            let hub = self.clone();
            inner.ticker = Some(tokio::spawn(async move { hub.run().await }));
        }
        client
    }

    fn detach(&self, client: &Client) {
        let mut inner = lock(&self.inner);
        inner.clients.remove(&client.id);
        Self::unsubscribe(&mut inner, client);
        if inner.clients.is_empty() {
            if let Some(t) = inner.ticker.take() {
                t.abort(); // the last one left: no tick until the next attach
            }
        }
    }

    fn unsubscribe(inner: &mut Inner, client: &Client) {
        let subs: Vec<String> = std::mem::take(&mut *lock(&client.subs)).into_keys().collect();
        for device in subs {
            if let Some(feed) = inner.feeds.get_mut(&device) {
                feed.clients.remove(&client.id);
                if feed.clients.is_empty() {
                    inner.feeds.remove(&device);
                }
            }
        }
    }

    /// Replace the client's subscription; it then gets a snapshot of each device.
    fn subscribe(&self, client: &Client, subs: Subs) {
        let mut inner = lock(&self.inner);
        Self::unsubscribe(&mut inner, client);
        // what a client may not see is never fed to it: it hears that there is no such device
        for device in subs.keys().filter(|device| client.sees(device)) {
            if !inner.feeds.contains_key(device) {
                let mut feed = Feed::new();
                self.load(device, &mut feed);
                inner.feeds.insert(device.clone(), feed);
            }
            if let Some(feed) = inner.feeds.get_mut(device) {
                feed.clients.insert(client.id);
            }
        }
        *lock(&client.subs) = subs;
        client.restart();
    }

    fn read(&self, device: &str) -> Option<(u64, Map<String, Value>)> {
        let version = self.view.live_version(device)?;
        match self.view.device_values(device)? {
            Value::Object(values) => Some((version, values)),
            _ => None,
        }
    }

    fn load(&self, device: &str, feed: &mut Feed) {
        match self.read(device) {
            None => {
                feed.polled = false;
                feed.seen = None;
                feed.values = Map::new();
            }
            Some((version, values)) => {
                feed.polled = true;
                feed.seen = Some(version);
                feed.version = version;
                feed.values = values;
            }
        }
    }

    async fn run(self: Arc<Self>) {
        loop {
            tokio::time::sleep(self.cfg.tick).await;
            self.tick(Instant::now());
        }
    }

    /// One look at the change counters of every subscribed device.
    fn tick(&self, now: Instant) {
        let mut inner = lock(&self.inner);
        let Inner { clients, feeds, .. } = &mut *inner;
        for (device, feed) in feeds.iter_mut() {
            let version = self.view.live_version(device);
            let Some(version) = version else {
                if feed.polled {
                    Self::gone(feed, device, clients);
                }
                continue;
            };
            if feed.polled && feed.seen == Some(version) {
                continue;
            }
            if feed.last_sent.is_some_and(|t| now.duration_since(t) < self.cfg.conflate) {
                continue; // conflation: the changes wait for the next slot
            }
            self.flush(device, feed, clients, now);
        }
    }

    fn gone(feed: &mut Feed, device: &str, clients: &HashMap<u64, Arc<Client>>) {
        feed.polled = false;
        feed.seen = None;
        feed.values = Map::new();
        for id in &feed.clients {
            if let Some(c) = clients.get(id) {
                c.resync(device);
            }
        }
    }

    fn flush(&self, device: &str, feed: &mut Feed, clients: &HashMap<u64, Arc<Client>>, now: Instant) {
        let Some((version, values)) = self.read(device) else {
            if feed.polled {
                Self::gone(feed, device, clients);
            }
            return;
        };
        feed.seen = Some(version);
        let same_tags = values.len() == feed.values.len() && values.keys().all(|k| feed.values.contains_key(k));
        if !feed.polled || !same_tags {
            // back after a gap, or the tag set changed (reload): everyone gets a snapshot
            feed.polled = true;
            feed.version = version;
            feed.values = values;
            feed.last_sent = Some(now);
            for id in &feed.clients {
                if let Some(c) = clients.get(id) {
                    c.resync(device);
                }
            }
            return;
        }
        let changed: Vec<String> =
            values.iter().filter(|(n, tv)| feed.values.get(*n) != Some(tv)).map(|(n, _)| n.clone()).collect();
        feed.values = values;
        feed.version = version;
        if changed.is_empty() {
            return;
        }
        feed.last_sent = Some(now);
        let batch = |names: &mut dyn Iterator<Item = &String>| -> String {
            let changes: Vec<Value> = names.map(|n| change(n, &feed.values[n])).collect();
            encode(&json!({"type": "changes", "device": device, "version": version, "changes": changes}))
        };
        let mut whole: Option<String> = None;
        for id in &feed.clients {
            let Some(client) = clients.get(id) else { continue };
            let wanted = lock(&client.subs).get(device).cloned();
            match wanted {
                Some(None) => {
                    let text = whole.get_or_insert_with(|| batch(&mut changed.iter())).clone();
                    client.offer(self, device, text);
                }
                Some(Some(names)) => {
                    let mut mine = changed.iter().filter(|n| names.contains(*n)).peekable();
                    if mine.peek().is_some() {
                        client.offer(self, device, batch(&mut mine));
                    }
                }
                None => {}
            }
        }
    }

    /// What a client waiting on `device` gets now: its snapshot, or `unavailable`.
    fn message_for(&self, client: &Client, device: &str) -> Option<String> {
        let names = lock(&client.subs).get(device).cloned()?;
        let unavailable = || Some(encode(&json!({"type": "unavailable", "device": device, "detail": NOT_POLLED})));
        if !client.sees(device) {
            return unavailable();
        }
        let inner = lock(&self.inner);
        let feed = inner.feeds.get(device)?;
        if !feed.polled {
            return unavailable();
        }
        Some(feed.snapshot_text(device, names.as_ref()))
    }
}

// --- one connection --------------------------------------------------------------------------

/// The page has to ask for the password: whoever opened the feed is signed in no more.
const SIGNED_OUT: u16 = 4401;
/// How long the last frame may take. A client that does not read is not waited for.
const GOODBYE: Duration = Duration::from_millis(500);

/// Serve one upgraded connection until the client closes it or `signed_out` comes, whatever is being sent then.
pub(crate) async fn serve(
    hub: Arc<LiveHub>,
    mut socket: WebSocket,
    who: String,
    only: Option<&'static Stations>,
    signed_out: impl Future<Output = ()>,
    _place: OwnedSemaphorePermit,
) {
    let client = hub.attach(&who, only);
    debug!(who = %who, "live_connected");
    let code = tokio::select! {
        () = talk(&hub, &client, &mut socket) => 1000,
        () = signed_out => SIGNED_OUT,
    };
    hub.detach(&client);
    let goodbye = async {
        let frame = CloseFrame { code, reason: "".into() };
        if socket.send(Message::Close(Some(frame))).await.is_ok() {
            // until the client has read it: a socket that is closed with something unread in it takes the frame back
            while let Some(Ok(_)) = socket.recv().await {}
        }
    };
    let _ = tokio::time::timeout(GOODBYE, goodbye).await;
}

/// Until the client closes the connection, or it breaks.
async fn talk(hub: &LiveHub, client: &Client, socket: &mut WebSocket) {
    loop {
        tokio::select! {
            // frames to send: acks, snapshots, batches
            () = client.wake.notified() => {
                while let Some(text) = client.next(hub) {
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        return;
                    }
                }
            }
            incoming = socket.recv() => {
                let Some(Ok(message)) = incoming else { return };
                match message {
                    Message::Close(_) => return,
                    Message::Text(text) => {
                        match parse_subscribe(&text) {
                            Ok(asked) => {
                                let ack = asked.ack(hub.cfg.conflate);
                                hub.subscribe(client, asked.subs());
                                client.say(&ack);
                            }
                            Err(e) => client.say(&json!({"type": "error", "detail": e})),
                        }
                    }
                    Message::Binary(_) => client.say(&json!({"type": "error", "detail": "send JSON text frames"})),
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subscribe_message_is_taken_in_its_order_and_once_each() {
        let tag = |device: &str, tag: &str| json!({"device": device, "tag": tag});
        let message = json!({"subscribe": {"devices": ["L/B", "L/A", "L/B"],
            "tags": [tag("L/D", "z"), tag("L/A", "x"), tag("L/C", "y"), tag("L/D", "a"), tag("L/D", "z")]}});
        let asked = parse_subscribe(&message.to_string()).unwrap();
        assert_eq!(
            asked.ack(Duration::from_millis(250)),
            json!({"type": "subscribed", "devices": ["L/B", "L/A"], "conflate_ms": 250,
                   "tags": [tag("L/D", "a"), tag("L/D", "z"), tag("L/C", "y")]}),
            "the tags of a device that is asked for as a whole are in it"
        );
        let subs = asked.subs();
        assert_eq!((subs.len(), &subs["L/A"], &subs["L/C"]), (4, &None, &Some(HashSet::from(["y".to_string()]))));
    }
}
