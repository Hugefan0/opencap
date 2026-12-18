//! The outstation read by opencap's own DNP3 master driver (`opencap-driver-dnp3`) through a real socket: the two ends of
//! opencap against each other. The driver is a dev-dependency of this crate only.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use opencap_core::config::dnp3_server::Dnp3ServerCfg;
use opencap_core::config::{DType, Device, Tag};
use opencap_core::driver::{BlockRef, BrowseRequest, Driver};
use opencap_core::health::{HealthStatus, State};
use opencap_core::store::{DeviceWriter, TagStore};
use opencap_core::value::{now_utc, Quality, TagValue, Value};
use opencap_driver_dnp3::DnpDriver;
use opencap_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opencap_north_dnp3::{Dnp3North, Dnp3Status};

const DEVICE: &str = "SITE/PLC";

struct Rig {
    port: u16,
    writer: DeviceWriter,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    status: Dnp3Status,
}

impl Rig {
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
    fn set(&self, tag: &str, v: Value) {
        let tv = TagValue::new(Some(v), Quality::Good, Some(now_utc()));
        assert!(self.writer.update([(tag, &tv)]));
    }
}

async fn rig() -> Rig {
    rig_with(json!({})).await
}

/// The outstation with `extra` merged into its settings (`{"unsolicited": true}`).
async fn rig_with(extra: serde_json::Value) -> Rig {
    let tags = vec![
        Tag::new("Level", "40001", DType::Float32),
        Tag::new("Count", "40003", DType::Uint32),
        Tag::new("Temp", "40005", DType::Int16),
        Tag::new("Run", "00001", DType::Bool),
        Tag::new("Alarm", "10001", DType::Bool),
        Tag::new("Total", "40007", DType::Uint32),
    ];
    let dev = Device::new(DEVICE, "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags);
    let mut settings = json!({
        "enabled": true, "outstation_address": 10, "master_addresses": [3],
        "map": [
            {"tag": "SITE.PLC.Run",   "type": "binary_input", "index": 0},
            {"tag": "SITE.PLC.Alarm", "type": "binary_input", "index": 1, "class": 2},
            {"tag": "SITE.PLC.Level", "type": "analog_input", "index": 0},
            {"tag": "SITE.PLC.Temp",  "type": "analog_input", "index": 1, "variation": 2, "event_variation": 4},
            {"tag": "SITE.PLC.Count", "type": "counter", "index": 0},
            {"tag": "SITE.PLC.Total", "type": "frozen_counter", "index": 0}
        ]
    });
    settings.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let cfg: Dnp3ServerCfg = serde_json::from_value(settings).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let store = Arc::new(TagStore::with_options(64, None));
    let writer = store.register(&dev);
    let north = Dnp3North::new(cfg, &[dev]).unwrap().with_listener(listener);
    let status = north.status();
    let st = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("dnp3", store.reader(), st);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        Box::new(north).run(ctx).await.unwrap();
    });
    let r = Rig { port, writer, shutdown, task, status };
    r.set("Level", Value::Float(12.5));
    r.set("Count", Value::Int(4_000_000_000));
    r.set("Temp", Value::Int(-40));
    r.set("Run", Value::Bool(true));
    r.set("Alarm", Value::Bool(false));
    r.set("Total", Value::Int(77));
    r
}

fn master(port: u16, params: serde_json::Value) -> DnpDriver {
    let mut d = Device::new("PLANT/OPENCAP", "PLANT", "OPENCAP", "dnp3", "127.0.0.1", i64::from(port), vec![]);
    d.timeout_ms = 2000;
    let mut p = params.as_object().unwrap().clone();
    p.insert("master_address".into(), 3.into());
    p.insert("outstation_address".into(), 10.into());
    d.params = p;
    DnpDriver::new(&d).unwrap()
}

fn plan(drv: &DnpDriver, tags: &[(&str, &str, DType)]) -> BlockRef {
    let tags: Vec<Tag> = tags.iter().map(|(n, a, d)| Tag::new(n, a, *d)).collect();
    let refs: Vec<&Tag> = tags.iter().collect();
    let p = drv.plan(&refs);
    assert!(p.invalid.is_empty(), "{:?}", p.invalid);
    assert_eq!(p.blocks.len(), 1);
    p.blocks[0].clone()
}

async fn read(d: &mut DnpDriver, block: &BlockRef) -> HashMap<String, TagValue> {
    d.read(block.as_ref()).await.unwrap()
}

const TAGS: &[(&str, &str, DType)] = &[
    ("run", "BI:0", DType::Bool),
    ("alarm", "BI:1", DType::Bool),
    ("level", "AI:0", DType::Float64),
    ("temp", "AI:1", DType::Int32),
    ("count", "CNT:0", DType::Uint32),
    ("total", "FCNT:0", DType::Uint32),
    ("level_flags", "AI:0.FLAGS", DType::Uint16),
    ("missing", "AI:9", DType::Float64),
];

#[tokio::test]
async fn the_master_driver_reads_every_point_type_from_the_outstation() {
    let r = rig().await;
    let mut d = master(r.port, json!({}));
    d.connect().await.expect("the integrity poll at connect works against the outstation");
    let block = plan(&d, TAGS);
    let v = read(&mut d, &block).await;
    let good = |x: Value| (Quality::Good, Some(x));
    let get = |n: &str| (v[n].quality, v[n].value.clone());
    assert_eq!(get("run"), good(Value::Bool(true)));
    assert_eq!(get("alarm"), good(Value::Bool(false)));
    assert_eq!(get("level"), good(Value::Float(12.5)));
    assert_eq!(get("temp"), good(Value::Int(-40)));
    assert_eq!(get("count"), good(Value::Int(4_000_000_000)));
    assert_eq!(get("total"), good(Value::Int(77)));
    assert_eq!(get("level_flags"), good(Value::Int(1)), "ONLINE");
    assert_eq!(get("missing"), (Quality::BadConfig, None), "a point the outstation does not have");
    assert_eq!(r.status.mapped, 6);
    r.stop().await;
}

#[tokio::test]
async fn changes_reach_the_master_as_events_with_the_time_of_the_value() {
    let r = rig().await;
    let mut d = master(r.port, json!({}));
    d.connect().await.unwrap();
    let block = plan(&d, &TAGS[..5]);
    read(&mut d, &block).await;
    let before = now_utc();
    r.set("Run", Value::Bool(false));
    r.set("Level", Value::Float(20.25));
    r.set("Temp", Value::Int(7));
    r.set("Count", Value::Int(4_000_000_001));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let v = read(&mut d, &block).await;
    assert_eq!(v["run"].value, Some(Value::Bool(false)));
    assert_eq!(v["level"].value, Some(Value::Float(20.25)));
    assert_eq!(v["temp"].value, Some(Value::Int(7)));
    assert_eq!(v["count"].value, Some(Value::Int(4_000_000_001)));
    for name in ["run", "level", "temp", "count"] {
        let t = v[name].source_ts.unwrap();
        assert!(
            t >= before - chrono::Duration::milliseconds(5) && t <= now_utc(),
            "{name}: the time of the event: {t}"
        );
    }
    // the master confirmed: nothing is offered twice (the counters of the outstation say how many requests were READs)
    let again = read(&mut d, &block).await;
    assert_eq!(again["run"].source_ts, v["run"].source_ts, "an unchanged point keeps the time of its last event");
    r.stop().await;
}

#[tokio::test]
async fn a_quality_that_is_not_good_reaches_the_master_as_the_matching_quality() {
    let r = rig().await;
    let mut d = master(r.port, json!({}));
    d.connect().await.unwrap();
    let block = plan(&d, &TAGS[..5]);
    read(&mut d, &block).await;
    let tv = TagValue::bad(Quality::BadComm, Some(now_utc()));
    assert!(r.writer.update([("Level", &tv)]));
    let tv = TagValue::new(Some(Value::Int(3)), Quality::Stale, Some(now_utc()));
    assert!(r.writer.update([("Temp", &tv)]));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let v = read(&mut d, &block).await;
    assert_eq!(v["level"].quality, Quality::BadComm);
    assert_eq!(
        v["temp"].quality,
        Quality::BadComm,
        "stale with a value leaves as COMM_LOST (design table 5.3): lossy by design"
    );
    assert_eq!(v["run"].quality, Quality::Good);
    r.set("Level", Value::Float(1.0));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let v = read(&mut d, &block).await;
    assert_eq!((v["level"].quality, v["level"].value.clone()), (Quality::Good, Some(Value::Float(1.0))));
    r.stop().await;
}

#[tokio::test]
async fn the_master_can_browse_the_outstation() {
    let r = rig().await;
    let mut d = master(r.port, json!({}));
    d.connect().await.unwrap();
    let nodes = d.browse(&BrowseRequest { depth: 2, ..Default::default() }).await.expect("browse");
    let text = format!("{nodes:?}");
    for wanted in ["AI:0", "AI:1", "BI:0", "BI:1", "CNT:0", "FCNT:0"] {
        assert!(text.contains(wanted), "{wanted} in {text}");
    }
    assert!(!text.contains("AI:2"), "{text}");
    r.stop().await;
}

#[tokio::test]
async fn a_master_that_asks_for_unsolicited_reports_is_refused_and_polls_on() {
    let r = rig().await;
    let mut d = master(r.port, json!({"unsolicited": true}));
    d.connect().await.unwrap();
    let block = plan(&d, &TAGS[..3]);
    assert_eq!(read(&mut d, &block).await["level"].quality, Quality::Good);
    r.set("Run", Value::Bool(false));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(read(&mut d, &block).await["run"].value, Some(Value::Bool(false)));
    // the one thing the master driver sends beyond READ and CONFIRM was refused, and counted
    let refused = r.status.refusals.lock().unwrap().clone();
    assert_eq!(refused.get(&20), Some(&1), "ENABLE_UNSOLICITED: {refused:?}");
    assert_eq!(refused.len(), 1, "and nothing else: {refused:?}");
    r.stop().await;
}

#[tokio::test]
async fn with_unsolicited_on_a_master_that_enables_it_is_sent_its_events_and_confirms_them() {
    let r = rig_with(json!({"unsolicited": true})).await;
    let mut d = master(r.port, json!({"unsolicited": true}));
    d.connect().await.unwrap();
    let block = plan(&d, &TAGS[..3]);
    read(&mut d, &block).await;
    let counters = r.status.counters.clone();
    let n = |a: &std::sync::atomic::AtomicU64| a.load(std::sync::atomic::Ordering::Relaxed);
    // ENABLE_UNSOLICITED is answered now: nothing is refused
    assert!(r.status.refusals.lock().unwrap().is_empty(), "{:?}", r.status.refusals.lock().unwrap());
    r.set("Alarm", Value::Bool(true));
    for _ in 0..60 {
        if n(&counters.unsolicited_confirmed) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        // the driver's own task answers the unsolicited response while the connection is used
        let _ = d.read(block.as_ref()).await;
    }
    assert_eq!(n(&counters.unsolicited_sent), 1, "one unsolicited response");
    assert_eq!(n(&counters.unsolicited_confirmed), 1, "the master's CONFIRM with UNS set reached the outstation");
    assert_eq!(n(&counters.unsolicited_timeouts), 0);
    assert!(n(&counters.events_confirmed) >= 1);
    let snapshot = r.status.snapshot();
    assert_eq!(snapshot["unsolicited"]["enabled"], true);
    assert_eq!(snapshot["unsolicited"]["sent"], 1);
    r.stop().await;
}

#[tokio::test]
async fn a_master_with_another_link_address_gets_no_answer() {
    let r = rig().await;
    let mut other = master(r.port, json!({}));
    // the driver's master address is 3: the outstation lists 3 only
    other.connect().await.expect("3 is listed");
    drop(other);
    let mut d = Device::new("PLANT/X", "PLANT", "X", "dnp3", "127.0.0.1", i64::from(r.port), vec![]);
    d.timeout_ms = 400;
    d.params = json!({"master_address": 99, "outstation_address": 10}).as_object().unwrap().clone();
    let mut stranger = DnpDriver::new(&d).unwrap();
    assert!(stranger.connect().await.is_err(), "an unlisted master is not answered, so it does not count as connected");
    r.stop().await;
}
