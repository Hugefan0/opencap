//! `dnp3_server:` of `node.yaml`: the tag store as a DNP3 outstation (north side, read-only, ROADMAP "DNP3 outstation").
//! A configurable point map: each entry puts one tag at a point index of one of the four point types the outstation
//! serves. Served by `engine/north/dnp3`; every control and every write is refused (IEEE 1815 IIN2.0 or control status
//! NOT_SUPPORTED) and never reaches the tag store or a driver.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The point types served (a separate index space each).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dnp3PointType {
    /// g1 (static) and g2 (events).
    BinaryInput,
    /// g30 and g32.
    AnalogInput,
    /// g20 and g22.
    Counter,
    /// g21: the tag holds the frozen value; opentag never freezes a counter (FREEZE is refused). Static only.
    FrozenCounter,
}

impl Dnp3PointType {
    /// The class a point of this type is in unless the entry says otherwise: binary inputs class 1, analog inputs class
    /// 2, counters class 3, frozen counters none (class 0, read in an integrity poll only).
    pub fn default_class(self) -> u8 {
        match self {
            Dnp3PointType::BinaryInput => 1,
            Dnp3PointType::AnalogInput => 2,
            Dnp3PointType::Counter => 3,
            Dnp3PointType::FrozenCounter => 0,
        }
    }

    /// The static variations a point of this type can be read in.
    pub fn static_variations(self) -> &'static [u8] {
        match self {
            Dnp3PointType::BinaryInput => &[1, 2],
            Dnp3PointType::AnalogInput => &[1, 2, 3, 4, 5, 6],
            Dnp3PointType::Counter => &[1, 2, 5, 6],
            Dnp3PointType::FrozenCounter => &[1, 2, 5, 6, 9, 10],
        }
    }

    /// The event variations (none for a frozen counter).
    pub fn event_variations(self) -> &'static [u8] {
        match self {
            Dnp3PointType::BinaryInput => &[1, 2],
            Dnp3PointType::AnalogInput => &[1, 2, 3, 4, 5, 6, 7, 8],
            Dnp3PointType::Counter => &[1, 2, 5, 6],
            Dnp3PointType::FrozenCounter => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dnp3MapEntry {
    /// `<channel>.<device>.<tag>`, as in the OPC UA address space.
    pub tag: String,
    #[serde(rename = "type")]
    pub kind: Dnp3PointType,
    /// The point index, 0 to 65535, within the point type.
    pub index: i64,
    /// Event class 1, 2 or 3, or 0 for none (the point is read in an integrity poll only). Default by type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<i64>,
    /// The static variation (g1v1/v2, g20v1/v2/v5/v6, g21v1/v2/v5/v6/v9/v10, g30v1 to v6). Default by type and tag type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variation: Option<i64>,
    /// The event variation (g2v1/v2, g22v1/v2/v5/v6, g32v1 to v8). Default: with a time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_variation: Option<i64>,
    /// Analog inputs and counters: an event is generated only when the value moves by more than this (in the reported
    /// units, after `scale`). 0: every change.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deadband: f64,
    /// Analog inputs: the tag value is multiplied by this before it is reported (21.37 with `scale: 100` reports 2137).
    #[serde(default = "d_scale", skip_serializing_if = "is_one")]
    pub scale: f64,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}
fn is_one(v: &f64) -> bool {
    *v == 1.0
}
fn d_scale() -> f64 {
    1.0
}

impl Dnp3MapEntry {
    pub fn class_or_default(&self) -> u8 {
        self.class.map_or_else(|| self.kind.default_class(), |c| c as u8)
    }
}

/// What the masters reach the outstation over (D-773).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dnp3ServerTransport {
    #[default]
    Tcp,
    /// Each address a master sends from counts as a connection.
    Udp,
}

impl Dnp3ServerTransport {
    fn is_tcp(&self) -> bool {
        *self == Dnp3ServerTransport::Tcp
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dnp3ServerCfg {
    #[serde(default)]
    pub enabled: bool,
    /// `tcp` or `udp`.
    #[serde(default, skip_serializing_if = "Dnp3ServerTransport::is_tcp")]
    pub transport: Dnp3ServerTransport,
    #[serde(default = "d_bind")]
    pub bind: String,
    /// 20000 is the standard DNP3 port.
    #[serde(default = "d_port")]
    pub port: i64,
    /// The data link address of this outstation (what a master sets as its destination).
    #[serde(default = "d_outstation")]
    pub outstation_address: i64,
    /// Data link addresses a master may use as its source; frames from any other are dropped. Empty: any.
    #[serde(default = "d_masters")]
    pub master_addresses: Vec<i64>,
    /// Connections served at once; each has its own event buffers (a master of its own).
    #[serde(default = "d_max_conn")]
    pub max_connections: i64,
    /// A connection that sends nothing for this long is closed; 0 never.
    #[serde(default = "d_idle")]
    pub idle_timeout_s: i64,
    /// How long the outstation waits for the CONFIRM of a response before it drops the events of that response back
    /// into the buffer and abandons the rest of a multi-fragment response.
    #[serde(default = "d_confirm")]
    pub confirm_timeout_s: i64,
    /// Send events to a master that asks for them (ENABLE_UNSOLICITED), without waiting for a poll. Off by default: the
    /// outstation then answers ENABLE_UNSOLICITED with IIN2.0 and the master polls. A master has to enable it per class,
    /// so turning this on changes nothing for one that does not ask.
    #[serde(default)]
    pub unsolicited: bool,
    /// Largest application fragment sent (header included); a longer response is sent in several, each confirmed.
    #[serde(default = "d_fragment")]
    pub max_fragment_size: i64,
    /// Events kept per class and per connection; beyond it the oldest of the class is dropped and IIN2.3 says so.
    #[serde(default = "d_events")]
    pub event_buffer_size: i64,
    /// DNP3 (without Secure Authentication, which this outstation does not have) offers no authentication or
    /// encryption: a bind to anything but loopback needs this switch, and should be restricted by `allowed_clients` and
    /// a firewall.
    #[serde(default)]
    pub allow_remote: bool,
    /// Client addresses (exact IPs) that may connect; empty: any.
    #[serde(default)]
    pub allowed_clients: Vec<String>,
    #[serde(default)]
    pub map: Vec<Dnp3MapEntry>,
}

fn d_bind() -> String {
    "127.0.0.1".into()
}
fn d_port() -> i64 {
    20000
}
fn d_outstation() -> i64 {
    10
}
fn d_masters() -> Vec<i64> {
    vec![1]
}
fn d_max_conn() -> i64 {
    4
}
fn d_idle() -> i64 {
    600
}
fn d_confirm() -> i64 {
    10
}
fn d_fragment() -> i64 {
    2048
}
fn d_events() -> i64 {
    1000
}

impl Default for Dnp3ServerCfg {
    fn default() -> Self {
        Dnp3ServerCfg {
            enabled: false,
            transport: Dnp3ServerTransport::Tcp,
            bind: d_bind(),
            port: d_port(),
            outstation_address: d_outstation(),
            master_addresses: d_masters(),
            max_connections: d_max_conn(),
            idle_timeout_s: d_idle(),
            confirm_timeout_s: d_confirm(),
            unsolicited: false,
            max_fragment_size: d_fragment(),
            event_buffer_size: d_events(),
            allow_remote: false,
            allowed_clients: Vec::new(),
            map: Vec::new(),
        }
    }
}

/// The highest data link address of a station; 0xFFF0 to 0xFFFF are reserved and broadcast.
const MAX_ADDRESS: i64 = 0xFFEF;

impl Dnp3ServerCfg {
    pub fn is_default(&self) -> bool {
        *self == Dnp3ServerCfg::default()
    }

    pub fn is_loopback(&self) -> bool {
        self.bind.parse::<std::net::IpAddr>().map(|a| a.is_loopback()).unwrap_or(false)
    }

    /// The checks of a loaded node file. A disabled server is checked too: a mistake shows when it is written, not when
    /// somebody turns it on.
    pub fn validate(&self) -> Result<(), String> {
        let e = |m: String| Err(format!("dnp3_server: {m}"));
        if self.bind.parse::<std::net::IpAddr>().is_err() {
            return e(format!("bind must be an IP address (got {:?})", self.bind));
        }
        if !(1..=65535).contains(&self.port) {
            return e(format!("port must be between 1 and 65535 (got {})", self.port));
        }
        if !(0..=MAX_ADDRESS).contains(&self.outstation_address) {
            return e(format!(
                "outstation_address must be between 0 and {MAX_ADDRESS} (got {})",
                self.outstation_address
            ));
        }
        if let Some(a) = self.master_addresses.iter().find(|a| !(0..=MAX_ADDRESS).contains(*a)) {
            return e(format!("master_addresses must be between 0 and {MAX_ADDRESS} (got {a})"));
        }
        if !(1..=64).contains(&self.max_connections) {
            return e(format!("max_connections must be between 1 and 64 (got {})", self.max_connections));
        }
        if !(0..=86400).contains(&self.idle_timeout_s) {
            return e(format!("idle_timeout_s must be between 0 and 86400 (got {})", self.idle_timeout_s));
        }
        if self.transport == Dnp3ServerTransport::Udp && self.idle_timeout_s == 0 {
            return e(
                "idle_timeout_s must be at least 1 with transport udp: a master that is gone does not say so".into()
            );
        }
        if !(1..=300).contains(&self.confirm_timeout_s) {
            return e(format!("confirm_timeout_s must be between 1 and 300 (got {})", self.confirm_timeout_s));
        }
        if !(249..=4096).contains(&self.max_fragment_size) {
            return e(format!("max_fragment_size must be between 249 and 4096 (got {})", self.max_fragment_size));
        }
        if !(1..=10000).contains(&self.event_buffer_size) {
            return e(format!("event_buffer_size must be between 1 and 10000 (got {})", self.event_buffer_size));
        }
        if let Some(c) = self.allowed_clients.iter().find(|c| c.parse::<std::net::IpAddr>().is_err()) {
            return e(format!("allowed_clients must be IP addresses (got {c:?})"));
        }
        if self.enabled && !self.is_loopback() && !self.allow_remote {
            return e(format!(
                "bind {} is not a loopback address: DNP3 has no authentication or encryption here, set allow_remote: true to serve it on the network (and list allowed_clients)",
                self.bind
            ));
        }
        let mut used: BTreeMap<(Dnp3PointType, i64), usize> = BTreeMap::new();
        for (i, m) in self.map.iter().enumerate() {
            let at = format!("map.{i}");
            if m.tag.split('.').count() < 3 || m.tag.split('.').any(str::is_empty) {
                return e(format!("{at}.tag must be <channel>.<device>.<tag> (got {:?})", m.tag));
            }
            if !(0..=65535).contains(&m.index) {
                return e(format!("{at}.index must be between 0 and 65535 (got {})", m.index));
            }
            if let Some(c) = m.class {
                if !(0..=3).contains(&c) {
                    return e(format!("{at}.class must be 0 (no events), 1, 2 or 3 (got {c})"));
                }
            }
            if let Some(v) = m.variation {
                if !m.kind.static_variations().iter().any(|x| i64::from(*x) == v) {
                    return e(format!(
                        "{at}.variation {v} is not one of {:?} for {:?}",
                        m.kind.static_variations(),
                        m.kind
                    ));
                }
            }
            if let Some(v) = m.event_variation {
                if !m.kind.event_variations().iter().any(|x| i64::from(*x) == v) {
                    return e(format!(
                        "{at}.event_variation {v} is not one of {:?} for {:?}",
                        m.kind.event_variations(),
                        m.kind
                    ));
                }
            }
            if m.kind == Dnp3PointType::FrozenCounter && m.class_or_default() != 0 {
                return e(format!("{at}: a frozen_counter has no events, class must be 0"));
            }
            if !m.deadband.is_finite() || m.deadband < 0.0 {
                return e(format!("{at}.deadband must be a number of at least 0 (got {})", m.deadband));
            }
            if m.deadband != 0.0 && !matches!(m.kind, Dnp3PointType::AnalogInput | Dnp3PointType::Counter) {
                return e(format!("{at}.deadband is for analog_input and counter points"));
            }
            if !m.scale.is_finite() || m.scale == 0.0 {
                return e(format!("{at}.scale must be a number other than 0 (got {})", m.scale));
            }
            if m.scale != 1.0 && m.kind != Dnp3PointType::AnalogInput {
                return e(format!("{at}.scale is for analog_input points"));
            }
            if let Some(j) = used.insert((m.kind, m.index), i) {
                return e(format!("{at} ({:?} {}) duplicates map.{j}", m.kind, m.index));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: &str, index: i64) -> serde_json::Value {
        serde_json::json!({"tag": "SITE.PLC.Level", "type": kind, "index": index})
    }

    fn cfg(map: Vec<serde_json::Value>) -> Dnp3ServerCfg {
        serde_json::from_value(serde_json::json!({"enabled": true, "map": map})).unwrap()
    }

    #[test]
    fn defaults_are_off_and_valid() {
        let c = Dnp3ServerCfg::default();
        assert!(!c.enabled && c.is_default() && c.validate().is_ok());
        assert_eq!((c.port, c.outstation_address, c.master_addresses.clone()), (20000, 10, vec![1]));
        assert_eq!(c.bind, "127.0.0.1");
    }

    #[test]
    fn udp_is_asked_for_and_needs_an_idle_timeout() {
        let read = |v: serde_json::Value| serde_json::from_value::<Dnp3ServerCfg>(v);
        let c = read(serde_json::json!({"transport": "udp"})).unwrap();
        assert_eq!((c.transport, c.validate()), (Dnp3ServerTransport::Udp, Ok(())));
        let c = read(serde_json::json!({"transport": "udp", "idle_timeout_s": 0})).unwrap();
        assert!(c.validate().unwrap_err().contains("idle_timeout_s"));
        assert!(read(serde_json::json!({"transport": "serial"})).is_err());
        // the default is not written, so a file of today stays as it is
        assert!(serde_json::to_value(Dnp3ServerCfg::default()).unwrap().get("transport").is_none());
    }

    #[test]
    fn a_good_map_loads_and_classes_default_by_type() {
        let c = cfg(vec![
            entry("binary_input", 0),
            entry("analog_input", 0),
            entry("counter", 0),
            entry("frozen_counter", 0),
            serde_json::json!({"tag": "S.P.T", "type": "analog_input", "index": 1, "class": 3, "variation": 5,
                               "event_variation": 7, "deadband": 0.5, "scale": 100}),
        ]);
        assert!(c.validate().is_ok());
        let classes: Vec<u8> = c.map.iter().map(Dnp3MapEntry::class_or_default).collect();
        assert_eq!(classes, vec![1, 2, 3, 0, 3]);
    }

    #[test]
    fn an_index_is_used_once_per_type() {
        assert!(cfg(vec![entry("analog_input", 3), entry("analog_input", 3)])
            .validate()
            .unwrap_err()
            .contains("duplicates map.0"));
        assert!(cfg(vec![entry("analog_input", 3), entry("counter", 3), entry("binary_input", 3)]).validate().is_ok());
    }

    #[test]
    fn variations_and_classes_must_fit_the_type() {
        let with = |kind: &str, key: &str, v: i64| {
            let mut e = entry(kind, 0);
            e[key] = v.into();
            cfg(vec![e]).validate()
        };
        assert!(with("binary_input", "variation", 3).unwrap_err().contains("variation 3"));
        assert!(with("counter", "variation", 3).is_err());
        assert!(with("counter", "variation", 5).is_ok());
        assert!(with("analog_input", "event_variation", 8).is_ok());
        assert!(with("analog_input", "event_variation", 9).is_err());
        assert!(with("frozen_counter", "event_variation", 1).is_err());
        assert!(with("frozen_counter", "class", 1).unwrap_err().contains("no events"));
        assert!(with("analog_input", "class", 4).is_err());
        assert!(with("analog_input", "class", 0).is_ok());
        assert!(with("analog_input", "index", 65536).is_err());
        assert!(with("analog_input", "index", -1).is_err());
    }

    #[test]
    fn deadband_and_scale_belong_to_analogs_and_counters() {
        let with = |kind: &str, key: &str, v: f64| {
            let mut e = entry(kind, 0);
            e[key] = v.into();
            cfg(vec![e]).validate()
        };
        assert!(with("binary_input", "deadband", 1.0).is_err());
        assert!(with("counter", "deadband", 1.0).is_ok());
        assert!(with("analog_input", "deadband", -1.0).is_err());
        assert!(with("counter", "scale", 10.0).is_err());
        assert!(with("analog_input", "scale", 0.0).is_err());
        assert!(with("analog_input", "scale", 10.0).is_ok());
    }

    #[test]
    fn the_tag_path_has_three_parts() {
        let mut c = cfg(vec![entry("analog_input", 0)]);
        c.map[0].tag = "PLC.Level".into();
        assert!(c.validate().unwrap_err().contains("<channel>.<device>.<tag>"));
    }

    #[test]
    fn the_network_needs_an_explicit_switch() {
        let mut c = cfg(vec![]);
        c.bind = "0.0.0.0".into();
        assert!(c.validate().unwrap_err().contains("allow_remote"));
        c.allow_remote = true;
        assert!(c.validate().is_ok());
        c.enabled = false;
        c.allow_remote = false;
        assert!(c.validate().is_ok(), "only an enabled server needs the switch");
    }

    #[test]
    fn ranges_and_addresses_are_checked() {
        for (field, value) in [
            ("port", 0),
            ("port", 70000),
            ("outstation_address", 65520),
            ("outstation_address", -1),
            ("max_connections", 0),
            ("max_connections", 65),
            ("idle_timeout_s", -1),
            ("confirm_timeout_s", 0),
            ("max_fragment_size", 248),
            ("max_fragment_size", 4097),
            ("event_buffer_size", 0),
            ("event_buffer_size", 10001),
        ] {
            let c: Dnp3ServerCfg = serde_json::from_value(serde_json::json!({ field: value })).unwrap();
            assert!(c.validate().is_err(), "{field}={value}");
        }
        let c: Dnp3ServerCfg = serde_json::from_value(serde_json::json!({"master_addresses": [65520]})).unwrap();
        assert!(c.validate().is_err());
        let c: Dnp3ServerCfg = serde_json::from_value(serde_json::json!({"allowed_clients": ["10.0.0.0/24"]})).unwrap();
        assert!(c.validate().is_err(), "exact addresses only");
        assert!(serde_json::from_value::<Dnp3ServerCfg>(serde_json::json!({"nope": 1})).is_err());
    }
}
