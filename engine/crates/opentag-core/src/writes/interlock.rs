//! Interlocks (RFC 0002 §8): `TAG == value && OTHER != value` on tags of the same device, evaluated at write time
//! on values that are **good and fresh** (at most 2 x their scan rate). Unknown, stale or bad means refused
//! (§14.8). Interlocks protect against mistakes, not against an attacker who controls the PLC.

use serde_json::Value as Json;

use super::{Code, Refusal};
use crate::config::grants::parse_interlock;
use crate::config::{Device, Tag};
use crate::time::Timestamp;
use crate::value::{Quality, TagValue, Value};

/// How old a good value may be: twice the tag's effective scan period.
pub fn max_age_s(device: &Device, tag: &Tag) -> f64 {
    2.0 * device.effective_rate_ms(tag) as f64 / 1000.0
}

/// Is `tv` a good value no older than `max_age_s` at `now`?
pub fn fresh_good(tv: &TagValue, now: Timestamp, max_age_s: f64) -> bool {
    tv.quality == Quality::Good
        && tv.value.is_some()
        && tv.source_ts.is_some_and(|t| (now - t).as_millis() as f64 / 1000.0 <= max_age_s)
}

fn equals(value: &Value, expected: &Json) -> bool {
    match (value, expected) {
        (Value::Bool(a), Json::Bool(b)) => a == b,
        (Value::Str(a), Json::String(b)) => a == b,
        (v, Json::Number(n)) if v.is_number() => v.as_f64() == n.as_f64(),
        _ => false,
    }
}

/// One line per interlock string with what it found, or the first refusal. `lookup` gives the store's value of a
/// tag of the device.
pub fn evaluate(
    device: &Device,
    interlocks: &[String],
    now: Timestamp,
    lookup: &dyn Fn(&str) -> Option<TagValue>,
) -> Result<Vec<String>, Refusal> {
    let mut report = Vec::new();
    for text in interlocks {
        let terms = parse_interlock(text).map_err(|e| Refusal::new(Code::Interlock, format!("{text}: {e}")))?;
        for term in terms {
            let Some(tag) = device.tags.iter().find(|t| t.name == term.tag && t.enabled) else {
                return Err(Refusal::new(
                    Code::InterlockUnknown,
                    format!("interlock {text:?}: {} is not an enabled tag of this device", term.tag),
                ));
            };
            let Some(tv) = lookup(term.tag).filter(|tv| fresh_good(tv, now, max_age_s(device, tag))) else {
                return Err(Refusal::new(
                    Code::InterlockUnknown,
                    format!("interlock {text:?}: {} has no good, fresh value", term.tag),
                ));
            };
            let value = tv.value.as_ref().expect("fresh_good checked the value");
            let holds = equals(value, &term.value) == term.equal;
            let shown = match &term.value {
                Json::Number(n) if n.as_f64().is_some_and(|f| f.fract() == 0.0 && f.abs() < 1e15) => {
                    format!("{}", n.as_f64().unwrap_or(0.0) as i64)
                }
                v => v.to_string(),
            };
            report.push(format!("{} {} {shown} = {holds}", term.tag, if term.equal { "==" } else { "!=" }));
            if !holds {
                return Err(Refusal::new(
                    Code::Interlock,
                    format!("interlock {text:?} is false: {} is {}", term.tag, value.py_repr()),
                ));
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DType;
    use crate::time::Span;

    fn dev() -> Device {
        let mut d = Device::new(
            "ch/d",
            "ch",
            "d",
            "simulator",
            "h",
            1,
            vec![
                Tag::new("REMOTE", "a", DType::Bool),
                Tag::new("FAULT", "b", DType::Bool),
                Tag::new("MODE", "c", DType::Int16),
            ],
        );
        d.scan_ms = 1000;
        d.min_scan_ms = 100;
        d
    }

    fn good(v: Value, at: Timestamp) -> TagValue {
        TagValue::good(v, at)
    }

    #[test]
    fn true_false_unknown_and_stale() {
        let d = dev();
        let now = Timestamp::now();
        let il = vec!["REMOTE == true && FAULT == false".to_string()];
        let vals = |remote: Option<TagValue>, fault: Option<TagValue>| {
            move |n: &str| match n {
                "REMOTE" => remote.clone(),
                "FAULT" => fault.clone(),
                _ => None,
            }
        };
        let ok = evaluate(&d, &il, now, &vals(Some(good(Value::Bool(true), now)), Some(good(Value::Bool(false), now))));
        assert_eq!(ok.unwrap().len(), 2);
        let f = evaluate(&d, &il, now, &vals(Some(good(Value::Bool(false), now)), Some(good(Value::Bool(false), now))));
        assert_eq!(f.unwrap_err().code, Code::Interlock);
        let missing = evaluate(&d, &il, now, &vals(Some(good(Value::Bool(true), now)), None));
        assert_eq!(missing.unwrap_err().code, Code::InterlockUnknown);
        let old = now - Span::from_millis(2100);
        let stale =
            evaluate(&d, &il, now, &vals(Some(good(Value::Bool(true), old)), Some(good(Value::Bool(false), now))));
        assert_eq!(stale.unwrap_err().code, Code::InterlockUnknown, "older than 2 x its scan");
        let just = now - Span::from_millis(1900);
        assert!(evaluate(
            &d,
            &il,
            now,
            &vals(Some(good(Value::Bool(true), just)), Some(good(Value::Bool(false), now)))
        )
        .is_ok());
        let bad = TagValue::bad(Quality::BadComm, Some(now));
        let b = evaluate(&d, &il, now, &vals(Some(bad), Some(good(Value::Bool(false), now))));
        assert_eq!(b.unwrap_err().code, Code::InterlockUnknown, "a bad value is unknown, never false");
    }

    #[test]
    fn not_equal_numbers_and_unknown_tags() {
        let d = dev();
        let now = Timestamp::now();
        let mode = |v: i64| move |n: &str| (n == "MODE").then(|| good(Value::Int(v), now));
        let il = vec!["MODE != 3".to_string()];
        assert!(evaluate(&d, &il, now, &mode(2)).is_ok());
        assert_eq!(evaluate(&d, &il, now, &mode(3)).unwrap_err().code, Code::Interlock);
        let ghost = vec!["NOPE == true".to_string()];
        assert_eq!(evaluate(&d, &ghost, now, &mode(2)).unwrap_err().code, Code::InterlockUnknown);
        assert!(evaluate(&d, &[], now, &mode(2)).unwrap().is_empty());
    }
}
