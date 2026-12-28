//! Device settings no device can run with, refused when the configuration API writes them (D-243). Pure.
//!
//! Only what a write sets or changes is judged: a file that already holds such a value still loads (nothing here runs
//! at load), and an unrelated change to that device is not refused because of it.

use serde_json::Value as Json;

use super::drivers::driver_info;
use super::models::API_DEVICE_NAMES;
use super::{paths, timing};

const PORT_MAX: i64 = 65_535;

/// `(field, least value, what it is)` of the whole-number settings besides the port.
const AT_LEAST: [(&str, i64, &str); 6] = [
    ("scan_ms", 1, "the scan rate"),
    ("min_scan_ms", 0, "the minimum scan rate"),
    ("timeout_ms", 1, "the request timeout"),
    ("retries", 0, "retries"),
    ("demote_after", 0, "demote_after (0 turns demotion off)"),
    ("demote_for_ms", 0, "the demotion pause"),
];

fn changed(new: &Json, old: Option<&Json>, key: &str) -> bool {
    old.is_none_or(|o| o.get(key) != new.get(key))
}

/// `(field, message)` for every setting of `new` that cannot work, among those `new` sets or changes against `old`
/// (`None`: a new device). A value of the wrong JSON type is left to the model check.
pub fn setting_faults(new: &Json, old: Option<&Json>) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let driver = new["driver"].as_str().unwrap_or_default();
    let transport = |device: &Json| device["params"]["transport"].as_str().map(str::to_string);
    let is_reached_otherwise = old.is_some_and(|o| transport(o) != transport(new));
    if changed(new, old, "port") || changed(new, old, "driver") || is_reached_otherwise {
        if let Some(port) = new["port"].as_i64() {
            let least = i64::from(driver_info(driver).is_some_and(|d| d.needs_port(transport(new).as_deref())));
            if !(least..=PORT_MAX).contains(&port) {
                out.push(("port", format!("the port must be from {least} to {PORT_MAX} for {driver} (got {port})")));
            }
        }
    }
    for (key, least, what) in AT_LEAST {
        if changed(new, old, key) {
            if let Some(v) = new[key].as_i64() {
                if v < least {
                    out.push((key, format!("{what} must be {least} or more (got {v})")));
                }
            }
        }
    }
    out.extend(timing::faults(&timing::DEVICE_RANGES, new, old));
    out.extend(paths::edit_fault(new, old).map(|why| ("hosts", why)));
    out
}

/// A new device may not take a name the REST paths use as a sub-resource: its routes could not be told apart.
pub fn name_fault(name: &str) -> Option<String> {
    API_DEVICE_NAMES.contains(&name).then(|| format!("the device name {name:?} is used by the REST paths"))
}

/// A tag's own scan rate may be 0 (the device's rate) but not negative.
pub fn tag_scan_fault(tag: &Json) -> Option<String> {
    tag["scan_ms"].as_i64().filter(|v| *v < 0).map(|v| format!("a tag's scan rate cannot be negative (got {v})"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::KNOWN_DRIVERS;

    fn fields(new: &Json, old: Option<&Json>) -> Vec<&'static str> {
        setting_faults(new, old).into_iter().map(|(f, _)| f).collect()
    }

    #[test]
    fn a_new_device_is_judged_on_every_setting() {
        let bad = json!({"driver": "modbus_tcp", "port": 70000, "scan_ms": 0, "min_scan_ms": -1, "timeout_ms": 0,
                         "retries": -1, "demote_after": -1, "demote_for_ms": -1});
        assert_eq!(
            fields(&bad, None),
            ["port", "scan_ms", "min_scan_ms", "timeout_ms", "retries", "demote_after", "demote_for_ms"]
        );
        // the edges that do work
        let edge = json!({"driver": "modbus_tcp", "port": 65535, "scan_ms": 1, "min_scan_ms": 0, "timeout_ms": 1,
                          "retries": 0, "demote_after": 0, "demote_for_ms": 0});
        assert!(fields(&edge, None).is_empty());
        // a minimum above the scan rate is a floor, not a fault; absent settings take their defaults
        assert!(fields(&json!({"driver": "s7", "port": 102, "scan_ms": 100, "min_scan_ms": 1000}), None).is_empty());
        assert!(fields(&json!({"driver": "s7", "port": 102}), None).is_empty());
    }

    #[test]
    fn port_zero_is_a_fault_only_where_a_connection_needs_it() {
        let no_port = ["simulator", "modbus_rtu", "ab_df1", "opcua_client"];
        for driver in KNOWN_DRIVERS {
            let zero = fields(&json!({"driver": driver, "port": 0}), None);
            assert_eq!(zero.is_empty(), no_port.contains(&driver), "{driver}: {zero:?}");
            assert_eq!(fields(&json!({"driver": driver, "port": -1}), None), ["port"], "{driver}");
        }
    }

    #[test]
    fn a_dnp3_outstation_has_a_port_unless_it_is_on_a_serial_line() {
        let dnp3 = |transport: Json| json!({"driver": "dnp3", "port": 0, "params": {"transport": transport}});
        for (transport, faults) in [("serial", 0), ("unmapped", 0), ("tcp", 1), ("udp", 1)] {
            assert_eq!(fields(&dnp3(json!(transport)), None).len(), faults, "{transport}");
        }
        assert_eq!(
            fields(&dnp3(json!("udp")), Some(&dnp3(json!("serial")))),
            ["port"],
            "off the line, on to the network"
        );
    }

    #[test]
    fn an_update_is_judged_only_on_what_it_changes() {
        let old = json!({"driver": "modbus_tcp", "port": 502, "timeout_ms": 0, "retries": -3, "host": "a"});
        let mut new = old.clone();
        new["host"] = json!("b");
        assert!(fields(&new, Some(&old)).is_empty(), "the old faults do not block another change");
        new["retries"] = json!(-4);
        assert_eq!(fields(&new, Some(&old)), ["retries"]);
        new["retries"] = json!(2);
        new["timeout_ms"] = json!(500);
        assert!(fields(&new, Some(&old)).is_empty(), "and they can be repaired");
        // changing the driver judges the port again
        let sim = json!({"driver": "simulator", "port": 0});
        let tcp = json!({"driver": "modbus_tcp", "port": 0});
        assert_eq!(fields(&tcp, Some(&sim)), ["port"]);
    }

    #[test]
    fn names_and_tag_rates() {
        for n in ["tags", "values", "browse", "tags:generate", "read-once"] {
            assert!(name_fault(n).is_some(), "{n}");
        }
        assert!(name_fault("Tags1").is_none());
        assert!(tag_scan_fault(&json!({"scan_ms": -1})).is_some());
        assert!(tag_scan_fault(&json!({"scan_ms": 0})).is_none());
        assert!(tag_scan_fault(&json!({})).is_none());
    }
}
