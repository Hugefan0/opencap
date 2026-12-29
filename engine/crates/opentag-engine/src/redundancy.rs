//! Redundancy (RFC 0003): a pair of nodes, one **active** that polls and publishes, one **standby** that does not.
//!
//! - [`machine`]: the role of this node, a pure function of what it hears and the time;
//! - [`witness`]: the third party that decides who may be active when the nodes cannot hear each other, a small service on a
//!   host of its own; [`witness_mqtt`]: the same from the MQTT broker. Without a witness the peer's heartbeat is the only
//!   evidence, so a cut between the nodes can make both of them active until it heals (`witness.i_accept_split_brain`). A
//!   split heals by epoch: the node with the higher epoch stays active, on a tie the primary;
//! - [`wire`]: the messages between the nodes and how they are signed; [`epoch`]: the epoch that survives a restart;
//! - [`copy`]: how a standby copies the project and the alarm state of the active node; [`link`]: the connection for that, plain
//!   or with TLS;
//! - [`task`]: what drives the machine and tells the node its role. [`start`] puts it all together.

mod copy;
mod epoch;
mod link;
mod machine;
mod task;
mod wire;
pub mod witness;
mod witness_mqtt;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentag_core::config::redundancy::{GiveBack, RedundancyCfg, WitnessKind};
use opentag_core::config::MqttCfg;
use opentag_core::sync::lock;
use opentag_core::worker::Fence;
use serde::Serialize;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tracing::{info, warn};

pub use copy::{AlarmHooks, Bundle, SyncHooks};
pub use link::{check as check_tls, side as tls_of};
pub use machine::Role;

use epoch::EpochFile;
use link::Tls;
use machine::{Machine, Timing};
use task::Task;
use wire::Member;
use witness::{HostWitness, Witness};
use witness_mqtt::MqttWitness;

/// What the node shows of the pair (`GET /api/v1/redundancy`, `/health`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub role: Option<Role>,
    pub epoch: u64,
    pub since_ms: u64,
    pub reason: String,
    pub peer_node: Option<String>,
    pub peer_role: Option<Role>,
    pub peer_epoch: Option<u64>,
    pub peer_silent_for_ms: Option<u64>,
    pub peer_up: bool,
    pub witness: &'static str,
    /// The witness answered its last call (always false without one).
    pub witness_ok: bool,
    pub lease_holder: Option<String>,
    pub sent: u64,
    pub received: u64,
    pub rejected_bad_mac: u64,
    pub rejected_other_pair: u64,
    pub rejected_replayed: u64,
    pub takeovers: u64,
    pub demotions: u64,
    pub switchovers: u64,
    /// The revision of this node's project, and of the active node's.
    pub project_rev: Option<String>,
    pub project_synced_at: Option<String>,
    pub project_sync_error: Option<String>,
    pub project_syncs: u64,
    pub alarm_synced_at: Option<String>,
    pub alarm_sync_error: Option<String>,
    pub alarm_syncs: u64,
    /// The project and the alarm state are copied over TLS, or not at all; and what the other node says of itself.
    pub tls: bool,
    pub peer_tls: Option<bool>,
    /// The last connection of the two over TLS that both let the other in, and why there was none since.
    pub tls_ok_at: Option<String>,
    pub tls_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleInfo {
    pub role: Role,
    pub epoch: u64,
}

/// What an operator can ask of the pair.
enum Command {
    Switchover { who: String, reply: oneshot::Sender<Result<(), String>> },
}

pub struct Handle {
    pub role: watch::Receiver<RoleInfo>,
    status: Arc<Mutex<Status>>,
    commands: mpsc::Sender<Command>,
    deactivated: Arc<Notify>,
    task: JoinHandle<()>,
    /// Answers the standby's requests for the project (R3).
    server: Option<JoinHandle<()>>,
}

impl Handle {
    pub fn status(&self) -> Status {
        lock(&self.status).clone()
    }

    pub fn stop(&self) {
        self.task.abort();
        if let Some(server) = &self.server {
            server.abort();
        }
    }

    /// The node has stopped polling and every north agent after it was told to stand by: a planned hand-over may now
    /// release the lease.
    pub fn deactivated(&self) {
        self.deactivated.notify_one();
    }

    /// A handle to send commands with, that does not hold the pair's lock while it waits.
    pub fn commander(&self) -> Commander {
        Commander { commands: self.commands.clone() }
    }
}

#[derive(Clone)]
pub struct Commander {
    commands: mpsc::Sender<Command>,
}

impl Commander {
    /// Hand the duty to the peer (a planned switchover): this node stops polling, then gives the lease up.
    pub async fn switchover(&self, who: &str) -> Result<(), String> {
        let gone = "the pair is not running";
        let (reply, answer) = oneshot::channel();
        self.commands.send(Command::Switchover { who: who.to_string(), reply }).await.map_err(|_| gone)?;
        answer.await.map_err(|_| gone)?
    }
}

/// Bind the redundancy port and run the pair. `state_dir` keeps the epoch; without `sync` nothing is copied.
pub async fn start(
    cfg: &RedundancyCfg,
    mqtt: &MqttCfg,
    node: &str,
    state_dir: &Path,
    version: &str,
    sync: Option<SyncHooks>,
    fence: Fence,
) -> Result<Handle, String> {
    let secret = wire::secret("redundancy", &cfg.secret_env)?;
    let me = Member { pair: cfg.pair.clone(), node: node.to_string(), secret };
    let listen = |what: &str, e: std::io::Error| format!("redundancy: cannot listen on {}{what}: {e}", cfg.listen);
    let socket = UdpSocket::bind(&cfg.listen).await.map_err(|e| listen("", e))?;
    let peer_addr = wire::resolve("", &cfg.peer).await?;
    let timing = Timing {
        heartbeat: Duration::from_millis(cfg.heartbeat_ms as u64),
        takeover: Duration::from_millis(cfg.takeover_ms as u64),
    };
    let (witness_name, witness): (_, Option<Arc<dyn Witness>>) = match cfg.witness.kind {
        WitnessKind::None => ("none", None),
        WitnessKind::Host => {
            let spec = cfg.witness.host.as_deref().unwrap_or_default();
            ("host", Some(Arc::new(HostWitness::new(spec, me.clone(), timing.heartbeat).await?)))
        }
        WitnessKind::Mqtt => ("mqtt", Some(Arc::new(MqttWitness::new(mqtt, &cfg.pair, node, timing.heartbeat)?))),
    };
    let epochs = EpochFile::new(state_dir, "redundancy", &cfg.pair);
    let epoch = epochs.read();
    let mut machine = Machine::new(node, cfg.priority, timing, epoch, Instant::now());
    if witness.is_some() {
        let give_back = (cfg.give_back == GiveBack::Auto).then(|| Duration::from_secs(cfg.give_back_after_s as u64));
        machine = machine.with_witness(timing.takeover, give_back);
    }
    let status = Arc::new(Mutex::new(Status { epoch, witness: witness_name, ..Default::default() }));
    // it is the copy that goes over TLS: without one there is nothing to encrypt
    let tls = sync.as_ref().and_then(|_| Tls::new(cfg, status.clone()));
    if let Some(tls) = &tls {
        lock(&status).tls = true;
        tokio::spawn(tls.clone().look_at_the_files());
    }
    let (role_tx, role) = watch::channel(RoleInfo { role: Role::Starting, epoch });
    let (commands, command_rx) = mpsc::channel(4);
    let deactivated = Arc::new(Notify::new());
    // every node serves its project while it is the active one, on the same port as the heartbeat
    let server = match &sync {
        Some(hooks) => {
            let listener = TcpListener::bind(&cfg.listen).await.map_err(|e| listen(" (TCP, for the project)", e))?;
            Some(tokio::spawn(copy::serve(listener, me.clone(), tls.clone(), hooks.clone(), role.clone())))
        }
        None => None,
    };
    let task = Task {
        me,
        version: version.to_string(),
        priority: cfg.priority,
        timing,
        socket,
        peer: cfg.peer.clone(),
        peer_addr,
        witness,
        machine,
        epochs,
        sync,
        tls,
        fence,
        status: status.clone(),
        role: role_tx,
        commands: command_rx,
        deactivated: deactivated.clone(),
    };
    let task = tokio::spawn(task.run());
    info!(pair = %cfg.pair, priority = ?cfg.priority, listen = %cfg.listen, peer = %cfg.peer, witness = witness_name, "pair.started");
    if cfg.witness.kind == WitnessKind::None && cfg.witness.i_accept_split_brain {
        warn!(pair = %cfg.pair, "pair.no_witness: a cut between the nodes can leave both of them polling until it heals");
    }
    Ok(Handle { role, status, commands, deactivated, task, server })
}
