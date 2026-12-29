//! How big an outbox must be (SAF-12, D-406): `opentag check` multiplies the message rate by the message size by the
//! outage it should ride out, and says when the product is more than the outbox may hold or the disk has.
//!
//! The numbers are an estimate and say so: the message size is a fixed overhead plus a share per tag (the JSON or
//! protobuf of one tag), and a publish mode that sends on change is sized for the worst case, every scan a change.
//! A real figure comes from the running node (`north_backlog_bytes`, `outage_covered_s` of the outbox status).
//! The logger is not estimated here: how many tags a group selects is only known when the node runs.

use super::models::{PollerConfig, PublishMode};
use super::outbox_layout::agent_files;
use super::Channel;

/// MQTT: topic, envelope and timestamps of one SubDevice JSON message, bytes.
pub const MQTT_BASE_BYTES: f64 = 200.0;
/// MQTT: one tag's entry in the message.
pub const MQTT_TAG_BYTES: f64 = 70.0;
/// Sparkplug: topic and the payload's own fields of one DDATA message.
pub const SPARKPLUG_BASE_BYTES: f64 = 60.0;
/// Sparkplug: one metric of a DDATA message.
pub const SPARKPLUG_TAG_BYTES: f64 = 30.0;

/// One durable agent's expected load and what it has to hold it.
#[derive(Debug, Clone, PartialEq)]
pub struct Estimate {
    pub agent: String,
    pub file: String,
    pub messages_per_s: f64,
    pub bytes_per_message: f64,
    pub bytes_per_s: f64,
    /// The outage the outbox is sized for, seconds.
    pub outage_s: f64,
    /// What that outage queues, bytes.
    pub needed_bytes: f64,
    /// What the outbox may hold (its size cap).
    pub capacity_bytes: f64,
    /// How long an outage the capacity covers, seconds (`None`: nothing is sent).
    pub covered_s: Option<f64>,
    /// An upper bound: some of the traffic is on change.
    pub upper_bound: bool,
}

impl Estimate {
    fn new(
        agent: &str,
        file: String,
        msgs: f64,
        bytes_per_message: f64,
        outage_hours: f64,
        capacity: i64,
        upper: bool,
    ) -> Self {
        let bytes_per_s = msgs * bytes_per_message;
        let outage_s = outage_hours * 3600.0;
        Self {
            agent: agent.into(),
            file,
            messages_per_s: msgs,
            bytes_per_message,
            bytes_per_s,
            outage_s,
            needed_bytes: bytes_per_s * outage_s,
            capacity_bytes: capacity.max(0) as f64,
            covered_s: (bytes_per_s > 0.0).then(|| capacity.max(0) as f64 / bytes_per_s),
            upper_bound: upper,
        }
    }

    /// The warnings for this estimate; `disk_free` is what the volume of the outbox has free above the reserve
    /// (`None`: not known).
    pub fn warnings(&self, disk_free: Option<u64>) -> Vec<String> {
        let mut w = Vec::new();
        let hours = self.outage_s / 3600.0;
        if self.needed_bytes > self.capacity_bytes {
            w.push(format!(
                "the {} outbox holds {} of {}{} queued for a {} h outage: it covers about {} h; raise its size cap or \
                 shorten check.outage_hours",
                self.agent,
                human(self.capacity_bytes),
                if self.upper_bound { "up to " } else { "" },
                human(self.needed_bytes),
                trim(hours),
                trim(self.covered_s.unwrap_or(0.0) / 3600.0),
            ));
        }
        if let Some(free) = disk_free {
            let free = free as f64;
            if self.needed_bytes > free {
                w.push(format!(
                    "the {} outbox would need {}{} for a {} h outage but the disk of {} has {} free above the \
                     reserve: use a bigger disk or a shorter outage",
                    self.agent,
                    if self.upper_bound { "up to " } else { "" },
                    human(self.needed_bytes),
                    trim(hours),
                    self.file,
                    human(free),
                ));
            }
        }
        w
    }

    pub fn to_json(&self, disk_free: Option<u64>) -> serde_json::Value {
        let r = |v: f64| (v * 1000.0).round() / 1000.0;
        serde_json::json!({
            "agent": self.agent, "file": self.file,
            "messages_per_s": r(self.messages_per_s), "bytes_per_message": r(self.bytes_per_message),
            "bytes_per_s": r(self.bytes_per_s), "outage_s": self.outage_s,
            "needed_bytes": self.needed_bytes.round(), "capacity_bytes": self.capacity_bytes,
            "covered_s": self.covered_s.map(|s| s.round()), "upper_bound": self.upper_bound,
            "disk_free_bytes": disk_free, "warnings": self.warnings(disk_free),
        })
    }
}

fn trim(v: f64) -> String {
    if (v - v.round()).abs() < 0.05 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

/// Bytes as a person reads them (`1.5 GiB`).
pub fn human(b: f64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let (mut v, mut i) = (b, 0);
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{v:.0} {}", U[i])
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// The load of the MQTT agent and the Sparkplug node, from the channels that run.
pub fn estimate(cfg: &PollerConfig, channels: &[Channel]) -> Vec<Estimate> {
    let hours = cfg.check.outage_hours;
    let files = agent_files(cfg);
    let file =
        |agent: &str| files.iter().find(|(a, _)| a == agent).map(|(_, p)| p.display().to_string()).unwrap_or_default();
    let (mut mqtt_rate, mut mqtt_bytes, mut mqtt_upper) = (0.0f64, 0.0f64, false);
    let (mut sp_rate, mut sp_bytes) = (0.0f64, 0.0f64);
    for ch in channels.iter().filter(|c| c.enabled) {
        for d in ch.devices.iter().filter(|d| d.enabled) {
            let tags = d.tags.iter().filter(|t| t.enabled).count() as f64;
            if tags == 0.0 {
                continue;
            }
            let scan = d.scan_ms.max(1) as f64;
            let rate = match d.publish.mode {
                PublishMode::Interval => 1000.0 / d.publish.interval_ms.max(1) as f64,
                PublishMode::OnChange => {
                    mqtt_upper |= d.publish.enabled;
                    1000.0 / scan
                }
            };
            if d.publish.enabled {
                mqtt_rate += rate;
                mqtt_bytes += rate * (MQTT_BASE_BYTES + MQTT_TAG_BYTES * tags);
            }
            // report by exception: every scan may change every tag (the upper bound)
            let srate = 1000.0 / scan;
            sp_rate += srate;
            sp_bytes += srate * (SPARKPLUG_BASE_BYTES + SPARKPLUG_TAG_BYTES * tags);
        }
    }
    let mut out = vec![Estimate::new(
        "mqtt",
        file("mqtt"),
        mqtt_rate,
        if mqtt_rate > 0.0 { mqtt_bytes / mqtt_rate } else { 0.0 },
        hours,
        cfg.saf.max_bytes,
        mqtt_upper,
    )];
    if cfg.sparkplug.enabled {
        out.push(Estimate::new(
            "sparkplug",
            file("sparkplug"),
            sp_rate,
            if sp_rate > 0.0 { sp_bytes / sp_rate } else { 0.0 },
            hours,
            cfg.sparkplug.outbox_max_bytes,
            true,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Device, Tag};

    fn cfg(yaml: &str) -> PollerConfig {
        serde_yaml_ng::from_str(yaml).expect("config")
    }

    fn channel(devices: usize, tags: usize, scan_ms: i64, publish: &str) -> Channel {
        let mut ch: Channel = serde_json::from_value(serde_json::json!({"name": "A", "devices": []})).unwrap();
        for i in 0..devices {
            let ts: Vec<Tag> = (0..tags)
                .map(|n| {
                    serde_json::from_value(
                        serde_json::json!({"name": format!("T{n}"), "address": "1", "dtype": "int16"}),
                    )
                    .unwrap()
                })
                .collect();
            let mut d = Device::new(&format!("A/D{i}"), "A", &format!("D{i}"), "simulator", "h", 1, ts);
            d.scan_ms = scan_ms;
            d.publish = serde_json::from_str(publish).unwrap();
            ch.devices.push(d);
        }
        ch
    }

    #[test]
    fn rate_times_size_times_outage() {
        let c = cfg("check: {outage_hours: 1}");
        // 2 devices, 10 tags, a message each second: 2 msg/s of 200 + 70*10 = 900 bytes
        let e = &estimate(&c, &[channel(2, 10, 1000, r#"{"interval_ms":1000}"#)])[0];
        assert_eq!((e.messages_per_s, e.bytes_per_message, e.bytes_per_s), (2.0, 900.0, 1800.0));
        assert_eq!(e.needed_bytes, 1800.0 * 3600.0);
        assert!(!e.upper_bound);
        assert_eq!(e.capacity_bytes, 2147483648.0);
        assert!(e.warnings(Some(u64::MAX)).is_empty(), "{:?}", e.warnings(None));
    }

    #[test]
    fn a_capacity_that_is_too_small_and_a_disk_that_is_too_small_each_warn() {
        let c = cfg("check: {outage_hours: 24}\nsaf: {max_bytes: 1000000000}");
        let e = &estimate(&c, &[channel(10, 50, 100, r#"{"mode":"on_change"}"#)])[0];
        assert!(e.upper_bound);
        let w = e.warnings(Some(5 << 30));
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].starts_with("the mqtt outbox holds 953.7 MiB of up to "), "{w:?}");
        assert!(w[0].contains("for a 24 h outage: it covers about "), "{w:?}");
        assert!(w[1].contains("has 5.0 GiB free above the reserve"), "{w:?}");
        assert_eq!(e.warnings(None).len(), 1);
    }

    #[test]
    fn sparkplug_is_sized_only_when_it_runs_and_no_traffic_is_no_estimate() {
        let c = cfg("sparkplug: {enabled: true}");
        let all = estimate(&c, &[channel(1, 4, 500, "{}")]);
        assert_eq!(all.iter().map(|e| e.agent.as_str()).collect::<Vec<_>>(), ["mqtt", "sparkplug"]);
        assert_eq!(all[1].messages_per_s, 2.0);
        assert_eq!(all[1].bytes_per_message, 180.0);
        let none = &estimate(&cfg(""), &[])[0];
        assert_eq!((none.messages_per_s, none.covered_s), (0.0, None));
        assert!(none.warnings(Some(0)).is_empty());
        assert_eq!(estimate(&cfg(""), &[]).len(), 1);
    }

    #[test]
    fn sizes_are_written_for_people() {
        assert_eq!(human(512.0), "512 B");
        assert_eq!(human(1536.0), "1.5 KiB");
        assert_eq!(human(3.0 * 1024.0 * 1024.0 * 1024.0), "3.0 GiB");
    }
}
