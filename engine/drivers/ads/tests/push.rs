//! `update_mode: subscribe` (D-497): the driver under the channel worker against the testkit's TwinCAT device, with a scan
//! period far longer than any wait here (60 s unless a test says otherwise), so a value that arrives did not come from a
//! scan. Every test ends by checking what reached the device: only ReadDeviceInfo, Read, ReadState and the two
//! notification commands, nothing that writes (`clean`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value as Json};

use opentag_core::config::{Channel, DType, Device, Tag};
use opentag_core::driver::{Driver, DriverFactory, SubscribeGroup, SubscribeRequest};
use opentag_core::push::PushQueue;
use opentag_core::registry::plan_device;
use opentag_core::store::{Change, ChangeReceiver, TagStore};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_core::worker::{ChannelWorker, WorkerOptions};
use opentag_driver_ads::AdsDriver;
use opentag_testkit::ads::*;
use opentag_testkit::wait::eventually;
use opentag_testkit::{AdsOptions, AdsSim, SimField, SimSymbol, SimType};

const G: u32 = GROUP_DATA;
const T0_MS: u64 = 1_767_323_045_678;
/// A scan period no test waits for.
const LONG_SCAN_MS: i64 = 60_000;
const DEV: &str = "PLC/P1";

fn t(ms: u64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms as i64).unwrap()
}

/// MAIN with a counter, a real, a pump structure, an array, a global string, a flag and a big number, and memory areas.
async fn plc() -> AdsSim {
    let sim = AdsSim::start(AdsOptions::default()).await.unwrap();
    sim.add_symbol(SimSymbol::new("MAIN.nCounter", "UDINT", G, 0, 4, ADST_UINT32).comment("scan counter"));
    sim.add_symbol(SimSymbol::new("MAIN.rTemp", "REAL", G, 4, 4, ADST_REAL32));
    sim.add_symbol(SimSymbol::new("MAIN.iNeg", "INT", G, 8, 2, ADST_INT16));
    sim.add_symbol(SimSymbol::new("MAIN.stPump", "ST_Pump", G, 16, 12, ADST_BIGTYPE));
    sim.add_symbol(SimSymbol::new("MAIN.aLevels", "ARRAY [1..3] OF INT", G, 32, 6, ADST_BIGTYPE));
    sim.add_symbol(SimSymbol::new("GVL.sName", "STRING(20)", G, 48, 21, ADST_STRING));
    sim.add_symbol(SimSymbol::new("GVL.bRunning", "BOOL", G, 72, 1, ADST_BIT));
    sim.add_symbol(SimSymbol::new("GVL.lBig", "ULINT", G, 80, 8, ADST_UINT64));
    sim.add_type(SimType::structure(
        "ST_Pump",
        12,
        vec![
            SimField::new("rSpeed", "REAL", 0, 4, ADST_REAL32),
            SimField::new("bOn", "BOOL", 4, 1, ADST_BIT),
            SimField::new("nStarts", "UINT", 6, 2, ADST_UINT16),
        ],
    ));
    sim.add_type(SimType::array("ARRAY [1..3] OF INT", "INT", 6, &[(1, 3)]));
    sim.set_u32(G, 0, 123_456);
    sim.set_f32(G, 4, 21.5);
    sim.set_memory(G, 8, &(-7i16).to_le_bytes());
    sim.set_f32(G, 16, 1450.0);
    sim.set_memory(G, 20, &[1]);
    sim.set_u16(G, 22, 12);
    for (i, v) in [310u16, 295, 280].iter().enumerate() {
        sim.set_u16(G, 32 + 2 * i as u32, *v);
    }
    sim.set_string(G, 48, "Line 1", 21);
    sim.set_memory(G, 72, &[1]);
    sim.set_memory(G, 80, &u64::MAX.to_le_bytes());
    sim.set_memory(GROUP_MEMORY, 0, &[0; 64]);
    sim.set_u16(GROUP_MEMORY, 10, 0x1234);
    sim.set_f32(GROUP_MEMORY, 12, 2.5);
    sim.set_memory(GROUP_MEMORY, 16, &[0b0000_1010]);
    sim.set_string(GROUP_MEMORY, 20, "hello", 12);
    sim
}

type TagSpec<'a> = (&'a str, &'a str, DType, Option<Vec<u32>>);

fn device(port: u16, tags: &[TagSpec], params: Json, scan_ms: i64, timeout_ms: i64) -> Device {
    let tags: Vec<Tag> = tags.iter().map(|(n, a, d, arr)| Tag { array: arr.clone(), ..Tag::new(n, a, *d) }).collect();
    let mut d = Device::new(DEV, "PLC", "P1", "ads", "127.0.0.1", i64::from(port), tags);
    (d.scan_ms, d.min_scan_ms, d.timeout_ms, d.retries) = (scan_ms, scan_ms.min(100), timeout_ms, 0);
    d.demote_after = 1000;
    d.params.insert("ams_net_id".into(), json!("127.0.0.1.1.1"));
    d.params.insert("update_mode".into(), json!("subscribe"));
    for (k, v) in params.as_object().unwrap() {
        d.params.insert(k.clone(), v.clone());
    }
    d
}

fn opts() -> WorkerOptions {
    WorkerOptions {
        start_jitter: 0.0,
        backoff_base_s: 0.05,
        backoff_max_s: 0.3,
        stats_interval_s: 0.0,
        ..Default::default()
    }
}

struct Rig {
    sim: AdsSim,
    store: Arc<TagStore>,
    worker: Arc<ChannelWorker>,
}

impl Rig {
    fn get(&self, tag: &str) -> TagValue {
        self.store.get(DEV, tag).expect("a registered tag")
    }

    fn num(&self, tag: &str) -> Option<f64> {
        let v = self.get(tag);
        match (v.quality, v.value) {
            (Quality::Good, Some(Value::Int(n))) => Some(n as f64),
            (Quality::Good, Some(Value::UInt(n))) => Some(n as f64),
            (Quality::Good, Some(Value::Float(f))) => Some(f),
            _ => None,
        }
    }

    fn live(&self) -> bool {
        self.worker.device_status(DEV).and_then(|s| s.push).is_some_and(|p| p.live)
    }

    fn push_status(&self) -> opentag_core::worker::PushStatus {
        self.worker.device_status(DEV).and_then(|s| s.push).expect("a device on the push path")
    }

    async fn stop(&self) {
        self.worker.stop().await;
    }

    fn rx(&self) -> ChangeReceiver {
        self.store.subscribe("test")
    }

    /// Only what a read-only client sends reached the device, whatever the test was about.
    fn clean(&self) {
        let c = self.sim.counters();
        assert_eq!(c.forbidden(), 0, "nothing that writes or restarts a PLC reached it: {c:?}");
        assert_eq!(c.misrouted, 0, "{c:?}");
        let commands = self.sim.commands();
        assert!(
            commands.keys().all(|k| [1u16, 2, 4, 6, 7].contains(k)),
            "only commands 1, 2, 4, 6 and 7: {commands:?}"
        );
        assert!(self.sim.requests().iter().all(|r| [1, 2, 4, 6, 7].contains(&r.command)), "{:?}", self.sim.requests());
    }
}

async fn start(tags: &[TagSpec<'_>], params: Json, prepare: impl FnOnce(&AdsSim)) -> Rig {
    start_with(tags, params, prepare, LONG_SCAN_MS, 1000, opts()).await
}

async fn start_with(
    tags: &[TagSpec<'_>],
    params: Json,
    prepare: impl FnOnce(&AdsSim),
    scan_ms: i64,
    timeout_ms: i64,
    options: WorkerOptions,
) -> Rig {
    let sim = plc().await;
    prepare(&sim);
    let device = device(sim.port(), tags, params, scan_ms, timeout_ms);
    let factory: DriverFactory = Arc::new(|d| Ok(Box::new(AdsDriver::new(d)?) as Box<dyn Driver>));
    let plans = [(device.id.clone(), Arc::new(plan_device(&device, &factory)))].into_iter().collect();
    let channel = Channel { name: "PLC".into(), enabled: true, description: None, devices: vec![device] };
    let store = Arc::new(TagStore::new());
    let worker = ChannelWorker::new(&channel, &plans, store.clone(), factory, options);
    worker.start();
    Rig { sim, store, worker }
}

async fn live(rig: &Rig) {
    eventually("the subscription", 10.0, || rig.live()).await;
}

/// Every update of `tag` the bus carried since `rx` was made, in order.
fn changes_of(rx: &mut ChangeReceiver, tag: &str, into: &mut Vec<TagValue>) {
    while let Ok(change) = rx.try_recv() {
        let Change::Batch(batch) = change else { panic!("the test fell behind the change bus") };
        into.extend(batch.iter().filter(|(name, _)| *name == tag).map(|(_, tv)| tv.clone()));
    }
}

fn padded(text: &str, len: usize) -> Vec<u8> {
    let mut b = text.as_bytes().to_vec();
    b.resize(len, 0);
    b
}

fn ints(values: &[TagValue]) -> Vec<i64> {
    values
        .iter()
        .map(|v| match v.value {
            Some(Value::Int(n)) => n,
            ref other => panic!("{other:?}"),
        })
        .collect()
}

const BASIC: &[TagSpec] = &[
    ("Counter", "MAIN.nCounter", DType::Uint32, None),
    ("Temp", "MAIN.rTemp", DType::Float32, None),
    ("Word", "0x4020:10", DType::Uint16, None),
    ("Speed", "MAIN.stPump.rSpeed", DType::Float64, None),
];

#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_in_the_store_long_before_the_next_scan_with_the_plcs_own_time() {
    let rig = start(BASIC, json!({}), |_| {}).await;
    live(&rig).await;
    eventually("the initial values", 5.0, || rig.num("Counter") == Some(123_456.0) && rig.num("Word") == Some(4660.0))
        .await;
    let push = rig.push_status();
    assert_eq!((push.subscribed_tags, push.refused.len()), (4, 0), "{push:?}");
    let c = rig.sim.counters();
    assert_eq!(c.add_notification, 4, "one notification for each place: {c:?}");
    let reads = c.read;

    rig.sim.set_memory_at(G, 0, &777u32.to_le_bytes(), T0_MS);
    let took = eventually("the change", 5.0, || rig.num("Counter") == Some(777.0)).await;
    assert!(took < Duration::from_millis(1500), "took {took:?} with a scan every minute");
    assert_eq!(rig.get("Counter").source_ts, Some(t(T0_MS)), "the PLC's own time of the change");
    rig.sim.set_memory_at(GROUP_MEMORY, 10, &0x4321u16.to_le_bytes(), T0_MS + 5);
    eventually("the word", 5.0, || rig.num("Word") == Some(0x4321 as f64)).await;
    assert_eq!(rig.get("Word").source_ts, Some(t(T0_MS + 5)));
    assert_eq!(rig.sim.counters().read, reads, "no Read after the subscription was made: nothing was polled");
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_notified_value_is_the_value_a_read_gives_for_every_kind_of_tag() {
    let tags: Vec<TagSpec> = vec![
        ("Counter", "MAIN.nCounter", DType::Uint32, None),
        ("Temp", "MAIN.rTemp", DType::Float32, None),
        ("TempWide", "MAIN.rTemp", DType::Float64, None),
        ("Neg", "MAIN.iNeg", DType::Int16, None),
        ("NegWide", "MAIN.iNeg", DType::Int64, None),
        ("Speed", "MAIN.stPump.rSpeed", DType::Float64, None),
        ("On", "MAIN.stPump.bOn", DType::Bool, None),
        ("Starts", "MAIN.stPump.nStarts", DType::Uint16, None),
        ("Level2", "MAIN.aLevels[2]", DType::Int32, None),
        ("Levels", "MAIN.aLevels", DType::Int16, Some(vec![3])),
        ("Name", "GVL.sName", DType::String, None),
        ("Running", "GVL.bRunning", DType::Bool, None),
        ("Big", "GVL.lBig", DType::Uint64, None),
        ("Word", "0x4020:10", DType::Uint16, None),
        ("Real", "0x4020:12", DType::Float32, None),
        ("Bit", "0x4020:16.3", DType::Bool, None),
        ("Text", "0x4020:20#12", DType::String, None),
        ("Abs", "%MW10", DType::Uint16, None),
        ("Bad", "MAIN.nMissing", DType::Uint32, None),
        ("Struct", "MAIN.stPump", DType::Uint32, None),
    ];
    let rig = start(&tags, json!({}), |_| {}).await;
    live(&rig).await;
    // a polled driver on the same device
    let mut polled = AdsDriver::new(&{
        let mut d = device(rig.sim.port(), &tags, json!({}), 1000, 1000);
        d.params.remove("update_mode");
        d
    })
    .unwrap();
    polled.connect().await.unwrap();
    let refs: Vec<Tag> = tags.iter().map(|(n, a, d, arr)| Tag { array: arr.clone(), ..Tag::new(n, a, *d) }).collect();
    let refs: Vec<&Tag> = refs.iter().collect();
    let plan = polled.plan(&refs);
    let mut want = std::collections::HashMap::new();
    for b in &plan.blocks {
        want.extend(polled.read(b.as_ref()).await.unwrap());
    }
    // the two tags no PLC variable can serve are bad when read and are polled by a subscribed device
    let refused = rig.push_status().refused;
    assert_eq!(refused.keys().map(String::as_str).collect::<Vec<_>>(), ["Bad", "Struct"], "{refused:?}");
    assert!(refused["Bad"].contains("nMissing"), "{refused:?}");
    for (name, ..) in &tags {
        if refused.contains_key(*name) {
            continue;
        }
        eventually(name, 5.0, || rig.get(name).value == want[*name].value).await;
        let got = rig.get(name);
        assert_eq!(
            (got.quality, &got.value),
            (want[*name].quality, &want[*name].value),
            "{name}: pushed and read differ"
        );
    }
    // the same after a change, of values of every size
    rig.sim.change_batch(&[
        (G, 8, 300i16.to_le_bytes().to_vec(), T0_MS),
        (G, 20, vec![0], T0_MS),
        (G, 36, 9u16.to_le_bytes().to_vec(), T0_MS),
        (G, 48, padded("Line 2", 21), T0_MS),
        (GROUP_MEMORY, 16, vec![0], T0_MS),
        (GROUP_MEMORY, 20, padded("bye", 12), T0_MS),
    ]);
    eventually("the changes", 5.0, || rig.get("Name").value == Some(Value::Str("Line 2".into()))).await;
    for (name, ..) in &tags {
        if refused.contains_key(*name) {
            continue;
        }
        let r = polled
            .read(plan.blocks.iter().find(|b| b.tags().contains(&name.to_string())).unwrap().as_ref())
            .await
            .unwrap();
        eventually(name, 5.0, || rig.get(name).value == r[*name].value).await;
        assert_eq!(rig.get(name).quality, r[*name].quality, "{name}");
    }
    assert_eq!(rig.get("Levels").value, Some(Value::List(vec![Value::Int(310), Value::Int(295), Value::Int(9)])));
    assert_eq!(rig.get("Bit").value, Some(Value::Bool(false)));
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn several_stamps_and_samples_in_one_frame_arrive_in_order_each_with_its_time() {
    let rig = start(BASIC, json!({}), |_| {}).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.num("Counter") == Some(123_456.0)).await;
    let mut rx = rig.rx();
    let frames = rig.sim.frames_sent();
    // five changes in one frame: three stamps, the first holds two samples of the counter and one of the temperature
    rig.sim.change_batch(&[
        (G, 0, 1u32.to_le_bytes().to_vec(), T0_MS + 1),
        (G, 4, 30.5f32.to_le_bytes().to_vec(), T0_MS + 1),
        (G, 0, 2u32.to_le_bytes().to_vec(), T0_MS + 1),
        (G, 0, 3u32.to_le_bytes().to_vec(), T0_MS + 2),
        (G, 0, 4u32.to_le_bytes().to_vec(), T0_MS + 4),
    ]);
    eventually("the last", 5.0, || rig.num("Counter") == Some(4.0)).await;
    assert_eq!(rig.sim.frames_sent(), frames + 1, "all of it in one DeviceNotification");
    let mut seen = Vec::new();
    changes_of(&mut rx, "Counter", &mut seen);
    assert_eq!(ints(&seen), [1, 2, 3, 4], "every sample of the frame, in order, two of them under the first stamp");
    assert_eq!(
        seen.iter().map(|v| v.source_ts.unwrap()).collect::<Vec<_>>(),
        [t(T0_MS + 1), t(T0_MS + 1), t(T0_MS + 2), t(T0_MS + 4)]
    );
    assert_eq!(rig.num("Temp"), Some(30.5));
    assert_eq!(rig.get("Temp").source_ts, Some(t(T0_MS + 1)));
    // separate frames: every one of them is a store update of its own, in order
    let mut rx = rig.rx();
    for n in 10..20u32 {
        rig.sim.set_memory_at(G, 0, &n.to_le_bytes(), T0_MS + 100 + u64::from(n));
    }
    eventually("the last of ten", 5.0, || rig.num("Counter") == Some(19.0)).await;
    let mut seen = Vec::new();
    changes_of(&mut rx, "Counter", &mut seen);
    assert_eq!(ints(&seen), (10..20).collect::<Vec<i64>>());
    assert!(seen.windows(2).all(|w| w[0].source_ts < w[1].source_ts));
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_notification_that_arrives_while_a_read_waits_for_its_answer_is_delivered_and_the_answer_is_the_answer() {
    let sim = plc().await;
    let tags: Vec<TagSpec> =
        vec![("Counter", "MAIN.nCounter", DType::Uint32, None), ("Temp", "MAIN.rTemp", DType::Float32, None)];
    let mut d = AdsDriver::new(&device(sim.port(), &tags, json!({}), LONG_SCAN_MS, 3000)).unwrap();
    d.connect().await.unwrap();
    let list: Vec<Tag> = tags.iter().map(|(n, a, dt, _)| Tag::new(n, a, *dt)).collect();
    let refs: Vec<&Tag> = list.iter().collect();
    let plan = d.plan(&refs);
    assert!(plan.blocks.iter().all(|b| b.subscribed()));
    let q = PushQueue::new(1024);
    let request =
        SubscribeRequest { groups: vec![SubscribeGroup { rate_ms: LONG_SCAN_MS, blocks: plan.blocks.clone() }] };
    d.subscribe(&request, q.open()).await.unwrap();
    let initial = q.take();
    // the current value of each tag, by the Read the subscription makes and by the PLC's first notification
    let mut tags: Vec<&str> = initial.iter().map(|u| u.tag.as_str()).collect();
    tags.sort();
    tags.dedup();
    assert_eq!(tags, ["Counter", "Temp"], "{initial:?}");
    // every answer takes 400 ms; the PLC changes the counter 100 ms into the read
    sim.set_delay_ms(400);
    let started = Instant::now();
    let (answer, early) = tokio::join!(d.read(plan.blocks[0].as_ref()), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        sim.set_u32(G, 0, 5555);
        tokio::time::sleep(Duration::from_millis(150)).await;
        (started.elapsed(), q.take())
    });
    let (at, updates) = early;
    assert!(at < Duration::from_millis(390), "the notification was handled while the read still waited: {at:?}");
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!((updates[0].tag.as_str(), updates[0].value.value.clone()), ("Counter", Some(Value::Int(5555))));
    // the answer is the answer to the read (the value when the PLC served it), not the notification
    let answer = answer.unwrap();
    assert_eq!(answer["Counter"].value, Some(Value::Int(123_456)));
    assert_eq!(answer["Temp"].value, Some(Value::Float(21.5)));
    assert!(started.elapsed() >= Duration::from_millis(400));
    sim.set_delay_ms(0);
    // and the connection is fine afterwards, in both directions
    sim.set_u32(G, 0, 6);
    let t0 = Instant::now();
    while q.is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(q.take()[0].value.value, Some(Value::Int(6)));
    assert_eq!(d.read(plan.blocks[0].as_ref()).await.unwrap()["Counter"].value, Some(Value::Int(6)));
    d.close().await;
    assert!(sim.notifications().is_empty(), "closed: the notifications are deleted");
    assert_eq!(sim.counters().forbidden(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_place_the_plc_refuses_stays_polled_with_the_reason_in_the_status() {
    let rig = start_with(
        BASIC,
        json!({}),
        |sim| {
            // the PLC will not notify the real variable: access not permitted
            sim.refuse_notification_at(G, 4, 0x704);
        },
        300,
        1000,
        opts(),
    )
    .await;
    live(&rig).await;
    let push = rig.push_status();
    assert_eq!(push.subscribed_tags, 3, "{push:?}");
    assert_eq!(push.refused.keys().map(String::as_str).collect::<Vec<_>>(), ["Temp"]);
    assert!(push.refused["Temp"].contains("reading or writing not permitted"), "{push:?}");
    assert!(push.refused["Temp"].contains("polled"), "{push:?}");
    eventually("the polled tag", 5.0, || rig.num("Temp") == Some(21.5)).await;
    // the polled tag follows at the scan rate, the notified ones at once
    rig.sim.set_f32(G, 4, 22.5);
    rig.sim.set_u32(G, 0, 99);
    eventually("the notified tag", 1.0, || rig.num("Counter") == Some(99.0)).await;
    eventually("the polled tag's next scan", 5.0, || rig.num("Temp") == Some(22.5)).await;
    // the polled tag is read by symbol and the notified ones are not read again
    let reads: Vec<_> = rig.sim.memory_reads().into_iter().filter(|r| r.group == G).collect();
    assert!(
        reads.iter().skip(1).all(|r| (r.offset, r.length) == (4, 4)),
        "only the refused place is polled: {reads:?}"
    );
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plc_that_runs_out_of_handles_leaves_the_rest_polled_and_is_not_asked_again() {
    let tags: Vec<TagSpec> = vec![
        ("A", "0x4020:0", DType::Uint16, None),
        ("B", "0x4020:2", DType::Uint16, None),
        ("C", "0x4020:4", DType::Uint16, None),
        ("D", "0x4020:6", DType::Uint16, None),
        ("E", "0x4020:8", DType::Uint16, None),
    ];
    let rig = start_with(&tags, json!({}), |sim| sim.set_max_notifications(Some(2)), 300, 1000, opts()).await;
    live(&rig).await;
    let push = rig.push_status();
    assert_eq!(push.subscribed_tags, 2, "{push:?}");
    assert_eq!(push.refused.len(), 3, "{push:?}");
    assert!(
        push.refused.values().all(|why| why.contains("no more notification handles") && why.contains("polled")),
        "{push:?}"
    );
    let c = rig.sim.counters();
    assert_eq!(c.add_notification, 3, "two taken, one refused, and the others not asked: {c:?}");
    assert_eq!(rig.sim.notifications().len(), 2);
    // all five follow: two by notification, three by their scan
    rig.sim.change_batch(&[
        (GROUP_MEMORY, 0, 11u16.to_le_bytes().to_vec(), T0_MS),
        (GROUP_MEMORY, 8, 55u16.to_le_bytes().to_vec(), T0_MS),
    ]);
    eventually("the notified tag", 1.0, || rig.num("A") == Some(11.0)).await;
    eventually("the polled tag", 5.0, || rig.num("E") == Some(55.0)).await;
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plc_without_notifications_is_polled_and_asked_once() {
    let rig = start_with(BASIC, json!({}), |sim| sim.refuse_notifications(true), 300, 1000, opts()).await;
    live(&rig).await;
    let push = rig.push_status();
    assert_eq!((push.subscribed_tags, push.refused.len()), (0, 4), "{push:?}");
    assert!(push.refused.values().all(|w| w.contains("service not supported")), "{push:?}");
    eventually("polled values", 5.0, || rig.num("Counter") == Some(123_456.0)).await;
    rig.sim.set_u32(G, 0, 5);
    eventually("the next scan", 5.0, || rig.num("Counter") == Some(5.0)).await;
    assert_eq!(rig.sim.counters().add_notification, 1, "{:?}", rig.sim.counters());
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn too_large_a_variable_stays_polled_and_arrays_and_strings_are_notified() {
    let tags: Vec<TagSpec> = vec![
        ("Levels", "MAIN.aLevels", DType::Int16, Some(vec![3])),
        ("Name", "GVL.sName", DType::String, None),
        ("Counter", "MAIN.nCounter", DType::Uint32, None),
        ("Text", "0x4020:20#12", DType::String, None),
    ];
    // a notification here may carry 12 bytes: the 21 bytes of the name are too many, the array of 6 and the text are not
    let rig = start_with(&tags, json!({"notify_max_bytes": 12}), |_| {}, 300, 1000, opts()).await;
    live(&rig).await;
    let push = rig.push_status();
    assert_eq!(push.refused.keys().map(String::as_str).collect::<Vec<_>>(), ["Name"], "{push:?}");
    assert!(push.refused["Name"].contains("21 bytes") && push.refused["Name"].contains("notify_max_bytes"), "{push:?}");
    eventually("values", 5.0, || {
        rig.get("Name").quality == Quality::Good && rig.get("Levels").quality == Quality::Good
    })
    .await;
    rig.sim.change_batch(&[
        (G, 32, 1u16.to_le_bytes().to_vec(), T0_MS),
        (G, 36, 3u16.to_le_bytes().to_vec(), T0_MS),
        (GROUP_MEMORY, 20, padded("changed", 12), T0_MS),
    ]);
    eventually("the array", 1.0, || {
        rig.get("Levels").value == Some(Value::List(vec![Value::Int(1), Value::Int(295), Value::Int(3)]))
    })
    .await;
    eventually("the string", 1.0, || rig.get("Text").value == Some(Value::Str("changed".into()))).await;
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clean_stop_deletes_every_notification_and_a_reload_leaves_none_behind() {
    let rig = start(BASIC, json!({}), |_| {}).await;
    live(&rig).await;
    assert_eq!(rig.sim.notifications().len(), 4);
    rig.stop().await;
    let c = rig.sim.counters();
    assert_eq!((c.add_notification, c.delete_notification), (4, 4), "{c:?}");
    assert!(rig.sim.notifications().is_empty(), "{:?}", rig.sim.notifications());
    rig.clean();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_is_made_again_and_the_notifications_are_added_again() {
    let rig = start(BASIC, json!({}), |_| {}).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.num("Counter") == Some(123_456.0)).await;
    rig.sim.disconnect_clients();
    // the worker is told at once (the receive task saw the connection end), not at the next scan a minute away
    eventually("the notifications again", 5.0, || {
        rig.sim.counters().add_notification >= 8 && rig.sim.notifications().len() == 4
    })
    .await;
    live(&rig).await;
    rig.sim.set_u32(G, 0, 31337);
    let took = eventually("a change on the new connection", 5.0, || rig.num("Counter") == Some(31337.0)).await;
    assert!(took < Duration::from_millis(1500), "{took:?}");
    assert_eq!(rig.sim.open_connections(), 1, "the old connection is gone");
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plc_that_restarts_and_whose_router_forgot_the_handles_gets_them_added_again() {
    let rig = start(BASIC, json!({"keepalive_s": 1}), |_| {}).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.num("Counter") == Some(123_456.0)).await;
    // the runtime stops and starts again: the router forgot the notifications, the connection stayed
    rig.sim.set_ads_state(6);
    rig.sim.forget_notifications();
    eventually("the state check to see it", 6.0, || rig.sim.counters().add_notification >= 8).await;
    // and runs again: that is a change of state too, and the notifications are made once more
    let asked = rig.sim.counters().read_state;
    rig.sim.set_ads_state(5);
    eventually("the keep-alive to look at the state three times", 10.0, || rig.sim.counters().read_state >= asked + 3)
        .await;
    live(&rig).await;
    eventually("the notifications of the running PLC", 8.0, || rig.sim.notifications().len() == 4).await;
    rig.sim.set_u32(G, 0, 424_242);
    eventually("a change after the restart", 3.0, || rig.num("Counter") == Some(424_242.0)).await;
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_router_that_stopped_reporting_is_found_by_the_check_read_and_the_notifications_are_added_again() {
    // no state change, no closed connection: the handles are just gone
    let rig = start(BASIC, json!({"notify_check_s": 1, "keepalive_s": 0}), |_| {}).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.num("Counter") == Some(123_456.0)).await;
    rig.sim.forget_notifications();
    rig.sim.set_u32(G, 0, 2024);
    // the check read delivers the value that no notification reported ...
    let took = eventually("the value, found by the check", 5.0, || rig.num("Counter") == Some(2024.0)).await;
    assert!(took >= Duration::from_millis(100), "{took:?}");
    // ... and, when no notification follows it, the subscription is made again
    eventually("the notifications again", 8.0, || rig.sim.notifications().len() == 4).await;
    assert!(rig.sim.counters().add_notification >= 8);
    rig.sim.set_u32(G, 0, 2025);
    eventually("a notified change", 3.0, || rig.num("Counter") == Some(2025.0)).await;
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_working_subscription_is_not_taken_for_a_dead_one_by_the_check_read() {
    // values change all the time and the checks run every second: nothing is added again
    let rig = start(BASIC, json!({"notify_check_s": 1, "keepalive_s": 1}), |_| {}).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.num("Counter") == Some(123_456.0)).await;
    let t0 = Instant::now();
    let mut n = 1u32;
    while t0.elapsed() < Duration::from_millis(3500) {
        rig.sim.set_u32(G, 0, n);
        n += 1;
        tokio::time::sleep(Duration::from_millis(7)).await;
    }
    eventually("the last value", 3.0, || rig.num("Counter") == Some(f64::from(n - 1))).await;
    let c = rig.sim.counters();
    assert_eq!(c.add_notification, 4, "never added again: {c:?}");
    assert!(c.read_state >= 3, "the keep-alive ran: {c:?}");
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_symbol_version_change_looks_the_symbols_up_again_and_notifies_the_new_place() {
    let rig = start(BASIC, json!({"symbol_check_s": 1}), |_| {}).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.num("Counter") == Some(123_456.0)).await;
    // an online change moves the counter
    rig.sim.clear_symbols();
    rig.sim.add_symbol(SimSymbol::new("MAIN.nCounter", "UDINT", G, 200, 4, ADST_UINT32));
    rig.sim.add_symbol(SimSymbol::new("MAIN.rTemp", "REAL", G, 4, 4, ADST_REAL32));
    rig.sim.add_symbol(SimSymbol::new("MAIN.stPump", "ST_Pump", G, 16, 12, ADST_BIGTYPE));
    rig.sim.add_type(SimType::structure("ST_Pump", 12, vec![SimField::new("rSpeed", "REAL", 0, 4, ADST_REAL32)]));
    rig.sim.set_u32(G, 200, 4242);
    eventually("the new place", 8.0, || rig.num("Counter") == Some(4242.0)).await;
    assert!(rig.sim.notifications().iter().any(|n| (n.1, n.2, n.3) == (G, 200, 4)), "{:?}", rig.sim.notifications());
    assert!(rig.sim.notifications().iter().all(|n| (n.1, n.2) != (G, 0)), "the old place is not notified");
    rig.sim.set_u32(G, 200, 4243);
    eventually("a change at the new place", 3.0, || rig.num("Counter") == Some(4243.0)).await;
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_stops_answering_goes_bad_and_comes_back_with_its_subscription() {
    let rig = start_with(BASIC, json!({"keepalive_s": 1}), |_| {}, 500, 400, opts()).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.num("Counter") == Some(123_456.0)).await;
    // the PLC (or the cable) goes silent: nothing is answered, and nothing changes that a notification could report
    rig.sim.drop_next(1_000_000);
    eventually("the keep-alive to find it", 10.0, || rig.get("Counter").quality != Quality::Good).await;
    assert!(matches!(rig.get("Counter").quality, Quality::BadComm | Quality::Stale), "{:?}", rig.get("Counter"));
    rig.sim.drop_next(0);
    rig.sim.set_u32(G, 0, 808);
    let back = eventually("the value again", 10.0, || rig.num("Counter") == Some(808.0)).await;
    assert!(back < Duration::from_secs(8), "{back:?}");
    live(&rig).await;
    rig.sim.set_u32(G, 0, 809);
    eventually("a notification on the new subscription", 3.0, || rig.num("Counter") == Some(809.0)).await;
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_changes_is_bounded_by_the_queue_and_the_store_ends_at_the_newest() {
    let options = WorkerOptions { push_queue: Some(8), ..opts() };
    let rig = start_with(BASIC, json!({}), |_| {}, LONG_SCAN_MS, 1000, options).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.num("Counter") == Some(123_456.0)).await;
    // 3,000 changes in one frame of 3,000 stamps, into a queue of 8
    let changes: Vec<_> = (1..=3000u32).map(|n| (G, 0u32, n.to_le_bytes().to_vec(), T0_MS + u64::from(n))).collect();
    rig.sim.change_batch(&changes);
    eventually("the newest value", 5.0, || rig.num("Counter") == Some(3000.0)).await;
    assert_eq!(rig.get("Counter").source_ts, Some(t(T0_MS + 3000)));
    let push = rig.push_status();
    assert_eq!(push.queue_capacity, 8);
    assert!(push.overflow > 0 && push.queued <= 8, "{push:?}");
    // the connection is still good for a change that is not part of a burst
    rig.sim.set_u32(G, 0, 7);
    eventually("the next change", 3.0, || rig.num("Counter") == Some(7.0)).await;
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_that_are_not_what_they_should_be_are_dropped_and_the_connection_goes_on() {
    let rig = start(BASIC, json!({}), |_| {}).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.num("Counter") == Some(123_456.0)).await;
    // a sample of a handle nobody holds, a stream whose lengths do not add up, and a frame that is no frame at all
    rig.sim.send_notification(&[(0, vec![(0xdead_beef, vec![1, 2, 3, 4])])]);
    let mut cut = Vec::new();
    cut.extend_from_slice(&1000u32.to_le_bytes());
    cut.extend_from_slice(&1u32.to_le_bytes());
    let mut frame = vec![0u8, 0];
    frame.extend_from_slice(&(32 + cut.len() as u32).to_le_bytes());
    frame.extend_from_slice(&[0u8; 16]);
    frame.extend_from_slice(&8u16.to_le_bytes());
    frame.extend_from_slice(&4u16.to_le_bytes());
    frame.extend_from_slice(&(cut.len() as u32).to_le_bytes());
    frame.extend_from_slice(&[0u8; 8]);
    frame.extend_from_slice(&cut);
    rig.sim.send_raw(&frame);
    rig.sim.send_raw(&[0, 0, 5, 0, 0, 0, 1, 2, 3, 4, 5]);
    rig.sim.set_u32(G, 0, 99);
    eventually("a change after the junk", 3.0, || rig.num("Counter") == Some(99.0)).await;
    assert!(rig.live(), "the subscription was not lost over frames the driver could not use");
    assert_eq!(rig.sim.counters().add_notification, 4, "and nothing was added again");
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn values_arrive_when_the_plc_sends_no_first_notification() {
    let rig = start(BASIC, json!({}), |sim| sim.set_initial_notification(false)).await;
    live(&rig).await;
    eventually("the values the start read", 5.0, || {
        rig.num("Counter") == Some(123_456.0) && rig.num("Temp") == Some(21.5)
    })
    .await;
    assert_eq!(rig.sim.frames_sent(), 0);
    rig.sim.set_f32(G, 4, 3.5);
    eventually("a change", 3.0, || rig.num("Temp") == Some(3.5)).await;
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_keepalive_asks_for_the_state_and_the_identity_says_what_is_notified() {
    let rig = start(BASIC, json!({"keepalive_s": 1}), |_| {}).await;
    live(&rig).await;
    let before = rig.sim.counters().read_state;
    eventually("two keep-alives", 6.0, || rig.sim.counters().read_state >= before + 2).await;
    assert_eq!(rig.sim.counters().add_notification, 4, "a healthy PLC is not asked to add again");
    let status = rig.worker.device_status(DEV).unwrap();
    assert_eq!(status.state, opentag_core::health::State::Ok, "{status:?}");
    // a driver of the same device reports the mode and the count
    let mut d = AdsDriver::new(&device(rig.sim.port(), BASIC, json!({}), LONG_SCAN_MS, 1000)).unwrap();
    d.connect().await.unwrap();
    let list: Vec<Tag> = BASIC.iter().map(|(n, a, dt, _)| Tag::new(n, a, *dt)).collect();
    let refs: Vec<&Tag> = list.iter().collect();
    let plan = d.plan(&refs);
    let q = PushQueue::new(64);
    let request = SubscribeRequest { groups: vec![SubscribeGroup { rate_ms: 1000, blocks: plan.blocks.clone() }] };
    let answer = d.subscribe(&request, q.open()).await.unwrap();
    assert!(answer.refused.is_empty());
    assert!(answer.keepalive.is_some() && answer.service_in.is_some(), "{answer:?}");
    let id = d.identity().await;
    assert_eq!(id["update_mode"], "subscribe");
    assert_eq!(id["notifications"], 4);
    d.close().await;
    rig.stop().await;
}

#[test]
fn the_plan_says_which_devices_subscribe_and_the_params_are_checked() {
    let tags: Vec<TagSpec> = vec![("A", "MAIN.nCounter", DType::Uint32, None), ("B", "0x4020:10", DType::Uint16, None)];
    let list: Vec<Tag> = tags.iter().map(|(n, a, dt, _)| Tag::new(n, a, *dt)).collect();
    let refs: Vec<&Tag> = list.iter().collect();
    let polled = {
        let mut d = device(48898, &tags, json!({}), 1000, 1000);
        d.params.remove("update_mode");
        AdsDriver::new(&d).unwrap().plan(&refs)
    };
    assert!(polled.blocks.iter().all(|b| !b.subscribed()), "polling is the default");
    assert!(polled.blocks.iter().all(|b| b.wire_requests() == 1));
    let explicit =
        AdsDriver::new(&device(48898, &tags, json!({"update_mode": "poll"}), 1000, 1000)).unwrap().plan(&refs);
    assert!(explicit.blocks.iter().all(|b| !b.subscribed()));
    let plan = AdsDriver::new(&device(48898, &tags, json!({}), 1000, 1000)).unwrap().plan(&refs);
    assert_eq!(plan.blocks.len(), 2);
    assert!(
        plan.blocks.iter().all(|b| b.subscribed() && b.wire_requests() == 0),
        "a subscribed block sends nothing per scan"
    );
    assert!(plan.blocks.iter().all(|b| b.describe().contains("notifications")), "{:?}", plan.blocks);
    for (bad, why) in [
        (json!({"update_mode": "push"}), "update_mode"),
        (json!({"notify_cycle_ms": 0}), "notify_cycle_ms"),
        (json!({"notify_max_bytes": 0}), "notify_max_bytes"),
    ] {
        let e = AdsDriver::new(&device(48898, &tags, bad, 1000, 1000)).err().expect("refused");
        assert!(e.contains(why), "{e}");
    }
}
