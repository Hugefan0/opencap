//! From the reply of a device to tag values: what every driver needs, whatever its protocol. All of it is pure.
//!
//! A driver cuts its reply into the pieces that belong to the tags. The rest is here:
//!
//! - [`element`]: one number from its bits, as a value of the tag's dtype ([`combine_words`] and [`combine_bytes`] put the
//!   pieces of a wider number together);
//! - [`integer`], [`whole`], [`float`]: a number the protocol already gives as one, when it fits the dtype;
//! - [`instant`]: a time the device reports;
//! - [`shape`]: the elements of an array in the shape of the tag;
//! - [`words_text`], [`until_nul`], [`latin1`], [`utf8_or_latin1`]: text;
//! - [`DecodeError`]: why a tag has no value, and [`tag_values`]: what `Driver::read` returns for it all.
//!
//! What a single dtype means (BCD, dates, floats that are not numbers) is in [`crate::dtypes`].

use std::collections::HashMap;
use std::fmt;

use crate::config::DType;
use crate::dtypes::{bcd_decode, bcd_digits, date_value, NonNormal};
use crate::time::Timestamp;
use crate::value::{Quality, TagValue, Value};

/// Why a tag has no value: the quality it gets instead, and the reason for the log.
///
/// A plain text becomes one with `?`: the bytes came and are not a value of the dtype, which is `bad_decode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    pub quality: Quality,
    pub reason: String,
}

impl DecodeError {
    pub fn new(quality: Quality, reason: impl Into<String>) -> Self {
        Self { quality, reason: reason.into() }
    }

    /// The same failure with its place in front of the reason: `D100 (bcd16): 0x12C4 is not BCD`.
    pub fn at(self, place: impl fmt::Display) -> Self {
        Self { reason: format!("{place}: {}", self.reason), ..self }
    }
}

impl From<String> for DecodeError {
    fn from(reason: String) -> Self {
        Self::new(Quality::BadDecode, reason)
    }
}

impl From<&str> for DecodeError {
    fn from(reason: &str) -> Self {
        reason.to_string().into()
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

/// What `Driver::read` returns for the tags of one reply, stamped `ts`: a value that decoded is good, and a failure has its
/// quality and no value. `failed` writes the driver's log line for a failure.
pub fn tag_values(
    decoded: impl IntoIterator<Item = (String, Result<Value, DecodeError>)>,
    ts: Timestamp,
    mut failed: impl FnMut(&str, &DecodeError),
) -> HashMap<String, TagValue> {
    decoded
        .into_iter()
        .map(|(tag, result)| {
            let value = match result {
                Ok(v) => TagValue::good(v, ts),
                Err(e) => {
                    failed(&tag, &e);
                    TagValue::bad(e.quality, Some(ts))
                }
            };
            (tag, value)
        })
        .collect()
}

/// The value of one number from its bits. `raw` holds them in its low `width` bits and zeros above; an integer dtype wider
/// than that keeps the sign the narrower number has. `floats` says what a NaN, an infinity or a denormal number reads as.
///
/// It fails for BCD with a digit above 9, and for a dtype that is not a number (`bool`, `string`, `date`).
pub fn element(raw: u64, width: u32, dtype: DType, floats: NonNormal) -> Result<Value, String> {
    debug_assert!((1..=64).contains(&width) && (width == 64 || raw >> width == 0), "{raw:#X} in {width} bits");
    Ok(match dtype {
        DType::Int8 | DType::Int16 | DType::Int32 | DType::Int64 => {
            let above = 64 - width;
            Value::Int((raw << above) as i64 >> above)
        }
        DType::Uint8 | DType::Uint16 | DType::Uint32 | DType::Uint64 => Value::from_u64(raw),
        DType::Float32 => Value::Float(floats.float32(raw as u32)),
        DType::Float64 => Value::Float(floats.float64(raw)),
        DType::Bcd16 | DType::Bcd32 => Value::from_u64(bcd_decode(raw, bcd_digits(dtype).unwrap_or(8))?),
        DType::Bool | DType::String | DType::Date => return Err(format!("dtype {dtype} is not a number")),
    })
}

/// `n` as a value of an integer dtype, when it is in its range. The BCD dtypes take none: they say how bits are written, and
/// a protocol that gives numbers has none in BCD.
pub fn integer(n: i128, dtype: DType) -> Result<Value, String> {
    match dtype.int_range() {
        Some((lo, hi)) if (lo..=hi).contains(&n) && bcd_digits(dtype).is_none() => {
            Ok(i64::try_from(n).map_or(Value::UInt(n as u64), Value::Int))
        }
        _ => Err(format!("{n} does not fit {dtype}")),
    }
}

/// The whole number a float is, `None` for a fraction, a NaN, an infinity and a number no dtype holds.
pub fn whole(f: f64) -> Option<i128> {
    (f.fract() == 0.0 && f.abs() < 1e30).then_some(f as i128)
}

/// `f` as a value of a float dtype, in the precision of that dtype. A number too big for `float32` does not fit; what is not a
/// number stays what it is.
pub fn float(f: f64, dtype: DType) -> Result<Value, String> {
    if dtype != DType::Float32 {
        return Ok(Value::Float(f));
    }
    let narrow = f64::from(f as f32);
    if f.is_finite() && !narrow.is_finite() {
        return Err(format!("{f} does not fit {dtype}"));
    }
    Ok(Value::Float(narrow))
}

/// A time a device reports, as a value of `dtype`: the text of a `date`, or the milliseconds since 1970-01-01 UTC.
pub fn instant(t: Timestamp, dtype: DType) -> Result<Value, String> {
    match dtype {
        DType::Date | DType::String => Ok(date_value(t)),
        DType::Float32 | DType::Float64 => float(t.unix_millis() as f64, dtype),
        _ => integer(t.unix_millis().into(), dtype),
    }
}

/// The elements of a tag, first one first, in the shape the tag says: the value itself without dimensions, a list for one,
/// a list of rows for two (the last index counts fastest).
pub fn shape(mut elements: Vec<Value>, dims: &[u32]) -> Value {
    match dims {
        [] if elements.len() == 1 => elements.remove(0),
        [_, cols] => {
            Value::List(elements.chunks((*cols).max(1) as usize).map(|row| Value::List(row.to_vec())).collect())
        }
        _ => Value::List(elements),
    }
}

/// 16-bit words, lowest address first, as one number: the first word is its low half or its high one.
pub fn combine_words(words: &[u16], first_word_low: bool) -> u64 {
    let join = |high: u64, word: &u16| (high << 16) | u64::from(*word);
    if first_word_low {
        words.iter().rev().fold(0, join)
    } else {
        words.iter().fold(0, join)
    }
}

/// Bytes, lowest address first, as one number: the first byte is its lowest (little endian) or its highest.
pub fn combine_bytes(bytes: &[u8], first_byte_low: bool) -> u64 {
    let join = |high: u64, byte: &u8| (high << 8) | u64::from(*byte);
    if first_byte_low {
        bytes.iter().rev().fold(0, join)
    } else {
        bytes.iter().fold(0, join)
    }
}

/// Text of at most `len` characters in 16-bit words, two in each: the first one in the high byte, or in the low one. It
/// ends at the first zero byte.
pub fn words_text(words: &[u16], len: usize, high_first: bool) -> String {
    let bytes = words.iter().flat_map(|w| if high_first { w.to_be_bytes() } else { w.to_le_bytes() });
    latin1(until_nul(&bytes.take(len).collect::<Vec<u8>>()))
}

/// The bytes before the first zero byte: a text shorter than the room it is in.
pub fn until_nul(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len())]
}

/// Text in Latin-1, one character for each byte.
pub fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|b| char::from(*b)).collect()
}

/// Text in UTF-8, or in Latin-1 when the bytes are not valid UTF-8.
pub fn utf8_or_latin1(bytes: &[u8]) -> String {
    std::str::from_utf8(bytes).map_or_else(|_| latin1(bytes), str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(raw: u64, width: u32, dtype: DType) -> Result<Value, String> {
        element(raw, width, dtype, NonNormal::Zero)
    }

    #[test]
    fn an_element_is_its_bits_as_the_dtype() {
        for (raw, width, dtype, want) in [
            (0xFE, 8, DType::Int8, Value::Int(-2)),
            (0xFE, 8, DType::Uint8, Value::Int(254)),
            (0x8000, 16, DType::Int16, Value::Int(-32768)),
            (0x8000, 16, DType::Uint16, Value::Int(32768)),
            (0xFFFF_FFFE, 32, DType::Int32, Value::Int(-2)),
            (0xFFFF_FFFE, 32, DType::Uint32, Value::Int(4_294_967_294)),
            (u64::MAX, 64, DType::Int64, Value::Int(-1)),
            (u64::MAX, 64, DType::Uint64, Value::UInt(u64::MAX)),
            (u64::from(12.5f32.to_bits()), 32, DType::Float32, Value::Float(12.5)),
            ((-0.25f64).to_bits(), 64, DType::Float64, Value::Float(-0.25)),
            (0x1234, 16, DType::Bcd16, Value::Int(1234)),
            (0x9999_9999, 32, DType::Bcd32, Value::Int(99_999_999)),
            // a byte read into a wider integer keeps its sign
            (0xFE, 8, DType::Int32, Value::Int(-2)),
            (0xFE, 8, DType::Uint32, Value::Int(254)),
        ] {
            assert_eq!(read(raw, width, dtype), Ok(want), "{raw:#X} as {dtype}");
        }
    }

    #[test]
    fn an_element_that_is_no_value_says_why() {
        assert_eq!(read(0x12C4, 16, DType::Bcd16).unwrap_err(), "0x12C4 is not BCD (digit C at position 3)");
        for dtype in [DType::Bool, DType::String, DType::Date] {
            assert_eq!(read(1, 16, dtype).unwrap_err(), format!("dtype {dtype} is not a number"));
        }
        // what a NaN reads as is the device's parameter, not a failure
        let nan = u64::from(f32::NAN.to_bits());
        assert_eq!(read(nan, 32, DType::Float32), Ok(Value::Float(0.0)));
        let kept = element(nan, 32, DType::Float32, NonNormal::Unmodified).unwrap();
        assert!(kept.as_f64().is_some_and(f64::is_nan), "{kept:?}");
    }

    #[test]
    fn a_number_reads_as_an_integer_dtype_when_it_fits() {
        for dtype in DType::ALL {
            let Some((lo, hi)) = dtype.int_range().filter(|_| !matches!(dtype, DType::Bcd16 | DType::Bcd32)) else {
                assert!(integer(0, dtype).is_err(), "{dtype}");
                continue;
            };
            for n in [lo, hi] {
                let text = integer(n, dtype).unwrap().py_repr();
                assert_eq!(text, n.to_string(), "{dtype}");
            }
            assert_eq!(integer(hi + 1, dtype).unwrap_err(), format!("{} does not fit {dtype}", hi + 1));
            assert!(integer(lo - 1, dtype).is_err(), "{dtype}");
        }
        assert_eq!(whole(-3.0), Some(-3));
        assert_eq!(whole(18_446_744_073_709_551_616.0), Some(1 << 64), "beyond 64 bits, for `integer` to refuse");
        for f in [0.5, 1e30, f64::NAN, f64::INFINITY] {
            assert_eq!(whole(f), None, "{f}");
        }
    }

    #[test]
    fn a_float_has_the_precision_of_its_dtype() {
        assert_eq!(float(0.1, DType::Float64), Ok(Value::Float(0.1)));
        assert_eq!(float(0.1, DType::Float32), Ok(Value::Float(f64::from(0.1f32))));
        assert_eq!(float(1e300, DType::Float32).unwrap_err(), format!("{} does not fit float32", 1e300));
        assert_eq!(float(1e300, DType::Float64), Ok(Value::Float(1e300)));
        assert_eq!(float(f64::INFINITY, DType::Float32), Ok(Value::Float(f64::INFINITY)));
    }

    #[test]
    fn an_instant_is_a_text_or_milliseconds() {
        let t = crate::dtypes::from_unix_millis(1_794_823_200_123).unwrap();
        for dtype in [DType::Date, DType::String] {
            assert_eq!(instant(t, dtype), Ok(Value::Str("2026-11-16T10:00:00.123Z".into())));
        }
        assert_eq!(instant(t, DType::Int64), Ok(Value::Int(1_794_823_200_123)));
        assert_eq!(instant(t, DType::Float64), Ok(Value::Float(1_794_823_200_123.0)));
        assert!(instant(t, DType::Int32).is_err() && instant(t, DType::Bool).is_err());
        let before_1970 = crate::dtypes::from_unix_millis(-1).unwrap();
        assert_eq!(instant(before_1970, DType::Int64), Ok(Value::Int(-1)));
        assert!(instant(before_1970, DType::Uint64).is_err());
    }

    #[test]
    fn elements_take_the_shape_of_the_tag() {
        let ints = |v: &[i64]| v.iter().map(|i| Value::Int(*i)).collect::<Vec<_>>();
        assert_eq!(shape(ints(&[7]), &[]), Value::Int(7));
        assert_eq!(shape(ints(&[7]), &[1]), Value::List(ints(&[7])), "an array of one is still an array");
        assert_eq!(shape(ints(&[1, 2, 3]), &[3]), Value::List(ints(&[1, 2, 3])));
        assert_eq!(
            shape(ints(&[1, 2, 3, 4, 5, 6]), &[2, 3]),
            Value::List(vec![Value::List(ints(&[1, 2, 3])), Value::List(ints(&[4, 5, 6]))])
        );
        assert_eq!(shape(vec![], &[]), Value::List(vec![]), "no element is no value of a single tag, and no panic");
    }

    #[test]
    fn words_and_bytes_join_either_way_round() {
        assert_eq!(combine_bytes(&[0x78, 0x56, 0x34, 0x12], true), 0x1234_5678);
        assert_eq!(combine_bytes(&[0x12, 0x34, 0x56, 0x78], false), 0x1234_5678);
        assert_eq!((combine_bytes(&[], true), combine_bytes(&[0xFF; 8], false)), (0, u64::MAX));
        assert_eq!(combine_words(&[0x5678, 0x1234], true), 0x1234_5678);
        assert_eq!(combine_words(&[0x1234, 0x5678], false), 0x1234_5678);
        assert_eq!(combine_words(&[4, 3, 2, 1], true), 0x0001_0002_0003_0004);
        assert_eq!(combine_words(&[1, 2, 3, 4], false), 0x0001_0002_0003_0004);
        assert_eq!(combine_words(&[0xABCD], true), 0xABCD);
    }

    #[test]
    fn text_out_of_words_and_bytes() {
        assert_eq!(words_text(&[0x4142, 0x4300], 4, true), "ABC");
        assert_eq!(words_text(&[0x4241, 0x0043], 4, false), "ABC");
        assert_eq!(words_text(&[0x4142, 0x4344], 3, true), "ABC", "cut at its length");
        assert_eq!(until_nul(b"ABC\0junk"), b"ABC");
        assert_eq!(until_nul(b"full"), b"full");
        assert_eq!(latin1(b"caf\xe9"), "café");
        assert_eq!(utf8_or_latin1("café".as_bytes()), "café");
        assert_eq!(utf8_or_latin1(b"caf\xe9"), "café");
    }

    #[test]
    fn a_reply_gives_every_tag_its_value_or_its_quality() {
        let ts = crate::value::now_utc();
        let decoded = [
            ("Ok".to_string(), Ok(Value::Int(1))),
            ("Digit".to_string(), Err(DecodeError::from("no digit").at("D0 (bcd16)"))),
            ("Gone".to_string(), Err(DecodeError::new(Quality::BadConfig, "no such object"))),
        ];
        let mut logged = Vec::new();
        let values = tag_values(decoded, ts, |tag, e| logged.push(format!("{tag}: {e}")));
        assert_eq!(values["Ok"], TagValue::good(Value::Int(1), ts));
        assert_eq!(values["Digit"], TagValue::bad(Quality::BadDecode, Some(ts)));
        assert_eq!(values["Gone"], TagValue::bad(Quality::BadConfig, Some(ts)));
        assert_eq!(logged, ["Digit: D0 (bcd16): no digit", "Gone: no such object"]);
    }
}
