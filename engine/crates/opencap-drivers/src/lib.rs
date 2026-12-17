//! opencap engine driver registry. Read-only by construction: the `Driver` trait has no write.
//!
//! Each driver is its own crate in `engine/drivers/<name>` behind a Cargo feature
//! (`driver-<name>`, ADR-0004 §2, #67), so parallel driver ports never edit the same crate.
//! [`DRIVERS`] is the one static table that maps a config `driver:` name to its crate.
//!
//! A device whose driver is in the table but whose feature is off is reported as "not compiled
//! in"; a driver name the Python engine knows but that has no Rust crate yet is reported as "not
//! implemented yet in the Rust engine". Either way the device is skipped and listed, never
//! polled, exactly how the Python engine treats a driver whose module is missing.
//! The roadmap for the others is in docs/rfc/0001-rust-engine.md.

use std::sync::Arc;

use opencap_core::config::{Device, KNOWN_DRIVERS};
use opencap_core::driver::{Driver, DriverFactory};
use opencap_core::pyfmt::py_repr_str;

/// Builds a driver for one device; the error text is the same as Python's ValueError.
pub type CreateFn = fn(&Device) -> Result<Box<dyn Driver>, String>;

/// One driver crate.
pub struct DriverEntry {
    /// The config `driver:` name (Python `DriverName`).
    pub name: &'static str,
    /// The Cargo feature of `opencap-drivers` (and `opencap-engine`) that compiles it in.
    pub feature: &'static str,
    /// `None` when the feature is off in this build.
    pub create: Option<CreateFn>,
}

/// Every driver crate that exists, compiled in or not. Add one entry per crate.
pub static DRIVERS: &[DriverEntry] = &[
    DriverEntry {
        name: "modbus_tcp",
        feature: "driver-modbus-tcp",
        #[cfg(feature = "driver-modbus-tcp")]
        create: Some(|d| Ok(Box::new(opencap_driver_modbus_tcp::ModbusTcpDriver::new(d)?))),
        #[cfg(not(feature = "driver-modbus-tcp"))]
        create: None,
    },
    DriverEntry {
        name: "modbus_rtu",
        feature: "driver-modbus-rtu",
        #[cfg(feature = "driver-modbus-rtu")]
        create: Some(|d| Ok(Box::new(opencap_driver_modbus_rtu::ModbusRtuDriver::new(d)?))),
        #[cfg(not(feature = "driver-modbus-rtu"))]
        create: None,
    },
    DriverEntry {
        name: "ab_logix",
        feature: "driver-ab-logix",
        #[cfg(feature = "driver-ab-logix")]
        create: Some(|d| Ok(Box::new(opencap_driver_ab_logix::AbLogixDriver::new(d)?))),
        #[cfg(not(feature = "driver-ab-logix"))]
        create: None,
    },
    DriverEntry {
        name: "melsec_mc",
        feature: "driver-melsec-mc",
        #[cfg(feature = "driver-melsec-mc")]
        create: Some(|d| Ok(Box::new(opencap_driver_melsec_mc::MelsecMcDriver::new(d)?))),
        #[cfg(not(feature = "driver-melsec-mc"))]
        create: None,
    },
    DriverEntry {
        name: "s7",
        feature: "driver-s7",
        #[cfg(feature = "driver-s7")]
        create: Some(|d| Ok(Box::new(opencap_driver_s7::S7Driver::new(d)?))),
        #[cfg(not(feature = "driver-s7"))]
        create: None,
    },
    DriverEntry {
        name: "omron_fins",
        feature: "driver-omron-fins",
        #[cfg(feature = "driver-omron-fins")]
        create: Some(|d| Ok(Box::new(opencap_driver_omron_fins::FinsDriver::new(d)?))),
        #[cfg(not(feature = "driver-omron-fins"))]
        create: None,
    },
    DriverEntry {
        name: "bacnet_ip",
        feature: "driver-bacnet-ip",
        #[cfg(feature = "driver-bacnet-ip")]
        create: Some(|d| Ok(Box::new(opencap_driver_bacnet_ip::BacnetDriver::new(d)?))),
        #[cfg(not(feature = "driver-bacnet-ip"))]
        create: None,
    },
    DriverEntry {
        name: "snmp",
        feature: "driver-snmp",
        #[cfg(feature = "driver-snmp")]
        create: Some(|d| Ok(Box::new(opencap_driver_snmp::SnmpDriver::new(d)?))),
        #[cfg(not(feature = "driver-snmp"))]
        create: None,
    },
    DriverEntry {
        name: "ads",
        feature: "driver-ads",
        #[cfg(feature = "driver-ads")]
        create: Some(|d| Ok(Box::new(opencap_driver_ads::AdsDriver::new(d)?))),
        #[cfg(not(feature = "driver-ads"))]
        create: None,
    },
    DriverEntry {
        name: "enip",
        feature: "driver-enip",
        #[cfg(feature = "driver-enip")]
        create: Some(|d| Ok(Box::new(opencap_driver_enip::EnipDriver::new(d)?))),
        #[cfg(not(feature = "driver-enip"))]
        create: None,
    },
    DriverEntry {
        name: "iec104",
        feature: "driver-iec104",
        #[cfg(feature = "driver-iec104")]
        create: Some(|d| Ok(Box::new(opencap_driver_iec104::Iec104Driver::new(d)?))),
        #[cfg(not(feature = "driver-iec104"))]
        create: None,
    },
    DriverEntry {
        name: "simulator",
        feature: "driver-simulator",
        #[cfg(feature = "driver-simulator")]
        create: Some(|d| Ok(Box::new(opencap_driver_simulator::SimulatorDriver::new(d)?))),
        #[cfg(not(feature = "driver-simulator"))]
        create: None,
    },
    DriverEntry {
        name: "ab_df1",
        feature: "driver-ab-df1",
        #[cfg(feature = "driver-ab-df1")]
        create: Some(|d| Ok(Box::new(opencap_driver_ab_df1::AbDf1Driver::new(d)?))),
        #[cfg(not(feature = "driver-ab-df1"))]
        create: None,
    },
    DriverEntry {
        name: "ab_pccc",
        feature: "driver-ab-pccc",
        #[cfg(feature = "driver-ab-pccc")]
        create: Some(|d| Ok(Box::new(opencap_driver_ab_pccc_eip::AbPcccEipDriver::new(d)?))),
        #[cfg(not(feature = "driver-ab-pccc"))]
        create: None,
    },
    DriverEntry {
        name: "opcua_client",
        feature: "driver-opcua-client",
        #[cfg(feature = "driver-opcua-client")]
        create: Some(|d| Ok(Box::new(opencap_driver_opcua_client::OpcUaClientDriver::new(d)?))),
        #[cfg(not(feature = "driver-opcua-client"))]
        create: None,
    },
    DriverEntry {
        name: "dnp3",
        feature: "driver-dnp3",
        #[cfg(feature = "driver-dnp3")]
        create: Some(|d| Ok(Box::new(opencap_driver_dnp3::DnpDriver::new(d)?))),
        #[cfg(not(feature = "driver-dnp3"))]
        create: None,
    },
];

/// Driver names this build can poll, in table order.
pub fn compiled_in() -> Vec<&'static str> {
    DRIVERS.iter().filter(|e| e.create.is_some()).map(|e| e.name).collect()
}

pub fn create_driver(device: &Device) -> Result<Box<dyn Driver>, String> {
    let name = device.driver.as_str();
    match DRIVERS.iter().find(|e| e.name == name) {
        Some(DriverEntry { create: Some(create), .. }) => create(device),
        Some(DriverEntry { feature, .. }) => {
            Err(format!("driver {} is not compiled in (build with Cargo feature {feature})", py_repr_str(name)))
        }
        None if KNOWN_DRIVERS.contains(&name) => {
            Err(format!("driver {} is not implemented yet in the Rust engine", py_repr_str(name)))
        }
        None => Err(format!("unknown driver {}", py_repr_str(name))),
    }
}

/// The driver catalogue (API-16): per driver the transport, what it can do beyond reading, the JSON Schema
/// of `Device.params`, the dtypes and address examples. The data is `catalogue.json` next to this crate's
/// manifest (it was generated from the Python drivers, which are gone, and is edited by hand with a driver's
/// params); the tests check that every known driver has exactly one entry.
pub fn catalogue() -> &'static [serde_json::Value] {
    static CATALOGUE: std::sync::OnceLock<Vec<serde_json::Value>> = std::sync::OnceLock::new();
    CATALOGUE.get_or_init(|| {
        let doc: serde_json::Value =
            serde_json::from_str(include_str!("../catalogue.json")).expect("catalogue.json is valid JSON");
        doc["drivers"].as_array().cloned().expect("catalogue.json has a drivers list")
    })
}

/// The entry of one driver, `None` when it is unknown or not compiled into this build.
pub fn catalogue_entry(name: &str) -> Option<&'static serde_json::Value> {
    if !compiled_in().contains(&name) {
        return None;
    }
    catalogue().iter().find(|e| e["name"] == name)
}

/// The catalogue entries of the drivers this build can poll, in table order.
pub fn catalogue_entries() -> Vec<serde_json::Value> {
    compiled_in().into_iter().filter_map(|n| catalogue_entry(n).cloned()).collect()
}

/// Serial lines at load time (#68): devices on one line must agree on how it is run (an error naming both
/// devices and the setting), and an explicit DF1 `ack_timeout_ms` that leaves no room for the ENQ retries is a
/// warning. Only for the serial drivers compiled in.
#[cfg(any(feature = "driver-modbus-rtu", feature = "driver-ab-df1"))]
fn serial_line_check(channels: &[opencap_core::config::Channel]) -> Result<Vec<String>, String> {
    let running = opencap_serial::line_check::running_serial_devices(channels);
    opencap_serial::line_check::check_shared_lines(&running)?;
    #[allow(unused_mut)]
    let mut warnings: Vec<String> = Vec::new();
    #[cfg(feature = "driver-ab-df1")]
    warnings.extend(
        running
            .iter()
            .filter(|d| d.driver == "ab_df1")
            .filter_map(|d| opencap_driver_ab_df1::params::timing_warning(d)),
    );
    Ok(warnings)
}

/// `ab_pccc` at load time (#440): an explicit `file_check=true` is a warning, the check is not done on EtherNet/IP.
#[cfg(feature = "driver-ab-pccc")]
fn pccc_param_check(channels: &[opencap_core::config::Channel]) -> Result<Vec<String>, String> {
    Ok(channels
        .iter()
        .filter(|c| c.enabled)
        .flat_map(|c| c.devices.iter())
        .filter(|d| d.enabled && d.driver == "ab_pccc")
        .filter_map(opencap_driver_ab_pccc_eip::file_check_warning)
        .collect())
}

/// Add the driver crates' checks to every configuration load. Call once at start-up, before the first load
/// (idempotent). A load without it (core tests) skips them.
pub fn register_load_checks() {
    #[cfg(any(feature = "driver-modbus-rtu", feature = "driver-ab-df1"))]
    opencap_core::config::loader::register_load_check(serial_line_check);
    #[cfg(feature = "driver-ab-pccc")]
    opencap_core::config::loader::register_load_check(pccc_param_check);
}

/// The factory the engine uses for every channel.
pub fn default_factory() -> DriverFactory {
    Arc::new(create_driver)
}

#[cfg(test)]
mod catalogue_tests {
    use super::*;

    #[test]
    fn every_known_driver_has_exactly_one_entry_and_nothing_else_does() {
        let names: Vec<&str> = catalogue().iter().map(|e| e["name"].as_str().unwrap()).collect();
        for d in KNOWN_DRIVERS {
            assert_eq!(names.iter().filter(|n| **n == d).count(), 1, "{d}");
        }
        assert_eq!(names.len(), KNOWN_DRIVERS.len(), "{names:?}");
    }

    #[test]
    fn an_entry_has_what_the_contract_says() {
        for e in catalogue() {
            for key in [
                "name",
                "transport",
                "supports_identity",
                "supports_browse",
                "params_schema",
                "dtypes",
                "address_examples",
            ] {
                assert!(!e[key].is_null(), "{} lacks {key}", e["name"]);
            }
            assert_eq!(e["params_schema"]["type"], "object", "{}", e["name"]);
            assert!(!e["address_examples"].as_array().unwrap().is_empty(), "{}", e["name"]);
        }
    }

    #[test]
    fn the_entries_follow_the_compiled_in_drivers() {
        let listed: Vec<String> = catalogue_entries().iter().map(|e| e["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(listed, compiled_in().iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(catalogue_entry("nope").is_none());
    }
}
