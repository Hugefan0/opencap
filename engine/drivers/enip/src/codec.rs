//! EtherNet/IP encapsulation and CIP explicit messages, native (ADR-0022). Pure: bytes in, bytes out.
//!
//! **Read-only by construction.** [`Request`] has four variants and no other request can be built: RegisterSession and
//! UnregisterSession (the encapsulation session, which changes nothing in the device's process), and the two CIP reads
//! Get_Attribute_Single (0x0E) and Get_Attributes_All (0x01) inside SendRRData (unconnected explicit messaging). There is
//! no connected messaging (no Forward_Open, so no I/O connection is made), no Multiple Service Packet and no service that
//! carries data to the device: a read request has no data after its path. `tests/read_only.rs` checks the set of bytes
//! this module can produce and the source files for anything else.

/// Encapsulation commands the driver sends.
pub mod command {
    pub const REGISTER_SESSION: u16 = 0x0065;
    pub const UNREGISTER_SESSION: u16 = 0x0066;
    pub const SEND_RR_DATA: u16 = 0x006F;
    /// Every command this module encodes.
    pub const ALL: [u16; 3] = [REGISTER_SESSION, UNREGISTER_SESSION, SEND_RR_DATA];
}

/// The CIP services the driver sends.
pub mod service {
    pub const GET_ATTRIBUTES_ALL: u8 = 0x01;
    pub const GET_ATTRIBUTE_SINGLE: u8 = 0x0E;
    /// Every service this module encodes.
    pub const ALL: [u8; 2] = [GET_ATTRIBUTES_ALL, GET_ATTRIBUTE_SINGLE];
    /// Set in the service byte of a reply.
    pub const REPLY_BIT: u8 = 0x80;
}

pub const HEADER_LEN: usize = 24;
const ITEM_NULL_ADDRESS: u16 = 0x0000;
const ITEM_UNCONNECTED_DATA: u16 = 0x00B2;
/// How long the device may take to answer, as the encapsulation's timeout field says (seconds; 0 = the device decides).
const RR_TIMEOUT_S: u16 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    RegisterSession,
    UnregisterSession { session: u32 },
    GetAttributeSingle { session: u32, class: u16, instance: u32, attribute: u16 },
    GetAttributesAll { session: u32, class: u16, instance: u32 },
}

fn header(command: u16, session: u32, context: [u8; 8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&command.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    out.extend_from_slice(&session.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&context);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// The logical segments of a path to class, instance and (for a single attribute) attribute, in the shortest form.
pub fn path(class: u16, instance: u32, attribute: Option<u16>) -> Vec<u8> {
    let mut p = Vec::new();
    if class <= 0xFF {
        p.extend_from_slice(&[0x20, class as u8]);
    } else {
        p.extend_from_slice(&[0x21, 0x00]);
        p.extend_from_slice(&class.to_le_bytes());
    }
    if instance <= 0xFF {
        p.extend_from_slice(&[0x24, instance as u8]);
    } else if instance <= 0xFFFF {
        p.extend_from_slice(&[0x25, 0x00]);
        p.extend_from_slice(&(instance as u16).to_le_bytes());
    } else {
        p.extend_from_slice(&[0x26, 0x00]);
        p.extend_from_slice(&instance.to_le_bytes());
    }
    if let Some(a) = attribute {
        if a <= 0xFF {
            p.extend_from_slice(&[0x30, a as u8]);
        } else {
            p.extend_from_slice(&[0x31, 0x00]);
            p.extend_from_slice(&a.to_le_bytes());
        }
    }
    p
}

/// A CIP request: the service, the path size in words, the path. A read has no request data.
fn message(service: u8, path: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(2 + path.len());
    m.push(service);
    m.push((path.len() / 2) as u8);
    m.extend_from_slice(path);
    m
}

/// SendRRData: interface handle 0 (CIP), the timeout, then a common packet with a null address item and the message.
fn rr_data(msg: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(16 + msg.len());
    p.extend_from_slice(&0u32.to_le_bytes());
    p.extend_from_slice(&RR_TIMEOUT_S.to_le_bytes());
    p.extend_from_slice(&2u16.to_le_bytes());
    p.extend_from_slice(&ITEM_NULL_ADDRESS.to_le_bytes());
    p.extend_from_slice(&0u16.to_le_bytes());
    p.extend_from_slice(&ITEM_UNCONNECTED_DATA.to_le_bytes());
    p.extend_from_slice(&(msg.len() as u16).to_le_bytes());
    p.extend_from_slice(msg);
    p
}

/// The bytes of a request. `context` comes back in the reply, which is how a reply is matched to its request.
pub fn encode_request(request: &Request, context: [u8; 8]) -> Vec<u8> {
    match *request {
        Request::RegisterSession => {
            // protocol version 1, no options
            header(command::REGISTER_SESSION, 0, context, &[1, 0, 0, 0])
        }
        Request::UnregisterSession { session } => header(command::UNREGISTER_SESSION, session, context, &[]),
        Request::GetAttributeSingle { session, class, instance, attribute } => {
            let msg = message(service::GET_ATTRIBUTE_SINGLE, &path(class, instance, Some(attribute)));
            header(command::SEND_RR_DATA, session, context, &rr_data(&msg))
        }
        Request::GetAttributesAll { session, class, instance } => {
            let msg = message(service::GET_ATTRIBUTES_ALL, &path(class, instance, None));
            header(command::SEND_RR_DATA, session, context, &rr_data(&msg))
        }
    }
}

/// The 24-byte encapsulation header of a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub command: u16,
    pub length: usize,
    pub session: u32,
    pub status: u32,
    pub context: [u8; 8],
}

pub fn parse_header(buf: &[u8]) -> Result<Header, String> {
    if buf.len() < HEADER_LEN {
        return Err(format!("an encapsulation header is {HEADER_LEN} bytes, got {}", buf.len()));
    }
    Ok(Header {
        command: u16::from_le_bytes([buf[0], buf[1]]),
        length: usize::from(u16::from_le_bytes([buf[2], buf[3]])),
        session: u32::from_le_bytes(buf[4..8].try_into().expect("4 bytes")),
        status: u32::from_le_bytes(buf[8..12].try_into().expect("4 bytes")),
        context: buf[12..20].try_into().expect("8 bytes"),
    })
}

/// The words of an encapsulation status.
pub fn encap_status_text(status: u32) -> String {
    match status {
        0x01 => "invalid or unsupported encapsulation command".into(),
        0x02 => "the device is out of memory".into(),
        0x03 => "poorly formed data".into(),
        0x64 => "invalid session handle".into(),
        0x65 => "invalid length".into(),
        0x69 => "unsupported encapsulation protocol revision".into(),
        n => format!("encapsulation status {n:#x}"),
    }
}

/// The session handle a RegisterSession reply gives (its payload is the version and the options).
pub fn parse_register_reply(h: &Header, payload: &[u8]) -> Result<u32, String> {
    if h.command != command::REGISTER_SESSION {
        return Err(format!("expected a RegisterSession reply, got command {:#x}", h.command));
    }
    if h.status != 0 {
        return Err(format!("RegisterSession refused: {}", encap_status_text(h.status)));
    }
    if payload.len() < 4 {
        return Err("a RegisterSession reply holds the protocol version and the options".into());
    }
    if h.session == 0 {
        return Err("the device gave session handle 0".into());
    }
    Ok(h.session)
}

/// The CIP reply inside a SendRRData reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CipReply {
    /// The service byte with the reply bit.
    pub service: u8,
    pub status: u8,
    /// The additional status words.
    pub extended: Vec<u16>,
    pub data: Vec<u8>,
}

/// Parse the payload of a SendRRData reply: interface handle, timeout, the common packet, the unconnected data item.
pub fn parse_rr_reply(payload: &[u8]) -> Result<CipReply, String> {
    let need = |n: usize| -> Result<(), String> {
        if payload.len() < n {
            Err(format!("the SendRRData reply is {} bytes, shorter than its own fields ({n})", payload.len()))
        } else {
            Ok(())
        }
    };
    need(8)?;
    let count = usize::from(u16::from_le_bytes([payload[6], payload[7]]));
    let mut at = 8;
    let mut found: Option<&[u8]> = None;
    for _ in 0..count {
        need(at + 4)?;
        let kind = u16::from_le_bytes([payload[at], payload[at + 1]]);
        let len = usize::from(u16::from_le_bytes([payload[at + 2], payload[at + 3]]));
        need(at + 4 + len)?;
        if kind == ITEM_UNCONNECTED_DATA {
            found = Some(&payload[at + 4..at + 4 + len]);
        }
        at += 4 + len;
    }
    let msg = found.ok_or("the SendRRData reply has no unconnected data item")?;
    parse_cip_reply(msg)
}

/// A CIP reply: service with the reply bit, a reserved byte, the general status, the additional status size in words, the
/// additional status, then the data.
pub fn parse_cip_reply(msg: &[u8]) -> Result<CipReply, String> {
    if msg.len() < 4 {
        return Err(format!("a CIP reply is at least 4 bytes, got {}", msg.len()));
    }
    let words = usize::from(msg[3]);
    if msg.len() < 4 + 2 * words {
        return Err(format!("a CIP reply says {words} words of additional status and has {} bytes", msg.len()));
    }
    let extended = (0..words).map(|i| u16::from_le_bytes([msg[4 + 2 * i], msg[5 + 2 * i]])).collect();
    Ok(CipReply { service: msg[0], status: msg[2], extended, data: msg[4 + 2 * words..].to_vec() })
}

/// The words of a CIP general status (ODVA, The CIP Networks Library volume 1, appendix B).
pub fn status_text(status: u8) -> &'static str {
    match status {
        0x00 => "success",
        0x01 => "connection failure",
        0x02 => "resource unavailable",
        0x03 => "invalid parameter value",
        0x04 => "path segment error (the device does not understand the path)",
        0x05 => "path destination unknown (no such class or instance)",
        0x06 => "partial transfer (more data than one reply holds)",
        0x07 => "connection lost",
        0x08 => "service not supported",
        0x09 => "invalid attribute value",
        0x0A => "attribute list error",
        0x0B => "already in the requested mode or state",
        0x0C => "object state conflict",
        0x0D => "object already exists",
        0x0E => "attribute not settable",
        0x0F => "privilege violation",
        0x10 => "device state conflict",
        0x11 => "reply data too large",
        0x12 => "fragmentation of a primitive value",
        0x13 => "not enough data",
        0x14 => "attribute not supported",
        0x15 => "too much data",
        0x16 => "object does not exist",
        0x17 => "service fragmentation sequence not in progress",
        0x18 => "no stored attribute data",
        0x19 => "store operation failure",
        0x1A => "routing failure, request packet too large",
        0x1B => "routing failure, response packet too large",
        0x1C => "missing attribute list entry data",
        0x1D => "invalid attribute value list",
        0x1E => "embedded service error",
        0x1F => "vendor specific error",
        0x20 => "invalid parameter",
        0x21 => "write-once value or medium already written",
        0x22 => "invalid reply received",
        0x25 => "key failure in path",
        0x26 => "path size invalid",
        0x27 => "unexpected attribute in list",
        0x28 => "invalid member id",
        0x29 => "member not settable",
        0x2A => "group 2 only server general failure",
        _ => "unknown general status",
    }
}

/// `0x14 attribute not supported` with the additional status words when there are some.
pub fn status_description(r: &CipReply) -> String {
    let mut s = format!("CIP status {:#04x} {}", r.status, status_text(r.status));
    if !r.extended.is_empty() {
        let w: Vec<String> = r.extended.iter().map(|w| format!("{w:#06x}")).collect();
        s.push_str(&format!(" (additional {})", w.join(" ")));
    }
    s
}

/// The Identity object's attributes as Get_Attributes_All returns them (class 0x01, instance 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub vendor_id: u16,
    pub device_type: u16,
    pub product_code: u16,
    pub major: u8,
    pub minor: u8,
    pub status: u16,
    pub serial: u32,
    pub product_name: String,
}

impl Identity {
    pub fn revision(&self) -> String {
        format!("{}.{:03}", self.major, self.minor)
    }
}

pub fn parse_identity(data: &[u8]) -> Result<Identity, String> {
    if data.len() < 15 {
        return Err(format!("the Identity object is at least 15 bytes, the device sent {}", data.len()));
    }
    let name_len = usize::from(data[14]);
    let name = data.get(15..15 + name_len).ok_or("the product name is longer than the data")?;
    Ok(Identity {
        vendor_id: u16::from_le_bytes([data[0], data[1]]),
        device_type: u16::from_le_bytes([data[2], data[3]]),
        product_code: u16::from_le_bytes([data[4], data[5]]),
        major: data[6],
        minor: data[7],
        status: u16::from_le_bytes([data[8], data[9]]),
        serial: u32::from_le_bytes(data[10..14].try_into().expect("4 bytes")),
        product_name: String::from_utf8_lossy(name).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTX: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

    #[test]
    fn register_session_is_the_frame_every_stack_sends() {
        let f = encode_request(&Request::RegisterSession, CTX);
        assert_eq!(
            f,
            [
                0x65, 0x00, 0x04, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 0x01, 0x00, 0x00,
                0x00
            ]
        );
    }

    #[test]
    fn get_attribute_single_of_the_identity_vendor() {
        let f = encode_request(
            &Request::GetAttributeSingle { session: 0x1122_3344, class: 1, instance: 1, attribute: 1 },
            CTX,
        );
        let want: Vec<u8> = vec![
            0x6F, 0x00, 0x18, 0x00, 0x44, 0x33, 0x22, 0x11, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0,
            0, // header
            0, 0, 0, 0, 0x0A, 0x00, 0x02, 0x00, // interface, timeout, 2 items
            0x00, 0x00, 0x00, 0x00, 0xB2, 0x00, 0x08, 0x00, // null address, data item of 8 bytes
            0x0E, 0x03, 0x20, 0x01, 0x24, 0x01, 0x30,
            0x01, // Get_Attribute_Single, 3 words, class 1 instance 1 attribute 1
        ];
        assert_eq!(f, want);
    }

    #[test]
    fn paths_grow_with_the_numbers() {
        assert_eq!(path(4, 100, Some(3)), [0x20, 4, 0x24, 100, 0x30, 3]);
        assert_eq!(path(0x300, 0x1234, Some(0x105)), [0x21, 0, 0x00, 0x03, 0x25, 0, 0x34, 0x12, 0x31, 0, 0x05, 0x01]);
        assert_eq!(path(1, 0x1_0000, None), [0x20, 1, 0x26, 0, 0, 0, 1, 0]);
    }

    #[test]
    fn get_attributes_all_has_no_attribute_segment() {
        let f = encode_request(&Request::GetAttributesAll { session: 1, class: 1, instance: 1 }, CTX);
        assert_eq!(&f[HEADER_LEN + 16..], [0x01, 0x02, 0x20, 0x01, 0x24, 0x01]);
    }

    #[test]
    fn a_reply_with_data_and_a_reply_with_an_error() {
        let ok = parse_cip_reply(&[0x8E, 0, 0, 0, 0x34, 0x12]).unwrap();
        assert_eq!((ok.service, ok.status, ok.data), (0x8E, 0, vec![0x34, 0x12]));
        let bad = parse_cip_reply(&[0x8E, 0, 0x14, 1, 0x05, 0x00]).unwrap();
        assert_eq!((bad.status, bad.extended.clone(), bad.data.is_empty()), (0x14, vec![5], true));
        assert!(status_description(&bad).contains("attribute not supported"), "{}", status_description(&bad));
        assert!(parse_cip_reply(&[0x8E, 0, 0]).is_err());
        assert!(parse_cip_reply(&[0x8E, 0, 0, 3, 0]).is_err(), "more additional status than bytes");
    }

    #[test]
    fn a_send_rr_data_reply_is_unpacked() {
        let mut p = vec![0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0xB2, 0, 6, 0];
        p.extend_from_slice(&[0x8E, 0, 0, 0, 0x2A, 0x00]);
        let r = parse_rr_reply(&p).unwrap();
        assert_eq!(r.data, [0x2A, 0]);
        assert!(parse_rr_reply(&p[..14]).is_err());
        assert!(parse_rr_reply(&[0; 8]).is_err());
    }

    #[test]
    fn the_identity_of_a_device() {
        let mut d = vec![1, 0, 12, 0, 0x2B, 0x00, 5, 7, 0x30, 0x00, 0x78, 0x56, 0x34, 0x12, 4];
        d.extend_from_slice(b"Pump");
        let i = parse_identity(&d).unwrap();
        assert_eq!((i.vendor_id, i.device_type, i.product_code, i.serial), (1, 12, 43, 0x1234_5678));
        assert_eq!((i.revision(), i.product_name.as_str()), ("5.007".to_string(), "Pump"));
        assert!(parse_identity(&d[..16]).is_err());
    }
}
