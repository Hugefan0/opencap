//! A monitored item with a sampling interval above 0 (D-462, D-490): a change that arrives inside the interval is not
//! lost. The stack parks it and looks at it once, too early, and never again; the node manager has to give it a
//! second look at the next sample. A client that asks for 500 ms must still not get changes faster than that, the
//! newest value must arrive, and the queue and the deadband still apply.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opcua::client::{DataChangeCallback, Session};
use opcua::types::{
    AttributeId, DataChangeFilter, DataChangeTrigger, DeadbandType, ExtensionObject, MonitoredItemCreateRequest,
    MonitoringMode, MonitoringParameters, TimestampsToReturn, Variant,
};

use common::*;
use opencap_core::value::Value;

const SAMPLING_MS: f64 = 500.0;
type Seen = Arc<Mutex<Vec<(Instant, u16)>>>;

struct Item {
    seen: Seen,
}

impl Item {
    fn values(&self) -> Vec<u16> {
        self.seen.lock().unwrap().iter().map(|(_, v)| *v).collect()
    }
    fn last(&self) -> Option<u16> {
        self.seen.lock().unwrap().last().map(|(_, v)| *v)
    }
    fn times(&self) -> Vec<Instant> {
        self.seen.lock().unwrap().iter().map(|(t, _)| *t).collect()
    }
}

/// One monitored item on `node` with the given sampling interval, queue size and filter.
async fn watch(s: &Arc<Session>, node: &str, sampling: f64, queue: u32, filter: ExtensionObject) -> Item {
    let seen: Seen = Arc::default();
    let sink = seen.clone();
    let sub = s
        .create_subscription(
            Duration::from_millis(100),
            100,
            10,
            0,
            0,
            true,
            DataChangeCallback::new(move |dv, _| {
                if let Some(Variant::UInt16(v)) = dv.value {
                    sink.lock().unwrap().push((Instant::now(), v));
                }
            }),
        )
        .await
        .unwrap();
    let res = s
        .create_monitored_items(
            sub,
            TimestampsToReturn::Both,
            vec![MonitoredItemCreateRequest {
                item_to_monitor: rv(&nid(&format!("SITE.PLC.{node}")), AttributeId::Value),
                monitoring_mode: MonitoringMode::Reporting,
                requested_parameters: MonitoringParameters {
                    client_handle: 1,
                    sampling_interval: sampling,
                    filter,
                    queue_size: queue,
                    discard_oldest: true,
                },
            }],
        )
        .await
        .unwrap();
    assert!(res[0].result.status_code.is_good());
    Item { seen }
}

fn set(r: &Rig, name: &str, v: i64) {
    let tv = good(Value::Int(v));
    assert!(r.writers[0].update([(name, &tv)]));
}

async fn until(what: &str, within: Duration, mut f: impl FnMut() -> bool) -> Duration {
    let started = Instant::now();
    while !f() {
        assert!(started.elapsed() < within, "{what}: not within {within:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    started.elapsed()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_second_of_two_quick_changes_arrives_within_a_few_sampling_intervals() {
    let r = rig(1, |_| {}).await;
    let (s, _h) = connect(r.port).await;
    let item = watch(&s, "G.T0000", SAMPLING_MS, 1, ExtensionObject::null()).await;
    until("initial value", Duration::from_secs(5), || item.last().is_some()).await;
    set(&r, "G.T0000", 1);
    until("first change", Duration::from_secs(5), || item.last() == Some(1)).await;
    // inside the sampling interval of the value just reported
    set(&r, "G.T0000", 2);
    let took = until("second change", Duration::from_secs(3), || item.last() == Some(2)).await;
    // the next sample, plus one scan: not more than two intervals
    assert!(took <= Duration::from_millis(1100), "the second change took {took:?}");
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_change_just_after_a_sample_arrives_at_the_next_sample_and_not_before() {
    let r = rig(1, |_| {}).await;
    let (s, _h) = connect(r.port).await;
    let item = watch(&s, "G.T0000", SAMPLING_MS, 1, ExtensionObject::null()).await;
    until("initial value", Duration::from_secs(5), || item.last().is_some()).await;
    set(&r, "G.T0000", 1);
    until("first change", Duration::from_secs(5), || item.last() == Some(1)).await;
    let reported = item.times()[1];
    // a short while after that sample, one change only
    tokio::time::sleep(Duration::from_millis(100)).await;
    set(&r, "G.T0000", 2);
    until("the change", Duration::from_secs(3), || item.last() == Some(2)).await;
    let at = item.times()[2];
    let floor = if cfg!(windows) { Duration::from_millis(300) } else { Duration::from_millis(450) };
    assert!(
        at.duration_since(reported) >= floor,
        "reported {:?} after the previous sample, faster than the interval asked for",
        at.duration_since(reported)
    );
    assert!(at.duration_since(reported) <= Duration::from_millis(1300), "late: {:?}", at.duration_since(reported));
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_ends_on_its_last_value_and_never_runs_faster_than_the_interval() {
    let r = rig(1, |_| {}).await;
    let (s, _h) = connect(r.port).await;
    let item = watch(&s, "G.T0000", SAMPLING_MS, 10, ExtensionObject::null()).await;
    until("initial value", Duration::from_secs(5), || item.last().is_some()).await;
    for v in 1..=30 {
        set(&r, "G.T0000", v);
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    until("the last value", Duration::from_secs(4), || item.last() == Some(30)).await;
    // the gap between two reports is not below the interval (a little slack for the clock of the test)
    let times = item.times();
    // (a busy Windows runner delays a publish by a couple of hundred milliseconds and the report after it is on time, so two
    // reports can be 300 ms apart there; a server that ignored the interval would send one every 40 ms, the pace of the burst)
    let floor = if cfg!(windows) { Duration::from_millis(200) } else { Duration::from_millis(350) };
    for w in times.windows(2).skip(1) {
        assert!(w[1].duration_since(w[0]) >= floor, "two reports {:?} apart", w[1] - w[0]);
    }
    // values never go back
    let vals = item.values();
    assert!(vals.windows(2).all(|w| w[0] <= w[1]), "out of order: {vals:?}");
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_newest_value_wins_when_several_changes_arrive_inside_one_interval() {
    let r = rig(1, |_| {}).await;
    let (s, _h) = connect(r.port).await;
    let item = watch(&s, "G.T0000", SAMPLING_MS, 1, ExtensionObject::null()).await;
    until("initial value", Duration::from_secs(5), || item.last().is_some()).await;
    set(&r, "G.T0000", 1);
    until("first change", Duration::from_secs(5), || item.last() == Some(1)).await;
    for v in 2..=6 {
        set(&r, "G.T0000", v);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    until("the newest value", Duration::from_secs(3), || item.last() == Some(6)).await;
    // values 2..=5 were superseded inside the interval and, with a queue of one, are not reported
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(item.values().iter().filter(|v| **v > 1 && **v < 6).count(), 0, "{:?}", item.values());
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_value_inside_the_deadband_is_not_reported_and_one_outside_it_is() {
    let r = rig(1, |_| {}).await;
    let (s, _h) = connect(r.port).await;
    let filter = ExtensionObject::from_message(DataChangeFilter {
        trigger: DataChangeTrigger::StatusValue,
        deadband_type: DeadbandType::Absolute as u32,
        deadband_value: 10.0,
    });
    let item = watch(&s, "G.T0000", SAMPLING_MS, 5, filter).await;
    until("initial value", Duration::from_secs(5), || item.last().is_some()).await;
    set(&r, "G.T0000", 100);
    until("a change beyond the deadband", Duration::from_secs(5), || item.last() == Some(100)).await;
    // inside the deadband, then beyond it, both inside the sampling interval
    set(&r, "G.T0000", 105);
    set(&r, "G.T0000", 150);
    until("the change beyond the deadband", Duration::from_secs(3), || item.last() == Some(150)).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!item.values().contains(&105), "{:?}", item.values());
    // a change inside the deadband of 150 is never reported
    set(&r, "G.T0000", 155);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(item.last(), Some(150), "{:?}", item.values());
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sampling_interval_zero_still_reports_every_change() {
    let r = rig(1, |c| c.min_sampling_interval_ms = 0).await;
    let (s, _h) = connect(r.port).await;
    let item = watch(&s, "G.T0000", 0.0, 10, ExtensionObject::null()).await;
    until("initial value", Duration::from_secs(5), || item.last().is_some()).await;
    for v in 1..=3 {
        set(&r, "G.T0000", v);
        until("the change", Duration::from_secs(3), || item.last() == Some(v as u16)).await;
    }
    assert_eq!(item.values().len(), 4);
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn items_of_one_node_with_different_intervals_each_get_the_newest_value() {
    let r = rig(1, |_| {}).await;
    let (s, _h) = connect(r.port).await;
    let slow = watch(&s, "G.T0000", 1500.0, 1, ExtensionObject::null()).await;
    let fast = watch(&s, "G.T0000", 200.0, 1, ExtensionObject::null()).await;
    until("initial values", Duration::from_secs(5), || slow.last().is_some() && fast.last().is_some()).await;
    set(&r, "G.T0000", 1);
    until("first change", Duration::from_secs(5), || slow.last() == Some(1) && fast.last() == Some(1)).await;
    set(&r, "G.T0000", 2);
    until("fast item", Duration::from_secs(2), || fast.last() == Some(2)).await;
    until("slow item", Duration::from_secs(5), || slow.last() == Some(2)).await;
    r.stop().await;
}
