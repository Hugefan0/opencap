//! Load-time check of serial lines (#68): devices reached through
//! one port or gateway must agree on how the line is run, because one line has one setting.

use std::collections::HashMap;

use opentag_core::config::{Channel, Device};
use opentag_core::pyfmt::{py_str, py_truthy};

use crate::endpoint::serial_link;
use crate::{endpoint_for, Endpoint, Kind};

/// [`check_shared_lines`] for the serial devices of a configuration that will run, as a check of its load. It has no warnings.
pub fn check_lines(channels: &[Channel]) -> Result<Vec<String>, String> {
    check_shared_lines(&running_serial_devices(channels)).map(|()| Vec::new())
}

/// The enabled serial devices that will run: the channel and the device are enabled.
fn running_serial_devices(channels: &[Channel]) -> Vec<&Device> {
    channels
        .iter()
        .filter(|c| c.enabled)
        .flat_map(|c| c.devices.iter())
        .filter(|d| d.enabled && serial_link(d).is_some())
        .collect()
}

type LineKey = (Kind, String, u16);

/// Devices on one line must use the same driver, line settings and `line_params` of the driver table (`ab_df1`: the
/// frame check). The error names both devices and the setting. Unmapped or invalid endpoints are skipped: they are
/// reported elsewhere.
fn check_shared_lines(devices: &[&Device]) -> Result<(), String> {
    let mut order: Vec<LineKey> = Vec::new();
    let mut lines: HashMap<LineKey, Vec<(&Device, Endpoint)>> = HashMap::new();
    for device in devices {
        let Ok(endpoint) = endpoint_for(device) else { continue };
        // one line behind a gateway whichever local address a device reaches it from (D-781)
        let key = Endpoint { bind: None, ..endpoint.clone() }.key();
        if !lines.contains_key(&key) {
            order.push(key.clone());
        }
        lines.entry(key).or_default().push((device, endpoint));
    }
    for key in order {
        let members = &lines[&key];
        if members.len() < 2 {
            continue;
        }
        let setting = |device: &Device, endpoint: &Endpoint| -> Vec<(&'static str, String)> {
            let mut out = vec![("driver", device.driver.clone()), ("line settings", endpoint.settings.describe())];
            for (name, default) in serial_link(device).map_or(&[][..], |s| s.line_params) {
                let set = device.params.get(*name).filter(|v| py_truthy(v));
                out.push((name, set.map_or_else(|| default.to_string(), |v| py_str(v).trim().to_lowercase())));
            }
            out
        };
        let (first, first_ep) = &members[0];
        let want = setting(first, first_ep);
        for (device, endpoint) in &members[1..] {
            let got = setting(device, endpoint);
            for (name, expected) in &want {
                let actual = got.iter().find(|(n, _)| n == name).map(|(_, v)| v);
                if actual != Some(expected) {
                    return Err(format!(
                        "{} and {} share the line {} but differ in {name} ({expected} vs {}); devices on one line must use the same {name}",
                        first.id,
                        device.id,
                        endpoint.describe(),
                        actual.map_or("None", String::as_str)
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dev(id: &str, driver: &str, host: &str, port: i64, params: serde_json::Value) -> Device {
        let mut d = Device::new(id, "C", id, driver, host, port, vec![]);
        d.params = params.as_object().cloned().unwrap_or_default();
        d
    }

    fn check(devs: &[Device]) -> Result<(), String> {
        check_shared_lines(&devs.iter().collect::<Vec<_>>())
    }

    #[test]
    fn agreeing_devices_and_separate_lines_pass() {
        let a = dev("C/A", "modbus_rtu", "192.0.2.50", 4001, json!({"baudrate": 9600}));
        let b = dev("C/B", "modbus_rtu", "192.0.2.50", 4001, json!({"baudrate": 9600, "unit_id": 2}));
        check(&[a.clone(), b]).unwrap();
        let other_line = dev("C/C", "modbus_rtu", "192.0.2.51", 4001, json!({"baudrate": 19200}));
        check(&[a, other_line]).unwrap();
    }

    #[test]
    fn a_difference_names_both_devices_and_the_setting() {
        let a = dev("C/A", "modbus_rtu", "192.0.2.50", 4001, json!({"baudrate": 9600}));
        let b = dev("C/B", "modbus_rtu", "192.0.2.50", 4001, json!({"baudrate": 19200}));
        let e = check(&[a, b]).unwrap_err();
        assert_eq!(
            e,
            "C/A and C/B share the line tcp 192.0.2.50:4001 but differ in line settings (9600 8N1 vs 19200 8N1); devices on one line must use the same line settings"
        );
        for (field, value, what) in
            [("parity", "E", "line settings"), ("bytesize", "7", "line settings"), ("stopbits", "2", "line settings")]
        {
            let a = dev("C/A", "ab_df1", "192.0.2.50", 4001, json!({}));
            let b = dev("C/B", "ab_df1", "192.0.2.50", 4001, json!({ field: value }));
            let e = check(&[a, b]).unwrap_err();
            assert!(e.contains(&format!("differ in {what}")) && e.contains("C/A and C/B"), "{field}: {e}");
        }
    }

    #[test]
    fn driver_and_df1_error_check_must_agree() {
        let a = dev("C/A", "modbus_rtu", "192.0.2.50", 4001, json!({}));
        let b = dev("C/B", "ab_df1", "192.0.2.50", 4001, json!({}));
        assert!(check(&[a, b]).unwrap_err().contains("differ in driver (modbus_rtu vs ab_df1)"));
        let a = dev("C/A", "ab_df1", "192.0.2.50", 4001, json!({}));
        let b = dev("C/B", "ab_df1", "192.0.2.50", 4001, json!({"error_check": "BCC"}));
        let e = check(&[a.clone(), b]).unwrap_err();
        assert!(e.contains("differ in error_check (crc vs bcc)"), "{e}");
        let same = dev("C/B", "ab_df1", "192.0.2.50", 4001, json!({"error_check": " CRC "}));
        check(&[a, same]).unwrap();
    }

    #[test]
    fn host_case_does_not_make_a_second_line_but_a_serial_path_does() {
        let a = dev("C/A", "modbus_rtu", "GW.example", 4001, json!({"baudrate": 9600}));
        let b = dev("C/B", "modbus_rtu", "gw.example", 4001, json!({"baudrate": 19200}));
        assert!(check(&[a, b]).is_err(), "the same gateway");
        let a = dev("C/A", "modbus_rtu", "/dev/ttyUSB0", 0, json!({"transport": "serial"}));
        let b = dev("C/B", "modbus_rtu", "/dev/ttyUSB0", 0, json!({"transport": "serial", "parity": "E"}));
        assert!(check(&[a, b]).unwrap_err().contains("serial /dev/ttyUSB0"));
    }

    #[test]
    fn unmapped_and_invalid_endpoints_are_skipped() {
        let a = dev("C/A", "modbus_rtu", "COM7", 0, json!({"transport": "unmapped"}));
        let b = dev("C/B", "modbus_rtu", "COM7", 0, json!({"transport": "unmapped", "baudrate": 1200}));
        check(&[a, b]).unwrap();
        let bad = dev("C/C", "modbus_rtu", "", 0, json!({}));
        check(&[bad]).unwrap();
    }

    #[test]
    fn only_running_devices_count() {
        let mut off = dev("C/B", "modbus_rtu", "192.0.2.50", 4001, json!({"baudrate": 19200}));
        off.enabled = false;
        let on = dev("C/A", "modbus_rtu", "192.0.2.50", 4001, json!({"baudrate": 9600}));
        let channels = vec![Channel::new("C", vec![on, off])];
        assert_eq!(running_serial_devices(&channels).len(), 1);
        let off_channel = vec![Channel { enabled: false, ..channels[0].clone() }];
        assert!(running_serial_devices(&off_channel).is_empty());
    }
}
