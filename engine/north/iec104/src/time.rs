//! CP56Time2a from a UTC instant, in the zone the station is configured to send.

use opentag_core::time::{Civil, Meaning, Timestamp, Zone};

use opentag_iec104::time::Cp56;

/// `at` as CP56Time2a in `zone`: local clock fields, the summer-time bit (SU) from the zone's rules, weekday 1 = Monday.
/// `invalid` sets the IV bit (the time is a guess).
pub fn cp56(at: Timestamp, zone: Zone, invalid: bool) -> Cp56 {
    let local = zone.at(at).civil;
    // a leap second is the last millisecond of second 59: the field holds 0..=59999
    let millis = u16::from(local.second) * 1000 + (local.nanos / 1_000_000).min(999) as u16;
    Cp56 {
        millis,
        minute: local.minute,
        invalid,
        hour: local.hour,
        summer: zone.is_summer(at),
        day: local.day,
        weekday: local.weekday(),
        month: local.month,
        year: local.year.rem_euclid(100) as u8,
    }
}

/// The instant a CP56Time2a means in `zone` (tests; the server only encodes).
pub fn utc_of(t: &Cp56, zone: Zone) -> Option<Timestamp> {
    let local = Civil::new(
        (2000 + i32::from(t.year), t.month, t.day),
        (t.hour, t.minute, (t.millis / 1000) as u8),
        u32::from(t.millis % 1000) * 1_000_000,
    )?;
    match zone.when(local) {
        Meaning::One(at) => Some(at),
        Meaning::Two(first, second) => Some(if t.summer { first } else { second }),
        Meaning::Never => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentag_core::time::Span;

    #[test]
    fn utc_fields_and_the_weekday() {
        // 2026-06-15 12:30:01.500 UTC is a Monday
        let t = Timestamp::utc(2026, 6, 15, 12, 30, 1).unwrap() + Span::from_millis(500);
        let c = cp56(t, Zone::UTC, false);
        assert_eq!(
            c,
            Cp56 {
                millis: 1500,
                minute: 30,
                invalid: false,
                hour: 12,
                summer: false,
                day: 15,
                weekday: 1,
                month: 6,
                year: 26
            }
        );
        assert_eq!(c.encode(), [0xDC, 0x05, 30, 12, 15 | (1 << 5), 6, 26]);
        assert!(c.is_plausible());
    }

    #[test]
    fn a_zone_gives_local_fields_and_the_summer_bit() {
        let zone: Zone = "Europe/Berlin".parse().unwrap();
        let summer = cp56(Timestamp::utc(2026, 6, 15, 12, 0, 0).unwrap(), zone, false);
        assert_eq!((summer.hour, summer.summer), (14, true));
        let winter = cp56(Timestamp::utc(2026, 1, 15, 12, 0, 0).unwrap(), zone, false);
        assert_eq!((winter.hour, winter.summer), (13, false));
        // the hour that occurs twice in October is told apart by SU
        let first = cp56(Timestamp::utc(2026, 10, 25, 0, 30, 0).unwrap(), zone, false);
        let second = cp56(Timestamp::utc(2026, 10, 25, 1, 30, 0).unwrap(), zone, false);
        assert_eq!((first.hour, first.summer), (2, true));
        assert_eq!((second.hour, second.summer), (2, false));
        assert_eq!(utc_of(&first, zone), Some(Timestamp::utc(2026, 10, 25, 0, 30, 0).unwrap()));
        assert_eq!(utc_of(&second, zone), Some(Timestamp::utc(2026, 10, 25, 1, 30, 0).unwrap()));
    }

    #[test]
    fn year_and_invalid_bit() {
        let c = cp56(Timestamp::utc(2099, 12, 31, 23, 59, 59).unwrap(), Zone::UTC, true);
        assert_eq!((c.year, c.month, c.day, c.invalid, c.millis), (99, 12, 31, true, 59_000));
        assert_eq!(c.weekday, 4, "2099-12-31 is a Thursday");
    }
}
