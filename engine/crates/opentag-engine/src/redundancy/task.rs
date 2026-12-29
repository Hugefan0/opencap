//! The task of a pair. It sends the heartbeat, hears the peer, asks the witness and hands all of it to the [`Machine`]; what the
//! machine decides it saves, shows, and tells the node.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentag_core::config::redundancy::PairPriority;
use opentag_core::sync::lock;
use opentag_core::time::{Digits, Timestamp};
use opentag_core::worker::{fence_in, Fence};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tracing::{info, warn};

use super::copy::{alarm_revision, Mirror, RevisionCache, Source, SyncHooks};
use super::epoch::EpochFile;
use super::link::Tls;
use super::machine::{Change, Machine, PeerSeen, PollUntil, Role, Timing};
use super::wire::{self, open, seal, Heartbeat, Member, WireError};
use super::witness::{Call, Reply, Witness};
use super::{Command, RoleInfo, Status};

/// How long after a failed copy the same revision is tried again.
const PROJECT_RETRY: Duration = Duration::from_secs(30);
const ALARMS_RETRY: Duration = Duration::from_secs(10);
/// How often a standby looks whether the active node lets it in over TLS, though there may be nothing to copy: a certificate that ran
/// out is known before the project changes. After a failure sooner.
const LINK_AGAIN: Duration = Duration::from_secs(3600);
const LINK_RETRY: Duration = Duration::from_secs(30);
/// A planned hand-over releases the lease after this time even when the node has not said that it stopped polling: the peer
/// must not wait for ever.
const RELEASE_ANYWAY: Duration = Duration::from_secs(15);

/// The pair of this node, ready to run.
pub(super) struct Task {
    pub me: Member,
    pub version: String,
    pub priority: PairPriority,
    pub timing: Timing,
    pub socket: UdpSocket,
    /// The peer as the configuration names it, and its address when it was last looked up.
    pub peer: String,
    pub peer_addr: SocketAddr,
    pub witness: Option<Arc<dyn Witness>>,
    pub machine: Machine,
    pub epochs: EpochFile,
    pub sync: Option<SyncHooks>,
    /// `None`: copies are made without it.
    pub tls: Option<Tls>,
    pub fence: Fence,
    pub status: Arc<Mutex<Status>>,
    pub role: watch::Sender<RoleInfo>,
    pub commands: mpsc::Receiver<Command>,
    pub deactivated: Arc<Notify>,
}

impl Task {
    pub async fn run(self) {
        let now = Instant::now();
        let (tell, told) = mpsc::channel(8);
        let saved_epoch = self.machine.epoch();
        let mut running = Running {
            pair: self,
            boot: rand::random(),
            seq: 0,
            last_seen: None,
            next_beat: now,
            role_since: now,
            saved_epoch,
            asking: false,
            release: None,
            revisions: RevisionCache::default(),
            project: Mirror::new(PROJECT_RETRY),
            alarms: Mirror::new(ALARMS_RETRY),
            apart: false,
            trying: false,
            next_try: now,
            tell,
            told,
            buf: vec![0; wire::DATAGRAM],
        };
        loop {
            running.turn().await;
        }
    }
}

/// What the task waits for.
enum Event {
    /// A datagram of so many bytes.
    Datagram(usize, SocketAddr),
    /// Nothing came for a part of a heartbeat.
    Quiet,
    /// The witness answered a call.
    Answer(Call, Reply),
    /// A copy from the active node has ended, with the revision or the reason.
    Copied(What, Result<String, String>),
    Command(Command),
    /// The node has stopped polling after it was told to stand by.
    Deactivated,
}

#[derive(Clone, Copy)]
enum What {
    Project,
    Alarms,
    /// Nothing: only whether it could be.
    Link,
}

/// After a planned hand-over: the lease to give up once the node has stopped polling.
struct Release {
    epoch: u64,
    /// By when at the latest.
    latest: Instant,
    stopped: bool,
}

struct Running {
    pair: Task,
    /// With `seq` it tells the heartbeats of this start from those of an earlier one.
    boot: u64,
    seq: u64,
    /// `boot` and `seq` of the peer's last heartbeat.
    last_seen: Option<(u64, u64)>,
    next_beat: Instant,
    role_since: Instant,
    /// The epoch in the file.
    saved_epoch: u64,
    /// A call to the witness is under way. There is one at a time: the lease is released after the answer to the last renewal,
    /// and no call takes the answer of another.
    asking: bool,
    release: Option<Release>,
    revisions: RevisionCache,
    project: Mirror,
    alarms: Mirror,
    /// One node copies over TLS and the other does not, so nothing is copied.
    apart: bool,
    /// The connection over TLS is being tried out, and when it is to be the next time.
    trying: bool,
    next_try: Instant,
    /// What the calls and the copies, on tasks of their own, have to say.
    tell: mpsc::Sender<Event>,
    told: mpsc::Receiver<Event>,
    buf: Vec<u8>,
}

impl Running {
    async fn turn(&mut self) {
        self.beat().await;
        self.ask_the_witness();
        let event = self.next().await;
        let change = self.handle(event).or_else(|| self.pair.machine.tick(Instant::now()));
        self.copy_from_the_active_node();
        self.save_the_epoch();
        if let Some(change) = change {
            self.role_changed(&change);
        }
        self.set_the_fence();
        self.show();
    }

    /// Send the heartbeat when it is due.
    async fn beat(&mut self) {
        let now = Instant::now();
        if now < self.next_beat {
            return;
        }
        self.next_beat = now + self.pair.timing.heartbeat;
        if let Some(sync) = &self.pair.sync {
            self.project.ours = self.revisions.revision(&sync.dir);
            self.alarms.ours = sync.alarms.as_ref().map(|alarms| alarm_revision(&(alarms.snapshot)()));
            lock(&self.pair.status).project_rev = self.project.ours.clone();
        }
        self.seq += 1;
        let Task { me, machine, .. } = &self.pair;
        let beat = Heartbeat {
            v: wire::VERSION,
            pair: me.pair.clone(),
            node: me.node.clone(),
            boot: self.boot,
            seq: self.seq,
            role: machine.role(),
            epoch: machine.epoch(),
            priority: self.pair.priority,
            // a node that runs its pair can take over: nothing makes it say otherwise yet
            ready: true,
            version: self.pair.version.clone(),
            witness_ok: machine.witness_ok(),
            want_switch: machine.want_switch(now),
            project_rev: self.project.ours.clone(),
            alarm_rev: self.alarms.ours.clone(),
            tls: self.pair.tls.is_some(),
        };
        match self.pair.socket.send_to(&seal(&beat, &me.secret), self.pair.peer_addr).await {
            Ok(_) => lock(&self.pair.status).sent += 1,
            Err(e) => {
                warn!(peer = %self.pair.peer, error = %e, "pair.send_failed");
                // a name that moved: look it up again for the next one
                if let Ok(addr) = wire::resolve("", &self.pair.peer).await {
                    self.pair.peer_addr = addr;
                }
            }
        }
    }

    /// Make the call the machine wants, on a task of its own: a witness that does not answer must not stop the heartbeat.
    fn ask_the_witness(&mut self) {
        let Some(witness) = self.pair.witness.as_ref().filter(|_| !self.asking) else { return };
        let now = Instant::now();
        let (call, epoch) = if let Some(release) = self.release.take_if(|r| r.stopped || now >= r.latest) {
            (Call::Release, release.epoch)
        } else if let Some(call) = self.pair.machine.next_call(now) {
            (call, self.pair.machine.epoch())
        } else {
            return;
        };
        self.asking = true;
        let (witness, tell, ttl) = (witness.clone(), self.tell.clone(), self.pair.timing.takeover);
        tokio::spawn(async move {
            let reply = witness.call(call, epoch, ttl).await;
            let _ = tell.send(Event::Answer(call, reply)).await;
        });
    }

    async fn next(&mut self) -> Event {
        let step = (self.pair.timing.heartbeat / 4).max(Duration::from_millis(25));
        tokio::select! {
            got = tokio::time::timeout(step, self.pair.socket.recv_from(&mut self.buf)) => match got {
                Ok(Ok((n, from))) => Event::Datagram(n, from),
                Ok(Err(e)) => {
                    warn!(error = %e, "pair.receive_failed");
                    tokio::time::sleep(step).await;
                    Event::Quiet
                }
                Err(_) => Event::Quiet,
            },
            Some(event) = self.told.recv() => event,
            Some(command) = self.pair.commands.recv() => Event::Command(command),
            () = self.pair.deactivated.notified() => Event::Deactivated,
        }
    }

    fn handle(&mut self, event: Event) -> Option<Change> {
        match event {
            Event::Datagram(n, from) => return self.heard(n, from),
            Event::Answer(call, reply) => {
                self.asking = false;
                if let Reply::Unreachable { why } = &reply {
                    if self.pair.machine.witness_ok() {
                        warn!(why = %why, "pair.witness_unreachable");
                    }
                }
                return self.pair.machine.on_reply(Instant::now(), call, &reply);
            }
            Event::Command(Command::Switchover { who, reply }) => return self.switch_over(&who, reply),
            Event::Copied(what, result) => self.copied(what, result),
            Event::Deactivated => {
                if let Some(release) = &mut self.release {
                    release.stopped = true;
                }
            }
            Event::Quiet => {}
        }
        None
    }

    /// The first `n` bytes of the buffer came from `from`.
    fn heard(&mut self, n: usize, from: SocketAddr) -> Option<Change> {
        let me = &self.pair.me;
        let mut status = lock(&self.pair.status);
        let beat = match open::<Heartbeat>(&self.buf[..n], &me.secret) {
            Ok(beat) => beat,
            Err(e) => {
                status.rejected_bad_mac += 1;
                if e == WireError::BadMac {
                    warn!(from = %from, "pair.bad_mac");
                }
                return None;
            }
        };
        if beat.pair != me.pair || beat.node == me.node {
            status.rejected_other_pair += 1;
            return None;
        }
        if beat.v != wire::VERSION {
            warn!(version = beat.v, "pair.version_mismatch");
            return None;
        }
        if self.last_seen.is_some_and(|(boot, seq)| boot == beat.boot && beat.seq <= seq) {
            status.rejected_replayed += 1;
            return None;
        }
        status.received += 1;
        drop(status);
        self.last_seen = Some((beat.boot, beat.seq));
        self.compare_tls(&beat);
        let now = Instant::now();
        self.pair.machine.on_peer(now, beat.seen(now))
    }

    /// The heartbeat says whether the other node copies over TLS. When only one of the two does, nothing is copied until they agree.
    fn compare_tls(&mut self, beat: &Heartbeat) {
        let here = self.pair.tls.is_some();
        // a node that copies nothing names no project
        let apart = self.pair.sync.is_some() && beat.project_rev.is_some() && here != beat.tls;
        let mut status = lock(&self.pair.status);
        status.peer_tls = Some(beat.tls);
        if apart == self.apart {
            return;
        }
        self.apart = apart;
        self.next_try = Instant::now();
        status.tls_error = apart.then(|| not_the_same(here));
        if apart {
            warn!(peer = %beat.node, here, "pair.tls_mismatch");
        }
    }

    /// An operator wants the peer to take over.
    fn switch_over(&mut self, who: &str, reply: oneshot::Sender<Result<(), String>>) -> Option<Change> {
        let now = Instant::now();
        let machine = &mut self.pair.machine;
        let refused = if self.pair.witness.is_none() {
            Some("a switchover needs a witness (witness.kind host or mqtt)".to_string())
        } else if machine.role() != Role::Active {
            Some(format!("this node is {}, not active: ask the active node", machine.role().as_str()))
        } else if !machine.peer().is_some_and(|p| p.ready && is_up(p, now, self.pair.timing)) {
            Some("the peer is not up and ready to take over".to_string())
        } else {
            None
        };
        if let Some(why) = refused {
            let _ = reply.send(Err(why));
            return None;
        }
        let change = machine.yield_now(now, "switchover");
        info!(who = %who, "pair.switchover_requested");
        let _ = reply.send(Ok(()));
        change
    }

    /// A standby whose project or alarm state is not that of the active node fetches it.
    fn copy_from_the_active_node(&mut self) {
        let now = Instant::now();
        let machine = &self.pair.machine;
        let (Some(sync), Some(peer)) = (&self.pair.sync, machine.peer()) else { return };
        // the active node may have repaired its own project: then the standby has nothing to complain of any more
        if self.project.ours.is_some() && self.project.ours == peer.project_rev {
            lock(&self.pair.status).project_sync_error = None;
        }
        if machine.role() == Role::Active || peer.role != Role::Active || !is_up(peer, now, self.pair.timing) {
            return;
        }
        if self.apart {
            if self.project.ours != peer.project_rev {
                lock(&self.pair.status).project_sync_error = Some(not_the_same(self.pair.tls.is_some()));
            }
            return;
        }
        let source = || Source { addr: self.pair.peer_addr, me: self.pair.me.clone(), tls: self.pair.tls.clone() };
        if self.pair.tls.is_some() && !self.trying && now >= self.next_try {
            self.trying = true;
            let source = source();
            tell_the_end(&self.tell, What::Link, async move { source.try_out().await.map(|()| String::new()) });
        }
        if self.project.begin(peer.project_rev.as_deref(), now) {
            let (source, apply) = (source(), sync.apply.clone());
            tell_the_end(&self.tell, What::Project, async move {
                let (revision, bundle) = source.project().await?;
                apply(bundle).await?;
                Ok(revision)
            });
        }
        if let Some(alarms) = &sync.alarms {
            if self.alarms.begin(peer.alarm_rev.as_deref(), now) {
                let (source, apply) = (source(), alarms.apply.clone());
                tell_the_end(&self.tell, What::Alarms, async move {
                    let (revision, records) = source.alarms().await?;
                    apply(records)?;
                    Ok(revision)
                });
            }
        }
    }

    fn copied(&mut self, what: What, result: Result<String, String>) {
        let status = &mut *lock(&self.pair.status);
        let (mirror, at, error, count) = match what {
            What::Project => (
                &mut self.project,
                &mut status.project_synced_at,
                &mut status.project_sync_error,
                &mut status.project_syncs,
            ),
            What::Alarms => {
                (&mut self.alarms, &mut status.alarm_synced_at, &mut status.alarm_sync_error, &mut status.alarm_syncs)
            }
            What::Link => {
                self.trying = false;
                self.next_try = Instant::now() + if result.is_ok() { LINK_AGAIN } else { LINK_RETRY };
                if let Err(e) = result {
                    warn!(error = %e, "pair.link_failed");
                }
                return;
            }
        };
        mirror.end(&result, Instant::now());
        if result.is_err() {
            // whether that was the connection, and when it is good again, is not left to the next change of the project
            self.next_try = self.next_try.min(Instant::now() + LINK_RETRY);
        }
        match (&result, what) {
            (Ok(_), _) => {
                *at = Some(Timestamp::now().rfc3339(Digits::Secs));
                *count += 1;
            }
            (Err(e), What::Alarms) => warn!(error = %e, "pair.alarm_sync_failed"),
            (Err(e), _) => warn!(error = %e, "pair.project_sync_failed"),
        }
        *error = result.err();
        status.project_rev = self.project.ours.clone();
    }

    /// The epoch of a standby too: after a restart it goes on from what it has seen, so a node that then starts alone does not
    /// take an epoch the other one has had. Saved before anybody is told of it.
    fn save_the_epoch(&mut self) {
        let epoch = self.pair.machine.epoch();
        if epoch == self.saved_epoch {
            return;
        }
        self.saved_epoch = epoch;
        if let Err(e) = self.pair.epochs.save(epoch) {
            warn!(path = %self.pair.epochs.path().display(), error = %e, "pair.epoch_not_saved");
        }
    }

    fn role_changed(&mut self, change: &Change) {
        let now = Instant::now();
        self.role_since = now;
        self.release = matches!(change.reason, "switchover" | "giveback").then(|| Release {
            epoch: change.epoch,
            latest: now + RELEASE_ANYWAY,
            stopped: false,
        });
        let mut status = lock(&self.pair.status);
        status.reason = change.reason.to_string();
        let event = match (change.role, change.reason) {
            (Role::Active, _) => {
                status.takeovers += 1;
                "pair.takeover"
            }
            (Role::Isolated, _) => "pair.isolated",
            (Role::Standby, "peer_has_higher_epoch" | "lease_lost") => {
                status.demotions += 1;
                "pair.demoted"
            }
            (Role::Standby, "switchover" | "giveback") => {
                status.switchovers += 1;
                "pair.switchover"
            }
            _ => "pair.standby",
        };
        drop(status);
        info!(role = change.role.as_str(), epoch = change.epoch, reason = change.reason, event, "pair.role_changed");
        // tell the peer at once
        self.next_beat = now;
        self.next_try = now;
        let _ = self.pair.role.send(RoleInfo { role: change.role, epoch: change.epoch });
    }

    /// The channel workers send nothing once the lease may have run out.
    fn set_the_fence(&self) {
        let until = match self.pair.machine.poll_until(Instant::now()) {
            PollUntil::Open => u64::MAX,
            PollUntil::Until(end) => fence_in(end.saturating_duration_since(Instant::now())),
            PollUntil::Closed => 0,
        };
        self.pair.fence.store(until, Relaxed);
    }

    fn show(&self) {
        let now = Instant::now();
        let machine = &self.pair.machine;
        let mut status = lock(&self.pair.status);
        status.role = Some(machine.role());
        status.epoch = machine.epoch();
        status.since_ms = now.duration_since(self.role_since).as_millis() as u64;
        status.witness_ok = machine.witness_ok();
        status.lease_holder = machine.lease_holder().and_then(|(holder, _)| holder);
        if let Some(peer) = machine.peer() {
            status.peer_node = Some(peer.node.clone());
            status.peer_role = Some(peer.role);
            status.peer_epoch = Some(peer.epoch);
            status.peer_silent_for_ms = Some(now.duration_since(peer.at).as_millis() as u64);
            status.peer_up = is_up(peer, now, self.pair.timing);
        }
    }
}

/// Why nothing is copied when only one node has TLS on; `here`: this one.
fn not_the_same(here: bool) -> String {
    let (on, off) = if here { ("this node", "the other one") } else { ("the other node", "this one") };
    format!("redundancy.tls is on at {on} and off at {off}: nothing is copied until both have it")
}

/// The peer was heard within a takeover time.
fn is_up(peer: &PeerSeen, now: Instant, timing: Timing) -> bool {
    now.duration_since(peer.at) < timing.takeover
}

/// Run a copy on a task of its own and tell how it ended.
fn tell_the_end(
    tell: &mpsc::Sender<Event>,
    what: What,
    copy: impl Future<Output = Result<String, String>> + Send + 'static,
) {
    let tell = tell.clone();
    tokio::spawn(async move {
        let result = copy.await;
        let _ = tell.send(Event::Copied(what, result)).await;
    });
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use opentag_testkit::wait::eventually;
    use tokio::sync::Semaphore;

    use super::super::witness::{LeaseTable, Request};
    use super::*;

    /// A witness that answers a call only when the test lets it.
    struct SlowWitness {
        node: String,
        table: Mutex<LeaseTable>,
        /// One permit is one answer.
        answers: Semaphore,
        /// The calls that have come, and how many of them wait for their answer.
        calls: Mutex<Vec<Call>>,
        waiting: Mutex<usize>,
    }

    #[async_trait]
    impl Witness for SlowWitness {
        async fn call(&self, call: Call, epoch: u64, ttl: Duration) -> Reply {
            lock(&self.calls).push(call);
            *lock(&self.waiting) += 1;
            assert_eq!(*lock(&self.waiting), 1, "{call:?} while another call is under way");
            let (v, node, pair) = (wire::VERSION, self.node.clone(), "p".to_string());
            let request = Request { v, pair, call, node, epoch, ttl_ms: ttl.as_millis() as u64, nonce: 0 };
            let reply = lock(&self.table).apply(Instant::now(), &request).0;
            self.answers.acquire().await.expect("never closed").forget();
            *lock(&self.waiting) -= 1;
            reply
        }
    }

    /// A standby's epoch is the active's. It is kept over a restart too: a node that starts alone would otherwise take an epoch that
    /// the other node has had.
    #[tokio::test]
    async fn the_epoch_a_standby_has_seen_survives_its_restart() {
        let folder = std::env::temp_dir().join(format!("opentag-pair-epoch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let timing = Timing { heartbeat: Duration::from_millis(100), takeover: Duration::from_secs(60) };
        let (node, peer) =
            (UdpSocket::bind("127.0.0.1:0").await.unwrap(), UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (node_addr, peer_addr) = (node.local_addr().unwrap(), peer.local_addr().unwrap());
        let epochs = || EpochFile::new(&folder, "redundancy", "p");
        epochs().save(1).unwrap();
        let (role_tx, mut role) = watch::channel(RoleInfo { role: Role::Starting, epoch: 0 });
        let (_commands, command_rx) = mpsc::channel(4);
        let task = Task {
            me: Member { pair: "p".into(), node: "a".into(), secret: b"secret".to_vec() },
            version: "test".into(),
            priority: PairPriority::Primary,
            timing,
            socket: node,
            peer: peer_addr.to_string(),
            peer_addr,
            witness: None,
            machine: Machine::new("a", PairPriority::Primary, timing, 1, Instant::now()),
            epochs: epochs(),
            sync: None,
            tls: None,
            fence: Fence::default(),
            status: Arc::default(),
            role: role_tx,
            commands: command_rx,
            deactivated: Arc::new(Notify::new()),
        };
        let task = tokio::spawn(task.run());
        let beat = |seq: u64, epoch: u64| Heartbeat {
            v: wire::VERSION,
            pair: "p".into(),
            node: "b".into(),
            boot: 1,
            seq,
            role: Role::Active,
            epoch,
            priority: PairPriority::Secondary,
            ready: true,
            version: "test".into(),
            witness_ok: false,
            want_switch: false,
            project_rev: None,
            alarm_rev: None,
            tls: false,
        };
        peer.send_to(&seal(&beat(1, 2), b"secret"), node_addr).await.unwrap();
        role.wait_for(|r| r.role == Role::Standby).await.unwrap();
        eventually("the epoch of the active to be saved", 10, || epochs().read() == 2).await;
        // it moves on while this node stands by, with no change of role
        peer.send_to(&seal(&beat(2, 7), b"secret"), node_addr).await.unwrap();
        eventually("the next one to be saved", 10, || epochs().read() == 7).await;
        assert_eq!(role.borrow().role, Role::Standby);
        task.abort();
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[tokio::test]
    async fn a_switchover_during_a_renewal_hands_over_and_the_lease_is_released_after_the_answer() {
        let folder = std::env::temp_dir().join(format!("opentag-pair-task-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let timing = Timing { heartbeat: Duration::from_millis(100), takeover: Duration::from_secs(60) };
        let (node, peer) =
            (UdpSocket::bind("127.0.0.1:0").await.unwrap(), UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (node_addr, peer_addr) = (node.local_addr().unwrap(), peer.local_addr().unwrap());
        let member = |node: &str| Member { pair: "p".into(), node: node.into(), secret: b"secret".to_vec() };
        let witness = Arc::new(SlowWitness {
            node: "a".into(),
            table: Mutex::new(LeaseTable::default()),
            answers: Semaphore::new(1),
            calls: Mutex::default(),
            waiting: Mutex::default(),
        });
        let (role_tx, mut role) = watch::channel(RoleInfo { role: Role::Starting, epoch: 0 });
        let (commands, command_rx) = mpsc::channel(4);
        let deactivated = Arc::new(Notify::new());
        let task = Task {
            me: member("a"),
            version: "test".into(),
            priority: PairPriority::Primary,
            timing,
            socket: node,
            peer: peer_addr.to_string(),
            peer_addr,
            witness: Some(witness.clone()),
            machine: Machine::new("a", PairPriority::Primary, timing, 0, Instant::now())
                .with_witness(timing.takeover, None),
            epochs: EpochFile::new(&folder, "redundancy", "p"),
            sync: None,
            tls: None,
            fence: Fence::default(),
            status: Arc::default(),
            role: role_tx,
            commands: command_rx,
            deactivated: deactivated.clone(),
        };
        let task = tokio::spawn(task.run());
        // the claim is answered; the renewal that follows is not
        role.wait_for(|r| r.role == Role::Active).await.unwrap();
        eventually("a renewal to be under way", 10, || lock(&witness.calls).last() == Some(&Call::Renew)).await;
        let beat = Heartbeat {
            v: wire::VERSION,
            pair: "p".into(),
            node: "b".into(),
            boot: 1,
            seq: 1,
            role: Role::Standby,
            epoch: 1,
            priority: PairPriority::Secondary,
            ready: true,
            version: "test".into(),
            witness_ok: true,
            want_switch: false,
            project_rev: None,
            alarm_rev: None,
            tls: false,
        };
        // a switchover needs a peer that is up: asked again until its heartbeat has been heard
        loop {
            peer.send_to(&seal(&beat, b"secret"), node_addr).await.unwrap();
            let (reply, answer) = oneshot::channel();
            commands.send(Command::Switchover { who: "ada".into(), reply }).await.unwrap();
            if answer.await.unwrap().is_ok() {
                break;
            }
        }
        role.wait_for(|r| r.role == Role::Standby).await.unwrap();
        deactivated.notify_one();
        let before = lock(&witness.calls).len();
        // the node has stopped, the renewal is granted: it stays the standby, and only now gives the lease up
        witness.answers.add_permits(1);
        eventually("the lease to be released", 10, || lock(&witness.calls).last() == Some(&Call::Release)).await;
        assert_eq!(lock(&witness.calls).len(), before + 1, "{:?}", lock(&witness.calls));
        witness.answers.add_permits(1000);
        eventually("the node to look who holds the lease", 10, || lock(&witness.calls).last() == Some(&Call::Read))
            .await;
        assert_eq!(role.borrow().role, Role::Standby);
        let free = Request {
            v: wire::VERSION,
            pair: "p".into(),
            call: Call::Read,
            node: "b".into(),
            epoch: 0,
            ttl_ms: 1000,
            nonce: 0,
        };
        let (reply, _) = lock(&witness.table).apply(Instant::now(), &free);
        assert_eq!(reply, Reply::Held { holder: None, epoch: 1, remaining_ms: 0 });
        assert!(!task.is_finished());
        task.abort();
        let _ = std::fs::remove_dir_all(&folder);
    }
}
