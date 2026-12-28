//! The socket side: accept connections, or datagrams with `transport: udp` (D-773), give each master its own [`Link`] and
//! [`Session`], answer. Over UDP every address a master sends from counts as a connection.
//!
//! Every connection is a master of its own: it has its own event buffer (fed from the change bus), its own IIN1.7 and its
//! own response in flight, so a second SCADA does not take events from the first. A connection that sends nothing for
//! `idle_timeout_s` (counted from the last byte it sent, whatever else happens) is closed. A write that does not complete in [`WRITE_TIMEOUT`] closes the connection.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use opentag_core::config::dnp3_server::{Dnp3ServerCfg, Dnp3ServerTransport};
use opentag_core::config::Device;
use opentag_core::store::{Change, TagStoreReader};
use opentag_core::sync::lock;
use opentag_core::value::now_utc;
use opentag_dnp3::request::function;
use opentag_north::plugin::{NorthContext, NorthError, NorthPlugin};
use opentag_north::server::{Connection, DatagramSocket, Datagrams, Server, ServerReport, ServerSocket};
use opentag_north::server_status::{ConnGuard, ServerStatus, NO_MASTER};

use crate::link::{Event, Link};
use crate::map::PointMap;
use crate::session::{Kind, Session, SessionConfig};

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// What the protocol counts, for logs and the status API (connections and requests are in [`ServerStatus`]).
#[derive(Debug, Default)]
pub struct Counters {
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

/// What the running DNP3 outstation reports (`GET /api/v1/dnp3-server/status`, `/metrics`, `/health`).
#[derive(Debug, Clone)]
pub struct Dnp3Status {
    pub counters: Arc<Counters>,
    /// Refused requests by function code.
    pub refusals: Arc<Mutex<BTreeMap<u8, u64>>>,
    /// The outstation's link address and the master addresses it serves (empty: any).
    outstation_address: i64,
    master_addresses: Vec<i64>,
    /// Events kept per class in each connection's buffer.
    event_buffer_size: i64,
    /// `dnp3_server.unsolicited`: ENABLE_UNSOLICITED is answered and enabled classes are reported without a poll.
    unsolicited: bool,
    core: ServerStatus,
}

/// The requests a master makes to change something or to make the outstation do something: write, select, operate and
/// direct operate, freeze, and restart. A request with one of these functions that is refused counts as a command that was
/// refused; the other functions the outstation refuses (unsolicited reporting, class assignment, application and file
/// control, authentication) are refused but are not counted as commands.
pub fn is_command_function(f: u8) -> bool {
    use opentag_dnp3::request::function as fc;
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

impl ServerReport for Dnp3Status {
    fn core(&self) -> &ServerStatus {
        &self.core
    }

    fn snapshot(&self) -> Json {
        let mut v = self.core.snapshot(&|s, m| {
            let master = s.master.load(Ordering::Relaxed);
            m.insert("master".into(), if master == NO_MASTER { Json::Null } else { json!(master) });
            m.insert("event_buffer".into(), json!(s.queued.load(Ordering::Relaxed)));
        });
        let c = &self.counters;
        let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let by_function: Vec<Json> = lock(&self.refusals)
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
    socket: Option<UdpSocket>,
}

impl Server for Dnp3North {
    const KIND: &'static str = "dnp3";
    type Cfg = Dnp3ServerCfg;
    type Status = Dnp3Status;

    fn new(cfg: Dnp3ServerCfg, devices: &[Device]) -> Result<Self, String> {
        cfg.validate()?;
        let (map, missing) = PointMap::build(&cfg.map, devices);
        let status = Self::off(&cfg);
        status.core.set_points(map.len(), devices, &missing);
        Ok(Self { cfg, map: Arc::new(map), status, listener: None, socket: None })
    }

    fn off(cfg: &Dnp3ServerCfg) -> Dnp3Status {
        Dnp3Status {
            counters: Arc::default(),
            refusals: Arc::default(),
            outstation_address: cfg.outstation_address,
            master_addresses: cfg.master_addresses.clone(),
            event_buffer_size: cfg.event_buffer_size,
            unsolicited: cfg.unsolicited,
            core: ServerStatus::new(Self::KIND, cfg.enabled, &cfg.bind, cfg.port, cfg.max_connections),
        }
    }

    fn status(&self) -> Dnp3Status {
        self.status.clone()
    }
}

impl Dnp3North {
    /// Serve on a listener already bound (tests bind port 0).
    pub fn with_listener(mut self, listener: TcpListener) -> Self {
        self.listener = Some(listener);
        self
    }

    /// The same for `transport: udp`.
    pub fn with_socket(mut self, socket: UdpSocket) -> Self {
        self.socket = Some(socket);
        self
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
        Self::KIND
    }

    async fn run(self: Box<Self>, ctx: NorthContext) -> Result<(), NorthError> {
        let Dnp3North { cfg, map, status, listener, socket } = *self;
        let Dnp3Status { counters, refusals, core, .. } = status;
        // every connection subscribes to the change bus itself, so that it has its own events
        let NorthContext { store, shutdown, events, .. } = ctx;
        drop(events);
        let front = match cfg.transport {
            Dnp3ServerTransport::Tcp => Front::Tcp(ServerSocket::listen(&core, &cfg.allowed_clients, listener).await?),
            Dnp3ServerTransport::Udp => Front::Udp(DatagramSocket::listen(&core, &cfg.allowed_clients, socket).await?),
        };
        info!(
            bind = %front.local(),
            mapped = core.mapped(),
            skipped = core.unresolved(),
            outstation = cfg.outstation_address,
            "dnp3_server_started"
        );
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
            counters: counters.clone(),
            refusals,
            core: core.clone(),
        });
        front.serve(&shutdown, &shared, &store).await;
        info!(
            connections = core.connections_total(),
            requests = counters.requests.load(Ordering::Relaxed),
            refused_requests = counters.refused_requests.load(Ordering::Relaxed),
            events_dropped = counters.events_dropped.load(Ordering::Relaxed),
            "dnp3_server_stopped"
        );
        Ok(())
    }
}

/// The socket of the configured transport.
enum Front {
    Tcp(ServerSocket),
    Udp(DatagramSocket),
}

impl Front {
    fn local(&self) -> &str {
        match self {
            Front::Tcp(s) => s.local(),
            Front::Udp(s) => s.local(),
        }
    }

    async fn serve(self, stop: &CancellationToken, shared: &Arc<Shared>, store: &TagStoreReader) {
        match self {
            Front::Tcp(socket) => {
                let connection = |c: Connection| {
                    let (shared, store) = (shared.clone(), store.clone());
                    let Connection { stream, peer, guard, stop } = c;
                    let stream = Io::Stream(stream, vec![0; 2048]);
                    async move { serve_connection(Connection { stream, peer, guard, stop }, &shared, store).await }
                };
                socket.serve(stop, connection).await;
            }
            Front::Udp(socket) => {
                let opens = |datagram: &[u8]| {
                    let ours = Link::is_for(shared.local, &shared.masters, datagram);
                    if !ours {
                        shared.counters.frames_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    ours
                };
                let connection = |c: Connection<Datagrams>| {
                    let (shared, store) = (shared.clone(), store.clone());
                    let Connection { stream, peer, guard, stop } = c;
                    let stream = Io::Datagrams(stream);
                    async move { serve_connection(Connection { stream, peer, guard, stop }, &shared, store).await }
                };
                socket.serve(stop, opens, connection).await;
            }
        }
    }
}

/// How the bytes of one master come and go.
enum Io {
    Stream(TcpStream, Vec<u8>),
    Datagrams(Datagrams),
}

impl Io {
    /// The next bytes; none when the master is gone. Nothing is lost when the future is dropped.
    async fn read(&mut self) -> std::io::Result<Vec<u8>> {
        match self {
            Io::Stream(stream, buf) => stream.read(buf).await.map(|n| buf[..n].to_vec()),
            Io::Datagrams(datagrams) => Ok(datagrams.recv().await.unwrap_or_default()),
        }
    }

    fn feed(&self, link: &mut Link, bytes: &[u8]) -> Vec<Event> {
        match self {
            Io::Stream(..) => link.feed(bytes),
            Io::Datagrams(_) => link.feed_datagram(bytes),
        }
    }

    /// Send link frames, over UDP each in a datagram of its own; how many bytes went out, `None` when they did not in time.
    async fn write(&mut self, frames: &[Vec<u8>]) -> Option<usize> {
        let sending = async {
            match self {
                Io::Stream(stream, _) => stream.write_all(&frames.concat()).await,
                Io::Datagrams(datagrams) => {
                    for frame in frames {
                        datagrams.send(frame).await?;
                    }
                    Ok(())
                }
            }
        };
        match tokio::time::timeout(WRITE_TIMEOUT, sending).await {
            Ok(Ok(())) => Some(frames.iter().map(Vec::len).sum()),
            _ => None,
        }
    }
}

/// Wait for `deadline`, or for ever when there is none.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
        None => std::future::pending().await,
    }
}

async fn serve_connection(conn: Connection<Io>, shared: &Shared, store: TagStoreReader) {
    let Connection { mut stream, peer, guard, stop } = conn;
    let counters = &shared.counters;
    let mut link = Link::new(shared.local, shared.masters.clone());
    let mut session = Session::new(shared.map.clone(), shared.session);
    // subscribe first: a change between the two is seen twice at worst, never missed
    let mut changes = store.subscribe(Dnp3North::KIND);
    session.rebaseline(&store, now_ms());
    let mut refused_logged: HashSet<u8> = HashSet::new();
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
                match stream.write(&wire).await {
                    Some(n) => guard.bytes_out(n),
                    None => {
                        shared.core.set_error(format!(
                            "{peer}: an unsolicited response could not be written (the master does not read)"
                        ));
                        break 'conn;
                    }
                }
            }
        }
        mirror_unsolicited(&session, &mut unsol_seen, counters);
        mirror_events(&session, &mut events_seen, counters, &guard);
        let bytes = tokio::select! {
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
            r = stream.read() => match r {
                Ok(bytes) if bytes.is_empty() => break 'conn,
                Ok(bytes) => bytes,
                Err(e) => {
                    debug!(peer = %peer, reason = %e, "dnp3_server_disconnected");
                    break 'conn;
                }
            },
        };
        last_rx = Instant::now();
        guard.bytes_in(bytes.len());
        let mut wire: Vec<Vec<u8>> = Vec::new();
        for event in stream.feed(&mut link, &bytes) {
            match event {
                Event::Reply(frame) => {
                    counters.link_replies.fetch_add(1, Ordering::Relaxed);
                    guard.answered();
                    wire.push(Link::encode_reply(&frame));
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
                            *lock(&shared.refusals).entry(*f).or_default() += 1;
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
        mirror_events(&session, &mut events_seen, counters, &guard);
        let stats = link.stats();
        let frames = stats.dropped + stats.transport_errors + link.bad_frames();
        if frames > frames_dropped {
            counters.frames_dropped.fetch_add(frames - frames_dropped, Ordering::Relaxed);
            frames_dropped = frames;
        }
        if !wire.is_empty() {
            match stream.write(&wire).await {
                Some(n) => guard.bytes_out(n),
                None => {
                    shared
                        .core
                        .set_error(format!("{peer}: a response could not be written (the master does not read)"));
                    break 'conn;
                }
            }
        }
    }
    mirror_unsolicited(&session, &mut unsol_seen, counters);
    mirror_events(&session, &mut events_seen, counters, &guard);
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
