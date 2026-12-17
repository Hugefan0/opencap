//! Test tools for the write path (RFC 0002 §12, design note §8). They exist so that "no write frame left the engine"
//! is **measured on the wire**, not inferred: put a [`CountingProxy`] between the engine and a simulator and read how
//! many requests of each function code went through. Loopback only; nothing here can reach a PLC.

pub mod ads;
pub mod bacnet;
pub mod dnp3;
pub mod enip;
pub mod iec104;
pub mod logix;
pub mod mc;
pub mod modbus;
pub mod mqtt;
pub mod proxy;
pub mod rtu;
pub mod snmp;

pub use ads::{AdsOptions, AdsSim, SimField, SimSymbol, SimType};
pub use bacnet::{BacnetOptions, BacnetSim};
pub use dnp3::Dnp3Outstation;
pub use enip::{EnipOptions, EnipSim};
pub use iec104::Iec104Sim;
pub use logix::{Atomic, LogixBehaviour, LogixSim};
pub use mc::{McBehaviour, McSim};
pub use modbus::{ModbusSlave, SlaveBehaviour};
pub use mqtt::{Acks, FakeBroker, Received};
pub use proxy::CountingProxy;
pub use snmp::{SimValue, SnmpOptions, SnmpSim};
