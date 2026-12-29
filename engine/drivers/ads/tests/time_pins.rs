//! The dates and the notification times of an ADS device, pinned while the engine still used chrono (D-785).

use opentag_core::device_time::DeviceZone;
use opentag_core::value::{py_isoformat, Value};
use opentag_driver_ads::codec::filetime_to_utc;
use opentag_driver_ads::value::date_of;

#[test]
fn a_date_and_a_filetime_read_the_same() {
    let date = |bytes: &[u8], zone: &str| date_of(bytes, &DeviceZone::parse(zone).unwrap()).unwrap();
    for (n, zone, want) in [
        (0u32, "UTC", "1970-01-01T00:00:00.000Z"),
        (u32::MAX, "UTC", "2106-02-07T06:28:15.000Z"),
        (u32::MAX, "Europe/Berlin", "2106-02-07T05:28:15.000Z"),
        (0, "Asia/Calcutta", "1969-12-31T18:30:00.000Z"),
    ] {
        assert_eq!(date(&n.to_le_bytes(), zone), Value::Str(want.into()));
    }
    for (n, want) in
        [(1_794_824_100_123_999_999u64, "2026-11-16T10:15:00.123Z"), (u64::MAX, "2554-07-21T23:34:33.709Z")]
    {
        assert_eq!(date(&n.to_le_bytes(), "UTC"), Value::Str(want.into()));
    }
    let filetime = |n: u64| filetime_to_utc(n).map(py_isoformat);
    assert_eq!(filetime(0), None);
    assert_eq!(filetime(116_444_735_999_999_999), None);
    assert_eq!(filetime(116_444_736_000_000_000).as_deref(), Some("1970-01-01T00:00:00+00:00"));
    assert_eq!(filetime(134_116_992_001_234_567).as_deref(), Some("2026-01-01T00:00:00.123456+00:00"));
    assert_eq!(filetime(2_650_467_743_999_999_999).as_deref(), Some("9999-12-31T23:59:59.999999+00:00"));
    assert_eq!(filetime(2_650_467_744_000_000_000), None);
    assert_eq!(filetime(u64::MAX), None);
}
