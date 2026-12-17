//! CP56Time2a from a UTC instant, in the zone the station is configured to send.

use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use chrono_tz::{OffsetComponents, Tz};

use opencap_iec104::time::Cp56;

/// `at` as CP56Time2a in `zone`: local clock fields, the summer-time bit (SU) from the zone's rules, weekday 1 = Monday.
/// `invalid` sets the IV bit (the time is a guess).
pub fn cp56(at: DateTime<Utc>, zone: Tz, invalid: bool) -> Cp56 {
    let local = at.with_timezone(&zone);
    let summer = local.offset().dst_offset() != chrono::Duration::zero();
    // a leap second is 60 s and 999 ms at most; the field holds 0..=59999
    let millis = (local.second() * 1000 + (local.nanosecond() / 1_000_000).min(999)).min(59_999) as u16;
    Cp56 {
        millis,
        minute: local.minute() as u8,
        invalid,
        hour: local.hour() as u8,
        summer,
        day: local.day() as u8,
        weekday: local.weekday().number_from_monday() as u8,
        month: local.month() as u8,
        year: (local.year().rem_euclid(100)) as u8,
    }
}

/// The instant a CP56Time2a means in `zone` (tests; the server only encodes).
pub fn utc_of(t: &Cp56, zone: Tz) -> Option<DateTime<Utc>> {
    let naive = chrono::NaiveDate::from_ymd_opt(2000 + i32::from(t.year), u32::from(t.month), u32::from(t.day))?
        .and_hms_milli_opt(
            u32::from(t.hour),
            u32::from(t.minute),
            u32::from(t.millis / 1000),
            u32::from(t.millis % 1000),
        )?;
    match zone.from_local_datetime(&naive) {
        chrono::LocalResult::Single(d) => Some(d.with_timezone(&Utc)),
        chrono::LocalResult::Ambiguous(first, second) => {
            Some(if t.summer { first } else { second }.with_timezone(&Utc))
        }
        chrono::LocalResult::None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn utc_fields_and_the_weekday() {
        // 2026-06-15 12:30:01.500 UTC is a Monday
        let t = Utc.with_ymd_and_hms(2026, 6, 15, 12, 30, 1).unwrap() + chrono::Duration::milliseconds(500);
        let c = cp56(t, Tz::UTC, false);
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
        let zone: Tz = "Europe/Berlin".parse().unwrap();
        let summer = cp56(Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap(), zone, false);
        assert_eq!((summer.hour, summer.summer), (14, true));
        let winter = cp56(Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap(), zone, false);
        assert_eq!((winter.hour, winter.summer), (13, false));
        // the hour that occurs twice in October is told apart by SU
        let first = cp56(Utc.with_ymd_and_hms(2026, 10, 25, 0, 30, 0).unwrap(), zone, false);
        let second = cp56(Utc.with_ymd_and_hms(2026, 10, 25, 1, 30, 0).unwrap(), zone, false);
        assert_eq!((first.hour, first.summer), (2, true));
        assert_eq!((second.hour, second.summer), (2, false));
        assert_eq!(utc_of(&first, zone), Some(Utc.with_ymd_and_hms(2026, 10, 25, 0, 30, 0).unwrap()));
        assert_eq!(utc_of(&second, zone), Some(Utc.with_ymd_and_hms(2026, 10, 25, 1, 30, 0).unwrap()));
    }

    #[test]
    fn year_and_invalid_bit() {
        let c = cp56(Utc.with_ymd_and_hms(2099, 12, 31, 23, 59, 59).unwrap(), Tz::UTC, true);
        assert_eq!((c.year, c.month, c.day, c.invalid, c.millis), (99, 12, 31, true, 59_000));
        assert_eq!(c.weekday, 4, "2099-12-31 is a Thursday");
    }
}
