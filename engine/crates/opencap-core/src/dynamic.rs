//! Dynamic tags, the engine side (TAG-13, D-650, #118).
//!
//! An OPC UA client that reads or monitors `ns=2;s=Channel.Device.<address>[@type]`, a NodeId that is not in the address
//! space, gets a value: the OPC UA server asks this registry to **acquire** the address on that device, the device's
//! channel worker plans it in blocks of its own and polls it with the device's scan rate, and the values go to a store slot
//! of their own ([`slot_name`]), never to the device's slot. Everything here is memory only: nothing reaches the project, and
//! the registry is empty again after a restart.
//!
//! What this module decides, and the OPC UA server only asks:
//!
//! - **The spelling** ([`split_spec`], [`type_of`], [`default_dtype`]): the text after `Channel.Device.` is an address and an
//!   optional `@type` (an opencap dtype or a KEPServerEX type name). The address is handed to the driver's planner unchanged.
//! - **Whether the address is readable** ([`DynamicTags::acquire`]): the driver's own `plan()` is the validator (pure, it never
//!   touches the network). A refusal is remembered for a minute.
//! - **How many** (`dynamic_tags.max` per device) and **how long** (`idle_s` since a client last used it, with no monitored
//!   item left): [`DynamicTags::sweep`] names the tags to drop, and the OPC UA server deletes their nodes and then
//!   [`release`](DynamicTags::release)s them.
//!
//! The worker (`worker.rs`) watches one `Notify` per device and the version of its wanted set; the set it plans is
//! [`DynamicTags::snapshot`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use tokio::sync::Notify;

use crate::config::arrays::tag_dims;
use crate::config::{DType, Device, DynamicTagsCfg, Tag};
use crate::driver::{Driver, DriverFactory};

/// The store slot of a device's dynamic tags. A device id is `channel/device` and a channel can never be named `_System`
/// (reserved), so this is never the id of a device.
pub const SLOT_PREFIX: &str = "_System/dynamic:";

/// The store slot that holds the dynamic tags of the device `device_id`.
pub fn slot_name(device_id: &str) -> String {
    format!("{SLOT_PREFIX}{device_id}")
}

/// The longest `<address>[@type]` text accepted.
pub const MAX_SPEC_LEN: usize = 256;
/// How long the planner's refusal of an address is remembered (a client that keeps asking costs nothing).
pub const NEGATIVE_TTL: Duration = Duration::from_secs(60);
/// The refusals remembered per device.
pub const NEGATIVE_MAX: usize = 256;

/// The `@type` names: opencap dtypes (`int16`, ...) and KEPServerEX data types, case-insensitive. KEPServerEX's own list
/// and case rules for the suffix are not verified (D-652).
pub const KEP_TYPE_NAMES: [(&str, DType); 15] = [
    ("Boolean", DType::Bool),
    ("Char", DType::Int8),
    ("Byte", DType::Uint8),
    ("Short", DType::Int16),
    ("Word", DType::Uint16),
    ("Long", DType::Int32),
    ("DWord", DType::Uint32),
    ("LLong", DType::Int64),
    ("QWord", DType::Uint64),
    ("Float", DType::Float32),
    ("Double", DType::Float64),
    ("String", DType::String),
    ("BCD", DType::Bcd16),
    ("LBCD", DType::Bcd32),
    ("Date", DType::Date),
];

/// The dtype a `@type` suffix names: an opencap dtype or a KEPServerEX type name, in any case. `None`: not a type.
pub fn type_of(name: &str) -> Option<DType> {
    let name = name.trim();
    DType::ALL
        .into_iter()
        .find(|d| d.as_str().eq_ignore_ascii_case(name))
        .or_else(|| KEP_TYPE_NAMES.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, d)| *d))
}

/// Why a text is not a dynamic tag spelling. The OPC UA server answers `BadNodeIdUnknown` for both, as for any NodeId it
/// does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecError {
    /// Empty, too long, or with a control character.
    Malformed(String),
    /// The first segment starts with `_`: the namespace of `_System` and `_Statistics`, never a dynamic address.
    Reserved,
}

/// `<address>[@type]`: what follows `Channel.Device.` in the NodeId.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// The address as written, for the driver's planner.
    pub address: String,
    /// The type of the `@type` suffix, `None` without one.
    pub dtype: Option<DType>,
}

/// Split the text after `Channel.Device.` into the address and the type. The text after the **last** `@` is a type only
/// when it is a known type name; otherwise it is part of the address (an OPC UA client address can contain `@`).
pub fn split_spec(rest: &str) -> Result<Spec, SpecError> {
    if rest.is_empty() || rest.chars().count() > MAX_SPEC_LEN {
        return Err(SpecError::Malformed(format!("the address is empty or longer than {MAX_SPEC_LEN} characters")));
    }
    if rest.chars().any(char::is_control) {
        return Err(SpecError::Malformed("the address has a control character".into()));
    }
    if rest.split('.').next().is_some_and(|first| first.starts_with('_')) {
        return Err(SpecError::Reserved);
    }
    let (address, dtype) = match rest.rsplit_once('@') {
        Some((head, tail)) => match type_of(tail) {
            Some(d) => (head, Some(d)),
            None => (rest, None),
        },
        None => (rest, None),
    };
    if address.trim().is_empty() {
        return Err(SpecError::Malformed("the address is empty".into()));
    }
    Ok(Spec { address: address.to_string(), dtype })
}

/// The type a dynamic tag takes when the NodeId has no `@type`, for the drivers whose address says it. `None`: the client
/// has to add `@type` (an S7 or Logix address does not say whether `DB1.DBD0` is a float or a double word).
pub fn default_dtype(driver: &str, address: &str) -> Option<DType> {
    match driver {
        // the area digit: 0 coil and 1 discrete input are bits, 3 input and 4 holding registers are words; `.n` is a bit of
        // a register and `.nnnH`/`.nnnL` a string (Modbus address grammar, `drivers/modbus_tcp/src/address.rs`)
        "modbus_tcp" | "modbus_rtu" => {
            let text = address.trim();
            let digits_end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
            let area = text.as_bytes().first().copied()?;
            if !(5..=6).contains(&digits_end) {
                return None;
            }
            match area {
                b'0' | b'1' => Some(DType::Bool),
                b'3' | b'4' => {
                    let suffix = text[digits_end..].strip_prefix('.');
                    match suffix {
                        Some(s) if s.ends_with(['H', 'L', 'h', 'l']) => Some(DType::String),
                        Some(_) => Some(DType::Bool),
                        None => Some(DType::Uint16),
                    }
                }
                _ => None,
            }
        }
        // the simulator reads numbers: a float64 holds every one of them
        "simulator" => Some(DType::Float64),
        _ => None,
    }
}

/// The engine key of a dynamic tag: its name in the store slot. Two spellings of one address and type are one key.
pub fn key_of(address: &str, dtype: DType) -> String {
    format!("{address}@{}", dtype.as_str())
}

/// Why `acquire` gave nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The device has no dynamic tags (unknown, disabled, or the feature is off): as if the NodeId did not exist.
    Off,
    /// The driver's planner refused the address, or it has no default type (the text says what to do).
    Invalid(String),
    /// The device holds `max` dynamic tags already.
    Cap { max: usize },
}

impl Refusal {
    /// The word of the `opcua_dynamic_refused_total{reason}` label and of the log line.
    pub fn reason(&self) -> &'static str {
        match self {
            Refusal::Off => "off",
            Refusal::Invalid(_) => "invalid",
            Refusal::Cap { .. } => "cap",
        }
    }
}

/// What a client holds after a successful [`DynamicTags::acquire`].
#[derive(Debug, Clone, PartialEq)]
pub struct Acquired {
    pub device_id: String,
    /// The key in the store slot [`slot_name`].
    pub key: String,
    pub address: String,
    pub dtype: DType,
    /// `[n]` or `[rows, cols]` for an array address (`40010[4]`).
    pub dims: Option<Vec<u32>>,
    /// This call made the tag; it was there already when `false`.
    pub created: bool,
}

/// One wanted tag, as the worker plans it.
#[derive(Debug, Clone, PartialEq)]
pub struct DynSpec {
    pub key: String,
    pub address: String,
    pub dtype: DType,
}

impl DynSpec {
    /// The tag the planner and the reader see: named by its key, with the dtype and the device's rate.
    pub fn tag(&self) -> Tag {
        Tag::new(&self.key, &self.address, self.dtype)
    }
}

/// A line of `GET /api/v1/devices/{id}/dynamic-tags` before the value is added.
#[derive(Debug, Clone, PartialEq)]
pub struct DynInfo {
    pub key: String,
    pub address: String,
    pub dtype: DType,
    pub dims: Option<Vec<u32>>,
    pub created: DateTime<Utc>,
    pub last_used: DateTime<Utc>,
    /// Monitored items that hold the tag now.
    pub items: usize,
}

struct Entry {
    address: String,
    dtype: DType,
    dims: Option<Vec<u32>>,
    created: DateTime<Utc>,
    last_used: DateTime<Utc>,
    used: Instant,
    items: usize,
}

struct DevState {
    device: Arc<Device>,
    cfg: DynamicTagsCfg,
    wanted: IndexMap<String, Entry>,
    /// key -> (when refused, why): planner refusals, up to [`NEGATIVE_MAX`]
    negative: HashMap<String, (Instant, String)>,
    /// A driver of the device kept for `plan()` (never connected).
    planner: Option<Box<dyn Driver>>,
    /// Bumped by every change of the wanted set; the worker plans again when it moved.
    version: u64,
    changed: Arc<Notify>,
}

#[derive(Default)]
struct Inner {
    devices: HashMap<String, DevState>,
}

/// The dynamic tags of one node: per device the setting, the wanted set and what the worker wakes on.
pub struct DynamicTags {
    factory: DriverFactory,
    inner: Mutex<Inner>,
    /// Refusals, by reason, since the registry was made (`opcua_dynamic_refused_total` reads the OPC UA server's own).
    refused: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl DevState {
    fn new(device: Arc<Device>, cfg: DynamicTagsCfg) -> Self {
        Self {
            device,
            cfg,
            wanted: IndexMap::new(),
            negative: HashMap::new(),
            planner: None,
            version: 1,
            changed: Arc::new(Notify::new()),
        }
    }

    fn bump(&mut self) {
        self.version += 1;
        self.changed.notify_one();
    }

    /// The planner's verdict on one tag: its shape, or why not. Pure, no I/O.
    fn validate(&mut self, factory: &DriverFactory, tag: &Tag) -> Result<Option<Vec<u32>>, String> {
        let dims = tag_dims(&self.device.driver, tag)?;
        if self.planner.is_none() {
            self.planner = Some(factory(&self.device).map_err(|e| format!("the driver cannot be built: {e}"))?);
        }
        let plan = self.planner.as_ref().expect("planner just made").plan(&[tag]);
        if let Some(why) = plan.invalid.values().next() {
            return Err(why.clone());
        }
        if plan.blocks.is_empty() {
            return Err("the driver plans no read for this address".into());
        }
        Ok(dims)
    }

    fn remember_refusal(&mut self, key: String, why: String, now: Instant) {
        if self.negative.len() >= NEGATIVE_MAX {
            self.negative.retain(|_, (at, _)| now.duration_since(*at) < NEGATIVE_TTL);
        }
        if self.negative.len() < NEGATIVE_MAX {
            self.negative.insert(key, (now, why));
        }
    }
}

impl DynamicTags {
    pub fn new(factory: DriverFactory) -> Arc<Self> {
        Arc::new(Self { factory, inner: Mutex::new(Inner::default()), refused: AtomicU64::new(0) })
    }

    /// The devices that have dynamic tags, from the project that is running now (called at every apply of the channels,
    /// before the workers start). A device that is gone or has the feature off loses its tags; one whose definition changed
    /// keeps the tags the driver still plans; one whose `max` was lowered keeps the most recently used.
    pub fn configure<I: IntoIterator<Item = Arc<Device>>>(&self, devices: I) {
        let mut g = lock(&self.inner);
        let mut keep: Vec<String> = Vec::new();
        for device in devices {
            let Some(cfg) = device.dynamic_tags.clone().filter(|c| c.enabled) else { continue };
            keep.push(device.id.clone());
            match g.devices.get_mut(&device.id) {
                None => {
                    g.devices.insert(device.id.clone(), DevState::new(device, cfg));
                }
                Some(st) => {
                    let mut changed = false;
                    if *st.device != *device {
                        // the device is not the one the tags were planned for: ask the driver again
                        st.device = device;
                        st.planner = None;
                        st.negative.clear();
                        let keys: Vec<String> = st.wanted.keys().cloned().collect();
                        for key in keys {
                            let tag = {
                                let e = &st.wanted[&key];
                                Tag::new(&key, &e.address, e.dtype)
                            };
                            match st.validate(&self.factory, &tag) {
                                Ok(dims) => st.wanted[&key].dims = dims,
                                Err(_) => {
                                    st.wanted.shift_remove(&key);
                                }
                            }
                        }
                        changed = true;
                    }
                    st.cfg = cfg;
                    let max = usize::try_from(st.cfg.max).unwrap_or(usize::MAX);
                    if st.wanted.len() > max {
                        // drop the longest unused first
                        let mut order: Vec<(Instant, String)> =
                            st.wanted.iter().map(|(k, e)| (e.used, k.clone())).collect();
                        order.sort();
                        for (_, key) in order.into_iter().take(st.wanted.len() - max) {
                            st.wanted.shift_remove(&key);
                        }
                        changed = true;
                    }
                    if changed {
                        st.bump();
                    }
                }
            }
        }
        g.devices.retain(|id, _| keep.contains(id));
    }

    /// Forget every dynamic tag (the OPC UA server that held them started or stopped): the workers stop reading them.
    pub fn clear(&self) {
        let mut g = lock(&self.inner);
        for st in g.devices.values_mut() {
            if !st.wanted.is_empty() || !st.negative.is_empty() {
                st.wanted.clear();
                st.negative.clear();
                st.bump();
            }
        }
    }

    /// The settings of a device that has the feature on.
    pub fn config_of(&self, device_id: &str) -> Option<DynamicTagsCfg> {
        lock(&self.inner).devices.get(device_id).map(|d| d.cfg.clone())
    }

    /// Does the device have dynamic tags on?
    pub fn is_enabled(&self, device_id: &str) -> bool {
        lock(&self.inner).devices.contains_key(device_id)
    }

    /// What a worker needs to follow the set of a device: the notifier and the rate its tags are read at. `None` when the
    /// device has none.
    pub fn follow(&self, device_id: &str) -> Option<Arc<Notify>> {
        lock(&self.inner).devices.get(device_id).map(|d| d.changed.clone())
    }

    /// The version of a device's wanted set (0 for a device that has no dynamic tags).
    pub fn version(&self, device_id: &str) -> u64 {
        lock(&self.inner).devices.get(device_id).map_or(0, |d| d.version)
    }

    /// The wanted set and its version.
    pub fn snapshot(&self, device_id: &str) -> (u64, Vec<DynSpec>) {
        let g = lock(&self.inner);
        match g.devices.get(device_id) {
            None => (0, Vec::new()),
            Some(d) => (
                d.version,
                d.wanted
                    .iter()
                    .map(|(k, e)| DynSpec { key: k.clone(), address: e.address.clone(), dtype: e.dtype })
                    .collect(),
            ),
        }
    }

    /// Hold an address of a device: the key of an existing tag, or a new one after the planner accepted it. `dtype` `None`
    /// takes the driver's default type, or refuses when it has none.
    pub fn acquire(&self, device_id: &str, address: &str, dtype: Option<DType>) -> Result<Acquired, Refusal> {
        let mut g = lock(&self.inner);
        let st = g.devices.get_mut(device_id).ok_or(Refusal::Off)?;
        let now = Instant::now();
        let Some(dtype) = dtype.or_else(|| default_dtype(&st.device.driver, address)) else {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return Err(Refusal::Invalid(format!(
                "the {} driver has no default type for {address:?}: add @Type to the NodeId (for example @Word)",
                st.device.driver
            )));
        };
        let key = key_of(address, dtype);
        let wall = Utc::now();
        if let Some(e) = st.wanted.get_mut(&key) {
            e.used = now;
            e.last_used = wall;
            return Ok(Acquired {
                device_id: device_id.into(),
                key,
                address: address.into(),
                dtype,
                dims: e.dims.clone(),
                created: false,
            });
        }
        if let Some((at, why)) = st.negative.get(&key) {
            if now.duration_since(*at) < NEGATIVE_TTL {
                self.refused.fetch_add(1, Ordering::Relaxed);
                return Err(Refusal::Invalid(why.clone()));
            }
            st.negative.remove(&key);
        }
        let max = usize::try_from(st.cfg.max).unwrap_or(usize::MAX);
        if st.wanted.len() >= max {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return Err(Refusal::Cap { max });
        }
        let tag = Tag::new(&key, address, dtype);
        let dims = match st.validate(&self.factory, &tag) {
            Ok(dims) => dims,
            Err(why) => {
                st.remember_refusal(key, why.clone(), now);
                self.refused.fetch_add(1, Ordering::Relaxed);
                return Err(Refusal::Invalid(why));
            }
        };
        st.wanted.insert(
            key.clone(),
            Entry {
                address: address.into(),
                dtype,
                dims: dims.clone(),
                created: wall,
                last_used: wall,
                used: now,
                items: 0,
            },
        );
        st.bump();
        Ok(Acquired { device_id: device_id.into(), key, address: address.into(), dtype, dims, created: true })
    }

    /// A client used the tag now (it was read): the idle time starts over.
    pub fn touch(&self, device_id: &str, key: &str) {
        if let Some(e) = lock(&self.inner).devices.get_mut(device_id).and_then(|d| d.wanted.get_mut(key)) {
            e.used = Instant::now();
            e.last_used = Utc::now();
        }
    }

    /// Monitored items that hold the tag changed by `delta` (a session that closes deletes its items).
    pub fn add_items(&self, device_id: &str, key: &str, delta: isize) {
        if let Some(e) = lock(&self.inner).devices.get_mut(device_id).and_then(|d| d.wanted.get_mut(key)) {
            e.items = e.items.saturating_add_signed(delta);
            e.used = Instant::now();
            e.last_used = Utc::now();
        }
    }

    /// The tags nobody holds: no monitored item, and no use for longer than the device's `idle_s`. The caller deletes their
    /// nodes and then [`release`](Self::release)s them.
    pub fn sweep(&self, now: Instant) -> Vec<(String, String)> {
        let g = lock(&self.inner);
        let mut out = Vec::new();
        for (id, st) in &g.devices {
            let idle = Duration::from_secs(u64::try_from(st.cfg.idle_s).unwrap_or(60));
            out.extend(
                st.wanted
                    .iter()
                    .filter(|(_, e)| e.items == 0 && now.saturating_duration_since(e.used) >= idle)
                    .map(|(k, _)| (id.clone(), k.clone())),
            );
        }
        out
    }

    /// Drop a tag: the worker stops reading it. Whether it was there.
    pub fn release(&self, device_id: &str, key: &str) -> bool {
        let mut g = lock(&self.inner);
        let Some(st) = g.devices.get_mut(device_id) else { return false };
        let removed = st.wanted.shift_remove(key).is_some();
        if removed {
            st.bump();
        }
        removed
    }

    /// The tags of a device, oldest first; `None` when the device has the feature off.
    pub fn list(&self, device_id: &str) -> Option<(DynamicTagsCfg, Vec<DynInfo>)> {
        let g = lock(&self.inner);
        let st = g.devices.get(device_id)?;
        let tags = st
            .wanted
            .iter()
            .map(|(k, e)| DynInfo {
                key: k.clone(),
                address: e.address.clone(),
                dtype: e.dtype,
                dims: e.dims.clone(),
                created: e.created,
                last_used: e.last_used,
                items: e.items,
            })
            .collect();
        Some((st.cfg.clone(), tags))
    }

    /// Dynamic tags held now, over every device.
    pub fn count(&self) -> usize {
        lock(&self.inner).devices.values().map(|d| d.wanted.len()).sum()
    }

    /// Refusals since the registry was made.
    pub fn refused_total(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// The scan rate of a device's dynamic tags: the device's own (`scan_ms`, at least `min_scan_ms`).
    pub fn rate_ms(device: &Device) -> i64 {
        device.scan_ms.max(device.min_scan_ms).max(1)
    }
}

impl std::fmt::Debug for DynamicTags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamicTags").field("tags", &self.count()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::{Block, BlockRef, Plan};
    use std::any::Any;
    use std::collections::BTreeMap;

    #[derive(Debug)]
    struct OneBlock(Vec<String>);
    impl Block for OneBlock {
        fn tags(&self) -> &[String] {
            &self.0
        }
        fn describe(&self) -> String {
            format!("fake {:?}", self.0)
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// A planner that accepts addresses of the form `a.<digits>` and refuses the rest.
    struct Fake;
    #[async_trait::async_trait]
    impl Driver for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn plan(&self, tags: &[&Tag]) -> Plan {
            let mut plan = Plan::default();
            let mut ok = Vec::new();
            let mut invalid = BTreeMap::new();
            for t in tags {
                if t.address.starts_with("a.") {
                    ok.push(t.name.clone());
                } else {
                    invalid.insert(t.name.clone(), format!("{:?} is not a fake address", t.address));
                }
            }
            if !ok.is_empty() {
                plan.blocks.push(Arc::new(OneBlock(ok)) as BlockRef);
            }
            plan.invalid = invalid;
            plan
        }
        async fn read(&mut self, _block: &dyn Block) -> crate::driver::ReadResult {
            Ok(HashMap::new())
        }
    }

    fn registry() -> Arc<DynamicTags> {
        DynamicTags::new(Arc::new(|d: &Device| {
            if d.driver == "nodriver" {
                Err("no such driver".into())
            } else {
                Ok(Box::new(Fake) as Box<dyn Driver>)
            }
        }))
    }

    fn device(id: &str, driver: &str, cfg: Option<DynamicTagsCfg>) -> Arc<Device> {
        let (ch, name) = id.split_once('/').unwrap();
        let mut d = Device::new(id, ch, name, driver, "192.0.2.1", 502, vec![]);
        d.dynamic_tags = cfg;
        Arc::new(d)
    }

    fn on(max: i64, idle_s: i64) -> Option<DynamicTagsCfg> {
        Some(DynamicTagsCfg { enabled: true, max, idle_s })
    }

    #[test]
    fn the_grammar() {
        let ok = |rest: &str, address: &str, dtype: Option<DType>| {
            assert_eq!(split_spec(rest), Ok(Spec { address: address.into(), dtype }), "{rest}");
        };
        ok("400001", "400001", None);
        ok("400001@Word", "400001", Some(DType::Uint16));
        ok("400001@word", "400001", Some(DType::Uint16));
        ok("400001@uint16", "400001", Some(DType::Uint16));
        ok("400001@UINT16", "400001", Some(DType::Uint16));
        ok("DB1.DBD0@Float", "DB1.DBD0", Some(DType::Float32));
        ok("N7:0@Short", "N7:0", Some(DType::Int16));
        ok("Program:Main.Tank[3]@Double", "Program:Main.Tank[3]", Some(DType::Float64));
        ok("40010[4]@Long", "40010[4]", Some(DType::Int32));
        ok("Y@Boolean", "Y", Some(DType::Bool));
        ok("C@Char", "C", Some(DType::Int8));
        ok("C@Byte", "C", Some(DType::Uint8));
        ok("C@DWord", "C", Some(DType::Uint32));
        ok("C@LLong", "C", Some(DType::Int64));
        ok("C@QWord", "C", Some(DType::Uint64));
        ok("C@String", "C", Some(DType::String));
        ok("C@BCD", "C", Some(DType::Bcd16));
        ok("C@LBCD", "C", Some(DType::Bcd32));
        ok("C@Date", "C", Some(DType::Date));
        // a text after the last '@' that is not a type is part of the address
        ok("ns=2;s=Obj@Node", "ns=2;s=Obj@Node", None);
        ok("ns=2;s=Obj@Node@Float", "ns=2;s=Obj@Node", Some(DType::Float32));
        ok("a@b@c", "a@b@c", None);
        // the first '.' segment alone decides the reserved words; dots inside the address are the address's
        ok("SINE(0, 100, 10000)", "SINE(0, 100, 10000)", None);
        ok("400001.5", "400001.5", None);
        ok("a._x", "a._x", None);
        assert_eq!(split_spec("_System._Error"), Err(SpecError::Reserved));
        assert_eq!(split_spec("_Statistics"), Err(SpecError::Reserved));
        assert!(matches!(split_spec(""), Err(SpecError::Malformed(_))));
        assert!(matches!(split_spec("@int16"), Err(SpecError::Malformed(_))));
        assert!(matches!(split_spec("40001\n"), Err(SpecError::Malformed(_))));
        assert!(matches!(split_spec("40001\u{0}"), Err(SpecError::Malformed(_))));
        assert!(split_spec(&"1".repeat(256)).is_ok());
        assert!(matches!(split_spec(&"1".repeat(257)), Err(SpecError::Malformed(_))));
    }

    #[test]
    fn every_dtype_and_kep_name_is_a_type() {
        for d in DType::ALL {
            assert_eq!(type_of(d.as_str()), Some(d));
            assert_eq!(type_of(&d.as_str().to_uppercase()), Some(d));
        }
        for (name, d) in KEP_TYPE_NAMES {
            assert_eq!(type_of(name), Some(d));
            assert_eq!(type_of(&name.to_lowercase()), Some(d));
        }
        assert_eq!(type_of("Floaty"), None);
    }

    #[test]
    fn default_types() {
        assert_eq!(default_dtype("modbus_tcp", "000001"), Some(DType::Bool));
        assert_eq!(default_dtype("modbus_tcp", "100001"), Some(DType::Bool));
        assert_eq!(default_dtype("modbus_tcp", "300001"), Some(DType::Uint16));
        assert_eq!(default_dtype("modbus_tcp", "400001"), Some(DType::Uint16));
        assert_eq!(default_dtype("modbus_tcp", "40001"), Some(DType::Uint16));
        assert_eq!(default_dtype("modbus_tcp", "400001[4]"), Some(DType::Uint16));
        assert_eq!(default_dtype("modbus_tcp", "400001.3"), Some(DType::Bool));
        assert_eq!(default_dtype("modbus_tcp", "400001.10H"), Some(DType::String));
        assert_eq!(default_dtype("modbus_rtu", "400001"), Some(DType::Uint16));
        assert_eq!(default_dtype("modbus_tcp", "500001"), None);
        assert_eq!(default_dtype("modbus_tcp", "4001"), None);
        assert_eq!(default_dtype("modbus_tcp", "x"), None);
        assert_eq!(default_dtype("simulator", "SINE(0,1,1000)"), Some(DType::Float64));
        for d in ["s7", "ab_logix", "ab_pccc", "opcua_client", "ads", "bacnet_ip", "snmp", "dnp3", "iec104", "enip"] {
            assert_eq!(default_dtype(d, "anything"), None, "{d}");
        }
    }

    #[test]
    fn acquire_dedupes_and_the_key_is_address_and_dtype() {
        let r = registry();
        r.configure([device("S/D", "fake", on(10, 60))]);
        let a = r.acquire("S/D", "a.1", Some(DType::Int16)).unwrap();
        assert!(a.created);
        assert_eq!(a.key, "a.1@int16");
        let b = r.acquire("S/D", "a.1", Some(DType::Int16)).unwrap();
        assert!(!b.created);
        assert_eq!(r.count(), 1);
        // another type of the same address is another tag
        r.acquire("S/D", "a.1", Some(DType::Uint16)).unwrap();
        assert_eq!(r.count(), 2);
        let (_, specs) = r.snapshot("S/D");
        assert_eq!(specs.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), vec!["a.1@int16", "a.1@uint16"]);
        assert_eq!(specs[0].tag().name, "a.1@int16");
    }

    #[test]
    fn off_unknown_and_disabled_devices_have_nothing() {
        let r = registry();
        let disabled = DynamicTagsCfg { enabled: false, ..Default::default() };
        r.configure([
            device("S/D", "fake", on(10, 60)),
            device("S/Off", "fake", None),
            device("S/Disabled", "fake", Some(disabled)),
        ]);
        assert_eq!(r.acquire("S/Off", "a.1", Some(DType::Int16)), Err(Refusal::Off));
        assert_eq!(r.acquire("S/Disabled", "a.1", Some(DType::Int16)), Err(Refusal::Off));
        assert_eq!(r.acquire("S/None", "a.1", Some(DType::Int16)), Err(Refusal::Off));
        assert!(r.is_enabled("S/D") && !r.is_enabled("S/Off") && !r.is_enabled("S/Disabled"));
        assert_eq!(r.version("S/Off"), 0);
    }

    #[test]
    fn the_planner_decides_and_a_refusal_is_remembered() {
        let r = registry();
        r.configure([device("S/D", "fake", on(10, 60))]);
        let v = r.version("S/D");
        let e = r.acquire("S/D", "zzz", Some(DType::Int16)).unwrap_err();
        assert!(matches!(&e, Refusal::Invalid(w) if w.contains("not a fake address")), "{e:?}");
        assert_eq!(r.version("S/D"), v, "a refusal changes nothing");
        assert_eq!(r.count(), 0);
        // the second ask is answered from the cache, with the same text
        assert_eq!(r.acquire("S/D", "zzz", Some(DType::Int16)).unwrap_err(), e);
        {
            let g = lock(&r.inner);
            assert_eq!(g.devices["S/D"].negative.len(), 1);
        }
        // no default type: the text says what to do
        let e = r.acquire("S/D", "a.1", None).unwrap_err();
        assert!(matches!(&e, Refusal::Invalid(w) if w.contains("add @Type")), "{e:?}");
    }

    #[test]
    fn the_negative_cache_is_bounded_and_expires() {
        let r = registry();
        r.configure([device("S/D", "fake", on(10, 60))]);
        for i in 0..400 {
            let _ = r.acquire("S/D", &format!("bad{i}"), Some(DType::Int16));
        }
        assert_eq!(lock(&r.inner).devices["S/D"].negative.len(), NEGATIVE_MAX);
        // an entry older than the time to live is asked again
        {
            let mut g = lock(&r.inner);
            let st = g.devices.get_mut("S/D").unwrap();
            let old = Instant::now().checked_sub(NEGATIVE_TTL + Duration::from_secs(1)).unwrap();
            st.negative.insert("a.1@int16".into(), (old, "old refusal".into()));
        }
        assert!(r.acquire("S/D", "a.1", Some(DType::Int16)).unwrap().created);
    }

    #[test]
    fn the_cap_is_per_device_and_holds_other_devices_apart() {
        let r = registry();
        r.configure([device("S/D", "fake", on(2, 60)), device("S/E", "fake", on(2, 60))]);
        r.acquire("S/D", "a.1", Some(DType::Int16)).unwrap();
        r.acquire("S/D", "a.2", Some(DType::Int16)).unwrap();
        assert_eq!(r.acquire("S/D", "a.3", Some(DType::Int16)), Err(Refusal::Cap { max: 2 }));
        // a tag that is there is still served at the cap
        assert!(!r.acquire("S/D", "a.2", Some(DType::Int16)).unwrap().created);
        r.acquire("S/E", "a.3", Some(DType::Int16)).unwrap();
        assert!(r.release("S/D", "a.1@int16"));
        assert!(r.acquire("S/D", "a.3", Some(DType::Int16)).unwrap().created);
        assert!(!r.release("S/D", "nope"));
    }

    #[test]
    fn a_change_of_the_set_moves_the_version_and_wakes_the_worker() {
        let r = registry();
        r.configure([device("S/D", "fake", on(10, 60))]);
        let wake = r.follow("S/D").unwrap();
        let v0 = r.version("S/D");
        r.acquire("S/D", "a.1", Some(DType::Int16)).unwrap();
        assert!(r.version("S/D") > v0);
        // the stored permit: a worker that is not waiting yet is woken at once
        let waited = futures_util::FutureExt::now_or_never(wake.notified());
        assert!(waited.is_some(), "the change left a wake-up");
        let v1 = r.version("S/D");
        r.release("S/D", "a.1@int16");
        assert!(r.version("S/D") > v1);
    }

    #[test]
    fn idle_tags_are_swept_only_without_items() {
        let r = registry();
        r.configure([device("S/D", "fake", on(10, 5))]);
        let a = r.acquire("S/D", "a.1", Some(DType::Int16)).unwrap();
        r.acquire("S/D", "a.2", Some(DType::Int16)).unwrap();
        r.add_items("S/D", &a.key, 1);
        let t0 = Instant::now();
        assert!(r.sweep(t0).is_empty(), "nothing is idle yet");
        let later = t0 + Duration::from_secs(6);
        assert_eq!(r.sweep(later), vec![("S/D".to_string(), "a.2@int16".to_string())], "the tag with an item stays");
        r.add_items("S/D", &a.key, -1);
        assert_eq!(r.sweep(later + Duration::from_secs(6)).len(), 2);
        r.touch("S/D", "a.2@int16");
        let list = r.list("S/D").unwrap().1;
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].items, 0);
    }

    #[test]
    fn configure_drops_turns_off_and_trims() {
        let r = registry();
        r.configure([device("S/D", "fake", on(10, 60)), device("S/E", "fake", on(10, 60))]);
        for i in 0..5 {
            r.acquire("S/D", &format!("a.{i}"), Some(DType::Int16)).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        r.acquire("S/E", "a.1", Some(DType::Int16)).unwrap();
        // E is gone, D keeps its tags with a lower max: the most recently used stay
        let v = r.version("S/D");
        r.touch("S/D", "a.0@int16");
        r.configure([device("S/D", "fake", on(2, 60))]);
        assert!(!r.is_enabled("S/E"));
        let (_, specs) = r.snapshot("S/D");
        assert_eq!(specs.len(), 2);
        assert!(specs.iter().any(|s| s.key == "a.0@int16"), "the one used last stays: {specs:?}");
        assert!(specs.iter().any(|s| s.key == "a.4@int16"));
        assert!(r.version("S/D") > v);
        // an unchanged device changes nothing
        let v = r.version("S/D");
        r.configure([device("S/D", "fake", on(2, 60))]);
        assert_eq!(r.version("S/D"), v);
        // the feature turned off
        r.configure([device("S/D", "fake", None)]);
        assert!(!r.is_enabled("S/D"));
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn a_changed_device_is_planned_again_and_a_tag_the_driver_no_longer_plans_goes() {
        let r = registry();
        r.configure([device("S/D", "fake", on(10, 60))]);
        r.acquire("S/D", "a.1", Some(DType::Int16)).unwrap();
        // the device becomes one whose driver cannot be built: nothing the planner could vouch for stays
        r.configure([device("S/D", "nodriver", on(10, 60))]);
        assert_eq!(r.snapshot("S/D").1.len(), 0);
        assert!(r.is_enabled("S/D"));
        assert!(
            matches!(r.acquire("S/D", "a.1", Some(DType::Int16)), Err(Refusal::Invalid(w)) if w.contains("cannot be built"))
        );
    }

    #[test]
    fn clear_forgets_every_tag_and_wakes_the_workers() {
        let r = registry();
        r.configure([device("S/D", "fake", on(10, 60))]);
        r.acquire("S/D", "a.1", Some(DType::Int16)).unwrap();
        let v = r.version("S/D");
        r.clear();
        assert_eq!(r.count(), 0);
        assert!(r.version("S/D") > v);
        assert!(r.is_enabled("S/D"), "the setting stays");
    }

    #[test]
    fn the_slot_is_never_a_device_id() {
        assert_eq!(slot_name("Plant A/PLC1"), "_System/dynamic:Plant A/PLC1");
        assert!(crate::config::models::RESERVED_CHANNEL_NAMES.contains(&"_System"));
    }
}
