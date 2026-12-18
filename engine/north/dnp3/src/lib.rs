//! DNP3 outstation for the opencap tag store (ROADMAP "DNP3 outstation (north)", ADR-0015).
//!
//! A configurable point map ([`opencap_core::config::dnp3_server`]) puts tags at point indices of binary inputs, analog
//! inputs, counters and frozen counters. A utility SCADA master reads them over TCP: class 0, 1, 2 and 3 polls, range
//! reads, events with time and a bounded event buffer per connection, confirms, multi-fragment responses.
//!
//! **Read-only (ADR-0008).** Every other request is refused with the IIN or the control status IEEE 1815 gives, and
//! nothing a master sends reaches the tag store, a driver or the host clock: SELECT, OPERATE and DIRECT_OPERATE are
//! echoed with status NOT_SUPPORTED, DIRECT_OPERATE_NR gets no response (as the standard says) and is counted, WRITE is
//! refused except the clearing of IIN1.7 (a bit of the connection's own state), and the freeze, restart, time, file
//! and authentication functions are IIN2.0, as are ENABLE and DISABLE_UNSOLICITED unless `dnp3_server.unsolicited` is on (then a
//! master that enables a class is sent its events, see [`session`]). Pure parts: [`map`], [`value`], [`events`], [`session`] (one
//! request fragment to one response fragment) and [`link`] (frames and transport segments); the socket loop is
//! [`server`]. The codec is [`opencap_dnp3`].

pub mod events;
pub mod link;
pub mod map;
pub mod server;
pub mod session;
pub mod value;

pub use server::{Counters, Dnp3North, Dnp3Status};

/// The agent name and plugin kind.
pub const KIND: &str = "dnp3";
