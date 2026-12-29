//! An OPC UA `DateTime` (100 ns since 1601) as a value and as the time of a value, pinned while the engine still used chrono
//! (D-785).

use opcua::types::{DataValue, DateTime, Variant};
use opentag_core::config::DType;
use opentag_core::value::{py_isoformat, Value};
use opentag_driver_opcua_client::values::{data_value_to_tag, decode_value, Reading};

#[test]
fn a_date_and_a_source_timestamp_read_the_same() {
    for (ticks, value, stamp) in [
        (0, "1601-01-01T00:00:00.000Z", "1601-01-01T00:00:00+00:00"),
        (-1, "1600-12-31T23:59:59.999Z", "1600-12-31T23:59:59.999999+00:00"),
        (134_392_977_001_234_567, "2026-11-16T10:15:00.123Z", "2026-11-16T10:15:00.123456+00:00"),
        (2_650_467_743_990_000_000, "9999-12-31T23:59:59.000Z", "9999-12-31T23:59:59+00:00"),
        (2_650_467_743_999_999_999, "9999-12-31T23:59:59.999Z", "9999-12-31T23:59:59.999999+00:00"),
        // the end of time of OPC UA
        (i64::MAX, "9999-12-31T23:59:59.000Z", "9999-12-31T23:59:59+00:00"),
        (i64::MAX - 1, "+30828-09-14T02:48:05.477Z", "+30828-09-14T02:48:05.477580+00:00"),
    ] {
        let t = DateTime::from(ticks);
        assert_eq!(decode_value(DType::Date, &Variant::from(t)), Ok(Value::Str(value.into())), "{ticks}");
        let mut dv = DataValue::new_now(1.5f64);
        dv.source_timestamp = Some(t);
        let tag = data_value_to_tag(&dv, &Reading { dtype: DType::Float64, dims: None });
        assert_eq!(tag.source_ts.map(py_isoformat).as_deref(), Some(stamp), "{ticks}");
    }
}
