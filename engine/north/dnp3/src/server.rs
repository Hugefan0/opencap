//! The socket side: accept connections, give each its own [`Link`] and [`Session`], answer.
//!
//! Every connection is a master of its own: it has its own event buffer (fed from the change bus), its own IIN1.7 and its
//! own response in flight, so a second SCADA does not take events from the first. A connection that sends nothing for
//! `idle_timeout_s` (counted from the last byte it sent, whatever else happens) is closed. A write that does not complete in [`WRITE_TIMEOUT`] closes the connection.

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use opencap_core::config::dnp3_server::Dnp3ServerCfg;
use opencap_core::config::Device;
use opencap_core::store::{Change, TagStoreReader};
use opencap_core::value::now_utc;
use opencap_dnp3::request::function;
use opencap_north::plugin::{NorthContext, NorthError, NorthPlugin};
use opencap_north::server_status::{unresolved_of, ConnGuard, ServerStatus, NO_MASTER};
use serde_json::{json, Value as Json};

use crate::link::{Event, Link};
use crate::map::PointMap;
use crate::session::{Kind, Session, SessionConfig};

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// What the server has done, for logs and the status.
#[derive(Debug, Default)]
pub struct Counters {
    pub connections: AtomicU64,
    /// Connections turned away: a client that is not allowed, or too many.
    pub refused_connections: AtomicU64,
    pub active: AtomicU64,
    /// Application requests of every kind.
    pub requests: AtomicU64,
    pub reads: AtomicU64,
    pub confirms: AtomicU64,
    /// Requests refused with an IIN or a control status: controls, writes, freezes, restarts, unsolicited, files.
    pub refused_requests: AtomicU64,
    /// Fragments that were not requests (a response, a CONFIRM of nothing, a request in pieces).
    pub ignored: AtomicU64,
    /// Responses abandoned because the master did not confirm them in time.
    pub confirm_timeouts: AtomicU64,
    /// Events dropped because a class of an event buffer was full.
    pub events_dropped: AtomicU64,
    /// Frames dropped at the link: another destination, a source that is not a listed master, broadcast.
    pub frames_dropped: AtomicU64,
    /// Link-layer frames answered (reset link states, request link status, test link states).
    pub link_replies: AtomicU64,
    /// Events put into the event buffers of the connections, and events a master confirmed. `events_dropped` (above) is
    /// the events that did not fit.
    pub events_buffered: AtomicU64,
    pub events_confirmed: AtomicU64,
    /// Unsolicited responses sent, confirmed by the master, and not confirmed in time (the events were offered again).
    pub unsolicited_sent: AtomicU64,
    pub unsolicited_confirmed: AtomicU64,
    pub unsolicited_timeouts: AtomicU64,
}

/// What the running DNP3 outstation reports (`GET /api/v1/dnp3-server/status`, `/metrics`, `/health`). The handle is made
/// before the server starts and outlives it: a server that could not start is still described, with its error.
#[derive(Debug, Clone)]
pub struct Dnp3Status {
    pub bind: String,
    pub mapped: usize,
    /// Map entries whose tag the project does not have (`<channel>.<device>.<tag>`).
    pub skipped: Vec<String>,
    pub counters: Arc<Counters>,
    /// Refused requests by function code.
    pub refusals: Arc<Mutex<BTreeMap<u8, u64>>>,
    /// The outstation's link address and the master addresses it serves (empty: any).
    pub outstation_address: i64,
    pub master_addresses: Vec<i64>,
    /// Events kept per class in each connection's buffer.
    pub event_buffer_size: i64,
    /// `dnp3_server.unsolicited`: ENABLE_UNSOLICITED is answered and enabled classes are reported without a poll.
    pub unsolicited: bool,
    core: ServerStatus,
}

/// The requests a master makes to change something or to make the outstation do something: write, select, operate and
/// direct operate, freeze, and restart. A request with one of these functions that is refused counts as a command that was
/// refused; the other functions the outstation refuses (unsolicited reporting, class assignment, application and file
/// control, authentication) are refused but are not counted as commands.
pub fn is_command_function(f: u8) -> bool {
    use opencap_dnp3::request::function as fc;
    matches!(
        f,
        fc::WRITE
            | fc::SELECT
            | fc::OPERATE
            | fc::DIRECT_OPERATE
            | fc::DIRECT_OPERATE_NR
            | fc::IMMED_FREEZE
            | fc::IMMED_FREEZE_NR
            | fc::FREEZE_CLEAR
            | fc::FREEZE_CLEAR_NR
            | fc::FREEZE_AT_TIME
            | fc::FREEZE_AT_TIME_NR
            | fc::COLD_RESTART
            | fc::WARM_RESTART
    )
}

impl Dnp3Status {
    /// A server that is not running (yet): the settings and zeros.
    pub fn new(cfg: &Dnp3ServerCfg) -> Self {
        Self {
            bind: format!("{}:{}", cfg.bind, cfg.port),
            mapped: 0,
            skipped: Vec::new(),
            counters: Arc::new(Counters::default()),
            refusals: Arc::new(Mutex::new(BTreeMap::new())),
            outstation_address: cfg.outstation_address,
            master_addresses: cfg.master_addresses.clone(),
            event_buffer_size: cfg.event_buffer_size,
            unsolicited: cfg.unsolicited,
            core: ServerStatus::new(crate::KIND, cfg.enabled, &cfg.bind, cfg.port, cfg.max_connections),
        }
    }

    /// The part every north server shares: listening, connections, requests, points, last error.
    pub fn core(&self) -> &ServerStatus {
        &self.core
    }

    /// Record why the server is not serving (a start that failed). The error goes when the server listens.
    pub fn set_start_error(&self, error: impl Into<String>) {
        self.core.set_start_error(error);
    }

    /// Show the error of the server this one replaces until it has an error of its own.
    pub fn inherit_error(&self, old: &Dnp3Status) {
        self.core.inherit_error(&old.core);
    }

    /// `GET /api/v1/dnp3-server/status`.
    pub fn snapshot(&self) -> Json {
        let mut v = self.core.snapshot(&|s, m| {
            let master = s.master.load(Ordering::Relaxed);
            m.insert("master".into(), if master == NO_MASTER { Json::Null } else { json!(master) });
            m.insert("event_buffer".into(), json!(s.queued.load(Ordering::Relaxed)));
        });
        let c = &self.counters;
        let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let by_function: Vec<Json> = self
            .refusals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(code, count)| json!({"code": code, "name": function::name(*code), "count": count}))
            .collect();
        v["outstation_address"] = json!(self.outstation_address);
        v["master_addresses"] = json!(self.master_addresses);
        v["events"] = json!({
            "buffered": n(&c.events_buffered), "confirmed": n(&c.events_confirmed), "overflowed": n(&c.events_dropped),
            "buffer_size": self.event_buffer_size,
        });
        v["unsolicited"] = json!({
            "enabled": self.unsolicited, "sent": n(&c.unsolicited_sent), "confirmed": n(&c.unsolicited_confirmed),
            "timeouts": n(&c.unsolicited_timeouts),
        });
        v["reads"] = json!(n(&c.reads));
        v["confirms"] = json!(n(&c.confirms));
        v["confirm_timeouts"] = json!(n(&c.confirm_timeouts));
        v["link_replies"] = json!(n(&c.link_replies));
        v["frames_dropped"] = json!(n(&c.frames_dropped));
        v["ignored_fragments"] = json!(n(&c.ignored));
        v["refused_by_function"] = json!(by_function);
        v
    }
}

pub struct Dnp3North {
    cfg: Dnp3ServerCfg,
    map: Arc<PointMap>,
    status: Dnp3Status,
    listener: Option<TcpListener>,
}

impl Dnp3North {
    /// `devices` are the project's enabled devices; map entries naming a tag that is not there are skipped (and listed in
    /// the status): a renamed device must not take the other tags off the air.
    pub fn new(cfg: Dnp3ServerCfg, devices: &[Device]) -> Result<Self, String> {
        cfg.validate()?;
        let (map, skipped) = PointMap::build(&cfg.map, devices);
        let skipped: Vec<String> = skipped.into_iter().map(|(_, tag)| tag).collect();
        for tag in &skipped {
            warn!(tag = %tag, "dnp3_server_tag_not_in_project");
        }
        let status = Dnp3Status::new(&cfg);
        status.core.set_points(map.len(), unresolved_of(devices, &skipped));
        let status = Dnp3Status { mapped: map.len(), skipped, ..status };
        Ok(Self { cfg, map: Arc::new(map), status, listener: None })
    }

    /// Serve on a listener already bound (tests bind port 0).
    pub fn with_listener(mut self, listener: TcpListener) -> Self {
        self.listener = Some(listener);
        self
    }

    pub fn status(&self) -> Dnp3Status {
        self.status.clone()
    }
}

/// What every connection shares.
struct Shared {
    local: u16,
    masters: Vec<u16>,
    idle: Option<Duration>,
    session: SessionConfig,
    map: Arc<PointMap>,
    counters: Arc<Counters>,
    refusals: Arc<Mutex<BTreeMap<u8, u64>>>,
    core: ServerStatus,
}

fn now_ms() -> u64 {
    u64::try_from(now_utc().timestamp_millis()).unwrap_or(0)
}

#[async_trait]
impl NorthPlugin for Dnp3North {
    fn kind(&self) -> &'static str {
        crate::KIND
    }

    async fn run(self: Box<Self>, ctx: NorthContext) -> Result<(), NorthError> {
        let Dnp3North { cfg, map, status, listener } = *self;
        // every connection subscribes to the change bus itself, so that it has its own events
        let NorthContext { store, shutdown, events, .. } = ctx;
        drop(events);
        let listener = match listener {
            Some(l) => l,
            None => match TcpListener::bind((cfg.bind.as_str(), cfg.port as u16)).await {
                Ok(l) => l,
                Err(e) => {
                    let why = format!("cannot listen on {}: {e}", status.bind);
                    status.core.set_start_error(why.clone());
                    status.core.set_stopped();
                    return Err(NorthError::Other(format!("dnp3_server: {why}")));
                }
            },
        };
        let local = listener.local_addr().map(|a| a.to_string()).unwrap_or_else(|_| status.bind.clone());
        status.core.set_listening(&local);
        info!(bind = %local, mapped = status.mapped, skipped = status.skipped.len(), outstation = cfg.outstation_address, "dnp3_server_started");
        let allowed: Vec<IpAddr> = cfg.allowed_clients.iter().filter_map(|c| c.parse().ok()).collect();
        let slots = Arc::new(Semaphore::new(cfg.max_connections as usize));
        let shared = Arc::new(Shared {
            local: cfg.outstation_address as u16,
            masters: cfg.master_addresses.iter().map(|a| *a as u16).collect(),
            idle: (cfg.idle_timeout_s > 0).then(|| Duration::from_secs(cfg.idle_timeout_s as u64)),
            session: SessionConfig {
                max_fragment: cfg.max_fragment_size as usize,
                event_capacity: cfg.event_buffer_size as usize,
                confirm_timeout: Duration::from_secs(cfg.confirm_timeout_s as u64),
                unsolicited: cfg.unsolicited,
            },
            map,
            counters: status.counters.clone(),
            refusals: status.refusals.clone(),
            core: status.core.clone(),
        });
        let counters = status.counters.clone();
        let mut tasks: JoinSet<()> = JoinSet::new();
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
                accepted = listener.accept() => {
                    let (stream, peer) = match accepted {
                        Ok(a) => a,
                        Err(e) => {
                            error!(error = %e, "dnp3_server_accept_failed");
                            status.core.set_error(format!("accept failed: {e}"));
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    if !allowed.is_empty() && !allowed.contains(&peer.ip()) {
                        counters.refused_connections.fetch_add(1, Ordering::Relaxed);
                        status.core.turn_away();
                        debug!(peer = %peer, "dnp3_server_client_not_allowed");
                        continue;
                    }
                    let Ok(permit) = slots.clone().try_acquire_owned() else {
                        counters.refused_connections.fetch_add(1, Ordering::Relaxed);
                        status.core.turn_away();
                        warn!(peer = %peer, max = cfg.max_connections, "dnp3_server_too_many_connections");
                        continue;
                    };
                    counters.connections.fetch_add(1, Ordering::Relaxed);
                    counters.active.fetch_add(1, Ordering::Relaxed);
                    let (shared, store, token) = (shared.clone(), store.clone(), shutdown.child_token());
                    // the guard goes with the task: a connection that is aborted at a stop is removed all the same
                    let guard = status.core.open(peer);
                    tasks.spawn(async move {
                        serve_connection(stream, peer, &shared, store, token, &guard).await;
                        drop(guard);
                        shared.counters.active.fetch_sub(1, Ordering::Relaxed);
                        drop(permit);
                    });
                }
            }
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        status.core.set_stopped();
        info!(
            connections = counters.connections.load(Ordering::Relaxed),
            requests = counters.requests.load(Ordering::Relaxed),
            refused_requests = counters.refused_requests.load(Ordering::Relaxed),
            events_dropped = counters.events_dropped.load(Ordering::Relaxed),
            "dnp3_server_stopped"
        );
        Ok(())
    }
}

/// Wait for `deadline`, or for ever when there is none.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
        None => std::future::pending().await,
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    shared: &Shared,
    store: TagStoreReader,
    stop: CancellationToken,
    guard: &ConnGuard,
) {
    let _ = stream.set_nodelay(true);
    debug!(peer = %peer, "dnp3_server_connected");
    let counters = &shared.counters;
    let mut link = Link::new(shared.local, shared.masters.clone());
    let mut session = Session::new(shared.map.clone(), shared.session);
    // subscribe first: a change between the two is seen twice at worst, never missed
    let mut changes = store.subscribe(crate::KIND);
    session.rebaseline(&store, now_ms());
    let mut refused_logged: HashSet<u8> = HashSet::new();
    let mut buf = [0u8; 2048];
    let mut frames_dropped = 0u64;
    // what the event buffer has counted so far, mirrored into the server's counters as it moves (buffered, confirmed, dropped)
    let mut events_seen = (0u64, 0u64, 0u64);
    let mut unsol_seen = (0u64, 0u64, 0u64);
    // the link address of the master that last sent a frame: where an unsolicited response goes
    let mut last_master: Option<u16> = None;
    let mut last_rx = Instant::now();
    'conn: loop {
        // an unsolicited response, when the master enabled a class and events of it are waiting
        if let Some(master) = last_master {
            if let Some(fragment) = session.poll_unsolicited(Instant::now()) {
                let wire = link.encode(master, &fragment);
                match tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(&wire)).await {
                    Ok(Ok(())) => guard.bytes_out(wire.len()),
                    _ => {
                        shared.core.set_error(format!(
                            "{peer}: an unsolicited response could not be written (the master does not read)"
                        ));
                        break 'conn;
                    }
                }
            }
        }
        mirror_unsolicited(&session, &mut unsol_seen, counters);
        mirror_events(&session, &mut events_seen, counters, guard);
        let read = stream.read(&mut buf);
        let n = tokio::select! {
            _ = stop.cancelled() => break 'conn,
            change = changes.recv() => {
                match change {
                    Some(Change::Batch(batch)) => session.on_batch(&batch, now_ms()),
                    Some(Change::Lagged(_)) => session.lagged(&store, now_ms()),
                    None => break 'conn,
                }
                continue 'conn;
            }
            _ = until(session.deadline()) => {
                if session.on_timeout(Instant::now()) {
                    counters.confirm_timeouts.fetch_add(1, Ordering::Relaxed);
                    debug!(peer = %peer, "dnp3_server_confirm_timeout");
                }
                continue 'conn;
            }
            _ = until(shared.idle.map(|d| last_rx + d)) => {
                debug!(peer = %peer, "dnp3_server_idle");
                break 'conn;
            }
            r = read => match r {
                Ok(0) => break 'conn,
                Ok(n) => n,
                Err(e) => {
                    debug!(peer = %peer, reason = %e, "dnp3_server_disconnected");
                    break 'conn;
                }
            },
        };
        last_rx = Instant::now();
        guard.bytes_in(n);
        let mut wire: Vec<u8> = Vec::new();
        for event in link.feed(&buf[..n]) {
            match event {
                Event::Reply(frame) => {
                    counters.link_replies.fetch_add(1, Ordering::Relaxed);
                    guard.answered();
                    wire.extend(Link::encode_reply(&frame));
                }
                Event::Fragment { master, bytes } => {
                    guard.stats.master.store(u32::from(master), Ordering::Relaxed);
                    last_master = Some(master);
                    let handled = session.handle(&bytes, &store, Instant::now(), now_ms());
                    counters.requests.fetch_add(1, Ordering::Relaxed);
                    match &handled.kind {
                        Kind::Read => {
                            counters.reads.fetch_add(1, Ordering::Relaxed);
                            guard.answered();
                        }
                        Kind::Confirm => {
                            counters.confirms.fetch_add(1, Ordering::Relaxed);
                            guard.answered();
                        }
                        Kind::DelayMeasure | Kind::ClearRestart | Kind::UnsolicitedControl => guard.answered(),
                        Kind::Refused(f) | Kind::RefusedSilently(f) => {
                            counters.refused_requests.fetch_add(1, Ordering::Relaxed);
                            guard.refused(is_command_function(*f));
                            *shared.refusals.lock().unwrap_or_else(|e| e.into_inner()).entry(*f).or_default() += 1;
                            if refused_logged.insert(*f) {
                                // once per connection and function: a master that retries must not fill the log
                                warn!(peer = %peer, function = function::name(*f), code = *f, read_only = true, "dnp3_server_request_refused");
                            }
                        }
                        Kind::Ignored(why) => {
                            counters.ignored.fetch_add(1, Ordering::Relaxed);
                            guard.ignored();
                            debug!(peer = %peer, why = *why, "dnp3_server_request_ignored");
                        }
                    }
                    if let Some(response) = handled.response {
                        wire.extend(link.encode(master, &response));
                    }
                }
            }
        }
        mirror_events(&session, &mut events_seen, counters, guard);
        let stats = link.stats();
        let frames = stats.dropped + stats.transport_errors + link.bad_frames();
        if frames > frames_dropped {
            counters.frames_dropped.fetch_add(frames - frames_dropped, Ordering::Relaxed);
            frames_dropped = frames;
        }
        if !wire.is_empty() {
            match tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(&wire)).await {
                Ok(Ok(())) => guard.bytes_out(wire.len()),
                _ => {
                    shared
                        .core
                        .set_error(format!("{peer}: a response could not be written (the master does not read)"));
                    break 'conn;
                }
            }
        }
    }
    mirror_unsolicited(&session, &mut unsol_seen, counters);
    mirror_events(&session, &mut events_seen, counters, guard);
    debug!(peer = %peer, "dnp3_server_closed");
}

/// Copy what the connection's event buffer has done since the last look into the server's counters, and the number of
/// events waiting into the connection's entry in the status.
fn mirror_events(session: &Session, seen: &mut (u64, u64, u64), counters: &Counters, guard: &ConnGuard) {
    let (pushed, confirmed, dropped) = session.event_totals();
    for (now, before, counter) in [
        (pushed, seen.0, &counters.events_buffered),
        (confirmed, seen.1, &counters.events_confirmed),
        (dropped, seen.2, &counters.events_dropped),
    ] {
        if now > before {
            counter.fetch_add(now - before, Ordering::Relaxed);
        }
    }
    *seen = (pushed, confirmed, dropped);
    guard.stats.queued.store(session.event_counts().0 as u64, Ordering::Relaxed);
}

/// Copy the unsolicited responses the session has sent, had confirmed and missed since the last look into the counters.
fn mirror_unsolicited(session: &Session, seen: &mut (u64, u64, u64), counters: &Counters) {
    let now = session.unsolicited_totals();
    for (now, before, counter) in [
        (now.0, seen.0, &counters.unsolicited_sent),
        (now.1, seen.1, &counters.unsolicited_confirmed),
        (now.2, seen.2, &counters.unsolicited_timeouts),
    ] {
        if now > before {
            counter.fetch_add(now - before, Ordering::Relaxed);
        }
    }
    *seen = now;
}
