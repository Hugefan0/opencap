//! The B/IP socket and the transactions on it.
//!
//! A [`Hub`] owns one UDP socket and a receive task; each device has a [`Link`] on a hub. A device with no
//! `local_port` has a hub (and port) of its own; devices that name the same port share one, as KEPServerEX
//! shares a channel's port. The hub hands each datagram to the device it came from (and, behind a router, from
//! the right network address). COV notifications are kept as the latest per object, so a read can use them, and
//! handed to the device's listener when it has one (the push path, D-493). A confirmed notification is
//! acknowledged here, at once, whatever else the device's task is doing: it is a reply, not a request.
//!
//! Every datagram passes [`opentag_bacnet::guard::check_read_only`] before it is sent (ADR-0008).

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, warn};

use opentag_bacnet::apdu::{self, Apdu};
use opentag_bacnet::bvlc::{self, function, Bvlc};
use opentag_bacnet::npdu::{self, Address};
use opentag_bacnet::segment::{Ack, Reassembly, Step};
use opentag_bacnet::service::{self, confirmed, CovNotification, IAm, PropertyRef, Request};
use opentag_bacnet::{guard, names, BacValue, ObjectId};
use opentag_core::sync::lock;
use opentag_core::value::now_utc;

/// What a device's driver does with a COV notification when it arrives: the object and the properties it reports.
/// It runs in the hub's receive task: it must not block or wait for the wire.
pub type Listener = Arc<dyn Fn(ObjectId, &[(PropertyRef, Vec<BacValue>)]) + Send + Sync>;

/// Replies and I-Ams waiting to be looked at, per device.
const QUEUE: usize = 1024;
/// Subscribed objects whose latest notification is kept, per device.
const MAX_NOTICES: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxError {
    /// No reply in time.
    Timeout,
    /// The socket failed.
    Lost(String),
    /// The device answered with an Error PDU.
    Error {
        class: u32,
        code: u32,
    },
    Reject(u8),
    Abort(u8),
    /// A reply that is not what was asked for.
    Bad(String),
    /// The BBMD refused the foreign device.
    Refused(String),
}

impl TxError {
    pub fn text(&self, timeout: Duration) -> String {
        match self {
            TxError::Timeout => format!("no reply within {} ms", timeout.as_millis()),
            TxError::Lost(e) => format!("socket error: {e}"),
            TxError::Error { class, code } => format!("error {}", names::error_text(*class, *code)),
            TxError::Reject(r) => format!("rejected: {}", names::reject_name(*r)),
            TxError::Abort(r) => format!("aborted: {}", names::abort_name(*r)),
            TxError::Bad(e) => format!("bad reply: {e}"),
            TxError::Refused(e) => e.clone(),
        }
    }

    /// The reply did not fit: a smaller request may.
    pub fn too_big(&self) -> bool {
        use names::{abort, reject};
        matches!(
            self,
            TxError::Abort(abort::BUFFER_OVERFLOW | abort::SEGMENTATION_NOT_SUPPORTED | abort::APDU_TOO_LONG)
                | TxError::Reject(reject::BUFFER_OVERFLOW)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Simple,
    Data(Vec<u8>),
}

/// Where a device is: its B/IP address, and for a device behind a router its network and MAC address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub addr: SocketAddrV4,
    pub remote: Option<Address>,
}

/// The latest COV notification of an object.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub values: Vec<(PropertyRef, Vec<BacValue>)>,
    /// arrival time (ADR-0006: BACnet present values carry no time)
    pub at: DateTime<Utc>,
    pub heard: Instant,
    /// counts the notices of this device: a newer one has a larger number
    pub number: u64,
}

#[derive(Debug)]
enum Heard {
    Result(u16),
    Apdu { station: SocketAddrV4, source: Option<Address>, apdu: Vec<u8> },
}

#[derive(Default)]
struct Notices {
    latest: HashMap<ObjectId, Notice>,
    count: u64,
}

struct Slot {
    peer: Mutex<Option<Peer>>,
    bbmd: Option<SocketAddrV4>,
    discovering: AtomicBool,
    registration_refused: AtomicBool,
    process: u32,
    notices: Mutex<Notices>,
    notified: Notify,
    queue: mpsc::Sender<Heard>,
    listener: Mutex<Option<Listener>>,
}

impl Slot {
    fn is_from(&self, station: SocketAddrV4, source: Option<&Address>) -> bool {
        lock(&self.peer).as_ref().is_some_and(|p| p.addr == station && p.remote.as_ref() == source)
    }

    fn push(&self, heard: Heard) {
        if self.queue.try_send(heard).is_err() {
            debug!("bacnet_ip.receive_queue_full");
        }
    }

    /// Keep `values` as the latest notice of `object`. `announce`: the notice came from the device (and not from
    /// a read the driver made), so the device's listener hears of it.
    fn keep(&self, object: ObjectId, values: Vec<(PropertyRef, Vec<BacValue>)>, announce: bool) {
        let kept = values.clone();
        {
            let mut n = lock(&self.notices);
            if n.latest.len() >= MAX_NOTICES && !n.latest.contains_key(&object) {
                return;
            }
            n.count += 1;
            let notice = Notice { values, at: now_utc(), heard: Instant::now(), number: n.count };
            n.latest.insert(object, notice);
        }
        self.notified.notify_one();
        if announce {
            let listener = lock(&self.listener).clone();
            if let Some(listener) = listener {
                listener(object, &kept);
            }
        }
    }
}

type Slots = Arc<Mutex<Vec<Weak<Slot>>>>;

pub struct Hub {
    socket: Arc<UdpSocket>,
    slots: Slots,
    task: JoinHandle<()>,
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A local address and port.
type Local = (Ipv4Addr, u16);

/// Hubs of a fixed local port, so devices that name it share it.
static SHARED: LazyLock<Mutex<HashMap<Local, Weak<Hub>>>> = LazyLock::new(Default::default);

fn bind((ip, port): Local) -> std::io::Result<Arc<Hub>> {
    let socket = std::net::UdpSocket::bind(SocketAddrV4::new(ip, port))?;
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    let socket = Arc::new(UdpSocket::from_std(socket)?);
    let slots: Slots = Arc::default();
    let task = tokio::spawn(receive(socket.clone(), slots.clone()));
    Ok(Arc::new(Hub { socket, slots, task }))
}

fn try_hub(local: Local) -> std::io::Result<Arc<Hub>> {
    if local.1 == 0 {
        return bind(local);
    }
    let mut shared = lock(&SHARED);
    // a hub whose runtime is gone is of no use to this one
    if let Some(hub) = shared.get(&local).and_then(Weak::upgrade).filter(|h| !h.task.is_finished()) {
        return Ok(hub);
    }
    let hub = bind(local)?;
    shared.insert(local, Arc::downgrade(&hub));
    Ok(hub)
}

async fn open_hub(local: Local) -> Result<Arc<Hub>, String> {
    let (ip, port) = local;
    let mut tries = 0;
    loop {
        match try_hub(local) {
            Ok(h) => return Ok(h),
            // a hub just dropped may not have closed its socket yet
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && tries < 10 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(format!("cannot bind UDP {ip}:{port}: {e}")),
        }
    }
}

async fn receive(socket: Arc<UdpSocket>, slots: Slots) {
    let mut buffer = vec![0u8; 2048];
    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((n, SocketAddr::V4(from))) => dispatch(&socket, &slots, &buffer[..n], from),
            Ok(_) => {}
            // Windows reports an unreachable peer here; the socket stays usable
            Err(e) => {
                debug!(error = %e, "bacnet_ip.receive_error");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

fn dispatch(socket: &UdpSocket, slots: &Slots, datagram: &[u8], from: SocketAddrV4) {
    let live: Vec<Arc<Slot>> = {
        let mut s = lock(slots);
        s.retain(|w| w.strong_count() > 0);
        s.iter().filter_map(Weak::upgrade).collect()
    };
    let Ok(link) = bvlc::parse(datagram) else { return };
    if let Bvlc::Result(code) = link {
        for slot in live.iter().filter(|s| s.bbmd == Some(from)) {
            if matches!(code, bvlc::result::REGISTER_FOREIGN_DEVICE_NAK | bvlc::result::DISTRIBUTE_BROADCAST_NAK) {
                slot.registration_refused.store(true, Ordering::Relaxed);
            } else if code == bvlc::result::SUCCESS {
                slot.registration_refused.store(false, Ordering::Relaxed);
            }
            slot.push(Heard::Result(code));
        }
        return;
    }
    let station = match &link {
        Bvlc::Forwarded { origin, .. } => *origin,
        _ => from,
    };
    let Some(Ok(network)) = link.npdu().map(npdu::parse) else { return };
    if network.network_message.is_some() {
        return;
    }
    let Ok(parsed) = apdu::parse(network.apdu) else { return };
    let source = network.source.as_ref();
    match parsed {
        Apdu::Unconfirmed { service: service::unconfirmed::I_AM, .. } => {
            for slot in live.iter().filter(|s| s.discovering.load(Ordering::Relaxed)) {
                slot.push(Heard::Apdu { station, source: source.cloned(), apdu: network.apdu.to_vec() });
            }
        }
        Apdu::Unconfirmed { service: service::unconfirmed::COV_NOTIFICATION, data } => {
            let Ok(notice) = CovNotification::parse(data) else { return };
            for slot in live.iter().filter(|s| s.process == notice.process && s.is_from(station, source)) {
                slot.keep(notice.object, notice.values.clone(), true);
            }
        }
        // A confirmed notification is kept like an unconfirmed one and answered with a SimpleACK, as the device
        // retries it until it is. Only one of ours (our process, from our device) is answered; a segmented one
        // is not understood and is left alone (D-493).
        Apdu::ConfirmedRequest {
            segment: None, service: confirmed::CONFIRMED_COV_NOTIFICATION, invoke, data, ..
        } => {
            let Ok(notice) = CovNotification::parse(data) else { return };
            let mut ours = false;
            for slot in live.iter().filter(|s| s.process == notice.process && s.is_from(station, source)) {
                slot.keep(notice.object, notice.values.clone(), true);
                ours = true;
            }
            if ours {
                acknowledge_notification(socket, station, source, invoke);
            }
        }
        Apdu::ComplexAck { .. }
        | Apdu::SimpleAck { .. }
        | Apdu::Error { .. }
        | Apdu::Reject { .. }
        | Apdu::Abort { server: true, .. } => {
            for slot in live.iter().filter(|s| s.is_from(station, source)) {
                slot.push(Heard::Apdu { station, source: source.cloned(), apdu: network.apdu.to_vec() });
            }
        }
        // a confirmed notification, another client's request, anything else: not ours to answer
        _ => {}
    }
}

/// The SimpleACK of a ConfirmedCOVNotification, sent from the receive task without waiting: a reply to a report,
/// which names no object and carries no value (the guard lets exactly this one reply through).
fn acknowledge_notification(socket: &UdpSocket, to: SocketAddrV4, source: Option<&Address>, invoke: u8) {
    let apdu = apdu::simple_ack(invoke, confirmed::CONFIRMED_COV_NOTIFICATION);
    let datagram = bvlc::frame(function::ORIGINAL_UNICAST, &npdu::encode(source, None, false, &apdu));
    if let Err(e) = guard::check_read_only(&datagram) {
        warn!(error = %e, "bacnet_ip: the acknowledgement of a notification was refused");
        return;
    }
    if let Err(e) = socket.try_send_to(&datagram, SocketAddr::V4(to)) {
        debug!(error = %e, "bacnet_ip.acknowledge_failed");
    }
}

/// How a Who-Is travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// To one station.
    Unicast(SocketAddrV4),
    /// A broadcast address of the local network.
    Broadcast(SocketAddrV4),
    /// Through the BBMD, which broadcasts it.
    Distribute(SocketAddrV4),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub i_am: IAm,
    pub station: SocketAddrV4,
    pub source: Option<Address>,
}

/// One device's use of a hub.
pub struct Link {
    hub: Arc<Hub>,
    slot: Arc<Slot>,
    heard: mpsc::Receiver<Heard>,
    invoke: u8,
    renewal: Option<JoinHandle<()>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(t) = self.renewal.take() {
            t.abort();
        }
    }
}

async fn send_checked(socket: &UdpSocket, datagram: &[u8], to: SocketAddrV4) -> Result<(), TxError> {
    guard::check_read_only(datagram).map_err(TxError::Bad)?;
    socket.send_to(datagram, to).await.map(drop).map_err(|e| TxError::Lost(format!("send to {to}: {e}")))
}

impl Link {
    pub async fn open(local: Local, process: u32, bbmd: Option<SocketAddrV4>) -> Result<Link, String> {
        let hub = open_hub(local).await?;
        let (queue, heard) = mpsc::channel(QUEUE);
        let slot = Arc::new(Slot {
            peer: Mutex::new(None),
            bbmd,
            discovering: AtomicBool::new(false),
            registration_refused: AtomicBool::new(false),
            process,
            notices: Mutex::default(),
            notified: Notify::new(),
            queue,
            listener: Mutex::new(None),
        });
        lock(&hub.slots).push(Arc::downgrade(&slot));
        // not from 0 every time: a late reply of an earlier connection should not match
        let invoke = (now_utc().timestamp_subsec_micros() % 251) as u8;
        Ok(Link { hub, slot, heard, invoke, renewal: None })
    }

    pub fn local_port(&self) -> u16 {
        self.hub.socket.local_addr().map_or(0, |a| a.port())
    }

    pub fn set_peer(&self, peer: Peer) {
        *lock(&self.slot.peer) = Some(peer);
    }

    pub fn peer(&self) -> Option<Peer> {
        lock(&self.slot.peer).clone()
    }

    pub fn registration_refused(&self) -> bool {
        self.slot.registration_refused.load(Ordering::Relaxed)
    }

    fn drain(&mut self) {
        while self.heard.try_recv().is_ok() {}
    }

    async fn next(&mut self, deadline: Instant) -> Option<Heard> {
        tokio::time::timeout_at(deadline, self.heard.recv()).await.ok().flatten()
    }

    /// Register with the BBMD as a foreign device and keep the registration alive at half its time-to-live.
    pub async fn register(&mut self, ttl: u16, timeout: Duration) -> Result<(), TxError> {
        let Some(bbmd) = self.slot.bbmd else { return Ok(()) };
        self.drain();
        let datagram = bvlc::register_foreign_device(ttl);
        send_checked(&self.hub.socket, &datagram, bbmd).await?;
        let deadline = Instant::now() + timeout;
        loop {
            match self.next(deadline).await {
                Some(Heard::Result(bvlc::result::SUCCESS)) => break,
                Some(Heard::Result(code)) => {
                    return Err(TxError::Refused(format!(
                        "the BBMD {bbmd} refused the foreign device registration (BVLC result 0x{code:04X})"
                    )))
                }
                Some(_) => {}
                None => {
                    return Err(TxError::Refused(format!(
                        "no answer from the BBMD {bbmd} to the foreign device registration within {} ms",
                        timeout.as_millis()
                    )))
                }
            }
        }
        let socket = self.hub.socket.clone();
        let every = Duration::from_secs(u64::from(ttl.max(2) / 2));
        self.renewal = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                if let Err(e) = send_checked(&socket, &datagram, bbmd).await {
                    warn!(bbmd = %bbmd, error = ?e, "bacnet_ip.registration_renewal_failed");
                }
            }
        }));
        Ok(())
    }

    /// Who-Is, and the first I-Am that is from the device asked for: the instance `want` when given, else any
    /// device at the station asked.
    pub async fn who_is(
        &mut self,
        reach: Reach,
        remote: Option<&Address>,
        want: Option<u32>,
        wait: Duration,
    ) -> Result<Option<Found>, TxError> {
        self.drain();
        let data = service::who_is(want.map(|i| (i, i)));
        let request = apdu::unconfirmed(service::unconfirmed::WHO_IS, &data);
        let network = npdu::encode(remote, None, false, &request);
        let (to, datagram) = match reach {
            Reach::Unicast(a) => (a, bvlc::frame(function::ORIGINAL_UNICAST, &network)),
            Reach::Broadcast(a) => (a, bvlc::frame(function::ORIGINAL_BROADCAST, &network)),
            Reach::Distribute(a) => (a, bvlc::frame(function::DISTRIBUTE_BROADCAST, &network)),
        };
        self.slot.discovering.store(true, Ordering::Relaxed);
        let found = match send_checked(&self.hub.socket, &datagram, to).await {
            Err(e) => Err(e),
            Ok(()) => Ok(self.await_i_am(reach, remote, want, Instant::now() + wait).await),
        };
        self.slot.discovering.store(false, Ordering::Relaxed);
        found
    }

    async fn await_i_am(
        &mut self,
        reach: Reach,
        remote: Option<&Address>,
        want: Option<u32>,
        deadline: Instant,
    ) -> Option<Found> {
        loop {
            let Heard::Apdu { station, source, apdu } = self.next(deadline).await? else { continue };
            let Ok(Apdu::Unconfirmed { service: service::unconfirmed::I_AM, data }) = apdu::parse(&apdu) else {
                continue;
            };
            let Ok(i_am) = IAm::parse(data) else { continue };
            if want.is_some_and(|w| w != i_am.device.instance) {
                continue;
            }
            if let Reach::Unicast(asked) = reach {
                if station != asked {
                    continue;
                }
            }
            if let Some(r) = remote {
                if source.as_ref().is_none_or(|s| s.network != r.network || (!r.mac.is_empty() && s.mac != r.mac)) {
                    continue;
                }
            } else if matches!(reach, Reach::Unicast(_)) && source.is_some() {
                continue;
            }
            return Some(Found { i_am, station, source });
        }
    }

    fn datagram(peer: &Peer, expecting_reply: bool, apdu: &[u8]) -> Vec<u8> {
        bvlc::frame(function::ORIGINAL_UNICAST, &npdu::encode(peer.remote.as_ref(), None, expecting_reply, apdu))
    }

    fn next_invoke(&mut self) -> u8 {
        self.invoke = self.invoke.wrapping_add(1);
        self.invoke
    }

    /// Send a request without waiting for its answer (cancelling a subscription on close).
    pub async fn tell(&mut self, request: &Request, max_apdu: u16) {
        let Some(peer) = self.peer() else { return };
        let invoke = self.next_invoke();
        let datagram = Self::datagram(&peer, true, &request.apdu(invoke, max_apdu, false));
        if let Err(e) = send_checked(&self.hub.socket, &datagram, peer.addr).await {
            debug!(error = ?e, "bacnet_ip.send_failed");
        }
    }

    async fn acknowledge(&self, peer: &Peer, invoke: u8, ack: Ack) -> Result<(), TxError> {
        let apdu = apdu::segment_ack(ack.negative, invoke, ack.sequence, ack.window);
        send_checked(&self.hub.socket, &Self::datagram(peer, false, &apdu), peer.addr).await
    }

    /// One confirmed request and its reply, reassembled when it comes in segments. `timeout` is for the reply,
    /// and again for each further segment.
    pub async fn confirmed(
        &mut self,
        request: &Request,
        max_apdu: u16,
        segments: bool,
        timeout: Duration,
    ) -> Result<Reply, TxError> {
        let peer = self.peer().ok_or_else(|| TxError::Lost("no device address".into()))?;
        self.drain();
        let invoke = self.next_invoke();
        let datagram = Self::datagram(&peer, true, &request.apdu(invoke, max_apdu, segments));
        send_checked(&self.hub.socket, &datagram, peer.addr).await?;
        let mut deadline = Instant::now() + timeout;
        let mut assembly: Option<Reassembly> = None;
        let mut asked_again = false;
        loop {
            let Some(heard) = self.next(deadline).await else {
                match &assembly {
                    // a lost segment or a lost acknowledgement: say where we are, once
                    Some(a) if !asked_again => {
                        asked_again = true;
                        self.acknowledge(&peer, invoke, a.last_ack()).await?;
                        deadline = Instant::now() + timeout;
                        continue;
                    }
                    _ => return Err(TxError::Timeout),
                }
            };
            let Heard::Apdu { apdu, .. } = heard else { continue };
            let Ok(reply) = apdu::parse(&apdu) else { continue };
            if reply.reply_invoke() != Some(invoke) {
                continue; // a late reply to an earlier request
            }
            let service = request.service();
            let wrong = |s: u8| TxError::Bad(format!("a reply for service {s} to service {service}"));
            match reply {
                Apdu::SimpleAck { service: s, .. } if s == service => return Ok(Reply::Simple),
                Apdu::ComplexAck { service: s, .. } if s != service => return Err(wrong(s)),
                Apdu::ComplexAck { segment: None, data, .. } => return Ok(Reply::Data(data.to_vec())),
                Apdu::ComplexAck { segment: Some(segment), data, .. } => {
                    if !segments {
                        return Err(TxError::Bad("a segmented reply although segments were not accepted".into()));
                    }
                    let step = match &mut assembly {
                        Some(a) => a.push(segment, data),
                        // a repeat of some later segment before the first: wait for the first
                        None if segment.sequence != 0 => continue,
                        None => Reassembly::start(segment, data).map(|(a, step)| {
                            assembly = Some(a);
                            step
                        }),
                    }
                    .map_err(TxError::Bad)?;
                    match step {
                        Step::Wait => {}
                        Step::Send(ack) => self.acknowledge(&peer, invoke, ack).await?,
                        Step::Done(ack, all) => {
                            self.acknowledge(&peer, invoke, ack).await?;
                            return Ok(Reply::Data(all));
                        }
                    }
                    deadline = Instant::now() + timeout;
                }
                Apdu::SimpleAck { service: s, .. } => return Err(wrong(s)),
                Apdu::Error { class, code, .. } => return Err(TxError::Error { class, code }),
                Apdu::Reject { reason, .. } => return Err(TxError::Reject(reason)),
                Apdu::Abort { reason, .. } => return Err(TxError::Abort(reason)),
                _ => {}
            }
        }
    }

    /// The latest notification of an object.
    pub fn notice(&self, object: ObjectId) -> Option<Notice> {
        lock(&self.slot.notices).latest.get(&object).cloned()
    }

    /// Put what a read said in place of the notification.
    pub fn keep(&self, object: ObjectId, values: Vec<(PropertyRef, Vec<BacValue>)>) {
        self.slot.keep(object, values, false);
    }

    /// What to do with each notification the device sends (or none).
    pub fn set_listener(&self, listener: Option<Listener>) {
        *lock(&self.slot.listener) = listener;
    }

    pub fn forget(&self, object: ObjectId) {
        lock(&self.slot.notices).latest.remove(&object);
    }

    /// Wait until the object has a notification, or `wait` is over.
    pub async fn wait_notice(&self, object: ObjectId, wait: Duration) {
        let deadline = Instant::now() + wait;
        while self.notice(object).is_none() {
            if tokio::time::timeout_at(deadline, self.slot.notified.notified()).await.is_err() {
                return;
            }
        }
    }
}
