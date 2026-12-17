//! The running task: readings written into a tag store come out as alarm events and retained state, a delay is
//! finished by its timer, nothing is lost while the outbox refuses, and a new task republishes what stands.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value as Json;

use opencap_alarms::{AlarmEngine, Now, Publish, Service};
use opencap_core::config::alarms::{AlarmKind, AlarmSpec, AlarmsNodeCfg, LimitSpec, Limits, OnBadQuality};
use opencap_core::config::{Channel, DType, Device, PayloadCfg, PublishCfg, Tag};
use opencap_core::store::{DeviceWriter, TagStore};
use opencap_core::value::{now_utc, Quality, TagValue, Value};
use opencap_north::plugin::{self, DeviceStatusReader, NorthContext, NorthHandle};
use opencap_north::publisher::Sink;

const D: &str = "Plant A/PLC1";
const STATE: &str = "oc/plant_a/plc1/alarms/state";
const EVENT: &str = "oc/plant_a/plc1/alarms/event";

#[derive(Default)]
struct Broker {
    messages: Mutex<Vec<(String, Json, bool)>>,
    refuse: AtomicBool,
}

impl Sink for Broker {
    fn is_secure(&self) -> bool {
        false
    }
    fn publish(&self, topic: &str, payload: &[u8], retain: bool) -> Result<(), String> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err("outbox full".into());
        }
        let body = serde_json::from_slice(payload).map_err(|e| e.to_string())?;
        self.messages.lock().unwrap().push((topic.into(), body, retain));
        Ok(())
    }
}

impl Broker {
    fn on(&self, topic: &str) -> Vec<(Json, bool)> {
        self.messages.lock().unwrap().iter().filter(|m| m.0 == topic).map(|m| (m.1.clone(), m.2)).collect()
    }

    fn events(&self) -> Vec<(String, String)> {
        let text = |v: &Json| v.as_str().unwrap().to_string();
        self.on(EVENT).iter().map(|(b, _)| (text(&b["Alarm"]["Id"]), text(&b["Alarm"]["Event"]))).collect()
    }

    /// `(Id, State)` of the newest retained state message.
    fn state(&self) -> Option<Vec<(String, String)>> {
        let (body, retain) = self.on(STATE).pop()?;
        assert!(retain, "the state topic is retained");
        let text = |v: &Json| v.as_str().unwrap().to_string();
        Some(body["Alarms"].as_array().unwrap().iter().map(|a| (text(&a["Id"]), text(&a["State"]))).collect())
    }
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn device() -> Device {
    let tags = vec![Tag::new("LEVEL", "a", DType::Float32), Tag::new("TRIP", "b", DType::Bool)];
    let mut d = Device::new(D, "Plant A", "PLC1", "simulator", "192.0.2.1", 1, tags);
    d.publish = PublishCfg { sub_device_id: Some("SUB_PLC1".into()), env: "test".into(), ..Default::default() };
    d
}

struct Rig {
    dir: PathBuf,
    store: Arc<TagStore>,
    writer: DeviceWriter,
    service: Arc<Service>,
    broker: Arc<Broker>,
}

impl Rig {
    fn new(name: &str, defs: &[AlarmSpec]) -> Rig {
        let dir = std::env::temp_dir().join(format!("opencap-alarm-engine-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(TagStore::new());
        let writer = store.register(&device());
        let cfg = AlarmsNodeCfg::default();
        let service = Service::open(&dir.join("alarms.sqlite"), &cfg).unwrap();
        let channels = [Channel { name: "Plant A".into(), enabled: true, devices: vec![device()] }];
        service.configure(defs, &channels, &cfg, Now::real());
        Rig { dir, store, writer, service, broker: Arc::new(Broker::default()) }
    }

    fn start(&self) -> NorthHandle {
        let publish = Publish {
            sink: self.broker.clone(),
            devices: Arc::new(vec![device()]),
            payload: PayloadCfg::default(),
            topic_prefix: "oc".into(),
        };
        let ctx = NorthContext::new("alarms", self.store.reader(), DeviceStatusReader::new(|_| None));
        plugin::spawn(Box::new(AlarmEngine::new(self.service.clone(), Some(publish))), ctx)
    }

    fn write(&self, tag: &str, v: Value) {
        self.writer.update([(tag, &TagValue::good(v, now_utc()))]);
    }

    fn lose(&self, tag: &str) {
        self.writer.update([(tag, &TagValue::bad(Quality::BadComm, None))]);
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn level() -> AlarmSpec {
    AlarmSpec {
        limits: Some(Limits { hi: Some(LimitSpec::at(80.0)), ..Default::default() }),
        deadband: 1.0,
        ..AlarmSpec::new("level", "Plant A/PLC1/LEVEL", AlarmKind::Limit)
    }
}

fn trip() -> AlarmSpec {
    AlarmSpec::new("trip", "Plant A/PLC1/TRIP", AlarmKind::Digital)
}

#[tokio::test(flavor = "multi_thread")]
async fn readings_become_events_and_retained_state() {
    let rig = Rig::new("basic", &[level()]);
    let task = rig.start();
    until("the first state", || rig.broker.state().is_some()).await;
    assert_eq!(rig.broker.state(), Some(vec![]), "an empty list when nothing stands");

    rig.write("LEVEL", Value::Float(85.25));
    until("the activation", || rig.broker.state() == Some(pairs(&[("level:hi", "active")]))).await;
    assert_eq!(rig.broker.events(), pairs(&[("level:hi", "activated")]));
    let (event, retain) = rig.broker.on(EVENT).pop().unwrap();
    assert!(!retain, "events are not retained");
    assert_eq!(
        (&event["SubDeviceId"], &event["Env"], &event["isSecure"]),
        (&Json::from("SUB_PLC1"), &Json::from("test"), &Json::from(false))
    );
    assert_eq!((&event["Alarm"]["Tag"], &event["Alarm"]["Value"]), (&Json::from("LEVEL"), &Json::from(85.25)));
    assert!(event["DateTime"].is_string() && event["Alarm"]["ActiveSince"].is_string());

    // an acknowledgement through the service reaches the broker without any new reading
    rig.service.ack("level:hi", None, "shift", None, Now::real(), |_| Ok(())).unwrap();
    until("the acknowledgement", || rig.broker.state() == Some(pairs(&[("level:hi", "acknowledged")]))).await;
    assert_eq!(rig.broker.on(STATE).pop().unwrap().0["Alarms"][0]["AckBy"], "shift");

    let states = rig.broker.on(STATE).len();
    rig.write("LEVEL", Value::Float(86.0));
    rig.write("LEVEL", Value::Float(50.0));
    until("the clear", || rig.broker.state() == Some(vec![])).await;
    assert_eq!(
        rig.broker.events(),
        pairs(&[("level:hi", "activated"), ("level:hi", "acknowledged"), ("level:hi", "cleared")])
    );
    assert_eq!(rig.broker.on(STATE).len(), states + 1, "a reading that changes no alarm sends nothing");
    task.stop(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delay_is_finished_by_the_timer_and_bad_quality_raises_when_asked() {
    let defs = [AlarmSpec { on_delay_ms: 300, ..trip() }, AlarmSpec { on_bad_quality: OnBadQuality::Raise, ..level() }];
    let rig = Rig::new("delay", &defs);
    let task = rig.start();
    let t = Instant::now();
    rig.write("TRIP", Value::Bool(true));
    until("the delayed alarm", || !rig.broker.events().is_empty()).await;
    assert!(t.elapsed() >= Duration::from_millis(300), "{:?}", t.elapsed());
    assert_eq!(rig.broker.events(), pairs(&[("trip:state", "activated")]));
    rig.write("LEVEL", Value::Float(10.0));
    rig.lose("LEVEL");
    until("the bad-quality alarm", || rig.broker.events().len() == 2).await;
    assert_eq!(rig.broker.events()[1], ("level:bad".to_string(), "activated".to_string()));
    task.stop(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_lost_while_the_outbox_refuses_and_a_new_task_republishes() {
    let rig = Rig::new("refuse", &[level(), trip()]);
    let task = rig.start();
    until("the first state", || rig.broker.state().is_some()).await;
    rig.broker.refuse.store(true, Ordering::SeqCst);
    rig.write("LEVEL", Value::Float(90.0));
    until("the activation", || rig.service.standing().len() == 1).await;
    assert!(rig.broker.events().is_empty());
    assert_eq!(rig.service.unpublished(10).unwrap().len(), 1, "it waits in the alarm file");
    rig.broker.refuse.store(false, Ordering::SeqCst);
    // the next change flushes (without one, the retry timer does)
    rig.write("TRIP", Value::Bool(true));
    until("both events", || rig.broker.events().len() == 2).await;
    assert_eq!(rig.broker.events(), pairs(&[("level:hi", "activated"), ("trip:state", "activated")]), "in order");
    until("sent", || rig.service.unpublished(10).unwrap().is_empty()).await;
    task.stop(Duration::from_secs(5)).await;

    rig.broker.messages.lock().unwrap().clear();
    let task = rig.start();
    until("the republished state", || rig.broker.state().is_some()).await;
    assert_eq!(rig.broker.state(), Some(pairs(&[("level:hi", "active"), ("trip:state", "active")])));
    assert!(rig.broker.events().is_empty(), "an event that was sent is not sent again");
    task.stop(Duration::from_secs(5)).await;
}
