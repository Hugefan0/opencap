//! The 100,000-node scale gate of the OPC UA server (NFR-1, IF-06, docs/northbound/opcua-server/gaps.md).
//!
//! One server serves `Layout` many tags (the plant: channels, devices, tag groups, a scaled tag in twenty with its
//! `EURange` and `EngineeringUnits`), and an async-opcua client does what a SCADA client does to it, timing each step:
//!
//! 1. start-up: the store is filled, the plugin runs; the time until the address space is built (`running`), until a
//!    session works and until the last node holds its first value;
//! 2. one Browse of the whole tree, paged with continuation points (`BrowseNext`), and TranslateBrowsePaths on 5,000
//!    paths;
//! 3. one Read of 10,000 nodes (and of every node, 10,000 at a time);
//! 4. a subscription of thousands of monitored items, one value in every item of the device changing every cycle,
//!    while the whole store changes: items, notifications per second, the time from the store's update to the client's
//!    notification, and how long a one-node Read takes meanwhile;
//! 5. the memory of the process (`/proc/self/status`) after start-up and at the end.
//!
//! The numbers are printed as one JSON line (`scale-report: {...}`), the bounds are asserted. Two tests share the code:
//! `ten_thousand_tags` runs by default (debug build, a few seconds) and `hundred_thousand_tags` is `#[ignore]`d
//! (`cargo test --release -p opencap-north-opcua --test scale -- --ignored --nocapture`). The client and the server run
//! in one process, so the memory figures include the client's browse results; the one taken before the first session
//! is the server's alone.

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opcua::client::{DataChangeCallback, Session};
use opcua::types::{
    AttributeId, BrowseDescription, BrowseDirection, BrowsePath, BrowseResult, BrowseResultMask, ByteString,
    ExtensionObject, MonitoredItemCreateRequest, MonitoringMode, MonitoringParameters, NodeClass, NodeId,
    QualifiedName, ReadValueId, ReferenceTypeId, RelativePath, RelativePathElement, TimestampsToReturn, Variant,
};
use serde_json::{json, Value as Json};
use tokio_util::sync::CancellationToken;

use opencap_core::config::{DType, Device, OpcUaServerCfg, Scale, Tag};
use opencap_core::health::{HealthStatus, State};
use opencap_core::store::{DeviceWriter, TagStore};
use opencap_core::value::{now_utc, Quality, TagValue, Value};
use opencap_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opencap_north_opcua::OpcUaNorth;

use common::{connect, nid, rv};

/// The plant: `channels` x `devices_per_channel` devices, each with `groups` tag groups of `tags_per_group` tags
/// (`groups == 0`: the tags sit directly under the device).
#[derive(Clone, Copy)]
struct Layout {
    channels: usize,
    devices_per_channel: usize,
    groups: usize,
    tags_per_group: usize,
}

impl Layout {
    fn devices(&self) -> usize {
        self.channels * self.devices_per_channel
    }

    fn tags_per_device(&self) -> usize {
        self.groups.max(1) * self.tags_per_group
    }

    fn tags(&self) -> usize {
        self.devices() * self.tags_per_device()
    }

    /// `(tag index within the device, group, tag in group)` of every tag of a device, in order.
    fn local(&self, i: usize) -> (usize, usize) {
        (i / self.tags_per_group, i % self.tags_per_group)
    }

    fn tag_name(&self, i: usize) -> String {
        let (g, t) = self.local(i);
        if self.groups == 0 {
            format!("T{t:05}")
        } else {
            format!("G{g}.T{t:03}")
        }
    }

    /// Every twentieth tag is scaled: a Double with an `EURange` and `EngineeringUnits` of its own.
    fn scaled(&self, i: usize) -> bool {
        self.local(i).1 % 20 == 0
    }

    fn node_of(&self, device: usize, i: usize) -> String {
        let (c, d) = (device / self.devices_per_channel, device % self.devices_per_channel);
        format!("Line{c}.PLC{d}.{}", self.tag_name(i))
    }

    /// Objects the browse must find under the Objects folder in the tag namespace, and the variables among them:
    /// channels, devices and groups; tags and the two properties of every scaled one.
    fn expected_nodes(&self) -> (usize, usize) {
        let folders = self.channels + self.devices() + self.devices() * self.groups;
        let scaled = self.devices() * (0..self.tags_per_device()).filter(|i| self.scaled(*i)).count();
        let variables = self.tags() + 2 * scaled;
        (folders, variables)
    }

    fn device(&self, n: usize) -> Device {
        let (c, d) = (n / self.devices_per_channel, n % self.devices_per_channel);
        let tags: Vec<Tag> = (0..self.tags_per_device())
            .map(|i| {
                let name = self.tag_name(i);
                if self.scaled(i) {
                    let mut t = Tag::new(&name, "30001", DType::Uint16);
                    t.scale = Some(Box::new(Scale {
                        raw_hi: 1000.0,
                        eng_hi: 100.0,
                        units: Some("%".into()),
                        ..Scale::default()
                    }));
                    t
                } else if i % 3 == 0 {
                    Tag::new(&name, "40001", DType::Int32)
                } else {
                    Tag::new(&name, "40001", DType::Float64)
                }
            })
            .collect();
        Device::new(
            &format!("Line{c}/PLC{d}"),
            &format!("Line{c}"),
            &format!("PLC{d}"),
            "modbus_tcp",
            "192.0.2.1",
            502,
            tags,
        )
    }

    /// The value tag `i` of device `device` holds in `cycle`: the cycle in the millions, the tag's number below.
    fn value(&self, device: usize, i: usize, cycle: u32) -> f64 {
        f64::from(cycle) * 1_000_000.0 + (device * self.tags_per_device() + i) as f64
    }

    fn tag_value(&self, device: usize, i: usize, cycle: u32) -> TagValue {
        let v = self.value(device, i, cycle);
        let value = if self.scaled(i) || i % 3 != 0 { Value::Float(v) } else { Value::Int(v as i64) };
        TagValue::new(Some(value), Quality::Good, Some(now_utc()))
    }
}

fn rss_mb(key: &str) -> f64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|k| k.parse::<f64>().ok())
        .unwrap_or(0.0)
        / 1024.0
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0 * 10.0).round() / 10.0
}

fn percentile(sorted: &[u32], p: f64) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[(((sorted.len() - 1) as f64) * p).round() as usize]
}

/// What a test asks and what it accepts.
struct Params {
    /// nodes in the one big Read (and the Read of every node is made of requests of this size)
    read_nodes: usize,
    /// monitored items, spread over the plant
    items: usize,
    /// monitored items of one subscription (the client opens as many subscriptions as that needs)
    sub_size: usize,
    /// sampling and publishing interval of the items
    interval_ms: u32,
    /// times the store changes every tag, one change per `cycle_ms`
    cycles: u32,
    cycle_ms: u64,
    /// `RequestedMaxReferencesPerNode` of Browse
    browse_page: u32,
    /// browse paths in the one TranslateBrowsePathsToNodeIds
    translate_paths: usize,
    limits: Limits,
}

/// Bounds of the numbers: they are several times what a 4-vCPU machine measured (docs/northbound/opcua-server/gaps.md),
/// so a noisy runner does not fail the gate and a real regression (a quadratic loop, a lock held for seconds) does.
struct Limits {
    built_ms: f64,
    first_values_ms: f64,
    browse_ms: f64,
    translate_ms: f64,
    read_ms: f64,
    subscribe_ms: f64,
    latency_p99_ms: u32,
    ping_p99_ms: u32,
    rss_mb: f64,
}

type Latencies = Arc<Mutex<Vec<u32>>>;

/// Sends every device's tags in the cycle's values, `devices` batches like the pollers would.
fn write_cycle(l: &Layout, writers: &[(DeviceWriter, Vec<String>)], cycle: u32) {
    for (d, (w, names)) in writers.iter().enumerate() {
        let values: Vec<TagValue> = (0..l.tags_per_device()).map(|i| l.tag_value(d, i, cycle)).collect();
        assert!(w.update(names.iter().map(String::as_str).zip(values.iter())));
    }
}

/// Browses every node under the Objects folder (what is in the tag namespace is counted), `page` references a node at
/// a time. Returns the counts and the number of calls.
async fn browse_all(s: &Session, page: u32) -> Json {
    let desc = |n: &NodeId| BrowseDescription {
        node_id: n.clone(),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: ReferenceTypeId::HierarchicalReferences.into(),
        include_subtypes: true,
        node_class_mask: 0,
        result_mask: BrowseResultMask::All as u32,
    };
    let mut level = vec![NodeId::from(opcua::types::ObjectId::ObjectsFolder)];
    let (mut browse_calls, mut next_calls) = (0u32, 0u32);
    let (mut objects, mut variables, mut other) = (0usize, 0usize, 0usize);
    let (mut targets, mut longest_call) = (0usize, Duration::ZERO);
    let mut seen: HashSet<NodeId> = HashSet::new();
    let started = Instant::now();
    while !level.is_empty() {
        let mut next_level = Vec::new();
        for chunk in level.chunks(500) {
            let descs: Vec<BrowseDescription> = chunk.iter().map(desc).collect();
            let t = Instant::now();
            let results = s.browse(&descs, page, None).await.expect("browse");
            longest_call = longest_call.max(t.elapsed());
            browse_calls += 1;
            targets += chunk.len();
            let mut pending: Vec<BrowseResult> = results;
            loop {
                let mut points: Vec<ByteString> = Vec::new();
                for r in pending.drain(..) {
                    assert!(r.status_code.is_good(), "browse: {}", r.status_code);
                    for rf in r.references.unwrap_or_default() {
                        let id = rf.node_id.node_id.clone();
                        if id.namespace != 2 {
                            continue; // the server's own nodes (Server, ...) are not the plant
                        }
                        assert!(seen.insert(id.clone()), "{id} was listed twice");
                        match rf.node_class {
                            NodeClass::Object => objects += 1,
                            NodeClass::Variable => variables += 1,
                            _ => other += 1,
                        }
                        next_level.push(id);
                    }
                    if !r.continuation_point.is_null_or_empty() {
                        points.push(r.continuation_point);
                    }
                }
                if points.is_empty() {
                    break;
                }
                let t = Instant::now();
                pending = s.browse_next(false, &points).await.expect("browse_next");
                longest_call = longest_call.max(t.elapsed());
                next_calls += 1;
            }
        }
        level = next_level;
    }
    json!({
        "ms": ms(started.elapsed()), "targets": targets, "objects": objects, "variables": variables, "other": other,
        "browse_calls": browse_calls, "browse_next_calls": next_calls, "longest_call_ms": ms(longest_call),
    })
}

async fn translate(s: &Session, l: &Layout, n: usize) -> Json {
    let tags = l.tags();
    let paths: Vec<(BrowsePath, String)> = (0..n)
        .map(|k| {
            let flat = k * (tags / n);
            let (device, i) = (flat / l.tags_per_device(), flat % l.tags_per_device());
            let node = l.node_of(device, i);
            let elements = node
                .split('.')
                .map(|seg| RelativePathElement {
                    reference_type_id: ReferenceTypeId::HierarchicalReferences.into(),
                    is_inverse: false,
                    include_subtypes: true,
                    target_name: QualifiedName::new(2, seg),
                })
                .collect();
            let bp = BrowsePath {
                starting_node: opcua::types::ObjectId::ObjectsFolder.into(),
                relative_path: RelativePath { elements: Some(elements) },
            };
            (bp, node)
        })
        .collect();
    let started = Instant::now();
    let browse_paths: Vec<BrowsePath> = paths.iter().map(|(p, _)| p.clone()).collect();
    let results = s.translate_browse_paths_to_node_ids(&browse_paths).await.expect("translate");
    let took = started.elapsed();
    assert_eq!(results.len(), n);
    for (r, (_, node)) in results.iter().zip(&paths) {
        assert!(r.status_code.is_good(), "{node}: {}", r.status_code);
        let targets = r.targets.as_deref().unwrap_or_default();
        assert_eq!(targets.len(), 1, "{node}");
        assert_eq!(targets[0].target_id.node_id, nid(node), "{node}");
    }
    json!({ "paths": n, "ms": ms(took) })
}

/// One Read of `n` nodes spread over the plant, every value checked against what the store holds; then a Read of every
/// tag in requests of the same size.
async fn read(s: &Session, l: &Layout, n: usize, cycle: u32) -> Json {
    let tags = l.tags();
    let flat: Vec<usize> = (0..n).map(|k| k * (tags / n)).collect();
    let ids: Vec<ReadValueId> = flat
        .iter()
        .map(|f| rv(&nid(&l.node_of(f / l.tags_per_device(), f % l.tags_per_device())), AttributeId::Value))
        .collect();
    let started = Instant::now();
    let values = s.read(&ids, TimestampsToReturn::Both, 0.0).await.expect("read");
    let one = started.elapsed();
    assert_eq!(values.len(), n);
    for (f, v) in flat.iter().zip(&values) {
        let (d, i) = (f / l.tags_per_device(), f % l.tags_per_device());
        assert!(v.status.is_none_or(|st| st.is_good()), "{}: {:?}", l.node_of(d, i), v.status);
        let want = l.value(d, i, cycle);
        let got = match &v.value {
            Some(Variant::Double(x)) => *x,
            Some(Variant::Int32(x)) => f64::from(*x),
            other => panic!("{}: {other:?}", l.node_of(d, i)),
        };
        assert_eq!(got, want, "{}", l.node_of(d, i));
    }
    let started = Instant::now();
    let mut good = 0usize;
    let all: Vec<ReadValueId> = (0..l.devices())
        .flat_map(|d| (0..l.tags_per_device()).map(move |i| (d, i)))
        .map(|(d, i)| rv(&nid(&l.node_of(d, i)), AttributeId::Value))
        .collect();
    for chunk in all.chunks(n) {
        let values = s.read(chunk, TimestampsToReturn::Both, 0.0).await.expect("read all");
        good += values.iter().filter(|v| v.status.is_none_or(|st| st.is_good())).count();
    }
    assert_eq!(good, tags, "every node reads Good");
    json!({ "nodes": n, "ms": ms(one), "all_tags": tags, "all_ms": ms(started.elapsed()) })
}

async fn scenario(l: Layout, p: Params) -> Json {
    // the store, filled with cycle 0
    let started = Instant::now();
    let store = Arc::new(TagStore::with_options(512, None));
    let mut devs = Vec::new();
    let mut writers: Vec<(DeviceWriter, Vec<String>)> = Vec::new();
    for n in 0..l.devices() {
        let dev = l.device(n);
        let names: Vec<String> = dev.tags.iter().map(|t| t.name.clone()).collect();
        writers.push((store.register(&dev), names));
        devs.push(dev);
    }
    write_cycle(&l, &writers, 0);
    let store_ms = ms(started.elapsed());
    let rss_store = rss_mb("VmRSS:");

    // the plugin
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cfg = OpcUaServerCfg {
        enabled: true,
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opencap"),
        anonymous: true,
        ..OpcUaServerCfg::default()
    };
    let mut north = OpcUaNorth::new(cfg, devs, &|_| None).unwrap().with_listener(listener);
    if std::env::var_os("OPENCAP_SCALE_PLAIN_TRANSLATE").is_some() {
        // the stack's own walk over every child for TranslateBrowsePaths, to measure what the index (D-600) saves; a walk
        // of 200 paths into 100,000 tags takes 13 s, so the bound of the flat test is lifted with it
        north = north.without_path_index();
    }
    let status = north.status();
    let st = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("opcua", store.reader(), st);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let t0 = Instant::now();
    let task = tokio::spawn(async move {
        if let Err(e) = Box::new(north).run(ctx).await {
            panic!("plugin: {e}")
        }
    });
    while !status.running() {
        assert!(t0.elapsed() < Duration::from_secs(300), "the server did not start: {:?}", status.last_error());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let built = t0.elapsed();

    // a session, and the first value of the last node of the last device
    let (s, _event_loop) = connect(port).await;
    let session = t0.elapsed();
    let last = nid(&l.node_of(l.devices() - 1, l.tags_per_device() - 1));
    loop {
        let v = s.read(&[rv(&last, AttributeId::Value)], TimestampsToReturn::Neither, 0.0).await.unwrap();
        if v[0].status.is_none_or(|st| st.is_good()) && v[0].value.is_some() {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(300), "the last node never got a value");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let first_values = t0.elapsed();
    let rss_up = rss_mb("VmRSS:");

    // browse and translate
    let browse = browse_all(&s, p.browse_page).await;
    let (folders, variables) = l.expected_nodes();
    assert_eq!(browse["objects"], folders, "folders of the tree: {browse}");
    assert_eq!(browse["variables"], variables, "variables of the tree: {browse}");
    assert_eq!(browse["other"], 0, "{browse}");
    let translate = translate(&s, &l, p.translate_paths.min(l.tags())).await;
    let read = read(&s, &l, p.read_nodes, 0).await;
    let rss_browsed = rss_mb("VmRSS:");

    // a subscription while the plant changes
    let subscription = subscribe_under_load(&s, &l, &p, &writers).await;
    let rss_end = rss_mb("VmRSS:");

    let report = json!({
        "tags": l.tags(), "devices": l.devices(), "nodes_in_tag_namespace": folders + variables,
        "startup": {
            "store_fill_ms": store_ms, "address_space_built_ms": ms(built), "session_ms": ms(session),
            "all_values_ms": ms(first_values),
        },
        "browse": browse, "translate": translate, "read": read, "subscription": subscription,
        "memory_mb": {
            "store_only": rss_store.round(), "server_up": rss_up.round(), "server_per_node_kb":
                ((rss_up - rss_store) * 1024.0 / (folders + variables) as f64 * 100.0).round() / 100.0,
            "after_browse_and_read": rss_browsed.round(), "end": rss_end.round(), "peak": rss_mb("VmHWM:").round(),
        },
    });
    println!("scale-report: {report}");

    shutdown.cancel();
    let _ = task.await;

    let lim = &p.limits;
    let num = |v: &Json| v.as_f64().unwrap_or(f64::MAX);
    assert!(ms(built) < lim.built_ms, "address space built in {:?}", built);
    assert!(ms(first_values) < lim.first_values_ms, "first values after {:?}", first_values);
    assert!(num(&report["browse"]["ms"]) < lim.browse_ms, "browse: {}", report["browse"]);
    let plain = std::env::var_os("OPENCAP_SCALE_PLAIN_TRANSLATE").is_some();
    let translate_ms = if plain { 120_000.0 } else { lim.translate_ms };
    assert!(num(&report["translate"]["ms"]) < translate_ms, "translate: {}", report["translate"]);
    assert!(num(&report["read"]["ms"]) < lim.read_ms, "read: {}", report["read"]);
    assert!(num(&report["subscription"]["create_ms"]) < lim.subscribe_ms, "subscription: {}", report["subscription"]);
    let sub = &report["subscription"];
    assert!(sub["latency_ms"]["p99"].as_u64().unwrap() < u64::from(lim.latency_p99_ms), "latency: {sub}");
    assert!(sub["ping_ms"]["p99"].as_u64().unwrap() < u64::from(lim.ping_p99_ms), "read latency under load: {sub}");
    assert!(rss_mb("VmHWM:") < lim.rss_mb, "peak RSS {} MB", rss_mb("VmHWM:"));
    report
}

/// `items` monitored items (subscriptions of `sub_size`, 1000 items a call) on tags spread over the plant, the store
/// changing every tag `cycles` times. Every item must end on the last cycle's value.
async fn subscribe_under_load(
    s: &Arc<Session>,
    l: &Layout,
    p: &Params,
    writers: &[(DeviceWriter, Vec<String>)],
) -> Json {
    let tags = l.tags();
    let flat: Vec<usize> = (0..p.items).map(|k| k * (tags / p.items)).collect();
    let cycle_starts: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(vec![Instant::now()]));
    let latencies: Latencies = Arc::default();
    let last_cycle: Arc<Mutex<HashMap<u32, u32>>> = Arc::default();
    let notifications = Arc::new(AtomicU32::new(0));
    let (starts, lat, last, count) =
        (cycle_starts.clone(), latencies.clone(), last_cycle.clone(), notifications.clone());
    let on_change = Arc::new(move |dv: opcua::types::DataValue, item: &opcua::client::MonitoredItem| {
        let got = match dv.value {
            Some(Variant::Double(x)) => x,
            Some(Variant::Int32(x)) => f64::from(x),
            _ => return,
        };
        let cycle = (got / 1_000_000.0) as u32;
        count.fetch_add(1, Ordering::Relaxed);
        last.lock().unwrap().insert(item.client_handle(), cycle);
        if cycle > 0 {
            if let Some(at) = starts.lock().unwrap().get(cycle as usize) {
                lat.lock().unwrap().push(at.elapsed().as_millis() as u32);
            }
        }
    });
    let started = Instant::now();
    let mut subscriptions = 0;
    for (n, group) in flat.chunks(p.sub_size).enumerate() {
        let handler = on_change.clone();
        let sub = s
            .create_subscription(
                Duration::from_millis(u64::from(p.interval_ms)),
                100,
                10,
                0,
                0,
                true,
                DataChangeCallback::new(move |dv, item| handler(dv, item)),
            )
            .await
            .unwrap();
        subscriptions += 1;
        for (c, chunk) in group.chunks(1000).enumerate() {
            let reqs: Vec<MonitoredItemCreateRequest> = chunk
                .iter()
                .enumerate()
                .map(|(k, f)| MonitoredItemCreateRequest {
                    item_to_monitor: rv(
                        &nid(&l.node_of(f / l.tags_per_device(), f % l.tags_per_device())),
                        AttributeId::Value,
                    ),
                    monitoring_mode: MonitoringMode::Reporting,
                    requested_parameters: MonitoringParameters {
                        client_handle: (n * p.sub_size + c * 1000 + k) as u32 + 1,
                        sampling_interval: f64::from(p.interval_ms),
                        filter: ExtensionObject::null(),
                        queue_size: 2,
                        discard_oldest: true,
                    },
                })
                .collect();
            let res = s.create_monitored_items(sub, TimestampsToReturn::Both, reqs).await.expect("create items");
            assert!(res.iter().all(|r| r.result.status_code.is_good()), "items refused");
        }
    }
    let create_ms = ms(started.elapsed());

    // the plant changes, a one-node Read measures how long a request waits meanwhile
    let stop = Arc::new(AtomicBool::new(false));
    let pings: Latencies = Arc::default();
    let ping = {
        let (s, stop, pings) = (s.clone(), stop.clone(), pings.clone());
        let node = nid(&l.node_of(0, 1));
        tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let t = Instant::now();
                let _ = s.read(&[rv(&node, AttributeId::Value)], TimestampsToReturn::Neither, 0.0).await;
                pings.lock().unwrap().push(t.elapsed().as_millis() as u32);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
    };
    let (load_started, cpu_started) = (Instant::now(), cpu_seconds());
    let mut write_ms = Vec::new();
    for cycle in 1..=p.cycles {
        let t = Instant::now();
        cycle_starts.lock().unwrap().push(t);
        write_cycle(l, writers, cycle);
        write_ms.push(t.elapsed().as_millis() as u32);
        let wait = Duration::from_millis(p.cycle_ms).saturating_sub(t.elapsed());
        tokio::time::sleep(wait).await;
    }
    // every item ends on the last cycle's value
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let done = {
            let m = last_cycle.lock().unwrap();
            m.len() == p.items && m.values().all(|c| *c == p.cycles)
        };
        if done {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "items did not reach cycle {}: {} seen, e.g. {:?}",
            p.cycles,
            last_cycle.lock().unwrap().len(),
            last_cycle.lock().unwrap().values().filter(|c| **c != p.cycles).take(3).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (load, cpu) = (load_started.elapsed(), cpu_seconds() - cpu_started);
    stop.store(true, Ordering::Relaxed);
    let _ = ping.await;
    let stats = |v: &Latencies| {
        let mut x = v.lock().unwrap().clone();
        x.sort_unstable();
        json!({"n": x.len(), "p50": percentile(&x, 0.5), "p99": percentile(&x, 0.99), "max": x.last().copied().unwrap_or(0)})
    };
    let n = notifications.load(Ordering::Relaxed);
    json!({
        "items": p.items, "subscriptions": subscriptions, "interval_ms": p.interval_ms, "create_ms": create_ms,
        "cycles": p.cycles, "cycle_ms": p.cycle_ms, "tags_changed_per_cycle": tags,
        "store_write_ms_per_cycle": write_ms.iter().max(),
        "notifications": n, "notifications_per_s": (f64::from(n) / load.as_secs_f64()).round(),
        "latency_ms": stats(&latencies), "ping_ms": stats(&pings),
        "process_cpu_cores_during_load": (cpu / load.as_secs_f64() * 100.0).round() / 100.0,
    })
}

/// CPU seconds this process has used (user and system), from `/proc/self/stat` (100 ticks a second).
fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let after_name = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
    let f: Vec<&str> = after_name.split_whitespace().collect();
    let tick = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    (tick(11) + tick(12)) / 100.0
}

fn plant(devices_per_channel: usize) -> Layout {
    Layout { channels: 5, devices_per_channel, groups: 10, tags_per_group: 100 }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ten_thousand_tags() {
    // 2 channels x 5 devices x 1,000 tags; a debug build, so the bounds are loose
    let l = Layout { channels: 2, devices_per_channel: 5, groups: 10, tags_per_group: 100 };
    scenario(
        l,
        Params {
            read_nodes: 1_000,
            items: 1_000,
            sub_size: 1_000,
            interval_ms: 500,
            cycles: 6,
            cycle_ms: 1_000,
            browse_page: 50,
            translate_paths: 1_000,
            limits: Limits {
                built_ms: 10_000.0,
                first_values_ms: 10_000.0,
                browse_ms: 20_000.0,
                translate_ms: 10_000.0,
                read_ms: 10_000.0,
                subscribe_ms: 10_000.0,
                latency_p99_ms: 5_000,
                ping_p99_ms: 5_000,
                rss_mb: 500.0,
            },
        },
    )
    .await;
}

/// 5 channels x 20 devices x 1,000 tags = 100,000 tags: `cargo test --release -p opencap-north-opcua --test scale --
/// --ignored --nocapture hundred_thousand_tags`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn hundred_thousand_tags() {
    let l = plant(20);
    assert_eq!(l.tags(), 100_000);
    scenario(
        l,
        Params {
            read_nodes: 10_000,
            items: 5_000,
            sub_size: 5_000,
            interval_ms: 500,
            cycles: 8,
            cycle_ms: 2_000,
            browse_page: 50,
            translate_paths: 5_000,
            limits: Limits {
                built_ms: 5_000.0,
                first_values_ms: 5_000.0,
                browse_ms: 10_000.0,
                translate_ms: 5_000.0,
                read_ms: 2_000.0,
                subscribe_ms: 10_000.0,
                latency_p99_ms: 3_000,
                ping_p99_ms: 1_000,
                rss_mb: 1_500.0,
            },
        },
    )
    .await;
}

/// One device with 100,000 tags and no groups: a single folder that Browse must page through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn one_flat_device_of_a_hundred_thousand_tags() {
    let l = Layout { channels: 1, devices_per_channel: 1, groups: 0, tags_per_group: 100_000 };
    assert_eq!(l.tags(), 100_000);
    scenario(
        l,
        Params {
            read_nodes: 10_000,
            items: 5_000,
            sub_size: 5_000,
            interval_ms: 500,
            cycles: 6,
            cycle_ms: 2_000,
            browse_page: 1_000,
            translate_paths: 200,
            limits: Limits {
                built_ms: 5_000.0,
                first_values_ms: 5_000.0,
                browse_ms: 10_000.0,
                translate_ms: 1_500.0,
                read_ms: 2_000.0,
                subscribe_ms: 10_000.0,
                latency_p99_ms: 3_000,
                ping_p99_ms: 1_000,
                rss_mb: 1_500.0,
            },
        },
    )
    .await;
}

/// Every one of the 100,000 tags is a monitored item (40 subscriptions of 2,500), and every tag changes every two
/// seconds: the target node of NFR-1 at 40 % of its size.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn every_one_of_a_hundred_thousand_tags_monitored() {
    let l = plant(20);
    scenario(
        l,
        Params {
            read_nodes: 10_000,
            items: 100_000,
            sub_size: 2_500,
            interval_ms: 1_000,
            cycles: 6,
            cycle_ms: 2_000,
            browse_page: 50,
            translate_paths: 5_000,
            limits: Limits {
                built_ms: 5_000.0,
                first_values_ms: 5_000.0,
                browse_ms: 10_000.0,
                translate_ms: 5_000.0,
                read_ms: 2_000.0,
                subscribe_ms: 30_000.0,
                latency_p99_ms: 4_000,
                ping_p99_ms: 1_000,
                rss_mb: 2_500.0,
            },
        },
    )
    .await;
}
