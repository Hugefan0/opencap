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

use crate::map::Tables;
use crate::pdu::{exception, Handler, TagSource, GATEWAY_TARGET_FAILED};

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
}

#[derive(Debug, Clone)]
pub struct ModbusStatus {
    pub bind: String,
    pub mapped: usize,
    /// Map entries whose tag the project does not have (`<channel>.<device>.<tag>`).
    pub skipped: Vec<String>,
    pub counters: Arc<Counters>,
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
        let status = ModbusStatus {
            bind: format!("{}:{}", cfg.bind, cfg.port),
            mapped: tables.len(),
            skipped,
            counters: Arc::new(Counters::default()),
        };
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
            None => TcpListener::bind((cfg.bind.as_str(), cfg.port as u16))
                .await
                .map_err(|e| NorthError::Other(format!("modbus_server: cannot listen on {}: {e}", status.bind)))?,
        };
        let local = listener.local_addr().map(|a| a.to_string()).unwrap_or_else(|_| status.bind.clone());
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
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    if !allowed.is_empty() && !allowed.contains(&peer.ip()) {
                        counters.refused.fetch_add(1, Ordering::Relaxed);
                        debug!(peer = %peer, "modbus_server_client_not_allowed");
                        continue;
                    }
                    let Ok(permit) = slots.clone().try_acquire_owned() else {
                        counters.refused.fetch_add(1, Ordering::Relaxed);
                        warn!(peer = %peer, max = cfg.max_connections, "modbus_server_too_many_connections");
                        continue;
                    };
                    counters.connections.fetch_add(1, Ordering::Relaxed);
                    counters.active.fetch_add(1, Ordering::Relaxed);
                    let (handler, src, units, counters, token) =
                        (handler.clone(), src.clone(), units.clone(), counters.clone(), shutdown.child_token());
                    tasks.spawn(async move {
                        serve_connection(stream, peer, &handler, src.as_ref(), &units, idle, &counters, token).await;
                        counters.active.fetch_sub(1, Ordering::Relaxed);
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
            exceptions = counters.exceptions.load(Ordering::Relaxed),
            "modbus_server_stopped"
        );
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    handler: &Handler,
    src: &dyn TagSource,
    units: &[u8],
    idle: Option<Duration>,
    counters: &Counters,
    stop: CancellationToken,
) {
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
            _ = stop.cancelled() => return,
            r = async { match idle { Some(d) => tokio::time::timeout(d, read).await.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into())), None => read.await } } => r,
        };
        if let Err(e) = outcome {
            debug!(peer = %peer, reason = %e, "modbus_server_disconnected");
            return;
        }
        counters.requests.fetch_add(1, Ordering::Relaxed);
        let unit = header[6];
        let response = if units.is_empty() || units.contains(&unit) {
            handler.respond(src, &body)
        } else {
            exception(body.first().copied().unwrap_or(0), GATEWAY_TARGET_FAILED)
        };
        if response.first().is_some_and(|f| f & 0x80 != 0) {
            counters.exceptions.fetch_add(1, Ordering::Relaxed);
        }
        let mut frame = Vec::with_capacity(7 + response.len());
        frame.extend_from_slice(&header[0..4]);
        frame.extend_from_slice(&((response.len() + 1) as u16).to_be_bytes());
        frame.push(unit);
        frame.extend_from_slice(&response);
        if stream.write_all(&frame).await.is_err() {
            return;
        }
    }
}
