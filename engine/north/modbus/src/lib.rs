//! Modbus TCP server for the opencap tag store (ROADMAP "Modbus TCP server (north)").
//!
//! A configurable register map ([`opencap_core::config::modbus_server`]) puts tags at addresses of the four Modbus tables.
//! Reads (01, 02, 03, 04) are answered from the tag store at the moment of the request; **every other function code is
//! answered with exception 01** (illegal function), so no client can write through this server (ADR-0008). Pure parts:
//! [`map`] (the register map and value encoding) and [`pdu`] (one request to one response); the socket loop is
//! [`server`].

pub mod map;
pub mod pdu;
pub mod server;

pub use server::{ModbusNorth, ModbusStatus};

/// The agent name and plugin kind.
pub const KIND: &str = "modbus";
