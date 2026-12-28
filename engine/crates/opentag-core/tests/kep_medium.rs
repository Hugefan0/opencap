//! The physical medium of a serial channel in a KEPServerEX export (#108, D-779). Synthetic channels; the addresses are
//! documentation addresses.

use opentag_core::config::kep_import::{import_kep, project_v2_text, v2_from_import, write_outputs_v2, ImportResult};
use opentag_core::config::{load_config, Device, DeviceDefaults};
use serde_json::{json, Map, Value};

const MEDIUM: &str = "servermain.CHANNEL_SERIAL_COMMUNICATIONS_PHYSICAL_MEDIUM";
const IP: &str = "servermain.DEVICE_ETHERNET_COMMUNICATIONS_IP";
const PORT: &str = "servermain.DEVICE_ETHERNET_COMMUNICATIONS_PORT";
const PROTOCOL: &str = "servermain.DEVICE_ETHERNET_COMMUNICATIONS_PROTOCOL";

/// A DF1 channel named `name` with one device, and what `channel` and `device` add to them.
fn channel(name: &str, channel: Value, device: Value) -> Value {
    let mut dev = json!({"common.ALLTYPES_NAME": "PLC", "servermain.DEVICE_ID_STRING": "1",
        "tags": [{"common.ALLTYPES_NAME": "LEVEL", "servermain.TAG_ADDRESS": "N7:0", "servermain.TAG_DATA_TYPE": 4}]});
    dev.as_object_mut().unwrap().extend(device.as_object().unwrap().clone());
    let mut ch = Map::new();
    ch.insert("common.ALLTYPES_NAME".into(), json!(name));
    ch.insert("servermain.MULTIPLE_TYPES_DEVICE_DRIVER".into(), json!("Allen-Bradley DF1"));
    ch.insert("servermain.CHANNEL_SERIAL_COMMUNICATIONS_BAUD_RATE".into(), json!(9600));
    ch.insert("servermain.CHANNEL_SERIAL_COMMUNICATIONS_COM_ID".into(), json!(3));
    ch.extend(channel.as_object().unwrap().clone());
    ch.insert("devices".into(), json!([dev]));
    Value::Object(ch)
}

struct Imported {
    result: ImportResult,
    dir: std::path::PathBuf,
}

impl Imported {
    fn of(test: &str, export: Value) -> Self {
        let dir = std::env::temp_dir().join(format!("opentag-kep-medium-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("export.json");
        std::fs::write(&file, export.to_string()).unwrap();
        let result = import_kep(&file, &serde_json::from_value::<DeviceDefaults>(json!({})).unwrap()).expect("import");
        Self { result, dir }
    }

    fn device(&self, channel: &str) -> &Device {
        let ch = self.result.devices_file.channels.iter().find(|c| c.name == channel);
        &ch.unwrap_or_else(|| panic!("no channel {channel}")).devices[0]
    }

    fn says(&self, needle: &str) -> bool {
        self.result.problems.iter().any(|p| p.contains(needle))
    }
}

impl Drop for Imported {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn link(dev: &Device) -> (&str, &str, i64, bool) {
    (dev.params["transport"].as_str().unwrap(), dev.host.as_str(), dev.port, dev.enabled)
}

#[test]
fn a_com_channel_and_one_that_does_not_say_are_imported_as_before() {
    let export = json!({"project": {"channels": [
        channel("Com", json!({MEDIUM: 1}), json!({})), channel("Silent", json!({}), json!({})),
    ]}});
    let got = Imported::of("com", export);
    for name in ["Com", "Silent"] {
        assert_eq!(link(got.device(name)), ("unmapped", "COM3", 0, true), "{name}");
        assert_eq!(got.device(name).source.get("kep_medium"), None);
    }
    assert!(got.says("Com/PLC: DF1 on COM3 is not mapped"), "{:?}", got.result.problems);
    assert_eq!(got.result.summary.get("serial_media"), None);
}

#[test]
fn ethernet_encapsulation_over_tcp_becomes_transport_tcp_and_the_device_wins_over_the_channel() {
    let at_channel = json!({MEDIUM: 3, "servermain.CHANNEL_ETHERNET_COMMUNICATIONS_IP": "192.0.2.9",
                            "servermain.CHANNEL_ETHERNET_COMMUNICATIONS_PORT": 4009});
    let export = json!({"project": {"channels": [
        channel("Device", at_channel.clone(), json!({IP: "192.0.2.50", PORT: 4001, PROTOCOL: 1})),
        channel("Channel", at_channel, json!({IP: "255.255.255.255"})),
        channel("NoPort", json!({MEDIUM: 3}), json!({IP: "192.0.2.51"})),
    ]}});
    let got = Imported::of("tcp", export);
    assert_eq!(link(got.device("Device")), ("tcp", "192.0.2.50", 4001, true));
    assert_eq!(link(got.device("Channel")), ("tcp", "192.0.2.9", 4009, true), "an unset device address is none");
    assert_eq!(link(got.device("NoPort")), ("tcp", "192.0.2.51", 2101, true));
    assert!(got.says("NoPort/PLC: no usable port"), "{:?}", got.result.problems);
    assert!(!got.says("Device/PLC: DF1 on") && !got.says("Device/PLC: no COM port"), "{:?}", got.result.problems);
    let dev = got.device("Device");
    assert_eq!((&dev.params["com_port"], &dev.params["baudrate"]), (&Value::Null, &json!(9600)));
    assert_eq!(got.result.summary["serial_media"], json!({"tcp": ["Device/PLC", "Channel/PLC", "NoPort/PLC"]}));
}

#[test]
fn udp_modem_no_medium_and_an_unknown_code_are_reported_and_nothing_reads_them() {
    let export = json!({"project": {
    "aliases": [{"common.ALLTYPES_NAME": "Old", "servermain.ALIAS_MAPPED_TO": "Com.PLC"}],
    "channels": [
        channel("Udp", json!({MEDIUM: 3}), json!({IP: "192.0.2.60", PORT: 4001, PROTOCOL: 0})),
        channel("Dial", json!({MEDIUM: 2}), json!({})),
        channel("Nothing", json!({MEDIUM: 0}), json!({})),
        channel("Other", json!({MEDIUM: 9}), json!({})),
        channel("Nowhere", json!({MEDIUM: 3}), json!({})),
    ]}});
    let mut got = Imported::of("rest", export);
    for name in ["Udp", "Nothing", "Other", "Nowhere"] {
        assert_eq!(got.device(name).params["transport"], "unmapped", "{name}");
    }
    let dial = got.device("Dial");
    assert_eq!((dial.enabled, &dial.params["baudrate"]), (false, &json!(9600)), "off, the line settings kept");
    for needle in [
        "Udp/PLC: the terminal server 192.0.2.60 is reached over UDP",
        "Dial/PLC: the KEPServer channel is on a modem",
        "channel 'Dial' (Allen-Bradley DF1) is on a modem",
        "Nothing/PLC: the KEPServer channel has no physical medium",
        "Other/PLC: unknown physical medium 9",
        "Nowhere/PLC: Ethernet encapsulation without the address",
    ] {
        assert!(got.says(needle), "{needle}: {:?}", got.result.problems);
    }
    assert_eq!(
        got.result.summary["serial_media"],
        json!({"modem": ["Dial/PLC"], "none": ["Nothing/PLC"], "udp": ["Udp/PLC"],
               "unknown": ["Other/PLC", "Nowhere/PLC"]})
    );
    assert_eq!(got.result.summary["not_imported"]["aliases"]["entries"], json!([{"name": "Old", "target": "Com.PLC"}]));

    // the project loads, and none of them is read
    let (config, reports) = (got.dir.join("config"), got.dir.join("reports"));
    write_outputs_v2(&mut got.result, &config, &reports).unwrap();
    let loaded = load_config(&config).expect("the import loads as a project");
    assert!(loaded.devices().all(|d| !d.enabled), "{:?}", loaded.warnings);
    let report = std::fs::read_to_string(reports.join("import_summary.json")).unwrap();
    assert!(report.contains("serial_media") && report.contains("is on a modem"), "{report}");
}

/// D-781: the adapter a channel is tied to names a part of the old computer. It is listed, never copied.
#[test]
fn a_network_adapter_of_a_channel_is_listed_and_not_copied() {
    const ADAPTER: &str = "servermain.CHANNEL_ETHERNET_COMMUNICATIONS_NETWORK_ADAPTER_STRING";
    let adapter = json!({ADAPTER: "Example Plant Adapter #2"});
    let export = json!({"project": {"channels": [
        channel("Tied", adapter, json!({})), channel("Free", json!({ADAPTER: ""}), json!({})),
    ]}});
    let mut got = Imported::of("adapter", export);
    assert!(got.says("channel 'Tied': KEPServer network adapter 'Example Plant Adapter #2' is not copied"));
    assert!(!got.says("channel 'Free': KEPServer network adapter"), "{:?}", got.result.problems);
    assert_eq!(got.device("Tied").params.get("bind_address"), None);
    let (config, reports) = (got.dir.join("config"), got.dir.join("reports"));
    write_outputs_v2(&mut got.result, &config, &reports).unwrap();
    let project = project_v2_text(&v2_from_import(&got.result).project);
    assert!(project.contains("Tied") && !project.contains("Example Plant Adapter"), "{project}");
    let summary = std::fs::read_to_string(reports.join("import_summary.json")).unwrap();
    assert!(summary.contains("Example Plant Adapter #2"), "{summary}");
}
