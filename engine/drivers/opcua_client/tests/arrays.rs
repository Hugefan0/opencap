//! Array tags and dates (D-470, D-472) read from our own OPC UA server (`opentag-north-opcua`) both ways: by a polled
//! Read and through a monitored item's notifications (`update_mode: subscribe`, D-461). The two paths share one
//! decoder, and this proves it from the outside: every tag has the same value, quality and source time whichever way
//! it arrived, for arrays of one and two dimensions, a date, an array of dates, and the tags whose shape is not the
//! node's. The server binds port 0 and every wait is on a condition.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use opentag_core::time::Timestamp;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use opentag_core::config::{DType, Device, OpcUaServerCfg, Tag};
use opentag_core::driver::{Driver, SubscribeGroup, SubscribeRequest};
use opentag_core::health::{HealthStatus, State};
use opentag_core::push::PushQueue;
use opentag_core::store::{DeviceWriter, TagStore};
use opentag_core::value::{mono, now_utc, Quality, TagValue, Value};
use opentag_driver_opcua_client::OpcUaClientDriver;
use opentag_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opentag_north_opcua::OpcUaNorth;
use opentag_testkit::wait::eventually;

fn scratch(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("opentag-uaarr-{tag}-{}-{}", std::process::id(), now_utc().filetime()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn shaped(name: &str, address: &str, dtype: DType, dims: &[u32]) -> Tag {
    Tag { array: Some(dims.to_vec()), ..Tag::new(name, address, dtype) }
}

fn ints(v: &[i64]) -> Value {
    Value::List(v.iter().map(|i| Value::Int(*i)).collect())
}

fn floats(v: &[f64]) -> Value {
    Value::List(v.iter().map(|f| Value::Float(*f)).collect())
}

fn texts(v: &[&str]) -> Value {
    Value::List(v.iter().map(|s| Value::Str((*s).to_string())).collect())
}

struct Server {
    port: u16,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Result<(), String>>,
    writer: DeviceWriter,
}

impl Server {
    /// A server whose device `SITE/PLC` has an array of three, a grid of two rows of three, a date, two dates and a
    /// plain number.
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let tags = vec![
            shaped("Levels", "CONST(1)", DType::Int16, &[3]),
            shaped("Grid", "CONST(1)", DType::Float64, &[2, 3]),
            Tag::new("Stamp", "TIME", DType::Date),
            shaped("Stamps", "TIME", DType::Date, &[2]),
            Tag::new("Plain", "CONST(1)", DType::Int32),
        ];
        let dev = Device::new("SITE/PLC", "SITE", "PLC", "simulator", "", 0, tags);
        dev.validate().unwrap();
        let store = Arc::new(TagStore::with_options(64, None));
        let writer = store.register(&dev);
        let mut cfg = OpcUaServerCfg {
            enabled: true,
            endpoint: format!("opc.tcp://127.0.0.1:{port}/opentag"),
            anonymous: true,
            pki_dir: Some(scratch("server").to_string_lossy().to_string()),
            ..OpcUaServerCfg::default()
        };
        (cfg.update_ms, cfg.min_publishing_interval_ms, cfg.min_sampling_interval_ms) = (10, 20, 0);
        let north = OpcUaNorth::new(cfg, vec![dev], &|_| None).unwrap().with_listener(listener);
        let status = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
        let mut ctx = NorthContext::new("opcua", store.reader(), status);
        let shutdown = CancellationToken::new();
        ctx.shutdown = shutdown.clone();
        let task = tokio::spawn(async move { Box::new(north).run(ctx).await.map_err(|e| e.to_string()) });
        Self { port, shutdown, task, writer }
    }

    fn set(&self, tag: &str, v: Value, ts: Timestamp) {
        self.writer.update([(tag, &TagValue::new(Some(v), Quality::Good, Some(ts)))]);
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

/// The tags of a client of that server: the arrays in their own shape, and the ones that are wrong on purpose.
fn client_tags() -> Vec<Tag> {
    let node = |name: &str| format!("ns=2;s=SITE.PLC.{name}");
    vec![
        shaped("Levels", &node("Levels"), DType::Int16, &[3]),
        shaped("LevelsWide", &node("Levels"), DType::Float32, &[3]),
        shaped("Grid", &node("Grid"), DType::Float64, &[2, 3]),
        Tag::new("Stamp", &node("Stamp"), DType::Date),
        shaped("Stamps", &node("Stamps"), DType::Date, &[2]),
        Tag::new("Plain", &node("Plain"), DType::Int32),
        // not the node's shape, or not an array at all: bad_decode, on either path
        shaped("Short", &node("Levels"), DType::Int16, &[2]),
        shaped("Flat", &node("Grid"), DType::Float64, &[6]),
        Tag::new("Single", &node("Levels"), DType::Int16),
        shaped("NotArray", &node("Plain"), DType::Int32, &[1]),
    ]
}

fn device(port: u16, name: &str, subscribe: bool) -> Device {
    let mut d =
        Device::new(&format!("S/{name}"), "S", name, "opcua_client", "127.0.0.1", i64::from(port), client_tags());
    d.timeout_ms = 3000;
    d.scan_ms = 100;
    d.params.insert("endpoint".into(), json!(format!("opc.tcp://127.0.0.1:{port}/opentag")));
    d.params.insert("pki_dir".into(), json!(scratch("client").to_string_lossy()));
    if subscribe {
        d.params.insert("update_mode".into(), json!("subscribe"));
    }
    d.validate().unwrap();
    d
}

/// What matters of a tag value for "the same": the store's own time of arrival is not part of it.
fn seen(tv: &TagValue) -> (Option<Value>, Quality, Option<Timestamp>) {
    (tv.value.clone(), tv.quality, tv.source_ts)
}

async fn poll(d: &mut OpcUaClientDriver, dev: &Device) -> HashMap<String, TagValue> {
    let tags: Vec<&Tag> = dev.tags.iter().collect();
    let plan = d.plan(&tags);
    assert!(plan.invalid.is_empty(), "{:?}", plan.invalid);
    let mut out = HashMap::new();
    for b in &plan.blocks {
        out.extend(d.read(b.as_ref()).await.unwrap());
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_monitored_item_delivers_an_array_or_a_date_exactly_as_a_read_does() {
    let s = Server::start().await;
    let t0 = now_utc();
    let stamp = "2026-11-16T10:15:00.250Z";
    s.set("Levels", ints(&[310, -295, 280]), t0);
    s.set("Grid", Value::List(vec![floats(&[1.5, 2.5, 3.5]), floats(&[-1.0, 0.0, 8.25])]), t0);
    s.set("Stamp", Value::Str(stamp.into()), t0);
    s.set("Stamps", texts(&[stamp, "1999-12-31T23:59:59.000Z"]), t0);
    s.set("Plain", Value::Int(7), t0);

    // the polled client; the server takes a value into its address space within its update period
    let polled_dev = device(s.port, "POLLED", false);
    let mut polled = OpcUaClientDriver::new(&polled_dev).unwrap();
    polled.connect().await.unwrap();
    let mut read = poll(&mut polled, &polled_dev).await;
    let deadline = mono() + 20.0;
    while read["Plain"].value != Some(Value::Int(7)) || read["Levels"].value.is_none() {
        assert!(mono() < deadline, "the server did not serve the values: {read:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
        read = poll(&mut polled, &polled_dev).await;
    }
    assert_eq!(read["Levels"].value, Some(ints(&[310, -295, 280])));
    assert_eq!(read["LevelsWide"].value, Some(floats(&[310.0, -295.0, 280.0])));
    assert_eq!(read["Grid"].value, Some(Value::List(vec![floats(&[1.5, 2.5, 3.5]), floats(&[-1.0, 0.0, 8.25])])));
    assert_eq!(read["Stamp"].value, Some(Value::Str(stamp.into())));
    assert_eq!(read["Stamps"].value, Some(texts(&[stamp, "1999-12-31T23:59:59.000Z"])));
    for bad in ["Short", "Flat", "Single", "NotArray"] {
        assert_eq!((read[bad].quality, read[bad].value.clone()), (Quality::BadDecode, None), "{bad}");
    }

    // the subscribing client: the first notification of every item is its current value
    let sub_dev = device(s.port, "SUBSCRIBED", true);
    let mut subscribed = OpcUaClientDriver::new(&sub_dev).unwrap();
    subscribed.connect().await.unwrap();
    let tags: Vec<&Tag> = sub_dev.tags.iter().collect();
    let plan = subscribed.plan(&tags);
    assert!(plan.invalid.is_empty(), "{:?}", plan.invalid);
    let request = SubscribeRequest { groups: vec![SubscribeGroup { rate_ms: 100, blocks: plan.blocks.clone() }] };
    let queue = PushQueue::new(256);
    let outcome = subscribed.subscribe(&request, queue.open()).await.unwrap();
    assert!(outcome.refused.is_empty(), "{outcome:?}");
    let mut pushed: BTreeMap<String, TagValue> = BTreeMap::new();
    eventually("the first value of every tag", 20.0, || {
        pushed.extend(queue.take().into_iter().map(|u| (u.tag, u.value)));
        pushed.len() == sub_dev.tags.len()
    })
    .await;
    for tag in &sub_dev.tags {
        assert_eq!(seen(&pushed[&tag.name]), seen(&read[&tag.name]), "{}: notified and read", tag.name);
    }

    // the values change at their source: the notifications carry the new arrays, and a Read says the same
    let t1 = now_utc();
    let later = "2027-01-02T03:04:05.006Z";
    s.set("Levels", ints(&[1, 2, 3]), t1);
    s.set("Grid", Value::List(vec![floats(&[0.5, 0.25, 0.125]), floats(&[9.0, 8.0, 7.0])]), t1);
    s.set("Stamp", Value::Str(later.into()), t1);
    s.set("Stamps", texts(&[later, later]), t1);
    eventually("the changed values", 20.0, || {
        pushed.extend(queue.take().into_iter().map(|u| (u.tag, u.value)));
        pushed["Levels"].value == Some(ints(&[1, 2, 3]))
            && pushed["LevelsWide"].value == Some(floats(&[1.0, 2.0, 3.0]))
            && pushed["Grid"].value == Some(Value::List(vec![floats(&[0.5, 0.25, 0.125]), floats(&[9.0, 8.0, 7.0])]))
            && pushed["Stamp"].value == Some(Value::Str(later.into()))
            && pushed["Stamps"].value == Some(texts(&[later, later]))
    })
    .await;
    let read = poll(&mut polled, &polled_dev).await;
    for tag in &sub_dev.tags {
        assert_eq!(seen(&pushed[&tag.name]), seen(&read[&tag.name]), "{}: notified and read, after a change", tag.name);
    }
    // a change that comes inside the sampling interval (100 ms) of the value before it is reported as the sample at the
    // end of that interval, so its time is the change's own or up to one interval later (D-490)
    let at = pushed["Levels"].source_ts.unwrap().unix_millis() - t1.unix_millis();
    assert!((0..=100).contains(&at), "the change at {t1:?} was reported {at} ms later");
    assert_eq!(queue.lost(), None);

    subscribed.close().await;
    polled.close().await;
    s.stop().await;
}

#[test]
fn an_array_tag_is_planned_on_its_node_and_a_bad_shape_is_refused() {
    let dev = Device::new("S/UA", "S", "UA", "opcua_client", "192.0.2.10", 4840, vec![]);
    let d = OpcUaClientDriver::new(&dev).unwrap();
    let tags = [
        shaped("A", "ns=2;s=Line[4]", DType::Int16, &[8]),
        Tag::new("B", "ns=2;s=Line[4]", DType::Int16),
        shaped("Cube", "ns=2;s=Cube", DType::Int16, &[2, 2, 2]),
        shaped("Zero", "ns=2;s=Zero", DType::Int16, &[0]),
        shaped("Long", "ns=2;s=Long", DType::Int16, &[1001]),
        shaped("Wide", "ns=2;s=Wide", DType::Int16, &[40, 26]),
        shaped("Fits", "ns=2;s=Fits", DType::Int16, &[1000]),
    ];
    let refs: Vec<&Tag> = tags.iter().collect();
    let plan = d.plan(&refs);
    assert!(plan.invalid["Cube"].contains("one dimension [n] or two"), "{:?}", plan.invalid);
    assert!(plan.invalid["Zero"].contains("at least 1"), "{:?}", plan.invalid);
    // the stack decodes an array of at most 1000 elements: a longer one would cost the whole response
    assert!(plan.invalid["Long"].contains("1001 elements, and this driver reads at most 1000"), "{:?}", plan.invalid);
    assert!(plan.invalid["Wide"].contains("array [40][26]: 1040 elements"), "{:?}", plan.invalid);
    assert_eq!(plan.invalid.len(), 4, "{:?}", plan.invalid);
    // a bracket in a node id is part of the id, never a shape: A and B read one node
    assert_eq!(plan.blocks.len(), 1);
    assert_eq!(plan.blocks[0].tags(), ["A", "B", "Fits"]);
}
