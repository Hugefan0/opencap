//! IEC 60870-5-104 codec for opencap's read-only controlling station and its read-only controlled station
//! (ADR-0017). No I/O: bytes in, structures out, and the other way round.
//!
//! - [`apci`] has the three frame formats (I, S, U), the sequence number arithmetic and an incremental decoder.
//! - [`asdu`] reads the monitor-direction ASDUs: single and double points, step positions, bitstrings, normalised,
//!   scaled and short-float measurands, integrated totals (each with and without CP24Time2a or CP56Time2a),
//!   end of initialisation, and the confirmations of an interrogation. Any other type is reported as unsupported,
//!   never guessed at.
//! - [`time`] has CP24Time2a and CP56Time2a.
//! - [`request`] has what the client may send: [`request::Request`] is closed: general interrogation, counter
//!   interrogation with FRZ = 0 (read, never freeze or reset) and the read command. There is no function that frames
//!   any other ASDU (ADR-0008); `tests/read_only.rs` of this crate fails if there were.
//!
//! - [`encode`] is the other side, for the server (north): monitor-direction ASDUs from [`asdu::Object`]s, end of
//!   initialisation, and [`encode::mirror`], which answers a master's request with the same octets and a cause of
//!   confirmation, termination or error (44 to 47). Nothing there can frame a command or any other control-direction
//!   ASDU of its own (`tests/server_encode.rs`).
//!
//! The 104 profile is fixed: COT of 2 octets (cause, originator), common address of 2 octets, information object
//! address of 3 octets.
//!
//! Written from the frame layouts of IEC 60870-5-101/104 as summarised in `docs/spikes/iec104.md`. The source of
//! lib60870 (GPL-3.0) was not read; it is only a separate test peer in CI.

pub mod apci;
pub mod asdu;
pub mod encode;
pub mod request;
pub mod time;
