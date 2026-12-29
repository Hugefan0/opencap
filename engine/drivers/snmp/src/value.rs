//! An SNMP value and how it becomes a tag value of a given dtype. Pure: vectors `snmp/values`.
//!
//! The rules (D-362):
//! - a number reads as any integer or float dtype when it fits (`bad_decode` when it does not), a text that is a
//!   decimal number too (some agents report `21.5` as an OCTET STRING);
//! - `bool`: 0 and 2 are false, 1 is true (SNMP's TruthValue is true(1) and false(2), and a status of 1 up, 2 down reads
//!   the same way); anything else is `bad_decode`;
//! - `string`: text as is when it is printable UTF-8, otherwise hexadecimal pairs with colons (`00:1b:21:3c:4d:5e`, a
//!   MAC address); an IpAddress and an OBJECT IDENTIFIER as dotted text; a number as its decimal digits;
//! - `noSuchObject`, `noSuchInstance` and `endOfMibView` are `bad_config` (the agent does not have the object);
//! - an Opaque that holds a float or a double (net-snmp's `9f78` and `9f79` forms) is that number.

use opentag_core::config::DType;
use opentag_core::decode::{float, integer, whole, DecodeError};
use opentag_core::time::Timestamp;
use opentag_core::value::{Quality, TagValue, Value};

use crate::names;

/// What the agent sent for one object, owned.
#[derive(Debug, Clone, PartialEq)]
pub enum Raw {
    Integer(i64),
    Counter32(u32),
    Gauge32(u32),
    TimeTicks(u32),
    Counter64(u64),
    Octets(Vec<u8>),
    IpAddress([u8; 4]),
    Oid(Vec<u32>),
    Opaque(Vec<u8>),
    Boolean(bool),
    Null,
    NoSuchObject,
    NoSuchInstance,
    EndOfMibView,
    /// A type that is not an SNMP data type (a PDU, a sequence).
    Other,
}

impl Raw {
    /// The type as net-snmp names it.
    pub fn type_name(&self) -> &'static str {
        match self {
            Raw::Integer(_) => "INTEGER",
            Raw::Counter32(_) => "Counter32",
            Raw::Gauge32(_) => "Gauge32",
            Raw::TimeTicks(_) => "TimeTicks",
            Raw::Counter64(_) => "Counter64",
            Raw::Octets(_) => "OCTET STRING",
            Raw::IpAddress(_) => "IpAddress",
            Raw::Oid(_) => "OBJECT IDENTIFIER",
            Raw::Opaque(_) => "Opaque",
            Raw::Boolean(_) => "BOOLEAN",
            Raw::Null => "NULL",
            Raw::NoSuchObject => "noSuchObject",
            Raw::NoSuchInstance => "noSuchInstance",
            Raw::EndOfMibView => "endOfMibView",
            Raw::Other => "unsupported type",
        }
    }

    /// The agent has no such object (an exception value, RFC 3416 section 4.2.1).
    pub fn is_missing(&self) -> bool {
        matches!(self, Raw::NoSuchObject | Raw::NoSuchInstance | Raw::EndOfMibView)
    }

    fn number(&self) -> Option<Num> {
        match self {
            Raw::Integer(i) => Some(Num::Int(i128::from(*i))),
            Raw::Counter32(u) | Raw::Gauge32(u) | Raw::TimeTicks(u) => Some(Num::Int(i128::from(*u))),
            Raw::Counter64(u) => Some(Num::Int(i128::from(*u))),
            Raw::Boolean(b) => Some(Num::Int(i128::from(*b))),
            Raw::Octets(b) => decimal(b),
            Raw::Opaque(b) => float_of_opaque(b).map(Num::Float),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Num {
    Int(i128),
    Float(f64),
}

/// A decimal number written as text: `42`, `-7`, `21.5`, `1e3`.
fn decimal(bytes: &[u8]) -> Option<Num> {
    let s = std::str::from_utf8(bytes).ok()?.trim();
    if s.is_empty() || s.len() > 40 {
        return None;
    }
    if let Ok(i) = s.parse::<i128>() {
        return Some(Num::Int(i));
    }
    let digits = s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+' | b'e' | b'E'));
    digits.then(|| s.parse::<f64>().ok().filter(|f| f.is_finite()).map(Num::Float)).flatten()
}

/// net-snmp's Opaque float (`9f 78 04` and four bytes) and double (`9f 79 08` and eight bytes).
pub fn float_of_opaque(b: &[u8]) -> Option<f64> {
    match b {
        [0x9f, 0x78, 0x04, rest @ ..] if rest.len() == 4 => Some(f64::from(f32::from_be_bytes(rest.try_into().ok()?))),
        [0x9f, 0x79, 0x08, rest @ ..] if rest.len() == 8 => Some(f64::from_be_bytes(rest.try_into().ok()?)),
        _ => None,
    }
    .filter(|f| f.is_finite())
}

/// Text that can be shown as it is: valid UTF-8 and no control characters but tab, line feed and carriage return.
fn printable(b: &[u8]) -> Option<&str> {
    let s = std::str::from_utf8(b).ok()?;
    s.chars().all(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r')).then_some(s)
}

/// Bytes as hexadecimal pairs separated by colons.
pub fn hex_colons(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(":")
}

/// The text of a value, for a `string` tag and for browse descriptions.
pub fn as_text(raw: &Raw) -> Option<String> {
    Some(match raw {
        Raw::Octets(b) | Raw::Opaque(b) => match printable(b) {
            Some(s) if !matches!(raw, Raw::Opaque(_)) => s.to_string(),
            _ => hex_colons(b),
        },
        Raw::IpAddress(a) => format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]),
        Raw::Oid(o) => names::dotted(o),
        Raw::Integer(i) => i.to_string(),
        Raw::Counter32(u) | Raw::Gauge32(u) | Raw::TimeTicks(u) => u.to_string(),
        Raw::Counter64(u) => u.to_string(),
        Raw::Boolean(b) => b.to_string(),
        _ => return None,
    })
}

/// Why a dtype has no SNMP reading at all (D-470), found when the tags are planned.
pub fn no_snmp_form(dtype: DType) -> Option<&'static str> {
    match dtype {
        DType::Bcd16 | DType::Bcd32 => Some("SNMP numbers are binary, not BCD: use an integer dtype"),
        DType::Date => Some(
            "an SNMP DateAndTime is an octet string whose form depends on the agent: read it with dtype string (TimeTicks reads as uint32)",
        ),
        _ => None,
    }
}

/// The tag value a GET reply and a notification both give for `raw` read as `dtype`, stamped `ts`: good, or the quality
/// [`decode`] gives it (D-362, D-500).
pub fn to_tag_value(raw: &Raw, dtype: DType, ts: Timestamp) -> TagValue {
    match decode(raw, dtype) {
        Ok(v) => TagValue::good(v, ts),
        Err(e) => {
            tracing::debug!(reason = %e, quality = e.quality.as_str(), "snmp.decode");
            TagValue::bad(e.quality, Some(ts))
        }
    }
}

/// The tag value of `raw` read as `dtype`.
pub fn decode(raw: &Raw, dtype: DType) -> Result<Value, DecodeError> {
    if raw.is_missing() {
        let why = format!("the agent has no such object ({})", raw.type_name());
        return Err(DecodeError::new(Quality::BadConfig, why));
    }
    if matches!(raw, Raw::Null | Raw::Other) {
        return Err(format!("the agent sent {}", raw.type_name()).into());
    }
    if dtype == DType::String {
        return Ok(Value::Str(as_text(raw).ok_or("no text form")?));
    }
    let number = raw.number().ok_or_else(|| format!("{} cannot be read as {dtype}", raw.type_name()))?;
    if matches!(dtype, DType::Float32 | DType::Float64) {
        return Ok(match number {
            Num::Int(n) => float(n as f64, dtype),
            Num::Float(f) => float(f, dtype),
        }?);
    }
    let n = match number {
        Num::Int(n) => n,
        Num::Float(f) => whole(f).ok_or_else(|| format!("{f} is not a whole number for {dtype}"))?,
    };
    match (dtype, n) {
        (DType::Bool, 0 | 2) => Ok(Value::Bool(false)),
        (DType::Bool, 1) => Ok(Value::Bool(true)),
        (DType::Bool, _) => Err(format!("{n} is not 0, 1 or 2 for bool").into()),
        _ => integer(n, dtype).map_err(|e| format!("{} {e}", raw.type_name()).into()),
    }
}

/// The dtype a browse proposes for a value, `None` for a value no tag can hold.
pub fn dtype_of(raw: &Raw) -> Option<DType> {
    match raw {
        Raw::Integer(_) => Some(DType::Int32),
        Raw::Counter32(_) | Raw::Gauge32(_) | Raw::TimeTicks(_) => Some(DType::Uint32),
        Raw::Counter64(_) => Some(DType::Uint64),
        Raw::Octets(_) | Raw::IpAddress(_) | Raw::Oid(_) => Some(DType::String),
        Raw::Opaque(b) => Some(match b.as_slice() {
            [0x9f, 0x78, ..] => DType::Float32,
            [0x9f, 0x79, ..] => DType::Float64,
            _ => DType::String,
        }),
        Raw::Boolean(_) => Some(DType::Bool),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Raw {
        Raw::Octets(s.as_bytes().to_vec())
    }

    #[test]
    fn numbers_fit_or_are_refused() {
        assert_eq!(decode(&Raw::Integer(-5), DType::Int16), Ok(Value::Int(-5)));
        assert_eq!(decode(&Raw::Counter32(4_000_000_000), DType::Uint32), Ok(Value::Int(4_000_000_000)));
        assert_eq!(decode(&Raw::Counter32(4_000_000_000), DType::Int32).unwrap_err().quality, Quality::BadDecode);
        assert_eq!(decode(&Raw::Integer(-1), DType::Uint16).unwrap_err().quality, Quality::BadDecode);
        assert_eq!(decode(&Raw::Counter64(u64::MAX), DType::Uint64), Ok(Value::UInt(u64::MAX)));
        assert_eq!(decode(&Raw::Counter64(u64::MAX), DType::Int64).unwrap_err().quality, Quality::BadDecode);
        assert_eq!(decode(&Raw::TimeTicks(100), DType::Float64), Ok(Value::Float(100.0)));
        assert_eq!(decode(&Raw::Integer(7), DType::Float32), Ok(Value::Float(7.0)));
    }

    #[test]
    fn text_that_is_a_number() {
        assert_eq!(decode(&text("21.5"), DType::Float32), Ok(Value::Float(21.5)));
        assert_eq!(decode(&text(" 42 "), DType::Int32), Ok(Value::Int(42)));
        assert_eq!(decode(&text("4.0"), DType::Int32), Ok(Value::Int(4)));
        assert_eq!(decode(&text("4.5"), DType::Int32).unwrap_err().quality, Quality::BadDecode);
        assert_eq!(decode(&text("warm"), DType::Float32).unwrap_err().quality, Quality::BadDecode);
        assert_eq!(decode(&text("nan"), DType::Float32).unwrap_err().quality, Quality::BadDecode);
    }

    #[test]
    fn booleans_follow_truth_value() {
        for (raw, want) in [(0, false), (1, true), (2, false)] {
            assert_eq!(decode(&Raw::Integer(raw), DType::Bool), Ok(Value::Bool(want)));
        }
        assert_eq!(decode(&Raw::Integer(3), DType::Bool).unwrap_err().quality, Quality::BadDecode);
    }

    #[test]
    fn strings() {
        assert_eq!(decode(&text("Linux box"), DType::String), Ok(Value::Str("Linux box".into())));
        assert_eq!(
            decode(&Raw::Octets(vec![0, 0x1b, 0x21, 0x3c, 0x4d, 0x5e]), DType::String),
            Ok(Value::Str("00:1b:21:3c:4d:5e".into()))
        );
        assert_eq!(decode(&Raw::IpAddress([192, 0, 2, 7]), DType::String), Ok(Value::Str("192.0.2.7".into())));
        assert_eq!(
            decode(&Raw::Oid(vec![1, 3, 6, 1, 4, 1, 8072]), DType::String),
            Ok(Value::Str("1.3.6.1.4.1.8072".into()))
        );
        assert_eq!(decode(&Raw::Integer(3), DType::String), Ok(Value::Str("3".into())));
        assert_eq!(decode(&Raw::Octets(vec![0xff, 0xfe]), DType::String), Ok(Value::Str("ff:fe".into())));
        assert_eq!(decode(&Raw::Oid(vec![1, 3]), DType::Int32).unwrap_err().quality, Quality::BadDecode);
    }

    #[test]
    fn missing_objects_are_a_configuration_fault() {
        for raw in [Raw::NoSuchObject, Raw::NoSuchInstance, Raw::EndOfMibView] {
            assert_eq!(decode(&raw, DType::Int32).unwrap_err().quality, Quality::BadConfig);
            assert_eq!(decode(&raw, DType::String).unwrap_err().quality, Quality::BadConfig);
        }
        assert_eq!(decode(&Raw::Null, DType::Int32).unwrap_err().quality, Quality::BadDecode);
    }

    #[test]
    fn opaque_floats() {
        let f = Raw::Opaque([&[0x9f, 0x78, 0x04][..], &21.5f32.to_be_bytes()].concat());
        assert_eq!(decode(&f, DType::Float32), Ok(Value::Float(21.5)));
        assert_eq!(dtype_of(&f), Some(DType::Float32));
        let d = Raw::Opaque([&[0x9f, 0x79, 0x08][..], &(-0.25f64).to_be_bytes()].concat());
        assert_eq!(decode(&d, DType::Float64), Ok(Value::Float(-0.25)));
        assert_eq!(decode(&Raw::Opaque(vec![1, 2]), DType::Float32).unwrap_err().quality, Quality::BadDecode);
    }

    #[test]
    fn browse_dtypes() {
        assert_eq!(dtype_of(&Raw::Integer(1)), Some(DType::Int32));
        assert_eq!(dtype_of(&Raw::TimeTicks(1)), Some(DType::Uint32));
        assert_eq!(dtype_of(&Raw::Counter64(1)), Some(DType::Uint64));
        assert_eq!(dtype_of(&text("x")), Some(DType::String));
        assert_eq!(dtype_of(&Raw::Null), None);
        assert_eq!(dtype_of(&Raw::NoSuchObject), None);
    }
}
