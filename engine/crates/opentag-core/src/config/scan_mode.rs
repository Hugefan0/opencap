//! `Device.scan_mode` (#111, D-769): who decides when a device is read.
//!
//! - `periodic` (the default): every tag at its own rate or the device's, as long as the engine runs.
//! - `demand`: nothing is read by itself. A value comes from a read somebody asks for (`read-once`) and is stale again after
//!   three times the tag's rate.
//! - `client`: a tag without a rate of its own ([`Device::follows_clients`]) is read as often as the fastest OPC UA client asks,
//!   never faster than `min_scan_ms`, and at `scan_ms` while no client has it. A tag with a rate keeps it.
//!
//! What slows a tag down also slows down what else rests on it. [`warnings`] names the devices where that matters.

use serde::{Deserialize, Serialize};

use super::alarms::AlarmSpec;
use super::models::{Channel, Device, Tag};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScanMode {
    #[default]
    Periodic,
    Demand,
    Client,
}

impl ScanMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ScanMode::Periodic => "periodic",
            ScanMode::Demand => "demand",
            ScanMode::Client => "client",
        }
    }

    pub fn is_periodic(&self) -> bool {
        *self == ScanMode::Periodic
    }
}

impl Device {
    /// Is the tag read at the rate the clients ask for? Only on a device of the mode `client`, and only without a rate of its
    /// own (its `scan_ms`, or that of a tag group above it, which the loader has folded into it).
    pub fn follows_clients(&self, tag: &Tag) -> bool {
        self.scan_mode == ScanMode::Client && tag.enabled && tag.scan_ms.is_none_or(|ms| ms == 0)
    }

    /// The tags [`follows_clients`](Self::follows_clients) holds for.
    pub fn client_tags(&self) -> usize {
        self.tags.iter().filter(|t| self.follows_clients(t)).count()
    }

    /// What `scan_mode` cannot be combined with.
    pub(super) fn check_scan_mode(&self) -> Result<(), String> {
        if self.scan_mode == ScanMode::Demand && self.dynamic_enabled() {
            return Err(format!(
                "{}: scan_mode demand reads nothing by itself, and dynamic tags are read all the time: turn dynamic_tags off or take another scan_mode",
                self.id
            ));
        }
        Ok(())
    }
}

/// Devices whose scan mode leaves an alarm or a write without the values it rests on. One line for each device.
pub(super) fn warnings(channels: &[Channel], alarms: &[AlarmSpec]) -> Vec<String> {
    let mut out = Vec::new();
    for device in channels.iter().flat_map(|c| &c.devices).filter(|d| d.enabled && !d.scan_mode.is_periodic()) {
        let prefix = format!("{}/", device.id);
        let watched: std::collections::HashSet<&str> =
            alarms.iter().filter(|a| a.enabled).filter_map(|a| a.tag.strip_prefix(&prefix)).collect();
        let concerned = |t: &&Tag| device.scan_mode == ScanMode::Demand || device.follows_clients(t);
        let watched = device.tags.iter().filter(concerned).filter(|t| watched.contains(t.name.as_str())).count();
        // the interlocks and the last value a write is checked against can be any tag of the device
        let writes = device.writes.as_ref().is_some_and(|w| w.enabled) && device.tags.iter().any(|t| t.write.is_some());
        if watched == 0 && !writes {
            continue;
        }
        let mut what = Vec::new();
        if watched > 0 {
            what.push(format!("{watched} tag(s) have an alarm"));
        }
        if writes {
            what.push("it has tags that can be written".to_string());
        }
        out.push(match device.scan_mode {
            ScanMode::Demand => format!(
                "{}: scan_mode demand, and {}: an alarm sees a value only when somebody reads the device, and a write is refused unless it was read just before",
                device.id,
                what.join(" and ")
            ),
            _ => format!(
                "{}: scan_mode client, and {}: a client that asks for a slow rate slows them down; give a tag that must not wait a scan_ms of its own",
                device.id,
                what.join(" and ")
            ),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::alarms::AlarmKind;
    use crate::config::{DType, DynamicTagsCfg};
    use serde_json::json;

    fn device(mode: ScanMode) -> Device {
        let mut own = Tag::new("Own", "a.1", DType::Int16);
        own.scan_ms = Some(500);
        let mut zero = Tag::new("Zero", "a.2", DType::Int16);
        zero.scan_ms = Some(0);
        let mut off = Tag::new("Off", "a.3", DType::Int16);
        off.enabled = false;
        let tags = vec![Tag::new("Free", "a.0", DType::Int16), own, zero, off];
        let mut d = Device::new("C/D", "C", "D", "simulator", "sim", 0, tags);
        d.scan_mode = mode;
        d
    }

    #[test]
    fn a_device_without_the_key_is_periodic_and_is_written_without_it() {
        let text = json!({"id": "C/D", "channel": "C", "name": "D", "driver": "simulator", "host": "sim", "port": 0, "tags": []});
        let d: Device = serde_json::from_value(text.clone()).unwrap();
        assert_eq!(d.scan_mode, ScanMode::Periodic);
        assert!(serde_json::to_value(&d).unwrap().get("scan_mode").is_none());
        for mode in [ScanMode::Demand, ScanMode::Client] {
            let mut text = text.clone();
            text["scan_mode"] = json!(mode.as_str());
            let d: Device = serde_json::from_value(text).unwrap();
            assert_eq!(d.scan_mode, mode);
            assert_eq!(serde_json::to_value(&d).unwrap()["scan_mode"], mode.as_str());
        }
        let mut wrong = text;
        wrong["scan_mode"] = json!("sometimes");
        assert!(serde_json::from_value::<Device>(wrong).is_err());
    }

    #[test]
    fn only_a_tag_without_a_rate_of_its_own_follows_the_clients() {
        let follow = |mode| {
            let d = device(mode);
            d.tags.iter().filter(|t| d.follows_clients(t)).map(|t| t.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(follow(ScanMode::Client), ["Free", "Zero"]);
        assert!(follow(ScanMode::Periodic).is_empty());
        assert!(follow(ScanMode::Demand).is_empty());
        assert_eq!(device(ScanMode::Client).client_tags(), 2);
    }

    #[test]
    fn a_device_read_on_demand_has_no_dynamic_tags() {
        let mut d = device(ScanMode::Demand);
        assert!(d.validate().is_ok());
        d.dynamic_tags = Some(DynamicTagsCfg { enabled: true, ..Default::default() });
        assert!(d.validate().unwrap_err().contains("dynamic_tags"));
        d.scan_mode = ScanMode::Client;
        assert!(d.validate().is_ok());
    }

    #[test]
    fn an_alarm_on_a_tag_that_can_wait_is_a_warning() {
        let alarm = |tag: &str| AlarmSpec::new("a", tag, AlarmKind::Digital);
        let warn = |mode, tag: &str| {
            warnings(
                &[Channel { name: "C".into(), enabled: true, description: None, devices: vec![device(mode)] }],
                &[alarm(tag)],
            )
        };
        assert!(warn(ScanMode::Periodic, "C/D/Free").is_empty());
        assert!(warn(ScanMode::Demand, "C/D/Own")[0].contains("scan_mode demand"));
        assert!(warn(ScanMode::Client, "C/D/Free")[0].contains("scan_mode client"));
        assert!(warn(ScanMode::Client, "C/D/Own").is_empty(), "it keeps its own rate");
        assert!(warn(ScanMode::Demand, "C/Other/Free").is_empty());
    }
}
