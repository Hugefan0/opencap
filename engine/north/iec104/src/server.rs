//! The socket side: accept connections, run one APCI [`Link`] per connection, answer requests with
//! [`Station::handle`], and send spontaneous changes from the tag store's change bus.
//!
//! Three queues per connection, sent in this order whenever the k window has room: answers to requests (and the
//! interrogation bursts), spontaneous changes (bounded, the oldest dropped and counted), and the background scan, which is
//! read from the store only when there is room for it, so that it can never overtake a newer change. A spontaneous change
//! waiting in the queue is dropped when a burst that carries a newer value of the same point is queued.
//!
//! With TLS a connection begins with the handshake, in its own task and within t1 (D-772). Of the connections of a
//! redundancy group one has data transfer ([`group`](crate::group)).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value as Json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use opentag_core::config::iec104_server::Iec104ServerCfg;
use opentag_core::config::Device;
use opentag_core::store::{Change, ChangeReceiver};
use opentag_core::time::Zone;
use opentag_core::value::now_utc;
use opentag_iec104::asdu::{cot, parse_header, Element};
use opentag_north::plugin::{NorthContext, NorthError, NorthPlugin};
use opentag_north::server::{Connection, Server, ServerReport, ServerSocket, TagSource};
use opentag_north::server_status::{ConnGuard, ServerStatus};
use opentag_tls::{read_files, Files};

use crate::group::{Groups, Place};
use crate::link::{Link, LinkCfg, LinkError};
use crate::points::Points;
use crate::refuse;
use crate::station::{Handled, Item, PointMsg, Station};
use crate::value::significant;

/// Points of the background scan read per ASDU that has room.
const BACKGROUND_CHUNK: usize = 20;
/// Batches of changes the broadcast to the connections holds before a slow connection loses some.
const BROADCAST_BATCHES: usize = 1024;

/// What the protocol counts, for logs and the status API (connections and requests are in [`ServerStatus`]).
#[derive(Debug, Default)]
pub struct Counters {
    /// Connections with data transfer on.
    pub started: AtomicU64,
    pub asdus_in: AtomicU64,
    pub interrogations: AtomicU64,
    pub counter_interrogations: AtomicU64,
    pub reads: AtomicU64,
    /// Commands, set points, clock synchronisations and the like, each answered with a negative confirmation.
    pub commands_refused: AtomicU64,
    /// Requests answered with a negative confirmation or an error cause (44 to 47).
    pub negative: AtomicU64,
    pub unknown_types: AtomicU64,
    /// Objects sent with cause 3.
    pub spontaneous: AtomicU64,
    /// ASDUs sent with cause 3 (an ASDU carries up to 127 objects).
    pub spontaneous_asdus: AtomicU64,
    /// ASDUs sent in I frames, whatever the cause.
    pub asdus_out: AtomicU64,
    /// Spontaneous changes thrown away because a connection could not take them (queue full, or too slow to follow).
    pub events_dropped: AtomicU64,
    pub link_errors: AtomicU64,
}

/// What the running IEC 104 server reports (`GET /api/v1/iec104-server/status`, `/metrics`, `/health`).
#[derive(Debug, Clone)]
pub struct Iec104Status {
    pub counters: Arc<Counters>,
    /// The common address of the station; a map entry may name another.
    common_address: i64,
    groups: Groups,
    core: ServerStatus,
}

impl ServerReport for Iec104Status {
    fn core(&self) -> &ServerStatus {
        &self.core
    }

    fn snapshot(&self) -> Json {
        let mut v = self.core.snapshot(&|s, m| {
            m.insert("started".into(), json!(s.started.load(Ordering::Relaxed)));
            m.insert("queued".into(), json!(s.queued.load(Ordering::Relaxed)));
        });
        let c = &self.counters;
        let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
        v["common_address"] = json!(self.common_address);
        v["data_transfer_started"] = json!(n(&c.started));
        v["interrogations"] = json!({"general": n(&c.interrogations), "counter": n(&c.counter_interrogations)});
        v["reads"] = json!(n(&c.reads));
        v["spontaneous"] =
            json!({"asdus": n(&c.spontaneous_asdus), "objects": n(&c.spontaneous), "dropped": n(&c.events_dropped)});
        v["asdus"] = json!({"in": n(&c.asdus_in), "out": n(&c.asdus_out)});
        v["negative_confirmations"] = json!(n(&c.negative) + n(&c.commands_refused) + n(&c.unknown_types));
        v["unknown_types"] = json!(n(&c.unknown_types));
        v["link_errors"] = json!(n(&c.link_errors));
        if let Some(groups) = self.groups.snapshot() {
            v["redundancy_groups"] = groups;
        }
        v
    }
}

pub struct Iec104North {
    cfg: Iec104ServerCfg,
    station: Arc<Station>,
    status: Iec104Status,
    listener: Option<TcpListener>,
}

impl Server for Iec104North {
    const KIND: &'static str = "iec104";
    type Cfg = Iec104ServerCfg;
    type Status = Iec104Status;

    fn new(cfg: Iec104ServerCfg, devices: &[Device]) -> Result<Self, String> {
        cfg.validate()?;
        let zone: Zone =
            cfg.time_zone.parse().map_err(|_| format!("iec104_server: bad time_zone {:?}", cfg.time_zone))?;
        let (points, missing) = Points::build(&cfg.map, cfg.common_address as u16, devices);
        let status = Self::off(&cfg);
        status.core.set_points(points.len(), devices, &missing);
        let station = Arc::new(Station::new(points, zone, cfg.time_tags));
        Ok(Self { cfg, station, status, listener: None })
    }

    fn off(cfg: &Iec104ServerCfg) -> Iec104Status {
        Iec104Status {
            counters: Arc::default(),
            common_address: cfg.common_address,
            groups: Groups::new(cfg),
            core: ServerStatus::new(Self::KIND, cfg.enabled, &cfg.bind, cfg.port, cfg.max_connections),
        }
    }

    fn status(&self) -> Iec104Status {
        self.status.clone()
    }
}

impl Iec104North {
    /// Serve on a listener already bound (tests bind port 0).
    pub fn with_listener(mut self, listener: TcpListener) -> Self {
        self.listener = Some(listener);
        self
    }
}

/// What every connection shares.
struct Shared {
    station: Arc<Station>,
    src: Arc<dyn TagSource>,
    link: LinkCfg,
    event_queue: usize,
    periodic: Option<Duration>,
    background: Option<Duration>,
    /// The measurands, for the cyclic transmission.
    measurands: Vec<usize>,
    /// Every point but the counters, for the background scan.
    background_points: Vec<usize>,
    groups: Groups,
    tls: Option<Files>,
    counters: Arc<Counters>,
    core: ServerStatus,
}

/// The files of `tls`, `None` when it is off.
fn tls_files(cfg: &Iec104ServerCfg) -> Option<Files> {
    let path = |p: &Option<String>| p.clone().unwrap_or_default(); // the settings are checked: they are there
    let tls = &cfg.tls;
    tls.enabled.then(|| Files {
        ca_file: path(&tls.ca_file),
        certificate: path(&tls.certificate),
        private_key: path(&tls.private_key),
    })
}

fn seconds(s: f64) -> Duration {
    Duration::from_secs_f64(s)
}

#[async_trait]
impl NorthPlugin for Iec104North {
    fn kind(&self) -> &'static str {
        Self::KIND
    }

    async fn run(self: Box<Self>, ctx: NorthContext) -> Result<(), NorthError> {
        let Iec104North { cfg, station, status, listener } = *self;
        let Iec104Status { counters, core, groups, .. } = status;
        let NorthContext { store, shutdown, events, .. } = ctx;
        let tls = tls_files(&cfg);
        if let Some(files) = &tls {
            // every connection reads them again; what is wrong with them is said before the first
            if let Err(why) = read_files(files, Files::acceptor).await {
                core.set_start_error(format!("tls: {why}"));
                core.set_stopped();
                return Err(NorthError::Other(format!("iec104_server: tls: {why}")));
            }
        }
        let socket = ServerSocket::listen(&core, &cfg.allowed_clients, listener).await?;
        info!(
            bind = %socket.local(),
            mapped = core.mapped(),
            skipped = core.unresolved(),
            stations = station.points.common_addresses().len(),
            "iec104_server_started"
        );
        let src: Arc<dyn TagSource> = Arc::new(store);
        let shared = Arc::new(Shared {
            measurands: station.points.select(|p| p.kind.is_measurand()),
            background_points: station.points.select(|p| !p.kind.is_counter()),
            station: station.clone(),
            src: src.clone(),
            link: LinkCfg {
                k: cfg.k as u16,
                w: cfg.w as u16,
                t1: seconds(cfg.t1_s),
                t2: seconds(cfg.t2_s),
                t3: seconds(cfg.t3_s),
            },
            event_queue: cfg.event_queue as usize,
            periodic: (cfg.periodic_s > 0).then(|| Duration::from_secs(cfg.periodic_s as u64)),
            background: (cfg.background_s > 0).then(|| Duration::from_secs(cfg.background_s as u64)),
            groups,
            tls,
            counters: counters.clone(),
            core: core.clone(),
        });
        let (tx, _) = broadcast::channel::<Arc<Vec<PointMsg>>>(BROADCAST_BATCHES);
        let serve = socket.serve(&shutdown, |conn| {
            let (shared, events, peer) = (shared.clone(), tx.subscribe(), conn.peer);
            async move {
                let reason = serve_connection(conn, shared, events).await;
                info!(peer = %peer, reason = %reason, "iec104_server_disconnected");
            }
        });
        tokio::join!(serve, follow(events, station, src, tx.clone(), shutdown.clone()));
        info!(
            connections = core.connections_total(),
            interrogations = counters.interrogations.load(Ordering::Relaxed),
            commands_refused = counters.commands_refused.load(Ordering::Relaxed),
            spontaneous = counters.spontaneous.load(Ordering::Relaxed),
            events_dropped = counters.events_dropped.load(Ordering::Relaxed),
            "iec104_server_stopped"
        );
        Ok(())
    }
}

/// Turn the tag store's changes into spontaneous messages, once for all connections: a measurand only when it moved by
/// more than its deadband since the value last sent, any other point when its value or quality changed. After a lag
/// (changes lost on the bus) every point is compared with the store.
async fn follow(
    mut events: ChangeReceiver,
    station: Arc<Station>,
    src: Arc<dyn TagSource>,
    tx: broadcast::Sender<Arc<Vec<PointMsg>>>,
    stop: CancellationToken,
) {
    let mut last: Vec<Option<Element>> = vec![None; station.points.len()];
    loop {
        let change = tokio::select! {
            _ = stop.cancelled() => return,
            c = events.recv() => c,
        };
        let Some(change) = change else { return };
        let now = now_utc();
        let mut messages: Vec<PointMsg> = Vec::new();
        let mut consider = |i: usize, tv: Option<&opentag_core::value::TagValue>| {
            let Some(p) = station.points.get(i) else { return };
            // counters are read on a counter interrogation, not pushed at every increment
            if p.kind.is_counter() {
                return;
            }
            let Some(m) = station.spontaneous(i, tv, now) else { return };
            if last[i].as_ref().is_none_or(|l| significant(l, &m.element, p.deadband)) {
                last[i] = Some(m.element);
                messages.push(m);
            }
        };
        match change {
            Change::Batch(batch) => {
                let device = batch.device_name();
                for (tag, tv) in batch.iter() {
                    for &i in station.points.of_tag(device, tag) {
                        consider(i, Some(tv));
                    }
                }
            }
            Change::Lagged(_) => {
                for i in 0..station.points.len() {
                    if let Some(p) = station.points.get(i) {
                        let tv = src.get(&p.device, &p.tag);
                        consider(i, tv.as_ref());
                    }
                }
            }
        }
        if !messages.is_empty() {
            let _ = tx.send(Arc::new(messages)); // Err only when no connection is listening
        }
    }
}

/// One connection; returns why it ended.
async fn serve_connection(
    conn: Connection,
    shared: Arc<Shared>,
    events: broadcast::Receiver<Arc<Vec<PointMsg>>>,
) -> String {
    let Connection { stream, peer, guard, stop } = conn;
    let stopped = || "server stopping".to_string();
    let Some(files) = &shared.tls else {
        let (rd, wr) = stream.into_split();
        return tokio::select! {
            _ = stop.cancelled() => stopped(),
            reason = serve_link(rd, wr, peer, guard, shared, events) => reason,
        };
    };
    let handshake = async {
        let acceptor = read_files(files, Files::acceptor).await?;
        acceptor.accept(stream).await.map_err(|e| e.to_string())
    };
    let stream = tokio::select! {
        _ = stop.cancelled() => return stopped(),
        done = tokio::time::timeout(shared.link.t1, handshake) => match done {
            Ok(Ok(stream)) => stream,
            failed => {
                let why = failed.map_or_else(|_| "no TLS handshake within t1".to_string(), |r| r.err().unwrap_or_default());
                warn!(peer = %peer, error = %why, "iec104_server.tls_refused");
                shared.core.set_error(format!("{peer}: TLS: {why}"));
                return format!("TLS: {why}");
            }
        },
    };
    let (rd, wr) = tokio::io::split(stream);
    tokio::select! {
        _ = stop.cancelled() => stopped(),
        reason = serve_link(rd, wr, peer, guard, shared, events) => reason,
    }
}

async fn serve_link(
    rd: impl AsyncRead + Unpin,
    wr: impl AsyncWrite + Unpin,
    peer: SocketAddr,
    guard: ConnGuard,
    shared: Arc<Shared>,
    events: broadcast::Receiver<Arc<Vec<PointMsg>>>,
) -> String {
    let now = Instant::now();
    let mut conn = Conn {
        peer,
        place: shared.groups.join(peer),
        link: Link::new(shared.link, now),
        shared,
        events,
        ctrl: VecDeque::new(),
        spont: VecDeque::new(),
        low: VecDeque::new(),
        background_cursor: None,
        next_periodic: None,
        next_background: None,
        counted_started: false,
        guard,
    };
    conn.run(rd, wr).await
}

struct Conn {
    peer: SocketAddr,
    /// Among the connections of its redundancy group.
    place: Place,
    shared: Arc<Shared>,
    link: Link,
    events: broadcast::Receiver<Arc<Vec<PointMsg>>>,
    /// Answers to requests and interrogation bursts.
    ctrl: VecDeque<Item>,
    /// Spontaneous changes.
    spont: VecDeque<Item>,
    /// The part of the background scan that was read last.
    low: VecDeque<Item>,
    /// Where the background scan is in `background_points`.
    background_cursor: Option<usize>,
    next_periodic: Option<Instant>,
    next_background: Option<Instant>,
    counted_started: bool,
    /// This connection in the status: its counters, and it is removed from the status when the connection is dropped.
    guard: ConnGuard,
}

/// The frames in `bytes`, by their length octets.
fn frames_of(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let length = usize::from(*bytes.get(1)?) + 2;
        let (frame, rest) = bytes.split_at(length.min(bytes.len()));
        bytes = rest;
        Some(frame)
    })
}

impl Drop for Conn {
    fn drop(&mut self) {
        if self.counted_started {
            self.shared.counters.started.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn drop_covered(queue: &mut VecDeque<Item>, covered: &[usize]) {
    if covered.is_empty() || queue.is_empty() {
        return;
    }
    // `covered` is ascending
    queue.retain(|item| match item {
        Item::Point(m) => covered.binary_search(&m.point).is_err(),
        Item::Raw(_) => true,
    });
}

impl Conn {
    async fn run(&mut self, mut rd: impl AsyncRead + Unpin, mut wr: impl AsyncWrite + Unpin) -> String {
        let mut buf = vec![0u8; 4096];
        loop {
            let now = Instant::now();
            if self.link.started() && self.place.is_replaced() {
                self.link.stop();
                self.transfer_changed(false, now);
            }
            // fill the window
            let mut out = Vec::new();
            while self.link.can_send() {
                self.refill_background();
                let station = &self.shared.station;
                let Some(asdu) = station
                    .next_asdu(&mut self.ctrl)
                    .or_else(|| station.next_asdu(&mut self.spont))
                    .or_else(|| station.next_asdu(&mut self.low))
                else {
                    break;
                };
                self.shared.counters.asdus_out.fetch_add(1, Ordering::Relaxed);
                if let Ok(h) = parse_header(&asdu) {
                    if h.cause == cot::SPONTANEOUS {
                        self.shared.counters.spontaneous.fetch_add(u64::from(h.count), Ordering::Relaxed);
                        self.shared.counters.spontaneous_asdus.fetch_add(1, Ordering::Relaxed);
                    }
                }
                match self.link.send_i(now, &asdu) {
                    Ok(frame) => out.extend(frame),
                    Err(e) => return self.fail(e),
                }
            }
            if let Err(e) = self.write(&mut wr, &out).await {
                return e;
            }
            // what waits for the window to open: spontaneous changes and the answers of requests
            self.guard.stats.queued.store((self.spont.len() + self.ctrl.len()) as u64, Ordering::Relaxed);
            let mut wake = self.link.deadline();
            if self.link.started() {
                wake = [self.next_periodic, self.next_background].into_iter().flatten().fold(wake, Instant::min);
            }
            tokio::select! {
                read = rd.read(&mut buf) => {
                    let n = match read {
                        Ok(0) => return "closed by the client".into(),
                        Ok(n) => n,
                        Err(e) => return format!("read failed: {e}"),
                    };
                    self.guard.bytes_in(n);
                    let now = Instant::now();
                    let rx = match self.link.feed(now, &buf[..n]) {
                        Ok(rx) => rx,
                        Err(e) => return self.fail(e),
                    };
                    let frames: Vec<u8> = rx.frames.concat();
                    if let Err(e) = self.write(&mut wr, &frames).await {
                        return e;
                    }
                    if let Some(on) = rx.transfer {
                        self.transfer_changed(on, now);
                    }
                    for asdu in rx.asdus {
                        self.request(&asdu);
                    }
                }
                () = self.place.changed() => {}
                ev = self.events.recv() => match ev {
                    Ok(batch) => self.on_events(&batch),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // the change task compares every point with the store after its own lag; these were lost to
                        // this connection only
                        self.shared.counters.events_dropped.fetch_add(n, Ordering::Relaxed);
                        warn!(peer = %self.peer, batches = n, "iec104_server_connection_lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => return "server stopping".into(),
                },
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wake)) => {
                    let now = Instant::now();
                    let frames = match self.link.tick(now) {
                        Ok(f) => f.concat(),
                        Err(e) => return self.fail(e),
                    };
                    if let Err(e) = self.write(&mut wr, &frames).await {
                        return e;
                    }
                    self.timers(now);
                }
            }
        }
    }

    fn fail(&self, e: LinkError) -> String {
        self.shared.counters.link_errors.fetch_add(1, Ordering::Relaxed);
        warn!(peer = %self.peer, error = %e, "iec104_server_link_error");
        self.shared.core.set_error(format!("{}: {e}", self.peer));
        e.to_string()
    }

    /// A write that the client does not take within t1 ends the connection.
    async fn write(&self, wr: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        let written = async {
            if self.shared.tls.is_some() {
                // a record for each: clients on lib60870-C leave what else is in a record until the next one comes
                for frame in frames_of(bytes) {
                    wr.write_all(frame).await?;
                }
            } else {
                wr.write_all(bytes).await?;
            }
            wr.flush().await // TLS keeps the end of a record otherwise
        };
        match tokio::time::timeout(self.shared.link.t1, written).await {
            Ok(Ok(())) => {
                self.guard.bytes_out(bytes.len());
                Ok(())
            }
            Ok(Err(e)) => Err(format!("write failed: {e}")),
            Err(_) => Err("write timed out (the client does not read)".into()),
        }
    }

    fn transfer_changed(&mut self, started: bool, now: Instant) {
        // what was queued belongs to the old state: a master that starts again interrogates
        self.ctrl.clear();
        self.spont.clear();
        self.low.clear();
        self.background_cursor = None;
        self.next_periodic = started.then(|| self.shared.periodic.map(|d| now + d)).flatten();
        self.next_background = started.then(|| self.shared.background.map(|d| now + d)).flatten();
        let c = &self.shared.counters.started;
        if started && !self.counted_started {
            c.fetch_add(1, Ordering::Relaxed);
            self.counted_started = true;
        } else if !started && self.counted_started {
            c.fetch_sub(1, Ordering::Relaxed);
            self.counted_started = false;
        }
        self.guard.stats.started.store(started, Ordering::Relaxed);
        if started {
            self.place.started();
        } else {
            self.place.stopped();
        }
        info!(peer = %self.peer, started, "iec104_server_data_transfer");
    }

    /// One ASDU the master sent.
    fn request(&mut self, asdu: &[u8]) {
        let counters = &self.shared.counters;
        counters.asdus_in.fetch_add(1, Ordering::Relaxed);
        let outcome = self.shared.station.handle(asdu, self.shared.src.as_ref());
        let header = parse_header(asdu).ok();
        let (ca, cause) = header.map_or((0, 0), |h| (h.common_address, h.cause));
        match outcome.what {
            Handled::GeneralInterrogation => {
                counters.interrogations.fetch_add(1, Ordering::Relaxed);
                self.guard.answered();
                debug!(peer = %self.peer, ca, points = outcome.covered.len(), "iec104_server_interrogation");
            }
            Handled::CounterInterrogation => {
                counters.counter_interrogations.fetch_add(1, Ordering::Relaxed);
                self.guard.answered();
            }
            Handled::Read => {
                counters.reads.fetch_add(1, Ordering::Relaxed);
                self.guard.answered();
            }
            Handled::Refused(id) => {
                counters.commands_refused.fetch_add(1, Ordering::Relaxed);
                // every command, set point, clock synchronisation and the like: refused, and counted as a command
                self.guard.refused(true);
                // a control request that was not carried out: the operator should know who asked
                warn!(
                    peer = %self.peer,
                    type_id = id,
                    name = refuse::name(id).unwrap_or("?"),
                    ca,
                    cause,
                    "iec104_server_command_refused"
                );
            }
            Handled::Negative => {
                counters.negative.fetch_add(1, Ordering::Relaxed);
                self.guard.refused(false);
                debug!(peer = %self.peer, ca, "iec104_server_request_refused");
            }
            Handled::UnknownType(id) => {
                counters.unknown_types.fetch_add(1, Ordering::Relaxed);
                self.guard.refused(false);
                warn!(peer = %self.peer, type_id = id, ca, "iec104_server_unknown_type");
            }
            Handled::Ignored => {
                self.guard.ignored();
                debug!(peer = %self.peer, len = asdu.len(), "iec104_server_asdu_ignored");
            }
        }
        // what the answer carries is newer than a change that is still waiting
        drop_covered(&mut self.spont, &outcome.covered);
        drop_covered(&mut self.low, &outcome.covered);
        self.ctrl.extend(outcome.items);
    }

    fn on_events(&mut self, batch: &[PointMsg]) {
        if !self.link.started() {
            return;
        }
        for m in batch {
            if !self.low.is_empty() {
                self.low.retain(|i| !matches!(i, Item::Point(p) if p.point == m.point));
            }
            self.spont.push_back(Item::Point(m.clone()));
        }
        let over = self.spont.len().saturating_sub(self.shared.event_queue);
        if over > 0 {
            self.spont.drain(..over);
            self.shared.counters.events_dropped.fetch_add(over as u64, Ordering::Relaxed);
            warn!(peer = %self.peer, dropped = over, "iec104_server_events_dropped");
        }
    }

    /// The cyclic and background timers.
    fn timers(&mut self, now: Instant) {
        if !self.link.started() {
            return;
        }
        let sh = self.shared.clone();
        if let (Some(at), Some(every)) = (self.next_periodic, sh.periodic) {
            if now >= at {
                let items = sh.station.scan(&sh.measurands, cot::PERIODIC, 0, sh.src.as_ref());
                drop_covered(&mut self.spont, &sh.measurands);
                drop_covered(&mut self.low, &sh.measurands);
                self.ctrl.extend(items);
                self.next_periodic = Some(now + every);
            }
        }
        if let (Some(at), Some(every)) = (self.next_background, sh.background) {
            if now >= at {
                if self.background_cursor.is_none() {
                    self.background_cursor = Some(0);
                }
                self.next_background = Some(now + every);
            }
        }
    }

    /// The next slice of the background scan, read now, when nothing else waits.
    fn refill_background(&mut self) {
        let Some(at) = self.background_cursor else { return };
        if !(self.ctrl.is_empty() && self.spont.is_empty() && self.low.is_empty()) {
            return;
        }
        let sh = &self.shared;
        let end = (at + BACKGROUND_CHUNK).min(sh.background_points.len());
        let slice = &sh.background_points[at.min(end)..end];
        self.low.extend(sh.station.scan(slice, cot::BACKGROUND, 0, sh.src.as_ref()));
        self.background_cursor = (end < sh.background_points.len()).then_some(end);
    }
}
