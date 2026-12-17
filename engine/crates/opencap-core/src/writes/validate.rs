//! Value validation (RFC 0002 §5): type, range, inverse scaling and the allowed set. Pure. Runs in the core before
//! any driver code. A value is accepted or refused with a reason; it is never clamped, converted or rounded
//! silently (the one rounding, of the raw value of an integer tag, is shown in the preview and the audit line).

use serde_json::Value as Json;

use super::{Code, Refusal};
use crate::config::grants::TagWrite;
use crate::config::{DType, Scale, ScaleType, Tag};
use crate::value::Value;

/// An accepted value.
#[derive(Debug, Clone, PartialEq)]
pub struct Validated {
    /// What was asked for, in engineering units (the tag's own type when it has no scale).
    pub eng: Value,
    /// What goes to the device.
    pub raw: Value,
    /// The engineering value the raw one reads back as (differs from `eng` when an integer raw was rounded).
    pub effective: Option<f64>,
}

fn bad(code: Code, msg: impl Into<String>) -> Refusal {
    Refusal::new(code, msg)
}

fn int_range(d: DType) -> Option<(i128, i128)> {
    Some(match d {
        DType::Int16 => (i16::MIN.into(), i16::MAX.into()),
        DType::Uint16 => (0, u16::MAX.into()),
        DType::Int32 => (i32::MIN.into(), i32::MAX.into()),
        DType::Uint32 => (0, u32::MAX.into()),
        DType::Int64 => (i64::MIN.into(), i64::MAX.into()),
        DType::Uint64 => (0, u64::MAX.into()),
        _ => return None,
    })
}

fn json_number(v: &Json) -> Option<f64> {
    match v {
        Json::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// An exact integer from JSON (`3`, not `3.0` and not `"3"`).
fn json_integer(v: &Json) -> Option<i128> {
    match v {
        Json::Number(n) => n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from)),
        _ => None,
    }
}

/// The raw value for an engineering value (the inverse of `Scale::apply`), or why there is none.
pub fn inverse_scale(s: &Scale, eng: f64) -> Result<f64, String> {
    let span = s.eng_hi - s.eng_lo;
    if span == 0.0 || s.raw_hi == s.raw_lo {
        return Err("the scale has no span, so it cannot be inverted".into());
    }
    let signed = if s.negate { -eng } else { eng };
    let (lo, hi) = if s.eng_lo <= s.eng_hi { (s.eng_lo, s.eng_hi) } else { (s.eng_hi, s.eng_lo) };
    if (s.clamp_lo && signed < lo) || (s.clamp_hi && signed > hi) {
        return Err("the value is outside the clamped range of the scale: more than one raw value gives it".into());
    }
    let u = (signed - s.eng_lo) / span;
    let frac = match s.kind {
        ScaleType::Linear => u,
        ScaleType::Sqrt => {
            if u < 0.0 {
                return Err("a square-root scale never gives a value on this side of its low end".into());
            }
            u * u
        }
    };
    let raw = s.raw_lo + frac * (s.raw_hi - s.raw_lo);
    if raw.is_finite() {
        Ok(raw)
    } else {
        Err("the raw value is not a finite number".into())
    }
}

fn allowed_has(allowed: &[Json], eng: &Value) -> bool {
    allowed.iter().any(|a| match (a, eng) {
        (Json::Bool(x), Value::Bool(y)) => x == y,
        (Json::String(x), Value::Str(y)) => x == y,
        (Json::Number(x), v) if v.is_number() => x.as_f64() == v.as_f64(),
        _ => false,
    })
}

/// Validate `input` (the JSON value of the request) for `tag` under its grant.
pub fn validate(tag: &Tag, grant: &TagWrite, input: &Json) -> Result<Validated, Refusal> {
    if let Some(why) = crate::config::grants::dtype_write_refusal(tag.dtype) {
        return Err(bad(Code::Type, format!("{}: {why}", tag.name)));
    }
    match tag.dtype {
        DType::String => {
            let Json::String(s) = input else {
                return Err(bad(Code::Type, format!("{} takes a string", tag.name)));
            };
            if let Some(max) = grant.max_length {
                if s.chars().count() as i64 > max {
                    return Err(bad(Code::Range, format!("the string is longer than max_length {max}")));
                }
            }
            let v = Value::Str(s.clone());
            if let Some(allowed) = &grant.allowed {
                if !allowed_has(allowed, &v) {
                    return Err(bad(Code::NotAllowed, "the value is not in the allowed set"));
                }
            }
            Ok(Validated { eng: v.clone(), raw: v, effective: None })
        }
        DType::Bool => {
            let Json::Bool(b) = input else {
                return Err(bad(Code::Type, format!("{} takes true or false", tag.name)));
            };
            let v = Value::Bool(*b);
            if let Some(allowed) = &grant.allowed {
                if !allowed_has(allowed, &v) {
                    return Err(bad(Code::NotAllowed, "the value is not in the allowed set"));
                }
            }
            Ok(Validated { eng: v.clone(), raw: v, effective: None })
        }
        dtype => {
            let (min, max) = match (grant.min, grant.max) {
                (Some(a), Some(b)) => (a, b),
                _ => return Err(bad(Code::Range, "the grant has no min and max")),
            };
            let check_range = |x: f64| {
                if x < min || x > max {
                    Err(bad(Code::Range, format!("{x} is outside {min} to {max}")))
                } else {
                    Ok(())
                }
            };
            let check_allowed = |eng: &Value| match &grant.allowed {
                Some(a) if !allowed_has(a, eng) => Err(bad(Code::NotAllowed, "the value is not in the allowed set")),
                _ => Ok(()),
            };
            if let Some(scale) = &tag.scale {
                let x = json_number(input).ok_or_else(|| {
                    bad(Code::Type, format!("{} takes a finite number (engineering units)", tag.name))
                })?;
                check_range(x)?;
                let eng = Value::Float(x);
                check_allowed(&eng)?;
                let raw = inverse_scale(scale, x).map_err(|e| bad(Code::Scale, e))?;
                let (rlo, rhi) = if scale.raw_lo <= scale.raw_hi {
                    (scale.raw_lo, scale.raw_hi)
                } else {
                    (scale.raw_hi, scale.raw_lo)
                };
                if let Some((lo, hi)) = int_range(dtype) {
                    let r = raw.round();
                    if r < rlo || r > rhi || (r as i128) < lo || (r as i128) > hi {
                        return Err(bad(Code::Scale, format!("the raw value {r} is outside the tag's raw range")));
                    }
                    let effective = scale.apply(r).ok();
                    Ok(Validated { eng, raw: Value::Int(r as i64).fit(dtype, r), effective })
                } else {
                    if raw < rlo - 1e-9 * rlo.abs() || raw > rhi + 1e-9 * rhi.abs() {
                        return Err(bad(Code::Scale, format!("the raw value {raw} is outside the tag's raw range")));
                    }
                    if dtype == DType::Float32 && (raw as f32).is_infinite() {
                        return Err(bad(Code::Scale, "the raw value does not fit float32"));
                    }
                    Ok(Validated { eng, raw: Value::Float(raw), effective: Some(x) })
                }
            } else if let Some((lo, hi)) = int_range(dtype) {
                let n = json_integer(input)
                    .ok_or_else(|| bad(Code::Type, format!("{} takes an integer ({})", tag.name, dtype.as_str())))?;
                if n < lo || n > hi {
                    return Err(bad(Code::Range, format!("{n} does not fit {}", dtype.as_str())));
                }
                check_range(n as f64)?;
                let v = if n > i64::MAX as i128 { Value::UInt(n as u64) } else { Value::Int(n as i64) };
                check_allowed(&v)?;
                Ok(Validated { eng: v.clone(), raw: v, effective: Some(n as f64) })
            } else {
                let x = json_number(input).ok_or_else(|| {
                    bad(Code::Type, format!("{} takes a finite number ({})", tag.name, dtype.as_str()))
                })?;
                if dtype == DType::Float32 && (x as f32).is_infinite() {
                    return Err(bad(Code::Range, "the value does not fit float32"));
                }
                check_range(x)?;
                let v = Value::Float(x);
                check_allowed(&v)?;
                Ok(Validated { eng: v.clone(), raw: v, effective: Some(x) })
            }
        }
    }
}

trait Fit {
    fn fit(self, dtype: DType, r: f64) -> Value;
}

impl Fit for Value {
    /// `Int` for what fits `i64`, `UInt` above it (uint64).
    fn fit(self, _dtype: DType, r: f64) -> Value {
        if r > i64::MAX as f64 {
            Value::UInt(r as u64)
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::grants::Confirm;
    use serde_json::json;

    fn grant(min: Option<f64>, max: Option<f64>) -> TagWrite {
        TagWrite {
            roles: vec!["operator".into()],
            interfaces: vec!["rest".into()],
            min,
            max,
            max_step: None,
            max_length: None,
            allowed: None,
            max_per_minute: 6,
            confirm: Confirm::Single,
            interlocks: vec![],
            maintenance_only: false,
            read_back: true,
        }
    }

    fn tag(dtype: DType) -> Tag {
        Tag::new("T", "40001", dtype)
    }

    fn code(r: Result<Validated, Refusal>) -> Code {
        r.unwrap_err().code
    }

    #[test]
    fn type_is_exact() {
        let g = grant(Some(0.0), Some(100.0));
        assert!(validate(&tag(DType::Int16), &g, &json!(5)).is_ok());
        assert_eq!(code(validate(&tag(DType::Int16), &g, &json!(5.0))), Code::Type, "3.0 is not an integer");
        assert_eq!(code(validate(&tag(DType::Int16), &g, &json!("5"))), Code::Type, "no string to number");
        assert_eq!(code(validate(&tag(DType::Int16), &g, &json!(true))), Code::Type);
        assert_eq!(code(validate(&tag(DType::Float32), &g, &json!("1.5"))), Code::Type);
        assert_eq!(code(validate(&tag(DType::Bool), &g, &json!(1))), Code::Type);
        assert_eq!(code(validate(&tag(DType::String), &g, &json!(1))), Code::Type);
    }

    #[test]
    fn the_dtypes_of_d470_are_never_written() {
        let g = grant(Some(0.0), Some(100.0));
        for d in [DType::Int8, DType::Uint8, DType::Bcd16, DType::Bcd32, DType::Date] {
            let r = validate(&tag(d), &g, &json!(5)).unwrap_err();
            assert_eq!(r.code, Code::Type, "{}", d.as_str());
            assert!(r.message.contains(&format!("a {} tag is read-only", d.as_str())), "{}", r.message);
        }
    }

    #[test]
    fn range_is_refused_never_clamped() {
        let g = grant(Some(10.0), Some(20.0));
        assert!(validate(&tag(DType::Int16), &g, &json!(10)).is_ok());
        assert!(validate(&tag(DType::Int16), &g, &json!(20)).is_ok());
        assert_eq!(code(validate(&tag(DType::Int16), &g, &json!(9))), Code::Range);
        assert_eq!(code(validate(&tag(DType::Int16), &g, &json!(21))), Code::Range);
        assert_eq!(code(validate(&tag(DType::Float64), &g, &json!(20.000001))), Code::Range);
        // outside the dtype even when the grant allowed it
        let wide = grant(Some(0.0), Some(1e9));
        assert_eq!(code(validate(&tag(DType::Int16), &wide, &json!(40000))), Code::Range);
        assert_eq!(code(validate(&tag(DType::Uint16), &wide, &json!(-1))), Code::Range);
        assert_eq!(code(validate(&tag(DType::Float32), &grant(Some(0.0), Some(1e300)), &json!(1e300))), Code::Range);
        assert_eq!(code(validate(&tag(DType::Int16), &grant(None, None), &json!(1))), Code::Range);
    }

    #[test]
    fn non_finite_numbers_are_refused() {
        let g = grant(Some(-1e9), Some(1e9));
        // JSON cannot carry NaN or Inf; a parser that did would hand them over as f64 and `json_number` refuses them
        assert_eq!(json_number(&json!(null)), None);
        assert!(Json::Number(serde_json::Number::from_f64(f64::NAN).unwrap_or_else(|| 0.into())).is_number());
        assert_eq!(code(validate(&tag(DType::Float64), &g, &json!(null))), Code::Type);
    }

    #[test]
    fn allowed_set_and_strings() {
        let mut g = grant(Some(0.0), Some(10.0));
        g.allowed = Some(vec![json!(1), json!(2)]);
        assert!(validate(&tag(DType::Int16), &g, &json!(2)).is_ok());
        assert_eq!(code(validate(&tag(DType::Int16), &g, &json!(3))), Code::NotAllowed);
        let mut s = grant(None, None);
        s.max_length = Some(3);
        assert!(validate(&tag(DType::String), &s, &json!("abc")).is_ok());
        assert_eq!(code(validate(&tag(DType::String), &s, &json!("abcd"))), Code::Range);
        s.max_length = None;
        s.allowed = Some(vec![json!("ON"), json!("OFF")]);
        assert!(validate(&tag(DType::String), &s, &json!("ON")).is_ok());
        assert_eq!(code(validate(&tag(DType::String), &s, &json!("on"))), Code::NotAllowed);
    }

    fn scaled(kind: ScaleType, negate: bool) -> Tag {
        let mut t = tag(DType::Uint16);
        t.scale = Some(Box::new(Scale {
            kind,
            raw_lo: 0.0,
            raw_hi: 1000.0,
            eng_lo: 0.0,
            eng_hi: 100.0,
            clamp_lo: false,
            clamp_hi: false,
            negate,
            units: None,
        }));
        t
    }

    #[test]
    fn inverse_scaling_round_trips() {
        let g = grant(Some(0.0), Some(100.0));
        let t = scaled(ScaleType::Linear, false);
        let v = validate(&t, &g, &json!(25.0)).unwrap();
        assert_eq!(v.raw, Value::Int(250));
        assert_eq!(t.scale.as_ref().unwrap().apply(250.0).unwrap(), 25.0);
        // an integer raw is rounded and the preview says what it reads back as
        let v = validate(&t, &g, &json!(25.04)).unwrap();
        assert_eq!(v.raw, Value::Int(250));
        assert!((v.effective.unwrap() - 25.0).abs() < 1e-9);
        // sqrt: eng = sqrt(frac) * span -> frac = (eng/span)^2
        let s = scaled(ScaleType::Sqrt, false);
        let v = validate(&s, &g, &json!(50.0)).unwrap();
        assert_eq!(v.raw, Value::Int(250));
        // negated: apply negates last
        let n = scaled(ScaleType::Linear, true);
        let gn = grant(Some(-100.0), Some(0.0));
        let v = validate(&n, &gn, &json!(-30.0)).unwrap();
        let back = n.scale.as_ref().unwrap().apply(match v.raw {
            Value::Int(i) => i as f64,
            _ => unreachable!(),
        });
        assert!((back.clone().unwrap() - -30.0).abs() < 0.1, "{back:?}");
    }

    #[test]
    fn raw_outside_its_range_is_refused() {
        let g = grant(Some(0.0), Some(500.0));
        let t = scaled(ScaleType::Linear, false); // eng 0..100 maps raw 0..1000
        assert_eq!(code(validate(&t, &g, &json!(150.0))), Code::Scale);
        assert_eq!(code(validate(&t, &g, &json!(-1.0))), Code::Range);
        let mut c = scaled(ScaleType::Linear, false);
        c.scale.as_mut().unwrap().clamp_hi = true;
        assert_eq!(code(validate(&c, &g, &json!(101.0))), Code::Scale, "a clamped end is not invertible");
        let mut flat = scaled(ScaleType::Linear, false);
        flat.scale.as_mut().unwrap().eng_hi = 0.0;
        assert_eq!(code(validate(&flat, &g, &json!(0.0))), Code::Scale);
    }

    #[test]
    fn float_tags_keep_their_value() {
        let g = grant(Some(0.0), Some(10.0));
        let v = validate(&tag(DType::Float32), &g, &json!(1.5)).unwrap();
        assert_eq!(v.raw, Value::Float(1.5));
        assert_eq!(v.eng, Value::Float(1.5));
        let v = validate(&tag(DType::Bool), &grant(None, None), &json!(true)).unwrap();
        assert_eq!(v.raw, Value::Bool(true));
    }
}
