//! COV on the engine's push path (D-493): the driver under the channel worker against the simulator, with scan
//! periods far longer than any wait here, so a value that arrives did not come from a scan.

use std::sync::Arc;
use std::time::{Duration, Instant};

use opentag_bacnet::names;
use opentag_bacnet::{BacValue, ObjectId};
use opentag_core::config::{Channel, DType, Device, Tag};
use opentag_core::driver::{Driver, DriverFactory};
use opentag_core::registry::plan_device;
use opentag_core::store::TagStore;
use opentag_core::value::{Quality, TagValue, Value};
use opentag_core::worker::{ChannelWorker, WorkerOptions};
use opentag_driver_bacnet_ip::BacnetDriver;
use opentag_testkit::wait::eventually;
use opentag_testkit::{BacnetOptions, BacnetSim};
use serde_json::{json, Value as Json};

const DEGREES: u32 = 62;
/// A scan period no test waits for.
const LONG_SCAN_MS: i64 = 60_000;

fn ai(i: u32) -> ObjectId {
    ObjectId::new(names::ANALOG_INPUT, i)
}

fn bi(i: u32) -> ObjectId {
    ObjectId::new(names::BINARY_INPUT, i)
}

struct Rig {
    sim: BacnetSim,
    store: Arc<TagStore>,
    worker: Arc<ChannelWorker>,
}

impl Rig {
    fn get(&self, tag: &str) -> TagValue {
        self.store.get("S/D", tag).expect("a registered tag")
    }

    fn float(&self, tag: &str) -> Option<f64> {
        let v = self.get(tag);
        match (v.quality, v.value) {
            (Quality::Good, Some(Value::Float(f))) => Some(f),
            _ => None,
        }
    }

    fn live(&self) -> bool {
        self.worker.device_status("S/D").and_then(|s| s.push).is_some_and(|p| p.live)
    }

    async fn stop(&self) {
        self.worker.stop().await;
    }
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

fn sim_objects(sim: &BacnetSim) {
    sim.analog(names::ANALOG_INPUT, 1, "ZoneTemp", 21.5, DEGREES);
    sim.analog(names::ANALOG_INPUT, 2, "OutsideTemp", 4.0, DEGREES);
    sim.analog(names::ANALOG_INPUT, 3, "Return", 18.0, DEGREES);
    sim.binary(names::BINARY_INPUT, 1, "FanRun", true);
}

/// The simulator, a device of `tags` (name, address, dtype) with `params` and the scan period, and a started worker.
async fn start(tags: &[(&str, &str, DType)], params: Json, scan_ms: i64, prepare: impl FnOnce(&BacnetSim)) -> Rig {
    let sim = BacnetSim::start(BacnetOptions::default()).await.unwrap();
    sim_objects(&sim);
    prepare(&sim);
    let tags: Vec<Tag> = tags.iter().map(|(n, a, d)| Tag::new(n, a, *d)).collect();
    let mut device = Device::new("S/D", "S", "D", "bacnet_ip", "127.0.0.1", i64::from(sim.port()), tags);
    (device.scan_ms, device.min_scan_ms, device.timeout_ms, device.retries) = (scan_ms, scan_ms.min(100), 400, 0);
    device.demote_after = 1000;
    device.params = params.as_object().unwrap().clone();
    let factory: DriverFactory = Arc::new(|d| Ok(Box::new(BacnetDriver::new(d)?) as Box<dyn Driver>));
    let plans = [(device.id.clone(), Arc::new(plan_device(&device, &factory)))].into_iter().collect();
    let channel = Channel { name: "S".into(), enabled: true, description: None, devices: vec![device] };
    let store = Arc::new(TagStore::new());
    let worker = ChannelWorker::new(&channel, &plans, store.clone(), factory, opts());
    worker.start();
    Rig { sim, store, worker }
}

async fn live(rig: &Rig) {
    eventually("the subscription", 10.0, || rig.live()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_in_the_store_long_before_the_next_scan() {
    let rig =
        start(&[("t", "AI:1 COV", DType::Float32), ("fan", "BI:1 COV", DType::Bool)], json!({}), LONG_SCAN_MS, |_| {})
            .await;
    live(&rig).await;
    // the initial notifications bring the values; the scan is a minute away
    eventually("initial values", 5.0, || rig.float("t") == Some(21.5) && rig.get("fan").quality == Quality::Good).await;
    let status = rig.worker.device_status("S/D").unwrap();
    let push = status.push.unwrap();
    assert_eq!((push.subscribed_tags, push.refused.len()), (2, 0));
    let c = rig.sim.counters();
    assert_eq!((c.subscribe, c.read_property, c.read_property_multiple), (2, 0, 0), "{c:?}");

    // a change reaches the store when its notification arrives
    let t0 = Instant::now();
    rig.sim.present_value(ai(1), BacValue::Real(23.25));
    let took = eventually("the change", 5.0, || rig.float("t") == Some(23.25)).await;
    assert!(took < Duration::from_millis(500), "took {took:?}");
    let v = rig.get("t");
    let arrived = v.source_ts.expect("the arrival time");
    assert!((chrono::Utc::now() - arrived).num_milliseconds().abs() < 2000);
    // several changes in a row each arrive, in order, the store ends at the newest
    for n in 0..5u8 {
        rig.sim.present_value(ai(1), BacValue::Real(30.0 + f32::from(n)));
    }
    eventually("the last change", 5.0, || rig.float("t") == Some(34.0)).await;
    rig.sim.present_value(bi(1), BacValue::Enumerated(0));
    eventually("the binary change", 5.0, || rig.get("fan").value == Some(Value::Bool(false))).await;
    // an unsolicited notification that reports nothing new changes nothing and is not an error
    rig.sim.notify(ai(1));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rig.float("t"), Some(34.0));
    assert!(t0.elapsed() < Duration::from_secs(20), "nothing here waited for a scan");
    let c = rig.sim.counters();
    assert_eq!((c.read_property, c.read_property_multiple, c.other_services), (0, 0, 0), "never polled: {c:?}");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn confirmed_notifications_are_acknowledged_and_delivered() {
    let rig = start(&[("t", "AI:1 COV", DType::Float32)], json!({}), LONG_SCAN_MS, |sim| {
        sim.faults(|f| f.confirmed_notifications = true);
    })
    .await;
    live(&rig).await;
    eventually("the initial value", 5.0, || rig.float("t") == Some(21.5)).await;
    rig.sim.present_value(ai(1), BacValue::Real(22.5));
    eventually("the change", 5.0, || rig.float("t") == Some(22.5)).await;
    rig.sim.present_value(ai(1), BacValue::Real(23.5));
    eventually("the next change", 5.0, || rig.float("t") == Some(23.5)).await;
    // every confirmed notification (the one at subscription and two changes) was answered with a SimpleACK
    eventually("the acknowledgements", 5.0, || rig.sim.counters().cov_acks == 3).await;
    assert_eq!(rig.sim.counters().notifications, 3);
    assert_eq!(rig.sim.counters().other_services, 0);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_is_renewed_before_its_lifetime_ends_and_nothing_overlaps_a_scan() {
    // lifetime 10 s, renewed at 5 s and at 10 s; every answer takes 30 ms and a polled tag is scanned every 100 ms,
    // so a renewal sent while a scan's request is still unanswered would show as two requests outstanding
    let rig = start(
        &[("t", "AI:1 COV", DType::Float32), ("fan", "BI:1 COV", DType::Bool), ("polled", "AI:3", DType::Float32)],
        json!({"cov_lifetime": 10, "cov_poll": 0}),
        100,
        |sim| sim.faults(|f| f.delay = Some(Duration::from_millis(30))),
    )
    .await;
    live(&rig).await;
    eventually("values", 5.0, || rig.float("t") == Some(21.5) && rig.float("polled") == Some(18.0)).await;
    let started = Instant::now();
    eventually("both renewals", 15.0, || rig.sim.counters().subscribe >= 6).await;
    assert!(started.elapsed() >= Duration::from_secs(4), "renewed at half the lifetime, not before");
    // past the first lifetime: the subscription is the renewed one, and a change still arrives at once
    let past = Duration::from_millis(10_800).saturating_sub(started.elapsed());
    tokio::time::sleep(past).await;
    assert_eq!(rig.sim.subscriptions(), 2, "both objects are still subscribed after 10 s");
    rig.sim.faults(|f| f.delay = None);
    rig.sim.present_value(ai(1), BacValue::Real(40.0));
    let took = eventually("a change after the first lifetime", 3.0, || rig.float("t") == Some(40.0)).await;
    assert!(took < Duration::from_millis(500), "{took:?}");
    let c = rig.sim.counters();
    assert_eq!(c.max_outstanding, 1, "a request only after the previous one was answered: {c:?}");
    assert!(c.read_property_multiple > 20, "the polled tag was scanned meanwhile: {c:?}");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn objects_the_device_refuses_are_polled_and_the_others_are_not() {
    let rig =
        start(&[("ok", "AI:1 COV", DType::Float32), ("no", "AI:2 COV", DType::Float32)], json!({}), 3000, |sim| {
            sim.faults(|f| f.refuse_cov_for = vec![ai(2)])
        })
        .await;
    live(&rig).await;
    eventually("both values", 5.0, || rig.float("ok") == Some(21.5) && rig.float("no") == Some(4.0)).await;
    let push = rig.worker.device_status("S/D").unwrap().push.unwrap();
    assert_eq!(push.subscribed_tags, 1);
    assert_eq!(push.refused.keys().collect::<Vec<_>>(), vec!["no"]);
    assert!(push.refused["no"].contains("refused SubscribeCOV"), "{push:?}");
    // the subscribed one arrives at once, the refused one with the next scan
    rig.sim.present_value(ai(1), BacValue::Real(25.0));
    rig.sim.present_value(ai(2), BacValue::Real(6.0));
    let took = eventually("the subscribed change", 5.0, || rig.float("ok") == Some(25.0)).await;
    assert!(took < Duration::from_millis(500), "{took:?}");
    assert_eq!(rig.float("no"), Some(4.0), "the refused object waits for its scan");
    eventually("the polled change", 10.0, || rig.float("no") == Some(6.0)).await;
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tag_on_a_property_a_notification_does_not_carry_is_polled() {
    let rig = start(
        &[("t", "AI:1 COV", DType::Float32), ("unit", "AnalogInput.1.Units", DType::String)],
        json!({}),
        200,
        |_| {},
    )
    .await;
    live(&rig).await;
    eventually("the units", 5.0, || rig.get("unit").quality == Quality::Good).await;
    let push = rig.worker.device_status("S/D").unwrap().push.unwrap();
    assert_eq!(push.subscribed_tags, 1, "{push:?}");
    assert!(rig.float("t").is_some());
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_forgot_its_subscriptions_is_subscribed_again() {
    // a power cycle: no notifications until the driver finds out, which a quiet-object read does
    let rig = start(&[("fan", "BI:1 COV", DType::Bool)], json!({"cov_poll": 2}), LONG_SCAN_MS, |_| {}).await;
    live(&rig).await;
    eventually("the value", 5.0, || rig.get("fan").value == Some(Value::Bool(true))).await;
    rig.sim.restart();
    assert_eq!(rig.sim.subscriptions(), 0);
    rig.sim.present_value(bi(1), BacValue::Enumerated(0)); // nobody hears of it
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.get("fan").value, Some(Value::Bool(true)), "not noticed yet");
    // within cov_poll the object is read: the new value is in the store and the subscription is made again
    eventually("the value of the read", 6.0, || rig.get("fan").value == Some(Value::Bool(false))).await;
    eventually("a subscription again", 5.0, || rig.sim.subscriptions() == 1).await;
    // and now a change is heard at once, with a scan a minute away
    rig.sim.present_value(bi(1), BacValue::Enumerated(1));
    let took = eventually("the change", 3.0, || rig.get("fan").value == Some(Value::Bool(true))).await;
    assert!(took < Duration::from_millis(500), "{took:?}");
    assert!(rig.sim.counters().subscribe >= 2);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_that_ended_early_is_found_by_the_quiet_read() {
    // the device ends every subscription after 1 s, whatever lifetime was asked for
    let rig =
        start(&[("fan", "BI:1 COV", DType::Bool)], json!({"cov_lifetime": 10, "cov_poll": 2}), LONG_SCAN_MS, |sim| {
            sim.faults(|f| f.lifetime_cap = Some(Duration::from_secs(1)));
        })
        .await;
    live(&rig).await;
    eventually("the value", 5.0, || rig.get("fan").value == Some(Value::Bool(true))).await;
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert_eq!(rig.sim.subscriptions(), 0, "it expired");
    rig.sim.present_value(bi(1), BacValue::Enumerated(0));
    eventually("the read after cov_poll", 6.0, || rig.get("fan").value == Some(Value::Bool(false))).await;
    eventually("a new subscription", 5.0, || rig.sim.counters().subscribe >= 2).await;
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_small_analog_change_comes_with_the_quiet_read_and_does_not_resubscribe() {
    // below the object's COV increment the device sends nothing: the read after cov_poll brings it
    let rig = start(&[("t", "AI:1 COV", DType::Float32)], json!({"cov_poll": 2}), LONG_SCAN_MS, |_| {}).await;
    live(&rig).await;
    eventually("the value", 5.0, || rig.float("t") == Some(21.5)).await;
    rig.sim.faults(|f| f.never_notify = true);
    rig.sim.present_value(ai(1), BacValue::Real(21.75));
    eventually("the value of the read", 6.0, || rig.float("t") == Some(21.75)).await;
    assert_eq!(rig.sim.counters().subscribe, 1, "the subscription is not taken to be lost");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fault_is_delivered_at_once_and_its_reliability_is_read_after_it() {
    let rig = start(&[("t", "AI:1 COV", DType::Float32)], json!({}), LONG_SCAN_MS, |_| {}).await;
    live(&rig).await;
    eventually("the value", 5.0, || rig.float("t") == Some(21.5)).await;
    rig.sim.reliability(ai(1), names::reliability::COMMUNICATION_FAILURE);
    rig.sim.status(ai(1), [false, true, false, false]);
    // the flags alone make it bad at once; the reliability, read once, says what kind
    eventually("a bad value", 5.0, || rig.get("t").quality != Quality::Good).await;
    eventually("the kind of fault", 5.0, || rig.get("t").quality == Quality::BadComm).await;
    assert_eq!(rig.sim.counters().read_property, 1, "{:?}", rig.sim.counters());
    rig.sim.status(ai(1), [false; 4]);
    rig.sim.reliability(ai(1), 0);
    eventually("good again", 5.0, || rig.float("t").is_some()).await;
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_device_goes_bad_and_comes_back_with_its_subscription() {
    let rig = start(&[("t", "AI:1 COV", DType::Float32)], json!({"cov_poll": 1}), 500, |_| {}).await;
    live(&rig).await;
    eventually("the value", 5.0, || rig.float("t") == Some(21.5)).await;
    rig.sim.faults(|f| f.mute = true);
    // the quiet read gets no answer: the subscription is lost, the connection cannot be made again
    eventually("bad quality", 10.0, || rig.get("t").quality != Quality::Good).await;
    assert!(!rig.live());
    rig.sim.present_value(ai(1), BacValue::Real(26.0));
    rig.sim.faults(|f| f.mute = false);
    eventually("the value is back", 10.0, || rig.float("t") == Some(26.0)).await;
    eventually("a live subscription", 5.0, || rig.live()).await;
    // and a change is heard at once again
    rig.sim.present_value(ai(1), BacValue::Real(27.0));
    let took = eventually("a change", 3.0, || rig.float("t") == Some(27.0)).await;
    assert!(took < Duration::from_millis(500), "{took:?}");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn polling_mode_is_unchanged_for_tags_without_cov() {
    let rig = start(&[("t", "AI:1", DType::Float32)], json!({}), 100, |_| {}).await;
    eventually("the value", 5.0, || rig.float("t") == Some(21.5)).await;
    assert!(rig.worker.device_status("S/D").unwrap().push.is_none(), "a polled device has no push status");
    rig.sim.present_value(ai(1), BacValue::Real(22.0));
    eventually("the next scan", 5.0, || rig.float("t") == Some(22.0)).await;
    let c = rig.sim.counters();
    assert_eq!((c.subscribe, c.notifications), (0, 0), "{c:?}");
    rig.stop().await;
}

/// An array tag (D-506) is polled: COV notifies the present value and the status flags only, so nothing a
/// notification carries can be an array. Next to a COV tag it is planned as a polled block and the worker's push
/// status does not count it; a change of the array reaches the store with the scan.
#[tokio::test(flavor = "multi_thread")]
async fn an_array_tag_stays_polled_next_to_a_cov_tag() {
    let sim = BacnetSim::start(BacnetOptions::default()).await.unwrap();
    sim.analog(names::ANALOG_INPUT, 1, "ZoneTemp", 21.5, DEGREES);
    let tags = vec![
        Tag::new("t", "AI:1 COV", DType::Float32),
        Tag { array: Some(vec![2]), ..Tag::new("states", "MV:4.StateText", DType::String) },
    ];
    let device = Device::new("S/D", "S", "D", "bacnet_ip", "127.0.0.1", i64::from(sim.port()), tags.clone());
    let plan = BacnetDriver::new(&device).unwrap().plan_tags(&tags);
    assert!(plan.invalid.is_empty(), "{:?}", plan.invalid);
    let mut kinds: Vec<(Vec<String>, bool)> = plan.blocks.iter().map(|b| (b.tags().to_vec(), b.subscribed())).collect();
    kinds.sort();
    assert_eq!(kinds, vec![(vec!["states".to_string()], false), (vec!["t".to_string()], true)]);
    // an array tag on the property a notification does carry is refused, not subscribed
    let refused = [Tag { array: Some(vec![2]), ..Tag::new("pv", "AI:1 COV", DType::Float32) }];
    let plan = BacnetDriver::new(&device).unwrap().plan_tags(&refused);
    assert!(plan.blocks.is_empty() && plan.invalid["pv"].contains("polled"), "{:?}", plan.invalid);

    // under the worker: a 200 ms scan; the COV tag is live at once, the array follows the scan
    let rig = {
        let sim = BacnetSim::start(BacnetOptions::default()).await.unwrap();
        sim_objects(&sim);
        sim.multistate(names::MULTI_STATE_VALUE, 4, "Season", 1, &["Spring", "Summer"]);
        let tags = tags_with_array();
        let mut device = Device::new("S/D", "S", "D", "bacnet_ip", "127.0.0.1", i64::from(sim.port()), tags);
        (device.scan_ms, device.min_scan_ms, device.timeout_ms, device.retries) = (200, 100, 400, 0);
        device.demote_after = 1000;
        let factory: DriverFactory = Arc::new(|d| Ok(Box::new(BacnetDriver::new(d)?) as Box<dyn Driver>));
        let plans = [(device.id.clone(), Arc::new(plan_device(&device, &factory)))].into_iter().collect();
        let channel = Channel { name: "S".into(), enabled: true, description: None, devices: vec![device] };
        let store = Arc::new(TagStore::new());
        let worker = ChannelWorker::new(&channel, &plans, store.clone(), factory, opts());
        worker.start();
        Rig { sim, store, worker }
    };
    live(&rig).await;
    let text = |l: &[&str]| Value::List(l.iter().map(|s| Value::Str((*s).into())).collect());
    eventually("the array", 10.0, || rig.get("states").value == Some(text(&["Spring", "Summer"]))).await;
    let push = rig.worker.device_status("S/D").unwrap().push.unwrap();
    assert_eq!((push.subscribed_tags, push.refused.len()), (1, 0), "only the COV tag is subscribed: {push:?}");
    rig.sim.set(
        ObjectId::new(names::MULTI_STATE_VALUE, 4),
        opentag_bacnet::names::property::STATE_TEXT,
        opentag_testkit::bacnet::Prop::Array(vec![BacValue::Text("Mild".into()), BacValue::Text("Hot".into())]),
    );
    eventually("the changed array, with a scan", 10.0, || rig.get("states").value == Some(text(&["Mild", "Hot"])))
        .await;
    rig.stop().await;
}

fn tags_with_array() -> Vec<Tag> {
    vec![
        Tag::new("t", "AI:1 COV", DType::Float32),
        Tag { array: Some(vec![2]), ..Tag::new("states", "MV:4.StateText", DType::String) },
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn the_plan_marks_cov_blocks_as_subscribed_and_others_as_polled() {
    let sim = BacnetSim::start(BacnetOptions::default()).await.unwrap();
    let tags: Vec<Tag> = vec![
        Tag::new("a", "AI:1 COV", DType::Float32),
        Tag::new("b", "AI:2", DType::Float32),
        Tag::new("c", "AI:3", DType::Float32),
    ];
    let device = Device::new("S/D", "S", "D", "bacnet_ip", "127.0.0.1", i64::from(sim.port()), tags.clone());
    let driver = BacnetDriver::new(&device).unwrap();
    let plan = driver.plan_tags(&tags);
    let mut kinds: Vec<(String, bool)> = plan.blocks.iter().map(|b| (b.describe(), b.subscribed())).collect();
    kinds.sort();
    assert_eq!(
        kinds,
        vec![("COV AI:1".to_string(), true), ("RPM AI:2..3 (2 objects, 4 properties)".to_string(), false)]
    );
}
