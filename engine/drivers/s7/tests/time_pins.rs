//! The dates of an S7 station, pinned while the engine still used chrono (D-785).

use opentag_core::device_time::DeviceZone;
use opentag_core::value::iso_utc;
use opentag_driver_s7::plan::{date_and_time, dtl, s7_date};

fn hex(text: &str) -> Vec<u8> {
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
}

#[test]
fn dtl_date_and_time_and_date_read_the_same() {
    let utc = |zone: &str, local| iso_utc(DeviceZone::parse(zone).unwrap().local_to_utc(local).0);
    for (bytes, want) in [
        ("07ea0b10020a0f00075bca00", "2026-11-16T10:15:00.123Z"),
        ("07ea0b10020a0f003b9ac9ff", "2026-11-16T10:15:00.999Z"),
        ("0000010101000000000000 00", "0000-01-01T00:00:00.000Z"),
        ("ffff0c1f01173b3b00000000", "+65535-12-31T23:59:59.000Z"),
        ("2710010101000000 00000000", "+10000-01-01T00:00:00.000Z"),
    ] {
        assert_eq!(utc("UTC", dtl(&hex(&bytes.replace(' ', ""))).unwrap()), want, "{bytes}");
    }
    assert_eq!(utc("Europe/Berlin", dtl(&hex("07ea031d01021e0000000000")).unwrap()), "2026-03-29T01:30:00.000Z");
    assert_eq!(utc("Europe/Berlin", dtl(&hex("07ea0a1901021e0000000000")).unwrap()), "2026-10-25T00:30:00.000Z");
    for (bytes, want) in [
        ("07ea021d010a0f0000000000", "DTL 2026-02-29 10:15:00 (+0 ns) is not a date and time"),
        ("07ea0b10020a0f3c00000000", "DTL 2026-11-16 10:15:60 (+0 ns) is not a date and time"),
        ("07ea0b1002180f0000000000", "DTL 2026-11-16 24:15:00 (+0 ns) is not a date and time"),
        ("07ea0b10020a0f003b9aca00", "DTL 2026-11-16 10:15:00 (+1000000000 ns) is not a date and time"),
    ] {
        assert_eq!(dtl(&hex(bytes)).unwrap_err(), want);
    }
    for (bytes, want) in [
        ("2611161015001230", "2026-11-16T10:15:00.123Z"),
        ("9001010000000000", "1990-01-01T00:00:00.000Z"),
        ("8912312359599994", "2089-12-31T23:59:59.999Z"),
    ] {
        assert_eq!(utc("UTC", date_and_time(&hex(bytes)).unwrap()), want, "{bytes}");
    }
    assert_eq!(
        date_and_time(&hex("2602291015001230")).unwrap_err(),
        "DATE_AND_TIME 2026-02-29 10:15:00.123 is not a date and time"
    );
    for (days, want) in [(0, "1990-01-01T00:00:00.000Z"), (65_535, "2169-06-06T00:00:00.000Z")] {
        assert_eq!(utc("UTC", s7_date(days).unwrap()), want);
    }
}
