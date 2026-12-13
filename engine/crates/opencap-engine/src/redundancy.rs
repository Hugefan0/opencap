//! Redundancy, phase R1 (RFC 0003): a pair of nodes, one **active** that polls and publishes, one **standby** that does
//! not. This phase knows no witness: the peer's heartbeat is the only evidence, so a cut between the nodes can make
//! both of them active until it heals (`witness.i_accept_split_brain`). A split heals by epoch: the node with the
//! higher epoch stays active, on a tie the primary.
//!
//! Three parts:
//! - [`Machine`]: the role of this node as a pure function of the peer's heartbeats and the time (a clock that is
//!   handed in, so every case of RFC 0003 §4 is a test that does not sleep);
//! - [`Wire`]: the heartbeat as it travels, signed with HMAC-SHA256 under the pair's secret;
//! - [`start`]: the UDP socket and the task that drive the machine, and the channel that tells the node its role.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use opencap_core::config::redundancy::{GiveBack, PairPriority, RedundancyCfg, WitnessKind};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::witness::{Call, HostWitness, MqttWitness, Reply, Witness};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Listening for the peer; not polling.
    Starting,
    Active,
    Standby,
    /// Neither sure it holds the lease nor sure the peer does: polls nothing, and keeps asking (RFC 0003 §4).
    Isolated,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Starting => "starting",
            Role::Active => "active",
            Role::Standby => "standby",
            Role::Isolated => "isolated",
        }
    }
}

/// What the machine knows of the peer: its last heartbeat.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerSeen {
    pub at: Instant,
    pub node: String,
    pub role: Role,
    pub epoch: u64,
    pub priority: PairPriority,
    pub ready: bool,
    /// The peer can reach the witness (a lease machine only).
    pub witness_ok: bool,
    /// The peer is the primary and asks the active secondary to hand over (`give_back: auto`).
    pub want_switch: bool,
    /// The revision of the peer's project (R3), when it says.
    pub project_rev: Option<String>,
    /// The revision of the peer's alarm state (R5), when it says.
    pub alarm_rev: Option<String>,
}

/// Until when this node may send requests to a PLC (the fence, RFC 0003 §10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollUntil {
    /// Without a witness an active node polls for as long as it is active.
    Open,
    /// With a witness: until the lease may run out at the witness, less the margin (see [`Machine::fence_after`]).
    Until(Instant),
    /// Not the active node.
    Closed,
}

/// A change of role and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub role: Role,
    pub epoch: u64,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub heartbeat: Duration,
    pub takeover: Duration,
}

pub struct Machine {
    node: String,
    priority: PairPriority,
    timing: Timing,
    role: Role,
    epoch: u64,
    peer: Option<PeerSeen>,
    started: Instant,
    /// When the role last changed (a standby that sees a standby waits a moment before the primary claims).
    since: Instant,
    /// The lease machine (a witness): `None` for a pair that decides by heartbeat alone.
    lease: Option<LeaseState>,
}

/// What a machine with a witness knows of the lease.
#[derive(Debug, Clone)]
struct LeaseState {
    /// How long a lease lasts after a claim or a renewal at the witness.
    ttl: Duration,
    give_back_after: Option<Duration>,
    /// When this node's lease was last claimed or renewed (the active node fences itself on this).
    ok_at: Option<Instant>,
    last_call: Option<Instant>,
    witness_ok: bool,
    witness_ok_since: Option<Instant>,
    /// The last holder the witness named: node, epoch, and when its lease runs out by this node's clock.
    holder: Option<(Option<String>, u64, Instant)>,
    /// After a planned hand-over this node does not claim again before this time.
    hold_off_until: Option<Instant>,
    /// The primary has stood by, ready, beside an active secondary since this time.
    giveback_since: Option<Instant>,
}

fn rank(p: PairPriority) -> u8 {
    match p {
        PairPriority::Primary => 1,
        PairPriority::Secondary => 0,
    }
}

impl Machine {
    pub fn new(node: &str, priority: PairPriority, timing: Timing, epoch: u64, now: Instant) -> Machine {
        Machine {
            node: node.to_string(),
            priority,
            timing,
            role: Role::Starting,
            epoch,
            peer: None,
            started: now,
            since: now,
            lease: None,
        }
    }

    /// A machine that decides with a witness: `ttl` is how long a lease lasts, `give_back_after` the time a primary
    /// stands by before it asks the active secondary to hand over (`None`: never).
    pub fn with_witness(mut self, ttl: Duration, give_back_after: Option<Duration>) -> Machine {
        self.lease = Some(LeaseState {
            ttl,
            give_back_after,
            ok_at: None,
            last_call: None,
            witness_ok: false,
            witness_ok_since: None,
            holder: None,
            hold_off_until: None,
            giveback_since: None,
        });
        self
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn peer(&self) -> Option<&PeerSeen> {
        self.peer.as_ref()
    }

    fn become_role(&mut self, role: Role, epoch: u64, reason: &'static str, now: Instant) -> Option<Change> {
        self.role = role;
        self.epoch = epoch;
        self.since = now;
        Some(Change { role, epoch, reason })
    }

    /// A heartbeat of the peer arrived.
    pub fn on_peer(&mut self, now: Instant, peer: PeerSeen) -> Option<Change> {
        self.peer = Some(peer);
        self.evaluate(now)
    }

    /// Time passes.
    pub fn tick(&mut self, now: Instant) -> Option<Change> {
        self.evaluate(now)
    }

    /// Does the peer's claim beat ours? The higher epoch; on a tie the primary; then the node id (two nodes both
    /// configured primary still settle).
    fn peer_beats_me(&self, p: &PeerSeen) -> bool {
        (p.epoch, rank(p.priority), p.node.as_str()) > (self.epoch, rank(self.priority), self.node.as_str())
    }

    fn evaluate(&mut self, now: Instant) -> Option<Change> {
        if self.lease.is_some() {
            return self.evaluate_lease(now);
        }
        let hello = self.timing.heartbeat * 2;
        let takeover = self.timing.takeover;
        let primary = self.priority == PairPriority::Primary;
        let peer = self.peer.clone();
        let silent = peer.as_ref().is_none_or(|p| now.duration_since(p.at) >= takeover);
        match self.role {
            Role::Starting => match peer.filter(|_| !silent) {
                Some(p) if p.role == Role::Active => self.become_role(Role::Standby, p.epoch, "peer_active", now),
                // the peer is up and not active: the primary goes first, the secondary leaves it to the primary
                Some(p) if primary => self.become_role(Role::Active, self.epoch.max(p.epoch) + 1, "primary_first", now),
                Some(p) => {
                    self.epoch = self.epoch.max(p.epoch);
                    self.become_role(Role::Standby, self.epoch, "peer_will_claim", now)
                }
                None => {
                    let wait = if primary { hello } else { takeover };
                    if now.duration_since(self.started) >= wait {
                        let epoch = self.epoch + 1;
                        self.become_role(Role::Active, epoch, "no_peer", now)
                    } else {
                        None
                    }
                }
            },
            Role::Standby => {
                let alive = peer.as_ref().filter(|_| !silent);
                match alive {
                    // the peer is gone: take over, with an epoch above everything seen
                    None => match &peer {
                        Some(p) => {
                            let epoch = self.epoch.max(p.epoch) + 1;
                            self.become_role(Role::Active, epoch, "peer_silent", now)
                        }
                        // a peer never heard: wait as long as a takeover takes
                        None if now.duration_since(self.started.max(self.since)) >= takeover => {
                            let epoch = self.epoch + 1;
                            self.become_role(Role::Active, epoch, "no_peer", now)
                        }
                        None => None,
                    },
                    Some(p) => {
                        if p.epoch > self.epoch {
                            self.epoch = p.epoch;
                        }
                        // both stand by (the active demoted, or both started together): the primary claims
                        if p.role != Role::Active && primary && now.duration_since(self.since) >= hello {
                            let epoch = self.epoch.max(p.epoch) + 1;
                            return self.become_role(Role::Active, epoch, "primary_first", now);
                        }
                        None
                    }
                }
            }
            Role::Active => {
                let alive = peer.filter(|_| !silent);
                match alive {
                    Some(p) if p.role == Role::Active && self.peer_beats_me(&p) => {
                        self.become_role(Role::Standby, p.epoch, "peer_has_higher_epoch", now)
                    }
                    _ => None,
                }
            }
            // a role of the lease machine; a pair without a witness never has it
            Role::Isolated => None,
        }
    }
}

// ------------------------------------------------------------------------------------- the machine with a witness

impl Machine {
    fn lease(&self) -> &LeaseState {
        self.lease.as_ref().expect("a machine with a witness")
    }

    fn lease_mut(&mut self) -> &mut LeaseState {
        self.lease.as_mut().expect("a machine with a witness")
    }

    /// The active node stops polling this long after its last successful renewal: before the lease can run out at the
    /// witness (two heartbeats of margin), so the successor never polls while this node still does.
    pub fn fence_after(&self) -> Duration {
        let l = self.lease();
        l.ttl.saturating_sub(self.timing.heartbeat * 2).max(self.timing.heartbeat)
    }

    /// When this node must stop sending requests: checked by every channel worker before a request, so a node that was
    /// frozen and wakes up (its own clock kept running) sends nothing until its lease is proven again.
    pub fn poll_until(&self, now: Instant) -> PollUntil {
        match (self.role, &self.lease) {
            (Role::Active, None) => PollUntil::Open,
            (Role::Active, Some(l)) => {
                // the witness is down for both nodes: nobody can claim the lease, so the active node goes on (the same
                // rule as in `evaluate_lease`, which keeps its role)
                let both_blind = self.peer_alive(now).is_some_and(|p| !p.witness_ok) && !self.witness_ok();
                if both_blind {
                    PollUntil::Open
                } else {
                    l.ok_at.map_or(PollUntil::Closed, |t| PollUntil::Until(t + self.fence_after()))
                }
            }
            _ => PollUntil::Closed,
        }
    }

    /// The holder the witness last named, and the epoch.
    pub fn lease_holder(&self) -> Option<(Option<String>, u64)> {
        self.lease.as_ref()?.holder.as_ref().map(|(h, e, _)| (h.clone(), *e))
    }

    pub fn witness_ok(&self) -> bool {
        self.lease.as_ref().is_some_and(|l| l.witness_ok)
    }

    /// The primary asks the active secondary to hand over (sent in the heartbeat).
    pub fn want_switch(&self, now: Instant) -> bool {
        let Some(l) = &self.lease else { return false };
        match (l.give_back_after, l.giveback_since) {
            (Some(after), Some(since)) => self.role == Role::Standby && now.duration_since(since) >= after,
            _ => false,
        }
    }

    fn peer_alive(&self, now: Instant) -> Option<&PeerSeen> {
        self.peer.as_ref().filter(|p| now.duration_since(p.at) < self.timing.takeover)
    }

    fn set_witness(&mut self, now: Instant, ok: bool) {
        let l = self.lease_mut();
        if ok && !l.witness_ok {
            l.witness_ok_since = Some(now);
        }
        if !ok {
            l.witness_ok_since = None;
        }
        l.witness_ok = ok;
    }

    /// Time passes, a heartbeat arrives: the rules that need no answer from the witness.
    fn evaluate_lease(&mut self, now: Instant) -> Option<Change> {
        // give-back bookkeeping: a primary that stands by, ready, beside an active secondary
        let beside_secondary = self.priority == PairPriority::Primary
            && self.role == Role::Standby
            && self.peer_alive(now).is_some_and(|p| p.role == Role::Active && p.ready);
        {
            let l = self.lease_mut();
            if beside_secondary {
                l.giveback_since.get_or_insert(now);
            } else {
                l.giveback_since = None;
            }
        }
        match self.role {
            Role::Active => {
                // fencing by epoch, as without a witness: a peer that is active at a higher epoch wins
                if let Some(p) = self.peer_alive(now).cloned() {
                    if p.role == Role::Active && self.peer_beats_me(&p) {
                        return self.become_role(Role::Standby, p.epoch, "peer_has_higher_epoch", now);
                    }
                    // the primary asks the secondary to hand over
                    let l = self.lease();
                    if p.want_switch
                        && p.priority == PairPriority::Primary
                        && self.priority == PairPriority::Secondary
                        && l.give_back_after.is_some()
                    {
                        return self.yield_now(now, "giveback");
                    }
                }
                // the lease: not renewed for `fence_after` means the witness may give it to the peer soon
                let stale = self.lease().ok_at.is_none_or(|t| now.duration_since(t) >= self.fence_after());
                if stale {
                    // the witness is down for both: nobody can claim, and the peer says so; keep polling
                    let both_blind = self.peer_alive(now).is_some_and(|p| !p.witness_ok) && !self.witness_ok();
                    if !both_blind {
                        return self.become_role(Role::Isolated, self.epoch, "lease_unrenewed", now);
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// A planned hand-over: stop being active and do not claim again for a while. The caller releases the lease once
    /// the node has stopped polling.
    pub fn yield_now(&mut self, now: Instant, reason: &'static str) -> Option<Change> {
        if self.role != Role::Active || self.lease.is_none() {
            return None;
        }
        let hold = self.timing.takeover * 3;
        self.lease_mut().hold_off_until = Some(now + hold);
        self.become_role(Role::Standby, self.epoch, reason, now)
    }

    /// What to ask the witness now, if anything (each call at most once a heartbeat).
    pub fn next_call(&mut self, now: Instant) -> Option<Call> {
        self.lease.as_ref()?;
        let due = self.lease().last_call.is_none_or(|t| now.duration_since(t) >= self.timing.heartbeat);
        if !due {
            return None;
        }
        let hello = self.timing.heartbeat * 2;
        let primary = self.priority == PairPriority::Primary;
        let call = match self.role {
            Role::Active => Some(Call::Renew),
            Role::Starting => {
                // the primary goes first when both start together; a node whose peer already holds the lease learns it
                // from the answer
                if primary || now.duration_since(self.started) >= hello {
                    Some(Call::Claim)
                } else {
                    Some(Call::Read)
                }
            }
            Role::Standby | Role::Isolated => {
                let l = self.lease();
                let free = l.holder.as_ref().is_some_and(|(_, _, until)| now >= *until);
                let held_off = l.hold_off_until.is_some_and(|t| now < t);
                // after the witness was out of reach, wait two heartbeats: the active may be renewing after all
                let settled = l.witness_ok_since.is_some_and(|t| now.duration_since(t) >= hello);
                let peer_active = self.peer_alive(now).is_some_and(|p| p.role == Role::Active);
                if free && settled && !held_off && !peer_active {
                    Some(Call::Claim)
                } else {
                    Some(Call::Read)
                }
            }
        };
        self.lease_mut().last_call = Some(now);
        call
    }

    /// What the witness answered to `call`.
    pub fn on_reply(&mut self, now: Instant, call: Call, reply: &Reply) -> Option<Change> {
        match reply {
            Reply::Unreachable { .. } => {
                self.set_witness(now, false);
                // an active node's silence is judged by `evaluate_lease` against its last renewal
                self.evaluate_lease(now)
            }
            Reply::Granted { epoch, .. } => {
                self.set_witness(now, true);
                match call {
                    Call::Release => None,
                    _ => {
                        self.lease_mut().ok_at = Some(now);
                        self.lease_mut().holder = None;
                        if self.role == Role::Active {
                            None
                        } else {
                            let reason = if self.role == Role::Starting { "claimed" } else { "takeover" };
                            self.become_role(Role::Active, *epoch, reason, now)
                        }
                    }
                }
            }
            Reply::Held { holder, epoch, remaining_ms } => {
                self.set_witness(now, true);
                let until = now + Duration::from_millis(*remaining_ms);
                self.lease_mut().holder = Some((holder.clone(), *epoch, until));
                let mine = holder.as_deref() == Some(self.node.as_str());
                match (self.role, mine) {
                    // the lease went to the peer: stand by at its epoch (a renewal refused, or a claim refused)
                    (Role::Active, false) if call == Call::Renew => {
                        self.become_role(Role::Standby, (*epoch).max(self.epoch), "lease_lost", now)
                    }
                    (Role::Starting | Role::Isolated, false) if holder.is_some() => {
                        self.become_role(Role::Standby, (*epoch).max(self.epoch), "peer_holds_lease", now)
                    }
                    // a node that was isolated and finds the lease free is not blind any more: it stays isolated
                    // until it claims
                    (Role::Starting, false) if holder.is_none() => None,
                    _ => {
                        if *epoch > self.epoch && self.role != Role::Active {
                            self.epoch = *epoch;
                        }
                        None
                    }
                }
            }
        }
    }
}

// ----------------------------------------------------------------------------------------------------- the wire

type HmacSha256 = Hmac<Sha256>;

/// The heartbeat as it travels: one JSON line, a newline and the hex HMAC-SHA256 of the line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wire {
    pub v: u8,
    pub pair: String,
    pub node: String,
    /// A number made at start; with `seq` it drops a heartbeat that is replayed or reordered.
    pub boot: u64,
    pub seq: u64,
    pub role: Role,
    pub epoch: u64,
    pub priority: PairPriority,
    pub ready: bool,
    pub version: String,
    /// This node reaches the witness (only a pair with a witness sets it).
    #[serde(default)]
    pub witness_ok: bool,
    /// The primary asks the active secondary to hand over (`give_back: auto`).
    #[serde(default)]
    pub want_switch: bool,
    /// The revision of this node's project (`project.json` and `scripts/`): the standby copies the active's when they differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_rev: Option<String>,
    /// The revision of this node's alarm state: the standby copies the active's when they differ (R5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alarm_rev: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WireError {
    Malformed,
    BadMac,
}

impl Wire {
    pub fn encode(&self, secret: &[u8]) -> Vec<u8> {
        let body = serde_json::to_vec(self).unwrap_or_default();
        let mut mac = HmacSha256::new_from_slice(secret).expect("hmac takes a key of any length");
        mac.update(&body);
        let tag = mac.finalize().into_bytes();
        let mut out = body;
        out.push(b'\n');
        out.extend(tag.iter().flat_map(|b| format!("{b:02x}").into_bytes()));
        out
    }

    pub fn decode(datagram: &[u8], secret: &[u8]) -> Result<Wire, WireError> {
        let cut = datagram.iter().rposition(|b| *b == b'\n').ok_or(WireError::Malformed)?;
        let (body, hex) = (&datagram[..cut], &datagram[cut + 1..]);
        let tag: Vec<u8> = hex
            .chunks(2)
            .map(|c| std::str::from_utf8(c).ok().and_then(|s| u8::from_str_radix(s, 16).ok()))
            .collect::<Option<_>>()
            .ok_or(WireError::Malformed)?;
        let mut mac = HmacSha256::new_from_slice(secret).expect("hmac takes a key of any length");
        mac.update(body);
        // constant time
        mac.verify_slice(&tag).map_err(|_| WireError::BadMac)?;
        serde_json::from_slice(body).map_err(|_| WireError::Malformed)
    }
}

// ----------------------------------------------------------------------------------------------------- the task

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
}

/// Check, write and load a project that came from the active node.
pub type ApplyProject = Arc<
    dyn Fn(crate::projsync::Bundle) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// The alarm state of this node and what to do with the active node's (RFC 0003 phase R5).
#[derive(Clone)]
pub struct AlarmHooks {
    /// Every condition's record, as JSON (`Record::to_state`).
    pub snapshot: Arc<dyn Fn() -> Vec<serde_json::Value> + Send + Sync>,
    /// Take the records of the active node as this node's own state.
    pub apply: Arc<dyn Fn(Vec<serde_json::Value>) -> Result<(), String> + Send + Sync>,
}

/// What the pair needs of the node to copy the project (RFC 0003 §8).
#[derive(Clone)]
pub struct SyncHooks {
    /// The configuration directory (`project.json`, `scripts/`).
    pub dir: PathBuf,
    /// Check, write and load a project that came from the active node.
    pub apply: ApplyProject,
    /// `None`: the alarm state is not copied (alarms are not available on this node).
    pub alarms: Option<AlarmHooks>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleInfo {
    pub role: Role,
    pub epoch: u64,
}

/// What an operator can ask of the pair.
enum Command {
    Switchover { who: String, reply: tokio::sync::oneshot::Sender<Result<(), String>> },
}

pub struct Handle {
    pub role: watch::Receiver<RoleInfo>,
    status: Arc<Mutex<Status>>,
    commands: tokio::sync::mpsc::Sender<Command>,
    deactivated: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
    /// Answers the standby's requests for the project (R3).
    server: Option<tokio::task::JoinHandle<()>>,
}

impl Handle {
    pub fn status(&self) -> Status {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn stop(&self) {
        self.task.abort();
        if let Some(s) = &self.server {
            s.abort();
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
    commands: tokio::sync::mpsc::Sender<Command>,
}

impl Commander {
    /// Hand the duty to the peer (a planned switchover): this node stops polling, then gives the lease up.
    pub async fn switchover(&self, who: &str) -> Result<(), String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.commands
            .send(Command::Switchover { who: who.to_string(), reply })
            .await
            .map_err(|_| "the pair is not running".to_string())?;
        rx.await.map_err(|_| "the pair is not running".to_string())?
    }
}

fn epoch_file(dir: &Path, pair: &str) -> PathBuf {
    dir.join(format!("redundancy-{pair}.json"))
}

/// The highest epoch this node ever held, so a restart never reuses one.
fn read_epoch(path: &Path) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["epoch"].as_u64())
        .unwrap_or(0)
}

fn write_epoch(path: &Path, epoch: u64) {
    let tmp = path.with_extension("tmp");
    let ok = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))
        .and_then(|()| std::fs::write(&tmp, format!("{{\"epoch\":{epoch}}}")))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = ok {
        warn!(path = %path.display(), error = %e, "pair.epoch_not_saved");
    }
}

fn node_ready() -> bool {
    true
}

/// Bind the redundancy port and run the pair. `state_dir` keeps the epoch.
pub async fn start(
    cfg: &RedundancyCfg,
    mqtt: &opencap_core::config::MqttCfg,
    node: &str,
    state_dir: &Path,
    version: &str,
    sync: Option<SyncHooks>,
    fence: opencap_core::worker::Fence,
) -> Result<Handle, String> {
    let secret = std::env::var(&cfg.secret_env)
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("redundancy: the environment variable {} is not set (the pair's secret)", cfg.secret_env)
        })?
        .into_bytes();
    let socket =
        UdpSocket::bind(&cfg.listen).await.map_err(|e| format!("redundancy: cannot listen on {}: {e}", cfg.listen))?;
    let peer_addr = resolve(&cfg.peer).await?;
    let timing = Timing {
        heartbeat: Duration::from_millis(cfg.heartbeat_ms as u64),
        takeover: Duration::from_millis(cfg.takeover_ms as u64),
    };
    let witness: Option<Arc<dyn Witness>> = match cfg.witness.kind {
        WitnessKind::None => None,
        WitnessKind::Host => {
            let spec = cfg.witness.host.as_deref().unwrap_or_default();
            Some(Arc::new(HostWitness::new(spec, &cfg.pair, node, secret.clone(), timing.heartbeat).await?))
        }
        WitnessKind::Mqtt => {
            Some(Arc::new(MqttWitness::new(mqtt, &cfg.pair, node, timing.heartbeat)?) as Arc<dyn Witness>)
        }
    };
    let file = epoch_file(state_dir, &cfg.pair);
    let epoch0 = read_epoch(&file);
    let now = Instant::now();
    let mut machine = Machine::new(node, cfg.priority, timing, epoch0, now);
    if witness.is_some() {
        let give_back = (cfg.give_back == GiveBack::Auto).then(|| Duration::from_secs(cfg.give_back_after_s as u64));
        machine = machine.with_witness(timing.takeover, give_back);
    }
    let witness_name = match cfg.witness.kind {
        WitnessKind::None => "none",
        WitnessKind::Host => "host",
        WitnessKind::Mqtt => "mqtt",
    };
    let status = Arc::new(Mutex::new(Status { epoch: epoch0, witness: witness_name, ..Default::default() }));
    let (tx, rx) = watch::channel(RoleInfo { role: Role::Starting, epoch: epoch0 });
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel::<Command>(4);
    let deactivated = Arc::new(tokio::sync::Notify::new());
    let (pair, node, version, peer_spec) = (cfg.pair.clone(), node.to_string(), version.to_string(), cfg.peer.clone());
    let priority = cfg.priority;
    let boot: u64 = rand::random();
    let st = status.clone();
    let done = deactivated.clone();
    // R3: the project. Every node serves it while it is active; the standby fetches it from the active node
    let revisions = Arc::new(crate::projsync::RevisionCache::default());
    let mut server = None;
    if let Some(h) = &sync {
        let listener = tokio::net::TcpListener::bind(&cfg.listen)
            .await
            .map_err(|e| format!("redundancy: cannot listen on {} (TCP, for the project): {e}", cfg.listen))?;
        let (role_now, dir) = (tx.subscribe(), h.dir.clone());
        let provider: crate::projsync::Provider = Arc::new(move || {
            (role_now.borrow().role == Role::Active).then(|| crate::projsync::Bundle::collect(&dir).ok()).flatten()
        });
        let role_alarms = tx.subscribe();
        let alarm_provider: Option<crate::projsync::AlarmProvider> = h.alarms.clone().map(|a| {
            Arc::new(move || (role_alarms.borrow().role == Role::Active).then(|| (a.snapshot)()))
                as crate::projsync::AlarmProvider
        });
        server = Some(tokio::spawn(crate::projsync::serve(
            listener,
            secret.clone(),
            cfg.pair.clone(),
            provider,
            alarm_provider,
        )));
    }
    let (sync_tx, mut sync_rx) = tokio::sync::mpsc::channel::<Result<String, String>>(2);
    let (alarm_tx, mut alarm_rx) = tokio::sync::mpsc::channel::<Result<String, String>>(2);
    let task = tokio::spawn(async move {
        let mut my_rev: Option<String> = None;
        let mut my_alarm_rev: Option<String> = None;
        let mut pulling = false;
        let mut pulling_alarms = false;
        let mut alarm_backoff: Option<(String, Instant)> = None;
        // a revision of the peer that failed to load is not tried again at once
        let mut sync_backoff: Option<(String, Instant)> = None;
        let mut seq = 0u64;
        let mut last_seen: Option<(u64, u64)> = None; // (boot, seq) of the peer
        let mut buf = vec![0u8; 2048];
        let mut peer_addr = peer_addr;
        let mut next_beat = Instant::now();
        let mut role_since = Instant::now();
        let step = (timing.heartbeat / 4).max(Duration::from_millis(25));
        let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel::<(Call, Reply)>(4);
        let mut in_flight = false;
        // after a planned hand-over: release the lease once the node has stopped polling (or after a while)
        let mut release: Option<(u64, Instant)> = None;
        loop {
            let mut change = None;
            let now = Instant::now();
            if now >= next_beat {
                if let Some(h) = &sync {
                    my_rev = revisions.revision(&h.dir);
                    st.lock().unwrap_or_else(|e| e.into_inner()).project_rev = my_rev.clone();
                    my_alarm_rev = h.alarms.as_ref().map(|a| crate::projsync::alarm_revision(&(a.snapshot)()));
                }
                seq += 1;
                let wire = Wire {
                    v: 1,
                    pair: pair.clone(),
                    node: node.clone(),
                    boot,
                    seq,
                    role: machine.role(),
                    epoch: machine.epoch(),
                    priority,
                    ready: node_ready(),
                    version: version.clone(),
                    witness_ok: machine.witness_ok(),
                    want_switch: machine.want_switch(now),
                    project_rev: my_rev.clone(),
                    alarm_rev: my_alarm_rev.clone(),
                };
                match socket.send_to(&wire.encode(&secret), peer_addr).await {
                    Ok(_) => st.lock().unwrap_or_else(|e| e.into_inner()).sent += 1,
                    Err(e) => {
                        // a name that moved: look it up again next time
                        warn!(peer = %peer_spec, error = %e, "pair.send_failed");
                        if let Ok(a) = resolve(&peer_spec).await {
                            peer_addr = a;
                        }
                    }
                }
                next_beat = now + timing.heartbeat;
            }
            // the witness is asked on a task of its own: a witness that does not answer must not stop the heartbeat
            if let (Some(w), false) = (&witness, in_flight) {
                if let Some(call) = machine.next_call(Instant::now()) {
                    in_flight = true;
                    let (w, out, epoch, ttl) = (w.clone(), reply_tx.clone(), machine.epoch(), timing.takeover);
                    tokio::spawn(async move {
                        let reply = w.call(call, epoch, ttl).await;
                        let _ = out.send((call, reply)).await;
                    });
                }
            }
            tokio::select! {
                got = tokio::time::timeout(step, socket.recv_from(&mut buf)) => match got {
                    Ok(Ok((n, from))) => match Wire::decode(&buf[..n], &secret) {
                        Err(WireError::BadMac) => {
                            st.lock().unwrap_or_else(|e| e.into_inner()).rejected_bad_mac += 1;
                            warn!(from = %from, "pair.bad_mac");
                        }
                        Err(WireError::Malformed) => {
                            st.lock().unwrap_or_else(|e| e.into_inner()).rejected_bad_mac += 1;
                        }
                        Ok(w) if w.pair != pair || w.node == node => {
                            st.lock().unwrap_or_else(|e| e.into_inner()).rejected_other_pair += 1;
                        }
                        Ok(w) if w.v != 1 => {
                            warn!(version = w.v, "pair.version_mismatch");
                        }
                        Ok(w) => {
                            let replayed = last_seen.is_some_and(|(b, s)| b == w.boot && w.seq <= s);
                            if replayed {
                                st.lock().unwrap_or_else(|e| e.into_inner()).rejected_replayed += 1;
                            } else {
                                last_seen = Some((w.boot, w.seq));
                                st.lock().unwrap_or_else(|e| e.into_inner()).received += 1;
                                change = machine.on_peer(
                                    Instant::now(),
                                    PeerSeen {
                                        at: Instant::now(),
                                        node: w.node,
                                        role: w.role,
                                        epoch: w.epoch,
                                        priority: w.priority,
                                        ready: w.ready,
                                        witness_ok: w.witness_ok,
                                        want_switch: w.want_switch,
                                        project_rev: w.project_rev,
                                        alarm_rev: w.alarm_rev,
                                    },
                                );
                            }
                        }
                    },
                    Ok(Err(e)) => {
                        warn!(error = %e, "pair.receive_failed");
                        tokio::time::sleep(step).await;
                    }
                    Err(_) => {}
                },
                Some(result) = alarm_rx.recv() => {
                    pulling_alarms = false;
                    let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
                    match result {
                        Ok(rev) => {
                            s.alarm_synced_at = Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
                            s.alarm_sync_error = None;
                            s.alarm_syncs += 1;
                            my_alarm_rev = Some(rev);
                        }
                        Err(e) => {
                            warn!(error = %e, "pair.alarm_sync_failed");
                            if let Some(r) = machine.peer().and_then(|p| p.alarm_rev.clone()) {
                                alarm_backoff = Some((r, Instant::now()));
                            }
                            s.alarm_sync_error = Some(e);
                        }
                    }
                }
                Some(result) = sync_rx.recv() => {
                    pulling = false;
                    let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
                    match result {
                        Ok(rev) => {
                            s.project_synced_at = Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
                            s.project_sync_error = None;
                            s.project_syncs += 1;
                            s.project_rev = Some(rev);
                            my_rev = s.project_rev.clone();
                        }
                        Err(e) => {
                            warn!(error = %e, "pair.project_sync_failed");
                            if let Some(p) = machine.peer() {
                                if let Some(r) = &p.project_rev {
                                    sync_backoff = Some((r.clone(), Instant::now()));
                                }
                            }
                            s.project_sync_error = Some(e);
                        }
                    }
                }
                Some((call, reply)) = reply_rx.recv() => {
                    in_flight = false;
                    if let Reply::Unreachable { why } = &reply {
                        if machine.witness_ok() {
                            warn!(why = %why, "pair.witness_unreachable");
                        }
                    }
                    change = machine.on_reply(Instant::now(), call, &reply);
                }
                Some(cmd) = cmd_rx.recv() => match cmd {
                    Command::Switchover { who, reply } => {
                        let now = Instant::now();
                        let answer = if witness.is_none() {
                            Err("a switchover needs a witness (witness.kind host or mqtt)".to_string())
                        } else if machine.role() != Role::Active {
                            Err(format!("this node is {}, not active: ask the active node", machine.role().as_str()))
                        } else if !machine.peer().is_some_and(|p| now.duration_since(p.at) < timing.takeover && p.ready) {
                            Err("the peer is not up and ready to take over".to_string())
                        } else {
                            change = machine.yield_now(now, "switchover");
                            info!(who = %who, "pair.switchover_requested");
                            Ok(())
                        };
                        let _ = reply.send(answer);
                    }
                },
                () = done.notified() => {
                    // the node has stopped polling: hand the lease over
                    if let (Some((epoch, _)), Some(w)) = (release.take(), &witness) {
                        let w = w.clone();
                        tokio::spawn(async move {
                            let _ = w.call(Call::Release, epoch, timing.takeover).await;
                        });
                    }
                }
            }
            if change.is_none() {
                change = machine.tick(Instant::now());
            }
            if let Some((_, deadline)) = release {
                // the node did not say it stopped: release anyway, the peer must not wait for ever
                if Instant::now() >= deadline {
                    if let (Some((epoch, _)), Some(w)) = (release.take(), &witness) {
                        let w = w.clone();
                        tokio::spawn(async move {
                            let _ = w.call(Call::Release, epoch, timing.takeover).await;
                        });
                    }
                }
            }
            let now = Instant::now();
            // R3: a standby whose project differs from the active node's copies it
            if sync.is_some() {
                // the two projects agree again (the active node repaired its own): the standby has nothing to complain of
                let agree = my_rev.is_some() && machine.peer().is_some_and(|p| p.project_rev == my_rev);
                if agree {
                    st.lock().unwrap_or_else(|e| e.into_inner()).project_sync_error = None;
                }
            }
            if let (Some(h), false) = (&sync, pulling) {
                let ours = my_rev.clone();
                let wanted = machine
                    .peer()
                    .filter(|p| p.role == Role::Active && now.duration_since(p.at) < timing.takeover)
                    .and_then(|p| p.project_rev.clone())
                    .filter(|theirs| Some(theirs) != ours.as_ref())
                    .filter(|theirs| {
                        sync_backoff
                            .as_ref()
                            .is_none_or(|(r, at)| r != theirs || now.duration_since(*at) > Duration::from_secs(30))
                    });
                if machine.role() != Role::Active && wanted.is_some() {
                    pulling = true;
                    let (apply, out, secret, pair, node) =
                        (h.apply.clone(), sync_tx.clone(), secret.clone(), pair.clone(), node.clone());
                    tokio::spawn(async move {
                        let result = async {
                            let (rev, bundle) = crate::projsync::pull(peer_addr, &secret, &pair, &node).await?;
                            apply(bundle).await?;
                            Ok::<String, String>(rev)
                        }
                        .await;
                        let _ = out.send(result).await;
                    });
                }
            }
            // R5: and its alarm state, so that after a takeover what was acknowledged stays acknowledged
            if let (Some(a), false) = (sync.as_ref().and_then(|h| h.alarms.clone()), pulling_alarms) {
                let ours = my_alarm_rev.clone();
                let wanted = machine
                    .peer()
                    .filter(|p| p.role == Role::Active && now.duration_since(p.at) < timing.takeover)
                    .and_then(|p| p.alarm_rev.clone())
                    .filter(|theirs| Some(theirs) != ours.as_ref())
                    .filter(|theirs| {
                        alarm_backoff
                            .as_ref()
                            .is_none_or(|(r, at)| r != theirs || now.duration_since(*at) > Duration::from_secs(10))
                    });
                if machine.role() != Role::Active && wanted.is_some() {
                    pulling_alarms = true;
                    let (out, secret, pair, node) = (alarm_tx.clone(), secret.clone(), pair.clone(), node.clone());
                    tokio::spawn(async move {
                        let result = async {
                            let (rev, records) = crate::projsync::pull_alarms(peer_addr, &secret, &pair, &node).await?;
                            (a.apply)(records)?;
                            Ok::<String, String>(rev)
                        }
                        .await;
                        let _ = out.send(result).await;
                    });
                }
            }
            if let Some(c) = &change {
                role_since = now;
                if c.role == Role::Active {
                    write_epoch(&file, c.epoch);
                }
                if matches!(c.reason, "switchover" | "giveback") {
                    release = Some((c.epoch, now + Duration::from_secs(15)));
                }
                {
                    let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
                    match (c.role, c.reason) {
                        (Role::Active, _) => s.takeovers += 1,
                        (Role::Standby, "peer_has_higher_epoch" | "lease_lost") => s.demotions += 1,
                        (Role::Standby, "switchover" | "giveback") => s.switchovers += 1,
                        _ => {}
                    }
                    s.reason = c.reason.to_string();
                }
                let event = match (c.role, c.reason) {
                    (Role::Active, _) => "pair.takeover",
                    (Role::Isolated, _) => "pair.isolated",
                    (Role::Standby, "peer_has_higher_epoch" | "lease_lost") => "pair.demoted",
                    (Role::Standby, "switchover" | "giveback") => "pair.switchover",
                    _ => "pair.standby",
                };
                info!(role = c.role.as_str(), epoch = c.epoch, reason = c.reason, event, "pair.role_changed");
                // tell the peer at once
                next_beat = now;
                let _ = tx.send(RoleInfo { role: c.role, epoch: c.epoch });
            }
            // the fence of the channel workers follows the lease, at every turn of this loop
            fence.store(
                match machine.poll_until(Instant::now()) {
                    PollUntil::Open => u64::MAX,
                    PollUntil::Until(t) => opencap_core::worker::fence_in(t.saturating_duration_since(Instant::now())),
                    PollUntil::Closed => 0,
                },
                std::sync::atomic::Ordering::Relaxed,
            );
            let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
            s.role = Some(machine.role());
            s.epoch = machine.epoch();
            s.since_ms = now.duration_since(role_since).as_millis() as u64;
            s.witness_ok = machine.witness_ok();
            s.lease_holder = machine.lease_holder().and_then(|(h, _)| h);
            if let Some(p) = machine.peer() {
                let silent = now.duration_since(p.at);
                s.peer_node = Some(p.node.clone());
                s.peer_role = Some(p.role);
                s.peer_epoch = Some(p.epoch);
                s.peer_silent_for_ms = Some(silent.as_millis() as u64);
                s.peer_up = silent < timing.takeover;
            }
        }
    });
    info!(pair = %cfg.pair, priority = ?cfg.priority, listen = %cfg.listen, peer = %cfg.peer, witness = witness_name, "pair.started");
    if cfg.witness.kind == WitnessKind::None && cfg.witness.i_accept_split_brain {
        warn!(pair = %cfg.pair, "pair.no_witness: a cut between the nodes can leave both of them polling until it heals");
    }
    Ok(Handle { role: rx, status, commands: cmd_tx, deactivated, task, server })
}

async fn resolve(spec: &str) -> Result<SocketAddr, String> {
    tokio::net::lookup_host(spec)
        .await
        .map_err(|e| format!("redundancy: cannot resolve {spec}: {e}"))?
        .next()
        .ok_or_else(|| format!("redundancy: {spec} has no address"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timing() -> Timing {
        Timing { heartbeat: Duration::from_secs(1), takeover: Duration::from_secs(6) }
    }

    struct Clock(Instant);
    impl Clock {
        fn at(&self, s: f64) -> Instant {
            self.0 + Duration::from_secs_f64(s)
        }
    }

    fn peer(c: &Clock, s: f64, node: &str, role: Role, epoch: u64, priority: PairPriority) -> PeerSeen {
        PeerSeen {
            at: c.at(s),
            node: node.into(),
            role,
            epoch,
            priority,
            ready: true,
            witness_ok: false,
            want_switch: false,
            project_rev: None,
            alarm_rev: None,
        }
    }

    fn primary(c: &Clock) -> Machine {
        Machine::new("a", PairPriority::Primary, timing(), 0, c.at(0.0))
    }
    fn secondary(c: &Clock) -> Machine {
        Machine::new("b", PairPriority::Secondary, timing(), 0, c.at(0.0))
    }

    #[test]
    fn alone_the_primary_goes_active_after_two_heartbeats_and_the_secondary_after_a_takeover_time() {
        let c = Clock(Instant::now());
        let mut a = primary(&c);
        assert_eq!(a.tick(c.at(1.9)), None);
        assert_eq!(a.tick(c.at(2.0)), Some(Change { role: Role::Active, epoch: 1, reason: "no_peer" }));
        let mut b = secondary(&c);
        assert_eq!(b.tick(c.at(5.9)), None);
        assert_eq!(b.tick(c.at(6.0)), Some(Change { role: Role::Active, epoch: 1, reason: "no_peer" }));
    }

    #[test]
    fn both_nodes_started_together_make_one_active_and_it_is_the_primary() {
        let c = Clock(Instant::now());
        let (mut a, mut b) = (primary(&c), secondary(&c));
        // each hears the other's first heartbeat, both still starting
        let to_a = peer(&c, 0.1, "b", Role::Starting, 0, PairPriority::Secondary);
        let to_b = peer(&c, 0.1, "a", Role::Starting, 0, PairPriority::Primary);
        assert_eq!(a.on_peer(c.at(0.1), to_a), Some(Change { role: Role::Active, epoch: 1, reason: "primary_first" }));
        assert_eq!(
            b.on_peer(c.at(0.1), to_b),
            Some(Change { role: Role::Standby, epoch: 0, reason: "peer_will_claim" })
        );
        // b then hears that a is active
        assert_eq!(b.on_peer(c.at(1.1), peer(&c, 1.1, "a", Role::Active, 1, PairPriority::Primary)), None);
        assert_eq!((a.role(), b.role()), (Role::Active, Role::Standby));
        assert_eq!(b.epoch(), 1, "the standby follows the active's epoch");
    }

    #[test]
    fn a_node_that_starts_beside_an_active_peer_stands_by_whatever_its_priority() {
        let c = Clock(Instant::now());
        let mut a = primary(&c);
        let ch = a.on_peer(c.at(0.2), peer(&c, 0.2, "b", Role::Active, 7, PairPriority::Secondary));
        assert_eq!(ch, Some(Change { role: Role::Standby, epoch: 7, reason: "peer_active" }), "no give-back by itself");
    }

    #[test]
    fn a_standby_takes_over_when_the_peer_has_been_silent_for_a_takeover_time_with_an_epoch_above_everything_seen() {
        let c = Clock(Instant::now());
        let mut b = secondary(&c);
        b.on_peer(c.at(0.1), peer(&c, 0.1, "a", Role::Active, 4, PairPriority::Primary));
        assert_eq!(b.role(), Role::Standby);
        for t in [1.0, 3.0, 6.0, 6.09] {
            assert_eq!(b.tick(c.at(t)), None, "t={t}: the peer's last heartbeat is only {} s old", t - 0.1);
        }
        assert_eq!(
            b.tick(c.at(6.1)),
            Some(Change { role: Role::Active, epoch: 5, reason: "peer_silent" }),
            "takeover_ms after the last heartbeat"
        );
    }

    #[test]
    fn a_heartbeat_resets_the_silence() {
        let c = Clock(Instant::now());
        let mut b = secondary(&c);
        b.on_peer(c.at(0.1), peer(&c, 0.1, "a", Role::Active, 1, PairPriority::Primary));
        for s in 1..=20 {
            let t = f64::from(s);
            b.on_peer(c.at(t), peer(&c, t, "a", Role::Active, 1, PairPriority::Primary));
            assert_eq!(b.tick(c.at(t + 5.0)), None);
        }
        assert_eq!(b.role(), Role::Standby);
    }

    #[test]
    fn a_split_heals_by_epoch_and_the_primary_wins_a_tie() {
        let c = Clock(Instant::now());
        // a (primary) was active at epoch 1; b took over during a cut at epoch 2; the cut heals
        let mut a = primary(&c);
        a.tick(c.at(2.0));
        assert_eq!((a.role(), a.epoch()), (Role::Active, 1));
        let ch = a.on_peer(c.at(20.0), peer(&c, 20.0, "b", Role::Active, 2, PairPriority::Secondary));
        assert_eq!(ch, Some(Change { role: Role::Standby, epoch: 2, reason: "peer_has_higher_epoch" }));
        // and the node with the higher epoch ignores the other's claim
        let mut b = secondary(&c);
        b.tick(c.at(6.0));
        b.on_peer(c.at(7.0), peer(&c, 7.0, "x", Role::Standby, 0, PairPriority::Primary));
        let mut b2 = Machine::new("b", PairPriority::Secondary, timing(), 5, c.at(0.0));
        b2.tick(c.at(6.0));
        assert_eq!(b2.epoch(), 6);
        assert_eq!(b2.on_peer(c.at(30.0), peer(&c, 30.0, "a", Role::Active, 1, PairPriority::Primary)), None);
        assert_eq!(b2.role(), Role::Active);
        // equal epochs: the primary stays, the secondary yields
        let mut p = Machine::new("a", PairPriority::Primary, timing(), 3, c.at(0.0));
        p.tick(c.at(2.0));
        assert_eq!(p.epoch(), 4);
        assert_eq!(p.on_peer(c.at(3.0), peer(&c, 3.0, "b", Role::Active, 4, PairPriority::Secondary)), None);
        let mut s = Machine::new("b", PairPriority::Secondary, timing(), 3, c.at(0.0));
        s.tick(c.at(6.0));
        assert_eq!(s.epoch(), 4);
        assert_eq!(
            s.on_peer(c.at(7.0), peer(&c, 7.0, "a", Role::Active, 4, PairPriority::Primary)),
            Some(Change { role: Role::Standby, epoch: 4, reason: "peer_has_higher_epoch" })
        );
    }

    #[test]
    fn two_nodes_both_configured_primary_still_settle_by_node_id() {
        let c = Clock(Instant::now());
        let mut a = Machine::new("a", PairPriority::Primary, timing(), 0, c.at(0.0));
        let mut b = Machine::new("b", PairPriority::Primary, timing(), 0, c.at(0.0));
        a.tick(c.at(2.0));
        b.tick(c.at(2.0));
        let to_a = a.on_peer(c.at(3.0), peer(&c, 3.0, "b", Role::Active, 1, PairPriority::Primary));
        let to_b = b.on_peer(c.at(3.0), peer(&c, 3.0, "a", Role::Active, 1, PairPriority::Primary));
        assert_eq!((to_a.map(|c| c.role), to_b.map(|c| c.role)), (Some(Role::Standby), None));
    }

    #[test]
    fn a_standby_that_sees_only_standbys_lets_the_primary_claim() {
        let c = Clock(Instant::now());
        let mut a = primary(&c);
        a.on_peer(c.at(0.1), peer(&c, 0.1, "b", Role::Active, 3, PairPriority::Secondary));
        assert_eq!(a.role(), Role::Standby);
        // b demoted itself (for example after a restart of its link): both stand by
        assert_eq!(
            a.on_peer(c.at(1.0), peer(&c, 1.0, "b", Role::Standby, 3, PairPriority::Secondary)),
            None,
            "not before two heartbeats"
        );
        assert_eq!(
            a.on_peer(c.at(2.2), peer(&c, 2.2, "b", Role::Standby, 3, PairPriority::Secondary)),
            Some(Change { role: Role::Active, epoch: 4, reason: "primary_first" })
        );
        // the secondary never claims against a living peer
        let mut b = secondary(&c);
        b.on_peer(c.at(0.1), peer(&c, 0.1, "a", Role::Standby, 0, PairPriority::Primary));
        for t in 1..30 {
            let t = f64::from(t);
            assert_eq!(b.on_peer(c.at(t), peer(&c, t, "a", Role::Standby, 0, PairPriority::Primary)), None, "t={t}");
        }
    }

    // ---- the machine with a witness

    fn lease(c: &Clock, node: &str, prio: PairPriority) -> Machine {
        Machine::new(node, prio, timing(), 0, c.at(0.0))
            .with_witness(Duration::from_secs(6), Some(Duration::from_secs(300)))
    }

    fn held(holder: &str, epoch: u64, remaining_ms: u64) -> Reply {
        Reply::Held { holder: Some(holder.into()), epoch, remaining_ms }
    }

    fn granted(epoch: u64) -> Reply {
        Reply::Granted { epoch, ttl_left_ms: 6000 }
    }

    fn down() -> Reply {
        Reply::Unreachable { why: "no answer".into() }
    }

    /// An active node whose lease was just granted at epoch 1.
    fn active_a(c: &Clock) -> Machine {
        let mut a = lease(c, "a", PairPriority::Primary);
        assert_eq!(a.next_call(c.at(0.0)), Some(Call::Claim));
        assert_eq!(
            a.on_reply(c.at(0.0), Call::Claim, &granted(1)),
            Some(Change { role: Role::Active, epoch: 1, reason: "claimed" })
        );
        a
    }

    #[test]
    fn the_primary_claims_at_once_and_the_secondary_reads_first_then_learns_who_holds_the_lease() {
        let c = Clock(Instant::now());
        let _a = active_a(&c);
        let mut b = lease(&c, "b", PairPriority::Secondary);
        assert_eq!(b.next_call(c.at(0.0)), Some(Call::Read), "the primary goes first");
        assert_eq!(b.next_call(c.at(0.5)), None, "one call a heartbeat");
        assert_eq!(b.next_call(c.at(1.0)), Some(Call::Read));
        assert_eq!(b.next_call(c.at(2.0)), Some(Call::Claim), "after two heartbeats the secondary may claim too");
        assert_eq!(
            b.on_reply(c.at(2.0), Call::Claim, &held("a", 1, 4000)),
            Some(Change { role: Role::Standby, epoch: 1, reason: "peer_holds_lease" })
        );
        assert_eq!(b.lease_holder(), Some((Some("a".into()), 1)));
    }

    #[test]
    fn an_unreachable_witness_keeps_a_starting_node_waiting() {
        let c = Clock(Instant::now());
        let mut a = lease(&c, "a", PairPriority::Primary);
        for t in 0..10 {
            let t = f64::from(t);
            if a.next_call(c.at(t)).is_some() {
                assert_eq!(a.on_reply(c.at(t), Call::Claim, &down()), None);
            }
            assert_eq!(a.tick(c.at(t)), None);
        }
        assert_eq!(a.role(), Role::Starting, "no lease, no polling");
        assert!(!a.witness_ok());
    }

    #[test]
    fn the_active_renews_every_heartbeat_and_stops_polling_before_its_lease_can_run_out() {
        let c = Clock(Instant::now());
        let mut a = active_a(&c);
        assert_eq!(a.fence_after(), Duration::from_secs(4), "ttl 6 s less two heartbeats");
        for t in 1..=3 {
            let t = f64::from(t);
            assert_eq!(a.next_call(c.at(t)), Some(Call::Renew));
            assert_eq!(a.on_reply(c.at(t), Call::Renew, &granted(1)), None);
        }
        // the witness goes away at t=3 (last renewal)
        for t in [4.0, 5.0, 6.0] {
            assert_eq!(a.next_call(c.at(t)), Some(Call::Renew));
            assert_eq!(a.on_reply(c.at(t), Call::Renew, &down()), None, "t={t}: inside the lease");
        }
        assert_eq!(a.tick(c.at(6.9)), None, "6.9: 3.9 s since the last renewal");
        assert_eq!(a.next_call(c.at(7.0)), Some(Call::Renew));
        assert_eq!(
            a.on_reply(c.at(7.0), Call::Renew, &down()),
            Some(Change { role: Role::Isolated, epoch: 1, reason: "lease_unrenewed" }),
            "four seconds after the last renewal: before the witness lets the peer claim (six)"
        );
    }

    #[test]
    fn a_witness_that_is_down_for_both_nodes_does_not_stop_the_active_one() {
        let c = Clock(Instant::now());
        let mut a = active_a(&c);
        // the standby says it cannot reach the witness either
        let mut p = peer(&c, 3.0, "b", Role::Standby, 1, PairPriority::Secondary);
        p.witness_ok = false;
        a.on_peer(c.at(3.0), p);
        for t in 1..=20 {
            let t = f64::from(t);
            // each heartbeat: the witness does not answer, and the standby says it cannot reach it either
            a.next_call(c.at(t));
            a.on_reply(c.at(t), Call::Renew, &down());
            let mut p = peer(&c, t, "b", Role::Standby, 1, PairPriority::Secondary);
            p.witness_ok = false;
            assert_eq!(a.on_peer(c.at(t), p), None, "t={t}");
        }
        assert_eq!(a.role(), Role::Active);
        // but when the standby can reach the witness and this node cannot, this node must stop
        let mut p = peer(&c, 21.0, "b", Role::Standby, 1, PairPriority::Secondary);
        p.witness_ok = true;
        assert_eq!(
            a.on_peer(c.at(21.0), p),
            Some(Change { role: Role::Isolated, epoch: 1, reason: "lease_unrenewed" })
        );
    }

    #[test]
    fn a_renewal_that_names_another_holder_makes_the_node_stand_by_at_once() {
        let c = Clock(Instant::now());
        let mut a = active_a(&c);
        a.next_call(c.at(1.0));
        assert_eq!(
            a.on_reply(c.at(1.0), Call::Renew, &held("b", 2, 5000)),
            Some(Change { role: Role::Standby, epoch: 2, reason: "lease_lost" })
        );
    }

    #[test]
    fn a_standby_claims_only_when_the_lease_is_free_the_peer_is_not_active_and_the_witness_has_been_back_a_while() {
        let c = Clock(Instant::now());
        let mut b = lease(&c, "b", PairPriority::Secondary);
        b.next_call(c.at(0.0));
        b.on_reply(c.at(0.0), Call::Read, &held("a", 1, 3000)); // a holds it until t=3
                                                                // the holder's lease is still running: only reads
        assert_eq!(b.role(), Role::Standby);
        assert_eq!(b.next_call(c.at(1.0)), Some(Call::Read));
        b.on_reply(c.at(1.0), Call::Read, &held("a", 1, 2000));
        // a's lease ran out (t=3) but its heartbeat says it is active: no claim
        b.on_peer(c.at(3.5), peer(&c, 3.5, "a", Role::Active, 1, PairPriority::Primary));
        assert_eq!(b.next_call(c.at(4.0)), Some(Call::Read));
        b.on_reply(c.at(4.0), Call::Read, &held("a", 1, 0));
        // a goes quiet; once the peer is silent for a takeover time the claim is allowed
        assert_eq!(b.next_call(c.at(5.0)), Some(Call::Read), "a's last heartbeat is only 1.5 s old");
        b.on_reply(c.at(5.0), Call::Read, &held("a", 1, 0));
        assert_eq!(b.next_call(c.at(10.0)), Some(Call::Claim));
        assert_eq!(
            b.on_reply(c.at(10.0), Call::Claim, &granted(2)),
            Some(Change { role: Role::Active, epoch: 2, reason: "takeover" })
        );
    }

    #[test]
    fn after_the_witness_was_out_of_reach_a_standby_waits_two_heartbeats_before_it_claims() {
        let c = Clock(Instant::now());
        let mut b = lease(&c, "b", PairPriority::Secondary);
        b.next_call(c.at(0.0));
        b.on_reply(c.at(0.0), Call::Read, &held("a", 1, 100));
        b.next_call(c.at(1.0));
        b.on_reply(c.at(1.0), Call::Read, &down());
        // the witness answers again, and the lease is free; the active may be renewing in this very moment
        b.next_call(c.at(20.0));
        b.on_reply(c.at(20.0), Call::Read, &Reply::Held { holder: None, epoch: 1, remaining_ms: 0 });
        assert_eq!(b.next_call(c.at(21.0)), Some(Call::Read), "one heartbeat after it came back: not yet");
        b.on_reply(c.at(21.0), Call::Read, &Reply::Held { holder: None, epoch: 1, remaining_ms: 0 });
        assert_eq!(b.next_call(c.at(22.0)), Some(Call::Claim), "two heartbeats after: now");
    }

    #[test]
    fn the_fence_follows_the_lease_and_is_shut_to_a_node_that_is_not_active() {
        let c = Clock(Instant::now());
        // without a witness an active node polls without a deadline, a standby never
        let mut n = primary(&c);
        assert_eq!(n.poll_until(c.at(0.0)), PollUntil::Closed);
        n.tick(c.at(2.0));
        assert_eq!(n.poll_until(c.at(2.0)), PollUntil::Open);
        // with a witness the deadline is the last renewal plus the time the lease may go unrenewed
        let mut a = active_a(&c);
        assert_eq!(a.poll_until(c.at(0.5)), PollUntil::Until(c.at(4.0)));
        a.next_call(c.at(1.0));
        a.on_reply(c.at(1.0), Call::Renew, &granted(1));
        assert_eq!(a.poll_until(c.at(1.5)), PollUntil::Until(c.at(5.0)), "every renewal moves it on");
        a.next_call(c.at(2.0));
        a.on_reply(c.at(2.0), Call::Renew, &down());
        assert_eq!(a.poll_until(c.at(2.5)), PollUntil::Until(c.at(5.0)), "a failed renewal does not");
        // a node that has not got its lease, or lost it, is shut
        let b = lease(&c, "b", PairPriority::Secondary);
        assert_eq!(b.poll_until(c.at(0.0)), PollUntil::Closed);
        // the witness is down for the peer too: nobody can claim the lease, the fence stays open
        let mut blind = peer(&c, 2.6, "b", Role::Standby, 1, PairPriority::Secondary);
        blind.witness_ok = false;
        a.on_peer(c.at(2.6), blind);
        assert_eq!(a.poll_until(c.at(2.7)), PollUntil::Open);
        a.next_call(c.at(3.0));
        a.on_reply(c.at(3.0), Call::Renew, &held("b", 2, 5000));
        assert_eq!(a.poll_until(c.at(3.1)), PollUntil::Closed);
    }

    #[test]
    fn a_planned_hand_over_stops_the_node_and_it_does_not_claim_the_lease_back() {
        let c = Clock(Instant::now());
        let mut a = active_a(&c);
        a.on_peer(c.at(1.0), peer(&c, 1.0, "b", Role::Standby, 1, PairPriority::Secondary));
        assert_eq!(
            a.yield_now(c.at(1.0), "switchover"),
            Some(Change { role: Role::Standby, epoch: 1, reason: "switchover" })
        );
        // the lease is released; a reads that it is free but is held off for three takeover times
        a.next_call(c.at(2.0));
        a.on_reply(c.at(2.0), Call::Read, &Reply::Held { holder: None, epoch: 1, remaining_ms: 0 });
        for t in [3.0, 4.0, 10.0, 18.0] {
            assert_eq!(a.next_call(c.at(t)), Some(Call::Read), "t={t}: held off");
            a.on_reply(c.at(t), Call::Read, &Reply::Held { holder: None, epoch: 1, remaining_ms: 0 });
        }
        assert_eq!(a.next_call(c.at(20.0)), Some(Call::Claim), "after 18 s from the hand-over");
        // only an active node can hand over
        let mut b = lease(&c, "b", PairPriority::Secondary);
        assert_eq!(b.yield_now(c.at(1.0), "switchover"), None);
    }

    #[test]
    fn the_primary_asks_for_the_duty_back_after_a_while_and_the_active_secondary_hands_over() {
        let c = Clock(Instant::now());
        // the primary stands by beside an active, ready secondary
        let mut a = lease(&c, "a", PairPriority::Primary);
        a.next_call(c.at(0.0));
        a.on_reply(c.at(0.0), Call::Read, &held("b", 3, 5000));
        assert_eq!(a.role(), Role::Standby);
        a.on_peer(c.at(0.5), peer(&c, 0.5, "b", Role::Active, 3, PairPriority::Secondary));
        assert!(!a.want_switch(c.at(100.0)));
        for t in 1..300 {
            let t = f64::from(t);
            a.on_peer(c.at(t), peer(&c, t, "b", Role::Active, 3, PairPriority::Secondary));
        }
        assert!(!a.want_switch(c.at(299.0)), "not yet five minutes since the first heartbeat");
        a.on_peer(c.at(301.0), peer(&c, 301.0, "b", Role::Active, 3, PairPriority::Secondary));
        assert!(a.want_switch(c.at(301.0)), "five minutes ready beside the active secondary");
        // the secondary, active, sees the request and hands over
        let mut b = lease(&c, "b", PairPriority::Secondary);
        b.next_call(c.at(0.0));
        b.on_reply(c.at(0.0), Call::Read, &Reply::Held { holder: None, epoch: 2, remaining_ms: 0 });
        b.next_call(c.at(2.0));
        b.on_reply(c.at(2.0), Call::Claim, &granted(3));
        let mut ask = peer(&c, 302.0, "a", Role::Standby, 3, PairPriority::Primary);
        ask.want_switch = true;
        assert_eq!(b.on_peer(c.at(302.0), ask), Some(Change { role: Role::Standby, epoch: 3, reason: "giveback" }));
        // the primary does not ask a secondary that is not active, or without give_back
        let mut p =
            Machine::new("a", PairPriority::Primary, timing(), 0, c.at(0.0)).with_witness(Duration::from_secs(6), None);
        p.next_call(c.at(0.0));
        p.on_reply(c.at(0.0), Call::Read, &held("b", 3, 5000));
        for t in 1..400 {
            let t = f64::from(t);
            p.on_peer(c.at(t), peer(&c, t, "b", Role::Active, 3, PairPriority::Secondary));
        }
        assert!(!p.want_switch(c.at(400.0)), "give_back manual");
    }

    #[test]
    fn two_actives_after_a_witness_outage_settle_by_epoch_as_well() {
        let c = Clock(Instant::now());
        let mut a = active_a(&c);
        let mut p = peer(&c, 5.0, "b", Role::Active, 2, PairPriority::Secondary);
        p.witness_ok = true;
        assert_eq!(
            a.on_peer(c.at(5.0), p),
            Some(Change { role: Role::Standby, epoch: 2, reason: "peer_has_higher_epoch" })
        );
    }

    #[test]
    fn a_heartbeat_is_signed_and_a_forgery_a_wrong_key_and_garbage_are_refused() {
        let w = Wire {
            v: 1,
            pair: "plant-a".into(),
            node: "a".into(),
            boot: 9,
            seq: 3,
            role: Role::Active,
            epoch: 7,
            priority: PairPriority::Primary,
            ready: true,
            version: "1.0.1".into(),
            witness_ok: false,
            want_switch: false,
            project_rev: None,
            alarm_rev: None,
        };
        let dg = w.encode(b"secret");
        assert_eq!(Wire::decode(&dg, b"secret"), Ok(w.clone()));
        assert_eq!(Wire::decode(&dg, b"other"), Err(WireError::BadMac));
        let mut forged = dg.clone();
        let at = forged.iter().position(|b| *b == b'7').unwrap();
        forged[at] = b'8';
        assert_eq!(Wire::decode(&forged, b"secret"), Err(WireError::BadMac), "a changed epoch");
        for garbage in [&b""[..], b"not json", b"{}\nzz", b"{}\n", b"\n"] {
            assert!(Wire::decode(garbage, b"secret").is_err(), "{garbage:?}");
        }
    }

    #[test]
    fn the_epoch_survives_a_restart_and_a_missing_file_is_zero() {
        let dir = std::env::temp_dir().join(format!("opencap-pair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let f = epoch_file(&dir, "plant-a");
        assert_eq!(read_epoch(&f), 0);
        write_epoch(&f, 12);
        assert_eq!(read_epoch(&f), 12);
        std::fs::write(&f, "garbage").unwrap();
        assert_eq!(read_epoch(&f), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
