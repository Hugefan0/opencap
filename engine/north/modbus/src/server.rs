//! The socket side: accept connections, frame MBAP requests, answer with [`Handler`].
//!
//! MBAP header: transaction id (2), protocol id (2, always 0), length (2: unit id + PDU), unit id (1). A frame with another
//! protocol id or an impossible length closes the connection, as the specification advises. Requests on one connection
//! are answered in order.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use opencap_core::config::modbus_server::ModbusServerCfg;
use opencap_core::config::Device;
use opencap_north::plugin::{NorthContext, NorthError, NorthPlugin};
use opencap_north::server_status::{unresolved_of, ConnGuard, ServerStatus};
use serde_json::{json, Value as Json};

use crate::map::Tables;
use crate::pdu::{exception, exception_name, is_write_function, Handler, TagSource, GATEWAY_TARGET_FAILED};

/// The longest PDU of the specification plus the unit id.
const MAX_FRAME_LEN: usize = 254;

/// What the server has done, for logs and the status API.
#[derive(Debug, Default)]
pub struct Counters {
    pub connections: AtomicU64,
    pub refused: AtomicU64,
    pub requests: AtomicU64,
    pub exceptions: AtomicU64,
    pub active: AtomicU64,
    /// Frames that were not Modbus TCP (a protocol id other than 0, an impossible length): the connection was closed.
    pub malformed: AtomicU64,
    /// Exception responses by code (index = code, 0x0F and above together).
    exception_codes: [AtomicU64; 16],
}

impl Counters {
    fn exception(&self, code: u8) {
        self.exceptions.fetch_add(1, Ordering::Relaxed);
        self.exception_codes[usize::from(code).min(15)].fetch_add(1, Ordering::Relaxed);
    }

    /// Exception responses sent with `code` (every code of 0x0F and above is counted under 0x0F).
    pub fn exceptions_with(&self, code: u8) -> u64 {
        self.exception_codes[usize::from(code).min(15)].load(Ordering::Relaxed)
    }
}

/// What the running Modbus server reports (`GET /api/v1/modbus-server/status`, `/metrics`, `/health`). The handle is made
/// before the server starts and outlives it: a server that could not start is still described, with its error.
#[derive(Debug, Clone)]
pub struct ModbusStatus {
    pub bind: String,
    pub mapped: usize,
    /// Map entries whose tag the project does not have (`<channel>.<device>.<tag>`).
    pub skipped: Vec<String>,
    pub counters: Arc<Counters>,
    /// The unit ids answered (empty: every id).
    pub unit_ids: Vec<i64>,
    core: ServerStatus,
}

impl ModbusStatus {
    /// A server that is not running (yet): the settings and zeros.
    pub fn new(cfg: &ModbusServerCfg) -> Self {
        Self {
            bind: format!("{}:{}", cfg.bind, cfg.port),
            mapped: 0,
            skipped: Vec::new(),
            counters: Arc::new(Counters::default()),
            unit_ids: cfg.unit_ids.clone(),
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
    pub fn inherit_error(&self, old: &ModbusStatus) {
        self.core.inherit_error(&old.core);
    }

    /// `GET /api/v1/modbus-server/status`.
    pub fn snapshot(&self) -> Json {
        let mut v = self.core.snapshot(&|_, _| {});
        let c = &self.counters;
        let by_code: Vec<Json> = (1u8..=15)
            .filter_map(|code| {
                let n = c.exceptions_with(code);
                (n > 0).then(|| json!({"code": code, "name": exception_name(code), "count": n}))
            })
            .collect();
        v["exceptions"] = json!({"total": c.exceptions.load(Ordering::Relaxed), "by_code": by_code});
        v["malformed_frames"] = json!(c.malformed.load(Ordering::Relaxed));
        v["unit_ids"] = json!(self.unit_ids);
        v
    }
}

pub struct ModbusNorth {
    cfg: ModbusServerCfg,
    handler: Arc<Handler>,
    status: ModbusStatus,
    listener: Option<TcpListener>,
}

impl ModbusNorth {
    /// `devices` are the project's enabled devices; map entries naming a tag that is not there are skipped (and listed in
    /// the status): a renamed device must not take the other tags off the air.
    pub fn new(cfg: ModbusServerCfg, devices: &[Device]) -> Result<Self, String> {
        cfg.validate()?;
        let (tables, skipped) = Tables::build(&cfg.map, devices);
        let skipped: Vec<String> = skipped.into_iter().map(|(_, tag)| tag).collect();
        for tag in &skipped {
            warn!(tag = %tag, "modbus_server_tag_not_in_project");
        }
        let status = ModbusStatus::new(&cfg);
        status.core.set_points(tables.len(), unresolved_of(devices, &skipped));
        let status = ModbusStatus { mapped: tables.len(), skipped, ..status };
        let handler = Arc::new(Handler { tables, on_bad_quality: cfg.on_bad_quality, fill_gaps: cfg.fill_gaps });
        Ok(Self { cfg, handler, status, listener: None })
    }

    /// Serve on a listener already bound (tests bind port 0).
    pub fn with_listener(mut self, listener: TcpListener) -> Self {
        self.listener = Some(listener);
        self
    }

    pub fn status(&self) -> ModbusStatus {
        self.status.clone()
    }
}

#[async_trait]
impl NorthPlugin for ModbusNorth {
    fn kind(&self) -> &'static str {
        crate::KIND
    }

    async fn run(self: Box<Self>, ctx: NorthContext) -> Result<(), NorthError> {
        let ModbusNorth { cfg, handler, status, listener } = *self;
        // values are read when a request arrives: the change bus is not needed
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
                    return Err(NorthError::Other(format!("modbus_server: {why}")));
                }
            },
        };
        let local = listener.local_addr().map(|a| a.to_string()).unwrap_or_else(|_| status.bind.clone());
        status.core.set_listening(&local);
        info!(bind = %local, mapped = status.mapped, skipped = status.skipped.len(), "modbus_server_started");
        let src: Arc<dyn TagSource> = Arc::new(store);
        let allowed: Vec<IpAddr> = cfg.allowed_clients.iter().filter_map(|c| c.parse().ok()).collect();
        let slots = Arc::new(Semaphore::new(cfg.max_connections as usize));
        let units: Arc<Vec<u8>> = Arc::new(cfg.unit_ids.iter().map(|u| *u as u8).collect());
        let idle = (cfg.idle_timeout_s > 0).then(|| Duration::from_secs(cfg.idle_timeout_s as u64));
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
                            error!(error = %e, "modbus_server_accept_failed");
                            status.core.set_error(format!("accept failed: {e}"));
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    if !allowed.is_empty() && !allowed.contains(&peer.ip()) {
                        counters.refused.fetch_add(1, Ordering::Relaxed);
                        status.core.turn_away();
                        debug!(peer = %peer, "modbus_server_client_not_allowed");
                        continue;
                    }
                    let Ok(permit) = slots.clone().try_acquire_owned() else {
                        counters.refused.fetch_add(1, Ordering::Relaxed);
                        status.core.turn_away();
                        warn!(peer = %peer, max = cfg.max_connections, "modbus_server_too_many_connections");
                        continue;
                    };
                    counters.connections.fetch_add(1, Ordering::Relaxed);
                    counters.active.fetch_add(1, Ordering::Relaxed);
                    let (handler, src, units, counters, token) =
                        (handler.clone(), src.clone(), units.clone(), counters.clone(), shutdown.child_token());
                    // the guard goes with the task: a connection that is aborted at a stop is removed all the same
                    let conn = status.core.open(peer);
                    let core = status.core.clone();
                    tasks.spawn(async move {
                        if let Some(why) = serve_connection(stream, peer, &handler, src.as_ref(), &units, idle, &counters, &conn, token).await {
                            core.set_error(format!("{peer}: {why}"));
                        }
                        counters.active.fetch_sub(1, Ordering::Relaxed);
                        drop(conn);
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
            exceptions = counters.exceptions.load(Ordering::Relaxed),
            "modbus_server_stopped"
        );
        Ok(())
    }
}

/// One connection; returns what to record as the server's last error, if the connection ended with one (a frame that is
/// not Modbus TCP). A client that closes, an idle timeout and a stop are not errors.
#[allow(clippy::too_many_arguments)]
async fn serve_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    handler: &Handler,
    src: &dyn TagSource,
    units: &[u8],
    idle: Option<Duration>,
    counters: &Counters,
    conn: &ConnGuard,
    stop: CancellationToken,
) -> Option<String> {
    let _ = stream.set_nodelay(true);
    debug!(peer = %peer, "modbus_server_connected");
    let mut header = [0u8; 7];
    let mut body = Vec::with_capacity(MAX_FRAME_LEN);
    loop {
        let read = async {
            stream.read_exact(&mut header).await?;
            let len = u16::from_be_bytes([header[4], header[5]]) as usize;
            if header[2] != 0 || header[3] != 0 || !(2..=MAX_FRAME_LEN).contains(&len) {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad MBAP header"));
            }
            body.resize(len - 1, 0);
            stream.read_exact(&mut body).await
        };
        let outcome = tokio::select! {
            _ = stop.cancelled() => return None,
            r = async { match idle { Some(d) => tokio::time::timeout(d, read).await.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into())), None => read.await } } => r,
        };
        if let Err(e) = outcome {
            debug!(peer = %peer, reason = %e, "modbus_server_disconnected");
            if e.kind() == std::io::ErrorKind::InvalidData {
                counters.malformed.fetch_add(1, Ordering::Relaxed);
                conn.ignored();
                return Some("not a Modbus TCP frame (protocol id or length), connection closed".into());
            }
            return None;
        }
        counters.requests.fetch_add(1, Ordering::Relaxed);
        conn.bytes_in(7 + body.len());
        let unit = header[6];
        let function = body.first().copied().unwrap_or(0);
        let response = if units.is_empty() || units.contains(&unit) {
            handler.respond(src, &body)
        } else {
            exception(function, GATEWAY_TARGET_FAILED)
        };
        if response.first().is_some_and(|f| f & 0x80 != 0) {
            counters.exception(response.get(1).copied().unwrap_or(0));
            // refused: an exception answers it; a write function is also counted as a command that was refused
            conn.refused(is_write_function(function));
        } else {
            conn.answered();
        }
        let mut frame = Vec::with_capacity(7 + response.len());
        frame.extend_from_slice(&header[0..4]);
        frame.extend_from_slice(&((response.len() + 1) as u16).to_be_bytes());
        frame.push(unit);
        frame.extend_from_slice(&response);
        if stream.write_all(&frame).await.is_err() {
            return None;
        }
        conn.bytes_out(frame.len());
    }
}
