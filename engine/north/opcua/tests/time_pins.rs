//! A date as an OPC UA `DateTime` (100 ns since 1601), pinned while the engine still used chrono (D-785).

use opcua::types::{DataTypeId, Variant};
use opentag_core::value::Value;
use opentag_north_opcua::values::coerce;

#[test]
fn a_date_goes_out_with_the_same_ticks() {
    for (text, ticks, wire) in [
        ("1601-01-01T00:00:00Z", 0, 0),
        ("1970-01-01T00:00:00Z", 116_444_736_000_000_000i64, 116_444_736_000_000_000i64),
        ("1969-12-31T23:59:59.999999999Z", 116_444_735_999_999_999, 116_444_735_999_999_999),
        ("2026-11-16T10:15:00.123456789Z", 134_392_977_001_234_567, 134_392_977_001_234_567),
        ("1600-12-31T23:59:59Z", -10_000_000, 0),
        ("9999-12-31T23:59:59Z", 2_650_467_743_990_000_000, 2_650_467_743_990_000_000),
        ("9999-12-31T23:59:59.5Z", 2_650_467_743_995_000_000, i64::MAX),
        ("9999-12-31T23:59:59-00:01", 2_650_467_744_590_000_000, i64::MAX),
    ] {
        let Ok(Variant::DateTime(t)) = coerce(DataTypeId::DateTime, &Value::Str(text.into())) else {
            panic!("{text} is a date")
        };
        assert_eq!((t.ticks(), t.checked_ticks()), (ticks, wire), "{text}");
    }
}
