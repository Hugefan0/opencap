//! The push path of the channel worker (D-460): values a driver delivers between scans, with a fake driver that
//! subscribes and pushes on command (no sockets). Real time with short timings; every wait is on a condition.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;

use opencap_core::config::{Channel, DType, Device, Scale, Tag};
use opencap_core::driver::{
    Block, BlockRef, Driver, DriverError, DriverFactory, Plan, PushSink, PushUpdate, ReadResult, SubscribeRequest,
    Subscribed,
};
use opencap_core::health::State;
use opencap_core::metrics::METRICS;
use opencap_core::registry::{device_plan_json, plan_device, DevicePlan};
use opencap_core::store::{Change, ChangeReceiver, TagStore};
use opencap_core::value::{mono, now_utc, Quality, TagValue, Value};
use opencap_core::worker::{ChannelWorker, WorkerOptions};

#[derive(Debug)]
struct FakeBlock {
    key: String,
    tags: Vec<String>,
    subscribed: bool,
}

impl Block for FakeBlock {
    fn tags(&self) -> &[String] {
        &self.tags
    }
    fn describe(&self) -> String {
        format!("fake {} [{} tags]", self.key, self.tags.len())
    }
    fn wire_requests(&self) -> usize {
        usize::from(!self.subscribed)
    }
    fn subscribed(&self) -> bool {
        self.subscribed
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Default)]
struct Script {
    /// connect() fails
    down: bool,
    /// the connection reports itself closed (`connected()` is false) until the next connect
    link_closed: bool,
    /// tag -> reason: refused by subscribe
    refuse: BTreeMap<String, String>,
    /// what subscribe answers as `keepalive`
    keepalive: Option<Duration>,
    /// the feeder task calls `alive()` every 10 ms while this is set
    beat: bool,
    /// what subscribe answers as `service_in` (D-492)
    service_first: Option<Duration>,
    /// what service() answers: the next delay (`None`: nothing more is due)
    service_next: Option<Duration>,
    /// service() takes this long on the wire
    service_delay: Duration,
    /// service() fails with this, once
    service_error: Option<DriverError>,
    /// service() pushes this tag with a rising number, if set
    service_pushes: Option<String>,
    /// start (mono) of every service() call, and how many are running now
    service_calls: Vec<f64>,
    servicing: usize,
    /// pushed by subscribe for every accepted tag, as a device's initial notification
    initial: HashMap<String, Value>,
    read_delay: Duration,
    subscribe_delay: Duration,
    subscribe_error: Option<DriverError>,
    /// pushed through the sink by the next read() before it returns (several events of a point in one reply)
    events_in_read: Vec<PushUpdate>,
    /// `Driver::pushes()`
    pushes: bool,
    /// keep the trait's default `subscribe`
    default_subscribe: bool,
    // records
    connects_ok: usize,
    closes: usize,
    subscribes: Vec<Vec<(i64, Vec<String>)>>,
    reads: Vec<String>,
    reading: usize,
    /// the sink of the current connection, and every sink handed out before
    sink: Option<PushSink>,
    old_sinks: Vec<PushSink>,
    feeders_started: usize,
}

#[derive(Default)]
struct Probe {
    in_flight: AtomicUsize,
    max: AtomicUsize,
}

struct InFlight(Arc<Probe>);

impl Probe {
    fn enter(self: &Arc<Self>) -> InFlight {
        let n = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max.fetch_max(n, Ordering::SeqCst);
        InFlight(self.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

struct FakeDriver {
    script: Arc<Mutex<Script>>,
    probe: Arc<Probe>,
    connected: bool,
    feeder: Option<tokio::task::JoinHandle<()>>,
}

impl FakeDriver {
    fn stop_feeder(&mut self) {
        if let Some(f) = self.feeder.take() {
            f.abort();
        }
    }
}

impl Drop for FakeDriver {
    fn drop(&mut self) {
        self.stop_feeder();
    }
}

/// `s1.0` is a tag of the subscribed block `s1`, `p1.0` one of the polled block `p1`.
fn key_of(address: &str) -> &str {
    address.split('.').next().unwrap_or(address)
}

#[async_trait]
impl Driver for FakeDriver {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn plan(&self, tags: &[&Tag]) -> Plan {
        let mut groups: IndexMap<String, Vec<String>> = IndexMap::new();
        for t in tags {
            groups.entry(key_of(&t.address).to_string()).or_default().push(t.name.clone());
        }
        groups.sort_keys();
        let mut plan = Plan::default();
        for (key, mut names) in groups {
            names.sort();
            let subscribed = key.starts_with('s');
            plan.blocks.push(Arc::new(FakeBlock { key, tags: names, subscribed }) as BlockRef);
        }
        plan
    }

    fn connected(&self) -> bool {
        self.connected && !self.script.lock().unwrap().link_closed
    }

    fn reports_connection(&self) -> bool {
        true
    }

    fn pushes(&self) -> bool {
        self.script.lock().unwrap().pushes
    }

    async fn connect(&mut self) -> Result<(), DriverError> {
        let _wire = self.probe.enter();
        self.stop_feeder();
        let mut s = self.script.lock().unwrap();
        if s.down {
            self.connected = false;
            return Err(DriverError::ConnectionLost("refused".into()));
        }
        s.link_closed = false;
        s.connects_ok += 1;
        self.connected = true;
        Ok(())
    }

    async fn close(&mut self) {
        self.stop_feeder();
        if self.connected {
            self.script.lock().unwrap().closes += 1;
        }
        self.connected = false;
    }

    async fn subscribe(&mut self, request: &SubscribeRequest, sink: PushSink) -> Result<Subscribed, DriverError> {
        if self.script.lock().unwrap().default_subscribe {
            // what a driver that does not override the method answers
            struct Plain;
            #[async_trait]
            impl Driver for Plain {
                fn name(&self) -> &'static str {
                    "plain"
                }
                fn plan(&self, _tags: &[&Tag]) -> Plan {
                    Plan::default()
                }
                async fn read(&mut self, _block: &dyn Block) -> ReadResult {
                    Ok(HashMap::new())
                }
            }
            return Plain.subscribe(request, sink).await;
        }
        let _wire = self.probe.enter();
        let delay = self.script.lock().unwrap().subscribe_delay;
        tokio::time::sleep(delay).await;
        let mut s = self.script.lock().unwrap();
        s.subscribes.push(
            request
                .groups
                .iter()
                .map(|g| (g.rate_ms, g.blocks.iter().flat_map(|b| b.tags().to_vec()).collect()))
                .collect(),
        );
        if let Some(e) = s.subscribe_error.clone() {
            return Err(e);
        }
        let refused: BTreeMap<String, String> =
            request.tags().filter_map(|t| s.refuse.get(t).map(|why| (t.clone(), why.clone()))).collect();
        for tag in request.tags().filter(|t| !refused.contains_key(*t)) {
            if let Some(v) = s.initial.get(tag) {
                sink.push(tag.clone(), TagValue::new(Some(v.clone()), Quality::Good, None));
            }
        }
        if let Some(old) = s.sink.replace(sink.clone()) {
            s.old_sinks.push(old);
        }
        s.feeders_started += 1;
        let script = self.script.clone();
        self.feeder = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                if script.lock().unwrap().beat {
                    sink.alive();
                }
            }
        }));
        Ok(Subscribed { refused, keepalive: s.keepalive, service_in: s.service_first })
    }

    async fn service(&mut self) -> Result<Option<Duration>, DriverError> {
        let _wire = self.probe.enter();
        let delay = {
            let mut s = self.script.lock().unwrap();
            s.service_calls.push(mono());
            s.servicing += 1;
            s.service_delay
        };
        tokio::time::sleep(delay).await;
        let mut s = self.script.lock().unwrap();
        s.servicing -= 1;
        if let Some(e) = s.service_error.take() {
            return Err(e);
        }
        if let Some(tag) = s.service_pushes.clone() {
            let n = s.service_calls.len() as i64;
            s.sink.as_ref().expect("a sink").push(tag, TagValue::new(Some(Value::Int(n)), Quality::Good, None));
        }
        Ok(s.service_next)
    }

    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        let b = block.as_any().downcast_ref::<FakeBlock>().unwrap();
        if !self.connected() {
            return Err(DriverError::ConnectionLost("not connected".into()));
        }
        let _wire = self.probe.enter();
        let delay = {
            let mut s = self.script.lock().unwrap();
            s.reads.push(b.key.clone());
            s.reading += 1;
            s.read_delay
        };
        tokio::time::sleep(delay).await;
        let mut s = self.script.lock().unwrap();
        s.reading -= 1;
        let events = std::mem::take(&mut s.events_in_read);
        if !events.is_empty() {
            s.sink.as_ref().expect("a sink").push_all(events);
        }
        let n = s.reads.iter().filter(|k| **k == b.key).count() as i64;
        Ok(b.tags.iter().map(|t| (t.clone(), TagValue::good(Value::Int(n), now_utc()))).collect())
    }
}

struct Rig {
    scripts: HashMap<String, Arc<Mutex<Script>>>,
    probes: HashMap<String, Arc<Probe>>,
    store: Arc<TagStore>,
    factory: DriverFactory,
    channels: IndexMap<String, Vec<Device>>,
}

impl Rig {
    fn new(devices: Vec<Device>) -> Self {
        let scripts: HashMap<String, Arc<Mutex<Script>>> =
            devices.iter().map(|d| (d.id.clone(), Arc::new(Mutex::new(Script::default())))).collect();
        let probes: HashMap<String, Arc<Probe>> =
            devices.iter().map(|d| (d.channel.clone(), Arc::new(Probe::default()))).collect();
        let (s2, p2) = (scripts.clone(), probes.clone());
        let factory: DriverFactory = Arc::new(move |d: &Device| {
            Ok(Box::new(FakeDriver {
                script: s2[&d.id].clone(),
                probe: p2[&d.channel].clone(),
                connected: false,
                feeder: None,
            }) as Box<dyn Driver>)
        });
        let mut channels: IndexMap<String, Vec<Device>> = IndexMap::new();
        for d in devices {
            channels.entry(d.channel.clone()).or_default().push(d);
        }
        Self { scripts, probes, store: Arc::new(TagStore::new()), factory, channels }
    }

    fn script(&self, id: &str) -> std::sync::MutexGuard<'_, Script> {
        self.scripts[id].lock().unwrap()
    }

    /// The sink of the device's current connection: what the device "sends" goes through it.
    fn sink(&self, id: &str) -> PushSink {
        self.script(id).sink.clone().expect("the driver was asked to subscribe")
    }

    fn worker(&self, channel: &str, opts: WorkerOptions) -> Arc<ChannelWorker> {
        let devs = self.channels[channel].clone();
        let plans: IndexMap<String, Arc<DevicePlan>> =
            devs.iter().map(|d| (d.id.clone(), Arc::new(plan_device(d, &self.factory)))).collect();
        let ch = Channel { name: channel.to_string(), enabled: true, devices: devs };
        ChannelWorker::new(&ch, &plans, self.store.clone(), self.factory.clone(), opts)
    }

    fn get(&self, id: &str, tag: &str) -> TagValue {
        self.store.get(id, tag).unwrap()
    }
}

fn device(id: &str, tags: &[(&str, &str)]) -> Device {
    let (channel, name) = id.split_once('/').unwrap();
    let tags = tags.iter().map(|(n, a)| Tag::new(n, a, DType::Int32)).collect();
    let mut d = Device::new(id, channel, name, "fake", "192.0.2.1", 1, tags);
    d.scan_ms = 50;
    d.min_scan_ms = 1;
    d.timeout_ms = 200;
    d.retries = 0;
    d.demote_after = 1000; // these tests are about the link, not about demotion
    d.demote_for_ms = 300;
    d
}

fn opts() -> WorkerOptions {
    WorkerOptions {
        start_jitter: 0.0,
        backoff_base_s: 0.05,
        backoff_max_s: 0.2,
        stats_interval_s: 0.0,
        ..Default::default()
    }
}

async fn wait_for(what: &str, timeout_s: f64, mut pred: impl FnMut() -> bool) {
    let deadline = mono() + timeout_s;
    while !pred() {
        assert!(mono() < deadline, "timed out after {timeout_s}s waiting for {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// The device status once it says `ok`. The worker writes the status after it has written the tags, so a test that
/// waited for a tag and then reads the status at once can still see the status of the step before.
async fn status_when(
    w: &ChannelWorker,
    id: &str,
    what: &str,
    ok: impl Fn(&opencap_core::worker::DeviceStatus) -> bool,
) -> opencap_core::worker::DeviceStatus {
    wait_for(what, 5.0, || w.device_status(id).is_some_and(|s| ok(&s))).await;
    w.device_status(id).unwrap()
}

fn good_at(v: i64, ts: DateTime<Utc>) -> TagValue {
    TagValue::good(Value::Int(v), ts)
}

fn good(v: i64) -> TagValue {
    TagValue::new(Some(Value::Int(v)), Quality::Good, None)
}

/// Every change of `tag` the bus has carried so far, in order.
fn changes_of(rx: &mut ChangeReceiver, tag: &str, into: &mut Vec<TagValue>) {
    while let Ok(change) = rx.try_recv() {
        let Change::Batch(batch) = change else { panic!("the test fell behind the change bus") };
        into.extend(batch.iter().filter(|(name, _)| *name == tag).map(|(_, tv)| tv.clone()));
    }
}

/// Start a worker of channel `S` and wait until `id` has a subscription.
async fn started(rig: &Rig, id: &str, opts: WorkerOptions) -> Arc<ChannelWorker> {
    let w = rig.worker("S", opts);
    w.start();
    wait_for("the subscription", 5.0, || w.device_status(id).is_some_and(|s| s.push.is_some_and(|p| p.live))).await;
    w
}

#[tokio::test(flavor = "multi_thread")]
async fn every_pushed_value_reaches_the_bus_in_order_with_its_own_timestamp_and_scaled() {
    let mut d = device("S/Ord", &[("A", "s1.0"), ("B", "s1.1")]);
    d.scan_ms = 5000; // nothing of this arrives because a scan came round
    let scale: Scale =
        serde_json::from_value(serde_json::json!({"raw_lo": 0, "raw_hi": 100, "eng_lo": 1, "eng_hi": 51})).unwrap();
    d.tags[0].scale = Some(Box::new(scale));
    let rig = Rig::new(vec![d]);
    let w = started(&rig, "S/Ord", opts()).await;
    let mut rx = rig.store.subscribe("test");
    let before = METRICS.push_updates.with_label_values(&["S/Ord"]).get();

    let t0 = now_utc() - chrono::Duration::seconds(30);
    let at = |ms: i64| t0 + chrono::Duration::milliseconds(ms);
    let sink = rig.sink("S/Ord");
    // three changes of A well inside one scan period, and one of B
    assert!(sink.push("A", good_at(10, at(0))));
    assert_eq!(
        sink.push_all([
            PushUpdate { tag: "A".into(), value: good_at(20, at(7)) },
            PushUpdate { tag: "B".into(), value: good_at(5, at(8)) },
            PushUpdate { tag: "A".into(), value: good_at(30, at(9)) },
        ]),
        3
    );
    wait_for("the last value", 5.0, || rig.get("S/Ord", "A").value == Some(Value::Float(16.0))).await;
    let mut seen = Vec::new();
    changes_of(&mut rx, "A", &mut seen);
    let got: Vec<(Option<Value>, Option<DateTime<Utc>>)> =
        seen.iter().map(|tv| (tv.value.clone(), tv.source_ts)).collect();
    assert_eq!(
        got,
        vec![
            (Some(Value::Float(6.0)), Some(at(0))),
            (Some(Value::Float(11.0)), Some(at(7))),
            (Some(Value::Float(16.0)), Some(at(9))),
        ],
        "each change of A, scaled (x 0.5 + 1), with the time the device gave it"
    );
    assert!(seen.iter().all(|tv| tv.quality == Quality::Good && tv.server_ts.is_some()));
    assert_eq!(rig.get("S/Ord", "B").value, Some(Value::Int(5)), "B has no scaling");
    assert_eq!(METRICS.push_updates.with_label_values(&["S/Ord"]).get() - before, 4);
    assert!(rig.script("S/Ord").reads.is_empty(), "a subscribed block is not polled");
    let status =
        status_when(&w, "S/Ord", "the status after the pushes", |s| s.scanned_tags == 2 && s.state == State::Ok).await;
    let push = status.push.unwrap();
    assert_eq!((push.subscribed_tags, push.refused.len(), push.overflow), (2, 0, 0));
    assert_eq!(status.scanned_tags, 2, "delivered by subscription counts as acquired");
    assert_eq!(status.state, State::Ok, "a live subscription is a good cycle");
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn values_without_a_device_time_get_the_arrival_time_and_bad_values_keep_their_quality() {
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0")])]);
    let w = started(&rig, "S/D", opts()).await;
    let sink = rig.sink("S/D");
    let t0 = now_utc();
    sink.push("A", good(1));
    wait_for("the value", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(1))).await;
    let a = rig.get("S/D", "A");
    assert!(a.source_ts.unwrap() >= t0 && a.source_ts.unwrap() <= now_utc());
    // a bad value from the device keeps the last value, as a polled one does
    sink.push("A", TagValue::bad(Quality::BadConfig, None));
    wait_for("bad_config", 5.0, || rig.get("S/D", "A").quality == Quality::BadConfig).await;
    assert_eq!(rig.get("S/D", "A").value, Some(Value::Int(1)));
    // a good value without a value is a decode failure, and a tag the device does not have is ignored
    sink.push("A", TagValue::new(None, Quality::Good, None));
    sink.push("Nope", good(9));
    wait_for("bad_decode", 5.0, || rig.get("S/D", "A").quality == Quality::BadDecode).await;
    assert!(rig.store.get("S/D", "Nope").is_none());
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quiet_tag_of_a_live_subscription_is_not_stale_and_a_silent_subscription_is_made_again() {
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0")])]); // 50 ms rate: stale after 150 ms without a read
    {
        let mut s = rig.script("S/D");
        s.keepalive = Some(Duration::from_millis(200));
        s.beat = true;
    }
    let w = started(&rig, "S/D", opts()).await;
    let mut rx = rig.store.subscribe("test");
    // one value, changed an hour ago at its source, and then nothing but keep-alives
    let hour_ago = now_utc() - chrono::Duration::hours(1);
    rig.sink("S/D").push("A", good_at(7, hour_ago));
    wait_for("the value", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(7))).await;
    let mut seen = Vec::new();
    let until = mono() + 0.8; // more than five times the stale limit
    while mono() < until {
        changes_of(&mut rx, "A", &mut seen);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(seen.iter().all(|tv| tv.quality == Quality::Good), "went stale although the subscription lives: {seen:?}");
    let a = rig.get("S/D", "A");
    assert_eq!((a.quality, a.source_ts), (Quality::Good, Some(hour_ago)), "and its time is still the device's");
    assert_eq!(rig.script("S/D").subscribes.len(), 1);

    // the keep-alives stop: after 200 ms of silence the worker gives the subscription up and makes a new one
    rig.script("S/D").beat = false;
    wait_for("a second subscription", 5.0, || rig.script("S/D").subscribes.len() >= 2).await;
    assert!(rig.script("S/D").closes >= 1, "the silent connection was closed");
    assert!(!rig.script("S/D").old_sinks[0].is_open(), "and its sink with it");
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_subscription_that_cannot_be_made_again_goes_stale_then_bad_comm() {
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0")])]);
    {
        let mut s = rig.script("S/D");
        s.keepalive = Some(Duration::from_millis(100));
        s.beat = true;
        s.initial.insert("A".into(), Value::Int(3));
    }
    let w = started(&rig, "S/D", opts()).await;
    wait_for("the initial value", 5.0, || rig.get("S/D", "A").quality == Quality::Good).await;
    {
        let mut s = rig.script("S/D");
        s.beat = false;
        s.down = true;
    }
    wait_for("bad_comm", 5.0, || rig.get("S/D", "A").quality == Quality::BadComm).await;
    assert_eq!(rig.get("S/D", "A").value, Some(Value::Int(3)), "the last value is kept");
    // the status is written after the tags are marked: wait for it rather than read it at once
    wait_for("the status to say why", 5.0, || {
        let status = w.device_status("S/D").unwrap();
        !status.push.is_some_and(|p| p.live) && status.last_error.is_some_and(|e| e.contains("connect failed"))
    })
    .await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_link_makes_subscribed_tags_bad_comm_and_a_returning_one_subscribes_again_by_itself() {
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0"), ("B", "s1.1")])]);
    rig.script("S/D").initial = HashMap::from([("A".to_string(), Value::Int(1)), ("B".to_string(), Value::Int(2))]);
    let w = started(&rig, "S/D", opts()).await;
    wait_for("the initial values", 5.0, || rig.get("S/D", "B").value == Some(Value::Int(2))).await;
    assert_eq!(rig.get("S/D", "A").quality, Quality::Good);
    let first = rig.sink("S/D");

    // the connection closes and the device does not come back
    {
        let mut s = rig.script("S/D");
        s.down = true;
        s.link_closed = true;
    }
    wait_for("bad_comm", 5.0, || rig.get("S/D", "A").quality == Quality::BadComm).await;
    assert_eq!(rig.get("S/D", "B").quality, Quality::BadComm);
    assert_eq!(rig.get("S/D", "A").value, Some(Value::Int(1)), "the last value is kept");
    let status = status_when(&w, "S/D", "the status of the lost link", |s| {
        s.state != State::Ok && s.push.as_ref().is_some_and(|p| !p.live && p.subscribed_tags == 0)
    })
    .await;
    assert_ne!(status.state, State::Ok);
    assert!(!status.push.as_ref().unwrap().live && status.push.unwrap().subscribed_tags == 0);
    // what the abandoned session still sends is not taken: the tags stay bad_comm
    assert!(!first.is_open());
    assert!(!first.push("A", good(99)));

    // the device returns: nobody has to do anything
    {
        let mut s = rig.script("S/D");
        s.initial.insert("A".into(), Value::Int(5));
        s.down = false;
    }
    wait_for("good again", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(5))).await;
    assert_eq!(rig.get("S/D", "A").quality, Quality::Good);
    wait_for("B good again", 5.0, || rig.get("S/D", "B").quality == Quality::Good).await;
    assert_eq!(rig.script("S/D").subscribes.len(), 2, "subscribed once per connection");
    wait_for("state ok", 5.0, || w.device_status("S/D").unwrap().state == State::Ok).await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_the_driver_reports_lost_is_made_again_long_before_the_next_scan() {
    let mut d = device("S/D", &[("A", "s1.0")]);
    d.scan_ms = 20_000;
    let rig = Rig::new(vec![d]);
    let w = started(&rig, "S/D", opts()).await;
    let t0 = mono();
    rig.sink("S/D").lost("the server deleted the subscription");
    wait_for("a second subscription", 5.0, || rig.script("S/D").subscribes.len() == 2).await;
    assert!(mono() - t0 < 5.0, "it did not wait for the 20 s scan");
    wait_for("live again", 5.0, || w.device_status("S/D").unwrap().push.unwrap().live).await;
    assert_eq!(rig.script("S/D").connects_ok, 2, "on a new connection");
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_queue_drops_older_values_of_a_tag_counts_them_and_ends_at_the_newest() {
    let rig = Rig::new(vec![device("S/Full", &[("A", "s1.0"), ("B", "s1.1")])]);
    let w = started(&rig, "S/Full", WorkerOptions { push_queue: Some(4), ..opts() }).await;
    let mut rx = rig.store.subscribe("test");
    let before = METRICS.push_overflow.with_label_values(&["S/Full"]).get();
    // 100 values of A in one burst (one lock: the pump cannot take any in between), then one of B
    let burst: Vec<PushUpdate> = (1..=100)
        .map(|i| PushUpdate { tag: "A".into(), value: good(i) })
        .chain([PushUpdate { tag: "B".into(), value: good(7) }])
        .collect();
    assert_eq!(rig.sink("S/Full").push_all(burst), 101, "every value is taken; older ones make room");
    wait_for("the newest A", 5.0, || rig.get("S/Full", "A").value == Some(Value::Int(100))).await;
    wait_for("B", 5.0, || rig.get("S/Full", "B").value == Some(Value::Int(7))).await;
    let mut seen = Vec::new();
    changes_of(&mut rx, "A", &mut seen);
    let values: Vec<Option<Value>> = seen.iter().map(|tv| tv.value.clone()).collect();
    assert_eq!(
        values,
        [1, 2, 3, 4, 100].map(|i| Some(Value::Int(i))).to_vec(),
        "the queue's four in order, then the newest; 5..=99 were dropped"
    );
    wait_for("the counter", 5.0, || METRICS.push_overflow.with_label_values(&["S/Full"]).get() - before == 95).await;
    let push = w.device_status("S/Full").unwrap().push.unwrap();
    assert_eq!((push.queue_capacity, push.queued), (4, 0));
    assert!(push.overflow >= 95);
    assert!(opencap_core::metrics::render().contains("push_overflow_total{device=\"S/Full\"}"));
    // and the queue works on afterwards
    rig.sink("S/Full").push("A", good(101));
    wait_for("the next value", 5.0, || rig.get("S/Full", "A").value == Some(Value::Int(101))).await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_during_a_scan_does_not_wait_for_it_and_the_scan_goes_on() {
    // P is polled with a slow read (300 ms a block); A is subscribed
    let mut d = device("S/D", &[("A", "s1.0"), ("P", "p1.0")]);
    d.timeout_ms = 2000;
    let rig = Rig::new(vec![d]);
    rig.script("S/D").read_delay = Duration::from_millis(300);
    let w = started(&rig, "S/D", opts()).await;
    for round in 1..=3 {
        wait_for("a read on the wire", 5.0, || rig.script("S/D").reading == 1).await;
        let reads_before = rig.script("S/D").reads.len();
        rig.sink("S/D").push("A", good(round));
        wait_for("the pushed value", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(round))).await;
        let s = rig.script("S/D");
        assert_eq!(
            (s.reading, s.reads.len()),
            (1, reads_before),
            "round {round}: the value was in the store while the same read was still on the wire"
        );
    }
    // the scan was not starved either: P keeps being read
    let n = rig.script("S/D").reads.len();
    wait_for("more reads", 5.0, || rig.script("S/D").reads.len() >= n + 2).await;
    assert_eq!(rig.get("S/D", "P").quality, Quality::Good);
    assert_eq!(rig.script("S/D").reads.iter().filter(|k| *k == "s1").count(), 0, "the subscribed block is never read");
    assert_eq!(rig.probes["S"].max.load(Ordering::SeqCst), 1, "one request of the engine on the wire at a time");
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn events_a_driver_pushes_during_a_read_come_before_the_value_of_that_read() {
    // a driver without subscribed blocks that says `pushes()`: several events of a point arrive in one reply
    let rig = Rig::new(vec![device("S/D", &[("P", "p1.0")])]);
    rig.script("S/D").pushes = true;
    let mut rx = rig.store.subscribe("test");
    let w = rig.worker("S", opts());
    w.start();
    wait_for("a sink and a first read", 5.0, || {
        rig.script("S/D").sink.is_some() && rig.get("S/D", "P").quality == Quality::Good
    })
    .await;
    assert_eq!(rig.script("S/D").subscribes[0], vec![], "nothing to subscribe to: the request is empty");
    let t0 = now_utc() - chrono::Duration::seconds(10);
    rig.script("S/D").events_in_read = vec![
        PushUpdate { tag: "P".into(), value: good_at(-1, t0) },
        PushUpdate { tag: "P".into(), value: good_at(-2, t0 + chrono::Duration::milliseconds(3)) },
    ];
    let mut seen = Vec::new();
    wait_for("both events and the read after them", 5.0, || {
        changes_of(&mut rx, "P", &mut seen);
        let at = seen.iter().position(|tv| tv.value == Some(Value::Int(-2)));
        at.is_some_and(|i| seen.len() > i + 1)
    })
    .await;
    let i = seen.iter().position(|tv| tv.value == Some(Value::Int(-1))).expect("the first event");
    assert_eq!(seen[i + 1].value, Some(Value::Int(-2)), "the events in order");
    assert_eq!(seen[i].source_ts, Some(t0), "with their own times");
    let after = &seen[i + 2];
    assert!(matches!(after.value, Some(Value::Int(n)) if n > 0), "then the value the read returned: {after:?}");
    // P is still polled, and still goes bad_comm with the link
    assert_eq!(w.device_status("S/D").unwrap().push.unwrap().subscribed_tags, 0);
    {
        let mut s = rig.script("S/D");
        s.down = true;
        s.link_closed = true;
    }
    wait_for("bad_comm", 5.0, || rig.get("S/D", "P").quality == Quality::BadComm).await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tags_the_device_refuses_are_polled_and_reported() {
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0"), ("B", "s1.1"), ("C", "s1.2")])]);
    {
        let mut s = rig.script("S/D");
        s.refuse.insert("B".into(), "BadMonitoredItemFilterUnsupported".into());
        s.initial.insert("A".into(), Value::Int(11));
    }
    let w = started(&rig, "S/D", opts()).await;
    wait_for("B polled", 5.0, || rig.get("S/D", "B").quality == Quality::Good).await;
    wait_for("A pushed", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(11))).await;
    let status = status_when(&w, "S/D", "the status after the first scan", |s| s.scanned_tags == 3).await;
    let push = status.push.unwrap();
    assert_eq!(push.subscribed_tags, 2);
    assert_eq!(push.refused, BTreeMap::from([("B".to_string(), "BadMonitoredItemFilterUnsupported".to_string())]));
    assert_eq!(status.scanned_tags, 3);
    // B keeps being read at the scan rate; C, subscribed and silent, waits for its first value
    let n = rig.script("S/D").reads.len();
    wait_for("B read again", 5.0, || rig.script("S/D").reads.len() >= n + 2).await;
    assert_eq!(rig.get("S/D", "C").quality, Quality::Stale, "never reported: waiting for initial data");
    // after a reconnect the refusal is found again and B is still polled
    rig.script("S/D").link_closed = true;
    wait_for("a second subscription", 5.0, || rig.script("S/D").subscribes.len() == 2).await;
    let n = rig.script("S/D").reads.len();
    wait_for("B read on the new connection", 5.0, || rig.script("S/D").reads.len() >= n + 2).await;
    assert_eq!(rig.get("S/D", "B").quality, Quality::Good);
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_driver_that_marks_blocks_subscribed_but_has_no_subscribe_is_polled() {
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0")])]);
    rig.script("S/D").default_subscribe = true;
    let w = started(&rig, "S/D", opts()).await;
    wait_for("A polled", 5.0, || rig.get("S/D", "A").quality == Quality::Good).await;
    let status = status_when(&w, "S/D", "the refusal in the status", |s| {
        s.push.as_ref().is_some_and(|p| p.refused.contains_key("A"))
    })
    .await;
    let push = status.push.unwrap();
    assert_eq!(push.subscribed_tags, 0);
    assert_eq!(push.refused["A"], "the driver has no subscriptions");
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_subscribe_is_a_failed_connect_and_is_tried_again() {
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0")])]);
    rig.script("S/D").subscribe_error = Some(DriverError::Comm("no reply to CreateSubscription".into()));
    let w = rig.worker("S", opts());
    w.start();
    wait_for("two attempts", 5.0, || rig.script("S/D").subscribes.len() >= 2).await;
    let status = status_when(&w, "S/D", "the failed subscribe in the status", |s| {
        s.last_error.as_deref().is_some_and(|e| e.contains("subscribe failed"))
    })
    .await;
    assert!(status.last_error.as_deref().unwrap().contains("subscribe failed"), "{:?}", status.last_error);
    assert!(!status.connected);
    assert_eq!(rig.get("S/D", "A").quality, Quality::BadComm);
    assert!(rig.script("S/D").closes >= 1, "the connection was closed after the failed subscribe");
    rig.script("S/D").subscribe_error = None;
    wait_for("the subscription", 5.0, || w.device_status("S/D").unwrap().push.unwrap().live).await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn subscribing_holds_the_wire_like_any_request_of_the_engine() {
    // two devices on one channel: while one subscribes (100 ms), the other's reads wait
    let a = device("S/A", &[("A", "s1.0")]);
    let b = device("S/B", &[("P", "p1.0")]);
    let rig = Rig::new(vec![a, b]);
    rig.script("S/A").subscribe_delay = Duration::from_millis(100);
    rig.script("S/B").read_delay = Duration::from_millis(5);
    let w = rig.worker("S", opts());
    w.start();
    wait_for("the subscription", 5.0, || w.device_status("S/A").unwrap().push.unwrap().live).await;
    wait_for("reads of the other device", 5.0, || rig.script("S/B").reads.len() >= 5).await;
    // pushes while the other device is being read take no wire
    for i in 0..20 {
        rig.sink("S/A").push("A", good(i));
    }
    wait_for("the pushed values", 5.0, || rig.get("S/A", "A").value == Some(Value::Int(19))).await;
    assert_eq!(rig.probes["S"].max.load(Ordering::SeqCst), 1, "connect, subscribe and read never overlapped");
    assert_eq!(w.in_flight().1, 1);
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn read_once_without_a_poll_loop_reads_the_subscribed_blocks() {
    // the CLI's `read`: no start(), so nobody would take pushed values
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0"), ("P", "p1.0")])]);
    let w = rig.worker("S", opts());
    let snap = w.read_once("S/D").await.unwrap();
    assert_eq!((snap["A"].quality, snap["P"].quality), (Quality::Good, Quality::Good));
    assert!(rig.script("S/D").subscribes.is_empty(), "no subscription without a poll loop");
    assert_eq!(rig.script("S/D").reads, vec!["p1".to_string(), "s1".to_string()]);
    w.stop().await;

    // with a poll loop and a live subscription, read_once reads the polled block only and returns what was pushed
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0"), ("P", "p1.0")])]);
    let w = started(&rig, "S/D", opts()).await;
    rig.sink("S/D").push("A", good(42));
    let snap = w.read_once("S/D").await.unwrap();
    assert_eq!(snap["A"].value, Some(Value::Int(42)), "a value pushed before the call is in its snapshot");
    assert_eq!(rig.script("S/D").reads.iter().filter(|k| *k == "s1").count(), 0);
    w.stop().await;
}

/// Tasks alive on this runtime. The test runtime has one test's tasks only.
fn alive_tasks() -> usize {
    tokio::runtime::Handle::current().metrics().num_alive_tasks()
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_with_a_live_subscription_leaves_no_task_and_closes_the_sink() {
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0"), ("P", "p1.0")])]);
    {
        let mut s = rig.script("S/D");
        s.keepalive = Some(Duration::from_millis(500));
        s.beat = true;
    }
    let baseline = alive_tasks();
    let w = started(&rig, "S/D", opts()).await;
    assert!(alive_tasks() > baseline, "poll loop, pump, housekeeping and the driver's feeder run");
    let sink = rig.sink("S/D");
    sink.push("A", good(1));
    wait_for("the value", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(1))).await;
    w.stop().await;
    assert!(!sink.is_open(), "the sink is closed with the worker");
    assert!(!sink.push("A", good(2)));
    wait_for("every task to end", 5.0, || alive_tasks() == baseline).await;
    assert_eq!(rig.get("S/D", "A").value, Some(Value::Int(1)), "nothing is written after stop");
    assert_eq!(rig.script("S/D").closes, 1);
    // the worker, its runners and the driver hold nothing else alive: the sink is the last handle on the queue
    drop(w);
    assert!(!sink.is_open());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_replaces_the_worker_and_only_the_new_subscription_writes() {
    let rig = Rig::new(vec![device("S/D", &[("A", "s1.0")])]);
    rig.script("S/D").initial.insert("A".into(), Value::Int(1));
    let baseline = alive_tasks();
    let old = started(&rig, "S/D", opts()).await;
    wait_for("the first value", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(1))).await;
    let old_sink = rig.sink("S/D");

    // a reload as the engine does it: the new worker registers the device again and starts, the old one is
    // stopped in the background (both run for a moment)
    rig.script("S/D").initial.insert("A".into(), Value::Int(2));
    let new = rig.worker("S", opts());
    new.start();
    let stopping = tokio::spawn(async move { old.stop().await });
    wait_for("the new subscription's value", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(2))).await;
    stopping.await.unwrap();
    wait_for("the new subscription", 5.0, || new.device_status("S/D").unwrap().push.unwrap().live).await;
    assert!(!old_sink.is_open());
    assert!(!old_sink.push("A", good(99)), "the old worker's sink takes nothing");
    let sink = rig.sink("S/D");
    assert!(sink.push("A", good(3)));
    wait_for("the new sink writes", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(3))).await;
    assert_eq!(rig.script("S/D").feeders_started, 2);
    new.stop().await;
    wait_for("every task to end", 5.0, || alive_tasks() == baseline).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_plan_says_what_is_subscribed_without_a_connection() {
    let mut d = device("S/D", &[("A", "s1.0"), ("B", "s1.1"), ("P", "p1.0")]);
    d.tags[1].scan_ms = Some(1000);
    let rig = Rig::new(vec![d.clone()]);
    let dp = plan_device(&d, &rig.factory);
    assert_eq!((dp.subscribed_tags(), dp.uses_push(), dp.wire_requests()), (2, true, 1));
    let j = device_plan_json(&dp, 10.0);
    assert_eq!(j["subscribed_tags"], 2);
    assert_eq!(j["groups"][0]["subscribed_tags"], 1);
    let deliveries: Vec<(&str, &str)> = j["block_plan"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["describe"].as_str().unwrap(), b["delivery"].as_str().unwrap()))
        .collect();
    assert_eq!(
        deliveries,
        vec![("fake p1 [1 tags]", "polled"), ("fake s1 [1 tags]", "subscribed"), ("fake s1 [1 tags]", "subscribed")]
    );
    assert_eq!(rig.script("S/D").connects_ok, 0, "planning opens nothing");
    // the subscribe request carries each group's rate
    let w = started(&rig, "S/D", opts()).await;
    assert_eq!(
        rig.script("S/D").subscribes[0],
        vec![(50, vec!["A".to_string()]), (1000, vec!["B".to_string()])],
        "one group per scan rate, fastest first"
    );
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_is_only_polled_has_no_push_status_and_no_push_series() {
    let rig = Rig::new(vec![device("S/Polled", &[("P", "p1.0")])]);
    let baseline = alive_tasks();
    let w = rig.worker("S", opts());
    w.start();
    wait_for("a read", 5.0, || rig.get("S/Polled", "P").quality == Quality::Good).await;
    assert_eq!(w.device_status("S/Polled").unwrap().push, None);
    assert!(rig.script("S/Polled").subscribes.is_empty(), "subscribe is never called");
    assert_eq!(alive_tasks() - baseline, 2, "the poll loop and the housekeeping, no pump");
    assert!(!opencap_core::metrics::render().contains("push_updates_total{device=\"S/Polled\"}"));
    w.stop().await;
}

// --- periodic wire work of a subscription: `Driver::service` (D-492) ---------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn service_runs_at_the_time_the_driver_asked_for_and_again_when_it_says_so() {
    let mut d = device("S/D", &[("A", "s1.0")]);
    d.scan_ms = 20_000; // no scan interferes
    let rig = Rig::new(vec![d]);
    {
        let mut s = rig.script("S/D");
        s.service_first = Some(Duration::from_millis(100));
        s.service_next = Some(Duration::from_millis(60));
        s.service_pushes = Some("A".into());
    }
    let w = rig.worker("S", opts());
    let t0 = mono();
    w.start();
    wait_for("four service calls", 5.0, || rig.script("S/D").service_calls.len() >= 4).await;
    let calls = rig.script("S/D").service_calls.clone();
    assert!(calls[0] - t0 >= 0.09, "not before the time the driver gave: {}", calls[0] - t0);
    for pair in calls.windows(2) {
        assert!(pair[1] - pair[0] >= 0.05, "the driver's delay between two calls is kept: {calls:?}");
    }
    // what a service call pushes reaches the store like any pushed value
    wait_for("the pushed value", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(4))).await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_driver_that_asks_for_no_service_is_never_called_and_one_that_says_none_is_called_once() {
    let mut d = device("S/D", &[("A", "s1.0"), ("P", "p1.0")]);
    d.scan_ms = 20;
    let rig = Rig::new(vec![d]);
    let w = started(&rig, "S/D", opts()).await;
    wait_for("some scans", 5.0, || rig.script("S/D").reads.len() >= 5).await;
    assert!(rig.script("S/D").service_calls.is_empty());
    w.stop().await;

    let mut d = device("S/E", &[("A", "s1.0")]);
    d.scan_ms = 20;
    let rig = Rig::new(vec![d]);
    {
        let mut s = rig.script("S/E");
        s.service_first = Some(Duration::from_millis(20));
        s.service_next = None;
    }
    let w = started(&rig, "S/E", opts()).await;
    wait_for("the one call", 5.0, || rig.script("S/E").service_calls.len() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.script("S/E").service_calls.len(), 1, "nothing more is due");
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn service_and_scans_of_two_devices_never_overlap_on_the_wire() {
    let mut a = device("S/A", &[("A", "s1.0"), ("P", "p1.0")]);
    let mut b = device("S/B", &[("P", "p1.0")]);
    a.scan_ms = 30;
    b.scan_ms = 30;
    let rig = Rig::new(vec![a, b]);
    {
        let mut s = rig.script("S/A");
        s.service_first = Some(Duration::from_millis(10));
        s.service_next = Some(Duration::from_millis(10));
        s.service_delay = Duration::from_millis(15);
        s.read_delay = Duration::from_millis(15);
    }
    rig.script("S/B").read_delay = Duration::from_millis(15);
    let w = rig.worker("S", opts());
    w.start();
    wait_for("both kinds of traffic", 10.0, || {
        rig.script("S/A").service_calls.len() >= 8
            && rig.script("S/A").reads.len() >= 8
            && rig.script("S/B").reads.len() >= 8
    })
    .await;
    assert_eq!(rig.probes["S"].max.load(Ordering::SeqCst), 1, "service, scans and subscribe: one request on the wire");
    assert_eq!(w.in_flight().1, 1);
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_that_is_always_due_does_not_starve_the_scans_and_scans_do_not_starve_it() {
    let mut d = device("S/D", &[("P", "p1.0"), ("A", "s1.0")]);
    d.scan_ms = 10;
    let rig = Rig::new(vec![d]);
    {
        let mut s = rig.script("S/D");
        s.service_first = Some(Duration::from_millis(1));
        s.service_next = Some(Duration::from_millis(1)); // raised to the 10 ms minimum
        s.service_delay = Duration::from_millis(20);
    }
    let w = rig.worker("S", opts());
    w.start();
    wait_for("both", 10.0, || rig.script("S/D").service_calls.len() >= 6 && rig.script("S/D").reads.len() >= 6).await;
    let (scans, calls) = {
        let s = rig.script("S/D");
        (s.reads.len(), s.service_calls.len())
    };
    assert!(
        scans * 2 >= calls && calls * 2 >= scans,
        "neither starves the other: {scans} scans, {calls} service calls"
    );
    assert_eq!(rig.probes["S"].max.load(Ordering::SeqCst), 1);
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_service_is_a_lost_subscription_and_the_device_comes_back() {
    let mut d = device("S/D", &[("A", "s1.0")]);
    d.scan_ms = 20_000;
    let rig = Rig::new(vec![d]);
    {
        let mut s = rig.script("S/D");
        s.service_first = Some(Duration::from_millis(50));
        s.service_next = Some(Duration::from_millis(50));
        s.service_error = Some(DriverError::Comm("the device did not answer a renewal".into()));
        s.initial.insert("A".into(), Value::Int(7));
    }
    let w = rig.worker("S", opts());
    w.start();
    // the failing call closes the connection and subscribes again, long before the 20 s scan
    wait_for("a second subscription", 5.0, || rig.script("S/D").subscribes.len() == 2).await;
    assert_eq!(rig.script("S/D").connects_ok, 2, "on a new connection");
    wait_for("live again", 5.0, || w.device_status("S/D").unwrap().push.is_some_and(|p| p.live)).await;
    wait_for("service on the new connection", 5.0, || rig.script("S/D").service_calls.len() >= 3).await;
    assert_eq!(rig.get("S/D", "A").value, Some(Value::Int(7)));
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_that_fails_with_the_device_gone_makes_the_tags_bad_comm_and_they_return() {
    let mut d = device("S/D", &[("A", "s1.0")]);
    d.scan_ms = 100;
    let rig = Rig::new(vec![d]);
    {
        let mut s = rig.script("S/D");
        s.service_first = Some(Duration::from_millis(50));
        s.service_next = Some(Duration::from_millis(100));
        s.initial.insert("A".into(), Value::Int(7));
    }
    let w = started(&rig, "S/D", opts()).await;
    wait_for("the value", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(7))).await;
    {
        let mut s = rig.script("S/D");
        s.down = true;
        s.service_error = Some(DriverError::Comm("no reply to a renewal".into()));
    }
    wait_for("bad_comm", 10.0, || rig.get("S/D", "A").quality == Quality::BadComm).await;
    rig.script("S/D").down = false;
    wait_for("the value is back", 10.0, || rig.get("S/D", "A").quality == Quality::Good).await;
    assert_eq!(rig.get("S/D", "A").value, Some(Value::Int(7)));
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn service_stops_with_the_subscription_and_with_the_device() {
    let mut d = device("S/D", &[("A", "s1.0")]);
    d.scan_ms = 200; // a reconnect after a failed attempt waits for the scan period
    let rig = Rig::new(vec![d]);
    {
        let mut s = rig.script("S/D");
        s.service_first = Some(Duration::from_millis(20));
        s.service_next = Some(Duration::from_millis(20));
    }
    let baseline = alive_tasks();
    let w = started(&rig, "S/D", opts()).await;
    wait_for("service", 5.0, || rig.script("S/D").service_calls.len() >= 3).await;
    // the subscription is lost and cannot be made again: no service call while there is none
    rig.script("S/D").down = true;
    rig.sink("S/D").lost("gone");
    wait_for("the subscription to end", 5.0, || !w.device_status("S/D").unwrap().push.unwrap().live).await;
    let n = rig.script("S/D").service_calls.len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.script("S/D").service_calls.len(), n, "no service call without a subscription");
    // it comes back, is serviced again, and stop ends it
    rig.script("S/D").down = false;
    wait_for("serviced again", 10.0, || rig.script("S/D").service_calls.len() > n).await;
    w.stop().await;
    let n = rig.script("S/D").service_calls.len();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(rig.script("S/D").service_calls.len(), n, "no call after stop");
    wait_for("every task to end", 5.0, || alive_tasks() == baseline).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sink_can_ask_for_the_wire_at_once_and_a_closed_sink_cannot() {
    // no time was given: the call comes because the driver's receive task asked (a confirmation to send, a
    // reading a received value needs), long before the 20 s scan
    let mut d = device("S/D", &[("A", "s1.0")]);
    d.scan_ms = 20_000;
    let rig = Rig::new(vec![d]);
    rig.script("S/D").service_pushes = Some("A".into());
    let w = started(&rig, "S/D", opts()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rig.script("S/D").service_calls.is_empty(), "nothing asked, nothing called");
    let old = rig.sink("S/D");
    old.request_service();
    wait_for("the call", 5.0, || rig.script("S/D").service_calls.len() == 1).await;
    wait_for("what it pushed", 5.0, || rig.get("S/D", "A").value == Some(Value::Int(1))).await;
    // asked three times while it runs: one more call, not three
    rig.script("S/D").service_delay = Duration::from_millis(100);
    old.request_service();
    wait_for("the second call to start", 5.0, || rig.script("S/D").servicing == 1).await;
    old.request_service();
    old.request_service();
    wait_for("the third", 5.0, || rig.script("S/D").service_calls.len() == 3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.script("S/D").service_calls.len(), 3);
    // after a reconnect the old sink asks for nothing
    rig.sink("S/D").lost("test");
    wait_for("a second connection", 5.0, || rig.script("S/D").subscribes.len() == 2).await;
    old.request_service();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.script("S/D").service_calls.len(), 3, "a request of a closed sink is ignored");
    w.stop().await;
}

/// A device whose groups are folded into its tags, as the loader does it (D-511, D-512).
fn grouped(id: &str, tags: &[(&str, &str)], groups: Vec<opencap_core::config::TagGroup>) -> Device {
    let mut d = device(id, tags);
    d.groups = groups;
    opencap_core::config::groups::fold_device(&mut d);
    d
}

fn group(path: &str, enabled: bool, scan_ms: Option<i64>) -> opencap_core::config::TagGroup {
    opencap_core::config::TagGroup { enabled, scan_ms, ..opencap_core::config::TagGroup::new(path) }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_group_puts_nothing_on_the_wire_and_nothing_in_a_subscription() {
    // `Off.*` is switched off: its subscribed block (s1) and its polled block (p1) hold only its tags
    let d = grouped(
        "S/D",
        &[("Off.A", "s1.0"), ("On.B", "s2.0"), ("Off.P", "p1.0"), ("On.Q", "p2.0"), ("Off.Deep.R", "p3.0")],
        vec![group("Off", false, None)],
    );
    let rig = Rig::new(vec![d.clone()]);
    let dp = plan_device(&d, &rig.factory);
    let blocks: Vec<String> = dp.groups.iter().flat_map(|g| g.plan.blocks.iter().map(|b| b.describe())).collect();
    assert_eq!(
        blocks,
        vec!["fake p2 [1 tags]".to_string(), "fake s2 [1 tags]".to_string()],
        "no block for a disabled tag"
    );
    assert_eq!((dp.subscribed_tags(), dp.wire_requests()), (1, 1));
    let w = started(&rig, "S/D", opts()).await;
    wait_for("a few polls of the enabled block", 5.0, || {
        rig.script("S/D").reads.iter().filter(|k| *k == "p2").count() >= 3
    })
    .await;
    {
        let s = rig.script("S/D");
        assert_eq!(s.subscribes[0], vec![(50, vec!["On.B".to_string()])], "only the enabled tag is subscribed");
        assert!(s.reads.iter().all(|k| k == "p2"), "no read of a disabled group's block: {:?}", s.reads);
    }
    // the store holds the enabled tags only, as it does for a tag with `enabled: false`
    assert!(rig.store.get("S/D", "Off.P").is_none() && rig.store.get("S/D", "Off.A").is_none());
    wait_for("the enabled tag", 5.0, || rig.store.get("S/D", "On.Q").is_some()).await;
    w.stop().await;

    // a disabled group is exactly a disabled tag: the same plan, tag for tag
    let mut by_tag = device(
        "S/D",
        &[("Off.A", "s1.0"), ("On.B", "s2.0"), ("Off.P", "p1.0"), ("On.Q", "p2.0"), ("Off.Deep.R", "p3.0")],
    );
    for t in &mut by_tag.tags {
        t.enabled = t.name.starts_with("On.");
    }
    let a = plan_device(&by_tag, &rig.factory);
    assert_eq!(device_plan_json(&a, 10.0)["block_plan"], device_plan_json(&dp, 10.0)["block_plan"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_rate_is_the_rate_of_a_subscription_and_of_a_polled_block() {
    // `Slow` asks for 400 ms; the device's rate is 50 ms; a tag's own rate still wins over the group's
    let d = grouped(
        "S/D",
        &[("A", "s1.0"), ("Slow.B", "s1.1"), ("Slow.Own", "s1.2"), ("Q", "p2.0"), ("Slow.P", "p1.0")],
        vec![group("Slow", true, Some(400))],
    );
    let mut d = d;
    d.tags[2].scan_ms = Some(900);
    let rig = Rig::new(vec![d.clone()]);
    let w = started(&rig, "S/D", opts()).await;
    assert_eq!(
        rig.script("S/D").subscribes[0],
        vec![(50, vec!["A".to_string()]), (400, vec!["Slow.B".to_string()]), (900, vec!["Slow.Own".to_string()])],
        "the subscribe request carries each group's rate, the inherited one included"
    );
    // polled: the fast block is read many times for each read of the slow one (tolerant: a ratio over a second or two)
    wait_for("the fast block", 10.0, || rig.script("S/D").reads.iter().filter(|k| *k == "p2").count() >= 24).await;
    let (fast, slow) = {
        let s = rig.script("S/D");
        (s.reads.iter().filter(|k| *k == "p2").count(), s.reads.iter().filter(|k| *k == "p1").count())
    };
    assert!(slow >= 1, "the slow block was read ({slow})");
    assert!(slow * 3 <= fast, "a 400 ms group is polled far less often than a 50 ms device: {slow} against {fast}");
    w.stop().await;
}
