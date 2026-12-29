//! Tag values, qualities and timestamps.

use std::fmt;
use std::sync::OnceLock;
use std::time::Instant;

use serde_json::Value as Json;

use crate::pyfmt::{py_float_repr, py_repr_str};
use crate::time::{Digits, Timestamp};

/// A decoded tag value. A whole number that fits `i64` is always `Int`; `UInt` is only used above `i64::MAX` (uint64
/// registers). A whole number so has one form, and equal ones are `==` ([`Value::from_u64`] keeps the rule).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(String),
    List(Vec<Value>),
}

impl Value {
    pub fn from_u64(u: u64) -> Self {
        i64::try_from(u).map(Value::Int).unwrap_or(Value::UInt(u))
    }

    /// True for whole numbers and floats. A bool is not a number here.
    pub fn is_number(&self) -> bool {
        matches!(self, Value::Int(_) | Value::UInt(_) | Value::Float(_))
    }

    /// What kind of value it is, for the text of an error.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Bool(_) => "bool",
            Value::Int(_) | Value::UInt(_) => "int",
            Value::Float(_) => "float",
            Value::Str(_) => "str",
            Value::List(_) => "list",
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::UInt(u) => Some(*u as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }

    /// The number a value stands for: [`Value::as_f64`], and a bool as 0 or 1.
    pub fn number(&self) -> Option<f64> {
        match self {
            Value::Bool(b) => Some(f64::from(u8::from(*b))),
            other => other.as_f64(),
        }
    }

    /// Whether a value is on: a bool as it is, a number when it is not 0. NaN, text and lists are neither on nor off.
    pub fn truth(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            Value::Int(i) => Some(*i != 0),
            Value::UInt(u) => Some(*u != 0),
            Value::Float(f) => (!f.is_nan()).then_some(*f != 0.0),
            Value::Str(_) | Value::List(_) => None,
        }
    }

    /// The value as Python's `repr()` writes it (`True`, `1.0`, `'text'`, `[1, 2]`): the form `opentag-engine read`
    /// prints and the texts of refusals and decode errors quote.
    pub fn py_repr(&self) -> String {
        match self {
            Value::Bool(b) => if *b { "True" } else { "False" }.into(),
            Value::Int(i) => i.to_string(),
            Value::UInt(u) => u.to_string(),
            Value::Float(f) => py_float_repr(*f),
            Value::Str(s) => py_repr_str(s),
            Value::List(items) => format!("[{}]", items.iter().map(Value::py_repr).collect::<Vec<_>>().join(", ")),
        }
    }

    /// JSON for the admin API (non-finite floats become null).
    pub fn to_json(&self) -> Json {
        match self {
            Value::Bool(b) => Json::Bool(*b),
            Value::Int(i) => Json::from(*i),
            Value::UInt(u) => Json::from(*u),
            Value::Float(f) => serde_json::Number::from_f64(*f).map(Json::Number).unwrap_or(Json::Null),
            Value::Str(s) => Json::String(s.clone()),
            Value::List(items) => Json::Array(items.iter().map(Value::to_json).collect()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Quality {
    Good,
    BadComm,
    BadConfig,
    BadDecode,
    Stale,
}

impl Quality {
    pub fn as_str(&self) -> &'static str {
        match self {
            Quality::Good => "good",
            Quality::BadComm => "bad_comm",
            Quality::BadConfig => "bad_config",
            Quality::BadDecode => "bad_decode",
            Quality::Stale => "stale",
        }
    }
}

impl fmt::Display for Quality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.as_str())
    }
}

/// One tag's value as the tag store holds it. `value` is `None` for a tag never read good.
///
/// The two timestamps follow [ADR-0006](../../../../docs/adr/0006-quality-and-timestamps.md):
/// `source_ts` is when the reply arrived (or the device's own timestamp), `server_ts` is when
/// the tag store last accepted a write for the tag. Drivers leave `server_ts` at `None`; the
/// store sets it.
#[derive(Debug, Clone, PartialEq)]
pub struct TagValue {
    pub value: Option<Value>,
    pub quality: Quality,
    /// Time the reply arrived (UTC); `None` = never read.
    pub source_ts: Option<Timestamp>,
    /// Time the tag store accepted the last write (UTC); `None` = never written.
    pub server_ts: Option<Timestamp>,
}

impl TagValue {
    pub fn new(value: Option<Value>, quality: Quality, source_ts: Option<Timestamp>) -> Self {
        Self { value, quality, source_ts, server_ts: None }
    }

    /// Same value, quality and `source_ts`. `server_ts` is ignored: it says when the store took the reading, not what
    /// was read.
    pub fn same_reading(&self, other: &TagValue) -> bool {
        self.quality == other.quality && self.source_ts == other.source_ts && self.value == other.value
    }

    pub fn good(value: Value, ts: Timestamp) -> Self {
        Self::new(Some(value), Quality::Good, Some(ts))
    }

    pub fn bad(quality: Quality, ts: Option<Timestamp>) -> Self {
        Self::new(None, quality, ts)
    }

    /// `{"value", "quality", "source_ts"}`: a tag value in the JSON of the admin API.
    pub fn to_api_json(&self) -> Json {
        serde_json::json!({
            "value": self.value.as_ref().map(Value::to_json).unwrap_or(Json::Null),
            "quality": self.quality.as_str(),
            "source_ts": self.source_ts.map(py_isoformat),
        })
    }
}

/// Source of "now" for timestamps (tests inject a fixed clock).
pub type Clock = std::sync::Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// Current UTC time truncated to microseconds, the precision of [`py_isoformat`]: a time and the text the API shows for
/// it are the same instant.
pub fn now_utc() -> Timestamp {
    Timestamp::now().to_micros()
}

/// Monotonic seconds since the first call; only differences matter.
pub fn mono() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// ISO-8601 UTC with milliseconds (truncated, not rounded) and `Z`, e.g. `2026-11-16T10:15:00.123Z`.
pub fn iso_utc(ts: Timestamp) -> String {
    ts.rfc3339(Digits::Millis)
}

/// ISO-8601 UTC as Python's `datetime.isoformat()` writes it: microseconds only when non-zero, `+00:00` and not `Z`. It
/// is the form of `source_ts` in the admin API ([`TagValue::to_api_json`]), so clients depend on it.
pub fn py_isoformat(ts: Timestamp) -> String {
    ts.isoformat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Span;

    #[test]
    fn iso_formats_match_python() {
        let t = Timestamp::utc(2026, 11, 16, 10, 15, 0).unwrap();
        assert_eq!(iso_utc(t), "2026-11-16T10:15:00.000Z");
        assert_eq!(py_isoformat(t), "2026-11-16T10:15:00+00:00");
        let t2 = t + Span::from_nanos(123_456_789);
        assert_eq!(iso_utc(t2), "2026-11-16T10:15:00.123Z"); // truncated, not rounded
        assert_eq!(py_isoformat(t2), "2026-11-16T10:15:00.123456+00:00");
    }

    #[test]
    fn repr_of_values() {
        let v = Value::List(vec![Value::Bool(true), Value::Float(1.0), Value::Str("x".into())]);
        assert_eq!(v.py_repr(), "[True, 1.0, 'x']");
        assert_eq!(Value::from_u64(u64::MAX), Value::UInt(u64::MAX));
        assert_eq!(Value::from_u64(5), Value::Int(5));
    }

    #[test]
    fn a_value_as_a_number_and_as_on_or_off() {
        let nan = f64::NAN;
        for (value, number, truth) in [
            (Value::Bool(true), Some(1.0), Some(true)),
            (Value::Bool(false), Some(0.0), Some(false)),
            (Value::Int(-3), Some(-3.0), Some(true)),
            (Value::UInt(u64::MAX), Some(u64::MAX as f64), Some(true)),
            (Value::Float(-0.0), Some(0.0), Some(false)),
            (Value::Float(f64::INFINITY), Some(f64::INFINITY), Some(true)),
            (Value::Str("1".into()), None, None),
            (Value::List(vec![Value::Int(1)]), None, None),
        ] {
            assert_eq!((value.number(), value.truth()), (number, truth), "{value:?}");
        }
        assert!(Value::Float(nan).number().is_some_and(f64::is_nan));
        assert_eq!(Value::Float(nan).truth(), None);
    }
}
