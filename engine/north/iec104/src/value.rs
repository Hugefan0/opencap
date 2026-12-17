//! A tag value as an information element of an IEC 104 type, with the quality bits (IV, NT, SB, BL, OV) that
//! opencap's quality and the value itself call for (`docs/spikes/iec104.md` section 5.3).
//!
//! | opencap quality | bits sent |
//! |---|---|
//! | `good` | none |
//! | `bad_comm` | NT + IV (the last value) |
//! | `stale` with a value | NT (the last value) |
//! | never read (no value) | IV + NT, value 0 |
//! | `bad_config`, `bad_decode` | IV |
//!
//! A value that cannot be sent as the type says (text for a float, a number outside the range of a 16-bit integer, a
//! non-finite float) is never sent as a good value: the nearest value the type holds goes out with IV, and OV for a
//! measurand that was out of range. SB (substituted) and BL (blocked) are never set: the tag store has no such state.
//! A counter has no NT or OV bit, so every bad quality is IV there.

use opencap_core::config::iec104_server::Iec104Type;
use opencap_core::value::{Quality, TagValue, Value};
use opencap_iec104::asdu::{Element, Family, Quality as Qds};

/// The family of ASDU types a map entry type sends as.
pub fn family(kind: Iec104Type) -> Family {
    match kind {
        Iec104Type::SinglePoint => Family::SinglePoint,
        Iec104Type::DoublePoint => Family::DoublePoint,
        Iec104Type::StepPosition => Family::StepPosition,
        Iec104Type::Bitstring => Family::Bitstring,
        Iec104Type::Normalized => Family::Normalized,
        Iec104Type::Scaled => Family::Scaled,
        Iec104Type::Float => Family::Float,
        Iec104Type::Counter => Family::IntegratedTotals,
    }
}

/// The quality the tag's state gives before the value is looked at. `value` is whether the tag has one.
fn base_quality(tv: Option<&TagValue>) -> Qds {
    let mut q = Qds::default();
    let Some(tv) = tv else {
        // not in the store at all: never read
        q.invalid = true;
        q.not_topical = true;
        return q;
    };
    match tv.quality {
        Quality::Good => {}
        Quality::BadComm => {
            q.invalid = true;
            q.not_topical = true;
        }
        Quality::Stale => q.not_topical = true,
        Quality::BadConfig | Quality::BadDecode => q.invalid = true,
    }
    if tv.value.is_none() {
        q.invalid = true;
        // a configuration or decode error says why there is no value; anything else means it was never read
        if !matches!(tv.quality, Quality::BadConfig | Quality::BadDecode) {
            q.not_topical = true;
        }
    }
    q
}

/// A number from a value: a bool is 0 or 1, text and lists are not numbers.
fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        other => other.as_f64(),
    }
}

/// `n` rounded to an integer within `lo..=hi`: the integer, and whether `n` was outside (then the nearest bound).
fn clamp_round(n: f64, lo: i64, hi: i64) -> (i64, bool) {
    if n.is_nan() {
        return (0, true);
    }
    let r = n.round();
    if r < lo as f64 {
        (lo, true)
    } else if r > hi as f64 {
        (hi, true)
    } else {
        (r as i64, false)
    }
}

/// The information element for a tag of `kind`: `tv` is the tag store's entry (`None`: the tag is not there).
pub fn element(kind: Iec104Type, tv: Option<&TagValue>) -> Element {
    let mut q = base_quality(tv);
    let value = tv.and_then(|t| t.value.as_ref());
    // `None`: no value to convert, the zero of the type goes out (the quality already says IV)
    let n = value.and_then(number);
    let unusable = value.is_some() && n.is_none();
    if unusable {
        q.invalid = true;
    }
    let out_of_range = |q: &mut Qds| {
        q.invalid = true;
        q.overflow = true;
    };
    match kind {
        Iec104Type::SinglePoint => Element::Single { on: n.is_some_and(|n| n != 0.0 && !n.is_nan()), quality: q },
        Iec104Type::DoublePoint => {
            let state = match (value, n) {
                (Some(Value::Bool(b)), _) => {
                    if *b {
                        2
                    } else {
                        1
                    }
                }
                (_, Some(n)) => {
                    let (s, out) = clamp_round(n, 0, 3);
                    if out {
                        q.invalid = true;
                        3
                    } else {
                        s as u8
                    }
                }
                // nothing to say: indeterminate
                _ => 3,
            };
            Element::Double { state, quality: q }
        }
        Iec104Type::StepPosition => {
            let (v, out) = clamp_round(n.unwrap_or(0.0), -64, 63);
            if out && n.is_some() {
                out_of_range(&mut q);
            }
            Element::Step { value: v as i8, transient: false, quality: q }
        }
        Iec104Type::Bitstring => {
            let bits = match value {
                Some(Value::UInt(u)) => u32::try_from(*u).map_err(|_| ()),
                Some(other) => match number(other) {
                    Some(f) if f.is_finite() => {
                        let r = f.round();
                        if (0.0..=f64::from(u32::MAX)).contains(&r) {
                            Ok(r as u32)
                        } else if (f64::from(i32::MIN)..0.0).contains(&r) {
                            // a signed 32-bit tag: its two's complement is the bit pattern
                            Ok(r as i32 as u32)
                        } else {
                            Err(())
                        }
                    }
                    _ => Err(()),
                },
                None => Ok(0),
            };
            let bits = bits.unwrap_or_else(|_| {
                // text is already IV; a number the 32 bits cannot hold is out of range
                if n.is_some() {
                    out_of_range(&mut q);
                }
                0
            });
            Element::Bits { value: bits, quality: q }
        }
        Iec104Type::Normalized => {
            let scaled = n.filter(|n| n.is_finite()).map(|n| n * 32768.0);
            if n.is_some() && scaled.is_none() {
                out_of_range(&mut q);
            }
            // 1.0 is one step above the range: it goes out as the largest value without a flag
            let (v, out) = match scaled {
                Some(s) if s.round() == 32768.0 => (32767, false),
                Some(s) => clamp_round(s, -32768, 32767),
                None => (0, false),
            };
            if out {
                out_of_range(&mut q);
            }
            Element::Normalized { value: v as i16, quality: Some(q) }
        }
        Iec104Type::Scaled => {
            let (v, out) = match n.filter(|n| n.is_finite()) {
                Some(n) => clamp_round(n, i64::from(i16::MIN), i64::from(i16::MAX)),
                None => (0, n.is_some()),
            };
            if out {
                out_of_range(&mut q);
            }
            Element::Scaled { value: v as i16, quality: q }
        }
        Iec104Type::Float => {
            let v = match n {
                Some(f) if f.is_finite() => {
                    let g = f as f32;
                    if g.is_finite() {
                        g
                    } else {
                        out_of_range(&mut q);
                        if f > 0.0 {
                            f32::MAX
                        } else {
                            f32::MIN
                        }
                    }
                }
                Some(f) if f.is_infinite() => {
                    out_of_range(&mut q);
                    if f > 0.0 {
                        f32::MAX
                    } else {
                        f32::MIN
                    }
                }
                Some(_) => {
                    // NaN
                    q.invalid = true;
                    0.0
                }
                None => 0.0,
            };
            Element::Float { value: v, quality: q }
        }
        Iec104Type::Counter => {
            let (v, out) = match n.filter(|n| n.is_finite()) {
                Some(n) => clamp_round(n, i64::from(i32::MIN), i64::from(i32::MAX)),
                None => (0, n.is_some()),
            };
            Element::Counter {
                value: v as i32,
                sequence: 0,
                carry: false,
                adjusted: false,
                invalid: q.invalid || q.not_topical || out,
            }
        }
    }
}

/// Whether `new` is a change worth sending after `last` was sent: any difference in value or quality bits; for a
/// measurand with a `deadband`, a move of more than the deadband (a change of quality is always sent).
pub fn significant(last: &Element, new: &Element, deadband: f64) -> bool {
    if last == new {
        return false;
    }
    if deadband <= 0.0 {
        return true;
    }
    let (a, b) = match (last, new) {
        (Element::Float { value: a, quality: qa }, Element::Float { value: b, quality: qb }) if qa == qb => {
            (f64::from(*a), f64::from(*b))
        }
        (Element::Scaled { value: a, quality: qa }, Element::Scaled { value: b, quality: qb }) if qa == qb => {
            (f64::from(*a), f64::from(*b))
        }
        (Element::Normalized { value: a, quality: qa }, Element::Normalized { value: b, quality: qb }) if qa == qb => {
            (f64::from(*a) / 32768.0, f64::from(*b) / 32768.0)
        }
        _ => return true,
    };
    (b - a).abs() > deadband
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencap_core::value::now_utc;

    fn good(v: Value) -> TagValue {
        TagValue::new(Some(v), Quality::Good, Some(now_utc()))
    }

    fn q(el: &Element) -> u8 {
        match el {
            Element::Single { quality, .. }
            | Element::Double { quality, .. }
            | Element::Step { quality, .. }
            | Element::Bits { quality, .. }
            | Element::Scaled { quality, .. }
            | Element::Float { quality, .. } => quality.octet(),
            Element::Normalized { quality, .. } => quality.map(|q| q.octet()).unwrap(),
            Element::Counter { invalid, .. } => u8::from(*invalid) << 7,
        }
    }

    const IV: u8 = 0x80;
    const NT: u8 = 0x40;
    const OV: u8 = 0x01;

    #[test]
    fn a_good_value_has_no_quality_bits() {
        for (kind, v) in [
            (Iec104Type::SinglePoint, Value::Bool(true)),
            (Iec104Type::DoublePoint, Value::Bool(false)),
            (Iec104Type::StepPosition, Value::Int(-5)),
            (Iec104Type::Bitstring, Value::Int(0xDEAD_BEEF)),
            (Iec104Type::Normalized, Value::Float(0.5)),
            (Iec104Type::Scaled, Value::Int(-1234)),
            (Iec104Type::Float, Value::Float(231.5)),
            (Iec104Type::Counter, Value::Int(123_456)),
        ] {
            assert_eq!(q(&element(kind, Some(&good(v)))), 0, "{kind:?}");
        }
    }

    #[test]
    fn values_by_type() {
        let e = |kind, v| element(kind, Some(&good(v)));
        assert!(matches!(e(Iec104Type::SinglePoint, Value::Bool(true)), Element::Single { on: true, .. }));
        assert!(matches!(e(Iec104Type::SinglePoint, Value::Int(0)), Element::Single { on: false, .. }));
        assert!(matches!(e(Iec104Type::SinglePoint, Value::Float(0.2)), Element::Single { on: true, .. }));
        assert!(matches!(e(Iec104Type::DoublePoint, Value::Bool(true)), Element::Double { state: 2, .. }));
        assert!(matches!(e(Iec104Type::DoublePoint, Value::Bool(false)), Element::Double { state: 1, .. }));
        assert!(matches!(e(Iec104Type::DoublePoint, Value::Int(0)), Element::Double { state: 0, .. }));
        assert!(matches!(e(Iec104Type::DoublePoint, Value::Int(3)), Element::Double { state: 3, .. }));
        assert!(matches!(e(Iec104Type::StepPosition, Value::Float(-63.6)), Element::Step { value: -64, .. }));
        assert!(matches!(e(Iec104Type::Bitstring, Value::Int(-1)), Element::Bits { value: 0xFFFF_FFFF, .. }));
        assert!(matches!(
            e(Iec104Type::Bitstring, Value::UInt(4_000_000_000)),
            Element::Bits { value: 4_000_000_000, .. }
        ));
        assert!(matches!(e(Iec104Type::Normalized, Value::Float(-1.0)), Element::Normalized { value: -32768, .. }));
        assert!(matches!(e(Iec104Type::Normalized, Value::Float(0.5)), Element::Normalized { value: 16384, .. }));
        assert!(matches!(e(Iec104Type::Scaled, Value::Float(2.5)), Element::Scaled { value: 3, .. }));
        assert!(matches!(e(Iec104Type::Scaled, Value::Float(-2.5)), Element::Scaled { value: -3, .. }));
        assert!(matches!(e(Iec104Type::Float, Value::Int(7)), Element::Float { value, .. } if value == 7.0));
        assert!(matches!(e(Iec104Type::Counter, Value::Int(-9)), Element::Counter { value: -9, invalid: false, .. }));
        assert!(matches!(e(Iec104Type::Counter, Value::Float(9.6)), Element::Counter { value: 10, .. }));
    }

    #[test]
    fn the_quality_of_the_tag_becomes_the_bits() {
        let with = |quality, value: Option<Value>| TagValue::new(value, quality, Some(now_utc()));
        let some = Some(Value::Float(1.0));
        let f = |tv: &TagValue| element(Iec104Type::Float, Some(tv));
        assert_eq!(q(&f(&with(Quality::Good, some.clone()))), 0);
        assert_eq!(q(&f(&with(Quality::BadComm, some.clone()))), IV | NT, "bad_comm: IV and NT, the last value");
        assert_eq!(q(&f(&with(Quality::Stale, some.clone()))), NT, "stale with a value: NT");
        assert_eq!(q(&f(&with(Quality::BadConfig, some.clone()))), IV);
        assert_eq!(q(&f(&with(Quality::BadDecode, some.clone()))), IV);
        // the last value stays
        assert!(matches!(f(&with(Quality::BadComm, some)), Element::Float { value, .. } if value == 1.0));
        // never read: no value
        assert_eq!(q(&f(&with(Quality::BadComm, None))), IV | NT);
        assert_eq!(q(&f(&with(Quality::Stale, None))), IV | NT);
        assert_eq!(q(&f(&with(Quality::BadConfig, None))), IV, "a configuration error is not 'never read'");
        assert_eq!(q(&f(&with(Quality::BadDecode, None))), IV);
        assert_eq!(q(&element(Iec104Type::Float, None)), IV | NT, "a tag that is not in the store");
        assert!(matches!(element(Iec104Type::Float, None), Element::Float { value, .. } if value == 0.0));
        // a single point carries the same bits in its high nibble
        let sp = element(Iec104Type::SinglePoint, Some(&with(Quality::Stale, Some(Value::Bool(true)))));
        assert!(matches!(sp, Element::Single { on: true, quality } if quality.octet() == NT));
        // a counter has IV only
        let c = element(Iec104Type::Counter, Some(&with(Quality::Stale, Some(Value::Int(5)))));
        assert!(matches!(c, Element::Counter { value: 5, invalid: true, .. }));
    }

    #[test]
    fn a_value_the_type_cannot_hold_is_never_sent_as_good() {
        let e = |kind, v| element(kind, Some(&good(v)));
        assert_eq!(q(&e(Iec104Type::Float, Value::Str("x".into()))), IV);
        assert_eq!(q(&e(Iec104Type::SinglePoint, Value::Str("x".into()))), IV);
        assert_eq!(q(&e(Iec104Type::Float, Value::Float(f64::NAN))), IV);
        assert_eq!(q(&e(Iec104Type::Float, Value::Float(1e300))), IV | OV);
        assert!(
            matches!(e(Iec104Type::Float, Value::Float(-1e300)), Element::Float { value, .. } if value == f32::MIN)
        );
        assert_eq!(q(&e(Iec104Type::Float, Value::Float(f64::INFINITY))), IV | OV);
        assert!(matches!(e(Iec104Type::Scaled, Value::Int(70_000)), Element::Scaled { value: 32767, .. }));
        assert_eq!(q(&e(Iec104Type::Scaled, Value::Int(70_000))), IV | OV);
        assert_eq!(q(&e(Iec104Type::Scaled, Value::Int(-32768))), 0);
        assert_eq!(q(&e(Iec104Type::StepPosition, Value::Int(64))), IV | OV);
        assert!(matches!(e(Iec104Type::StepPosition, Value::Int(64)), Element::Step { value: 63, .. }));
        assert_eq!(q(&e(Iec104Type::Normalized, Value::Float(1.5))), IV | OV);
        assert_eq!(
            q(&e(Iec104Type::Normalized, Value::Float(1.0))),
            0,
            "1.0 is one step above the range, sent as the largest"
        );
        assert_eq!(q(&e(Iec104Type::Bitstring, Value::Int(-5_000_000_000))), IV | OV);
        assert_eq!(q(&e(Iec104Type::Bitstring, Value::UInt(u64::MAX))), IV | OV);
        assert_eq!(q(&e(Iec104Type::Counter, Value::Int(5_000_000_000))), 0x80);
        assert!(matches!(e(Iec104Type::Counter, Value::Int(5_000_000_000)), Element::Counter { value: i32::MAX, .. }));
        assert!(
            matches!(e(Iec104Type::DoublePoint, Value::Int(7)), Element::Double { state: 3, quality } if quality.invalid)
        );
        assert!(
            matches!(e(Iec104Type::DoublePoint, Value::Str("x".into())), Element::Double { state: 3, quality } if quality.invalid)
        );
    }

    #[test]
    fn a_change_is_significant_by_value_quality_and_deadband() {
        let f = |v: f32, iv: bool| Element::Float { value: v, quality: Qds { invalid: iv, ..Qds::default() } };
        assert!(!significant(&f(1.0, false), &f(1.0, false), 0.0));
        assert!(significant(&f(1.0, false), &f(1.0001, false), 0.0));
        assert!(!significant(&f(1.0, false), &f(1.4, false), 0.5), "inside the deadband");
        assert!(significant(&f(1.0, false), &f(1.6, false), 0.5));
        assert!(significant(&f(1.0, false), &f(1.0, true), 0.5), "a quality change is always sent");
        let s = |v: i16| Element::Scaled { value: v, quality: Qds::default() };
        assert!(!significant(&s(10), &s(12), 2.0) && significant(&s(10), &s(13), 2.0));
        let n = |v: i16| Element::Normalized { value: v, quality: Some(Qds::default()) };
        assert!(!significant(&n(0), &n(1000), 0.05) && significant(&n(0), &n(2000), 0.05));
        let sp = |on| Element::Single { on, quality: Qds::default() };
        assert!(significant(&sp(false), &sp(true), 0.0));
    }
}
