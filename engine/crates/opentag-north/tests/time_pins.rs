//! `DateTime` of the payload and the milliseconds of the IoT Gateway format, pinned while the engine still used chrono (D-785).

use opentag_core::dtypes::{from_unix_millis, parse_date};
use opentag_north::payload::format_datetime;
use opentag_north::payload_iotgw::epoch_ms;

#[test]
fn the_date_time_of_a_payload_is_written_the_same_way() {
    for (at, zone, want) in [
        ("1970-01-01T00:00:00Z", "UTC", "1970-01-01 00:00:00"),
        ("1969-12-31T23:59:59.999999999Z", "UTC", "1969-12-31 23:59:59"),
        ("2026-11-16T10:15:01.999Z", "Asia/Kolkata", "2026-11-16 15:45:01"),
        ("2026-11-16T10:15:01.999Z", "Asia/Calcutta", "2026-11-16 15:45:01"),
        ("2016-12-31T23:59:60Z", "Asia/Kolkata", "2017-01-01 05:29:60"),
        ("2026-03-29T00:59:59Z", "Europe/Berlin", "2026-03-29 01:59:59"),
        ("2026-03-29T01:00:00Z", "Europe/Berlin", "2026-03-29 03:00:00"),
        ("2026-10-25T00:30:00Z", "Europe/Berlin", "2026-10-25 02:30:00"),
        ("2026-10-25T01:30:00Z", "Europe/Berlin", "2026-10-25 02:30:00"),
        ("2100-07-01T12:00:00Z", "Europe/Berlin", "2100-07-01 13:00:00"),
        ("9999-12-31T23:59:59Z", "Asia/Kolkata", "+10000-01-01 05:29:59"),
        ("0000-01-01T00:00:00Z", "UTC", "0000-01-01 00:00:00"),
        ("0000-01-01T00:00:00Z", "America/New_York", "-0001-12-31 19:03:58"),
        ("1971-06-01T00:00:00Z", "Africa/Monrovia", "1971-05-31 23:15:30"),
    ] {
        assert_eq!(format_datetime(parse_date(at).unwrap(), zone).as_deref(), Ok(want), "{at} {zone}");
    }
    let at = parse_date("2026-11-16T10:15:01Z").unwrap();
    for zone in ["asia/kolkata", "Mars/Olympus", "Factory", ""] {
        assert_eq!(format_datetime(at, zone), Err(format!("No time zone found with key {zone}")));
    }
}

#[test]
fn milliseconds_since_1970_are_cut_off_towards_the_past() {
    for (at, want) in [
        ("1970-01-01T00:00:00.0009Z", 0),
        ("1969-12-31T23:59:59.9999Z", -1),
        ("1969-12-31T23:59:59.0001Z", -1000),
        ("2026-11-16T10:15:00.123999Z", 1_794_824_100_123),
        ("2016-12-31T23:59:60.5Z", 1_483_228_800_500),
        ("9999-12-31T23:59:59.999Z", 253_402_300_799_999),
    ] {
        assert_eq!(epoch_ms(parse_date(at).unwrap()), want, "{at}");
    }
    for ms in [i64::from(i32::MIN), -1, 0, 1, 281_474_976_710_655, 8_210_266_876_799_999, -8_334_601_228_800_000] {
        assert_eq!(epoch_ms(from_unix_millis(ms).unwrap()), ms);
    }
}
