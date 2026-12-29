//! A DNP3 outstation over TCP, UDP or a serial line (D-773) for tests: points with flags and variations, class 1..3 event buffers, multi-fragment
//! responses that wait for CONFIRM, unsolicited responses, link requests and fault switches.
//!
//! It frames and encodes with its own code (a bit-by-bit CRC, its own object layouts) and shares nothing with
//! `opentag-dnp3`, so that a mistake in the codec cannot cancel itself out. It counts every application function
//! code it receives; **anything that writes or operates is refused and counted** ([`Seen::forbidden`]).
//! Loopback only.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

use crate::lock;

pub const ONLINE: u8 = 0x01;
pub const RESTART: u8 = 0x02;
pub const COMM_LOST: u8 = 0x04;
pub const REMOTE_FORCED: u8 = 0x08;
pub const OVER_RANGE: u8 = 0x20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Type {
    Binary,
    DoubleBit,
    BinaryOutput,
    Counter,
    FrozenCounter,
    Analog,
    AnalogOutput,
}

impl Type {
    const ALL: [Type; 7] = [
        Type::Binary,
        Type::DoubleBit,
        Type::BinaryOutput,
        Type::Counter,
        Type::FrozenCounter,
        Type::Analog,
        Type::AnalogOutput,
    ];

    fn static_group(self) -> u8 {
        match self {
            Type::Binary => 1,
            Type::DoubleBit => 3,
            Type::BinaryOutput => 10,
            Type::Counter => 20,
            Type::FrozenCounter => 21,
            Type::Analog => 30,
            Type::AnalogOutput => 40,
        }
    }

    fn event_group(self) -> u8 {
        match self {
            Type::Binary => 2,
            Type::DoubleBit => 4,
            Type::BinaryOutput => 11,
            Type::Counter => 22,
            Type::FrozenCounter => 23,
            Type::Analog => 32,
            Type::AnalogOutput => 42,
        }
    }

    /// (static variation, event variation) a new point reports in: flags, and events with absolute time.
    fn defaults(self) -> (u8, u8) {
        match self {
            Type::Binary | Type::DoubleBit | Type::BinaryOutput => (2, 2),
            Type::Counter => (1, 5),
            Type::FrozenCounter => (1, 5),
            Type::Analog => (1, 7),
            Type::AnalogOutput => (1, 7),
        }
    }
}

#[derive(Debug, Clone)]
struct Point {
    value: f64,
    flags: u8,
    static_var: u8,
    event_var: u8,
    class: u8,
}

#[derive(Debug, Clone)]
struct Event {
    id: u64,
    class: u8,
    kind: Type,
    index: u16,
    value: f64,
    flags: u8,
    time_ms: u64,
    variation: u8,
}

/// What the outstation does wrong, or differently.
#[derive(Debug, Clone, Default)]
pub struct Behaviour {
    /// Read requests and say nothing.
    pub mute: bool,
    /// Close the connection when the next request arrives.
    pub hang_up: bool,
    /// Spoil the CRC of the last data block of every reply.
    pub corrupt_crc: bool,
    /// Send every reply one byte per TCP write.
    pub split: bool,
    pub delay: Duration,
    /// Largest application fragment; a larger reply is cut and every part but the last waits for a CONFIRM.
    pub fragment: usize,
    /// IIN1.4: the clock is not set.
    pub need_time: bool,
    /// Refuse g30 reads of this variation with IIN2.1.
    pub refuse_analog_variation: Option<u8>,
    /// Answer ENABLE_UNSOLICITED with IIN2.0.
    pub refuse_unsolicited: bool,
    /// Add an object header no master knows to every READ reply.
    pub unknown_object: bool,
    /// Send user data as CONFIRMED_USER_DATA after a RESET_LINK_STATES.
    pub confirmed_link: bool,
    /// Time relative events (g2v3, g4v3) against an unsynchronised common time (g51v2).
    pub unsynchronised_cto: bool,
    /// Send an unsolicited response by itself, as a real outstation does: when an event of a class the master
    /// enabled (ENABLE_UNSOLICITED) is queued, and again for the rest once the last one was confirmed. Without
    /// it only [`Dnp3Outstation::send_unsolicited`] sends one.
    pub auto_unsolicited: bool,
    /// Send the start-up message, an unsolicited response without objects that asks for a CONFIRM, when a
    /// connection is made (and after [`Dnp3Outstation::restart_in_place`]).
    pub startup_null_unsolicited: bool,
    /// Send an unsolicited response again, with the same sequence number, when no CONFIRM came within this time.
    pub unsolicited_retry: Option<Duration>,
    /// Ignore this many CONFIRMs of unsolicited responses (as if they were lost on the way).
    pub drop_unsolicited_confirms: u32,
    /// Do not hear this many CONFIRMED_USER_DATA frames of the master.
    pub lose_confirmed_frames: u32,
    /// Take this many CONFIRMED_USER_DATA frames in without acknowledging them (the acknowledgement was lost).
    pub lose_link_acks: u32,
    /// Answer the next CONFIRMED_USER_DATA with NACK: the link was not reset (the outstation has restarted).
    pub forget_link: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Seen {
    /// Application requests by function code, CONFIRMs included.
    pub functions: BTreeMap<u8, u64>,
    /// Anything but CONFIRM, READ, ENABLE_UNSOLICITED and DISABLE_UNSOLICITED: writes, controls, freezes, restarts.
    pub forbidden: Vec<u8>,
    /// The object headers `(group, variation)` of every READ, in order.
    pub reads: Vec<Vec<(u8, u8)>>,
    pub connections: u64,
    pub link_acks: u64,
    pub link_status_replies: u64,
    /// Unsolicited responses the master confirmed.
    pub unsolicited_confirms: u64,
    /// Unsolicited responses sent (retransmissions not counted), and retransmissions.
    pub unsolicited_sent: u64,
    pub unsolicited_retries: u64,
    /// CONFIRMs that did not match what the outstation was waiting for: an unsolicited one (UNS bit) whose sequence
    /// number is not that of the response awaiting it, or a solicited one that does not match its response.
    pub confirm_mismatches: u64,
    /// Requests (not CONFIRMs) that arrived while an earlier one was not yet answered or a response still waited
    /// for its CONFIRM: a master that keeps one request on the wire at a time never causes one.
    pub overlapping_requests: u64,
    /// Requests (not CONFIRMs) received, answered or not yet.
    pub requests_received: u64,
    /// Requests whose application sequence number is not the previous request's plus one (CONFIRMs and
    /// unsolicited confirms do not count).
    pub request_sequence_breaks: u64,
    /// The classes (1..3) of every ENABLE_UNSOLICITED, in order.
    pub enabled: Vec<Vec<u8>>,
    /// RESET_LINK_STATES and CONFIRMED_USER_DATA frames of the master, and how many of these came with the frame count bit
    /// of the one before (a repeat, which is acknowledged and not used again).
    pub link_resets: u64,
    pub confirmed_frames: u64,
    pub repeated_frames: u64,
    /// UDP: datagrams that did not hold whole frames.
    pub broken_datagrams: u64,
}

struct State {
    address: u16,
    master: u16,
    points: BTreeMap<(Type, u16), Point>,
    events: VecDeque<Event>,
    event_limit: usize,
    next_event: u64,
    overflow: bool,
    restarted: bool,
    behaviour: Behaviour,
    seen: Seen,
    /// Classes 1..3 the master enabled for unsolicited responses on the connection that is up.
    unsolicited_enabled: [bool; 3],
    /// Events in an unsolicited response that waits for its CONFIRM: no solicited response carries them meanwhile.
    in_flight: Vec<u64>,
    /// To the connection that is up.
    outbox: Option<mpsc::UnboundedSender<Push>>,
}

impl State {
    fn new(address: u16, master: u16) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(State {
            address,
            master,
            points: BTreeMap::new(),
            events: VecDeque::new(),
            event_limit: 100,
            next_event: 0,
            overflow: false,
            restarted: true,
            behaviour: Behaviour { fragment: 2048, ..Behaviour::default() },
            seen: Seen::default(),
            unsolicited_enabled: [false; 3],
            in_flight: Vec::new(),
            outbox: None,
        }))
    }
}

enum Push {
    /// An unsolicited response with every queued event, whether its class was enabled or not.
    Unsolicited,
    /// Events were queued: send the enabled ones if the behaviour says so.
    Events,
    /// The outstation restarted without dropping the connection.
    Restarted,
    LinkStatusRequest,
    Close,
}

/// What the frames travel over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Tcp,
    Udp,
    Serial,
}

impl Transport {
    /// The `params.transport` of a device that reaches it.
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Tcp => "tcp",
            Transport::Udp => "udp",
            Transport::Serial => "serial",
        }
    }
}

pub struct Dnp3Outstation {
    transport: Transport,
    host: String,
    port: u16,
    #[cfg(unix)]
    _bus: Option<crate::serial::SerialBus>,
    state: Arc<Mutex<State>>,
    accept: JoinHandle<()>,
}

impl Drop for Dnp3Outstation {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl Dnp3Outstation {
    /// An outstation with link address `address` serving the master `master`, on a free loopback port.
    pub async fn start(address: u16, master: u16) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let state = State::new(address, master);
        let shared = state.clone();
        let accept = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                let _ = stream.set_nodelay(true);
                lock(&shared).seen.connections += 1;
                let (read, write) = stream.into_split();
                connections.spawn(serve(read, Output::Stream(Box::new(write)), shared.clone()));
            }
        });
        Ok(Self::new(Transport::Tcp, "127.0.0.1".into(), port, state, accept))
    }

    /// The same outstation on a free UDP port. Each address a master sends from counts as a connection.
    pub async fn start_udp(address: u16, master: u16) -> std::io::Result<Self> {
        let socket = Arc::new(UdpSocket::bind(("127.0.0.1", 0)).await?);
        let port = socket.local_addr()?.port();
        let state = State::new(address, master);
        let shared = state.clone();
        let accept = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            let mut masters: HashMap<SocketAddr, tokio::io::DuplexStream> = HashMap::new();
            let mut buf = vec![0u8; 65_535];
            loop {
                let Ok((n, from)) = socket.recv_from(&mut buf).await else { continue };
                let mut rest = buf[..n].to_vec();
                while take_frame(&mut rest).is_some() {}
                if !rest.is_empty() {
                    lock(&shared).seen.broken_datagrams += 1;
                }
                if let Some(to) = masters.get_mut(&from) {
                    if to.write_all(&buf[..n]).await.is_ok() {
                        continue;
                    }
                }
                let (mut to, read) = tokio::io::duplex(64 * 1024);
                lock(&shared).seen.connections += 1;
                connections.spawn(serve(read, Output::Datagrams(socket.clone(), from), shared.clone()));
                let _ = to.write_all(&buf[..n]).await;
                masters.insert(from, to);
            }
        });
        Ok(Self::new(Transport::Udp, "127.0.0.1".into(), port, state, accept))
    }

    /// The same outstation alone on a serial line.
    #[cfg(unix)]
    pub async fn start_serial(address: u16, master: u16) -> std::io::Result<Self> {
        let bus = crate::serial::SerialBus::open(false)?;
        let mut outstation = Self::start_on(&bus, address, master).await;
        outstation._bus = Some(bus);
        Ok(outstation)
    }

    /// One of several outstations of a serial line.
    #[cfg(unix)]
    pub async fn start_on(bus: &crate::serial::SerialBus, address: u16, master: u16) -> Self {
        let state = State::new(address, master);
        let (mut read, write) = tokio::io::split(bus.attach().await);
        let shared = state.clone();
        lock(&shared).seen.connections += 1;
        let accept = tokio::spawn(async move {
            serve(&mut read, Output::Stream(Box::new(write)), shared).await;
        });
        Self::new(Transport::Serial, bus.path().display().to_string(), 0, state, accept)
    }

    fn new(transport: Transport, host: String, port: u16, state: Arc<Mutex<State>>, accept: JoinHandle<()>) -> Self {
        Self {
            transport,
            host,
            port,
            #[cfg(unix)]
            _bus: None,
            state,
            accept,
        }
    }

    pub fn transport(&self) -> Transport {
        self.transport
    }

    /// The `host` of a device that reads this outstation: an IP address, or the path of the serial port.
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Change the behaviour.
    pub fn set_behaviour(&self, change: impl FnOnce(&mut Behaviour)) {
        change(&mut lock(&self.state).behaviour);
    }

    pub fn seen(&self) -> Seen {
        lock(&self.state).seen.clone()
    }

    /// Events not yet confirmed.
    pub fn pending_events(&self) -> usize {
        lock(&self.state).events.len()
    }

    pub fn set_event_limit(&self, limit: usize) {
        lock(&self.state).event_limit = limit;
    }

    /// Add or change a point without an event.
    pub fn set(&self, kind: Type, index: u16, value: f64, flags: u8) {
        let mut st = lock(&self.state);
        let (static_var, event_var) = kind.defaults();
        let point = st.points.entry((kind, index)).or_insert(Point { value, flags, static_var, event_var, class: 1 });
        point.value = value;
        point.flags = flags;
    }

    /// The variations and the event class (1..3; 0: no events) of a point that exists.
    pub fn configure(&self, kind: Type, index: u16, static_var: u8, event_var: u8, class: u8) {
        if let Some(p) = lock(&self.state).points.get_mut(&(kind, index)) {
            (p.static_var, p.event_var, p.class) = (static_var, event_var, class);
        }
    }

    /// Change a point and queue its event with the outstation time `time_ms`.
    pub fn change(&self, kind: Type, index: u16, value: f64, flags: u8, time_ms: u64) {
        self.set(kind, index, value, flags);
        let mut st = lock(&self.state);
        let (class, variation) = st.points.get(&(kind, index)).map_or((1, 1), |p| (p.class, p.event_var));
        if class == 0 {
            return;
        }
        let id = st.next_event;
        st.next_event += 1;
        st.events.push_back(Event { id, class, kind, index, value, flags, time_ms, variation });
        while st.events.len() > st.event_limit {
            st.events.pop_front();
            st.overflow = true;
        }
        let auto = st.behaviour.auto_unsolicited;
        drop(st);
        if auto {
            self.push(Push::Events);
        }
    }

    /// Classes 1..3 the master has enabled for unsolicited responses on the connection that is up.
    pub fn unsolicited_enabled(&self) -> [bool; 3] {
        lock(&self.state).unsolicited_enabled
    }

    /// A restart that keeps the connection: queued events are gone, IIN1.7 is on, unsolicited reporting is off
    /// again (the master has to enable it), and with `startup_null_unsolicited` the start-up message is sent.
    pub fn restart_in_place(&self) {
        {
            let mut st = lock(&self.state);
            st.restarted = true;
            st.overflow = false;
            st.events.clear();
            st.unsolicited_enabled = [false; 3];
        }
        self.push(Push::Restarted);
    }

    /// Send the queued events now as an unsolicited response.
    pub fn send_unsolicited(&self) {
        self.push(Push::Unsolicited);
    }

    pub fn request_link_status(&self) {
        self.push(Push::LinkStatusRequest);
    }

    /// A restart: the connection drops, the restart indication comes back and queued events are gone.
    pub fn restart(&self) {
        {
            let mut st = lock(&self.state);
            st.restarted = true;
            st.overflow = false;
            st.events.clear();
        }
        self.push(Push::Close);
    }

    /// Raise the restart indication without dropping the connection (cleared first by `clear_restart`).
    pub fn set_restart_indication(&self, on: bool) {
        lock(&self.state).restarted = on;
    }

    /// Drop the connection that is up.
    pub fn hang_up_now(&self) {
        self.push(Push::Close);
    }

    fn push(&self, push: Push) {
        if let Some(tx) = lock(&self.state).outbox.as_ref() {
            let _ = tx.send(push);
        }
    }
}

// --- link and transport ----------------------------------------------------------------

fn crc(data: &[u8]) -> [u8; 2] {
    let mut c: u16 = 0;
    for &byte in data {
        for bit in 0..8 {
            let mix = (c ^ u16::from(byte >> bit)) & 1;
            c >>= 1;
            if mix != 0 {
                c ^= 0xA6BC;
            }
        }
    }
    (!c).to_le_bytes()
}

fn link_frame(control: u8, dest: u16, src: u16, data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x05, 0x64, 5 + data.len() as u8, control];
    out.extend(dest.to_le_bytes());
    out.extend(src.to_le_bytes());
    let header = crc(&out);
    out.extend(header);
    for block in data.chunks(16) {
        out.extend_from_slice(block);
        out.extend(crc(block));
    }
    out
}

/// One frame from the front of `buf`: (control, destination, source, user data).
fn take_frame(buf: &mut Vec<u8>) -> Option<(u8, u16, u16, Vec<u8>)> {
    while buf.len() >= 10 {
        if buf[0] != 0x05 || buf[1] != 0x64 || buf[2] < 5 || crc(&buf[..8]) != [buf[8], buf[9]] {
            buf.remove(0);
            continue;
        }
        let user = usize::from(buf[2] - 5);
        let total = 10 + user + 2 * user.div_ceil(16);
        if buf.len() < total {
            return None;
        }
        let raw: Vec<u8> = buf.drain(..total).collect();
        let mut data = Vec::new();
        for block in raw[10..].chunks(18) {
            let (bytes, check) = block.split_at(block.len() - 2);
            if crc(bytes) != [check[0], check[1]] {
                return None;
            }
            data.extend_from_slice(bytes);
        }
        return Some((raw[3], u16::from_le_bytes([raw[4], raw[5]]), u16::from_le_bytes([raw[6], raw[7]]), data));
    }
    None
}

enum Output {
    Stream(Box<dyn AsyncWrite + Unpin + Send>),
    /// To the address the master sends from.
    Datagrams(Arc<UdpSocket>, SocketAddr),
}

struct Connection {
    write: Output,
    state: Arc<Mutex<State>>,
    transport_seq: u8,
    fcb: bool,
    link_reset: bool,
    /// The frame count bit the next CONFIRMED_USER_DATA of the master has; `None` until it resets the link.
    master_fcb: Option<bool>,
    request: Vec<u8>,
    /// Fragments still to send, and the events of the one that waits for a CONFIRM.
    queue: VecDeque<(Vec<u8>, Vec<u64>)>,
    awaiting: Option<(u8, Vec<u64>)>,
    unsolicited_seq: u8,
    unsolicited_awaiting: Option<(u8, Vec<u64>)>,
    /// The unsolicited response awaiting its CONFIRM, to send again, and when.
    unsolicited_resend: Option<(Vec<u8>, tokio::time::Instant)>,
    /// Requests received and not yet answered, with the time each is answered at (`Behaviour::delay`).
    pending: VecDeque<(tokio::time::Instant, Vec<u8>)>,
    last_request_seq: Option<u8>,
}

impl Connection {
    fn admit(&mut self, apdu: Vec<u8>) {
        let delay = {
            let mut st = lock(&self.state);
            st.seen.requests_received += 1;
            if !self.pending.is_empty() || self.awaiting.is_some() {
                st.seen.overlapping_requests += 1;
            }
            let seq = apdu[0] & 0x0F;
            if self.last_request_seq.is_some_and(|last| seq != (last + 1) & 0x0F) {
                st.seen.request_sequence_breaks += 1;
            }
            st.behaviour.delay
        };
        self.last_request_seq = Some(apdu[0] & 0x0F);
        self.pending.push_back((tokio::time::Instant::now() + delay, apdu));
    }

    /// Events an unsolicited response carries now: those of the enabled classes, or every one.
    fn unsolicited_events(&self, enabled_only: bool) -> Vec<Event> {
        let st = lock(&self.state);
        let sent: Vec<u64> = self.unsolicited_awaiting.iter().flat_map(|(_, ids)| ids.clone()).collect();
        st.events
            .iter()
            .filter(|e| !sent.contains(&e.id))
            .filter(|e| !enabled_only || st.unsolicited_enabled[usize::from(e.class.clamp(1, 3)) - 1])
            .take(40)
            .cloned()
            .collect()
    }

    /// The start-up message: no objects, IIN1.7, asks for a CONFIRM.
    async fn startup(&mut self) -> std::io::Result<()> {
        self.send_unsolicited(Vec::new()).await
    }

    /// Send an unsolicited response with these events (none: the null response).
    async fn send_unsolicited(&mut self, events: Vec<Event>) -> std::io::Result<()> {
        let (blocks, ids, retry) = {
            let st = lock(&self.state);
            (
                event_blocks(&events, &st.behaviour),
                events.iter().map(|e| e.id).collect::<Vec<u64>>(),
                st.behaviour.unsolicited_retry,
            )
        };
        let seq = self.unsolicited_seq & 0x0F;
        self.unsolicited_seq = self.unsolicited_seq.wrapping_add(1);
        let iin = iin_bytes(&lock(&self.state), &ids, 0);
        let mut fragment = vec![0xF0 | seq, 0x82, iin[0], iin[1]];
        blocks.into_iter().for_each(|b| fragment.extend(b.bytes));
        lock(&self.state).in_flight.clone_from(&ids);
        self.unsolicited_awaiting = Some((seq, ids));
        self.unsolicited_resend = retry.map(|r| (fragment.clone(), tokio::time::Instant::now() + r));
        lock(&self.state).seen.unsolicited_sent += 1;
        self.send_fragment(&fragment).await
    }

    /// Send what the enabled classes have queued, if nothing waits for a CONFIRM.
    async fn auto_unsolicited(&mut self) -> std::io::Result<()> {
        if self.unsolicited_awaiting.is_some() || !lock(&self.state).behaviour.auto_unsolicited {
            return Ok(());
        }
        let events = self.unsolicited_events(true);
        if events.is_empty() {
            return Ok(());
        }
        self.send_unsolicited(events).await
    }

    async fn resend_unsolicited(&mut self) -> std::io::Result<()> {
        let Some((fragment, _)) = self.unsolicited_resend.take() else { return Ok(()) };
        let retry = lock(&self.state).behaviour.unsolicited_retry;
        lock(&self.state).seen.unsolicited_retries += 1;
        self.unsolicited_resend = retry.map(|r| (fragment.clone(), tokio::time::Instant::now() + r));
        self.send_fragment(&fragment).await
    }

    async fn put(&mut self, mut bytes: Vec<u8>) -> std::io::Result<()> {
        let b = lock(&self.state).behaviour.clone();
        if b.corrupt_crc {
            let n = bytes.len() - 1;
            bytes[n] ^= 0xA5;
        }
        match &mut self.write {
            Output::Datagrams(socket, master) => socket.send_to(&bytes, *master).await.map(drop),
            Output::Stream(stream) if b.split => {
                for byte in bytes {
                    stream.write_all(&[byte]).await?;
                    stream.flush().await?;
                    tokio::task::yield_now().await;
                }
                Ok(())
            }
            Output::Stream(stream) => stream.write_all(&bytes).await,
        }
    }

    /// RESET_LINK_STATES or CONFIRMED_USER_DATA of the master: answer it. `true` when its data is to be used.
    async fn confirmed(&mut self, function: u8, fcb: bool) -> std::io::Result<bool> {
        const ACK: u8 = 0;
        const NACK: u8 = 1;
        let (answer, fresh) = {
            let mut st = lock(&self.state);
            if function == 0 {
                st.seen.link_resets += 1;
                self.master_fcb = Some(true);
                (Some(ACK), false)
            } else {
                st.seen.confirmed_frames += 1;
                if st.behaviour.lose_confirmed_frames > 0 {
                    st.behaviour.lose_confirmed_frames -= 1;
                    return Ok(false);
                }
                if std::mem::take(&mut st.behaviour.forget_link) {
                    self.master_fcb = None;
                }
                match self.master_fcb {
                    None => (Some(NACK), false),
                    Some(expected) => {
                        let fresh = fcb == expected;
                        if fresh {
                            self.master_fcb = Some(!expected);
                        } else {
                            st.seen.repeated_frames += 1;
                        }
                        let lost = st.behaviour.lose_link_acks > 0;
                        st.behaviour.lose_link_acks = st.behaviour.lose_link_acks.saturating_sub(1);
                        ((!lost).then_some(ACK), fresh)
                    }
                }
            }
        };
        if let Some(answer) = answer {
            let (master, address) = self.addresses();
            self.put(link_frame(answer, master, address, &[])).await?;
        }
        Ok(fresh)
    }

    fn addresses(&self) -> (u16, u16) {
        let st = lock(&self.state);
        (st.master, st.address)
    }

    async fn send_fragment(&mut self, fragment: &[u8]) -> std::io::Result<()> {
        let (master, address) = self.addresses();
        let confirmed = lock(&self.state).behaviour.confirmed_link;
        if confirmed && !self.link_reset {
            self.put(link_frame(0x40, master, address, &[])).await?; // RESET_LINK_STATES
            self.link_reset = true;
            self.fcb = true;
        }
        let chunks: Vec<&[u8]> = fragment.chunks(249).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let mut header = self.transport_seq & 0x3F;
            self.transport_seq = self.transport_seq.wrapping_add(1);
            if i == 0 {
                header |= 0x40;
            }
            if i + 1 == chunks.len() {
                header |= 0x80;
            }
            let mut data = vec![header];
            data.extend_from_slice(chunk);
            let control = if confirmed {
                // CONFIRMED_USER_DATA with FCV and the alternating FCB
                let c = 0x40 | 0x10 | 3 | if self.fcb { 0x20 } else { 0 };
                self.fcb = !self.fcb;
                c
            } else {
                0x44
            };
            self.put(link_frame(control, master, address, &data)).await?;
        }
        Ok(())
    }

    async fn send_next(&mut self) -> std::io::Result<()> {
        if let Some((fragment, events)) = self.queue.pop_front() {
            let control = fragment[0];
            self.awaiting = (control & 0x20 != 0).then_some((control & 0x0F, events));
            self.send_fragment(&fragment).await?;
        }
        Ok(())
    }

    fn drop_events(&self, ids: &[u64]) {
        let mut st = lock(&self.state);
        st.events.retain(|e| !ids.contains(&e.id));
        if st.events.len() < st.event_limit {
            st.overflow = false;
        }
    }

    /// An unsolicited response with every queued event, enabled class or not (a test sending one by hand).
    async fn unsolicited(&mut self) -> std::io::Result<()> {
        let events = self.unsolicited_events(false);
        self.send_unsolicited(events).await
    }

    /// One application request. `false`: close the connection.
    async fn application(&mut self, apdu: &[u8]) -> std::io::Result<bool> {
        if apdu.len() < 2 {
            return Ok(true);
        }
        let (control, function) = (apdu[0], apdu[1]);
        let seq = control & 0x0F;
        let behaviour = {
            let mut st = lock(&self.state);
            *st.seen.functions.entry(function).or_default() += 1;
            if !matches!(function, 0x00 | 0x01 | 0x14 | 0x15) {
                st.seen.forbidden.push(function);
            }
            st.behaviour.clone()
        };
        if function == 0x00 {
            if control & 0x10 != 0 {
                if lock(&self.state).behaviour.drop_unsolicited_confirms > 0 {
                    // a CONFIRM lost on the way: the master sent it, the outstation never saw it
                    lock(&self.state).behaviour.drop_unsolicited_confirms -= 1;
                } else if self.unsolicited_awaiting.as_ref().is_some_and(|(s, _)| *s == seq) {
                    let (_, ids) = self.unsolicited_awaiting.take().expect("checked");
                    self.unsolicited_resend = None;
                    {
                        let mut st = lock(&self.state);
                        st.seen.unsolicited_confirms += 1;
                        st.in_flight.clear();
                    }
                    self.drop_events(&ids);
                    self.auto_unsolicited().await?; // what was queued meanwhile
                } else {
                    lock(&self.state).seen.confirm_mismatches += 1;
                }
            } else if self.awaiting.as_ref().is_some_and(|(s, _)| *s == seq) {
                let (_, ids) = self.awaiting.take().expect("checked");
                self.drop_events(&ids);
                self.send_next().await?;
            } else {
                lock(&self.state).seen.confirm_mismatches += 1;
            }
            return Ok(true);
        }
        if behaviour.hang_up {
            lock(&self.state).behaviour.hang_up = false;
            return Ok(false);
        }
        if behaviour.mute {
            return Ok(true);
        }
        self.queue.clear();
        self.awaiting = None;
        match function {
            0x01 => {
                let items = read_items(&apdu[2..]);
                lock(&self.state).seen.reads.push(items.iter().map(|i| (i.0, i.1)).collect());
                self.queue = fragments(&lock(&self.state), &items, seq);
                self.send_next().await?;
            }
            0x14 | 0x15 => {
                let classes: Vec<u8> = read_items(&apdu[2..])
                    .iter()
                    .filter(|(g, v, _)| *g == 60 && (2..=4).contains(v))
                    .map(|(_, v, _)| v - 1)
                    .collect();
                {
                    let mut st = lock(&self.state);
                    if function == 0x14 {
                        st.seen.enabled.push(classes.clone());
                    }
                    if !behaviour.refuse_unsolicited {
                        for c in &classes {
                            st.unsolicited_enabled[usize::from(*c) - 1] = function == 0x14;
                        }
                    }
                }
                let second = if behaviour.refuse_unsolicited { 0x01 } else { 0 };
                let iin = iin_bytes(&lock(&self.state), &[], second);
                self.send_fragment(&[0xC0 | seq, 0x81, iin[0], iin[1]]).await?;
                // events that were waiting for the class to be enabled
                self.auto_unsolicited().await?;
            }
            _ => {
                // writes, controls, freezes, restarts: no such function here
                let iin = iin_bytes(&lock(&self.state), &[], 0x01);
                self.send_fragment(&[0xC0 | seq, 0x81, iin[0], iin[1]]).await?;
            }
        }
        Ok(true)
    }
}

async fn serve(mut read: impl AsyncRead + Unpin, write: Output, state: Arc<Mutex<State>>) {
    let (tx, mut pushes) = mpsc::unbounded_channel();
    {
        let mut st = lock(&state);
        st.outbox = Some(tx);
        st.unsolicited_enabled = [false; 3]; // a new connection starts with unsolicited reporting off
        st.in_flight.clear();
    }
    let startup = lock(&state).behaviour.startup_null_unsolicited;
    let mut c = Connection {
        write,
        state,
        transport_seq: 0,
        fcb: true,
        link_reset: false,
        master_fcb: None,
        request: Vec::new(),
        queue: VecDeque::new(),
        awaiting: None,
        unsolicited_seq: 0,
        unsolicited_awaiting: None,
        unsolicited_resend: None,
        pending: VecDeque::new(),
        last_request_seq: None,
    };
    if startup && c.startup().await.is_err() {
        return;
    }
    let mut wire = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let answer_at = c.pending.front().map(|(at, _)| *at);
        let resend_at = c.unsolicited_resend.as_ref().map(|(_, at)| *at);
        tokio::select! {
            push = pushes.recv() => {
                let sent = match push {
                    Some(Push::Unsolicited) => c.unsolicited().await,
                    Some(Push::Events) => c.auto_unsolicited().await,
                    Some(Push::Restarted) => {
                        c.unsolicited_awaiting = None;
                        c.unsolicited_resend = None;
                        lock(&c.state).in_flight.clear();
                        c.unsolicited_seq = 0;
                        if lock(&c.state).behaviour.startup_null_unsolicited { c.startup().await } else { Ok(()) }
                    }
                    Some(Push::LinkStatusRequest) => {
                        let (master, address) = c.addresses();
                        c.put(link_frame(0x49, master, address, &[])).await
                    }
                    Some(Push::Close) | None => return,
                };
                if sent.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep_until(answer_at.unwrap_or_else(tokio::time::Instant::now)), if answer_at.is_some() => {
                if let Some((_, apdu)) = c.pending.pop_front() {
                    match c.application(&apdu).await {
                        Ok(true) => {}
                        _ => return,
                    }
                }
            }
            () = tokio::time::sleep_until(resend_at.unwrap_or_else(tokio::time::Instant::now)), if resend_at.is_some() => {
                if c.resend_unsolicited().await.is_err() {
                    return;
                }
            }
            got = read.read(&mut buf) => {
                let Ok(n @ 1..) = got else { return };
                wire.extend_from_slice(&buf[..n]);
                while let Some((control, dest, src, data)) = take_frame(&mut wire) {
                    let (master, address) = c.addresses();
                    if dest != address || src != master || control & 0x80 == 0 {
                        continue; // not for us: say nothing
                    }
                    if control & 0x40 == 0 {
                        let mut st = lock(&c.state);
                        match control & 0x0F {
                            0 => st.seen.link_acks += 1,
                            11 => st.seen.link_status_replies += 1,
                            _ => {}
                        }
                        continue;
                    }
                    let used = match control & 0x0F {
                        f @ (0 | 3) => match c.confirmed(f, control & 0x20 != 0).await {
                            Ok(used) => used,
                            Err(_) => return,
                        },
                        4 => true,
                        _ => false,
                    };
                    if !used || data.is_empty() {
                        continue;
                    }
                    let header = data[0];
                    if header & 0x40 != 0 {
                        c.request.clear();
                    }
                    c.request.extend_from_slice(&data[1..]);
                    if header & 0x80 != 0 {
                        let apdu = std::mem::take(&mut c.request);
                        if apdu.len() < 2 {
                            continue;
                        }
                        if apdu[1] == 0x00 {
                            // a CONFIRM is answered at once; every other request after the delay, in order
                            match c.application(&apdu).await {
                                Ok(true) => {}
                                _ => return,
                            }
                        } else {
                            c.admit(apdu);
                        }
                    }
                }
            }
        }
    }
}

// --- application -----------------------------------------------------------------------

/// One object header of a READ: group, variation and, for a range qualifier, start and stop.
type Item = (u8, u8, Option<(u16, u16)>);

/// Every header of a READ.
fn read_items(mut data: &[u8]) -> Vec<Item> {
    let mut out = Vec::new();
    while data.len() >= 3 {
        let (g, v, q) = (data[0], data[1], data[2]);
        data = &data[3..];
        let range = match q {
            0x00 if data.len() >= 2 => {
                let r = (u16::from(data[0]), u16::from(data[1]));
                data = &data[2..];
                Some(r)
            }
            0x01 if data.len() >= 4 => {
                let r = (u16::from_le_bytes([data[0], data[1]]), u16::from_le_bytes([data[2], data[3]]));
                data = &data[4..];
                Some(r)
            }
            _ => None,
        };
        out.push((g, v, range));
    }
    out
}

fn iin_bytes(st: &State, sending: &[u64], second: u8) -> [u8; 2] {
    let mut first = 0u8;
    for e in st.events.iter().filter(|e| !sending.contains(&e.id) && !st.in_flight.contains(&e.id)) {
        first |= 1 << e.class;
    }
    if st.behaviour.need_time {
        first |= 0x10;
    }
    if st.restarted {
        first |= 0x80;
    }
    [first, second | if st.overflow { 0x08 } else { 0 }]
}

struct Block {
    bytes: Vec<u8>,
    events: Vec<u64>,
}

fn encode_value(out: &mut Vec<u8>, group: u8, variation: u8, value: f64, flags: u8, time_ms: u64, cto: u64) {
    let state = value as u8;
    match (group, variation) {
        (1 | 10, 2) | (2, 1) | (11, 1) => out.push(flags | (state << 7)),
        (2, 2) | (11, 2) => {
            out.push(flags | (state << 7));
            out.extend(&time_ms.to_le_bytes()[..6]);
        }
        (3, 2) | (4, 1) => out.push(flags | (state << 6)),
        (4, 2) => {
            out.push(flags | (state << 6));
            out.extend(&time_ms.to_le_bytes()[..6]);
        }
        (2 | 4, 3) => {
            out.push(flags | if group == 2 { state << 7 } else { state << 6 });
            out.extend(((time_ms - cto) as u16).to_le_bytes());
        }
        (20..=23, v) => {
            if !matches!((group, v), (20, 5 | 6) | (21, 9 | 10)) {
                out.push(flags);
            }
            if matches!(v, 2 | 6 | 10) {
                out.extend((value as u16).to_le_bytes());
            } else {
                out.extend((value as u32).to_le_bytes());
            }
            if (group == 21 && matches!(v, 5 | 6)) || (group >= 22 && matches!(v, 5 | 6)) {
                out.extend(&time_ms.to_le_bytes()[..6]);
            }
        }
        (30, 1) | (40, 1) => {
            out.push(flags);
            out.extend((value as i32).to_le_bytes());
        }
        (30, 2) | (40, 2) => {
            out.push(flags);
            out.extend((value as i16).to_le_bytes());
        }
        (30, 3) => out.extend((value as i32).to_le_bytes()),
        (30, 4) => out.extend((value as i16).to_le_bytes()),
        (30, 5) | (40, 3) => {
            out.push(flags);
            out.extend((value as f32).to_le_bytes());
        }
        (30, 6) | (40, 4) => {
            out.push(flags);
            out.extend(value.to_le_bytes());
        }
        (32 | 42, v) => {
            out.push(flags);
            match v {
                1 | 3 => out.extend((value as i32).to_le_bytes()),
                2 | 4 => out.extend((value as i16).to_le_bytes()),
                5 | 7 => out.extend((value as f32).to_le_bytes()),
                _ => out.extend(value.to_le_bytes()),
            }
            if matches!(v, 3 | 4 | 7 | 8) {
                out.extend(&time_ms.to_le_bytes()[..6]);
            }
        }
        _ => panic!("the test outstation cannot encode g{group}v{variation}"),
    }
}

/// Events in order, one header per run of the same object, with 16-bit index prefixes (qualifier 28).
fn event_blocks(events: &[Event], behaviour: &Behaviour) -> Vec<Block> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < events.len() {
        let (group, variation) = (events[at].kind.event_group(), events[at].variation);
        let run = events[at..]
            .iter()
            .take(20)
            .take_while(|e| e.kind.event_group() == group && e.variation == variation)
            .count();
        let slice = &events[at..at + run];
        let mut bytes = Vec::new();
        let relative = matches!(group, 2 | 4) && variation == 3;
        let cto = slice[0].time_ms;
        if relative {
            bytes.extend([51, if behaviour.unsynchronised_cto { 2 } else { 1 }, 0x07, 1]);
            bytes.extend(&cto.to_le_bytes()[..6]);
        }
        bytes.extend([group, variation, 0x28]);
        bytes.extend((run as u16).to_le_bytes());
        for e in slice {
            bytes.extend(e.index.to_le_bytes());
            encode_value(&mut bytes, group, variation, e.value, e.flags, e.time_ms, cto);
        }
        out.push(Block { bytes, events: slice.iter().map(|e| e.id).collect() });
        at += run;
    }
    out
}

/// Static data of one type: one header per run of consecutive indexes of the same variation (qualifier 00 or 01).
fn static_blocks(st: &State, kind: Type, variation: Option<u8>, range: Option<(u16, u16)>) -> Vec<Block> {
    let points: Vec<(u16, &Point)> = st
        .points
        .iter()
        .filter(|((k, i), _)| *k == kind && range.is_none_or(|(a, b)| (a..=b).contains(i)))
        .map(|((_, i), p)| (*i, p))
        .collect();
    let group = kind.static_group();
    let mut out = Vec::new();
    let mut at = 0;
    while at < points.len() {
        let var = variation.unwrap_or(points[at].1.static_var);
        let mut run = 1;
        while at + run < points.len()
            && run < 20
            && points[at + run].0 == points[at].0 + run as u16
            && variation.unwrap_or(points[at + run].1.static_var) == var
        {
            run += 1;
        }
        let (start, stop) = (points[at].0, points[at + run - 1].0);
        let mut bytes = vec![group, var];
        if stop < 256 {
            bytes.extend([0x00, start as u8, stop as u8]);
        } else {
            bytes.push(0x01);
            bytes.extend(start.to_le_bytes());
            bytes.extend(stop.to_le_bytes());
        }
        if matches!((group, var), (1 | 10, 1) | (3, 1)) {
            let width = if group == 3 { 2 } else { 1 };
            let mut packed = vec![0u8; (run * width).div_ceil(8)];
            for (n, (_, p)) in points[at..at + run].iter().enumerate() {
                packed[n * width / 8] |= (p.value as u8) << (n * width % 8);
            }
            bytes.extend(packed);
        } else {
            for (_, p) in &points[at..at + run] {
                // a frozen counter with time reports a fixed one
                encode_value(&mut bytes, group, var, p.value, p.flags, 1_000, 0);
            }
        }
        out.push(Block { bytes, events: Vec::new() });
        at += run;
    }
    out
}

/// A fragment to send and the events it carries.
type Fragment = (Vec<u8>, Vec<u64>);

fn fragments(st: &State, items: &[Item], seq: u8) -> VecDeque<Fragment> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut second = 0u8;
    for &(group, variation, range) in items {
        match (group, variation) {
            (60, 1) => Type::ALL.into_iter().for_each(|k| blocks.extend(static_blocks(st, k, None, None))),
            (60, 2..=4) => {
                let class = variation - 1;
                let events: Vec<Event> =
                    st.events.iter().filter(|e| e.class == class && !st.in_flight.contains(&e.id)).cloned().collect();
                blocks.extend(event_blocks(&events, &st.behaviour));
            }
            (g, v) => match Type::ALL.into_iter().find(|k| k.static_group() == g) {
                Some(Type::Analog) if st.behaviour.refuse_analog_variation == Some(v) => second |= 0x02,
                Some(kind) => blocks.extend(static_blocks(st, kind, (v != 0).then_some(v), range)),
                None => second |= 0x02,
            },
        }
    }
    if st.behaviour.unknown_object {
        blocks.push(Block { bytes: vec![70, 5, 0x07, 1, 0, 0], events: Vec::new() });
    }
    // pack the blocks into fragments
    let limit = st.behaviour.fragment.max(64);
    let mut packed: Vec<(Vec<u8>, Vec<u64>)> = vec![(Vec::new(), Vec::new())];
    for b in blocks {
        let last = packed.last_mut().expect("one fragment");
        if !last.0.is_empty() && 4 + last.0.len() + b.bytes.len() > limit {
            packed.push((b.bytes, b.events));
        } else {
            last.0.extend(b.bytes);
            last.1.extend(b.events);
        }
    }
    let count = packed.len();
    let sending: Vec<u64> = packed.iter().flat_map(|p| p.1.clone()).collect();
    let iin = iin_bytes(st, &sending, second);
    packed
        .into_iter()
        .enumerate()
        .map(|(i, (objects, events))| {
            let mut control = (seq + i as u8) & 0x0F;
            if i == 0 {
                control |= 0x80;
            }
            if i + 1 == count {
                control |= 0x40;
            }
            if !events.is_empty() || i + 1 < count {
                control |= 0x20;
            }
            let mut fragment = vec![control, 0x81, iin[0], iin[1]];
            fragment.extend(objects);
            (fragment, events)
        })
        .collect()
}
