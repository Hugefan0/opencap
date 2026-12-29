//! ChannelWorker: polls every device of one channel.
//!
//! Concurrency
//! - One worker per channel. Each polled device runs its own rate-group loop (a tokio
//!   task), but every wire operation (connect, read, close) holds the channel's FIFO wire
//!   lock (`tokio::sync::Mutex` is fair), so exactly one request is on the wire at a time
//!   across the whole channel and devices interleave request by request.
//! - `Channel.inter_device_delay_ms` and `Device.inter_request_delay_ms` keep the wire idle before a request, while the
//!   request holds it (`crate::wire`, D-766). Channels with a `serialization_group` also take turns there (`crate::turn`, D-768).
//! - Every driver call is bounded by a safety net of `timeout_ms * 1.25 + 0.1 s`
//!   (`x block.wire_requests()` for reads). Channels share nothing.
//! - The per-device cycle lock (`Runner::state`) serializes polling with `read_once()`.
//!   Status queries (API, publisher) read a snapshot and never wait on the wire.
//! - The worker is the single writer of its devices in the tag store (ADR-0005): each
//!   device registers once and keeps the `DeviceWriter` it gets; the poll loop and the
//!   stale housekeeping both write through it. Every cycle is one store write (one
//!   `ChangeBatch` on the bus). Whoever wants values subscribes to the bus; `on_cycle` only
//!   tells the engine that a device finished a cycle (system tags, readiness).
//!
//! Faults (health rules are in `health.rs`)
//! - CommError / safety-net timeout: retry up to `device.retries`, then the block's tags are
//!   `bad_comm` (last value kept). A safety-net timeout also closes the connection. Before
//!   a retry, if the driver reports its connection closed (close_on_timeout), the worker
//!   reconnects at once, inside the same retry budget and without backoff.
//! - ConnectionLost on a read: close, reconnect at once and repeat the same attempt. A
//!   ConnectionLost right after a fresh connect, a failed connect or a pending backoff ends
//!   the cycle: the remaining blocks are `bad_comm` with no request sent.
//! - Connect failures back off 1 s, 2 s, 4 s ... 60 s; reset on a successful connect.
//! - BlockConfigError: tags `bad_config`, block never read again by this worker.
//!   Plan-invalid tags are set to `bad_config` once, when the device is registered.
//! - NotImplemented / a driver that cannot be built: the device stops being polled.
//! - Demotion closes the connection; the probe runs when the period is over, the group is
//!   due and no reconnect backoff is pending; it stops at its first failed block.
//!
//! Values between scans (D-460)
//! - A device whose plan has subscribed blocks (`Block::subscribed`), or whose driver says `pushes()`, has a
//!   bounded push queue (`crate::push`). After every successful connect the worker calls `Driver::subscribe`
//!   under the wire lock and hands the driver the queue's sink; the driver delivers values from its own task
//!   whenever the device sends them. A device without either is polled exactly as before: no queue, no task.
//! - The pump (one task per such device) takes what is in the queue and writes it to the store through the
//!   same `finish()` as a polled value (scaling, quality, default `source_ts`). Several values of one tag are
//!   written one after the other, each a store update of its own, so the bus carries every change in order;
//!   values of different tags that arrived together share one store write. The pump takes neither the
//!   device's state lock nor the wire lock, so a scan never delays a pushed value and a push never delays a
//!   scan. A cycle takes the queue itself just before it writes its own results, which keeps the order
//!   "pushed during the read, then the read" for a tag that is both.
//! - Subscribed blocks are not read while their subscription is established. Tags the device refused to
//!   report are planned again as ordinary blocks and polled at their rate (`fallback`). `read_once()` on a
//!   device without a poll loop reads everything, subscribed blocks included.
//! - The wire rule covers what the engine sends: `subscribe` holds the wire lock like `connect` and `read`.
//!   Receiving a notification holds nothing.
//! - Staleness: a tag delivered by a live subscription counts as read as long as the subscription shows
//!   signs of life (`PushSink::alive`, any push) within the keep-alive the driver named, so a value that does
//!   not change is not stale. A subscription that is silent for longer, or that the driver reports lost, or
//!   whose connection closed, is dropped at the next cycle of a group with subscribed tags (at once when the
//!   driver reported it): the worker reconnects and subscribes again, and if that fails the group's
//!   subscribed tags are `bad_comm` like the tags of a block that could not be read.
//! - Each connection has its own sink: closing the connection first writes what the sink already delivered
//!   and then closes it, so nothing from an abandoned session reaches the store later.

mod client;

pub use client::floor_ms as client_floor_ms;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use futures_util::FutureExt;
use indexmap::IndexMap;
use rand::rngs::StdRng;
use rand::SeedableRng;
use tokio::runtime::Handle;
use tokio::sync::{Mutex, Notify};
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{debug, error, info, warn};

use crate::client_rates::ClientRates;
use crate::config::timing::{connect_limit, ConnectLimit};
use crate::config::{Channel, Device, Scale, ScanMode, Tag};
use crate::driver::{
    BlockRef, BrowseRequest, BrowseResult, Driver, DriverError, DriverFactory, SubscribeGroup, SubscribeRequest,
    Subscribed,
};
use crate::dynamic::DynamicTags;
use crate::health::{Backoff, DeviceHealth, HealthEvent, HealthStatus, State};
use crate::metrics::{device_counts, observe_cycle, DeviceCounts, METRICS};
pub use crate::path::PathStatus;
use crate::path::Paths;
use crate::push::{queue_capacity, PushQueue, PushUpdate};
use crate::registry::DevicePlan;
use crate::scheduler::{DeviceSchedule, START_JITTER};
use crate::store::{DeviceWriter, Snapshot, TagIndex, TagLayout, TagStore};
use crate::sync::lock;
use crate::time::Timestamp;
use crate::turn::{TurnGroups, TurnStatus};
use crate::value::{mono, now_utc, Quality, TagValue, Value};
use crate::wire::{OnWire, Wire};

pub const SAFETY_FACTOR: f64 = 1.25;
pub const SAFETY_MARGIN_S: f64 = 0.1;
/// A tag with no good read for 3 x its effective rate -> stale.
pub const STALE_FACTOR: f64 = 3.0;
pub const LOOP_ERROR_PAUSE_S: f64 = 1.0;
/// How often a node without its lease looks whether it has it again.
const FENCED_PAUSE: Duration = Duration::from_millis(50);
pub const STATS_INTERVAL_S: f64 = 300.0;

/// Outer bound for one driver call; the driver's own `timeout_ms` should fire first.
pub fn safety_timeout_s(timeout_ms: i64) -> f64 {
    timeout_ms.max(0) as f64 / 1000.0 * SAFETY_FACTOR + SAFETY_MARGIN_S
}

/// Apply `scale` to a number, or element-wise to an array, giving `scale.dtype` (D-780). bool and str pass through.
pub fn scale_value(scale: &Scale, value: &Value) -> Result<Value, String> {
    match value {
        Value::List(items) => Ok(Value::List(items.iter().map(|v| scale_value(scale, v)).collect::<Result<_, _>>()?)),
        v if v.is_number() => scale.typed(scale.apply(v.as_f64().expect("number"))?),
        v => Ok(v.clone()),
    }
}

pub type OnCycle = Arc<dyn Fn(&str) + Send + Sync>;
pub use crate::value::Clock;

/// A deadline, in microseconds on the scale of [`crate::value::mono`], after which no request may go out; `u64::MAX` is no
/// deadline. The pair of nodes (RFC 0003) moves it on with every renewal of the lease: a node that was frozen (a paused
/// virtual machine) and wakes up finds it passed, and sends nothing until its lease is proven again.
pub type Fence = Arc<AtomicU64>;

/// A fence that never closes.
pub fn open_fence() -> Fence {
    Arc::new(AtomicU64::new(u64::MAX))
}

/// The deadline `after` from now, as a [`Fence`] value.
pub fn fence_in(after: Duration) -> u64 {
    ((mono() + after.as_secs_f64()) * 1e6) as u64
}

/// The deadline has passed: this node does not hold its lease, so no request may go out.
pub fn fence_closed(fence: &Fence) -> bool {
    (mono() * 1e6) as u64 >= fence.load(Ordering::Relaxed)
}

#[derive(Clone)]
pub struct WorkerOptions {
    /// `Some`: a channel starts no request after the deadline (RFC 0003 §10).
    pub fence: Option<Fence>,
    pub start_jitter: f64,
    pub backoff_base_s: f64,
    pub backoff_max_s: f64,
    pub stats_interval_s: f64,
    pub seed: Option<u64>,
    pub on_cycle: Option<OnCycle>,
    pub clock: Option<Clock>,
    /// Updates a device's push queue holds (D-460); `None` = `push::queue_capacity` of its tag count (four
    /// per tag, at least 1024).
    pub push_queue: Option<usize>,
    /// The dynamic tags of the node (TAG-13, D-650): a device with `dynamic_tags.enabled` that the registry knows polls the
    /// tags its OPC UA clients asked for, in a schedule slot and a store slot of their own. `None`: no device does, and every
    /// device runs exactly the code it ran before the feature existed.
    pub dynamic: Option<Arc<DynamicTags>>,
    /// The groups of channels that share a medium (D-768), one for all workers of the node.
    pub turns: Arc<TurnGroups>,
    /// The rates the OPC UA clients ask for (#111, D-769), for the devices with the scan mode `client`. `None`: such a device is
    /// polled like a periodic one.
    pub client_rates: Option<Arc<ClientRates>>,
    /// Where the worker and its drivers run, whoever starts it or asks it for something (D-789). `None`: where the caller does.
    pub runtime: Option<Handle>,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            fence: None,
            start_jitter: START_JITTER,
            backoff_base_s: 1.0,
            backoff_max_s: 60.0,
            stats_interval_s: STATS_INTERVAL_S,
            seed: None,
            on_cycle: None,
            clock: None,
            push_queue: None,
            dynamic: None,
            turns: Arc::default(),
            client_rates: None,
            runtime: None,
        }
    }
}

/// How the values of a device that uses the push path are delivered right now (D-460).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PushStatus {
    /// A subscription is established on the current connection.
    pub live: bool,
    /// Tags that subscription delivers (they are not polled).
    pub subscribed_tags: u64,
    /// Tags the plan subscribes to that the device refused, with its reason: they are polled.
    pub refused: BTreeMap<String, String>,
    /// Pushed values written to the tag store, and pushed values dropped by a full queue, since the process
    /// started (`push_updates_total`, `push_overflow_total`).
    pub updates: u64,
    pub overflow: u64,
    /// Values waiting in the queue now, and what it holds.
    pub queued: usize,
    pub queue_capacity: usize,
}

/// The status of a device: its health, plus what the last cycles and the connection say.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceStatus {
    pub state: State,
    pub last_good: Option<String>,
    pub errors: u64,
    pub cycle_ms: Option<f64>,
    pub last_error: Option<String>,
    /// Stable code of `last_error` (LOG-R6, `crate::reasons`); `None` when there is no error.
    pub last_reason: Option<String>,
    pub connected: bool,
    /// Failed cycles in a row (system-tag `_Error` is `consecutive_failures > 0`, spec section 9).
    pub consecutive_failures: i64,
    /// UTC time the current failure run began; `None` when there is none.
    pub error_since: Option<String>,
    /// The most recent connect attempt failed (false before the first attempt).
    pub last_connect_failed: bool,
    /// Tags being acquired now: in the blocks being polled (accepted by the plan and not in a block disabled
    /// by a `BlockConfigError`) or delivered by a live subscription (system tag `_ActiveTagCount`).
    pub scanned_tags: u64,
    /// `None` for a device that is only polled.
    pub push: Option<PushStatus>,
    /// `None` for a device with one address.
    pub path: Option<PathStatus>,
}

impl DeviceStatus {
    pub fn health(&self) -> HealthStatus {
        HealthStatus { state: self.state, last_good: self.last_good.clone(), errors: self.errors }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ReadOnceError {
    #[error("device {0} is not in channel {1}")]
    UnknownDevice(String, String),
    #[error("{0}")]
    Unusable(String),
}

/// Why a browse of a device gave nothing.
#[derive(Debug, thiserror::Error)]
pub enum BrowseError {
    #[error("device {0} is not in channel {1}")]
    UnknownDevice(String, String),
    /// The driver has no browse service (the text says why).
    #[error("{0}")]
    Unsupported(String),
    /// The device could not be reached or did not answer.
    #[error("{0}")]
    Failed(String),
}

/// What a caller hears of a worker that has stopped.
const STOPPED: &str = "channel worker stopped";

/// Cycle-time summary between two `device.stats` log lines.
#[derive(Debug, Default, Clone)]
struct CycleStats {
    cycles: u64,
    total_ms: f64,
    max_ms: f64,
    overruns: u64,
    bad_cycles: u64,
}

impl CycleStats {
    fn add(&mut self, ms: f64, overrun: bool, good: bool) {
        self.cycles += 1;
        self.total_ms += ms;
        self.max_ms = self.max_ms.max(ms);
        self.overruns += overrun as u64;
        self.bad_cycles += (!good) as u64;
    }
}

/// `Device.inter_request_delay_ms` in seconds.
fn pause_s(device: &Device) -> f64 {
    device.inter_request_delay_ms.max(0) as f64 / 1000.0
}

struct Shared {
    channel: String,
    channel_enabled: bool,
    store: Arc<TagStore>,
    factory: DriverFactory,
    wire: Wire,
    opts: WorkerOptions,
    rng: StdMutex<StdRng>,
}

impl Shared {
    /// The pair's fence is closed: no request goes out.
    fn fenced(&self) -> bool {
        self.opts.fence.as_ref().is_some_and(fence_closed)
    }

    /// The wire for one request that asks a device for something. Waiting for it can take minutes (D-766), so a node whose
    /// fence has closed since the cycle began (`fenced`: it was closed already) keeps the request back until it is open again.
    async fn request<'a>(&'a self, device: &'a Device, fenced: bool) -> OnWire<'a> {
        loop {
            let on_wire = self.wire.request(&device.id, pause_s(device)).await;
            if fenced || !self.fenced() {
                return on_wire;
            }
            on_wire.unused();
            tokio::time::sleep(FENCED_PAUSE).await;
        }
    }

    /// Start a task where this worker runs. A driver makes its connection in one of these, and a socket stays with the runtime it
    /// was made on.
    fn spawn<F>(&self, task: F) -> JoinHandle<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        match &self.opts.runtime {
            Some(runtime) => runtime.spawn(task),
            None => tokio::spawn(task),
        }
    }

    fn clock(&self) -> Timestamp {
        self.opts.clock.as_ref().map(|c| c()).unwrap_or_else(now_utc)
    }

    fn notify(&self, device_id: &str) {
        if let Some(cb) = &self.opts.on_cycle {
            if std::panic::catch_unwind(AssertUnwindSafe(|| cb(device_id))).is_err() {
                warn!(channel = %self.channel, device = %device_id, "channel.on_cycle_error");
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ok,
    BadConfig,
    Comm,
    ConnDown,
}

struct BlockResult {
    kind: Kind,
    values: HashMap<String, TagValue>,
    error: Option<String>,
}

impl BlockResult {
    fn err(kind: Kind, error: String) -> Self {
        Self { kind, values: HashMap::new(), error: Some(error) }
    }
}

/// The device cannot be read by this worker at all (driver missing / not implemented).
struct Unsupported(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Good,
    Failed,
    Neutral,
}

struct RunnerState {
    health: DeviceHealth,
    backoff: Backoff,
    driver: Option<Box<dyn Driver>>,
    paths: Paths,
    connected: bool,
    last_connect_failed: bool,
    link_up: bool,
    last_error: Option<String>,
    connect_error: Option<String>,
    /// `channel.bind_failed` was logged and the address has not been there since (D-781): once per outage.
    bind_failed: bool,
    cycle_ms: Option<f64>,
    /// The blocks polled at each rate group's period (subscribed blocks are in `Runner::sub_blocks`).
    groups: Vec<Vec<BlockRef>>,
    /// Per rate group: blocks polled in place of a subscription, for the tags the device refused to report.
    /// Empty while there is no subscription.
    fallback: Vec<Vec<BlockRef>>,
    /// The subscription on the current connection (`Driver::subscribe` answered).
    sub: Option<SubState>,
    /// Tags of a fallback block the device also rejected as a read (`BlockConfigError`): never read again.
    sub_rejected: HashSet<String>,
    /// What the device refused the last time, so the same refusal is logged once and not at every reconnect.
    last_refused: Option<BTreeMap<String, String>>,
    /// The pair's fence was closed when what runs now began (`Shared::request`).
    fenced: bool,
    /// The blocks of the dynamic tags (always empty without `Runner::dynamic`).
    dyn_blocks: Vec<BlockRef>,
}

/// An established subscription.
struct SubState {
    refused: BTreeMap<String, String>,
    /// Tags it delivers, per rate group and in all.
    live: Vec<usize>,
    live_total: usize,
    /// Longest silence before it counts as dead (`Subscribed::keepalive`).
    keepalive_s: Option<f64>,
    /// `mono()` time at which the driver wants `Driver::service` called (`Subscribed::service_in`, D-492).
    service_due: Option<f64>,
    /// The last step of the poll loop was a service call: a due scan goes before the next one.
    served_last: bool,
}

/// The push side of a device (D-460): the queue its driver's sink feeds and what the pump needs.
struct Push {
    queue: Arc<PushQueue>,
    /// Held while the queue is taken and written, by the pump or by a cycle: pushed values reach the store in
    /// the order they arrived.
    drain: StdMutex<()>,
    /// The tags the live subscription delivers (store indices) and its keep-alive limit, for the stale rule.
    live: StdMutex<Option<Live>>,
    /// `PushQueue::dropped_total` already counted in `/metrics`, and when an overflow was last logged.
    dropped_seen: StdMutex<(u64, f64)>,
}

struct Live {
    tags: Vec<TagIndex>,
    keepalive_s: Option<f64>,
}

/// The shortest wait between two `Driver::service` calls of a device, whatever the driver asks for.
const MIN_SERVICE_S: f64 = 0.01;

/// An overflowing push queue is logged at most this often per device.
const OVERFLOW_LOG_INTERVAL_S: f64 = 10.0;

struct Runner {
    id: String,
    /// The plan's copy of the device when the plan is of this very device: one allocation for the registry, the plan
    /// and the runner.
    device: Arc<Device>,
    plan: Option<Arc<DevicePlan>>,
    /// Where each tag of the store's layout is in `device.tags`: the enabled tags in config order (a name that is
    /// repeated keeps its first place, as in the layout), so `device.tags[enabled[i]]` is the tag at store index `i`.
    /// Four bytes a tag, where a map from names to copies of the tags took about 800.
    enabled: Vec<u32>,
    /// The blocks the driver subscribes to (`Block::subscribed`), per rate group like `RunnerState::groups`.
    sub_blocks: Vec<Vec<BlockRef>>,
    rates_ms: Vec<i64>,
    /// `None` for a device that is only polled.
    push: Option<Push>,
    /// Set when the device registers in the store (once).
    writer: OnceLock<Registered>,
    safety_s: f64,
    rates_s: Vec<f64>,
    state: Mutex<RunnerState>,
    status: StdMutex<DeviceStatus>,
    unsupported: StdMutex<Option<String>>,
    stats: StdMutex<CycleStats>,
    wake: Notify,
    /// The device's dynamic tags (TAG-13): `None` unless the device has them on and the node has a registry.
    dynamic: Option<DynRun>,
    /// `Some` for a device whose tags follow the clients (`worker/client.rs`).
    client: Option<client::ClientRun>,
    /// Has a poll loop (set by `start()`); cleared if the device stops being polled.
    polled: AtomicBool,
    /// One poll cycle finished, whatever its outcome (readiness, D-075).
    first_cycle_done: AtomicBool,
    /// This device's counters behind `/metrics` and the system tags (D-095).
    counts: Arc<DeviceCounts>,
    /// `Paths::switches` when the last write was sent.
    #[cfg(feature = "writes")]
    written_over: AtomicU64,
}

/// The device's store writer and its stale limits by tag index.
struct Registered {
    writer: DeviceWriter,
    /// The entry of the tag with index `i` is at `i`. Only the scan mode `client` changes one.
    max_age: StdMutex<Vec<(TagIndex, f64)>>,
    /// When each tag (by index) was last read good, kept only for a driver whose `source_ts` is the device's own
    /// time ([`Driver::stale_by_read_time`]); empty otherwise.
    read_at: StdMutex<Vec<Option<Timestamp>>>,
}

impl Registered {
    fn note_read(&self, values: &IndexMap<String, TagValue>, now: Timestamp) {
        let mut read_at = lock(&self.read_at);
        for (name, v) in values {
            let Some(i) = self.writer.index_of(name).map(|i| i as usize) else { continue };
            if v.quality != Quality::Good {
                continue;
            }
            if read_at.len() <= i {
                read_at.resize(i + 1, None);
            }
            read_at[i] = Some(now);
        }
    }

    fn expire(&self, now: Timestamp) {
        let read_at = lock(&self.read_at);
        self.writer.expire_indexed(now, &lock(&self.max_age), (!read_at.is_empty()).then_some(read_at.as_slice()));
    }
}

/// Where a cycle's values go: the device's own slot, or the slot of its dynamic tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sink {
    Device,
    Dynamic,
}

/// The dynamic tags of a device (TAG-13, D-650): one more schedule slot, one more store slot, one more list of blocks.
struct DynRun {
    reg: Arc<DynamicTags>,
    /// Woken by the registry when the wanted set changes.
    notify: Arc<Notify>,
    /// The index of the schedule slot: after the configured rate groups.
    slot: usize,
    /// The device's scan rate: the dynamic tags are read at it (`scan_ms`, at least `min_scan_ms`).
    rate_s: f64,
    /// The store slot's writer and stale limits; replaced when the set changes.
    registered: StdMutex<Option<Arc<Registered>>>,
    /// The version of the wanted set the blocks and the slot were planned from.
    seen: AtomicU64,
}

impl DynRun {
    fn registered(&self) -> Option<Arc<Registered>> {
        lock(&self.registered).clone()
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

impl Runner {
    fn new(w: &Shared, device: Arc<Device>, plan: Option<Arc<DevicePlan>>) -> Self {
        let enabled: Vec<u32> = {
            let mut seen: HashSet<&str> = HashSet::new();
            device
                .tags
                .iter()
                .enumerate()
                .filter(|(_, t)| t.enabled && seen.insert(t.name.as_str()))
                .map(|(i, _)| i as u32)
                .collect()
        };
        let usable = plan.as_ref().is_some_and(|p| p.ok());
        let planned: &[crate::registry::RateGroupPlan] = match &plan {
            Some(p) if usable => &p.groups,
            _ => &[],
        };
        let split = |subscribed: bool| -> Vec<Vec<BlockRef>> {
            planned
                .iter()
                .map(|g| g.plan.blocks.iter().filter(|b| b.subscribed() == subscribed).cloned().collect())
                .collect()
        };
        let (groups, sub_blocks) = (split(false), split(true));
        let rates_ms: Vec<i64> = planned.iter().map(|g| g.rate_ms).collect();
        let rates_s = rates_ms.iter().map(|r| *r as f64 / 1000.0).collect();
        let push = plan.as_ref().filter(|p| usable && p.uses_push()).map(|_| Push {
            queue: PushQueue::with_clock(
                w.opts.push_queue.unwrap_or_else(|| queue_capacity(enabled.len())),
                w.opts.clock.clone(),
            ),
            drain: StdMutex::new(()),
            live: StdMutex::new(None),
            dropped_seen: StdMutex::new((0, f64::NEG_INFINITY)),
        });
        let state = RunnerState {
            // a device read on demand has no polling to stop and no probe that would end a demotion
            health: DeviceHealth::new(
                if device.scan_mode == ScanMode::Demand { 0 } else { device.demote_after },
                device.demote_for_ms,
            ),
            backoff: Backoff::new(w.opts.backoff_base_s, w.opts.backoff_max_s),
            driver: None,
            paths: Paths::new(&device),
            connected: false,
            last_connect_failed: false,
            link_up: false,
            last_error: None,
            connect_error: None,
            bind_failed: false,
            cycle_ms: None,
            fallback: vec![Vec::new(); groups.len()],
            groups,
            sub: None,
            sub_rejected: HashSet::new(),
            last_refused: None,
            fenced: false,
            dyn_blocks: Vec::new(),
        };
        let dynamic = w.opts.dynamic.as_ref().filter(|_| device.dynamic_enabled()).and_then(|reg| {
            Some(DynRun {
                reg: reg.clone(),
                notify: reg.follow(&device.id)?,
                slot: rates_ms.len(),
                rate_s: DynamicTags::rate_ms(&device) as f64 / 1000.0,
                registered: StdMutex::new(None),
                seen: AtomicU64::new(0),
            })
        });
        let client = w.opts.client_rates.as_ref().and_then(|reg| client::ClientRun::new(reg, &device, &rates_ms));
        let counts = device_counts(&device.id);
        let runner = Self {
            id: device.id.clone(),
            safety_s: safety_timeout_s(device.timeout_ms),
            device,
            plan,
            enabled,
            sub_blocks,
            rates_ms,
            push,
            writer: OnceLock::new(),
            polled: AtomicBool::new(false),
            first_cycle_done: AtomicBool::new(false),
            rates_s,
            status: StdMutex::new(DeviceStatus {
                state: State::Offline,
                last_good: None,
                errors: 0,
                cycle_ms: None,
                last_error: None,
                last_reason: None,
                connected: false,
                consecutive_failures: 0,
                error_since: None,
                last_connect_failed: false,
                scanned_tags: 0,
                push: None,
                path: None,
            }),
            counts,
            #[cfg(feature = "writes")]
            written_over: AtomicU64::new(0),
            unsupported: StdMutex::new(None),
            stats: StdMutex::new(CycleStats::default()),
            wake: Notify::new(),
            dynamic,
            client,
            state: Mutex::new(state),
        };
        // initial snapshot (not_polled_reason for devices that never run)
        {
            let st = runner.state.try_lock().expect("fresh mutex");
            runner.refresh_status(&st, w);
        }
        runner
    }

    // --- static facts -------------------------------------------------------------

    fn broken(&self) -> Option<String> {
        match &self.plan {
            None => Some("no block plan for this device".into()),
            Some(p) if p.error.is_some() => p.error.clone(),
            _ => lock(&self.unsupported).clone(),
        }
    }

    fn not_polled_reason(&self, st: &RunnerState, w: &Shared) -> Option<String> {
        if !w.channel_enabled {
            return Some("channel disabled".into());
        }
        if !self.device.enabled {
            return Some("device disabled".into());
        }
        if let Some(b) = self.broken() {
            return Some(b);
        }
        if st.groups.iter().all(|g| g.is_empty())
            && self.sub_blocks.iter().all(|g| g.is_empty())
            && self.dynamic.is_none()
        {
            return Some("no readable blocks".into());
        }
        None
    }

    fn has_sub(&self, group: usize) -> bool {
        self.sub_blocks.get(group).is_some_and(|b| !b.is_empty())
    }

    /// The blocks a cycle of rate group `i` reads: the polled ones and those polled in place of a
    /// subscription.
    fn cycle_blocks(st: &RunnerState, i: usize) -> Vec<BlockRef> {
        st.groups.get(i).into_iter().chain(st.fallback.get(i)).flatten().cloned().collect()
    }

    /// The group has nothing left to do: no polled block, no fallback block and nothing subscribed.
    fn group_idle(&self, st: &RunnerState, i: usize) -> bool {
        st.groups.get(i).into_iter().chain(st.fallback.get(i)).all(Vec::is_empty) && !self.has_sub(i)
    }

    fn push_status(&self, st: &RunnerState) -> Option<PushStatus> {
        let push = self.push.as_ref()?;
        Some(PushStatus {
            live: st.sub.is_some(),
            subscribed_tags: st.sub.as_ref().map_or(0, |s| s.live_total as u64),
            refused: st.sub.as_ref().map(|s| s.refused.clone()).unwrap_or_default(),
            updates: 0,
            overflow: 0,
            queued: 0,
            queue_capacity: push.queue.capacity(),
        })
    }

    fn refresh_status(&self, st: &RunnerState, w: &Shared) {
        let hs = st.health.status();
        let (last_error, last_reason) = match (&st.last_error, self.not_polled_reason(st, w)) {
            (Some(e), _) => (Some(e.clone()), Some(crate::reasons::of_last_error(e).to_string())),
            (None, Some(why)) => {
                let code = if self.broken().is_some() {
                    Some("unsupported")
                } else if why == "no readable blocks" {
                    Some("address_rejected")
                } else {
                    None
                };
                (Some(why), code.map(str::to_string))
            }
            (None, None) => (None, None),
        };
        let snap = DeviceStatus {
            state: hs.state,
            last_good: hs.last_good,
            errors: hs.errors,
            cycle_ms: st.cycle_ms,
            last_error,
            last_reason,
            connected: st.connected && st.driver.as_ref().is_some_and(|d| d.connected()),
            consecutive_failures: st.health.consecutive_failures,
            error_since: st.health.error_since.map(crate::value::iso_utc),
            last_connect_failed: st.last_connect_failed,
            scanned_tags: if self.device.scan_mode == ScanMode::Demand {
                0
            } else {
                st.groups.iter().chain(st.fallback.iter()).flatten().map(|b| b.tags().len() as u64).sum::<u64>()
                    + st.sub.as_ref().map_or(0, |s| s.live_total as u64)
            },
            push: self.push_status(st),
            path: st.paths.status(),
        };
        *lock(&self.status) = snap;
    }

    fn read_budget(&self, block: &BlockRef) -> Duration {
        Duration::from_secs_f64(self.safety_s * block.wire_requests().max(1) as f64)
    }

    fn ensure_registered(&self, w: &Shared) -> &DeviceWriter {
        &self.registered(w).writer
    }

    /// The configured tag at store index `i`.
    fn tag_at(&self, i: TagIndex) -> Option<&Tag> {
        self.device.tags.get(*self.enabled.get(i as usize)? as usize)
    }

    /// The enabled tag of this name, as the store knows it.
    fn tag(&self, w: &Shared, name: &str) -> Option<&Tag> {
        self.tag_at(self.registered(w).writer.index_of(name)?)
    }

    fn registered(&self, w: &Shared) -> &Registered {
        self.writer.get_or_init(|| {
                let writer = w.store.register(&self.device);
                let max_age = self
                    .enabled
                    .iter()
                    .enumerate()
                    .map(|(i, &at)| {
                        let rate_ms = self.device.effective_rate_ms(&self.device.tags[at as usize]);
                        (i as TagIndex, STALE_FACTOR * rate_ms as f64 / 1000.0)
                    })
                    .collect();
                let invalid = self.plan.as_ref().filter(|p| p.ok()).map(|p| p.invalid()).unwrap_or_default();
                if !invalid.is_empty() {
                    let bad = TagValue::bad(Quality::BadConfig, None);
                    writer.update(invalid.keys().map(|n| (n, &bad)));
                    let first: Vec<&String> = invalid.keys().take(20).collect();
                    info!(channel = %w.channel, device = %self.id, count = invalid.len(), tags = ?first, "device.invalid_tags");
                }
                Registered { writer, max_age: StdMutex::new(max_age), read_at: StdMutex::default() }
        })
    }

    fn disable_block(st: &mut RunnerState, block: &BlockRef) {
        for blocks in st.groups.iter_mut() {
            blocks.retain(|b| !Arc::ptr_eq(b, block));
        }
        st.dyn_blocks.retain(|b| !Arc::ptr_eq(b, block));
        if st.fallback.iter().flatten().any(|b| Arc::ptr_eq(b, block)) {
            // a fallback block is planned again at every subscribe: remember its tags instead
            st.sub_rejected.extend(block.tags().iter().cloned());
            for blocks in st.fallback.iter_mut() {
                blocks.retain(|b| !Arc::ptr_eq(b, block));
            }
        }
    }

    // --- values between scans (D-460) ---------------------------------------------

    /// Write pushed values to the store, in order. Values of different tags share one store write; a second
    /// value of a tag starts a new one, so every value of a tag is a change of its own on the bus.
    fn apply_pushes(&self, w: &Shared, items: Vec<PushUpdate>) -> usize {
        let Some(push) = &self.push else { return 0 };
        let total = push.queue.dropped_total();
        {
            let mut seen = lock(&push.dropped_seen);
            if total > seen.0 {
                let new = total - seen.0;
                seen.0 = total;
                self.counts.push().1.inc_by(new);
                let now = mono();
                if now - seen.1 >= OVERFLOW_LOG_INTERVAL_S {
                    seen.1 = now;
                    warn!(channel = %w.channel, device = %self.id, dropped = new, total,
                          capacity = push.queue.capacity(), "device.push_overflow");
                }
            }
        }
        if items.is_empty() {
            return 0;
        }
        let reg = self.registered(w);
        let now = w.clock();
        let mut fallback_ts: Option<Timestamp> = None;
        let mut run: IndexMap<String, TagValue> = IndexMap::new();
        let (mut written, mut unknown) = (0u64, 0usize);
        let flush = |run: &mut IndexMap<String, TagValue>| {
            if !run.is_empty() {
                // a pushed value is a read at the time it arrived: before the update, as in a cycle
                reg.note_read(run, now);
                reg.writer.update(&*run);
                run.clear();
            }
        };
        for u in items {
            if reg.writer.index_of(&u.tag).is_none() {
                unknown += 1;
                continue;
            }
            if run.contains_key(&u.tag) {
                flush(&mut run);
            }
            let tv = self.finish(w, &u.tag, Some(&u.value), &mut fallback_ts);
            run.insert(u.tag, tv);
            written += 1;
        }
        flush(&mut run);
        if unknown > 0 {
            debug!(channel = %w.channel, device = %self.id, count = unknown, "device.push_unknown_tag");
        }
        self.counts.push().0.inc_by(written);
        written as usize
    }

    /// Take what the driver pushed so far and write it. Called by the pump and, before its own write, by a
    /// cycle.
    fn drain_pushes(&self, w: &Shared) -> usize {
        let Some(push) = &self.push else { return 0 };
        let _order = lock(&push.drain);
        let items = push.queue.take();
        self.apply_pushes(w, items)
    }

    /// The current connection delivers no more: what its sink already took is written, then the sink is
    /// closed, so a late notification of an abandoned session can never follow a `bad_comm` or mix with the
    /// next session's values.
    fn end_subscription(&self, st: &mut RunnerState, w: &Shared) {
        let Some(push) = &self.push else { return };
        {
            let _order = lock(&push.drain);
            let rest = push.queue.shut();
            self.apply_pushes(w, rest);
        }
        *lock(&push.live) = None;
        for blocks in st.fallback.iter_mut() {
            blocks.clear();
        }
        if st.sub.take().is_some() {
            METRICS.push_subscribed_tags.with_label_values(&[&self.id]).set(0);
            debug!(channel = %w.channel, device = %self.id, "device.subscription_ended");
        }
    }

    /// Ask the driver to subscribe, on a connection that was just opened. `Ok(None)`: the subscription is
    /// established (or the device has none to make). `Ok(Some(reason))`: the connection is not usable; the
    /// caller closes it.
    async fn subscribe(&self, st: &mut RunnerState, w: &Shared) -> Result<Option<String>, Unsupported> {
        let Some(push) = &self.push else { return Ok(None) };
        if !self.polled.load(Ordering::SeqCst) {
            return Ok(None); // no poll loop, no pump: `read_once()` reads the subscribed blocks instead
        }
        self.end_subscription(st, w);
        let request = SubscribeRequest {
            groups: self
                .sub_blocks
                .iter()
                .zip(&self.rates_ms)
                .filter(|(blocks, _)| !blocks.is_empty())
                .map(|(blocks, rate_ms)| SubscribeGroup { rate_ms: *rate_ms, blocks: blocks.clone() })
                .collect(),
        };
        let budget = Duration::from_secs_f64(self.safety_s)
            + self.sub_blocks.iter().flatten().map(|b| self.read_budget(b)).sum::<Duration>();
        let sink = push.queue.open();
        let t0 = mono();
        let res = {
            let drv = st.driver.as_mut().expect("a connected device has a driver");
            let _wire = w.request(&self.device, st.fenced).await;
            tokio::time::timeout(budget, drv.subscribe(&request, sink)).await
        };
        let outcome = match res {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(DriverError::NotImplemented(why))) => Subscribed {
                refused: request.tags().map(|t| (t.clone(), why.clone())).collect(),
                keepalive: None,
                service_in: None,
            },
            Ok(Err(e)) => {
                self.end_subscription(st, w);
                return Ok(Some(format!("subscribe failed: {}", e.describe())));
            }
            Err(_) => {
                self.end_subscription(st, w);
                return Ok(Some("subscribe failed: no answer within the safety timeout".into()));
            }
        };
        let writer = self.ensure_registered(w);
        let mut live_tags: Vec<TagIndex> = Vec::new();
        let mut live: Vec<usize> = vec![0; self.sub_blocks.len()];
        let drv = st.driver.as_ref().expect("a connected device has a driver");
        let mut fallback: Vec<Vec<BlockRef>> = vec![Vec::new(); self.sub_blocks.len()];
        for (g, blocks) in self.sub_blocks.iter().enumerate() {
            let mut polled: Vec<&Tag> = Vec::new();
            for name in blocks.iter().flat_map(|b| b.tags()) {
                if !outcome.refused.contains_key(name) {
                    live[g] += 1;
                    live_tags.extend(writer.index_of(name));
                } else if !st.sub_rejected.contains(name) {
                    polled.extend(writer.index_of(name).and_then(|i| self.tag_at(i)));
                }
            }
            if !polled.is_empty() {
                // pure: the driver plans the refused tags as it plans any tag; the worker polls the blocks
                fallback[g] = drv.plan(&polled).blocks;
            }
        }
        let live_total: usize = live.iter().sum();
        let ms = round1((mono() - t0) * 1000.0);
        if !request.groups.is_empty() {
            info!(channel = %w.channel, device = %self.id, subscribed = live_total, refused = outcome.refused.len(),
                  ms, "device.subscribed");
        }
        if !outcome.refused.is_empty() && st.last_refused.as_ref() != Some(&outcome.refused) {
            let first: Vec<String> = outcome.refused.iter().take(20).map(|(t, why)| format!("{t}: {why}")).collect();
            warn!(channel = %w.channel, device = %self.id, count = outcome.refused.len(), tags = ?first,
                  "device.subscribe_refused; polling these tags");
        }
        st.last_refused = Some(outcome.refused.clone());
        let keepalive_s = outcome.keepalive.map(|k| k.as_secs_f64());
        *lock(&push.live) = Some(Live { tags: live_tags, keepalive_s });
        st.fallback = fallback;
        let service_due = outcome.service_in.map(|d| mono() + d.as_secs_f64().max(MIN_SERVICE_S));
        st.sub =
            Some(SubState { refused: outcome.refused, live, live_total, keepalive_s, service_due, served_last: false });
        METRICS.push_subscribed_tags.with_label_values(&[&self.id]).set(live_total as i64);
        Ok(None)
    }

    /// Why the subscription of the current connection delivers no more, if it does not.
    fn sub_dead(&self, st: &RunnerState) -> Option<String> {
        let push = self.push.as_ref()?;
        let sub = st.sub.as_ref()?;
        if st.driver.as_ref().is_some_and(|d| d.reports_connection() && !d.connected()) {
            return Some("subscription lost: the connection closed".into());
        }
        if let Some(reason) = push.queue.lost() {
            return Some(format!("subscription lost: {reason}"));
        }
        match (sub.keepalive_s, push.queue.silent_for()) {
            (Some(limit), Some(silent)) if silent > limit => {
                Some(format!("subscription lost: no keep-alive for {silent:.1} s"))
            }
            _ => None,
        }
    }

    /// Before a cycle of the poll loop of a device with a push sink: a dead subscription is dropped, and a
    /// missing connection or subscription is made (one attempt, inside the backoff, as a read would).
    /// `Ok(Some(reason))`: the device is not connected.
    async fn supervise(&self, st: &mut RunnerState, w: &Shared, force: bool) -> Result<Option<String>, Unsupported> {
        if st.connected {
            let dead = match &st.sub {
                Some(_) => self.sub_dead(st),
                // connected by a `read_once()` before the poll loop existed: connect again, subscribing
                None => Some("no subscription on this connection yet".to_string()),
            };
            if let Some(reason) = dead {
                if st.sub.is_some() {
                    self.counts.request("conn_error");
                    info!(channel = %w.channel, device = %self.id, reason = %reason, "device.subscription_lost");
                }
                self.drop_conn(st, w, &reason).await;
            }
        }
        if !st.connected {
            return self.connect(st, w, force).await;
        }
        Ok(None)
    }

    /// A subscribed tag is as fresh as its subscription: while that shows signs of life, each tag it
    /// delivers counts as read now (ADR-0006's "no good read within 3 x rate", D-326 and D-460).
    fn refresh_subscribed(&self, reg: &Registered, now: Timestamp) {
        let Some(push) = &self.push else { return };
        let live = lock(&push.live);
        let Some(live) = live.as_ref() else { return };
        if push.queue.lost().is_some() {
            return;
        }
        match (live.keepalive_s, push.queue.silent_for()) {
            (_, None) => return,
            (Some(limit), Some(silent)) if silent > limit => return,
            _ => {}
        }
        let mut read_at = lock(&reg.read_at);
        for &i in &live.tags {
            let i = i as usize;
            if read_at.len() <= i {
                read_at.resize(i + 1, None);
            }
            read_at[i] = Some(now);
        }
    }

    /// The pump: writes what the driver pushes as it arrives. It holds neither the device's state lock nor
    /// the wire lock.
    async fn pump(self: Arc<Self>, w: Arc<Shared>) {
        let Some(push) = &self.push else { return };
        loop {
            push.queue.changed().await;
            match std::panic::catch_unwind(AssertUnwindSafe(|| self.drain_pushes(&w))) {
                Ok(0) => {}
                Ok(_) => w.notify(&self.id),
                Err(_) => {
                    METRICS.driver_panics.with_label_values(&[&self.id]).inc();
                    tracing::error!(channel = %w.channel, device = %self.id, "device.push_error");
                }
            }
            if push.queue.lost().is_some() || push.queue.service_wanted() {
                self.wake.notify_one(); // the poll loop reconnects, or services the subscription, at once
            }
        }
    }

    // --- connection ---------------------------------------------------------------

    fn ensure_driver<'a>(&self, st: &'a mut RunnerState, w: &Shared) -> Result<&'a mut Box<dyn Driver>, Unsupported> {
        if st.driver.is_none() {
            let drv = (w.factory)(&st.paths.device(&self.device))
                .map_err(|e| Unsupported(format!("cannot create driver: {e}")))?;
            st.driver = Some(drv);
        }
        Ok(st.driver.as_mut().expect("driver just set"))
    }

    /// One connect attempt. Ok(None) when connected, Ok(Some(reason)) when not.
    async fn connect(&self, st: &mut RunnerState, w: &Shared, force: bool) -> Result<Option<String>, Unsupported> {
        let now = mono();
        if !force && st.backoff.pending(now) {
            return Ok(Some(format!(
                "{} (next attempt in {:.1} s)",
                st.connect_error.as_deref().unwrap_or("connect failed"),
                st.backoff.remaining(now)
            )));
        }
        let fenced = st.fenced;
        self.end_subscription(st, w); // a driver's connect() drops its previous session
        st.paths.connecting();
        // D-781: without its local address the device is not connected at all, rather than over another route
        let unbound = crate::net::bind_address(&self.device.params)
            .ok()
            .flatten()
            .and_then(|a| crate::net::bind_problem(a, &st.paths.active().host).map(|why| (a, why)));
        let drv = self.ensure_driver(st, w)?;
        let (budget, limit) = connect_limit(&self.device, drv.connect_timeout());
        let t0 = mono();
        let res = if let Some((address, why)) = &unbound {
            if !st.bind_failed {
                error!(channel = %w.channel, device = %self.id, address = %address, error = %why, reason = "unreachable",
                       "channel.bind_failed");
            }
            Ok(Err(DriverError::ConnectionLost(why.clone())))
        } else {
            let _wire = w.request(&self.device, fenced).await;
            tokio::time::timeout(budget, drv.connect()).await
        };
        st.bind_failed = unbound.is_some();
        let mut reason = match res {
            Ok(Ok(())) => None,
            Ok(Err(DriverError::NotImplemented(m))) => {
                return Err(Unsupported(DriverError::NotImplemented(m).describe()));
            }
            Ok(Err(e)) => Some(e.describe()),
            Err(_) if limit == ConnectLimit::Explicit => {
                Some(format!("no answer within the connect timeout ({} ms)", budget.as_millis()))
            }
            Err(_) => Some("no answer within the safety timeout".to_string()),
        };
        if reason.is_none() && st.paths.connected() {
            // before anything is read over this path: a write must not rest on what another PLC said (D-767)
            self.registered(w).writer.forget_reads();
        }
        if reason.is_none() {
            // a connection that cannot carry the device's subscription is a failed connect
            reason = self.subscribe(st, w).await?;
        }
        let ms = round1((mono() - t0) * 1000.0);
        if let Some(reason) = reason {
            let err = format!("connect failed: {reason}");
            st.last_connect_failed = true;
            st.connect_error = Some(err.clone());
            self.counts.request("conn_error");
            let delay = st.backoff.failure(mono());
            self.close_driver(st, w).await;
            debug!(channel = %w.channel, device = %self.id, error = %reason, retry_in_s = delay, ms, "device.connect_failed");
            if st.link_up {
                st.link_up = false;
                warn!(channel = %w.channel, device = %self.id, error = %reason, "device.disconnected");
            }
            self.next_path(st, w, &err);
            if st.paths.fresh {
                st.backoff.retry_at = None;
            }
            self.refresh_status(st, w);
            return Ok(Some(err));
        }
        st.connected = true;
        st.last_connect_failed = false;
        st.connect_error = None;
        st.backoff.reset();
        if !st.link_up {
            st.link_up = true;
            let at = st.paths.active();
            // the address the driver reached: the host name is resolved at every connect (D-781)
            let address = st.driver.as_ref().and_then(|d| d.peer_address()).map(tracing::field::display);
            info!(channel = %w.channel, device = %self.id, host = %at.host, port = at.port, address, ms, "device.connected");
        } else {
            debug!(channel = %w.channel, device = %self.id, ms, "device.reconnected");
        }
        self.refresh_status(st, w);
        Ok(None)
    }

    /// The device was not reached over the path in use: the next connect goes over the next one (DEV-18, D-767). The driver of a
    /// path is built for its address, so there is never more than one connection.
    fn next_path(&self, st: &mut RunnerState, w: &Shared, reason: &str) {
        let Some((from, to)) = st.paths.next() else { return };
        st.driver = None;
        METRICS.device_path_switches.with_label_values(&[&self.id]).inc();
        warn!(channel = %w.channel, device = %self.id, from = %from, to = %to, error = %reason, "device.path_switched");
    }

    async fn drop_conn(&self, st: &mut RunnerState, w: &Shared, reason: &str) {
        if st.connected {
            debug!(channel = %w.channel, device = %self.id, reason, "device.connection_dropped");
        }
        st.connected = false;
        self.close_driver(st, w).await;
    }

    async fn close_driver(&self, st: &mut RunnerState, w: &Shared) {
        self.end_subscription(st, w);
        let Some(drv) = st.driver.as_mut() else { return };
        let _wire = w.wire.close(Duration::from_secs_f64(self.safety_s)).await;
        if tokio::time::timeout(Duration::from_secs_f64(self.safety_s), drv.close()).await.is_err() {
            debug!(channel = %w.channel, device = %self.id, "device.close_failed");
        }
    }

    // --- one block ----------------------------------------------------------------

    fn count(&self, w: &Shared, result: &str, block: &BlockRef, t0: f64, attempt: usize, error: Option<&str>) {
        self.counts.request(result);
        debug!(channel = %w.channel, device = %self.id, block = %block.describe(), result, attempt = attempt + 1,
               ms = round1((mono() - t0) * 1000.0), error = error.unwrap_or(""), "device.request");
    }

    async fn read_block(
        &self,
        st: &mut RunnerState,
        w: &Shared,
        block: &BlockRef,
        mut force_connect: bool,
    ) -> Result<BlockResult, Unsupported> {
        let attempts = (self.device.retries.max(0) + 1) as usize;
        let mut attempt = 0usize;
        let mut fresh = false;
        let mut last_error = "no attempt made".to_string();
        while attempt < attempts {
            if let Some(drv) = st.driver.as_ref() {
                if st.connected && !drv.connected() && (attempt > 0 || drv.reports_connection()) {
                    // The driver closed its socket (close_on_timeout, or the peer closed it).
                    // Reopen at once: no retry used, no backoff.
                    st.connected = false;
                    debug!(channel = %w.channel, device = %self.id, block = %block.describe(), attempt = attempt + 1, "device.reopen");
                }
            }
            if !st.connected {
                let err = self.connect(st, w, force_connect).await?;
                force_connect = false;
                if let Some(err) = err {
                    return Ok(BlockResult::err(Kind::ConnDown, err));
                }
                fresh = true;
            }
            let budget = self.read_budget(block);
            let t0 = mono();
            let res = {
                let drv = st.driver.as_mut().expect("connected implies a driver");
                let _wire = w.request(&self.device, st.fenced).await;
                tokio::time::timeout(budget, drv.read(block.as_ref())).await
            };
            match res {
                Ok(Ok(values)) => {
                    self.count(w, "ok", block, t0, attempt, None);
                    return Ok(BlockResult { kind: Kind::Ok, values, error: None });
                }
                Ok(Err(e @ DriverError::BlockConfig(_))) => {
                    let text = e.to_string();
                    self.count(w, "bad_config", block, t0, attempt, Some(&text));
                    return Ok(BlockResult::err(
                        Kind::BadConfig,
                        format!("{}: rejected: {}", block.describe(), e.describe()),
                    ));
                }
                Ok(Err(e @ DriverError::ConnectionLost(_))) => {
                    self.count(w, "conn_error", block, t0, attempt, Some(&e.to_string()));
                    last_error = format!("connection lost: {}", e.describe());
                    self.drop_conn(st, w, &last_error).await;
                    if fresh {
                        return Ok(BlockResult::err(Kind::ConnDown, last_error));
                    }
                    continue; // the old connection was dead: reconnect, same attempt
                }
                Ok(Err(e @ DriverError::Comm(_))) => {
                    self.count(w, "timeout", block, t0, attempt, Some(&e.to_string()));
                    last_error = format!("{}: {}", block.describe(), e.describe());
                }
                Ok(Err(e @ DriverError::NotImplemented(_))) => return Err(Unsupported(e.describe())),
                Ok(Err(e @ DriverError::Other(_))) => {
                    self.count(w, "error", block, t0, attempt, Some(&e.describe()));
                    last_error = format!("{}: {}", block.describe(), e.describe());
                }
                Err(_) => {
                    self.count(w, "timeout", block, t0, attempt, Some("safety-net timeout"));
                    last_error = format!("{}: no answer within the safety timeout", block.describe());
                    self.drop_conn(st, w, &last_error).await;
                }
            }
            attempt += 1;
            fresh = false;
        }
        Ok(BlockResult::err(Kind::Comm, last_error))
    }

    /// One `read_many` for a driver that packs blocks (`supports_batch`): the values of the blocks
    /// that came back good, `None` for every other block (they take the single-block path with its
    /// retries, reconnect and error classification). Nothing is read when the driver has no live
    /// connection yet: the first cycle connects through the single-block path.
    async fn read_batch(
        &self,
        st: &mut RunnerState,
        w: &Shared,
        blocks: &[BlockRef],
    ) -> Vec<Option<HashMap<String, TagValue>>> {
        let mut out: Vec<Option<HashMap<String, TagValue>>> = vec![None; blocks.len()];
        let Some(drv) = st.driver.as_mut() else { return out };
        if blocks.len() < 2 || !st.connected || !drv.supports_batch() || !drv.connected() {
            return out;
        }
        let budget: Duration = blocks.iter().map(|b| self.read_budget(b)).sum();
        let t0 = mono();
        let refs: Vec<&dyn crate::driver::Block> = blocks.iter().map(|b| b.as_ref()).collect();
        let res = {
            let _wire = w.request(&self.device, st.fenced).await;
            tokio::time::timeout(budget, drv.read_many(&refs)).await
        };
        let Ok(results) = res else { return out }; // the single-block path hits its own timeouts
        for (i, r) in results.into_iter().enumerate().take(blocks.len()) {
            if let Ok(values) = r {
                self.count(w, "ok", &blocks[i], t0, 0, None);
                out[i] = Some(values);
            }
        }
        out
    }

    /// Driver result -> store values: scaling, missing tags, default source_ts.
    fn postprocess(
        &self,
        w: &Shared,
        block: &BlockRef,
        result: &HashMap<String, TagValue>,
        sink: Sink,
    ) -> IndexMap<String, TagValue> {
        let mut out = IndexMap::new();
        let mut fallback_ts: Option<Timestamp> = None;
        for name in block.tags() {
            out.insert(name.clone(), self.finish_to(w, name, result.get(name), &mut fallback_ts, sink));
        }
        out
    }

    /// One value as a driver gave it -> the value the store takes, for a polled and a pushed value alike:
    /// a missing value or a good one without a value is `bad_decode`, a bad one keeps its quality, a good
    /// one is scaled and gets `source_ts` (the driver's, else the clock's, once per batch).
    fn finish(&self, w: &Shared, name: &str, tv: Option<&TagValue>, fallback_ts: &mut Option<Timestamp>) -> TagValue {
        self.finish_to(w, name, tv, fallback_ts, Sink::Device)
    }

    /// [`finish`](Self::finish) for a value that goes to `sink`: a dynamic tag is never scaled, whatever a configured tag of
    /// the same name says.
    fn finish_to(
        &self,
        w: &Shared,
        name: &str,
        tv: Option<&TagValue>,
        fallback_ts: &mut Option<Timestamp>,
        sink: Sink,
    ) -> TagValue {
        let Some(tv) = tv else { return TagValue::bad(Quality::BadDecode, None) };
        let Some(value) = tv.value.as_ref().filter(|_| tv.quality == Quality::Good) else {
            let quality = if tv.quality == Quality::Good { Quality::BadDecode } else { tv.quality };
            return TagValue::bad(quality, tv.source_ts);
        };
        let mut value = value.clone();
        let tag = if sink == Sink::Device { self.tag(w, name) } else { None };
        if let Some(scale) = tag.and_then(|t| t.scale.as_ref()) {
            match scale_value(scale, &value) {
                Ok(v) => value = v,
                Err(e) => {
                    debug!(channel = %w.channel, device = %self.id, tag = %name, error = %e, "device.scale_error");
                    return TagValue::bad(Quality::BadDecode, tv.source_ts);
                }
            }
        }
        let ts = tv.source_ts.unwrap_or_else(|| *fallback_ts.get_or_insert_with(|| w.clock()));
        TagValue::good(value, ts)
    }

    // --- one cycle ----------------------------------------------------------------

    /// `group` is the rate group whose period this cycle is (the poll loop); `None` for a cycle outside the
    /// schedule (`read_once`). With a group, a device that uses the push path first has its connection and
    /// subscription looked after, and the group's subscribed tags take part in the outcome.
    #[allow(clippy::too_many_arguments)]
    async fn cycle(
        &self,
        st: &mut RunnerState,
        w: &Shared,
        blocks: &[BlockRef],
        group: Option<usize>,
        probe: bool,
        mut force_connect: bool,
        sink: Sink,
    ) -> Result<Outcome, Unsupported> {
        st.fenced = w.fenced();
        let mut values: IndexMap<String, TagValue> = IndexMap::new();
        let mut any_ok = false;
        let mut comm_failed = false;
        let mut errors: Vec<String> = Vec::new();
        let mut down: Option<String> = None;
        if group.is_some() && self.push.is_some() {
            down = self.supervise(st, w, force_connect).await?;
            force_connect = false;
        }
        if let Some(error) = &down {
            // not connected: as a failed connect before the first block, no request is sent
            comm_failed = true;
            self.counts.failed_reads.inc();
            errors.push(error.clone());
            for name in blocks.iter().flat_map(|b| b.tags()) {
                values.insert(name.clone(), TagValue::bad(Quality::BadComm, None));
            }
        }
        let read: &[BlockRef] = if down.is_some() { &[] } else { blocks };
        let mut batched = self.read_batch(st, w, read).await;
        // a channel keeps its turn in its group while the cycle has more to ask (D-768)
        let last = batched.iter().rposition(Option::is_none);
        let mut more = w.wire.more();
        for (i, block) in read.iter().enumerate() {
            if last.is_none_or(|last| i >= last) {
                more = None;
            }
            let res = match batched[i].take() {
                Some(values) => BlockResult { kind: Kind::Ok, values, error: None },
                None => self.read_block(st, w, block, force_connect).await?,
            };
            force_connect = false;
            match res.kind {
                Kind::Ok => {
                    any_ok = true;
                    values.extend(self.postprocess(w, block, &res.values, sink));
                }
                Kind::BadConfig => {
                    Self::disable_block(st, block);
                    let error = res.error.unwrap_or_else(|| "block rejected".into());
                    warn!(channel = %w.channel, device = %self.id, block = %block.describe(), error = %error, "device.block_rejected");
                    errors.push(error);
                    for name in block.tags() {
                        values.insert(name.clone(), TagValue::bad(Quality::BadConfig, None));
                    }
                }
                Kind::Comm | Kind::ConnDown => {
                    comm_failed = true;
                    self.counts.failed_reads.inc();
                    errors.push(res.error.unwrap_or_else(|| "communication failed".into()));
                    let abort = res.kind == Kind::ConnDown || (probe && !any_ok);
                    let failed: &[BlockRef] = if abort { &read[i..] } else { std::slice::from_ref(block) };
                    for b in failed {
                        for name in b.tags() {
                            values.insert(name.clone(), TagValue::bad(Quality::BadComm, None));
                        }
                    }
                    if abort {
                        break;
                    }
                }
            }
        }
        drop(more);
        if let Some(g) = group.filter(|g| self.has_sub(*g)) {
            match &st.sub {
                // a live subscription is this group's good "read"
                Some(sub) if sub.live[g] > 0 => any_ok = true,
                Some(_) => {}
                None => {
                    // no connection, so no subscription: the group's subscribed tags are bad_comm, like the
                    // tags of a block that could not be read
                    if !comm_failed {
                        comm_failed = true;
                        self.counts.failed_reads.inc();
                        errors.push("the subscription is down: not connected".into());
                    }
                    for name in self.sub_blocks[g].iter().flat_map(|b| b.tags()) {
                        values.entry(name.clone()).or_insert_with(|| TagValue::bad(Quality::BadComm, None));
                    }
                }
            }
        }
        // what the driver pushed until now goes first: it is older than what this cycle read
        self.drain_pushes(w);
        if !values.is_empty() {
            // a dynamic cycle writes the slot of the dynamic tags (nothing is written when the set changed meanwhile and
            // the slot is gone: the next cycle is of the new set)
            let held; // keeps the dynamic slot's registration alive while it is written
            let registered: Option<&Registered> = match sink {
                Sink::Device => Some(self.registered(w)),
                Sink::Dynamic => {
                    held = self.dynamic.as_ref().and_then(DynRun::registered);
                    held.as_deref()
                }
            };
            if let Some(registered) = registered {
                if self.push.is_some() || st.driver.as_ref().is_some_and(|d| d.stale_by_read_time()) {
                    // before the update, so that expiry never sees the new value without its read time
                    registered.note_read(&values, w.clock());
                }
                registered.writer.update(&values);
            }
        }
        let now = mono();
        if any_ok {
            st.paths.read();
        }
        let (outcome, event) = if any_ok {
            (Outcome::Good, st.health.record_good(now, w.clock()))
        } else if comm_failed {
            (Outcome::Failed, st.health.record_failure(now, w.clock()))
        } else {
            (Outcome::Neutral, None)
        };
        if let Some(last) = errors.last() {
            st.last_error = Some(last.clone());
        } else if any_ok {
            st.last_error = None;
        }
        self.on_event(st, w, event).await;
        if outcome == Outcome::Failed && self.device.scan_mode == ScanMode::Demand && st.paths.worked {
            // it is never demoted (D-769), so a read that fails is what ends a path that connects (D-767)
            self.drop_conn(st, w, "a read on demand failed").await;
            self.next_path(st, w, &errors.pop().unwrap_or_default());
        }
        self.refresh_status(st, w);
        Ok(outcome)
    }

    async fn on_event(&self, st: &mut RunnerState, w: &Shared, event: Option<HealthEvent>) {
        let Some(event) = event else { return };
        METRICS.device_state.with_label_values(&[&self.id]).set(st.health.state.code());
        let err = st.last_error.clone().unwrap_or_default();
        match event {
            HealthEvent::Demoted => warn!(channel = %w.channel, device = %self.id,
                after_failed_cycles = st.health.consecutive_failures, for_ms = self.device.demote_for_ms,
                error = %err, "device.demoted"),
            HealthEvent::Redemoted => debug!(channel = %w.channel, device = %self.id,
                for_ms = self.device.demote_for_ms, error = %err, "device.probe_failed"),
            HealthEvent::Resumed => info!(channel = %w.channel, device = %self.id, "device.resumed"),
            HealthEvent::Ok => info!(channel = %w.channel, device = %self.id, "device.ok"),
            HealthEvent::Offline => warn!(channel = %w.channel, device = %self.id, error = %err, "device.offline"),
        }
        if matches!(event, HealthEvent::Demoted | HealthEvent::Redemoted) {
            self.drop_conn(st, w, "demoted").await;
            // after a failed connect the path has been changed already
            if st.paths.worked {
                self.next_path(st, w, &format!("demoted: {err}"));
            }
            if st.paths.fresh {
                st.health.demoted_until = Some(mono());
            }
        }
        self.wake.notify_one();
    }

    fn mark_unsupported(&self, st: &mut RunnerState, w: &Shared, reason: String) {
        *lock(&self.unsupported) = Some(reason.clone());
        self.polled.store(false, Ordering::SeqCst);
        self.end_subscription(st, w);
        st.last_error = Some(reason.clone());
        st.connected = false;
        warn!(channel = %w.channel, device = %self.id, error = %reason, "device.unsupported");
        self.refresh_status(st, w);
    }

    // --- loops --------------------------------------------------------------------

    async fn sleep(&self, delay: f64) {
        // a change of the dynamic tags wakes the loop too: a tag a client just asked for is read now
        let dynamic = async {
            match &self.dynamic {
                Some(d) => d.notify.notified().await,
                None => std::future::pending().await,
            }
        };
        let client = async {
            match &self.client {
                Some(c) => c.notify.notified().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.wake.notified() => {}
            _ = dynamic => {}
            _ = client => {}
            _ = tokio::time::sleep(Duration::from_secs_f64(delay.max(0.0))) => {}
        }
    }

    // --- dynamic tags (TAG-13, D-650) -----------------------------------------------

    /// Plan the dynamic tags again when the wanted set moved: a store slot with the keys as its layout (values carry over by
    /// name), and the driver's blocks for them, planned alone (pure, no wire). Under the state lock, so a cycle never sees
    /// half of it. `Ok(true)`: the set changed and the slot is due now.
    fn dyn_replan(&self, st: &mut RunnerState, w: &Shared) -> Result<bool, Unsupported> {
        let Some(dynamic) = &self.dynamic else { return Ok(false) };
        let (version, specs) = dynamic.reg.snapshot(&self.id);
        if version == dynamic.seen.load(Ordering::SeqCst) {
            return Ok(false);
        }
        if specs.is_empty() && dynamic.registered().is_none() {
            // nothing wanted and no slot yet: the slot appears with the first tag
            dynamic.seen.store(version, Ordering::SeqCst);
            return Ok(false);
        }
        let layout = TagLayout::new(crate::dynamic::slot_name(&self.id), specs.iter().map(|s| s.key.clone()));
        let writer = w.store.register_layout(layout);
        let tags: Vec<Tag> = specs.iter().map(|s| s.tag()).collect();
        let refs: Vec<&Tag> = tags.iter().collect();
        let plan =
            if refs.is_empty() { crate::driver::Plan::default() } else { self.ensure_driver(st, w)?.plan(&refs) };
        if !plan.invalid.is_empty() {
            // the registry only holds what the planner accepted: this is a planner that changed its mind (the device was
            // edited); the tags are marked and never go on the wire
            let bad = TagValue::bad(Quality::BadConfig, None);
            writer.update(plan.invalid.keys().map(|n| (n, &bad)));
        }
        st.dyn_blocks = plan.blocks;
        let rate_s = dynamic.rate_s;
        let max_age =
            writer.layout().names().enumerate().map(|(i, _)| (i as TagIndex, STALE_FACTOR * rate_s)).collect();
        // when each tag was last read, by name, from the registration this one replaces
        let carried: Vec<Option<Timestamp>> = match dynamic.registered() {
            Some(old) => {
                let old_at = lock(&old.read_at);
                writer
                    .layout()
                    .names()
                    .map(|n| old.writer.index_of(n).and_then(|i| old_at.get(i as usize).copied().flatten()))
                    .collect()
            }
            None => Vec::new(),
        };
        *lock(&dynamic.registered) =
            Some(Arc::new(Registered { writer, max_age: StdMutex::new(max_age), read_at: StdMutex::new(carried) }));
        dynamic.seen.store(version, Ordering::SeqCst);
        debug!(channel = %w.channel, device = %self.id, tags = specs.len(), blocks = st.dyn_blocks.len(), "device.dynamic_planned");
        Ok(true)
    }

    async fn poll_loop(self: Arc<Self>, w: Arc<Shared>) {
        let mut rates: Vec<(usize, f64)> = {
            let st = self.state.lock().await;
            self.rates_s
                .iter()
                .enumerate()
                .filter(|(i, _)| st.groups.get(*i).is_some_and(|g| !g.is_empty()) || self.has_sub(*i))
                .map(|(i, r)| (i, *r))
                .collect()
        };
        if let Some(d) = &self.dynamic {
            // a device with nothing configured has no first cycle to wait for (readiness, D-075)
            if rates.is_empty() {
                self.first_cycle_done.store(true, Ordering::SeqCst);
            }
            rates.push((d.slot, d.rate_s));
        }
        let mut sched = {
            let mut rng = lock(&w.rng);
            DeviceSchedule::new(&rates, mono(), w.opts.start_jitter, &mut *rng)
        };
        while !sched.is_empty() {
            let step = AssertUnwindSafe(self.poll_step(&w, &mut sched)).catch_unwind().await;
            match step {
                Ok(Ok(())) => {}
                Ok(Err(Unsupported(reason))) => {
                    let mut st = self.state.lock().await;
                    self.mark_unsupported(&mut st, &w, reason);
                    return;
                }
                Err(panic) => {
                    let text = panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_else(|| "panic".into());
                    {
                        let mut st = self.state.lock().await;
                        st.last_error = Some(format!("internal error: {text}"));
                        self.refresh_status(&st, &w);
                    }
                    crate::metrics::METRICS.driver_panics.with_label_values(&[&self.id]).inc();
                    tracing::error!(channel = %w.channel, device = %self.id, error = %text, "device.loop_error");
                    tokio::time::sleep(Duration::from_secs_f64(LOOP_ERROR_PAUSE_S)).await;
                }
            }
        }
        warn!(channel = %w.channel, device = %self.id, reason = "no readable blocks left", "device.idle");
    }

    async fn poll_step(self: &Arc<Self>, w: &Arc<Shared>, sched: &mut DeviceSchedule) -> Result<(), Unsupported> {
        let client_wait = self.client_step(w, sched).await;
        let now = mono();
        if let Some(d) = &self.dynamic {
            // the set of dynamic tags moved: plan it, and read it now
            if d.reg.version(&self.id) != d.seen.load(Ordering::SeqCst) {
                let mut st = self.state.lock().await;
                if self.dyn_replan(&mut st, w)? {
                    sched.set_due(d.slot, now);
                }
            }
        }
        let slot = sched.due().expect("schedule not empty");
        let mut wait = slot.next_due - now;
        // Seconds until the driver wants its subscription serviced (D-492); only while it is connected, not
        // demoted and its subscription is the live one.
        let mut service_in: Option<f64> = None;
        let mut served_last = false;
        {
            let st = self.state.lock().await;
            if st.health.state == State::Demoted {
                let backoff = if st.connected { 0.0 } else { st.backoff.remaining(now) };
                wait = wait.max(st.health.demoted_remaining(now)).max(backoff);
            } else if st.connected {
                if let Some(sub) = &st.sub {
                    service_in = sub.service_due.map(|d| d - now);
                    served_last = sub.served_last;
                    if self.push.as_ref().is_some_and(|p| p.queue.service_wanted()) {
                        service_in = Some(0.0); // the driver asked for the wire now (`PushSink::request_service`)
                    }
                }
            }
        }
        // A due service call goes before a scan, except right after one: the two alternate, so a driver that
        // keeps asking for the wire cannot starve the scans, and a scan that overruns cannot starve a renewal.
        if service_in.is_some_and(|s| s <= 0.0) && !(wait <= 0.0 && served_last) {
            return self.service_step(w, self.group_of(slot.index)).await;
        }
        if let Some(s) = service_in {
            wait = wait.min(s.max(0.0));
        }
        if let Some(s) = client_wait {
            wait = wait.min(s); // more than 0: it never makes a scan due
        }
        if wait > 0.0 {
            if self.push.as_ref().is_some_and(|p| p.queue.lost().is_some()) {
                // The driver says its subscription is gone: look after it now instead of at the next cycle.
                // Nothing is read and the schedule is not touched; a reconnect that fails marks the tags.
                let mut st = self.state.lock().await;
                if st.health.state != State::Demoted {
                    let group =
                        (0..self.sub_blocks.len()).find(|g| self.has_sub(*g)).unwrap_or(self.group_of(slot.index));
                    self.cycle(&mut st, w, &[], Some(group), false, false, Sink::Device).await?;
                    drop(st);
                    w.notify(&self.id);
                    return Ok(());
                }
            }
            self.sleep(wait).await;
            return Ok(());
        }
        if w.fenced() {
            // a node that lost its lease (or woke from a freeze) asks nothing of a PLC until the pair says it may
            self.sleep(0.05).await;
            return Ok(());
        }
        let mut st = self.state.lock().await;
        if st.health.state == State::Demoted && !st.health.probe_due(mono()) {
            return Ok(()); // a read_once() demoted the device while we waited
        }
        if let Some(sub) = st.sub.as_mut() {
            sub.served_last = false;
        }
        let probe = st.health.state == State::Demoted;
        let dynamic_slot = self.dynamic.as_ref().is_some_and(|d| d.slot == slot.index);
        let mut blocks = if dynamic_slot { st.dyn_blocks.clone() } else { Self::cycle_blocks(&st, slot.index) };
        let started = mono();
        if let Some(client) = &self.client {
            blocks = client.ready(blocks, started);
        }
        if dynamic_slot {
            return self.dynamic_cycle(st, w, sched, &slot, blocks, probe, started).await;
        }
        self.cycle(&mut st, w, &blocks, Some(slot.index), probe, false, Sink::Device).await?;
        self.client_read(w, slot.index, slot.rate_s, &blocks, started);
        let ended = mono();
        let cycle_ms = round1((ended - started) * 1000.0);
        st.cycle_ms = Some(cycle_ms);
        self.first_cycle_done.store(true, Ordering::SeqCst);
        observe_cycle(&self.id, ended - started);
        let overrun = sched.complete(slot.index, started, ended);
        lock(&self.stats).add(cycle_ms, overrun, st.health.state == State::Ok);
        if overrun {
            self.counts.overruns.inc();
            debug!(channel = %w.channel, device = %self.id, rate_ms = (slot.rate_s * 1000.0).round(), cycle_ms, "device.overrun");
        }
        if self.group_idle(&st, slot.index) {
            sched.remove(slot.index);
        }
        self.refresh_status(&st, w);
        drop(st);
        w.notify(&self.id);
        Ok(())
    }

    /// The rate group whose subscription a schedule slot looks after: the slot's own, and for a slot after the rate groups (of
    /// the dynamic tags, or of a rate the clients ask for) the first group that has one.
    fn group_of(&self, slot: usize) -> usize {
        if slot < self.sub_blocks.len() {
            return slot;
        }
        (0..self.sub_blocks.len()).find(|g| self.has_sub(*g)).unwrap_or(slot)
    }

    /// The cycle of the dynamic tags' slot: read their blocks and write the dynamic store slot. It is a cycle of the device
    /// like any other for its health (a failed read counts, a good one clears), and none for its statistics: the device's
    /// own cycle time, cycle count and readiness are those of its configured tags.
    #[allow(clippy::too_many_arguments)]
    async fn dynamic_cycle(
        &self,
        mut st: tokio::sync::MutexGuard<'_, RunnerState>,
        w: &Shared,
        sched: &mut DeviceSchedule,
        slot: &crate::scheduler::GroupSlot,
        blocks: Vec<BlockRef>,
        probe: bool,
        started: f64,
    ) -> Result<(), Unsupported> {
        if blocks.is_empty() {
            // nothing to read: the next look is one period on
            sched.complete(slot.index, started, started);
            return Ok(());
        }
        self.cycle(&mut st, w, &blocks, Some(slot.index), probe, false, Sink::Dynamic).await?;
        if let Some(d) = &self.dynamic {
            // the slot was registered again by another writer (the old worker of a channel that restarted, for a moment): take
            // it back at the next step, so no value of this device is written to a retired slot for long
            if d.registered().is_some_and(|r| !r.writer.is_current()) {
                d.seen.store(0, Ordering::SeqCst);
            }
        }
        let ended = mono();
        if sched.complete(slot.index, started, ended) {
            self.counts.overruns.inc();
            debug!(channel = %w.channel, device = %self.id, rate_ms = (slot.rate_s * 1000.0).round(),
                   cycle_ms = round1((ended - started) * 1000.0), "device.dynamic_overrun");
        }
        self.refresh_status(&st, w);
        drop(st);
        w.notify(&self.id);
        Ok(())
    }

    /// One `Driver::service` call (D-492), in the poll task, under the device's state lock and the channel's
    /// wire lock. Whatever it asks for next is scheduled; an error is a lost subscription: the connection is
    /// closed and made again at once, as when the driver reports `lost`.
    async fn service_step(&self, w: &Shared, group: usize) -> Result<(), Unsupported> {
        if w.fenced() {
            self.sleep(0.05).await;
            return Ok(());
        }
        let mut st = self.state.lock().await;
        st.fenced = w.fenced();
        if st.health.state == State::Demoted || !st.connected || st.sub.is_none() {
            return Ok(()); // the connection went while this task waited for the lock: nothing to service
        }
        let budget = Duration::from_secs_f64(self.safety_s)
            + self.sub_blocks.iter().flatten().map(|b| self.read_budget(b)).sum::<Duration>();
        let t0 = mono();
        if let Some(push) = &self.push {
            push.queue.take_service(); // a request made while the call runs asks for another one
        }
        let res = {
            let _wire = w.request(&self.device, st.fenced).await;
            let drv = st.driver.as_mut().expect("a connected device has a driver");
            tokio::time::timeout(budget, drv.service()).await
        };
        let failed = match res {
            Ok(Ok(next)) => {
                if let Some(sub) = st.sub.as_mut() {
                    sub.service_due = next.map(|d| mono() + d.as_secs_f64().max(MIN_SERVICE_S));
                    sub.served_last = true;
                }
                debug!(channel = %w.channel, device = %self.id, ms = round1((mono() - t0) * 1000.0),
                       next_ms = next.map(|d| d.as_millis() as u64), "device.service");
                None
            }
            Ok(Err(DriverError::NotImplemented(_))) => {
                if let Some(sub) = st.sub.as_mut() {
                    sub.service_due = None;
                }
                None
            }
            Ok(Err(e)) => Some(e.describe()),
            Err(_) => Some("no answer within the safety timeout".to_string()),
        };
        if let Some(why) = failed {
            let reason = format!("subscription lost: service failed: {why}");
            self.counts.request("conn_error");
            info!(channel = %w.channel, device = %self.id, reason = %reason, "device.subscription_lost");
            self.drop_conn(&mut st, w, &reason).await;
            // look after it now: one reconnect attempt, inside the backoff; a failure marks the tags
            self.cycle(&mut st, w, &[], Some(group), false, false, Sink::Device).await?;
        }
        self.refresh_status(&st, w);
        drop(st);
        w.notify(&self.id);
        Ok(())
    }

    async fn read_once(&self, w: &Shared) -> Result<Snapshot, ReadOnceError> {
        self.ensure_registered(w);
        {
            let _urgent = w.wire.urgent();
            let mut st = self.state.lock().await;
            // Subscribed blocks are read only while no subscription delivers them (a device without a poll
            // loop, or one that is not connected): otherwise their values are already in the store.
            let subscribed = if st.sub.is_some() { &st.fallback } else { &self.sub_blocks };
            let blocks: Vec<BlockRef> = st.groups.iter().chain(subscribed.iter()).flatten().cloned().collect();
            loop {
                match self.cycle(&mut st, w, &blocks, None, false, true, Sink::Device).await {
                    // nobody else tries the other paths of a device on demand: once each, for this read (D-767)
                    Ok(Outcome::Failed) if self.device.scan_mode == ScanMode::Demand && st.paths.fresh => {}
                    Ok(_) => break,
                    Err(Unsupported(reason)) => {
                        self.mark_unsupported(&mut st, w, reason.clone());
                        return Err(ReadOnceError::Unusable(format!("{}: {reason}", self.id)));
                    }
                }
            }
        }
        self.wake.notify_one();
        w.notify(&self.id);
        Ok(self.ensure_registered(w).snapshot())
    }

    /// Vendor/model/firmware over the device's open connection: `Ok(None)` while it is not
    /// connected (nothing is opened for this), `Err` if the driver does not answer in time.
    async fn identity(&self, w: &Shared) -> Result<Option<serde_json::Map<String, serde_json::Value>>, ReadOnceError> {
        let mut st = self.state.lock().await;
        let fenced = w.fenced();
        if !st.connected {
            return Ok(None);
        }
        let answer = {
            let Some(drv) = st.driver.as_mut() else { return Ok(None) };
            let _wire = w.request(&self.device, fenced).await;
            tokio::time::timeout(Duration::from_secs_f64(self.safety_s), drv.identity()).await
        };
        match answer {
            Ok(map) => {
                #[cfg(feature = "writes")]
                st.paths.answered(&self.device, &map);
                Ok(Some(map))
            }
            Err(_) => {
                // the answer may still come, and must not be read as the one of the next request
                self.drop_conn(&mut st, w, "identity timed out").await;
                self.refresh_status(&st, w);
                Err(ReadOnceError::Unusable(format!("{}: the identity request timed out", self.id)))
            }
        }
    }

    /// The device's address space over its own connection (opened here when it is not open: one connect attempt),
    /// under the device's state lock and the channel's wire lock like every other request. Read and list services
    /// only: the driver's `browse()` has no way to change the device.
    async fn browse(&self, w: &Shared, req: &BrowseRequest) -> Result<BrowseResult, BrowseError> {
        if let Some(reason) = self.broken() {
            return Err(BrowseError::Failed(format!("{}: {reason}", self.id)));
        }
        let mut st = self.state.lock().await;
        let fenced = w.fenced();
        st.fenced = fenced;
        if !st.connected {
            match self.connect(&mut st, w, true).await {
                Err(Unsupported(reason)) => return Err(BrowseError::Unsupported(reason)),
                Ok(Some(reason)) => return Err(BrowseError::Failed(reason)),
                Ok(None) => {}
            }
        }
        let budget = Duration::from_secs_f64((self.safety_s * 10.0).clamp(30.0, 300.0));
        let outcome = {
            let Some(drv) = st.driver.as_mut() else {
                return Err(BrowseError::Failed(format!("{}: the device has no driver", self.id)));
            };
            let _wire = w.request(&self.device, fenced).await;
            tokio::time::timeout(budget, drv.browse(req)).await
        };
        match outcome {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(DriverError::NotImplemented(m))) => Err(BrowseError::Unsupported(m)),
            Ok(Err(e @ DriverError::ConnectionLost(_))) => {
                self.drop_conn(&mut st, w, "browse").await;
                self.refresh_status(&st, w);
                Err(BrowseError::Failed(e.describe()))
            }
            Ok(Err(e)) => Err(BrowseError::Failed(e.describe())),
            Err(_) => {
                self.drop_conn(&mut st, w, "browse timed out").await;
                self.refresh_status(&st, w);
                Err(BrowseError::Failed(format!(
                    "{}: the browse did not finish within {:.0} s",
                    self.id,
                    budget.as_secs_f64()
                )))
            }
        }
    }

    /// One approved frame through the device's driver `Writer` (RFC 0002): under the device's state lock and the
    /// channel's wire lock, once, never retried. Both can be a long time coming (a browse holds them), and the driver may have to
    /// wait for a line of its own, so `look` decides when all of that is there (D-753). A timeout after the frame went out is
    /// `Unknown`, and the connection is closed so the next cycle starts from a clean one; one before it is `NotSent`.
    #[cfg(feature = "writes")]
    async fn write_frame(
        &self,
        w: &Shared,
        frame: &crate::writes::WriteFrame,
        look: crate::writes::Look<'_>,
    ) -> Result<crate::writes::WriteOutcome, crate::writes::Refusal> {
        use crate::writes::WriteOutcome;
        let not_sent = |reason: &str| Ok(WriteOutcome::NotSent { reason: reason.into() });
        let limit = Duration::from_secs_f64(self.safety_s);
        let _urgent = w.wire.urgent();
        let mut st = self.state.lock().await;
        if !st.connected {
            return not_sent("the device is not connected");
        }
        // the state is locked until the frame is out, so neither the connection nor its path changes before it
        if let Some(why) = st.paths.write_fault(&self.device) {
            return Err(crate::writes::Refusal::new(crate::writes::Code::Identity, why));
        }
        self.written_over.store(st.paths.switches(), Ordering::SeqCst);
        let outcome = {
            let Some(drv) = st.driver.as_mut() else { return not_sent("the device has no driver") };
            let Some(writer) = drv.as_writer() else { return not_sent("the driver cannot write") };
            let _wire = w.wire.request_until_stop(&self.device.id, pause_s(&self.device)).await;
            let send = match tokio::time::timeout(limit, writer.prepare(frame)).await {
                Ok(Ok(send)) => send,
                Ok(Err(reason)) => return not_sent(&reason),
                Err(_) => return not_sent(&format!("the line of the device was busy for {:.1} s", self.safety_s)),
            };
            // no `await` between this look and the frame
            look.take(&self.device)?;
            tokio::time::timeout(limit, send).await
        };
        match outcome {
            Ok(o) => Ok(o),
            Err(_) => {
                st.connected = false;
                self.close_driver(&mut st, w).await;
                self.refresh_status(&st, w);
                Ok(WriteOutcome::Unknown { reason: format!("no answer within {:.1} s", self.safety_s) })
            }
        }
    }

    async fn close_for_stop(&self, w: &Shared) {
        let mut st = self.state.lock().await;
        st.connected = false;
        self.close_driver(&mut st, w).await;
        self.refresh_status(&st, w);
    }
}

/// Polls the devices of one channel. See the module docs for the rules.
pub struct ChannelWorker {
    shared: Arc<Shared>,
    runners: IndexMap<String, Arc<Runner>>,
    tasks: StdMutex<Vec<JoinHandle<()>>>,
    oneshots: StdMutex<Vec<AbortHandle>>,
    stopped: AtomicBool,
    started: AtomicBool,
}

impl ChannelWorker {
    pub fn new(
        channel: &Channel,
        plans: &IndexMap<String, Arc<DevicePlan>>,
        store: Arc<TagStore>,
        factory: DriverFactory,
        opts: WorkerOptions,
    ) -> Arc<Self> {
        let rng = match opts.seed {
            Some(seed) => StdRng::seed_from_u64(seed),
            None => StdRng::from_os_rng(),
        };
        let group = channel.serialization_group.as_deref();
        let turns = group.map(|g| opts.turns.join(g, &channel.name, channel.transactions_per_turn));
        let shared = Arc::new(Shared {
            channel: channel.name.clone(),
            channel_enabled: channel.enabled,
            store,
            factory,
            wire: Wire::new(channel.inter_device_delay_ms, turns),
            opts,
            rng: StdMutex::new(rng),
        });
        let runners: IndexMap<String, Arc<Runner>> = channel
            .devices
            .iter()
            .map(|d| {
                let plan = plans.get(&d.id).cloned();
                let device = match &plan {
                    Some(p) if *p.device == *d => p.device.clone(),
                    _ => Arc::new(d.clone()),
                };
                (d.id.clone(), Arc::new(Runner::new(&shared, device, plan)))
            })
            .collect();
        if channel.enabled {
            for r in runners.values().filter(|r| r.device.enabled) {
                r.ensure_registered(&shared);
            }
        }
        Arc::new(Self {
            shared,
            runners,
            tasks: StdMutex::new(Vec::new()),
            oneshots: StdMutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
            started: AtomicBool::new(false),
        })
    }

    /// Start polling (one task per polled device, plus the stale/stats housekeeping task).
    pub fn start(self: &Arc<Self>) {
        if self.stopped.load(Ordering::SeqCst) || self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let w = &self.shared;
        let mut polled = Vec::new();
        let mut on_demand = Vec::new();
        for r in self.runners.values() {
            // The state is only locked by a read_once() running before start(); its blocks are
            // still the planned ones then, which is all not_polled_reason() needs.
            let reason = match r.state.try_lock() {
                Ok(st) => r.not_polled_reason(&st, w),
                Err(_) => lock(&r.status).last_error.clone().filter(|_| r.broken().is_some()),
            };
            match reason {
                Some(reason) => info!(channel = %w.channel, device = %r.id, reason = %reason, "device.not_polled"),
                // no poll loop, so nothing waits for its first cycle; only its values are looked after, which get stale
                None if r.device.scan_mode == ScanMode::Demand => on_demand.push(r.clone()),
                None => polled.push(r.clone()),
            }
        }
        let mut tasks = lock(&self.tasks);
        for r in &polled {
            METRICS.device_state.with_label_values(&[&r.id]).set(State::Offline.code());
            r.polled.store(true, Ordering::SeqCst);
            tasks.push(w.spawn(r.clone().poll_loop(w.clone())));
            if r.push.is_some() {
                tasks.push(w.spawn(r.clone().pump(w.clone())));
            }
        }
        for r in &on_demand {
            METRICS.device_state.with_label_values(&[&r.id]).set(State::Offline.code());
        }
        let (devices, demand) = (polled.len(), on_demand.len());
        polled.extend(on_demand);
        if !polled.is_empty() {
            tasks.push(w.spawn(housekeeping(w.clone(), polled)));
        }
        info!(channel = %w.channel, devices, on_demand = demand, "channel.started");
    }

    /// Stop polling and what callers have asked for ([`one_shot`](Self::one_shot)), close every driver.
    pub async fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.shared.wire.stop();
        let tasks: Vec<JoinHandle<()>> = std::mem::take(&mut *lock(&self.tasks));
        for t in &tasks {
            t.abort();
        }
        for t in tasks {
            let _ = t.await;
        }
        let oneshots: Vec<AbortHandle> = std::mem::take(&mut *lock(&self.oneshots));
        for o in &oneshots {
            o.abort();
        }
        for r in self.runners.values() {
            r.close_for_stop(&self.shared).await;
        }
        info!(channel = %self.shared.channel, "channel.closed");
    }

    /// What a caller asks of a device, in a task of its own: it comes to its end when the caller gives up waiting, because
    /// an answer nobody has read would be taken for the one of the next request (D-724). `Err`: why it did not, for example
    /// because `stop()` ended it.
    async fn one_shot<T, F>(&self, request: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let task = {
            // under the lock: `stop()` says that it stops before it takes the list, so none begins behind its back
            let mut oneshots = lock(&self.oneshots);
            if self.stopped.load(Ordering::SeqCst) {
                return Err(STOPPED.into());
            }
            let task = self.shared.spawn(request);
            oneshots.retain(|h| !h.is_finished());
            oneshots.push(task.abort_handle());
            task
        };
        task.await.map_err(|e| if e.is_panic() { "the driver failed" } else { STOPPED }.to_string())
    }

    /// One full cycle (every rate group) of the device now; returns its store snapshot.
    /// Works on disabled devices and without `start()` (CLI), ignores demotion, makes one
    /// connect attempt even during backoff, and feeds health like any cycle.
    pub async fn read_once(&self, device_id: &str) -> Result<Snapshot, ReadOnceError> {
        let runner = self
            .runners
            .get(device_id)
            .cloned()
            .ok_or_else(|| ReadOnceError::UnknownDevice(device_id.into(), self.shared.channel.clone()))?;
        if let Some(reason) = runner.broken() {
            return Err(ReadOnceError::Unusable(format!("{device_id}: {reason}")));
        }
        let w = self.shared.clone();
        self.one_shot(async move { runner.read_once(&w).await }).await.map_err(ReadOnceError::Unusable)?
    }

    /// The device's identity over its existing connection (`None`: not connected right now).
    pub async fn identity(
        &self,
        device_id: &str,
    ) -> Result<Option<serde_json::Map<String, serde_json::Value>>, ReadOnceError> {
        let runner = self
            .runners
            .get(device_id)
            .cloned()
            .ok_or_else(|| ReadOnceError::UnknownDevice(device_id.into(), self.shared.channel.clone()))?;
        let w = self.shared.clone();
        self.one_shot(async move { runner.identity(&w).await }).await.map_err(ReadOnceError::Unusable)?
    }

    /// The device's address space (`Driver::browse`), over its connection. Opens the connection when it is not
    /// open (one attempt). The device must be one of this channel's.
    pub async fn browse(&self, device_id: &str, req: &BrowseRequest) -> Result<BrowseResult, BrowseError> {
        let runner = self
            .runners
            .get(device_id)
            .cloned()
            .ok_or_else(|| BrowseError::UnknownDevice(device_id.into(), self.shared.channel.clone()))?;
        let (w, req) = (self.shared.clone(), req.clone());
        self.one_shot(async move { runner.browse(&w, &req).await }).await.map_err(BrowseError::Failed)?
    }

    /// Send one approved frame (RFC 0002): see `Runner::write_frame`. Nothing on the wire comes back as
    /// `NotSent`, or as an `Err` from the last look: `look`, and what only this worker knows. No
    /// [`one_shot`](Self::one_shot): `stop()` waits for a write that is on the wire, and whoever asks for one waits for its
    /// outcome.
    #[cfg(feature = "writes")]
    pub async fn write(
        &self,
        device_id: &str,
        frame: &crate::writes::WriteFrame,
        look: crate::writes::Look<'_>,
    ) -> Result<crate::writes::WriteOutcome, crate::writes::Refusal> {
        use crate::writes::{Code, Look, Refusal, WriteOutcome};
        let stopped = || self.stopped.load(Ordering::SeqCst);
        if stopped() {
            return Ok(WriteOutcome::NotSent { reason: STOPPED.into() });
        }
        let Some(runner) = self.runners.get(device_id).cloned() else {
            return Ok(WriteOutcome::NotSent {
                reason: format!("device {device_id} is not in channel {}", self.shared.channel),
            });
        };
        let switches = || {
            (look.switches)()?;
            if stopped() {
                return Err(Refusal::new(Code::NotSent, STOPPED));
            }
            if self.shared.fenced() {
                return Err(Refusal::new(Code::Standby, "this node does not hold the lease of its pair now"));
            }
            Ok(())
        };
        runner.write_frame(&self.shared, frame, Look { switches: &switches, ..look }).await
    }

    /// The device has been on one path since its last write: only then a value that was read after it says what the write did
    /// (D-767).
    #[cfg(feature = "writes")]
    pub fn on_the_path_of_the_write(&self, device_id: &str) -> bool {
        let Some(r) = self.runners.get(device_id) else { return false };
        let switches = lock(&r.status).path.as_ref().map_or(0, |p| p.switches);
        switches == r.written_over.load(Ordering::SeqCst)
    }

    /// True while the device is polled but has not finished a poll cycle and is not demoted:
    /// what `/health/ready` waits for (D-075). A device that is not polled never waits.
    pub fn awaiting_first_cycle(&self, device_id: &str) -> bool {
        let Some(r) = self.runners.get(device_id) else { return false };
        r.polled.load(Ordering::SeqCst)
            && r.broken().is_none()
            && !r.first_cycle_done.load(Ordering::SeqCst)
            && lock(&r.status).state != State::Demoted
    }

    /// Who decides when the device is read (#111).
    pub fn scan_mode(&self, device_id: &str) -> ScanMode {
        self.runners.get(device_id).map_or_else(ScanMode::default, |r| r.device.scan_mode)
    }

    /// Requests on the channel's wire right now (0 or 1) and the most at once since start.
    pub fn in_flight(&self) -> (u32, u32) {
        self.shared.wire.in_flight()
    }

    /// The turns of a channel in its `serialization_group`; `None` without one.
    pub fn turns(&self) -> Option<TurnStatus> {
        self.shared.wire.turns()
    }

    pub fn has_device(&self, device_id: &str) -> bool {
        self.runners.contains_key(device_id)
    }

    /// Health status snapshot (never waits on the wire).
    pub fn health(&self, device_id: &str) -> Option<HealthStatus> {
        self.device_status(device_id).map(|s| s.health())
    }

    pub fn device_status(&self, device_id: &str) -> Option<DeviceStatus> {
        let r = self.runners.get(device_id)?;
        let mut status = lock(&r.status).clone();
        if let (Some(p), Some(push)) = (status.push.as_mut(), r.push.as_ref()) {
            // the counters move between cycles: read them now
            p.queued = push.queue.len();
            let (updates, overflow) = r.counts.push();
            (p.updates, p.overflow) = (updates.get(), overflow.get());
        }
        Some(status)
    }
}

/// Mark good tags stale when their group has not been read for 3 x its rate, and log the
/// periodic `device.stats` line.
async fn housekeeping(w: Arc<Shared>, runners: Vec<Arc<Runner>>) {
    let fastest = runners
        .iter()
        .flat_map(|r| r.rates_s.iter().copied().chain(r.dynamic.as_ref().map(|d| d.rate_s)))
        .fold(f64::INFINITY, f64::min);
    let fastest = if fastest.is_finite() { fastest } else { 1.0 };
    let tick = (fastest / 2.0).clamp(0.02, 1.0);
    let mut next_stats = mono() + w.opts.stats_interval_s;
    loop {
        tokio::time::sleep(Duration::from_secs_f64(tick)).await;
        let now = w.clock();
        for r in &runners {
            if let Some(reg) = r.writer.get() {
                r.refresh_subscribed(reg, now);
                reg.expire(now);
            }
            if let Some(reg) = r.dynamic.as_ref().and_then(DynRun::registered) {
                reg.expire(now);
            }
        }
        if w.opts.stats_interval_s > 0.0 && mono() >= next_stats {
            next_stats = mono() + w.opts.stats_interval_s;
            for r in &runners {
                let s = std::mem::take(&mut *lock(&r.stats));
                if s.cycles == 0 {
                    continue;
                }
                let state = lock(&r.status).state.as_str();
                info!(channel = %w.channel, device = %r.id, state, period_s = w.opts.stats_interval_s.round(),
                      cycles = s.cycles, mean_cycle_ms = round1(s.total_ms / s.cycles as f64),
                      max_cycle_ms = round1(s.max_ms), overruns = s.overruns, bad_cycles = s.bad_cycles,
                      "device.stats");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DType;
    use crate::driver::DriverFactory;
    use crate::registry::Registry;

    fn channel() -> Channel {
        let tags = vec![Tag::new("A", "a.0", DType::Int32), Tag::new("B", "a.1", DType::Int32)];
        Channel::new("S", vec![Device::new("S/D", "S", "D", "fake", "192.0.2.1", 1, tags)])
    }

    #[test]
    fn a_fence_is_open_until_its_deadline_and_without_one_for_ever() {
        assert!(!fence_closed(&open_fence()));
        let until = |after| Arc::new(AtomicU64::new(fence_in(after)));
        assert!(!fence_closed(&until(Duration::from_secs(60))));
        assert!(fence_closed(&until(Duration::ZERO)));
        assert!(fence_closed(&Arc::new(AtomicU64::new(0))));
    }

    /// The registry, the plan and the runner of a device are one allocation of it, not three copies (every copy of a
    /// device costs its tags again); a plan of another device is not the runner's.
    #[tokio::test]
    async fn the_runner_uses_the_device_of_its_plan_when_the_plan_is_of_that_device() {
        let factory: DriverFactory = Arc::new(|_| Err("no driver in this test".into()));
        let ch = channel();
        let registry = Registry::build([&ch], &factory);
        let plan = registry.plans["S/D"].clone();
        let store = Arc::new(TagStore::new());
        let worker = ChannelWorker::new(&ch, &registry.plans, store.clone(), factory.clone(), WorkerOptions::default());
        let runner = &worker.runners["S/D"];
        assert!(Arc::ptr_eq(&runner.device, &plan.device), "the runner shares the plan's device");
        assert!(Arc::ptr_eq(&registry.plans["S/D"].device, &plan.device));
        assert_eq!(*runner.device, ch.devices[0]);

        // a plan made for another device (a stale one): the runner keeps the device it is given
        let mut other = ch.devices[0].clone();
        other.tags[0].description = Some("not the same".into());
        let plans: IndexMap<String, Arc<DevicePlan>> =
            [("S/D".to_string(), Arc::new(crate::registry::plan_device(&other, &factory)))].into_iter().collect();
        let worker = ChannelWorker::new(&ch, &plans, store, factory, WorkerOptions::default());
        let runner = &worker.runners["S/D"];
        assert!(!Arc::ptr_eq(&runner.device, &plans["S/D"].device));
        assert_eq!(*runner.device, ch.devices[0]);
    }
}
