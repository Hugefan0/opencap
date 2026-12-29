//! What a raw value means where several drivers and consumers must agree: packed BCD, the `date` value (both D-470), and the
//! floats that are not normal numbers.
//!
//! - **BCD** (`bcd16`, `bcd32`): each 4 bits are one decimal digit, most significant first. A nibble above 9 is not a
//!   number: [`bcd_decode`] returns an error and the driver reports `bad_decode`, never a value.
//! - **date**: a tag value of dtype `date` is `Value::Str` holding ISO 8601 in UTC with milliseconds and `Z`
//!   (`2026-11-16T10:15:00.000Z`), the format of the payload's own timestamps. [`date_value`] writes it and
//!   [`parse_date`] reads it back for the consumers that have a native time type (OPC UA `DateTime`, Sparkplug
//!   `DateTime`).
//! - **floats** ([`NonNormal`]): the drivers with the parameter `nonnormal_float` read a NaN, an infinity and a denormal
//!   number as 0 unless it says otherwise, as KEPServerEX does.

use std::num::FpCategory;

use crate::config::DType;
use crate::time::Timestamp;
use crate::value::{iso_utc, Value};

/// Decode `digits` packed BCD digits (4 for `bcd16`, 8 for `bcd32`) from the low bits of `raw`.
pub fn bcd_decode(raw: u64, digits: u32) -> Result<u64, String> {
    let mut out = 0u64;
    for i in (0..digits).rev() {
        let nibble = (raw >> (4 * i)) & 0xF;
        if nibble > 9 {
            return Err(format!(
                "0x{raw:0width$X} is not BCD (digit {nibble:X} at position {})",
                digits - i,
                width = digits as usize
            ));
        }
        out = out * 10 + nibble;
    }
    Ok(out)
}

/// The number of BCD digits of a BCD dtype.
pub fn bcd_digits(dtype: DType) -> Option<u32> {
    match dtype {
        DType::Bcd16 => Some(4),
        DType::Bcd32 => Some(8),
        _ => None,
    }
}

/// The value of a `date` tag for the instant `ts`.
pub fn date_value(ts: Timestamp) -> Value {
    Value::Str(iso_utc(ts))
}

/// The instant a `date` tag's value names, `None` when the text is not one.
pub fn parse_date(text: &str) -> Option<Timestamp> {
    Timestamp::parse(text).ok()
}

/// The parameter `nonnormal_float`: what a NaN, an infinity or a denormal number reads as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonNormal {
    /// 0, KEPServerEX's default.
    Zero,
    Unmodified,
}

impl NonNormal {
    /// The value of the 32 bits of a `float32`.
    pub fn float32(self, bits: u32) -> f64 {
        let x = f32::from_bits(bits);
        // asked of the 32-bit float: a denormal one is a normal number as a `f64`
        self.read(f64::from(x), x.classify())
    }

    /// The value of the 64 bits of a `float64`.
    pub fn float64(self, bits: u64) -> f64 {
        let x = f64::from_bits(bits);
        self.read(x, x.classify())
    }

    fn read(self, x: f64, category: FpCategory) -> f64 {
        match (self, category) {
            (NonNormal::Unmodified, _) | (NonNormal::Zero, FpCategory::Normal | FpCategory::Zero) => x,
            (NonNormal::Zero, _) => 0.0,
        }
    }
}

/// Milliseconds since 1970-01-01 UTC as an instant, `None` outside the calendar of [`Timestamp`].
pub fn from_unix_millis(ms: i64) -> Option<Timestamp> {
    Timestamp::from_unix_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bcd_digits_decode_and_an_invalid_nibble_is_an_error() {
        assert_eq!(bcd_decode(0x0000, 4), Ok(0));
        assert_eq!(bcd_decode(0x1234, 4), Ok(1234));
        assert_eq!(bcd_decode(0x9999, 4), Ok(9999));
        assert_eq!(bcd_decode(0x9999_9999, 8), Ok(99_999_999));
        assert_eq!(bcd_decode(0x0012_3456, 8), Ok(123_456));
        // every position of a 4 digit value, and of the high half of an 8 digit one
        for bad in [0xA000u64, 0x0B00, 0x00C0, 0x000F] {
            let e = bcd_decode(bad, 4).unwrap_err();
            assert!(e.contains("is not BCD"), "{e}");
        }
        for shift in 0..8 {
            assert!(bcd_decode(0xAu64 << (4 * shift), 8).is_err(), "nibble {shift}");
        }
        assert_eq!(bcd_decode(0x00A0, 4).unwrap_err(), "0x00A0 is not BCD (digit A at position 3)");
        // only the asked digits are read
        assert_eq!(bcd_decode(0xF_1234, 4), Ok(1234));
    }

    #[test]
    fn a_date_value_is_iso_utc_text_and_reads_back() {
        let t = Timestamp::utc(2026, 11, 16, 10, 15, 0).unwrap();
        assert_eq!(date_value(t), Value::Str("2026-11-16T10:15:00.000Z".into()));
        assert_eq!(parse_date("2026-11-16T10:15:00.000Z"), Some(t));
        assert_eq!(parse_date("2026-11-16T15:45:00+05:30"), Some(t));
        assert_eq!(parse_date("yesterday"), None);
        assert_eq!(from_unix_millis(0).map(iso_utc).as_deref(), Some("1970-01-01T00:00:00.000Z"));
    }

    #[test]
    fn a_float_that_is_not_a_normal_number_reads_as_zero_or_as_it_is() {
        let (zero, keep) = (NonNormal::Zero, NonNormal::Unmodified);
        for x in [42.5f32, -1.0, 0.0, -0.0, f32::MIN_POSITIVE, f32::MAX] {
            assert_eq!(zero.float32(x.to_bits()).to_bits(), f64::from(x).to_bits(), "{x}");
        }
        for x in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::from_bits(1), -f32::from_bits(0x7F_FFFF)] {
            assert_eq!(zero.float32(x.to_bits()), 0.0, "{x}");
            assert_eq!(keep.float32(x.to_bits()).to_bits(), f64::from(x).to_bits(), "{x}");
        }
        for x in [42.5f64, -0.0, f64::MIN_POSITIVE, f64::MAX] {
            assert_eq!(zero.float64(x.to_bits()).to_bits(), x.to_bits(), "{x}");
        }
        for x in [f64::NAN, f64::INFINITY, f64::from_bits(1)] {
            assert_eq!(zero.float64(x.to_bits()), 0.0, "{x}");
            assert_eq!(keep.float64(x.to_bits()).to_bits(), x.to_bits(), "{x}");
        }
    }
}
