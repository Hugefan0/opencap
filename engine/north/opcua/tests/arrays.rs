//! Array tags over the OPC UA server (D-471): ValueRank and ArrayDimensions of the variable, the value as an array
//! of the element type, a slice by IndexRange, and a value of the wrong shape as a bad status instead of a guess.

use std::sync::Arc;
use std::time::Duration;

use opcua::client::{ClientBuilder, DataChangeCallback, IdentityToken, Session};
use opcua::types::{
    AttributeId, DataTypeId, DataValue, MessageSecurityMode, MonitoredItemCreateRequest, MonitoringMode,
    MonitoringParameters, NodeId, NumericRange, ReadValueId, StatusCode, TimestampsToReturn, Variant,
};
use tokio_util::sync::CancellationToken;

use opencap_core::config::{DType, Device, OpcUaServerCfg, Scale, Tag};
use opencap_core::health::{HealthStatus, State};
use opencap_core::store::TagStore;
use opencap_core::value::{now_utc, Quality, TagValue, Value};
use opencap_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opencap_north_opcua::OpcUaNorth;

fn device() -> Device {
    let mut scaled = Tag::new("Scaled", "40030[2]", DType::Uint16);
    scaled.scale = Some(Box::new(Scale { eng_hi: 100.0, ..Scale::default() }));
    let tags = vec![
        // the shape in the address, as Modbus has always taken it
        Tag::new("Row", "40010[4]", DType::Int16),
        // the shape in the tag's own field
        Tag { array: Some(vec![2, 3]), ..Tag::new("Grid", "40020", DType::Float32) },
        scaled,
        Tag::new("One", "40040", DType::Int16),
    ];
    Device::new("SITE/PLC", "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags)
}

fn ints(v: &[i64]) -> Value {
    Value::List(v.iter().map(|i| Value::Int(*i)).collect())
}

fn floats(v: &[f64]) -> Value {
    Value::List(v.iter().map(|f| Value::Float(*f)).collect())
}

struct Rig {
    port: u16,
    writer: opencap_core::store::DeviceWriter,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

async fn rig() -> Rig {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dev = device();
    let store = Arc::new(TagStore::with_options(64, None));
    let writer = store.register(&dev);
    let now = now_utc();
    let good = |v: Value| TagValue::new(Some(v), Quality::Good, Some(now));
    assert!(writer.update([
        ("Row", &good(ints(&[10, -20, 30, 40]))),
        ("Grid", &good(Value::List(vec![floats(&[1.0, 2.0, 3.0]), floats(&[4.0, 5.0, 6.5])]))),
        ("Scaled", &good(floats(&[25.0, 50.0]))),
        ("One", &good(Value::Int(7))),
    ]));
    let cfg = OpcUaServerCfg {
        enabled: true,
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opencap"),
        anonymous: true,
        update_ms: 20,
        ..OpcUaServerCfg::default()
    };
    let north = OpcUaNorth::new(cfg, vec![dev], &|_| None).unwrap().with_listener(listener);
    let status = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("opcua", store.reader(), status);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        if let Err(e) = Box::new(north).run(ctx).await {
            panic!("plugin: {e}")
        }
    });
    Rig { port, writer, shutdown, task }
}

async fn connect(port: u16) -> (Arc<Session>, tokio::task::JoinHandle<StatusCode>) {
    let mut client = ClientBuilder::new()
        .application_name("t")
        .application_uri("urn:t")
        .product_uri("urn:t")
        .trust_server_certs(true)
        .create_sample_keypair(false)
        .session_retry_limit(0)
        .client()
        .unwrap();
    let url = format!("opc.tcp://127.0.0.1:{port}/opencap");
    let (session, event_loop) = client
        .connect_to_matching_endpoint((url.as_str(), "None", MessageSecurityMode::None), IdentityToken::Anonymous)
        .await
        .unwrap();
    let handle = event_loop.spawn();
    assert!(tokio::time::timeout(Duration::from_secs(10), session.wait_for_connection()).await.unwrap());
    (session, handle)
}

fn nid(tag: &str) -> NodeId {
    NodeId::new(2, format!("SITE.PLC.{tag}"))
}

async fn attr(s: &Session, tag: &str, a: AttributeId, range: &str) -> DataValue {
    let id = ReadValueId {
        node_id: nid(tag),
        attribute_id: a as u32,
        index_range: range.parse::<NumericRange>().unwrap(),
        ..Default::default()
    };
    s.read(&[id], TimestampsToReturn::Both, 0.0).await.unwrap().remove(0)
}

/// The elements and the dimensions of an array value.
fn array(v: &DataValue) -> (Vec<Variant>, Option<Vec<u32>>) {
    match &v.value {
        Some(Variant::Array(a)) => (a.values.clone(), a.dimensions.clone()),
        other => panic!("not an array: {other:?}"),
    }
}

/// Polls until the tag's value satisfies `ok` (the server copies the store every `update_ms`).
async fn until(s: &Session, tag: &str, ok: impl Fn(&DataValue) -> bool) -> DataValue {
    for _ in 0..100 {
        let v = attr(s, tag, AttributeId::Value, "").await;
        if ok(&v) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("{tag} never reached the expected value");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_array_tag_is_a_variable_with_value_rank_and_array_dimensions() {
    let r = rig().await;
    let (s, _h) = connect(r.port).await;
    let rank = |v: DataValue| v.value;
    // one dimension: ValueRank 1, ArrayDimensions [4], the element type as the DataType
    assert_eq!(rank(attr(&s, "Row", AttributeId::ValueRank, "").await), Some(Variant::from(1i32)));
    assert_eq!(array(&attr(&s, "Row", AttributeId::ArrayDimensions, "").await).0, vec![Variant::from(4u32)]);
    assert_eq!(
        attr(&s, "Row", AttributeId::DataType, "").await.value,
        Some(Variant::from(NodeId::from(DataTypeId::Int16)))
    );
    // two dimensions, declared in the tag's `array` field
    assert_eq!(rank(attr(&s, "Grid", AttributeId::ValueRank, "").await), Some(Variant::from(2i32)));
    assert_eq!(
        array(&attr(&s, "Grid", AttributeId::ArrayDimensions, "").await).0,
        vec![Variant::from(2u32), Variant::from(3u32)]
    );
    // a scaled array is an array of Double, like a scaled single value is a Double
    assert_eq!(rank(attr(&s, "Scaled", AttributeId::ValueRank, "").await), Some(Variant::from(1i32)));
    assert_eq!(
        attr(&s, "Scaled", AttributeId::DataType, "").await.value,
        Some(Variant::from(NodeId::from(DataTypeId::Double)))
    );
    // a single value stays a scalar
    assert_eq!(rank(attr(&s, "One", AttributeId::ValueRank, "").await), Some(Variant::from(-1i32)));
    r.shutdown.cancel();
    let _ = r.task.await;
}

#[tokio::test(flavor = "multi_thread")]
async fn array_values_are_typed_arrays_and_follow_the_store() {
    let r = rig().await;
    let (s, _h) = connect(r.port).await;
    let row = until(&s, "Row", |v| v.status().is_good()).await;
    assert_eq!(
        array(&row),
        (vec![Variant::from(10i16), Variant::from(-20i16), Variant::from(30i16), Variant::from(40i16)], None)
    );
    let grid = array(&attr(&s, "Grid", AttributeId::Value, "").await);
    let want: Vec<Variant> = [1.0f32, 2.0, 3.0, 4.0, 5.0, 6.5].iter().map(|f| Variant::from(*f)).collect();
    assert_eq!(grid, (want, Some(vec![2, 3])), "row by row, with the dimensions");
    assert_eq!(
        array(&attr(&s, "Scaled", AttributeId::Value, "").await).0,
        vec![Variant::from(25.0f64), Variant::from(50.0f64)]
    );
    // a change of one element reaches the client
    let now = now_utc();
    r.writer.update([("Row", &TagValue::new(Some(ints(&[10, -20, 31, 40])), Quality::Good, Some(now)))]);
    let changed = until(&s, "Row", |v| array(v).0.get(2) == Some(&Variant::from(31i16))).await;
    assert!(changed.status().is_good());
    // a value that is not the declared shape is a bad status with the declared shape, never a shorter array
    r.writer.update([("Row", &TagValue::new(Some(ints(&[1, 2])), Quality::Good, Some(now_utc())))]);
    let bad = until(&s, "Row", |v| !v.status().is_good()).await;
    assert_eq!(bad.status(), StatusCode::BadDataEncodingInvalid);
    assert_eq!(array(&bad).0.len(), 4);
    r.shutdown.cancel();
    let _ = r.task.await;
}

/// Element addressing: an OPC UA client asks for one element or a slice with the IndexRange of the read (or of
/// the monitored item), which is how a client of KEPServerEX's OPC UA server reads part of an array tag.
#[tokio::test(flavor = "multi_thread")]
async fn one_element_or_a_slice_is_read_with_an_index_range() {
    let r = rig().await;
    let (s, _h) = connect(r.port).await;
    until(&s, "Row", |v| v.status().is_good()).await;
    assert_eq!(array(&attr(&s, "Row", AttributeId::Value, "1").await).0, vec![Variant::from(-20i16)]);
    assert_eq!(
        array(&attr(&s, "Row", AttributeId::Value, "1:2").await).0,
        vec![Variant::from(-20i16), Variant::from(30i16)]
    );
    // past the end there is no data, and a single value has no elements
    assert_eq!(attr(&s, "Row", AttributeId::Value, "9").await.status(), StatusCode::BadIndexRangeNoData);
    assert!(attr(&s, "One", AttributeId::Value, "0").await.status().is_bad());
    r.shutdown.cancel();
    let _ = r.task.await;
}

async fn next_change(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataValue>) -> DataValue {
    tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("a notification").expect("the subscription")
}

/// A monitored item with an IndexRange reports the slice, first and on every change of the array.
#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_with_an_index_range_reports_the_slice() {
    let r = rig().await;
    let (s, _h) = connect(r.port).await;
    until(&s, "Row", |v| v.status().is_good()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataValue>();
    let callback = DataChangeCallback::new(move |dv, _item| {
        let _ = tx.send(dv);
    });
    let sub = s.create_subscription(Duration::from_millis(50), 60, 10, 0, 0, true, callback).await.unwrap();
    let item = MonitoredItemCreateRequest {
        item_to_monitor: ReadValueId {
            node_id: nid("Row"),
            attribute_id: AttributeId::Value as u32,
            index_range: "1:2".parse::<NumericRange>().unwrap(),
            ..Default::default()
        },
        monitoring_mode: MonitoringMode::Reporting,
        requested_parameters: MonitoringParameters {
            client_handle: 1,
            sampling_interval: 0.0,
            queue_size: 10,
            discard_oldest: true,
            ..Default::default()
        },
    };
    let res = s.create_monitored_items(sub, TimestampsToReturn::Both, vec![item]).await.unwrap();
    assert!(res[0].result.status_code.is_good(), "{:?}", res[0].result.status_code);
    assert_eq!(
        array(&next_change(&mut rx).await).0,
        vec![Variant::from(-20i16), Variant::from(30i16)],
        "the slice first"
    );
    // a change inside the slice is reported as the new slice
    r.writer.update([("Row", &TagValue::new(Some(ints(&[10, -20, 31, 40])), Quality::Good, Some(now_utc())))]);
    let mut seen = Vec::new();
    while seen != vec![Variant::from(-20i16), Variant::from(31i16)] {
        seen = array(&next_change(&mut rx).await).0;
    }
    r.shutdown.cancel();
    let _ = r.task.await;
}
