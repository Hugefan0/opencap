//! `iec104_server:` of `node.yaml`: the tag store as an IEC 60870-5-104 controlled station (north side, read-only,
//! ROADMAP "DNP3 outstation and IEC 60870-5-104 server"). A configurable point map: each entry puts one tag at a common
//! address and an information object address with an ASDU type. Served by `engine/north/iec104`; every command a
//! master sends is answered with a negative confirmation.

use std::collections::BTreeMap;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// What a mapped tag is sent as. The name is the ASDU type without a time tag; the time-tagged name of the same
/// measurand (`M_ME_TF_1` for `M_ME_NC_1`, `M_SP_TB_1` for `M_SP_NA_1`, ...) is accepted and means the same thing:
/// answers to an interrogation carry no time tag, a spontaneous change carries CP56Time2a (unless `time_tags` is off).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Iec104Type {
    /// Single point: a bool.
    #[serde(rename = "M_SP_NA_1", alias = "M_SP_TB_1")]
    SinglePoint,
    /// Double point: a bool (on or off) or a state 0 to 3.
    #[serde(rename = "M_DP_NA_1", alias = "M_DP_TB_1")]
    DoublePoint,
    /// Step position, -64 to 63.
    #[serde(rename = "M_ST_NA_1", alias = "M_ST_TB_1")]
    StepPosition,
    /// Bitstring of 32 bits.
    #[serde(rename = "M_BO_NA_1", alias = "M_BO_TB_1")]
    Bitstring,
    /// Normalised value, -1.0 to 0.99997 (the tag holds the fraction).
    #[serde(rename = "M_ME_NA_1", alias = "M_ME_TD_1")]
    Normalized,
    /// Scaled value, a 16-bit integer.
    #[serde(rename = "M_ME_NB_1", alias = "M_ME_TE_1")]
    Scaled,
    /// Short floating point.
    #[serde(rename = "M_ME_NC_1", alias = "M_ME_TF_1")]
    Float,
    /// Integrated totals: a 32-bit counter, served on a counter interrogation only.
    #[serde(rename = "M_IT_NA_1", alias = "M_IT_TB_1")]
    Counter,
}

impl Iec104Type {
    pub fn is_measurand(self) -> bool {
        matches!(self, Iec104Type::Normalized | Iec104Type::Scaled | Iec104Type::Float)
    }

    pub fn is_counter(self) -> bool {
        self == Iec104Type::Counter
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Iec104MapEntry {
    /// `<channel>.<device>.<tag>`, as in the OPC UA address space.
    pub tag: String,
    /// Common address (the station), 1 to 65534; default: the server's `common_address`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca: Option<i64>,
    /// Information object address, 1 to 16777215.
    pub ioa: i64,
    #[serde(rename = "type")]
    pub kind: Iec104Type,
    /// The interrogation group the point answers (1 to 16, `C_IC_NA_1` with QOI 21 to 36) besides the station
    /// interrogation (QOI 20); for a counter the counter group 1 to 4 of a counter interrogation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<i64>,
    /// A measurand is sent spontaneously only when it moved by more than this since the value last sent (engineering
    /// units of the tag; for a normalised value the fraction). 0: every change.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deadband: f64,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Iec104ServerCfg {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "d_bind")]
    pub bind: String,
    /// 2404 is the registered port of IEC 60870-5-104.
    #[serde(default = "d_port")]
    pub port: i64,
    /// IEC 104 has no authentication: a bind to anything but loopback needs this switch, and should be restricted by
    /// `allowed_clients` and a firewall.
    #[serde(default)]
    pub allow_remote: bool,
    /// Client addresses (exact IPs) that may connect; empty: any.
    #[serde(default)]
    pub allowed_clients: Vec<String>,
    /// More connections than this are closed at once.
    #[serde(default = "d_max_conn")]
    pub max_connections: i64,
    /// The common address of a map entry that names none.
    #[serde(default = "d_ca")]
    pub common_address: i64,
    /// Most I frames sent and not yet acknowledged.
    #[serde(default = "d_k")]
    pub k: i64,
    /// Received I frames after which an S frame is sent (not above `k`).
    #[serde(default = "d_w")]
    pub w: i64,
    /// An I frame or TESTFR must be acknowledged within this many seconds, or the connection is closed.
    #[serde(default = "d_t1")]
    pub t1_s: f64,
    /// Received I frames are acknowledged after this many seconds (shorter than `t1_s`).
    #[serde(default = "d_t2")]
    pub t2_s: f64,
    /// Idle time before a TESTFR is sent.
    #[serde(default = "d_t3")]
    pub t3_s: f64,
    /// The zone of the CP56Time2a time tags the server sends (the standard does not say which zone a station uses).
    #[serde(default = "d_zone")]
    pub time_zone: String,
    /// Send a spontaneous change with a CP56Time2a time tag (the source time of the value).
    #[serde(default = "d_true")]
    pub time_tags: bool,
    /// Spontaneous changes held per connection while the master is slow (the k window is full); the oldest are
    /// dropped (and counted) beyond this.
    #[serde(default = "d_queue")]
    pub event_queue: i64,
    /// Send every measurand of the map cyclically (cause 1) every this many seconds; 0: off.
    #[serde(default)]
    pub periodic_s: i64,
    /// Send every point of the map slowly in the background (cause 2) once every this many seconds; 0: off.
    #[serde(default)]
    pub background_s: i64,
    #[serde(default)]
    pub map: Vec<Iec104MapEntry>,
}

fn d_bind() -> String {
    "127.0.0.1".into()
}
fn d_port() -> i64 {
    2404
}
fn d_max_conn() -> i64 {
    8
}
fn d_ca() -> i64 {
    1
}
fn d_k() -> i64 {
    12
}
fn d_w() -> i64 {
    8
}
fn d_t1() -> f64 {
    15.0
}
fn d_t2() -> f64 {
    10.0
}
fn d_t3() -> f64 {
    20.0
}
fn d_zone() -> String {
    "UTC".into()
}
fn d_true() -> bool {
    true
}
fn d_queue() -> i64 {
    10_000
}

impl Default for Iec104ServerCfg {
    fn default() -> Self {
        Iec104ServerCfg {
            enabled: false,
            bind: d_bind(),
            port: d_port(),
            allow_remote: false,
            allowed_clients: Vec::new(),
            max_connections: d_max_conn(),
            common_address: d_ca(),
            k: d_k(),
            w: d_w(),
            t1_s: d_t1(),
            t2_s: d_t2(),
            t3_s: d_t3(),
            time_zone: d_zone(),
            time_tags: true,
            event_queue: d_queue(),
            periodic_s: 0,
            background_s: 0,
            map: Vec::new(),
        }
    }
}

impl Iec104ServerCfg {
    pub fn is_default(&self) -> bool {
        *self == Iec104ServerCfg::default()
    }

    pub fn is_loopback(&self) -> bool {
        self.bind.parse::<std::net::IpAddr>().map(|a| a.is_loopback()).unwrap_or(false)
    }

    /// The checks of a loaded node file. A disabled server is checked too: a mistake shows when it is written, not when
    /// somebody turns it on.
    pub fn validate(&self) -> Result<(), String> {
        let e = |m: String| Err(format!("iec104_server: {m}"));
        if self.bind.parse::<std::net::IpAddr>().is_err() {
            return e(format!("bind must be an IP address (got {:?})", self.bind));
        }
        if !(1..=65535).contains(&self.port) {
            return e(format!("port must be between 1 and 65535 (got {})", self.port));
        }
        if !(1..=1000).contains(&self.max_connections) {
            return e(format!("max_connections must be between 1 and 1000 (got {})", self.max_connections));
        }
        if let Some(c) = self.allowed_clients.iter().find(|c| c.parse::<std::net::IpAddr>().is_err()) {
            return e(format!("allowed_clients must be IP addresses (got {c:?})"));
        }
        if !(1..=65534).contains(&self.common_address) {
            return e(format!("common_address must be between 1 and 65534 (got {})", self.common_address));
        }
        if !(1..=32767).contains(&self.k) {
            return e(format!("k must be between 1 and 32767 (got {})", self.k));
        }
        if !(1..=self.k).contains(&self.w) {
            return e(format!("w must be between 1 and k (got {} with k {})", self.w, self.k));
        }
        for (name, v, hi) in [("t1_s", self.t1_s, 255.0), ("t2_s", self.t2_s, 255.0), ("t3_s", self.t3_s, 172800.0)] {
            // fractions down to 0.05 s are for tests
            if !(0.05..=hi).contains(&v) {
                return e(format!("{name} must be between 0.05 and {hi} seconds (got {v})"));
            }
        }
        if self.t2_s >= self.t1_s {
            return e(format!("t2_s ({}) must be shorter than t1_s ({})", self.t2_s, self.t1_s));
        }
        if chrono_tz::Tz::from_str(&self.time_zone).is_err() {
            return e(format!(
                "time_zone must be an IANA zone name such as UTC or Europe/Berlin (got {:?})",
                self.time_zone
            ));
        }
        if !(1..=1_000_000).contains(&self.event_queue) {
            return e(format!("event_queue must be between 1 and 1000000 (got {})", self.event_queue));
        }
        for (name, v) in [("periodic_s", self.periodic_s), ("background_s", self.background_s)] {
            if !(0..=86400).contains(&v) {
                return e(format!("{name} must be between 0 and 86400 (got {v})"));
            }
        }
        if self.enabled && !self.is_loopback() && !self.allow_remote {
            return e(format!(
                "bind {} is not a loopback address: IEC 104 has no authentication, set allow_remote: true to serve it on the network (and list allowed_clients)",
                self.bind
            ));
        }
        let mut used: BTreeMap<(i64, i64), usize> = BTreeMap::new();
        for (i, m) in self.map.iter().enumerate() {
            let at = format!("map.{i}");
            if m.tag.split('.').count() < 3 || m.tag.split('.').any(str::is_empty) {
                return e(format!("{at}.tag must be <channel>.<device>.<tag> (got {:?})", m.tag));
            }
            let ca = m.ca.unwrap_or(self.common_address);
            if !(1..=65534).contains(&ca) {
                return e(format!("{at}.ca must be between 1 and 65534 (got {ca})"));
            }
            if !(1..=16_777_215).contains(&m.ioa) {
                return e(format!("{at}.ioa must be between 1 and 16777215 (got {})", m.ioa));
            }
            if let Some(g) = m.group {
                let hi = if m.kind.is_counter() { 4 } else { 16 };
                if !(1..=hi).contains(&g) {
                    return e(format!(
                        "{at}.group must be between 1 and {hi} for {} (got {g})",
                        if m.kind.is_counter() { "a counter" } else { "this type" }
                    ));
                }
            }
            if !m.deadband.is_finite() || m.deadband < 0.0 {
                return e(format!("{at}.deadband must be a number of 0 or more (got {})", m.deadband));
            }
            if m.deadband > 0.0 && !m.kind.is_measurand() {
                return e(format!("{at}.deadband applies to measurands (M_ME_*) only"));
            }
            if let Some(j) = used.insert((ca, m.ioa), i) {
                return e(format!("{at} (common address {ca}, object {}) is already used by map.{j}", m.ioa));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ioa: i64, kind: &str) -> serde_json::Value {
        serde_json::json!({"tag": "SITE.PLC.Level", "ioa": ioa, "type": kind})
    }

    fn cfg(map: Vec<serde_json::Value>) -> Iec104ServerCfg {
        serde_json::from_value(serde_json::json!({"enabled": true, "map": map})).unwrap()
    }

    #[test]
    fn defaults_are_off_and_valid() {
        let c = Iec104ServerCfg::default();
        assert!(!c.enabled && c.is_default() && c.validate().is_ok());
        assert_eq!((c.port, c.bind.as_str(), c.common_address, c.k, c.w), (2404, "127.0.0.1", 1, 12, 8));
        assert_eq!((c.t1_s, c.t2_s, c.t3_s, c.time_tags), (15.0, 10.0, 20.0, true));
    }

    #[test]
    fn a_good_map_loads_and_the_time_tagged_names_are_the_same_types() {
        let c = cfg(vec![
            entry(1, "M_ME_NC_1"),
            entry(2, "M_ME_TF_1"),
            entry(3, "M_SP_TB_1"),
            entry(4, "M_DP_NA_1"),
            entry(5, "M_IT_TB_1"),
            entry(6, "M_ME_NB_1"),
        ]);
        assert!(c.validate().is_ok());
        assert_eq!(c.map[0].kind, c.map[1].kind);
        assert_eq!(c.map[2].kind, Iec104Type::SinglePoint);
        // the canonical name is what is written back
        assert_eq!(serde_json::to_value(c.map[1].kind).unwrap(), "M_ME_NC_1");
        assert!(serde_json::from_value::<Iec104MapEntry>(entry(1, "M_ME_TA_1")).is_err(), "CP24 types are not 104");
        assert!(serde_json::from_value::<Iec104MapEntry>(entry(1, "C_SC_NA_1")).is_err(), "a command is no point type");
    }

    #[test]
    fn a_common_address_and_an_object_are_used_once() {
        assert!(cfg(vec![entry(1, "M_SP_NA_1"), entry(1, "M_SP_NA_1")]).validate().unwrap_err().contains("map.0"));
        let mut c = cfg(vec![entry(1, "M_SP_NA_1"), entry(1, "M_SP_NA_1")]);
        c.map[1].ca = Some(2);
        assert!(c.validate().is_ok(), "the same address under another common address");
    }

    #[test]
    fn addresses_groups_and_deadbands_are_checked() {
        assert!(cfg(vec![entry(0, "M_SP_NA_1")]).validate().unwrap_err().contains("ioa"));
        assert!(cfg(vec![entry(16_777_216, "M_SP_NA_1")]).validate().is_err());
        assert!(cfg(vec![entry(16_777_215, "M_SP_NA_1")]).validate().is_ok());
        let mut c = cfg(vec![entry(1, "M_ME_NC_1")]);
        c.map[0].ca = Some(65535);
        assert!(c.validate().unwrap_err().contains("ca"), "65535 is the global address");
        c.map[0].ca = Some(0);
        assert!(c.validate().is_err());
        c.map[0].ca = None;
        c.map[0].group = Some(17);
        assert!(c.validate().unwrap_err().contains("group"));
        c.map[0].group = Some(16);
        assert!(c.validate().is_ok());
        c.map[0].kind = Iec104Type::Counter;
        assert!(c.validate().unwrap_err().contains("counter"), "counter groups are 1 to 4");
        c.map[0].group = Some(4);
        assert!(c.validate().is_ok());
        c.map[0].kind = Iec104Type::Float;
        c.map[0].group = None;
        c.map[0].deadband = 0.5;
        assert!(c.validate().is_ok());
        c.map[0].deadband = -1.0;
        assert!(c.validate().is_err());
        c.map[0].deadband = f64::NAN;
        assert!(c.validate().is_err());
        c.map[0].kind = Iec104Type::SinglePoint;
        c.map[0].deadband = 1.0;
        assert!(c.validate().unwrap_err().contains("measurands"));
    }

    #[test]
    fn the_tag_path_has_three_parts() {
        let mut c = cfg(vec![entry(1, "M_SP_NA_1")]);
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
    fn timers_windows_and_ranges_are_checked() {
        let bad = |v: serde_json::Value| serde_json::from_value::<Iec104ServerCfg>(v).unwrap().validate().is_err();
        for (field, value) in
            [("port", 0), ("port", 70000), ("max_connections", 0), ("common_address", 0), ("common_address", 65535)]
        {
            assert!(bad(serde_json::json!({ field: value })), "{field}={value}");
        }
        assert!(bad(serde_json::json!({"k": 0})));
        assert!(bad(serde_json::json!({"k": 32768})));
        assert!(bad(serde_json::json!({"k": 4, "w": 5})), "w above k");
        assert!(bad(serde_json::json!({"w": 0})));
        assert!(bad(serde_json::json!({"t1_s": 0.01})));
        assert!(bad(serde_json::json!({"t1_s": 256})));
        assert!(bad(serde_json::json!({"t2_s": 15})), "t2 must be shorter than t1");
        assert!(bad(serde_json::json!({"t3_s": 200000})));
        assert!(bad(serde_json::json!({"time_zone": "Mars/Base"})));
        assert!(bad(serde_json::json!({"event_queue": 0})));
        assert!(bad(serde_json::json!({"periodic_s": -1})));
        assert!(bad(serde_json::json!({"background_s": 86401})));
        assert!(bad(serde_json::json!({"allowed_clients": ["10.0.0.0/24"]})), "exact addresses only");
        assert!(bad(serde_json::json!({"bind": "localhost"})));
        assert!(!bad(
            serde_json::json!({"k": 1, "w": 1, "t1_s": 0.1, "t2_s": 0.05, "t3_s": 0.2, "time_zone": "Europe/Berlin"})
        ));
        assert!(serde_json::from_value::<Iec104ServerCfg>(serde_json::json!({"nope": 1})).is_err());
    }
}
