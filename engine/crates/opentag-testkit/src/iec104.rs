//! An IEC 60870-5-104 controlled station (server) over TCP for tests: several common addresses, points of every
//! monitor type with and without time tags and with any quality bits, general and counter interrogation, spontaneous
//! and periodic transmission, an end of initialisation, and fault switches.
//!
//! It frames and encodes with its own code (nothing is shared with `opentag-iec104`, so that a mistake in the codec
//! cannot cancel itself out). It counts every ASDU it receives by type: **anything that is not an interrogation or a
//! read command is refused with a negative confirmation and counted** ([`Seen::forbidden`]). Loopback only.
//!
//! [`Iec104Sim::start_redundant`] is one station with several ports, as a station with two network cards: data goes over the
//! one connection that was started last, and every port has faults and counts of its own. With TLS settings
//! ([`crate::pki::Authority::server`]) the ports speak TLS and want a certificate of the client.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::ServerConfig;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, WriteHalf};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;

use crate::lock;

pub const IV: u8 = 0x80;
pub const NT: u8 = 0x40;
pub const SB: u8 = 0x20;
pub const BL: u8 = 0x10;
pub const OV: u8 = 0x01;

/// The value of a point, which also says its type.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Data {
    Single(bool),
    /// 0 intermediate, 1 off, 2 on, 3 indeterminate.
    Double(u8),
    Step(i8, bool),
    Bits(u32),
    Normalized(i16),
    /// M_ME_ND_1: normalised, no quality descriptor.
    NormalizedNoQuality(i16),
    Scaled(i16),
    Float(f32),
    /// The binary counter reading.
    Counter(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    None,
    Cp24 { millis: u16, minute: u8, invalid: bool },
    Cp56 { millis: u16, minute: u8, hour: u8, day: u8, month: u8, year: u8, summer: bool, invalid: bool },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub data: Data,
    /// Quality bits (IV, NT, SB, BL, OV) as in the octet. For a counter: the whole BCR octet (sequence, CY, CA, IV).
    pub quality: u8,
    pub tag: Tag,
}

impl Point {
    pub fn new(data: Data) -> Self {
        Self { data, quality: 0, tag: Tag::None }
    }

    pub fn with_quality(mut self, quality: u8) -> Self {
        self.quality = quality;
        self
    }

    pub fn with_tag(mut self, tag: Tag) -> Self {
        self.tag = tag;
        self
    }

    /// The type id this point is sent as.
    pub fn type_id(&self) -> u8 {
        let base = match self.data {
            Data::Single(_) => (1, 2, 30),
            Data::Double(_) => (3, 4, 31),
            Data::Step(..) => (5, 6, 32),
            Data::Bits(_) => (7, 8, 33),
            Data::Normalized(_) => (9, 10, 34),
            Data::NormalizedNoQuality(_) => return 21,
            Data::Scaled(_) => (11, 12, 35),
            Data::Float(_) => (13, 14, 36),
            Data::Counter(_) => (15, 16, 37),
        };
        match self.tag {
            Tag::None => base.0,
            Tag::Cp24 { .. } => base.1,
            Tag::Cp56 { .. } => base.2,
        }
    }

    fn element(&self) -> Vec<u8> {
        let q = self.quality;
        let mut b = match self.data {
            Data::Single(on) => vec![(q & 0xF0) | u8::from(on)],
            Data::Double(s) => vec![(q & 0xF0) | (s & 3)],
            Data::Step(v, transient) => vec![(v as u8 & 0x7F) | if transient { 0x80 } else { 0 }, q],
            Data::Bits(v) => {
                let mut b = v.to_le_bytes().to_vec();
                b.push(q);
                b
            }
            Data::Normalized(v) | Data::Scaled(v) => {
                let mut b = v.to_le_bytes().to_vec();
                b.push(q);
                b
            }
            Data::NormalizedNoQuality(v) => v.to_le_bytes().to_vec(),
            Data::Float(v) => {
                let mut b = v.to_le_bytes().to_vec();
                b.push(q);
                b
            }
            Data::Counter(v) => {
                let mut b = v.to_le_bytes().to_vec();
                b.push(q);
                b
            }
        };
        // time tags are not allowed on the type without a quality descriptor (21) but encode them as asked
        match self.tag {
            Tag::None => {}
            Tag::Cp24 { millis, minute, invalid } => {
                b.extend(millis.to_le_bytes());
                b.push((minute & 0x3F) | if invalid { 0x80 } else { 0 });
            }
            Tag::Cp56 { millis, minute, hour, day, month, year, summer, invalid } => {
                b.extend(millis.to_le_bytes());
                b.push((minute & 0x3F) | if invalid { 0x80 } else { 0 });
                b.push((hour & 0x1F) | if summer { 0x80 } else { 0 });
                b.push(day & 0x1F);
                b.push(month & 0x0F);
                b.push(year & 0x7F);
            }
        }
        b
    }
}

/// What the station does wrong, or differently.
#[derive(Debug, Clone, Default)]
pub struct Behaviour {
    /// Answer STARTDT act with nothing.
    pub no_startdt_con: bool,
    /// Receive I frames and say nothing at all: no confirmation, no S frame (the client's t1 expires).
    pub mute: bool,
    /// Do not answer TESTFR act.
    pub ignore_testfr: bool,
    /// Answer a general interrogation with a negative ACT_CON (P/N bit).
    pub negative_gi: bool,
    /// Send no ACT_TERM.
    pub no_term: bool,
    /// Wait this long before ACT_CON of an interrogation.
    pub gi_delay: Duration,
    /// Wait this long before ACT_TERM.
    pub term_delay: Duration,
    /// Objects per ASDU of an interrogation's data (0: 8).
    pub objects_per_asdu: usize,
    /// Send runs of consecutive addresses as one ASDU with SQ = 1 (only for points without a time tag).
    pub sequence: bool,
    /// Add an ASDU of a type nobody reads (200) to every interrogation.
    pub unknown_type: bool,
    /// Add a cut-short ASDU (an object count that does not fit) to every interrogation.
    pub truncated_asdu: bool,
    /// The N(S) of the next I frame jumps by 2 (once).
    pub bad_sequence: bool,
    /// The next S frame acknowledges frames the client never sent (once).
    pub bad_ack: bool,
    /// Send every frame one byte per TCP write.
    pub split: bool,
    /// Close the connection when the next I frame arrives.
    pub hang_up: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Seen {
    pub connections: u64,
    pub startdt: u64,
    pub stopdt: u64,
    pub testfr_act: u64,
    pub testfr_con: u64,
    /// S frames received, and the N(R) of each.
    pub s_frames: Vec<u16>,
    pub i_frames: u64,
    /// ASDU type ids received, with a count each.
    pub types: BTreeMap<u8, u64>,
    /// Every type id received that is not 100, 101 or 102: commands, set points, clock sync, resets, parameters.
    pub forbidden: Vec<u8>,
    /// `(common address, QOI)` of every general interrogation.
    pub interrogations: Vec<(u16, u8)>,
    /// `(common address, QCC)` of every counter interrogation.
    pub counter_interrogations: Vec<(u16, u8)>,
    /// A counter interrogation that asked for a freeze or reset (FRZ != 0).
    pub freezes: u64,
    pub reads: Vec<(u16, u32)>,
    /// An I frame whose N(S) was not the one expected.
    pub bad_client_sequence: u64,
    /// I frames on a connection of a redundant station that was not the one with data transfer.
    pub not_started: u64,
    /// Why TLS connections were refused.
    pub tls_refused: Vec<String>,
    /// The originator addresses seen in the interrogations.
    pub originators: Vec<u8>,
}

/// What the ports of a station have in common.
#[derive(Default)]
struct Points {
    points: BTreeMap<(u16, u32), Point>,
    stations: Vec<u16>,
    /// The number of connections there were, which is the name of the newest.
    connections: u64,
    /// The connection that was started last, and may send data when the station is redundant.
    started: u64,
}

struct State {
    station: Arc<Mutex<Points>>,
    /// One connection at a time has data transfer.
    redundant: bool,
    behaviour: Behaviour,
    seen: Seen,
    outboxes: Vec<mpsc::UnboundedSender<Push>>,
}

enum Push {
    Asdu(Vec<u8>),
    Raw(Vec<u8>),
    TestFr,
    Close,
}

struct Front {
    port: u16,
    state: Arc<Mutex<State>>,
    accept: Option<JoinHandle<()>>,
    tls: Option<Arc<ServerConfig>>,
}

impl Front {
    async fn listen(&mut self) -> std::io::Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", self.port)).await?;
        self.port = listener.local_addr()?.port();
        let (shared, tls) = (self.state.clone(), self.tls.clone().map(TlsAcceptor::from));
        self.accept = Some(tokio::spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                lock(&shared).seen.connections += 1;
                let _ = stream.set_nodelay(true);
                let (shared, tls) = (shared.clone(), tls.clone());
                connections.spawn(async move {
                    match tls {
                        None => serve(stream, shared).await,
                        Some(tls) => match tls.accept(stream).await {
                            Ok(stream) => serve(stream, shared).await,
                            Err(e) => lock(&shared).seen.tls_refused.push(e.to_string()),
                        },
                    }
                });
            }
        }));
        Ok(())
    }
}

impl Drop for Front {
    fn drop(&mut self) {
        if let Some(accept) = &self.accept {
            accept.abort();
        }
    }
}

pub struct Iec104Sim {
    station: Arc<Mutex<Points>>,
    fronts: Vec<Front>,
}

fn asdu(type_id: u8, sq: bool, count: usize, cause: u8, ca: u16, objects: &[u8]) -> Vec<u8> {
    let mut b = vec![type_id, count as u8 | if sq { 0x80 } else { 0 }, cause, 0];
    b.extend(ca.to_le_bytes());
    b.extend(objects);
    b
}

fn ioa(a: u32) -> [u8; 3] {
    [a as u8, (a >> 8) as u8, (a >> 16) as u8]
}

impl Iec104Sim {
    pub async fn start() -> std::io::Result<Self> {
        Self::start_on(1, false, None).await
    }

    /// The same station behind TLS.
    pub async fn start_tls(tls: Arc<ServerConfig>) -> std::io::Result<Self> {
        Self::start_on(1, false, Some(tls)).await
    }

    /// One station with `ports` ports, of whose connections one at a time has data transfer: the one started last.
    pub async fn start_redundant(ports: usize, tls: Option<Arc<ServerConfig>>) -> std::io::Result<Self> {
        Self::start_on(ports, true, tls).await
    }

    async fn start_on(ports: usize, redundant: bool, tls: Option<Arc<ServerConfig>>) -> std::io::Result<Self> {
        let station = Arc::new(Mutex::new(Points::default()));
        let mut fronts = Vec::new();
        for _ in 0..ports {
            let state = State {
                station: station.clone(),
                redundant,
                behaviour: Behaviour::default(),
                seen: Seen::default(),
                outboxes: Vec::new(),
            };
            let mut front = Front { port: 0, state: Arc::new(Mutex::new(state)), accept: None, tls: tls.clone() };
            front.listen().await?;
            fronts.push(front);
        }
        Ok(Self { station, fronts })
    }

    /// The first port.
    pub fn port(&self) -> u16 {
        self.port_of(0)
    }

    pub fn port_of(&self, front: usize) -> u16 {
        self.fronts[front].port
    }

    /// The faults of the first port.
    pub fn set_behaviour(&self, change: impl FnOnce(&mut Behaviour)) {
        self.set_behaviour_of(0, change);
    }

    pub fn set_behaviour_of(&self, front: usize, change: impl FnOnce(&mut Behaviour)) {
        change(&mut lock(&self.fronts[front].state).behaviour);
    }

    /// What the first port saw.
    pub fn seen(&self) -> Seen {
        self.seen_of(0)
    }

    pub fn seen_of(&self, front: usize) -> Seen {
        lock(&self.fronts[front].state).seen.clone()
    }

    /// Nobody can connect to this port any more, and its connections end.
    pub fn unplug(&mut self, front: usize) {
        if let Some(accept) = self.fronts[front].accept.take() {
            accept.abort();
        }
    }

    /// The port is there again.
    pub async fn plug_in(&mut self, front: usize) -> std::io::Result<()> {
        self.unplug(front);
        // the port comes free when the task that listened has ended
        for _ in 0..200 {
            if self.fronts[front].listen().await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.fronts[front].listen().await
    }

    /// Add or change a point without sending anything.
    pub fn set(&self, ca: u16, address: u32, point: Point) {
        let mut st = lock(&self.station);
        if !st.stations.contains(&ca) {
            st.stations.push(ca);
        }
        st.points.insert((ca, address), point);
    }

    fn push(&self, p: impl Fn() -> Push) {
        for front in &self.fronts {
            for o in &lock(&front.state).outboxes {
                let _ = o.send(p());
            }
        }
    }

    /// Change a point and send it with cause 3 (spontaneous) to every connection that has started data transfer.
    pub fn spontaneous(&self, ca: u16, address: u32, point: Point) {
        self.set(ca, address, point);
        self.report(3, ca, address, point);
    }

    /// Send a point with cause 1 (periodic), 2 (background scan) or any other cause, without changing it.
    pub fn report(&self, cause: u8, ca: u16, address: u32, point: Point) {
        let mut o = ioa(address).to_vec();
        o.extend(point.element());
        let a = asdu(point.type_id(), false, 1, cause, ca, &o);
        self.push(|| Push::Asdu(a.clone()));
    }

    /// An end of initialisation (M_EI_NA_1, cause 4) for `ca`: the station has restarted.
    pub fn restart(&self, ca: u16) {
        let a = asdu(70, false, 1, 4, ca, &[0, 0, 0, 0]);
        self.push(|| Push::Asdu(a.clone()));
    }

    /// Bytes on the wire as they are (a broken frame, a cut-short frame).
    pub fn send_raw(&self, bytes: &[u8]) {
        self.push(|| Push::Raw(bytes.to_vec()));
    }

    /// Send TESTFR act.
    pub fn send_testfr(&self) {
        self.push(|| Push::TestFr);
    }

    /// Close every connection (the listener keeps accepting).
    pub fn disconnect(&self) {
        self.push(|| Push::Close);
    }
}

struct Conn<S> {
    shared: Arc<Mutex<State>>,
    station: Arc<Mutex<Points>>,
    write: WriteHalf<S>,
    /// Its name among the connections of the station.
    id: u64,
    vs: u16,
    vr: u16,
    active: bool,
}

fn seq_add(a: u16, n: u16) -> u16 {
    ((u32::from(a) + u32::from(n)) % 32768) as u16
}

impl<S: AsyncRead + AsyncWrite> Conn<S> {
    /// Whether it may send data now.
    fn has_transfer(&self) -> bool {
        self.active && (!lock(&self.shared).redundant || lock(&self.station).started == self.id)
    }

    async fn out(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if lock(&self.shared).behaviour.split {
            for b in bytes {
                self.write.write_all(&[*b]).await?;
                self.write.flush().await?;
                tokio::task::yield_now().await;
            }
            Ok(())
        } else {
            self.write.write_all(bytes).await?;
            self.write.flush().await
        }
    }

    async fn u(&mut self, code: u8) -> std::io::Result<()> {
        self.out(&[0x68, 4, code, 0, 0, 0]).await
    }

    async fn s(&mut self) -> std::io::Result<()> {
        let bad = std::mem::take(&mut lock(&self.shared).behaviour.bad_ack);
        let nr = if bad { seq_add(self.vr, 100) } else { self.vr };
        let n = (nr << 1).to_le_bytes();
        self.out(&[0x68, 4, 1, 0, n[0], n[1]]).await
    }

    async fn i(&mut self, asdu: &[u8]) -> std::io::Result<()> {
        if std::mem::take(&mut lock(&self.shared).behaviour.bad_sequence) {
            self.vs = seq_add(self.vs, 2);
        }
        let (ns, nr) = ((self.vs << 1).to_le_bytes(), (self.vr << 1).to_le_bytes());
        let mut f = vec![0x68, (4 + asdu.len()) as u8, ns[0], ns[1], nr[0], nr[1]];
        f.extend(asdu);
        self.vs = seq_add(self.vs, 1);
        self.out(&f).await
    }

    async fn confirmation(&mut self, type_id: u8, ca: u16, cause: u8, body: u8) -> std::io::Result<()> {
        let a = asdu(type_id, false, 1, cause, ca, &[0, 0, 0, body]);
        self.i(&a).await
    }

    /// The data of an interrogation: points of `ca` for which `wanted` holds, grouped by type.
    async fn data(&mut self, ca: u16, cause: u8, wanted: impl Fn(&Point) -> bool) -> std::io::Result<()> {
        let (points, per, sequence): (Vec<(u32, Point)>, usize, bool) = {
            let Behaviour { objects_per_asdu, sequence, .. } = lock(&self.shared).behaviour.clone();
            let n = if objects_per_asdu == 0 { 8 } else { objects_per_asdu };
            let st = lock(&self.station);
            (
                st.points
                    .range((ca, 0)..=(ca, u32::MAX))
                    .filter(|(_, p)| wanted(p))
                    .map(|((_, a), p)| (*a, *p))
                    .collect(),
                n,
                sequence,
            )
        };
        let mut by_type: BTreeMap<u8, Vec<(u32, Point)>> = BTreeMap::new();
        for (a, p) in points {
            by_type.entry(p.type_id()).or_default().push((a, p));
        }
        for (type_id, list) in by_type {
            let mut rest = &list[..];
            while !rest.is_empty() {
                let timed = rest[0].1.tag != Tag::None;
                // a run of consecutive addresses as SQ = 1
                let run = if sequence && !timed {
                    rest.iter().enumerate().take_while(|(i, (a, _))| *a == rest[0].0 + *i as u32).count().min(per)
                } else {
                    1
                };
                if run > 1 {
                    let mut o = ioa(rest[0].0).to_vec();
                    for (_, p) in &rest[..run] {
                        o.extend(p.element());
                    }
                    let a = asdu(type_id, true, run, cause, ca, &o);
                    self.i(&a).await?;
                    rest = &rest[run..];
                } else {
                    let n = rest.len().min(per);
                    let mut o = Vec::new();
                    for (a, p) in &rest[..n] {
                        o.extend(ioa(*a));
                        o.extend(p.element());
                    }
                    let a = asdu(type_id, false, n, cause, ca, &o);
                    self.i(&a).await?;
                    rest = &rest[n..];
                }
            }
        }
        Ok(())
    }

    async fn interrogation(&mut self, type_id: u8, ca: u16, body: u8) -> std::io::Result<()> {
        let known = lock(&self.station).stations.contains(&ca);
        let behaviour = lock(&self.shared).behaviour.clone();
        if !known {
            // unknown common address: the command comes back with cause 46
            return self.confirmation(type_id, ca, 46, body).await;
        }
        if !behaviour.gi_delay.is_zero() {
            tokio::time::sleep(behaviour.gi_delay).await;
        }
        if behaviour.negative_gi {
            return self.confirmation(type_id, ca, 7 | 0x40, body).await;
        }
        self.confirmation(type_id, ca, 7, body).await?;
        if type_id == 100 {
            self.data(ca, 20, |p| !matches!(p.data, Data::Counter(_))).await?;
        } else {
            self.data(ca, 37, |p| matches!(p.data, Data::Counter(_))).await?;
        }
        if behaviour.unknown_type {
            let a = asdu(200, false, 1, 20, ca, &[1, 0, 0, 7]);
            self.i(&a).await?;
        }
        if behaviour.truncated_asdu {
            // M_ME_NC_1 announcing 5 objects and carrying one
            let mut o = vec![9, 0, 0];
            o.extend(1.5f32.to_le_bytes());
            o.push(0);
            let a = asdu(13, false, 5, 20, ca, &o);
            self.i(&a).await?;
        }
        if !behaviour.term_delay.is_zero() {
            tokio::time::sleep(behaviour.term_delay).await;
        }
        if !behaviour.no_term {
            self.confirmation(type_id, ca, 10, body).await?;
        }
        Ok(())
    }

    async fn asdu(&mut self, a: &[u8]) -> std::io::Result<()> {
        if a.len() < 6 {
            return Ok(());
        }
        let (type_id, cause, originator, ca) = (a[0], a[2] & 0x3F, a[3], u16::from_le_bytes([a[4], a[5]]));
        let body = a.get(9).copied().unwrap_or(0);
        {
            let mut st = lock(&self.shared);
            *st.seen.types.entry(type_id).or_default() += 1;
            if ![100, 101, 102].contains(&type_id) {
                st.seen.forbidden.push(type_id);
            }
        }
        match type_id {
            100 if cause == 6 => {
                {
                    let mut st = lock(&self.shared);
                    st.seen.interrogations.push((ca, body));
                    st.seen.originators.push(originator);
                }
                self.interrogation(100, ca, body).await
            }
            101 if cause == 6 => {
                {
                    let mut st = lock(&self.shared);
                    st.seen.counter_interrogations.push((ca, body));
                    if body >> 6 != 0 {
                        st.seen.freezes += 1;
                    }
                    st.seen.originators.push(originator);
                }
                self.interrogation(101, ca, body).await
            }
            102 => {
                let address = u32::from_le_bytes([a[6], a[7], a[8], 0]);
                lock(&self.shared).seen.reads.push((ca, address));
                let point = lock(&self.station).points.get(&(ca, address)).copied();
                match point {
                    Some(p) => {
                        let mut o = ioa(address).to_vec();
                        o.extend(p.element());
                        let m = asdu(p.type_id(), false, 1, 5, ca, &o);
                        self.i(&m).await
                    }
                    None => {
                        let m = asdu(102, false, 1, 47, ca, &ioa(address));
                        self.i(&m).await
                    }
                }
            }
            // a command, a set point, a clock synchronisation, a reset, a parameter: refused, never applied
            _ => {
                let mut m = a.to_vec();
                m[2] = 7 | 0x40;
                self.i(&m).await
            }
        }
    }
}

async fn serve<S: AsyncRead + AsyncWrite>(stream: S, shared: Arc<Mutex<State>>) {
    let (mut read, write) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let station = {
        let mut st = lock(&shared);
        st.outboxes.push(tx);
        st.station.clone()
    };
    let id = {
        let mut st = lock(&station);
        st.connections += 1;
        st.connections
    };
    let mut conn = Conn { shared: shared.clone(), station, write, id, vs: 0, vr: 0, active: false };
    let mut buf = vec![0u8; 4096];
    let mut held: VecDeque<u8> = VecDeque::new();
    let _ = async {
        loop {
            tokio::select! {
                got = read.read(&mut buf) => {
                    let n = got?;
                    if n == 0 { return Ok::<(), std::io::Error>(()); }
                    held.extend(&buf[..n]);
                    while held.len() >= 2 {
                        let len = usize::from(held[1]);
                        if held.len() < 2 + len { break; }
                        let frame: Vec<u8> = held.drain(..2 + len).collect();
                        if frame.len() < 6 { continue; }
                        let c = [frame[2], frame[3], frame[4], frame[5]];
                        if c[0] & 1 == 0 {
                            lock(&shared).seen.i_frames += 1;
                            if lock(&shared).redundant && !conn.has_transfer() {
                                lock(&shared).seen.not_started += 1;
                                return Ok(()); // an I frame on a stopped connection ends it
                            }
                            if lock(&shared).behaviour.hang_up { return Ok(()); }
                            let ns = u16::from_le_bytes([c[0], c[1]]) >> 1;
                            if ns != conn.vr { lock(&shared).seen.bad_client_sequence += 1; }
                            conn.vr = seq_add(ns, 1);
                            if lock(&shared).behaviour.mute { continue; }
                            conn.asdu(&frame[6..]).await?;
                            conn.s().await?;
                        } else if c[0] & 3 == 1 {
                            let nr = u16::from_le_bytes([c[2], c[3]]) >> 1;
                            lock(&shared).seen.s_frames.push(nr);
                        } else {
                            match c[0] {
                                0x07 => {
                                    lock(&shared).seen.startdt += 1;
                                    if !lock(&shared).behaviour.no_startdt_con {
                                        conn.active = true;
                                        lock(&conn.station).started = conn.id;
                                        conn.u(0x0B).await?;
                                    }
                                }
                                0x13 => { lock(&shared).seen.stopdt += 1; conn.active = false; conn.u(0x23).await?; }
                                0x43 => {
                                    lock(&shared).seen.testfr_act += 1;
                                    if !lock(&shared).behaviour.ignore_testfr { conn.u(0x83).await?; }
                                }
                                0x83 => lock(&shared).seen.testfr_con += 1,
                                _ => {}
                            }
                        }
                    }
                }
                push = rx.recv() => {
                    match push {
                        None | Some(Push::Close) => return Ok(()),
                        Some(Push::Asdu(a)) => if conn.has_transfer() { conn.i(&a).await?; },
                        Some(Push::Raw(b)) => conn.out(&b).await?,
                        Some(Push::TestFr) => conn.u(0x43).await?,
                    }
                }
            }
        }
    }
    .await;
}
