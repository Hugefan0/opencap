//! The streams task against a real tag store, with tokio's paused time as the clock.

use std::sync::Arc;
use std::time::Duration;

use opentag_core::config::streams::StreamSpec;
use opentag_core::config::{Channel, DType, Device, Tag};
use opentag_core::store::{DeviceWriter, TagLayout, TagStore};
use opentag_core::time::{Span, Timestamp};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_north::plugin::{self, DeviceStatusReader, NorthContext, NorthHandle};
use opentag_streams::catalog::Catalog;
use opentag_streams::engine::{parse_event_line, BuildProblem, Clock, CollectingSink, StreamStats, StreamsPlugin};
use serde_json::{json, Value as Json};
use tokio::sync::broadcast;

fn base() -> Timestamp {
    Timestamp::utc(2026, 12, 1, 10, 0, 0).unwrap()
}

fn clock() -> Clock {
    let start = tokio::time::Instant::now();
    Arc::new(move || base() + Span::try_from(tokio::time::Instant::now() - start).unwrap())
}

fn channel() -> Channel {
    let tags = vec![
        Tag::new("FLOW_1", "1", DType::Float32),
        Tag::new("FLOW_2", "2", DType::Float32),
        Tag::new("RUN", "3", DType::Bool),
    ];
    Channel::new("Plant A", vec![Device::new("Plant A/PLC1", "Plant A", "PLC1", "simulator", "192.0.2.1", 502, tags)])
}

fn spec(v: Json) -> StreamSpec {
    serde_json::from_value(v).unwrap()
}

fn stream(id: &str, trigger: Json) -> Json {
    json!({"id": id, "select": {"include": ["Plant A/PLC1/FLOW_*"]}, "trigger": trigger,
           "shape": {"kind": "template", "template": "{\"n\":{{count}},\"v\":{{value}},\"tag\":\"{{tag}}\"}"},
           "sink": {"type": "mqtt", "connection": "c", "topic": "t/{{tag | slug}}"}})
}

struct Rig {
    store: Arc<TagStore>,
    writer: DeviceWriter,
    sink: Arc<CollectingSink>,
}

fn rig_with(capacity: usize) -> Rig {
    let store = Arc::new(TagStore::with_options(capacity, None));
    let writer = store.register(&channel().devices[0]);
    Rig { store, writer, sink: Arc::new(CollectingSink::default()) }
}

/// What the plugin said about itself before it started: the running counters, the problems, the selection sizes.
struct Info {
    stats: Vec<(String, Arc<StreamStats>)>,
    problems: Vec<BuildProblem>,
    selected: Vec<(String, usize)>,
}

impl Info {
    fn stats(&self, id: &str) -> Arc<StreamStats> {
        self.stats.iter().find(|(i, _)| i == id).unwrap().1.clone()
    }
}

fn start(
    rig: &Rig,
    specs: &[StreamSpec],
    events: Option<broadcast::Receiver<opentag_streams::trigger::EventObs>>,
) -> (NorthHandle, Info) {
    let plugin = StreamsPlugin::build(
        specs,
        Catalog::from_channels(&[channel()]),
        rig.sink.clone(),
        clock(),
        events,
        Default::default(),
    );
    let info = Info { stats: plugin.stats(), problems: plugin.problems().to_vec(), selected: plugin.selected() };
    let ctx = NorthContext::new("streams", rig.store.reader(), DeviceStatusReader::new(|_| None));
    (plugin::spawn(Box::new(plugin), ctx), info)
}

async fn settle() {
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

fn f(v: f64) -> TagValue {
    TagValue::good(Value::Float(v), base())
}

fn payloads(rig: &Rig) -> Vec<(String, String, Option<String>)> {
    rig.sink
        .messages
        .lock()
        .unwrap()
        .iter()
        .map(|(s, _, m)| (s.clone(), String::from_utf8(m.payload.clone()).unwrap(), m.topic.clone()))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn on_change_streams_a_message_per_changed_tag() {
    let rig = rig_with(64);
    let (h, _) = start(&rig, &[spec(stream("a", json!({"kind": "on_change"})))], None);
    settle().await;
    assert!(rig.writer.update([("FLOW_1", &f(1.5)), ("RUN", &TagValue::good(Value::Bool(true), base()))]));
    settle().await;
    // RUN is not selected: one message, for FLOW_1
    assert_eq!(
        payloads(&rig),
        [("a".to_string(), "{\"n\":1,\"v\":1.5,\"tag\":\"FLOW_1\"}".to_string(), Some("t/flow_1".to_string()))]
    );
    // the same value again is no change; a new one is
    rig.writer.update([("FLOW_1", &f(1.5))]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.writer.update([("FLOW_1", &f(2.5)), ("FLOW_2", &f(9.0))]);
    settle().await;
    let p = payloads(&rig);
    assert_eq!(p.len(), 3, "{p:?}");
    assert!(p[1].1.contains("2.5") && p[2].1.contains("FLOW_2"));
    h.stop(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn interval_reads_the_store_and_follows_the_clock() {
    let rig = rig_with(64);
    rig.writer.update([("FLOW_1", &f(1.0)), ("FLOW_2", &f(2.0))]);
    let mut s = stream("i", json!({"kind": "interval", "every_ms": 1000}));
    s["shape"]["template"] = json!("{{#each samples}}{{tag}}={{value}};{{/each}}");
    let (h, _) = start(&rig, &[spec(s)], None);
    tokio::time::sleep(Duration::from_millis(999)).await;
    assert!(payloads(&rig).is_empty());
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(payloads(&rig)[0].1, "FLOW_1=1.0;FLOW_2=2.0;");
    rig.writer.update([("FLOW_1", &f(7.0))]);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let p = payloads(&rig);
    assert_eq!((p.len(), p[1].1.as_str()), (2, "FLOW_1=7.0;FLOW_2=2.0;"));
    h.stop(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn quality_filter_stats_and_a_failing_template() {
    let rig = rig_with(64);
    let mut good_only = stream("g", json!({"kind": "on_change"}));
    good_only["select"]["quality"] = json!("good");
    let mut broken = stream("b", json!({"kind": "on_change"}));
    broken["shape"]["template"] = json!("{{channel | scale 2 0}}");
    let specs = [spec(good_only), spec(broken)];
    let (h, info) = start(&rig, &specs, None);
    tokio::time::sleep(Duration::from_millis(60)).await; // past the 50 ms floor
    rig.writer.update([("FLOW_1", &f(1.0))]);
    tokio::time::sleep(Duration::from_millis(60)).await; // past the 50 ms floor
    rig.writer.update([("FLOW_1", &TagValue::bad(Quality::BadComm, Some(base())))]);
    tokio::time::sleep(Duration::from_millis(60)).await; // past the 50 ms floor
    rig.writer.update([("FLOW_1", &f(3.0))]);
    tokio::time::sleep(Duration::from_millis(60)).await;
    let p = payloads(&rig);
    assert_eq!(p.len(), 2, "{p:?}");
    assert!(p[0].1.contains("\"v\":1.0") && p[1].1.contains("\"v\":3.0"));
    // g: two frames sent, one removed by the filter (the bad reading)
    let g = info.stats("g");
    use std::sync::atomic::Ordering::Relaxed;
    assert_eq!(
        (g.frames.load(Relaxed), g.messages.load(Relaxed), g.filtered.load(Relaxed), g.errors.load(Relaxed)),
        (2, 2, 1, 0)
    );
    // b: all three changes were frames, none could be rendered: counted, dropped, the reason kept
    let b = info.stats("b");
    assert_eq!((b.frames.load(Relaxed), b.messages.load(Relaxed), b.errors.load(Relaxed)), (3, 0, 3));
    assert!(b.last_error().unwrap().1.contains("scale needs a number"));
    h.stop(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn events_trigger_streams_and_carry_their_fields() {
    let rig = rig_with(64);
    let (tx, rx) = broadcast::channel(8);
    let mut s = stream("e", json!({"kind": "event", "events": ["device_status_changed"]}));
    s["select"]["include"] = json!(["event:device_status_changed"]);
    s["shape"]["template"] = json!("{{tag}}:{{value.device}}:{{value.old}}->{{value.new}}");
    let (h, _) = start(&rig, &[spec(s)], Some(rx));
    settle().await;
    let line = r#"{"timestamp":"2026-12-01T10:00:00.123Z","level":"INFO","event":"device_status_changed","device":"Plant A/PLC1","old":"up","new":"down"}"#;
    tx.send(parse_event_line(line, base()).unwrap()).unwrap();
    settle().await;
    assert_eq!(payloads(&rig)[0].1, "device_status_changed:Plant A/PLC1:up->down");
    assert!(parse_event_line(r#"{"event":"other"}"#, base()).is_none());
    assert!(parse_event_line("not json", base()).is_none());
    h.stop(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn a_bus_lag_rebuilds_from_the_snapshot() {
    // a bus of one batch: many writes before the task looks overflow it
    let rig = rig_with(1);
    let mut s = stream("r", json!({"kind": "on_change", "per": "stream"}));
    s["shape"]["template"] = json!("{{resync}}:{{count}}");
    let (h, _) = start(&rig, &[spec(s)], None);
    settle().await;
    for i in 0..20 {
        rig.writer.update([("FLOW_1", &f(i as f64)), ("FLOW_2", &f(i as f64))]);
    }
    settle().await;
    let p = payloads(&rig);
    assert!(p.iter().any(|(_, body, _)| body == "true:2"), "a resync frame with both selected tags: {p:?}");
    h.stop(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn streams_that_cannot_be_built_are_reported_and_the_others_run() {
    let rig = rig_with(64);
    let mut bad_template = stream("bad-t", json!({"kind": "on_change"}));
    bad_template["shape"]["template"] = json!("{{value | nosuch}}");
    let mut script = stream("script", json!({"kind": "on_change"}));
    script["shape"] = json!({"kind": "script", "source": "return 1"});
    let mut off = stream("off", json!({"kind": "on_change"}));
    off["enabled"] = json!(false);
    let specs = [spec(bad_template), spec(script), spec(off), spec(stream("ok", json!({"kind": "on_change"})))];
    let (h, info) = start(&rig, &specs, None);
    let (problems, probe) = (&info.problems, &info);
    assert_eq!(problems.len(), 2);
    assert!(problems.iter().any(|p| p.stream == "bad-t" && p.message.contains("unknown filter")));
    assert!(problems.iter().any(|p| p.stream == "script" && p.message.contains("export default")));
    assert_eq!(probe.selected, [("ok".to_string(), 2)]);
    let ids: Vec<String> = probe.stats.iter().map(|(i, _)| i.clone()).collect();
    assert_eq!(ids.len(), 3, "the disabled one is not listed: {ids:?}");
    settle().await;
    rig.writer.update([("FLOW_1", &f(1.0))]);
    settle().await;
    assert_eq!(payloads(&rig).len(), 1);
    h.stop(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_stops_the_task_and_an_empty_plugin_idles() {
    let rig = rig_with(64);
    let (h, _) = start(&rig, &[], None);
    settle().await;
    assert!(!h.is_finished());
    h.stop(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn a_fields_stream_makes_a_row_per_tag_and_counts_what_did_not_fit() {
    let rig = rig_with(64);
    let mut s = stream("a", json!({"kind": "on_change"}));
    s["select"]["include"] = json!(["Plant A/PLC1/*"]);
    s["shape"] = json!({"kind": "fields", "fields": [{"name": "tag", "source": "tag"},
                                                     {"name": "at", "source": "value", "type": "time"}]});
    let (h, info) = start(&rig, &[spec(s)], None);
    settle().await;
    assert!(rig.writer.update([("FLOW_1", &f(1.5))]));
    settle().await;
    // a number is no time: the row is sent with a null, and the stream says so
    assert_eq!(payloads(&rig), vec![("a".into(), "{\"tag\":\"FLOW_1\",\"at\":null}".into(), Some("t/flow_1".into()))]);
    let st = info.stats("a");
    assert_eq!((st.get(&st.messages), st.get(&st.errors)), (1, 1));
    assert!(st.last_error().unwrap().1.contains("field \"at\" of Plant A/PLC1/FLOW_1"), "{:?}", st.last_error());
    h.stop(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn a_snapshot_runs_without_a_tag_that_is_gone_and_says_which() {
    let rig = rig_with(64);
    let mut s = stream("a", json!({"kind": "interval", "every_ms": 1000}));
    s["shape"] = json!({"kind": "fields", "rows": "snapshot", "fields": [
        {"name": "flow", "source": "value", "tag": "Plant A/PLC1/FLOW_1"},
        {"name": "gone", "source": "value", "tag": "Plant A/PLC1/FLOW_GONE"}]});
    s["sink"]["topic"] = json!("t/all");
    let (h, info) = start(&rig, &[spec(s)], None);
    assert!(info.problems.is_empty(), "{:?}", info.problems);
    assert!(info.stats("a").last_error().unwrap().1.contains("FLOW_GONE"));
    settle().await;
    assert!(rig.writer.update([("FLOW_1", &f(1.5))]));
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(payloads(&rig), vec![("a".into(), "{\"flow\":1.5,\"gone\":null}".into(), Some("t/all".into()))]);
    h.stop(Duration::from_secs(1)).await;
}

/// Two devices in one stream with a frame each; the selection has their system tags too.
fn two_devices() -> (Vec<Channel>, Catalog) {
    let tags = || vec![Tag::new("A", "1", DType::Float32), Tag::new("B", "2", DType::Float32)];
    let device = |name: &str| Device::new(&format!("P/{name}"), "P", name, "simulator", "192.0.2.1", 502, tags());
    let channels = vec![Channel::new("P", vec![device("D1"), device("D2")])];
    let catalog = Catalog::from_channels(&channels).with_system_tags(&channels);
    (channels, catalog)
}

fn per_device(trigger: Json, system: bool) -> StreamSpec {
    let source = "export default (f, ctx) => ({ topic: f.samples[0].device, payload: { why: f.trigger, \
        tags: f.samples.filter((s) => !s.tag.startsWith('_')).map((s) => s.tag + '=' + s.value), \
        system: f.samples.some((s) => s.tag === '_System._Error'), changed: f.changed, \
        n: (ctx.state.n = (ctx.state.n || 0) + 1) } })";
    spec(json!({"id": "d", "select": {"include": ["P/*/*"], "system": system}, "trigger": trigger,
                "shape": {"kind": "script", "source": source},
                "sink": {"type": "mqtt", "connection": "c", "topic": "t"}}))
}

struct TwoRig {
    store: Arc<TagStore>,
    writers: Vec<DeviceWriter>,
    sink: Arc<CollectingSink>,
    handle: NorthHandle,
    info: Info,
}

fn start_two(spec: StreamSpec) -> TwoRig {
    let (channels, catalog) = two_devices();
    let store = Arc::new(TagStore::with_options(64, None));
    let writers = channels[0].devices.iter().map(|d| store.register(d)).collect();
    let sink = Arc::new(CollectingSink::default());
    let plugin = StreamsPlugin::build(&[spec], catalog, sink.clone(), clock(), None, Default::default());
    let info = Info { stats: plugin.stats(), problems: plugin.problems().to_vec(), selected: plugin.selected() };
    let ctx = NorthContext::new("streams", store.reader(), DeviceStatusReader::new(|_| None));
    TwoRig { store, writers, sink, handle: plugin::spawn(Box::new(plugin), ctx), info }
}

impl TwoRig {
    /// What was sent since the last call: (topic, message).
    fn sent(&self) -> Vec<(String, Json)> {
        let all = std::mem::take(&mut *self.sink.messages.lock().unwrap());
        all.into_iter().map(|(_, _, m)| (m.topic.unwrap(), serde_json::from_slice(&m.payload).unwrap())).collect()
    }
}

#[tokio::test(start_paused = true)]
async fn on_change_per_device_sends_the_whole_device_that_changed() {
    let rig = start_two(per_device(json!({"kind": "on_change", "per": "device", "heartbeat_ms": 60_000}), false));
    assert!(rig.info.problems.is_empty(), "{:?}", rig.info.problems);
    assert_eq!(rig.info.selected, [("d".to_string(), 4)], "one stream, whatever its frames are");
    assert_eq!(rig.info.stats.len(), 1);
    settle().await;
    rig.writers[0].update([("A", &f(1.5)), ("B", &f(2.5))]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.writers[1].update([("A", &f(7.5))]);
    settle().await;
    let sent = rig.sent();
    let message = |tags: Json, changed: Json, n: i64| json!({"why": "on_change", "tags": tags, "system": false, "changed": changed, "n": n});
    assert_eq!(
        sent,
        [
            ("D1".to_string(), message(json!(["A=1.5", "B=2.5"]), json!(["P/D1/A", "P/D1/B"]), 1)),
            // the script has one state for the stream
            ("D2".to_string(), message(json!(["A=7.5", "B=null"]), json!(["P/D2/A"]), 2)),
        ]
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    // the frame holds the unchanged tags, and `changed` says which one moved
    rig.writers[0].update([("B", &f(3.5))]);
    settle().await;
    assert_eq!(rig.sent(), [("D1".into(), message(json!(["A=1.5", "B=3.5"]), json!(["P/D1/B"]), 3))]);
    // each device has a heartbeat of its own, counted from its last frame
    tokio::time::sleep(Duration::from_millis(59_800)).await;
    let beats = rig.sent();
    assert_eq!(beats.len(), 1, "{beats:?}");
    assert_eq!((beats[0].0.as_str(), &beats[0].1["changed"]), ("D2", &json!([])));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(rig.sent()[0].0, "D1");
    let st = rig.info.stats("d");
    assert_eq!(st.get(&st.messages), 5, "one set of counters");
    rig.handle.stop(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn an_interval_per_device_makes_a_frame_of_each() {
    let rig = start_two(per_device(json!({"kind": "interval", "every_ms": 1000, "per": "device"}), false));
    rig.writers[0].update([("A", &f(1.5))]);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let sent = rig.sent();
    assert_eq!(
        sent.iter().map(|(d, m)| (d.as_str(), &m["tags"])).collect::<Vec<_>>(),
        [("D1", &json!(["A=1.5", "B=null"])), ("D2", &json!(["A=null", "B=null"])),]
    );
    rig.handle.stop(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn system_tags_are_in_the_frame_of_a_device_and_start_none() {
    let rig = start_two(per_device(json!({"kind": "on_change", "per": "device"}), true));
    let folder = rig.store.register_layout(TagLayout::new("P.D1._System", ["_Error".to_string()]));
    settle().await;
    folder.update([("_Error", &TagValue::good(Value::Bool(true), base()))]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rig.sent().is_empty(), "a system tag is no change of the device");
    rig.writers[0].update([("A", &f(1.5))]);
    settle().await;
    let sent = rig.sent();
    assert_eq!((sent.len(), &sent[0].1["system"]), (1, &json!(true)));
    rig.handle.stop(Duration::from_secs(1)).await;
}
