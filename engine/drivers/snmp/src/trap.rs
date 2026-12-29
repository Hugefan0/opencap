//! Notifications on the push path (D-500): SNMPv1 traps, SNMPv2c traps and informs, received on a UDP socket and
//! turned into tag values.
//!
//! **What this module may send.** The driver sends no request but GET, GETNEXT and GETBULK (`conn.rs`, ADR-0008). A
//! received InformRequest has to be acknowledged (RFC 3416 section 4.2.7): that is a protocol reply, not a request, and
//! it is the only datagram this module ever sends: [`acknowledge`], to the address an authenticated InformRequest came
//! from, the same bytes as the InformRequest with one byte changed (the PDU type, InformRequest to Response), so the
//! request id and the variable bindings are the sender's own and the datagram is not longer than the one received (no
//! amplification). `tests/read_only.rs` allows the words `Trap` and `InformRequest` in the files of this module only and
//! requires exactly one `send_to`.
//!
//! **What it accepts.** One socket per bind address and port, shared by every device that names the same ones
//! ([`register`]); nothing is opened until a device asks, and the socket is closed when the last device leaves. A
//! datagram goes through, in order, and is dropped and counted at the first test it fails:
//!
//! 1. longer than [`MAX_PACKET`]: dropped (the receive buffer is one byte longer, so a truncated datagram is seen);
//! 2. from an address no device of the listener has: dropped before anything is parsed;
//! 3. over the rate the listener allows ([`RATE_PER_SECOND`], [`BURST`]): dropped;
//! 4. not a well formed SNMPv1 or v2c message with a notification PDU (strict BER: definite lengths, the lengths add
//!    up, no bytes left over; at most [`MAX_VARBINDS`] bindings): dropped. SNMPv3 is counted separately;
//! 5. a community that no device with that source address has: dropped.
//!
//! Nothing is ever sent for a datagram that fails a test. A trap is never answered; an inform that passed all five is.
//!
//! **What a notification becomes.** A v1 trap is translated to the v2 form of RFC 3584 section 3.1 ([`v1_to_v2`]).
//! Each variable binding whose OID equals the OID of a tag of the device is decoded as a GET reply would be (`value::decode`),
//! and goes to the sink with the time it was received: a trap carries `sysUpTime`, the agent's own clock in ticks since
//! it started, which says nothing about wall time (opentag does not know when the agent started), and no other time. A
//! binding that no tag reads is counted and dropped.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, SocketAddr};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentag_core::time::Timestamp;
use snmp2::{MessageType, Pdu};
use tokio::net::UdpSocket;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use opentag_core::config::{DType, Tag};
use opentag_core::metrics::METRICS;
use opentag_core::push::{PushSink, PushUpdate};
use opentag_core::sync::lock;
use opentag_core::value::TagValue;

use crate::address::parse_snmp_address;
use crate::conn::{arcs_of, raw_of};
use crate::value::{no_snmp_form, to_tag_value, Raw};

/// The longest datagram taken in. SNMP messages that fit an Ethernet frame are 1472 bytes; 8 KiB leaves room for a long
/// binding list and is small enough that parsing one costs microseconds.
pub const MAX_PACKET: usize = 8192;
/// The most variable bindings one notification may carry; more is dropped as malformed.
pub const MAX_VARBINDS: usize = 128;
/// Datagrams per second a listener works on, from addresses it knows, and the burst it allows. The rest is dropped and
/// counted: a flood from one agent address cannot take more than this much work.
pub const RATE_PER_SECOND: f64 = 2000.0;
pub const BURST: f64 = 500.0;
/// How long an inform is remembered, to tell a retransmission from a new one.
pub const INFORM_MEMORY: Duration = Duration::from_secs(60);
/// The most informs remembered per device.
pub const INFORM_REMEMBERED: usize = 128;

pub const SYS_UP_TIME: [u32; 9] = [1, 3, 6, 1, 2, 1, 1, 3, 0];
pub const SNMP_TRAP_OID: [u32; 11] = [1, 3, 6, 1, 6, 3, 1, 1, 4, 1, 0];
pub const SNMP_TRAP_ENTERPRISE: [u32; 11] = [1, 3, 6, 1, 6, 3, 1, 1, 4, 3, 0];
pub const SNMP_TRAP_ADDRESS: [u32; 10] = [1, 3, 6, 1, 6, 3, 18, 1, 3, 0];
pub const SNMP_TRAP_COMMUNITY: [u32; 10] = [1, 3, 6, 1, 6, 3, 18, 1, 4, 0];
/// snmpTraps (RFC 3418): the generic traps of SNMPv1 are `snmpTraps.1` to `snmpTraps.6`.
pub const SNMP_TRAPS: [u32; 9] = [1, 3, 6, 1, 6, 3, 1, 1, 5];

const T_INTEGER: u8 = 0x02;
const T_OCTETS: u8 = 0x04;
const T_SEQUENCE: u8 = 0x30;
const PDU_TRAP_V1: u8 = 0xa4;
const PDU_RESPONSE: u8 = 0xa2;
const PDU_INFORM: u8 = 0xa6;
const PDU_TRAP_V2: u8 = 0xa7;

// ------------------------------------------------------------------------------------------------ special tags

/// An address that no agent object has: a value the listener itself knows about the device's notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Special {
    /// `trap.last_oid`: `snmpTrapOID.0` of the last notification received from the device, as dotted text.
    LastOid,
    /// `trap.count`: the notifications received from the device since opentag started listening for it.
    Count,
}

/// The special address of a tag, if it is one (case does not matter).
pub fn special_address(text: &str) -> Option<Special> {
    match text.trim().to_ascii_lowercase().as_str() {
        "trap.last_oid" => Some(Special::LastOid),
        "trap.count" => Some(Special::Count),
        _ => None,
    }
}

impl Special {}

// ----------------------------------------------------------------------------------------------------- parsing

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Trap,
    Inform,
}

/// A notification in the v2 form (a v1 trap is translated).
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    /// 0 = SNMPv1, 1 = SNMPv2c: the version field of the message.
    pub version: u8,
    pub kind: Kind,
    pub community: Vec<u8>,
    /// The request id of a v2c notification (0 for a v1 trap).
    pub request_id: i32,
    pub varbinds: Vec<(Vec<u32>, Raw)>,
    /// Where the PDU's type byte is in the datagram.
    pdu_at: usize,
}

impl Notification {
    /// `snmpTrapOID.0`, the OID that says what happened.
    pub fn trap_oid(&self) -> Option<&[u32]> {
        self.varbinds.iter().find(|(o, _)| o == &SNMP_TRAP_OID).and_then(|(_, v)| match v {
            Raw::Oid(o) => Some(o.as_slice()),
            _ => None,
        })
    }
}

/// Why a datagram was not taken in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    Malformed,
    Version3,
    UnsupportedVersion,
    NotNotification,
    TooManyVarbinds,
}

impl Dropped {
    pub fn event(&self) -> Event {
        match self {
            Dropped::Malformed => Event::Malformed,
            Dropped::Version3 => Event::Version3,
            Dropped::UnsupportedVersion => Event::UnsupportedVersion,
            Dropped::NotNotification => Event::NotNotification,
            Dropped::TooManyVarbinds => Event::TooManyVarbinds,
        }
    }
}

/// One BER element: `(tag, content, what follows)`. Definite lengths of up to two bytes only; a datagram is at most
/// [`MAX_PACKET`] bytes.
fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = b.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = match first {
        0..=127 => (usize::from(first), rest),
        0x81 => {
            let (&n, rest) = rest.split_first()?;
            (usize::from(n), rest)
        }
        0x82 => {
            if rest.len() < 2 {
                return None;
            }
            (usize::from(rest[0]) << 8 | usize::from(rest[1]), &rest[2..])
        }
        _ => return None,
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

fn int_of(content: &[u8]) -> Option<i64> {
    if content.is_empty() || content.len() > 8 {
        return None;
    }
    let neg = content[0] & 0x80 != 0;
    Some(content.iter().fold(if neg { -1i64 } else { 0 }, |a, b| (a << 8) | i64::from(*b)))
}

fn integer(b: &[u8]) -> Option<(i64, &[u8])> {
    let (t, c, rest) = tlv(b)?;
    (t == T_INTEGER).then(|| int_of(c).map(|i| (i, rest)))?
}

/// The number of elements of a sequence's content, each a SEQUENCE (a variable binding); `None` when it is not one.
fn count_bindings(mut b: &[u8]) -> Option<usize> {
    let mut n = 0usize;
    while !b.is_empty() {
        let (t, _, rest) = tlv(b)?;
        if t != T_SEQUENCE {
            return None;
        }
        n += 1;
        b = rest;
    }
    Some(n)
}

/// A v1 trap's own fields (RFC 1157 section 4.1.6), as the translation needs them.
#[derive(Debug, Clone, PartialEq)]
pub struct V1Fields {
    pub enterprise: Vec<u32>,
    pub agent_addr: [u8; 4],
    pub generic: i64,
    pub specific: i64,
    pub timestamp: u32,
}

/// RFC 3584 section 3.1: the v2 form of a v1 trap: `sysUpTime.0`, `snmpTrapOID.0`, the bindings, then
/// `snmpTrapAddress.0`, `snmpTrapCommunity.0` and `snmpTrapEnterprise.0`. `None` for a generic-trap number that does not
/// exist or a specific-trap number that is not a number an OID can hold.
pub fn v1_to_v2(f: &V1Fields, varbinds: Vec<(Vec<u32>, Raw)>, community: &[u8]) -> Option<Vec<(Vec<u32>, Raw)>> {
    let trap_oid: Vec<u32> = match f.generic {
        0..=5 => SNMP_TRAPS.iter().copied().chain([u32::try_from(f.generic).ok()? + 1]).collect(),
        6 => f.enterprise.iter().copied().chain([0, u32::try_from(f.specific).ok()?]).collect(),
        _ => return None,
    };
    let mut out = Vec::with_capacity(varbinds.len() + 5);
    out.push((SYS_UP_TIME.to_vec(), Raw::TimeTicks(f.timestamp)));
    out.push((SNMP_TRAP_OID.to_vec(), Raw::Oid(trap_oid)));
    out.extend(varbinds);
    out.push((SNMP_TRAP_ADDRESS.to_vec(), Raw::IpAddress(f.agent_addr)));
    out.push((SNMP_TRAP_COMMUNITY.to_vec(), Raw::Octets(community.to_vec())));
    out.push((SNMP_TRAP_ENTERPRISE.to_vec(), Raw::Oid(f.enterprise.clone())));
    Some(out)
}

/// Parse one datagram. Pure; never panics (the library's decoder runs under `catch_unwind` all the same, and a panic is
/// a malformed datagram).
pub fn parse(datagram: &[u8]) -> Result<Notification, Dropped> {
    if datagram.len() > MAX_PACKET {
        return Err(Dropped::Malformed);
    }
    // the message: SEQUENCE { version, community, PDU }, nothing after it
    let (t, body, rest) = tlv(datagram).ok_or(Dropped::Malformed)?;
    if t != T_SEQUENCE || !rest.is_empty() {
        return Err(Dropped::Malformed);
    }
    let (version, body) = integer(body).ok_or(Dropped::Malformed)?;
    match version {
        0 | 1 => {}
        3 => return Err(Dropped::Version3),
        _ => return Err(Dropped::UnsupportedVersion),
    }
    let (t, community, body) = tlv(body).ok_or(Dropped::Malformed)?;
    if t != T_OCTETS {
        return Err(Dropped::Malformed);
    }
    let pdu_at = datagram.len() - body.len();
    let (pdu_tag, content, rest) = tlv(body).ok_or(Dropped::Malformed)?;
    if !rest.is_empty() {
        return Err(Dropped::Malformed);
    }
    let kind = match (pdu_tag, version) {
        (PDU_TRAP_V1, 0) | (PDU_TRAP_V2, 1) => Kind::Trap,
        (PDU_INFORM, 1) => Kind::Inform,
        (PDU_TRAP_V1 | PDU_TRAP_V2 | PDU_INFORM, _) => return Err(Dropped::Malformed),
        _ => return Err(Dropped::NotNotification),
    };
    // our own walk of the structure: the binding list has to end exactly where the PDU does, and its elements are counted
    let (request_id, expected) = if pdu_tag == PDU_TRAP_V1 {
        // enterprise OID, agent IpAddress, generic, specific, time-stamp, bindings
        let (t, _, r) = tlv(content).ok_or(Dropped::Malformed)?;
        let (t2, a, r) = tlv(r).ok_or(Dropped::Malformed)?;
        let (_, r) = integer(r).ok_or(Dropped::Malformed)?;
        let (_, r) = integer(r).ok_or(Dropped::Malformed)?;
        let (t3, _, r) = tlv(r).ok_or(Dropped::Malformed)?;
        let (t4, list, r) = tlv(r).ok_or(Dropped::Malformed)?;
        if t != 0x06 || t2 != 0x40 || a.len() != 4 || t3 != 0x43 || t4 != T_SEQUENCE || !r.is_empty() {
            return Err(Dropped::Malformed);
        }
        (0, count_bindings(list).ok_or(Dropped::Malformed)?)
    } else {
        let (id, r) = integer(content).ok_or(Dropped::Malformed)?;
        let (status, r) = integer(r).ok_or(Dropped::Malformed)?;
        let (index, r) = integer(r).ok_or(Dropped::Malformed)?;
        let (t, list, r) = tlv(r).ok_or(Dropped::Malformed)?;
        if t != T_SEQUENCE || !r.is_empty() || i32::try_from(id).is_err() {
            return Err(Dropped::Malformed);
        }
        // RFC 3416 section 4.2.6 and 4.2.7: error-status and error-index are 0 in a notification
        if kind == Kind::Inform && (status != 0 || index != 0) {
            return Err(Dropped::Malformed);
        }
        (id as i32, count_bindings(list).ok_or(Dropped::Malformed)?)
    };
    if expected > MAX_VARBINDS {
        return Err(Dropped::TooManyVarbinds);
    }
    // the values: the library's decoder, under a guard
    let decoded = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let pdu = Pdu::from_bytes(datagram).ok()?;
        let wanted = if kind == Kind::Inform { MessageType::InformRequest } else { MessageType::Trap };
        let v1 = pdu.message_type == MessageType::TrapV1;
        if !(pdu.message_type == wanted || v1) {
            return None;
        }
        let binds: Vec<(Vec<u32>, Raw)> =
            pdu.varbinds.clone().take(MAX_VARBINDS + 1).map(|(n, v)| (arcs_of(&n), raw_of(v))).collect();
        let fields = pdu.v1_trap_info.as_ref().map(|i| {
            let addr = match i.agent_addr {
                IpAddr::V4(a) => a.octets(),
                IpAddr::V6(_) => [0; 4],
            };
            V1Fields {
                enterprise: arcs_of(&i.enterprise),
                agent_addr: addr,
                generic: i.generic_trap,
                specific: i.specific_trap,
                timestamp: i.timestamp,
            }
        });
        Some((binds, fields))
    }))
    .ok()
    .flatten();
    let Some((binds, fields)) = decoded else { return Err(Dropped::Malformed) };
    if binds.len() != expected {
        return Err(Dropped::Malformed); // the library stopped at a binding it could not read
    }
    let varbinds = match (version, fields) {
        (0, Some(f)) => v1_to_v2(&f, binds, community).ok_or(Dropped::Malformed)?,
        (1, None) => {
            // RFC 3416 section 4.2.6: sysUpTime.0 first, snmpTrapOID.0 second
            let ok = binds.len() >= 2
                && binds[0].0 == SYS_UP_TIME
                && binds[1].0 == SNMP_TRAP_OID
                && matches!(binds[1].1, Raw::Oid(_));
            if !ok {
                return Err(Dropped::Malformed);
            }
            binds
        }
        _ => return Err(Dropped::Malformed),
    };
    Ok(Notification { version: version as u8, kind, community: community.to_vec(), request_id, varbinds, pdu_at })
}

/// The acknowledgement of an inform (RFC 3416 section 4.2.7): the InformRequest's own bytes with the PDU type changed to
/// Response. Same request id, same variable bindings, error-status and error-index 0 as [`parse`] checked.
pub fn response_to_inform(datagram: &[u8], n: &Notification) -> Vec<u8> {
    debug_assert!(n.kind == Kind::Inform && datagram[n.pdu_at] == PDU_INFORM);
    let mut out = datagram.to_vec();
    out[n.pdu_at] = PDU_RESPONSE;
    out
}

// -------------------------------------------------------------------------------------------------- the routes

/// Which tags of a device a notification's bindings go to.
#[derive(Debug, Default, Clone)]
pub struct Routes {
    /// OID -> `(tag name, dtype)`.
    pub by_oid: HashMap<Vec<u32>, Vec<(String, DType)>>,
    pub last_oid: Vec<(String, DType)>,
    pub count: Vec<(String, DType)>,
}

impl Routes {
    /// The tags a device's notifications can reach: enabled ones that read an OID with GET (not `next:`), and the special
    /// ones.
    pub fn from_tags(tags: &[Tag]) -> Self {
        let mut r = Routes::default();
        for t in tags.iter().filter(|t| t.enabled) {
            if let Some(s) = special_address(&t.address) {
                match s {
                    Special::LastOid => r.last_oid.push((t.name.clone(), t.dtype)),
                    Special::Count => r.count.push((t.name.clone(), t.dtype)),
                }
                continue;
            }
            if no_snmp_form(t.dtype).is_some() {
                continue;
            }
            if let Ok(a) = parse_snmp_address(&t.address) {
                if !a.next {
                    r.by_oid.entry(a.oid).or_default().push((t.name.clone(), t.dtype));
                }
            }
        }
        r
    }
}

/// What the notifications of one device leave behind: read by the device's polls and by the special tags. Lives as long
/// as the process (keyed by device id, like the rest of the driver's shared state).
#[derive(Debug, Default)]
pub struct DeviceState {
    count: AtomicU64,
    last_oid: Mutex<Option<Vec<u32>>>,
    /// The last value a notification gave each tag, and when it arrived (monotonic clock).
    recent: Mutex<HashMap<String, (Instant, TagValue)>>,
}

impl DeviceState {
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    pub fn last_oid(&self) -> Option<Vec<u32>> {
        lock(&self.last_oid).clone()
    }

    /// The value a notification gave `tag` at or after `since`, if one did. A poll that was on the wire at that time
    /// cannot say which came first, so it gives way to the notification (D-500).
    pub fn pushed_since(&self, tag: &str, since: Instant) -> Option<TagValue> {
        let g = lock(&self.recent);
        g.get(tag).filter(|(at, _)| *at >= since).map(|(_, v)| v.clone())
    }

    fn note(&self, at: Instant, updates: &[PushUpdate]) {
        let mut g = lock(&self.recent);
        for u in updates {
            g.insert(u.tag.clone(), (at, u.value.clone()));
        }
    }
}

// ------------------------------------------------------------------------------------------------------ counts

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// A notification that went to at least one device.
    Accepted,
    /// A response to an inform was sent.
    Acknowledged,
    /// An inform seen before (a retransmission): acknowledged again, not applied again.
    Repeated,
    /// A variable binding that no tag of the device reads.
    VarbindUnmatched,
    /// A datagram from an address that no device of the listener has.
    UnknownSource,
    /// A well formed notification whose community no device with that address has.
    BadCommunity,
    Malformed,
    Version3,
    UnsupportedVersion,
    /// A well formed message that is not a trap or an inform (a request, a response, a report).
    NotNotification,
    TooManyVarbinds,
    Oversize,
    RateLimited,
    /// A device's sink was closed while its notification was delivered.
    SinkClosed,
}

const EVENTS: [Event; 14] = [
    Event::Accepted,
    Event::Acknowledged,
    Event::Repeated,
    Event::VarbindUnmatched,
    Event::UnknownSource,
    Event::BadCommunity,
    Event::Malformed,
    Event::Version3,
    Event::UnsupportedVersion,
    Event::NotNotification,
    Event::TooManyVarbinds,
    Event::Oversize,
    Event::RateLimited,
    Event::SinkClosed,
];

impl Event {
    pub fn as_str(&self) -> &'static str {
        match self {
            Event::Accepted => "trap_accepted",
            Event::Acknowledged => "inform_acknowledged",
            Event::Repeated => "inform_repeated",
            Event::VarbindUnmatched => "varbind_unmatched",
            Event::UnknownSource => "unknown_source",
            Event::BadCommunity => "bad_community",
            Event::Malformed => "malformed",
            Event::Version3 => "version3_not_supported",
            Event::UnsupportedVersion => "unsupported_version",
            Event::NotNotification => "not_a_notification",
            Event::TooManyVarbinds => "too_many_varbinds",
            Event::Oversize => "oversize",
            Event::RateLimited => "rate_limited",
            Event::SinkClosed => "sink_closed",
        }
    }

    fn index(&self) -> usize {
        EVENTS.iter().position(|e| e == self).expect("listed")
    }
}

/// What one listener has counted. Also on `/metrics` as `driver_events_total{driver="snmp", event=...}` (all listeners).
#[derive(Default)]
pub struct Stats {
    counts: [AtomicU64; 14],
    warned: Mutex<[Option<Instant>; 14]>,
}

impl Stats {
    pub fn get(&self, e: Event) -> u64 {
        self.counts[e.index()].load(Ordering::Relaxed)
    }

    fn add(&self, e: Event, n: u64) {
        if n == 0 {
            return;
        }
        self.counts[e.index()].fetch_add(n, Ordering::Relaxed);
        METRICS.driver_events.with_label_values(&["snmp", e.as_str()]).inc_by(n);
    }

    /// Count a drop and say so in the log: at debug always, at warn the first time and then once a minute per reason.
    fn dropped(&self, e: Event, src: IpAddr) {
        self.add(e, 1);
        debug!(event = e.as_str(), source = %src, "snmp.notification_dropped");
        let mut w = lock(&self.warned);
        let now = Instant::now();
        if w[e.index()].is_none_or(|t| now.duration_since(t) >= Duration::from_secs(60)) {
            w[e.index()] = Some(now);
            warn!(event = e.as_str(), source = %src, total = self.get(e), "snmp.notification_dropped (counted; logged once a minute)");
        }
    }
}

// -------------------------------------------------------------------------------------------------- the listener

struct Bucket {
    tokens: f64,
    at: Instant,
}

struct Reg {
    id: u64,
    device_id: String,
    ips: Vec<IpAddr>,
    community: Vec<u8>,
    routes: Routes,
    sink: PushSink,
    state: Arc<DeviceState>,
    /// `(hash of the PDU, when)` of the informs seen lately.
    seen: Mutex<VecDeque<(u64, Instant)>>,
}

pub struct Listener {
    local: SocketAddr,
    stats: Arc<Stats>,
    regs: Mutex<Vec<Arc<Reg>>>,
    bucket: Mutex<Bucket>,
    shutdown: Notify,
    closed: AtomicBool,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

fn hash_of(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

impl Listener {
    fn regs_of(&self, ip: IpAddr) -> Vec<Arc<Reg>> {
        lock(&self.regs).iter().filter(|r| r.ips.contains(&ip)).cloned().collect()
    }

    fn admit(&self, at: Instant) -> bool {
        let mut b = lock(&self.bucket);
        let earned = at.saturating_duration_since(b.at).as_secs_f64() * RATE_PER_SECOND;
        b.tokens = (b.tokens + earned).min(BURST);
        b.at = at;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// One datagram that arrived from `src`. Returns the acknowledgement to send, if the datagram was an inform that passed
    /// every test. `at` is the monotonic receive time and `now` the wall time the values get.
    pub fn handle(&self, src: SocketAddr, datagram: &[u8], now: Timestamp, at: Instant) -> Option<Vec<u8>> {
        let ip = src.ip().to_canonical();
        if datagram.len() > MAX_PACKET {
            self.stats.dropped(Event::Oversize, ip);
            return None;
        }
        let regs = self.regs_of(ip);
        if regs.is_empty() {
            self.stats.dropped(Event::UnknownSource, ip);
            return None;
        }
        if !self.admit(at) {
            self.stats.dropped(Event::RateLimited, ip);
            return None;
        }
        let n = match parse(datagram) {
            Ok(n) => n,
            Err(d) => {
                self.stats.dropped(d.event(), ip);
                return None;
            }
        };
        let regs: Vec<Arc<Reg>> = regs.into_iter().filter(|r| r.community == n.community).collect();
        if regs.is_empty() {
            self.stats.dropped(Event::BadCommunity, ip);
            return None;
        }
        let digest = hash_of(&datagram[n.pdu_at..]);
        let mut applied = 0usize;
        let mut repeated = false;
        for reg in &regs {
            if n.kind == Kind::Inform && !reg.first_time(digest, at) {
                repeated = true;
                continue;
            }
            self.apply(reg, &n, now, at);
            applied += 1;
        }
        if applied > 0 {
            self.stats.add(Event::Accepted, 1);
        }
        if repeated {
            self.stats.add(Event::Repeated, 1);
        }
        (n.kind == Kind::Inform).then(|| response_to_inform(datagram, &n))
    }

    fn apply(&self, reg: &Reg, n: &Notification, now: Timestamp, at: Instant) {
        let mut updates: Vec<PushUpdate> = Vec::new();
        let mut unmatched = 0u64;
        for (oid, raw) in &n.varbinds {
            match reg.routes.by_oid.get(oid) {
                Some(tags) => {
                    for (name, dtype) in tags {
                        updates.push(PushUpdate { tag: name.clone(), value: to_tag_value(raw, *dtype, now) });
                    }
                }
                None => unmatched += 1,
            }
        }
        let count = reg.state.count.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(oid) = n.trap_oid() {
            *lock(&reg.state.last_oid) = Some(oid.to_vec());
            for (name, dtype) in &reg.routes.last_oid {
                updates
                    .push(PushUpdate { tag: name.clone(), value: to_tag_value(&Raw::Oid(oid.to_vec()), *dtype, now) });
            }
        }
        for (name, dtype) in &reg.routes.count {
            updates.push(PushUpdate { tag: name.clone(), value: to_tag_value(&Raw::Counter64(count), *dtype, now) });
        }
        // noted before it is delivered: a poll that finds a value here after its request started gives way to it
        reg.state.note(at, &updates);
        self.stats.add(Event::VarbindUnmatched, unmatched);
        let sent = updates.len();
        if reg.sink.push_all(updates) < sent && !reg.sink.is_open() {
            self.stats.add(Event::SinkClosed, 1);
        }
        debug!(device = %reg.device_id, kind = ?n.kind, tags = sent, unmatched, "snmp.notification");
    }
}

impl Reg {
    /// False for an inform seen before (same request id and bindings within [`INFORM_MEMORY`]): a retransmission.
    fn first_time(&self, digest: u64, at: Instant) -> bool {
        let mut seen = lock(&self.seen);
        while seen.front().is_some_and(|(_, t)| at.saturating_duration_since(*t) > INFORM_MEMORY) {
            seen.pop_front();
        }
        if seen.iter().any(|(h, _)| *h == digest) {
            return false;
        }
        if seen.len() >= INFORM_REMEMBERED {
            seen.pop_front();
        }
        seen.push_back((digest, at));
        true
    }
}

/// The one datagram this module sends: the response to an inform that passed every test, to where it came from.
async fn acknowledge(socket: &UdpSocket, to: SocketAddr, response: &[u8]) -> bool {
    socket.send_to(response, to).await.is_ok()
}

/// A receive error that means "the datagram did not fit the buffer" (WSAEMSGSIZE). Only Windows reports it: elsewhere
/// the datagram is cut to the buffer, which is why the buffer is one byte longer than [`MAX_PACKET`].
fn too_long(e: &std::io::Error) -> bool {
    cfg!(windows) && e.raw_os_error() == Some(10040)
}

async fn run(listener: Arc<Listener>, socket: UdpSocket) {
    // one byte more than the largest datagram taken in: a longer one is cut to this and seen as too long
    let mut buf = vec![0u8; MAX_PACKET + 1];
    loop {
        let received = tokio::select! {
            _ = listener.shutdown.notified() => break,
            r = socket.recv_from(&mut buf) => r,
        };
        let (n, src) = match received {
            Ok(x) => x,
            Err(e) if too_long(&e) => {
                // Windows gives a datagram longer than the buffer as an error, without where it came from
                listener.stats.dropped(Event::Oversize, IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
                continue;
            }
            Err(_) => {
                // an ICMP error for an earlier reply is reported as a receive error on some systems: carry on
                tokio::time::sleep(Duration::from_millis(1)).await;
                continue;
            }
        };
        let ip = src.ip().to_canonical();
        let ack = if n > MAX_PACKET {
            // only a known address is worth a counter of its own; an unknown one is counted as such
            if listener.regs_of(ip).is_empty() {
                listener.stats.dropped(Event::UnknownSource, ip);
            } else {
                listener.stats.dropped(Event::Oversize, ip);
            }
            None
        } else {
            listener.handle(src, &buf[..n], opentag_core::value::now_utc(), Instant::now())
        };
        if let Some(response) = ack {
            if acknowledge(&socket, src, &response).await {
                listener.stats.add(Event::Acknowledged, 1);
            }
        }
    }
    listener.closed.store(true, Ordering::SeqCst);
}

// ------------------------------------------------------------------------------------------------- the registry

type Key = (IpAddr, u16, u64);

/// The listeners that are open. A `tokio` mutex: opening a socket is awaited under it.
static REGISTRY: tokio::sync::Mutex<BTreeMap<Key, Arc<Listener>>> = tokio::sync::Mutex::const_new(BTreeMap::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// What a device gives the listener when it registers.
pub struct Spec {
    pub device_id: String,
    /// The addresses the device's notifications come from.
    pub ips: Vec<IpAddr>,
    pub community: Vec<u8>,
    pub routes: Routes,
    pub sink: PushSink,
    pub state: Arc<DeviceState>,
}

/// A device's place on a listener. [`Lease::release`] gives it back and closes the socket when it was the last; dropping
/// a lease does the same without waiting.
pub struct Lease {
    key: Key,
    id: u64,
    listener: Arc<Listener>,
    done: bool,
}

impl Lease {
    /// The address and port the socket is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.listener.local
    }

    pub fn stats(&self) -> Arc<Stats> {
        self.listener.stats.clone()
    }

    /// Leave the listener; when no device is left the socket is closed before this returns, so the port can be bound again.
    pub async fn release(mut self) {
        self.done = true;
        let handle = {
            let mut reg = REGISTRY.lock().await;
            let empty = {
                let mut regs = lock(&self.listener.regs);
                regs.retain(|r| r.id != self.id);
                regs.is_empty()
            };
            if empty {
                if reg.get(&self.key).is_some_and(|l| Arc::ptr_eq(l, &self.listener)) {
                    reg.remove(&self.key);
                }
                self.listener.shutdown.notify_one();
                lock(&self.listener.task).take()
            } else {
                None
            }
        };
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let empty = {
            let mut regs = lock(&self.listener.regs);
            regs.retain(|r| r.id != self.id);
            regs.is_empty()
        };
        if empty {
            // closed without being waited for: the listener is marked, and `register` replaces a marked one
            self.listener.closed.store(true, Ordering::SeqCst);
            if let Some(h) = lock(&self.listener.task).take() {
                h.abort();
            }
            if let Ok(mut reg) = REGISTRY.try_lock() {
                if reg.get(&self.key).is_some_and(|l| Arc::ptr_eq(l, &self.listener)) {
                    reg.remove(&self.key);
                }
            }
        }
    }
}

/// The local address the operating system uses to reach `peer`: where an agent's notifications would be sent to, if the
/// agent is configured with the address opentag is known by. (Nothing is sent: connecting a UDP socket only picks a route.)
pub fn auto_bind(peer: IpAddr) -> IpAddr {
    let unspecified: SocketAddr = match peer {
        IpAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    std::net::UdpSocket::bind(unspecified)
        .and_then(|s| s.connect((peer, 9)).map(|()| s))
        .and_then(|s| s.local_addr())
        .map(|a| a.ip())
        .unwrap_or(unspecified.ip())
}

/// Put a device on the listener for `bind` and `port` (opening it if no device has yet). `port` 0 asks for a port of the
/// system's choosing and a listener of its own.
pub async fn register(bind: IpAddr, port: u16, spec: Spec) -> Result<Lease, String> {
    let unique = if port == 0 { NEXT_ID.fetch_add(1, Ordering::Relaxed) } else { 0 };
    let key = (bind, port, unique);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let reg = Arc::new(Reg {
        id,
        device_id: spec.device_id,
        ips: spec.ips.into_iter().map(|i| i.to_canonical()).collect(),
        community: spec.community,
        routes: spec.routes,
        sink: spec.sink,
        state: spec.state,
        seen: Mutex::new(VecDeque::new()),
    });
    let mut map = REGISTRY.lock().await;
    if map.get(&key).is_some_and(|l| l.closed.load(Ordering::SeqCst)) {
        map.remove(&key);
    }
    // a listener opened on a port of the system's choosing is found by the port it got
    let found = map
        .iter()
        .find(|(k, l)| {
            !l.closed.load(Ordering::SeqCst) && (**k == key || (port != 0 && l.local == SocketAddr::new(bind, port)))
        })
        .map(|(k, l)| (*k, l.clone()));
    if let Some((key, l)) = found {
        lock(&l.regs).push(reg);
        return Ok(Lease { key, id, listener: l, done: false });
    }
    let socket = UdpSocket::bind((bind, port))
        .await
        .map_err(|e| format!("cannot listen for SNMP notifications on {bind}:{port}: {e}"))?;
    let local =
        socket.local_addr().map_err(|e| format!("cannot listen for SNMP notifications on {bind}:{port}: {e}"))?;
    let listener = Arc::new(Listener {
        local,
        stats: Arc::new(Stats::default()),
        regs: Mutex::new(vec![reg]),
        bucket: Mutex::new(Bucket { tokens: BURST, at: Instant::now() }),
        shutdown: Notify::new(),
        closed: AtomicBool::new(false),
        task: Mutex::new(None),
    });
    let handle = tokio::spawn(run(listener.clone(), socket));
    *lock(&listener.task) = Some(handle);
    map.insert(key, listener.clone());
    info!(address = %local, "snmp.trap_listener opened");
    Ok(Lease { key, id, listener, done: false })
}

/// What the listener bound to `local` has counted (for tests and diagnostics).
pub async fn listener_stats(local: SocketAddr) -> Option<Arc<Stats>> {
    REGISTRY.lock().await.values().find(|l| l.local == local).map(|l| l.stats.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(generic: i64, specific: i64) -> V1Fields {
        V1Fields {
            enterprise: vec![1, 3, 6, 1, 4, 1, 54321],
            agent_addr: [192, 0, 2, 7],
            generic,
            specific,
            timestamp: 4242,
        }
    }

    #[test]
    fn a_v1_trap_becomes_the_v2_form_of_rfc_3584() {
        let own = vec![(vec![1, 3, 6, 1, 4, 1, 54321, 1, 0], Raw::Integer(5))];
        let out = v1_to_v2(&f(6, 17), own.clone(), b"c").unwrap();
        assert_eq!(out[0], (SYS_UP_TIME.to_vec(), Raw::TimeTicks(4242)));
        assert_eq!(
            out[1],
            (SNMP_TRAP_OID.to_vec(), Raw::Oid(vec![1, 3, 6, 1, 4, 1, 54321, 0, 17])),
            "enterprise.0.specific"
        );
        assert_eq!(out[2], own[0]);
        assert_eq!(out[3], (SNMP_TRAP_ADDRESS.to_vec(), Raw::IpAddress([192, 0, 2, 7])));
        assert_eq!(out[4], (SNMP_TRAP_COMMUNITY.to_vec(), Raw::Octets(b"c".to_vec())));
        assert_eq!(out[5], (SNMP_TRAP_ENTERPRISE.to_vec(), Raw::Oid(vec![1, 3, 6, 1, 4, 1, 54321])));
        assert_eq!(out.len(), 6);
        // the six generic traps are snmpTraps.1 to snmpTraps.6: coldStart, warmStart, linkDown, linkUp,
        // authenticationFailure, egpNeighborLoss
        for (generic, last) in [(0, 1), (1, 2), (2, 3), (3, 4), (4, 5), (5, 6)] {
            let out = v1_to_v2(&f(generic, 0), vec![], b"c").unwrap();
            assert_eq!(out[1].1, Raw::Oid(vec![1, 3, 6, 1, 6, 3, 1, 1, 5, last]), "generic {generic}");
        }
        assert!(v1_to_v2(&f(7, 0), vec![], b"c").is_none());
        assert!(v1_to_v2(&f(-1, 0), vec![], b"c").is_none());
        assert!(v1_to_v2(&f(6, -1), vec![], b"c").is_none());
        assert!(v1_to_v2(&f(6, 4_294_967_296), vec![], b"c").is_none());
    }

    #[test]
    fn special_addresses_are_recognised_whatever_the_case() {
        assert_eq!(special_address("trap.count"), Some(Special::Count));
        assert_eq!(special_address(" TRAP.Last_OID "), Some(Special::LastOid));
        assert_eq!(special_address("trap.other"), None);
        assert_eq!(special_address("1.3.6.1.2.1.1.3.0"), None);
    }

    #[test]
    fn the_rate_limit_lets_a_burst_through_and_then_the_rate() {
        let l = Listener {
            local: "127.0.0.1:0".parse().unwrap(),
            stats: Arc::new(Stats::default()),
            regs: Mutex::new(vec![]),
            bucket: Mutex::new(Bucket { tokens: BURST, at: Instant::now() }),
            shutdown: Notify::new(),
            closed: AtomicBool::new(false),
            task: Mutex::new(None),
        };
        let t0 = Instant::now();
        let admitted = (0..2000).filter(|_| l.admit(t0)).count();
        assert_eq!(admitted, BURST as usize);
        assert!(l.admit(t0 + Duration::from_millis(10)), "20 tokens have been earned in 10 ms");
        let more = (0..100).filter(|_| l.admit(t0 + Duration::from_millis(10))).count();
        assert_eq!(more, 19);
    }

    #[test]
    fn garbage_is_dropped_without_a_panic() {
        // every prefix and a thousand single-byte mutations of a valid v2c trap, and short random buffers
        let valid = opentag_testkit::snmp::notify::v2c_trap(
            "public",
            1,
            &[("1.3.6.1.4.1.54321.1.0", opentag_testkit::SimValue::Integer(7))],
            "1.3.6.1.4.1.54321.0.1",
            100,
        );
        assert!(parse(&valid).is_ok());
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for cut in 0..valid.len() {
            let _ = parse(&valid[..cut]);
        }
        for _ in 0..2000 {
            let mut v = valid.clone();
            let at = (next() as usize) % v.len();
            v[at] = next() as u8;
            let _ = parse(&v);
        }
        for _ in 0..2000 {
            let n = (next() as usize) % 80;
            let v: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            let _ = parse(&v);
        }
    }
}
