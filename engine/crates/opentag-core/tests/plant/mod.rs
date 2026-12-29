//! PLCs by address and a driver that writes down when each request to them began and ended.

#![allow(dead_code)] // each test file uses its part

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use opentag_core::config::{Channel, DType, Device, Tag};
use opentag_core::driver::{Block, BlockRef, Driver, DriverError, DriverFactory, Plan, ReadResult};
use opentag_core::registry::{plan_device, DevicePlan};
use opentag_core::store::TagStore;
use opentag_core::value::{mono, now_utc, TagValue, Value};
use opentag_core::worker::{ChannelWorker, WorkerOptions};
#[cfg(feature = "writes")]
use opentag_core::writes::{WriteFrame, WriteOutcome, Writer};

/// One request: what it was, to which device over which address, from when to when.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub what: &'static str,
    pub channel: String,
    pub device: String,
    pub at: String,
    pub began: f64,
    pub ended: f64,
}

#[derive(Default)]
pub struct Site {
    pub requests: Vec<Request>,
    /// Addresses (`host:port`) where nobody listens, and those that take a connection and never answer.
    pub down: HashSet<String>,
    pub mute: HashSet<String>,
    /// Addresses where a connect is never answered.
    pub black_hole: HashSet<String>,
    /// How long a request takes.
    pub takes: Duration,
    /// The serial number of the PLC at an address (`identity`), and the value it answers a read with.
    pub serial: HashMap<String, String>,
    pub value: HashMap<String, i64>,
    /// Connections open now, and the most at once, per device.
    pub open: HashMap<String, usize>,
    pub most_open: HashMap<String, usize>,
}

#[derive(Clone, Default)]
pub struct Plant(Arc<Mutex<Site>>);

impl Plant {
    pub fn site(&self) -> MutexGuard<'_, Site> {
        self.0.lock().unwrap()
    }

    pub fn count(&self, what: &str, device: &str) -> usize {
        self.site().requests.iter().filter(|r| r.what == what && r.device == device).count()
    }

    pub fn factory(&self) -> DriverFactory {
        let plant = self.clone();
        Arc::new(move |d: &Device| {
            Ok(Box::new(Logged { plant: plant.clone(), device: d.clone(), connected: false }) as Box<dyn Driver>)
        })
    }

    pub fn worker(&self, channel: Channel, store: &Arc<TagStore>, opts: WorkerOptions) -> Arc<ChannelWorker> {
        let factory = self.factory();
        let plans: IndexMap<String, Arc<DevicePlan>> =
            channel.devices.iter().map(|d| (d.id.clone(), Arc::new(plan_device(d, &factory)))).collect();
        ChannelWorker::new(&channel, &plans, store.clone(), factory, opts)
    }
}

#[derive(Debug)]
struct OneTag(Vec<String>);

impl Block for OneTag {
    fn tags(&self) -> &[String] {
        &self.0
    }
    fn describe(&self) -> String {
        format!("tag {}", self.0[0])
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct Logged {
    plant: Plant,
    device: Device,
    connected: bool,
}

/// Written down when it ends, also when the caller gives up.
struct Log<'a> {
    plant: &'a Plant,
    request: Request,
}

impl Drop for Log<'_> {
    fn drop(&mut self) {
        self.request.ended = mono();
        self.plant.site().requests.push(self.request.clone());
    }
}

impl Logged {
    fn at(&self) -> String {
        format!("{}:{}", self.device.host, self.device.port)
    }

    fn log(&self, what: &'static str) -> Log<'_> {
        let began = mono();
        let request = Request {
            what,
            channel: self.device.channel.clone(),
            device: self.device.id.clone(),
            at: self.at(),
            began,
            ended: began,
        };
        Log { plant: &self.plant, request }
    }

    async fn answer(&self) -> Result<(), DriverError> {
        let (mute, takes) = {
            let site = self.plant.site();
            (site.mute.contains(&self.at()), site.takes)
        };
        if mute {
            tokio::time::sleep(Duration::from_millis(self.device.timeout_ms as u64)).await;
            return Err(DriverError::Comm("no reply".into()));
        }
        tokio::time::sleep(takes).await;
        Ok(())
    }

    fn opened(&mut self, open: bool) {
        if self.connected == open {
            return;
        }
        self.connected = open;
        let mut site = self.plant.site();
        let n = site.open.entry(self.device.id.clone()).or_default();
        *n = if open { *n + 1 } else { *n - 1 };
        let n = *n;
        let most = site.most_open.entry(self.device.id.clone()).or_default();
        *most = n.max(*most);
    }
}

impl Drop for Logged {
    fn drop(&mut self) {
        self.opened(false);
    }
}

#[async_trait]
impl Driver for Logged {
    fn name(&self) -> &'static str {
        "modbus_tcp"
    }

    fn plan(&self, tags: &[&Tag]) -> Plan {
        let blocks = tags.iter().map(|t| Arc::new(OneTag(vec![t.name.clone()])) as BlockRef).collect();
        Plan { blocks, ..Plan::default() }
    }

    fn connected(&self) -> bool {
        self.connected
    }

    async fn connect(&mut self) -> Result<(), DriverError> {
        {
            let _log = self.log("connect");
            let (down, hole) = {
                let site = self.plant.site();
                (site.down.contains(&self.at()), site.black_hole.contains(&self.at()))
            };
            if hole {
                std::future::pending::<()>().await;
            }
            if down {
                return Err(DriverError::ConnectionLost("Connection refused (os error 111)".into()));
            }
        }
        self.opened(true);
        Ok(())
    }

    async fn close(&mut self) {
        self.opened(false);
    }

    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        let _log = self.log("read");
        if self.plant.site().down.contains(&self.at()) {
            return Err(DriverError::ConnectionLost("reset".into()));
        }
        self.answer().await?;
        let value = self.plant.site().value.get(&self.at()).copied().unwrap_or(1);
        Ok(block.tags().iter().map(|t| (t.clone(), TagValue::good(Value::Int(value), now_utc()))).collect())
    }

    async fn identity(&mut self) -> serde_json::Map<String, serde_json::Value> {
        let _log = self.log("identity");
        let serial = self.plant.site().serial.get(&self.at()).cloned();
        serial.map(|s| ("serial".to_string(), s.into())).into_iter().collect()
    }

    #[cfg(feature = "writes")]
    fn as_writer(&mut self) -> Option<&mut dyn Writer> {
        Some(self)
    }
}

#[cfg(feature = "writes")]
#[async_trait]
impl Writer for Logged {
    fn refusal(&self, _: &Tag) -> Option<String> {
        None
    }

    async fn write(&mut self, _: &WriteFrame) -> WriteOutcome {
        let _log = self.log("write");
        WriteOutcome::Written { wire: "ok".into() }
    }
}

/// A device that is read every 20 ms and has `tags` tags, each a request of its own.
pub fn device(id: &str, host: &str, tags: usize) -> Device {
    let (channel, name) = id.split_once('/').unwrap();
    let tags = (0..tags).map(|i| Tag::new(&format!("T{i}"), &format!("40000{}", i + 1), DType::Int32)).collect();
    let mut d = Device::new(id, channel, name, "modbus_tcp", host, 502, tags);
    (d.scan_ms, d.min_scan_ms, d.timeout_ms, d.retries, d.demote_after, d.demote_for_ms) = (20, 1, 100, 0, 3, 60_000);
    d
}

pub fn opts() -> WorkerOptions {
    WorkerOptions {
        start_jitter: 0.0,
        backoff_base_s: 0.02,
        backoff_max_s: 0.05,
        stats_interval_s: 0.0,
        ..Default::default()
    }
}
