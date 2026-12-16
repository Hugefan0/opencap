//! The MELSEC MC write path (RFC 0002 phase 3, `writes` feature only): the 3E binary batch write, command 1401. Native:
//! the frame is built from a [`WriteFrame`] the pipeline approved, from the address it carries (parsed again here),
//! and the connection lets only these frames through its write door (`Conn::exchange_write`).
//!
//! | Tag | Request |
//! |---|---|
//! | word device `D`, `W`, `R`, `ZR`, dtype int16, uint16 | batch write in word units, 1 point (1401/0000; iQ-R 1401/0002) |
//! | the same, dtype int32, uint32, float32 | batch write in word units, 2 points, in the tag's word order (`first_word_low`) |
//! | bit device `M`, `L`, `B`, dtype bool, address `M10` | batch write in bit units, 1 point (1401/0001; iQ-R 1401/0003): a native bit write, no read-modify-write |
//! | a bit inside a word (`D100.5`) | refused: the MC protocol has no masked write, and a read-modify-write could overwrite a change the PLC made in between (RFC 0002 section 14.7) |
//! | `X`, `Y`, `DX`, `DY`, `SB`, `SM`, `F`, `V`, timer and counter contacts and coils, `SD`, `SW`, `TN`, `SN`, `CN` | refused: inputs, outputs, special and system devices, and timer and counter values are read-only here |
//! | word access to a bit device (`M16` as uint16), 64-bit types, strings, arrays, BCD | refused |
//!
//! One attempt, never retried. No answer, a lost connection or an unusable reply after the request went out is `Unknown`
//! (the socket is closed, because 3E replies carry no sequence number; the read-back decides). An error end code is
//! `Rejected`: the PLC said it did not take the write. The MC reference does not promise that a refused write of two words
//! leaves both untouched, so after a rejected 32-bit write look at the value.

use std::time::Instant;

use async_trait::async_trait;
use opencap_core::config::{DType, Tag};
use opencap_core::value::Value;
use opencap_core::writes::{WriteFrame, WriteOutcome, Writer};
use tracing::debug;

use crate::address::{device_spec, parse_address, Kind, McAddress};
use crate::conn::NetError;
use crate::frame::{end_code_text, monitoring_timer, parse_reply, request, request_command, Reply};
use crate::params::McParams;
use crate::MelsecMcDriver;

/// Device write, batch (1401). Subcommand: word units 0000 (iQ-R 0002), bit units 0001 (iQ-R 0003).
const CMD_BATCH_WRITE: u16 = 0x1401;
/// The only (command, subcommand) pairs the write door lets through.
pub const WRITE_COMMANDS_SENT: [(u16, u16); 4] =
    [(CMD_BATCH_WRITE, 0x0000), (CMD_BATCH_WRITE, 0x0001), (CMD_BATCH_WRITE, 0x0002), (CMD_BATCH_WRITE, 0x0003)];
/// The bit devices a write may name: internal relay, latch relay, link relay.
const WRITABLE_BIT_DEVICES: [&str; 3] = ["M", "L", "B"];
/// The word devices a write may name: data register, link register, file register, extended file register.
const WRITABLE_WORD_DEVICES: [&str; 4] = ["D", "W", "R", "ZR"];

/// What goes on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McWrite {
    /// 1401 in word units: `words` from device number `head` of the device with this binary code.
    Words { code: u8, head: u32, words: Vec<u16> },
    /// 1401 in bit units: one point.
    Bit { code: u8, number: u32, on: bool },
}

fn check(a: &McAddress) -> Result<(), String> {
    if !a.dims.is_empty() {
        return Err("an array is not writable (RFC 0002 §4)".into());
    }
    if a.str_len.is_some() {
        return Err("a string is not writable over MC in phase 3".into());
    }
    match a.kind {
        Kind::Bit => {
            if !WRITABLE_BIT_DEVICES.contains(&a.device) {
                return Err(format!(
                    "{} is read-only: a write may name the bit devices {} only",
                    a.device,
                    WRITABLE_BIT_DEVICES.join(", ")
                ));
            }
            if a.dtype != DType::Bool {
                return Err(format!(
                    "{} is a bit device: it is written one point at a time (dtype bool), not as {} words",
                    a.device,
                    a.dtype.as_str()
                ));
            }
            Ok(())
        }
        Kind::Word => {
            if !WRITABLE_WORD_DEVICES.contains(&a.device) {
                return Err(format!(
                    "{} is read-only: a write may name the word devices {} only",
                    a.device,
                    WRITABLE_WORD_DEVICES.join(", ")
                ));
            }
            if a.bit.is_some() {
                return Err("a bit inside a word is not written: the MC protocol has no masked write, and a read-modify-write could overwrite a change the PLC made in between (RFC 0002 §14.7)".into());
            }
            match a.dtype {
                DType::Int16 | DType::Uint16 | DType::Int32 | DType::Uint32 | DType::Float32 => Ok(()),
                other => Err(format!("{} is not writable over MC in phase 3", other.as_str())),
            }
        }
    }
}

/// Why this tag's address cannot be written, or `None`. Pure; the pipeline asks it before anything else.
pub fn address_refusal(address: &str, dtype: DType) -> Option<String> {
    match parse_address(address, dtype) {
        Ok(a) => check(&a).err(),
        Err(e) => Some(e),
    }
}

fn whole(n: f64, what: &str) -> Result<f64, String> {
    if n.is_finite() && n.fract() == 0.0 {
        Ok(n)
    } else {
        Err(format!("{n} is not a whole number, so it is not a {what}"))
    }
}

/// The request for one approved value. Pure: the inverse of `decode_block` for the scalar types phase 3 writes.
pub fn plan_write(address: &str, dtype: DType, raw: &Value, p: &McParams) -> Result<McWrite, String> {
    let a = parse_address(address, dtype)?;
    check(&a)?;
    let spec = device_spec(a.device).ok_or_else(|| format!("unknown device {}", a.device))?;
    let number = u32::try_from(a.number).map_err(|_| format!("device number {} does not fit 32 bits", a.number))?;
    if a.kind == Kind::Bit {
        let Value::Bool(on) = raw else { return Err("a bit takes true or false".into()) };
        return Ok(McWrite::Bit { code: spec.code, number, on: *on });
    }
    let split = |u: u32| -> Vec<u16> {
        let (hi, lo) = ((u >> 16) as u16, u as u16);
        if p.first_word_low {
            vec![lo, hi]
        } else {
            vec![hi, lo]
        }
    };
    let n = raw.as_f64().ok_or("a register takes a number")?;
    let words = match a.dtype {
        DType::Int16 => {
            let n = whole(n, "int16")?;
            vec![i16::try_from(n as i64).map_err(|_| format!("{n} does not fit int16"))? as u16]
        }
        DType::Uint16 => {
            let n = whole(n, "uint16")?;
            vec![u16::try_from(n as i64).map_err(|_| format!("{n} does not fit uint16"))?]
        }
        DType::Int32 => {
            let n = whole(n, "int32")?;
            split(i32::try_from(n as i64).map_err(|_| format!("{n} does not fit int32"))? as u32)
        }
        DType::Uint32 => {
            let n = whole(n, "uint32")?;
            split(u32::try_from(n as i64).map_err(|_| format!("{n} does not fit uint32"))?)
        }
        DType::Float32 => {
            let f = n as f32;
            if !f.is_finite() {
                return Err(format!("{n} does not fit float32"));
            }
            split(f.to_bits())
        }
        other => return Err(format!("{} is not writable over MC in phase 3", other.as_str())),
    };
    Ok(McWrite::Words { code: spec.code, head: number, words })
}

/// The 3E request frame of a planned write.
pub fn build_frame(p: &McParams, timer: u16, w: &McWrite) -> Vec<u8> {
    // head device number and device code: 3 + 1 bytes, or 4 + 2 for iQ-R
    let head = |code: u8, number: u32| -> Vec<u8> {
        let mut d = Vec::with_capacity(6);
        if p.iqr() {
            d.extend_from_slice(&number.to_le_bytes());
            d.extend_from_slice(&u16::from(code).to_le_bytes());
        } else {
            d.extend_from_slice(&number.to_le_bytes()[..3]);
            d.push(code);
        }
        d
    };
    match w {
        McWrite::Words { code, head: number, words } => {
            let mut data = head(*code, *number);
            data.extend_from_slice(&(words.len() as u16).to_le_bytes());
            for w in words {
                data.extend_from_slice(&w.to_le_bytes());
            }
            request(p, timer, CMD_BATCH_WRITE, if p.iqr() { 0x0002 } else { 0x0000 }, &data)
        }
        McWrite::Bit { code, number, on } => {
            let mut data = head(*code, *number);
            data.extend_from_slice(&1u16.to_le_bytes());
            // one point is one nibble, the first point in the high nibble
            data.push(if *on { 0x10 } else { 0x00 });
            request(p, timer, CMD_BATCH_WRITE, if p.iqr() { 0x0003 } else { 0x0001 }, &data)
        }
    }
}

/// `None` when `frame` is a write the driver may send, else why it is refused: the command is 1401 with one of its four
/// subcommands, the length field is right, and the number of points is one or two words, or one bit, with the data
/// length that matches. This is the allow-list of the write door; the read door still refuses all of it.
pub fn check_write_frame(frame: &[u8]) -> Option<String> {
    let Some(cmd) = request_command(frame) else {
        return Some("not a binary 3E request frame (the driver sends binary 3E frames only)".into());
    };
    if !WRITE_COMMANDS_SENT.contains(&cmd) {
        return Some(format!(
            "command {:#06x} subcommand {:#06x} is not a device write the driver sends (only 1401/0000 to 1401/0003)",
            cmd.0, cmd.1
        ));
    }
    if usize::from(u16::from_le_bytes([frame[7], frame[8]])) + 9 != frame.len() {
        return Some("the length field of the request does not match the frame".into());
    }
    let iqr = cmd.1 & 2 != 0;
    let bits = cmd.1 & 1 != 0;
    let at = if iqr { 21 } else { 19 };
    let Some(points) = frame.get(at..at + 2).map(|b| usize::from(u16::from_le_bytes([b[0], b[1]]))) else {
        return Some("the request is too short to name its points".into());
    };
    let data = frame.len() - (at + 2);
    let ok = if bits { points == 1 && data == 1 } else { (1..=2).contains(&points) && data == points * 2 };
    if !ok {
        return Some(format!("a write of {points} points with {data} data bytes is not one the driver sends (one or two words, or one bit)"));
    }
    None
}

#[async_trait]
impl Writer for MelsecMcDriver {
    fn refusal(&self, tag: &Tag) -> Option<String> {
        address_refusal(&tag.address, tag.dtype)
    }

    async fn write(&mut self, frame: &WriteFrame) -> WriteOutcome {
        let plan = match plan_write(frame.address(), frame.dtype(), frame.raw(), &self.params) {
            Ok(p) => p,
            Err(reason) => return WriteOutcome::NotSent { reason },
        };
        let request = build_frame(&self.params, monitoring_timer(self.device.timeout_ms), &plan);
        let where_ = self.where_();
        let timeout_ms = self.device.timeout_ms;
        let Some(conn) = self.conn.as_mut() else {
            return WriteOutcome::NotSent { reason: format!("{where_}: not connected") };
        };
        let started = Instant::now();
        let result = conn.exchange_write(&request).await;
        let ms = (started.elapsed().as_secs_f64() * 10_000.0).round() / 10.0;
        let dev = self.device.id.clone();
        // From here the request may be on the wire: every failure below is "unknown", except an error end code. The
        // socket is closed after any of them: 3E replies carry no sequence number, so a late reply must never be taken
        // as the answer to the next request.
        let unknown = |this: &mut Self, reason: String| {
            this.conn = None;
            WriteOutcome::Unknown { reason }
        };
        match result {
            Err(NetError::ReadOnly(why)) => {
                // not reachable: the frame is built here, and the door refused it before the socket
                WriteOutcome::NotSent { reason: format!("{where_}: refused by the write guard: {why}") }
            }
            Err(NetError::Timeout) => {
                debug!(device = %dev, result = "timeout", ms, "melsec write");
                unknown(
                    self,
                    format!(
                        "{where_}: no reply within {timeout_ms} ms; the write may or may not have happened; the socket was closed"
                    ),
                )
            }
            Err(NetError::Lost(l)) => {
                debug!(device = %dev, result = "conn_lost", error = %l, ms, "melsec write");
                unknown(self, format!("{where_}: connection lost after sending ({l})"))
            }
            Err(NetError::Frame(f)) => {
                debug!(device = %dev, result = "bad_reply", error = %f, ms, "melsec write");
                unknown(self, format!("{where_}: unusable reply ({f}); the socket was closed"))
            }
            Ok(reply) => match parse_reply(&reply) {
                Err(f) => unknown(self, format!("{where_}: unusable reply ({f}); the socket was closed")),
                Ok(Reply::EndCode(code)) => {
                    debug!(device = %dev, result = "end_code", code, ms, "melsec write");
                    WriteOutcome::Rejected { wire: end_code_text(code) }
                }
                Ok(Reply::Data(d)) if d.is_empty() => {
                    debug!(device = %dev, result = "ok", ms, "melsec write");
                    WriteOutcome::Written { wire: "MC 1401 ok".into() }
                }
                Ok(Reply::Data(d)) => unknown(
                    self,
                    format!("{where_}: the write was answered with end code 0 and {} unexpected data bytes", d.len()),
                ),
            },
        }
    }
}
