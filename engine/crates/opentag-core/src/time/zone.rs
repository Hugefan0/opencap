//! Time zones by their IANA name, from the database that is compiled in.

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::{LazyLock, PoisonError, RwLock};

use jiff::tz::{AmbiguousOffset, Offset, TimeZone, TimeZoneDatabase};

use super::{civil_of, push, Civil, Digits, Timestamp};

/// Never the database of the computer: a name that is valid here is valid everywhere, and Windows has none.
static ZONES: LazyLock<TimeZoneDatabase> = LazyLock::new(TimeZoneDatabase::bundled);

/// The zones that were asked for. They stay for the life of the process, which has a few of the 597 there are.
static USED: RwLock<BTreeMap<&'static str, &'static TimeZone>> = RwLock::new(BTreeMap::new());

static UTC: TimeZone = TimeZone::UTC;

/// 2100-01-01. From here on a zone keeps the offset it has at the end of 2099, as it always did in this engine: nobody knows
/// the rules of summer time that far ahead, and the times `jiff` can place end before those of a [`Timestamp`].
const RULES_END_S: i64 = 4_102_444_800;
const LAST_YEAR: i32 = 2099;

/// A time zone of the IANA database. Its names are case sensitive, and the old ones count (`Asia/Calcutta`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Zone(&'static TimeZone);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("no such time zone")]
pub struct UnknownZone;

impl FromStr for Zone {
    type Err = UnknownZone;

    fn from_str(name: &str) -> Result<Zone, UnknownZone> {
        if let Some(zone) = USED.read().unwrap_or_else(PoisonError::into_inner).get(name) {
            return Ok(Zone(zone));
        }
        // jiff finds a name in any case, and has two that are no place
        let found =
            ZONES.get(name).ok().filter(|z| z.iana_name() == Some(name) && !z.is_unknown() && name != "Factory");
        let found = found.ok_or(UnknownZone)?;
        let mut used = USED.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(zone) = used.get(name) {
            return Ok(Zone(zone));
        }
        let zone: &'static TimeZone = Box::leak(Box::new(found));
        used.insert(zone.iana_name().ok_or(UnknownZone)?, zone);
        Ok(Zone(zone))
    }
}

/// What a local time means in a zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Meaning {
    One(Timestamp),
    /// The clocks went back over it: it comes twice.
    Two(Timestamp, Timestamp),
    /// The clocks jumped over it.
    Never,
}

/// A moment as the clocks of a zone show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Local {
    pub civil: Civil,
    /// Seconds ahead of UTC.
    pub offset: i32,
}

impl Zone {
    pub const UTC: Zone = Zone(&UTC);

    fn placed(t: Timestamp) -> jiff::Timestamp {
        let secs = t.secs.min(RULES_END_S - 1);
        jiff::Timestamp::from_second(secs).unwrap_or(jiff::Timestamp::MIN)
    }

    /// How many seconds the zone is ahead of UTC at `t`.
    pub fn offset(&self, t: Timestamp) -> i32 {
        self.0.to_offset(Self::placed(t)).seconds()
    }

    /// Whether summer time is in force at `t`.
    pub fn is_summer(&self, t: Timestamp) -> bool {
        self.0.to_offset_info(Self::placed(t)).dst().is_dst()
    }

    pub fn at(&self, t: Timestamp) -> Local {
        let offset = self.offset(t);
        Local { civil: civil_of(t.secs + i64::from(offset), t.nanos()), offset }
    }

    /// The moment or the moments at which the clocks of the zone show `local`.
    pub fn when(&self, local: Civil) -> Meaning {
        let shown = local.as_utc();
        // the seconds alone: a leap second is one in every zone
        let behind = |by: i32| {
            let secs = (shown.secs - i64::from(by)).clamp(Timestamp::MIN.secs, Timestamp::MAX.secs);
            Timestamp::exact(secs, shown.nanos())
        };
        let known = i16::try_from(local.year).ok().filter(|y| *y <= LAST_YEAR as i16).and_then(|year| {
            let (month, day) = (local.month as i8, local.day as i8);
            let (hour, minute, second) = (local.hour as i8, local.minute as i8, local.second as i8);
            jiff::civil::DateTime::new(year, month, day, hour, minute, second, 0).ok()
        });
        let Some(known) = known else { return Meaning::One(behind(self.offset(shown))) };
        let behind = |by: Offset| behind(by.seconds());
        match self.0.to_ambiguous_timestamp(known).offset() {
            AmbiguousOffset::Unambiguous { offset } => Meaning::One(behind(offset)),
            AmbiguousOffset::Fold { before, after } => Meaning::Two(behind(before), behind(after)),
            AmbiguousOffset::Gap { .. } => Meaning::Never,
        }
    }
}

impl Local {
    /// RFC 3339 with the offset, also in UTC: `2026-11-16T15:45:00.123+05:30`.
    pub fn rfc3339(&self, digits: Digits) -> String {
        let mut out = String::with_capacity(32);
        self.civil.write_rfc3339(&mut out, digits);
        // an offset with seconds (before 1972) is written to the nearest minute
        let minutes = (self.offset.abs() + 30) / 60;
        push(
            &mut out,
            format_args!("{}{:02}:{:02}", if self.offset < 0 { '-' } else { '+' }, minutes / 60, minutes % 60),
        );
        out
    }

    /// `2026-11-16 15:45:00`: the `DateTime` of the payload.
    pub fn date_time(&self) -> String {
        format!("{} {}", self.civil.date_text(), self.civil.time_text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(name: &str) -> Zone {
        name.parse().unwrap()
    }

    /// The path of the zone files is looked up by `jiff` when it is asked for the database of the computer, which is never.
    #[test]
    fn a_zone_does_not_come_from_the_computer() {
        let names: Vec<_> = ZONES.available().map(|n| n.as_str().to_string()).collect();
        assert_eq!(names.len(), 598, "the names of the compiled database and Factory");
        assert!(!format!("{:?}", *ZONES).contains("ZoneInfo("), "{:?}", *ZONES);
    }

    #[test]
    fn the_far_ends_of_the_calendar_have_an_offset() {
        let berlin = zone("Europe/Berlin");
        for t in [Timestamp::MIN, Timestamp::MAX] {
            let local = berlin.at(t).civil;
            assert!(matches!(berlin.when(t.civil()), Meaning::One(_)), "{local:?}");
        }
        assert_eq!(berlin.at(Timestamp::MAX).offset, 3600);
        assert_eq!(zone("Australia/Sydney").at(Timestamp::MAX).offset, 11 * 3600, "the summer of December 2099 stays");
    }

    #[test]
    fn an_hour_that_comes_twice_and_one_that_never_comes() {
        let at = |text: &str| Timestamp::parse(text).unwrap();
        let berlin = zone("Europe/Berlin");
        let twice = Meaning::Two(at("2026-10-25T00:30:00Z"), at("2026-10-25T01:30:00Z"));
        assert_eq!(berlin.when(at("2026-10-25T02:30:00Z").civil()), twice);
        assert_eq!(berlin.when(at("2026-03-29T02:30:00Z").civil()), Meaning::Never);
        assert_eq!(Zone::UTC.when(at("2026-03-29T02:30:00Z").civil()), Meaning::One(at("2026-03-29T02:30:00Z")));
        assert!(berlin.is_summer(at("2026-10-25T00:30:00Z")) && !berlin.is_summer(at("2026-10-25T01:30:00Z")));
    }
}
