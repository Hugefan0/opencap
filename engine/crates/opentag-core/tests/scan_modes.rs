//! The scan modes `demand` and `client` (#111, D-769): what a device is really asked, and when. The driver only counts.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use indexmap::IndexMap;

use opentag_core::client_rates::ClientRates;
use opentag_core::config::{Channel, DType, Device, ScanMode, Tag};
use opentag_core::driver::{Block, BlockRef, Driver, DriverError, DriverFactory, Plan, ReadResult};
use opentag_core::health::State;
use opentag_core::registry::{plan_device, DevicePlan};
use opentag_core::store::TagStore;
use opentag_core::value::{mono, now_utc, Quality, TagValue, Value};
use opentag_core::worker::{ChannelWorker, WorkerOptions};
use opentag_testkit::wait::eventually;

#[derive(Debug)]
struct Counted {
    key: String,
    tags: Vec<String>,
}

impl Block for Counted {
    fn tags(&self) -> &[String] {
        &self.tags
    }
    fn describe(&self) -> String {
        self.key.clone()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Every request of the device: the block and when it came.
#[derive(Default)]
struct Wire {
    reads: Vec<(String, f64)>,
    connects: usize,
    fails: bool,
}

struct Counter(Arc<Mutex<Wire>>, bool);

#[async_trait]
impl Driver for Counter {
    fn name(&self) -> &'static str {
        "counter"
    }
    /// One block for each part of the address before the dot.
    fn plan(&self, tags: &[&Tag]) -> Plan {
        let mut blocks: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for t in tags {
            blocks.entry(t.address.split('.').next().unwrap_or("").into()).or_default().push(t.name.clone());
        }
        let blocks = blocks.into_iter().map(|(key, tags)| Arc::new(Counted { key, tags }) as BlockRef).collect();
        Plan { blocks, ..Default::default() }
    }
    fn connected(&self) -> bool {
        self.1
    }
    async fn connect(&mut self) -> Result<(), DriverError> {
        self.0.lock().unwrap().connects += 1;
        self.1 = true;
        Ok(())
    }
    async fn close(&mut self) {
        self.1 = false;
    }
    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        let mut wire = self.0.lock().unwrap();
        wire.reads.push((block.describe(), mono()));
        if wire.fails {
            return Err(DriverError::Comm("no reply".into()));
        }
        let now = now_utc();
        Ok(block.tags().iter().map(|t| (t.clone(), TagValue::good(Value::Int(1), now))).collect())
    }
}

struct Rig {
    wire: Arc<Mutex<Wire>>,
    store: Arc<TagStore>,
    rates: Arc<ClientRates>,
    worker: Arc<ChannelWorker>,
}

impl Rig {
    fn new(device: Device) -> Self {
        let wire = Arc::new(Mutex::new(Wire::default()));
        let factory: DriverFactory = {
            let wire = wire.clone();
            Arc::new(move |_| Ok(Box::new(Counter(wire.clone(), false)) as Box<dyn Driver>))
        };
        let store = Arc::new(TagStore::new());
        let rates = ClientRates::new();
        let plans: IndexMap<String, Arc<DevicePlan>> =
            [(device.id.clone(), Arc::new(plan_device(&device, &factory)))].into_iter().collect();
        let channel = Channel { name: "S".into(), enabled: true, description: None, devices: vec![device] };
        let opts = WorkerOptions { client_rates: Some(rates.clone()), start_jitter: 0.0, ..Default::default() };
        let worker = ChannelWorker::new(&channel, &plans, store.clone(), factory, opts);
        Self { wire, store, rates, worker }
    }

    fn reads(&self, key: &str) -> usize {
        self.wire.lock().unwrap().reads.iter().filter(|(k, _)| k == key).count()
    }

    /// The time between the last two reads of a block.
    fn gap(&self, key: &str) -> f64 {
        let wire = self.wire.lock().unwrap();
        let mut at = wire.reads.iter().rev().filter(|(k, _)| k == key).map(|(_, t)| *t);
        match (at.next(), at.next()) {
            (Some(b), Some(a)) => b - a,
            _ => f64::NAN,
        }
    }

    fn quality(&self, tag: &str) -> Option<Quality> {
        self.store.get("S/D", tag).map(|t| t.quality)
    }
}

fn device(mode: ScanMode, scan_ms: i64, min_scan_ms: i64, tags: &[(&str, &str)]) -> Device {
    let tags = tags.iter().map(|(n, a)| Tag::new(n, a, DType::Int32)).collect();
    let mut d = Device::new("S/D", "S", "D", "counter", "192.0.2.1", 1, tags);
    (d.scan_mode, d.scan_ms, d.min_scan_ms, d.retries) = (mode, scan_ms, min_scan_ms, 0);
    d
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_on_demand_is_asked_only_what_somebody_asks_for() {
    let r = Rig::new(device(ScanMode::Demand, 20, 20, &[("A", "a.0"), ("B", "b.0")]));
    r.worker.start();
    assert!(!r.worker.awaiting_first_cycle("S/D"), "readiness does not wait for a cycle that never comes");
    // the same device, periodic, on the same clock: twenty cycles of it, and nothing of the other
    let periodic = Rig::new(device(ScanMode::Periodic, 20, 20, &[("A", "a.0")]));
    periodic.worker.start();
    eventually("twenty cycles of a periodic device", 60.0, || periodic.reads("a") >= 20).await;
    periodic.worker.stop().await;
    {
        let wire = r.wire.lock().unwrap();
        assert_eq!((wire.reads.len(), wire.connects), (0, 0));
    }
    let status = r.worker.device_status("S/D").unwrap();
    assert_eq!((status.last_error, status.scanned_tags), (None, 0), "it is not a fault that nothing is read");

    let snapshot = r.worker.read_once("S/D").await.unwrap();
    assert_eq!(snapshot.get("A").unwrap().quality, Quality::Good);
    assert_eq!(r.worker.device_status("S/D").unwrap().state, State::Ok);
    // the value is no longer fresh after three times the rate, as for any other device, and nobody reads it again
    eventually("a stale value", 60.0, || r.quality("A") == Some(Quality::Stale)).await;
    assert_eq!((r.reads("a"), r.reads("b")), (1, 1));
    r.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_on_demand_is_never_demoted_and_answers_as_soon_as_it_can() {
    let r = Rig::new(device(ScanMode::Demand, 1000, 1000, &[("A", "a.0")]));
    r.worker.start();
    r.wire.lock().unwrap().fails = true;
    for _ in 0..5 {
        r.worker.read_once("S/D").await.unwrap();
    }
    assert_eq!(r.worker.device_status("S/D").unwrap().state, State::Offline);
    assert_eq!(r.quality("A"), Some(Quality::BadComm));
    r.wire.lock().unwrap().fails = false;
    r.worker.read_once("S/D").await.unwrap();
    assert_eq!(r.worker.device_status("S/D").unwrap().state, State::Ok);
    r.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_block_follows_its_fastest_client_down_to_min_scan_ms_and_goes_back() {
    let r = Rig::new(device(ScanMode::Client, 1500, 100, &[("A", "a.0"), ("B", "b.0")]));
    r.worker.start();
    eventually("the first cycle", 60.0, || r.reads("b") == 1).await;
    let holder = r.rates.holder();
    // far below min_scan_ms: the device sees min_scan_ms
    holder.set(1, &"S/D".into(), &"A".into(), 1.0);
    let (t0, a0) = (mono(), r.reads("a"));
    eventually("twenty reads of the watched block", 60.0, || r.reads("a") >= a0 + 20).await;
    let (secs, a, b) = (mono() - t0, r.reads("a") - a0, r.reads("b"));
    assert!(a as f64 <= secs / 0.1 + 2.0, "{a} reads in {secs:.2} s is faster than min_scan_ms");
    assert!(b as f64 <= secs / 1.5 + 3.0, "the block nobody watches keeps scan_ms: {b} reads in {secs:.2} s");
    // the client leaves: back to scan_ms, though not at once
    holder.remove(1);
    eventually("the block to be read at scan_ms again", 60.0, || r.gap("a") > 1.2).await;
    assert_eq!(r.quality("A"), Some(Quality::Good));
    r.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_asks_for_less_slows_the_device_down_and_the_value_stays_good() {
    // three times scan_ms is 0.3 s: at a read every 1.5 s the value would be stale most of the time with the old limit
    let r = Rig::new(device(ScanMode::Client, 100, 100, &[("A", "a.0"), ("B", "b.0")]));
    r.worker.start();
    let holder = r.rates.holder();
    holder.set(1, &"S/D".into(), &"A".into(), 1500.0);
    eventually("the slower rate", 60.0, || r.gap("a") > 1.2).await;
    let (a, mut bad) = (r.reads("a"), HashSet::new());
    eventually("three more reads", 60.0, || {
        bad.extend(r.quality("A").filter(|q| *q != Quality::Good));
        r.reads("a") >= a + 3
    })
    .await;
    assert!(bad.is_empty(), "{bad:?}");
    // a second, faster one: at once
    holder.set(2, &"S/D".into(), &"A".into(), 200.0);
    eventually("the faster rate", 60.0, || r.gap("a") < 0.5).await;
    r.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tag_with_a_rate_of_its_own_keeps_it_whatever_a_client_asks() {
    let mut d = device(ScanMode::Client, 1000, 50, &[("Free", "f.0"), ("Same", "s.0"), ("Own", "o.0")]);
    d.tags[1].scan_ms = Some(1000);
    d.tags[2].scan_ms = Some(2000);
    let r = Rig::new(d);
    let holder = r.rates.holder();
    for (i, tag) in ["Free", "Same", "Own"].into_iter().enumerate() {
        holder.set(i as u64, &"S/D".into(), &tag.into(), 50.0);
    }
    let t0 = mono();
    r.worker.start();
    eventually("the tag without a rate at 50 ms", 60.0, || r.reads("f") >= 30).await;
    let secs = mono() - t0;
    assert!(r.reads("s") as f64 <= secs + 2.0, "{}", r.reads("s"));
    assert!(r.reads("o") as f64 <= secs / 2.0 + 2.0, "{}", r.reads("o"));
    r.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_different_rates_make_few_schedule_slots_and_every_block_is_read() {
    let names: Vec<String> = (0..60).map(|i| format!("T{i}")).collect();
    let tags: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), n.as_str())).collect();
    let r = Rig::new(device(ScanMode::Client, 60_000, 20, &tags));
    let holder = r.rates.holder();
    for (i, n) in names.iter().enumerate() {
        holder.set(i as u64, &"S/D".into(), &n.as_str().into(), 21.0 + 7.0 * i as f64);
    }
    r.worker.start();
    eventually("every block three times", 60.0, || names.iter().all(|n| r.reads(n) >= 3)).await;
    r.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_hundred_thousand_tags_follow_their_clients() {
    let names: Vec<(String, String)> = (0..200_000).map(|i| (format!("T{i}"), format!("b{}.{i}", i / 100))).collect();
    let tags: Vec<(&str, &str)> = names.iter().map(|(n, a)| (n.as_str(), a.as_str())).collect();
    let r = Rig::new(device(ScanMode::Client, 3_600_000, 500, &tags));
    let device: Arc<str> = "S/D".into();
    r.worker.start();
    eventually("the first cycle", 120.0, || !r.worker.awaiting_first_cycle("S/D")).await;
    assert_eq!(r.wire.lock().unwrap().reads.len(), 2000);
    let holder = r.rates.holder();
    for (i, (n, _)) in names.iter().enumerate() {
        holder.set(i as u64, &device, &n.as_str().into(), 500.0);
    }
    eventually("every block at the new rate", 120.0, || r.wire.lock().unwrap().reads.len() >= 6000).await;
    assert!(["b0", "b999", "b1999"].iter().all(|b| r.reads(b) >= 2));
    drop(holder);
    assert_eq!(r.rates.count(), 0);
    r.worker.stop().await;
}

#[test]
fn the_estimate_counts_nothing_for_demand_and_says_what_clients_can_cause() {
    let factory: DriverFactory = Arc::new(|_| Ok(Box::new(Counter(Arc::default(), false)) as Box<dyn Driver>));
    let load = |mode| {
        let mut d = device(mode, 1000, 100, &[("A", "a.0"), ("B", "b.0")]);
        d.tags[1].scan_ms = Some(2000);
        let plan = plan_device(&d, &factory);
        (plan.est_load(10.0), plan.client_load(10.0))
    };
    assert_eq!(load(ScanMode::Periodic), (0.015, None));
    assert_eq!(load(ScanMode::Demand), (0.0, None));
    // one request every 100 ms and one every 2 s
    let (quiet, most) = load(ScanMode::Client);
    assert_eq!(quiet, 0.015);
    assert!((most.unwrap() - 0.105).abs() < 1e-9, "{most:?}");
}
