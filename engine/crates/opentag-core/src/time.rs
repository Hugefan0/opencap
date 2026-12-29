//! Time: the engine's timestamp, the texts it is read from and written as, and the zones (D-785, #80).
//!
//! The calendar and the time zones come from `jiff`; the IANA database is compiled in, so a zone means the same on every
//! computer. [`Timestamp`] is a type of our own because `jiff::Timestamp` ends at 9999-12-30T22:00:00Z and has no leap second,
//! and devices, scripts and files give both: OPC UA says "no end" with 9999-12-31T23:59:59Z, and a DNP3 time reaches the year
//! 10889. The texts are ours too, because jiff reads more than the engine accepts and writes other fractions.
//!
//! Everything that writes a time goes through the few forms here. They cut a fraction off and never round it.

mod parse;
mod strftime;
mod zone;

use std::fmt;
use std::num::NonZeroU32;
use std::ops::{Add, AddAssign, Sub, SubAssign};
use std::time::{Duration, SystemTime};

use jiff::tz::Offset;

pub use jiff::SignedDuration as Span;
pub use parse::ParseError;
pub use zone::{Local, Meaning, UnknownZone, Zone};

const SECOND_NS: u32 = 1_000_000_000;
const DAY_S: i64 = 86_400;
/// The calendar repeats every 400 years, and with it the days of the week.
const ERA_YEARS: i32 = 400;
const ERA_S: i64 = 146_097 * DAY_S;
/// Seconds between 1601-01-01, where the FILETIME of Windows and the time of OPC UA begin, and 1970-01-01.
const FILETIME_EPOCH_S: i64 = 11_644_473_600;

/// `n` days of 24 hours.
pub fn days(n: i64) -> Span {
    Span::from_secs(n.saturating_mul(DAY_S))
}

/// A moment in UTC, to the nanosecond, in the years -262143 to 262142.
///
/// A leap second is the second :59 with a fraction of one second or more. It is written as `:60`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    secs: i64,
    /// The nanoseconds and one more, so that an `Option<Timestamp>` is no larger than a `Timestamp`.
    nanos_and_one: NonZeroU32,
}

/// How many digits of a second are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Digits {
    Secs,
    Millis,
    Micros,
}

/// The fields of a date and a time of day, in the zone of whoever made them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Civil {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    /// 0 to 59, also in a leap second.
    pub second: u8,
    /// One second or more in a leap second.
    pub nanos: u32,
}

impl Timestamp {
    pub const UNIX_EPOCH: Timestamp = Timestamp::exact(0, 0);
    pub const MIN: Timestamp = Timestamp::exact(-8_334_601_228_800, 0);
    pub const MAX: Timestamp = Timestamp::exact(8_210_266_876_799, SECOND_NS - 1);

    const fn exact(secs: i64, nanos: u32) -> Timestamp {
        Timestamp { secs, nanos_and_one: NonZeroU32::MIN.saturating_add(nanos) }
    }

    pub fn now() -> Timestamp {
        SystemTime::now().into()
    }

    /// Seconds since 1970 and the nanoseconds after them. `None` outside the calendar, and for a fraction of a second or more
    /// that is no leap second.
    pub fn from_unix(secs: i64, nanos: u32) -> Option<Timestamp> {
        let whole = nanos < SECOND_NS || (nanos < 2 * SECOND_NS && secs.rem_euclid(60) == 59);
        whole.then(|| Timestamp::exact(secs, nanos)).filter(|t| (Self::MIN.secs..=Self::MAX.secs).contains(&t.secs))
    }

    pub fn from_unix_millis(ms: i64) -> Option<Timestamp> {
        Self::from_unix(ms.div_euclid(1000), ms.rem_euclid(1000) as u32 * 1_000_000)
    }

    /// A date and a time of day in UTC; `None` when there is no such date or time.
    pub fn utc(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Option<Timestamp> {
        Civil::new((year, month, day), (hour, minute, second), 0).map(Civil::as_utc)
    }

    /// Ticks of 100 ns since 1601: a FILETIME of Windows, a `DateTime` of OPC UA.
    pub fn from_filetime(ticks: i64) -> Timestamp {
        let nanos = ticks.rem_euclid(10_000_000) as u32 * 100;
        Timestamp::exact(ticks.div_euclid(10_000_000) - FILETIME_EPOCH_S, nanos)
    }

    /// See [`Timestamp::from_filetime`]. What the 64 bits cannot hold is their largest or smallest value.
    pub fn filetime(self) -> i64 {
        let ticks = i128::from(self.secs + FILETIME_EPOCH_S) * 10_000_000 + i128::from(self.nanos() / 100);
        ticks.clamp(i64::MIN.into(), i64::MAX.into()) as i64
    }

    /// Read an RFC 3339 time: `T`, `t` or a space between date and time, seconds always, any number of digits after them, and
    /// `Z`, `z` or an offset with minutes.
    pub fn parse(text: &str) -> Result<Timestamp, ParseError> {
        parse::rfc3339(text)
    }

    /// Read the time of a mail or HTTP header (RFC 2822): `Tue, 01 Dec 2026 10:00:00 GMT`.
    pub fn parse_header(text: &str) -> Result<Timestamp, ParseError> {
        parse::rfc2822(text)
    }

    /// Whole seconds since 1970.
    pub fn unix_secs(self) -> i64 {
        self.secs
    }

    /// Whole milliseconds since 1970, cut off towards the past.
    pub fn unix_millis(self) -> i64 {
        self.secs * 1000 + i64::from(self.nanos() / 1_000_000)
    }

    /// The nanoseconds after the whole second.
    pub fn nanos(self) -> u32 {
        self.nanos_and_one.get() - 1
    }

    /// Without what is smaller than a microsecond.
    pub fn to_micros(self) -> Timestamp {
        Timestamp::exact(self.secs, self.nanos() / 1000 * 1000)
    }

    pub fn civil(self) -> Civil {
        civil_of(self.secs, self.nanos())
    }

    /// RFC 3339 in UTC with `Z`: `2026-11-16T10:15:00.123Z`.
    pub fn rfc3339(self, digits: Digits) -> String {
        let mut out = String::with_capacity(27);
        self.civil().write_rfc3339(&mut out, digits);
        out.push('Z');
        out
    }

    /// `2026-11-16T10:15:00.123456+00:00`: the microseconds only when there are some.
    pub fn isoformat(self) -> String {
        let mut out = String::with_capacity(32);
        self.civil().write_rfc3339(&mut out, Digits::Secs);
        match self.nanos() / 1000 {
            0 => {}
            // not `push_digits`: a leap second has seven
            micros => push(&mut out, format_args!(".{micros:06}")),
        }
        out.push_str("+00:00");
        out
    }

    /// `20261116T101500`, for the names of files.
    pub fn compact(self) -> String {
        let c = self.civil();
        let mut out = c.compact_date();
        out.push('T');
        for part in [c.hour, c.minute, c.shown_second()] {
            push_two(&mut out, part);
        }
        out
    }

    /// The time `by` later. The end of the calendar is not passed.
    ///
    /// A leap second counts only for a sum that ends in it.
    fn moved(self, by: Span) -> Timestamp {
        let mut nanos = i128::from(self.nanos()) + by.as_nanos();
        let second = i128::from(SECOND_NS);
        if self.nanos() >= SECOND_NS {
            if (0..2 * second).contains(&nanos) {
                return Timestamp::exact(self.secs, nanos as u32);
            }
            if nanos >= second {
                nanos -= second;
            }
        }
        let secs = i128::from(self.secs) + nanos.div_euclid(second);
        if secs < Self::MIN.secs.into() {
            Self::MIN
        } else if secs > Self::MAX.secs.into() {
            Self::MAX
        } else {
            Timestamp::exact(secs as i64, nanos.rem_euclid(second) as u32)
        }
    }
}

impl Default for Timestamp {
    fn default() -> Timestamp {
        Timestamp::UNIX_EPOCH
    }
}

impl From<SystemTime> for Timestamp {
    fn from(t: SystemTime) -> Timestamp {
        match t.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(d) => Timestamp::exact(i64::try_from(d.as_secs()).unwrap_or(i64::MAX), d.subsec_nanos()),
            Err(before) => Timestamp::UNIX_EPOCH - Span::try_from(before.duration()).unwrap_or(Span::MAX),
        }
        .min(Timestamp::MAX)
    }
}

impl From<Timestamp> for SystemTime {
    /// A time the clock of the operating system cannot hold (before 1601 on Windows) is 1970.
    fn from(t: Timestamp) -> SystemTime {
        let whole = Duration::from_secs(t.secs.unsigned_abs());
        let epoch = SystemTime::UNIX_EPOCH;
        let at = if t.secs < 0 { epoch.checked_sub(whole) } else { epoch.checked_add(whole) };
        at.and_then(|at| at.checked_add(Duration::from_nanos(t.nanos().into()))).unwrap_or(epoch)
    }
}

impl Add<Span> for Timestamp {
    type Output = Timestamp;
    fn add(self, by: Span) -> Timestamp {
        self.moved(by)
    }
}

impl Sub<Span> for Timestamp {
    type Output = Timestamp;
    fn sub(self, by: Span) -> Timestamp {
        self.moved(by.checked_neg().unwrap_or(Span::MAX))
    }
}

impl AddAssign<Span> for Timestamp {
    fn add_assign(&mut self, by: Span) {
        *self = *self + by;
    }
}

impl SubAssign<Span> for Timestamp {
    fn sub_assign(&mut self, by: Span) {
        *self = *self - by;
    }
}

impl Sub for Timestamp {
    type Output = Span;
    fn sub(self, earlier: Timestamp) -> Span {
        Span::new(self.secs - earlier.secs, self.nanos() as i32 - earlier.nanos() as i32)
    }
}

impl fmt::Debug for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.strftime("%Y-%m-%dT%H:%M:%S%.fZ").expect("the format is right"))
    }
}

/// The fields of a count of seconds since 1970, which may lie a day outside the calendar of [`Timestamp`] when it is a local
/// time.
fn civil_of(secs: i64, nanos: u32) -> Civil {
    let era = secs.div_euclid(ERA_S);
    let in_era = jiff::Timestamp::from_second(secs.rem_euclid(ERA_S)).expect("400 years after 1970 is a time");
    let t = Offset::UTC.to_datetime(in_era);
    Civil {
        year: i32::from(t.year()) + era as i32 * ERA_YEARS,
        month: t.month() as u8,
        day: t.day() as u8,
        hour: t.hour() as u8,
        minute: t.minute() as u8,
        second: t.second() as u8,
        nanos,
    }
}

impl Civil {
    /// `None` when there is no such date or time of day.
    pub fn new((year, month, day): (i32, u8, u8), (hour, minute, second): (u8, u8, u8), nanos: u32) -> Option<Civil> {
        let civil = Civil { year, month, day, hour, minute, second, nanos };
        let whole = nanos < SECOND_NS || (nanos < 2 * SECOND_NS && second == 59);
        // the years of Timestamp::MIN and MAX
        let known = (-262_143..=262_142).contains(&year);
        (known && whole && hour < 24 && minute < 60 && second < 60 && civil.in_era().is_some()).then_some(civil)
    }

    /// The same date in the years 2000 to 2399, and how many years were taken off.
    fn in_era(&self) -> Option<(jiff::civil::Date, i32)> {
        let year = self.year.rem_euclid(ERA_YEARS) + 2000;
        let date = jiff::civil::Date::new(year as i16, self.month as i8, self.day as i8).ok()?;
        Some((date, self.year - year))
    }

    fn date(&self) -> (jiff::civil::Date, i32) {
        self.in_era().expect("Civil::new and civil_of make real dates")
    }

    /// The time these fields mean in UTC.
    pub fn as_utc(self) -> Timestamp {
        let (date, years) = self.date();
        let days = (date - jiff::civil::Date::constant(2000, 1, 1)).get_days();
        let of_day = i64::from(self.hour) * 3600 + i64::from(self.minute) * 60 + i64::from(self.second);
        // 2000-01-01 is 10957 days after 1970-01-01
        let secs = (i64::from(days) + 10_957) * DAY_S + of_day + i64::from(years / ERA_YEARS) * ERA_S;
        Timestamp::exact(secs, self.nanos)
    }

    /// 1 is Monday, 7 is Sunday.
    pub fn weekday(&self) -> u8 {
        self.date().0.weekday().to_monday_one_offset() as u8
    }

    /// The second a clock shows: 60 in a leap second.
    pub fn shown_second(&self) -> u8 {
        self.second + (self.nanos / SECOND_NS) as u8
    }

    /// `2026-11-16`. The years outside 0 to 9999 have a sign.
    pub fn date_text(&self) -> String {
        let mut out = String::with_capacity(10);
        self.write_date(&mut out, "-");
        out
    }

    /// `10:15:00`.
    pub fn time_text(&self) -> String {
        let mut out = String::with_capacity(8);
        self.write_time(&mut out);
        out
    }

    /// `20261116`.
    pub fn compact_date(&self) -> String {
        let mut out = String::with_capacity(20);
        self.write_date(&mut out, "");
        out
    }

    fn write_date(&self, out: &mut String, between: &str) {
        match self.year {
            0..=9999 => {
                push_two(out, (self.year / 100) as u8);
                push_two(out, (self.year % 100) as u8);
            }
            far => push(out, format_args!("{far:+05}")),
        }
        for part in [self.month, self.day] {
            out.push_str(between);
            push_two(out, part);
        }
    }

    fn write_time(&self, out: &mut String) {
        push_two(out, self.hour);
        for part in [self.minute, self.shown_second()] {
            out.push(':');
            push_two(out, part);
        }
    }

    /// RFC 3339 without the offset.
    fn write_rfc3339(&self, out: &mut String, digits: Digits) {
        self.write_date(out, "-");
        out.push('T');
        self.write_time(out);
        match digits {
            Digits::Secs => {}
            Digits::Millis => push_fraction(out, self.nanos, 3),
            Digits::Micros => push_fraction(out, self.nanos, 6),
        }
    }
}

fn push(out: &mut String, text: fmt::Arguments<'_>) {
    fmt::Write::write_fmt(out, text).expect("a String takes every text");
}

fn push_two(out: &mut String, n: u8) {
    out.push(char::from(b'0' + n / 10));
    out.push(char::from(b'0' + n % 10));
}

/// `.` and the first `digits` digits of the fraction.
fn push_fraction(out: &mut String, nanos: u32, digits: usize) {
    out.push('.');
    push_digits(out, nanos, digits);
}

fn push_digits(out: &mut String, nanos: u32, digits: usize) {
    let mut unit = SECOND_NS / 10;
    for _ in 0..digits {
        out.push(char::from(b'0' + (nanos / unit % 10) as u8));
        unit /= 10;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str) -> Timestamp {
        Timestamp::parse(text).unwrap()
    }

    #[test]
    fn a_missing_time_takes_no_room() {
        assert_eq!(size_of::<Option<Timestamp>>(), 16);
    }

    #[test]
    fn a_sum_stops_at_the_ends_of_the_calendar() {
        assert_eq!(Timestamp::MAX + Span::from_secs(1), Timestamp::MAX);
        assert_eq!(Timestamp::MIN - Span::from_nanos(1), Timestamp::MIN);
        assert_eq!(Timestamp::UNIX_EPOCH + Span::MAX, Timestamp::MAX);
        assert_eq!(Timestamp::UNIX_EPOCH - Span::MIN, Timestamp::MAX);
        assert_eq!(Timestamp::UNIX_EPOCH + Span::MIN, Timestamp::MIN);
        assert_eq!(Timestamp::UNIX_EPOCH - days(i64::MAX), Timestamp::MIN);
        assert_eq!(Timestamp::MAX - Timestamp::MIN, Span::new(16_544_868_105_599, 999_999_999));
    }

    #[test]
    fn a_day_is_24_hours() {
        assert_eq!(t("2026-03-29T00:30:00Z") + days(1), t("2026-03-30T00:30:00Z"));
        assert_eq!(t("2024-02-28T12:00:00Z") + days(2), t("2024-03-01T12:00:00Z"));
        assert_eq!(t("2026-01-01T00:00:00.25Z") - Span::from_millis(500), t("2025-12-31T23:59:59.75Z"));
    }

    #[test]
    fn a_leap_second_is_kept_until_something_leaves_it() {
        let leap = t("2016-12-31T23:59:60.5Z");
        assert_eq!(leap + Span::from_millis(400), t("2016-12-31T23:59:60.9Z"));
        assert_eq!(leap + Span::from_millis(500), t("2017-01-01T00:00:00Z"));
        assert_eq!(leap - Span::from_secs(1), t("2016-12-31T23:59:59.5Z"));
        assert_eq!(leap - Span::from_secs(2), t("2016-12-31T23:59:58.5Z"));
        assert!(leap < t("2017-01-01T00:00:00Z") && leap > t("2016-12-31T23:59:59.999Z"));
        assert_eq!(Timestamp::from_unix(58, SECOND_NS), None);
    }

    #[test]
    fn the_clock_of_the_system_and_back() {
        for text in ["1970-01-01T00:00:00Z", "1969-12-31T23:59:59.25Z", "2026-11-16T10:15:00.1234567Z"] {
            assert_eq!(Timestamp::from(SystemTime::from(t(text))), t(text));
        }
    }

    #[test]
    fn fields_and_back() {
        for (text, weekday) in [("2026-11-16T10:15:00.5Z", 1), ("0000-01-01T00:00:00Z", 6), ("1969-12-31T23:59:59Z", 3)]
        {
            let civil = t(text).civil();
            assert_eq!((civil.as_utc(), civil.weekday()), (t(text), weekday), "{text}");
        }
        for edge in [Timestamp::MIN, Timestamp::MAX] {
            assert_eq!(edge.civil().as_utc(), edge);
        }
        assert_eq!(Civil::new((262_143, 1, 1), (0, 0, 0), 0), None);
        assert_eq!(Civil::new((2026, 2, 29), (0, 0, 0), 0), None);
        assert_eq!(Civil::new((2026, 2, 28), (0, 0, 60), 0), None);
        // month and day are whatever a device sent
        assert_eq!(Civil::new((2026, 255, 255), (0, 0, 0), 0), None);
    }

    #[test]
    fn ticks_of_100_ns_since_1601() {
        assert_eq!(Timestamp::from_filetime(0), t("1601-01-01T00:00:00Z"));
        assert_eq!(t("2026-11-16T10:15:00.123456789Z").filetime(), 134_392_977_001_234_567);
        assert_eq!((Timestamp::MAX.filetime(), Timestamp::MIN.filetime()), (i64::MAX, i64::MIN));
        for ticks in [i64::MIN, -1, i64::MAX] {
            assert_eq!(Timestamp::from_filetime(ticks).filetime(), ticks);
        }
    }
}
