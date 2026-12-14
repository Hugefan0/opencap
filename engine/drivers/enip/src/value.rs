//! What a tag reads from the bytes a reply holds. CIP data is little-endian. Pure.

use opencap_core::value::{Quality, Value};

use crate::address::StringKind;

/// A value that does not read: its quality and a reason for the log.
#[derive(Debug, Clone, PartialEq)]
pub struct Rejected {
    pub quality: Quality,
    pub reason: String,
}

fn rejected(reason: impl Into<String>) -> Rejected {
    Rejected { quality: Quality::BadDecode, reason: reason.into() }
}

/// Bytes a dtype occupies; `None` for a string (its length is in the data).
pub fn dtype_width(dtype: &str) -> Option<usize> {
    match dtype {
        "bool" | "int8" | "uint8" => Some(1),
        "int16" | "uint16" => Some(2),
        "int32" | "uint32" | "float32" => Some(4),
        "int64" | "uint64" | "float64" => Some(8),
        _ => None,
    }
}

/// Why a dtype has no reading here, found when the tags are planned. `None` when it reads.
pub fn no_cip_form(dtype: &str) -> Option<&'static str> {
    match dtype {
        "bcd16" | "bcd32" => Some(
            "CIP data is binary, not BCD: read the value as uint16 or uint32 (bcd16 and bcd32 are for PLCs that store BCD)",
        ),
        "date" => Some(
            "an EtherNet/IP attribute has no date type of its own: read the number it holds as uint32 or uint64",
        ),
        _ => None,
    }
}

fn latin1_or_utf8(b: &[u8]) -> String {
    match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => b.iter().map(|c| char::from(*c)).collect(),
    }
}

fn from_i128(n: i128) -> Value {
    if n >= 0 {
        Value::from_u64(n as u64)
    } else {
        Value::Int(n as i64)
    }
}

fn take(data: &[u8], at: usize, len: usize) -> Result<&[u8], Rejected> {
    at.checked_add(len)
        .and_then(|end| data.get(at..end))
        .ok_or_else(|| rejected(format!("the device sent {} bytes, the tag needs {len} bytes at {at}", data.len())))
}

/// The value of one tag: `at` is the byte, `bit` a bit of it (bool only), `kind` the form of a string.
pub fn decode(
    data: &[u8],
    dtype: &str,
    at: usize,
    bit: Option<u8>,
    kind: Option<StringKind>,
) -> Result<Value, Rejected> {
    if dtype == "string" {
        return decode_string(data, at, kind.unwrap_or(StringKind::Short));
    }
    let width = dtype_width(dtype).ok_or_else(|| rejected(format!("unknown dtype {dtype}")))?;
    let b = take(data, at, width)?;
    Ok(match dtype {
        "bool" => Value::Bool(match bit {
            Some(n) => (b[0] >> n) & 1 == 1,
            None => b[0] != 0,
        }),
        "int8" => Value::Int(i64::from(b[0] as i8)),
        "uint8" => Value::from_u64(u64::from(b[0])),
        "int16" => Value::Int(i64::from(i16::from_le_bytes([b[0], b[1]]))),
        "uint16" => Value::from_u64(u64::from(u16::from_le_bytes([b[0], b[1]]))),
        "int32" => Value::Int(i64::from(i32::from_le_bytes(b.try_into().expect("4 bytes")))),
        "uint32" => Value::from_u64(u64::from(u32::from_le_bytes(b.try_into().expect("4 bytes")))),
        "int64" => Value::Int(i64::from_le_bytes(b.try_into().expect("8 bytes"))),
        "uint64" => from_i128(i128::from(u64::from_le_bytes(b.try_into().expect("8 bytes")))),
        "float32" => finite(f64::from(f32::from_le_bytes(b.try_into().expect("4 bytes"))))?,
        _ => finite(f64::from_le_bytes(b.try_into().expect("8 bytes")))?,
    })
}

fn finite(f: f64) -> Result<Value, Rejected> {
    if f.is_finite() {
        Ok(Value::Float(f))
    } else {
        Err(rejected("the device sent a floating point value that is not a number or is infinite"))
    }
}

fn decode_string(data: &[u8], at: usize, kind: StringKind) -> Result<Value, Rejected> {
    let (start, len) = match kind {
        StringKind::Short => {
            let n = take(data, at, 1)?[0] as usize;
            (at + 1, n)
        }
        StringKind::String => {
            let h = take(data, at, 2)?;
            (at + 2, u16::from_le_bytes([h[0], h[1]]) as usize)
        }
        StringKind::Ascii => {
            let rest = data
                .get(at..)
                .ok_or_else(|| rejected(format!("the device sent {} bytes, the tag starts at {at}", data.len())))?;
            let end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
            return Ok(Value::Str(latin1_or_utf8(&rest[..end]).trim_end().to_string()));
        }
    };
    let b = take(data, start, len)?;
    Ok(Value::Str(latin1_or_utf8(b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_are_little_endian() {
        assert_eq!(decode(&[0x34, 0x12], "uint16", 0, None, None), Ok(Value::Int(0x1234)));
        assert_eq!(decode(&[0xFF, 0xFF], "int16", 0, None, None), Ok(Value::Int(-1)));
        assert_eq!(decode(&[0, 0, 0, 0, 1, 0, 0, 0], "uint32", 4, None, None), Ok(Value::Int(1)));
        assert_eq!(decode(&[0xFF; 8], "uint64", 0, None, None), Ok(Value::UInt(u64::MAX)));
        assert_eq!(decode(&[0x80], "int8", 0, None, None), Ok(Value::Int(-128)));
    }

    #[test]
    fn floats_and_their_refusals() {
        assert_eq!(decode(&1.5f32.to_le_bytes(), "float32", 0, None, None), Ok(Value::Float(1.5)));
        assert_eq!(decode(&(-0.25f64).to_le_bytes(), "float64", 0, None, None), Ok(Value::Float(-0.25)));
        assert!(decode(&f32::NAN.to_le_bytes(), "float32", 0, None, None).is_err());
        assert!(decode(&f64::INFINITY.to_le_bytes(), "float64", 0, None, None).is_err());
    }

    #[test]
    fn bits_and_bytes_as_bool() {
        assert_eq!(decode(&[0b0000_1000], "bool", 0, Some(3), None), Ok(Value::Bool(true)));
        assert_eq!(decode(&[0b0000_1000], "bool", 0, Some(2), None), Ok(Value::Bool(false)));
        assert_eq!(decode(&[0, 2], "bool", 1, None, None), Ok(Value::Bool(true)));
    }

    #[test]
    fn too_short_data_is_a_decode_error_not_a_panic() {
        let e = decode(&[1, 2], "uint32", 0, None, None).unwrap_err();
        assert_eq!(e.quality, Quality::BadDecode);
        assert!(decode(&[], "uint8", 0, None, None).is_err());
        assert!(decode(&[1], "uint8", usize::MAX, None, None).is_err());
    }

    #[test]
    fn strings_in_three_forms() {
        let short = [5, b'h', b'e', b'l', b'l', b'o'];
        assert_eq!(decode(&short, "string", 0, None, None), Ok(Value::Str("hello".into())));
        let long = [2, 0, b'o', b'k'];
        assert_eq!(decode(&long, "string", 0, None, Some(StringKind::String)), Ok(Value::Str("ok".into())));
        let ascii = *b"abc\0\0def";
        assert_eq!(decode(&ascii, "string", 0, None, Some(StringKind::Ascii)), Ok(Value::Str("abc".into())));
        assert!(decode(&[9, b'a'], "string", 0, None, None).is_err(), "a length past the data");
    }
}
