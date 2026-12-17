//! A Sparkplug edge node against the testkit's fake MQTT broker: the node runs for real (its own task, its own
//! outbox file), the broker records what arrives, and the tests read the wire.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opencap_core::config::{DType, Device, PollerConfig, Tag};
use opencap_core::store::{DeviceWriter, TagStore};
use opencap_core::value::{now_utc, TagValue, Value};
use opencap_north::plugin::{self, DeviceStatusReader, NorthContext, NorthHandle, Outbox};
use opencap_north::saf::StoreAndForward;
use opencap_north_sparkplug::message::{decode_payload, encode_payload};
use opencap_north_sparkplug::node::{NodeConfig, SparkplugNode};
use opencap_north_sparkplug::proto::payload::metric::Value as MV;
use opencap_north_sparkplug::topic::{MessageType, Topic};
use opencap_north_sparkplug::{Metric, Payload};
use opencap_testkit::mqtt::FakeBroker;

pub const GROUP: &str = "G";
pub const EDGE: &str = "E";
pub const DEVICE: &str = "P.D";
pub const HOST: &str = "H";

pub fn device() -> Device {
    let tags = vec![Tag::new("N", "a", DType::Int32), Tag::new("M", "b", DType::Int32)];
    Device::new("P/D", "P", "D", "simulator", "192.0.2.1", 1, tags)
}

/// One message the broker received, decoded.
#[derive(Debug, Clone)]
pub struct Msg {
    pub index: usize,
    pub connection: usize,
    pub kind: MessageType,
    pub seq: Option<u64>,
    pub payload: Payload,
}

impl Msg {
    /// The `value` of the first metric as an integer (what [`Rig::prefill`] puts in a history row).
    pub fn id(&self) -> Option<i64> {
        self.payload.metrics.first().and_then(|m| match m.value {
            Some(MV::IntValue(v)) => Some(i64::from(v)),
            _ => None,
        })
    }
    pub fn historical(&self) -> bool {
        self.payload.metrics.iter().any(|m| m.is_historical == Some(true))
    }
}

pub struct Rig {
    pub dir: PathBuf,
    pub broker: FakeBroker,
    pub store: Arc<TagStore>,
    pub writer: DeviceWriter,
    pub outbox: Outbox,
    pub cfg: NodeConfig,
    pub handle: Option<NodeHandle>,
}

pub type NodeHandle = NorthHandle;

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Rig {
    pub async fn new(name: &str) -> Rig {
        Self::with(name, |_| {}).await
    }

    /// `edit` changes the poller config (the Sparkplug and MQTT sections) before the node config is built.
    pub async fn with(name: &str, edit: impl FnOnce(&mut PollerConfig)) -> Rig {
        let dir = std::env::temp_dir().join(format!("opencap-sparkplug-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let broker = FakeBroker::start().await;
        let mut poller = PollerConfig::default();
        poller.mqtt.host = "127.0.0.1".into();
        poller.mqtt.port = i64::from(broker.port());
        poller.mqtt.keepalive_s = 30;
        poller.sparkplug.enabled = true;
        poller.sparkplug.group_id = GROUP.into();
        poller.sparkplug.edge_node_id = Some(EDGE.into());
        edit(&mut poller);
        let mut cfg = NodeConfig::build(&poller, &[device()], "test").unwrap();
        cfg.reconnect_min = Duration::from_millis(50);
        cfg.reconnect_max = Duration::from_millis(200);
        cfg.host_retry = Duration::from_millis(100);
        let store = Arc::new(TagStore::new());
        let writer = store.register(&device());
        writer.update([
            ("N", &TagValue::good(Value::Int(1), now_utc())),
            ("M", &TagValue::good(Value::Int(2), now_utc())),
        ]);
        let outbox = Arc::new(Mutex::new(StoreAndForward::open(dir.join("outbox.sqlite"), 1 << 30).unwrap()));
        Rig { dir, broker, store, writer, outbox, cfg, handle: None }
    }

    pub fn start(&mut self) {
        let node = SparkplugNode::new(self.cfg.clone());
        let ctx = NorthContext::new("sparkplug", self.store.reader(), DeviceStatusReader::new(|_| None))
            .with_outbox(self.outbox.clone());
        self.handle = Some(plugin::spawn(Box::new(node), ctx));
    }

    pub async fn stop(&mut self) -> Duration {
        let t = Instant::now();
        if let Some(h) = self.handle.take() {
            h.stop(Duration::from_secs(10)).await;
        }
        t.elapsed()
    }

    pub fn ddata_topic(&self) -> String {
        Topic::device(GROUP, MessageType::DData, EDGE, DEVICE).unwrap().to_string()
    }

    /// `n` history rows as a node that was offline writes them: DDATA of the first tag, `is_historical`, value
    /// `first`, `first + 1`, ..., no seq.
    pub fn prefill(&self, first: i64, n: usize) {
        let alias = self.cfg.devices[0].metrics[0].meta.alias;
        let topic = self.ddata_topic();
        let mut ob = self.outbox.lock().unwrap();
        for i in 0..n {
            let m = Metric {
                alias: Some(alias),
                timestamp: Some(1_000 + i as u64),
                datatype: Some(opencap_north_sparkplug::DataType::Int32 as u32),
                value: Some(MV::IntValue((first + i as i64) as u32)),
                is_historical: Some(true),
                ..Default::default()
            };
            let p = Payload { timestamp: Some(1_000 + i as u64), metrics: vec![m], seq: None, uuid: None, body: None };
            ob.put(&topic, &encode_payload(&p), 0, false).unwrap();
        }
    }

    pub fn outbox_count(&self) -> usize {
        self.outbox.lock().unwrap().count() as usize
    }

    /// Every message the broker received, decoded (the Will and other non-Sparkplug payloads are skipped).
    pub fn wire(&self) -> Vec<Msg> {
        self.broker
            .received()
            .into_iter()
            .filter_map(|r| {
                let Ok(Topic::Device { kind, .. } | Topic::Node { kind, .. }) = Topic::parse(&r.topic) else {
                    return None;
                };
                let payload = decode_payload(&r.payload).ok()?;
                Some(Msg { index: r.index, connection: r.connection, kind, seq: payload.seq, payload })
            })
            .collect()
    }

    pub fn ncmd_rebirth(&self) -> bool {
        let alias = self.cfg.aliases.rebirth;
        let m = Metric {
            alias: Some(alias),
            datatype: Some(opencap_north_sparkplug::DataType::Boolean as u32),
            value: Some(MV::BooleanValue(true)),
            ..Default::default()
        };
        let p = Payload { timestamp: Some(1), metrics: vec![m], seq: None, uuid: None, body: None };
        let topic = Topic::node(GROUP, MessageType::NCmd, EDGE).unwrap().to_string();
        self.broker.push(&topic, &encode_payload(&p))
    }

    pub fn state(&self, online: bool) -> bool {
        let topic = Topic::state(HOST).unwrap().to_string();
        let body = format!(r#"{{"online":{online},"timestamp":{}}}"#, now_utc().timestamp_millis());
        self.broker.push(&topic, body.as_bytes())
    }
}

pub async fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
