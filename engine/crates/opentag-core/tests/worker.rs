//! Channel worker fault rules, with a scriptable fake driver (no sockets). Real time with short timings.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;

use opentag_core::config::{Channel, DType, Device, Scale, Tag};
use opentag_core::driver::{
    Block, BlockRef, BrowseRequest, BrowseResult, Driver, DriverError, DriverFactory, Plan, ReadResult,
};
use opentag_core::health::State;
use opentag_core::registry::{plan_device, DevicePlan};
use opentag_core::store::{Change, TagStore};
use opentag_core::time::Span;
use opentag_core::value::{mono, now_utc, Quality, TagValue, Value};
use opentag_core::worker::{ChannelWorker, WorkerOptions};
#[cfg(feature = "writes")]
use opentag_core::writes::{Look, WriteFrame, WriteOutcome, Writer};
use opentag_testkit::wait::eventually;
use tokio::sync::Notify;

#[derive(Debug)]
struct FakeBlock {
    key: String,
    tags: Vec<String>,
}

impl Block for FakeBlock {
    fn tags(&self) -> &[String] {
        &self.tags
    }
    fn describe(&self) -> String {
        format!("fake {} [{} tags]", self.key, self.tags.len())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Default)]
struct Script {
    delay: Duration,
    down: bool,
    unsupported: bool,
    /// the names of the threads it was called on
    threads: HashSet<String>,
    hang: bool,
    close_on_timeout: bool,
    timeout_blocks: HashSet<String>,
    lost_blocks: HashSet<String>,
    config_error_blocks: HashSet<String>,
    read_failures: VecDeque<DriverError>,
    constant: HashMap<String, Value>,
    /// the driver packs blocks: `supports_batch` and `read_many`
    batch: bool,
    /// values carry a device time an hour old, and the driver says so (`stale_by_read_time`)
    old_device_time: bool,
    /// how long the device takes to say who it is, and to list what it has
    slow_answer: Duration,
    /// it answers such a question when the test lets it
    held: Option<Arc<Notify>>,
    // records
    connect_attempts: Vec<f64>,
    connects_ok: usize,
    closes: usize,
    reads: Vec<String>,
    batch_calls: usize,
    good_reads: HashMap<String, i64>,
    /// questions about the device that were put, and those whose answer was read
    asked: usize,
    answered: usize,
    /// frames that write
    #[cfg(feature = "writes")]
    writes: usize,
}

impl Script {
    fn reads_of(&self, key: &str) -> usize {
        self.reads.iter().filter(|k| *k == key).count()
    }
}

#[derive(Default)]
struct Probe {
    in_flight: AtomicUsize,
    max: AtomicUsize,
    total: AtomicUsize,
}

impl Probe {
    /// Mark a request as on the wire until the returned guard drops. A request future that
    /// is cancelled (safety-net timeout, `stop()` aborting device tasks one by one) drops the
    /// guard too, as the real wire lock is released then; a manual exit() would leak it.
    fn enter(self: &Arc<Self>) -> InFlight {
        let n = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max.fetch_max(n, Ordering::SeqCst);
        self.total.fetch_add(1, Ordering::SeqCst);
        InFlight(self.clone())
    }
}

struct InFlight(Arc<Probe>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

struct FakeDriver {
    script: Arc<Mutex<Script>>,
    probes: Vec<Arc<Probe>>,
    connected: bool,
}

impl FakeDriver {
    /// One request that is not a read, and its answer.
    async fn question(&self) {
        let (slow, held) = {
            let mut s = self.script.lock().unwrap();
            s.asked += 1;
            (s.slow_answer, s.held.clone())
        };
        tokio::time::sleep(slow).await;
        if let Some(held) = held {
            held.notified().await;
        }
        self.script.lock().unwrap().answered += 1;
    }
}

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
        let mut plan = Plan::default();
        for t in tags {
            if t.address.starts_with('!') {
                plan.invalid.insert(t.name.clone(), format!("unusable address {}", t.address));
                continue;
            }
            groups.entry(key_of(&t.address).to_string()).or_default().push(t.name.clone());
        }
        groups.sort_keys();
        for (key, mut names) in groups {
            names.sort();
            plan.blocks.push(Arc::new(FakeBlock { key, tags: names }) as BlockRef);
        }
        plan
    }

    fn connected(&self) -> bool {
        self.connected
    }

    fn reports_connection(&self) -> bool {
        true
    }

    async fn connect(&mut self) -> Result<(), DriverError> {
        let _in_flight: Vec<InFlight> = self.probes.iter().map(|p| p.enter()).collect();
        let (down, unsupported, delay) = {
            let mut s = self.script.lock().unwrap();
            s.connect_attempts.push(mono());
            s.threads.extend(std::thread::current().name().map(str::to_string));
            (s.down, s.unsupported, s.delay)
        };
        tokio::time::sleep(delay).await;
        drop(_in_flight);
        if unsupported {
            return Err(DriverError::NotImplemented("fake: no I/O".into()));
        }
        if down {
            self.connected = false;
            return Err(DriverError::ConnectionLost("refused".into()));
        }
        self.connected = true;
        self.script.lock().unwrap().connects_ok += 1;
        Ok(())
    }

    async fn close(&mut self) {
        if self.connected {
            self.script.lock().unwrap().closes += 1;
        }
        self.connected = false;
    }

    fn supports_batch(&self) -> bool {
        self.script.lock().unwrap().batch
    }

    fn stale_by_read_time(&self) -> bool {
        self.script.lock().unwrap().old_device_time
    }

    async fn read_many(&mut self, blocks: &[&dyn Block]) -> Vec<ReadResult> {
        self.script.lock().unwrap().batch_calls += 1;
        let mut out = Vec::new();
        for b in blocks {
            out.push(self.read(*b).await);
        }
        out
    }

    async fn identity(&mut self) -> serde_json::Map<String, serde_json::Value> {
        self.question().await;
        serde_json::Map::from_iter([("vendor".to_string(), "ACME".into())])
    }

    async fn browse(&mut self, _: &BrowseRequest) -> Result<BrowseResult, DriverError> {
        self.question().await;
        Ok(BrowseResult::default())
    }

    #[cfg(feature = "writes")]
    fn as_writer(&mut self) -> Option<&mut dyn Writer> {
        Some(self)
    }

    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        let b = block.as_any().downcast_ref::<FakeBlock>().unwrap();
        if !self.connected {
            return Err(DriverError::ConnectionLost("not connected".into()));
        }
        let _in_flight: Vec<InFlight> = self.probes.iter().map(|p| p.enter()).collect();
        let (delay, hang) = {
            let mut s = self.script.lock().unwrap();
            s.reads.push(b.key.clone());
            (s.delay, s.hang)
        };
        if hang {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        tokio::time::sleep(delay).await;
        drop(_in_flight);
        let mut s = self.script.lock().unwrap();
        if let Some(e) = s.read_failures.pop_front() {
            if matches!(e, DriverError::ConnectionLost(_)) {
                self.connected = false;
            }
            return Err(e);
        }
        if s.config_error_blocks.contains(&b.key) {
            return Err(DriverError::BlockConfig("illegal data address".into()));
        }
        if s.lost_blocks.contains(&b.key) {
            self.connected = false;
            return Err(DriverError::ConnectionLost("reset".into()));
        }
        if s.timeout_blocks.contains(&b.key) {
            if s.close_on_timeout {
                self.connected = false;
            }
            return Err(DriverError::Comm("no reply".into()));
        }
        let n = {
            let c = s.good_reads.entry(b.key.clone()).or_insert(0);
            *c += 1;
            *c
        };
        let age = if s.old_device_time { 3600 } else { 0 };
        let ts = now_utc() - Span::from_secs(age);
        Ok(b.tags
            .iter()
            .map(|t| (t.clone(), TagValue::good(s.constant.get(t).cloned().unwrap_or(Value::Int(n)), ts)))
            .collect())
    }
}

#[cfg(feature = "writes")]
#[async_trait]
impl Writer for FakeDriver {
    fn refusal(&self, _: &Tag) -> Option<String> {
        None
    }

    async fn write(&mut self, _: &WriteFrame) -> WriteOutcome {
        self.script.lock().unwrap().writes += 1;
        WriteOutcome::Written { wire: "ok".into() }
    }
}

struct Rig {
    scripts: HashMap<String, Arc<Mutex<Script>>>,
    channel_probes: HashMap<String, Arc<Probe>>,
    global: Arc<Probe>,
}

impl Rig {
    fn new(devices: &[Device]) -> Arc<Self> {
        Arc::new(Self {
            scripts: devices.iter().map(|d| (d.id.clone(), Arc::new(Mutex::new(Script::default())))).collect(),
            channel_probes: devices.iter().map(|d| (d.channel.clone(), Arc::new(Probe::default()))).collect(),
            global: Arc::new(Probe::default()),
        })
    }

    fn factory(self: &Arc<Self>) -> DriverFactory {
        let me = self.clone();
        Arc::new(move |d: &Device| {
            if d.driver != "fake" {
                return Err(format!("driver '{}' is not implemented yet", d.driver));
            }
            Ok(Box::new(FakeDriver {
                script: me.scripts[&d.id].clone(),
                probes: vec![me.channel_probes[&d.channel].clone(), me.global.clone()],
                connected: false,
            }) as Box<dyn Driver>)
        })
    }

    fn script(&self, id: &str) -> std::sync::MutexGuard<'_, Script> {
        self.scripts[id].lock().unwrap()
    }
}

fn device(id: &str, tags: &[(&str, &str)]) -> Device {
    let (channel, name) = id.split_once('/').unwrap();
    let mut d = Device::new(
        id,
        channel,
        name,
        "fake",
        "192.0.2.1",
        1,
        tags.iter().map(|(n, a)| Tag::new(n, a, DType::Int32)).collect(),
    );
    d.scan_ms = 50;
    d.min_scan_ms = 1;
    d.timeout_ms = 200;
    d.retries = 1;
    d.demote_after = 3;
    d.demote_for_ms = 300;
    d
}

fn opts() -> WorkerOptions {
    WorkerOptions {
        start_jitter: 0.0,
        backoff_base_s: 0.05,
        backoff_max_s: 0.4,
        stats_interval_s: 0.0,
        ..Default::default()
    }
}

struct Setup {
    rig: Arc<Rig>,
    store: Arc<TagStore>,
    workers: Vec<Arc<ChannelWorker>>,
}

fn setup_with(devices: Vec<Device>, channel_enabled: bool, opts: WorkerOptions) -> Setup {
    let rig = Rig::new(&devices);
    let factory = rig.factory();
    let store = Arc::new(TagStore::new());
    let mut channels: IndexMap<String, Vec<Device>> = IndexMap::new();
    for d in devices {
        channels.entry(d.channel.clone()).or_default().push(d);
    }
    let workers = channels
        .into_iter()
        .map(|(name, devs)| {
            let plans: IndexMap<String, Arc<DevicePlan>> =
                devs.iter().map(|d| (d.id.clone(), Arc::new(plan_device(d, &factory)))).collect();
            let ch = Channel { enabled: channel_enabled, ..Channel::new(name, devs) };
            ChannelWorker::new(&ch, &plans, store.clone(), factory.clone(), opts.clone())
        })
        .collect();
    Setup { rig, store, workers }
}

fn setup(devices: Vec<Device>) -> Setup {
    setup_with(devices, true, opts())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_request_on_the_wire_per_channel_and_channels_in_parallel() {
    let mut devs = Vec::new();
    for ch in ["A", "B"] {
        for k in 0..3 {
            devs.push(device(&format!("{ch}/D{k}"), &[("X", "a.0"), ("Y", "b.0")]));
        }
    }
    let s = setup(devs);
    for id in s.rig.scripts.keys() {
        s.rig.script(id).delay = Duration::from_millis(10);
    }
    s.workers.iter().for_each(|w| w.start());
    tokio::time::sleep(Duration::from_millis(600)).await;
    for w in &s.workers {
        w.stop().await;
    }
    for ch in ["A", "B"] {
        let p = &s.rig.channel_probes[ch];
        assert_eq!(p.max.load(Ordering::SeqCst), 1, "channel {ch} had overlapping requests");
        assert!(p.total.load(Ordering::SeqCst) > 20);
    }
    assert_eq!(s.rig.global.max.load(Ordering::SeqCst), 2, "the two channels poll in parallel");
}

/// Mutation check for the one-request-on-the-wire assertion: the probe really reports an
/// overlap, and a cancelled request does not leak an in-flight count.
#[test]
fn probe_detects_overlap_and_is_drop_safe() {
    let p = Arc::new(Probe::default());
    {
        let _a = p.enter();
        let _b = p.enter();
    }
    assert_eq!(p.max.load(Ordering::SeqCst), 2, "an overlapping driver must be visible");
    assert_eq!(p.in_flight.load(Ordering::SeqCst), 0, "dropped guards release the count");
    let cancelled = p.enter();
    drop(cancelled); // request abandoned mid-flight
    let _next = p.enter();
    assert_eq!(p.in_flight.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn retries_count_and_timeout_keeps_last_good_value() {
    let s = setup(vec![device("S/D", &[("X", "a.0")])]);
    let w = &s.workers[0];
    w.read_once("S/D").await.unwrap();
    assert_eq!(s.store.get("S/D", "X").unwrap().value, Some(Value::Int(1)));
    s.rig.script("S/D").timeout_blocks.insert("a".into());
    let snap = w.read_once("S/D").await.unwrap();
    assert_eq!(s.rig.script("S/D").reads_of("a"), 1 + 2, "first attempt + retries=1");
    let x = &snap["X"];
    assert_eq!((x.quality, x.value.clone()), (Quality::BadComm, Some(Value::Int(1))));
    let st = w.device_status("S/D").unwrap();
    assert_eq!(st.last_error.as_deref(), Some("fake a [1 tags]: CommError: no reply"));
    assert_eq!(st.last_reason.as_deref(), Some("timeout"), "`no reply` is a timeout (LOG-R6)");
}

#[tokio::test(flavor = "multi_thread")]
async fn last_reason_follows_last_error_and_clears_with_it() {
    let mut d = device("S/D", &[("X", "a.0")]);
    d.retries = 0;
    let s = setup(vec![d]);
    let w = &s.workers[0];
    w.read_once("S/D").await.unwrap();
    assert_eq!(w.device_status("S/D").unwrap().last_reason, None);
    s.rig.script("S/D").read_failures.push_back(DriverError::Comm("Connection refused (os error 111)".into()));
    w.read_once("S/D").await.unwrap();
    let st = w.device_status("S/D").unwrap();
    assert_eq!(st.last_reason.as_deref(), Some("refused"));
    assert!(st.last_error.unwrap().contains("Connection refused"));
}

#[tokio::test(flavor = "multi_thread")]
async fn close_on_timeout_reopens_the_socket_for_each_retry() {
    let mut d = device("S/D", &[("X", "a.0")]);
    d.retries = 2;
    let s = setup(vec![d]);
    {
        let mut sc = s.rig.script("S/D");
        sc.timeout_blocks.insert("a".into());
        sc.close_on_timeout = true;
    }
    s.workers[0].read_once("S/D").await.unwrap();
    let sc = s.rig.script("S/D");
    assert_eq!(sc.reads_of("a"), 3);
    assert_eq!(sc.connect_attempts.len(), 3, "connect, then reopen before each retry");
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_lost_on_idle_socket_reconnects_without_using_a_retry() {
    let mut d = device("S/D", &[("X", "a.0")]);
    d.retries = 0;
    let s = setup(vec![d]);
    let w = &s.workers[0];
    w.read_once("S/D").await.unwrap();
    s.rig.script("S/D").read_failures.push_back(DriverError::ConnectionLost("peer closed".into()));
    let snap = w.read_once("S/D").await.unwrap();
    assert_eq!(snap["X"].quality, Quality::Good, "reconnected and read in the same attempt");
    assert_eq!(s.rig.script("S/D").connects_ok, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_lost_right_after_connect_ends_the_cycle() {
    let s = setup(vec![device("S/D", &[("X", "a.0"), ("Y", "b.0")])]);
    s.rig.script("S/D").lost_blocks.insert("a".into());
    let snap = s.workers[0].read_once("S/D").await.unwrap();
    assert_eq!(snap["X"].quality, Quality::BadComm);
    assert_eq!(snap["Y"].quality, Quality::BadComm);
    assert_eq!(s.rig.script("S/D").reads_of("b"), 0, "no request for the remaining blocks");
}

#[tokio::test(flavor = "multi_thread")]
async fn safety_net_timeout_is_a_comm_error_and_drops_the_connection() {
    let mut d = device("S/D", &[("X", "a.0")]);
    d.retries = 0;
    d.timeout_ms = 40; // safety net 0.15 s
    let s = setup(vec![d]);
    s.rig.script("S/D").hang = true;
    let t0 = mono();
    let snap = s.workers[0].read_once("S/D").await.unwrap();
    assert!(mono() - t0 < 1.0);
    assert_eq!(snap["X"].quality, Quality::BadComm);
    let st = s.workers[0].device_status("S/D").unwrap();
    assert!(st.last_error.unwrap().contains("no answer within the safety timeout"));
    assert!(!st.connected);
}

#[tokio::test(flavor = "multi_thread")]
async fn reconnect_backoff_doubles_and_caps() {
    let mut d = device("S/D", &[("X", "a.0")]);
    d.scan_ms = 10;
    d.demote_after = 0; // no demotion: only the backoff limits connects
    let s = setup(vec![d]);
    s.rig.script("S/D").down = true;
    s.workers[0].start();
    tokio::time::sleep(Duration::from_millis(1600)).await;
    s.workers[0].stop().await;
    let at = s.rig.script("S/D").connect_attempts.clone();
    let gaps: Vec<f64> = at.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps.len() >= 4, "{gaps:?}");
    let expected = [0.05, 0.1, 0.2, 0.4, 0.4];
    for (g, e) in gaps.iter().zip(expected) {
        assert!(*g >= e * 0.9 && *g < e + 0.12, "gaps {gaps:?}");
    }
    assert_eq!(s.workers[0].device_status("S/D").unwrap().state, State::Offline);
}

#[tokio::test(flavor = "multi_thread")]
async fn demotion_after_failed_cycles_probe_and_resume() {
    let s = setup(vec![device("S/D", &[("X", "a.0")])]);
    let w = &s.workers[0];
    w.start();
    eventually("ok", 2.0, || w.device_status("S/D").unwrap().state == State::Ok).await;
    s.rig.script("S/D").timeout_blocks.insert("a".into());
    eventually("demoted", 3.0, || w.device_status("S/D").unwrap().state == State::Demoted).await;
    let reads_at_demotion = s.rig.script("S/D").reads_of("a");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(s.rig.script("S/D").reads_of("a"), reads_at_demotion, "demoted: nothing sent");
    assert!(!w.device_status("S/D").unwrap().connected, "connection closed on demotion");
    s.rig.script("S/D").timeout_blocks.clear();
    eventually("resumed", 3.0, || w.device_status("S/D").unwrap().state == State::Ok).await;
    assert!(w.device_status("S/D").unwrap().errors >= 3);
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn probe_stops_at_first_failed_block() {
    let mut d = device("S/D", &[("X", "a.0"), ("Y", "b.0"), ("Z", "c.0")]);
    d.retries = 0;
    d.demote_after = 1;
    d.demote_for_ms = 100;
    let s = setup(vec![d]);
    let w = &s.workers[0];
    {
        let mut sc = s.rig.script("S/D");
        sc.timeout_blocks.extend(["a".to_string(), "b".into(), "c".into()]);
    }
    w.start();
    eventually("demoted", 2.0, || w.device_status("S/D").unwrap().state == State::Demoted).await;
    let before = {
        let sc = s.rig.script("S/D");
        (sc.reads_of("b"), sc.reads_of("c"))
    };
    tokio::time::sleep(Duration::from_millis(500)).await; // several probes
    {
        let sc = s.rig.script("S/D");
        assert!(sc.reads_of("a") >= 3, "probes ran");
        assert_eq!((sc.reads_of("b"), sc.reads_of("c")), before, "a probe stops at its first failed block");
    }
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn block_config_error_is_never_read_again_and_all_rejected_goes_idle() {
    let s = setup(vec![device("S/D", &[("X", "a.0"), ("Y", "b.0")])]);
    let w = &s.workers[0];
    s.rig.script("S/D").config_error_blocks.insert("a".into());
    w.start();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(s.rig.script("S/D").reads_of("a"), 1);
    assert!(s.rig.script("S/D").reads_of("b") > 3);
    assert_eq!(s.store.get("S/D", "X").unwrap().quality, Quality::BadConfig);
    assert_eq!(w.device_status("S/D").unwrap().state, State::Ok);
    w.stop().await;

    // every block rejected: neutral cycles (health unchanged), then the device goes idle
    let s = setup(vec![device("S/D", &[("X", "a.0")])]);
    s.rig.script("S/D").config_error_blocks.insert("a".into());
    s.workers[0].start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(s.rig.script("S/D").reads_of("a"), 1);
    let st = s.workers[0].device_status("S/D").unwrap();
    assert_eq!((st.state, st.errors), (State::Offline, 0));
    s.workers[0].stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_invalid_tags_are_bad_config_from_the_start() {
    let s = setup(vec![device("S/D", &[("X", "a.0"), ("BAD", "!x")])]);
    assert_eq!(s.store.get("S/D", "BAD").unwrap().quality, Quality::BadConfig);
    assert_eq!(s.store.get("S/D", "X").unwrap().quality, Quality::Stale);
}

#[tokio::test(flavor = "multi_thread")]
async fn scaling_applied_and_scaling_error_is_bad_decode() {
    let mut d = device("S/D", &[("S", "a.0"), ("Z", "a.1"), ("L", "a.2")]);
    d.tags[0].scale = Some(Box::new(Scale { raw_hi: 10.0, eng_hi: 100.0, ..Default::default() }));
    d.tags[1].scale = Some(Box::new(Scale { raw_lo: 5.0, raw_hi: 5.0, ..Default::default() }));
    d.tags[2].scale = Some(Box::new(Scale { raw_hi: 10.0, eng_hi: 100.0, ..Default::default() }));
    let s = setup(vec![d]);
    {
        let mut sc = s.rig.script("S/D");
        sc.constant.insert("S".into(), Value::Int(5));
        sc.constant.insert("L".into(), Value::List(vec![Value::Int(1), Value::Bool(true), Value::Str("x".into())]));
    }
    let snap = s.workers[0].read_once("S/D").await.unwrap();
    assert_eq!(snap["S"].value, Some(Value::Float(50.0)));
    assert_eq!(snap["Z"].quality, Quality::BadDecode);
    assert_eq!(snap["L"].value, Some(Value::List(vec![Value::Float(10.0), Value::Bool(true), Value::Str("x".into())])));
}

/// The worker finds a tag's scaling and its stale limit by the tag's place among the enabled tags of the store: disabled
/// tags in front of (and between) the tags that matter must not move either.
#[tokio::test(flavor = "multi_thread")]
async fn scaling_and_the_stale_limit_stay_with_their_tag_when_disabled_tags_come_before_it() {
    let mut d = device(
        "S/D",
        &[("OFF1", "a.0"), ("S", "a.1"), ("OFF2", "a.2"), ("Z", "a.3"), ("SLOW", "a.4"), ("FAST", "a.5")],
    );
    d.tags[0].enabled = false;
    d.tags[2].enabled = false;
    d.tags[1].scale = Some(Box::new(Scale { raw_hi: 10.0, eng_hi: 100.0, ..Default::default() }));
    d.tags[3].scale = Some(Box::new(Scale { raw_lo: 5.0, raw_hi: 5.0, ..Default::default() }));
    d.tags[4].scan_ms = Some(600_000); // three times this is ten minutes
    let s = setup(vec![d]);
    {
        let mut sc = s.rig.script("S/D");
        sc.constant.insert("S".into(), Value::Int(5));
    }
    let snap = s.workers[0].read_once("S/D").await.unwrap();
    assert_eq!(
        snap["S"].value,
        Some(Value::Float(50.0)),
        "the scale of S is S's, not that of the tag at its place in the file"
    );
    assert_eq!(snap["Z"].quality, Quality::BadDecode);
    assert!(snap.get("OFF1").is_none() && snap.get("OFF2").is_none(), "disabled tags are not in the store");
    let w = &s.workers[0];
    w.start();
    eventually("good", 2.0, || s.store.get("S/D", "FAST").unwrap().quality == Quality::Good).await;
    s.rig.script("S/D").hang = true; // reads stop completing
    eventually("FAST stale", 2.0, || s.store.get("S/D", "FAST").unwrap().quality == Quality::Stale).await;
    assert_eq!(s.store.get("S/D", "SLOW").unwrap().quality, Quality::Good, "SLOW's stale limit is its own");
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_after_three_times_the_rate() {
    let s = setup(vec![device("S/D", &[("X", "a.0")])]);
    let w = &s.workers[0];
    w.start();
    eventually("good", 2.0, || s.store.get("S/D", "X").unwrap().quality == Quality::Good).await;
    s.rig.script("S/D").hang = true; // reads stop completing; nothing new arrives
    eventually("stale", 2.0, || s.store.get("S/D", "X").unwrap().quality == Quality::Stale).await;
    w.stop().await;
}

/// ADR-0006 with a device's own event time as `source_ts` (DNP3): a value read again and again is fresh however old
/// the event is, and goes stale only when the reads stop.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_time_does_not_make_a_value_that_is_still_read_stale() {
    let s = setup(vec![device("S/D", &[("X", "a.0")])]);
    s.rig.script("S/D").old_device_time = true;
    let w = &s.workers[0];
    let mut events = s.store.subscribe("test");
    w.start();
    eventually("good", 2.0, || s.store.get("S/D", "X").unwrap().quality == Quality::Good).await;
    // well past three times the 50 ms rate, and past several rounds of the expiry task
    eventually("many reads", 5.0, || s.rig.script("S/D").reads.len() >= 12).await;
    assert_eq!(s.store.get("S/D", "X").unwrap().quality, Quality::Good);
    while let Ok(change) = events.try_recv() {
        if let Change::Batch(batch) = change {
            assert!(batch.changes.iter().all(|c| c.1.quality != Quality::Stale), "{:?}", batch.changes);
        }
    }
    assert!(now_utc() - s.store.get("S/D", "X").unwrap().source_ts.unwrap() > Span::from_mins(59));
    s.rig.script("S/D").hang = true;
    eventually("stale", 3.0, || s.store.get("S/D", "X").unwrap().quality == Quality::Stale).await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn read_once_without_start_on_disabled_device_and_not_polled_reasons() {
    let mut off = device("S/OFF", &[("X", "a.0")]);
    off.enabled = false;
    let mut other = device("S/LOGIX", &[("X", "a.0")]);
    other.driver = "ab_logix".into();
    let s = setup(vec![off, other, device("S/ON", &[("X", "a.0")])]);
    let w = &s.workers[0];
    assert_eq!(w.device_status("S/OFF").unwrap().last_error.as_deref(), Some("device disabled"));
    assert_eq!(
        w.device_status("S/LOGIX").unwrap().last_error.as_deref(),
        Some("driver 'ab_logix' is not implemented yet")
    );
    let snap = w.read_once("S/OFF").await.unwrap(); // works on a disabled device
    assert_eq!(snap["X"].quality, Quality::Good);
    assert!(w.read_once("S/LOGIX").await.is_err());
    assert!(w.read_once("NOPE/X").await.is_err());

    let s2 = setup_with(vec![device("C/D", &[("X", "a.0")])], false, opts());
    assert_eq!(s2.workers[0].device_status("C/D").unwrap().last_error.as_deref(), Some("channel disabled"));
}

/// Many protocols do not number their answers: one that is still on its way when nobody waits for it any more would be read
/// as the answer to the next request, as good values of the wrong registers (D-724).
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_gives_up_does_not_leave_an_answer_on_the_wire() {
    let s = setup(vec![device("S/D", &[("X", "a.0")])]);
    let worker = &s.workers[0];
    worker.read_once("S/D").await.unwrap();
    s.rig.script("S/D").slow_answer = Duration::from_millis(100);
    let asked = |n: usize| {
        let rig = s.rig.clone();
        eventually("the question is put", 20, move || rig.script("S/D").asked == n)
    };
    let (me, request) = (worker.clone(), BrowseRequest::default());
    let caller = tokio::spawn(async move { me.identity("S/D").await.map(|_| ()) });
    asked(1).await;
    caller.abort();
    let me = worker.clone();
    let caller = tokio::spawn(async move { me.browse("S/D", &request).await.map(|_| ()) });
    asked(2).await;
    caller.abort();
    worker.read_once("S/D").await.unwrap();
    let script = s.rig.script("S/D");
    assert_eq!(script.answered, 2, "the next request waits until the answers are read");
    assert_eq!(script.connects_ok, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_does_not_say_who_it_is_loses_its_connection() {
    let mut d = device("S/D", &[("X", "a.0")]);
    d.timeout_ms = 40; // safety net 0.15 s
    let s = setup(vec![d]);
    let worker = &s.workers[0];
    worker.read_once("S/D").await.unwrap();
    s.rig.script("S/D").slow_answer = Duration::from_secs(3600);
    let said = worker.identity("S/D").await.unwrap_err().to_string();
    assert_eq!(said, "S/D: the identity request timed out");
    assert!(!worker.device_status("S/D").unwrap().connected, "its answer may still come");
    assert_eq!(s.rig.script("S/D").closes, 1);
    worker.read_once("S/D").await.unwrap();
    assert_eq!(s.rig.script("S/D").connects_ok, 2);
}

/// What a caller has asked for ends with the worker, as polling does: a reload does not wait for a long browse.
#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_a_browse() {
    let s = setup(vec![device("S/D", &[("X", "a.0")])]);
    let worker = s.workers[0].clone();
    s.rig.script("S/D").slow_answer = Duration::from_secs(3600);
    let me = worker.clone();
    let browse = tokio::spawn(async move { me.browse("S/D", &BrowseRequest::default()).await });
    let rig = s.rig.clone();
    eventually("the browse has begun", 20, move || rig.script("S/D").asked == 1).await;
    tokio::time::timeout(Duration::from_secs(10), worker.stop()).await.expect("stop does not wait for the answer");
    assert_eq!(browse.await.unwrap().unwrap_err().to_string(), "channel worker stopped");
    assert_eq!(s.rig.script("S/D").closes, 1);
}

/// A browse of a neighbour has the wire while a write is asked for. When the write gets it, the worker may have stopped, or the
/// lease of the pair may have run out (D-753).
#[cfg(feature = "writes")]
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_waited_for_the_wire_is_not_sent_by_a_worker_that_stopped_or_lost_its_lease() {
    use std::sync::atomic::AtomicU64;
    for (meanwhile, frames) in [("nothing", 1), ("the lease ran out", 0), ("the worker stopped", 0)] {
        let fence = Arc::new(AtomicU64::new(u64::MAX));
        let devices = vec![device("S/D", &[("X", "a.0")]), device("S/E", &[("Y", "b.0")])];
        let frame = WriteFrame::unchecked_for_tests(&devices[0], &devices[0].tags[0], Value::Int(1));
        let s = setup_with(devices, true, WorkerOptions { fence: Some(fence.clone()), ..opts() });
        let worker = s.workers[0].clone();
        worker.read_once("S/D").await.unwrap();
        let held = Arc::new(Notify::new());
        s.rig.script("S/E").held = Some(held.clone());
        let me = worker.clone();
        let browse = tokio::spawn(async move { me.browse("S/E", &BrowseRequest::default()).await.map(|_| ()) });
        let rig = s.rig.clone();
        eventually("the browse has the wire", 20, move || rig.script("S/E").asked == 1).await;
        let write = worker.write("S/D", &frame, Look { checks: &|_| Ok(()), switches: &|| Ok(()) });
        tokio::pin!(write);
        assert!(tokio::time::timeout(Duration::ZERO, &mut write).await.is_err(), "the write waits");
        let outcome = match meanwhile {
            "the lease ran out" => {
                fence.store(0, Ordering::SeqCst);
                held.notify_one();
                write.await
            }
            // it ends the browse
            "the worker stopped" => tokio::join!(worker.stop(), write).1,
            _ => {
                held.notify_one();
                write.await
            }
        };
        assert_eq!(s.rig.script("S/D").writes, frames, "{meanwhile}: {outcome:?}");
        assert_eq!(browse.await.unwrap().is_ok(), meanwhile != "the worker stopped");
    }
}

/// With a runtime of its own a worker polls there, and so does what somebody else asks of its drivers: a connection belongs to the
/// runtime it was made on (D-789).
#[test]
fn a_worker_and_its_drivers_run_on_the_runtime_they_are_given() {
    let runtime = |name: &str| {
        tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name(name).enable_all().build().unwrap()
    };
    let (polls, others) = (runtime("polls"), runtime("others"));
    for asked in ["polled", "read once", "browsed"] {
        let given = WorkerOptions { runtime: Some(polls.handle().clone()), ..opts() };
        others.block_on(async {
            let s = setup_with(vec![device("S/D", &[("X", "a.0")])], true, given);
            let worker = s.workers[0].clone();
            match asked {
                "polled" => worker.start(),
                "read once" => drop(worker.read_once("S/D").await.unwrap()),
                _ => drop(worker.browse("S/D", &BrowseRequest::default()).await.unwrap()),
            }
            let rig = s.rig.clone();
            eventually("a connection", 20, move || rig.script("S/D").connects_ok > 0).await;
            assert_eq!(s.rig.script("S/D").threads, HashSet::from(["polls".to_string()]), "{asked}");
            worker.stop().await;
        });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_without_io_stops_polling_the_device() {
    let s = setup(vec![device("S/D", &[("X", "a.0")])]);
    s.rig.script("S/D").unsupported = true;
    s.workers[0].start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(s.rig.script("S/D").connect_attempts.len(), 1);
    let st = s.workers[0].device_status("S/D").unwrap();
    assert_eq!(st.last_error.as_deref(), Some("NotImplementedError: fake: no I/O"));
    s.workers[0].stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_closes_drivers_and_on_cycle_panics_do_not_stop_polling() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let on_cycle = Arc::new(move |_: &str| {
        c.fetch_add(1, Ordering::SeqCst);
        panic!("callback bug");
    });
    let s =
        setup_with(vec![device("S/D", &[("X", "a.0")])], true, WorkerOptions { on_cycle: Some(on_cycle), ..opts() });
    s.workers[0].start();
    // wait on the condition with a generous deadline instead of a fixed sleep (CPU load, #78)
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while calls.load(Ordering::SeqCst) < 3 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(calls.load(Ordering::SeqCst) >= 3, "polling continues after a panicking callback");
    s.workers[0].stop().await;
    {
        let sc = s.rig.script("S/D");
        assert_eq!(sc.closes, sc.connects_ok, "every connection closed on stop");
    }
    assert!(s.workers[0].read_once("S/D").await.is_err(), "stopped worker refuses read_once");
}

/// ADR-0005: the worker is its devices' single writer and publishes one change batch per
/// cycle. A worker created later for the same device (what a config reload does) takes
/// over: the previous worker's cycles no longer reach the store or the bus.
#[tokio::test(flavor = "multi_thread")]
async fn worker_publishes_cycles_and_a_restarted_worker_takes_over() {
    let devs = vec![device("S/D", &[("X", "a.0"), ("Y", "b.0")])];
    let s = setup(devs.clone());
    let mut rx = s.store.subscribe("test-worker");
    let old = &s.workers[0];
    old.read_once("S/D").await.unwrap();
    let batch = match rx.try_recv() {
        Ok(Change::Batch(b)) => b,
        other => panic!("expected a batch, got {other:?}"),
    };
    assert_eq!(batch.device_name(), "S/D");
    assert_eq!(batch.iter().map(|(n, _)| n).collect::<Vec<_>>(), vec!["X", "Y"], "both blocks, one write");
    assert!(rx.try_recv().is_err());

    let factory = s.rig.factory();
    let plans: IndexMap<String, Arc<DevicePlan>> =
        devs.iter().map(|d| (d.id.clone(), Arc::new(plan_device(d, &factory)))).collect();
    let ch = Channel::new("S", devs);
    let new = ChannelWorker::new(&ch, &plans, s.store.clone(), factory, opts());
    let version = s.store.version("S/D");
    old.read_once("S/D").await.unwrap(); // still talks to the device, but its writer is stale
    assert_eq!(s.store.version("S/D"), version);
    assert!(rx.try_recv().is_err(), "a stale writer publishes nothing");
    new.read_once("S/D").await.unwrap();
    assert!(s.store.version("S/D") > version);
    assert!(matches!(rx.try_recv(), Ok(Change::Batch(_))));
    new.stop().await;
    old.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batching_driver_reads_the_cycle_with_one_read_many() {
    let mut d = device("S/D", &[("X", "a.0"), ("Y", "b.0"), ("Z", "c.0")]);
    d.retries = 1;
    let s = setup(vec![d]);
    s.rig.script("S/D").batch = true;
    let w = &s.workers[0];
    w.start();
    eventually("several cycles", 3.0, || s.rig.script("S/D").good_reads.get("c").copied().unwrap_or(0) >= 4).await;
    {
        let sc = s.rig.script("S/D");
        // the first cycle connects through the single-block path; every later one is one batch
        assert!(sc.batch_calls >= 3, "batch calls: {}", sc.batch_calls);
        assert!(
            sc.reads_of("a") <= sc.batch_calls + 1,
            "no block is read twice in a cycle: {} reads, {} batches",
            sc.reads_of("a"),
            sc.batch_calls
        );
    }
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_block_the_batch_did_not_return_good_takes_the_single_block_path_alone() {
    let mut d = device("S/D", &[("X", "a.0"), ("Y", "b.0"), ("Z", "c.0")]);
    d.retries = 1;
    let s = setup(vec![d]);
    {
        let mut sc = s.rig.script("S/D");
        sc.batch = true;
        sc.config_error_blocks.insert("b".to_string());
    }
    let w = &s.workers[0];
    w.start();
    eventually("a and c good, b rejected", 3.0, || {
        let snap = s.store.snapshot("S/D");
        snap.get("X").is_some_and(|t| t.quality == Quality::Good)
            && snap.get("Z").is_some_and(|t| t.quality == Quality::Good)
            && snap.get("Y").is_some_and(|t| t.quality == Quality::BadConfig)
    })
    .await;
    {
        let sc = s.rig.script("S/D");
        // b is rejected once and never read again; a and c keep coming good
        assert_eq!(sc.reads_of("b"), 1, "b is rejected in the first (single-block) cycle and never read again");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    {
        let sc = s.rig.script("S/D");
        assert!(sc.good_reads["a"] >= 3 && sc.good_reads["c"] >= 3);
    }
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_fails_inside_a_batch_is_retried_alone_and_the_rest_stay_good() {
    let mut d = device("S/D", &[("X", "a.0"), ("Y", "b.0"), ("Z", "c.0")]);
    d.retries = 1;
    d.demote_after = 100;
    let s = setup(vec![d]);
    s.rig.script("S/D").batch = true;
    let w = &s.workers[0];
    w.start();
    eventually("batched cycles", 3.0, || s.rig.script("S/D").batch_calls >= 2).await;
    let (a0, b0, c0, bc0) = {
        let mut sc = s.rig.script("S/D");
        sc.timeout_blocks.insert("b".to_string());
        (sc.good_reads["a"], sc.reads_of("b"), sc.good_reads["c"], sc.batch_calls)
    };
    eventually("b bad_comm while a and c stay good", 3.0, || {
        let snap = s.store.snapshot("S/D");
        snap.get("Y").is_some_and(|t| t.quality == Quality::BadComm)
            && snap.get("X").is_some_and(|t| t.quality == Quality::Good)
            && snap.get("Z").is_some_and(|t| t.quality == Quality::Good)
    })
    .await;
    // the cycle that turned b bad may have started before the timeout was set: wait for a cycle that began after it
    eventually("a batched cycle after b started timing out", 3.0, || s.rig.script("S/D").batch_calls > bc0).await;
    // a and c are read (single-block path) after b in a cycle where the batch failed: wait for a whole such cycle
    // to have finished, which is the condition the assertions below are about, not for a count of batch calls
    eventually("a and c read again after b started timing out", 5.0, || {
        let sc = s.rig.script("S/D");
        sc.good_reads["a"] > a0 && sc.good_reads["c"] > c0
    })
    .await;
    eventually("b bad_comm while a and c stay good, again", 3.0, || {
        let snap = s.store.snapshot("S/D");
        snap.get("Y").is_some_and(|t| t.quality == Quality::BadComm)
            && snap.get("X").is_some_and(|t| t.quality == Quality::Good)
            && snap.get("Z").is_some_and(|t| t.quality == Quality::Good)
    })
    .await;
    {
        let sc = s.rig.script("S/D");
        // in every batched cycle b costs its batch read plus at least one single-block attempt; a and c one read
        // the newest batched call may still be in flight (counted on entry, its single-block retry not yet made)
        let cycles = sc.batch_calls - bc0;
        assert!(cycles >= 1, "no batched cycle ran");
        assert!(
            sc.reads_of("b") - b0 >= 2 * (cycles - 1),
            "b was retried alone: {} reads in {cycles} cycles",
            sc.reads_of("b") - b0
        );
        assert!(sc.good_reads["a"] > a0 && sc.good_reads["c"] > c0);
    }
    w.stop().await;
}

// --- dynamic tags (TAG-13, D-650) -----------------------------------------------------------------------------------

use opentag_core::config::DynamicTagsCfg;
use opentag_core::dynamic::{slot_name, DynamicTags};

fn dyn_device(id: &str, tags: &[(&str, &str)]) -> Device {
    let mut d = device(id, tags);
    d.dynamic_tags = Some(DynamicTagsCfg { enabled: true, max: 10, idle_s: 60 });
    d
}

/// The workers of `devices` with a registry that knows them (configured before the workers exist, as the runtime does).
fn setup_dynamic(devices: Vec<Device>, mut o: WorkerOptions) -> (Setup, Arc<DynamicTags>) {
    let rig = Rig::new(&devices);
    let factory = rig.factory();
    let reg = DynamicTags::new(factory.clone());
    reg.configure(devices.iter().cloned().map(Arc::new));
    o.dynamic = Some(reg.clone());
    let store = Arc::new(TagStore::new());
    let mut channels: IndexMap<String, Vec<Device>> = IndexMap::new();
    for d in devices {
        channels.entry(d.channel.clone()).or_default().push(d);
    }
    let workers = channels
        .into_iter()
        .map(|(name, devs)| {
            let plans: IndexMap<String, Arc<DevicePlan>> =
                devs.iter().map(|d| (d.id.clone(), Arc::new(plan_device(d, &factory)))).collect();
            let ch = Channel::new(name, devs);
            ChannelWorker::new(&ch, &plans, store.clone(), factory.clone(), o.clone())
        })
        .collect();
    (Setup { rig, store, workers }, reg)
}

fn dyn_value(s: &Setup, device: &str, key: &str) -> Option<TagValue> {
    s.store.get(&slot_name(device), key)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dynamic_tag_added_while_the_device_runs_is_read_within_a_cycle_and_lands_only_in_its_own_slot() {
    let mut d = dyn_device("S/D", &[("X", "a.0")]);
    d.scan_ms = 400; // a slow device: only the wake-up can make the new tag arrive soon
    d.min_scan_ms = 400;
    let (s, reg) = setup_dynamic(vec![d], opts());
    let w = &s.workers[0];
    w.start();
    eventually("the configured tag", 3.0, || s.store.get("S/D", "X").is_some_and(|t| t.quality == Quality::Good)).await;
    let before = s.store.snapshot("S/D");
    let t0 = mono();
    let got = reg.acquire("S/D", "d.1", Some(DType::Int32)).unwrap();
    assert_eq!(got.key, "d.1@int32");
    eventually("the dynamic tag", 3.0, || dyn_value(&s, "S/D", &got.key).is_some_and(|t| t.quality == Quality::Good))
        .await;
    assert!(mono() - t0 < 0.3, "read after {:.3} s, not at the end of the 0.4 s period", mono() - t0);
    // the device's own slot has the layout it had, and nothing of the dynamic tag
    let after = s.store.snapshot("S/D");
    assert_eq!(before.keys().collect::<Vec<_>>(), after.keys().collect::<Vec<_>>());
    assert!(after.get("d.1@int32").is_none());
    assert_eq!(s.store.layout(&slot_name("S/D")).unwrap().names().collect::<Vec<_>>(), vec!["d.1@int32"]);
    // a second tag of the same block shares the read; the first keeps its value series
    reg.acquire("S/D", "d.2", Some(DType::Int32)).unwrap();
    eventually("the second tag", 3.0, || dyn_value(&s, "S/D", "d.2@int32").is_some_and(|t| t.quality == Quality::Good))
        .await;
    assert!(dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::Good));
    // the dynamic cycles do not touch the device's cycle time or its configured reads
    {
        let sc = s.rig.script("S/D");
        assert!(sc.reads_of("d") >= 2 && sc.reads_of("a") >= 1);
    }
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_with_only_dynamic_tags_is_polled_and_ready() {
    let (s, reg) = setup_dynamic(vec![dyn_device("S/D", &[])], opts());
    let w = &s.workers[0];
    assert_eq!(w.device_status("S/D").unwrap().last_error, None, "a device with the feature is polled with no tags");
    w.start();
    // ready: nothing to wait for
    eventually("readiness", 2.0, || !w.awaiting_first_cycle("S/D")).await;
    assert_eq!(
        s.rig.script("S/D").connect_attempts.len(),
        0,
        "nothing is asked of the device while nobody asks for a tag"
    );
    reg.acquire("S/D", "d.1", Some(DType::Int32)).unwrap();
    eventually("the dynamic tag", 3.0, || {
        dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::Good)
    })
    .await;
    assert_eq!(w.health("S/D").unwrap().state, State::Ok);
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_feature_the_configured_path_is_what_it_was() {
    // the same device three ways: no registry at all; a registry that does not know it (the feature off); the feature on
    // with nobody asking. Same requests on the wire, same values in the store.
    let make = |dynamic: bool| {
        let mut d = device("S/D", &[("X", "a.0"), ("Y", "b.0")]);
        d.dynamic_tags = Some(DynamicTagsCfg { enabled: dynamic, max: 10, idle_s: 60 });
        d
    };
    let run = |s: Setup| async move {
        let w = s.workers[0].clone();
        for _ in 0..4 {
            w.read_once("S/D").await.unwrap();
        }
        w.start();
        eventually("cycles", 3.0, || s.rig.script("S/D").good_reads.get("a").copied().unwrap_or(0) >= 6).await;
        w.stop().await;
        let reads: std::collections::BTreeSet<String> = s.rig.script("S/D").reads.iter().cloned().collect();
        let layout: Vec<String> = s.store.snapshot("S/D").keys().map(str::to_string).collect();
        let slots = s.store.devices();
        (reads, layout, slots)
    };
    let plain = {
        let mut d = device("S/D", &[("X", "a.0"), ("Y", "b.0")]);
        d.dynamic_tags = None;
        run(setup(vec![d])).await
    };
    // the node has a registry but the feature is off for the device
    let off = {
        let (s, reg) = setup_dynamic(vec![make(false)], opts());
        assert!(!reg.is_enabled("S/D"));
        run(s).await
    };
    // the device says on and the node has no registry
    let no_registry = run(setup(vec![make(true)])).await;
    // on, and nobody has asked
    let idle = {
        let (s, _reg) = setup_dynamic(vec![make(true)], opts());
        run(s).await
    };
    assert_eq!(plain.0, ["a", "b"].map(String::from).into_iter().collect());
    for other in [off, no_registry, idle] {
        assert_eq!(other.0, plain.0, "the same blocks on the wire");
        assert_eq!(other.1, plain.1, "the same layout");
        assert_eq!(other.2, plain.2, "the same slots in the store: no dynamic slot appears");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dynamic_block_the_device_rejects_is_bad_config_and_the_configured_tags_go_on() {
    let (s, reg) = setup_dynamic(vec![dyn_device("S/D", &[("X", "a.0")])], opts());
    s.rig.script("S/D").config_error_blocks.insert("d".into());
    let w = &s.workers[0];
    w.start();
    reg.acquire("S/D", "d.1", Some(DType::Int32)).unwrap();
    eventually("bad_config", 3.0, || {
        dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::BadConfig)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(s.rig.script("S/D").reads_of("d"), 1, "a rejected block is not read again");
    assert!(s.store.get("S/D", "X").is_some_and(|t| t.quality == Quality::Good));
    assert_eq!(w.health("S/D").unwrap().state, State::Ok, "a rejected address is not a failing device");
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_the_planner_marks_invalid_never_goes_on_the_wire() {
    // the fake planner refuses '!': the registry would not have taken it, so the set is made by hand through a device edit
    let (s, reg) = setup_dynamic(vec![dyn_device("S/D", &[("X", "a.0")])], opts());
    let w = &s.workers[0];
    w.start();
    reg.acquire("S/D", "d.1", Some(DType::Int32)).unwrap();
    assert!(reg.acquire("S/D", "!bad", Some(DType::Int32)).is_err());
    eventually("the good one", 3.0, || dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::Good))
        .await;
    assert!(dyn_value(&s, "S/D", "!bad@int32").is_none());
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn releasing_a_tag_stops_its_reads() {
    let (s, reg) = setup_dynamic(vec![dyn_device("S/D", &[("X", "a.0")])], opts());
    let w = &s.workers[0];
    w.start();
    reg.acquire("S/D", "d.1", Some(DType::Int32)).unwrap();
    eventually("reads", 3.0, || s.rig.script("S/D").reads_of("d") >= 3).await;
    assert!(reg.release("S/D", "d.1@int32"));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let n = s.rig.script("S/D").reads_of("d");
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(s.rig.script("S/D").reads_of("d"), n, "no read of a released tag");
    assert!(s.store.layout(&slot_name("S/D")).unwrap().is_empty());
    assert!(s.rig.script("S/D").reads_of("a") > 4, "the configured tag is read all along");
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fenced_node_sends_nothing_for_a_dynamic_tag_and_a_demoted_device_only_probes() {
    use std::sync::atomic::AtomicU64;
    let fence = Arc::new(AtomicU64::new(0)); // closed: the lease is not held
    let o = WorkerOptions { fence: Some(fence.clone()), ..opts() };
    let (s, reg) = setup_dynamic(vec![dyn_device("S/D", &[("X", "a.0")])], o);
    let w = &s.workers[0];
    w.start();
    reg.acquire("S/D", "d.1", Some(DType::Int32)).unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    {
        let sc = s.rig.script("S/D");
        assert_eq!(sc.connect_attempts.len(), 0, "a fenced node connects to nothing");
        assert!(sc.reads.is_empty(), "and reads nothing, the dynamic tag included");
    }
    assert!(dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::Stale), "no value, no good one");
    fence.store(u64::MAX, Ordering::SeqCst); // the lease is proven: now it reads
    eventually("the dynamic tag", 3.0, || {
        dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::Good)
    })
    .await;
    // the device stops answering: the dynamic reads fail like any other and the device is demoted
    {
        let mut sc = s.rig.script("S/D");
        sc.timeout_blocks.insert("a".into());
        sc.timeout_blocks.insert("d".into());
    }
    eventually("demotion", 5.0, || w.health("S/D").unwrap().state == State::Demoted).await;
    eventually("bad_comm", 3.0, || dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::BadComm))
        .await;
    let reads = s.rig.script("S/D").reads.len();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(s.rig.script("S/D").reads.len() <= reads + 4, "a demoted device is probed, not polled");
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_channel_worker_takes_the_wanted_set_from_the_registry() {
    let d = dyn_device("S/D", &[("X", "a.0")]);
    let (s, reg) = setup_dynamic(vec![d.clone()], opts());
    s.workers[0].start();
    reg.acquire("S/D", "d.1", Some(DType::Int32)).unwrap();
    eventually("the dynamic tag", 3.0, || {
        dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::Good)
    })
    .await;
    s.workers[0].stop().await;
    // a new worker over the same store and registry (a channel restart): the tag is read again without anybody asking
    let factory = s.rig.factory();
    let plans: IndexMap<String, Arc<DevicePlan>> =
        [("S/D".to_string(), Arc::new(plan_device(&d, &factory)))].into_iter().collect();
    let mut o = opts();
    o.dynamic = Some(reg.clone());
    let ch = Channel::new("S", vec![d]);
    let w2 = ChannelWorker::new(&ch, &plans, s.store.clone(), factory, o);
    let n = s.rig.script("S/D").good_reads.get("d").copied().unwrap_or(0);
    w2.start();
    eventually("reads by the new worker", 3.0, || {
        s.rig.script("S/D").good_reads.get("d").copied().unwrap_or(0) > n + 1
    })
    .await;
    assert!(dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::Good));
    w2.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dynamic_tag_is_never_scaled_and_stale_after_three_periods() {
    // a configured tag that has the dynamic key's name and a scale: the dynamic tag is not scaled by it
    let mut d = dyn_device("S/D", &[("d.1@int32", "a.0")]);
    d.tags[0].scale = Some(Box::new(Scale { raw_hi: 10.0, eng_hi: 100.0, ..Default::default() }));
    let (s, reg) = setup_dynamic(vec![d], opts());
    s.rig.script("S/D").constant.insert("d.1@int32".into(), Value::Int(1000));
    let w = &s.workers[0];
    w.start();
    reg.acquire("S/D", "d.1", Some(DType::Int32)).unwrap();
    eventually("the dynamic tag", 3.0, || {
        dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::Good)
    })
    .await;
    assert_eq!(dyn_value(&s, "S/D", "d.1@int32").unwrap().value, Some(Value::Int(1000)), "as the driver gave it");
    eventually("the configured tag", 3.0, || {
        s.store.get("S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::Good)
    })
    .await;
    assert_eq!(s.store.get("S/D", "d.1@int32").unwrap().value, Some(Value::Float(10000.0)), "scaled as before");
    // the device goes silent without an error: three periods later the value is stale
    s.rig.script("S/D").hang = true;
    eventually("stale", 5.0, || dyn_value(&s, "S/D", "d.1@int32").is_some_and(|t| t.quality == Quality::Stale)).await;
    w.stop().await;
}

/// D-780: `scale.dtype` is the type of the value the worker stores, so of every payload; what it cannot hold is bad_decode.
#[tokio::test(flavor = "multi_thread")]
async fn a_scaled_value_has_the_type_the_scale_names_or_is_bad_decode() {
    let mut d = device("S/D", &[("HALF", "a.0"), ("BIG", "a.1"), ("LIST", "a.2")]);
    for t in &mut d.tags {
        t.scale = Some(Box::new(Scale { raw_hi: 10.0, eng_hi: 5.0, dtype: Some(DType::Int16), ..Default::default() }));
    }
    let s = setup(vec![d]);
    {
        let mut sc = s.rig.script("S/D");
        sc.constant.insert("HALF".into(), Value::Int(5));
        sc.constant.insert("BIG".into(), Value::Int(100_000));
        sc.constant.insert("LIST".into(), Value::List(vec![Value::Int(3), Value::Int(7)]));
    }
    let snap = s.workers[0].read_once("S/D").await.unwrap();
    assert_eq!(snap["HALF"].value, Some(Value::Int(2)), "2.5 goes to the even number");
    assert_eq!(snap["HALF"].value.as_ref().unwrap().to_json().to_string(), "2", "an integer in a payload");
    assert_eq!((snap["BIG"].quality, &snap["BIG"].value), (Quality::BadDecode, &None));
    assert_eq!(snap["LIST"].value, Some(Value::List(vec![Value::Int(2), Value::Int(4)])), "1.5 and 3.5");
}
