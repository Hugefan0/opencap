//! The engine while it runs. [`Poller`] holds the loaded project and everything that is started from it: the workers of the
//! channels, the derived tags, the north agents, the node's place in a redundant pair. Here are the sequences that concern
//! all of them: the start, a reload, the change of role in a pair, the stop.
//!
//! What a feature does is in a file of its own under `runtime/`, and [`agent`] says what a new north agent has to provide.

mod agent;
mod alarms;
mod channels;
#[cfg(all(test, feature = "writes"))]
mod client_write_tests;
#[cfg(feature = "writes")]
mod client_writes;
mod derived;
mod discovery;
mod health;
mod logger;
mod mqtt;
mod opcua;
mod outboxes;
mod pair;
mod pending;
mod probe;
mod servers;
mod sparkplug;
mod streams;
mod supervisor;
mod system_tags;
#[cfg(test)]
mod tests;
mod view;
#[cfg(feature = "writes")]
mod write_host;
#[cfg(all(test, feature = "writes"))]
mod write_tests;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use anyhow::Result;
use opentag_core::time::Timestamp;
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::task::{spawn_blocking, JoinHandle};
use tracing::{error, info, warn};

use opentag_core::client_rates::ClientRates;
use opentag_core::config::ui_env::load_ui_env;
use opentag_core::config::{read_config, Device, LoadedConfig};
use opentag_core::driver::DriverFactory;
use opentag_core::dynamic::DynamicTags;
use opentag_core::store::TagStore;
use opentag_core::sync::{lock, rlock, wlock};
use opentag_core::turn::TurnGroups;
use opentag_core::worker::{open_fence, Fence};
use opentag_core::FIRM_VERSION;

use self::channels::{Changes, Channels};
use crate::systags::{Source, SystemTags};

pub struct Poller {
    /// For the tasks and callbacks that live as long as the engine does.
    me: Weak<Poller>,
    config_dir: PathBuf,
    /// The channels the process was limited to (`--site`).
    only: Option<HashSet<String>>,
    factory: DriverFactory,
    started_utc: Timestamp,

    /// The project and the node settings that run.
    loaded: RwLock<LoadedConfig>,
    /// The revision of the files `loaded` came from.
    revision: Mutex<String>,
    pending: pending::Pending,
    /// One reload, change of role or restart of an agent at a time.
    reload_lock: tokio::sync::Mutex<()>,

    store: Arc<TagStore>,
    /// Where the devices are polled ([`Poller::poll_on`]); unset, that is where the rest of the engine runs.
    polls: OnceLock<Handle>,
    channels: RwLock<Channels>,
    /// Dynamic tags (TAG-13, D-650): what OPC UA clients hold, per device with the feature on. The workers poll them.
    dynamic: Arc<DynamicTags>,
    /// The channels that share a medium (D-768).
    turns: Arc<TurnGroups>,
    /// How often the OPC UA clients want the tags of the devices with `scan_mode: client` (#111).
    client_rates: Arc<ClientRates>,
    derived: derived::Derived,
    readiness: health::Readiness,
    /// System and diagnostic tags (#56): the only writer of the `_System` virtual devices.
    systags: Arc<SystemTags>,
    systags_task: Mutex<Option<JoinHandle<()>>>,

    alarms: alarms::AlarmAgent,
    logger: logger::LoggerAgent,
    streams: streams::StreamsAgent,
    mqtt: mqtt::MqttAgent,
    sparkplug: sparkplug::SparkplugAgent,
    opcua: opcua::OpcUaAgent,
    servers: Vec<servers::ServerAgent>,
    /// The devices the north agents serve ([`Poller::publish_devices`]).
    publish_set: Mutex<Arc<Vec<Device>>>,
    supervisor: supervisor::Supervisor,
    /// The searches for devices that the API starts (D-755).
    discovery: discovery::Discovery,

    pair: pair::Pair,
    /// False on the standby of a pair (RFC 0003).
    active: AtomicBool,
    /// The deadline of the pair's lease (RFC 0003 §10): the workers send no request after it. Without a pair there is none.
    fence: Fence,
    /// From the moment [`stop`](Self::stop) begins: no write goes out any more, whoever still waits for the wire (D-753).
    stopping: AtomicBool,

    /// The write pipeline (RFC 0002), set once by `main` after the audit log is open.
    #[cfg(feature = "writes")]
    write_service: OnceLock<Arc<opentag_core::writes::service::WriteService>>,
    /// The roles of the node by name, set with it: what the users of the OPC UA server write with.
    #[cfg(feature = "writes")]
    write_roles: OnceLock<client_writes::RoleOf>,
}

impl Poller {
    /// `loaded`: the configuration with its revision ([`read_config`]).
    pub fn new(
        config_dir: PathBuf,
        (revision, loaded): (String, LoadedConfig),
        only: Option<Vec<String>>,
        factory: DriverFactory,
    ) -> Arc<Self> {
        let store = Arc::new(TagStore::new());
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            only: only.map(|names| names.into_iter().collect()),
            started_utc: Timestamp::now(),
            loaded: RwLock::new(loaded),
            revision: Mutex::new(revision),
            config_dir,
            pending: Default::default(),
            reload_lock: Default::default(),
            systags: SystemTags::new(store.clone(), me.clone() as Weak<dyn Source>, None),
            systags_task: Default::default(),
            store,
            polls: OnceLock::new(),
            channels: RwLock::new(Channels::none(&factory)),
            dynamic: DynamicTags::new(factory.clone()),
            turns: Arc::default(),
            client_rates: ClientRates::new(),
            factory,
            derived: Default::default(),
            readiness: health::Readiness::starting(),
            alarms: Default::default(),
            logger: Default::default(),
            streams: Default::default(),
            mqtt: Default::default(),
            sparkplug: Default::default(),
            opcua: Default::default(),
            servers: servers::all(),
            publish_set: Default::default(),
            supervisor: Default::default(),
            discovery: Default::default(),
            pair: Default::default(),
            active: AtomicBool::new(true),
            fence: open_fence(),
            stopping: AtomicBool::new(false),
            #[cfg(feature = "writes")]
            write_service: OnceLock::new(),
            #[cfg(feature = "writes")]
            write_roles: OnceLock::new(),
        })
    }

    /// Poll the devices on a runtime of their own (D-789). Said once, before the start.
    pub fn poll_on(&self, runtime: Handle) {
        let _ = self.polls.set(runtime);
    }

    /// The revision of the config files when the configuration that runs was loaded.
    fn loaded_revision(&self) -> String {
        lock(&self.revision).clone()
    }

    pub async fn start(&self) -> Result<()> {
        let cfg = rlock(&self.loaded).poller.clone();
        self.mqtt.connect(&cfg);
        self.systags.rebuild();
        *lock(&self.systags_task) = Some(tokio::spawn(self.systags.clone().run()));
        self.alarms.open(&cfg);
        if cfg.redundancy.enabled {
            self.join_pair(&cfg).await?;
        } else {
            self.activate().await;
        }
        info!(
            version = FIRM_VERSION,
            engine = "rust",
            instance = %cfg.instance,
            revision = %self.loaded_revision(),
            channels = rlock(&self.channels).workers.len(),
            devices = self.active_channels().iter().map(|c| c.devices.len()).sum::<usize>(),
            "poller_started"
        );
        self.readiness.started();
        self.check_ready();
        Ok(())
    }

    pub async fn stop(&self) {
        self.stopping.store(true, SeqCst);
        self.close_discovery().await;
        self.pair.stop();
        self.supervisor.stop();
        if let Some(task) = lock(&self.systags_task).take() {
            task.abort();
        }
        self.derived.stop().await;
        // the last totals and windows of a clean stop are written before anything else goes (D-571, D-774)
        self.derived.stop_writers().await;
        for agent in self.agents() {
            agent.stop().await;
        }
        self.stop_workers().await;
        #[cfg(feature = "writes")]
        self.writes_settled(agent::STOP_GRACE).await;
        self.mqtt.disconnect().await;
        info!("poller_stopped");
    }

    /// Do what an active node does with the project that is loaded, and a node without a pair always: poll the devices, compute
    /// the derived tags, run the north agents. What runs already and has not changed goes on.
    async fn activate(&self) -> Changes {
        // a project of 200,000 tags takes seconds in a debug build: not on a thread the polls need (D-656)
        let engine = self.me.upgrade().expect("somebody has the engine that runs this");
        let changes = spawn_blocking(move || engine.apply_channels()).await.expect("the channels are applied");
        self.systags.rebuild();
        self.derived.restart(self).await;
        for agent in self.agents() {
            agent.start(self).await;
        }
        // once more: the connections of the streams have folders of their own
        self.systags.rebuild();
        changes
    }

    /// Stop all that a standby does not do. The API, the system tags and the link to the broker stay.
    async fn deactivate(&self) {
        // the first: it takes no time, and from now on it is the other node that asks devices
        self.discovery.stop().await;
        self.derived.stop().await;
        for agent in self.agents().into_iter().filter(|agent| !agent.on_standby()) {
            agent.stop().await;
        }
        self.stop_workers().await;
    }

    /// Run the agents that run on a standby too, over the project that is loaded.
    async fn start_standby_agents(&self) {
        for agent in self.agents().into_iter().filter(|agent| agent.on_standby()) {
            agent.start(self).await;
        }
    }

    /// Load the project again (SIGHUP, `POST /api/v1/reload`). A project that does not load changes nothing.
    pub async fn reload(&self) -> Result<Value, String> {
        self.reload_as(None).await
    }

    /// `by`: who asked the API for it, the name of the account and `api` or `ui`.
    async fn reload_as(&self, by: Option<(&str, &str)>) -> Result<Value, String> {
        let _guard = self.reload_lock.lock().await;
        let (revision, loaded) = read_config(&self.config_dir).await.map_err(|e| {
            error!(error = %e, "reload_failed");
            e.to_string()
        })?;
        // a secret that was changed in the web UI counts from here
        let dir = self.config_dir.clone();
        spawn_blocking(move || load_ui_env(&dir)).await.expect("the secrets are read");
        if loaded.poller.mqtt != rlock(&self.loaded).poller.mqtt {
            // The link (connection, LWT topic) is built once at start; data and status topics
            // follow the new mqtt.topic_prefix now, everything else at restart (D-028).
            warn!(detail = "restart opentag to apply mqtt connection/LWT settings", "mqtt_settings_changed");
        }
        for agent in self.agents().into_iter().filter(|agent| agent.is_witness()) {
            agent.stop_task().await;
        }
        *wlock(&self.loaded) = loaded;
        *lock(&self.revision) = revision;
        #[cfg(feature = "writes")]
        if let Some(service) = self.write_service.get() {
            service.reconfigure(self.writes_cfg());
        }
        if !self.active.load(SeqCst) {
            // a standby keeps the new project and polls nothing; it applies it when it becomes active
            self.start_standby_agents().await;
            info!("config_reloaded_standby");
            let mut nothing = json!(Changes::default());
            nothing["standby"] = json!(true);
            return Ok(nothing);
        }
        let changes = self.activate().await;
        let (who, via) = by.unzip();
        info!(
            started = changes.started.len(),
            restarted = changes.restarted.len(),
            stopped = changes.stopped.len(),
            unchanged = changes.unchanged.len(),
            revision = %self.loaded_revision(),
            who,
            via,
            "config_reloaded"
        );
        Ok(json!(changes))
    }
}
