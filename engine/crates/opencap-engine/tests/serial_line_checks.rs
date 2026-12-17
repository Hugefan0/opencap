//! Load-time rules for serial lines (#68, D-196): devices on one line agree on how it is run, and a DF1 ACK
//! timeout that leaves no room for the ENQ retries is a warning. The driver crates add them to the loader
//! (`opencap_drivers::register_load_checks`, called by `main`).

use serde_json::{json, Value};

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("opencap-serialcheck-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn device(channel: &str, name: &str, driver: &str, params: Value, extra: Value) -> Value {
    let mut d = json!({"id": format!("{channel}/{name}"), "channel": channel, "name": name, "driver": driver,
        "host": "192.0.2.50", "port": 4001, "params": params,
        "tags": [{"name": "T", "address": if driver == "ab_df1" { "N7:0" } else { "400001" }, "dtype": "int16"}]});
    d.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    d
}

fn write_project(d: &std::path::Path, channels: Value) {
    let mut channels = channels;
    for dev in channels.as_array_mut().unwrap().iter_mut().flat_map(|c| c["devices"].as_array_mut().unwrap().iter_mut())
    {
        let name = dev["name"].as_str().unwrap().to_string();
        dev["publish"] = json!({"sub_device_id": format!("S_{name}")});
    }
    std::fs::write(d.join("project.json"), json!({"version": 2, "revision": 1, "channels": channels}).to_string())
        .unwrap();
    std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
}

fn load(d: &std::path::Path) -> Result<opencap_core::config::LoadedConfig, String> {
    opencap_drivers::register_load_checks();
    opencap_core::config::load_config(d).map_err(|e| e.to_string())
}

#[test]
fn devices_on_one_line_must_agree_and_the_error_names_both_and_the_setting() {
    let d = dir("mismatch");
    write_project(
        &d,
        json!([{"name": "S", "devices": [
            device("S", "A", "modbus_rtu", json!({"baudrate": 9600}), json!({})),
            device("S", "B", "modbus_rtu", json!({"baudrate": 19200, "unit_id": 2}), json!({}))]}]),
    );
    let e = load(&d).unwrap_err();
    assert!(
        e.contains(
            "S/A and S/B share the line tcp 192.0.2.50:4001 but differ in line settings (9600 8N1 vs 19200 8N1)"
        ),
        "{e}"
    );
    // the same devices agreeing load, and so do devices on different lines
    write_project(
        &d,
        json!([{"name": "S", "devices": [
            device("S", "A", "modbus_rtu", json!({"baudrate": 9600}), json!({})),
            device("S", "B", "modbus_rtu", json!({"baudrate": 9600, "unit_id": 2}), json!({})),
            device("S", "C", "modbus_rtu", json!({"baudrate": 1200}), json!({"port": 4002}))]}]),
    );
    load(&d).unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_disabled_device_or_channel_does_not_count_and_df1_error_check_is_compared() {
    let d = dir("disabled");
    write_project(
        &d,
        json!([{"name": "S", "devices": [
            device("S", "A", "ab_df1", json!({}), json!({})),
            device("S", "B", "ab_df1", json!({"error_check": "bcc"}), json!({"enabled": false}))]}]),
    );
    load(&d).unwrap();
    write_project(
        &d,
        json!([{"name": "S", "devices": [
            device("S", "A", "ab_df1", json!({}), json!({})),
            device("S", "B", "ab_df1", json!({"error_check": "bcc"}), json!({}))]}]),
    );
    let e = load(&d).unwrap_err();
    assert!(e.contains("S/A and S/B share the line") && e.contains("differ in error_check (crc vs bcc)"), "{e}");
    write_project(
        &d,
        json!([{"name": "S", "devices": [device("S", "A", "ab_df1", json!({}), json!({}))]},
               {"name": "T", "enabled": false, "devices": [
                   device("T", "B", "ab_df1", json!({"error_check": "bcc"}), json!({}))]}]),
    );
    load(&d).unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn df1_timing_that_cannot_work_is_a_warning_and_auto_is_not() {
    let d = dir("timing");
    write_project(
        &d,
        json!([{"name": "S", "devices": [
            device("S", "A", "ab_df1", json!({"ack_timeout_ms": 1000, "enq_retries": 3}), json!({"timeout_ms": 2000})),
            device("S", "B", "ab_df1", json!({}), json!({"port": 4002, "timeout_ms": 2000})),
            device("S", "C", "ab_df1", json!({"ack_timeout_ms": 400, "enq_retries": 3}), json!({"port": 4003, "timeout_ms": 2000}))]}]),
    );
    let l = load(&d).unwrap();
    let w: Vec<&String> = l.warnings.iter().filter(|w| w.contains("ack_timeout_ms")).collect();
    assert_eq!(w.len(), 1, "{:?}", l.warnings);
    assert!(
        w[0].starts_with("S/A: ack_timeout_ms=1000 with timeout_ms=2000: only 1 of enq_retries=3 ENQ(s) fit")
            && w[0].contains("use ack_timeout_ms <= 500"),
        "{}",
        w[0]
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_project_v2_is_checked_too() {
    let d = dir("v2");
    let project = json!({"version": 2, "revision": 1, "channels": [{"name": "S", "devices": [
        device("S", "A", "modbus_rtu", json!({"parity": "E"}), json!({"publish": {"sub_device_id": "A"}})),
        device("S", "B", "modbus_rtu", json!({"unit_id": 2}), json!({"publish": {"sub_device_id": "B"}}))]}]});
    std::fs::write(d.join("project.json"), project.to_string()).unwrap();
    std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
    let e = load(&d).unwrap_err();
    assert!(
        e.contains("S/A and S/B share the line") && e.contains("differ in line settings (19200 8E1 vs 19200 8N1)"),
        "{e}"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn pccc_explicit_file_check_true_is_a_warning_and_unset_or_false_is_not() {
    let d = dir("pccc-file-check");
    let pccc = |name: &str, params: Value, port: u16| {
        let mut dev = device("P", name, "ab_pccc", params, json!({"port": port}));
        dev["tags"] = json!([{"name": "T", "address": "N7:0", "dtype": "int16"}]);
        dev
    };
    write_project(
        &d,
        json!([{"name": "P", "devices": [
            pccc("A", json!({"file_check": true}), 44818),
            pccc("B", json!({}), 44819),
            pccc("C", json!({"file_check": false}), 44820),
            pccc("D", json!({"file_check": "on"}), 44821)]}]),
    );
    let l = load(&d).unwrap();
    let w: Vec<&String> = l.warnings.iter().filter(|w| w.contains("file_check")).collect();
    assert_eq!(w.len(), 2, "{:?}", l.warnings);
    assert!(w[0].starts_with("P/A: file_check=true has no effect on EtherNet/IP"), "{}", w[0]);
    assert!(w[1].starts_with("P/D: file_check=true has no effect"), "{}", w[1]);
    let _ = std::fs::remove_dir_all(&d);
}
