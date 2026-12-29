//! What the engine reads and writes as a time, pinned text by text (D-785, #80). The expected files were written by the engine
//! while it still used chrono and chrono-tz; they are what an installed node, its files and its clients depend on. A change of
//! the time library must leave them as they are. `OPENTAG_BLESS=1` writes them again after a change that is meant.

mod local;

use std::fmt::Write as _;
use std::path::Path;

use opentag_core::device_time::DeviceZone;
use opentag_core::dtypes::{date_value, from_unix_millis, parse_date};
use opentag_core::system_tags::{clock_tags, parse_ts};
use opentag_core::value::{iso_utc, py_isoformat};

fn pinned(name: &str, got: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/time_pins").join(name);
    if std::env::var_os("OPENTAG_BLESS").is_some() {
        std::fs::write(&path, got).unwrap();
    }
    let want = std::fs::read_to_string(&path).unwrap();
    for (n, (got, want)) in got.lines().zip(want.lines()).enumerate() {
        assert_eq!(got, want, "{name}, line {}", n + 1);
    }
    assert_eq!(got.lines().count(), want.lines().count(), "{name}");
}

/// Texts that are a time, or nearly one.
const TEXTS: &[&str] = &[
    // the forms the engine writes
    "2026-11-16T10:15:00Z",
    "2026-11-16T10:15:00.123Z",
    "2026-11-16T10:15:00.123456Z",
    "2026-11-16T10:15:00.123456789Z",
    "2026-11-16T10:15:00+00:00",
    "2026-11-16T10:15:00.000001+00:00",
    // cut off, never rounded
    "2026-12-31T23:59:59.9999Z",
    "2026-12-31T23:59:59.999999999Z",
    "2026-12-31T23:59:59.9999999999999Z",
    "2026-01-01T00:00:00.0000001Z",
    // the epoch and before it
    "1970-01-01T00:00:00Z",
    "1970-01-01T00:00:00.0004Z",
    "1969-12-31T23:59:59Z",
    "1969-12-31T23:59:59.9999Z",
    "1969-12-31T23:59:59.999999999Z",
    "1969-12-31T23:59:58.000000001Z",
    "1900-03-01T00:00:00Z",
    "1601-01-01T00:00:00Z",
    // leap days, and days that are none
    "2024-02-29T12:00:00Z",
    "2000-02-29T23:59:59Z",
    "2100-02-29T00:00:00Z",
    "2026-02-29T00:00:00Z",
    "2026-04-31T00:00:00Z",
    "2026-00-10T00:00:00Z",
    "2026-13-10T00:00:00Z",
    "2026-01-00T00:00:00Z",
    // the ends of the calendar
    "0000-01-01T00:00:00Z",
    "0000-01-01T00:00:00+00:01",
    "0001-01-01T00:00:00Z",
    "9999-12-30T22:00:01Z",
    "9999-12-31T23:59:59Z",
    "9999-12-31T23:59:59.999Z",
    "9999-12-31T23:59:59-00:01",
    "9999-12-31T23:59:59-23:59",
    "10000-01-01T00:00:00Z",
    "+2026-11-16T10:15:00Z",
    "-0001-11-16T10:15:00Z",
    // offsets
    "2026-11-16T15:45:00+05:30",
    "2026-11-16T02:15:00-08:00",
    "2026-11-16T10:15:00-00:00",
    "2026-11-16T10:15:00\u{2212}08:00",
    "2026-11-16T10:15:00+23:59",
    "2026-11-16T10:15:00-23:59",
    "2026-11-16T10:15:00+24:00",
    "2026-11-16T10:15:00+99:00",
    "2026-11-16T10:15:00+05:60",
    "2026-11-16T10:15:00+0530",
    "2026-11-16T10:15:00+05",
    "2026-11-16T10:15:00+05:3",
    "2026-11-16T10:15:00+5:30",
    "2026-11-16T10:15:00+05:30:00",
    "2026-11-16T10:15:00 +05:30",
    "2026-11-16T10:15:00",
    "2026-11-16T10:15:00UTC",
    "2026-11-16T10:15:00[UTC]",
    "2026-11-16T10:15:00Z[UTC]",
    // capitals, spaces and other separators
    "2026-11-16t10:15:00z",
    "2026-11-16 10:15:00Z",
    "2026-11-16 10:15:00z",
    "2026-11-16_10:15:00Z",
    "2026-11-16  10:15:00Z",
    " 2026-11-16T10:15:00Z",
    "2026-11-16T10:15:00Z ",
    "2026-11-16T10:15:00Zz",
    "2026-11-16T10:15:00Z\n",
    // too little
    "",
    "2026",
    "2026-11-16",
    "2026-11-16T10:15Z",
    "2026-11-16T10:15+00:00",
    "2026-11-16T10Z",
    "20261116T101500Z",
    "2026-11-16T101500Z",
    "2026-W47-1T10:15:00Z",
    "2026-320T10:15:00Z0",
    // fractions
    "2026-11-16T10:15:00.Z",
    "2026-11-16T10:15:00.",
    "2026-11-16T10:15:00,5Z",
    "2026-11-16T10:15:00.5Z",
    "2026-11-16T10:15:00.5",
    "2026-11-16T10:15:00.5+01:00",
    "2026-11-16T10:15:00.0Z",
    "2026-11-16T10:15:00.12a4Z",
    // times that no clock shows, and the leap second
    "2026-11-16T24:00:00Z",
    "2026-11-16T25:00:00Z",
    "2026-11-16T10:60:00Z",
    "2026-11-16T10:15:61Z",
    "2026-11-16T10:15:99Z",
    "2016-12-31T23:59:60Z",
    "2016-12-31T23:59:60.5Z",
    "2016-12-31T23:59:60.999999999Z",
    "2017-01-01T05:29:60+05:30",
    "2026-11-16T10:15:60Z",
    // digits that are not ASCII, and nonsense
    "٢٠٢٦-11-16T10:15:00Z",
    "2026-11-16T10:15:0०Z",
    "yesterday",
    "2026/11/16T10:15:00Z",
    "2026-11-16T10-15-00Z",
    "2026-1-6T1:5:0Z and more",
    "1796119200250",
];

/// Milliseconds since 1970, as devices and scripts give them.
const MILLIS: &[i64] = &[
    0,
    1,
    -1,
    -999,
    -1000,
    -1001,
    1_796_119_200_250,
    951_782_399_999,
    -62_135_596_800_000,
    -62_167_219_200_000,
    -62_167_219_200_001,
    253_402_207_200_999,
    253_402_300_799_999,
    253_402_300_800_000,
    // the largest time of DNP3 (48 bits)
    281_474_976_710_655,
    // the ends of what is a time
    8_210_266_876_799_999,
    8_210_266_876_800_000,
    -8_334_601_228_800_000,
    -8_334_601_228_800_001,
    i64::MAX,
    i64::MIN,
];

#[test]
fn a_text_is_read_or_refused_as_before_and_written_the_same_way() {
    let mut out = String::new();
    for text in TEXTS {
        match parse_ts(text) {
            Err(why) => {
                assert!(parse_date(text).is_none(), "{text:?}");
                writeln!(out, "{text:?} refused | {why}").unwrap();
            }
            Ok(t) => {
                assert_eq!(parse_date(text), Some(t), "{text:?}");
                writeln!(out, "{text:?} | {} | {} | {:?}", iso_utc(t), py_isoformat(t), date_value(t)).unwrap();
            }
        }
    }
    pinned("texts.txt", &out);
}

#[test]
fn a_time_in_milliseconds_is_written_the_same_way() {
    let mut out = String::new();
    for ms in MILLIS {
        match from_unix_millis(*ms) {
            None => writeln!(out, "{ms} is no time").unwrap(),
            Some(t) => writeln!(out, "{ms} | {} | {}", iso_utc(t), py_isoformat(t)).unwrap(),
        }
    }
    pinned("millis.txt", &out);
}

/// Zones with a change at midnight, of half an hour, of a whole day, of negative summer time, old links and odd offsets.
const ZONES: &[&str] = &[
    "UTC",
    "Etc/GMT+12",
    "Etc/GMT-14",
    "Europe/Berlin",
    "Europe/Dublin",
    "America/New_York",
    "America/Sao_Paulo",
    "America/St_Johns",
    "Asia/Kolkata",
    "Asia/Calcutta",
    "Asia/Kathmandu",
    "Australia/Lord_Howe",
    "Australia/Sydney",
    "Pacific/Apia",
    "Africa/Monrovia",
    "US/Pacific",
];

#[test]
fn the_clock_of_a_zone_shows_the_same() {
    let instants = [
        "1883-06-01T00:00:00Z",
        "1945-08-14T22:00:00Z",
        "1969-12-31T23:59:59.999Z",
        "1970-01-01T00:00:00Z",
        "1971-06-01T12:00:00Z",
        "2011-12-30T09:59:59Z",
        "2011-12-30T10:00:00Z",
        "2016-12-31T23:59:60.25Z",
        "2024-02-29T12:00:00Z",
        // Berlin: the last moment before and the first after the change, both ways
        "2026-03-29T00:59:59.999Z",
        "2026-03-29T01:00:00Z",
        "2026-10-25T00:30:00Z",
        "2026-10-25T00:59:59Z",
        "2026-10-25T01:00:00Z",
        "2026-10-25T01:30:00Z",
        // New York
        "2026-03-08T07:00:00Z",
        "2026-11-01T06:00:00Z",
        // Lord Howe
        "2026-04-04T14:59:59Z",
        "2026-04-04T15:00:00Z",
        "2026-10-03T15:30:00Z",
        "2026-12-31T18:30:00Z",
        "2050-07-01T12:00:00Z",
        "2099-07-01T12:00:00Z",
        // the rules of summer time end with the year 2099
        "2100-07-01T12:00:00Z",
        "2101-01-01T12:00:00Z",
        "9999-12-31T23:59:59Z",
        "0000-01-01T00:00:00Z",
    ];
    let mut out = String::new();
    for zone in ZONES {
        for at in instants {
            let tags = clock_tags(parse_date(at).unwrap(), zone.parse().unwrap());
            let shown: Vec<String> = tags.iter().map(|(name, value)| format!("{name}={value:?}")).collect();
            writeln!(out, "{zone} {at} | {}", shown.join(" ")).unwrap();
        }
    }
    pinned("clocks.txt", &out);
}

#[test]
fn a_local_time_of_a_device_means_the_same_moment() {
    let locals = [
        "1945-05-24T02:30:00Z",
        "1970-01-01T00:00:00Z",
        "2011-12-30T12:00:00Z",
        "2026-03-08T02:30:00Z",
        "2026-03-29T01:59:59.999Z",
        "2026-03-29T02:00:00Z",
        "2026-03-29T02:59:59.999999999Z",
        "2026-03-29T03:00:00Z",
        "2026-04-05T01:29:59Z",
        "2026-04-05T01:30:00Z",
        "2026-04-05T01:59:59Z",
        "2026-04-05T02:00:00Z",
        "2026-10-04T02:15:00Z",
        "2026-10-25T01:59:59Z",
        "2026-10-25T02:00:00Z",
        "2026-10-25T02:59:59.5Z",
        "2026-10-25T03:00:00Z",
        "2026-11-01T01:30:00Z",
        "2099-07-01T12:00:00Z",
        "2100-07-01T12:00:00Z",
        "9999-12-31T23:59:59Z",
        "0001-01-01T00:00:00Z",
    ];
    let mut out = String::new();
    for name in ZONES.iter().copied().chain(["+05:30", "-0800", "+02", "+14:00", "-14:00"]) {
        let zone = DeviceZone::parse(name).unwrap();
        for local in locals {
            let (utc, fold) = local::local_to_utc(&zone, local);
            writeln!(out, "{name} {local} | {utc} {}", fold.as_str()).unwrap();
        }
    }
    pinned("locals.txt", &out);
}

/// Every name that was one with chrono-tz 0.10.4, and names that were none: the names are case sensitive.
#[test]
fn a_zone_name_is_known_or_refused_as_before() {
    let names = include_str!("zones.txt");
    assert_eq!(names.lines().count(), 597);
    for name in names.lines() {
        assert!(DeviceZone::parse(name).is_ok(), "{name} was a zone");
    }
    for name in [
        "",
        " ",
        "utc",
        "Utc",
        "europe/berlin",
        "EUROPE/BERLIN",
        "asia/calcutta",
        "Europe/Berlin ",
        " Europe/Berlin",
        "Europe/berlin",
        "Europe",
        "Europe/",
        "Factory",
        "Etc/Unknown",
        "localtime",
        "posixrules",
        "posix/Europe/Berlin",
        "right/Europe/Berlin",
        "CET-1CEST,M3.5.0,M10.5.0/3",
        "CEST",
        "Mars/Olympus",
        "../Europe/Berlin",
        "/usr/share/zoneinfo/Europe/Berlin",
        ":Europe/Berlin",
        "Europe/Berlin\0",
    ] {
        assert!(DeviceZone::parse(name).is_err(), "{name:?} was no zone");
    }
}
