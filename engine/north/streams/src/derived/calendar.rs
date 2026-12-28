//! Windows that begin at round times of the clock (docs/spec/derived-tags.md section 2.5, D-774).
//!
//! A [`Calendar`] answers one question: when did the window begin that holds this moment? The windows follow the **local** time
//! of a zone: a window of an hour begins on the hour, one of a day at midnight, one of a week on Monday at midnight. On the two
//! days a year when the clocks change:
//!
//! * a local time that is **skipped** begins its window at the change (with windows of an hour, 02:00 does not exist and the
//!   window after 01:00 is that of 03:00), so a window can be shorter: the day has 23 hours;
//! * an hour that comes **twice** is two windows when the windows are no longer than the change (hours, quarters of an hour), and
//!   one longer window otherwise (four hours last five, the day has 25).
//!
//! It reads no clock: the caller hands it the time.

use chrono::{DateTime, LocalResult, Offset, TimeZone, Utc};
use chrono_tz::Tz;

const DAY_MS: i64 = 86_400_000;
const WEEK_MS: i64 = 7 * DAY_MS;
/// The first of January 1970, day 0, was a Thursday: the Monday before it is three days earlier.
const MONDAY_MS: i64 = 3 * DAY_MS;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Calendar {
    zone: Tz,
    span_ms: i64,
}

impl Calendar {
    /// `span_ms` divides a day, or is a week (`DerivedSpec::validate`).
    pub fn new(zone: Tz, span_ms: i64) -> Calendar {
        Calendar { zone, span_ms: span_ms.max(1) }
    }

    /// The begin of the window that holds `at` (both in milliseconds since 1970, UTC).
    pub fn start_of(&self, at: i64) -> i64 {
        let local = self.local(at);
        let from = if self.span_ms == WEEK_MS { -MONDAY_MS } else { 0 };
        let begin = (local - from).div_euclid(self.span_ms) * self.span_ms + from;
        let Some(named) = DateTime::<Utc>::from_timestamp_millis(begin) else { return at };
        match self.zone.from_local_datetime(&named.naive_utc()) {
            LocalResult::Single(t) => t.timestamp_millis(),
            LocalResult::Ambiguous(first, second) => {
                let (first, second) = (first.timestamp_millis(), second.timestamp_millis());
                if self.span_ms <= second - first && second <= at {
                    second
                } else {
                    first
                }
            }
            LocalResult::None => self.reaches(begin),
        }
    }

    /// The local time at `at`, as if it were UTC.
    fn local(&self, at: i64) -> i64 {
        let offset = DateTime::<Utc>::from_timestamp_millis(at)
            .map_or(0, |t| self.zone.offset_from_utc_datetime(&t.naive_utc()).fix().local_minus_utc());
        at + i64::from(offset) * 1000
    }

    /// The moment the clocks jump over the local time `begin`. No zone is a day away from UTC.
    fn reaches(&self, begin: i64) -> i64 {
        let (mut before, mut after) = (begin - DAY_MS, begin + DAY_MS);
        while after - before > 1 {
            let middle = before + (after - before) / 2;
            if self.local(middle) >= begin {
                after = middle;
            } else {
                before = middle;
            }
        }
        after
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;

    fn at(s: &str) -> i64 {
        DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
    }

    fn cal(zone: &str, span: i64) -> Calendar {
        Calendar::new(zone.parse().unwrap(), span)
    }

    /// The begins of the windows between two moments, as local times with their offset, looking once a minute.
    fn begins(c: Calendar, from: &str, to: &str) -> Vec<String> {
        let mut out: Vec<i64> = Vec::new();
        for t in (at(from)..at(to)).step_by(MIN as usize) {
            let s = c.start_of(t);
            assert!(s <= t, "a window began before the moment it holds");
            if out.last() != Some(&s) {
                out.push(s);
            }
        }
        let text = |ms: i64| c.zone.timestamp_millis_opt(ms).unwrap().format("%d %H:%M %z").to_string();
        out.into_iter().map(text).collect()
    }

    #[test]
    fn windows_begin_on_the_hour_at_midnight_and_on_monday_of_the_zone() {
        // half past five hours ahead: the hour of Kolkata is not the hour of UTC
        let t = at("2026-12-02T10:47:12Z");
        assert_eq!(cal("UTC", HOUR).start_of(t), at("2026-12-02T10:00:00Z"));
        assert_eq!(cal("Asia/Kolkata", HOUR).start_of(t), at("2026-12-02T16:00:00+05:30"));
        assert_eq!(cal("Asia/Kolkata", 15 * MIN).start_of(t), at("2026-12-02T16:15:00+05:30"));
        assert_eq!(cal("Asia/Kolkata", DAY_MS).start_of(t), at("2026-12-02T00:00:00+05:30"));
        // the second of December 2026 is a Wednesday
        assert_eq!(cal("America/New_York", WEEK_MS).start_of(t), at("2026-11-30T00:00:00-05:00"));
        assert_eq!(cal("UTC", WEEK_MS).start_of(at("2026-11-30T00:00:00Z")), at("2026-11-30T00:00:00Z"));
        assert_eq!(cal("UTC", WEEK_MS).start_of(at("2026-11-29T23:59:59Z")), at("2026-11-23T00:00:00Z"));
    }

    #[test]
    fn the_hour_the_clocks_skip_has_no_window_and_its_day_is_shorter() {
        let (from, to) = ("2026-03-29T00:00:00+01:00", "2026-03-29T05:00:00+02:00");
        assert_eq!(
            begins(cal("Europe/Berlin", HOUR), from, to),
            ["29 00:00 +0100", "29 01:00 +0100", "29 03:00 +0200", "29 04:00 +0200"]
        );
        // 02:00 is a begin that does not exist: the window begins when the clocks jump over it
        assert_eq!(
            begins(cal("Europe/Berlin", 2 * HOUR), from, to),
            ["29 00:00 +0100", "29 03:00 +0200", "29 04:00 +0200"]
        );
        let day = cal("Europe/Berlin", DAY_MS);
        let begin = day.start_of(at("2026-03-29T12:00:00+02:00"));
        assert_eq!(day.start_of(at("2026-03-30T12:00:00+02:00")) - begin, 23 * HOUR);
    }

    #[test]
    fn the_hour_that_comes_twice_is_two_windows_of_an_hour_and_one_long_window_of_four() {
        let (from, to) = ("2026-10-25T00:00:00+02:00", "2026-10-25T05:00:00+01:00");
        assert_eq!(
            begins(cal("Europe/Berlin", HOUR), from, to),
            [
                "25 00:00 +0200",
                "25 01:00 +0200",
                "25 02:00 +0200",
                "25 02:00 +0100",
                "25 03:00 +0100",
                "25 04:00 +0100"
            ]
        );
        assert_eq!(begins(cal("Europe/Berlin", 4 * HOUR), from, to), ["25 00:00 +0200", "25 04:00 +0100"]);
        assert_eq!(
            begins(cal("Europe/Berlin", 2 * HOUR), from, to),
            ["25 00:00 +0200", "25 02:00 +0200", "25 04:00 +0100"]
        );
        let day = cal("Europe/Berlin", DAY_MS);
        let begin = day.start_of(at("2026-10-25T12:00:00+01:00"));
        assert_eq!(day.start_of(at("2026-10-26T12:00:00+01:00")) - begin, 25 * HOUR);
    }

    #[test]
    fn a_midnight_that_does_not_exist_and_one_that_comes_twice_begin_one_day_each() {
        // Havana changes at midnight: in spring 00:00 becomes 01:00, in autumn 01:00 becomes 00:00
        let day = cal("America/Havana", DAY_MS);
        assert_eq!(day.start_of(at("2026-03-08T09:00:00-04:00")), at("2026-03-08T01:00:00-04:00"));
        assert_eq!(day.start_of(at("2026-11-01T00:30:00-05:00")), at("2026-11-01T00:00:00-04:00"));
        assert_eq!(day.start_of(at("2026-11-01T09:00:00-05:00")), at("2026-11-01T00:00:00-04:00"));
    }

    #[test]
    fn a_change_of_half_an_hour_makes_one_window_longer() {
        // Lord Howe Island: at 02:00 back to 01:30
        assert_eq!(
            begins(cal("Australia/Lord_Howe", HOUR), "2026-04-05T00:00:00+11:00", "2026-04-05T04:00:00+10:30"),
            ["05 00:00 +1100", "05 01:00 +1100", "05 02:00 +1030", "05 03:00 +1030"]
        );
    }
}
