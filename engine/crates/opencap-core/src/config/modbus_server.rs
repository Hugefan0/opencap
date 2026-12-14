//! `modbus_server:` of `node.yaml`: the tag store as a Modbus TCP slave (north side, read-only, ROADMAP "Modbus TCP
//! server"). A configurable register map: each entry puts one tag at an address of one of the four Modbus tables. Served
//! by `engine/north/modbus`; every write function code is answered with exception 01.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The four Modbus data tables. A read of function 03 sees `holding`, 04 sees `input`, 01 sees `coils`, 02 sees `discrete`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModbusTable {
    Holding,
    Input,
    Coils,
    Discrete,
}

impl ModbusTable {
    pub fn is_bits(self) -> bool {
        matches!(self, ModbusTable::Coils | ModbusTable::Discrete)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModbusType {
    Bool,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Int64,
    Uint64,
    Float32,
    Float64,
}

impl ModbusType {
    /// Registers a value of this type takes (a bit is one coil).
    pub fn registers(self) -> u32 {
        match self {
            ModbusType::Bool | ModbusType::Int16 | ModbusType::Uint16 => 1,
            ModbusType::Int32 | ModbusType::Uint32 | ModbusType::Float32 => 2,
            ModbusType::Int64 | ModbusType::Uint64 | ModbusType::Float64 => 4,
        }
    }
}

/// Order of the 16-bit words of a value that takes more than one register. The bytes inside a register are always
/// big-endian, as the Modbus specification says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WordOrder {
    /// The high word first (`ABCD`): what most clients assume.
    #[default]
    Big,
    /// The low word first (`CDAB`).
    Little,
}

/// What a read does when a tag in the range has no usable value (never read, bad quality, not a number, out of range for
/// its type).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnBadQuality {
    /// Exception 04 (server device failure): the client sees that the value is not good.
    #[default]
    Exception,
    /// Zeros: for a client that cannot handle an exception. The value is then indistinguishable from a real zero.
    Zero,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModbusMapEntry {
    /// `<channel>.<device>.<tag>`, as in the OPC UA address space.
    pub tag: String,
    pub table: ModbusTable,
    /// Zero-based protocol address of the first register (or the coil).
    pub address: i64,
    #[serde(rename = "type")]
    pub kind: ModbusType,
    #[serde(default, skip_serializing_if = "is_default_order")]
    pub word_order: WordOrder,
}

fn is_default_order(o: &WordOrder) -> bool {
    *o == WordOrder::Big
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModbusServerCfg {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "d_bind")]
    pub bind: String,
    /// 502 is the standard port; it needs a privileged bind, so the default is 5020.
    #[serde(default = "d_port")]
    pub port: i64,
    /// Unit ids answered (the MBAP unit identifier). Any other id gets exception 0B. Empty: every id.
    #[serde(default = "d_units")]
    pub unit_ids: Vec<i64>,
    #[serde(default = "d_max_conn")]
    pub max_connections: i64,
    /// A connection that sends nothing for this long is closed; 0 never.
    #[serde(default = "d_idle")]
    pub idle_timeout_s: i64,
    /// Modbus has no authentication: a bind to anything but loopback needs this switch, and should be restricted by
    /// `allowed_clients` and a firewall.
    #[serde(default)]
    pub allow_remote: bool,
    /// Client addresses (exact IPs) that may connect; empty: any.
    #[serde(default)]
    pub allowed_clients: Vec<String>,
    #[serde(default)]
    pub on_bad_quality: OnBadQuality,
    /// A read that spans addresses with no tag returns zeros there instead of exception 02 (a read that touches no tag
    /// at all is still exception 02).
    #[serde(default)]
    pub fill_gaps: bool,
    #[serde(default)]
    pub map: Vec<ModbusMapEntry>,
}

fn d_bind() -> String {
    "127.0.0.1".into()
}
fn d_port() -> i64 {
    5020
}
fn d_units() -> Vec<i64> {
    vec![1]
}
fn d_max_conn() -> i64 {
    16
}
fn d_idle() -> i64 {
    300
}

impl Default for ModbusServerCfg {
    fn default() -> Self {
        ModbusServerCfg {
            enabled: false,
            bind: d_bind(),
            port: d_port(),
            unit_ids: d_units(),
            max_connections: d_max_conn(),
            idle_timeout_s: d_idle(),
            allow_remote: false,
            allowed_clients: Vec::new(),
            on_bad_quality: OnBadQuality::default(),
            fill_gaps: false,
            map: Vec::new(),
        }
    }
}

impl ModbusServerCfg {
    pub fn is_default(&self) -> bool {
        *self == ModbusServerCfg::default()
    }

    pub fn is_loopback(&self) -> bool {
        self.bind.parse::<std::net::IpAddr>().map(|a| a.is_loopback()).unwrap_or(false)
    }

    /// The checks of a loaded node file. A disabled server is checked too: a mistake shows when it is written, not when
    /// somebody turns it on.
    pub fn validate(&self) -> Result<(), String> {
        let e = |m: String| Err(format!("modbus_server: {m}"));
        if self.bind.parse::<std::net::IpAddr>().is_err() {
            return e(format!("bind must be an IP address (got {:?})", self.bind));
        }
        if !(1..=65535).contains(&self.port) {
            return e(format!("port must be between 1 and 65535 (got {})", self.port));
        }
        if let Some(u) = self.unit_ids.iter().find(|u| !(0..=255).contains(*u)) {
            return e(format!("unit_ids must be between 0 and 255 (got {u})"));
        }
        if !(1..=1000).contains(&self.max_connections) {
            return e(format!("max_connections must be between 1 and 1000 (got {})", self.max_connections));
        }
        if !(0..=86400).contains(&self.idle_timeout_s) {
            return e(format!("idle_timeout_s must be between 0 and 86400 (got {})", self.idle_timeout_s));
        }
        if let Some(c) = self.allowed_clients.iter().find(|c| c.parse::<std::net::IpAddr>().is_err()) {
            return e(format!("allowed_clients must be IP addresses (got {c:?})"));
        }
        if self.enabled && !self.is_loopback() && !self.allow_remote {
            return e(format!(
                "bind {} is not a loopback address: Modbus has no authentication, set allow_remote: true to serve it on the network (and list allowed_clients)",
                self.bind
            ));
        }
        // address ranges per table: (first, last, entry index)
        let mut used: BTreeMap<ModbusTable, Vec<(u32, u32, usize)>> = BTreeMap::new();
        for (i, m) in self.map.iter().enumerate() {
            let at = format!("map.{i}");
            if m.tag.split('.').count() < 3 || m.tag.split('.').any(str::is_empty) {
                return e(format!("{at}.tag must be <channel>.<device>.<tag> (got {:?})", m.tag));
            }
            if !(0..=65535).contains(&m.address) {
                return e(format!("{at}.address must be between 0 and 65535 (got {})", m.address));
            }
            match (m.table.is_bits(), m.kind == ModbusType::Bool) {
                (true, false) => return e(format!("{at}: the {:?} table holds bits, use type bool", m.table)),
                (false, true) => return e(format!("{at}: type bool belongs in the coils or discrete table")),
                _ => {}
            }
            let first = m.address as u32;
            let last = first + m.kind.registers() - 1;
            if last > 65535 {
                return e(format!("{at}: {:?} at {} runs past address 65535", m.kind, m.address));
            }
            let list = used.entry(m.table).or_default();
            if let Some((a, b, j)) = list.iter().find(|(a, b, _)| first <= *b && *a <= last) {
                return e(format!("{at} (addresses {first}..{last}) overlaps map.{j} ({a}..{b}) in the same table"));
            }
            list.push((first, last, i));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(table: &str, address: i64, kind: &str) -> serde_json::Value {
        serde_json::json!({"tag": "SITE.PLC.Level", "table": table, "address": address, "type": kind})
    }

    fn cfg(map: Vec<serde_json::Value>) -> ModbusServerCfg {
        serde_json::from_value(serde_json::json!({"enabled": true, "map": map})).unwrap()
    }

    #[test]
    fn defaults_are_off_and_valid() {
        let c = ModbusServerCfg::default();
        assert!(!c.enabled && c.is_default() && c.validate().is_ok());
        assert_eq!((c.port, c.unit_ids.clone(), c.bind.as_str()), (5020, vec![1], "127.0.0.1"));
    }

    #[test]
    fn a_good_map_loads() {
        let c = cfg(vec![
            entry("holding", 0, "float32"),
            entry("holding", 2, "uint16"),
            entry("input", 0, "int64"),
            entry("coils", 0, "bool"),
        ]);
        assert!(c.validate().is_ok());
    }

    #[test]
    fn overlaps_are_refused_per_table_only() {
        assert!(cfg(vec![entry("holding", 0, "float32"), entry("holding", 1, "uint16")])
            .validate()
            .unwrap_err()
            .contains("overlaps map.0"));
        assert!(cfg(vec![entry("holding", 0, "float32"), entry("input", 1, "uint16")]).validate().is_ok());
    }

    #[test]
    fn types_must_fit_the_table_and_the_address_space() {
        assert!(cfg(vec![entry("coils", 0, "uint16")]).validate().unwrap_err().contains("bits"));
        assert!(cfg(vec![entry("holding", 0, "bool")]).validate().unwrap_err().contains("bool"));
        assert!(cfg(vec![entry("holding", 65535, "float32")]).validate().unwrap_err().contains("past address 65535"));
        assert!(cfg(vec![entry("holding", 65535, "uint16")]).validate().is_ok());
        assert!(cfg(vec![entry("holding", -1, "uint16")]).validate().is_err());
    }

    #[test]
    fn the_tag_path_has_three_parts() {
        let mut c = cfg(vec![entry("holding", 0, "uint16")]);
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
        for (field, value) in [("port", 0), ("port", 70000), ("max_connections", 0), ("idle_timeout_s", -1)] {
            let c: ModbusServerCfg = serde_json::from_value(serde_json::json!({ field: value })).unwrap();
            assert!(c.validate().is_err(), "{field}={value}");
        }
        let c: ModbusServerCfg = serde_json::from_value(serde_json::json!({"unit_ids": [256]})).unwrap();
        assert!(c.validate().is_err());
        let c: ModbusServerCfg =
            serde_json::from_value(serde_json::json!({"allowed_clients": ["10.0.0.0/24"]})).unwrap();
        assert!(c.validate().is_err(), "exact addresses only");
        assert!(serde_json::from_value::<ModbusServerCfg>(serde_json::json!({"nope": 1})).is_err());
    }
}
