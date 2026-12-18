//! Poller runtime (Python `opencap.core.runtime.Poller`): wires config, registry, channel
//! workers, the tag store, the MQTT north plugin and the API. SIGHUP / `POST /reload` re-read the config
//! and restart only the channels that changed.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, RwLock, Weak};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use opencap_alarms::{AlarmEngine, Now as AlarmNow, Publish as AlarmPublish, Service as Alarms};
use opencap_api::{BrowseFailure, BrowseTarget, EngineView, ReadOnceError};
use opencap_core::config::{config_revision, load_config, Channel, Device, LoadedConfig, PollerConfig};
use opencap_core::driver::DriverFactory;
use opencap_core::registry::Registry;
use opencap_core::store::TagStore;
use opencap_core::system_tags::{
    ChannelState, DeviceState, DeviceStatusState, NodeState, NorthState, Outbox, State as SysState,
};
use opencap_core::worker::{BrowseError, ChannelWorker, WorkerOptions};
use opencap_core::FIRM_VERSION;
use opencap_datalogger::LoggerPlugin;
use opencap_north::mqtt::{LinkOptions, MqttLink};
use opencap_north::plugin::{self, DeviceStatusReader, NorthContext, NorthHandle, Outbox as SafOutbox};
use opencap_north::publisher::{Publisher, PublisherOptions, Sink};
use opencap_north::saf::{adopt_legacy, Adoption, PurgeError, SafOptions, SafStatus, StoreAndForward};

use crate::systags::{Source, SystemTags};

/// Agent name of the MQTT link's publisher (`north_lagged_total{agent}`).
pub const MQTT_AGENT: &str = "mqtt";
/// How long a stopping north plugin may take before it is aborted.
const NORTH_STOP_GRACE: Duration = Duration::from_secs(5);

fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The running derived-tag task and what the API reads of it.
#[derive(Default)]
struct DerivedRun {
    task: tokio::sync::Mutex<Option<(tokio_util::sync::CancellationToken, JoinHandle<()>)>>,
    shared: opencap_streams::derived::DerivedShared,
    /// What outlives a reload: the totals of totalizers (and the state file that keeps them across a restart) and the
    /// samples of time windows.
    state: opencap_streams::derived::DerivedState,
    /// The virtual devices registered in the tag store by the last task.
    devices: StdMutex<HashSet<String>>,
    /// The writer of the state file of the persisted totalizers (D-571), while a project has any.
    persist: tokio::sync::Mutex<Option<PersistRun>>,
    /// The state file was read (once, when the first totalizer that persists is built).
    state_read: std::sync::atomic::AtomicBool,
    /// The writer of the state file while one runs, for the write a reset of a total asks for at once (D-601).
    persister: StdMutex<Option<Arc<opencap_streams::derived::state::Persister>>>,
}

struct PersistRun {
    path: PathBuf,
    interval: Duration,
    stop: tokio_util::sync::CancellationToken,
    task: JoinHandle<()>,
}

/// What a north agent was started from: its own settings (small) and the device set it serves. An agent restarts exactly
/// when one of the two changed. The device set is the poller's cached `Arc` ([`Poller::publish_devices`]): the agents
/// share one allocation and an unchanged set is recognised by its pointer, where each used to keep a serialized copy of
/// every tag (D-630). Equality is the models' own (`Device == Device`), so the order of the keys of a `params` map is
/// no change, as before.
struct Fingerprint {
    settings: Value,
    devices: Arc<Vec<Device>>,
}

impl PartialEq for Fingerprint {
    fn eq(&self, other: &Self) -> bool {
        self.settings == other.settings && (Arc::ptr_eq(&self.devices, &other.devices) || self.devices == other.devices)
    }
}

/// A north agent that restarts when its fingerprint changes: what it was started from, and the running agent.
type Agent = tokio::sync::Mutex<(Option<Fingerprint>, Option<NorthHandle>)>;

/// What a channel was started from, as a digest of its serialized form: a reload leaves a worker running when its
/// channel hashes to the same value. The serialized text used to be kept (about 200 bytes a tag); two different
/// texts have the same SHA-256 only by a 2^-256 accident, and equal texts always do.
type ChannelDigest = [u8; 32];

fn channel_digest(channel: &Channel) -> ChannelDigest {
    use sha2::{Digest, Sha256};
    struct Hash(Sha256);
    impl std::io::Write for Hash {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    // streamed: the text of a channel of 100,000 tags is megabytes, and is not needed as a whole
    let mut hash = Hash(Sha256::new());
    serde_json::to_writer(&mut hash, channel).expect("channel serializes");
    hash.0.finalize().into()
}

struct RtState {
    registry: Registry,
    workers: IndexMap<String, Arc<ChannelWorker>>,
    channel_cfg: HashMap<String, ChannelDigest>,
    /// Store ids of the devices of the wanted channels (all registered, disabled ones too).
    device_ids: HashSet<String>,
}

/// One output connection of the streams (RFC 0006 §10.3): the MQTT link to another broker, or the drain of an HTTP
/// or file connection, and its own outbox.
struct StreamLink {
    /// What it was started from: an unchanged connection keeps running across a reload.
    fingerprint: Value,
    kind: LinkKind,
    task: JoinHandle<()>,
    outbox: SafOutbox,
    stop: tokio_util::sync::CancellationToken,
}

enum LinkKind {
    Mqtt(Arc<MqttLink>),
    Out(Arc<crate::streams_out::StreamOut>),
}

impl StreamLink {
    /// An MQTT link is connected when its session is up; the others are in order until a send fails.
    fn connected(&self) -> bool {
        match &self.kind {
            LinkKind::Mqtt(l) => l.connected(),
            LinkKind::Out(o) => o.connected() != Some(false),
        }
    }

    fn last_error(&self) -> Option<String> {
        match &self.kind {
            LinkKind::Mqtt(l) => l.last_error(),
            LinkKind::Out(o) => o.last_error(),
        }
    }

    fn type_name(&self) -> &'static str {
        match &self.kind {
            LinkKind::Mqtt(_) => "mqtt",
            LinkKind::Out(o) => o.kind,
        }
    }
}

/// What the running streams task shows: the numbers of each stream and why a stream is not running.
#[derive(Default)]
struct StreamsRun {
    /// `Some(why)` while no stream runs for a reason that is not a stream's own (streams switched off, none defined).
    idle: Option<String>,
    stats: Vec<(String, Arc<opencap_streams::engine::StreamStats>)>,
    selected: Vec<(String, usize)>,
    problems: Vec<(String, String)>,
    /// Every stream of the project with its `enabled` flag, in the project's order.
    declared: Vec<(String, bool)>,
    delivery: HashMap<String, Arc<crate::streams_sink::DeliveryStats>>,
    /// The dead letters of the streams (messages the sink can never send).
    dead: Option<Arc<crate::streams_dead::DeadLetters>>,
    /// The sink the running streams deliver through (test-publish goes through its routes).
    sink: Option<Arc<crate::streams_sink::RoutingSink>>,
    /// The stream's connection, for every declared stream.
    connection_of: HashMap<String, String>,
}

/// How often the supervisor looks at the north agents.
const SUPERVISE_EVERY: Duration = Duration::from_secs(5);
/// An agent that has run this long since its last restart has recovered: its next failure starts the pause over.
const RECOVERED_AFTER: Duration = Duration::from_secs(60);

/// Pauses between restarts of an agent that keeps failing: 5 s, 10 s, 20 s, 40 s, then 60 s.
#[derive(Default)]
struct RestartBackoff {
    /// agent -> (restarts in a row, when it was last restarted)
    state: HashMap<&'static str, (u32, std::time::Instant)>,
}

impl RestartBackoff {
    fn pause(tries: u32) -> Duration {
        Duration::from_secs((5u64 << tries.saturating_sub(1).min(4)).min(60))
    }

    /// Is a restart of `name` allowed now?
    fn due(&self, name: &str, now: std::time::Instant) -> bool {
        self.state.get(name).is_none_or(|(tries, at)| now.duration_since(*at) >= Self::pause(*tries))
    }

    /// A restart happened now; returns how many in a row.
    fn record(&mut self, name: &'static str, now: std::time::Instant) -> u32 {
        let e = self.state.entry(name).or_insert((0, now));
        *e = (e.0 + 1, now);
        e.0
    }

    /// Agents that are not failing and were restarted long ago start from the beginning next time.
    fn forget_healthy(&mut self, failed: &[&'static str], now: std::time::Instant) {
        self.state.retain(|name, (_, at)| failed.contains(name) || now.duration_since(*at) < RECOVERED_AFTER);
    }
}

pub struct Poller {
    config_dir: PathBuf,
    only: Option<HashSet<String>>,
    factory: DriverFactory,
    loaded: RwLock<LoadedConfig>,
    store: Arc<TagStore>,
    /// Dynamic tags (TAG-13, D-650): the wanted set per device with the feature on. Memory only, empty at start; the OPC UA
    /// server fills it, the channel workers poll what it holds.
    dynamic: Arc<opencap_core::dynamic::DynamicTags>,
    state: RwLock<RtState>,
    link: StdMutex<Option<Arc<MqttLink>>>,
    link_task: StdMutex<Option<JoinHandle<()>>>,
    north: tokio::sync::Mutex<Option<NorthHandle>>,
    /// What the Sparkplug edge node was started from, and the node (#51).
    sparkplug: Agent,
    /// The Sparkplug node's outbox, while it runs (the outbox status and controls reach it here).
    sparkplug_outbox: StdMutex<Option<SafOutbox>>,
    /// The alarms of this node (docs/spec/alarms.md), opened at start; `Err` says why there are none.
    alarms: OnceLock<Result<Arc<Alarms>, String>>,
    /// The task that evaluates and publishes the alarms; restarted with every reload.
    alarm_task: tokio::sync::Mutex<Option<NorthHandle>>,
    /// The data logger (docs/spec/data-logger.md): its task, built anew at every reload.
    logger_task: tokio::sync::Mutex<Option<NorthHandle>>,
    /// What the running logger shows (`/api/v1/logger/status`); `None` while there is none, with the reason.
    logger_status: StdMutex<Result<Arc<opencap_datalogger::LoggerStatus>, String>>,
    /// The output streams (RFC 0006): their task, built anew at every reload, and what it shows
    /// (`/api/v1/streams/_status`).
    streams_task: tokio::sync::Mutex<Option<NorthHandle>>,
    streams_status: StdMutex<StreamsRun>,
    /// Published-message samples of the last minute per stream, for `_RatePerS`.
    stream_rate: StdMutex<HashMap<String, std::collections::VecDeque<(std::time::Instant, u64)>>>,
    /// The state each stream was last seen in, for the `stream.faulted` and `stream.recovered` events.
    stream_prev: StdMutex<HashMap<String, String>>,
    /// The streams' output connections by name (agent `streams-<name>`), kept across reloads while unchanged.
    stream_links: StdMutex<HashMap<String, StreamLink>>,
    /// Streams an operator paused: kept across a reload, not across a restart.
    paused_streams: StdMutex<std::collections::HashSet<String>>,
    opcua: Agent,
    /// What the OPC UA server reports (`/api/v1/opcua-server`, system tags); `None` while it is disabled.
    opcua_status: StdMutex<Option<opencap_north_opcua::OpcUaStatus>>,
    /// The Modbus TCP server (north, read-only): config fingerprint and the running agent. Runs on an active node only.
    modbus: Agent,
    /// What the Modbus server reports (`/api/v1/modbus-server/status`, `/health`); `None` until the node has started it.
    modbus_status: StdMutex<Option<opencap_north_modbus::ModbusStatus>>,
    /// The IEC 60870-5-104 server (north, read-only): config fingerprint and the running agent. Runs on an active node only.
    iec104: Agent,
    iec104_status: StdMutex<Option<opencap_north_iec104::Iec104Status>>,
    /// The DNP3 outstation (north, read-only): config fingerprint and the running agent. Runs on an active node only.
    dnp3: Agent,
    dnp3_status: StdMutex<Option<opencap_north_dnp3::Dnp3Status>>,
    /// The device set the north agents serve ([`Poller::publish_devices`]): kept while it does not change, so that every
    /// agent holds the same allocation.
    publish_set: StdMutex<Arc<Vec<Device>>>,
    reload_lock: tokio::sync::Mutex<()>,
    /// False on a standby node (RFC 0003): nothing polls and no north agent runs until the pair makes this node active.
    /// Always true without `redundancy`.
    active: std::sync::atomic::AtomicBool,
    /// The pair's fence (RFC 0003 §10): the channel workers send no request after its deadline. Never closes without a pair.
    fence: opencap_core::worker::Fence,
    /// What the OPC UA server shows as `ServiceLevel`: 255 without a pair; with one, 200 on the active node, 100 on a
    /// standby and 0 on a node that is neither (RFC 0003 §9).
    opcua_level: Arc<std::sync::atomic::AtomicU8>,
    /// The pair (RFC 0003), when `redundancy.enabled`.
    pair: StdMutex<Option<crate::redundancy::Handle>>,
    pair_task: StdMutex<Option<JoinHandle<()>>>,
    /// North agents whose task ended while the node runs (a panic or an error), until the supervisor has them back.
    north_failed: StdMutex<Vec<String>>,
    /// How many times the supervisor restarted a north agent since the node started.
    north_restarts: std::sync::atomic::AtomicU64,
    supervisor_task: StdMutex<Option<JoinHandle<()>>>,
    /// Revision of the files `loaded` came from (`pending_reload` compares the disk with it).
    revision: StdMutex<String>,
    /// `config_status` for the pair (disk revision, running revision) it was computed for.
    pending_cache: StdMutex<Option<((String, String), Value)>>,
    me: Weak<Poller>,
    /// System and diagnostic tags (#56): the only writer of the `_System` virtual devices.
    systags: Arc<SystemTags>,
    systags_task: StdMutex<Option<JoinHandle<()>>>,
    /// Derived tags (docs/spec/derived-tags.md): the one writer of the virtual devices that hold them.
    derived: DerivedRun,
    started_utc: chrono::DateTime<chrono::Utc>,
    /// Readiness (D-075): process start, end of `start()` (north side up), and the latched
    /// initial-scan duration (set once, never cleared).
    t0: std::time::Instant,
    started_at: OnceLock<std::time::Instant>,
    ready_ms: OnceLock<u64>,
    /// The write pipeline (RFC 0002, `writes` feature), set once by `main` after the audit log is open.
    #[cfg(feature = "writes")]
    write_service: OnceLock<Arc<opencap_core::writes::service::WriteService>>,
}

fn rlock<T>(l: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(|e| e.into_inner())
}

fn wlock<T>(l: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(|e| e.into_inner())
}

impl Poller {
    pub fn new(
        config_dir: PathBuf,
        loaded: LoadedConfig,
        only: Option<Vec<String>>,
        factory: DriverFactory,
    ) -> Arc<Self> {
        let store = Arc::new(TagStore::new());
        let config_dir_for_revision = config_dir.clone();
        // the series of the socket servers exist (at zero) whether the servers are on or not
        for kind in [opencap_north_modbus::KIND, opencap_north_iec104::KIND, opencap_north_dnp3::KIND] {
            opencap_north::server_status::register_metrics(kind);
        }
        Arc::new_cyclic(|me| Self {
            config_dir,
            only: only.map(|v| v.into_iter().collect()),
            state: RwLock::new(RtState {
                registry: Registry::build([], &factory),
                workers: IndexMap::new(),
                channel_cfg: HashMap::new(),
                device_ids: HashSet::new(),
            }),
            dynamic: opencap_core::dynamic::DynamicTags::new(factory.clone()),
            factory,
            loaded: RwLock::new(loaded),
            systags: SystemTags::new(store.clone(), me.clone() as Weak<dyn Source>, None),
            systags_task: StdMutex::new(None),
            derived: DerivedRun::default(),
            started_utc: chrono::Utc::now(),
            store,
            link: StdMutex::new(None),
            link_task: StdMutex::new(None),
            north: tokio::sync::Mutex::new(None),
            sparkplug: tokio::sync::Mutex::new((None, None)),
            sparkplug_outbox: StdMutex::new(None),
            streams_task: tokio::sync::Mutex::new(None),
            streams_status: StdMutex::new(StreamsRun::default()),
            stream_rate: StdMutex::new(HashMap::new()),
            stream_prev: StdMutex::new(HashMap::new()),
            stream_links: StdMutex::new(HashMap::new()),
            paused_streams: StdMutex::new(std::collections::HashSet::new()),
            opcua: tokio::sync::Mutex::new((None, None)),
            opcua_status: StdMutex::new(None),
            modbus: tokio::sync::Mutex::new((None, None)),
            modbus_status: StdMutex::new(None),
            iec104: tokio::sync::Mutex::new((None, None)),
            iec104_status: StdMutex::new(None),
            dnp3: tokio::sync::Mutex::new((None, None)),
            dnp3_status: StdMutex::new(None),
            alarms: OnceLock::new(),
            alarm_task: tokio::sync::Mutex::new(None),
            logger_task: tokio::sync::Mutex::new(None),
            logger_status: StdMutex::new(Err("the logger has not started yet".into())),
            publish_set: StdMutex::new(Arc::new(Vec::new())),
            reload_lock: tokio::sync::Mutex::new(()),
            active: std::sync::atomic::AtomicBool::new(true),
            fence: opencap_core::worker::open_fence(),
            opcua_level: Arc::new(std::sync::atomic::AtomicU8::new(255)),
            pair: StdMutex::new(None),
            pair_task: StdMutex::new(None),
            north_failed: StdMutex::new(Vec::new()),
            north_restarts: std::sync::atomic::AtomicU64::new(0),
            supervisor_task: StdMutex::new(None),
            revision: StdMutex::new(opencap_core::config::config_revision(&config_dir_for_revision)),
            pending_cache: StdMutex::new(None),
            t0: std::time::Instant::now(),
            started_at: OnceLock::new(),
            ready_ms: OnceLock::new(),
            #[cfg(feature = "writes")]
            write_service: OnceLock::new(),
            me: me.clone(),
        })
    }

    /// The dynamic tags of this node (TAG-13, D-650): what OPC UA clients hold, per device with the feature on.
    #[cfg(test)]
    pub fn dynamic_tags(&self) -> &Arc<opencap_core::dynamic::DynamicTags> {
        &self.dynamic
    }

    /// The node's `writes` section of the running config (RFC 0002).
    #[cfg(feature = "writes")]
    pub fn writes_cfg(&self) -> opencap_core::config::grants::WritesCfg {
        rlock(&self.loaded).poller.writes.clone()
    }

    /// Give the poller its write pipeline (once): a reload then hands it the new node settings.
    #[cfg(feature = "writes")]
    pub fn set_write_service(&self, svc: Arc<opencap_core::writes::service::WriteService>) {
        let _ = self.write_service.set(svc);
    }

    /// The revision of the config files when the running config was loaded.
    fn loaded_revision(&self) -> String {
        lock(&self.revision).clone()
    }

    fn link(&self) -> Option<Arc<MqttLink>> {
        lock(&self.link).clone()
    }

    pub async fn start(&self) -> Result<()> {
        let cfg = rlock(&self.loaded).poller.clone();
        let saf_path = PathBuf::from(&cfg.saf.path); // relative paths resolve from the working directory
        self.report_outbox_location(MQTT_AGENT, &saf_path);
        // an outbox that cannot be opened does not stop the node: it runs degraded and tries again (SAF-04)
        let saf = StoreAndForward::open_or_degraded(
            &saf_path,
            cfg.saf.max_bytes,
            SafOptions::from_cfg(MQTT_AGENT, &cfg.saf).metered(),
        );
        let link = Arc::new(MqttLink::new(
            cfg.mqtt.clone(),
            &cfg.instance,
            Arc::new(StdMutex::new(saf)),
            LinkOptions::default(),
        ));
        *lock(&self.link_task) = Some(tokio::spawn(link.clone().run()));
        *lock(&self.link) = Some(link);
        self.systags.rebuild();
        *lock(&self.systags_task) = Some(tokio::spawn(self.systags.clone().run()));
        self.open_alarms(&cfg);
        if cfg.redundancy.enabled {
            // RFC 0003: this node does nothing south or north until the pair says it is the active one; its OPC UA
            // server is the exception: it runs on a standby too, with a low ServiceLevel, so a client that follows the
            // ServiceLevel finds the other server at once
            self.active.store(false, std::sync::atomic::Ordering::SeqCst);
            self.opcua_level.store(0, std::sync::atomic::Ordering::SeqCst);
            self.fence.store(0, std::sync::atomic::Ordering::SeqCst);
            self.restart_opcua(true).await;
            let state_dir = PathBuf::from(&cfg.saf.dir);
            let hooks = cfg.redundancy.project_sync.then(|| {
                let me = self.me.clone();
                let (snap_me, apply_me) = (self.me.clone(), self.me.clone());
                let alarms = Some(crate::redundancy::AlarmHooks {
                    snapshot: Arc::new(move || snap_me.upgrade().map(|p| p.alarm_snapshot()).unwrap_or_default()),
                    apply: Arc::new(move |records| match apply_me.upgrade() {
                        Some(p) => p.apply_alarm_state(records),
                        None => Err("the node is stopping".to_string()),
                    }),
                });
                crate::redundancy::SyncHooks {
                    alarms,
                    dir: self.config_dir.clone(),
                    apply: Arc::new(move |bundle| {
                        let me = me.clone();
                        Box::pin(async move {
                            match me.upgrade() {
                                Some(p) => p.apply_synced_project(bundle).await,
                                None => Err("the node is stopping".to_string()),
                            }
                        })
                    }),
                }
            });
            let handle = crate::redundancy::start(
                &cfg.redundancy,
                &cfg.mqtt,
                &cfg.instance,
                &state_dir,
                FIRM_VERSION,
                hooks,
                self.fence.clone(),
            )
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
            let mut role = handle.role.clone();
            *lock(&self.pair) = Some(handle);
            let me = self.me.clone();
            *lock(&self.pair_task) = Some(tokio::spawn(async move {
                loop {
                    let info = *role.borrow_and_update();
                    let Some(poller) = me.upgrade() else { return };
                    // what OPC UA clients are told: they leave a node as soon as it stops being the active one, and
                    // come to it once it polls
                    let level = |n: u8| poller.opcua_level.store(n, std::sync::atomic::Ordering::SeqCst);
                    match info.role {
                        crate::redundancy::Role::Active => {
                            poller.set_active(true).await;
                            level(200);
                        }
                        crate::redundancy::Role::Standby
                        | crate::redundancy::Role::Starting
                        | crate::redundancy::Role::Isolated => {
                            level(if info.role == crate::redundancy::Role::Standby { 100 } else { 0 });
                            poller.set_active(false).await;
                            // a planned hand-over waits for this before it gives the lease up
                            if let Some(h) = lock(&poller.pair).as_ref() {
                                h.deactivated();
                            }
                        }
                    }
                    drop(poller);
                    if role.changed().await.is_err() {
                        return;
                    }
                }
            }));
        } else {
            self.activate(true).await;
        }
        let devices: usize = self.active_channels().iter().map(|c| c.devices.len()).sum();
        info!(
            version = FIRM_VERSION,
            engine = "rust",
            instance = %cfg.instance,
            revision = %config_revision(&self.config_dir),
            channels = rlock(&self.state).workers.len(),
            devices,
            "poller_started"
        );
        let _ = self.started_at.set(std::time::Instant::now());
        self.check_ready();
        Ok(())
    }

    /// Poll the devices and run every north agent: what an active node does (and a node without a pair, always).
    async fn activate(&self, restart_opcua: bool) {
        let channels = rlock(&self.loaded).channels.clone();
        self.apply_channels(&channels);
        self.systags.rebuild();
        self.restart_derived().await;
        self.restart_alarms().await;
        self.restart_logger().await;
        self.restart_streams().await;
        self.systags.rebuild();
        self.restart_publisher().await;
        self.restart_sparkplug(true).await;
        // a pair keeps its OPC UA server across a change of role; it is built anew only if the devices changed
        self.restart_opcua(restart_opcua).await;
        self.restart_modbus(false).await;
        self.restart_iec104(false).await;
        self.restart_dnp3(false).await;
    }

    /// Stop polling and every north agent: what a standby node does. The API, the system tags and the MQTT link stay.
    async fn deactivate(&self) {
        self.stop_derived().await;
        self.stop_alarms().await;
        self.stop_logger().await;
        self.stop_streams().await;
        self.stop_stream_links(|_| false).await;
        self.stop_publisher().await;
        if let Some(h) = self.sparkplug.lock().await.1.take() {
            h.stop(NORTH_STOP_GRACE).await;
        }
        *lock(&self.sparkplug_outbox) = None;
        // the OPC UA server stays: a standby serves with a low ServiceLevel (RFC 0003 §9)
        let workers: Vec<Arc<ChannelWorker>> = wlock(&self.state).workers.drain(..).map(|(_, w)| w).collect();
        wlock(&self.state).channel_cfg.clear();
        for w in workers {
            w.stop().await;
        }
    }

    /// This node's alarm state as JSON records (what the standby copies).
    fn alarm_snapshot(&self) -> Vec<Value> {
        match self.alarms.get() {
            Some(Ok(a)) => a.snapshot().iter().map(|r| r.to_state()).collect(),
            _ => Vec::new(),
        }
    }

    /// The standby got the active node's alarm state (RFC 0003 phase R5).
    fn apply_alarm_state(&self, records: Vec<Value>) -> Result<(), String> {
        let Some(Ok(a)) = self.alarms.get() else { return Err("this node has no alarms".into()) };
        let parsed: Vec<opencap_alarms::Record> =
            records.iter().filter_map(opencap_alarms::Record::from_state).collect();
        if parsed.len() != records.len() {
            return Err("the active node sent an alarm record this version cannot read".into());
        }
        a.replace_state(parsed).map_err(|e| e.to_string())
    }

    /// The standby got the active node's project (RFC 0003 §8): check it against this node's own files, write it, load it.
    /// A project that does not load here is refused and the running one stays.
    async fn apply_synced_project(&self, bundle: crate::projsync::Bundle) -> Result<(), String> {
        let dir = self.config_dir.clone();
        let b = bundle.clone();
        tokio::task::spawn_blocking(move || b.validate(&dir)).await.map_err(|e| e.to_string())??;
        let dir = self.config_dir.clone();
        tokio::task::spawn_blocking(move || bundle.apply(&dir)).await.map_err(|e| e.to_string())??;
        self.reload().await.map(|_| ()).map_err(|e| format!("the project was copied but does not load: {e}"))?;
        info!("pair.project_synced");
        Ok(())
    }

    /// The pair changed this node's role (RFC 0003). Serialised with reloads.
    async fn set_active(&self, active: bool) {
        let _guard = self.reload_lock.lock().await;
        if self.active.swap(active, std::sync::atomic::Ordering::SeqCst) == active {
            return;
        }
        if active {
            self.activate(false).await;
            info!("node_active");
        } else {
            self.deactivate().await;
            info!("node_standby");
        }
    }

    pub async fn stop(&self) {
        if let Some(t) = lock(&self.pair_task).take() {
            t.abort();
        }
        if let Some(h) = lock(&self.pair).take() {
            h.stop();
        }
        if let Some(t) = lock(&self.supervisor_task).take() {
            t.abort();
        }
        if let Some(t) = lock(&self.systags_task).take() {
            t.abort();
        }
        self.stop_derived().await;
        // the last totals of a clean stop are written before anything else goes (D-571)
        self.stop_derived_persistence().await;
        self.stop_alarms().await;
        self.stop_logger().await;
        self.stop_streams().await;
        self.stop_stream_links(|_| false).await;
        self.stop_publisher().await;
        if let Some(h) = self.sparkplug.lock().await.1.take() {
            h.stop(NORTH_STOP_GRACE).await;
        }
        *lock(&self.sparkplug_outbox) = None;
        if let Some(h) = self.opcua.lock().await.1.take() {
            h.stop(NORTH_STOP_GRACE).await;
        }
        {
            let mut modbus = self.modbus.lock().await;
            if let Some(h) = modbus.1.take() {
                h.stop(NORTH_STOP_GRACE).await;
            }
            modbus.0 = None; // the next activation starts it again
        }
        {
            let mut iec104 = self.iec104.lock().await;
            if let Some(h) = iec104.1.take() {
                h.stop(NORTH_STOP_GRACE).await;
            }
            iec104.0 = None; // the next activation starts it again
            let mut dnp3 = self.dnp3.lock().await;
            if let Some(h) = dnp3.1.take() {
                h.stop(NORTH_STOP_GRACE).await;
            }
            dnp3.0 = None; // the next activation starts it again
        }
        let workers: Vec<Arc<ChannelWorker>> = wlock(&self.state).workers.drain(..).map(|(_, w)| w).collect();
        wlock(&self.state).channel_cfg.clear();
        for w in workers {
            w.stop().await;
        }
        if let Some(link) = self.link() {
            link.stop();
            let task = lock(&self.link_task).take();
            if let Some(mut task) = task {
                if tokio::time::timeout(Duration::from_secs(5), &mut task).await.is_err() {
                    task.abort();
                }
            }
            lock(link.saf()).close();
        }
        info!("poller_stopped");
    }

    /// Watch the north agents (alarms, logger, streams, MQTT publisher, Sparkplug, OPC UA): one whose task has ended
    /// while the node runs (a panic or an error) is started again, with a pause that doubles from 5 s to 60 s while it
    /// keeps failing. Until then `/health` says `degraded` and names it (`north_failed`).
    pub fn spawn_supervisor(self: &Arc<Self>) {
        let me = self.clone();
        *lock(&self.supervisor_task) = Some(tokio::spawn(async move { me.supervise().await }));
    }

    async fn supervise(&self) {
        let mut backoff = RestartBackoff::default();
        loop {
            tokio::time::sleep(SUPERVISE_EVERY).await;
            let failed = self.finished_north().await;
            *lock(&self.north_failed) = failed.iter().map(|s| s.to_string()).collect();
            let now = std::time::Instant::now();
            backoff.forget_healthy(&failed, now);
            for name in failed {
                if !backoff.due(name, now) {
                    continue;
                }
                let _reload = self.reload_lock.lock().await;
                let tries = backoff.record(name, std::time::Instant::now());
                self.restart_north(name).await;
                self.north_restarts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                warn!(agent = name, attempt = tries, "north.plugin_restarted");
            }
        }
    }

    async fn finished_north(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        let done = |h: &Option<NorthHandle>| h.as_ref().is_some_and(NorthHandle::is_finished);
        if done(&*self.alarm_task.lock().await) {
            out.push("alarms");
        }
        if done(&*self.logger_task.lock().await) {
            out.push("logger");
        }
        if done(&*self.streams_task.lock().await) {
            out.push("streams");
        }
        if done(&*self.north.lock().await) {
            out.push("mqtt");
        }
        if done(&self.sparkplug.lock().await.1) {
            out.push("sparkplug");
        }
        if done(&self.opcua.lock().await.1) {
            out.push("opcua");
        }
        if done(&self.modbus.lock().await.1) {
            out.push("modbus");
        }
        if done(&self.iec104.lock().await.1) {
            out.push("iec104");
        }
        if done(&self.dnp3.lock().await.1) {
            out.push("dnp3");
        }
        out
    }

    async fn restart_north(&self, name: &str) {
        match name {
            "alarms" => self.restart_alarms().await,
            "logger" => self.restart_logger().await,
            "streams" => self.restart_streams().await,
            "mqtt" => self.restart_publisher().await,
            "sparkplug" => self.restart_sparkplug(true).await,
            "opcua" => self.restart_opcua(true).await,
            "modbus" => self.restart_modbus(true).await,
            "iec104" => self.restart_iec104(true).await,
            "dnp3" => self.restart_dnp3(true).await,
            _ => {}
        }
    }

    /// What the engine says about an outbox file at start (SAF-03): the problems `opencap check` also reports, as
    /// events. Nothing here stops the node; an unusable path shows again as `saf.open_failed` when it is opened.
    fn report_outbox_location(&self, agent: &str, path: &std::path::Path) {
        let report = opencap_north::saf_check::check_location(agent, path);
        for e in &report.errors {
            error!(agent, path = %path.display(), detail = %e, "saf.location_invalid");
        }
        for w in &report.warnings {
            warn!(agent, path = %path.display(), detail = %w, "saf.location_warning");
        }
    }

    /// Every durable agent's outbox: `(agent, kind, outbox)`.
    fn outboxes(&self) -> Vec<(String, &'static str, SafOutbox)> {
        let mut out: Vec<(String, &'static str, SafOutbox)> = Vec::new();
        if let Some(link) = self.link() {
            out.push((MQTT_AGENT.to_string(), "mqtt", link.saf().clone()));
        }
        if let Some(o) = lock(&self.sparkplug_outbox).clone() {
            out.push(("sparkplug".to_string(), "sparkplug", o));
        }
        if let Ok(logger) = &*lock(&self.logger_status) {
            out.extend(logger.outboxes().into_iter().map(|(agent, o)| (agent, "logger", o)));
        }
        for (name, l) in lock(&self.stream_links).iter() {
            out.push((format!("streams-{name}"), "streams", l.outbox.clone()));
        }
        out
    }

    /// One snapshot of every outbox: the API, `/metrics`, the system tags and `/health` all read these.
    fn outbox_statuses(&self) -> Vec<(&'static str, SafStatus)> {
        self.outboxes().into_iter().map(|(_, kind, o)| (kind, lock(&o).status())).collect()
    }

    /// Set `stream_count{stream,counter}` from what the running streams have done (RFC 0006).
    fn refresh_stream_metrics(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let g = &opencap_core::metrics::METRICS.stream_count;
        g.reset();
        let run = lock(&self.streams_status);
        let set = |stream: &str, counter: &str, n: u64| {
            g.with_label_values(&[stream, counter]).set(i64::try_from(n).unwrap_or(i64::MAX));
        };
        for (id, st) in &run.stats {
            set(id, "frames", st.get(&st.frames));
            set(id, "messages", st.get(&st.messages));
            set(id, "skipped", st.get(&st.skipped));
            set(id, "filtered", st.get(&st.filtered));
            set(id, "errors", st.get(&st.errors));
        }
        for (id, d) in &run.delivery {
            set(id, "queued", d.queued.load(Relaxed));
            set(id, "rate_limited", d.rate_limited.load(Relaxed));
            set(id, "refused", d.refused.load(Relaxed));
            set(id, "paused_dropped", d.paused_dropped.load(Relaxed));
            set(id, "rejected", d.rejected.load(Relaxed));
            set(id, "ring_dropped", d.ring_dropped.load(Relaxed));
        }
        drop(run);
        let sg = &opencap_core::metrics::METRICS.stream;
        for g in [&sg.published, &sg.dropped, &sg.skipped, &sg.script_errors, &sg.rejected] {
            g.reset();
        }
        for g in [&sg.outbox_messages, &sg.outbox_bytes, &sg.state] {
            g.reset();
        }
        sg.lag_seconds.reset();
        sg.rate_per_second.reset();
        let mut states = Vec::new();
        Source::refresh_streams(self, &mut states);
        let n = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        for st in &states {
            let l = [st.id.as_str()];
            sg.published.with_label_values(&l).set(n(st.published));
            sg.dropped.with_label_values(&l).set(n(st.dropped));
            sg.skipped.with_label_values(&l).set(n(st.skipped));
            sg.script_errors.with_label_values(&l).set(n(st.errors));
            sg.rejected.with_label_values(&l).set(n(st.rejected));
            sg.outbox_messages.with_label_values(&l).set(n(st.outbox_messages));
            sg.outbox_bytes.with_label_values(&l).set(n(st.outbox_bytes));
            sg.lag_seconds.with_label_values(&l).set(st.lag_s);
            sg.rate_per_second.with_label_values(&l).set(st.rate_per_s);
            sg.state.with_label_values(&[st.id.as_str(), st.state.as_str()]).set(1);
        }
    }

    /// Set the per-agent gauges of `/metrics` from one snapshot (SAF-14).
    fn refresh_outbox_metrics(&self) {
        let g = &opencap_core::metrics::METRICS.outbox;
        g.reset();
        for (_, st) in self.outbox_statuses() {
            let a = [st.agent.as_str()];
            g.messages.with_label_values(&a).set(st.messages as i64);
            g.bytes.with_label_values(&a).set(st.bytes as i64);
            g.age_s.with_label_values(&a).set(st.oldest_age_s.unwrap_or(0.0));
            g.capacity_bytes.with_label_values(&a).set(st.capacity_bytes as i64);
            g.disk_free_bytes.with_label_values(&a).set(st.disk_usable_bytes().unwrap_or(0) as i64);
            g.full.with_label_values(&a).set(i64::from(st.full));
            g.available.with_label_values(&a).set(i64::from(st.available));
            g.paused.with_label_values(&a).set(i64::from(st.paused));
            g.disk_low.with_label_values(&a).set(i64::from(st.disk_low));
        }
    }

    // --- channels ---------------------------------------------------------------

    fn selected(&self, channels: &[Channel]) -> Vec<Channel> {
        channels
            .iter()
            .filter(|c| c.enabled && self.only.as_ref().is_none_or(|o| o.contains(&c.name)))
            .cloned()
            .collect()
    }

    fn active_channels(&self) -> Vec<Channel> {
        self.selected(&rlock(&self.loaded).channels)
    }

    /// Start, stop or restart workers so they match `channels`. Returns what changed.
    fn apply_channels(&self, channels: &[Channel]) -> Value {
        let wanted: IndexMap<String, Channel> =
            self.selected(channels).into_iter().map(|c| (c.name.clone(), c)).collect();
        let new_cfg: HashMap<String, ChannelDigest> =
            wanted.iter().map(|(n, c)| (n.clone(), channel_digest(c))).collect();
        let (mut started, mut restarted, mut stopped, mut unchanged) = (vec![], vec![], vec![], vec![]);
        let stats_interval_s = rlock(&self.loaded).poller.stats_interval_s;
        let mut st = wlock(&self.state);
        st.registry = Registry::build(wanted.values(), &self.factory);
        // the devices that have dynamic tags, before any worker starts: a worker follows the registry's entry for its device
        self.dynamic
            .configure(st.registry.plans.values().filter(|p| p.ok() && p.device.enabled).map(|p| p.device.clone()));
        let names: Vec<String> = st.workers.keys().cloned().collect();
        for name in names {
            if !wanted.contains_key(&name) {
                if let Some(w) = st.workers.shift_remove(&name) {
                    tokio::spawn(async move { w.stop().await });
                }
                stopped.push(name);
            }
        }
        for (name, ch) in &wanted {
            if st.workers.contains_key(name) && st.channel_cfg.get(name) == new_cfg.get(name) {
                unchanged.push(name.clone());
                continue;
            }
            if let Some(old) = st.workers.shift_remove(name) {
                tokio::spawn(async move { old.stop().await });
                restarted.push(name.clone());
            } else {
                started.push(name.clone());
            }
            // Every device gets a slot (disabled ones too, so the API can list their tags);
            // the worker registers the devices it polls again and keeps their writers,
            // which makes the previous worker's writers stale (ADR-0005: one writer).
            for dev in &ch.devices {
                self.store.register(dev);
            }
            let plans = ch
                .devices
                .iter()
                .filter_map(|d| st.registry.plans.get(&d.id).map(|p| (d.id.clone(), p.clone())))
                .collect();
            let me = self.me.clone();
            let on_cycle: opencap_core::worker::OnCycle = Arc::new(move |id: &str| {
                if let Some(p) = me.upgrade() {
                    p.systags.mark(id);
                    p.check_ready();
                }
            });
            let opts = WorkerOptions {
                stats_interval_s,
                on_cycle: Some(on_cycle),
                fence: Some(self.fence.clone()),
                dynamic: Some(self.dynamic.clone()),
                ..Default::default()
            };
            let worker = ChannelWorker::new(ch, &plans, self.store.clone(), self.factory.clone(), opts);
            worker.start();
            st.workers.insert(name.clone(), worker);
        }
        st.channel_cfg = new_cfg;
        // Devices of channels (or channels' devices) the reload removed: drop their slots, so their tags
        // disappear from the store (a later register continues the version counter).
        let now_ids: HashSet<String> = wanted.values().flat_map(|c| c.devices.iter().map(|d| d.id.clone())).collect();
        for gone in st.device_ids.difference(&now_ids) {
            self.store.unregister(gone);
            self.store.unregister(&opencap_core::dynamic::slot_name(gone));
        }
        // a device that no longer has dynamic tags loses their slot (a device that still has them keeps its own)
        for id in now_ids.iter().filter(|id| !self.dynamic.is_enabled(id)) {
            self.store.unregister(&opencap_core::dynamic::slot_name(id));
        }
        st.device_ids = now_ids;
        json!({"started": started, "restarted": restarted, "stopped": stopped, "unchanged": unchanged})
    }

    // --- derived tags -------------------------------------------------------------

    /// The devices every north plugin publishes: the enabled devices of the active channels, and the virtual devices of
    /// the enabled derived tags (the same `Device` model, driver `derived`, never polled).
    ///
    /// The set is cached: when it equals the one handed out last the same `Arc` comes back, so the agents (and the
    /// fingerprints that tell whether one must restart) share one allocation instead of one clone of every tag each.
    /// The comparison runs on borrowed devices; a changed set is cloned once.
    fn publish_devices(&self) -> Arc<Vec<Device>> {
        let derived = self.derived_devices();
        let mut cache = lock(&self.publish_set);
        let loaded = rlock(&self.loaded);
        let live = || {
            loaded
                .channels
                .iter()
                .filter(|c| c.enabled && self.only.as_ref().is_none_or(|o| o.contains(&c.name)))
                .flat_map(|c| c.devices.iter())
                .filter(|d| d.enabled)
        };
        let mut cached = cache.iter();
        let same = live().all(|d| cached.next() == Some(d))
            && derived.iter().all(|d| cached.next() == Some(d))
            && cached.next().is_none();
        if same {
            return cache.clone();
        }
        let mut devices: Vec<Device> = live().cloned().collect();
        devices.extend(derived);
        *cache = Arc::new(devices);
        cache.clone()
    }

    /// The virtual devices of the derived tags, with the default topic of a device.
    fn derived_devices(&self) -> Vec<Device> {
        let l = rlock(&self.loaded);
        let prefix = l.poller.mqtt.topic_prefix.clone();
        let mut out: Vec<_> =
            opencap_core::config::derived::virtual_channels(&l.derived).into_iter().flat_map(|c| c.devices).collect();
        for d in &mut out {
            if d.publish.topic.is_none() {
                d.publish.topic = Some(opencap_core::config::default_topic(d, &prefix));
            }
        }
        out
    }

    fn is_derived_device(&self, device_id: &str) -> bool {
        lock(&self.derived.devices).contains(device_id)
    }

    /// Health of a device for the status topics: a polled device from its worker, a virtual device is `ok` while the
    /// derived task runs (each tag's own quality says more).
    fn status_reader(&self) -> DeviceStatusReader {
        let me = self.me.clone();
        DeviceStatusReader::new(move |id: &str| {
            let p = me.upgrade()?;
            if p.is_derived_device(id) {
                return Some(opencap_core::health::HealthStatus {
                    state: opencap_core::health::State::Ok,
                    last_good: None,
                    errors: 0,
                });
            }
            p.worker_for(id).and_then(|w| w.health(id))
        })
    }

    async fn stop_derived(&self) {
        if let Some((stop, task)) = self.derived.task.lock().await.take() {
            stop.cancel();
            let _ = tokio::time::timeout(NORTH_STOP_GRACE, task).await;
        }
    }

    /// Keep the state file of the persisted totalizers (D-571): read it once, when the first totalizer that persists
    /// is built, then write it every `persist_interval_s` and at a clean stop. Without such a totalizer nothing runs
    /// and no file is written.
    async fn ensure_derived_persistence(&self, specs: &[opencap_core::config::derived::DerivedSpec]) {
        use opencap_streams::derived::state::{load_into, Persister};
        let (node, saf_path) = {
            let l = rlock(&self.loaded);
            (l.poller.derived.clone(), l.poller.saf.path.clone())
        };
        let wanted = specs.iter().any(opencap_core::config::derived::DerivedSpec::persists);
        let path = node.file(&saf_path);
        let interval = Duration::from_secs(node.persist_interval_s);
        let mut cur = self.derived.persist.lock().await;
        if let Some(run) = cur.as_ref() {
            if wanted && run.path == path && run.interval == interval {
                return;
            }
            // not wanted any more, or another file or interval: write what there is and stop
            if let Some(run) = cur.take() {
                *lock(&self.derived.persister) = None;
                run.stop.cancel();
                let _ = tokio::time::timeout(NORTH_STOP_GRACE, run.task).await;
            }
        }
        let status = self.derived.shared.persistence.clone();
        if !wanted {
            lock(&status).running = false;
            return;
        }
        let totals = self.derived.state.totals.clone();
        let persister = Persister::new(path.clone(), totals.clone(), status.clone());
        if !self.derived.state_read.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let path2 = path.clone();
            let totals2 = totals.clone();
            let loaded = tokio::task::spawn_blocking(move || load_into(&path2, &totals2)).await;
            if let Ok(loaded) = loaded {
                let mut st = lock(&status);
                st.restored = loaded.restored;
                st.problem = loaded.problem;
            }
        }
        persister.assume_written();
        {
            let mut st = lock(&status);
            st.file = Some(path.clone());
            st.interval_s = node.persist_interval_s;
            st.running = true;
        }
        let stop = tokio_util::sync::CancellationToken::new();
        let persister = Arc::new(persister);
        *lock(&self.derived.persister) = Some(persister.clone());
        let task = tokio::spawn(persister.run(interval, stop.clone()));
        *cur = Some(PersistRun { path, interval, stop, task });
    }

    /// Write the totals one last time and stop the writer.
    async fn stop_derived_persistence(&self) {
        if let Some(run) = self.derived.persist.lock().await.take() {
            *lock(&self.derived.persister) = None;
            run.stop.cancel();
            let _ = tokio::time::timeout(NORTH_STOP_GRACE, run.task).await;
            lock(&self.derived.shared.persistence).running = false;
        }
    }

    /// (Re)start the derived-tag task from the loaded config: stop the old one, register the virtual devices, drop the
    /// ones the project no longer has, and run. Totals and window samples are kept; `ctx.state` of a script is not.
    async fn restart_derived(&self) {
        self.stop_derived().await;
        let (specs, limits, channels) = {
            let l = rlock(&self.loaded);
            (l.derived.clone(), l.poller.streams.script, l.channels.clone())
        };
        self.ensure_derived_persistence(&specs).await;
        let dtypes: HashMap<String, opencap_core::config::DType> = channels
            .iter()
            .flat_map(|c| c.devices.iter().map(move |d| (c, d)))
            .flat_map(|(c, d)| d.tags.iter().map(move |t| (format!("{}/{}/{}", c.name, d.name, t.name), t.dtype)))
            .collect();
        let dtype_of = move |p: &str| dtypes.get(p).copied();
        let task = opencap_streams::derived::DerivedTask::new(
            self.store.clone(),
            &specs,
            &dtype_of,
            &limits,
            self.derived.state.clone(),
            Arc::new(opencap_core::value::now_utc),
            Some(&self.derived.shared),
        );
        for p in task.problems() {
            warn!(derived = %p.id, error = %p.message, "derived.build_failed");
        }
        let now: HashSet<String> = task.devices().into_iter().collect();
        for gone in lock(&self.derived.devices).difference(&now) {
            self.store.unregister(gone);
        }
        *lock(&self.derived.devices) = now;
        if specs.iter().all(|s| !s.enabled) {
            return;
        }
        let stop = tokio_util::sync::CancellationToken::new();
        let handle = tokio::spawn(task.run(stop.clone()));
        *self.derived.task.lock().await = Some((stop, handle));
    }

    // --- alarms -----------------------------------------------------------------

    /// Open the alarm file next to the outbox. A file that cannot be opened leaves the node polling and publishing,
    /// without alarms (docs/spec/alarms.md section 6).
    fn open_alarms(&self, cfg: &PollerConfig) {
        let path = cfg.alarms.file(&cfg.saf.path);
        let opened = Alarms::open(&path, &cfg.alarms).map_err(|e| {
            let reason = format!("the alarm file {} cannot be opened: {e}", path.display());
            error!(error = %reason, "alarm.store_failed");
            reason
        });
        let _ = self.alarms.set(opened);
    }

    async fn stop_alarms(&self) {
        if let Some(old) = self.alarm_task.lock().await.take() {
            old.stop(NORTH_STOP_GRACE).await;
        }
    }

    /// Hand the running definitions to the alarms and (re)start their task (at start and after a reload).
    async fn restart_alarms(&self) {
        let mut task = self.alarm_task.lock().await;
        if let Some(old) = task.take() {
            old.stop(NORTH_STOP_GRACE).await;
        }
        let Some(Ok(alarms)) = self.alarms.get() else { return };
        let (defs, node, payload, prefix, derived) = {
            let l = rlock(&self.loaded);
            (
                l.alarms.clone(),
                l.poller.alarms.clone(),
                l.poller.payload.clone(),
                l.poller.mqtt.topic_prefix.clone(),
                opencap_core::config::derived::virtual_channels(&l.derived),
            )
        };
        let mut channels = self.active_channels();
        channels.extend(derived);
        alarms.configure(&defs, &channels, &node, AlarmNow::real());
        let publish = self.link().filter(|_| node.mqtt).map(|link| {
            let sink: Arc<dyn Sink> = link;
            AlarmPublish { sink, devices: self.publish_devices(), payload, topic_prefix: prefix }
        });
        let ctx = NorthContext::new(opencap_alarms::engine::KIND, self.store.reader(), self.status_reader());
        *task = Some(plugin::spawn(Box::new(AlarmEngine::new(alarms.clone(), publish)), ctx));
    }

    // --- output streams ---------------------------------------------------------

    async fn stop_streams(&self) {
        if let Some(old) = self.streams_task.lock().await.take() {
            old.stop(NORTH_STOP_GRACE).await;
        }
    }

    /// Build the project's streams over the running tags and (re)start their task (at start and after a reload).
    /// Nothing runs while `streams.enabled` is false or the project has no enabled stream; a stream that cannot be
    /// built is listed with its reason and the others run. The sink only counts until the outbox and the MQTT sink
    /// arrive (RFC 0006 P1 step 3).
    async fn restart_streams(&self) {
        let mut task = self.streams_task.lock().await;
        if let Some(old) = task.take() {
            old.stop(NORTH_STOP_GRACE).await;
        }
        let (specs, node, derived) = {
            let l = rlock(&self.loaded);
            (l.streams.clone(), l.poller.streams.clone(), opencap_core::config::derived::virtual_channels(&l.derived))
        };
        let mut run =
            StreamsRun { declared: specs.iter().map(|s| (s.id.clone(), s.enabled)).collect(), ..Default::default() };
        if specs.iter().all(|s| !s.enabled) {
            run.idle = Some(if specs.is_empty() {
                "the project defines no stream".into()
            } else {
                "no stream is enabled".into()
            });
        } else if !node.enabled {
            run.idle = Some("streams.enabled is false in node.yaml".into());
        }
        if run.idle.is_some() {
            *lock(&self.streams_status) = run;
            return;
        }
        let mut channels = self.active_channels();
        channels.extend(derived);
        let catalog = opencap_streams::catalog::Catalog::from_channels(&channels);
        let events = self.stream_events();
        let (links, outs) = self.reconcile_stream_links(&specs).await;
        let dead = Arc::new(crate::streams_dead::DeadLetters::open(std::path::Path::new(&node.outbox_dir)));
        let (routing, delivery) = crate::streams_sink::RoutingSink::new(&specs, &links, &outs, &dead);
        run.dead = Some(dead);
        {
            let paused = lock(&self.paused_streams);
            for (id, d) in &delivery {
                d.paused.store(paused.contains(id), std::sync::atomic::Ordering::Relaxed);
            }
        }
        run.delivery = delivery;
        let routing = Arc::new(routing);
        run.sink = Some(routing.clone());
        run.connection_of = specs.iter().map(|s| (s.id.clone(), s.sink.connection().to_string())).collect();
        let sink: Arc<dyn opencap_streams::engine::MessageSink> = routing;
        let clock: opencap_streams::engine::Clock = Arc::new(chrono::Utc::now);
        let plugin = opencap_streams::engine::StreamsPlugin::build(
            &specs,
            catalog,
            sink,
            clock,
            Some(events),
            opencap_streams::shape::ShapeLimits::from_node(&node.script),
        );
        run.stats = plugin.stats();
        run.selected = plugin.selected();
        run.problems = plugin.problems().iter().map(|p| (p.stream.clone(), p.message.clone())).collect();
        for (stream, why) in &run.problems {
            warn!(stream = %stream, error = %why, "stream.not_running");
        }
        *lock(&self.streams_status) = run;
        let ctx = NorthContext::new(opencap_streams::engine::KIND, self.store.reader(), self.status_reader());
        *task = Some(plugin::spawn(Box::new(plugin), ctx));
    }

    /// Stop the output connections `keep` does not name, close their outboxes, and wait for their tasks.
    async fn stop_stream_links(&self, keep: impl Fn(&str) -> bool) {
        let gone: Vec<(String, StreamLink)> = {
            let mut links = lock(&self.stream_links);
            let names: Vec<String> = links.keys().filter(|n| !keep(n)).cloned().collect();
            names.into_iter().filter_map(|n| links.remove(&n).map(|l| (n, l))).collect()
        };
        for (_, mut l) in gone {
            match &l.kind {
                LinkKind::Mqtt(link) => link.stop(),
                LinkKind::Out(_) => l.stop.cancel(),
            }
            if tokio::time::timeout(Duration::from_secs(1), &mut l.task).await.is_err() {
                l.task.abort();
            }
            lock(&l.outbox).close();
        }
    }

    /// One MQTT link, with its own outbox `streams-<name>`, for every connection an enabled stream sends to (at
    /// start and after a reload). A link whose settings did not change keeps running, with what is in its outbox.
    async fn reconcile_stream_links(
        &self,
        specs: &[opencap_core::config::streams::StreamSpec],
    ) -> (HashMap<String, Arc<MqttLink>>, HashMap<String, Arc<crate::streams_out::StreamOut>>) {
        use opencap_core::config::streams::ConnectionCfg;
        let (node, saf_cfg, instance) = {
            let l = rlock(&self.loaded);
            (l.poller.streams.clone(), l.poller.saf.clone(), l.poller.instance.clone())
        };
        let connections = rlock(&self.loaded).poller.connections.clone();
        // what each connection must carry: the size of its outbox and how fast it retries
        let mut wanted: std::collections::BTreeMap<String, (i64, i64, i64)> = std::collections::BTreeMap::new();
        for s in specs.iter().filter(|s| s.enabled) {
            let e = wanted.entry(s.sink.connection().to_string()).or_insert((0, i64::MAX, 0));
            if s.delivery.durable {
                e.0 = e.0.saturating_add(s.delivery.max_bytes);
            }
            e.1 = e.1.min(s.delivery.retry.initial_ms);
            e.2 = e.2.max(s.delivery.retry.max_ms);
        }
        wanted.retain(|name, _| connections.contains_key(name));
        let fingerprints: HashMap<String, Value> = wanted
            .iter()
            .map(|(name, w)| {
                (
                    name.clone(),
                    json!({"connection": connections.get(name), "instance": instance, "dir": node.outbox_dir,
                                      "max_bytes": w.0, "retry": [w.1, w.2], "saf": saf_cfg}),
                )
            })
            .collect();
        let unchanged: std::collections::HashSet<String> = {
            let links = lock(&self.stream_links);
            fingerprints
                .iter()
                .filter(|(n, f)| links.get(*n).is_some_and(|l| &l.fingerprint == *f))
                .map(|(n, _)| n.clone())
                .collect()
        };
        self.stop_stream_links(|n| unchanged.contains(n)).await;
        for (name, (max_bytes, retry_min, retry_max)) in &wanted {
            if lock(&self.stream_links).contains_key(name) {
                continue;
            }
            let Some(conn) = connections.get(name) else { continue };
            let ConnectionCfg::Mqtt { host, port, tls, username, password_env, client_id } = conn else {
                // an HTTP or file connection: an outbox, a drain and a sender
                let agent = format!("streams-{name}");
                let path = PathBuf::from(&node.outbox_dir).join(format!("{name}.sqlite"));
                self.report_outbox_location(&agent, &path);
                let saf = StoreAndForward::open_or_degraded(
                    &path,
                    (*max_bytes).max(1024 * 1024),
                    SafOptions::from_cfg(&agent, &saf_cfg),
                );
                let outbox: SafOutbox = Arc::new(StdMutex::new(saf));
                let out = crate::streams_out::StreamOut::new(name, conn.kind(), outbox.clone(), &instance);
                let Some(sender) = crate::streams_out::sender_for(conn, out.sinks()) else { continue };
                let stop = tokio_util::sync::CancellationToken::new();
                let retry = (
                    Duration::from_millis(u64::try_from(*retry_min).unwrap_or(500).max(10)),
                    Duration::from_millis(u64::try_from(*retry_max).unwrap_or(30_000).max(10)),
                );
                let task = tokio::spawn(out.clone().run(sender, retry, stop.clone()));
                let fingerprint = fingerprints[name].clone();
                lock(&self.stream_links)
                    .insert(name.clone(), StreamLink { fingerprint, kind: LinkKind::Out(out), task, outbox, stop });
                continue;
            };
            let cfg = opencap_core::config::MqttCfg {
                host: host.clone(),
                port: i64::from(*port),
                tls: *tls,
                username: username.clone(),
                password_env: password_env.clone(),
                client_id: Some(client_id.clone().unwrap_or_else(|| format!("{instance}-{name}"))),
                ..serde_json::from_value(json!({})).expect("the defaults of MqttCfg")
            };
            let agent = format!("streams-{name}");
            let path = PathBuf::from(&node.outbox_dir).join(format!("{name}.sqlite"));
            self.report_outbox_location(&agent, &path);
            // a connection of non-durable streams only keeps a small outbox (test messages)
            let saf = StoreAndForward::open_or_degraded(
                &path,
                (*max_bytes).max(1024 * 1024),
                SafOptions::from_cfg(&agent, &saf_cfg),
            );
            let outbox: SafOutbox = Arc::new(StdMutex::new(saf));
            let opts = LinkOptions {
                backoff_min_s: (*retry_min as f64 / 1000.0).max(0.05),
                backoff_max_s: (*retry_max as f64 / 1000.0).max(0.05),
                status_topic: false,
                ..LinkOptions::default()
            };
            let link = Arc::new(MqttLink::new(cfg, &instance, outbox.clone(), opts));
            let task = tokio::spawn(link.clone().run());
            let fingerprint = fingerprints[name].clone();
            lock(&self.stream_links).insert(
                name.clone(),
                StreamLink {
                    fingerprint,
                    kind: LinkKind::Mqtt(link),
                    task,
                    outbox,
                    stop: tokio_util::sync::CancellationToken::new(),
                },
            );
        }
        let links = lock(&self.stream_links);
        let mut mqtt = HashMap::new();
        let mut outs = HashMap::new();
        for (n, l) in links.iter() {
            match &l.kind {
                LinkKind::Mqtt(m) => {
                    mqtt.insert(n.clone(), m.clone());
                }
                LinkKind::Out(o) => {
                    outs.insert(n.clone(), o.clone());
                }
            }
        }
        (mqtt, outs)
    }

    /// The engine's events a stream can trigger on, parsed from the log lines the formatter writes.
    fn stream_events(&self) -> tokio::sync::broadcast::Receiver<opencap_streams::trigger::EventObs> {
        let (tx, rx) = tokio::sync::broadcast::channel(256);
        let mut lines = opencap_core::eventlog::global().subscribe_events();
        tokio::spawn(async move {
            loop {
                match lines.recv().await {
                    Ok(line) => {
                        if let Some(ev) = opencap_streams::engine::parse_event_line(&line, chrono::Utc::now()) {
                            if tx.send(ev).is_err() {
                                break; // the streams task is gone (a reload built a new one)
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        rx
    }

    // --- data logger ------------------------------------------------------------

    async fn stop_logger(&self) {
        if let Some(old) = self.logger_task.lock().await.take() {
            old.stop(NORTH_STOP_GRACE).await;
        }
        *lock(&self.logger_status) = Err("the logger is stopped".into());
    }

    /// Open the destinations' outboxes and run the project's log groups (at start and after a reload). A node with no
    /// destination runs no logger.
    async fn restart_logger(&self) {
        let mut task = self.logger_task.lock().await;
        if let Some(old) = task.take() {
            old.stop(NORTH_STOP_GRACE).await;
        }
        let (node, directory, groups, derived, saf_cfg) = {
            let l = rlock(&self.loaded);
            (
                l.poller.logger.clone(),
                l.poller.logger.directory(&l.poller.saf.path),
                l.log_groups.clone(),
                opencap_core::config::derived::virtual_channels(&l.derived),
                l.poller.saf.clone(),
            )
        };
        if node.destinations.is_empty() {
            *lock(&self.logger_status) =
                Err("the node defines no destination (node.yaml: logger.destinations), so no log group runs".into());
            return;
        }
        let mut channels = self.active_channels();
        channels.extend(derived);
        let env: opencap_datalogger::sink::Env = Arc::new(|name| std::env::var(name).ok());
        for name in node.destinations.keys() {
            self.report_outbox_location(&format!("logger-{name}"), &directory.join(format!("{name}.sqlite")));
        }
        let (logger, status) = LoggerPlugin::build_with(&node, &directory, &groups, &channels, env, &saf_cfg);
        *lock(&self.logger_status) = Ok(status);
        let ctx = NorthContext::new(opencap_datalogger::engine::KIND, self.store.reader(), self.status_reader());
        *task = Some(plugin::spawn(Box::new(logger), ctx));
    }

    // --- publisher --------------------------------------------------------------

    /// (Re)start the `mqtt` north plugin over the active devices; the MQTT link (connection,
    /// outbox) is kept.
    async fn restart_publisher(&self) {
        let mut north = self.north.lock().await;
        if let Some(old) = north.take() {
            old.stop(NORTH_STOP_GRACE).await;
        }
        let Some(link) = self.link() else { return };
        let devices = self.publish_devices();
        let status = self.status_reader();
        let (cfg, prefix) = {
            let l = rlock(&self.loaded);
            (l.poller.payload.clone(), l.poller.mqtt.topic_prefix.clone())
        };
        let outbox = link.saf().clone();
        let sink: Arc<dyn Sink> = link;
        let publisher = Publisher::new(devices, sink, cfg, PublisherOptions::default(), &prefix);
        let ctx = NorthContext::new(MQTT_AGENT, self.store.reader(), status).with_outbox(outbox);
        *north = Some(plugin::spawn(Box::new(publisher), ctx));
    }

    /// (Re)start the Sparkplug edge node (#51) when its config, the broker settings or the
    /// device set changed (its births list every metric), or always with `force`. A new node is a
    /// new MQTT session: NDEATH of the old one, then CONNECT and births.
    async fn restart_sparkplug(&self, force: bool) {
        let (poller, devices) = {
            let l = rlock(&self.loaded);
            drop(l);
            (rlock(&self.loaded).poller.clone(), self.publish_devices())
        };
        let fingerprint = Fingerprint {
            settings: json!({"sparkplug": poller.sparkplug, "mqtt": poller.mqtt, "instance": poller.instance}),
            devices: devices.clone(),
        };
        let mut guard = self.sparkplug.lock().await;
        if !force && guard.0.as_ref() == Some(&fingerprint) {
            return;
        }
        if let Some(h) = guard.1.take() {
            h.stop(NORTH_STOP_GRACE).await;
        }
        guard.0 = Some(fingerprint);
        *lock(&self.sparkplug_outbox) = None;
        if !poller.sparkplug.enabled {
            return;
        }
        // the node's own outbox: `sparkplug.outbox`, else `<saf.dir>/sparkplug.sqlite` (SAF-19), taking over the file an
        // earlier version kept in `data/` when there is one
        let path = poller.sparkplug.outbox_path(&poller.saf);
        *lock(&self.sparkplug_outbox) = None;
        if poller.sparkplug.outbox.is_none() {
            let old = PathBuf::from(opencap_core::config::SPARKPLUG_LEGACY_OUTBOX);
            match adopt_legacy(&old, &path) {
                Adoption::Moved => {
                    info!(from = %old.display(), to = %path.display(), "saf.adopted");
                }
                // both files exist: the new one is used and the old one is left as it is
                Adoption::BothExist => warn!(old = %old.display(), new = %path.display(), "saf.legacy_ignored"),
                Adoption::Failed(e) => {
                    warn!(old = %old.display(), new = %path.display(), error = %e, "saf.adopt_failed")
                }
                Adoption::Nothing => {}
            }
        }
        self.report_outbox_location("sparkplug", &path);
        let saf = StoreAndForward::open_or_degraded(
            &path,
            poller.sparkplug.outbox_max_bytes,
            SafOptions::from_cfg("sparkplug", &poller.saf),
        );
        let outbox: SafOutbox = Arc::new(StdMutex::new(saf));
        let started = (|| -> Result<NorthHandle, String> {
            let node = opencap_north_sparkplug::node::NodeConfig::build(&poller, &devices, FIRM_VERSION)?;
            let status = self.status_reader();
            let ctx = NorthContext::new(opencap_north_sparkplug::node::KIND, self.store.reader(), status)
                .with_outbox(outbox.clone());
            Ok(plugin::spawn(Box::new(opencap_north_sparkplug::node::SparkplugNode::new(node)), ctx))
        })();
        if started.is_ok() {
            *lock(&self.sparkplug_outbox) = Some(outbox);
        }
        match started {
            Ok(h) => guard.1 = Some(h),
            Err(e) => error!(error = %e, "sparkplug_start_failed"),
        }
    }

    /// (Re)start the OPC UA server (#50) when its config or the device set changed (the address space
    /// is built from the devices), or always with `force`. Clients reconnect to the new server.
    async fn restart_opcua(&self, force: bool) {
        let (cfg, devices) = (rlock(&self.loaded).poller.opcua_server.clone(), self.publish_devices());
        let fingerprint = Fingerprint { settings: json!({"opcua_server": cfg}), devices: devices.clone() };
        let mut guard = self.opcua.lock().await;
        if !force && guard.0.as_ref() == Some(&fingerprint) {
            return;
        }
        if let Some(h) = guard.1.take() {
            h.stop(NORTH_STOP_GRACE).await;
        }
        guard.0 = Some(fingerprint);
        *lock(&self.opcua_status) = None;
        if !cfg.enabled {
            return;
        }
        let endpoint = cfg.endpoint.clone();
        let failed = opencap_north_opcua::OpcUaStatus::new(&cfg);
        let north = match opencap_north_opcua::OpcUaNorth::new(cfg, devices, &|name| std::env::var(name).ok()) {
            Ok(n) => {
                let n = n.with_service_level(self.opcua_level.clone()).with_dynamic_tags(self.dynamic.clone());
                // a Read of a new dynamic tag waits for its first value only while the device can be asked: this node holds
                // its lease and the device is not demoted
                let (me, fence) = (self.me.clone(), self.fence.clone());
                let n = n.with_dynamic_gate(Arc::new(move |id: &str| {
                    let fenced =
                        (opencap_core::value::mono() * 1e6) as u64 >= fence.load(std::sync::atomic::Ordering::Relaxed);
                    !fenced
                        && me
                            .upgrade()
                            .and_then(|p| p.worker_for(id))
                            .and_then(|w| w.health(id))
                            .is_none_or(|h| h.state != opencap_core::health::State::Demoted)
                }));
                // the alarms of the node are shown to OPC UA clients as Alarms and Conditions events (read-only, D-582)
                match self.alarms.get() {
                    Some(Ok(alarms)) => n.with_alarms(alarms.clone()),
                    _ => n,
                }
            }
            Err(e) => {
                error!(endpoint = %endpoint, error = %e, "opcua_server_start_failed");
                // the status page says why instead of showing nothing
                failed.set_error(e.clone());
                *lock(&self.opcua_status) = Some(failed);
                return;
            }
        };
        *lock(&self.opcua_status) = Some(north.status());
        let status = self.status_reader();
        let ctx = NorthContext::new(opencap_north_opcua::KIND, self.store.reader(), status);
        guard.1 = Some(plugin::spawn(Box::new(north), ctx));
    }

    /// (Re)start the Modbus TCP server when its config or the device set changed (the map is resolved against the
    /// devices), or always with `force`. Clients reconnect to the new server.
    async fn restart_modbus(&self, force: bool) {
        let (cfg, devices) = (rlock(&self.loaded).poller.modbus_server.clone(), self.publish_devices());
        let fingerprint = Fingerprint { settings: json!({"modbus_server": cfg}), devices: devices.clone() };
        let mut guard = self.modbus.lock().await;
        if !force && guard.0.as_ref() == Some(&fingerprint) {
            return;
        }
        if let Some(h) = guard.1.take() {
            h.stop(NORTH_STOP_GRACE).await;
        }
        guard.0 = Some(fingerprint);
        // a server that is replaced shows why the old one failed until it listens itself
        let old = lock(&self.modbus_status).take();
        let status = opencap_north_modbus::ModbusStatus::new(&cfg);
        if !cfg.enabled {
            *lock(&self.modbus_status) = Some(status);
            return;
        }
        let bind = format!("{}:{}", cfg.bind, cfg.port);
        let north = match opencap_north_modbus::ModbusNorth::new(cfg, &devices) {
            Ok(n) => n,
            Err(e) => {
                error!(bind = %bind, error = %e, "modbus_server_start_failed");
                // the status page says why instead of showing nothing
                status.set_start_error(e);
                *lock(&self.modbus_status) = Some(status);
                return;
            }
        };
        let status = north.status();
        if let Some(old) = &old {
            status.inherit_error(old);
        }
        *lock(&self.modbus_status) = Some(status);
        let ctx = NorthContext::new(opencap_north_modbus::KIND, self.store.reader(), self.status_reader());
        guard.1 = Some(plugin::spawn(Box::new(north), ctx));
    }

    /// (Re)start the IEC 60870-5-104 server when its config or the device set changed (the point map is resolved against
    /// the devices), or always with `force`. Masters reconnect to the new server.
    async fn restart_iec104(&self, force: bool) {
        let (cfg, devices) = (rlock(&self.loaded).poller.iec104_server.clone(), self.publish_devices());
        let fingerprint = Fingerprint { settings: json!({"iec104_server": cfg}), devices: devices.clone() };
        let mut guard = self.iec104.lock().await;
        if !force && guard.0.as_ref() == Some(&fingerprint) {
            return;
        }
        if let Some(h) = guard.1.take() {
            h.stop(NORTH_STOP_GRACE).await;
        }
        guard.0 = Some(fingerprint);
        let old = lock(&self.iec104_status).take();
        let status = opencap_north_iec104::Iec104Status::new(&cfg);
        if !cfg.enabled {
            *lock(&self.iec104_status) = Some(status);
            return;
        }
        let bind = format!("{}:{}", cfg.bind, cfg.port);
        let north = match opencap_north_iec104::Iec104North::new(cfg, &devices) {
            Ok(n) => n,
            Err(e) => {
                error!(bind = %bind, error = %e, "iec104_server_start_failed");
                status.set_start_error(e);
                *lock(&self.iec104_status) = Some(status);
                return;
            }
        };
        let status = north.status();
        if let Some(old) = &old {
            status.inherit_error(old);
        }
        *lock(&self.iec104_status) = Some(status);
        let ctx = NorthContext::new(opencap_north_iec104::KIND, self.store.reader(), self.status_reader());
        guard.1 = Some(plugin::spawn(Box::new(north), ctx));
    }

    /// (Re)start the DNP3 outstation when its config or the device set changed (the map is resolved against the devices),
    /// or always with `force`. Masters reconnect to the new server and get a restart indication.
    async fn restart_dnp3(&self, force: bool) {
        let (cfg, devices) = (rlock(&self.loaded).poller.dnp3_server.clone(), self.publish_devices());
        let fingerprint = Fingerprint { settings: json!({"dnp3_server": cfg}), devices: devices.clone() };
        let mut guard = self.dnp3.lock().await;
        if !force && guard.0.as_ref() == Some(&fingerprint) {
            return;
        }
        if let Some(h) = guard.1.take() {
            h.stop(NORTH_STOP_GRACE).await;
        }
        guard.0 = Some(fingerprint);
        let old = lock(&self.dnp3_status).take();
        let status = opencap_north_dnp3::Dnp3Status::new(&cfg);
        if !cfg.enabled {
            *lock(&self.dnp3_status) = Some(status);
            return;
        }
        let bind = format!("{}:{}", cfg.bind, cfg.port);
        let north = match opencap_north_dnp3::Dnp3North::new(cfg, &devices) {
            Ok(n) => n,
            Err(e) => {
                error!(bind = %bind, error = %e, "dnp3_server_start_failed");
                status.set_start_error(e);
                *lock(&self.dnp3_status) = Some(status);
                return;
            }
        };
        let status = north.status();
        if let Some(old) = &old {
            status.inherit_error(old);
        }
        *lock(&self.dnp3_status) = Some(status);
        let ctx = NorthContext::new(opencap_north_dnp3::KIND, self.store.reader(), self.status_reader());
        guard.1 = Some(plugin::spawn(Box::new(north), ctx));
    }

    /// What `/health` says about the servers the node offers to SCADA clients: enabled, listening, clients connected.
    fn north_servers_health(&self) -> Value {
        let cfg = rlock(&self.loaded).poller.clone();
        let opcua = lock(&self.opcua_status).clone();
        let health = |s: Option<opencap_north::server_status::ServerStatus>, enabled: bool| {
            s.map_or_else(|| json!({"enabled": enabled, "running": false, "connections": 0}), |s| s.health())
        };
        json!({
            "opcua": json!({"enabled": cfg.opcua_server.enabled, "running": opcua.as_ref().is_some_and(|s| s.running()),
                            "connections": opcua.as_ref().map_or(0, |s| s.sessions())}),
            "modbus": health(lock(&self.modbus_status).as_ref().map(|s| s.core().clone()), cfg.modbus_server.enabled),
            "iec104": health(lock(&self.iec104_status).as_ref().map(|s| s.core().clone()), cfg.iec104_server.enabled),
            "dnp3": health(lock(&self.dnp3_status).as_ref().map(|s| s.core().clone()), cfg.dnp3_server.enabled),
        })
    }

    async fn stop_publisher(&self) {
        if let Some(old) = self.north.lock().await.take() {
            old.stop(NORTH_STOP_GRACE).await;
        }
    }

    // --- reload -----------------------------------------------------------------

    /// SIGHUP / POST /reload: re-read config, restart only the channels that changed.
    pub async fn reload(&self) -> Result<Value, String> {
        self.reload_as(None).await
    }

    /// `by` = (token name, `api` or `ui`) when the API asked for the reload.
    pub async fn reload_as(&self, by: Option<(&str, &str)>) -> Result<Value, String> {
        let _guard = self.reload_lock.lock().await;
        let revision = config_revision(&self.config_dir); // before the read: an edit in between shows as pending
        let loaded = match load_config(&self.config_dir) {
            Ok(l) => l,
            Err(e) => {
                error!(error = %e, "reload_failed");
                return Err(e.to_string());
            }
        };
        if loaded.poller.mqtt != rlock(&self.loaded).poller.mqtt {
            // The link (connection, LWT topic) is built once at start; data and status topics
            // follow the new mqtt.topic_prefix now, everything else at restart (D-028).
            warn!(detail = "restart opencap to apply mqtt connection/LWT settings", "mqtt_settings_changed");
        }
        // stopped before the channels restart, so that a stopping worker raises and logs nothing
        self.stop_alarms().await;
        self.stop_logger().await;
        self.stop_streams().await;
        let channels = loaded.channels.clone();
        *wlock(&self.loaded) = loaded;
        *lock(&self.revision) = revision;
        #[cfg(feature = "writes")]
        if let Some(svc) = self.write_service.get() {
            svc.reconfigure(rlock(&self.loaded).poller.writes.clone());
        }
        if !self.active.load(std::sync::atomic::Ordering::SeqCst) {
            // a standby keeps the new project and polls nothing; it applies it when it becomes active
            // the standby's OPC UA server follows the project (its address space is built from the devices)
            self.restart_opcua(false).await;
            info!("config_reloaded_standby");
            return Ok(json!({"started": [], "restarted": [], "stopped": [], "unchanged": [], "standby": true}));
        }
        let changed = self.apply_channels(&channels);
        self.systags.rebuild();
        self.restart_derived().await;
        self.restart_alarms().await;
        self.restart_logger().await;
        self.restart_streams().await;
        self.systags.rebuild();
        self.restart_publisher().await;
        self.restart_sparkplug(false).await;
        self.restart_opcua(false).await;
        self.restart_modbus(false).await;
        self.restart_iec104(false).await;
        self.restart_dnp3(false).await;
        let n = |k: &str| changed[k].as_array().map(|a| a.len()).unwrap_or(0);
        let revision = config_revision(&self.config_dir);
        macro_rules! reloaded {
            ($($extra:tt)*) => {
                info!(
                    started = n("started"),
                    restarted = n("restarted"),
                    stopped = n("stopped"),
                    unchanged = n("unchanged"),
                    revision = %revision,
                    $($extra)*
                    "config_reloaded"
                )
            };
        }
        match by {
            Some((who, via)) => reloaded!(who = who, via = via,),
            None => reloaded!(),
        }
        Ok(changed)
    }

    // --- readiness (D-075) --------------------------------------------------------

    /// Enabled, polled devices that have not finished one cycle and are not demoted.
    fn waiting_devices(&self) -> Vec<String> {
        let st = rlock(&self.state);
        let mut out = Vec::new();
        for ch in self.active_channels() {
            if let Some(w) = st.workers.get(&ch.name) {
                out.extend(ch.devices.iter().filter(|d| w.awaiting_first_cycle(&d.id)).map(|d| d.id.clone()));
            }
        }
        out
    }

    /// Latch the initial scan once the north side is up and nothing waits. Sticky: a device
    /// added by a later reload never turns a ready process unready.
    fn check_ready(&self) {
        if self.ready_ms.get().is_none() && self.started_at.get().is_some() && self.waiting_devices().is_empty() {
            let _ = self.ready_ms.set(self.t0.elapsed().as_millis() as u64);
        }
    }

    // --- queries ----------------------------------------------------------------

    fn worker_for(&self, device_id: &str) -> Option<Arc<ChannelWorker>> {
        let channel = device_id.split_once('/').map(|(c, _)| c).unwrap_or(device_id);
        let st = rlock(&self.state);
        if !st.registry.plans.contains_key(device_id) {
            return None;
        }
        st.workers.get(channel).filter(|w| w.has_device(device_id)).cloned()
    }

    fn device_status_json(w: &ChannelWorker, id: &str) -> Value {
        match w.device_status(id) {
            Some(s) => {
                let mut out = json!({
                    "state": s.state.as_str(), "last_good": s.last_good, "errors": s.errors,
                    "cycle_ms": s.cycle_ms, "last_error": s.last_error, "last_reason": s.last_reason,
                    "connected": s.connected,
                });
                // only for a device with subscribed tags (D-460): a polled device's status is as it was
                if let Some(p) = &s.push {
                    out["push"] = json!({
                        "live": p.live, "subscribed_tags": p.subscribed_tags, "refused": p.refused,
                        "updates": p.updates, "overflow": p.overflow, "queued": p.queued,
                        "queue_capacity": p.queue_capacity,
                    });
                }
                out
            }
            None => json!({"state": "offline"}),
        }
    }
}

/// The port of an `opc.tcp://host:port/path` endpoint.
fn endpoint_port(endpoint: &str) -> Option<u16> {
    let rest = endpoint.split_once("://").map_or(endpoint, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or(rest);
    authority.rsplit_once(':').and_then(|(_, p)| p.parse().ok())
}

#[async_trait]
impl EngineView for Poller {
    fn standby_peer(&self) -> Option<String> {
        let cfg = rlock(&self.loaded).poller.redundancy.clone();
        if !cfg.enabled || !cfg.project_sync || self.active.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        // the nodes' API ports are not the redundancy port: the host is what an operator needs
        Some(cfg.peer.rsplit_once(':').map_or(cfg.peer.clone(), |(h, _)| h.to_string()))
    }

    async fn redundancy_switchover(&self, who: &str) -> Result<Value, String> {
        // the handle is cloned out of the lock: the call waits for the pair's answer
        let (commands, status) = {
            let g = lock(&self.pair);
            let h = g.as_ref().ok_or("this node has no pair (redundancy.enabled is false)")?;
            (h.commander(), h.status())
        };
        commands.switchover(who).await?;
        Ok(json!({"ok": true, "from": status.role, "epoch": status.epoch,
                  "note": "this node stops polling, then releases the lease; the peer takes over"}))
    }

    fn redundancy(&self) -> Value {
        let cfg = rlock(&self.loaded).poller.redundancy.clone();
        match lock(&self.pair).as_ref().map(|h| h.status()) {
            Some(st) => {
                json!({"enabled": true, "pair": cfg.pair, "priority": cfg.priority, "witness": cfg.witness.kind,
                    "heartbeat_ms": cfg.heartbeat_ms, "takeover_ms": cfg.takeover_ms, "status": st})
            }
            None => json!({"enabled": cfg.enabled, "role": "active"}),
        }
    }

    fn opcua_server(&self) -> Value {
        let cfg = rlock(&self.loaded).poller.opcua_server.clone();
        match lock(&self.opcua_status).clone() {
            Some(s) => s.snapshot(),
            // disabled, or the status of a server that was never started: the configured limits, nothing running
            None => {
                let mut d = opencap_north_opcua::status::describe(&cfg);
                d["running"] = json!(false);
                d["last_error"] = Value::Null;
                d
            }
        }
    }

    fn north_server_status(&self, name: &str) -> Option<Value> {
        // a server this node has not started (it is disabled, or the node is a standby): the settings and zeros
        let cfg = rlock(&self.loaded).poller.clone();
        Some(match name {
            "modbus" => lock(&self.modbus_status)
                .clone()
                .unwrap_or_else(|| opencap_north_modbus::ModbusStatus::new(&cfg.modbus_server))
                .snapshot(),
            "iec104" => lock(&self.iec104_status)
                .clone()
                .unwrap_or_else(|| opencap_north_iec104::Iec104Status::new(&cfg.iec104_server))
                .snapshot(),
            "dnp3" => lock(&self.dnp3_status)
                .clone()
                .unwrap_or_else(|| opencap_north_dnp3::Dnp3Status::new(&cfg.dnp3_server))
                .snapshot(),
            _ => return None,
        })
    }

    fn north_servers(&self) -> Value {
        let cfg = rlock(&self.loaded).poller.clone();
        let opcua = self.opcua_server();
        let modbus = lock(&self.modbus_status)
            .clone()
            .unwrap_or_else(|| opencap_north_modbus::ModbusStatus::new(&cfg.modbus_server));
        let iec104 = lock(&self.iec104_status)
            .clone()
            .unwrap_or_else(|| opencap_north_iec104::Iec104Status::new(&cfg.iec104_server));
        let dnp3 =
            lock(&self.dnp3_status).clone().unwrap_or_else(|| opencap_north_dnp3::Dnp3Status::new(&cfg.dnp3_server));
        json!({"items": [
            {"name": "opcua", "enabled": opcua["enabled"], "running": opcua["running"], "port": endpoint_port(&cfg.opcua_server.endpoint),
             "connections": opcua["sessions"]["current"].as_u64().unwrap_or(0), "last_error": opcua["last_error"]},
            modbus.core().summary(), iec104.core().summary(), dnp3.core().summary(),
        ]})
    }

    fn opcua_certificates(&self) -> Result<Value, String> {
        let cfg = rlock(&self.loaded).poller.opcua_server.clone();
        if !cfg.security_policies.iter().any(|p| p != "None") {
            return Err(
                "the OPC UA server offers no secure policy, so it has no certificates (security_policies)".into()
            );
        }
        Ok(opencap_north_opcua::trust::list(&opencap_north_opcua::trust::pki_root(&cfg)))
    }

    fn opcua_certificate_action(
        &self,
        thumbprint: &str,
        action: opencap_api::CertAction,
    ) -> Result<Value, opencap_api::CertFailure> {
        use opencap_api::{CertAction, CertFailure};
        use opencap_north_opcua::trust::{self, TrustError};
        let cfg = rlock(&self.loaded).poller.opcua_server.clone();
        if cfg.trusted_certs_dir.as_deref().is_some_and(|d| !d.is_empty()) && action != CertAction::Delete {
            return Err(CertFailure::Conflict(
                "the trust list is the folder trusted_certs_dir: put the certificate in it or remove it there".into(),
            ));
        }
        let pki = trust::pki_root(&cfg);
        let done = match action {
            CertAction::Trust => trust::trust(&pki, thumbprint),
            CertAction::Reject => trust::reject(&pki, thumbprint),
            CertAction::Delete => trust::remove(&pki, thumbprint).map(|()| serde_json::Value::Null),
        };
        done.map_err(|e| match e {
            TrustError::NotFound => CertFailure::NotFound,
            TrustError::BadThumbprint => CertFailure::BadThumbprint,
            TrustError::Io(m) => CertFailure::Failed(m),
        })
    }

    fn alarms(&self) -> Result<Arc<Alarms>, String> {
        self.alarms.get().cloned().unwrap_or_else(|| Err("the engine has not started its alarms yet".into()))
    }

    fn health(&self) -> Value {
        let mut states: IndexMap<String, u64> =
            [("ok".to_string(), 0), ("offline".to_string(), 0), ("demoted".to_string(), 0)].into();
        if let Some(channels) = self.channels_summary().as_array() {
            for ch in channels {
                for d in ch["devices"].as_array().into_iter().flatten() {
                    let state = d["state"].as_str().unwrap_or("offline").to_string();
                    *states.entry(state).or_insert(0) += 1;
                }
            }
        }
        let link = self.link();
        let north_failed = lock(&self.north_failed).clone();
        let pair = lock(&self.pair).as_ref().map(|h| h.status());
        // an outbox that is not fine does not stop the node; it says so (`degraded`, `saf_problem`)
        let statuses = self.outbox_statuses();
        let problems: Vec<&str> =
            statuses.iter().filter(|(_, st)| st.problem_name().is_some()).map(|(_, st)| st.agent.as_str()).collect();
        let problem = ["unavailable", "disk_low"]
            .into_iter()
            .find(|p| statuses.iter().any(|(_, st)| st.problem_name() == Some(*p)));
        json!({
            "status": if problems.is_empty() && north_failed.is_empty() && pair.as_ref().is_none_or(|p| p.peer_up) { "ok" } else { "degraded" },
            "role": pair.as_ref().map_or("active", |p| p.role.map_or("starting", |r| r.as_str())),
            "epoch": pair.as_ref().map(|p| p.epoch),
            "pair_ok": pair.as_ref().map(|p| p.peer_up),
            "north_failed": north_failed,
            "north_restarts": self.north_restarts.load(std::sync::atomic::Ordering::Relaxed),
            "version": FIRM_VERSION,
            "instance": rlock(&self.loaded).poller.instance,
            "mqtt_connected": link.as_ref().is_some_and(|l| l.connected()),
            "saf_queue": link.as_ref().map(|l| lock(l.saf()).count()).unwrap_or(0),
            "saf_ok": problems.is_empty(),
            "saf_problem": problem,
            "saf_problem_agents": problems,
            "channels": rlock(&self.state).workers.len(),
            "devices": states,
            "initial_scan_complete": self.ready_ms.get().is_some(),
            "initial_scan_ms": self.ready_ms.get(),
            "north_servers": self.north_servers_health(),
        })
    }

    fn readiness(&self) -> Value {
        // a standby has nothing to scan: it is ready to serve, and says which role it has
        if lock(&self.pair).is_some() && !self.active.load(std::sync::atomic::Ordering::SeqCst) {
            return json!({"ready": true, "waiting": [], "role": "standby"});
        }
        self.check_ready();
        let ready = self.ready_ms.get().is_some();
        let waiting = if ready { Vec::new() } else { self.waiting_devices() };
        if self.started_at.get().is_none() {
            return json!({"ready": false, "waiting": waiting, "reason": "starting"});
        }
        json!({"ready": ready, "waiting": waiting})
    }

    fn about(&self) -> Value {
        crate::support::about()
    }

    /// `{available, revision, disk_valid, error, channels: {added, removed, changed}, poller_changed,
    /// restart_needed, pending_reload}` as the Python engine's `PendingTracker` (cached per pair of
    /// revisions). A file whose bytes changed but whose content did not (a comment) is not pending; a
    /// config that does not load is, because a reload would fail and keep the running one.
    fn config_status(&self) -> Value {
        let disk = opencap_core::config::config_revision(&self.config_dir);
        let running = self.loaded_revision();
        let key = (disk.clone(), running.clone());
        if let Some((k, v)) = lock(&self.pending_cache).as_ref() {
            if *k == key {
                return v.clone();
            }
        }
        let mut out = json!({"available": true, "revision": disk, "disk_valid": true, "error": null,
            "channels": {"added": [], "removed": [], "changed": []}, "poller_changed": [], "restart_needed": [],
            "pending_reload": false});
        if disk != running {
            match load_config(&self.config_dir) {
                Err(e) => {
                    out["disk_valid"] = json!(false);
                    out["error"] = json!(e.to_string().lines().next().unwrap_or_default());
                    out["pending_reload"] = json!(true);
                }
                Ok(new) => {
                    let old = rlock(&self.loaded);
                    let names = |cs: &[Channel]| cs.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
                    let (old_names, new_names) = (names(&old.channels), names(&new.channels));
                    let added: Vec<_> = new_names.iter().filter(|n| !old_names.contains(n)).collect();
                    let removed: Vec<_> = old_names.iter().filter(|n| !new_names.contains(n)).collect();
                    let changed: Vec<_> = new
                        .channels
                        .iter()
                        .filter(|c| old.channels.iter().any(|o| o.name == c.name && o != *c))
                        .map(|c| c.name.clone())
                        .collect();
                    let (a, b) = (
                        serde_json::to_value(&old.poller).unwrap_or(Value::Null),
                        serde_json::to_value(&new.poller).unwrap_or(Value::Null),
                    );
                    let poller_changed: Vec<String> = a
                        .as_object()
                        .into_iter()
                        .flatten()
                        .filter(|(k, v)| b.get(k.as_str()) != Some(v))
                        .map(|(k, _)| k.clone())
                        .collect();
                    let restart: Vec<&String> = poller_changed
                        .iter()
                        .filter(|f| ["instance", "log_level", "mqtt", "saf", "api"].contains(&f.as_str()))
                        .collect();
                    out["pending_reload"] = json!(
                        !(added.is_empty() && removed.is_empty() && changed.is_empty() && poller_changed.is_empty())
                    );
                    out["channels"] = json!({"added": added, "removed": removed, "changed": changed});
                    out["restart_needed"] = json!(restart);
                    out["poller_changed"] = json!(poller_changed);
                }
            }
        }
        *lock(&self.pending_cache) = Some((key, out.clone()));
        out
    }

    fn drivers(&self) -> Vec<Value> {
        opencap_drivers::catalogue_entries()
    }

    fn check_device_tags(&self, device: &Value) -> Vec<(String, String)> {
        let Ok(device) = opencap_core::config::loader::from_json::<opencap_core::config::Device>(device.clone()) else {
            return Vec::new(); // the model check of the write reports what is wrong with the document
        };
        let plan = opencap_core::registry::plan_device(&device, &self.factory);
        plan.invalid().into_iter().collect()
    }

    fn check_device_config(&self, device: &Value) -> Option<String> {
        let device: opencap_core::config::Device = opencap_core::config::loader::from_json(device.clone()).ok()?;
        opencap_drivers::catalogue_entry(&device.driver)?; // a driver this build lacks is not judged
        (self.factory)(&device).err()
    }

    fn validate(&self, site: Option<&str>, verbose: bool) -> Option<Value> {
        Some(crate::check::check_report(&self.config_dir, site, verbose, &self.factory))
    }

    async fn test_device(&self, device: Value) -> Result<Value, String> {
        use opencap_core::config::Device;
        let device: Device = opencap_core::config::loader::from_json(device).map_err(|e| format!("device: {e}"))?;
        device.validate().map_err(|e| format!("device: {e}"))?;
        let started = std::time::Instant::now();
        let plan = opencap_core::registry::plan_device(&device, &self.factory);
        if let Some(e) = &plan.error {
            return Ok(
                json!({"ok": false, "stage": "plan", "error": e, "elapsed_ms": started.elapsed().as_millis() as u64}),
            );
        }
        let channel = Channel { name: device.channel.clone(), enabled: true, devices: vec![device.clone()] };
        let store = Arc::new(TagStore::new());
        let plans = [(device.id.clone(), Arc::new(plan))].into_iter().collect();
        let worker = ChannelWorker::new(&channel, &plans, store, self.factory.clone(), WorkerOptions::default());
        let limit = Duration::from_millis(
            u64::try_from(device.timeout_ms).unwrap_or(3000).saturating_mul(4).clamp(2000, 30_000),
        );
        let read = tokio::time::timeout(limit, worker.read_once(&device.id)).await;
        worker.stop().await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(match read {
            Err(_) => {
                json!({"ok": false, "stage": "read", "error": format!("no answer within {} ms", limit.as_millis()), "elapsed_ms": elapsed_ms})
            }
            Ok(Err(e)) => json!({"ok": false, "stage": "read", "error": e.to_string(), "elapsed_ms": elapsed_ms}),
            Ok(Ok(values)) => {
                let good = values.values().filter(|tv| tv.quality == opencap_core::value::Quality::Good).count();
                json!({"ok": good == values.len(), "stage": "read", "tags": values.len(), "good": good,
                       "values": Value::Object(values.iter().map(|(n, tv)| (n.to_string(), tv.to_api_json())).collect()),
                       "elapsed_ms": elapsed_ms})
            }
        })
    }

    async fn field_check(
        &self,
        device_id: &str,
        request: opencap_api::FieldCheckRequest,
    ) -> Result<Value, opencap_api::FieldCheckFailure> {
        use opencap_api::FieldCheckFailure;
        let known = load_config(&self.config_dir)
            .map(|c| c.devices().any(|d| d.id == device_id))
            .map_err(|e| FieldCheckFailure::Unsupported(format!("the configuration does not load: {e}")))?;
        if !known {
            return Err(FieldCheckFailure::UnknownDevice);
        }
        let opts = crate::fieldcheck::Options {
            config_dir: self.config_dir.clone(),
            device_id: device_id.to_string(),
            expect: None,
            expect_text: request.expect,
            cycles: request.cycles,
            interval_ms: None,
            redact: true,
            redact_names: request.redact_names,
        };
        let mut log: Vec<String> = Vec::new();
        let outcome = crate::fieldcheck::run(&opts, &self.factory, &mut |line| log.push(line))
            .await
            .map_err(|e| FieldCheckFailure::Invalid(format!("{e:#}")))?;
        let markdown = crate::fieldcheck::render_markdown(&outcome.report);
        Ok(json!({"failed": outcome.failed, "report": outcome.report, "markdown": markdown, "log": log}))
    }

    async fn browse_device(
        &self,
        target: BrowseTarget,
        request: opencap_core::driver::BrowseRequest,
    ) -> Result<opencap_core::driver::BrowseResult, BrowseFailure> {
        use opencap_core::config::Device;
        let fail = |e: BrowseError| match e {
            BrowseError::UnknownDevice(..) => BrowseFailure::UnknownDevice,
            BrowseError::Unsupported(why) => BrowseFailure::Unsupported(why),
            BrowseError::Failed(why) => BrowseFailure::Failed(why),
        };
        let (device, saved_id): (Device, Option<String>) = match target {
            BrowseTarget::Device(id) => {
                let planned = rlock(&self.state).registry.plans.get(&id).map(|p| Device::clone(&p.device));
                match planned {
                    Some(device) => (device, Some(id)),
                    None => {
                        // in the files but not polled (disabled, added since the last reload)
                        let loaded = load_config(&self.config_dir).map_err(|e| BrowseFailure::Failed(e.to_string()))?;
                        let found = loaded.devices().find(|d| d.id == id).cloned();
                        (found.ok_or(BrowseFailure::UnknownDevice)?, None)
                    }
                }
            }
            BrowseTarget::Unsaved(value) => {
                let device: Device = opencap_core::config::loader::from_json(value)
                    .map_err(|e| BrowseFailure::Invalid(format!("device: {e}")))?;
                device.validate().map_err(|e| BrowseFailure::Invalid(format!("device: {e}")))?;
                (device, None)
            }
        };
        // A protocol without a browse service says so before any connection is tried: a refused connection must not
        // hide the real reason.
        if opencap_drivers::catalogue_entry(&device.driver).is_some_and(|e| e["supports_browse"] == false) {
            if let Ok(mut driver) = (self.factory)(&device) {
                if let Err(opencap_core::driver::DriverError::NotImplemented(why)) = driver.browse(&request).await {
                    return Err(BrowseFailure::Unsupported(why));
                }
            }
        }
        if let Some(id) = saved_id {
            if let Some(worker) = self.worker_for(&id) {
                return worker.browse(&id, &request).await.map_err(fail);
            }
        }
        let plan = opencap_core::registry::plan_device(&device, &self.factory);
        if let Some(e) = &plan.error {
            return Err(BrowseFailure::Unsupported(e.clone()));
        }
        let channel = Channel { name: device.channel.clone(), enabled: true, devices: vec![device.clone()] };
        let store = Arc::new(TagStore::new());
        let plans = [(device.id.clone(), Arc::new(plan))].into_iter().collect();
        let worker = ChannelWorker::new(&channel, &plans, store, self.factory.clone(), WorkerOptions::default());
        let result = worker.browse(&device.id, &request).await;
        worker.stop().await;
        result.map_err(fail)
    }

    fn events(&self, query: &opencap_core::eventlog::EventQuery) -> Value {
        opencap_core::eventlog::global().query(query)
    }

    fn support(&self) -> Value {
        crate::support::support_info(Some(opencap_core::config::config_revision(&self.config_dir)))
    }

    fn channels_summary(&self) -> Value {
        let st = rlock(&self.state);
        let out: Vec<Value> = self
            .active_channels()
            .iter()
            .map(|ch| {
                let worker = st.workers.get(&ch.name);
                let devices: Vec<Value> = ch
                    .devices
                    .iter()
                    .map(|dev| {
                        let s = worker
                            .map(|w| Self::device_status_json(w, &dev.id))
                            .unwrap_or_else(|| json!({"state": "offline"}));
                        json!({"id": dev.id, "driver": dev.driver, "state": s["state"], "last_good": s.get("last_good"),
                               "errors": s.get("errors"), "cycle_ms": s.get("cycle_ms")})
                    })
                    .collect();
                json!({"name": ch.name, "devices": devices})
            })
            .collect();
        Value::Array(out)
    }

    fn stream_control(
        &self,
        id: &str,
        op: &opencap_api::StreamOp,
        audit: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, opencap_api::StreamFailure> {
        use opencap_api::{StreamFailure as Fail, StreamOp as Op};
        use std::sync::atomic::Ordering::Relaxed;
        let (delivery, sink, dead) = {
            let run = lock(&self.streams_status);
            if !run.declared.iter().any(|(s, _)| s == id) {
                return Err(Fail::NotFound);
            }
            (run.delivery.get(id).cloned(), run.sink.clone(), run.dead.clone())
        };
        if matches!(op, Op::ClearDead) {
            let Some(dead) = dead else {
                return Err(Fail::Unavailable("no stream runs on this node, so there are no dead letters".into()));
            };
            audit(&json!({"stream": id, "action": op.name(), "dead_letters": dead.count(id)})).map_err(Fail::Audit)?;
            return Ok(json!({"stream": id, "deleted": dead.clear(id)}));
        }
        let (Some(delivery), Some(sink)) = (delivery, sink) else {
            return Err(Fail::Unavailable(format!(
                "the stream {id:?} is not running (disabled, not built, or streams are off): fix that and reload"
            )));
        };
        match op {
            Op::Pause | Op::Resume => {
                let pause = matches!(op, Op::Pause);
                audit(&json!({"stream": id, "action": op.name()})).map_err(Fail::Audit)?;
                if pause {
                    lock(&self.paused_streams).insert(id.to_string());
                } else {
                    lock(&self.paused_streams).remove(id);
                }
                delivery.paused.store(pause, Relaxed);
                Ok(json!({"stream": id, "paused": pause}))
            }
            Op::ClearDead => unreachable!("handled above"),
            Op::TestPublish { topic, key, payload } => {
                audit(&json!({"stream": id, "action": op.name(), "topic": topic, "bytes": payload.len()}))
                    .map_err(Fail::Audit)?;
                sink.test_publish(id, topic, key.as_deref(), payload).map_err(Fail::Invalid)?;
                Ok(json!({"stream": id, "topic": topic, "bytes": payload.len(), "queued": true}))
            }
        }
    }

    fn stream_metrics(&self, id: &str) -> Option<Value> {
        if !lock(&self.streams_status).declared.iter().any(|(s, _)| s == id) {
            return None;
        }
        let mut states = Vec::new();
        Source::refresh_streams(self, &mut states);
        let st = states.into_iter().find(|s| s.id == id)?;
        let connection = lock(&self.streams_status).connection_of.get(id).cloned();
        Some(json!({
            "id": st.id, "state": st.state, "connection": connection,
            "frames": st.frames, "messages": st.messages, "published": st.published, "dropped": st.dropped,
            "rate_limited": st.rate_limited, "paused_dropped": st.paused_dropped, "skipped": st.skipped,
            "filtered": st.filtered, "script_errors": st.errors, "rejected": st.rejected,
            "lag_s": st.lag_s, "outbox_messages": st.outbox_messages, "outbox_bytes": st.outbox_bytes,
            "rate_per_s": st.rate_per_s, "last_error": st.last_error, "last_error_time": st.last_error_time,
        }))
    }

    fn stream_outbox(&self, id: &str, limit: usize) -> Option<Value> {
        let (connection, dead) = {
            let run = lock(&self.streams_status);
            if !run.declared.iter().any(|(s, _)| s == id) {
                return None;
            }
            (run.connection_of.get(id).cloned(), run.dead.clone())
        };
        let file = dead.as_ref().and_then(|d| d.path.clone());
        let outbox = connection.as_ref().and_then(|c| opencap_api::EngineView::outbox(self, &format!("streams-{c}")));
        let (count, items) = dead.map_or((0, Vec::new()), |d| (d.count(id), d.list(id, limit)));
        Some(json!({"stream": id, "connection": connection, "outbox": outbox,
                    "dead_letters": {"count": count, "items": items}, "dead_letters_file": file}))
    }

    fn stream_dead(&self, id: &str, limit: usize) -> Option<Value> {
        let dead = {
            let run = lock(&self.streams_status);
            if !run.declared.iter().any(|(s, _)| s == id) {
                return None;
            }
            run.dead.clone()
        };
        let (count, items) = dead.map_or((0, Vec::new()), |d| (d.count(id), d.list(id, limit)));
        Some(json!({"stream": id, "count": count, "items": items}))
    }

    fn streams_status(&self) -> Value {
        let run = lock(&self.streams_status);
        let selected: HashMap<&str, usize> = run.selected.iter().map(|(k, n)| (k.as_str(), *n)).collect();
        let stats: HashMap<&str, &Arc<opencap_streams::engine::StreamStats>> =
            run.stats.iter().map(|(k, v)| (k.as_str(), v)).collect();
        let problems: HashMap<&str, &str> = run.problems.iter().map(|(k, m)| (k.as_str(), m.as_str())).collect();
        let streams: Vec<Value> = run
            .declared
            .iter()
            .map(|(id, enabled)| {
                let paused =
                    run.delivery.get(id.as_str()).is_some_and(|d| d.paused.load(std::sync::atomic::Ordering::Relaxed));
                let state = match (enabled, problems.contains_key(id.as_str()), run.idle.is_some()) {
                    (false, _, _) => "disabled",
                    (_, true, _) => "error",
                    (_, _, true) => "idle",
                    _ if paused => "paused",
                    _ => "running",
                };
                let mut v = json!({"id": id, "state": state});
                if let Some(st) = stats.get(id.as_str()) {
                    v["frames"] = json!(st.get(&st.frames));
                    v["messages"] = json!(st.get(&st.messages));
                    v["skipped"] = json!(st.get(&st.skipped));
                    v["filtered"] = json!(st.get(&st.filtered));
                    v["errors"] = json!(st.get(&st.errors));
                    if let Some((at, why)) = st.last_error() {
                        v["last_error"] =
                            json!({"at": at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true), "message": why});
                    }
                }
                if let Some(n) = selected.get(id.as_str()) {
                    v["selected_tags"] = json!(n);
                }
                if let Some(d) = run.delivery.get(id.as_str()) {
                    v["queued"] = json!(d.queued.load(std::sync::atomic::Ordering::Relaxed));
                    v["rate_limited"] = json!(d.rate_limited.load(std::sync::atomic::Ordering::Relaxed));
                    v["refused"] = json!(d.refused.load(std::sync::atomic::Ordering::Relaxed));
                    v["paused_dropped"] = json!(d.paused_dropped.load(std::sync::atomic::Ordering::Relaxed));
                    v["rejected"] = json!(d.rejected.load(std::sync::atomic::Ordering::Relaxed));
                    v["ring_dropped"] = json!(d.ring_dropped.load(std::sync::atomic::Ordering::Relaxed));
                    if let Some(dead) = &run.dead {
                        v["dead_letters"] = json!(dead.count(id));
                    }
                    if let Some(e) = d.last_error() {
                        v["delivery_error"] = json!(e);
                    }
                }
                if let Some(c) = run.connection_of.get(id.as_str()) {
                    v["connection"] = json!(c);
                }
                if let Some(why) = problems.get(id.as_str()) {
                    v["reason"] = json!(why);
                }
                v
            })
            .collect();
        let connections: Vec<Value> = lock(&self.stream_links)
            .iter()
            .map(|(name, l)| {
                let delivered = match &l.kind {
                    LinkKind::Out(o) => Some(o.delivered()),
                    LinkKind::Mqtt(_) => None,
                };
                json!({"name": name, "type": l.type_name(), "agent": format!("streams-{name}"),
                       "connected": l.connected(), "last_error": l.last_error(), "delivered": delivered})
            })
            .collect();
        let (running, reason) = (run.idle.is_none(), run.idle.clone());
        drop(run);
        json!({"running": running, "reason": reason, "streams": streams, "connections": connections,
               "builtin": self.builtin_streams()})
    }

    fn logger_status(&self) -> Value {
        match &*lock(&self.logger_status) {
            Ok(s) => json!({"running": true, "destinations": s.destinations(), "groups": s.groups()}),
            Err(why) => json!({"running": false, "reason": why, "destinations": [], "groups": []}),
        }
    }

    fn logger_backlog(&self, destination: &str, limit: usize) -> Option<Value> {
        match &*lock(&self.logger_status) {
            Ok(s) => s.backlog(destination, limit),
            Err(_) => None,
        }
    }

    fn derived_state(&self) -> Value {
        use std::sync::atomic::Ordering::Relaxed;
        let running = self.derived.task.try_lock().map_or(true, |g| g.is_some());
        let problems: Vec<Value> =
            lock(&self.derived.shared.problems).iter().map(|p| json!({"id": p.id, "message": p.message})).collect();
        let mut tags: Vec<Value> = lock(&self.derived.shared.stats)
            .iter()
            .map(|(id, s)| {
                let last = s.last_error().map(|(at, m)| json!({"at": opencap_core::value::iso_utc(at), "message": m}));
                json!({"id": id, "engine": s.engine(), "evaluations": s.evaluations.load(Relaxed),
                       "errors": s.errors.load(Relaxed), "last_error": last})
            })
            .collect();
        tags.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        json!({"running": running, "problems": problems, "tags": tags,
               "persistence": lock(&self.derived.shared.persistence).to_json()})
    }

    fn derived_reset_total(
        &self,
        id: &str,
        value: f64,
        audit: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, opencap_api::DerivedFailure> {
        use opencap_api::DerivedFailure as Fail;
        use opencap_core::config::derived::DerivedKind;
        use opencap_streams::derived::state;
        // the running configuration decides what exists (a tag created on disk and not reloaded yet is not here)
        let spec = rlock(&self.loaded).derived.iter().find(|s| s.id == id).cloned().ok_or(Fail::NotFound)?;
        if spec.kind != DerivedKind::Totalizer {
            return Err(Fail::NotATotalizer(format!(
                "the derived tag {id:?} is not a totalizer, so it has no total to reset"
            )));
        }
        if !value.is_finite() {
            return Err(Fail::Invalid("must be a finite number".into()));
        }
        let totals = &self.derived.state.totals;
        let previous = state::current_total(totals, &spec);
        // the record is written first: if it cannot be, nothing is changed
        audit(&json!({"derived": id, "action": "reset_total", "previous": previous, "value": value, "persists": spec.persists()}))
            .map_err(Fail::Audit)?;
        let done = state::reset_total(totals, &spec, value).map_err(Fail::Invalid)?;
        // the tag shows the new total now, not at its next evaluation
        self.derived.shared.poke.tag(id);
        // and the state file has it before the answer: a crash a moment later must not bring the old total back
        let saved = if spec.persists() {
            let persister = lock(&self.derived.persister).clone();
            match persister {
                Some(p) => match p.save(chrono::Utc::now()) {
                    Ok(_) => true,
                    Err(e) => return Err(Fail::Persist(format!("{}: {e}", p.path().display()))),
                },
                None => false,
            }
        } else {
            false
        };
        info!(derived = %id, previous = done.previous, value = done.total, saved, "derived.total_reset");
        Ok(
            json!({"id": id, "previous": done.previous, "value": done.total, "persists": spec.persists(), "saved": saved}),
        )
    }

    fn device_detail(&self, device_id: &str) -> Option<Value> {
        if self.is_derived_device(device_id) {
            let dev = self.derived_devices().into_iter().find(|d| d.id == device_id)?;
            return Some(json!({
                "id": dev.id, "channel": dev.channel, "driver": dev.driver, "host": "", "port": 0,
                "enabled": true, "tags": dev.tags.len(), "blocks": 0, "bad_config": [], "plan_error": null,
                "topic": dev.publish.topic, "sub_device_id": dev.publish.sub_device_id,
                "state": "ok", "last_good": null, "errors": 0, "connected": true,
            }));
        }
        let worker = self.worker_for(device_id)?;
        let dp = rlock(&self.state).registry.plans.get(device_id)?.clone();
        let dev = &dp.device;
        let mut out = json!({
            "id": dev.id, "channel": dev.channel, "driver": dev.driver, "host": dev.host, "port": dev.port,
            "enabled": dev.enabled, "tags": dev.tags.len(), "blocks": dp.blocks(),
            "bad_config": dp.invalid().keys().cloned().collect::<Vec<_>>(), "plan_error": dp.error,
            "topic": dev.publish.topic, "sub_device_id": dev.publish.sub_device_id,
        });
        if let (Value::Object(o), Value::Object(s)) = (&mut out, Self::device_status_json(&worker, device_id)) {
            o.extend(s);
        }
        Some(out)
    }

    fn device_values(&self, device_id: &str) -> Option<Value> {
        if !self.is_derived_device(device_id) {
            self.worker_for(device_id)?;
        }
        let snap = self.store.snapshot(device_id);
        Some(Value::Object(snap.iter().map(|(n, tv)| (n.to_string(), tv.to_api_json())).collect()))
    }

    fn device_system_values(&self, device_id: &str) -> Option<Value> {
        let (channel, device) = device_id.split_once('/')?;
        Some(Value::Object(self.systags.device_values(channel, device)))
    }

    fn device_dtypes(&self, device_id: &str, include_system: bool) -> Option<serde_json::Map<String, Value>> {
        if self.is_derived_device(device_id) {
            let dev = self.derived_devices().into_iter().find(|d| d.id == device_id)?;
            return Some(
                dev.tags.iter().filter_map(|t| Some((t.name.clone(), serde_json::to_value(t.dtype).ok()?))).collect(),
            );
        }
        let dp = rlock(&self.state).registry.plans.get(device_id)?.clone();
        let mut out: serde_json::Map<String, Value> =
            dp.device.tags.iter().filter_map(|t| Some((t.name.clone(), serde_json::to_value(t.dtype).ok()?))).collect();
        if include_system {
            let (channel, device) = device_id.split_once('/')?;
            out.extend(self.systags.device_dtypes(channel, device));
        }
        Some(out)
    }

    fn system_tags(&self, prefix: &str) -> Value {
        json!({"items": self.systags.items(prefix),
               "revision": opencap_core::config::config_revision(&self.config_dir)})
    }

    fn live_version(&self, device_id: &str) -> Option<u64> {
        if !self.is_derived_device(device_id) {
            self.worker_for(device_id)?;
        }
        Some(self.store.version(device_id))
    }

    fn device_plan(&self, device_id: &str) -> Option<Value> {
        self.worker_for(device_id)?;
        let dp = rlock(&self.state).registry.plans.get(device_id)?.clone();
        let rtt = rlock(&self.loaded).poller.check.est_rtt_ms;
        Some(opencap_core::registry::device_plan_json(&dp, rtt))
    }

    fn device_dynamic_tags(&self, device_id: &str) -> Option<Value> {
        self.worker_for(device_id)?;
        let (cfg, tags) = self.dynamic.list(device_id)?;
        let slot = opencap_core::dynamic::slot_name(device_id);
        let items: Vec<Value> = tags
            .into_iter()
            .map(|t| {
                let tv = self.store.get(&slot, &t.key);
                json!({
                    "key": t.key,
                    "address": t.address,
                    "dtype": t.dtype.as_str(),
                    "dims": t.dims,
                    "created": opencap_core::value::iso_utc(t.created),
                    "last_used": opencap_core::value::iso_utc(t.last_used),
                    "items": t.items,
                    "value": tv.as_ref().and_then(|v| v.value.as_ref()).map_or(Value::Null, |v| v.to_json()),
                    "quality": tv.as_ref().map_or("stale", |v| v.quality.as_str()),
                })
            })
            .collect();
        Some(
            json!({"enabled": cfg.enabled, "max": cfg.max, "idle_s": cfg.idle_s, "count": items.len(), "items": items}),
        )
    }

    async fn device_identity(&self, device_id: &str) -> Result<Value, ReadOnceError> {
        let worker = self.worker_for(device_id).ok_or(ReadOnceError::UnknownDevice)?;
        match worker.identity(device_id).await {
            Ok(Some(identity)) => Ok(json!({"connected": true, "identity": identity})),
            Ok(None) => Ok(json!({"connected": false, "identity": {}})),
            Err(opencap_core::worker::ReadOnceError::UnknownDevice(..)) => Err(ReadOnceError::UnknownDevice),
            Err(other) => Err(ReadOnceError::Failed(other.to_string())),
        }
    }

    async fn read_once(&self, device_id: &str) -> Result<Value, ReadOnceError> {
        let worker = self.worker_for(device_id).ok_or(ReadOnceError::UnknownDevice)?;
        let snap = worker.read_once(device_id).await.map_err(|e| match e {
            opencap_core::worker::ReadOnceError::UnknownDevice(..) => ReadOnceError::UnknownDevice,
            other => ReadOnceError::Failed(other.to_string()),
        })?;
        Ok(Value::Object(snap.iter().map(|(n, tv)| (n.to_string(), tv.to_api_json())).collect()))
    }

    async fn reload(&self) -> Result<Value, String> {
        Poller::reload(self).await
    }

    async fn reload_by(&self, who: &str, via: &str) -> Result<Value, String> {
        Poller::reload_as(self, Some((who, via))).await
    }

    fn metrics(&self) -> String {
        self.refresh_outbox_metrics();
        self.refresh_stream_metrics();
        opencap_core::metrics::render()
    }

    fn outboxes(&self) -> Value {
        let items: Vec<Value> = self.outbox_statuses().iter().map(|(kind, st)| outbox_json(kind, st)).collect();
        json!({"items": items})
    }

    fn outbox(&self, agent: &str) -> Option<Value> {
        self.outboxes().into_iter().find(|(a, ..)| a == agent).map(|(_, kind, o)| outbox_json(kind, &lock(&o).status()))
    }

    fn outbox_control(
        &self,
        agent: &str,
        op: &opencap_api::OutboxOp,
        audit: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, opencap_api::OutboxFailure> {
        use opencap_api::{OutboxFailure as Fail, OutboxOp as Op};
        let Some((_, kind, outbox)) = self.outboxes().into_iter().find(|(a, ..)| a == agent) else {
            return Err(Fail::NotFound);
        };
        let mut ob = lock(&outbox);
        let now = ob.status();
        let what = |extra: Value| {
            let mut v = json!({"agent": agent, "kind": kind, "action": op.name(), "messages": now.messages,
                               "bytes": now.bytes, "paused": now.paused});
            if let (Value::Object(m), Value::Object(e)) = (&mut v, extra) {
                m.extend(e);
            }
            v
        };
        match op {
            Op::Pause => {
                audit(&what(json!({}))).map_err(Fail::Audit)?;
                ob.pause();
            }
            Op::Resume => {
                audit(&what(json!({}))).map_err(Fail::Audit)?;
                ob.resume();
            }
            Op::Purge { expect } => {
                let expected = i64::try_from(*expect).unwrap_or(i64::MAX);
                ob.purge(Some(expected), &mut |n| audit(&what(json!({"purged": n})))).map_err(|e| match e {
                    PurgeError::Changed { current } => Fail::Changed { current: current.max(0) as u64 },
                    PurgeError::Unavailable(why) => Fail::Unavailable(why),
                    PurgeError::Refused(why) => Fail::Audit(why),
                    PurgeError::Failed(why) => Fail::Failed(why),
                })?;
            }
        }
        Ok(outbox_json(kind, &ob.status()))
    }
}

/// `SafStatus::to_json` and the agent's kind.
fn outbox_json(kind: &str, st: &SafStatus) -> Value {
    let mut v = st.to_json();
    v["kind"] = json!(kind);
    v
}

impl Poller {
    /// The outputs that exist without a stream definition (RFC 0006 section 8), as read-only entries beside the user's streams:
    /// `_default`, the MQTT agent with its SubDevice JSON and IoT Gateway JSON formats, and `_sparkplug` when it is enabled.
    /// Their bytes are the old agents' own, so they are reported, never run through the generic engine.
    fn builtin_streams(&self) -> Vec<Value> {
        use opencap_core::config::PublishFormat;
        let l = rlock(&self.loaded);
        let (mut subdevice, mut iotgw) = (0usize, 0usize);
        for ch in self.selected(&l.channels) {
            for d in ch.devices.iter().filter(|d| d.enabled) {
                match d.publish.format {
                    PublishFormat::SubdeviceJson => subdevice += 1,
                    PublishFormat::IotgwJson => iotgw += 1,
                }
            }
        }
        let sparkplug = l.poller.sparkplug.enabled;
        drop(l);
        let statuses = self.outbox_statuses();
        let queued = |agent: &str| statuses.iter().find(|(_, st)| st.agent == agent).map(|(_, st)| st.messages);
        let mut out = Vec::new();
        let (connected, published) = match self.link() {
            Some(link) => (link.connected(), opencap_core::metrics::METRICS.mqtt_published.get()),
            None => (false, 0),
        };
        out.push(json!({
            "id": "_default", "preset": if iotgw > 0 && subdevice == 0 { "iotgw_json" } else { "subdevice_json" },
            "presets": {"subdevice_json": subdevice, "iotgw_json": iotgw}, "sink": "mqtt", "connection": "mqtt",
            "state": if connected { "running" } else { "waiting" }, "messages": published, "queued": queued(MQTT_AGENT),
        }));
        if sparkplug {
            let connected = opencap_north_sparkplug::node::connected();
            out.push(json!({
                "id": "_sparkplug", "preset": "sparkplug_b", "sink": "mqtt", "connection": "mqtt",
                "state": if connected { "running" } else { "waiting" },
                "messages": opencap_north_sparkplug::node::published(), "queued": queued("sparkplug"),
            }));
        }
        out
    }
}

// --- system tags (#56) --------------------------------------------------------------------------

impl Source for Poller {
    fn static_state(&self) -> SysState {
        let l = rlock(&self.loaded);
        let cfg = &l.poller;
        let mut north = vec![json!({"name": "mqtt", "kind": "mqtt", "enabled": true})];
        // every durable agent has a folder (SAF-15); its outbox is filled in by `refresh_node`
        if cfg.sparkplug.enabled {
            north.push(json!({"name": "sparkplug", "kind": "sparkplug", "enabled": true}));
        }
        for name in cfg.logger.destinations.keys() {
            north.push(json!({"name": format!("logger-{name}"), "kind": "logger", "enabled": true}));
        }
        for name in lock(&self.stream_links).keys() {
            north.push(json!({"name": format!("streams-{name}"), "kind": "streams", "enabled": true}));
        }
        if cfg.opcua_server.enabled {
            // the live server's state (a server that has not been started yet is not running, with no error)
            let live = lock(&self.opcua_status).clone();
            north.push(json!({"name": "opcua_server", "kind": "opcua_server", "enabled": true,
                              "running": live.as_ref().is_some_and(|s| s.running()),
                              "clients": live.as_ref().map_or(0, |s| s.sessions()),
                              "last_error": live.as_ref().and_then(|s| s.last_error())}));
        }
        let channels: Vec<Value> = l
            .channels
            .iter()
            .filter(|c| self.only.as_ref().is_none_or(|o| o.contains(&c.name)))
            .map(|ch| {
                let devices: Vec<Value> = ch
                    .devices
                    .iter()
                    .map(|d| {
                        json!({"name": d.name, "enabled": d.enabled, "driver": d.driver, "host": d.host,
                               "port": d.port, "params": d.params, "scan_ms": d.scan_ms,
                               "timeout_ms": d.timeout_ms, "retries": d.retries, "demote_after": d.demote_after,
                               "demote_for_ms": d.demote_for_ms,
                               "tags_enabled": d.tags.iter().filter(|t| t.enabled).count()})
                    })
                    .collect();
                json!({"name": ch.name, "enabled": ch.enabled, "devices": devices})
            })
            .collect();
        let project = self.config_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        serde_json::from_value(json!({
            "now": opencap_core::value::iso_utc(chrono::Utc::now()),
            "node": {"product_version": env!("CARGO_PKG_VERSION"), "engine": "rust", "instance": cfg.instance,
                     "project_name": project, "project_revision": opencap_core::config::config_revision(&self.config_dir),
                     "start_time": opencap_core::value::iso_utc(self.started_utc), "timezone": cfg.payload.timezone},
            "north": north,
            "channels": channels,
        }))
        .expect("system-tag state")
    }

    fn refresh_device(&self, channel: &ChannelState, dev: &mut DeviceState) {
        let id = format!("{}/{}", channel.name, dev.name);
        dev.counters = opencap_core::metrics::device_counts(&id).snapshot();
        let polled = channel.enabled && dev.enabled;
        let status = polled.then(|| self.worker_for(&id).and_then(|w| w.device_status(&id))).flatten();
        dev.tags_scanned = status.as_ref().map_or(0, |s| s.scanned_tags);
        dev.status = Some(match status {
            Some(s) => DeviceStatusState {
                state: s.state.as_str().to_string(),
                consecutive_failures: s.consecutive_failures,
                error_since: s.error_since,
                last_good: s.last_good,
                errors: s.errors,
                last_error: s.last_error,
                cycle_ms: s.cycle_ms,
                connected: s.connected,
                last_connect_failed: s.last_connect_failed,
            },
            // an enabled device without a worker (yet): spec section 9, "no cycle counted yet"
            None => DeviceStatusState {
                state: "offline".into(),
                consecutive_failures: 0,
                error_since: None,
                last_good: None,
                errors: 0,
                last_error: None,
                cycle_ms: None,
                connected: false,
                last_connect_failed: false,
            },
        });
    }

    fn refresh_channel(&self, ch: &mut ChannelState) {
        let (n, max) = rlock(&self.state).workers.get(&ch.name).map_or((0, 0), |w| w.in_flight());
        ch.in_flight = n;
        ch.max_in_flight = max;
    }

    fn refresh_streams(&self, out: &mut Vec<opencap_core::system_tags::StreamState>) {
        use std::sync::atomic::Ordering::Relaxed;
        let statuses = self.outbox_statuses();
        let run = lock(&self.streams_status);
        let stats: HashMap<&str, &Arc<opencap_streams::engine::StreamStats>> =
            run.stats.iter().map(|(k, v)| (k.as_str(), v)).collect();
        let problems: HashMap<&str, &str> = run.problems.iter().map(|(k, m)| (k.as_str(), m.as_str())).collect();
        let links = lock(&self.stream_links);
        let mut rates = lock(&self.stream_rate);
        let now = std::time::Instant::now();
        out.clear();
        for (id, enabled) in &run.declared {
            let mut st = opencap_core::system_tags::StreamState { id: id.clone(), ..Default::default() };
            let d = run.delivery.get(id.as_str());
            let connection = run.connection_of.get(id.as_str());
            let connected = connection.and_then(|c| links.get(c)).is_some_and(|l| l.connected());
            if let Some(s) = stats.get(id.as_str()) {
                st.frames = s.get(&s.frames);
                st.messages = s.get(&s.messages);
                st.skipped = s.get(&s.skipped);
                st.filtered = s.get(&s.filtered);
                st.errors = s.get(&s.errors);
                if let Some((at, why)) = s.last_error() {
                    st.last_error = Some(why);
                    st.last_error_time = Some(opencap_core::value::iso_utc(at));
                }
            }
            if let Some(d) = d {
                st.published = d.queued.load(Relaxed);
                st.rate_limited = d.rate_limited.load(Relaxed);
                st.paused_dropped = d.paused_dropped.load(Relaxed);
                st.rejected = d.rejected.load(Relaxed);
                st.dropped = d.refused.load(Relaxed) + st.rate_limited + d.ring_dropped.load(Relaxed);
                if st.last_error.is_none() {
                    st.last_error = d.last_error();
                }
            }
            if let Some(why) = problems.get(id.as_str()) {
                st.last_error = Some((*why).to_string());
            }
            if let Some(ob) = connection.and_then(|c| statuses.iter().find(|(_, o)| o.agent == format!("streams-{c}")))
            {
                st.outbox_messages = ob.1.messages;
                st.outbox_bytes = ob.1.bytes;
                st.lag_s = ob.1.oldest_age_s.unwrap_or(0.0);
            }
            let paused = d.is_some_and(|d| d.paused.load(Relaxed));
            st.state = match () {
                _ if !*enabled => "disabled",
                _ if problems.contains_key(id.as_str()) => "faulted",
                _ if run.idle.is_some() => "idle",
                _ if paused => "paused",
                _ if !connected => "connecting",
                _ if st.outbox_messages > 0 => "backlog",
                _ => "ok",
            }
            .into();
            {
                let mut prev = lock(&self.stream_prev);
                // a pause hides the state, not the fault: a paused stream whose broker is away is still faulted
                let was_faulted = prev.get(id.as_str()).is_some_and(|p| p == "faulted" || p == "connecting");
                let is_faulted = *enabled
                    && run.idle.is_none()
                    && (problems.contains_key(id.as_str()) || (d.is_some() && !connected));
                let known = prev.contains_key(id.as_str());
                if is_faulted && !was_faulted {
                    let why = st
                        .last_error
                        .clone()
                        .or_else(|| connection.and_then(|c| links.get(c)).and_then(|l| l.last_error()));
                    warn!(stream = %id, state = %st.state, reason = why.as_deref().unwrap_or(""), "stream.faulted");
                } else if was_faulted && !is_faulted && known {
                    info!(stream = %id, state = %st.state, "stream.recovered");
                }
                prev.insert(id.clone(), if is_faulted { "faulted".into() } else { st.state.clone() });
            }
            let q = rates.entry(id.clone()).or_default();
            q.push_back((now, st.published));
            while q.front().is_some_and(|(t, _)| now.duration_since(*t) > std::time::Duration::from_secs(60)) {
                q.pop_front();
            }
            if let (Some((t0, n0)), Some((t1, n1))) = (q.front(), q.back()) {
                let dt = t1.duration_since(*t0).as_secs_f64();
                if dt >= 1.0 && n1 >= n0 {
                    st.rate_per_s = (*n1 - *n0) as f64 / dt;
                }
            }
            out.push(st);
        }
        rates.retain(|k, _| run.declared.iter().any(|(id, _)| id == k));
        lock(&self.stream_prev).retain(|k, _| run.declared.iter().any(|(id, _)| id == k));
    }

    fn refresh_node(&self, _node: &mut NodeState, north: &mut Vec<NorthState>) {
        let statuses: Vec<(&'static str, SafStatus)> = self.outbox_statuses();
        for agent in north.iter_mut() {
            match agent.kind.as_str() {
                "mqtt" => {
                    let Some(link) = self.link() else { continue };
                    agent.connected = link.connected();
                    agent.published = opencap_core::metrics::METRICS.mqtt_published.get();
                }
                "streams" => {
                    let name = agent.name.strip_prefix("streams-").unwrap_or_default();
                    agent.connected = lock(&self.stream_links).get(name).is_some_and(|l| l.connected());
                }
                "sparkplug" => {
                    agent.connected = opencap_north_sparkplug::node::connected();
                    agent.published = opencap_north_sparkplug::node::published();
                }
                _ => {}
            }
            if let Some((_, st)) = statuses.iter().find(|(_, st)| st.agent == agent.name) {
                agent.outbox = Some(outbox_state(st));
            }
        }
    }
}

/// What the system tags say about one outbox.
fn outbox_state(st: &SafStatus) -> Outbox {
    let oldest = st.oldest_age_s.map(|age| {
        let t = chrono::Utc::now() - chrono::Duration::milliseconds((age * 1000.0) as i64);
        opencap_core::value::iso_utc(t)
    });
    Outbox {
        messages: st.messages,
        bytes: st.bytes,
        oldest,
        max_bytes: st.max_bytes,
        full: st.full,
        disk_free_bytes: st.disk_usable_bytes(),
        disk_low: st.disk_low,
        available: st.available,
        dropped: st.dropped,
        forward_mode: None,
        capacity_bytes: Some(st.capacity_bytes),
        paused: st.paused,
        dropped_disk: st.dropped_disk,
        memory_messages: st.memory_messages,
    }
}

/// The poller is the write pipeline's host (RFC 0002): the running config, the store, the channel's wire.
#[cfg(feature = "writes")]
#[async_trait]
impl opencap_core::writes::WriteHost for Poller {
    fn is_active(&self) -> bool {
        self.active.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn device(&self, id: &str) -> Option<opencap_core::config::Device> {
        rlock(&self.state).registry.device(id).cloned()
    }

    fn tag_value(&self, device: &str, tag: &str) -> Option<opencap_core::value::TagValue> {
        self.store.get(device, tag)
    }

    fn config_revision(&self) -> String {
        self.loaded_revision()
    }

    async fn identity(&self, device: &str) -> Option<serde_json::Map<String, Value>> {
        let worker = self.worker_for(device)?;
        worker.identity(device).await.ok().flatten()
    }

    /// A tag the driver cannot write (a bit in a word, an array, no `Writer` at all): asked of a driver built from the
    /// device's config, which opens no connection.
    fn address_refusal(
        &self,
        device: &opencap_core::config::Device,
        tag: &opencap_core::config::Tag,
    ) -> Option<opencap_core::writes::Refusal> {
        use opencap_core::writes::{Code, Refusal};
        let mut driver = match (self.factory)(device) {
            Ok(d) => d,
            Err(e) => return Some(Refusal::new(Code::NoWriter, format!("the device's driver cannot be built: {e}"))),
        };
        let Some(writer) = driver.as_writer() else {
            return Some(Refusal::new(Code::NoWriter, format!("the {} driver has no write capability", device.driver)));
        };
        writer.refusal(tag).map(|why| Refusal::new(Code::BitInWord, why))
    }

    async fn send(&self, device: &str, frame: &opencap_core::writes::WriteFrame) -> opencap_core::writes::WriteOutcome {
        match self.worker_for(device) {
            Some(w) => w.write(device, frame).await,
            None => opencap_core::writes::WriteOutcome::NotSent { reason: format!("device {device} is not polled") },
        }
    }

    async fn read_back(&self, device: &str, tag: &str) -> Option<opencap_core::value::TagValue> {
        let worker = self.worker_for(device)?;
        worker.read_once(device).await.ok()?;
        self.store.get(device, tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencap_core::value::Value as V;

    #[test]
    fn the_port_of_an_opc_tcp_endpoint_is_read_for_the_north_server_list() {
        assert_eq!(endpoint_port("opc.tcp://0.0.0.0:4840/opencap"), Some(4840));
        assert_eq!(endpoint_port("opc.tcp://plant.example:48010"), Some(48010));
        assert_eq!(endpoint_port("opc.tcp://[::1]:4841/x"), Some(4841));
        assert_eq!(endpoint_port("opc.tcp://host/path"), None);
    }

    #[test]
    fn a_failing_agent_is_restarted_after_pauses_that_double_to_a_minute_and_start_over_once_it_has_recovered() {
        let t0 = std::time::Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut b = RestartBackoff::default();
        assert!(b.due("opcua", at(0)), "the first failure is restarted at once");
        assert_eq!(b.record("opcua", at(0)), 1);
        assert!(!b.due("opcua", at(4)) && b.due("opcua", at(5)));
        assert_eq!(b.record("opcua", at(5)), 2);
        assert!(!b.due("opcua", at(14)) && b.due("opcua", at(15)), "10 s after the second");
        b.record("opcua", at(15));
        b.record("opcua", at(55));
        b.record("opcua", at(115));
        assert_eq!(b.record("opcua", at(175)), 6);
        assert!(!b.due("opcua", at(234)) && b.due("opcua", at(235)), "never longer than a minute");
        // another agent is not held back by it
        assert!(b.due("logger", at(176)));
        // running for a minute after its last restart, it is forgotten: the next failure restarts at once
        b.forget_healthy(&[], at(200));
        assert!(!b.due("opcua", at(200)), "not yet recovered");
        b.forget_healthy(&[], at(236));
        assert!(b.due("opcua", at(236)) && b.state.is_empty());
        // one that is still failing is kept
        b.record("alarms", at(300));
        b.forget_healthy(&["alarms"], at(900));
        assert_eq!(b.record("alarms", at(900)), 2);
    }

    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A Modbus TCP server that answers every read with zeros until `stop` is set; then it
    /// refuses new connections and closes the open ones (a killed PLC).
    async fn fake_modbus(port: u16, stop: Arc<AtomicBool>) -> JoinHandle<()> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
        tokio::spawn(async move {
            while !stop.load(Ordering::SeqCst) {
                let Ok(Ok((mut sock, _))) = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await
                else {
                    continue;
                };
                let stop = stop.clone();
                tokio::spawn(async move {
                    let mut head = [0u8; 12];
                    while !stop.load(Ordering::SeqCst) && sock.read_exact(&mut head).await.is_ok() {
                        let qty = usize::from(u16::from_be_bytes([head[10], head[11]]));
                        let mut reply = Vec::new();
                        reply.extend_from_slice(&head[..4]);
                        reply.extend_from_slice(&((3 + qty * 2) as u16).to_be_bytes());
                        reply.extend_from_slice(&[head[6], head[7], (qty * 2) as u8]);
                        reply.extend(std::iter::repeat_n(0u8, qty * 2));
                        if sock.write_all(&reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        })
    }

    async fn until(what: &str, mut pred: impl FnMut() -> bool) {
        for _ in 0..400 {
            if pred() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for {what}");
    }

    /// Spec section 13.2 test 2: kill one device, bring it back; the tags follow, and equal the
    /// status and the counters (section 11). Timeouts are bounds, never assertions of speed.
    #[tokio::test(flavor = "multi_thread")]
    async fn system_tags_follow_a_killed_device() {
        let dir = std::env::temp_dir().join(format!("opencap-systags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("config")).unwrap();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let device = json!({"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "modbus_tcp",
            "host": "127.0.0.1", "port": port, "scan_ms": 100, "timeout_ms": 300, "retries": 0,
            "demote_after": 2, "demote_for_ms": 400,
            "publish": {"sub_device_id": "OL_1", "env": "test"},
            "tags": [{"name": "T1", "address": "400001", "dtype": "int16"}]});
        let cfg = dir.join("config");
        std::fs::write(
            cfg.join("project.json"),
            json!({"version": 2, "channels": [{"name": "Plant A", "devices": [device]}]}).to_string(),
        )
        .unwrap();
        std::fs::write(
            cfg.join("node.yaml"),
            format!(
                "instance: t\nlog_level: WARNING\nmqtt: {{host: 127.0.0.1, port: 1}}\nsaf: {{path: \"{}\"}}\n",
                dir.join("saf.sqlite").display().to_string().replace('\\', "/")
            ),
        )
        .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let server = fake_modbus(port, stop.clone()).await;
        let loaded = load_config(&cfg).expect("config");
        let poller = Poller::new(cfg.clone(), loaded, None, opencap_drivers::default_factory());
        poller.start().await.expect("start");

        let tag = |folder: &str, name: &str| poller.store.get(folder, name).and_then(|t| t.value);
        let sys = "Plant A.PLC1._System";
        until("the device to be ok", || tag(sys, "_State") == Some(V::Str("ok".into()))).await;
        assert_eq!(tag(sys, "_Error"), Some(V::Bool(false)));
        assert_eq!(tag(sys, "_Driver"), Some(V::Str("modbus_tcp".into())));
        assert_eq!(tag("_System", "_Engine"), Some(V::Str("rust".into())));
        assert_eq!(tag("Plant A._System", "_DeviceCount"), Some(V::Int(1)));

        // kill the PLC
        stop.store(true, Ordering::SeqCst);
        server.await.unwrap();
        until("_Error", || tag(sys, "_Error") == Some(V::Bool(true))).await;
        until("auto-demotion", || tag(sys, "_AutoDemoted") == Some(V::Bool(true))).await;
        until("_DevicesDemoted", || tag("_System", "_DevicesDemoted") == Some(V::Int(1))).await;
        assert_eq!(tag(sys, "_NoError"), Some(V::Bool(false)));
        assert_eq!(tag(sys, "_State"), Some(V::Str("demoted".into())));
        assert_eq!(tag("_System", "_DevicesOk"), Some(V::Int(0)));

        // the tags agree with the status API and the counters
        let status = poller.worker_for("Plant A/PLC1").unwrap().device_status("Plant A/PLC1").unwrap();
        assert!(status.consecutive_failures > 0);
        let counts = opencap_core::metrics::device_counts("Plant A/PLC1").snapshot();
        assert!(counts.timeout + counts.conn_error > 0);
        assert!(counts.failed_reads > 0);
        until("_Timeouts and _ConnErrors to match the counters", || {
            let c = opencap_core::metrics::device_counts("Plant A/PLC1").snapshot();
            tag("Plant A.PLC1._Statistics", "_Timeouts") == Some(V::from_u64(c.timeout))
                && tag("Plant A.PLC1._Statistics", "_ConnErrors") == Some(V::from_u64(c.conn_error))
                && tag("Plant A.PLC1._Statistics", "_FailedReads") == Some(V::from_u64(c.failed_reads))
        })
        .await;

        // bring it back: the probe succeeds and the failure clears
        stop.store(false, Ordering::SeqCst);
        let server = fake_modbus(port, stop.clone()).await;
        until("recovery", || {
            tag(sys, "_Error") == Some(V::Bool(false)) && tag(sys, "_State") == Some(V::Str("ok".into()))
        })
        .await;
        until("_DevicesOk", || tag("_System", "_DevicesOk") == Some(V::Int(1))).await;
        assert_eq!(tag(sys, "_SecondsInError"), Some(V::Int(0)));

        // system tags are read-only by construction and listed by the API view
        let items = EngineView::system_tags(&*poller, "Plant A.PLC1._System._Err");
        assert!(items["items"].as_array().unwrap().iter().any(|i| i["path"] == "Plant A.PLC1._System._Error"));
        assert_eq!(items["items"][0]["quality"], "good");
        let vals = EngineView::device_system_values(&*poller, "Plant A/PLC1").unwrap();
        assert!(vals.get("_System._Error").is_some() && vals.get("_Statistics._SuccessfulReads").is_some());

        poller.stop().await;
        stop.store(true, Ordering::SeqCst);
        let _ = server.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Dynamic tags (TAG-13, D-650) without OPC UA: the registry asks, the device's channel reads, the API lists them and `/values`
    /// does not, a device without the feature has none, and a reload that switches the feature off drops the tags and their slot.
    #[tokio::test(flavor = "multi_thread")]
    async fn dynamic_tags_are_read_by_the_channel_without_an_opc_ua_client() {
        use opencap_core::dynamic::{slot_name, Refusal};
        let dir = std::env::temp_dir().join(format!("opencap-dyn-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = dir.join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let dev = |name: &str, dynamic: Value| {
            let mut d = json!({"id": format!("Sim/{name}"), "channel": "Sim", "name": name, "driver": "simulator",
                "host": "sim", "port": 0, "scan_ms": 100, "min_scan_ms": 100,
                "tags": [{"name": "N", "address": "CONST(1)", "dtype": "float32"}]});
            if !dynamic.is_null() {
                d["dynamic_tags"] = dynamic;
            }
            d
        };
        let write = |dynamic: Value| {
            let project = json!({"version": 2, "revision": 1, "channels": [{"name": "Sim", "devices": [dev("S1", dynamic), dev("S2", Value::Null)]}]});
            std::fs::write(cfg.join("project.json"), project.to_string()).unwrap();
        };
        write(json!({"enabled": true, "max": 2, "idle_s": 5}));
        std::fs::write(
            cfg.join("node.yaml"),
            format!(
                "instance: t\nlog_level: WARNING\nmqtt: {{host: 127.0.0.1, port: 1}}\nsaf: {{path: \"{}\"}}\n",
                dir.join("saf.sqlite").display().to_string().replace('\\', "/")
            ),
        )
        .unwrap();
        let loaded = load_config(&cfg).expect("config");
        let poller = Poller::new(cfg.clone(), loaded, None, opencap_drivers::default_factory());
        poller.start().await.expect("start");
        let reg = poller.dynamic_tags().clone();
        assert!(reg.is_enabled("Sim/S1") && !reg.is_enabled("Sim/S2"));

        let got = reg.acquire("Sim/S1", "CONST(42)", None).expect("the simulator's default type is float64");
        assert_eq!(got.key, "CONST(42)@float64");
        let slot = slot_name("Sim/S1");
        until("the channel to read the dynamic tag", || {
            poller.store.get(&slot, &got.key).and_then(|t| t.value) == Some(V::Float(42.0))
        })
        .await;
        // the API's list has it with its value; the device's own values do not
        let list = EngineView::device_dynamic_tags(&*poller, "Sim/S1").expect("the list");
        assert_eq!((list["count"].clone(), list["max"].clone()), (json!(1), json!(2)), "{list}");
        assert_eq!(
            (list["items"][0]["key"].clone(), list["items"][0]["value"].clone()),
            (json!("CONST(42)@float64"), json!(42.0))
        );
        assert_eq!(list["items"][0]["quality"], "good");
        let values = EngineView::device_values(&*poller, "Sim/S1").unwrap();
        assert_eq!(values.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["N"], "{values}");
        // a device without the feature has none, whatever is asked
        assert_eq!(reg.acquire("Sim/S2", "CONST(1)", None), Err(Refusal::Off));
        assert!(EngineView::device_dynamic_tags(&*poller, "Sim/S2").is_none());
        // the cap, and an address the driver refuses
        reg.acquire("Sim/S1", "CONST(2)", None).unwrap();
        assert_eq!(reg.acquire("Sim/S1", "CONST(3)", None), Err(Refusal::Cap { max: 2 }));
        assert!(matches!(reg.acquire("Sim/S1", "nonsense", None), Err(Refusal::Invalid(_)) | Err(Refusal::Cap { .. })));
        // release: the worker drops it from the slot
        assert!(reg.release("Sim/S1", &got.key));
        until("the slot to lose the tag", || poller.store.get(&slot, &got.key).is_none()).await;
        assert!(
            poller.store.get("Sim/S1", "N").is_some_and(|t| t.value.is_some()),
            "the configured tag is read all along"
        );
        // the feature switched off and reloaded: no tags, no slot
        write(Value::Null);
        poller.reload().await.expect("reload");
        assert!(!reg.is_enabled("Sim/S1"));
        until("the slot to go", || !poller.store.contains(&slot)).await;
        assert!(EngineView::device_dynamic_tags(&*poller, "Sim/S1").is_none());
        poller.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `POST /api/v1/devices/test`: a device that is not in the project is read once; a bad config is
    /// refused; an unreachable host is reported, not an error.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_device_reads_a_device_that_is_not_in_the_project() {
        let dir = std::env::temp_dir().join(format!("opencap-devtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = dir.join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("project.json"), json!({"version": 2, "channels": []}).to_string()).unwrap();
        std::fs::write(cfg.join("node.yaml"), "instance: t\nlog_level: WARNING\n").unwrap();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let stop = Arc::new(AtomicBool::new(false));
        let server = fake_modbus(port, stop.clone()).await;
        let loaded = load_config(&cfg).expect("config");
        let poller = Poller::new(cfg.clone(), loaded, None, opencap_drivers::default_factory());
        let device = |port: u16| {
            json!({"id": "X/Y", "channel": "X", "name": "Y", "driver": "modbus_tcp", "host": "127.0.0.1",
                "port": port, "timeout_ms": 300, "retries": 0,
                "tags": [{"name": "T1", "address": "400001", "dtype": "int16"}]})
        };
        let ok = poller.test_device(device(port)).await.expect("a valid device");
        assert_eq!(
            (ok["ok"].clone(), ok["tags"].clone(), ok["good"].clone()),
            (json!(true), json!(1), json!(1)),
            "{ok}"
        );
        assert_eq!(ok["values"]["T1"]["quality"], "good");
        stop.store(true, Ordering::SeqCst);
        let _ = server.await;
        let down = poller.test_device(device(port)).await.expect("an unreachable device is a report");
        assert_eq!(down["ok"], false, "{down}");
        assert!(poller.test_device(json!({"id": "X/Y"})).await.is_err(), "a config that does not parse is refused");
        assert_eq!(poller.channels_summary(), json!([]), "the project is untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `POST /api/v1/devices/{id}/field-check`: the report of the command line for a device of the project, the expected
    /// values passed as text, redacted, with a Markdown copy; an unknown device and a bad expected-values text are
    /// refused with their own failures.
    #[tokio::test(flavor = "multi_thread")]
    async fn field_check_runs_for_a_device_of_the_project() {
        use opencap_api::{FieldCheckFailure, FieldCheckRequest};
        let dir = std::env::temp_dir().join(format!("opencap-fieldcheck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = dir.join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let project = json!({"version": 2, "channels": [{"name": "X", "devices": [
            {"id": "X/Y", "channel": "X", "name": "Y", "driver": "modbus_tcp", "host": "127.0.0.1", "port": port,
             "timeout_ms": 300, "retries": 0, "tags": [{"name": "T1", "address": "400001", "dtype": "int16"}]}]}]});
        std::fs::write(cfg.join("project.json"), project.to_string()).unwrap();
        std::fs::write(cfg.join("node.yaml"), "instance: t\nlog_level: WARNING\n").unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let server = fake_modbus(port, stop.clone()).await;
        let loaded = load_config(&cfg).expect("config");
        let poller = Poller::new(cfg.clone(), loaded, None, opencap_drivers::default_factory());
        let request = |expect: Option<&str>| FieldCheckRequest {
            cycles: 3,
            expect: expect.map(str::to_string),
            redact_names: false,
        };

        let out = poller.field_check("X/Y", request(Some("tag,expected\nT1,0\n"))).await.expect("a report");
        assert_eq!(out["failed"], false, "{out}");
        assert_eq!(out["report"]["report"], "opencap-field-check");
        let steps: Vec<(&str, &str)> = out["report"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["step"].as_str().unwrap(), s["verdict"].as_str().unwrap()))
            .collect();
        assert!(steps.contains(&("read", "pass")) && steps.contains(&("expect", "pass")), "{steps:?}");
        assert!(out["markdown"].as_str().unwrap().contains("T1"), "{out}");
        assert!(out["log"].as_array().unwrap().len() >= 7, "one progress line per step");
        assert!(!out["markdown"].as_str().unwrap().contains("127.0.0.1"), "the host is redacted");

        let wrong = poller.field_check("X/Y", request(Some("T1,99"))).await.expect("a report");
        assert_eq!(wrong["failed"], true, "an expected value that does not match fails the check: {wrong}");

        assert!(matches!(poller.field_check("X/NOPE", request(None)).await, Err(FieldCheckFailure::UnknownDevice)));
        match poller.field_check("X/Y", request(Some("T1,1,2,3"))).await {
            Err(FieldCheckFailure::Invalid(why)) => assert!(why.contains("line 1"), "{why}"),
            other => panic!("a bad expected-values text is refused, got {other:?}"),
        }
        stop.store(true, Ordering::SeqCst);
        let _ = server.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `config_status` as the Python `PendingTracker`: a change of bytes without a change of content is
    /// not pending; a new channel is `added`; a file that does not load is pending and `disk_valid: false`.
    #[tokio::test(flavor = "multi_thread")]
    async fn config_status_tells_what_a_reload_would_change() {
        let dir = std::env::temp_dir().join(format!("opencap-pending-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dev = |ch: &str| {
            json!({"id": format!("{ch}/S"), "channel": ch, "name": "S", "driver": "simulator", "host": "192.0.2.1",
                "port": 502, "tags": [{"name": "T", "address": "1", "dtype": "int16"}]})
        };
        let write = |chs: &[&str]| {
            let channels: Vec<_> = chs.iter().map(|c| json!({"name": c, "devices": [dev(c)]})).collect();
            std::fs::write(dir.join("project.json"), json!({"version": 2, "channels": channels}).to_string()).unwrap();
        };
        std::fs::write(dir.join("node.yaml"), "instance: t\nlog_level: WARNING\n").unwrap();
        write(&["A"]);
        let loaded = load_config(&dir).expect("config");
        let poller = Poller::new(dir.clone(), loaded, None, opencap_drivers::default_factory());
        let s = poller.config_status();
        assert_eq!((s["pending_reload"].clone(), s["disk_valid"].clone()), (json!(false), json!(true)), "{s}");
        std::fs::write(dir.join("node.yaml"), "# a comment\ninstance: t\nlog_level: WARNING\n").unwrap();
        let s = poller.config_status();
        assert_eq!(s["pending_reload"], false, "a comment is not a change: {s}");
        write(&["A", "B"]);
        let s = poller.config_status();
        assert_eq!((s["pending_reload"].clone(), s["channels"]["added"].clone()), (json!(true), json!(["B"])), "{s}");
        std::fs::write(dir.join("node.yaml"), "instance: t\nlog_level: DEBUG\n").unwrap();
        let s = poller.config_status();
        assert_eq!(s["poller_changed"], json!(["log_level"]), "{s}");
        assert_eq!(s["restart_needed"], json!(["log_level"]));
        std::fs::write(dir.join("project.json"), "{not json").unwrap();
        let s = poller.config_status();
        assert_eq!((s["pending_reload"].clone(), s["disk_valid"].clone()), (json!(true), json!(false)), "{s}");
        assert!(s["error"].is_string());
        let _ = std::fs::remove_dir_all(&dir);
    }
    // --- the north agents and the device set (D-630) -------------------------------------------------------------

    fn free_port() -> u16 {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    }

    /// The one device of the rig's project, `description` and `params` being what a test edits.
    fn rig_project(description: &str, params: Value) -> Value {
        let tag = |name: &str, address: &str| json!({"name": name, "address": address, "dtype": "float32"});
        let mut first = tag("N", "SINE(60000, 20, 95)");
        first["description"] = json!(description);
        json!({"version": 2, "revision": 1, "name": "rig", "channels": [{"name": "Sim", "devices": [
            {"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator", "host": "sim", "port": 0,
             "scan_ms": 200, "min_scan_ms": 100, "params": params, "publish": {"sub_device_id": "S1"},
             "tags": [first, tag("L", "RAMP(30000, 0, 100)")]}]}]})
    }

    /// A poller over [`rig_project`] with the Sparkplug node, the OPC UA server, the Modbus TCP server, the IEC 104
    /// server and the DNP3 outstation all on (`servers`) or all off: the five agents that keep a fingerprint.
    struct AgentRig {
        dir: PathBuf,
        poller: Arc<Poller>,
    }

    impl AgentRig {
        async fn start(name: &str, servers: bool) -> Self {
            let dir = std::env::temp_dir().join(format!("opencap-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("config")).unwrap();
            let cfg = dir.join("config");
            std::fs::write(cfg.join("project.json"), rig_project("a", json!({"a": 1, "b": 2})).to_string()).unwrap();
            let text = |p: &std::path::Path| p.display().to_string().replace('\\', "/");
            let mut node = format!(
                "instance: t\nlog_level: WARNING\nmqtt: {{host: 127.0.0.1, port: 1}}\nsaf: {{path: \"{}\"}}\n",
                text(&dir.join("saf.sqlite"))
            );
            if servers {
                node += &format!(
                    "sparkplug: {{enabled: true}}\n\
                     opcua_server: {{enabled: true, endpoint: \"opc.tcp://127.0.0.1:{}/opencap\", anonymous: true, pki_dir: \"{}\"}}\n\
                     modbus_server: {{enabled: true, port: {}}}\n\
                     iec104_server: {{enabled: true, port: {}}}\n\
                     dnp3_server: {{enabled: true, port: {}}}\n",
                    free_port(),
                    text(&dir.join("pki")),
                    free_port(),
                    free_port(),
                    free_port()
                );
            }
            std::fs::write(cfg.join("node.yaml"), node).unwrap();
            let loaded = load_config(&cfg).expect("config");
            let poller = Poller::new(cfg, loaded, None, opencap_drivers::default_factory());
            poller.start().await.expect("start");
            Self { dir, poller }
        }

        /// Edit the project on disk and reload it: what the reload says it did with the channels.
        async fn edit(&self, description: &str, params: Value) -> Value {
            std::fs::write(self.dir.join("config/project.json"), rig_project(description, params).to_string()).unwrap();
            self.poller.reload().await.expect("reload")
        }

        /// Which task each agent runs on (`None`: no agent runs) and the device set its fingerprint holds.
        async fn agents(&self) -> Vec<AgentView> {
            let p = &self.poller;
            let mut out = Vec::new();
            for (name, agent) in [
                ("sparkplug", &p.sparkplug),
                ("opcua", &p.opcua),
                ("modbus", &p.modbus),
                ("iec104", &p.iec104),
                ("dnp3", &p.dnp3),
            ] {
                let g = agent.lock().await;
                out.push((name, g.1.as_ref().map(|h| h.task_id()), g.0.as_ref().map(|f| f.devices.clone())));
            }
            out
        }

        async fn finish(self) {
            self.poller.stop().await;
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// An agent's name, the task it runs on and the device set its fingerprint holds.
    type AgentView = (&'static str, Option<tokio::task::Id>, Option<Arc<Vec<Device>>>);

    fn tasks(agents: &[AgentView]) -> Vec<Option<tokio::task::Id>> {
        agents.iter().map(|a| a.1).collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reload_that_changes_nothing_restarts_no_north_agent_and_the_agents_share_one_device_set() {
        let rig = AgentRig::start("agents-same", true).await;
        let before = rig.agents().await;
        assert_eq!(before.len(), 5);
        for (name, task, _) in &before {
            assert!(task.is_some(), "the {name} agent is running");
        }
        // one allocation: the agents' fingerprints, and the set the poller hands to the next one
        let set = rig.poller.publish_devices();
        assert_eq!(set.len(), 1);
        for (name, _, held) in &before {
            assert!(Arc::ptr_eq(held.as_ref().unwrap(), &set), "the {name} agent holds the poller's device set");
        }
        // and the agents that keep the devices they were started with hold it too, instead of a copy (D-631): this
        // handle, the poller's cache, five fingerprints, the MQTT publisher and the OPC UA server
        assert!(Arc::strong_count(&set) >= 9, "{} holders of the device set", Arc::strong_count(&set));

        // the same files: nothing restarts, and the set is still the one allocation
        let said = rig.poller.reload().await.expect("reload");
        assert_eq!(
            (&said["unchanged"], &said["restarted"]),
            (&json!(["Sim"]), &json!([])),
            "the channel is kept: {said}"
        );
        let again = rig.agents().await;
        assert_eq!(tasks(&again), tasks(&before), "no agent was restarted by a reload that changed nothing");
        assert!(Arc::ptr_eq(&rig.poller.publish_devices(), &set));

        // the keys of a `params` map in another order are no change (the models compare maps, not their bytes)
        let said = rig.edit("a", json!({"b": 2, "a": 1})).await;
        let reordered = rig.agents().await;
        assert_eq!(tasks(&reordered), tasks(&before), "another key order is no change");
        // ... but the channel's worker sees the file's own text, as it always did, and is started again
        assert_eq!(said["restarted"], json!(["Sim"]), "{said}");
        assert!(Arc::ptr_eq(&rig.poller.publish_devices(), &set));
        rig.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_of_a_device_restarts_the_agents_that_serve_the_devices_as_it_always_did() {
        let rig = AgentRig::start("agents-edit", true).await;
        let before = rig.agents().await;
        let old_set = rig.poller.publish_devices();

        // a tag description is in the set the agents were started from: all five restart, on the new set
        let said = rig.edit("a changed description", json!({"a": 1, "b": 2})).await;
        assert_eq!(said["restarted"], json!(["Sim"]), "the changed channel is restarted: {said}");
        let after = rig.agents().await;
        let new_set = rig.poller.publish_devices();
        assert!(!Arc::ptr_eq(&new_set, &old_set) && *new_set != *old_set, "the set changed");
        for (b, a) in before.iter().zip(&after) {
            assert!(a.1.is_some() && a.1 != b.1, "the {} agent was restarted by the edit", a.0);
            assert!(Arc::ptr_eq(a.2.as_ref().unwrap(), &new_set), "and holds the new set");
        }

        // a value of `params` is a change as well
        let before = after;
        rig.edit("a changed description", json!({"a": 1, "b": 3})).await;
        let after = rig.agents().await;
        for (b, a) in before.iter().zip(&after) {
            assert!(a.1 != b.1, "the {} agent was restarted by a changed param", a.0);
        }
        rig.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_that_is_off_keeps_the_shared_device_set_and_starts_nothing() {
        let rig = AgentRig::start("agents-off", false).await;
        let set = rig.poller.publish_devices();
        for (name, task, held) in rig.agents().await {
            assert!(task.is_none(), "the {name} agent is off");
            assert!(Arc::ptr_eq(held.as_ref().unwrap(), &set), "the {name} fingerprint is the shared set, not a copy");
        }
        rig.edit("another", json!({"a": 1, "b": 2})).await;
        let new_set = rig.poller.publish_devices();
        assert!(!Arc::ptr_eq(&new_set, &set));
        for (name, task, held) in rig.agents().await {
            assert!(task.is_none(), "the {name} agent is still off");
            assert!(Arc::ptr_eq(held.as_ref().unwrap(), &new_set));
        }
        rig.finish().await;
    }
    #[test]
    fn a_channel_is_told_from_another_by_the_digest_of_the_text_it_serializes_to() {
        use sha2::{Digest, Sha256};
        let project: opencap_core::config::Device =
            serde_json::from_value(rig_project("a", json!({"a": 1, "b": 2}))["channels"][0]["devices"][0].clone())
                .unwrap();
        let channel = Channel { name: "Sim".into(), enabled: true, devices: vec![project] };
        // exactly the SHA-256 of the text the channel used to be kept as: the same bytes, the same equality
        let text = serde_json::to_string(&channel).unwrap();
        assert_eq!(channel_digest(&channel).as_slice(), Sha256::digest(text.as_bytes()).as_slice());
        // equal channels, equal digests; any change of the text is another digest
        assert_eq!(channel_digest(&channel), channel_digest(&channel.clone()));
        let mut edited = channel.clone();
        edited.devices[0].tags[0].description = Some("changed".into());
        assert_ne!(channel_digest(&edited), channel_digest(&channel));
        let mut edited = channel.clone();
        edited.devices[0].scan_ms += 1;
        assert_ne!(channel_digest(&edited), channel_digest(&channel));
        let mut edited = channel.clone();
        edited.enabled = false;
        assert_ne!(channel_digest(&edited), channel_digest(&channel));
    }

    /// A reload drops the store slots of the devices it removes (a removed channel, or a removed device of a
    /// kept channel); the devices that stay keep theirs.
    #[tokio::test(flavor = "multi_thread")]
    async fn reload_unregisters_the_devices_it_removes() {
        let dir = std::env::temp_dir().join(format!("opencap-reload-unreg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dev = |ch: &str, name: &str| {
            json!({"id": format!("{ch}/{name}"), "channel": ch, "name": name, "driver": "simulator",
                "host": "192.0.2.1", "port": 502, "tags": [{"name": "T", "address": "1", "dtype": "int16"}]})
        };
        let write = |chs: Vec<(&str, Vec<&str>)>| {
            let channels: Vec<_> = chs
                .iter()
                .map(|(c, ds)| json!({"name": c, "devices": ds.iter().map(|d| dev(c, d)).collect::<Vec<_>>()}))
                .collect();
            std::fs::write(dir.join("project.json"), json!({"version": 2, "channels": channels}).to_string()).unwrap();
        };
        std::fs::write(dir.join("node.yaml"), "instance: t\nlog_level: WARNING\n").unwrap();
        write(vec![("A", vec!["S", "S2"]), ("B", vec!["S"])]);
        let loaded = load_config(&dir).expect("config");
        let poller = Poller::new(dir.clone(), loaded, None, opencap_drivers::default_factory());
        poller.start().await.expect("start");
        for d in ["A/S", "A/S2", "B/S"] {
            assert!(poller.store.contains(d), "{d} registered");
        }
        write(vec![("A", vec!["S"])]);
        poller.reload().await.expect("reload");
        assert!(poller.store.contains("A/S"), "a device that stays keeps its slot");
        assert!(!poller.store.contains("A/S2"), "a removed device of a kept channel is unregistered");
        assert!(!poller.store.contains("B/S"), "a removed channel's devices are unregistered");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
