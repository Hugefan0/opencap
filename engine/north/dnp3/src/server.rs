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
}

#[derive(Debug, Clone)]
pub struct Dnp3Status {
    pub bind: String,
    pub mapped: usize,
    /// Map entries whose tag the project does not have (`<channel>.<device>.<tag>`).
    pub skipped: Vec<String>,
    pub counters: Arc<Counters>,
    /// Refused requests by function code.
    pub refusals: Arc<Mutex<BTreeMap<u8, u64>>>,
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
        let status = Dnp3Status {
            bind: format!("{}:{}", cfg.bind, cfg.port),
            mapped: map.len(),
            skipped,
            counters: Arc::new(Counters::default()),
            refusals: Arc::new(Mutex::new(BTreeMap::new())),
        };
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
            None => TcpListener::bind((cfg.bind.as_str(), cfg.port as u16))
                .await
                .map_err(|e| NorthError::Other(format!("dnp3_server: cannot listen on {}: {e}", status.bind)))?,
        };
        let local = listener.local_addr().map(|a| a.to_string()).unwrap_or_else(|_| status.bind.clone());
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
            },
            map,
            counters: status.counters.clone(),
            refusals: status.refusals.clone(),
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
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    if !allowed.is_empty() && !allowed.contains(&peer.ip()) {
                        counters.refused_connections.fetch_add(1, Ordering::Relaxed);
                        debug!(peer = %peer, "dnp3_server_client_not_allowed");
                        continue;
                    }
                    let Ok(permit) = slots.clone().try_acquire_owned() else {
                        counters.refused_connections.fetch_add(1, Ordering::Relaxed);
                        warn!(peer = %peer, max = cfg.max_connections, "dnp3_server_too_many_connections");
                        continue;
                    };
                    counters.connections.fetch_add(1, Ordering::Relaxed);
                    counters.active.fetch_add(1, Ordering::Relaxed);
                    let (shared, store, token) = (shared.clone(), store.clone(), shutdown.child_token());
                    tasks.spawn(async move {
                        serve_connection(stream, peer, &shared, store, token).await;
                        shared.counters.active.fetch_sub(1, Ordering::Relaxed);
                        drop(permit);
                    });
                }
            }
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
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
    let mut events_dropped = 0u64;
    let mut last_rx = Instant::now();
    'conn: loop {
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
        let mut wire: Vec<u8> = Vec::new();
        for event in link.feed(&buf[..n]) {
            match event {
                Event::Reply(frame) => wire.extend(Link::encode_reply(&frame)),
                Event::Fragment { master, bytes } => {
                    let handled = session.handle(&bytes, &store, Instant::now(), now_ms());
                    counters.requests.fetch_add(1, Ordering::Relaxed);
                    match &handled.kind {
                        Kind::Read => {
                            counters.reads.fetch_add(1, Ordering::Relaxed);
                        }
                        Kind::Confirm => {
                            counters.confirms.fetch_add(1, Ordering::Relaxed);
                        }
                        Kind::DelayMeasure | Kind::ClearRestart => {}
                        Kind::Refused(f) | Kind::RefusedSilently(f) => {
                            counters.refused_requests.fetch_add(1, Ordering::Relaxed);
                            *shared.refusals.lock().unwrap_or_else(|e| e.into_inner()).entry(*f).or_default() += 1;
                            if refused_logged.insert(*f) {
                                // once per connection and function: a master that retries must not fill the log
                                warn!(
                                    peer = %peer,
                                    function = function::name(*f),
                                    code = *f,
                                    "dnp3_server_request_refused: this outstation is read-only"
                                );
                            }
                        }
                        Kind::Ignored(why) => {
                            counters.ignored.fetch_add(1, Ordering::Relaxed);
                            debug!(peer = %peer, why = *why, "dnp3_server_request_ignored");
                        }
                    }
                    if let Some(response) = handled.response {
                        wire.extend(link.encode(master, &response));
                    }
                }
            }
        }
        let (_, dropped) = session.event_counts();
        if dropped > events_dropped {
            counters.events_dropped.fetch_add(dropped - events_dropped, Ordering::Relaxed);
            events_dropped = dropped;
        }
        let stats = link.stats();
        let frames = stats.dropped + stats.transport_errors + link.bad_frames();
        if frames > frames_dropped {
            counters.frames_dropped.fetch_add(frames - frames_dropped, Ordering::Relaxed);
            frames_dropped = frames;
        }
        if !wire.is_empty() {
            match tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(&wire)).await {
                Ok(Ok(())) => {}
                _ => break 'conn,
            }
        }
    }
    debug!(peer = %peer, "dnp3_server_closed");
}
