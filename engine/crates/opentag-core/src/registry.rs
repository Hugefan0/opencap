//! Registry: devices and their block plans. Plans are built at startup and on reload;
//! building a plan never touches the network.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;

use crate::config::{Channel, Device, ScanMode};
use crate::driver::{DriverFactory, Plan};

#[derive(Debug, Clone)]
pub struct RateGroupPlan {
    pub rate_ms: i64,
    pub tag_count: usize,
    pub plan: Plan,
}

impl RateGroupPlan {
    /// Tags of this group in blocks the driver subscribes to.
    pub fn subscribed_tags(&self) -> usize {
        self.plan.blocks.iter().filter(|b| b.subscribed()).map(|b| b.tags().len()).sum()
    }

    fn polled_blocks(&self) -> usize {
        self.plan.blocks.iter().filter(|b| !b.subscribed()).count()
    }
}

#[derive(Debug, Clone)]
pub struct DevicePlan {
    /// The device as it was planned. One allocation, shared with the registry and the runner that polls it.
    pub device: Arc<Device>,
    pub groups: Vec<RateGroupPlan>,
    /// Set when no plan could be built (e.g. driver not implemented).
    pub error: Option<String>,
    /// The driver delivers values between scans without a subscribed block (`Driver::pushes`).
    pub pushes: bool,
    /// The time the driver wants for a connect (`Driver::connect_timeout`), as it was planned.
    pub connect_timeout: Option<Duration>,
}

impl DevicePlan {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }

    pub fn enabled_tags(&self) -> usize {
        self.groups.iter().map(|g| g.tag_count).sum()
    }

    pub fn blocks(&self) -> usize {
        self.groups.iter().map(|g| g.plan.blocks.len()).sum()
    }

    /// Round trips for one pass over every rate group.
    pub fn wire_requests(&self) -> usize {
        self.groups.iter().map(|g| g.plan.wire_requests()).sum()
    }

    /// Tags the driver will deliver by subscription instead of polled reads (`Block::subscribed`). What the
    /// device accepts is only known once it is connected: a tag it refuses is polled.
    pub fn subscribed_tags(&self) -> usize {
        self.groups.iter().map(|g| g.subscribed_tags()).sum()
    }

    /// True when the worker gives this device's driver a push sink.
    pub fn uses_push(&self) -> bool {
        self.pushes || self.groups.iter().any(|g| g.plan.blocks.iter().any(|b| b.subscribed()))
    }

    pub fn invalid(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for g in &self.groups {
            out.extend(g.plan.invalid.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        out
    }

    /// Requests of the poll loop in one pass: it asks for a block at a time, and a block may be several round trips.
    pub fn polled_blocks(&self) -> usize {
        self.groups.iter().map(|g| g.polled_blocks()).sum()
    }

    /// [`polled_blocks`](Self::polled_blocks), per millisecond.
    pub fn blocks_per_ms(&self) -> f64 {
        self.groups.iter().map(|g| g.polled_blocks() as f64 / g.rate_ms as f64).sum()
    }

    /// The round trips of one pass, and the pause before each request (`inter_request_delay_ms`).
    pub fn est_cycle_ms(&self, rtt_ms: f64) -> f64 {
        self.wire_requests() as f64 * rtt_ms + self.polled_blocks() as f64 * self.device.inter_request_delay_ms as f64
    }

    /// Fraction of wall time the channel spends on this device: on the wire and in its pauses.
    /// Nothing for a device read on demand; for one that follows its clients, what it costs while nobody watches it.
    pub fn est_load(&self, rtt_ms: f64) -> f64 {
        if self.device.scan_mode == ScanMode::Demand {
            return 0.0;
        }
        self.groups.iter().map(|g| g.plan.wire_requests() as f64 * rtt_ms / g.rate_ms as f64).sum::<f64>()
            + self.blocks_per_ms() * self.device.inter_request_delay_ms as f64
    }

    /// [`est_load`](Self::est_load) when a client asks for every tag that follows the clients as fast as `min_scan_ms` allows;
    /// `None` for a device without such a tag.
    pub fn client_load(&self, rtt_ms: f64) -> Option<f64> {
        if self.device.client_tags() == 0 {
            return None;
        }
        let follows: HashSet<&str> =
            self.device.tags.iter().filter(|t| self.device.follows_clients(t)).map(|t| t.name.as_str()).collect();
        let blocks = self.groups.iter().flat_map(|g| g.plan.blocks.iter().map(move |b| (g.rate_ms, b)));
        Some(
            blocks
                .map(|(rate_ms, b)| {
                    let follows = !b.subscribed() && b.tags().iter().any(|t| follows.contains(t.as_str()));
                    let rate_ms = if follows { crate::worker::client_floor_ms(&self.device) } else { rate_ms };
                    let pause = if b.subscribed() { 0 } else { self.device.inter_request_delay_ms };
                    (b.wire_requests() as f64 * rtt_ms + pause as f64) / rate_ms as f64
                })
                .sum(),
        )
    }
}

pub fn plan_device(device: &Device, factory: &DriverFactory) -> DevicePlan {
    plan_device_shared(Arc::new(device.clone()), factory)
}

/// [`plan_device`] for a device that is already shared: the plan keeps this allocation instead of a copy.
pub fn plan_device_shared(device: Arc<Device>, factory: &DriverFactory) -> DevicePlan {
    let mut result =
        DevicePlan { device: device.clone(), groups: Vec::new(), error: None, pushes: false, connect_timeout: None };
    let driver = match factory(&device) {
        Ok(d) => d,
        Err(e) => {
            result.error = Some(e);
            return result;
        }
    };
    result.pushes = driver.pushes();
    result.connect_timeout = driver.connect_timeout();
    for (rate_ms, tags) in device.rate_groups() {
        let plan = driver.plan(&tags);
        result.groups.push(RateGroupPlan { rate_ms, tag_count: tags.len(), plan });
    }
    result
}

#[derive(Debug, Clone)]
pub struct Registry {
    /// Key = device id, in config order.
    pub plans: IndexMap<String, Arc<DevicePlan>>,
}

impl Registry {
    /// Plan every device of `channels`. Each device is copied once, into the `Arc` its plan holds.
    pub fn build<'a>(channels: impl IntoIterator<Item = &'a Channel>, factory: &DriverFactory) -> Self {
        let mut plans = IndexMap::new();
        for channel in channels {
            for device in &channel.devices {
                plans.insert(device.id.clone(), Arc::new(plan_device(device, factory)));
            }
        }
        Self { plans }
    }

    pub fn device(&self, device_id: &str) -> Option<&Device> {
        self.plans.get(device_id).map(|p| &*p.device)
    }
}

/// The block plan of one device: the answer of `GET /api/v1/devices/{id}/plan`, and each device in the answer of
/// `GET /api/v1/project/validate`. `rtt_ms` is `check.est_rtt_ms` of the node.
pub fn device_plan_json(dp: &DevicePlan, rtt_ms: f64) -> serde_json::Value {
    use serde_json::{json, Map, Value};
    let dev = &dp.device;
    let mut out = Map::new();
    out.insert("id".into(), json!(dev.id));
    out.insert("name".into(), json!(dev.name));
    out.insert("driver".into(), json!(dev.driver));
    out.insert("enabled".into(), json!(dev.enabled));
    out.insert("tags".into(), json!(dev.tags.len()));
    out.insert("plan_error".into(), json!(dp.error));
    if !dp.ok() {
        return Value::Object(out);
    }
    let round = |v: f64, digits: i32| {
        let k = 10f64.powi(digits);
        (v * k).round() / k
    };
    let invalid = dp.invalid();
    out.insert("enabled_tags".into(), json!(dp.enabled_tags()));
    out.insert("bad_config".into(), json!(invalid.len()));
    out.insert("rates_ms".into(), json!(dp.groups.iter().map(|g| g.rate_ms).collect::<Vec<_>>()));
    out.insert(
        "groups".into(),
        Value::Array(
            dp.groups
                .iter()
                .map(|g| {
                    json!({"rate_ms": g.rate_ms, "tags": g.tag_count, "blocks": g.plan.blocks.len(),
                           "wire_requests": g.plan.wire_requests(), "subscribed_tags": g.subscribed_tags()})
                })
                .collect(),
        ),
    );
    out.insert("blocks".into(), json!(dp.blocks()));
    out.insert("wire_requests".into(), json!(dp.wire_requests()));
    // tags the driver subscribes to instead of polling them (D-460); 0 for a device that is only polled
    out.insert("subscribed_tags".into(), json!(dp.subscribed_tags()));
    // tags that are arrays (D-471), by the `array` field or the address; 0 for a device of single values
    out.insert("array_tags".into(), json!(crate::config::arrays::device_arrays(&dev.driver, &dev.tags).0));
    out.insert("est_cycle_ms".into(), json!(round(dp.est_cycle_ms(rtt_ms), 1)));
    out.insert("load".into(), json!(round(dp.est_load(rtt_ms), 4)));
    if !dev.scan_mode.is_periodic() {
        out.insert("scan_mode".into(), json!(dev.scan_mode.as_str()));
    }
    if let Some(load) = dp.client_load(rtt_ms) {
        out.insert("client_tags".into(), json!(dev.client_tags()));
        out.insert("client_load".into(), json!(round(load, 4)));
    }
    out.insert(
        "block_plan".into(),
        Value::Array(
            dp.groups
                .iter()
                .flat_map(|g| {
                    g.plan.blocks.iter().map(move |b| {
                        json!({"rate_ms": g.rate_ms, "describe": b.describe(), "tags": b.tags(),
                               "wire_requests": b.wire_requests(),
                               "delivery": if b.subscribed() { "subscribed" } else { "polled" }})
                    })
                })
                .collect(),
        ),
    );
    out.insert("invalid".into(), json!(invalid));
    Value::Object(out)
}
