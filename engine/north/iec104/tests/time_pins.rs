//! The local clock fields of CP56Time2a around the changes of the clock, pinned while the engine still used chrono (D-785).

use opentag_core::dtypes::parse_date;
use opentag_core::value::iso_utc;
use opentag_north_iec104::time::{cp56, utc_of};

#[test]
fn a_time_goes_out_with_the_same_seven_bytes_and_reads_back() {
    let mut wrong = Vec::new();
    for (zone, at, want, back) in [
        ("UTC", "1970-01-01T00:00:00Z", "00000000810146", None),
        ("UTC", "1969-12-31T23:59:59.999Z", "5fea3b177f0c45", None),
        ("UTC", "2016-12-31T23:59:60.5Z", "5fea3b17df0c10", Some("2016-12-31T23:59:59.999Z")),
        ("UTC", "2024-02-29T12:00:00.0009Z", "0000000c9d0218", Some("2024-02-29T12:00:00.000Z")),
        ("Europe/Berlin", "2026-03-29T00:59:59.999Z", "5fea3b01fd031a", Some("2026-03-29T00:59:59.999Z")),
        ("Europe/Berlin", "2026-03-29T01:00:00Z", "00000083fd031a", Some("2026-03-29T01:00:00.000Z")),
        ("Europe/Berlin", "2026-10-25T00:30:00Z", "00001e82f90a1a", Some("2026-10-25T00:30:00.000Z")),
        ("Europe/Berlin", "2026-10-25T01:30:00Z", "00001e02f90a1a", Some("2026-10-25T01:30:00.000Z")),
        ("Asia/Calcutta", "2026-12-31T18:30:00Z", "00000000a1011b", Some("2026-12-31T18:30:00.000Z")),
        ("Australia/Lord_Howe", "2026-04-04T14:45:00Z", "00002d81e5041a", Some("2026-04-04T14:45:00.000Z")),
        ("Australia/Lord_Howe", "2026-04-04T15:15:00Z", "00002d01e5041a", Some("2026-04-04T15:15:00.000Z")),
        ("UTC", "9999-12-31T23:59:59Z", "78e63b17bf0c63", None),
        ("Europe/Berlin", "2100-07-01T12:00:00Z", "0000000d810700", None),
    ] {
        let zone = zone.parse().unwrap();
        let sent = cp56(parse_date(at).unwrap(), zone, false);
        let bytes: String = sent.encode().iter().map(|b| format!("{b:02x}")).collect();
        if bytes != want {
            wrong.push(format!("{at}: {bytes}, not {want}"));
        }
        if let Some(back) = back {
            assert_eq!(utc_of(&sent, zone).map(iso_utc).as_deref(), Some(back), "{at}");
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
