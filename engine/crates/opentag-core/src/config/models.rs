//! Configuration models: [`ProjectV2`] is `project.json`, [`PollerConfig`] is `node.yaml`.
//!
//! The committed schemas in `schema/` say the same (ADR-0003). They are edited by hand together with these models.
//! `tests/schema_drift.rs` finds a key, a required key or an allowed value on which the two disagree, as far as a valid
//! fixture uses it; types, ranges and defaults it does not compare. The fixtures in `tests/conformance/config/` pin what loads,
//! what is refused and what the refusal says.
//!
//! - An unknown key of a model is an error (`deny_unknown_fields`), so a misspelt setting is not ignored.
//! - Types are strict: `"5"` is not `5`.
//! - `Device.driver` is a string checked against the driver table (`config/drivers.rs`): an unknown name is a
//!   config error. A known driver this build was compiled without loads fine and is reported as "not compiled in".

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};

use super::drivers::{driver_info, driver_name_error};
use super::paths::HostPort;
use super::roles::Role;
use super::serialization::SerializationMode;
use crate::pyfmt::{py_repr_list, py_repr_str};
use crate::time::Zone;
use crate::value::Value;

/// Each device's diagnostics live under `<channel>.<device>._System` (OPC UA server, D-046), so
/// no tag or tag group may use that name (compared without case).
pub const RESERVED_GROUP: &str = "_System";
/// The system-tag folders (docs/spec/system-tags.md 3.2) a channel, a device and a tag group may not be named after.
/// Compared without case.
pub const RESERVED_CHANNEL_NAMES: [&str; 1] = ["_System"];
pub const RESERVED_DEVICE_NAMES: [&str; 2] = ["_System", "_Statistics"];
pub const RESERVED_TAG_GROUPS: [&str; 2] = ["_System", "_Statistics"];

/// The reserved word `name` equals without regard to case.
pub fn reserved_word(name: &str, reserved: &[&'static str]) -> Option<&'static str> {
    reserved.iter().copied().find(|w| w.eq_ignore_ascii_case(name))
}

/// Names with a segment starting with `_`, reserved for system tags (spec 3.2), in file order. The load refuses them.
pub fn underscore_names(channels: &[Channel]) -> Vec<String> {
    let mut out = Vec::new();
    for ch in channels {
        if ch.name.starts_with('_') {
            out.push(format!("channel name {} starts with '_'", py_repr_str(&ch.name)));
        }
        for dev in &ch.devices {
            if dev.name.starts_with('_') {
                out.push(format!("{}: device name {} starts with '_'", dev.id, py_repr_str(&dev.name)));
            }
            for tag in &dev.tags {
                if tag.name.split('.').any(|seg| seg.starts_with('_')) {
                    out.push(format!(
                        "{}: tag name {} has a segment starting with '_'",
                        dev.id,
                        py_repr_str(&tag.name)
                    ));
                }
            }
            for group in &dev.groups {
                if group.path.split('.').any(|seg| seg.starts_with('_')) {
                    out.push(format!(
                        "{}: tag group {} has a segment starting with '_'",
                        dev.id,
                        py_repr_str(&group.path)
                    ));
                }
            }
        }
    }
    out
}

/// Device names the REST paths use as sub-resources (`/devices/{id}/tags`).
pub const API_DEVICE_NAMES: [&str; 9] =
    ["tags", "values", "plan", "identity", "status", "read-once", "browse", "tags:generate", "dynamic-tags"];

/// Rule violations of one name (PRJ-13).
pub(super) fn name_faults(name: &str, what: &str, dotted: bool) -> Vec<String> {
    if name.is_empty() {
        return vec![format!("{what} name is empty")];
    }
    let mut out = Vec::new();
    // `str::trim` takes off Unicode whitespace too, such as a no-break space
    if name != name.trim() {
        out.push(format!("{what} name {} has leading or trailing whitespace", py_repr_str(name)));
    }
    if name.contains('"') {
        out.push(format!("{what} name {} contains '\"'", py_repr_str(name)));
    }
    if dotted {
        for ch in [".", "/"] {
            if name.contains(ch) {
                out.push(format!("{what} name {} contains {}", py_repr_str(name), py_repr_str(ch)));
            }
        }
    }
    out
}

/// Names that break the naming rules other than the `_` one (PRJ-13), in file order.
pub fn name_rule_problems(channels: &[Channel]) -> Vec<String> {
    let mut out = Vec::new();
    for ch in channels {
        out.extend(name_faults(&ch.name, "channel", true));
        for dev in &ch.devices {
            out.extend(name_faults(&dev.name, "device", true).into_iter().map(|t| format!("{}: {t}", dev.id)));
            if API_DEVICE_NAMES.contains(&dev.name.as_str()) {
                out.push(format!("{}: device name {} is used by the REST paths", dev.id, py_repr_str(&dev.name)));
            }
            for tag in &dev.tags {
                if tag.name.is_empty() {
                    out.push(format!("{}: tag name is empty", dev.id));
                    continue;
                }
                for seg in tag.name.split('.') {
                    out.extend(
                        name_faults(seg, "tag segment", false)
                            .into_iter()
                            .map(|t| format!("{}: {t} (in tag {})", dev.id, py_repr_str(&tag.name))),
                    );
                }
            }
            for group in &dev.groups {
                // an empty path or segment is the model's error (`Device::validate`); the other rules are the tags'
                for seg in group.path.split('.').filter(|seg| !seg.is_empty()) {
                    out.extend(
                        name_faults(seg, "tag group segment", false)
                            .into_iter()
                            .map(|t| format!("{}: {t} (in tag group {})", dev.id, py_repr_str(&group.path))),
                    );
                }
            }
        }
    }
    out
}

/// An IANA zone name the payload can use (`tests/conformance/timezones/zones.json` pins which).
pub fn is_known_zone(name: &str) -> bool {
    name.parse::<Zone>().is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DType {
    Bool,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Int64,
    Uint64,
    Float32,
    Float64,
    String,
    /// 8-bit integers (KEPServerEX Char and Byte), D-470.
    Int8,
    Uint8,
    /// Packed BCD in 16 bits (0 to 9999, KEPServerEX BCD) and in 32 bits (0 to 99999999, LBCD). The value is the
    /// decoded integer; a nibble above 9 is a decode error.
    Bcd16,
    Bcd32,
    /// A point in time (KEPServerEX Date). The value is text: ISO 8601 in UTC with milliseconds, `2026-11-16T10:15:00.000Z`
    /// ([`crate::dtypes::date_value`]).
    Date,
}

impl DType {
    /// Every dtype, in the order of the schema's enum.
    pub const ALL: [DType; 15] = [
        DType::Bool,
        DType::Int16,
        DType::Uint16,
        DType::Int32,
        DType::Uint32,
        DType::Int64,
        DType::Uint64,
        DType::Float32,
        DType::Float64,
        DType::String,
        DType::Int8,
        DType::Uint8,
        DType::Bcd16,
        DType::Bcd32,
        DType::Date,
    ];

    /// The dtype named `name` (`float32`, ...), `None` when there is none.
    pub fn parse(name: &str) -> Option<DType> {
        DType::ALL.into_iter().find(|d| d.as_str() == name)
    }

    /// A number: every dtype but `bool`, `string` and `date`.
    pub fn is_number(&self) -> bool {
        !matches!(self, DType::Bool | DType::String | DType::Date)
    }

    /// The bits one value takes in a device; `None` for a string and a date, whose size depends on the device's format.
    pub fn bits(&self) -> Option<u32> {
        Some(match self {
            DType::Bool => 1,
            DType::Int8 | DType::Uint8 => 8,
            DType::Int16 | DType::Uint16 | DType::Bcd16 => 16,
            DType::Int32 | DType::Uint32 | DType::Float32 | DType::Bcd32 => 32,
            DType::Int64 | DType::Uint64 | DType::Float64 => 64,
            DType::String | DType::Date => return None,
        })
    }

    /// The bytes one value takes where a device counts in whole bytes: a bool takes one.
    pub fn bytes(&self) -> Option<usize> {
        self.bits().map(|bits| bits.div_ceil(8) as usize)
    }

    /// The whole-number range of an integer dtype (the BCD types are the integers they decode to).
    pub fn int_range(&self) -> Option<(i128, i128)> {
        Some(match self {
            DType::Int8 => (i8::MIN.into(), i8::MAX.into()),
            DType::Uint8 => (0, u8::MAX.into()),
            DType::Int16 => (i16::MIN.into(), i16::MAX.into()),
            DType::Uint16 => (0, u16::MAX.into()),
            DType::Int32 => (i32::MIN.into(), i32::MAX.into()),
            DType::Uint32 => (0, u32::MAX.into()),
            DType::Int64 => (i64::MIN.into(), i64::MAX.into()),
            DType::Uint64 => (0, u64::MAX.into()),
            DType::Bcd16 => (0, 9999),
            DType::Bcd32 => (0, 99_999_999),
            DType::Bool | DType::Float32 | DType::Float64 | DType::String | DType::Date => return None,
        })
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            DType::Bool => "bool",
            DType::Int16 => "int16",
            DType::Uint16 => "uint16",
            DType::Int32 => "int32",
            DType::Uint32 => "uint32",
            DType::Int64 => "int64",
            DType::Uint64 => "uint64",
            DType::Float32 => "float32",
            DType::Float64 => "float64",
            DType::String => "string",
            DType::Int8 => "int8",
            DType::Uint8 => "uint8",
            DType::Bcd16 => "bcd16",
            DType::Bcd32 => "bcd32",
            DType::Date => "date",
        }
    }
}

/// Its name in a project, `float32`.
impl fmt::Display for DType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.as_str())
    }
}

fn d_true() -> bool {
    true
}
fn d_raw_hi() -> f64 {
    1000.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScaleType {
    #[default]
    Linear,
    Sqrt,
}

/// Kepware-style tag scaling. Defaults match Kepware's defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scale {
    #[serde(default, rename = "type")]
    pub kind: ScaleType,
    #[serde(default)]
    pub raw_lo: f64,
    #[serde(default = "d_raw_hi")]
    pub raw_hi: f64,
    #[serde(default)]
    pub eng_lo: f64,
    #[serde(default = "d_raw_hi")]
    pub eng_hi: f64,
    #[serde(default)]
    pub clamp_lo: bool,
    #[serde(default)]
    pub clamp_hi: bool,
    #[serde(default)]
    pub negate: bool,
    #[serde(default)]
    pub units: Option<String>,
    /// The type of the scaled value (D-780), a number. Absent: `float64`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dtype: Option<DType>,
}

impl Default for Scale {
    fn default() -> Self {
        Self {
            kind: ScaleType::Linear,
            raw_lo: 0.0,
            raw_hi: 1000.0,
            eng_lo: 0.0,
            eng_hi: 1000.0,
            clamp_lo: false,
            clamp_hi: false,
            negate: false,
            units: None,
            dtype: None,
        }
    }
}

impl Scale {
    /// What [`apply`](Self::apply) gave, as the scale's type (D-780). A whole-number type rounds half to even; a value
    /// the type cannot hold is an error, never clamped or wrapped.
    pub fn typed(&self, value: f64) -> Result<Value, String> {
        let Some(dtype) = self.dtype else { return Ok(Value::Float(value)) };
        let Some((lo, hi)) = dtype.int_range() else { return crate::decode::float(value, dtype) };
        let rounded = value.round_ties_even();
        // the cast saturates, so a huge number stays out of range
        let n = rounded as i128;
        if !rounded.is_finite() || !(lo..=hi).contains(&n) {
            return Err(format!("{value} does not fit {dtype}"));
        }
        Ok(i64::try_from(n).map_or(Value::UInt(n as u64), Value::Int))
    }

    /// Raw value to engineering units. The order of the steps decides the last digits of the result, which the vectors
    /// in `tests/conformance/scaling/` pin. `Err`: the scale has no raw span to map from.
    pub fn apply(&self, raw: f64) -> Result<f64, String> {
        let span = self.raw_hi - self.raw_lo;
        if span == 0.0 {
            return Err("scale raw_hi == raw_lo".into());
        }
        let mut frac = (raw - self.raw_lo) / span;
        if self.kind == ScaleType::Sqrt {
            frac = if frac > 0.0 { frac.sqrt() } else { 0.0 };
        }
        let mut value = frac * (self.eng_hi - self.eng_lo) + self.eng_lo;
        let (lo, hi) = if self.eng_lo <= self.eng_hi { (self.eng_lo, self.eng_hi) } else { (self.eng_hi, self.eng_lo) };
        if self.clamp_lo && value < lo {
            value = lo;
        }
        if self.clamp_hi && value > hi {
            value = hi;
        }
        Ok(if self.negate { -value } else { value })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tag {
    pub name: String,
    pub address: String,
    pub dtype: DType,
    #[serde(default)]
    pub scan_ms: Option<i64>,
    /// Boxed, like `write`: most tags have neither, and a tag is the thing there are a million of (the two options
    /// inline made it 360 bytes, boxed it is 136). The file format is the same. `array` stays a `Vec` (24 bytes inline).
    #[serde(default)]
    pub scale: Option<Box<Scale>>,
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default)]
    pub description: Option<String>,
    /// The write grant (RFC 0002 §4): absent = read-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<Box<super::grants::TagWrite>>,
    /// Array shape (D-471): `[n]` or `[rows, cols]` elements of `dtype`; absent = a single value, or the shape an
    /// address suffix gives (`400001[4]`). Ask [`super::arrays::tag_dims`], not this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub array: Option<Vec<u32>>,
}

impl Tag {
    /// `scale.dtype`: what consumers get is this type, where the scale names one (D-780).
    pub fn scale_dtype(&self) -> Option<DType> {
        self.scale.as_ref().and_then(|s| s.dtype)
    }

    pub fn new(name: &str, address: &str, dtype: DType) -> Self {
        Self {
            name: name.into(),
            address: address.into(),
            dtype,
            scan_ms: None,
            scale: None,
            enabled: true,
            description: None,
            write: None,
            array: None,
        }
    }
}

/// A tag group of a device as an object of its own (TAG-15, D-480). The dotted tag name stays the path
/// (`Pump.Motor.Speed` lives in `Pump` and `Pump.Motor`); a group object carries what a name cannot: that the group
/// exists while it has no tag, and its description. A device without group objects is written as before.
///
/// `enabled` and `scan_ms` (D-511, D-512) are what a group can say about the tags below it: a tag is polled only while
/// every group above it is enabled, and a tag with no scan rate of its own takes the nearest group's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TagGroup {
    /// The group's dotted path inside the device (`Pump.Motor`): the prefix of the names of its tags.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `false`: the tags in the group (and in the groups below it) are not read, as if each had `enabled: false`.
    #[serde(default = "d_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// Scan rate of the tags in the group that have none of their own (0 or absent: the group sets none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_ms: Option<i64>,
}

fn is_true(v: &bool) -> bool {
    *v
}

impl TagGroup {
    /// A group object that says nothing but its path.
    pub fn new(path: &str) -> Self {
        Self { path: path.into(), description: None, enabled: true, scan_ms: None }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishMode {
    #[default]
    Interval,
    OnChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishFormat {
    #[default]
    SubdeviceJson,
    IotgwJson,
}

fn d_env() -> String {
    "prod".into()
}
fn d_interval() -> i64 {
    10_000
}
fn d_heartbeat() -> i64 {
    300_000
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishCfg {
    /// Off: the MQTT output sends no data message of this device, for a stream that does it instead (D-812). Its status
    /// message goes on.
    #[serde(default = "d_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(default)]
    pub sub_device_id: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default = "d_env")]
    pub env: String,
    #[serde(default)]
    pub mode: PublishMode,
    #[serde(default = "d_interval")]
    pub interval_ms: i64,
    #[serde(default = "d_heartbeat")]
    pub heartbeat_ms: i64,
    #[serde(default)]
    pub deadband: f64,
    /// Message body format (D-072): the MQTT plugin writes SubDevice JSON or the IoT Gateway template (#170).
    #[serde(default)]
    pub format: PublishFormat,
    /// Add the device's `_System.*` and `_Statistics.*` tags to `Data` (spec `system-tags.md`
    /// section 10; D-103). Off by default: the payload is then byte-identical to before.
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_system_tags: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Default for PublishCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            sub_device_id: None,
            topic: None,
            env: d_env(),
            mode: PublishMode::Interval,
            interval_ms: d_interval(),
            heartbeat_ms: d_heartbeat(),
            deadband: 0.0,
            format: PublishFormat::SubdeviceJson,
            include_system_tags: false,
        }
    }
}

fn d_1000() -> i64 {
    1000
}
fn d_3000() -> i64 {
    3000
}
fn d_2() -> i64 {
    2
}
fn d_3() -> i64 {
    3
}
fn d_30000() -> i64 {
    30_000
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub id: String,
    pub channel: String,
    pub name: String,
    /// A note for people, nothing reads it but the API, the UI and `_System._Description` (#103, D-778).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub driver: String,
    pub host: String,
    pub port: i64,
    /// Other addresses of the same device, taken in turn when it cannot be reached (DEV-18, D-767, `super::paths`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<HostPort>,
    #[serde(default)]
    pub params: Map<String, Json>,
    #[serde(default = "d_1000")]
    pub scan_ms: i64,
    #[serde(default = "d_1000")]
    pub min_scan_ms: i64,
    /// Who decides when the device is read (#111, D-769). Left out of the file while it is `periodic`.
    #[serde(default, skip_serializing_if = "super::scan_mode::ScanMode::is_periodic")]
    pub scan_mode: super::scan_mode::ScanMode,
    #[serde(default = "d_3000")]
    pub timeout_ms: i64,
    /// The most one connect attempt may take (DEV-16, D-766, `super::timing`); not set: what the driver needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_ms: Option<i64>,
    /// The pause between the end of a request to this device and its next one, during which the channel waits (DEV-17, D-766).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub inter_request_delay_ms: i64,
    #[serde(default = "d_2")]
    pub retries: i64,
    #[serde(default = "d_3")]
    pub demote_after: i64,
    #[serde(default = "d_30000")]
    pub demote_for_ms: i64,
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default)]
    pub publish: PublishCfg,
    pub tags: Vec<Tag>,
    /// Tag group objects (TAG-15, D-480): left out of the serialized file while there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<TagGroup>,
    #[serde(default)]
    pub source: Map<String, Json>,
    /// The device's write switch and pinned identity (RFC 0002 §4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<super::grants::DeviceWrites>,
    /// Dynamic tags (TAG-13, D-650): an OPC UA client may read an address of this device that is not a
    /// configured tag. Left out of the file while it is not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_tags: Option<DynamicTagsCfg>,
}

/// `dynamic_tags` of a device (TAG-13, D-650): off unless `enabled`; `max` tags at a time; a tag no client holds is
/// dropped after `idle_s`. Runtime only: the tags are never written to the project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicTagsCfg {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "d_dyn_max")]
    pub max: i64,
    #[serde(default = "d_dyn_idle")]
    pub idle_s: i64,
}

/// `dynamic_tags.max` range and default.
pub const DYNAMIC_MAX_RANGE: std::ops::RangeInclusive<i64> = 1..=10_000;
/// `dynamic_tags.idle_s` range and default.
pub const DYNAMIC_IDLE_RANGE: std::ops::RangeInclusive<i64> = 5..=3600;
fn d_dyn_max() -> i64 {
    100
}
fn d_dyn_idle() -> i64 {
    60
}

impl Default for DynamicTagsCfg {
    fn default() -> Self {
        Self { enabled: false, max: d_dyn_max(), idle_s: d_dyn_idle() }
    }
}

impl DynamicTagsCfg {
    pub fn validate(&self, device: &str) -> Result<(), String> {
        if !DYNAMIC_MAX_RANGE.contains(&self.max) {
            return Err(format!(
                "{device}: dynamic_tags.max must be between {} and {} (got {})",
                DYNAMIC_MAX_RANGE.start(),
                DYNAMIC_MAX_RANGE.end(),
                self.max
            ));
        }
        if !DYNAMIC_IDLE_RANGE.contains(&self.idle_s) {
            return Err(format!(
                "{device}: dynamic_tags.idle_s must be between {} and {} (got {})",
                DYNAMIC_IDLE_RANGE.start(),
                DYNAMIC_IDLE_RANGE.end(),
                self.idle_s
            ));
        }
        Ok(())
    }
}

impl Device {
    /// True when OPC UA clients may create dynamic tags on this device.
    pub fn dynamic_enabled(&self) -> bool {
        self.dynamic_tags.as_ref().is_some_and(|d| d.enabled)
    }
}

impl Device {
    /// A device with the model defaults (for tests and tools).
    pub fn new(id: &str, channel: &str, name: &str, driver: &str, host: &str, port: i64, tags: Vec<Tag>) -> Self {
        Self {
            id: id.into(),
            channel: channel.into(),
            name: name.into(),
            description: None,
            driver: driver.into(),
            host: host.into(),
            port,
            hosts: Vec::new(),
            params: Map::new(),
            scan_ms: 1000,
            min_scan_ms: 1000,
            scan_mode: Default::default(),
            timeout_ms: 3000,
            connect_timeout_ms: None,
            inter_request_delay_ms: 0,
            retries: 2,
            demote_after: 3,
            demote_for_ms: 30_000,
            enabled: true,
            publish: PublishCfg::default(),
            tags,
            groups: Vec::new(),
            source: Map::new(),
            writes: None,
            dynamic_tags: None,
        }
    }

    /// The rules that need nothing but the device: its driver, `device_timezone`, `dynamic_tags`, unique tag names,
    /// array shapes, reserved names and its tag groups.
    pub fn validate(&self) -> Result<(), String> {
        if driver_info(&self.driver).is_none() {
            return Err(format!("{}: {}", self.id, driver_name_error(&self.driver)));
        }
        // dynamic tags (TAG-13, D-650): the ranges. (A derived tag's virtual device has the driver `derived`, which no device of
        // a project can name, so the feature cannot be on for it.)
        if let Some(d) = &self.dynamic_tags {
            d.validate(&self.id)?;
        }
        super::timing::check_device(self)?;
        super::paths::check_device(self)?;
        self.check_scan_mode()?;
        crate::device_time::check_param(self.params.get("device_timezone"))
            .map_err(|e| format!("{}: params.device_timezone {e}", self.id))?;
        let mut seen = std::collections::HashSet::new();
        let mut dupes: Vec<String> =
            self.tags.iter().filter(|t| !seen.insert(t.name.as_str())).map(|t| t.name.clone()).collect();
        dupes.sort();
        dupes.dedup();
        if !dupes.is_empty() {
            return Err(format!("{}: duplicate tag names {}", self.id, py_repr_list(&dupes)));
        }
        // D-471: an array tag has one or two dimensions, on a driver that reads arrays, and says it one way
        for t in &self.tags {
            super::arrays::tag_dims(&self.driver, t)
                .map_err(|e| format!("{}: tag {}: {e}", self.id, py_repr_str(&t.name)))?;
            if let Some(d) = t.scale_dtype() {
                if !d.is_number() || !t.dtype.is_number() {
                    let why = format!("scale.dtype {d} on a {} tag: both must be numbers", t.dtype);
                    return Err(format!("{}: tag {}: {why}", self.id, py_repr_str(&t.name)));
                }
            }
        }
        if let Some(word) = reserved_word(&self.name, &RESERVED_DEVICE_NAMES) {
            return Err(format!(
                "{}: device name {} is the reserved word {} (system-tag folder, docs/spec/system-tags.md 3.2)",
                self.id,
                py_repr_str(&self.name),
                py_repr_str(word)
            ));
        }
        for word in RESERVED_TAG_GROUPS {
            let mut reserved: Vec<String> = self
                .tags
                .iter()
                .filter(|t| t.name.split('.').next().unwrap_or("").eq_ignore_ascii_case(word))
                .map(|t| t.name.clone())
                .collect();
            reserved.sort();
            if !reserved.is_empty() {
                let why = if word == RESERVED_GROUP {
                    "the per-device diagnostics folder of the OPC UA server, D-046"
                } else {
                    "system-tag folder, docs/spec/system-tags.md 3.2"
                };
                return Err(format!(
                    "{}: tag names {} use the reserved group name {} ({why})",
                    self.id,
                    py_repr_list(&reserved),
                    py_repr_str(word)
                ));
            }
        }
        super::groups::validate_groups(self)
    }

    /// How often `tag` is read: its own `scan_ms`, else the device's (0 is "not set"), never faster than `min_scan_ms`.
    pub fn effective_rate_ms(&self, tag: &Tag) -> i64 {
        let rate = match tag.scan_ms {
            Some(v) if v != 0 => v,
            _ => self.scan_ms,
        };
        rate.max(self.min_scan_ms)
    }

    /// Enabled tags grouped by effective scan rate, fastest first.
    pub fn rate_groups(&self) -> Vec<(i64, Vec<&Tag>)> {
        let mut groups: std::collections::BTreeMap<i64, Vec<&Tag>> = Default::default();
        for tag in self.tags.iter().filter(|t| t.enabled) {
            groups.entry(self.effective_rate_ms(tag)).or_default().push(tag);
        }
        groups.into_iter().collect()
    }
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

fn d_one() -> i64 {
    1
}

fn is_one(v: &i64) -> bool {
    *v == 1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channel {
    pub name: String,
    #[serde(default = "d_true")]
    pub enabled: bool,
    /// As a device's (D-778).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// How long the wire stays idle before a request to another device than the last one (CH-05, D-766).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub inter_device_delay_ms: i64,
    /// Channels with the same group share one medium: one request at a time over all of them, in turns (CH-14, D-768).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serialization_group: Option<String>,
    /// Requests of one turn in the group.
    #[serde(default = "d_one", skip_serializing_if = "is_one")]
    pub transactions_per_turn: i64,
    pub devices: Vec<Device>,
}

impl Channel {
    /// An enabled channel with the model defaults.
    pub fn new(name: impl Into<String>, devices: Vec<Device>) -> Self {
        Self {
            name: name.into(),
            enabled: true,
            description: None,
            inter_device_delay_ms: 0,
            serialization_group: None,
            transactions_per_turn: 1,
            devices,
        }
    }

    /// The channel's own settings, without its devices.
    pub fn settings(&self) -> Self {
        Self {
            name: self.name.clone(),
            description: self.description.clone(),
            serialization_group: self.serialization_group.clone(),
            devices: Vec::new(),
            ..*self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludedDevice {
    pub channel: String,
    pub device: String,
    pub kep_driver: String,
    #[serde(default)]
    pub tags: i64,
    pub reason: String,
}

fn d_version() -> i64 {
    1
}

/// The `channels` and `excluded` part of a project on its own: what the KEPServerEX importer makes, what a staged
/// import keeps, and the shape a change to a project is checked with (`schema/devices.schema.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicesFile {
    #[serde(default = "d_version")]
    pub version: i64,
    #[serde(default)]
    pub generated_from: Option<String>,
    #[serde(default)]
    pub generated_at: Option<String>,
    pub channels: Vec<Channel>,
    #[serde(default)]
    pub excluded: Vec<ExcludedDevice>,
}

impl DevicesFile {
    pub fn validate(&self) -> Result<(), String> {
        validate_channels(&self.channels)?;
        // dynamic tags are switched on in a project; the `devices_dynamic_tags` fixture pins the refusal
        for dev in self.channels.iter().flat_map(|c| &c.devices) {
            if dev.dynamic_tags.is_some() {
                return Err(format!("{}: dynamic_tags is a project v2 setting (devices.json cannot hold it)", dev.id));
            }
        }
        Ok(())
    }
}

fn d_v2() -> i64 {
    2
}

/// Schema of `project.json` (ADR-0013, #186): channels, devices and tags, and the streams, alarms, derived tags and log
/// groups that use them. `revision` counts saved versions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectV2 {
    #[serde(default = "d_v2")]
    pub version: i64,
    #[serde(default)]
    pub revision: i64,
    #[serde(default)]
    pub generated_from: Option<String>,
    #[serde(default)]
    pub generated_at: Option<String>,
    /// System tag `_ProjectName` (`None`: the config directory's name).
    #[serde(default)]
    pub name: Option<String>,
    /// System tag `_ProjectTitle`.
    #[serde(default)]
    pub title: String,
    pub channels: Vec<Channel>,
    #[serde(default)]
    pub excluded: Vec<ExcludedDevice>,
    /// Output streams (RFC 0006): left out of the serialized file while there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub streams: Vec<super::streams::StreamSpec>,
    /// Derived tags (docs/spec/derived-tags.md): left out of the serialized file while there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived: Vec<super::derived::DerivedSpec>,
    /// Alarm definitions (docs/spec/alarms.md): left out of the serialized file while there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alarms: Vec<super::alarms::AlarmSpec>,
    /// Data logger groups (docs/spec/data-logger.md): left out of the serialized file while there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_groups: Vec<super::logger::LogGroup>,
}

impl ProjectV2 {
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 2 {
            return Err(format!("version: Input should be 2 (got {})", self.version));
        }
        if self.revision < 0 {
            return Err(format!("revision: Input should be greater than or equal to 0 (got {})", self.revision));
        }
        validate_channels(&self.channels)?;
        super::grants::validate_grants(&self.channels)?;
        super::streams::validate_streams(&self.streams)?;
        super::derived::validate_derived(&self.derived)?;
        super::alarms::validate_alarms(&self.alarms)?;
        super::logger::validate_log_groups(&self.log_groups)
    }
}

fn validate_channels(channels: &[Channel]) -> Result<(), String> {
    {
        let mut seen = std::collections::HashSet::new();
        for ch in channels {
            if let Some(word) = reserved_word(&ch.name, &RESERVED_CHANNEL_NAMES) {
                return Err(format!(
                    "channel name {} is the reserved word {} (system-tag folder, docs/spec/system-tags.md 3.2)",
                    py_repr_str(&ch.name),
                    py_repr_str(word)
                ));
            }
            super::timing::check_channel(ch)?;
            for dev in &ch.devices {
                dev.validate()?;
                if !seen.insert(dev.id.as_str()) {
                    return Err(format!("duplicate device id {}", crate::pyfmt::py_repr_str(&dev.id)));
                }
            }
        }
        Ok(())
    }
}

// --- node.yaml --------------------------------------------------------------------

fn d_localhost() -> String {
    "localhost".into()
}
fn d_1883() -> i64 {
    1883
}
fn d_pw_env() -> Option<String> {
    Some("OPENTAG_MQTT_PASSWORD".into())
}
fn d_qos() -> i64 {
    1
}
fn d_keepalive() -> i64 {
    30
}
/// `mqtt.max_inflight` default: QoS 1 publishes the drain keeps unacknowledged at once. Below AWS IoT Core's limit of 100.
pub const DEFAULT_MQTT_MAX_INFLIGHT: i64 = 64;
/// `mqtt.max_inflight` range.
pub const MQTT_MAX_INFLIGHT_RANGE: std::ops::RangeInclusive<i64> = 1..=1024;
fn d_max_inflight() -> i64 {
    DEFAULT_MQTT_MAX_INFLIGHT
}
/// Default of `mqtt.topic_prefix`.
pub const DEFAULT_TOPIC_PREFIX: &str = "opentag";
fn d_topic_prefix() -> String {
    DEFAULT_TOPIC_PREFIX.into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MqttCfg {
    #[serde(default = "d_localhost")]
    pub host: String,
    #[serde(default = "d_1883")]
    pub port: i64,
    #[serde(default)]
    pub tls: bool,
    #[serde(default)]
    pub ca_file: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default = "d_pw_env")]
    pub password_env: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default = "d_qos")]
    pub qos: i64,
    #[serde(default = "d_keepalive")]
    pub keepalive_s: i64,
    /// How many QoS 1 (or 2) publishes the outbox drain keeps in flight, sent and not yet acknowledged by the broker.
    /// The drain sends at most this many ahead of the acknowledgements, so its rate is at most `max_inflight` / round
    /// trip time. 1 to 1024; a broker or a cloud service may allow fewer (AWS IoT Core: 100 per connection).
    #[serde(default = "d_max_inflight")]
    pub max_inflight: i64,
    /// First level(s) of every topic opentag derives (D-028): `<prefix>/<channel>/<device>/data|status`
    /// and the LWT `<prefix>/poller/<instance>/status`. Used verbatim (not slugged).
    #[serde(default = "d_topic_prefix")]
    pub topic_prefix: String,
}

impl MqttCfg {
    /// `max_inflight` in its range, and a `topic_prefix` a client may publish below: no empty level, no wildcard, no
    /// `$`.
    pub fn validate(&self) -> Result<(), String> {
        if !MQTT_MAX_INFLIGHT_RANGE.contains(&self.max_inflight) {
            return Err(format!(
                "max_inflight {} must be between {} and {}",
                self.max_inflight,
                MQTT_MAX_INFLIGHT_RANGE.start(),
                MQTT_MAX_INFLIGHT_RANGE.end()
            ));
        }
        let v = &self.topic_prefix;
        let r = crate::pyfmt::py_repr_str(v);
        if v.trim().is_empty() {
            return Err("topic_prefix must not be empty".into());
        }
        if v.contains('+') || v.contains('#') || v.contains('\0') {
            return Err(format!("topic_prefix {r} must not contain '+', '#' or NUL"));
        }
        if v.starts_with('$') {
            return Err(format!("topic_prefix {r} must not start with '$' (reserved by brokers)"));
        }
        if v.split('/').any(str::is_empty) {
            return Err(format!("topic_prefix {r} must not start or end with '/' or contain '//'"));
        }
        Ok(())
    }
}

impl Default for MqttCfg {
    fn default() -> Self {
        serde_json::from_value(Json::Object(Map::new())).expect("defaults")
    }
}

fn d_saf_path() -> String {
    "data/saf.sqlite".into()
}
fn d_saf_max() -> i64 {
    2 * 1024 * 1024 * 1024
}
fn d_saf_dir() -> String {
    "data/outbox".into()
}
fn d_saf_min_free() -> i64 {
    500 * 1024 * 1024
}
fn d_saf_memory() -> i64 {
    10_000
}

/// What the outbox does when the disk it lives on is nearly full (`saf.min_free_bytes`, SAF-06, D-403).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskPolicy {
    /// The queue stops growing: the oldest messages go to make room for the new one (the default, as the size cap).
    #[default]
    DropOldest,
    /// The queue stops growing: the new message is refused and counted, nothing queued is deleted.
    Refuse,
}

impl DiskPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            DiskPolicy::DropOldest => "drop_oldest",
            DiskPolicy::Refuse => "refuse",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafCfg {
    /// The `mqtt` agent's outbox file (it keeps this setting, D-406).
    #[serde(default = "d_saf_path")]
    pub path: String,
    #[serde(default = "d_saf_max")]
    pub max_bytes: i64,
    /// The directory of the other agents' outbox files (`<dir>/<agent>.sqlite`, SAF-19).
    #[serde(default = "d_saf_dir")]
    pub dir: String,
    /// Below this much free space on the outbox's disk the queue stops growing (SAF-06). 0 switches the reserve off.
    #[serde(default = "d_saf_min_free")]
    pub min_free_bytes: i64,
    #[serde(default)]
    pub disk_policy: DiskPolicy,
    /// How many messages are kept in memory while the outbox file cannot be opened (SAF-04).
    #[serde(default = "d_saf_memory")]
    pub memory_max_messages: i64,
    /// `normal` (the default): a crash of the node loses nothing, a loss of power or a crash of the operating system
    /// can lose the last few messages that were queued (never the file). `full`: every queued message is on disk
    /// before it is acknowledged, at the cost of a disk flush for each batch.
    #[serde(default)]
    pub sync: SafSync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafSync {
    #[default]
    Normal,
    Full,
}

impl Default for SafCfg {
    fn default() -> Self {
        d_obj()
    }
}

impl SafCfg {
    /// The outbox file of an agent that has no setting of its own: `<saf.dir>/<agent>.sqlite` (SAF-19).
    pub fn agent_path(&self, agent: &str) -> std::path::PathBuf {
        std::path::Path::new(&self.dir).join(format!("{agent}.sqlite"))
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.path.trim().is_empty() || self.path.contains('\0') {
            return Err("saf.path: must be a file path".into());
        }
        if self.dir.trim().is_empty() || self.dir.contains('\0') {
            return Err("saf.dir: must be a directory path".into());
        }
        if self.max_bytes < 0 {
            return Err(format!("saf.max_bytes: {} is negative", self.max_bytes));
        }
        if !(0..=(1i64 << 50)).contains(&self.min_free_bytes) {
            return Err(format!("saf.min_free_bytes: {} is not between 0 and 1 PiB", self.min_free_bytes));
        }
        if !(1..=10_000_000).contains(&self.memory_max_messages) {
            return Err(format!("saf.memory_max_messages: {} is not between 1 and 10000000", self.memory_max_messages));
        }
        Ok(())
    }
}

fn d_bind() -> String {
    "127.0.0.1".into()
}
fn d_8080() -> i64 {
    8080
}
fn d_token_env() -> String {
    "OPENTAG_API_TOKEN".into()
}

fn d_audit_log() -> String {
    "data/audit.jsonl".into()
}

/// A named API token of before there were accounts (RFC 0005 section 7): the engine makes an account of it once. The secret lives
/// in the env var `token_env`, never in yaml.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiToken {
    /// Shown in the audit log as "who".
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub token_env: String,
}

/// The legacy `api.token_env` token's name (it has role admin).
pub const LEGACY_TOKEN_NAME: &str = "default";

/// Who may change the accounts (RFC 0005 section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManageUsers {
    /// An admin over the API, and whoever can run `opentag-engine user` on this computer.
    #[default]
    Api,
    /// Only the latter. Over the API everybody changes no more than their own password.
    CommandLine,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiCfg {
    #[serde(default = "d_bind")]
    pub bind: String,
    #[serde(default = "d_8080")]
    pub port: i64,
    /// The variable of the token called "default", an admin. Read once, to make the account `admin` of it.
    #[serde(default = "d_token_env")]
    pub token_env: String,
    /// Read once, to make an account of each.
    #[serde(default)]
    pub tokens: Vec<ApiToken>,
    /// The file of the accounts: a whole path, or one relative to the configuration folder, so that the command line finds it from
    /// anywhere. `None` is `users.json` beside `node.yaml`.
    #[serde(default)]
    pub users_file: Option<String>,
    #[serde(default)]
    pub manage_users: ManageUsers,
    /// The audit log (JSON lines) of configuration changes and of PLC writes ([`super::audit`]). A change that cannot
    /// be recorded in it is not made.
    #[serde(default = "d_audit_log")]
    pub audit_log: String,
    /// Web origins besides the API's own whose pages may open the live WebSocket feed (D-067). No CORS header is sent,
    /// so such a page cannot read the answers of the other routes.
    #[serde(default)]
    pub cors_origins: Vec<String>,
    /// Largest request body the project import routes accept, in bytes (every other route keeps 1 MiB).
    /// A KEPServerEX export of a plant is several MiB.
    #[serde(default = "d_import_max")]
    pub max_import_bytes: i64,
}

fn d_import_max() -> i64 {
    64 * 1024 * 1024
}

impl ApiCfg {
    /// The import limit in its range, a file for the accounts, and tokens with a name and a variable. Their names are unique
    /// because each becomes an account.
    pub fn validate(&self) -> Result<(), String> {
        if !(1024 * 1024..=1024 * 1024 * 1024).contains(&self.max_import_bytes) {
            return Err(format!(
                "max_import_bytes: must be between 1048576 (1 MiB) and 1073741824 (1 GiB) (got {})",
                self.max_import_bytes
            ));
        }
        if let Some(file) = &self.users_file {
            if file.trim().is_empty() || file.contains('\0') || Path::new(file).file_name().is_none() {
                return Err("users_file: must be the path of a file".into());
            }
        }
        for (i, t) in self.tokens.iter().enumerate() {
            for (field, value) in [("name", &t.name), ("token_env", &t.token_env)] {
                if value.is_empty() {
                    return Err(format!("tokens.{i}.{field}: String should have at least 1 character"));
                }
            }
        }
        let names: Vec<&str> = self.tokens.iter().map(|t| t.name.as_str()).collect();
        if names.contains(&LEGACY_TOKEN_NAME) {
            return Err("api.tokens: the name 'default' is reserved for api.token_env".into());
        }
        let mut dupes: Vec<String> =
            names.iter().filter(|n| names.iter().filter(|m| m == n).count() > 1).map(|n| n.to_string()).collect();
        dupes.sort();
        dupes.dedup();
        if dupes.is_empty() {
            Ok(())
        } else {
            Err(format!("api.tokens: duplicate names {}", py_repr_list(&dupes)))
        }
    }
}

fn d_decimals() -> i64 {
    4
}
fn d_tz() -> String {
    "Asia/Kolkata".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayloadCfg {
    #[serde(default = "d_decimals")]
    pub float_decimals: i64,
    #[serde(default = "d_true")]
    pub bad_tags_field: bool,
    #[serde(default = "d_tz")]
    pub timezone: String,
}

impl PayloadCfg {
    /// The time zone must be one the engine knows.
    pub fn validate(&self) -> Result<(), String> {
        if !is_known_zone(&self.timezone) {
            return Err(format!("payload.timezone {} is not a known IANA time zone name", py_repr_str(&self.timezone)));
        }
        Ok(())
    }
}

impl Default for PayloadCfg {
    fn default() -> Self {
        Self { float_decimals: 4, bad_tags_field: true, timezone: d_tz() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceDefaults {
    #[serde(default = "d_1000")]
    pub scan_ms: i64,
    #[serde(default = "d_1000")]
    pub min_scan_ms: i64,
    #[serde(default = "d_3000")]
    pub timeout_ms: i64,
    #[serde(default = "d_2")]
    pub retries: i64,
    #[serde(default = "d_3")]
    pub demote_after: i64,
    #[serde(default = "d_30000")]
    pub demote_for_ms: i64,
}

fn d_rtt() -> f64 {
    60.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckCfg {
    #[serde(default = "d_rtt")]
    pub est_rtt_ms: f64,
    /// How long a broker or database outage the outboxes should cover: `opentag check` sizes them for it (SAF-12).
    #[serde(default = "d_outage_hours")]
    pub outage_hours: f64,
}

fn d_outage_hours() -> f64 {
    24.0
}

/// How the engine runs in its process (D-782).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCfg {
    /// Threads that poll; the rest of the engine has as many and the API half (D-789). Without it, as many as the CPUs the process may use.
    /// Read at the start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_threads: Option<usize>,
}

/// More threads than this do nothing but cost memory.
pub const MAX_WORKER_THREADS: usize = 1024;

impl RuntimeCfg {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        match self.worker_threads {
            Some(n) if !(1..=MAX_WORKER_THREADS).contains(&n) => {
                Err(format!("runtime.worker_threads: {n} is not between 1 and {MAX_WORKER_THREADS}"))
            }
            _ => Ok(()),
        }
    }
}

/// The security policies and modes the OPC UA server can offer, as `opcua_server.security_policies` names them.
pub const OPCUA_SERVER_POLICIES: [&str; 7] = [
    "None",
    "Basic256Sha256_Sign",
    "Basic256Sha256_SignAndEncrypt",
    "Aes128_Sha256_RsaOaep_Sign",
    "Aes128_Sha256_RsaOaep_SignAndEncrypt",
    "Aes256_Sha256_RsaPss_Sign",
    "Aes256_Sha256_RsaPss_SignAndEncrypt",
];

fn d_ua_endpoint() -> String {
    "opc.tcp://127.0.0.1:4840/opentag".into()
}
fn d_ua_server_name() -> String {
    "opentag".into()
}
fn d_ua_application_uri() -> String {
    "urn:opentag:server".into()
}
fn d_ua_namespace_uri() -> String {
    "urn:opentag".into()
}
fn d_ua_policies() -> Vec<String> {
    vec!["None".into()]
}
fn d_250() -> i64 {
    250
}
fn d_ua_max_sessions() -> i64 {
    100
}
fn d_ua_max_subs() -> i64 {
    50
}
fn d_ua_max_items() -> i64 {
    100_000
}
fn d_ua_min_interval() -> i64 {
    100
}
fn d_ua_max_refs() -> i64 {
    1000
}
fn d_ua_max_queue() -> i64 {
    100
}
fn d_ua_max_notifs() -> i64 {
    65_536
}
fn d_ua_max_queued() -> i64 {
    20
}
fn d_ua_session_timeout() -> i64 {
    60
}

/// One OPC UA user: both fields are names of environment variables, never the user name or the password.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpcUaUserCfg {
    pub username_env: String,
    pub password_env: String,
    /// The role that this user writes to PLCs with (RFC 0002 section 9): one that is built in or that the node made. `None`: they read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_role: Option<String>,
}

/// `opcua_server` of `node.yaml` (D-046, D-088), served by `opentag-north-opcua` (#50, D-123).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpcUaServerCfg {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "d_ua_endpoint")]
    pub endpoint: String,
    #[serde(default)]
    pub advertised_endpoint: Option<String>,
    #[serde(default = "d_ua_server_name")]
    pub server_name: String,
    #[serde(default = "d_ua_application_uri")]
    pub application_uri: String,
    #[serde(default = "d_ua_namespace_uri")]
    pub namespace_uri: String,
    #[serde(default = "d_true")]
    pub kepserverex_namespace_index: bool,
    #[serde(default = "d_ua_policies")]
    pub security_policies: Vec<String>,
    #[serde(default)]
    pub pki_dir: Option<String>,
    #[serde(default)]
    pub certificate: Option<String>,
    #[serde(default)]
    pub private_key: Option<String>,
    #[serde(default)]
    pub trusted_certs_dir: Option<String>,
    #[serde(default)]
    pub anonymous: bool,
    /// May an anonymous session create or read a dynamic tag (TAG-13, D-650)? Off: `BadUserAccessDenied`. Only a device
    /// with `dynamic_tags.enabled` has them at all. Left out of the file while false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub dynamic_tags_anonymous: bool,
    #[serde(default)]
    pub username_env: Option<String>,
    #[serde(default)]
    pub password_env: Option<String>,
    #[serde(default)]
    pub users: Vec<OpcUaUserCfg>,
    #[serde(default)]
    pub x509_users: bool,
    /// The role that a certificate user writes to PLCs with, by the name of their file in `<pki_dir>/users/` without its ending. Who is
    /// not here reads.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub x509_write_roles: BTreeMap<String, String>,
    #[serde(default = "d_250")]
    pub update_ms: i64,
    #[serde(default)]
    pub allow_insecure_remote: bool,
    #[serde(default = "d_ua_max_sessions")]
    pub max_sessions: i64,
    #[serde(default = "d_ua_max_subs")]
    pub max_subscriptions_per_session: i64,
    #[serde(default = "d_ua_max_items")]
    pub max_monitored_items: i64,
    #[serde(default = "d_ua_min_interval")]
    pub min_publishing_interval_ms: i64,
    #[serde(default = "d_ua_min_interval")]
    pub min_sampling_interval_ms: i64,
    #[serde(default = "d_ua_max_refs")]
    pub max_references_per_browse: i64,
    /// Monitored items one subscription may hold (`BadTooManyMonitoredItems` for the whole request that would
    /// exceed it); `max_monitored_items` is the cap over every session (D-395).
    #[serde(default = "d_ua_max_items")]
    pub max_monitored_items_per_subscription: i64,
    /// The longest data queue a client may ask a monitored item for; larger requests are revised down.
    #[serde(default = "d_ua_max_queue")]
    pub max_queue_size: i64,
    /// Values per publish response (1 to 65536); the rest waits for the next publish.
    #[serde(default = "d_ua_max_notifs")]
    pub max_notifications_per_publish: i64,
    /// Notification messages a subscription keeps while no publish request is waiting (the oldest is dropped).
    #[serde(default = "d_ua_max_queued")]
    pub max_queued_notifications: i64,
    /// A client's session timeout is revised down to this many seconds.
    #[serde(default = "d_ua_session_timeout")]
    pub max_session_timeout_s: i64,
}

impl Default for OpcUaServerCfg {
    fn default() -> Self {
        d_obj()
    }
}

fn non_empty(v: &Option<String>) -> bool {
    v.as_deref().is_some_and(|s| !s.is_empty())
}

impl OpcUaServerCfg {
    /// The first thing that is wrong. The `poller_opcua_server_*` fixtures in `tests/conformance/config/invalid/` pin
    /// the texts.
    pub fn validate(&self) -> Result<(), String> {
        for (i, p) in self.security_policies.iter().enumerate() {
            if !OPCUA_SERVER_POLICIES.contains(&p.as_str()) {
                let quoted: Vec<String> = OPCUA_SERVER_POLICIES.iter().map(|x| py_repr_str(x)).collect();
                let (last, rest) = quoted.split_last().expect("not empty");
                return Err(format!(
                    "opcua_server.security_policies.{i}: Input should be {} or {last}",
                    rest.join(", ")
                ));
            }
        }
        if !self.endpoint.starts_with("opc.tcp://") {
            return Err(format!("opcua_server.endpoint {} must start with opc.tcp://", py_repr_str(&self.endpoint)));
        }
        if let Some(adv) = &self.advertised_endpoint {
            if !adv.starts_with("opc.tcp://") {
                return Err(format!(
                    "opcua_server.advertised_endpoint {} must start with opc.tcp://",
                    py_repr_str(adv)
                ));
            }
        }
        if self.security_policies.is_empty() {
            return Err("opcua_server.security_policies must not be empty".into());
        }
        let secure = self.security_policies.iter().any(|p| p != "None");
        if secure && !(non_empty(&self.certificate) && non_empty(&self.private_key)) && !non_empty(&self.pki_dir) {
            return Err(
                "opcua_server: secure security_policies need certificate and private_key paths (or pki_dir)".into()
            );
        }
        if non_empty(&self.pki_dir) && non_empty(&self.trusted_certs_dir) {
            return Err("opcua_server: set pki_dir or trusted_certs_dir, not both (pki_dir has trusted/)".into());
        }
        if non_empty(&self.username_env) != non_empty(&self.password_env) {
            return Err("opcua_server: set both username_env and password_env, or neither".into());
        }
        if self.x509_users && !(non_empty(&self.pki_dir) && secure) {
            return Err("opcua_server: x509_users needs pki_dir (users/) and a Sign or SignAndEncrypt policy".into());
        }
        for role in self.write_roles() {
            super::roles::check_name(role).map_err(|e| format!("opcua_server: the write role {role:?}: {e}"))?;
        }
        if !self.x509_write_roles.is_empty() && !self.x509_users {
            return Err("opcua_server: x509_write_roles needs x509_users: true".into());
        }
        if self.write_roles().next().is_some() && !self.security_policies.iter().any(|p| p.ends_with("_SignAndEncrypt"))
        {
            return Err("opcua_server: a write role needs a SignAndEncrypt policy in security_policies: nothing is \
                        written over a connection that is not encrypted"
                .into());
        }
        if self.update_ms < 10 {
            return Err("opcua_server.update_ms must be >= 10".into());
        }
        for (name, value) in [
            ("max_sessions", self.max_sessions),
            ("max_subscriptions_per_session", self.max_subscriptions_per_session),
            ("max_monitored_items", self.max_monitored_items),
            ("max_references_per_browse", self.max_references_per_browse),
            ("max_monitored_items_per_subscription", self.max_monitored_items_per_subscription),
            ("max_queued_notifications", self.max_queued_notifications),
            ("max_session_timeout_s", self.max_session_timeout_s),
        ] {
            if value < 1 {
                return Err(format!("opcua_server.{name} must be >= 1"));
            }
        }
        for (name, value, hi) in [
            ("max_queue_size", self.max_queue_size, 100),
            ("max_notifications_per_publish", self.max_notifications_per_publish, 65_536),
        ] {
            if !(1..=hi).contains(&value) {
                return Err(format!("opcua_server.{name} must be between 1 and {hi}"));
            }
        }
        for (name, value) in [
            ("min_publishing_interval_ms", self.min_publishing_interval_ms),
            ("min_sampling_interval_ms", self.min_sampling_interval_ms),
        ] {
            if value < 0 {
                return Err(format!("opcua_server.{name} must be >= 0"));
            }
        }
        if self.security_policies.iter().any(|p| p == "None")
            && !self.allow_insecure_remote
            && !is_loopback_host(&self.endpoint_host())
        {
            return Err(format!(
                "opcua_server: security policy None on {} would serve plaintext beyond this computer: offer only \
                 Sign/SignAndEncrypt policies, bind to 127.0.0.1, or set allow_insecure_remote: true",
                py_repr_str(&self.endpoint)
            ));
        }
        if self.enabled
            && !self.anonymous
            && !non_empty(&self.username_env)
            && self.users.is_empty()
            && !self.x509_users
        {
            return Err("opcua_server: anonymous is off and no user is configured: set username_env/password_env, \
                        users, x509_users, or anonymous: true"
                .into());
        }
        Ok(())
    }

    /// The roles that users of this server write with.
    pub fn write_roles(&self) -> impl Iterator<Item = &str> {
        self.users
            .iter()
            .filter_map(|user| user.write_role.as_deref())
            .chain(self.x509_write_roles.values().map(String::as_str))
    }

    /// Host part of `endpoint` (`opc.tcp://host:port/path`), without the brackets of an IPv6 address.
    pub fn endpoint_host(&self) -> String {
        let rest = self.endpoint.strip_prefix("opc.tcp://").unwrap_or(&self.endpoint);
        let rest = rest.split('/').next().unwrap_or("");
        if let Some(inner) = rest.strip_prefix('[') {
            return inner.split(']').next().unwrap_or("").to_string();
        }
        if rest.matches(':').count() == 1 {
            rest.rsplit_once(':').map(|(h, _)| h).unwrap_or(rest).to_string()
        } else {
            rest.to_string()
        }
    }
}

/// `localhost` or a loopback IP (all of 127/8, ::1).
fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn d_instance() -> String {
    "opentag-1".into()
}
fn d_log_level() -> String {
    "INFO".into()
}
fn d_stats() -> f64 {
    300.0
}
// --- sparkplug (#51) ---------------------------------------------------------------------------

/// Sparkplug ids are non-empty UTF-8 without `+`, `/`, `#` (spec 4.1.1) or NUL.
pub fn sparkplug_id_error(what: &str, ident: &str) -> Option<String> {
    if ident.is_empty() {
        return Some(format!("sparkplug: {what} must not be empty"));
    }
    ident.chars().find(|c| matches!(c, '+' | '/' | '#' | '\0')).map(|c| {
        format!(
            "sparkplug: {what} {} contains the reserved character {}",
            py_repr_str(ident),
            py_repr_str(&c.to_string())
        )
    })
}

fn d_group_id() -> String {
    "opentag".into()
}
/// The file of Sparkplug's outbox before SAF-19; adopted when `sparkplug.outbox` is not set (D-407).
pub const SPARKPLUG_LEGACY_OUTBOX: &str = "data/sparkplug-outbox.sqlite";
fn d_sp_outbox_max() -> i64 {
    64 * 1024 * 1024
}
/// A guess (D-642): the right rate is whatever the primary host can consume.
fn d_sp_replay_rate() -> i64 {
    1000
}
/// The most `sparkplug.replay_rate` may be.
pub const SPARKPLUG_REPLAY_RATE_MAX: i64 = 100_000;

/// `sparkplug` of `node.yaml`: the Sparkplug B 3.0 edge node (#51), served by `engine/north/sparkplug` on its own
/// connection to the `mqtt` broker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SparkplugCfg {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "d_group_id")]
    pub group_id: String,
    #[serde(default)]
    pub edge_node_id: Option<String>,
    #[serde(default)]
    pub primary_host_id: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub devices: IndexMap<String, String>,
    /// Unset: `<saf.dir>/sparkplug.sqlite` (SAF-19); an old `data/sparkplug-outbox.sqlite` is moved there at start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbox: Option<String>,
    #[serde(default = "d_sp_outbox_max")]
    pub outbox_max_bytes: i64,
    /// Messages per second the held history is handed to the broker connection after the births (D-641, D-642);
    /// 0 is unlimited. The default is a guess: the right value is what the primary host can consume.
    #[serde(default = "d_sp_replay_rate")]
    pub replay_rate: i64,
}

impl Default for SparkplugCfg {
    fn default() -> Self {
        d_obj()
    }
}

impl SparkplugCfg {
    /// Sparkplug's outbox file: `outbox` when set, else `<saf.dir>/sparkplug.sqlite`.
    pub fn outbox_path(&self, saf: &SafCfg) -> std::path::PathBuf {
        match &self.outbox {
            Some(p) => p.into(),
            None => saf.agent_path("sparkplug"),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let ids = [
            ("group_id", Some(&self.group_id)),
            ("edge_node_id", self.edge_node_id.as_ref()),
            ("primary_host_id", self.primary_host_id.as_ref()),
        ];
        for (what, ident) in ids {
            if let Some(err) = ident.and_then(|i| sparkplug_id_error(what, i)) {
                return Err(err);
            }
        }
        for (dev, ident) in &self.devices {
            if let Some(err) = sparkplug_id_error(&format!("device id for {}", py_repr_str(dev)), ident) {
                return Err(err);
            }
        }
        let unique: std::collections::HashSet<&String> = self.devices.values().collect();
        if unique.len() != self.devices.len() {
            return Err("sparkplug: two devices map to the same Sparkplug device id".into());
        }
        if self.outbox_max_bytes < 1 {
            return Err("sparkplug: outbox_max_bytes must be >= 1".into());
        }
        if !(0..=SPARKPLUG_REPLAY_RATE_MAX).contains(&self.replay_rate) {
            return Err(format!(
                "sparkplug: replay_rate must be between 0 and {SPARKPLUG_REPLAY_RATE_MAX} (0: unlimited)"
            ));
        }
        if self.outbox.as_deref().is_some_and(|p| p.trim().is_empty() || p.contains('\0')) {
            return Err("sparkplug: outbox must be a file path".into());
        }
        Ok(())
    }

    /// The Sparkplug device id of an opentag device: `devices`, else `<channel>.<device>`.
    pub fn device_id(&self, device: &Device) -> String {
        self.devices.get(&device.id).cloned().unwrap_or_else(|| format!("{}.{}", device.channel, device.name))
    }
}

fn d_obj<T: for<'de> Deserialize<'de>>() -> T {
    serde_json::from_value(Json::Object(Map::new())).expect("all fields have defaults")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PollerConfig {
    #[serde(default = "d_instance")]
    pub instance: String,
    #[serde(default = "d_log_level")]
    pub log_level: String,
    #[serde(default = "d_stats")]
    pub stats_interval_s: f64,
    /// Who has the next turn among the channels of a `serialization_group` (D-768).
    #[serde(default, skip_serializing_if = "SerializationMode::is_default")]
    pub serialization_mode: SerializationMode,
    #[serde(default = "d_obj")]
    pub mqtt: MqttCfg,
    #[serde(default = "d_obj")]
    pub saf: SafCfg,
    #[serde(default = "d_obj")]
    pub api: ApiCfg,
    #[serde(default = "d_obj")]
    pub payload: PayloadCfg,
    #[serde(default = "d_obj")]
    pub defaults: DeviceDefaults,
    #[serde(default = "d_obj")]
    pub check: CheckCfg,
    #[serde(default = "d_obj")]
    pub opcua_server: OpcUaServerCfg,
    /// #51: served by `engine/north/sparkplug`.
    #[serde(default = "d_obj")]
    pub sparkplug: SparkplugCfg,
    /// RFC 0002: the node's write switches. Off by default; left out of the serialized file while default.
    #[serde(default, skip_serializing_if = "super::grants::WritesCfg::is_default")]
    pub writes: super::grants::WritesCfg,
    /// RFC 0006: named connections that streams send to (per node, never in the project).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub connections: std::collections::BTreeMap<String, super::streams::ConnectionCfg>,
    /// RFC 0006: the master switch and limits of user streams.
    #[serde(default, skip_serializing_if = "super::streams::StreamsNodeCfg::is_default")]
    pub streams: super::streams::StreamsNodeCfg,
    /// docs/spec/alarms.md: where alarm state is kept and whether alarms go to MQTT.
    #[serde(default, skip_serializing_if = "super::alarms::AlarmsNodeCfg::is_default")]
    pub alarms: super::alarms::AlarmsNodeCfg,
    /// docs/spec/derived-tags.md section 2.4: where totalizers keep their totals.
    #[serde(default, skip_serializing_if = "super::derived::DerivedNodeCfg::is_default")]
    pub derived: super::derived::DerivedNodeCfg,
    /// docs/spec/data-logger.md: the destinations log groups may write to (per node, never in the project).
    #[serde(default, skip_serializing_if = "super::logger::LoggerNodeCfg::is_default")]
    pub logger: super::logger::LoggerNodeCfg,
    /// The tag store as a Modbus TCP slave (north, read-only): `engine/north/modbus`. Off by default.
    #[serde(default, skip_serializing_if = "super::modbus_server::ModbusServerCfg::is_default")]
    pub modbus_server: super::modbus_server::ModbusServerCfg,
    /// The tag store as an IEC 60870-5-104 controlled station (north, read-only): `engine/north/iec104`. Off by default.
    #[serde(default, skip_serializing_if = "super::iec104_server::Iec104ServerCfg::is_default")]
    pub iec104_server: super::iec104_server::Iec104ServerCfg,
    /// The tag store as a DNP3 outstation (north, read-only): `engine/north/dnp3`. Off by default.
    #[serde(default, skip_serializing_if = "super::dnp3_server::Dnp3ServerCfg::is_default")]
    pub dnp3_server: super::dnp3_server::Dnp3ServerCfg,
    /// RFC 0003: this node's place in an active and standby pair. Off by default.
    #[serde(default, skip_serializing_if = "super::redundancy::RedundancyCfg::is_default")]
    pub redundancy: super::redundancy::RedundancyCfg,
    /// D-782: the threads of the runtime. A restart applies it.
    #[serde(default, skip_serializing_if = "RuntimeCfg::is_default")]
    pub runtime: RuntimeCfg,
}

impl Default for PollerConfig {
    fn default() -> Self {
        d_obj()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_python_models() {
        let p = PollerConfig::default();
        assert_eq!(p.instance, "opentag-1");
        assert_eq!(p.mqtt.port, 1883);
        assert_eq!(p.mqtt.password_env.as_deref(), Some("OPENTAG_MQTT_PASSWORD"));
        assert_eq!(p.saf.max_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(p.api.bind, "127.0.0.1");
        assert_eq!(p.payload.timezone, "Asia/Kolkata");
        assert_eq!(p.defaults.retries, 2);
        assert_eq!(p.check.est_rtt_ms, 60.0);
        assert_eq!(p.mqtt.topic_prefix, "opentag");
    }

    /// Every copy of a device holds a `Tag` per tag (the loaded project, the plan, the published set): the size of one
    /// is what a node of a million tags pays, three times over. `scale` and `write` are boxed for that (D-632); this
    /// fails when a field is added to `Tag` that makes it grow again, so that whoever does so thinks of the million.
    #[test]
    fn a_tag_is_small_and_the_boxed_fields_are_the_same_json() {
        assert!(std::mem::size_of::<Tag>() <= 144, "a Tag is {} bytes", std::mem::size_of::<Tag>());
        let json = serde_json::json!({
            "name": "T", "address": "400001", "dtype": "float32",
            "scale": {"type": "linear", "raw_lo": 0.0, "raw_hi": 10.0, "eng_lo": 0.0, "eng_hi": 100.0,
                      "clamp_lo": false, "clamp_hi": false, "negate": false, "units": "%"},
            "write": {"roles": ["operator"], "interfaces": ["rest"], "min": 0.0, "max": 100.0, "max_per_minute": 6,
                      "confirm": "none"}
        });
        let t: Tag = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(t.scale.as_ref().unwrap().eng_hi, 100.0);
        assert_eq!(t.write.as_ref().unwrap().max, Some(100.0));
        let back = serde_json::to_value(&t).unwrap();
        assert_eq!(back["scale"]["eng_hi"], 100.0);
        assert_eq!(back["write"]["roles"], serde_json::json!(["operator"]));
        assert_eq!(serde_json::from_value::<Tag>(back).unwrap(), t);
        // absent stays absent (the write grant is left out of the file, the scale is null as it always was)
        let plain = serde_json::to_value(Tag::new("P", "1", DType::Int16)).unwrap();
        assert!(plain.get("write").is_none() && plain["scale"].is_null());
    }

    #[test]
    fn an_array_tag_is_part_of_the_tag_model_and_checked_at_load() {
        // D-471: the field round-trips and is left out of a single value's JSON
        let t: Tag = serde_json::from_value(serde_json::json!(
            {"name": "GRID", "address": "400001", "dtype": "int16", "array": [2, 3]}
        ))
        .unwrap();
        assert_eq!(t.array, Some(vec![2, 3]));
        assert_eq!(serde_json::to_value(&t).unwrap()["array"], serde_json::json!([2, 3]));
        assert!(serde_json::to_value(Tag::new("ONE", "400001", DType::Int16)).unwrap().get("array").is_none());
        let dev = |driver: &str, tag: Tag| Device::new("S/P", "S", "P", driver, "192.0.2.1", 502, vec![tag]);
        let shaped =
            |address: &str, dims: &[u32]| Tag { array: Some(dims.to_vec()), ..Tag::new("T", address, DType::Int16) };
        assert!(dev("modbus_tcp", shaped("400001", &[4])).validate().is_ok());
        assert!(dev("modbus_tcp", shaped("400001[4]", &[4])).validate().is_ok());
        assert!(dev("simulator", shaped("CONST(1)", &[2, 2])).validate().is_ok());
        let e = dev("modbus_tcp", shaped("400001[4]", &[5])).validate().unwrap_err();
        assert!(e.contains("S/P: tag 'T': array [5] and the address \"400001[4]\" disagree"), "{e}");
        let e = dev("snmp", shaped("1.3.6.1.2.1.1.3.0", &[4])).validate().unwrap_err();
        assert!(e.contains("S/P: tag 'T': array [4]: the snmp driver reads single values only"), "{e}");
        let e = dev("modbus_tcp", shaped("400001", &[0])).validate().unwrap_err();
        assert!(e.contains("a dimension is at least 1"), "{e}");
    }

    #[test]
    fn topic_prefix_validation_matches_python() {
        let cfg = |p: &str| MqttCfg { topic_prefix: p.into(), ..Default::default() };
        for ok in ["acme", "acme/plant-1", "Plant_7", "a/b/c", "site.east"] {
            assert!(cfg(ok).validate().is_ok(), "{ok}");
        }
        for bad in ["", "/", "/acme", "acme/", "acme//plant", "acme/+", "#", "acme/#", "$SYS", "$acme/x", "a\0b", "  "]
        {
            let e = cfg(bad).validate().unwrap_err();
            assert!(e.contains("topic_prefix"), "{bad:?}: {e}");
        }
        assert_eq!(
            cfg("a//b").validate().unwrap_err(),
            "topic_prefix 'a//b' must not start or end with '/' or contain '//'"
        );
    }

    #[test]
    fn max_inflight_defaults_to_64_and_stays_between_1_and_1024() {
        assert_eq!(MqttCfg::default().max_inflight, 64);
        let cfg = |n: i64| MqttCfg { max_inflight: n, ..Default::default() };
        for ok in [1, 32, 64, 100, 1024] {
            assert!(cfg(ok).validate().is_ok(), "{ok}");
        }
        for bad in [-1, 0, 1025, 65535] {
            let e = cfg(bad).validate().unwrap_err();
            assert_eq!(e, format!("max_inflight {bad} must be between 1 and 1024"));
        }
        let parsed: MqttCfg = serde_json::from_value(serde_json::json!({"max_inflight": 100})).unwrap();
        assert_eq!(parsed.max_inflight, 100);
        assert!(serde_json::from_value::<MqttCfg>(serde_json::json!({"max_inflight": "many"})).is_err());
    }

    #[test]
    fn api_tokens_match_python() {
        let api = |v: Json| serde_json::from_value::<ApiCfg>(v).unwrap();
        let a = api(serde_json::json!({"tokens": [
            {"name": "ops", "role": "admin", "token_env": "OPS_TOKEN"},
            {"name": "screen", "token_env": "SCREEN_TOKEN"},
        ], "cors_origins": ["tauri://localhost"]}));
        assert!(a.validate().is_ok());
        assert_eq!((a.tokens[0].role, a.tokens[1].role), (Role::Admin, Role::Viewer));
        let op = api(serde_json::json!({"tokens": [{"name": "op", "role": "operator", "token_env": "OP_TOKEN"}]}));
        assert_eq!((op.tokens[0].role, op.tokens[0].role.as_str()), (Role::Operator, "operator"));
        assert_eq!(a.audit_log, "data/audit.jsonl");
        let dup = api(serde_json::json!({"tokens": [
            {"name": "b", "token_env": "X"}, {"name": "a", "token_env": "Y"},
            {"name": "b", "token_env": "Z"}, {"name": "a", "token_env": "W"},
        ]}));
        assert_eq!(dup.validate().unwrap_err(), "api.tokens: duplicate names ['a', 'b']");
        let reserved = api(serde_json::json!({"tokens": [{"name": "default", "token_env": "X"}]}));
        assert_eq!(reserved.validate().unwrap_err(), "api.tokens: the name 'default' is reserved for api.token_env");
        let empty = api(serde_json::json!({"tokens": [{"name": "", "token_env": "X"}]}));
        assert_eq!(empty.validate().unwrap_err(), "tokens.0.name: String should have at least 1 character");
        assert!(serde_json::from_value::<ApiCfg>(
            serde_json::json!({"tokens": [{"name": "x", "token_env": "X", "role": "root"}]})
        )
        .is_err());
    }

    #[test]
    fn the_accounts_are_beside_node_yaml_and_managed_over_the_api_unless_it_says_otherwise() {
        let api = |v: Json| serde_json::from_value::<ApiCfg>(v).unwrap();
        let plain = api(serde_json::json!({}));
        assert_eq!((plain.users_file, plain.manage_users), (None, ManageUsers::Api));
        let set = api(serde_json::json!({"users_file": "state/users.json", "manage_users": "command_line"}));
        assert!(set.validate().is_ok());
        assert_eq!((set.users_file.as_deref(), set.manage_users), (Some("state/users.json"), ManageUsers::CommandLine));
        for bad in ["", "  ", "..", "/", "state/..", "a\0b"] {
            let e = api(serde_json::json!({"users_file": bad})).validate().unwrap_err();
            assert_eq!(e, "users_file: must be the path of a file", "{bad:?}");
        }
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let err = serde_json::from_value::<PollerConfig>(serde_json::json!({"mqtt": {"hots": "x"}}));
        assert!(err.is_err());
    }

    #[test]
    fn scale_matches_python() {
        let s = Scale { raw_lo: 0.0, raw_hi: 10.0, eng_lo: 0.0, eng_hi: 100.0, ..Default::default() };
        assert_eq!(s.apply(5.0).unwrap(), 50.0);
        let sq = Scale { kind: ScaleType::Sqrt, raw_hi: 100.0, eng_hi: 10.0, ..Default::default() };
        assert_eq!(sq.apply(25.0).unwrap(), 5.0);
        assert_eq!(sq.apply(-1.0).unwrap(), 0.0);
        let c = Scale { clamp_hi: true, negate: true, ..Default::default() };
        assert_eq!(c.apply(2000.0).unwrap(), -1000.0);
        assert!(Scale { raw_hi: 0.0, ..Default::default() }.apply(1.0).is_err());
    }

    #[test]
    fn rate_groups_and_effective_rate() {
        let mut d = Device::new(
            "S/D",
            "S",
            "D",
            "modbus_tcp",
            "192.0.2.1",
            502,
            vec![
                Tag { scan_ms: Some(100), ..Tag::new("A", "400001", DType::Uint16) },
                Tag { scan_ms: Some(0), ..Tag::new("B", "400002", DType::Uint16) },
                Tag { scan_ms: Some(5000), ..Tag::new("C", "400003", DType::Uint16) },
                Tag { enabled: false, ..Tag::new("D", "400004", DType::Uint16) },
            ],
        );
        d.min_scan_ms = 1000;
        d.scan_ms = 2000;
        let groups: Vec<(i64, Vec<String>)> =
            d.rate_groups().into_iter().map(|(r, t)| (r, t.iter().map(|t| t.name.clone()).collect())).collect();
        assert_eq!(
            groups,
            vec![(1000, vec!["A".to_string()]), (2000, vec!["B".to_string()]), (5000, vec!["C".to_string()]),]
        );
    }

    #[test]
    fn duplicate_tag_names() {
        let d = Device::new(
            "S/D",
            "S",
            "D",
            "modbus_tcp",
            "h",
            1,
            vec![Tag::new("A", "400001", DType::Uint16), Tag::new("A", "400002", DType::Uint16)],
        );
        assert_eq!(d.validate().unwrap_err(), "S/D: duplicate tag names ['A']");
    }
}
