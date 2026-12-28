//! `update_mode: subscribe` (D-461) against our own OPC UA server (`opentag-north-opcua`): monitored items
//! whose notifications reach the tag store through the worker's push path (D-460). Every server binds port
//! 0 and every wait is on a condition.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use opentag_core::config::{Channel, DType, Device, OpcUaServerCfg, Tag};
use opentag_core::driver::{Driver, DriverFactory, SubscribeGroup, SubscribeRequest};
use opentag_core::health::{HealthStatus, State};
use opentag_core::push::PushQueue;
use opentag_core::registry::{device_plan_json, plan_device};
use opentag_core::store::{Change, ChangeReceiver, DeviceWriter, TagStore};
use opentag_core::value::{mono, now_utc, Quality, TagValue, Value};
use opentag_core::worker::{ChannelWorker, WorkerOptions};
use opentag_driver_opcua_client::{OpcUaClientDriver, OpcUaParams};
use opentag_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opentag_north_opcua::OpcUaNorth;
use opentag_testkit::wait::eventually;

fn scratch(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "opentag-uasub-{tag}-{}-{}",
        std::process::id(),
        now_utc().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The OPC UA server under test. Its values are those of the device `SITE/PLC` in its own tag store, which
/// the test changes through `set`.
struct Server {
    port: u16,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Result<(), String>>,
    writer: DeviceWriter,
}

/// Fast enough for a test: the server takes a changed value into its address space every 10 ms, publishes
/// as fast as 20 ms and samples as fast as asked.
fn fast(cfg: &mut OpcUaServerCfg) {
    cfg.update_ms = 10;
    cfg.min_publishing_interval_ms = 20;
    cfg.min_sampling_interval_ms = 0;
}

/// `t0` is when the values last changed.
async fn start(
    listener: tokio::net::TcpListener,
    names: &[String],
    edit: &dyn Fn(&mut OpcUaServerCfg),
    t0: DateTime<Utc>,
) -> Server {
    let port = listener.local_addr().unwrap().port();
    let tags: Vec<Tag> =
        names.iter().enumerate().map(|(i, n)| Tag::new(n, &format!("{}", 40001 + i), DType::Int32)).collect();
    let dev = Device::new("SITE/PLC", "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags);
    let store = Arc::new(TagStore::with_options(64, None));
    let writer = store.register(&dev);
    let initial: Vec<(String, TagValue)> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), TagValue::new(Some(Value::Int(i as i64)), Quality::Good, Some(t0))))
        .collect();
    writer.update(initial.iter().map(|(n, tv)| (n.as_str(), tv)));
    let mut cfg = OpcUaServerCfg {
        enabled: true,
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opentag"),
        anonymous: true,
        pki_dir: Some(scratch("server").to_string_lossy().to_string()),
        ..OpcUaServerCfg::default()
    };
    fast(&mut cfg);
    edit(&mut cfg);
    let north = OpcUaNorth::new(cfg, vec![dev], &|_| None).unwrap().with_listener(listener);
    let status = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("opcua", store.reader(), status);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let task = tokio::spawn(async move { Box::new(north).run(ctx).await.map_err(|e| e.to_string()) });
    Server { port, shutdown, task, writer }
}

async fn serve(names: &[&str], edit: &dyn Fn(&mut OpcUaServerCfg)) -> Server {
    serve_since(names, edit, now_utc()).await
}

/// A server whose values last changed at `t0`.
async fn serve_since(names: &[&str], edit: &dyn Fn(&mut OpcUaServerCfg), t0: DateTime<Utc>) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    start(listener, &names, edit, t0).await
}

/// A server on `port` again, after the test stopped the one that had it. Only the bind is retried.
async fn serve_again(port: u16, names: &[&str]) -> Server {
    let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    let mut last = None;
    for _ in 0..50 {
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => return start(listener, &names, &|_| {}, now_utc()).await,
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("port {port} did not come free again: {last:?}");
}

impl Server {
    /// The value changes at its source at `ts`.
    fn set(&self, tag: &str, v: i64, ts: DateTime<Utc>) {
        self.writer.update([(tag, &TagValue::new(Some(Value::Int(v)), Quality::Good, Some(ts)))]);
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

fn node(name: &str) -> String {
    format!("ns=2;s=SITE.PLC.{name}")
}

/// A subscribing device with one tag per name, the tag named like the server's.
fn device(port: u16, names: &[&str], scan_ms: i64, params: serde_json::Value) -> Device {
    // a device id of its own: the push counters in `/metrics` are per device id and the tests share a process
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let name = format!("UA{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let tags = names.iter().map(|n| Tag::new(n, &node(n), DType::Int32)).collect();
    let mut d = Device::new(&format!("S/{name}"), "S", &name, "opcua_client", "127.0.0.1", i64::from(port), tags);
    d.timeout_ms = 3000;
    d.scan_ms = scan_ms;
    d.min_scan_ms = 1;
    d.params.insert("endpoint".into(), json!(format!("opc.tcp://127.0.0.1:{port}/opentag")));
    d.params.insert("pki_dir".into(), json!(scratch("client").to_string_lossy()));
    d.params.insert("update_mode".into(), json!("subscribe"));
    for (k, v) in params.as_object().unwrap() {
        d.params.insert(k.clone(), v.clone());
    }
    d
}

struct Client {
    dev: Device,
    store: Arc<TagStore>,
    worker: Arc<ChannelWorker>,
}

impl Client {
    fn start(dev: Device) -> Self {
        let factory: DriverFactory = Arc::new(|d| Ok(Box::new(OpcUaClientDriver::new(d)?) as Box<dyn Driver>));
        let plans = IndexMap::from([(dev.id.clone(), Arc::new(plan_device(&dev, &factory)))]);
        let channel =
            Channel { name: dev.channel.clone(), enabled: true, description: None, devices: vec![dev.clone()] };
        let store = Arc::new(TagStore::new());
        let opts = WorkerOptions {
            start_jitter: 0.0,
            stats_interval_s: 0.0,
            backoff_base_s: 0.1,
            backoff_max_s: 0.5,
            ..Default::default()
        };
        let worker = ChannelWorker::new(&channel, &plans, store.clone(), factory, opts);
        worker.start();
        Self { dev, store, worker }
    }

    fn get(&self, tag: &str) -> TagValue {
        self.store.get(&self.dev.id, tag).unwrap()
    }

    fn int(&self, tag: &str) -> Option<i64> {
        match self.get(tag) {
            TagValue { value: Some(Value::Int(v)), quality: Quality::Good, .. } => Some(v),
            _ => None,
        }
    }

    fn push(&self) -> opentag_core::worker::PushStatus {
        self.worker.device_status(&self.dev.id).unwrap().push.expect("a device that subscribes")
    }

    async fn subscribed(&self) {
        eventually("the subscription", 20.0, || self.worker.device_status(&self.dev.id).unwrap().push.unwrap().live)
            .await;
    }
}

/// Every change of `tag` the bus has carried so far, in order.
fn changes_of(rx: &mut ChangeReceiver, tag: &str, into: &mut Vec<TagValue>) {
    while let Ok(change) = rx.try_recv() {
        let Change::Batch(batch) = change else { panic!("the test fell behind the change bus") };
        into.extend(batch.iter().filter(|(name, _)| *name == tag).map(|(_, tv)| tv.clone()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_arrives_well_inside_one_scan_period_with_the_servers_timestamp() {
    let s = serve(&["Pv", "Count"], &|_| {}).await;
    // a 60 s scan: nothing below can come from a scan. Sampled every 100 ms, as an engine asks of a server in
    // the field (D-490 made a change inside that interval reach the client)
    let c = Client::start(device(
        s.port,
        &["Pv", "Count"],
        60_000,
        json!({"publishing_interval_ms": 50, "sampling_interval_ms": 100}),
    ));
    c.subscribed().await;
    // the server reports each item's current value when the item is created
    eventually("the initial values", 20.0, || c.int("Pv") == Some(0) && c.int("Count") == Some(1)).await;
    let push = c.push();
    assert_eq!((push.subscribed_tags, push.refused.len()), (2, 0));

    let changed = now_utc();
    let t0 = mono();
    s.set("Pv", 42, changed);
    eventually("the change", 20.0, || c.int("Pv") == Some(42)).await;
    let took = mono() - t0;
    assert!(took < 15.0, "{took:.1} s is not well inside the 60 s scan period");
    // the server's time for the change: its own, or, when it came inside the 100 ms sampling interval of the
    // value before, the end of that interval
    let pv = c.get("Pv");
    let late = (pv.source_ts.unwrap() - changed).num_milliseconds();
    assert!((0..=100).contains(&late), "source_ts {:?} is {late} ms after the change ({changed})", pv.source_ts);
    assert!(c.push().updates >= 3, "two initial values and the change came by push");
    c.worker.stop().await;
    s.stop().await;
}

/// The defect of D-462: a second change inside the sampling interval of the first was not reported until the
/// node changed again.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_inside_the_sampling_interval_of_the_last_one_still_arrives() {
    let s = serve(&["Pv"], &|_| {}).await;
    let c = Client::start(device(
        s.port,
        &["Pv"],
        60_000,
        json!({"publishing_interval_ms": 50, "sampling_interval_ms": 400}),
    ));
    c.subscribed().await;
    eventually("the initial value", 20.0, || c.int("Pv") == Some(0)).await;
    let mut rx = c.store.subscribe("test");
    let t0 = mono();
    s.set("Pv", 1, now_utc());
    eventually("the first change", 20.0, || c.int("Pv") == Some(1)).await;
    // inside the 400 ms of the value just reported, and then no change at all
    s.set("Pv", 2, now_utc());
    eventually("the second change", 20.0, || c.int("Pv") == Some(2)).await;
    let took = mono() - t0;
    assert!(took < 5.0, "{took:.1} s for two changes at 400 ms sampling");
    let mut seen = Vec::new();
    changes_of(&mut rx, "Pv", &mut seen);
    let values: Vec<Option<Value>> = seen.iter().map(|tv| tv.value.clone()).collect();
    assert_eq!(values, vec![Some(Value::Int(1)), Some(Value::Int(2))], "each change once, in order");
    c.worker.stop().await;
    s.stop().await;
}

/// No subscription params at all: sampled at the scan rate, published at the scan rate but at least every
/// 5 s. The tag scans every 60 s, so the item is sampled every 60 s: a value that changes after a quiet hour (the
/// values below last changed an hour ago) is a new sample at once and arrives with the next publish. One that
/// changed inside the 60 s would wait for the next sample, which is what the client asked for.
#[tokio::test(flavor = "multi_thread")]
async fn with_the_defaults_a_change_of_a_slow_tag_arrives_within_the_publishing_interval() {
    let s = serve_since(&["Pv"], &|_| {}, now_utc() - chrono::Duration::hours(1)).await;
    let c = Client::start(device(s.port, &["Pv"], 60_000, json!({})));
    c.subscribed().await;
    eventually("the initial value", 20.0, || c.int("Pv") == Some(0)).await;
    let t0 = mono();
    s.set("Pv", 42, now_utc());
    eventually("the change", 30.0, || c.int("Pv") == Some(42)).await;
    let took = mono() - t0;
    assert!(took < 20.0, "{took:.1} s: the 60 s scan rate is not what delivered it");
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn several_changes_between_two_scans_are_all_seen_in_order() {
    let s = serve(&["Pv"], &|_| {}).await;
    // one publish a second: the changes below wait in the monitored item's queue and arrive together
    let c = Client::start(device(
        s.port,
        &["Pv"],
        60_000,
        json!({"publishing_interval_ms": 1000, "sampling_interval_ms": 0}),
    ));
    c.subscribed().await;
    eventually("the initial value", 20.0, || c.int("Pv") == Some(0)).await;
    let mut rx = c.store.subscribe("test");
    let t0 = now_utc();
    let at = |i: i64| t0 + chrono::Duration::milliseconds(i);
    for i in 1..=5 {
        s.set("Pv", 100 + i, at(i));
        // the server takes its values every 10 ms: give it each one (pacing of the stimulus, not a wait for
        // an outcome)
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eventually("the last change", 20.0, || c.int("Pv") == Some(105)).await;
    let mut seen = Vec::new();
    changes_of(&mut rx, "Pv", &mut seen);
    let got: Vec<(Option<Value>, Option<DateTime<Utc>>)> =
        seen.iter().map(|tv| (tv.value.clone(), tv.source_ts)).collect();
    let want: Vec<(Option<Value>, Option<DateTime<Utc>>)> =
        (1..=5).map(|i| (Some(Value::Int(100 + i)), Some(at(i)))).collect();
    assert_eq!(got, want, "every change, in order, each with its own source time");
    assert_eq!(c.push().overflow, 0);
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_the_server_refuses_to_monitor_is_polled_and_reported() {
    // the server monitors two items in all; the device asks for three and for a node that does not exist
    let s = serve(&["A", "B", "C"], &|c| c.max_monitored_items = 2).await;
    let c = Client::start(device(
        s.port,
        &["A", "B", "C", "Nope"],
        200,
        json!({"publishing_interval_ms": 50, "sampling_interval_ms": 0}),
    ));
    c.subscribed().await;
    eventually("every tag that exists", 20.0, || (c.int("A"), c.int("B"), c.int("C")) == (Some(0), Some(1), Some(2)))
        .await;
    let push = c.push();
    assert_eq!(push.subscribed_tags, 2, "{push:?}");
    let refused: Vec<(&str, &str)> = push.refused.iter().map(|(t, why)| (t.as_str(), why.as_str())).collect();
    assert_eq!(refused.len(), 2, "{refused:?}");
    assert!(refused.iter().any(|(t, why)| *t == "Nope" && why.contains("BadNodeIdUnknown")), "{refused:?}");
    let capped = refused.iter().find(|(t, _)| *t != "Nope").unwrap();
    assert!(capped.1.contains("BadTooManyMonitoredItems"), "{refused:?}");
    assert_eq!(c.worker.device_status(&c.dev.id).unwrap().scanned_tags, 4);
    // the node that does not exist is read like any polled one: bad_config, as in poll mode
    eventually("the missing node", 20.0, || c.get("Nope").quality == Quality::BadConfig).await;

    // the refused tag still follows the server, by reads at the scan rate; a monitored one by notification
    let polled = capped.0;
    let monitored = ["A", "B", "C"].into_iter().find(|t| *t != polled).unwrap();
    let before = c.push().updates;
    s.set(polled, 70, now_utc());
    s.set(monitored, 80, now_utc());
    eventually("the polled tag", 20.0, || c.int(polled) == Some(70)).await;
    eventually("the monitored tag", 20.0, || c.int(monitored) == Some(80)).await;
    assert_eq!(c.push().updates - before, 1, "one value came by push, the other by a read");
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_caps_a_subscription_is_served_by_several_subscriptions() {
    // two items a subscription: the whole request over the cap is refused by the server
    let s = serve(&["A", "B", "C", "D"], &|c| c.max_monitored_items_per_subscription = 2).await;
    let names = ["A", "B", "C", "D"];
    let one = Client::start(device(s.port, &names, 200, json!({"publishing_interval_ms": 50})));
    one.subscribed().await;
    eventually("every tag, polled", 20.0, || names.iter().all(|n| one.int(n).is_some())).await;
    let push = one.push();
    assert_eq!((push.subscribed_tags, push.refused.len()), (0, 4), "{push:?}");
    assert!(push.refused["A"].contains("BadTooManyMonitoredItems"), "{push:?}");
    one.worker.stop().await;

    // `max_items_per_subscription` splits the device over two subscriptions
    let two = Client::start(device(
        s.port,
        &names,
        60_000,
        json!({"publishing_interval_ms": 50, "sampling_interval_ms": 0, "max_items_per_subscription": 2}),
    ));
    two.subscribed().await;
    eventually("every tag, pushed", 20.0, || names.iter().all(|n| two.int(n).is_some())).await;
    let push = two.push();
    assert_eq!((push.subscribed_tags, push.refused.len()), (4, 0), "{push:?}");
    s.set("D", 9, now_utc());
    eventually("a change on the second subscription", 20.0, || two.int("D") == Some(9)).await;
    two.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_server_gets_its_subscriptions_again() {
    let s = serve(&["Pv"], &|_| {}).await;
    let port = s.port;
    let c = Client::start(device(port, &["Pv"], 200, json!({"publishing_interval_ms": 50, "sampling_interval_ms": 0})));
    c.subscribed().await;
    eventually("the initial value", 20.0, || c.int("Pv") == Some(0)).await;
    s.set("Pv", 5, now_utc());
    eventually("a change", 20.0, || c.int("Pv") == Some(5)).await;

    s.stop().await;
    eventually("bad_comm without a server", 20.0, || c.get("Pv").quality == Quality::BadComm).await;
    assert_eq!(c.get("Pv").value, Some(Value::Int(5)), "the last value is kept");
    assert!(!c.push().live);

    let s = serve_again(port, &["Pv"]).await;
    // nobody tells the worker: it connects again and subscribes again
    eventually("the new server's value", 30.0, || c.int("Pv") == Some(0)).await;
    c.subscribed().await;
    let before = c.push().updates;
    s.set("Pv", 6, now_utc());
    eventually("a change from the new subscription", 20.0, || c.int("Pv") == Some(6)).await;
    assert!(c.push().updates > before, "it came by notification: the device has nothing to poll");
    eventually("state ok", 20.0, || c.worker.device_status(&c.dev.id).unwrap().state == State::Ok).await;
    c.worker.stop().await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quiet_subscription_stays_good_by_its_keep_alives_and_stop_ends_the_session_task() {
    let s = serve(&["Pv"], &|_| {}).await;
    let baseline = tokio::runtime::Handle::current().metrics().num_alive_tasks();
    // stale after 600 ms without a read; a keep-alive every 300 ms; dead after 2 x 300 ms + the 1 s timeout
    let mut dev = device(s.port, &["Pv"], 200, json!({"publishing_interval_ms": 100, "keepalive_ms": 300}));
    dev.timeout_ms = 1000;
    let c = Client::start(dev);
    c.subscribed().await;
    eventually("the initial value", 20.0, || c.int("Pv") == Some(0)).await;
    let mut rx = c.store.subscribe("test");
    let mut seen = Vec::new();
    let until = mono() + 4.0; // the value does not change: only keep-alives arrive
    while mono() < until {
        changes_of(&mut rx, "Pv", &mut seen);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        seen.is_empty(),
        "an unchanged value of a live subscription went stale, or the subscription was made again: {seen:?}"
    );
    assert_eq!(c.get("Pv").quality, Quality::Good);
    let status = c.worker.device_status(&c.dev.id).unwrap();
    assert_eq!((status.state, status.errors), (State::Ok, 0), "{status:?}");

    c.worker.stop().await;
    s.stop().await;
    eventually("the session's tasks to end", 20.0, || {
        tokio::runtime::Handle::current().metrics().num_alive_tasks() <= baseline
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_few_thousand_items_are_monitored_and_follow_their_changes() {
    const N: usize = 3000;
    let names: Vec<String> = (0..N).map(|i| format!("T{i:04}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let s = serve(&refs, &|_| {}).await;
    let mut dev = device(s.port, &refs, 2000, json!({"publishing_interval_ms": 100, "max_items": 1000}));
    dev.timeout_ms = 10_000;
    let c = Client::start(dev);
    eventually("the subscription", 60.0, || c.push().live).await;
    let push = c.push();
    assert_eq!((push.subscribed_tags, push.refused.len()), (N as u64, 0));
    // (a wait that says how far it got)
    async fn all(c: &Client, what: &str, want: &[(String, i64)]) {
        let deadline = mono() + 60.0;
        loop {
            let have = want.iter().filter(|(n, v)| c.int(n) == Some(*v)).count();
            if have == want.len() {
                return;
            }
            let status = c.worker.device_status(&c.dev.id);
            assert!(mono() < deadline, "{have} of {} {what} after 60 s: {status:?}", want.len());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let initial: Vec<(String, i64)> = (0..N).map(|i| (names[i].clone(), i as i64)).collect();
    all(&c, "initial values", &initial).await;

    // every tenth item changes
    let ts = now_utc();
    let changed: Vec<(String, TagValue)> = (0..N)
        .step_by(10)
        .map(|i| (names[i].clone(), TagValue::new(Some(Value::Int(-(i as i64) - 1)), Quality::Good, Some(ts))))
        .collect();
    s.writer.update(changed.iter().map(|(n, tv)| (n.as_str(), tv)));
    let want: Vec<(String, i64)> = (0..N).step_by(10).map(|i| (names[i].clone(), -(i as i64) - 1)).collect();
    all(&c, "changes", &want).await;
    assert_eq!(c.int(&names[1]), Some(1), "the others are as they were");
    let push = c.push();
    assert_eq!(push.overflow, 0, "{push:?}");
    assert!(push.updates >= (N + N / 10) as u64, "{push:?}");
    c.worker.stop().await;
    s.stop().await;
}

/// The driver alone, with the push queue the worker would give it: what it asks the server for and what it
/// reports when the server goes away.
#[tokio::test(flavor = "multi_thread")]
async fn the_driver_names_its_keep_alive_delivers_initial_values_and_reports_a_lost_session() {
    let s = serve(&["A", "B"], &|_| {}).await;
    let dev = device(s.port, &["A", "B"], 1000, json!({}));
    let mut d = OpcUaClientDriver::new(&dev).unwrap();
    let tags: Vec<&Tag> = dev.tags.iter().collect();
    let plan = d.plan(&tags);
    let request = SubscribeRequest { groups: vec![SubscribeGroup { rate_ms: 1000, blocks: plan.blocks.clone() }] };
    let queue = PushQueue::new(64);

    // not connected: an error, not a refusal
    assert!(d.subscribe(&request, queue.open()).await.is_err());
    d.connect().await.unwrap();
    let outcome = d.subscribe(&request, queue.open()).await.unwrap();
    assert!(outcome.refused.is_empty(), "{outcome:?}");
    // publishing at the 1 s scan rate, a keep-alive after 5 of them: dead after two missed and the 3 s timeout
    assert_eq!(outcome.keepalive, Some(Duration::from_secs(13)));
    let mut got: BTreeMap<String, Option<Value>> = BTreeMap::new();
    eventually("both initial values", 20.0, || {
        got.extend(queue.take().into_iter().map(|u| (u.tag, u.value.value)));
        got.len() == 2
    })
    .await;
    assert_eq!(got, BTreeMap::from([("A".to_string(), Some(Value::Int(0))), ("B".to_string(), Some(Value::Int(1)))]));
    assert_eq!(queue.lost(), None);

    s.stop().await;
    eventually("the lost session", 20.0, || queue.lost().is_some()).await;
    assert!(queue.lost().unwrap().contains("the session ended"), "{:?}", queue.lost());
    assert!(!d.connected());
    d.close().await;

    // an empty request asks the server for nothing
    let empty = d.subscribe(&SubscribeRequest { groups: vec![] }, queue.open()).await.unwrap();
    assert_eq!((empty.refused.len(), empty.keepalive), (0, None));
}

#[test]
fn the_plan_marks_subscribed_blocks_without_a_connection() {
    let dev = device(1, &["A", "B", "C"], 1000, json!({"max_items": 2}));
    let factory: DriverFactory = Arc::new(|d| Ok(Box::new(OpcUaClientDriver::new(d)?) as Box<dyn Driver>));
    let dp = plan_device(&dev, &factory);
    assert_eq!((dp.subscribed_tags(), dp.uses_push(), dp.wire_requests()), (3, true, 0));
    let j = device_plan_json(&dp, 10.0);
    assert_eq!(j["subscribed_tags"], 3);
    assert_eq!(j["block_plan"][0]["delivery"], "subscribed");
    assert_eq!(j["block_plan"][0]["describe"], "UA monitor 2 nodes");

    // the default stays polled
    let mut polled = dev.clone();
    polled.params.remove("update_mode");
    let dp = plan_device(&polled, &factory);
    assert_eq!((dp.subscribed_tags(), dp.uses_push(), dp.wire_requests()), (0, false, 2));
    assert_eq!(device_plan_json(&dp, 10.0)["block_plan"][0]["describe"], "UA read 2 nodes");
}

#[test]
fn the_subscription_params_are_checked_in_subscribe_mode_only() {
    let params = |p: serde_json::Value| OpcUaParams::from_device(&device(1, &[], 1000, p));
    let p = params(json!({})).unwrap();
    assert!(p.subscribe);
    assert_eq!((p.publishing_interval_ms, p.sampling_interval_ms, p.queue_size), (None, None, None));
    assert_eq!((p.keepalive_ms, p.max_items_per_subscription), (5000, None));
    // KEPServerEX's name for the mode
    assert!(params(json!({"update_mode": "Exception"})).unwrap().subscribe);
    assert!(!params(json!({"update_mode": "poll"})).unwrap().subscribe);
    assert!(params(json!({"update_mode": "push"})).unwrap_err().contains("expected poll or subscribe"));
    for (key, bad) in [
        ("publishing_interval_ms", json!(0)),
        ("sampling_interval_ms", json!(-2)),
        ("queue_size", json!(0)),
        ("keepalive_ms", json!(50)),
        ("max_items_per_subscription", json!(0)),
        ("queue_size", json!("ten")),
    ] {
        let e = params(json!({key: bad.clone()})).unwrap_err();
        assert!(e.contains(key), "{key}={bad}: {e}");
    }
    let p = params(json!({"publishing_interval_ms": 250, "sampling_interval_ms": -1, "queue_size": 5})).unwrap();
    assert_eq!((p.publishing_interval_ms, p.sampling_interval_ms, p.queue_size), (Some(250), Some(-1), Some(5)));
    // a polled device ignores them, as it always did (a KEPServerEX import carries the two intervals)
    let p = params(json!({"update_mode": "poll", "publishing_interval_ms": 0, "sampling_interval_ms": "x"})).unwrap();
    assert_eq!((p.subscribe, p.publishing_interval_ms, p.sampling_interval_ms), (false, None, None));
}

/// D-511: the tags of a disabled group are not monitored, as a tag with `enabled: false` is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_group_is_not_subscribed_and_a_group_rate_reaches_the_plan() {
    let s = serve(&["Pv", "A", "B"], &|_| {}).await;
    let mut dev =
        device(s.port, &["Pv", "A", "B"], 60_000, json!({"publishing_interval_ms": 50, "sampling_interval_ms": 0}));
    dev.tags[1].name = "Off.A".into();
    dev.tags[2].name = "Slow.B".into();
    dev.groups = vec![
        opentag_core::config::TagGroup { enabled: false, ..opentag_core::config::TagGroup::new("Off") },
        opentag_core::config::TagGroup { scan_ms: Some(30_000), ..opentag_core::config::TagGroup::new("Slow") },
    ];
    opentag_core::config::groups::fold_device(&mut dev);
    // the plan: a 60 s class for `Pv` and a 30 s class for the group's tag; nothing for the disabled one
    let factory: DriverFactory = Arc::new(|d| Ok(Box::new(OpcUaClientDriver::new(d)?) as Box<dyn Driver>));
    let j = device_plan_json(&plan_device(&dev, &factory), 10.0);
    let rates: Vec<(i64, i64)> = j["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["rate_ms"].as_i64().unwrap(), g["tags"].as_i64().unwrap()))
        .collect();
    assert_eq!(rates, [(30_000, 1), (60_000, 1)], "{j}");
    let c = Client::start(dev);
    c.subscribed().await;
    eventually("the initial values", 20.0, || c.int("Pv") == Some(0) && c.int("Slow.B") == Some(2)).await;
    assert_eq!(c.push().subscribed_tags, 2, "Pv and Slow.B; Off.A is not monitored");
    assert!(c.store.get(&c.dev.id, "Off.A").is_none(), "the store has no such tag");
    // a change of its node reaches nobody: the other two follow theirs
    s.set("A", 7, now_utc());
    s.set("Pv", 8, now_utc());
    eventually("the monitored change", 20.0, || c.int("Pv") == Some(8)).await;
    assert!(c.store.get(&c.dev.id, "Off.A").is_none());
    c.worker.stop().await;
    s.stop().await;
}
