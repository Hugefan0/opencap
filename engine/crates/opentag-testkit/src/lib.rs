//! Test tools: a simulated device for each protocol that needs one, a proxy, an MQTT broker and guards over the sources. A
//! dev-dependency only. Loopback only; nothing here can reach a PLC.
//!
//! - [`CountingProxy`] is there so that "no write frame left the engine" is **measured on the wire**, not inferred (RFC 0002
//!   §12): put it between the engine and a simulator and read how many requests of each function code went through.
//! - [`FakeBroker`] is a minimal MQTT broker whose acknowledgements the test controls.
//! - [`events`] finds the lines the sources write to the log.
//! - [`guard`] reads the sources: it fails when a crate names what is forbidden there (ADR-0008).
//! - [`log`] keeps what a test logs.
//! - [`pki`] makes certificates while a test runs.
//! - [`wait`] waits for a condition instead of a fixed time.

use std::sync::{Mutex, MutexGuard, PoisonError};

pub mod ads;
pub mod bacnet;
pub mod dnp3;
pub mod enip;
pub mod events;
pub mod guard;
pub mod iec104;
pub mod log;
pub mod logix;
pub mod mc;
pub mod modbus;
pub mod mqtt;
pub mod pki;
pub mod proxy;
pub mod relay;
pub mod rtu;
pub mod s7;
#[cfg(unix)]
pub mod serial;
pub mod snmp;
pub mod wait;

pub use ads::{AdsOptions, AdsSim, SimField, SimSymbol, SimType};
pub use bacnet::{BacnetOptions, BacnetSim};
pub use dnp3::Dnp3Outstation;
pub use enip::{EnipOptions, EnipSim, UdpBehaviour};
pub use iec104::Iec104Sim;
pub use logix::{Atomic, LogixBehaviour, LogixSim};
pub use mc::{McBehaviour, McSim};
pub use modbus::{ModbusSlave, SlaveBehaviour};
pub use mqtt::{Acks, FakeBroker, Received};
pub use proxy::CountingProxy;
pub use s7::{S7Behaviour, S7Sim};
pub use snmp::{SimValue, SnmpOptions, SnmpSim};

/// Locks also after a panic, so that a test that failed says why and not that a lock is poisoned. (What
/// `opentag_core::sync::lock` does; this crate has no other use for opentag-core.)
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
