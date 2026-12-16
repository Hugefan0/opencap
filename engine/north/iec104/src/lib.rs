//! IEC 60870-5-104 server (controlled station) for the opencap tag store (ROADMAP "DNP3 outstation and IEC 60870-5-104
//! server (north)", ADR-0017).
//!
//! A configurable point map ([`opencap_core::config::iec104_server`]) puts tags at a common address and an information
//! object address, with an ASDU type. A master (Geo SCADA, VTScada, zenon, ...) starts data transfer, interrogates
//! (general and counter interrogation, groups 1 to 16), reads single objects, and receives spontaneous changes with
//! quality and CP56Time2a time tags, optionally cyclic (cause 1) and background (cause 2) data. **Every command a master
//! sends** (single, double and regulating-step commands, set points, bitstrings, clock synchronisation, reset process,
//! parameters, file transfer) **is answered with a negative confirmation** and goes nowhere: this crate has no write path
//! to the tag store, to a driver or to a PLC (ADR-0008, `tests/no_write_path.rs`).
//!
//! Pure parts, testable without a socket: [`value`] (tag value to information element), [`time`] (CP56Time2a),
//! [`points`] (the point map), [`station`] (one master request to the ASDUs that answer it), [`refuse`] (the
//! control-direction types that are refused) and [`link`] (the APCI state machine: STARTDT, k and w, t1 to t3). The
//! socket loop is [`server`].

pub mod link;
pub mod points;
pub mod refuse;
pub mod server;
pub mod station;
pub mod time;
pub mod value;

pub use server::{Counters, Iec104North, Iec104Status};
pub use station::TagSource;

/// The agent name and plugin kind.
pub const KIND: &str = "iec104";
