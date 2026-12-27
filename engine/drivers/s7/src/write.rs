//! The S7 write path (RFC 0002 phase 3, D-758, `writes` feature only): S7comm write var, job function 0x05, with one item.
//! Native: the PDU is built from a [`WriteFrame`] the pipeline approved, from the address it carries (parsed again here),
//! and the connection lets only these PDUs through its write door (`Conn::request_write`).
//!
//! | Tag | Item |
//! |---|---|
//! | a bit of a data block or of M (`DB1,X4.3`, `DB1.DBX4.3`, `M10.3`), and a bit of a byte, word or double word (`DB1,W4.3`) | one bit, transport size 0x01: the CPU sets that bit alone, no read-modify-write |
//! | a byte (`DB1,B4`, `MB4`) as int16, uint16, int32 or uint32 | 1 byte; the value must fit the 8 bits, with the sign the dtype has |
//! | a word (`DB1,W4`, `DB1,INT4`, `MW4`) as int16 or uint16 | 2 bytes, in the tag's byte order (`byte_order_big`) |
//! | a double word (`DB1,D4`, `DB1,DINT4`, `DB1,REAL4`, `MD4`) as int32, uint32 or float32 | 4 bytes, the same |
//! | inputs and outputs (`I`, `Q`), timers and counters | refused: the process image and the counting values belong to the program |
//! | 64-bit types, strings, arrays, BCD, dates | refused |
//!
//! One attempt, never retried. No answer, a lost connection or an unusable reply after the request went out is `Unknown`
//! (the connection is closed; the read-back decides). An item return code other than 0xFF, or an error in the header of
//! the answer, is `Rejected`: the CPU said it did not take the write.

use std::time::Instant;

use async_trait::async_trait;
use opentag_core::config::{DType, Tag};
use opentag_core::decode::whole;
use opentag_core::value::Value;
use opentag_core::writes::{WriteFrame, WriteOutcome, Writer};
use tracing::debug;

use crate::address::{parse_s7_address, Area, Kind, S7Address};
use crate::conn::NetError;
use crate::params::S7Params;
use crate::proto::{job_header, ParsedPdu, ReplyError, PDU_ACK_DATA, PDU_JOB, WL_BYTE};
use crate::{header_error_text, return_code_text, S7Driver};

/// Job function write var: the only one the write door lets through.
pub const FN_WRITE_VAR: u8 = 0x05;
/// Transport size of an item that is one bit; its address counts bits.
const WL_BIT: u8 = 0x01;
/// Transport sizes in the data header: one bit (length in bits), and bytes (length in bits too).
const DATA_BIT: u8 = 0x03;
const DATA_BYTES: u8 = 0x04;
/// Function, item count and one 12-byte item.
const PARAM_LEN: usize = 14;
const HEADER_LEN: usize = 10;

/// What goes on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S7Write {
    /// 1, 2 or 4 bytes from byte `start`.
    Bytes { area: u8, db: u16, start: u32, bytes: Vec<u8> },
    /// Bit `bit` (0 to 7) of byte `start`.
    Bit { area: u8, db: u16, start: u32, bit: u8, on: bool },
}

fn check(a: &S7Address) -> Result<(), String> {
    match a.area {
        Area::Db | Area::M => {}
        Area::I | Area::Q => {
            return Err(format!(
                "{} is read-only: a write goes to a data block or to M, and the program moves it to the output",
                if a.area == Area::I { "an input (I)" } else { "an output (Q)" }
            ))
        }
        Area::T | Area::C => return Err("a timer or a counter is read-only".into()),
    }
    if !a.dims.is_empty() {
        return Err("an array is not writable (RFC 0002 §4)".into());
    }
    match (a.kind, a.dtype) {
        (Kind::Bit | Kind::Byte | Kind::Word | Kind::Dword, DType::Bool)
        | (Kind::Byte, DType::Int16 | DType::Uint16 | DType::Int32 | DType::Uint32)
        | (Kind::Word, DType::Int16 | DType::Uint16)
        | (Kind::Dword, DType::Int32 | DType::Uint32 | DType::Float32)
        | (Kind::Real, DType::Float32) => Ok(()),
        (kind, dtype) => Err(format!("{} as {} is not writable over S7", kind.as_str(), dtype.as_str())),
    }
}

/// Why this tag's address cannot be written, or `None`. Pure; the pipeline asks it before anything else.
pub fn address_refusal(address: &str, dtype: DType, p: &S7Params) -> Option<String> {
    parse_s7_address(address, dtype, p).and_then(|a| check(&a)).err()
}

/// The request for one approved value. Pure: the inverse of `decode_block` for what [`address_refusal`] lets through.
pub fn plan_write(address: &str, dtype: DType, raw: &Value, p: &S7Params) -> Result<S7Write, String> {
    let a = parse_s7_address(address, dtype, p)?;
    check(&a)?;
    // the parser bounds both
    let db = u16::try_from(a.db).map_err(|_| format!("DB number {} does not fit 16 bits", a.db))?;
    let start = u32::try_from(a.start).map_err(|_| format!("byte {} does not fit 32 bits", a.start))?;
    let area = a.area.code();
    if let Some(bit) = a.bit {
        let Value::Bool(on) = raw else { return Err("a bit takes true or false".into()) };
        // where the reader takes the bit from: bit 0 of a word is in its last byte, or in its first with the bytes reversed
        let below = bit / 8;
        let byte = if p.byte_order_big { a.size as u32 - 1 - below } else { below };
        return Ok(S7Write::Bit { area, db, start: start + byte, bit: (bit % 8) as u8, on: *on });
    }
    let n = raw.as_f64().ok_or("a number is needed here")?;
    let size = a.size as usize;
    let bits = if dtype == DType::Float32 {
        let f = n as f32;
        if !f.is_finite() {
            return Err(format!("{n} does not fit float32"));
        }
        f.to_bits()
    } else {
        let i = whole(n).ok_or_else(|| format!("{n} is not a whole number"))?;
        let width = 8 * size as u32;
        let (lo, hi) = match dtype {
            DType::Int16 | DType::Int32 => (-(1i128 << (width - 1)), (1i128 << (width - 1)) - 1),
            _ => (0, (1i128 << width) - 1),
        };
        if !(lo..=hi).contains(&i) {
            return Err(format!("{n} does not fit the {width} bits of {address} as {} ({lo} to {hi})", dtype.as_str()));
        }
        i as u32
    };
    let mut bytes = bits.to_be_bytes()[4 - size..].to_vec();
    if !p.byte_order_big {
        bytes.reverse();
    }
    Ok(S7Write::Bytes { area, db, start, bytes })
}

/// The job PDU of a planned write.
pub fn build_pdu(seq: u16, w: &S7Write) -> Vec<u8> {
    let (area, db, address, item_size, count, kind, bits, data) = match w {
        S7Write::Bytes { area, db, start, bytes } => {
            (*area, *db, start * 8, WL_BYTE, bytes.len() as u16, DATA_BYTES, 8 * bytes.len() as u16, bytes.clone())
        }
        S7Write::Bit { area, db, start, bit, on } => {
            (*area, *db, start * 8 + u32::from(*bit), WL_BIT, 1, DATA_BIT, 1, vec![u8::from(*on)])
        }
    };
    let mut f = job_header(seq, PARAM_LEN, 4 + data.len());
    f.extend_from_slice(&[FN_WRITE_VAR, 1, 0x12, 0x0A, 0x10, item_size]);
    f.extend_from_slice(&count.to_be_bytes());
    f.extend_from_slice(&db.to_be_bytes());
    f.push(area);
    f.extend_from_slice(&address.to_be_bytes()[1..]);
    f.extend_from_slice(&[0x00, kind]);
    f.extend_from_slice(&bits.to_be_bytes());
    f.extend_from_slice(&data);
    f
}

/// `None` when `pdu` is a write the driver may send, else why it is refused: a write var job with one item in a data block
/// or in M, of one bit or of 1, 2 or 4 whole bytes, with exactly the data that belongs to it. This is the allow-list of the
/// write door; the read door still refuses all of it.
pub fn check_write_pdu(pdu: &[u8]) -> Option<String> {
    let word = |at: usize| usize::from(u16::from_be_bytes([pdu[at], pdu[at + 1]]));
    if pdu.len() < HEADER_LEN + PARAM_LEN + 5 || pdu[..2] != [0x32, PDU_JOB] {
        return Some("not an S7 write job".into());
    }
    if pdu[10] != FN_WRITE_VAR {
        return Some(format!("S7 job 0x{:02X} is not write var", pdu[10]));
    }
    let data = pdu.len() - HEADER_LEN - PARAM_LEN;
    if word(6) != PARAM_LEN || word(8) != data {
        return Some("the lengths in the header do not match the PDU".into());
    }
    if pdu[11..15] != [1, 0x12, 0x0A, 0x10] {
        return Some("a write names one item, by area and address".into());
    }
    let (count, db, area) = (word(16), word(18), pdu[20]);
    if !(area == Area::Db.code() && db != 0 || area == Area::M.code() && db == 0) {
        return Some(format!("area 0x{area:02X} with DB {db} is not one the driver writes (a data block, or M)"));
    }
    let (kind, bits, bytes) = (pdu[25], word(26), data - 4);
    let ok = match pdu[15] {
        WL_BIT => count == 1 && kind == DATA_BIT && bits == 1 && bytes == 1 && pdu[28] <= 1,
        // whole bytes: the bit number in the address is 0
        WL_BYTE => {
            matches!(count, 1 | 2 | 4)
                && kind == DATA_BYTES
                && bits == 8 * count
                && bytes == count
                && pdu[23].trailing_zeros() >= 3
        }
        _ => false,
    };
    (!ok).then(|| "a write is one bit, or 1, 2 or 4 bytes, with the data that belongs to it".into())
}

/// The return code of the item in the answer to a write.
fn item_code(p: &ParsedPdu) -> Result<u8, String> {
    if p.pdu_type != PDU_ACK_DATA || p.parameters != [FN_WRITE_VAR, 1] {
        return Err("the answer is not one to a write of one item".into());
    }
    match p.data[..] {
        [code] => Ok(code),
        _ => Err(format!("{} bytes where one return code belongs", p.data.len())),
    }
}

#[async_trait]
impl Writer for S7Driver {
    fn refusal(&self, tag: &Tag) -> Option<String> {
        address_refusal(&tag.address, tag.dtype, &self.params)
    }

    async fn write(&mut self, frame: &WriteFrame) -> WriteOutcome {
        let plan = match plan_write(frame.address(), frame.dtype(), frame.raw(), &self.params) {
            Ok(p) => p,
            Err(reason) => return WriteOutcome::NotSent { reason },
        };
        let where_ = self.where_();
        let timeout_ms = self.device.timeout_ms;
        let Some(conn) = self.conn.as_mut() else {
            return WriteOutcome::NotSent { reason: format!("{where_}: not connected") };
        };
        let seq = conn.next_seq();
        let started = Instant::now();
        let result = conn.request_write(&build_pdu(seq, &plan), seq).await;
        let ms = (started.elapsed().as_secs_f64() * 10_000.0).round() / 10.0;
        // From here the request may be on the wire: every failure is "unknown", except an answer that says no. The
        // connection is closed after any of them, so that a late answer is never taken for the one to another request.
        let why = match result {
            Err(NetError::ReadOnly(why)) => {
                // not reachable: the PDU is built here, and the door refused it before the socket
                return WriteOutcome::NotSent { reason: format!("{where_}: refused by the write guard: {why}") };
            }
            Err(NetError::Reply(ReplyError::Header { code, text })) => {
                debug!(device = %self.device.id, result = "header_error", code, ms, "s7 write");
                return WriteOutcome::Rejected { wire: header_error_text(code).unwrap_or(text) };
            }
            Err(NetError::Timeout) => {
                format!("no reply within {timeout_ms} ms; the write may or may not have happened")
            }
            Err(NetError::Lost(l)) => format!("connection lost after sending ({l})"),
            Err(NetError::Frame(f) | NetError::Reply(ReplyError::Malformed(f))) => format!("unusable reply ({f})"),
            Ok(reply) => match item_code(&reply) {
                Ok(0xFF) => {
                    debug!(device = %self.device.id, result = "ok", ms, "s7 write");
                    return WriteOutcome::Written { wire: "S7 write var ok".into() };
                }
                Ok(code) => {
                    debug!(device = %self.device.id, result = "return_code", code, ms, "s7 write");
                    return WriteOutcome::Rejected { wire: return_code_text(code) };
                }
                Err(f) => format!("unusable reply ({f})"),
            },
        };
        debug!(device = %self.device.id, result = "unknown", why, ms, "s7 write");
        self.drop_conn();
        WriteOutcome::Unknown { reason: format!("{where_}: {why}; the connection was closed") }
    }
}
