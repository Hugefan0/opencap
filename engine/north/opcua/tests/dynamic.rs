//! Dynamic tags in the OPC UA server (TAG-13, D-650): a client that reads or monitors `ns=2;s=Channel.Device.<address>[@type]`,
//! a NodeId that is not in the address space, of a device that has `dynamic_tags.enabled`, gets a value.
//!
//! The server runs with the engine's registry (`DynamicTags`) and a stand-in for the channel worker: a task that plans nothing
//! and reads nothing from a wire, it registers the slot of the dynamic tags and writes a value for each key, as the worker does.
//! The real worker is tested in `opencap-core/tests/worker.rs` and the whole chain in `opencap-engine/tests/dynamic_tags_e2e.rs`.

mod common;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use opcua::client::{DataChangeCallback, IdentityToken, Session};
use opcua::types::{
    AttributeId, BrowseDescription, BrowseDirection, BrowsePath, BrowseResultMask, DataValue,
    MonitoredItemCreateRequest, MonitoringMode, MonitoringParameters, ObjectId, QualifiedName, ReferenceTypeId,
    RelativePath, RelativePathElement, StatusCode, TimestampsToReturn, Variant, WriteValue,
};

use opencap_core::config::arrays::tag_dims;
use opencap_core::config::{DType, Device, DynamicTagsCfg, Tag};
use opencap_core::driver::{Block, BlockRef, Driver, DriverFactory, Plan, ReadResult};
use opencap_core::dynamic::{slot_name, DynamicTags};
use opencap_core::store::{TagLayout, TagStore};
use opencap_core::value::{now_utc, TagValue, Value};
use opencap_north_opcua::dynamic::Gate;

use common::*;

const PLC: &str = "SITE/PLC";

#[derive(Debug)]
struct OneBlock(Vec<String>);
impl Block for OneBlock {
    fn tags(&self) -> &[String] {
        &self.0
    }
    fn describe(&self) -> String {
        format!("fake {:?}", self.0)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A planner for addresses of five or six digits, with an optional `[n]`: what a Modbus address looks like.
struct Planner;

fn plans(address: &str) -> bool {
    let digits = address.split('[').next().unwrap_or("");
    (5..=6).contains(&digits.len()) && digits.chars().all(|c| c.is_ascii_digit())
}

#[async_trait]
impl Driver for Planner {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn plan(&self, tags: &[&Tag]) -> Plan {
        let mut plan = Plan::default();
        let mut ok = Vec::new();
        for t in tags {
            if plans(&t.address) {
                ok.push(t.name.clone());
            } else {
                plan.invalid.insert(t.name.clone(), format!("{:?} is not a fake address", t.address));
            }
        }
        if !ok.is_empty() {
            plan.blocks.push(Arc::new(OneBlock(ok)) as BlockRef);
        }
        plan
    }
    async fn read(&mut self, _block: &dyn Block) -> ReadResult {
        Ok(Default::default())
    }
}

fn factory() -> DriverFactory {
    Arc::new(|_d: &Device| Ok(Box::new(Planner) as Box<dyn Driver>))
}

fn device(name: &str, dynamic: Option<DynamicTagsCfg>) -> Device {
    let mut tags = vec![Tag::new("Raw", "30002", DType::Int16)];
    // a configured tag named like an address: the configured tag wins
    tags.push(Tag::new("40099", "30003", DType::Int16));
    let mut d = Device::new(&format!("SITE/{name}"), "SITE", name, "modbus_tcp", "192.0.2.1", 502, tags);
    d.dynamic_tags = dynamic;
    d.timeout_ms = 200;
    d.retries = 0;
    d
}

fn on(max: i64, idle_s: i64) -> Option<DynamicTagsCfg> {
    Some(DynamicTagsCfg { enabled: true, max, idle_s })
}

/// The value the stand-in worker gives a key: the number in the address plus `bump`; an array of its own length.
fn value_of(key: &str, address: &str, bump: i64) -> Value {
    let n: i64 =
        address.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0) % 1000 + bump;
    match tag_dims("modbus_tcp", &Tag::new(key, address, DType::Uint16)).unwrap_or(None) {
        Some(dims) => Value::List((0..dims[0] as i64).map(|i| Value::Int(n + i)).collect()),
        None => Value::Int(n),
    }
}

struct Ctx {
    rig: Rig,
    reg: Arc<DynamicTags>,
    bump: Arc<AtomicI64>,
    worker: tokio::task::JoinHandle<()>,
}

impl Ctx {
    async fn stop(self) {
        self.worker.abort();
        self.rig.stop().await;
    }
}

/// The stand-in for the channel worker of `device`: follows the registry's set, registers its slot, writes a value for each key
/// every 20 ms. `answer` false: it never writes (a device that does not answer).
fn spawn_worker(
    store: Arc<TagStore>,
    reg: Arc<DynamicTags>,
    device: &'static str,
    bump: Arc<AtomicI64>,
    answer: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut seen = 0u64;
        let mut writer = None;
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let (version, specs) = reg.snapshot(device);
            if version != seen && version != 0 {
                writer =
                    Some(store.register_layout(TagLayout::new(slot_name(device), specs.iter().map(|s| s.key.clone()))));
                seen = version;
            }
            let Some(w) = &writer else { continue };
            if !answer {
                continue;
            }
            let b = bump.load(Ordering::SeqCst);
            let now = now_utc();
            let values: Vec<_> = specs
                .iter()
                .enumerate()
                .map(|(i, s)| (i as u32, TagValue::good(value_of(&s.key, &s.address, b), now)))
                .collect();
            w.update_indexed(values);
        }
    })
}

async fn ctx_with(
    plc: Option<DynamicTagsCfg>,
    anonymous_dynamic: bool,
    answer: bool,
    gate: Option<Gate>,
    edit: impl FnOnce(&mut opencap_core::config::OpcUaServerCfg),
) -> Ctx {
    let devices = vec![device("PLC", plc), device("OFF", None)];
    let reg = DynamicTags::new(factory());
    reg.configure(devices.iter().cloned().map(Arc::new));
    let (r2, g2) = (reg.clone(), gate);
    let rig = rig_with(
        devices,
        |c| {
            c.dynamic_tags_anonymous = anonymous_dynamic;
            edit(c);
        },
        &|n| match n {
            "OPC_U" => Some("operator".to_string()),
            "OPC_P" => Some("s3cret-pw".to_string()),
            _ => None,
        },
        None,
        move |n| {
            let n = n.with_dynamic_tags(r2);
            match g2 {
                Some(g) => n.with_dynamic_gate(g),
                None => n,
            }
        },
    )
    .await;
    let bump = Arc::new(AtomicI64::new(0));
    let worker = spawn_worker(rig.store.clone(), reg.clone(), PLC, bump.clone(), answer);
    Ctx { rig, reg, bump, worker }
}

async fn ctx(plc: Option<DynamicTagsCfg>) -> Ctx {
    ctx_with(plc, true, true, None, |_| {}).await
}

fn dyn_id(device: &str, rest: &str) -> opcua::types::NodeId {
    nid(&format!("SITE.{device}.{rest}"))
}

async fn read_value(s: &Session, id: &opcua::types::NodeId) -> DataValue {
    read_attr(s, id, AttributeId::Value).await
}

fn variant(dv: &DataValue) -> Option<&Variant> {
    dv.value.as_ref()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn off_by_default_a_node_that_is_not_there_stays_unknown() {
    // a device without the setting and one with it switched off: the same answer as before the feature
    let c = ctx_with(Some(DynamicTagsCfg::default()), true, true, None, |_| {}).await;
    let (s, _h) = connect(c.rig.port).await;
    for rest in ["40005", "40005@Word", "SINE(0,1,1000)"] {
        let dv = read_value(&s, &dyn_id("PLC", rest)).await;
        assert_eq!(dv.status(), StatusCode::BadNodeIdUnknown, "{rest} (enabled: false)");
        let dv = read_value(&s, &dyn_id("OFF", rest)).await;
        assert_eq!(dv.status(), StatusCode::BadNodeIdUnknown, "{rest} (no setting)");
    }
    assert_eq!(c.reg.count(), 0);
    assert_eq!(c.rig.status.dynamic_tags(), 0);
    // the configured tags are served as ever
    assert_ne!(read_value(&s, &dyn_id("PLC", "Raw")).await.status(), StatusCode::BadNodeIdUnknown);
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_makes_the_tag_and_returns_its_value() {
    let c = ctx(on(10, 60)).await;
    let (s, _h) = connect(c.rig.port).await;
    let t0 = Instant::now();
    let dv = read_value(&s, &dyn_id("PLC", "40005")).await;
    assert_eq!(dv.status(), StatusCode::Good, "{dv:?}");
    assert_eq!(variant(&dv), Some(&Variant::UInt16(5)), "the default type of a 4x address is uint16");
    assert!(t0.elapsed() < Duration::from_secs(3), "the first read took {:?}", t0.elapsed());
    // the other spellings of the type
    let dv = read_value(&s, &dyn_id("PLC", "40006@Short")).await;
    assert_eq!(variant(&dv), Some(&Variant::Int16(6)));
    let dv = read_value(&s, &dyn_id("PLC", "40007@FLOAT")).await;
    assert_eq!(variant(&dv), Some(&Variant::Float(7.0)));
    let dv = read_value(&s, &dyn_id("PLC", "40008@int32")).await;
    assert_eq!(variant(&dv), Some(&Variant::Int32(8)));
    // the second read of a tag that is there does not wait, and follows the value
    c.bump.store(100, Ordering::SeqCst);
    let t1 = Instant::now();
    loop {
        let dv = read_value(&s, &dyn_id("PLC", "40005")).await;
        if variant(&dv) == Some(&Variant::UInt16(105)) {
            break;
        }
        assert!(t1.elapsed() < Duration::from_secs(5), "the value did not follow: {dv:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(variant(&read_value(&s, &dyn_id("PLC", "40005")).await), Some(&Variant::UInt16(105)));
    assert_eq!(c.reg.count(), 4);
    assert_eq!(c.rig.status.dynamic_tags(), 4);
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_configured_tag_wins_and_a_reserved_name_is_unknown() {
    let c = ctx(on(10, 60)).await;
    let (s, _h) = connect(c.rig.port).await;
    // the configured tag named "40099" answers for its own NodeId: no dynamic tag is made
    let dv = read_value(&s, &dyn_id("PLC", "40099")).await;
    assert_ne!(dv.status(), StatusCode::BadNodeIdUnknown);
    assert_eq!(c.reg.count(), 0, "a configured tag is not a dynamic one");
    // the folders and the system names are not addresses
    for rest in ["_System._Error", "_Statistics.x", "_hidden"] {
        assert_eq!(read_value(&s, &dyn_id("PLC", rest)).await.status(), StatusCode::BadNodeIdUnknown, "{rest}");
    }
    // a text that is not an address of the device's driver is refused as invalid, not as unknown
    assert_eq!(read_value(&s, &dyn_id("PLC", "SITE")).await.status(), StatusCode::BadNodeIdInvalid);
    assert_eq!(c.reg.count(), 0);
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_is_not_browsable_and_a_path_does_not_find_it() {
    let c = ctx(on(10, 60)).await;
    let (s, _h) = connect(c.rig.port).await;
    assert_eq!(read_value(&s, &dyn_id("PLC", "40005")).await.status(), StatusCode::Good);
    // the device folder lists its configured tags and not the dynamic one
    let desc = BrowseDescription {
        node_id: nid("SITE.PLC"),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: ReferenceTypeId::HierarchicalReferences.into(),
        include_subtypes: true,
        node_class_mask: 0,
        result_mask: BrowseResultMask::All as u32,
    };
    let r = s.browse(&[desc], 0, None).await.unwrap();
    let names: Vec<String> =
        r[0].references.clone().unwrap_or_default().iter().map(|x| x.browse_name.name.to_string()).collect();
    assert!(names.contains(&"Raw".to_string()), "{names:?}");
    assert!(!names.iter().any(|n| n.contains("40005")), "a dynamic tag is not listed: {names:?}");
    // a browse path through the device folder does not reach it either
    let path = BrowsePath {
        starting_node: ObjectId::ObjectsFolder.into(),
        relative_path: RelativePath {
            elements: Some(
                ["SITE", "PLC", "40005"]
                    .iter()
                    .map(|n| RelativePathElement {
                        reference_type_id: ReferenceTypeId::HierarchicalReferences.into(),
                        is_inverse: false,
                        include_subtypes: true,
                        target_name: QualifiedName::new(2, *n),
                    })
                    .collect(),
            ),
        },
    };
    let r = s.translate_browse_paths_to_node_ids(&[path]).await.unwrap();
    assert_eq!(r[0].status_code, StatusCode::BadNoMatch);
    // and neither Browse nor a path made a tag: only the read did
    assert_eq!(c.reg.count(), 1);
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscription_gets_the_first_value_and_the_changes() {
    let c = ctx(on(10, 60)).await;
    let (s, _h) = connect(c.rig.port).await;
    type Seen = Arc<Mutex<Vec<(StatusCode, Option<Variant>)>>>;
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
                sink.lock().unwrap().push((dv.status(), dv.value));
            }),
        )
        .await
        .unwrap();
    let id = dyn_id("PLC", "40010");
    let res = s
        .create_monitored_items(
            sub,
            TimestampsToReturn::Both,
            vec![MonitoredItemCreateRequest {
                item_to_monitor: rv(&id, AttributeId::Value),
                monitoring_mode: MonitoringMode::Reporting,
                requested_parameters: MonitoringParameters {
                    client_handle: 1,
                    sampling_interval: 0.0,
                    filter: Default::default(),
                    queue_size: 10,
                    discard_oldest: true,
                },
            }],
        )
        .await
        .unwrap();
    assert!(res[0].result.status_code.is_good(), "{:?}", res[0].result.status_code);
    eventually("the first value", || {
        seen.lock().unwrap().iter().any(|(st, v)| *st == StatusCode::Good && *v == Some(Variant::UInt16(10)))
    })
    .await;
    c.bump.store(5, Ordering::SeqCst);
    eventually("the change", || seen.lock().unwrap().iter().any(|(_, v)| *v == Some(Variant::UInt16(15)))).await;
    // the item holds the tag
    let list = c.reg.list(PLC).unwrap().1;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].items, 1);
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_cap_refuses_the_next_tag_and_the_counters_say_so() {
    let c = ctx(on(2, 60)).await;
    let (s, _h) = connect(c.rig.port).await;
    for rest in ["40001", "40002"] {
        assert_eq!(read_value(&s, &dyn_id("PLC", rest)).await.status(), StatusCode::Good);
    }
    assert_eq!(read_value(&s, &dyn_id("PLC", "40003")).await.status(), StatusCode::BadResourceUnavailable);
    // a tag that is there is still served at the cap, and so is another spelling of it
    assert_eq!(read_value(&s, &dyn_id("PLC", "40002")).await.status(), StatusCode::Good);
    assert_eq!(read_value(&s, &dyn_id("PLC", "40002@Word")).await.status(), StatusCode::Good);
    assert_eq!(c.reg.count(), 2, "two spellings, one engine tag");
    // and the same for a monitored item
    let sub = s
        .create_subscription(Duration::from_millis(100), 100, 10, 0, 0, true, DataChangeCallback::new(|_, _| {}))
        .await
        .unwrap();
    let res = s
        .create_monitored_items(
            sub,
            TimestampsToReturn::Both,
            vec![MonitoredItemCreateRequest {
                item_to_monitor: rv(&dyn_id("PLC", "40004"), AttributeId::Value),
                monitoring_mode: MonitoringMode::Reporting,
                requested_parameters: MonitoringParameters {
                    client_handle: 1,
                    sampling_interval: 0.0,
                    ..Default::default()
                },
            }],
        )
        .await
        .unwrap();
    assert_eq!(res[0].result.status_code, StatusCode::BadResourceUnavailable);
    let snap = c.rig.status.snapshot();
    assert_eq!(snap["dynamic_tags"]["current"], 2, "{snap}");
    assert!(snap["dynamic_tags"]["refused"]["cap"].as_u64().unwrap() >= 2, "{snap}");
    let metrics = opencap_core::metrics::render();
    assert!(metrics.contains("opcua_dynamic_tags "), "{metrics}");
    assert!(metrics.contains("opcua_dynamic_refused_total{reason=\"cap\"}"), "{metrics}");
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_address_the_driver_does_not_plan_is_invalid_and_is_remembered() {
    let c = ctx(on(10, 60)).await;
    let (s, _h) = connect(c.rig.port).await;
    for _ in 0..3 {
        assert_eq!(read_value(&s, &dyn_id("PLC", "ABC")).await.status(), StatusCode::BadNodeIdInvalid);
        assert_eq!(read_value(&s, &dyn_id("PLC", "123")).await.status(), StatusCode::BadNodeIdInvalid);
    }
    assert_eq!(c.reg.count(), 0);
    let snap = c.rig.status.snapshot();
    assert!(snap["dynamic_tags"]["refused"]["invalid"].as_u64().unwrap() >= 6, "{snap}");
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_refused_whether_or_not_the_tag_is_there() {
    let c = ctx(on(10, 60)).await;
    let (s, _h) = connect(c.rig.port).await;
    let write = |rest: &str| WriteValue {
        node_id: dyn_id("PLC", rest),
        attribute_id: AttributeId::Value as u32,
        index_range: Default::default(),
        value: DataValue::value_only(Variant::UInt16(7)),
    };
    // not there yet: refused, and no tag is made by a write
    let r = s.write(&[write("40021")]).await.unwrap();
    assert_eq!(r[0], StatusCode::BadNotWritable);
    assert_eq!(c.reg.count(), 0);
    // there
    assert_eq!(read_value(&s, &dyn_id("PLC", "40021")).await.status(), StatusCode::Good);
    let r = s.write(&[write("40021")]).await.unwrap();
    assert_eq!(r[0], StatusCode::BadNotWritable);
    // a device that has the feature off: as before, no such node
    let r = s.write(&[WriteValue { node_id: dyn_id("OFF", "40021"), ..write("40021") }]).await.unwrap();
    assert_eq!(r[0], StatusCode::BadNodeIdUnknown);
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_anonymous_session_is_refused_unless_the_node_allows_it_and_a_user_is_served() {
    let c = ctx_with(on(10, 60), false, true, None, |cfg| {
        cfg.anonymous = true;
        cfg.username_env = Some("OPC_U".into());
        cfg.password_env = Some("OPC_P".into());
    })
    .await;
    let (anon, _h) = connect(c.rig.port).await;
    assert_eq!(read_value(&anon, &dyn_id("PLC", "40030")).await.status(), StatusCode::BadUserAccessDenied);
    assert_eq!(c.reg.count(), 0);
    // a configured tag is still served to an anonymous session
    assert_ne!(read_value(&anon, &dyn_id("PLC", "Raw")).await.status(), StatusCode::BadUserAccessDenied);
    let (user, _h2) = try_connect_as(c.rig.port, IdentityToken::UserName("operator".into(), "s3cret-pw".into()))
        .await
        .expect("the user connects");
    assert_eq!(read_value(&user, &dyn_id("PLC", "40030")).await.status(), StatusCode::Good);
    // a tag that exists is not served to anonymous either
    assert_eq!(read_value(&anon, &dyn_id("PLC", "40030")).await.status(), StatusCode::BadUserAccessDenied);
    let snap = c.rig.status.snapshot();
    assert!(snap["dynamic_tags"]["refused"]["anonymous"].as_u64().unwrap() >= 2, "{snap}");
    assert_eq!(snap["security"]["dynamic_tags_anonymous"], false);
    c.stop().await;
    // with the node switch on, anonymous may
    let c = ctx(on(10, 60)).await;
    let (anon, _h) = connect(c.rig.port).await;
    assert_eq!(read_value(&anon, &dyn_id("PLC", "40030")).await.status(), StatusCode::Good);
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_tag_goes_after_idle_s_and_is_made_again_by_the_next_read() {
    let c = ctx(on(10, 1)).await;
    let (s, _h) = connect(c.rig.port).await;
    let id = dyn_id("PLC", "40040");
    assert_eq!(read_value(&s, &id).await.status(), StatusCode::Good);
    assert_eq!(c.reg.count(), 1);
    // nobody holds it: gone within idle_s plus the sweep's second
    eventually("the tag is dropped", || c.reg.count() == 0).await;
    assert_eq!(c.rig.status.dynamic_tags(), 0);
    // the node is gone with it: a path-less Read finds it again by making it
    assert_eq!(read_value(&s, &id).await.status(), StatusCode::Good);
    assert_eq!(c.reg.count(), 1);
    // a tag that a monitored item holds stays, however long it is idle
    let sub = s
        .create_subscription(Duration::from_millis(100), 100, 10, 0, 0, true, DataChangeCallback::new(|_, _| {}))
        .await
        .unwrap();
    let id2 = dyn_id("PLC", "40041");
    let res = s
        .create_monitored_items(
            sub,
            TimestampsToReturn::Both,
            vec![MonitoredItemCreateRequest {
                item_to_monitor: rv(&id2, AttributeId::Value),
                monitoring_mode: MonitoringMode::Reporting,
                requested_parameters: MonitoringParameters {
                    client_handle: 1,
                    sampling_interval: 0.0,
                    ..Default::default()
                },
            }],
        )
        .await
        .unwrap();
    assert!(res[0].result.status_code.is_good());
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let keys: Vec<String> = c.reg.list(PLC).unwrap().1.into_iter().map(|t| t.key).collect();
    assert_eq!(keys, vec!["40041@uint16".to_string()], "the read-only tag went, the monitored one stayed");
    // closing the session deletes its items and the tag then goes
    s.disconnect().await.unwrap();
    eventually("the tag of a closed session is dropped", || c.reg.count() == 0).await;
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_sessions_on_one_node_make_one_engine_tag() {
    let c = ctx(on(10, 60)).await;
    let mut sessions = Vec::new();
    for _ in 0..20 {
        sessions.push(connect(c.rig.port).await);
    }
    let id = dyn_id("PLC", "40050");
    let reads = sessions.iter().map(|(s, _)| {
        let (s, id) = (s.clone(), id.clone());
        tokio::spawn(async move { read_value(&s, &id).await })
    });
    for r in futures_util::future::join_all(reads).await {
        let dv = r.unwrap();
        assert_eq!(dv.status(), StatusCode::Good);
        assert_eq!(variant(&dv), Some(&Variant::UInt16(50)));
    }
    assert_eq!(c.reg.count(), 1);
    assert_eq!(c.reg.snapshot(PLC).1.len(), 1);
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_array_address_is_an_array_node() {
    let c = ctx(on(10, 60)).await;
    let (s, _h) = connect(c.rig.port).await;
    let id = dyn_id("PLC", "40060[4]@Word");
    let dv = read_value(&s, &id).await;
    assert_eq!(dv.status(), StatusCode::Good, "{dv:?}");
    let Some(Variant::Array(a)) = dv.value else { panic!("not an array: {dv:?}") };
    assert_eq!(a.values.len(), 4);
    assert_eq!(a.values[0], Variant::UInt16(60));
    let dims = read_attr(&s, &id, AttributeId::ArrayDimensions).await;
    assert!(dims.value.is_some(), "{dims:?}");
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_waits_for_the_budget_of_a_device_that_does_not_answer_and_not_at_all_when_the_gate_is_closed() {
    // no answer: the Read returns when the budget ends (200 ms x 1 attempt + 1 s), with the status of a tag without a value
    let c = ctx_with(on(10, 60), true, false, None, |_| {}).await;
    let (s, _h) = connect(c.rig.port).await;
    let t0 = Instant::now();
    let dv = read_value(&s, &dyn_id("PLC", "40070")).await;
    let took = t0.elapsed();
    assert_eq!(dv.status(), StatusCode::BadWaitingForInitialData, "{dv:?}");
    assert!(took >= Duration::from_millis(900) && took < Duration::from_secs(4), "{took:?}");
    c.stop().await;
    // a gate that says the device cannot be asked (demoted, or this node is fenced): no wait
    let gate: Gate = Arc::new(|_| false);
    let c = ctx_with(on(10, 60), true, false, Some(gate), |_| {}).await;
    let (s, _h) = connect(c.rig.port).await;
    let t0 = Instant::now();
    let dv = read_value(&s, &dyn_id("PLC", "40071")).await;
    assert_eq!(dv.status(), StatusCode::BadWaitingForInitialData);
    assert!(t0.elapsed() < Duration::from_millis(600), "{:?}", t0.elapsed());
    c.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_the_server_forgets_the_tags() {
    let c = ctx(on(10, 60)).await;
    let (s, _h) = connect(c.rig.port).await;
    assert_eq!(read_value(&s, &dyn_id("PLC", "40080")).await.status(), StatusCode::Good);
    assert_eq!(c.reg.count(), 1);
    let reg = c.reg.clone();
    c.stop().await;
    assert_eq!(reg.count(), 0, "the sessions that held the tags are gone with the server");
    assert_eq!(reg.snapshot(PLC).1.len(), 0);
}
