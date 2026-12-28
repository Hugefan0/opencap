//! Alarm definitions (`docs/spec/alarms.md` section 1): the `alarms` list of a project v2. Schema and validation only:
//! the state machine, the persistence and the engine are in `engine/north/alarms`.
//!
//! Rules that need only the definition are in [`validate_alarms`] (run with the project); whether the tag exists and
//! fits the type is [`tag_problem`]: the load warns about it, the API refuses a new or changed definition with one.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::models::{Channel, DType};

pub const MAX_ALARMS: usize = 10_000;
const MAX_ID: usize = 40;
const MAX_MESSAGE: usize = 200;
const MAX_DESCRIPTION: usize = 500;
const MAX_TAG: usize = 512;
const MAX_STATE_TEXT: usize = 256;
pub const MAX_DELAY_MS: i64 = 86_400_000;
pub const MIN_WINDOW_MS: i64 = 100;
pub const MAX_WINDOW_MS: i64 = 3_600_000;
pub const DEFAULT_WINDOW_MS: i64 = 1000;
/// Default severities (spec section 1).
pub const SEVERITY_EXTREME: i64 = 900;
pub const SEVERITY_LIMIT: i64 = 600;
pub const SEVERITY_DIGITAL: i64 = 600;
pub const SEVERITY_RATE: i64 = 500;
pub const SEVERITY_BAD: i64 = 500;

fn d_true() -> bool {
    true
}
fn is_true(b: &bool) -> bool {
    *b
}
fn is_zero(v: &i64) -> bool {
    *v == 0
}
fn is_zero_f(v: &f64) -> bool {
    *v == 0.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlarmKind {
    Limit,
    Digital,
    RateOfChange,
}

pub const DEFAULT_HISTORY_ROWS: i64 = 200_000;
const MIN_HISTORY_ROWS: i64 = 1000;
const MAX_HISTORY_ROWS: i64 = 10_000_000;

/// The `alarms` section of the node settings (docs/spec/alarms.md sections 6 and 9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlarmsNodeCfg {
    /// The state and history file; unset: `alarms.sqlite` next to the outbox (`saf.path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default = "d_history")]
    pub history_max_rows: i64,
    /// Publish alarm state and events to the node's MQTT broker.
    #[serde(default = "d_true")]
    pub mqtt: bool,
}

fn d_history() -> i64 {
    DEFAULT_HISTORY_ROWS
}

impl Default for AlarmsNodeCfg {
    fn default() -> Self {
        Self { path: None, history_max_rows: DEFAULT_HISTORY_ROWS, mqtt: true }
    }
}

impl AlarmsNodeCfg {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.path.as_deref().is_some_and(|p| p.trim().is_empty()) {
            return Err("alarms.path: must not be empty".into());
        }
        if !(MIN_HISTORY_ROWS..=MAX_HISTORY_ROWS).contains(&self.history_max_rows) {
            return Err(format!(
                "alarms.history_max_rows: {} is not between {MIN_HISTORY_ROWS} and {MAX_HISTORY_ROWS}",
                self.history_max_rows
            ));
        }
        Ok(())
    }

    /// The file, relative paths resolving from the working directory as `saf.path` does.
    pub fn file(&self, saf_path: &str) -> std::path::PathBuf {
        match &self.path {
            Some(p) => p.into(),
            None => std::path::Path::new(saf_path).with_file_name("alarms.sqlite"),
        }
    }
}

/// One condition of a definition: the second half of a condition key `<id>:<condition>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConditionKind {
    Hihi,
    Hi,
    Lo,
    Lolo,
    State,
    Rate,
    Bad,
}

impl ConditionKind {
    pub const ALL: [ConditionKind; 7] = [
        ConditionKind::Hihi,
        ConditionKind::Hi,
        ConditionKind::Lo,
        ConditionKind::Lolo,
        ConditionKind::State,
        ConditionKind::Rate,
        ConditionKind::Bad,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            ConditionKind::Hihi => "hihi",
            ConditionKind::Hi => "hi",
            ConditionKind::Lo => "lo",
            ConditionKind::Lolo => "lolo",
            ConditionKind::State => "state",
            ConditionKind::Rate => "rate",
            ConditionKind::Bad => "bad",
        }
    }

    pub fn parse(s: &str) -> Option<ConditionKind> {
        Self::ALL.into_iter().find(|c| c.as_str() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitSpec {
    pub value: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
}

impl LimitSpec {
    pub fn at(value: f64) -> Self {
        Self { value, severity: None, message: String::new() }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hihi: Option<LimitSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hi: Option<LimitSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lo: Option<LimitSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lolo: Option<LimitSpec>,
}

impl Limits {
    pub fn get(&self, c: ConditionKind) -> Option<&LimitSpec> {
        match c {
            ConditionKind::Hihi => self.hihi.as_ref(),
            ConditionKind::Hi => self.hi.as_ref(),
            ConditionKind::Lo => self.lo.as_ref(),
            ConditionKind::Lolo => self.lolo.as_ref(),
            _ => None,
        }
    }
}

/// The value a digital alarm watches for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StateValue {
    Bool(bool),
    Number(f64),
    Text(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RatePer {
    #[default]
    Second,
    Minute,
    Hour,
}

impl RatePer {
    pub fn seconds(&self) -> f64 {
        match self {
            RatePer::Second => 1.0,
            RatePer::Minute => 60.0,
            RatePer::Hour => 3600.0,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            RatePer::Second => "second",
            RatePer::Minute => "minute",
            RatePer::Hour => "hour",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Rise,
    Fall,
    #[default]
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnBadQuality {
    #[default]
    Hold,
    Raise,
}

impl OnBadQuality {
    fn is_hold(&self) -> bool {
        *self == OnBadQuality::Hold
    }
}

/// One alarm definition. Which optional fields may be set depends on `type`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlarmSpec {
    pub id: String,
    /// `Channel/Device/Tag`.
    pub tag: String,
    #[serde(rename = "type")]
    pub kind: AlarmKind,
    #[serde(default = "d_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,
    #[serde(default, skip_serializing_if = "is_zero_f")]
    pub deadband: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<StateValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per: Option<RatePer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub on_delay_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub off_delay_ms: i64,
    #[serde(default, skip_serializing_if = "OnBadQuality::is_hold")]
    pub on_bad_quality: OnBadQuality,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bad_severity: Option<i64>,
}

impl AlarmSpec {
    /// A definition with every optional field at its default (tests, the editor's starting point).
    pub fn new(id: &str, tag: &str, kind: AlarmKind) -> Self {
        Self {
            id: id.into(),
            tag: tag.into(),
            kind,
            enabled: true,
            description: String::new(),
            message: String::new(),
            severity: None,
            limits: None,
            deadband: 0.0,
            state: None,
            rate: None,
            per: None,
            direction: None,
            window_ms: None,
            on_delay_ms: 0,
            off_delay_ms: 0,
            on_bad_quality: OnBadQuality::Hold,
            bad_severity: None,
        }
    }

    /// The conditions this definition makes (spec section 2).
    pub fn conditions(&self) -> Vec<ConditionKind> {
        let mut out: Vec<ConditionKind> = match self.kind {
            AlarmKind::Limit => [ConditionKind::Hihi, ConditionKind::Hi, ConditionKind::Lo, ConditionKind::Lolo]
                .into_iter()
                .filter(|c| self.limits.as_ref().is_some_and(|l| l.get(*c).is_some()))
                .collect(),
            AlarmKind::Digital => vec![ConditionKind::State],
            AlarmKind::RateOfChange => vec![ConditionKind::Rate],
        };
        if self.on_bad_quality == OnBadQuality::Raise {
            out.push(ConditionKind::Bad);
        }
        out
    }

    /// `<id>:<condition>`.
    pub fn key(&self, c: ConditionKind) -> String {
        format!("{}:{}", self.id, c.as_str())
    }

    pub fn severity_of(&self, c: ConditionKind) -> i64 {
        match c {
            ConditionKind::Bad => self.bad_severity.unwrap_or(SEVERITY_BAD),
            ConditionKind::State => self.severity.unwrap_or(SEVERITY_DIGITAL),
            ConditionKind::Rate => self.severity.unwrap_or(SEVERITY_RATE),
            limit => {
                let own = self.limits.as_ref().and_then(|l| l.get(limit)).and_then(|l| l.severity);
                own.or(self.severity).unwrap_or(match limit {
                    ConditionKind::Hihi | ConditionKind::Lolo => SEVERITY_EXTREME,
                    _ => SEVERITY_LIMIT,
                })
            }
        }
    }

    /// The tag part of the path (`LEVEL` of `Plant/PLC1/LEVEL`).
    pub fn tag_name(&self) -> &str {
        split_tag_path(&self.tag).map_or(self.tag.as_str(), |(_, tag)| tag)
    }

    /// `Channel/Device`.
    pub fn device_id(&self) -> &str {
        split_tag_path(&self.tag).map_or("", |(device, _)| device)
    }

    /// The configured message of the condition, else one made from the definition.
    pub fn message_of(&self, c: ConditionKind) -> String {
        if c != ConditionKind::Bad {
            if let Some(l) = self.limits.as_ref().and_then(|l| l.get(c)) {
                if !l.message.is_empty() {
                    return l.message.clone();
                }
            }
            if !self.message.is_empty() {
                return self.message.clone();
            }
        }
        let tag = self.tag_name();
        match c {
            ConditionKind::Bad => format!("{tag} bad quality"),
            ConditionKind::State => match &self.state {
                Some(StateValue::Bool(b)) => format!("{tag} is {b}"),
                Some(StateValue::Number(n)) => format!("{tag} is {n}"),
                Some(StateValue::Text(t)) => format!("{tag} is {t}"),
                None => format!("{tag} is true"),
            },
            ConditionKind::Rate => format!(
                "{tag} rate of change above {} per {}",
                self.rate.unwrap_or_default(),
                self.per.unwrap_or_default().as_str()
            ),
            limit => {
                let value = self.limits.as_ref().and_then(|l| l.get(limit)).map(|l| l.value).unwrap_or_default();
                format!("{tag} {} limit {value}", limit.as_str().to_ascii_uppercase())
            }
        }
    }

    pub fn validate(&self, at: &str) -> Result<(), String> {
        let slug = !self.id.is_empty()
            && self.id.len() <= MAX_ID
            && self.id.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
        if !slug {
            return Err(format!("{at}.id: {:?} is not a slug of 1 to {MAX_ID} characters [a-z0-9-]", self.id));
        }
        let at = &format!("{at} ({})", self.id);
        if self.tag.chars().count() > MAX_TAG || split_tag_path(&self.tag).is_none() {
            return Err(format!("{at}.tag: {:?} is not a tag path Channel/Device/Tag", self.tag));
        }
        text(at, "message", &self.message, MAX_MESSAGE)?;
        text(at, "description", &self.description, MAX_DESCRIPTION)?;
        severity(at, "severity", self.severity)?;
        severity(at, "bad_severity", self.bad_severity)?;
        if self.bad_severity.is_some() && self.on_bad_quality != OnBadQuality::Raise {
            return Err(format!("{at}.bad_severity: only with on_bad_quality: raise"));
        }
        for (name, v) in [("on_delay_ms", self.on_delay_ms), ("off_delay_ms", self.off_delay_ms)] {
            if !(0..=MAX_DELAY_MS).contains(&v) {
                return Err(format!("{at}.{name}: {v} is not between 0 and {MAX_DELAY_MS}"));
            }
        }
        if !self.deadband.is_finite() || self.deadband < 0.0 {
            return Err(format!("{at}.deadband: must be a number of 0 or more"));
        }
        let only = |field: &str, set: bool, kind: &str| -> Result<(), String> {
            if set {
                Err(format!("{at}.{field}: only for a {kind} alarm"))
            } else {
                Ok(())
            }
        };
        if self.kind != AlarmKind::Limit {
            only("limits", self.limits.is_some(), "limit")?;
        }
        if self.kind != AlarmKind::Digital {
            only("state", self.state.is_some(), "digital")?;
        }
        if self.kind != AlarmKind::RateOfChange {
            only("rate", self.rate.is_some(), "rate_of_change")?;
            only("per", self.per.is_some(), "rate_of_change")?;
            only("direction", self.direction.is_some(), "rate_of_change")?;
            only("window_ms", self.window_ms.is_some(), "rate_of_change")?;
        }
        match self.kind {
            AlarmKind::Limit => self.validate_limits(at),
            AlarmKind::Digital => {
                only("deadband", self.deadband != 0.0, "limit or rate_of_change")?;
                match &self.state {
                    Some(StateValue::Number(n)) if !n.is_finite() => Err(format!("{at}.state: must be finite")),
                    Some(StateValue::Text(t)) => text(at, "state", t, MAX_STATE_TEXT),
                    _ => Ok(()),
                }
            }
            AlarmKind::RateOfChange => {
                if !self.rate.is_some_and(|r| r.is_finite() && r > 0.0) {
                    return Err(format!("{at}.rate: a rate_of_change alarm needs a rate above 0"));
                }
                let w = self.window_ms.unwrap_or(DEFAULT_WINDOW_MS);
                if !(MIN_WINDOW_MS..=MAX_WINDOW_MS).contains(&w) {
                    return Err(format!("{at}.window_ms: {w} is not between {MIN_WINDOW_MS} and {MAX_WINDOW_MS}"));
                }
                Ok(())
            }
        }
    }

    fn validate_limits(&self, at: &str) -> Result<(), String> {
        let l = self.limits.clone().unwrap_or_default();
        // low to high, the order the values must keep
        let given: Vec<(&str, &LimitSpec)> = [("lolo", &l.lolo), ("lo", &l.lo), ("hi", &l.hi), ("hihi", &l.hihi)]
            .into_iter()
            .filter_map(|(n, v)| v.as_ref().map(|v| (n, v)))
            .collect();
        if given.is_empty() {
            return Err(format!("{at}.limits: a limit alarm needs at least one of hihi, hi, lo, lolo"));
        }
        for (name, v) in &given {
            if !v.value.is_finite() {
                return Err(format!("{at}.limits.{name}.value: must be finite"));
            }
            severity(at, &format!("limits.{name}.severity"), v.severity)?;
            text(at, &format!("limits.{name}.message"), &v.message, MAX_MESSAGE)?;
        }
        for pair in given.windows(2) {
            let ((a, low), (b, high)) = (pair[0], pair[1]);
            // lo must be below hi; the two limits of one side may be equal
            let strict = a.starts_with("lo") && b.starts_with("hi");
            if low.value > high.value || (strict && low.value == high.value) {
                let rel = if strict { "below" } else { "at or below" };
                return Err(format!("{at}.limits.{a}.value: {} must be {rel} {b} ({})", low.value, high.value));
            }
        }
        Ok(())
    }
}

fn text(at: &str, field: &str, value: &str, max: usize) -> Result<(), String> {
    if value.chars().count() > max {
        return Err(format!("{at}.{field}: longer than {max} characters"));
    }
    if value.chars().any(|c| c.is_control() && c != '\n') {
        return Err(format!("{at}.{field}: control characters are not allowed"));
    }
    Ok(())
}

fn severity(at: &str, field: &str, value: Option<i64>) -> Result<(), String> {
    match value {
        Some(s) if !(1..=1000).contains(&s) => Err(format!("{at}.{field}: {s} is not between 1 and 1000")),
        _ => Ok(()),
    }
}

/// `Channel/Device/Tag` -> (`Channel/Device`, `Tag`). The tag part may hold anything after the second `/`.
pub fn split_tag_path(path: &str) -> Option<(&str, &str)> {
    let first = path.find('/')?;
    let second = first + 1 + path[first + 1..].find('/')?;
    let (device, tag) = (&path[..second], &path[second + 1..]);
    (first > 0 && second > first + 1 && !tag.is_empty()).then_some((device, tag))
}

/// The `alarms` list of a project: each definition, and unique ids.
pub fn validate_alarms(alarms: &[AlarmSpec]) -> Result<(), String> {
    if alarms.len() > MAX_ALARMS {
        return Err(format!("alarms: {} definitions, more than {MAX_ALARMS}", alarms.len()));
    }
    let mut seen = HashSet::new();
    for (i, a) in alarms.iter().enumerate() {
        a.validate(&format!("alarms[{i}]"))?;
        if !seen.insert(a.id.as_str()) {
            return Err(format!("alarms[{i}].id: {:?} is used by another alarm", a.id));
        }
    }
    Ok(())
}

/// What is wrong between a definition and the configured tags, `None` when it fits. `channels` are the channels the
/// node runs (derived tags' virtual channels included, when there are any).
pub fn tag_problem(a: &AlarmSpec, channels: &[Channel]) -> Option<String> {
    let (device_id, name) = split_tag_path(&a.tag)?;
    let device = channels.iter().flat_map(|c| c.devices.iter()).find(|d| d.id == device_id);
    let Some(device) = device else { return Some(format!("there is no device {device_id:?}")) };
    let Some(tag) = device.tags.iter().find(|t| t.name == name) else {
        return Some(format!("device {device_id:?} has no tag {name:?}"));
    };
    // D-471: an alarm watches one value
    if let Ok(Some(dims)) = super::arrays::tag_dims(&device.driver, tag) {
        return Some(super::arrays::single_value_refusal(&a.tag, &dims));
    }
    // D-470: the 8-bit and BCD dtypes are numbers; a date is text (ISO 8601) and takes only a digital alarm on a text
    let numeric = tag.dtype.is_number();
    let text = matches!(tag.dtype, DType::String | DType::Date);
    match a.kind {
        AlarmKind::Limit | AlarmKind::RateOfChange if !numeric => {
            Some(format!("{} is a {} tag; this alarm needs a number", a.tag, tag.dtype.as_str()))
        }
        AlarmKind::Digital => match (&a.state, text) {
            (Some(StateValue::Text(_)), true) => None,
            (Some(StateValue::Text(_)), false) => {
                Some(format!("{} is not a text tag; state must be a bool or number", a.tag))
            }
            (_, true) => Some(format!("{} is a text tag; state must be a text", a.tag)),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Device, Tag};
    use serde_json::json;

    fn parse(v: serde_json::Value) -> Result<AlarmSpec, String> {
        let a: AlarmSpec = serde_json::from_value(v).map_err(|e| e.to_string())?;
        a.validate("alarms[0]")?;
        Ok(a)
    }

    fn limit(extra: serde_json::Value) -> serde_json::Value {
        let mut v = json!({"id": "a1", "tag": "P/D/LEVEL", "type": "limit", "limits": {"hi": {"value": 80}}});
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        v
    }

    #[test]
    fn the_spec_examples_parse_and_round_trip_without_default_noise() {
        let a = parse(json!({"id": "tank1-level", "tag": "Plant A/PLC1/LEVEL", "type": "limit",
            "limits": {"hihi": {"value": 95}, "hi": {"value": 85, "message": "Tank 1 level high"}, "lo": {"value": 10}},
            "deadband": 1.0, "on_delay_ms": 2000, "off_delay_ms": 5000}))
        .unwrap();
        assert_eq!(a.conditions(), [ConditionKind::Hihi, ConditionKind::Hi, ConditionKind::Lo]);
        assert_eq!(a.key(ConditionKind::Hi), "tank1-level:hi");
        assert_eq!((a.severity_of(ConditionKind::Hihi), a.severity_of(ConditionKind::Hi)), (900, 600));
        assert_eq!(a.message_of(ConditionKind::Hi), "Tank 1 level high");
        assert_eq!(a.message_of(ConditionKind::Lo), "LEVEL LO limit 10");
        assert_eq!((a.device_id(), a.tag_name()), ("Plant A/PLC1", "LEVEL"));
        let text = serde_json::to_string(&a).unwrap();
        for absent in ["enabled", "description", "state", "rate", "bad_severity", "on_bad_quality"] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
        assert_eq!(serde_json::from_str::<AlarmSpec>(&text).unwrap(), a);

        let d =
            parse(json!({"id": "trip", "tag": "P/D/TRIP", "type": "digital", "state": true, "severity": 900})).unwrap();
        assert_eq!((d.conditions(), d.severity_of(ConditionKind::State)), (vec![ConditionKind::State], 900));
        let r = parse(json!({"id": "fill", "tag": "P/D/LEVEL", "type": "rate_of_change", "rate": 5.0, "per": "minute",
            "direction": "rise", "window_ms": 10000, "on_bad_quality": "raise"}))
        .unwrap();
        assert_eq!(r.conditions(), [ConditionKind::Rate, ConditionKind::Bad]);
        assert_eq!(r.severity_of(ConditionKind::Bad), 500);
        assert_eq!(r.message_of(ConditionKind::Bad), "LEVEL bad quality");
    }

    #[test]
    fn severity_prefers_the_limit_then_the_definition_then_the_default() {
        let a = parse(limit(json!({"severity": 300,
            "limits": {"hi": {"value": 80}, "hihi": {"value": 90, "severity": 1000}}})))
        .unwrap();
        assert_eq!((a.severity_of(ConditionKind::Hi), a.severity_of(ConditionKind::Hihi)), (300, 1000));
    }

    #[test]
    fn bad_definitions_are_refused_with_the_field() {
        let cases = [
            (limit(json!({"id": "A"})), "alarms[0].id"),
            (limit(json!({"tag": "P/D"})), ".tag"),
            (limit(json!({"tag": "P//T"})), ".tag"),
            (limit(json!({"limits": {}})), "at least one"),
            (limit(json!({"limits": {"hi": {"value": 80}, "lo": {"value": 80}}})), "must be below hi"),
            (limit(json!({"limits": {"hi": {"value": 80}, "hihi": {"value": 70}}})), "at or below hihi"),
            (limit(json!({"limits": {"hi": {"value": 80, "severity": 0}}})), "limits.hi.severity"),
            (limit(json!({"severity": 1001})), ".severity"),
            (limit(json!({"deadband": -1})), ".deadband"),
            (limit(json!({"on_delay_ms": -1})), ".on_delay_ms"),
            (limit(json!({"off_delay_ms": 86400001})), ".off_delay_ms"),
            (limit(json!({"state": true})), "only for a digital alarm"),
            (limit(json!({"rate": 1.0})), "only for a rate_of_change alarm"),
            (limit(json!({"bad_severity": 3})), "only with on_bad_quality"),
            (limit(json!({"colour": "red"})), "unknown field"),
            (json!({"id": "d", "tag": "P/D/T", "type": "digital", "deadband": 1.0}), ".deadband"),
            (json!({"id": "r", "tag": "P/D/T", "type": "rate_of_change"}), ".rate"),
            (json!({"id": "r", "tag": "P/D/T", "type": "rate_of_change", "rate": 0}), ".rate"),
            (json!({"id": "r", "tag": "P/D/T", "type": "rate_of_change", "rate": 1, "window_ms": 99}), ".window_ms"),
        ];
        for (v, want) in cases {
            let e = parse(v.clone()).unwrap_err();
            assert!(e.contains(want), "{v}: {e}");
        }
        // the two limits of one side may be equal
        parse(limit(json!({"limits": {"hi": {"value": 80}, "hihi": {"value": 80}}}))).unwrap();
        let two = vec![parse(limit(json!({}))).unwrap(), parse(limit(json!({}))).unwrap()];
        assert!(validate_alarms(&two).unwrap_err().contains("used by another alarm"));
    }

    #[test]
    fn tag_paths_split_at_the_second_slash() {
        assert_eq!(split_tag_path("Plant A/PLC1/Pump.Speed"), Some(("Plant A/PLC1", "Pump.Speed")));
        assert_eq!(split_tag_path("a/b/c/d"), Some(("a/b", "c/d")));
        for bad in ["", "a", "a/b", "a/b/", "/b/c", "a//c"] {
            assert_eq!(split_tag_path(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_tag_must_exist_and_fit_the_type() {
        let device = Device::new(
            "P/D",
            "P",
            "D",
            "simulator",
            "192.0.2.1",
            1,
            vec![
                Tag::new("N", "a", DType::Float32),
                Tag::new("B", "b", DType::Bool),
                Tag::new("S", "c", DType::String),
                Tag::new("I8", "d", DType::Int8),
                Tag::new("BCD", "e", DType::Bcd16),
                Tag::new("WHEN", "f", DType::Date),
                Tag { array: Some(vec![4]), ..Tag::new("ARR", "g", DType::Float32) },
            ],
        );
        let channels = vec![Channel { name: "P".into(), enabled: true, description: None, devices: vec![device] }];
        let spec = |tag: &str, kind, state| AlarmSpec { state, ..AlarmSpec::new("x", tag, kind) };
        assert_eq!(tag_problem(&spec("P/D/N", AlarmKind::Limit, None), &channels), None);
        assert_eq!(tag_problem(&spec("P/D/B", AlarmKind::Digital, None), &channels), None);
        let text = Some(StateValue::Text("FAULT".into()));
        assert_eq!(tag_problem(&spec("P/D/S", AlarmKind::Digital, text.clone()), &channels), None);
        // D-470: 8-bit and BCD tags are numbers, a date is text
        assert_eq!(tag_problem(&spec("P/D/I8", AlarmKind::Limit, None), &channels), None);
        assert_eq!(tag_problem(&spec("P/D/BCD", AlarmKind::RateOfChange, None), &channels), None);
        assert_eq!(tag_problem(&spec("P/D/WHEN", AlarmKind::Digital, text.clone()), &channels), None);
        assert!(tag_problem(&spec("P/D/WHEN", AlarmKind::Limit, None), &channels).unwrap().contains("needs a number"));
        assert!(tag_problem(&spec("P/D/WHEN", AlarmKind::Digital, None), &channels)
            .unwrap()
            .contains("must be a text"));
        // D-471: an array tag has no single value to compare
        let p = tag_problem(&spec("P/D/ARR", AlarmKind::Limit, None), &channels).unwrap();
        assert!(p.contains("P/D/ARR is an array [4]") && p.contains("single value"), "{p}");
        for (s, want) in [
            (spec("P/X/N", AlarmKind::Limit, None), "no device"),
            (spec("P/D/X", AlarmKind::Limit, None), "no tag"),
            (spec("P/D/B", AlarmKind::Limit, None), "needs a number"),
            (spec("P/D/S", AlarmKind::RateOfChange, None), "needs a number"),
            (spec("P/D/S", AlarmKind::Digital, None), "must be a text"),
            (spec("P/D/N", AlarmKind::Digital, text), "not a text tag"),
        ] {
            let p = tag_problem(&s, &channels).unwrap();
            assert!(p.contains(want), "{}: {p}", s.tag);
        }
    }
}
