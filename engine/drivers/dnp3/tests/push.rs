//! `update_mode: subscribe` (D-495): the driver under the channel worker against the testkit's outstation, with a scan
//! period far longer than any wait here, so a value that arrives did not come from a scan.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value as Json};

use opentag_core::config::{Channel, DType, Device, Tag};
use opentag_core::driver::{Driver, DriverFactory};
use opentag_core::registry::plan_device;
use opentag_core::store::{Change, ChangeReceiver, TagStore};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_core::worker::{ChannelWorker, WorkerOptions};
use opentag_driver_dnp3::DnpDriver;
use opentag_testkit::dnp3::{Seen, Type, COMM_LOST, ONLINE};
use opentag_testkit::wait::eventually;
use opentag_testkit::Dnp3Outstation;

const T0_MS: u64 = 1_767_323_045_678;
/// A scan period no test waits for.
const LONG_SCAN_MS: i64 = 60_000;

fn t(ms: u64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms as i64).unwrap()
}

struct Rig {
    sim: Dnp3Outstation,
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

    /// Nothing the master did broke a rule of the protocol, whatever the test was about.
    fn clean(&self) -> Seen {
        let s = self.sim.seen();
        assert_eq!(s.forbidden, Vec::<u8>::new(), "READ, CONFIRM and ENABLE_UNSOLICITED only");
        assert!(s.functions.keys().all(|f| matches!(f, 0x00 | 0x01 | 0x14)), "{:?}", s.functions);
        assert_eq!(s.overlapping_requests, 0, "one request on the wire at a time: {s:?}");
        assert_eq!(s.request_sequence_breaks, 0, "application sequence numbers count up: {s:?}");
        assert_eq!(s.confirm_mismatches, 0, "every CONFIRM names a response that waited for one: {s:?}");
        s
    }

    fn rx(&self) -> ChangeReceiver {
        self.store.subscribe("test")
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

fn device(port: u16, tags: &[(&str, &str, DType)], params: Json, scan_ms: i64, timeout_ms: i64) -> Device {
    let tags: Vec<Tag> = tags.iter().map(|(n, a, d)| Tag::new(n, a, *d)).collect();
    let mut device = Device::new("S/D", "S", "D", "dnp3", "127.0.0.1", i64::from(port), tags);
    (device.scan_ms, device.min_scan_ms, device.timeout_ms, device.retries) =
        (scan_ms, scan_ms.min(100), timeout_ms, 0);
    device.demote_after = 1000;
    device.params.insert("update_mode".into(), json!("subscribe"));
    for (k, v) in params.as_object().unwrap() {
        device.params.insert(k.clone(), v.clone());
    }
    device
}

/// The outstation (address 4, master 3) with `prepare` applied, a device of `tags` with `params`, and a started
/// worker.
async fn start(
    tags: &[(&str, &str, DType)],
    params: Json,
    prepare: impl FnOnce(&Dnp3Outstation),
    timeout_ms: i64,
) -> Rig {
    let sim = Dnp3Outstation::start(4, 3).await.unwrap();
    sim.set(Type::Analog, 0, 1.0, ONLINE);
    sim.set(Type::Analog, 1, 12.0, ONLINE);
    sim.set(Type::Binary, 0, 1.0, ONLINE);
    prepare(&sim);
    let mut params = params;
    let scan =
        params.as_object_mut().and_then(|p| p.remove("_scan_ms")).and_then(|v| v.as_i64()).unwrap_or(LONG_SCAN_MS);
    let device = device(sim.port(), tags, params, scan, timeout_ms);
    let factory: DriverFactory = Arc::new(|d| Ok(Box::new(DnpDriver::new(d)?) as Box<dyn Driver>));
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

const TAGS: &[(&str, &str, DType)] =
    &[("ai0", "AI:0", DType::Float64), ("ai1", "AI:1", DType::Float64), ("bi0", "BI:0", DType::Bool)];

/// Every update of `tag` the bus carried since `rx` was made, in order.
fn changes_of(rx: &mut ChangeReceiver, tag: &str, into: &mut Vec<TagValue>) {
    while let Ok(change) = rx.try_recv() {
        let Change::Batch(batch) = change else { panic!("the test fell behind the change bus") };
        into.extend(batch.iter().filter(|(name, _)| *name == tag).map(|(_, tv)| tv.clone()));
    }
}

fn floats(values: &[TagValue]) -> Vec<f64> {
    values
        .iter()
        .map(|v| match v.value {
            Some(Value::Float(f)) => f,
            ref other => panic!("{other:?}"),
        })
        .collect()
}

/// Reads that asked for the static data (an integrity poll), and those that asked for events only.
fn integrity_polls(s: &Seen) -> usize {
    s.reads.iter().filter(|r| r.contains(&(60, 1))).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_is_in_the_store_long_before_the_next_scan_with_the_outstations_time() {
    let rig = start(TAGS, json!({"event_poll_ms": 100}), |_| {}, 1000).await;
    live(&rig).await;
    // the integrity poll of the connect brought the values; the scan is a minute away
    eventually("initial values", 5.0, || rig.float("ai0") == Some(1.0) && rig.get("bi0").quality == Quality::Good)
        .await;
    let push = rig.worker.device_status("S/D").unwrap().push.unwrap();
    assert_eq!((push.subscribed_tags, push.refused.len()), (3, 0), "{push:?}");

    rig.sim.change(Type::Analog, 0, 2.5, ONLINE, T0_MS + 5);
    let took = eventually("the event", 5.0, || rig.float("ai0") == Some(2.5)).await;
    assert!(took < Duration::from_millis(1500), "took {took:?} with an event poll every 100 ms");
    assert_eq!(rig.get("ai0").source_ts, Some(t(T0_MS + 5)), "the outstation's time of the event");
    // a binary event with a quality flag maps the way a polled one does
    rig.sim.change(Type::Binary, 0, 0.0, ONLINE | COMM_LOST, T0_MS + 6);
    eventually("the flagged event", 5.0, || rig.get("bi0").quality == Quality::BadComm).await;

    let s = rig.clean();
    assert_eq!(integrity_polls(&s), 1, "one integrity poll, at the connect: {:?}", s.reads);
    assert!(s.reads.len() >= 3, "event polls between scans: {:?}", s.reads.len());
    assert!(s.reads.iter().skip(1).all(|r| r == &vec![(60, 2), (60, 3), (60, 4)]), "classes 1, 2, 3 only");
    assert_eq!(s.functions.keys().copied().collect::<Vec<u8>>(), vec![0x00, 0x01], "READ and CONFIRM: {s:?}");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn several_events_of_a_point_are_several_updates_in_order_each_with_its_time() {
    let rig = start(TAGS, json!({"event_poll_ms": 400}), |_| {}, 1000).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.float("ai0") == Some(1.0)).await;
    let mut rx = rig.rx();
    // three changes of one point and one of another between two event polls: one response, four events
    rig.sim.change(Type::Analog, 0, 10.0, ONLINE, T0_MS + 1);
    rig.sim.change(Type::Analog, 0, 20.0, ONLINE, T0_MS + 2);
    rig.sim.change(Type::Analog, 1, 77.0, ONLINE, T0_MS + 3);
    rig.sim.change(Type::Analog, 0, 30.0, ONLINE, T0_MS + 4);
    eventually("the last event", 5.0, || rig.float("ai0") == Some(30.0)).await;
    let (mut seen, mut other) = (Vec::new(), Vec::new());
    changes_of(&mut rx, "ai0", &mut seen);
    assert_eq!(floats(&seen), vec![10.0, 20.0, 30.0], "every event, not the last one");
    let times: Vec<_> = seen.iter().map(|v| v.source_ts.unwrap()).collect();
    assert_eq!(times, vec![t(T0_MS + 1), t(T0_MS + 2), t(T0_MS + 4)]);
    assert!(seen.iter().all(|v| v.quality == Quality::Good));
    let mut rx2 = rig.rx();
    changes_of(&mut rx2, "ai1", &mut other);
    assert_eq!(rig.float("ai1"), Some(77.0));
    assert_eq!(rig.get("ai1").source_ts, Some(t(T0_MS + 3)));
    // all four came in one response: the polled path could have shown only the last of each point
    let s = rig.clean();
    assert!(s.unsolicited_sent == 0, "polled events");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unsolicited_responses_reach_the_store_without_an_event_poll_and_are_confirmed() {
    let rig = start(
        TAGS,
        json!({"event_poll_ms": 0, "unsolicited": true}),
        |o| o.set_behaviour(|b| b.auto_unsolicited = true),
        1000,
    )
    .await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.float("ai0") == Some(1.0)).await;
    eventually("unsolicited reporting on", 5.0, || rig.sim.unsolicited_enabled() == [true; 3]).await;
    assert_eq!(rig.sim.seen().enabled, vec![vec![1, 2, 3]], "ENABLE_UNSOLICITED for the three classes");
    let reads = rig.sim.seen().reads.len();
    let mut rx = rig.rx();

    rig.sim.change(Type::Analog, 0, 5.0, ONLINE, T0_MS + 10);
    let took = eventually("the unsolicited event", 5.0, || rig.float("ai0") == Some(5.0)).await;
    assert!(took < Duration::from_millis(500), "took {took:?}");
    assert_eq!(rig.get("ai0").source_ts, Some(t(T0_MS + 10)));
    // a burst: the first goes at once, the rest wait for its CONFIRM and go in one response, in order
    for n in 1..=4u64 {
        rig.sim.change(Type::Analog, 0, 5.0 + n as f64, ONLINE, T0_MS + 10 + n);
    }
    eventually("the burst", 5.0, || rig.float("ai0") == Some(9.0)).await;
    let mut seen = Vec::new();
    changes_of(&mut rx, "ai0", &mut seen);
    assert_eq!(floats(&seen), vec![5.0, 6.0, 7.0, 8.0, 9.0]);
    assert_eq!(
        seen.iter().map(|v| v.source_ts.unwrap()).collect::<Vec<_>>(),
        (10..=14).map(|n| t(T0_MS + n)).collect::<Vec<_>>()
    );
    let s = rig.clean();
    assert_eq!(s.reads.len(), reads, "no event poll was needed: {:?}", s.reads);
    eventually("every response confirmed", 5.0, || {
        let s = rig.sim.seen();
        s.unsolicited_sent >= 2 && s.unsolicited_confirms == s.unsolicited_sent
    })
    .await;
    assert_eq!(rig.sim.pending_events(), 0, "the outstation dropped what was confirmed");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unsolicited_response_during_a_solicited_request_is_processed_and_the_request_still_answered() {
    // every answer takes 300 ms, and the event poll is asked for every 50 ms: a request is almost always waiting
    let rig = start(
        TAGS,
        json!({"event_poll_ms": 50, "unsolicited": true}),
        |o| {
            o.set_behaviour(|b| {
                b.auto_unsolicited = true;
                b.delay = Duration::from_millis(300);
            });
        },
        3000,
    )
    .await;
    live(&rig).await;
    eventually("initial values", 10.0, || rig.float("ai0") == Some(1.0)).await;
    eventually("unsolicited reporting on", 10.0, || rig.sim.unsolicited_enabled() == [true; 3]).await;
    let pending = || {
        let s = rig.sim.seen();
        let answered: u64 = s.functions.iter().filter(|(f, _)| **f != 0).map(|(_, n)| *n).sum();
        s.requests_received > answered
    };
    let mut rx = rig.rx();
    eventually("a request waiting for its answer", 10.0, pending).await;
    let polls = rig.sim.seen().reads.len();
    rig.sim.change(Type::Analog, 0, 42.0, ONLINE, T0_MS + 20);
    // the unsolicited response comes at once, not after the 300 ms of the request that is in the way
    let took = eventually("the unsolicited event", 5.0, || rig.float("ai0") == Some(42.0)).await;
    assert!(took < Duration::from_millis(250), "took {took:?}");
    // and the solicited answer of the request in the way still arrives and is taken: the polls go on
    eventually("a later poll answered", 10.0, || rig.sim.seen().reads.len() >= polls + 2).await;
    let mut seen = Vec::new();
    changes_of(&mut rx, "ai0", &mut seen);
    assert_eq!(floats(&seen), vec![42.0], "the event exactly once, by whichever way it came");
    let s = rig.clean();
    assert_eq!(s.unsolicited_sent, 1);
    assert_eq!(s.unsolicited_confirms, 1);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retransmitted_unsolicited_response_is_confirmed_again_and_applied_once() {
    let rig = start(
        TAGS,
        json!({"event_poll_ms": 0, "unsolicited": true}),
        |o| {
            o.set_behaviour(|b| {
                b.auto_unsolicited = true;
                b.unsolicited_retry = Some(Duration::from_millis(200));
                b.drop_unsolicited_confirms = 1; // the first CONFIRM never reaches the outstation
            });
        },
        1000,
    )
    .await;
    live(&rig).await;
    eventually("unsolicited reporting on", 5.0, || rig.sim.unsolicited_enabled() == [true; 3]).await;
    let mut rx = rig.rx();
    rig.sim.change(Type::Analog, 0, 8.0, ONLINE, T0_MS + 30);
    eventually("the event", 5.0, || rig.float("ai0") == Some(8.0)).await;
    eventually("the retransmission confirmed", 5.0, || rig.sim.seen().unsolicited_confirms == 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut seen = Vec::new();
    changes_of(&mut rx, "ai0", &mut seen);
    assert_eq!(floats(&seen), vec![8.0], "once, although the outstation sent it twice");
    let s = rig.clean();
    assert_eq!((s.unsolicited_sent, s.unsolicited_retries), (1, 1), "{s:?}");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_asks_for_unsolicited_reporting_and_the_integrity_poll_again() {
    let rig = start(
        TAGS,
        json!({"event_poll_ms": 0, "unsolicited": true}),
        |o| {
            o.set_behaviour(|b| {
                b.auto_unsolicited = true;
                b.startup_null_unsolicited = true;
            });
        },
        1000,
    )
    .await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.float("ai1") == Some(12.0)).await;
    eventually("unsolicited reporting on", 5.0, || rig.sim.unsolicited_enabled() == [true; 3]).await;
    let before = rig.sim.seen();
    assert_eq!((before.enabled.len(), integrity_polls(&before)), (1, 1), "asked for once at the connect");
    assert_eq!(before.unsolicited_confirms, 1, "the start-up message was confirmed");

    // the outstation restarts behind the master's back: its unsolicited reporting is off, its static data changed
    rig.sim.set(Type::Analog, 1, 99.0, ONLINE);
    rig.sim.restart_in_place();
    eventually("unsolicited reporting asked for again", 5.0, || rig.sim.seen().enabled.len() == 2).await;
    eventually("on again", 5.0, || rig.sim.unsolicited_enabled() == [true; 3]).await;
    eventually("the integrity poll", 5.0, || integrity_polls(&rig.sim.seen()) == 2).await;
    // the outstation has counted the request; its answer still has to arrive and go through the push queue
    eventually("the static value that changed without an event", 5.0, || rig.float("ai1") == Some(99.0)).await;
    // and events flow again, by unsolicited response (no event poll runs)
    rig.sim.change(Type::Analog, 0, 3.0, ONLINE, T0_MS + 40);
    eventually("an event after the restart", 5.0, || rig.float("ai0") == Some(3.0)).await;
    let s = rig.clean();
    assert_eq!(s.unsolicited_confirms, 3, "start-up, the restart's start-up and the event: {s:?}");
    assert!(s.forbidden.is_empty(), "the restart bit is not cleared by a WRITE");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_buffer_overflow_leads_to_an_integrity_poll_and_shows_in_the_status() {
    let rig = start(TAGS, json!({"event_poll_ms": 300}), |o| o.set_event_limit(5), 1000).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.float("ai0") == Some(1.0)).await;
    assert_eq!(integrity_polls(&rig.sim.seen()), 1);
    // an event of another point, then so many of ai0 that the first one is pushed out of the buffer
    rig.sim.change(Type::Analog, 1, 77.0, ONLINE, T0_MS + 1);
    for n in 1..=8u64 {
        rig.sim.change(Type::Analog, 0, 100.0 + n as f64, ONLINE, T0_MS + 1 + n);
    }
    eventually("the newest event", 5.0, || rig.float("ai0") == Some(108.0)).await;
    eventually("the integrity poll", 5.0, || integrity_polls(&rig.sim.seen()) == 2).await;
    // the event of ai1 was lost with the overflow; the integrity poll brings its value (the outstation has counted
    // the request; its answer still has to arrive and go through the push queue)
    eventually("the value of the lost event", 5.0, || rig.float("ai1") == Some(77.0)).await;
    let t0 = Instant::now();
    let id = loop {
        let id = rig.worker.identity("S/D").await.unwrap().expect("connected");
        if id["integrity_pending"] == json!(false) || t0.elapsed() > Duration::from_secs(5) {
            break id;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(id["event_buffer_overflows"], json!(1), "{id:?}");
    assert_eq!(id["integrity_pending"], json!(false), "{id:?}");
    assert_eq!(id["update_mode"], json!("subscribe"));
    rig.clean();
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_outstation_goes_bad_and_comes_back_with_its_subscription() {
    let rig = start(TAGS, json!({"event_poll_ms": 100, "_scan_ms": 500}), |_| {}, 300).await;
    live(&rig).await;
    eventually("initial values", 5.0, || rig.float("ai0") == Some(1.0)).await;
    // it stops answering: two unanswered event polls end the connection, and the connect cannot be made
    rig.sim.set_behaviour(|b| b.mute = true);
    eventually("the tags to go bad", 20.0, || rig.get("ai0").quality != Quality::Good).await;
    assert!(matches!(rig.get("ai0").quality, Quality::BadComm | Quality::Stale), "{:?}", rig.get("ai0").quality);
    rig.sim.set(Type::Analog, 0, 6.0, ONLINE); // changed while it was away, without an event
    rig.sim.set_behaviour(|b| b.mute = false);
    eventually("the value again", 20.0, || rig.float("ai0") == Some(6.0)).await;
    live(&rig).await;
    // and an event after the reconnect still arrives
    rig.sim.change(Type::Analog, 0, 7.0, ONLINE, T0_MS + 50);
    eventually("an event", 5.0, || rig.float("ai0") == Some(7.0)).await;
    assert!(rig.sim.seen().connections >= 2);

    // a dropped connection is found at once, not at the next scan (a minute away)
    let connections = rig.sim.seen().connections;
    rig.sim.set(Type::Analog, 0, 8.0, ONLINE);
    rig.sim.hang_up_now();
    eventually("the new connection", 10.0, || rig.sim.seen().connections > connections).await;
    eventually("the value after the hang-up", 10.0, || rig.float("ai0") == Some(8.0)).await;
    let s = rig.sim.seen();
    assert_eq!(s.forbidden, Vec::<u8>::new());
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_outstation_that_refuses_unsolicited_reporting_is_polled_for_its_events() {
    let rig = start(
        TAGS,
        json!({"event_poll_ms": 100, "unsolicited": true}),
        |o| o.set_behaviour(|b| b.refuse_unsolicited = true),
        1000,
    )
    .await;
    live(&rig).await;
    rig.sim.change(Type::Analog, 0, 4.0, ONLINE, T0_MS + 60);
    eventually("the polled event", 5.0, || rig.float("ai0") == Some(4.0)).await;
    let id = rig.worker.identity("S/D").await.unwrap().unwrap();
    assert_eq!(id["unsolicited_enabled"], json!(false));
    rig.clean();
    rig.stop().await;
}

fn dnp3(params: Json) -> Result<DnpDriver, String> {
    let mut d = Device::new("S/D", "S", "D", "dnp3", "127.0.0.1", 20000, vec![]);
    d.params = params.as_object().unwrap().clone();
    DnpDriver::new(&d)
}

#[test]
fn the_plan_says_which_devices_subscribe_and_the_params_are_checked() {
    let tags = [Tag::new("a", "AI:0", DType::Float64)];
    let refs: Vec<&Tag> = tags.iter().collect();
    let blocks = |params: Json| dnp3(params).unwrap().plan(&refs).blocks;
    assert!(!blocks(json!({}))[0].subscribed(), "polling is the default");
    assert!(!blocks(json!({"update_mode": "poll", "event_poll_ms": 10_000}))[0].subscribed());
    assert!(blocks(json!({"update_mode": "subscribe"}))[0].subscribed());
    assert!(blocks(json!({"update_mode": "Subscribe"}))[0].describe().contains("pushed"));

    let err = |params: Json| dnp3(params).err().expect("refused");
    assert!(err(json!({"update_mode": "cov"})).contains("must be poll or subscribe"));
    assert!(err(json!({"event_poll_ms": 10})).contains("event_poll_ms"));
    assert!(err(json!({"event_poll_ms": "fast"})).contains("expected an integer"));
    // nothing would ever report an event
    assert!(err(json!({"update_mode": "subscribe", "event_poll_ms": 0})).contains("unsolicited"));
    assert!(err(json!({"update_mode": "subscribe", "event_poll_ms": 0, "unsolicited": true, "class1_events": false,
        "class2_events": false, "class3_events": false}))
    .contains("unsolicited"));
    assert!(dnp3(json!({"update_mode": "subscribe", "event_poll_ms": 0, "unsolicited": true})).is_ok());
    // a polled device does not mind
    assert!(dnp3(json!({"event_poll_ms": 0})).is_ok());
}
