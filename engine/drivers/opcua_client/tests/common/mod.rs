//! What the subscription tests that run against more than opentag's plain server share: conditions to wait on, a
//! worker around the driver, and a TCP relay that can cut the link or hold it without closing it.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use indexmap::IndexMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use opentag_core::config::{Channel, Device};
use opentag_core::driver::{Driver, DriverFactory};
use opentag_core::registry::plan_device;
use opentag_core::store::{Change, ChangeReceiver, TagStore};
use opentag_core::value::{mono, now_utc, Quality, TagValue, Value};
use opentag_core::worker::{ChannelWorker, PushStatus, WorkerOptions};
use opentag_driver_opcua_client::{EnvFn, OpcUaClientDriver};

pub fn scratch(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("opentag-uatest-{tag}-{}-{}", std::process::id(), now_utc().filetime()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A worker running one subscribing device, with the tag store it writes to.
pub struct Client {
    pub dev: Device,
    pub store: Arc<TagStore>,
    pub worker: Arc<ChannelWorker>,
}

impl Client {
    pub fn start(dev: Device) -> Self {
        Self::start_with_env(dev, Arc::new(|n| std::env::var(n).ok()))
    }

    /// `env` answers for the user name and password variable names of the device.
    pub fn start_with_env(dev: Device, env: EnvFn) -> Self {
        let factory: DriverFactory =
            Arc::new(move |d| Ok(Box::new(OpcUaClientDriver::with_env(d, env.clone())?) as Box<dyn Driver>));
        let plans = IndexMap::from([(dev.id.clone(), Arc::new(plan_device(&dev, &factory)))]);
        let channel = Channel::new(dev.channel.clone(), vec![dev.clone()]);
        let store = Arc::new(TagStore::new());
        let opts = WorkerOptions {
            start_jitter: 0.0,
            stats_interval_s: 0.0,
            backoff_base_s: 0.1,
            backoff_max_s: 0.5,
            ..Default::default()
        };
        let worker = ChannelWorker::new(&channel, &plans, store.clone(), factory, opts);
        worker.start();
        Self { dev, store, worker }
    }

    pub fn get(&self, tag: &str) -> TagValue {
        self.store.get(&self.dev.id, tag).unwrap()
    }

    /// The tag's value when it is good and an integer.
    pub fn int(&self, tag: &str) -> Option<i64> {
        match self.get(tag) {
            TagValue { value: Some(Value::Int(v)), quality: Quality::Good, .. } => Some(v),
            _ => None,
        }
    }

    pub fn push(&self) -> PushStatus {
        self.worker.device_status(&self.dev.id).unwrap().push.expect("a device that subscribes")
    }

    pub fn last_error(&self) -> Option<String> {
        self.worker.device_status(&self.dev.id).unwrap().last_error
    }

    pub async fn subscribed(&self) {
        let what = format!("the subscription (last error: {:?})", self.last_error());
        let _ = what;
        let deadline = mono() + 30.0;
        while !self.push().live {
            assert!(
                mono() < deadline,
                "timed out after 30s waiting for the subscription; the device says: {:?}",
                self.worker.device_status(&self.dev.id)
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// Every change of `tag` the bus has carried so far, in order.
pub fn changes_of(rx: &mut ChangeReceiver, tag: &str, into: &mut Vec<TagValue>) {
    while let Ok(change) = rx.try_recv() {
        let Change::Batch(batch) = change else { panic!("the test fell behind the change bus") };
        into.extend(batch.iter().filter(|(name, _)| *name == tag).map(|(_, tv)| tv.clone()));
    }
}

/// A TCP relay between the client and a server. It counts the connections and the OpenSecureChannel messages
/// (the first one opens the channel, each later one renews its token), and it can drop every connection at once
/// (`cut`) or stop forwarding while keeping the sockets open (`hold`).
pub struct Proxy {
    pub port: u16,
    state: Arc<ProxyState>,
    stop: CancellationToken,
}

struct ProxyState {
    target: SocketAddr,
    other: Mutex<Option<SocketAddr>>,
    held: AtomicBool,
    refuse: AtomicBool,
    accepted: AtomicUsize,
    opn: AtomicUsize,
    live: Mutex<Vec<CancellationToken>>,
}

impl Proxy {
    /// Relay `127.0.0.1:target` through a port of its own.
    pub async fn start(target: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::on(listener, SocketAddr::from(([127, 0, 0, 1], target))).await
    }

    /// Relay `target` through `listener`.
    pub async fn on(listener: TcpListener, target: SocketAddr) -> Self {
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(ProxyState {
            target,
            other: Mutex::new(None),
            held: AtomicBool::new(false),
            refuse: AtomicBool::new(false),
            accepted: AtomicUsize::new(0),
            opn: AtomicUsize::new(0),
            live: Mutex::new(Vec::new()),
        });
        let stop = CancellationToken::new();
        let (st, token) = (state.clone(), stop.clone());
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! { _ = token.cancelled() => return, a = listener.accept() => a };
                let Ok((client, _)) = accepted else { continue };
                if st.refuse.load(Relaxed) {
                    continue; // dropped: the client sees the connection close
                }
                let second = st.accepted.fetch_add(1, Relaxed) % 2 == 1;
                let target = st.other.lock().unwrap().filter(|_| second).unwrap_or(st.target);
                let Ok(server) = TcpStream::connect(target).await else {
                    continue;
                };
                let conn = token.child_token();
                st.live.lock().unwrap().push(conn.clone());
                let (cr, cw) = client.into_split();
                let (sr, sw) = server.into_split();
                tokio::spawn(pump(cr, sw, st.clone(), conn.clone(), true));
                tokio::spawn(pump(sr, cw, st.clone(), conn, false));
            }
        });
        Self { port, state, stop }
    }

    /// Every second connection goes to `other` from now on: a client that asks for the endpoints first gets those of one server and
    /// opens its session at the other.
    pub fn every_second_to(&self, other: SocketAddr) {
        *self.state.other.lock().unwrap() = Some(other);
    }

    /// Connections accepted so far.
    pub fn accepted(&self) -> usize {
        self.state.accepted.load(Relaxed)
    }

    /// OpenSecureChannel requests the client sent so far: the first opens a channel, the others renew it.
    pub fn open_secure_channels(&self) -> usize {
        self.state.opn.load(Relaxed)
    }

    /// Close every connection now; new ones are served.
    pub fn cut(&self) {
        for c in self.state.live.lock().unwrap().drain(..) {
            c.cancel();
        }
    }

    /// Stop forwarding in both directions, keeping the sockets open (a link that went silent).
    pub fn hold(&self, on: bool) {
        self.state.held.store(on, Relaxed);
    }

    /// Close each new connection at once.
    pub fn refuse(&self, on: bool) {
        self.state.refuse.store(on, Relaxed);
    }

    pub fn shutdown(&self) {
        self.stop.cancel();
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    st: Arc<ProxyState>,
    conn: CancellationToken,
    count_opn: bool,
) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let n = tokio::select! { _ = conn.cancelled() => break, r = from.read(&mut buf) => match r { Ok(0) | Err(_) => break, Ok(n) => n } };
        while st.held.load(Relaxed) {
            if conn.is_cancelled() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if count_opn {
            // OPC UA chunks: a 3 byte message type, a chunk type byte, the size (4 bytes, little endian), in clear
            pending.extend_from_slice(&buf[..n]);
            while pending.len() >= 8 {
                let size = u32::from_le_bytes([pending[4], pending[5], pending[6], pending[7]]) as usize;
                if size < 8 || pending.len() < size {
                    break;
                }
                if &pending[..3] == b"OPN" {
                    st.opn.fetch_add(1, Relaxed);
                }
                pending.drain(..size);
            }
        }
        if to.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
    let _ = to.shutdown().await;
}
