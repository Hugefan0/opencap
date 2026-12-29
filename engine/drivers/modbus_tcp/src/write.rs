//! The Modbus TCP write path (RFC 0002 phase 1, `writes` feature only): FC05 and FC15 for a coil, FC06 and FC16 for
//! holding registers, FC22 for a bit inside a register. Native: the frame is built from a [`WriteFrame`] the pipeline
//! approved, and only from the address that frame carries (an allow-list: the address is parsed again here and must
//! be a coil or a holding register). Anything else is refused before the socket.
//!
//! The Modbus RTU driver (phase 3) plans its writes with [`plan_write`] and [`address_refusal`] from this module, so
//! both transports encode a value the same way and refuse the same tags.
//!
//! Which function code is used, for a tag the pipeline approved:
//!
//! | Tag | Function code |
//! |---|---|
//! | coil `0xxxxx` | FC05 (FC15 with one coil when `params.write_use_fc15` is true, for devices that lack FC05) |
//! | holding register `4xxxxx`, int16/uint16 | FC06 (FC16 with one register when `params.write_use_fc16`) |
//! | holding register, int32/uint32/float32 | FC16, two registers, in the tag's word order |
//! | bit in a holding register `4xxxxx.b` | FC22 only when `params.write_mask_register` is true; otherwise refused (a read-modify-write could overwrite a change the PLC made in between, RFC 0002 §14.7) |
//! | discrete input, input register, 64-bit, string, array | refused |
//!
//! One attempt, never retried. A timeout after the request went out, or a connection lost after sending, is
//! `Unknown` (the read-back decides). What an exception answer says: [`exception_outcome`].

use std::time::Instant;

use async_trait::async_trait;
use opentag_core::config::DType;
use opentag_core::value::Value;
use opentag_core::writes::{WriteFrame, WriteOutcome, Writer};
use serde_json::{Map, Value as Json};
use tokio_modbus::client::Writer as ModbusWrite;
use tracing::debug;

use crate::address::{parse_address, regs_per_dtype, ModbusAddress};
use crate::params::ModbusParams;
use crate::{exception_text, ModbusTcpDriver};

/// The write-only device params (read from `Device.params`, left out of [`ModbusParams`] so a build without the
/// feature parses exactly what it parsed before).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriteOptions {
    /// A coil is written with FC15 (one coil) instead of FC05.
    pub use_fc15: bool,
    /// A 16-bit register is written with FC16 (one register) instead of FC06.
    pub use_fc16: bool,
    /// The device supports FC22 (Mask Write Register), so a bit in a register can be written.
    pub mask_register: bool,
}

impl WriteOptions {
    pub fn from_map(p: &Map<String, Json>) -> Result<Self, String> {
        Self::from_map_for("modbus_tcp", p)
    }

    /// The same for another driver that shares this write path (`modbus_rtu`): `driver` only names the driver in the
    /// error text.
    pub fn from_map_for(driver: &str, p: &Map<String, Json>) -> Result<Self, String> {
        let flag = |name: &str| match p.get(name) {
            None | Some(Json::Null) => Ok(false),
            Some(Json::Bool(b)) => Ok(*b),
            Some(v) => Err(format!("{driver} param {name}={v}: expected true or false")),
        };
        Ok(Self {
            use_fc15: flag("write_use_fc15")?,
            use_fc16: flag("write_use_fc16")?,
            mask_register: flag("write_mask_register")?,
        })
    }
}

/// What goes on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WritePlan {
    /// FC05
    SingleCoil { address: u16, on: bool },
    /// FC15 with one coil
    MultipleCoils { address: u16, bits: Vec<bool> },
    /// FC06
    SingleRegister { address: u16, value: u16 },
    /// FC16
    MultipleRegisters { address: u16, values: Vec<u16> },
    /// FC22
    MaskRegister { address: u16, and_mask: u16, or_mask: u16 },
}

impl WritePlan {
    pub fn fc(&self) -> u8 {
        match self {
            WritePlan::SingleCoil { .. } => 5,
            WritePlan::SingleRegister { .. } => 6,
            WritePlan::MultipleCoils { .. } => 15,
            WritePlan::MultipleRegisters { .. } => 16,
            WritePlan::MaskRegister { .. } => 22,
        }
    }
}

/// Why this tag's address cannot be written, or `None`. Pure; the pipeline asks it before anything else.
pub fn address_refusal(address: &str, dtype: DType, p: &ModbusParams, o: &WriteOptions) -> Option<String> {
    let a = match parse_address(address, dtype, p) {
        Ok(a) => a,
        Err(e) => return Some(e),
    };
    check(&a, o).err()
}

fn check(a: &ModbusAddress, o: &WriteOptions) -> Result<(), String> {
    if !a.dims.is_empty() {
        return Err("an array is not writable (RFC 0002 §4)".into());
    }
    if a.str_len.is_some() {
        return Err("a string is not writable over Modbus in phase 1".into());
    }
    if matches!(a.dtype, DType::Bcd16 | DType::Bcd32) {
        return Err(format!("a {} tag is read-only: there is no BCD write encoding", a.dtype));
    }
    match a.fc {
        1 => Ok(()),
        3 => {
            if a.bit.is_some() {
                return if o.mask_register {
                    Ok(())
                } else {
                    Err("a bit inside a register is writable only with FC22 (params.write_mask_register); a read-modify-write could overwrite a change the PLC made in between".into())
                };
            }
            match regs_per_dtype(a.dtype) {
                1 | 2 => Ok(()),
                _ => Err(format!("{} is not writable over Modbus in phase 1", a.dtype)),
            }
        }
        2 => Err("a discrete input is read-only".into()),
        _ => Err("an input register is read-only".into()),
    }
}

fn dword_words(u: u32, first_word_low: bool) -> [u16; 2] {
    let (hi, lo) = ((u >> 16) as u16, u as u16);
    if first_word_low {
        [lo, hi]
    } else {
        [hi, lo]
    }
}

/// The request for one approved value. Pure: the inverse of `decode_block` for the scalar types phase 1 writes.
pub fn plan_write(
    address: &str,
    dtype: DType,
    raw: &Value,
    p: &ModbusParams,
    o: &WriteOptions,
) -> Result<WritePlan, String> {
    let a = parse_address(address, dtype, p)?;
    check(&a, o)?;
    let at = u16::try_from(a.address).map_err(|_| format!("address {} does not fit 16 bits", a.address))?;
    let swap = |w: u16| if p.byte_order_big { w } else { w.swap_bytes() };
    match a.fc {
        1 => {
            let Value::Bool(on) = raw else { return Err("a coil takes true or false".into()) };
            Ok(if o.use_fc15 {
                WritePlan::MultipleCoils { address: at, bits: vec![*on] }
            } else {
                WritePlan::SingleCoil { address: at, on: *on }
            })
        }
        _ => {
            if let Some(bit) = a.bit {
                let Value::Bool(on) = raw else { return Err("a bit takes true or false".into()) };
                // the word is exchanged in wire order: with a little-endian byte order the bit sits in the swapped word
                let m: u16 = 1 << bit;
                let (and_mask, or_mask) = (!m, if *on { m } else { 0 });
                let (and_mask, or_mask) =
                    if p.byte_order_big { (and_mask, or_mask) } else { (swap(and_mask), swap(or_mask)) };
                return Ok(WritePlan::MaskRegister { address: at, and_mask, or_mask });
            }
            let words: Vec<u16> = match (regs_per_dtype(a.dtype), a.dtype) {
                (1, d) => {
                    let n = raw.as_f64().ok_or("a register takes a number")?;
                    let w = if d == DType::Int16 {
                        i16::try_from(n as i64).map_err(|_| format!("{n} does not fit int16"))? as u16
                    } else {
                        u16::try_from(n as i64).map_err(|_| format!("{n} does not fit uint16"))?
                    };
                    if n.fract() != 0.0 {
                        return Err(format!("{n} is not a whole number"));
                    }
                    vec![swap(w)]
                }
                (2, d) => {
                    let u: u32 = match d {
                        DType::Float32 => {
                            let n = raw.as_f64().ok_or("a float32 takes a number")?;
                            let f = n as f32;
                            if !f.is_finite() {
                                return Err(format!("{n} does not fit float32"));
                            }
                            f.to_bits()
                        }
                        DType::Int32 => {
                            let n = raw.as_f64().ok_or("an int32 takes a number")?;
                            if n.fract() != 0.0 {
                                return Err(format!("{n} is not a whole number"));
                            }
                            i32::try_from(n as i64).map_err(|_| format!("{n} does not fit int32"))? as u32
                        }
                        _ => {
                            let n = raw.as_f64().ok_or("a uint32 takes a number")?;
                            if n.fract() != 0.0 {
                                return Err(format!("{n} is not a whole number"));
                            }
                            u32::try_from(n as i64).map_err(|_| format!("{n} does not fit uint32"))?
                        }
                    };
                    dword_words(u, p.first_word_low).into_iter().map(swap).collect()
                }
                _ => return Err(format!("{} is not writable over Modbus in phase 1", a.dtype)),
            };
            if words.len() == 1 && !o.use_fc16 {
                Ok(WritePlan::SingleRegister { address: at, value: words[0] })
            } else {
                Ok(WritePlan::MultipleRegisters { address: at, values: words })
            }
        }
    }
}

/// What an exception answer to a write with the function code `fc` says about the write. 05 says that the device has the request and is
/// still at it, 0B that a gateway sent it on and heard nothing: neither says that the device did not write (D-754).
pub fn exception_outcome(fc: u8, code: u8) -> WriteOutcome {
    let wire = format!("FC{fc:02} {}", exception_text(code));
    match code {
        0x05 | 0x0B => WriteOutcome::Unknown { reason: format!("{wire}; the write may or may not have happened") },
        _ => WriteOutcome::Rejected { wire },
    }
}

#[async_trait]
impl Writer for ModbusTcpDriver {
    fn refusal(&self, tag: &opentag_core::config::Tag) -> Option<String> {
        match WriteOptions::from_map(&self.device.params) {
            Ok(o) => address_refusal(&tag.address, tag.dtype, &self.params, &o),
            Err(e) => Some(e),
        }
    }

    async fn write(&mut self, frame: &WriteFrame) -> WriteOutcome {
        let options = match WriteOptions::from_map(&self.device.params) {
            Ok(o) => o,
            Err(reason) => return WriteOutcome::NotSent { reason },
        };
        let plan = match plan_write(frame.address(), frame.dtype(), frame.raw(), &self.params, &options) {
            Ok(p) => p,
            Err(reason) => return WriteOutcome::NotSent { reason },
        };
        let where_ = self.where_();
        let timeout = self.timeout();
        let timeout_ms = self.device.timeout_ms;
        let Some(ctx) = self.ctx.as_mut() else {
            return WriteOutcome::NotSent { reason: format!("{where_}: not connected") };
        };
        let fc = plan.fc();
        let started = Instant::now();
        // From here the request may be on the wire: every failure below is "unknown", except an exception that refuses it.
        let res = tokio::time::timeout(timeout, async {
            match &plan {
                WritePlan::SingleCoil { address, on } => ctx.write_single_coil(*address, *on).await,
                WritePlan::MultipleCoils { address, bits } => ctx.write_multiple_coils(*address, bits).await,
                WritePlan::SingleRegister { address, value } => ctx.write_single_register(*address, *value).await,
                WritePlan::MultipleRegisters { address, values } => {
                    ctx.write_multiple_registers(*address, values).await
                }
                WritePlan::MaskRegister { address, and_mask, or_mask } => {
                    ctx.masked_write_register(*address, *and_mask, *or_mask).await
                }
            }
        })
        .await;
        let ms = (started.elapsed().as_secs_f64() * 10_000.0).round() / 10.0;
        let dev = self.device.id.clone();
        match res {
            Err(_) => {
                debug!(device = %dev, fc, result = "timeout", ms, "modbus_tcp.write");
                // the answer may still arrive on this connection: drop it so the next request starts clean
                self.ctx = None;
                WriteOutcome::Unknown {
                    reason: format!(
                        "{where_} FC{fc:02}: no reply within {timeout_ms} ms; the write may or may not have happened"
                    ),
                }
            }
            Ok(Err(tokio_modbus::Error::Transport(e))) => {
                debug!(device = %dev, fc, result = "conn_lost", error = %e, ms, "modbus_tcp.write");
                self.ctx = None;
                WriteOutcome::Unknown { reason: format!("{where_} FC{fc:02}: connection closed after sending ({e})") }
            }
            Ok(Err(tokio_modbus::Error::Protocol(e))) => {
                debug!(device = %dev, fc, result = "protocol", error = %e, ms, "modbus_tcp.write");
                self.ctx = None;
                WriteOutcome::Unknown { reason: format!("{where_} FC{fc:02}: unusable reply ({e})") }
            }
            Ok(Ok(Err(exc))) => {
                let code: u8 = exc.into();
                debug!(device = %dev, fc, result = "exception", code, ms, "modbus_tcp.write");
                exception_outcome(fc, code)
            }
            Ok(Ok(Ok(()))) => {
                debug!(device = %dev, fc, result = "ok", ms, "modbus_tcp.write");
                WriteOutcome::Written { wire: format!("FC{fc:02} ok") }
            }
        }
    }
}
