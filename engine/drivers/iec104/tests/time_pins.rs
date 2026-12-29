//! What a time tag of a station means around the changes of the clock, pinned while the engine still used chrono (D-785).

use opentag_core::dtypes::parse_date;
use opentag_core::value::iso_utc;
use opentag_driver_iec104::station::{cp24_utc, cp56_utc};
use opentag_iec104::time::{Cp24, Cp56};

/// `YYMMDD HH:MM:SS.mmm` as the station sends it.
fn cp56(text: &str, summer: bool) -> Cp56 {
    let n = |range: std::ops::Range<usize>| text[range].parse::<u16>().unwrap();
    Cp56 {
        millis: n(13..15) * 1000 + n(16..19),
        minute: n(10..12) as u8,
        invalid: false,
        hour: n(7..9) as u8,
        summer,
        day: n(4..6) as u8,
        weekday: 0,
        month: n(2..4) as u8,
        year: n(0..2) as u8,
    }
}

#[test]
fn a_time_with_a_date_means_the_same_moment() {
    for (zone, local, summer, want) in [
        ("UTC", "261116 10:15:00.123", false, Some("2026-11-16T10:15:00.123Z")),
        ("Europe/Berlin", "260329 01:59:59.999", false, Some("2026-03-29T00:59:59.999Z")),
        ("Europe/Berlin", "260329 02:00:00.000", false, None),
        ("Europe/Berlin", "260329 02:59:59.999", true, None),
        ("Europe/Berlin", "260329 03:00:00.000", true, Some("2026-03-29T01:00:00.000Z")),
        ("Europe/Berlin", "261025 02:30:00.000", true, Some("2026-10-25T00:30:00.000Z")),
        ("Europe/Berlin", "261025 02:30:00.000", false, Some("2026-10-25T01:30:00.000Z")),
        ("Europe/Berlin", "261025 03:00:00.000", false, Some("2026-10-25T02:00:00.000Z")),
        ("Australia/Lord_Howe", "260405 01:45:00.000", true, Some("2026-04-04T14:45:00.000Z")),
        ("Australia/Lord_Howe", "260405 01:45:00.000", false, Some("2026-04-04T15:15:00.000Z")),
        ("Pacific/Apia", "111230 12:00:00.000", false, None),
        ("Asia/Calcutta", "991231 23:59:59.999", false, Some("2099-12-31T18:29:59.999Z")),
        ("UTC", "260229 00:00:00.000", false, None),
    ] {
        let got = cp56_utc(&cp56(local, summer), zone.parse().unwrap());
        assert_eq!(got.map(iso_utc).as_deref(), want, "{zone} {local}");
    }
}

#[test]
fn a_time_without_an_hour_is_the_one_nearest_to_now() {
    for (zone, now, minute, millis, want) in [
        ("UTC", "2026-06-15T12:02:00Z", 59, 0, Some("2026-06-15T11:59:00.000Z")),
        ("UTC", "2026-06-15T12:02:00Z", 3, 500, Some("2026-06-15T12:03:00.500Z")),
        ("UTC", "2026-06-15T12:30:00Z", 0, 0, Some("2026-06-15T12:00:00.000Z")),
        ("UTC", "2026-01-01T00:01:00Z", 58, 59_999, Some("2025-12-31T23:58:59.999Z")),
        ("Asia/Kolkata", "2026-06-15T12:02:00Z", 31, 0, Some("2026-06-15T12:01:00.000Z")),
        // in the hour that comes twice, and just after the one that is skipped
        ("Europe/Berlin", "2026-10-25T00:30:00Z", 29, 0, Some("2026-10-25T00:29:00.000Z")),
        ("Europe/Berlin", "2026-10-25T01:30:00Z", 29, 0, Some("2026-10-25T01:29:00.000Z")),
        ("Europe/Berlin", "2026-03-29T01:01:00Z", 59, 0, Some("2026-03-29T00:59:00.000Z")),
        ("Australia/Lord_Howe", "2026-10-03T15:30:00Z", 1, 0, None),
    ] {
        let got = cp24_utc(&Cp24 { millis, minute, invalid: false }, parse_date(now).unwrap(), zone.parse().unwrap());
        assert_eq!(got.map(iso_utc).as_deref(), want, "{zone} {now} {minute}");
    }
}
