//! What the bytes of a variable are, and how that becomes a tag value of a dtype. Pure: vectors `ads/values`.
//!
//! The rules (D-383):
//! - the PLC's own data type says what the bytes are (BOOL, INT, UDINT, REAL, STRING ...); an address by index group
//!   and offset has only the tag's dtype to go by, so the bytes are read as that dtype, little endian;
//! - an integer reads as any integer or float dtype when it fits (`bad_decode` when it does not), a REAL or LREAL as a
//!   float dtype, or as an integer dtype when it has no fraction;
//! - `bool`: a BOOL as it is, an integer is true when it is not 0, a bit of an integer (`MAIN.w.3`) is that bit;
//! - `string`: the text up to the first zero byte (UTF-8, or Latin-1 when it is not valid UTF-8; a WSTRING is UTF-16);
//!   a number as its decimal digits;
//! - a REAL that is not a number (NaN, infinity) is `bad_decode`.

use opentag_core::time::Timestamp;

use opentag_core::config::arrays::element_count;
use opentag_core::config::DType;
use opentag_core::decode::{combine_bytes, element, integer, shape, until_nul, utf8_or_latin1, whole, DecodeError};
use opentag_core::device_time::DeviceZone;
use opentag_core::dtypes::{date_value, NonNormal};
use opentag_core::pyfmt::py_float_repr;
use opentag_core::value::Value;

use crate::symbols::adst;

/// A decoded variable before it is made a tag value.
#[derive(Debug, Clone, PartialEq)]
pub enum Raw {
    Bool(bool),
    Int(i128),
    Float(f64),
    Text(String),
}

fn wide_text_of(bytes: &[u8]) -> String {
    let units: Vec<u16> =
        bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|u| *u != 0).collect();
    String::from_utf16_lossy(&units)
}

/// The value of a variable whose ADS data type is known.
pub fn raw_of_base(base: u32, bytes: &[u8]) -> Result<Raw, DecodeError> {
    let dtype = match base {
        adst::BIT => DType::Bool,
        adst::INT8 => DType::Int8,
        adst::UINT8 => DType::Uint8,
        adst::INT16 => DType::Int16,
        adst::UINT16 => DType::Uint16,
        adst::INT32 => DType::Int32,
        adst::UINT32 => DType::Uint32,
        adst::INT64 => DType::Int64,
        adst::UINT64 => DType::Uint64,
        adst::REAL32 => DType::Float32,
        adst::REAL64 => DType::Float64,
        adst::STRING => DType::String,
        adst::WSTRING => return Ok(Raw::Text(wide_text_of(bytes))),
        adst::REAL80 => return Err("a REAL80 (80 bit) value is not supported".into()),
        other => return Err(format!("the ADS data type {other} is not a plain value").into()),
    };
    raw_of_dtype(dtype, bytes)
}

/// The bytes read from an index group and offset, as the tag's dtype.
pub fn raw_of_dtype(dtype: DType, bytes: &[u8]) -> Result<Raw, DecodeError> {
    let Some(width) = dtype.bytes() else { return Ok(Raw::Text(utf8_or_latin1(until_nul(bytes)))) };
    let used =
        bytes.get(..width).ok_or_else(|| format!("the device sent {} bytes, the type needs {width}", bytes.len()))?;
    let raw = combine_bytes(used, true);
    if dtype == DType::Bool {
        return Ok(Raw::Bool(raw != 0));
    }
    match element(raw, 8 * width as u32, dtype, NonNormal::Unmodified)? {
        Value::Float(f) if f.is_finite() => Ok(Raw::Float(f)),
        Value::Int(i) => Ok(Raw::Int(i.into())),
        Value::UInt(u) => Ok(Raw::Int(u.into())),
        _ => Err("the value is not a finite number".into()),
    }
}

/// Why a dtype has no ADS reading at all (D-470), found when the tags are planned.
pub fn no_ads_form(dtype: DType) -> Option<&'static str> {
    match dtype {
        DType::Bcd16 | DType::Bcd32 => Some(
            "TwinCAT variables are binary, not BCD: read the variable as uint16 or uint32 (bcd16 and bcd32 are for PLCs that store BCD)",
        ),
        _ => None,
    }
}

/// The IEC date types a `date` tag reads, and how many of their units are in one second. DT and DATE count seconds
/// since 1970-01-01, the 64-bit LDT and LDATE nanoseconds (TwinCAT 3). TIME and TOD are spans, not dates.
pub fn date_units(type_name: &str) -> Option<u64> {
    match type_name.trim().to_ascii_uppercase().as_str() {
        "DT" | "DATE_AND_TIME" | "DATE" => Some(1),
        "LDT" | "LDATE_AND_TIME" | "LDATE" => Some(1_000_000_000),
        _ => None,
    }
}

/// The bytes of a DT, DATE (4 bytes) or LDT, LDATE (8 bytes) variable as a `date` value. The PLC's count is in the
/// device's own clock (`device_timezone`, UTC when it is not set).
pub fn date_of(bytes: &[u8], zone: &DeviceZone) -> Result<Value, DecodeError> {
    let n = combine_bytes(bytes, true);
    let (secs, nanos) = match bytes.len() {
        4 => (n as i64, 0),
        8 => ((n / 1_000_000_000) as i64, (n % 1_000_000_000) as u32),
        len => return Err(format!("a date is 4 or 8 bytes, the device sent {len}").into()),
    };
    let local = Timestamp::from_unix(secs, nanos).ok_or("the date is outside the calendar")?.civil();
    Ok(date_value(zone.local_to_utc(local).0))
}

/// The elements of an array variable of ADS data type `base`, each as the tag's `dtype`, in the shape the tag says:
/// a list, or a list of rows for two dimensions (the device stores the last index fastest). One element that does
/// not read fails the array.
pub fn array_of(bytes: &[u8], base: u32, dtype: DType, dims: &[u32]) -> Result<Value, DecodeError> {
    let n = element_count(dims) as usize;
    if n == 0 || bytes.is_empty() || bytes.len() % n != 0 {
        return Err(format!("{} bytes do not hold {n} elements", bytes.len()).into());
    }
    let element = |(i, chunk)| {
        raw_of_base(base, chunk)
            .and_then(|raw| decode(&raw, dtype, None))
            .map_err(|e| e.at(format_args!("element {i}")))
    };
    Ok(shape(bytes.chunks_exact(bytes.len() / n).enumerate().map(element).collect::<Result<_, _>>()?, dims))
}

/// `raw` as a value of `dtype`. `bit` picks one bit of an integer first.
pub fn decode(raw: &Raw, dtype: DType, bit: Option<u8>) -> Result<Value, DecodeError> {
    let raw = match (bit, raw) {
        (None, r) => r.clone(),
        (Some(64..), Raw::Int(_)) => return Err("a bit number is 0 to 63".into()),
        (Some(b), Raw::Int(n)) => Raw::Int((n >> b) & 1),
        (Some(_), Raw::Bool(_)) => return Err("a BOOL has no bits".into()),
        (Some(_), _) => return Err("a bit can be taken only from an integer".into()),
    };
    Ok(match (dtype, raw) {
        (DType::Bool, Raw::Bool(b)) => Value::Bool(b),
        (DType::Bool, Raw::Int(n)) => Value::Bool(n != 0),
        (DType::Bool, _) => return Err("only an integer or a BOOL reads as bool".into()),
        (DType::String, raw) => Value::Str(match raw {
            Raw::Text(t) => t,
            Raw::Bool(b) => b.to_string(),
            Raw::Int(n) => n.to_string(),
            Raw::Float(f) => py_float_repr(f),
        }),
        (_, Raw::Text(_)) => return Err("text does not read as a number".into()),
        (DType::Float32 | DType::Float64, Raw::Float(f)) => Value::Float(f),
        (DType::Float32 | DType::Float64, Raw::Int(n)) => Value::Float(n as f64),
        (DType::Float32 | DType::Float64, Raw::Bool(b)) => Value::Float(f64::from(u8::from(b))),
        (_, Raw::Int(n)) => integer(n, dtype)?,
        (_, Raw::Bool(b)) => integer(b.into(), dtype)?,
        (_, Raw::Float(f)) => match whole(f) {
            Some(n) => integer(n, dtype)?,
            None => return Err(format!("{f} has a fraction and does not read as {dtype}").into()),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_array_is_its_elements_in_the_shape_of_the_tag() {
        let ints = |v: &[i64]| Value::List(v.iter().map(|i| Value::Int(*i)).collect());
        let words: Vec<u8> = [310i16, -295, 280, 7, 8, 9].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(array_of(&words, adst::INT16, DType::Int16, &[6]), Ok(ints(&[310, -295, 280, 7, 8, 9])));
        assert_eq!(
            array_of(&words, adst::INT16, DType::Int32, &[2, 3]),
            Ok(Value::List(vec![ints(&[310, -295, 280]), ints(&[7, 8, 9])])),
            "two rows of three, the last index fastest"
        );
        assert_eq!(
            array_of(&[1, 0, 1], adst::BIT, DType::Bool, &[3]),
            Ok(Value::List(vec![Value::Bool(true), Value::Bool(false), Value::Bool(true)]))
        );
        assert_eq!(
            array_of(b"ab\0\0cd\0\0", adst::STRING, DType::String, &[2]),
            Ok(Value::List(vec![Value::Str("ab".into()), Value::Str("cd".into())]))
        );
        // one element that does not fit the dtype fails the array, and says which
        let why = array_of(&words, adst::INT16, DType::Uint16, &[6]).unwrap_err();
        assert!(why.reason.starts_with("element 1: "), "{}", why.reason);
        assert!(array_of(&words, adst::INT16, DType::Int16, &[5])
            .unwrap_err()
            .reason
            .contains("do not hold 5 elements"));
        assert!(array_of(&[], adst::INT16, DType::Int16, &[2]).is_err());
    }

    #[test]
    fn plc_types_decode() {
        assert_eq!(raw_of_base(adst::BIT, &[1]), Ok(Raw::Bool(true)));
        assert_eq!(raw_of_base(adst::INT16, &[0xFE, 0xFF]), Ok(Raw::Int(-2)));
        assert_eq!(raw_of_base(adst::UINT32, &[0xFF; 4]), Ok(Raw::Int(4_294_967_295)));
        assert_eq!(raw_of_base(adst::REAL32, &1.5f32.to_le_bytes()), Ok(Raw::Float(1.5)));
        assert_eq!(raw_of_base(adst::REAL64, &(-0.25f64).to_le_bytes()), Ok(Raw::Float(-0.25)));
        assert_eq!(raw_of_base(adst::STRING, b"Hello\0junk\0"), Ok(Raw::Text("Hello".into())));
        assert_eq!(raw_of_base(adst::STRING, b"caf\xe9\0"), Ok(Raw::Text("caf\u{e9}".into())), "Latin-1");
        assert_eq!(raw_of_base(adst::WSTRING, &[b'H', 0, b'i', 0, 0, 0, b'x', 0]), Ok(Raw::Text("Hi".into())));
        assert!(raw_of_base(adst::INT32, &[1, 2]).is_err());
        assert!(raw_of_base(adst::REAL32, &f32::NAN.to_le_bytes()).is_err());
        assert!(raw_of_base(adst::REAL80, &[0; 10]).is_err());
        assert!(raw_of_base(adst::BIGTYPE, &[0; 4]).is_err());
    }

    #[test]
    fn dtypes_fit_or_are_rejected() {
        let v = |raw: &Raw, dtype: DType| decode(raw, dtype, None);
        assert_eq!(v(&Raw::Int(300), DType::Uint16), Ok(Value::Int(300)));
        assert!(v(&Raw::Int(70_000), DType::Uint16).is_err());
        assert!(v(&Raw::Int(-1), DType::Uint32).is_err());
        assert_eq!(v(&Raw::Int(u64::MAX as i128), DType::Uint64), Ok(Value::UInt(u64::MAX)));
        assert_eq!(v(&Raw::Float(2.0), DType::Int32), Ok(Value::Int(2)));
        assert!(v(&Raw::Float(2.5), DType::Int32).is_err());
        assert_eq!(v(&Raw::Int(7), DType::Float32), Ok(Value::Float(7.0)));
        assert_eq!(v(&Raw::Int(2), DType::Bool), Ok(Value::Bool(true)));
        assert_eq!(v(&Raw::Bool(false), DType::Bool), Ok(Value::Bool(false)));
        assert!(v(&Raw::Float(1.0), DType::Bool).is_err());
        assert_eq!(v(&Raw::Int(-5), DType::String), Ok(Value::Str("-5".into())));
        assert_eq!(v(&Raw::Text("a".into()), DType::String), Ok(Value::Str("a".into())));
        assert!(v(&Raw::Text("5".into()), DType::Int16).is_err());
    }

    #[test]
    fn the_dtypes_of_d470() {
        let v = |raw: &Raw, dtype: DType| decode(raw, dtype, None);
        assert_eq!(v(&Raw::Int(-128), DType::Int8), Ok(Value::Int(-128)));
        assert_eq!(v(&Raw::Int(255), DType::Uint8), Ok(Value::Int(255)));
        assert!(v(&Raw::Int(128), DType::Int8).is_err() && v(&Raw::Int(256), DType::Uint8).is_err());
        assert!(v(&Raw::Int(-1), DType::Uint8).is_err());
        assert_eq!(raw_of_dtype(DType::Int8, &[0xFE]), Ok(Raw::Int(-2)));
        assert_eq!(raw_of_dtype(DType::Uint8, &[0xFE]), Ok(Raw::Int(254)));
        assert!(no_ads_form(DType::Bcd16).unwrap().contains("uint16") && no_ads_form(DType::Int8).is_none());
        assert_eq!(
            (date_units("DT"), date_units("date_and_time"), date_units("LDT")),
            (Some(1), Some(1), Some(1_000_000_000))
        );
        assert_eq!((date_units("TIME"), date_units("UDINT")), (None, None));
        let utc = DeviceZone::Utc;
        // 2026-11-16 10:15:00
        assert_eq!(date_of(&1_794_824_100u32.to_le_bytes(), &utc), Ok(Value::Str("2026-11-16T10:15:00.000Z".into())));
        assert_eq!(
            date_of(&(1_794_824_100u64 * 1_000_000_000 + 250_000_000).to_le_bytes(), &utc),
            Ok(Value::Str("2026-11-16T10:15:00.250Z".into()))
        );
        let berlin = DeviceZone::parse("Europe/Berlin").unwrap();
        assert_eq!(
            date_of(&1_794_824_100u32.to_le_bytes(), &berlin),
            Ok(Value::Str("2026-11-16T09:15:00.000Z".into())),
            "the PLC's clock is local time"
        );
        assert!(date_of(&[0; 2], &utc).is_err());
    }

    #[test]
    fn a_bit_of_an_integer() {
        assert_eq!(decode(&Raw::Int(0b1000), DType::Bool, Some(3)), Ok(Value::Bool(true)));
        assert_eq!(decode(&Raw::Int(0b1000), DType::Bool, Some(2)), Ok(Value::Bool(false)));
        assert_eq!(decode(&Raw::Int(0b1000), DType::Uint16, Some(3)), Ok(Value::Int(1)));
        assert!(decode(&Raw::Float(1.0), DType::Bool, Some(0)).is_err());
        assert!(decode(&Raw::Bool(true), DType::Bool, Some(0)).is_err());
    }

    #[test]
    fn index_group_reads_follow_the_dtype() {
        assert_eq!(raw_of_dtype(DType::Uint16, &[0x34, 0x12]), Ok(Raw::Int(0x1234)));
        assert_eq!(raw_of_dtype(DType::Float32, &2.5f32.to_le_bytes()), Ok(Raw::Float(2.5)));
        assert_eq!(raw_of_dtype(DType::Bool, &[0]), Ok(Raw::Bool(false)));
    }
}
