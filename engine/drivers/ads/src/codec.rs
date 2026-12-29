//! The ADS wire format (AMS/TCP): framing, the three requests this driver sends and the replies to them. No I/O.
//!
//! **Read-only by construction (ADR-0008, ADR-0020).** [`Request`] has five variants: ReadDeviceInfo (command 1), Read
//! (command 2), ReadState (command 4) and, since D-497 (ADR-0020, section of 2026-12-10), AddDeviceNotification
//! (command 6) and DeleteDeviceNotification (command 7). Those two make and remove a subscription on the router and
//! change no PLC variable. There is no encoder for Write (3), WriteControl (5), ReadWrite (9) or any other command, so the
//! driver cannot send them: `tests/read_only.rs` checks the list, the bytes the encoder produces and that nothing else
//! in the crate writes to the socket. ReadWrite is left out although the symbol handle services (`SYM_HNDBYNAME`) and
//! the sum commands use it: it carries data to the device. Symbol names are resolved from the symbol table (plain Reads
//! of the upload index groups) instead, and a notification names a place (index group, offset, length), not a handle.
//! The device sends command 8 (DeviceNotification), which is only ever decoded here.
//!
//! Layout (Beckhoff, "ADS/AMS specification"; all integers little endian):
//!
//! ```text
//! AMS/TCP header   2 reserved (0) | 4 length of what follows
//! AMS header      32  target NetId 6 | target port 2 | source NetId 6 | source port 2 | command 2 | state flags 2 |
//!                     data length 4 | error code 4 | invoke id 4
//! data            command specific
//! ```
//!
//! Frames: `tests/conformance/ads/frames` holds requests captured from Beckhoff's own AdsLib and replies captured from
//! the pyads test server.

use std::fmt;
use std::str::FromStr;

use opentag_core::time::Timestamp;

/// The AMS/TCP header: two reserved bytes and the length of the AMS header and data.
pub const TCP_HEADER: usize = 6;
/// The AMS header.
pub const AMS_HEADER: usize = 32;
/// State flags of a request: an ADS command over TCP.
pub const STATE_REQUEST: u16 = 0x0004;
/// Bit of the state flags that marks a response.
pub const STATE_RESPONSE: u16 = 0x0001;

/// Index groups the driver reads (Beckhoff's ADS index group list).
pub mod index {
    /// PLC memory area `%M`, offset in bytes.
    pub const MEMORY: u32 = 0x4020;
    /// Process image of the inputs `%I`, offset in bytes.
    pub const INPUT: u32 = 0xF020;
    /// Process image of the outputs `%Q`, offset in bytes.
    pub const OUTPUT: u32 = 0xF030;
    /// One byte: the version of the symbol table. It changes when the PLC program is changed online or downloaded.
    pub const SYMBOL_VERSION: u32 = 0xF008;
    /// The symbol table (`AdsSymbolEntry` after another).
    pub const SYMBOL_UPLOAD: u32 = 0xF00B;
    /// The data type table (`AdsDatatypeEntry` after another).
    pub const DATATYPE_UPLOAD: u32 = 0xF00E;
    /// How many symbols and data types there are and how many bytes their tables take.
    pub const SYMBOL_UPLOAD_INFO2: u32 = 0xF00F;
}

/// An AMS NetId: six numbers, written `192.168.1.10.1.1`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct NetId(pub [u8; 6]);

impl NetId {
    /// The NetId TwinCAT gives a machine by default: its IPv4 address and `.1.1`.
    pub fn from_ipv4(ip: [u8; 4]) -> Self {
        NetId([ip[0], ip[1], ip[2], ip[3], 1, 1])
    }
}

impl fmt::Display for NetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0;
        write!(f, "{}.{}.{}.{}.{}.{}", b[0], b[1], b[2], b[3], b[4], b[5])
    }
}

impl fmt::Debug for NetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NetId({self})")
    }
}

impl FromStr for NetId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let parts: Vec<&str> = s.trim().split('.').collect();
        if parts.len() != 6 {
            return Err(format!("{s:?} is not an AMS NetId: expected six numbers like 192.168.1.10.1.1"));
        }
        let mut out = [0u8; 6];
        for (slot, part) in out.iter_mut().zip(&parts) {
            *slot = part
                .parse::<u8>()
                .map_err(|_| format!("{s:?} is not an AMS NetId: {part:?} is not a number from 0 to 255"))?;
        }
        Ok(NetId(out))
    }
}

/// An ADS device: the machine's NetId and the port of the service (a PLC runtime is 851, 852 ... in TwinCAT 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmsAddr {
    pub net_id: NetId,
    pub port: u16,
}

/// The ADS transmission mode of a notification that the driver asks for: the server looks at the variable every cycle
/// time and sends it when it has changed (`ADSTRANS_SERVERONCHA`). Nothing else is offered.
pub const TRANS_SERVER_ON_CHANGE: u32 = 4;

/// The requests the driver sends. The first three read; the last two make and remove a subscription on the router and
/// change no variable of the PLC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Command 1: the device's name and version.
    ReadDeviceInfo,
    /// Command 2: `length` bytes at `offset` of index group `group`.
    Read { group: u32, offset: u32, length: u32 },
    /// Command 4: the ADS state and the device state.
    ReadState,
    /// Command 6: report the `length` bytes at `offset` of `group` when they change. `max_delay_ms` and `cycle_ms` are
    /// in milliseconds (the frame carries 100 ns units).
    AddDeviceNotification { group: u32, offset: u32, length: u32, max_delay_ms: u32, cycle_ms: u32 },
    /// Command 7: end the notification with this handle.
    DeleteDeviceNotification { handle: u32 },
}

impl Request {
    pub fn command_id(&self) -> u16 {
        match self {
            Request::ReadDeviceInfo => 1,
            Request::Read { .. } => 2,
            Request::ReadState => 4,
            Request::AddDeviceNotification { .. } => 6,
            Request::DeleteDeviceNotification { .. } => 7,
        }
    }

    /// The command specific data.
    fn data(&self) -> Vec<u8> {
        match self {
            Request::ReadDeviceInfo | Request::ReadState => Vec::new(),
            Request::AddDeviceNotification { group, offset, length, max_delay_ms, cycle_ms } => {
                let mut d = Vec::with_capacity(40);
                for v in [
                    *group,
                    *offset,
                    *length,
                    TRANS_SERVER_ON_CHANGE,
                    max_delay_ms.saturating_mul(10_000),
                    cycle_ms.saturating_mul(10_000),
                ] {
                    d.extend_from_slice(&v.to_le_bytes());
                }
                d.extend_from_slice(&[0u8; 16]);
                d
            }
            Request::DeleteDeviceNotification { handle } => handle.to_le_bytes().to_vec(),
            Request::Read { group, offset, length } => {
                let mut d = Vec::with_capacity(12);
                d.extend_from_slice(&group.to_le_bytes());
                d.extend_from_slice(&offset.to_le_bytes());
                d.extend_from_slice(&length.to_le_bytes());
                d
            }
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Request::ReadDeviceInfo => "ReadDeviceInfo".into(),
            Request::ReadState => "ReadState".into(),
            Request::Read { group, offset, length } => format!("Read {group:#x}:{offset:#x} ({length} bytes)"),
            Request::AddDeviceNotification { group, offset, length, .. } => {
                format!("AddDeviceNotification {group:#x}:{offset:#x} ({length} bytes)")
            }
            Request::DeleteDeviceNotification { handle } => format!("DeleteDeviceNotification {handle:#x}"),
        }
    }
}

/// The whole frame for a request: AMS/TCP header, AMS header and data.
pub fn encode_request(target: AmsAddr, source: AmsAddr, invoke_id: u32, request: &Request) -> Vec<u8> {
    let data = request.data();
    let mut f = Vec::with_capacity(TCP_HEADER + AMS_HEADER + data.len());
    f.extend_from_slice(&[0, 0]);
    f.extend_from_slice(&((AMS_HEADER + data.len()) as u32).to_le_bytes());
    f.extend_from_slice(&target.net_id.0);
    f.extend_from_slice(&target.port.to_le_bytes());
    f.extend_from_slice(&source.net_id.0);
    f.extend_from_slice(&source.port.to_le_bytes());
    f.extend_from_slice(&request.command_id().to_le_bytes());
    f.extend_from_slice(&STATE_REQUEST.to_le_bytes());
    f.extend_from_slice(&(data.len() as u32).to_le_bytes());
    f.extend_from_slice(&0u32.to_le_bytes());
    f.extend_from_slice(&invoke_id.to_le_bytes());
    f.extend_from_slice(&data);
    f
}

/// A frame as it arrived, split into its fields. Anything the AMS header does not say is still to be checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub target: AmsAddr,
    pub source: AmsAddr,
    pub command: u16,
    pub state_flags: u16,
    /// The error code of the AMS header (a router's answer: no route, port not found).
    pub error: u32,
    pub invoke_id: u32,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn is_response(&self) -> bool {
        self.state_flags & STATE_RESPONSE != 0
    }
}

/// Why bytes are not an ADS frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed(pub String);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn net_at(b: &[u8], at: usize) -> NetId {
    NetId([b[at], b[at + 1], b[at + 2], b[at + 3], b[at + 4], b[at + 5]])
}

/// The length the AMS/TCP header announces, checked against `limit`. `header` is the first [`TCP_HEADER`] bytes. The
/// reserved word is 0 for an AMS command; other values are AMS/TCP commands of routers (port connect, port close), which
/// carry no ADS frame.
pub fn tcp_header(header: &[u8; TCP_HEADER], limit: usize) -> Result<(u16, usize), Malformed> {
    let reserved = u16_at(header, 0);
    let length = u32_at(header, 2) as usize;
    if length > limit {
        return Err(Malformed(format!("a frame of {length} bytes is longer than the {limit} bytes allowed")));
    }
    Ok((reserved, length))
}

/// Split the bytes after the AMS/TCP header (the AMS header and the data).
pub fn decode_frame(body: &[u8]) -> Result<Frame, Malformed> {
    if body.len() < AMS_HEADER {
        return Err(Malformed(format!("an AMS header is {AMS_HEADER} bytes, {} arrived", body.len())));
    }
    let data_len = u32_at(body, 20) as usize;
    if body.len() - AMS_HEADER != data_len {
        return Err(Malformed(format!(
            "the AMS header announces {data_len} data bytes and the frame carries {}",
            body.len() - AMS_HEADER
        )));
    }
    Ok(Frame {
        target: AmsAddr { net_id: net_at(body, 0), port: u16_at(body, 6) },
        source: AmsAddr { net_id: net_at(body, 8), port: u16_at(body, 14) },
        command: u16_at(body, 16),
        state_flags: u16_at(body, 18),
        error: u32_at(body, 24),
        invoke_id: u32_at(body, 28),
        data: body[AMS_HEADER..].to_vec(),
    })
}

/// The device's name and version (ReadDeviceInfo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub major: u8,
    pub minor: u8,
    pub build: u16,
    pub name: String,
}

impl DeviceInfo {
    pub fn version(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.build)
    }
}

/// What a reply says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    DeviceInfo(DeviceInfo),
    Read(Vec<u8>),
    State {
        ads: u16,
        device: u16,
    },
    /// The handle of a new notification.
    Handle(u32),
    /// A notification was deleted.
    Deleted,
}

/// A reply that is not data: the router or the device refused, or the bytes do not fit the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The AMS header carries an error: the router could not deliver (6 target port not found, 7 target machine not
    /// found, 0x7 ... see [`error_text`]).
    Ams(u32),
    /// The device answered with a non-zero result.
    Ads(u32),
    Malformed(String),
}

/// The meaning of the data of a response to `request`.
pub fn parse_answer(request: &Request, frame: &Frame) -> Result<Answer, Refusal> {
    if frame.error != 0 {
        return Err(Refusal::Ams(frame.error));
    }
    let d = &frame.data;
    let short = |what: &str| Refusal::Malformed(format!("the reply to {} is too short ({what})", request.describe()));
    if d.len() < 4 {
        return Err(short("no result code"));
    }
    let result = u32_at(d, 0);
    if result != 0 {
        return Err(Refusal::Ads(result));
    }
    match request {
        Request::ReadDeviceInfo => {
            if d.len() < 8 {
                return Err(short("no version"));
            }
            // the name is 16 bytes, padded with zeros; some servers send less
            let raw = &d[8..d.len().min(8 + 16)];
            let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
            Ok(Answer::DeviceInfo(DeviceInfo {
                major: d[4],
                minor: d[5],
                build: u16_at(d, 6),
                name: String::from_utf8_lossy(&raw[..end]).into_owned(),
            }))
        }
        Request::ReadState => {
            if d.len() < 8 {
                return Err(short("no state"));
            }
            Ok(Answer::State { ads: u16_at(d, 4), device: u16_at(d, 6) })
        }
        Request::Read { length, .. } => {
            if d.len() < 8 {
                return Err(short("no data length"));
            }
            let n = u32_at(d, 4) as usize;
            if d.len() - 8 < n {
                return Err(Refusal::Malformed(format!(
                    "the reply to {} announces {n} data bytes and carries {}",
                    request.describe(),
                    d.len() - 8
                )));
            }
            if n > *length as usize {
                return Err(Refusal::Malformed(format!(
                    "the reply to {} has {n} data bytes, more than were asked for",
                    request.describe()
                )));
            }
            Ok(Answer::Read(d[8..8 + n].to_vec()))
        }
        Request::AddDeviceNotification { .. } => {
            if d.len() < 8 {
                return Err(short("no notification handle"));
            }
            Ok(Answer::Handle(u32_at(d, 4)))
        }
        Request::DeleteDeviceNotification { .. } => Ok(Answer::Deleted),
    }
}

/// Command 8: a device sends this on its own, no request asks for it and nothing answers it.
pub const COMMAND_DEVICE_NOTIFICATION: u16 = 8;

/// One sample of a notification: the handle it belongs to and the bytes of the notified place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub handle: u32,
    pub data: Vec<u8>,
}

/// Samples that were taken at one time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// Windows FILETIME: 100 ns since 1601-01-01 UTC.
    pub filetime: u64,
    pub samples: Vec<Sample>,
}

/// Seconds between 1601-01-01 and 1970-01-01.
const FILETIME_UNIX_EPOCH_S: u64 = 11_644_473_600;

/// A FILETIME as a UTC time; `None` for 0 and for a value that is not a time (before 1970 or past the year 9999).
pub fn filetime_to_utc(filetime: u64) -> Option<Timestamp> {
    let secs = (filetime / 10_000_000).checked_sub(FILETIME_UNIX_EPOCH_S).filter(|s| *s <= 253_402_300_799)?;
    let nanos = (filetime % 10_000_000) as u32 * 100;
    Timestamp::from_unix(i64::try_from(secs).ok()?, nanos)
}

/// The stream of a DeviceNotification (command 8): length, number of stamps, then per stamp the FILETIME, the number of
/// samples and each sample's handle, size and bytes. Every length is checked against the bytes there are.
pub fn parse_notification(data: &[u8]) -> Result<Vec<Stamp>, Malformed> {
    let bad = |what: &str| Malformed(format!("a device notification is malformed: {what}"));
    if data.len() < 8 {
        return Err(bad("no header"));
    }
    let announced = u32_at(data, 0) as usize;
    if announced != data.len() - 4 {
        return Err(bad(&format!("it announces {announced} bytes and carries {}", data.len() - 4)));
    }
    let count = u32_at(data, 4) as usize;
    let mut at = 8;
    let mut stamps = Vec::new();
    for _ in 0..count {
        if data.len() < at + 12 {
            return Err(bad("a time stamp is cut off"));
        }
        let filetime = u64::from(u32_at(data, at)) | (u64::from(u32_at(data, at + 4)) << 32);
        let samples = u32_at(data, at + 8) as usize;
        at += 12;
        let mut list = Vec::new();
        for _ in 0..samples {
            if data.len() < at + 8 {
                return Err(bad("a sample is cut off"));
            }
            let handle = u32_at(data, at);
            let size = u32_at(data, at + 4) as usize;
            at += 8;
            if data.len() - at < size {
                return Err(bad(&format!("a sample announces {size} bytes and {} are left", data.len() - at)));
            }
            list.push(Sample { handle, data: data[at..at + size].to_vec() });
            at += size;
        }
        stamps.push(Stamp { filetime, samples: list });
    }
    if at != data.len() {
        return Err(bad("bytes are left after the last sample"));
    }
    Ok(stamps)
}

/// The name of an ADS state.
pub fn state_name(state: u16) -> &'static str {
    match state {
        0 => "Invalid",
        1 => "Idle",
        2 => "Reset",
        3 => "Init",
        4 => "Start",
        5 => "Run",
        6 => "Stop",
        7 => "SaveConfig",
        8 => "LoadConfig",
        9 => "PowerFailure",
        10 => "PowerGood",
        11 => "Error",
        12 => "Shutdown",
        13 => "Suspend",
        14 => "Resume",
        15 => "Config",
        16 => "Reconfig",
        17 => "Stopping",
        18 => "Incompatible",
        19 => "Exception",
        _ => "unknown",
    }
}

/// What an ADS or AMS error code means (the common ones; the others are shown as the number).
pub fn error_text(code: u32) -> String {
    let text = match code {
        0x1 => "internal error",
        0x2 => "no real time",
        0x6 => "target port not found: no ADS service listens on that port (is the PLC runtime started, is the port right?)",
        0x7 => "target machine not found: no route to that AMS NetId (the target's route table has no entry for it)",
        0x8 => "unknown command id",
        0xD => "port not connected",
        0xE => "invalid AMS length",
        0xF => "invalid AMS NetId",
        0x12 => "port disabled",
        0x13 => "port already connected",
        0x18 => "invalid AMS port",
        0x19 => "no memory",
        0x1B => "host unreachable",
        0x700 => "device error",
        0x701 => "service not supported by the server",
        0x702 => "invalid index group",
        0x703 => "invalid index offset",
        0x704 => "reading or writing not permitted",
        0x705 => "parameter size not correct",
        0x706 => "invalid parameter value",
        0x707 => "device is not in a ready state",
        0x708 => "device is busy",
        0x709 => "invalid operating system context",
        0x70A => "out of memory",
        0x70B => "invalid parameter value",
        0x70C => "not found",
        0x70D => "syntax error",
        0x713 => "transmission mode not supported",
        0x714 => "notification handle invalid",
        0x715 => "notification client not registered",
        0x716 => "no more notification handles",
        0x717 => "notification size too large",
        0x710 => "symbol not found",
        0x711 => "symbol version invalid",
        0x712 => "server is in an invalid state",
        0x718 => "device not initialized",
        0x719 => "device has a timeout",
        0x721 => "invalid array index",
        0x722 => "symbol not active",
        0x723 => "access denied",
        0x724 => "no license found",
        0x740 => "general client error",
        0x745 => "timeout elapsed: check the route settings",
        0x748 => "ADS port not opened",
        0x749 => "no AMS address",
        _ => return format!("ADS error {code:#x}"),
    };
    format!("{text} (ADS error {code:#x})")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(last: u8, port: u16) -> AmsAddr {
        AmsAddr { net_id: NetId([10, 0, 0, last, 1, 1]), port }
    }

    #[test]
    fn net_ids_parse_and_print() {
        let n: NetId = "192.168.1.10.1.1".parse().unwrap();
        assert_eq!(n, NetId([192, 168, 1, 10, 1, 1]));
        assert_eq!(n.to_string(), "192.168.1.10.1.1");
        assert_eq!(NetId::from_ipv4([10, 0, 0, 5]).to_string(), "10.0.0.5.1.1");
        for bad in ["", "1.2.3.4", "1.2.3.4.5", "1.2.3.4.5.6.7", "1.2.3.4.5.256", "a.b.c.d.e.f", "1.2.3.4.5."] {
            assert!(bad.parse::<NetId>().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_read_request_has_the_documented_bytes() {
        let f =
            encode_request(addr(1, 851), addr(5, 32905), 7, &Request::Read { group: 0x4020, offset: 16, length: 2 });
        let want = "0000" // reserved
            .to_string()
            + "2c000000" // 32 + 12
            + "0a0000010101" // target
            + "5303" // 851
            + "0a0000050101" // source
            + "8980" // 32905
            + "0200" // Read
            + "0400" // request, ADS command
            + "0c000000" // data length
            + "00000000" // error
            + "07000000" // invoke id
            + "204000001000000002000000";
        assert_eq!(f.iter().map(|b| format!("{b:02x}")).collect::<String>(), want);
    }

    #[test]
    fn only_these_commands_exist() {
        let src = addr(5, 1);
        let dst = addr(1, 851);
        for r in [
            Request::ReadDeviceInfo,
            Request::ReadState,
            Request::Read { group: 1, offset: 2, length: 3 },
            Request::AddDeviceNotification { group: 1, offset: 2, length: 3, max_delay_ms: 4, cycle_ms: 5 },
            Request::DeleteDeviceNotification { handle: 9 },
        ] {
            let f = encode_request(dst, src, 1, &r);
            let frame = decode_frame(&f[TCP_HEADER..]).unwrap();
            assert!([1, 2, 4, 6, 7].contains(&frame.command), "{r:?} sends command {}", frame.command);
            assert!(!frame.is_response());
        }
    }

    #[test]
    fn a_notification_request_has_the_documented_bytes() {
        let add =
            Request::AddDeviceNotification { group: 0x4020, offset: 16, length: 2, max_delay_ms: 50, cycle_ms: 100 };
        let f = encode_request(addr(1, 851), addr(5, 32905), 7, &add);
        let data: String = f[TCP_HEADER + AMS_HEADER..].iter().map(|b| format!("{b:02x}")).collect();
        let want = "20400000".to_string() // index group
            + "10000000" // offset
            + "02000000" // length
            + "04000000" // ADSTRANS_SERVERONCHA
            + "20a10700" // max delay 50 ms in 100 ns
            + "40420f00" // cycle time 100 ms in 100 ns
            + &"00".repeat(16);
        assert_eq!(data, want);
        let del =
            encode_request(addr(1, 851), addr(5, 32905), 8, &Request::DeleteDeviceNotification { handle: 0x0102_0304 });
        assert_eq!(&del[TCP_HEADER + AMS_HEADER..], &[4, 3, 2, 1]);
        assert_eq!(u16::from_le_bytes([del[22], del[23]]), 7);
    }

    #[test]
    fn notification_answers_are_parsed() {
        let add = Request::AddDeviceNotification { group: 1, offset: 2, length: 3, max_delay_ms: 0, cycle_ms: 10 };
        let ok = reply(&add, 0, &[0, 0, 0, 0, 0x78, 0x56, 0x34, 0x12]);
        assert_eq!(parse_answer(&add, &ok), Ok(Answer::Handle(0x1234_5678)));
        assert_eq!(parse_answer(&add, &reply(&add, 0, &[0x16, 7, 0, 0])), Err(Refusal::Ads(0x716)));
        assert!(matches!(parse_answer(&add, &reply(&add, 0, &[0, 0, 0, 0, 1])), Err(Refusal::Malformed(_))));
        let del = Request::DeleteDeviceNotification { handle: 1 };
        assert_eq!(parse_answer(&del, &reply(&del, 0, &[0, 0, 0, 0])), Ok(Answer::Deleted));
        assert_eq!(parse_answer(&del, &reply(&del, 0, &[0x14, 7, 0, 0])), Err(Refusal::Ads(0x714)));
        assert!(error_text(0x716).contains("no more notification handles"));
    }

    type Spec<'a> = (u64, &'a [(u32, &'a [u8])]);
    fn stream(stamps: &[Spec]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&(stamps.len() as u32).to_le_bytes());
        for (ft, samples) in stamps {
            body.extend_from_slice(&ft.to_le_bytes());
            body.extend_from_slice(&(samples.len() as u32).to_le_bytes());
            for (h, d) in *samples {
                body.extend_from_slice(&h.to_le_bytes());
                body.extend_from_slice(&(d.len() as u32).to_le_bytes());
                body.extend_from_slice(d);
            }
        }
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        out.extend(body);
        out
    }

    #[test]
    fn a_notification_stream_is_parsed_with_every_length_checked() {
        let good = stream(&[(1, &[(7, &[1, 2][..]), (8, &[][..])][..]), (2, &[(7, &[3][..])][..])]);
        let stamps = parse_notification(&good).unwrap();
        assert_eq!(stamps.len(), 2);
        assert_eq!(stamps[0].samples, vec![Sample { handle: 7, data: vec![1, 2] }, Sample { handle: 8, data: vec![] }]);
        assert_eq!((stamps[1].filetime, stamps[1].samples[0].data.clone()), (2, vec![3]));
        assert_eq!(parse_notification(&stream(&[])).unwrap(), Vec::new());
        // every prefix and every extension is refused, and so is a count or size that does not fit
        for n in 0..good.len() {
            assert!(parse_notification(&good[..n]).is_err(), "{n}");
        }
        let mut longer = good.clone();
        longer.push(0);
        assert!(parse_notification(&longer).is_err());
        for at in [0usize, 4, 16, 24, 34] {
            let mut bad = good.clone();
            bad[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(parse_notification(&bad).is_err(), "a length of 0xffffffff at {at}");
        }
    }

    #[test]
    fn a_filetime_is_a_utc_time() {
        // 2026-01-01T00:00:00Z
        let t = filetime_to_utc((1_767_225_600 + 11_644_473_600) * 10_000_000 + 1_234_567).unwrap();
        assert_eq!((t.unix_secs(), t.nanos()), (1_767_225_600, 123_456_700));
        assert_eq!(filetime_to_utc(0), None, "the PLC sent no time");
        assert_eq!(filetime_to_utc(10_000_000 * 11_644_473_599), None, "before 1970");
        assert_eq!(filetime_to_utc(u64::MAX), None, "past the year 9999");
    }

    fn reply(request: &Request, error: u32, data: &[u8]) -> Frame {
        Frame {
            target: addr(5, 1),
            source: addr(1, 851),
            command: request.command_id(),
            state_flags: 5,
            error,
            invoke_id: 1,
            data: data.to_vec(),
        }
    }

    #[test]
    fn replies_are_parsed_and_checked() {
        let info = reply(
            &Request::ReadDeviceInfo,
            0,
            &[0, 0, 0, 0, 3, 1, 0xB8, 0x0F, b'P', b'l', b'c', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        let Answer::DeviceInfo(i) = parse_answer(&Request::ReadDeviceInfo, &info).unwrap() else { panic!() };
        assert_eq!((i.version(), i.name.as_str()), ("3.1.4024".to_string(), "Plc"));
        // a server that sends a short name
        let short = reply(&Request::ReadDeviceInfo, 0, &[0, 0, 0, 0, 1, 2, 3, 0, b'T', b'S', 0]);
        let Answer::DeviceInfo(i) = parse_answer(&Request::ReadDeviceInfo, &short).unwrap() else { panic!() };
        assert_eq!(i.name, "TS");
        let st = reply(&Request::ReadState, 0, &[0, 0, 0, 0, 5, 0, 0, 0]);
        assert_eq!(parse_answer(&Request::ReadState, &st), Ok(Answer::State { ads: 5, device: 0 }));
        let read = Request::Read { group: 1, offset: 0, length: 4 };
        let ok = reply(&read, 0, &[0, 0, 0, 0, 4, 0, 0, 0, 1, 2, 3, 4]);
        assert_eq!(parse_answer(&read, &ok), Ok(Answer::Read(vec![1, 2, 3, 4])));
        // an error of the device and of the router
        assert_eq!(parse_answer(&read, &reply(&read, 0, &[0x03, 0x07, 0, 0])), Err(Refusal::Ads(0x703)));
        assert_eq!(parse_answer(&read, &reply(&read, 6, &[])), Err(Refusal::Ams(6)));
        // too short, a length that does not fit, more than asked for
        for bad in [&[0u8, 0, 0][..], &[0, 0, 0, 0, 4, 0, 0, 0, 1, 2], &[0, 0, 0, 0, 5, 0, 0, 0, 1, 2, 3, 4, 5]] {
            assert!(matches!(parse_answer(&read, &reply(&read, 0, bad)), Err(Refusal::Malformed(_))), "{bad:?}");
        }
    }

    #[test]
    fn frames_are_split_and_bounded() {
        let f = encode_request(addr(1, 851), addr(5, 1), 9, &Request::ReadState);
        let frame = decode_frame(&f[TCP_HEADER..]).unwrap();
        assert_eq!((frame.command, frame.invoke_id, frame.target.port, frame.error), (4, 9, 851, 0));
        assert!(decode_frame(&f[TCP_HEADER..TCP_HEADER + 20]).is_err());
        let mut longer = f[TCP_HEADER..].to_vec();
        longer.push(0);
        assert!(decode_frame(&longer).is_err(), "data length and frame length must agree");
        let mut header = [0u8; TCP_HEADER];
        header[2..].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(tcp_header(&header, 4096), Ok((0, 1000)));
        assert!(tcp_header(&header, 999).is_err());
    }

    #[test]
    fn error_codes_have_words() {
        assert!(error_text(0x703).contains("invalid index offset"));
        assert!(error_text(6).contains("target port not found"));
        assert_eq!(error_text(0x9999), "ADS error 0x9999");
        assert_eq!(state_name(5), "Run");
        assert_eq!(state_name(15), "Config");
    }
}
