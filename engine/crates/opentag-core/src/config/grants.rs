//! Write grants (RFC 0002 §4, `docs/plan/writes-phase1-design.md` §3): the `write` block of a tag and the `writes`
//! block of a device in a project, and the node's `writes` section. This is **schema and validation only**, and in every
//! build, so a project that carries grants loads the same without the `writes` feature, which the write path
//! (`crate::writes`) needs (the load then adds one warning per grant, see [`grant_warnings`]). A grant is made by a person, for one tag
//! at a time: an admin through [`grant_edit`](super::grant_edit) (the web UI, D-757) or somebody who edits `project.json` on the node.
//! An import never makes one, and every other change of the API refuses to add, change or drop one, except by deleting the tag or
//! the device that has it (§14.2).
//!
//! Rules that need the driver or the node are checked where both are known (`finalize_project`):
//! the interfaces of a grant against the node's `writes.interfaces`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};

use super::models::{Channel, DType, Device, ScaleType, Tag};

/// Drivers that implement the `Writer` capability (the simulator is the test double): Modbus TCP and Logix from phase 1,
/// Modbus RTU, MELSEC MC and S7 from phase 3 (D-590, D-591, D-592, D-758). A grant on any other driver is refused. Keep in step with the
/// `Writer` implementations (`opentag-drivers/tests/writers.rs` fails when they disagree).
pub const WRITE_DRIVERS: &[&str] = &["modbus_tcp", "modbus_rtu", "ab_logix", "melsec_mc", "s7", "simulator"];
/// Interfaces a grant may name (RFC 0002 §9). `rest` and `opcua_server` take writes: the other names are accepted and nothing
/// serves them.
pub const WRITE_INTERFACES: &[&str] = &["rest", "opcua_server", "modbus_server", "dnp3", "iec104", "sparkplug"];
/// The interfaces that can hold a request for confirmation.
const CONFIRMING_INTERFACES: &[&str] = &["rest"];
const MAX_PER_MINUTE_LIMIT: i64 = 600;
const MAX_LABELS: usize = 200;
const MAX_LABEL_CHARS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confirm {
    None,
    /// The default: the safest value that still allows a write.
    #[default]
    Single,
    TwoPerson,
}

/// The `write` block of a tag. No wildcard form exists: there is no way to name several tags.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TagWrite {
    pub roles: Vec<String>,
    pub interfaces: Vec<String>,
    /// Engineering units, inclusive; required for numbers.
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    /// Largest change from the current good value per write.
    #[serde(default)]
    pub max_step: Option<f64>,
    /// Required for a string without `allowed`.
    #[serde(default)]
    pub max_length: Option<i64>,
    #[serde(default)]
    pub allowed: Option<Vec<Json>>,
    /// What a value is called for the person who writes it (`1` is "Auto"). A name allows nothing: that is `allowed`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<ValueLabel>,
    #[serde(default = "d_per_minute")]
    pub max_per_minute: i64,
    #[serde(default)]
    pub confirm: Confirm,
    /// `TAG == value` or `TAG != value`, joined with `&&`, on tags of the same device.
    #[serde(default)]
    pub interlocks: Vec<String>,
    #[serde(default)]
    pub maintenance_only: bool,
    #[serde(default = "d_true")]
    pub read_back: bool,
}

fn d_per_minute() -> i64 {
    6
}

fn d_true() -> bool {
    true
}

/// The name of one value of a tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueLabel {
    pub value: Json,
    pub label: String,
}

/// Who may make a tag writable, change its rules, or switch the writes of a device on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManageGrants {
    /// An admin, in the web UI or through the API, while `writes.enabled` is on.
    #[default]
    Api,
    /// Only somebody who can edit `project.json` on the node.
    File,
}

/// The `writes` block of a device: the device-level switch and the pinned identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceWrites {
    #[serde(default)]
    pub enabled: bool,
    /// The pinned identity (an object the driver's identity answer is compared with), or the string
    /// `"none"` for a protocol that has no identity. Required when `enabled`.
    #[serde(default)]
    pub identity: Option<Json>,
}

/// The `writes` section of `node.yaml`: per node, never part of the project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WritesCfg {
    /// The master switch. Default false.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub interfaces: Vec<String>,
    #[serde(default)]
    pub manage_grants: ManageGrants,
    #[serde(default = "d_retention")]
    pub audit_retention_days: i64,
    #[serde(default = "d_window")]
    pub maintenance_max_hours: i64,
    #[serde(default)]
    pub limits: WriteLimits,
    #[serde(default = "d_confirm_ttl")]
    pub confirm_ttl_s: i64,
    #[serde(default = "d_two_person_ttl")]
    pub two_person_ttl_s: i64,
    #[serde(default = "d_idempotency")]
    pub idempotency_hours: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteLimits {
    #[serde(default = "d_dev_min")]
    pub per_device_per_min: i64,
    #[serde(default = "d_princ_min")]
    pub per_principal_per_min: i64,
    #[serde(default = "d_node_min")]
    pub per_node_per_min: i64,
    #[serde(default = "d_refusals")]
    pub refusals_before_suspension: i64,
    #[serde(default = "d_suspension")]
    pub suspension_minutes: i64,
}

fn d_retention() -> i64 {
    365
}
fn d_window() -> i64 {
    8
}
fn d_confirm_ttl() -> i64 {
    60
}
fn d_two_person_ttl() -> i64 {
    300
}
fn d_idempotency() -> i64 {
    24
}
fn d_dev_min() -> i64 {
    60
}
fn d_princ_min() -> i64 {
    30
}
fn d_node_min() -> i64 {
    300
}
fn d_refusals() -> i64 {
    20
}
fn d_suspension() -> i64 {
    10
}

impl WriteLimits {
    /// The same limits when this many writes that are not counted yet go first.
    pub fn with_room_for(&self, to_the_device: i64, all: i64) -> Self {
        Self {
            per_device_per_min: self.per_device_per_min - to_the_device,
            per_principal_per_min: self.per_principal_per_min - all,
            per_node_per_min: self.per_node_per_min - all,
            ..self.clone()
        }
    }
}

impl Default for WriteLimits {
    fn default() -> Self {
        Self {
            per_device_per_min: d_dev_min(),
            per_principal_per_min: d_princ_min(),
            per_node_per_min: d_node_min(),
            refusals_before_suspension: d_refusals(),
            suspension_minutes: d_suspension(),
        }
    }
}

impl Default for WritesCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            interfaces: Vec::new(),
            manage_grants: ManageGrants::default(),
            audit_retention_days: d_retention(),
            maintenance_max_hours: d_window(),
            limits: WriteLimits::default(),
            confirm_ttl_s: d_confirm_ttl(),
            two_person_ttl_s: d_two_person_ttl(),
            idempotency_hours: d_idempotency(),
        }
    }
}

impl WritesCfg {
    /// Left out of a serialized node file while it is the default, so files and API answers of nodes
    /// that never heard of writes stay byte for byte what they were.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        let bad = |what: &str, v: i64, rule: &str| Err(format!("writes.{what}: {rule} (got {v})"));
        if self.audit_retention_days < 365 {
            return bad("audit_retention_days", self.audit_retention_days, "must be at least 365 (RFC 0002 §11)");
        }
        if !(1..=8).contains(&self.maintenance_max_hours) {
            return bad("maintenance_max_hours", self.maintenance_max_hours, "must be 1 to 8 (RFC 0002 §8)");
        }
        for (name, v) in [
            ("limits.per_device_per_min", self.limits.per_device_per_min),
            ("limits.per_principal_per_min", self.limits.per_principal_per_min),
            ("limits.per_node_per_min", self.limits.per_node_per_min),
            ("limits.refusals_before_suspension", self.limits.refusals_before_suspension),
            ("limits.suspension_minutes", self.limits.suspension_minutes),
            ("confirm_ttl_s", self.confirm_ttl_s),
            ("two_person_ttl_s", self.two_person_ttl_s),
            ("idempotency_hours", self.idempotency_hours),
        ] {
            if v < 1 {
                return bad(name, v, "must be at least 1");
            }
        }
        if self.confirm_ttl_s > 300 {
            return bad("confirm_ttl_s", self.confirm_ttl_s, "must be at most 300");
        }
        if self.two_person_ttl_s > 900 {
            return bad("two_person_ttl_s", self.two_person_ttl_s, "must be at most 900");
        }
        let mut seen = std::collections::HashSet::new();
        for i in &self.interfaces {
            if !WRITE_INTERFACES.contains(&i.as_str()) {
                return Err(format!(
                    "writes.interfaces: unknown interface {i:?}, one of {}",
                    WRITE_INTERFACES.join(", ")
                ));
            }
            if !seen.insert(i) {
                return Err(format!("writes.interfaces: {i:?} listed twice"));
            }
        }
        if self.enabled && self.interfaces.is_empty() {
            return Err("writes.enabled needs at least one interface in writes.interfaces".into());
        }
        Ok(())
    }
}

fn is_number(dtype: DType) -> bool {
    !matches!(dtype, DType::Bool | DType::String)
}

/// Why a tag of `dtype` can never be written, `None` for the dtypes the write path knows. The dtypes D-470 added are
/// read-only: no write encoding exists for them and none is added.
pub fn dtype_write_refusal(dtype: DType) -> Option<String> {
    matches!(dtype, DType::Int8 | DType::Uint8 | DType::Bcd16 | DType::Bcd32 | DType::Date).then(|| {
        format!(
            "a {} tag is read-only: writes take bool, string, 16, 32 and 64 bit integer and float tags",
            dtype.as_str()
        )
    })
}

/// One interlock term parsed: the tag it reads and the operator and value it compares with.
pub struct Term<'a> {
    pub tag: &'a str,
    pub equal: bool,
    pub value: Json,
}

/// `A == true && B != 3`: the tag names, operators and values (`true`, `false`, a number or a quoted
/// string), or what is wrong with the text.
pub fn parse_interlock(text: &str) -> Result<Vec<Term<'_>>, String> {
    let mut out = Vec::new();
    for part in text.split("&&") {
        let part = part.trim();
        let (tag, equal, rhs) = if let Some((l, r)) = part.split_once("==") {
            (l.trim(), true, r.trim())
        } else if let Some((l, r)) = part.split_once("!=") {
            (l.trim(), false, r.trim())
        } else {
            return Err(format!("{text:?}: each term is `TAG == value` or `TAG != value`, joined with `&&`"));
        };
        if tag.is_empty() || rhs.is_empty() {
            return Err(format!("{text:?}: a term needs a tag and a value"));
        }
        let value = match rhs {
            "true" => Json::Bool(true),
            "false" => Json::Bool(false),
            s if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') => Json::String(s[1..s.len() - 1].to_string()),
            s => match s.parse::<f64>() {
                Ok(n) if n.is_finite() => serde_json::Number::from_f64(n).map_or(Json::Null, Json::Number),
                _ => return Err(format!("{text:?}: value {s:?} is not true, false, a number or a \"quoted string\"")),
            },
        };
        out.push(Term { tag, equal, value });
    }
    Ok(out)
}

fn tag_problem(dev: &Device, tag: &Tag, w: &TagWrite) -> Result<(), String> {
    let at = |m: String| Err(format!("{}#{}: write: {m}", dev.id, tag.name));
    if !tag.enabled {
        return at("only an enabled tag can be written".into());
    }
    if !WRITE_DRIVERS.contains(&dev.driver.as_str()) {
        return at(format!(
            "driver {:?} has no write support (drivers that can be written: {})",
            dev.driver,
            WRITE_DRIVERS.join(", ")
        ));
    }
    if let Some(why) = dtype_write_refusal(tag.dtype) {
        return at(why);
    }
    // D-471: an array tag is read-only, whether the shape is in the `array` field or in the address
    if let Ok(Some(dims)) = super::arrays::tag_dims(&dev.driver, tag) {
        return at(format!("an array tag {dims:?} is read-only: a write grant needs a tag with a single value"));
    }
    if w.roles.is_empty() {
        return at("roles must list at least one role".into());
    }
    for r in &w.roles {
        // the roles of the node are not known here; one that nobody has lets nobody write
        if r == super::Role::Viewer.as_str() {
            return at("the role viewer reads only, so no grant can list it".into());
        }
        if let Err(why) = super::roles::check_name(r) {
            return at(format!("the role {r:?}: {why}"));
        }
    }
    if w.interfaces.is_empty() {
        return at("interfaces must list at least one interface".into());
    }
    for i in &w.interfaces {
        if !WRITE_INTERFACES.contains(&i.as_str()) {
            return at(format!("unknown interface {i:?}, one of {}", WRITE_INTERFACES.join(", ")));
        }
        if w.confirm == Confirm::TwoPerson && !CONFIRMING_INTERFACES.contains(&i.as_str()) {
            return at(format!(
                "confirm two_person cannot be offered through {i:?}: it cannot hold a write for confirmation"
            ));
        }
    }
    if w.max_per_minute < 1 || w.max_per_minute > MAX_PER_MINUTE_LIMIT {
        return at(format!("max_per_minute must be 1 to {MAX_PER_MINUTE_LIMIT} (got {})", w.max_per_minute));
    }
    if let Some(s) = &tag.scale {
        if s.kind == ScaleType::Sqrt {
            return at("a square-root scale cannot be inverted uniquely".into());
        }
        if s.raw_hi == s.raw_lo || s.eng_hi == s.eng_lo {
            return at("the scale has an empty range and cannot be inverted".into());
        }
    }
    match tag.dtype {
        DType::Bool => {
            if w.min.is_some() || w.max.is_some() || w.max_step.is_some() {
                return at("min, max and max_step do not apply to a bool".into());
            }
        }
        DType::String => {
            if w.min.is_some() || w.max.is_some() || w.max_step.is_some() {
                return at("min, max and max_step do not apply to a string".into());
            }
            match (&w.allowed, w.max_length) {
                (None, None) => return at("a string needs max_length or allowed".into()),
                (_, Some(n)) if n < 1 => return at(format!("max_length must be at least 1 (got {n})")),
                _ => {}
            }
        }
        dt => {
            let (Some(min), Some(max)) = (w.min, w.max) else {
                return at("a number needs min and max".into());
            };
            if !min.is_finite() || !max.is_finite() || min > max {
                return at(format!("min {min} and max {max} must be finite with min <= max"));
            }
            if let Some((lo, hi)) = dt.int_range().map(|(lo, hi)| (lo as f64, hi as f64)) {
                // for an integer the range is checked on the scaled side by the pipeline; unscaled it must fit
                if tag.scale.is_none() && (min < lo || max > hi) {
                    return at(format!("min and max must lie within the {} range {lo} to {hi}", dt.as_str()));
                }
            }
            if let Some(step) = w.max_step {
                if !step.is_finite() || step <= 0.0 {
                    return at(format!("max_step must be a positive number (got {step})"));
                }
            }
            if w.max_length.is_some() {
                return at("max_length applies to a string only".into());
            }
            if is_number(dt) {
                for v in w.allowed.iter().flatten() {
                    match v.as_f64() {
                        Some(n) if n >= min && n <= max => {}
                        _ => return at(format!("allowed value {v} is not a number within min and max")),
                    }
                }
            }
        }
    }
    if let Some(allowed) = &w.allowed {
        if allowed.is_empty() {
            return at("allowed must not be empty when given".into());
        }
        if let Some(v) = allowed.iter().find(|v| !fits(tag.dtype, v)) {
            return at(format!("allowed value {v} does not match dtype {}", tag.dtype.as_str()));
        }
    }
    labels_problem(tag, w).or_else(at)?;
    for text in &w.interlocks {
        for term in parse_interlock(text).or_else(|e| at(e).map(|()| Vec::new()))? {
            if term.tag == tag.name {
                return at(format!("interlock {text:?} reads the tag it protects"));
            }
            if !dev.tags.iter().any(|t| t.name == term.tag) {
                return at(format!("interlock {text:?}: device {} has no tag {:?}", dev.id, term.tag));
            }
        }
    }
    Ok(())
}

/// Is it a value of this dtype, as JSON has them?
fn fits(dtype: DType, v: &Json) -> bool {
    match dtype {
        DType::Bool => v.is_boolean(),
        DType::String => v.is_string(),
        _ => v.is_number(),
    }
}

/// `1` and `1.0` are one value.
fn same_value(a: &Json, b: &Json) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

/// Each label names a value that can be written, and neither a value nor a name is there twice: a person who picks a name must
/// get the one value it stands for.
fn labels_problem(tag: &Tag, w: &TagWrite) -> Result<(), String> {
    if w.labels.len() > MAX_LABELS {
        return Err(format!("at most {MAX_LABELS} labels (got {})", w.labels.len()));
    }
    for (i, ValueLabel { value, label }) in w.labels.iter().enumerate() {
        let name = label.trim();
        if name.is_empty() || name.chars().count() > MAX_LABEL_CHARS {
            return Err(format!("the label of {value} must have 1 to {MAX_LABEL_CHARS} characters"));
        }
        if !fits(tag.dtype, value) {
            return Err(format!("labelled value {value} does not match dtype {}", tag.dtype.as_str()));
        }
        if let (Some(n), Some(min), Some(max)) = (value.as_f64(), w.min, w.max) {
            if n < min || n > max {
                return Err(format!("labelled value {value} is not within min and max"));
            }
        }
        if w.allowed.as_ref().is_some_and(|allowed| !allowed.iter().any(|a| same_value(a, value))) {
            return Err(format!("labelled value {value} is not in allowed"));
        }
        for earlier in &w.labels[..i] {
            if same_value(&earlier.value, value) {
                return Err(format!("value {value} has two labels"));
            }
            if earlier.label.trim() == name {
                return Err(format!("the label {name:?} stands for two values"));
            }
        }
    }
    Ok(())
}

/// What the identity a device reports has against the one it is pinned to.
pub fn pin_fault(pin: &Map<String, Json>, seen: &Map<String, Json>) -> Option<String> {
    let (key, value) = pin.iter().find(|(k, v)| seen.get(*k) != Some(*v))?;
    Some(format!("identity {key}: the device reports {:?}, the pin says {value}", seen.get(key)))
}

fn device_problem(dev: &Device, writes: &DeviceWrites) -> Result<(), String> {
    if writes.enabled {
        match &writes.identity {
            None => {
                return Err(format!(
                    "{}: writes.enabled needs writes.identity (the pinned identity object, or \"none\" for a protocol without one)",
                    dev.id
                ));
            }
            Some(Json::String(s)) if s == "none" => {}
            Some(Json::Object(o)) if !o.is_empty() => {}
            Some(other) => {
                return Err(format!(
                    "{}: writes.identity must be a non-empty object or \"none\" (got {other})",
                    dev.id
                ));
            }
        }
        if !WRITE_DRIVERS.contains(&dev.driver.as_str()) {
            return Err(format!(
                "{}: driver {:?} has no write support (drivers that can be written: {})",
                dev.id,
                dev.driver,
                WRITE_DRIVERS.join(", ")
            ));
        }
    }
    Ok(())
}

/// The rules for the grants of a project: every tag's grant, every device's block.
pub fn validate_grants(channels: &[Channel]) -> Result<(), String> {
    for ch in channels {
        for dev in &ch.devices {
            if let Some(w) = &dev.writes {
                device_problem(dev, w)?;
            }
            for tag in &dev.tags {
                if let Some(w) = &tag.write {
                    tag_problem(dev, tag, w)?;
                }
            }
        }
    }
    Ok(())
}

/// Grants whose interfaces the node does not list, and (on a build without the write feature) every
/// grant, as load warnings. With the node's master switch on, an interface the node does not list is an error.
pub fn grant_warnings(channels: &[Channel], node: &WritesCfg, build_has_writes: bool) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for ch in channels {
        for dev in &ch.devices {
            for tag in &dev.tags {
                let Some(w) = &tag.write else { continue };
                let id = format!("{}#{}", dev.id, tag.name);
                if let Some(i) = w.interfaces.iter().find(|i| !node.interfaces.contains(i)) {
                    if node.enabled {
                        return Err(format!("{id}: write interface {i:?} is not in this node's writes.interfaces"));
                    }
                    out.push(format!("{id}: write interface {i:?} is not enabled on this node"));
                }
                if !build_has_writes {
                    out.push(format!("{id}: this build has no write feature; the write grant is ignored"));
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::models::{Channel, Device, Tag};
    use serde_json::json;

    fn project(tag_write: Json, dtype: &str, driver: &str) -> Vec<Channel> {
        let doc = json!({"name": "A", "devices": [{"id": "A/D", "channel": "A", "name": "D", "driver": driver,
            "host": "192.0.2.1", "port": 502, "writes": {"enabled": true, "identity": "none"},
            "tags": [
                {"name": "SP", "address": "400001", "dtype": dtype, "write": tag_write},
                {"name": "REMOTE", "address": "000001", "dtype": "bool"}]}]});
        vec![crate::config::loader::from_json::<Channel>(doc).expect("model")]
    }

    fn check(tag_write: Json, dtype: &str) -> Result<(), String> {
        validate_grants(&project(tag_write, dtype, "modbus_tcp"))
    }

    fn good() -> Json {
        json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 85, "max_step": 10,
               "interlocks": ["REMOTE == true"]})
    }

    #[test]
    fn a_complete_grant_is_valid_and_defaults_are_the_cautious_ones() {
        check(good(), "float32").unwrap();
        let w: TagWrite = serde_json::from_value(good()).unwrap();
        assert_eq!((w.max_per_minute, w.confirm, w.read_back, w.maintenance_only), (6, Confirm::Single, true, false));
    }

    #[test]
    fn what_the_rfc_requires_is_enforced() {
        let with = |k: &str, v: Json| {
            let mut g = good();
            g[k] = v;
            g
        };
        let without = |k: &str| {
            let mut g = good();
            g.as_object_mut().unwrap().remove(k);
            g
        };
        let err = |g: Json, dt: &str| check(g, dt).unwrap_err();
        assert!(err(without("min"), "float32").contains("needs min and max"));
        assert!(err(without("max"), "int16").contains("needs min and max"));
        assert!(err(with("min", json!(90)), "float32").contains("min <= max"));
        assert!(err(with("max", json!(70000)), "int16").contains("int16 range"));
        assert!(err(with("max_step", json!(0)), "float32").contains("positive"));
        assert!(err(with("roles", json!([])), "float32").contains("at least one role"));
        assert!(err(with("roles", json!(["viewer"])), "float32").contains("reads only"));
        assert!(err(with("roles", json!(["Shift Lead"])), "float32").contains("small letter"));
        assert!(check(with("roles", json!(["shift-lead"])), "float32").is_ok(), "the node knows its roles");
        assert!(err(with("interfaces", json!([])), "float32").contains("at least one interface"));
        assert!(err(with("interfaces", json!(["*"])), "float32").contains("unknown interface"));
        assert!(err(with("max_per_minute", json!(0)), "float32").contains("max_per_minute"));
        assert!(serde_json::from_value::<TagWrite>(with("tags", json!("*"))).is_err(), "no wildcard form exists");
        assert!(serde_json::from_value::<TagWrite>(with("confirm", json!("maybe"))).is_err());
    }

    #[test]
    fn two_person_cannot_be_offered_to_an_interface_that_cannot_confirm() {
        let g = json!({"roles": ["operator"], "interfaces": ["rest", "opcua_server"], "min": 0, "max": 1,
                       "confirm": "two_person"});
        assert!(check(g, "float32").unwrap_err().contains("cannot hold a write for confirmation"));
        let g = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 1, "confirm": "two_person"});
        check(g, "float32").unwrap();
    }

    #[test]
    fn strings_bools_and_allowed_sets() {
        let s = json!({"roles": ["operator"], "interfaces": ["rest"]});
        assert!(check(s.clone(), "string").unwrap_err().contains("max_length or allowed"));
        let mut s2 = s.clone();
        s2["max_length"] = json!(8);
        check(s2, "string").unwrap();
        let mut s3 = s.clone();
        s3["allowed"] = json!(["AUTO", "MAN"]);
        check(s3, "string").unwrap();
        let mut s4 = s.clone();
        s4["allowed"] = json!([1]);
        assert!(check(s4, "string").unwrap_err().contains("does not match dtype"));
        check(s.clone(), "bool").unwrap();
        let mut b = s.clone();
        b["min"] = json!(0);
        assert!(check(b, "bool").unwrap_err().contains("do not apply to a bool"));
        let mut n = good();
        n["allowed"] = json!([10, 90]);
        assert!(check(n, "float32").unwrap_err().contains("within min and max"));
        let mut e = good();
        e["allowed"] = json!([]);
        assert!(check(e, "float32").unwrap_err().contains("must not be empty"));
    }

    #[test]
    fn a_label_names_one_value_that_can_be_written() {
        let with = |g: &Json, labels: Json, allowed: Json| {
            let mut g = g.clone();
            (g["labels"], g["allowed"]) = (labels, allowed);
            g
        };
        let (n, b) = (good(), json!({"roles": ["operator"], "interfaces": ["rest"]}));
        let three =
            json!([{"value": 0, "label": "Stopped"}, {"value": 1, "label": "Slow"}, {"value": 2, "label": "Fast"}]);
        check(with(&n, three.clone(), json!([0, 1, 2])), "int16").unwrap();
        check(with(&n, three.clone(), json!(null)), "float32").unwrap();
        check(
            with(&b, json!([{"value": true, "label": "Open"}, {"value": false, "label": "Closed"}]), json!(null)),
            "bool",
        )
        .unwrap();
        check(with(&b, json!([{"value": "A", "label": "Recipe A"}]), json!(["A", "B"])), "string").unwrap();
        for (labels, allowed, needle) in [
            (json!([{"value": 1, "label": " "}]), json!(null), "must have 1 to"),
            (json!([{"value": true, "label": "x"}]), json!(null), "does not match dtype"),
            (json!([{"value": 86, "label": "x"}]), json!(null), "within min and max"),
            (three, json!([0, 1]), "is not in allowed"),
            (json!([{"value": 1, "label": "x"}, {"value": 1.0, "label": "y"}]), json!(null), "two labels"),
            (json!([{"value": 1, "label": "x"}, {"value": 2, "label": "x"}]), json!(null), "stands for two values"),
        ] {
            let e = check(with(&n, labels, allowed), "float32").unwrap_err();
            assert!(e.contains(needle), "{needle}: {e}");
        }
        // a grant without labels is written as it was before there were any
        let w: TagWrite = serde_json::from_value(good()).unwrap();
        assert!(serde_json::to_value(w).unwrap().get("labels").is_none());
    }

    #[test]
    fn interlocks_name_tags_of_the_same_device_only() {
        for (text, needle) in [
            ("REMOTE", "each term is"),
            ("NOPE == true", "has no tag"),
            ("SP == 1", "reads the tag it protects"),
            ("REMOTE == maybe", "is not true, false"),
            ("== true", "needs a tag"),
        ] {
            let mut g = good();
            g["interlocks"] = json!([text]);
            assert!(check(g, "float32").unwrap_err().contains(needle), "{text}");
        }
        let mut g = good();
        g["interlocks"] = json!(["REMOTE == true && REMOTE != false"]);
        check(g, "float32").unwrap();
        let t = parse_interlock("A == \"x y\" && B != 3.5").unwrap();
        assert_eq!((t[0].tag, t[0].equal, t[0].value.clone()), ("A", true, json!("x y")));
        assert_eq!((t[1].tag, t[1].equal, t[1].value.clone()), ("B", false, json!(3.5)));
    }

    #[test]
    fn the_dtypes_of_d470_take_no_write_grant() {
        for d in ["int8", "uint8", "bcd16", "bcd32", "date"] {
            let e = check(good(), d).unwrap_err();
            assert!(e.contains(&format!("a {d} tag is read-only")), "{e}");
        }
    }

    #[test]
    fn an_array_tag_takes_no_write_grant() {
        let mut ch = project(good(), "int16", "modbus_tcp");
        ch[0].devices[0].tags[0].array = Some(vec![4]);
        let e = validate_grants(&ch).unwrap_err();
        assert!(e.contains("an array tag [4] is read-only"), "{e}");
    }

    #[test]
    fn driver_scale_and_enabled_rules() {
        assert!(validate_grants(&project(good(), "float32", "opcua_client")).unwrap_err().contains("no write support"));
        let mut ch = project(good(), "float32", "modbus_tcp");
        ch[0].devices[0].tags[0].enabled = false;
        assert!(validate_grants(&ch).unwrap_err().contains("enabled tag"));
        let mut ch = project(good(), "float32", "modbus_tcp");
        ch[0].devices[0].tags[0].scale =
            Some(Box::new(crate::config::models::Scale { kind: ScaleType::Sqrt, ..Default::default() }));
        assert!(validate_grants(&ch).unwrap_err().contains("square-root"));
        let mut ch = project(good(), "float32", "modbus_tcp");
        ch[0].devices[0].tags[0].scale =
            Some(Box::new(crate::config::models::Scale { raw_hi: 0.0, ..Default::default() }));
        assert!(validate_grants(&ch).unwrap_err().contains("empty range"));
    }

    /// RFC 0002 phase 3 (D-590): a driver is added to the list one at a time, with its own change. The list is pinned here
    /// so that adding a name needs this test to change with it, and every other known driver, whatever its address
    /// looks like, is refused both a tag grant and the device switch.
    #[test]
    fn only_the_listed_drivers_take_a_grant_or_a_device_switch() {
        assert_eq!(WRITE_DRIVERS, ["modbus_tcp", "modbus_rtu", "ab_logix", "melsec_mc", "s7", "simulator"]);
        let mut refused = 0;
        for driver in crate::config::KNOWN_DRIVERS {
            if WRITE_DRIVERS.contains(&driver) {
                validate_grants(&project(good(), "float32", driver)).unwrap_or_else(|e| panic!("{driver}: {e}"));
                continue;
            }
            refused += 1;
            let e = validate_grants(&project(good(), "float32", driver)).unwrap_err();
            assert!(e.contains("no write support") && e.contains(driver), "{driver}: {e}");
            // a device that only switches writes on (no tag grant) is refused as well
            let mut ch = project(good(), "float32", driver);
            ch[0].devices[0].tags[0].write = None;
            let e = validate_grants(&ch).unwrap_err();
            assert!(e.contains("no write support") && e.contains(driver), "{driver}: {e}");
        }
        assert_eq!(refused, crate::config::KNOWN_DRIVERS.len() - WRITE_DRIVERS.len());
    }

    #[test]
    fn a_device_needs_a_pinned_identity_to_enable_writes() {
        let mut ch = project(good(), "float32", "modbus_tcp");
        ch[0].devices[0].writes = Some(DeviceWrites { enabled: true, identity: None });
        assert!(validate_grants(&ch).unwrap_err().contains("needs writes.identity"));
        ch[0].devices[0].writes = Some(DeviceWrites { enabled: true, identity: Some(json!({})) });
        assert!(validate_grants(&ch).unwrap_err().contains("non-empty object"));
        ch[0].devices[0].writes =
            Some(DeviceWrites { enabled: true, identity: Some(json!({"vendor": "x", "serial": "1"})) });
        validate_grants(&ch).unwrap();
        ch[0].devices[0].writes = Some(DeviceWrites { enabled: false, identity: None });
        validate_grants(&ch).unwrap();
    }

    #[test]
    fn the_node_section_has_safe_defaults_and_hard_limits() {
        let d = WritesCfg::default();
        assert!(!d.enabled && d.is_default());
        d.validate().unwrap();
        let mut w = d.clone();
        w.audit_retention_days = 30;
        assert!(w.validate().unwrap_err().contains("at least 365"));
        let mut w = d.clone();
        w.maintenance_max_hours = 9;
        assert!(w.validate().unwrap_err().contains("1 to 8"));
        let mut w = d.clone();
        w.enabled = true;
        assert!(w.validate().unwrap_err().contains("at least one interface"));
        w.interfaces = vec!["rest".into()];
        w.validate().unwrap();
        w.interfaces = vec!["rest".into(), "rest".into()];
        assert!(w.validate().unwrap_err().contains("twice"));
        let mut w = d.clone();
        w.limits.per_node_per_min = 0;
        assert!(w.validate().unwrap_err().contains("limits.per_node_per_min"));
        assert!(serde_json::from_value::<WritesCfg>(json!({"enabled": true, "wildcard": "*"})).is_err());
    }

    #[test]
    fn grants_that_the_node_does_not_list_warn_or_fail() {
        let ch = project(good(), "float32", "modbus_tcp");
        let off = WritesCfg::default();
        let w = grant_warnings(&ch, &off, false).unwrap();
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].contains("not enabled on this node") && w[1].contains("no write feature"), "{w:?}");
        assert!(grant_warnings(&ch, &off, true).unwrap()[0].contains("not enabled on this node"));
        let on = WritesCfg { enabled: true, interfaces: vec!["opcua_server".into()], ..Default::default() };
        assert!(grant_warnings(&ch, &on, true).unwrap_err().contains("not in this node's writes.interfaces"));
        let ok = WritesCfg { enabled: true, interfaces: vec!["rest".into()], ..Default::default() };
        assert!(grant_warnings(&ch, &ok, true).unwrap().is_empty());
        assert_eq!(grant_warnings(&ch, &ok, false).unwrap().len(), 1);
        let _ = (Device::new, Tag::new);
    }
}
