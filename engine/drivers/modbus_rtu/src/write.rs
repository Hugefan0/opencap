//! The Modbus RTU write path (RFC 0002 phase 3, `writes` feature only). The same requests as Modbus TCP, planned by the
//! same code (`opentag_driver_modbus_tcp::write`): FC05 (or FC15) for a coil, FC06 (or FC16) for a 16-bit holding
//! register, FC16 for a 32-bit integer or float, FC22 for a bit in a register only when the device sets
//! `params.write_mask_register`. Discrete inputs, input registers, 64-bit types, strings, arrays and BCD are refused.
//! The frame is built only from the address of the [`WriteFrame`] the pipeline approved.
//!
//! What a serial line adds, and what this module does about it:
//!
//! - **One writer on the line at a time.** Every unit id on a line shares one connection ([`opentag_serial::LinkPool`]).
//!   A write takes the same lock a read does, waits the same inter-frame gap and sets the unit id on the line's
//!   client before it sends, so a write to unit 7 can never carry another unit's id.
//! - **The line is there before the last look** (D-753). Its lock is for the whole process, so a device of another channel
//!   or a connection test can have it, and `inter_frame_ms` can be seconds: `Writer::prepare` waits for both.
//! - **Broadcast is never written.** Unit id 0 is the broadcast address: every device on the line would carry out the
//!   write and none would answer. A device whose `unit_id` is 0 (the default of the shared Modbus parameters), or above
//!   247 (reserved), is refused before anything is sent. Set the device's real unit id.
//! - **A write that gets no answer closes the line**, whatever `close_on_timeout` says. RTU has no transaction id: a
//!   late reply could be taken for the next request's. The outcome is `Unknown` (the read-back decides), and the
//!   other units on the line reconnect on their next request.
//! - A reply from another unit id or with another function code is the same: `Unknown`, the line closed.
//! - After an exception answer the line stays open. What it says about the write is the same as over TCP
//!   ([`exception_outcome`]). Never retried.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use opentag_core::config::Tag;
use opentag_core::writes::{Sending, WriteFrame, WriteOutcome, Writer};
use opentag_driver_modbus_tcp::write::{address_refusal, exception_outcome, plan_write, WriteOptions, WritePlan};
use opentag_serial::IoGuard;
use tokio_modbus::client::Writer as ModbusWrite;
use tokio_modbus::prelude::SlaveContext;
use tokio_modbus::Slave;
use tracing::debug;

use crate::{ModbusRtuDriver, RtuLine};

/// Valid slave addresses of a Modbus serial line (the specification reserves 0 for broadcast and 248 to 255).
const UNITS: std::ops::RangeInclusive<i64> = 1..=247;

impl ModbusRtuDriver {
    fn unit_refusal(&self) -> Option<String> {
        let unit = self.params.unit_id;
        if UNITS.contains(&unit) {
            return None;
        }
        Some(if unit == 0 {
            "unit_id 0 is the Modbus broadcast address: a write would reach every device on the line and none would \
             answer; set the device's own unit id (1 to 247)"
                .to_string()
        } else {
            format!("unit_id {unit} is not a valid Modbus slave address for a write (1 to 247)")
        })
    }

    fn write_options(&self) -> Result<WriteOptions, String> {
        WriteOptions::from_map_for("modbus_rtu", &self.device.params)
    }

    /// The one request, on a line that is free. No `await` comes before it: the last look has just been taken.
    async fn send(&self, plan: WritePlan, mut io: IoGuard<RtuLine>) -> WriteOutcome {
        let (where_, dev) = (self.where_(), self.device.id.as_str());
        let (timeout, timeout_ms, unit) = (self.timeout(), self.device.timeout_ms, self.params.unit_id);
        let line = io.conn();
        // the unit is set on the line's client for this request, as a read does; a unit id was checked above
        line.ctx.set_slave(Slave(unit as u8));
        let fc = plan.fc();
        let started = Instant::now();
        let ctx = &mut line.ctx;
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
        line.last_io = Some(Instant::now());
        let ms = (started.elapsed().as_secs_f64() * 10_000.0).round() / 10.0;
        match res {
            Err(_) => {
                debug!(device = %dev, fc, unit, result = "timeout", ms, "modbus_rtu.write");
                io.drop_line();
                WriteOutcome::Unknown {
                    reason: format!(
                        "{where_} FC{fc:02}: no reply within {timeout_ms} ms; the write may or may not have happened; the line was closed"
                    ),
                }
            }
            Ok(Err(tokio_modbus::Error::Transport(e))) => {
                debug!(device = %dev, fc, unit, result = "conn_lost", error = %e, ms, "modbus_rtu.write");
                io.drop_line();
                WriteOutcome::Unknown { reason: format!("{where_} FC{fc:02}: connection closed after sending ({e})") }
            }
            Ok(Err(tokio_modbus::Error::Protocol(e))) => {
                debug!(device = %dev, fc, unit, result = "protocol", error = %e, ms, "modbus_rtu.write");
                io.drop_line();
                WriteOutcome::Unknown {
                    reason: format!("{where_} FC{fc:02}: unusable reply ({e}); the line was closed"),
                }
            }
            Ok(Ok(Err(exc))) => {
                let code: u8 = exc.into();
                debug!(device = %dev, fc, unit, result = "exception", code, ms, "modbus_rtu.write");
                exception_outcome(fc, code)
            }
            Ok(Ok(Ok(()))) => {
                debug!(device = %dev, fc, unit, result = "ok", ms, "modbus_rtu.write");
                WriteOutcome::Written { wire: format!("FC{fc:02} ok") }
            }
        }
    }
}

#[async_trait]
impl Writer for ModbusRtuDriver {
    fn refusal(&self, tag: &Tag) -> Option<String> {
        if let Some(why) = self.unit_refusal() {
            return Some(why);
        }
        match self.write_options() {
            Ok(o) => address_refusal(&tag.address, tag.dtype, &self.params, &o),
            Err(e) => Some(e),
        }
    }

    async fn write(&mut self, frame: &WriteFrame) -> WriteOutcome {
        match self.prepare(frame).await {
            Ok(send) => send.await,
            Err(reason) => WriteOutcome::NotSent { reason },
        }
    }

    async fn prepare<'a>(&'a mut self, frame: &'a WriteFrame) -> Result<Sending<'a>, String> {
        if let Some(reason) = self.unit_refusal() {
            return Err(reason);
        }
        let options = self.write_options()?;
        let plan = plan_write(frame.address(), frame.dtype(), frame.raw(), &self.params, &options)?;
        let not_connected = || format!("{}: not connected", self.where_());
        let lease = self.lease.as_ref().ok_or_else(not_connected)?;
        let mut io = lease.io().await.ok_or_else(not_connected)?;
        if let Some(last) = io.conn().last_io {
            tokio::time::sleep_until((last + Duration::from_secs_f64(self.gap_s)).into()).await;
        }
        Ok(Box::pin(self.send(plan, io)))
    }
}
