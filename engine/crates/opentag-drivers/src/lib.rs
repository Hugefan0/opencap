//! The driver registry: which driver crate stands behind a configuration's `driver:` name.
//!
//! Each driver is a crate of its own in `engine/drivers/` behind a Cargo feature (`driver-<name>`, ADR-0004 §2, #67), and
//! [`DRIVERS`] has one line for each. What the rest of the engine knows about a driver without building one is not here but in
//! the driver table (`opentag-core/src/config/drivers.rs`); the tests of this crate hold the two and the driver itself
//! together. A device whose driver is not in this build is reported as "not compiled in" and skipped, never polled.
//!
//! The `Driver` trait has no method that writes. A driver that can write says so with `Driver::as_writer`, which exists only
//! with the feature `writes` (RFC 0002); `tests/writers.rs` holds the drivers that have one to the list `WRITE_DRIVERS`.

use std::sync::{Arc, OnceLock};

use serde_json::{json, Value as Json};

use opentag_core::config::loader::register_load_check;
use opentag_core::config::{driver_info, Channel, DType, Device};
use opentag_core::discover::Search;
use opentag_core::driver::{Driver, DriverFactory};
use opentag_core::pyfmt::py_repr_str;

/// Builds a driver for one device. The error is about the device's parameters.
pub type CreateFn = fn(&Device) -> Result<Box<dyn Driver>, String>;

/// One driver crate.
pub struct DriverEntry {
    /// The configuration's `driver:` name.
    pub name: &'static str,
    /// The Cargo feature of `opentag-drivers` (and `opentag-engine`) that compiles it in.
    pub feature: &'static str,
    /// `None` when the feature is off in this build.
    pub create: Option<CreateFn>,
    /// The text of the crate's `catalogue.json`, see [`catalogue`].
    catalogue: &'static str,
}

macro_rules! driver_crates {
    ($($name:literal, $feature:literal, $folder:literal, $driver:path;)*) => {
        /// Every driver crate, compiled in or not. The order is the one the API and the UI list the drivers in.
        pub static DRIVERS: &[DriverEntry] = &[$(DriverEntry {
            name: $name,
            feature: $feature,
            #[cfg(feature = $feature)]
            create: Some(|device| Ok(Box::new(<$driver>::new(device)?))),
            #[cfg(not(feature = $feature))]
            create: None,
            catalogue: include_str!(concat!("../../../drivers/", $folder, "/catalogue.json")),
        }),*];
    };
}

// the configuration's name, the Cargo feature, the crate's folder in `engine/drivers/`, the driver
driver_crates! {
    "modbus_tcp",   "driver-modbus-tcp",   "modbus_tcp",   opentag_driver_modbus_tcp::ModbusTcpDriver;
    "modbus_rtu",   "driver-modbus-rtu",   "modbus_rtu",   opentag_driver_modbus_rtu::ModbusRtuDriver;
    "ab_logix",     "driver-ab-logix",     "ab_logix",     opentag_driver_ab_logix::AbLogixDriver;
    "melsec_mc",    "driver-melsec-mc",    "melsec_mc",    opentag_driver_melsec_mc::MelsecMcDriver;
    "s7",           "driver-s7",           "s7",           opentag_driver_s7::S7Driver;
    "omron_fins",   "driver-omron-fins",   "omron_fins",   opentag_driver_omron_fins::FinsDriver;
    "bacnet_ip",    "driver-bacnet-ip",    "bacnet_ip",    opentag_driver_bacnet_ip::BacnetDriver;
    "snmp",         "driver-snmp",         "snmp",         opentag_driver_snmp::SnmpDriver;
    "ads",          "driver-ads",          "ads",          opentag_driver_ads::AdsDriver;
    "enip",         "driver-enip",         "enip",         opentag_driver_enip::EnipDriver;
    "iec104",       "driver-iec104",       "iec104",       opentag_driver_iec104::Iec104Driver;
    "simulator",    "driver-simulator",    "simulator",    opentag_driver_simulator::SimulatorDriver;
    "ab_df1",       "driver-ab-df1",       "ab_df1",       opentag_driver_ab_df1::AbDf1Driver;
    "ab_pccc",      "driver-ab-pccc",      "ab_pccc_eip",  opentag_driver_ab_pccc_eip::AbPcccEipDriver;
    "opcua_client", "driver-opcua-client", "opcua_client", opentag_driver_opcua_client::OpcUaClientDriver;
    "dnp3",         "driver-dnp3",         "dnp3",         opentag_driver_dnp3::DnpDriver;
}

/// Driver names this build can poll, in the order of [`DRIVERS`].
pub fn compiled_in() -> Vec<&'static str> {
    DRIVERS.iter().filter(|e| e.create.is_some()).map(|e| e.name).collect()
}

pub fn create_driver(device: &Device) -> Result<Box<dyn Driver>, String> {
    let name = device.driver.as_str();
    let Some(entry) = DRIVERS.iter().find(|e| e.name == name) else {
        return Err(format!("unknown driver {}", py_repr_str(name)));
    };
    match entry.create {
        // D-781: a bind_address that is no address is refused here for every driver, never ignored
        Some(create) => opentag_core::net::bind_address(&device.params).and_then(|_| create(device)),
        None => {
            Err(format!("driver {} is not compiled in (build with Cargo feature {})", py_repr_str(name), entry.feature))
        }
    }
}

/// The factory the engine uses for every channel.
pub fn default_factory() -> DriverFactory {
    Arc::new(create_driver)
}

/// The driver catalogue (API-16), one entry per driver in the order of [`DRIVERS`]. The `catalogue.json` of a driver's crate
/// has what only the driver knows: its transport in words, what it can do beyond reading, the JSON Schema of `Device.params`
/// and address examples. The name, the usual port, the dtypes and whether it reads arrays come from the driver table, and whether
/// its devices can be looked for from [`discovery`].
pub fn catalogue() -> &'static [Json] {
    static CATALOGUE: OnceLock<Vec<Json>> = OnceLock::new();
    CATALOGUE.get_or_init(|| {
        let entry = |e: &DriverEntry| {
            let mut entry: Json = serde_json::from_str(e.catalogue).expect("catalogue.json is valid JSON");
            let info = driver_info(e.name).expect("a driver crate has a row in the driver table");
            entry["name"] = json!(info.name);
            entry["default_port"] = json!(info.default_port);
            entry["dtypes"] = DType::ALL.iter().filter(|d| info.reads(**d)).map(|d| json!(d)).collect();
            entry["arrays"] = json!(info.reads_arrays());
            entry["supports_discovery"] = json!(discovery(e.name).is_some());
            entry
        };
        DRIVERS.iter().map(entry).collect()
    })
}

/// The entry of one driver, `None` when it is unknown or not compiled into this build.
pub fn catalogue_entry(name: &str) -> Option<&'static Json> {
    if !compiled_in().contains(&name) {
        return None;
    }
    catalogue().iter().find(|e| e["name"] == name)
}

/// The catalogue entries of the drivers this build can poll, in the order of [`DRIVERS`].
pub fn catalogue_entries() -> Vec<Json> {
    compiled_in().into_iter().filter_map(|n| catalogue_entry(n).cloned()).collect()
}

/// What the drivers of this build have to say about a device's parameters when a configuration is loaded: settings that work
/// but do not do what they seem to.
fn param_warnings(channels: &[Channel]) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    for device in channels.iter().filter(|c| c.enabled).flat_map(|c| &c.devices).filter(|d| d.enabled) {
        warnings.extend(match device.driver.as_str() {
            #[cfg(feature = "driver-ab-df1")]
            "ab_df1" => opentag_driver_ab_df1::params::timing_warning(device),
            #[cfg(feature = "driver-ab-pccc")]
            "ab_pccc" => opentag_driver_ab_pccc_eip::file_check_warning(device),
            _ => None,
        });
    }
    Ok(warnings)
}

/// How devices of the driver `name` are looked for (D-755), `None` when it cannot look for any.
///
/// `enip` and `ab_logix` find the same devices with the same question. It is the one of `ab_logix`, and it is mapped here, because
/// the crate of `enip` must not depend on one that can write (ADR-0022). So a build without `ab_logix` cannot look for devices.
pub fn discovery(name: &str) -> Option<&'static Search> {
    match name {
        #[cfg(feature = "driver-ab-logix")]
        "ab_logix" | "enip" => Some(&opentag_driver_ab_logix::discover::SEARCH),
        _ => None,
    }
}

/// Add the drivers' checks to every configuration load. Call once at start-up, before the first load (idempotent). A load
/// without it (core tests) skips them.
pub fn register_load_checks() {
    #[cfg(any(feature = "driver-modbus-rtu", feature = "driver-ab-df1"))]
    register_load_check(opentag_serial::line_check::check_lines);
    register_load_check(param_warnings);
}

#[cfg(test)]
mod catalogue_tests {
    use super::*;

    #[test]
    fn an_entry_has_what_the_contract_says() {
        for e in catalogue() {
            for key in [
                "name",
                "transport",
                "supports_identity",
                "supports_browse",
                "supports_discovery",
                "params_schema",
                "dtypes",
                "address_examples",
                "address_help",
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
