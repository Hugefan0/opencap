//! What carries the link frames of a master (D-773): a TCP connection of its own, a serial line or a UDP socket. The only file
//! of the driver with a socket or a port, and [`Wire::send`] is the only place that sends bytes.
//!
//! A serial port opens once, and the outstations of a UDP master may all answer to one local port, so several devices can share
//! a [`Port`] ([`PORTS`]). Its reader cuts the frames out of the bytes and hands each to the device it is for: the one with the
//! outstation address the frame comes from and the master address it goes to, over UDP also with the outstation's IP address.
//! A frame nobody expects goes to all of them, and each says so once in the log.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

use opentag_core::net;
use opentag_core::sync::lock;
use opentag_dnp3::link::{Decoder, Frame};
use opentag_serial::{new_owner_id, open_stream, Endpoint, IoGuard, Kind, Lease, LinkPool};

/// Frames a device may be behind before the reader waits for it.
const QUEUE: usize = 64;

/// The largest UDP datagram there is.
const MAX_DATAGRAM: usize = 65_535;

/// The ports that devices share: serial lines, and UDP sockets with a fixed local port.
static PORTS: LazyLock<LinkPool<Port>> = LazyLock::new(LinkPool::new);

/// Where the outstation is, and how it is reached.
#[derive(Debug, Clone)]
pub struct Target {
    pub endpoint: Endpoint,
    /// UDP: the local port the outstation answers to; 0: any free one.
    pub local_port: u16,
}

/// The two data link addresses of a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Addresses {
    pub master: u16,
    pub outstation: u16,
}

enum Output {
    Stream(Box<dyn AsyncWrite + Unpin + Send>),
    Datagrams(Arc<UdpSocket>),
}

type SharedOutput = Arc<AsyncMutex<Option<Output>>>;
type Received = Result<Frame, String>;

/// A device that listens on a port.
struct Listener {
    id: u64,
    addresses: Addresses,
    /// UDP: what comes from another host is not for this device.
    peer: Option<IpAddr>,
    frames: mpsc::Sender<Received>,
}

type Listeners = Arc<Mutex<Vec<Listener>>>;

struct Reader {
    listeners: Listeners,
    /// A serial line: what this end sent may come back (two wires without echo suppression).
    may_echo: bool,
}

impl Reader {
    async fn deliver(&self, frame: Frame, from: Option<IpAddr>) {
        let to: Vec<mpsc::Sender<Received>> = {
            let all = lock(&self.listeners);
            if self.may_echo && frame.from_master() && all.iter().any(|l| l.addresses.master == frame.src) {
                return;
            }
            let near: Vec<&Listener> = all.iter().filter(|l| from.is_none() || l.peer == from).collect();
            let is_for = |l: &&&Listener| l.addresses.master == frame.dest && l.addresses.outstation == frame.src;
            let meant: Vec<_> = near.iter().filter(is_for).map(|l| l.frames.clone()).collect();
            if meant.is_empty() {
                near.iter().map(|l| l.frames.clone()).collect()
            } else {
                meant
            }
        };
        for frames in to {
            let _ = frames.send(Ok(frame.clone())).await; // a device that has just left is no fault of the others
        }
    }

    /// Read until the stream ends; why it did.
    async fn stream(&self, mut read: impl AsyncRead + Unpin) -> String {
        let (mut decoder, mut buf) = (Decoder::new(), vec![0u8; 4096]);
        loop {
            match read.read(&mut buf).await {
                Ok(0) => return "closed by peer".into(),
                Err(e) => return e.to_string(),
                Ok(n) => decoder.push(&buf[..n]),
            }
            while let Some(frame) = decoder.next_frame() {
                self.deliver(frame, None).await;
            }
        }
    }

    /// Receive until the socket fails; why it did. A datagram holds whole frames.
    async fn datagrams(&self, socket: &UdpSocket) -> String {
        let mut buf = vec![0u8; MAX_DATAGRAM];
        loop {
            match socket.recv_from(&mut buf).await {
                Ok((n, from)) => {
                    let mut decoder = Decoder::new();
                    decoder.push(&buf[..n]);
                    while let Some(frame) = decoder.next_frame() {
                        self.deliver(frame, Some(from.ip())).await;
                    }
                }
                // Windows: an earlier datagram met a closed port. The request it held times out by itself
                Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionReset) => {}
                Err(e) => return e.to_string(),
            }
        }
    }
}

/// An open port and the devices that listen on it.
struct Port {
    output: SharedOutput,
    listeners: Listeners,
    open: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    /// Where the bytes go over the network (D-781).
    reached: Option<SocketAddr>,
}

impl Drop for Port {
    fn drop(&mut self) {
        if let Some(reader) = &self.reader {
            reader.abort();
        }
    }
}

impl Port {
    async fn open(target: &Target, peer: Option<SocketAddr>, timeout: Duration) -> Result<Self, String> {
        let endpoint = &target.endpoint;
        match endpoint.kind {
            Kind::Tcp => {
                let connect = net::connect_tcp(&endpoint.host, endpoint.port, endpoint.bind);
                let (stream, reached) = match tokio::time::timeout(timeout, connect).await {
                    Err(_) => return Err(format!("no TCP connection within {} ms", timeout.as_millis())),
                    Ok(Err(e)) => return Err(e.to_string()),
                    Ok(Ok(s)) => s,
                };
                let _ = stream.set_nodelay(true);
                let (read, write) = stream.into_split();
                let mut port =
                    Self::run(Output::Stream(Box::new(write)), false, |r| async move { r.stream(read).await });
                port.reached = Some(reached);
                Ok(port)
            }
            Kind::Serial => {
                let (read, write) = tokio::io::split(open_stream(endpoint, timeout).await?.0);
                Ok(Self::run(Output::Stream(Box::new(write)), true, |r| async move { r.stream(read).await }))
            }
            Kind::Udp => {
                let port = target.local_port;
                let to = peer.ok_or_else(|| "no address for the outstation".to_string())?;
                let bound = net::bind_udp(to, endpoint.bind, port).await;
                let socket = Arc::new(bound.map_err(|e| format!("cannot open the local UDP port {port}: {e}"))?);
                let input = socket.clone();
                let mut port =
                    Self::run(Output::Datagrams(socket), false, |r| async move { r.datagrams(&input).await });
                port.reached = peer;
                Ok(port)
            }
        }
    }

    fn run<F>(output: Output, may_echo: bool, read: impl FnOnce(Arc<Reader>) -> F) -> Self
    where
        F: std::future::Future<Output = String> + Send + 'static,
    {
        let (listeners, open) = (Listeners::default(), Arc::new(AtomicBool::new(true)));
        let output: SharedOutput = Arc::new(AsyncMutex::new(Some(output)));
        let reading = read(Arc::new(Reader { listeners: listeners.clone(), may_echo }));
        let (all, flag, out) = (listeners.clone(), open.clone(), output.clone());
        let reader = tokio::spawn(async move {
            let why = reading.await;
            flag.store(false, Ordering::SeqCst);
            out.lock().await.take(); // the port is free for the next one to open it
            let left = std::mem::take(&mut *lock(&all));
            for l in left {
                let _ = l.frames.send(Err(why.clone())).await;
            }
        });
        Self { output, listeners, open, reader: Some(reader), reached: None }
    }

    /// Close the port and wait until it is closed, so that it can be opened again.
    async fn close(&mut self) {
        self.open.store(false, Ordering::SeqCst);
        self.output.lock().await.take();
        if let Some(reader) = self.reader.take() {
            reader.abort();
            let _ = reader.await;
        }
    }

    fn listen(&self, addresses: Addresses, peer: Option<SocketAddr>) -> Wire {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let (tx, frames) = mpsc::channel(QUEUE);
        let mut all = lock(&self.listeners);
        // looked at under the lock: the reader takes the listeners after it has said that the port is closed
        if self.open.load(Ordering::SeqCst) {
            all.push(Listener { id, addresses, peer: peer.map(|p| p.ip()), frames: tx });
        }
        Wire { id, output: self.output.clone(), listeners: self.listeners.clone(), frames, peer }
    }
}

/// The two ways of one device over a port: its own frames in, any frame out.
pub struct Wire {
    id: u64,
    output: SharedOutput,
    listeners: Listeners,
    frames: mpsc::Receiver<Received>,
    peer: Option<SocketAddr>,
}

impl Drop for Wire {
    fn drop(&mut self) {
        lock(&self.listeners).retain(|l| l.id != self.id);
    }
}

impl Wire {
    /// The next frame for this device, or why there will be no more. Nothing is lost when the future is dropped.
    pub async fn recv(&mut self) -> Result<Frame, String> {
        self.frames.recv().await.unwrap_or_else(|| Err("the port is closed".into()))
    }

    /// Send the bytes of one frame. Over UDP that is one datagram.
    pub async fn send(&self, frame: &[u8], timeout: Duration) -> Result<(), String> {
        let sending = async {
            match (self.output.lock().await.as_mut(), self.peer) {
                (Some(Output::Stream(stream)), _) => stream.write_all(frame).await,
                (Some(Output::Datagrams(socket)), Some(peer)) => socket.send_to(frame, peer).await.map(drop),
                _ => Err(std::io::ErrorKind::NotConnected.into()),
            }
        };
        match tokio::time::timeout(timeout, sending).await {
            Err(_) => Err("the outstation takes no data".into()),
            Ok(r) => r.map_err(|e| e.to_string()),
        }
    }
}

/// What a device holds of its port until it leaves it.
pub struct Held {
    own: Option<Port>,
    lease: Option<Lease<Port>>,
    /// A serial line: one request at a time on all of it, whichever device it is for.
    takes_turns: bool,
    /// The network address the device's frames go to (D-781).
    pub reached: Option<SocketAddr>,
}

/// The line is this device's until this is dropped.
pub struct Turn(#[allow(dead_code)] Option<IoGuard<Port>>);

impl Held {
    /// Wait until no other device of the line has a request out.
    pub async fn turn(&self) -> Result<Turn, String> {
        match &self.lease {
            Some(lease) if self.takes_turns => {
                Ok(Turn(Some(lease.io().await.ok_or_else(|| "the line was closed".to_string())?)))
            }
            _ => Ok(Turn(None)),
        }
    }

    /// Leave the port. The last device closes it, and when this returns it is closed.
    pub async fn leave(mut self) {
        if let Some(port) = &mut self.own {
            port.close().await;
        }
        if let Some(lease) = self.lease.take().filter(|l| l.users() <= 1) {
            if let Some(mut io) = lease.io().await {
                io.conn().close().await;
                io.drop_line();
            }
        }
    }
}

/// Open the port of `target`, or join the devices that have it open.
pub async fn open(target: &Target, addresses: Addresses, timeout: Duration) -> Result<(Held, Wire), String> {
    let endpoint = &target.endpoint;
    let peer = match endpoint.kind {
        Kind::Udp => Some(resolve(endpoint, timeout).await?),
        Kind::Tcp | Kind::Serial => None,
    };
    let key = match endpoint.kind {
        Kind::Serial => endpoint.key(),
        Kind::Udp if target.local_port != 0 => {
            // devices that bind different local addresses cannot share a socket
            let family = if peer.is_some_and(|p| p.is_ipv6()) { "ipv6" } else { "ipv4" };
            let local = endpoint.bind.map_or_else(|| family.to_string(), |b| b.to_string());
            (Kind::Udp, local, target.local_port)
        }
        Kind::Tcp | Kind::Udp => {
            let port = Port::open(target, peer, timeout).await?;
            let wire = port.listen(addresses, peer);
            let reached = port.reached;
            return Ok((Held { own: Some(port), lease: None, takes_turns: false, reached }, wire));
        }
    };
    let owner = new_owner_id();
    // a port that failed a moment ago may still be in the pool: close it and open it again
    for _ in 0..3 {
        let opener = || Port::open(target, peer, timeout);
        let lease = PORTS.acquire(("dnp3", key.0, key.1.clone(), key.2), owner, opener).await?;
        let Some(mut io) = lease.io().await else { continue };
        if !io.conn().open.load(Ordering::SeqCst) {
            io.conn().close().await;
            io.drop_line();
            continue;
        }
        let wire = io.conn().listen(addresses, peer);
        let reached = io.conn().reached;
        drop(io);
        let takes_turns = endpoint.kind == Kind::Serial;
        return Ok((Held { own: None, lease: Some(lease), takes_turns, reached }, wire));
    }
    Err("the port closes as soon as it is open".into())
}

async fn resolve(endpoint: &Endpoint, timeout: Duration) -> Result<SocketAddr, String> {
    let host = &endpoint.host;
    match tokio::time::timeout(timeout, net::resolve(host, endpoint.port, endpoint.bind)).await {
        Err(_) => Err(format!("no address for {host} within {} ms", timeout.as_millis())),
        Ok(Err(e)) => Err(format!("no address for {host}: {e}")),
        Ok(Ok(found)) => found.first().copied().ok_or_else(|| format!("no address for {host}")),
    }
}
