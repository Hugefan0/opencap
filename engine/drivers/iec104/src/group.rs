//! The connections to one station (IEC 60870-5-104 section 10.1, D-772). Usually it is one. A redundancy group has several:
//! data goes over one of them, the others are open and stopped, and only test frames go over them. When the one with the data
//! ends, or does not answer within t1, the next is started and the station is interrogated over it. What is known of the
//! station stays, so no tag is bad while another connection takes over.
//!
//! A task of its own does this, so that it does not wait for the next scan. The group is dead when no connection is left; the
//! driver says `ConnectionLost` then, and the engine connects again as with any device.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tracing::{info, warn};

use opentag_core::sync::lock;
use opentag_iec104::asdu::cot;

use crate::conn::{Endpoint, Handle, InterrogationError, Kind, Session, Settings};
use crate::station::Station;

/// How long a connection that is listed first may take before the station is started over one that is listed later.
const HEAD_START: Duration = Duration::from_secs(1);

pub fn cause_text(cause: u8) -> &'static str {
    match cause {
        cot::ACTIVATION_CON => "negative confirmation",
        cot::UNKNOWN_TYPE => "unknown type identification (COT 44)",
        cot::UNKNOWN_CAUSE => "unknown cause of transmission (COT 45)",
        cot::UNKNOWN_COMMON_ADDRESS => "unknown common address (COT 46)",
        cot::UNKNOWN_OBJECT_ADDRESS => "unknown information object address (COT 47)",
        _ => "refused",
    }
}

/// Why an interrogation did not end as it should.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// The connection is gone.
    Lost(String),
    /// The connection is there, and the station does not answer this.
    Unanswered(String),
}

/// The interrogations of a device.
#[derive(Clone)]
pub struct Rounds {
    pub device: String,
    pub common_addresses: Vec<u16>,
    /// A tag reads a counter, so counters are interrogated too.
    pub counters: bool,
    pub gi_timeout: Duration,
    pub station: Arc<Mutex<Station>>,
}

impl Rounds {
    async fn one(&self, link: &Handle, kind: Kind, ca: u16) -> Result<(), Fault> {
        let what = match kind {
            Kind::General => "general interrogation",
            Kind::Counter => "counter interrogation",
        };
        match link.interrogate(kind, ca, self.gi_timeout).await {
            Ok(()) => Ok(()),
            Err(InterrogationError::Refused { cause }) => {
                warn!(device = %self.device, reason = "bad_config", common_address = ca, cause,
                      error = %format!("the station refused the {what} of common address {ca}: {}", cause_text(cause)),
                      "iec104.interrogation_refused");
                Ok(())
            }
            Err(InterrogationError::Timeout) => Err(Fault::Unanswered(format!(
                "{what} of common address {ca}: no answer within {} s (check the common address)",
                self.gi_timeout.as_secs_f64()
            ))),
            Err(InterrogationError::Lost(e)) => Err(Fault::Lost(format!("{what}: connection lost: {e}"))),
        }
    }

    /// One interrogation of every common address. A lost connection ends it; of the others the first fault is returned.
    pub async fn all(&self, link: &Handle, kind: Kind) -> Result<(), Fault> {
        let mut first = Ok(());
        for &ca in &self.common_addresses {
            if kind == Kind::Counter && lock(&self.station).refused(ca).is_some() {
                continue;
            }
            match self.one(link, kind, ca).await {
                Err(Fault::Lost(e)) => return Err(Fault::Lost(e)),
                fault => first = first.and(fault),
            }
        }
        if kind == Kind::General {
            lock(&self.station).need_interrogation = false;
        }
        first
    }

    /// What a connection that was just started begins with.
    async fn first(&self, link: &Handle) -> Result<(), Fault> {
        self.all(link, Kind::General).await?;
        if self.counters {
            self.all(link, Kind::Counter).await?;
        }
        Ok(())
    }
}

/// What a connection does now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The data goes over it.
    Active,
    /// Open, and only test frames go over it.
    Standby,
    Down,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Active => "active",
            Role::Standby => "standby",
            Role::Down => "down",
        }
    }
}

#[derive(Debug, Clone)]
enum Phase {
    Opening,
    Running(Handle),
    /// The connection with the data is gone and another one is being started.
    TakingOver,
    Dead(String),
}

enum Event {
    Up(usize, Session),
    Down(usize, String),
    Stop(oneshot::Sender<()>),
}

pub struct Setup {
    /// In the order in which they are tried.
    pub endpoints: Vec<Endpoint>,
    pub settings: Settings,
    pub rounds: Rounds,
    /// The pause before a connection that failed is tried again, while another one has the data.
    pub retry: Duration,
    /// Counts the times another connection took over, for as long as the driver lives.
    pub switchovers: Arc<AtomicU64>,
}

pub struct Group {
    phase: watch::Receiver<Phase>,
    roles: Arc<Mutex<Vec<Role>>>,
    events: mpsc::UnboundedSender<Event>,
    task: JoinHandle<()>,
}

impl Drop for Group {
    fn drop(&mut self) {
        self.task.abort(); // the connections go with it
    }
}

impl Group {
    /// Open every connection, start data transfer over the first that is there, and interrogate the station.
    pub async fn open(setup: Setup) -> Result<Self, String> {
        let n = setup.endpoints.len();
        let roles = Arc::new(Mutex::new(vec![Role::Down; n]));
        let (phase_tx, phase) = watch::channel(Phase::Opening);
        let (events, received) = mpsc::unbounded_channel();
        let mut keepers = JoinSet::new();
        for (i, endpoint) in setup.endpoints.iter().enumerate() {
            let retry = (n > 1).then_some(setup.retry);
            let (settings, station) = (setup.settings.clone(), setup.rounds.station.clone());
            keepers.spawn(keep(i, endpoint.clone(), settings, station, retry, events.clone()));
        }
        let supervisor = Supervisor {
            members: (0..n).map(|_| Member::default()).collect(),
            setup,
            roles: roles.clone(),
            phase: phase_tx,
            events: received,
            held: VecDeque::new(),
            _keepers: keepers,
        };
        let mut group = Self { phase, roles, events, task: tokio::spawn(supervisor.run()) };
        let opened = group.phase.wait_for(|p| !matches!(p, Phase::Opening)).await.map(|p| p.clone());
        match opened {
            Ok(Phase::Dead(why)) => Err(why),
            Ok(Phase::Opening | Phase::Running(_) | Phase::TakingOver) => Ok(group),
            Err(_) => Err("the connection task ended".into()),
        }
    }

    /// Whether there is a connection, or another one may still take over.
    pub fn alive(&self) -> bool {
        match &*self.phase.borrow() {
            Phase::Dead(_) => false,
            Phase::Running(link) => link.alive() || lock(&self.roles).len() > 1,
            Phase::Opening | Phase::TakingOver => !self.task.is_finished(),
        }
    }

    /// The connection with the data; `None` while another one takes over. Why there is none left is the error.
    pub async fn active(&self) -> Result<Option<Handle>, String> {
        let mut phase = self.phase.clone();
        // a connection that has just ended: what follows from it is decided at once
        let decided = phase.wait_for(|p| !matches!(p, Phase::Running(link) if !link.alive())).await;
        match decided.map(|p| p.clone()) {
            Ok(Phase::Running(link)) => Ok(Some(link)),
            Ok(Phase::Opening | Phase::TakingOver) => Ok(None),
            Ok(Phase::Dead(why)) => Err(why),
            Err(_) => Err("the connection task ended".into()),
        }
    }

    pub fn roles(&self) -> Vec<Role> {
        lock(&self.roles).clone()
    }

    /// STOPDT, and all connections are closed.
    pub async fn close(self) {
        let (reply, stopped) = oneshot::channel();
        if self.events.send(Event::Stop(reply)).is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(600), stopped).await;
        }
    }
}

/// Keeps one connection: opens it, waits for its end, and opens it again after `retry` (never without one).
async fn keep(
    i: usize,
    endpoint: Endpoint,
    settings: Settings,
    station: Arc<Mutex<Station>>,
    retry: Option<Duration>,
    events: mpsc::UnboundedSender<Event>,
) {
    loop {
        let opened = async {
            let session = Session::open(&endpoint, settings.clone(), station.clone()).await?;
            if retry.is_some() {
                // a standby that nobody tried is not one
                session.handle().test().await?;
            }
            Ok::<_, String>(session)
        };
        let why = match opened.await {
            Err(why) => why,
            Ok(session) => {
                let link = session.handle().clone();
                if events.send(Event::Up(i, session)).is_err() {
                    return;
                }
                link.ended().await
            }
        };
        if events.send(Event::Down(i, why)).is_err() {
            return;
        }
        let Some(pause) = retry else { return };
        tokio::time::sleep(pause).await;
    }
}

#[derive(Default)]
struct Member {
    session: Option<Session>,
    /// Why it is down; `None` while it is up or was not tried to the end yet.
    fault: Option<String>,
    /// The state the log has.
    logged: Option<Role>,
}

struct Supervisor {
    setup: Setup,
    members: Vec<Member>,
    roles: Arc<Mutex<Vec<Role>>>,
    phase: watch::Sender<Phase>,
    events: mpsc::UnboundedReceiver<Event>,
    /// A stop that came while a connection was looked for.
    held: VecDeque<oneshot::Sender<()>>,
    _keepers: JoinSet<()>,
}

impl Supervisor {
    async fn run(mut self) {
        let mut active = match self.elect(None).await {
            Ok(i) => i,
            Err(why) => return self.die(why),
        };
        self.running(active);
        loop {
            self.log_standbys(active);
            if !self.held.is_empty() {
                return self.stop(active).await;
            }
            let Some(event) = self.events.recv().await else { return };
            let was_up = self.members[active].session.is_some();
            self.take(event);
            if !was_up || self.members[active].session.is_some() {
                continue;
            }
            let why = self.members[active].fault.clone().unwrap_or_default();
            self.phase.send_replace(Phase::TakingOver);
            let from = active;
            active = match self.elect(Some(from)).await {
                Ok(i) => i,
                Err(why) => return self.die(why),
            };
            let n = self.setup.switchovers.fetch_add(1, Ordering::Relaxed) + 1;
            let endpoint = |i: usize| self.setup.endpoints[i].to_string();
            warn!(device = %self.setup.settings.device, from = %endpoint(from),
                  to = %endpoint(active), switchovers = n, error = %why, "iec104.switchover");
            if self.members[from].session.is_none() {
                self.members[from].logged = Some(Role::Down);
            }
            self.running(active);
        }
    }

    fn die(&self, why: String) {
        self.phase.send_replace(Phase::Dead(why));
    }

    fn running(&mut self, active: usize) {
        self.members[active].logged = Some(Role::Active);
        if let Some(session) = &self.members[active].session {
            self.phase.send_replace(Phase::Running(session.handle().clone()));
        }
    }

    async fn stop(mut self, active: usize) {
        self.die("closed".into());
        if let Some(session) = &self.members[active].session {
            session.handle().stop().await;
        }
        for member in &mut self.members {
            member.session = None;
        }
        for reply in self.held {
            let _ = reply.send(());
        }
    }

    fn take(&mut self, event: Event) {
        match event {
            Event::Up(i, session) => {
                self.members[i].session = Some(session);
                self.members[i].fault = None;
                lock(&self.roles)[i] = Role::Standby;
            }
            Event::Down(i, why) => self.down(i, why),
            Event::Stop(reply) => self.held.push_back(reply),
        }
    }

    fn down(&mut self, i: usize, why: String) {
        self.members[i].session = None;
        self.members[i].fault = Some(why);
        lock(&self.roles)[i] = Role::Down;
    }

    /// The connections that came or went since the last time, except the one with the data.
    fn log_standbys(&mut self, active: usize) {
        for (i, member) in self.members.iter_mut().enumerate().filter(|(i, _)| *i != active) {
            let role = match (&member.session, &member.fault) {
                (Some(_), _) => Role::Standby,
                (None, Some(_)) => Role::Down,
                (None, None) => continue,
            };
            if member.logged.replace(role) == Some(role) {
                continue;
            }
            let (device, endpoint) = (&self.setup.settings.device, &self.setup.endpoints[i]);
            match &member.fault {
                None => info!(device = %device, connection = %endpoint, "iec104.standby_ready"),
                Some(why) => warn!(device = %device, connection = %endpoint, error = %why,
                                   "iec104.standby_lost"),
            }
        }
    }

    /// Start data transfer over a connection that is there: the first of the list, or the next one after `lost`.
    async fn elect(&mut self, lost: Option<usize>) -> Result<usize, String> {
        let head_start = Instant::now() + HEAD_START;
        let n = self.members.len();
        let first = lost.map_or(0, |i| i + 1);
        loop {
            if !self.held.is_empty() {
                return Err("closed".into());
            }
            let is_up = |m: &Member| m.session.as_ref().is_some_and(|s| s.handle().alive());
            let ready = (0..n).map(|k| (first + k) % n).find(|i| is_up(&self.members[*i]));
            let undecided = |m: &Member| m.session.is_none() && m.fault.is_none();
            if let Some(i) = ready {
                let wait = lost.is_none() && Instant::now() < head_start && self.members[..i].iter().any(undecided);
                if !wait {
                    match self.start(i, lost.is_some()).await {
                        Ok(()) => return Ok(i),
                        Err(Fault::Unanswered(why)) => return Err(why),
                        Err(Fault::Lost(why)) => {
                            self.down(i, why);
                            continue;
                        }
                    }
                }
            } else if lost.is_some() || !self.members.iter().any(undecided) {
                return Err(self.faults());
            }
            tokio::select! {
                event = self.events.recv() => match event {
                    Some(event) => self.take(event),
                    None => return Err("closed".into()),
                },
                () = tokio::time::sleep_until(head_start), if ready.is_some() => {}
            }
        }
    }

    async fn start(&mut self, i: usize, takes_over: bool) -> Result<(), Fault> {
        let Some(link) = self.members[i].session.as_ref().map(|s| s.handle().clone()) else {
            return Err(Fault::Lost("the connection is closed".into()));
        };
        link.start().await.map_err(Fault::Lost)?;
        lock(&self.roles)[i] = Role::Active;
        match self.setup.rounds.first(&link).await {
            Err(Fault::Unanswered(why)) if takes_over => {
                // the data comes over it all the same; the next scan asks again
                warn!(device = %self.setup.settings.device, reason = "timeout", error = %why, "iec104.interrogation_unanswered");
                lock(&self.setup.rounds.station).need_interrogation = true;
                Ok(())
            }
            done => done,
        }
    }

    fn faults(&self) -> String {
        let why = |m: &Member| m.fault.clone().unwrap_or_else(|| "not there yet".into());
        if let [only] = &self.members[..] {
            return why(only);
        }
        let all: Vec<String> =
            self.setup.endpoints.iter().zip(&self.members).map(|(e, m)| format!("{e}: {}", why(m))).collect();
        all.join("; ")
    }
}
