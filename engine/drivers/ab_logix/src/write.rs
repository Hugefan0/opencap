//! The Logix write path (RFC 0002 phase 1, `writes` feature only): the CIP **Write Tag** service (0x4D) for one scalar
//! atomic tag, by symbolic path, over the connection the driver already has. Native CIP, no libplctag.
//!
//! What is written: BOOL, INT, DINT and REAL tags, for a tag whose dtype is bool, int16, int32 or float32, and **only when the
//! controller's own tag list says the tag has that atomic type** (a mismatch is refused before the socket). Strings, structures,
//! whole arrays and array elements, 64-bit and unsigned types, and a bit of an integer (`Tag.5`: a read-modify-write could
//! overwrite a change the PLC made in between, RFC 0002 §14.7) are refused. Write Tag Fragmented (0x53) is not used: a
//! scalar always fits one packet.
//!
//! One attempt, never retried. A failure after the request went out (no reply, a connection lost, an unusable reply) is
//! `Unknown` and the connection is closed, so the next cycle starts clean; a CIP error status is `Rejected`.

use async_trait::async_trait;
use opentag_core::config::{DType, Tag};
use opentag_core::value::Value;
use opentag_core::writes::{WriteFrame, WriteOutcome, Writer};
use tracing::debug;

use crate::address::parse_logix_address;
use crate::cip::{self, CipReply};
use crate::conn::{Conn, NetError};
use crate::tags::{resolve_read_name, Kind};
use crate::AbLogixDriver;

/// The one service this module may put on the wire: Write Tag.
const WRITE_TAG: u8 = 0x4D;

/// The atomic type code a tag of this dtype must have in the controller, or why the dtype is not writable.
pub fn controller_type(dtype: DType) -> Result<u8, String> {
    match dtype {
        DType::Bool => Ok(0xC1),
        DType::Int16 => Ok(0xC3),
        DType::Int32 => Ok(0xC4),
        DType::Float32 => Ok(0xCA),
        other => Err(format!(
            "{} is not writable on a Logix controller in phase 1 (bool, int16, int32 and float32 are)",
            other.as_str()
        )),
    }
}

/// Why this tag's address cannot be written, or `None`. Pure.
pub fn address_refusal(address: &str, dtype: DType, micro800: bool) -> Option<String> {
    let a = match parse_logix_address(address, micro800) {
        Ok(a) => a,
        Err(e) => return Some(e),
    };
    if a.bit.is_some() {
        return Some("a bit of an integer is not writable (a read-modify-write could overwrite a change the PLC made in between)".into());
    }
    if a.read_name.contains('[') {
        return Some("an array element is not writable in phase 1".into());
    }
    controller_type(dtype).err()
}

/// The Write Tag request: service, symbolic path, type, one element, the value. Pure.
pub fn write_tag_request(path: &[u8], type_code: u8, data: &[u8]) -> Vec<u8> {
    let mut r = Vec::with_capacity(2 + path.len() + 4 + data.len());
    r.push(WRITE_TAG);
    r.push((path.len() / 2) as u8); // the path size in words
    r.extend_from_slice(path);
    r.push(type_code);
    r.push(0x00);
    r.extend_from_slice(&1u16.to_le_bytes());
    r.extend_from_slice(data);
    r
}

/// The value as the controller holds it (little endian; a BOOL is one byte, 0xFF for true). Pure.
pub fn encode_value(dtype: DType, raw: &Value) -> Result<Vec<u8>, String> {
    match (dtype, raw) {
        (DType::Bool, Value::Bool(b)) => Ok(vec![if *b { 0xFF } else { 0x00 }]),
        (DType::Bool, _) => Err("a BOOL takes true or false".into()),
        (DType::Int16, v) => {
            let n = v.as_f64().filter(|n| n.fract() == 0.0).ok_or("an INT takes a whole number")?;
            Ok(i16::try_from(n as i64).map_err(|_| format!("{n} does not fit an INT"))?.to_le_bytes().to_vec())
        }
        (DType::Int32, v) => {
            let n = v.as_f64().filter(|n| n.fract() == 0.0).ok_or("a DINT takes a whole number")?;
            Ok(i32::try_from(n as i64).map_err(|_| format!("{n} does not fit a DINT"))?.to_le_bytes().to_vec())
        }
        (DType::Float32, v) => {
            let n = v.as_f64().ok_or("a REAL takes a number")?;
            let f = n as f32;
            if !f.is_finite() {
                return Err(format!("{n} does not fit a REAL"));
            }
            Ok(f.to_le_bytes().to_vec())
        }
        (other, _) => Err(format!("{} is not writable on a Logix controller in phase 1", other.as_str())),
    }
}

impl Conn {
    /// Send one Write Tag request on the open connection. Refuses every other service.
    pub(crate) async fn send_write(&mut self, request: &[u8]) -> Result<CipReply, NetError> {
        if request.first() != Some(&WRITE_TAG) {
            return Err(NetError::Protocol("only the Write Tag service can be sent here".into()));
        }
        self.send_connected_unchecked(request).await
    }
}

#[async_trait]
impl Writer for AbLogixDriver {
    fn refusal(&self, tag: &Tag) -> Option<String> {
        address_refusal(&tag.address, tag.dtype, self.params.micro800)
    }

    async fn write(&mut self, frame: &WriteFrame) -> WriteOutcome {
        let where_ = self.where_();
        let not_sent = |reason: String| WriteOutcome::NotSent { reason };
        // the allow-list: the frame's own address, checked again here
        if let Some(why) = address_refusal(frame.address(), frame.dtype(), self.params.micro800) {
            return not_sent(why);
        }
        let Some(session) = self.session.as_ref() else { return not_sent(format!("{where_}: not connected")) };
        let Ok(address) = parse_logix_address(frame.address(), session.micro800) else {
            return not_sent("the address cannot be parsed".into());
        };
        let want = match controller_type(frame.dtype()) {
            Ok(c) => c,
            Err(e) => return not_sent(e),
        };
        let Some(cache) = self.cache.as_ref() else { return not_sent(format!("{where_}: the tag list is not loaded")) };
        // the controller's own type decides: a tag that is not what the config says is not written
        let resolved = match resolve_read_name(&address.read_name, &cache.list) {
            Ok(r) => r,
            Err(e) => return not_sent(e),
        };
        if resolved.node.dims != 0 || resolved.is_string || resolved.node.kind != Kind::Atomic(want) {
            return not_sent(format!(
                "{}: the controller's type is not the {} the tag is configured as",
                resolved.name,
                cip::atomic_name(want)
            ));
        }
        let data = match encode_value(frame.dtype(), frame.raw()) {
            Ok(d) => d,
            Err(e) => return not_sent(e),
        };
        let path = match cip::symbolic_path(&resolved.name) {
            Ok(p) => p,
            Err(e) => return not_sent(e),
        };
        let request = write_tag_request(&path, want, &data);
        let mut session = self.session.take().expect("checked above");
        let started = std::time::Instant::now();
        // from here the request may be on the wire
        let res = session.conn.send_write(&request).await;
        let ms = (started.elapsed().as_secs_f64() * 10_000.0).round() / 10.0;
        match res {
            Ok(reply) if reply.status == cip::STATUS_OK => {
                debug!(device = %self.device.id, tag = %resolved.name, result = "ok", ms, "ab_logix.write");
                self.session = Some(session);
                WriteOutcome::Written { wire: "CIP Write Tag ok".into() }
            }
            Ok(reply) => {
                debug!(device = %self.device.id, tag = %resolved.name, result = "status", status = reply.status, ms, "ab_logix.write");
                self.session = Some(session);
                WriteOutcome::Rejected {
                    wire: format!(
                        "CIP status {:#04x} ({}){}",
                        reply.status,
                        cip::status_description(reply.status),
                        reply.first_ext().map(|e| format!(", extended status {e:#06x}")).unwrap_or_default()
                    ),
                }
            }
            Err(e) => {
                debug!(device = %self.device.id, tag = %resolved.name, result = "net", error = %e, ms, "ab_logix.write");
                session.conn.close(false).await;
                WriteOutcome::Unknown {
                    reason: format!("{where_}: {e} after the write was sent; the write may or may not have happened"),
                }
            }
        }
    }
}
