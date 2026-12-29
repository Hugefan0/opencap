//! What the client knows about one station (or several, one per common address): the latest value, quality and time
//! of every information object, which interrogations were answered, and counters. Pure over the clock (time is
//! passed in); the connection task applies every ASDU that arrives.
//!
//! The scan sees the latest report of an object, so changes between two reads are coalesced: this driver does not use
//! the push path of the driver contract (`Driver::subscribe`, D-460).

use opentag_core::time::{Civil, Meaning, Span, Timestamp, Zone};
use std::collections::{BTreeMap, BTreeSet};

use opentag_core::config::DType;
use opentag_core::decode::{float, instant, integer, whole};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_iec104::asdu::{self, Asdu, Body, Element, Family, Time};
use opentag_iec104::time::{Cp24, Cp56};

use crate::address::{Attribute, PointAddress};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointValue {
    Bool(bool),
    /// A double point's state: 0 intermediate, 1 off, 2 on, 3 indeterminate.
    Double(u8),
    Int(i64),
    Float(f64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub type_id: u8,
    pub family: Family,
    pub value: PointValue,
    pub quality: asdu::Quality,
    /// The quality octet as on the wire (the state bits of a point masked out).
    pub flags: u8,
    /// The time the value is stamped with: the station's time tag when it has a valid one and it is used, else arrival.
    pub source_ts: Timestamp,
    /// The station's time tag, whatever the settings say.
    pub device_time: Option<Timestamp>,
    pub arrived: Timestamp,
    pub cause: u8,
    /// The last value was a counter that reported its own IV bit.
    pub counter_invalid: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct TimeSettings {
    pub zone: Zone,
    pub use_device_time: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    pub asdus: u64,
    pub spontaneous: u64,
    pub periodic: u64,
    pub interrogated: u64,
    pub unknown_types: u64,
    pub undecodable: u64,
    pub initialisations: u64,
    pub interrogations: u64,
    pub counter_interrogations: u64,
    pub device_time_rejected: u64,
}

/// Something the operator should hear about, once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// M_EI_NA_1: the station restarted; a general interrogation follows.
    EndOfInitialisation { cause: u8 },
    /// An ASDU of a type this driver does not read.
    UnknownType(u8),
    /// An ASDU that could not be decoded.
    Undecodable(String),
    /// The station answered with an error cause (44..=47) for this type and common address.
    Negative { type_id: u8, common_address: u16, cause: u8 },
}

#[derive(Debug, Default)]
pub struct Station {
    points: BTreeMap<(u16, u32), Point>,
    /// Common addresses whose general interrogation finished (ACT_TERM, or ACT_CON and data).
    interrogated: BTreeSet<u16>,
    /// Common addresses whose interrogation the station refused, with the cause.
    refused: BTreeMap<u16, u8>,
    /// An end of initialisation arrived: interrogate again.
    pub need_interrogation: bool,
    pub counters: Counters,
}

/// A CP56Time2a as UTC. `None` for a time with its IV bit or one that is no time in the zone.
pub fn cp56_utc(t: &Cp56, zone: Zone) -> Option<Timestamp> {
    if t.invalid || !t.is_plausible() {
        return None;
    }
    let local = Civil::new(
        (2000 + i32::from(t.year), t.month, t.day),
        (t.hour, t.minute, (t.millis / 1000) as u8),
        u32::from(t.millis % 1000) * 1_000_000,
    )?;
    match zone.when(local) {
        Meaning::One(at) => Some(at),
        // the hour that occurs twice: SU says whether it is the summer (earlier) one
        Meaning::Two(first, second) => Some(if t.summer { first } else { second }),
        Meaning::Never => None,
    }
}

/// A CP24Time2a carries only the minute and the millisecond: the hour is the one that puts the time within half an
/// hour of `now`.
pub fn cp24_utc(t: &Cp24, now: Timestamp, zone: Zone) -> Option<Timestamp> {
    if t.invalid || t.minute >= 60 || t.millis >= 60_000 {
        return None;
    }
    let local = Civil {
        minute: t.minute,
        second: (t.millis / 1000) as u8,
        nanos: u32::from(t.millis % 1000) * 1_000_000,
        ..zone.at(now).civil
    };
    let mut at = match zone.when(local) {
        Meaning::One(at) | Meaning::Two(at, _) => at,
        Meaning::Never => return None,
    };
    let hour = Span::from_hours(1);
    let half = Span::from_mins(30);
    while at > now + half {
        at -= hour;
    }
    while at < now - half {
        at += hour;
    }
    Some(at)
}

fn utc_of(time: &Option<Time>, now: Timestamp, zone: Zone) -> Option<Timestamp> {
    match time.as_ref()? {
        Time::Cp56(t) => cp56_utc(t, zone),
        Time::Cp24(t) => cp24_utc(t, now, zone),
    }
}

fn value_of(element: &Element) -> (PointValue, asdu::Quality, u8, bool) {
    match *element {
        Element::Single { on, quality } => (PointValue::Bool(on), quality, quality.octet() & 0xF0, false),
        Element::Double { state, quality } => (PointValue::Double(state), quality, quality.octet() & 0xF0, false),
        Element::Step { value, quality, .. } => (PointValue::Int(i64::from(value)), quality, quality.octet(), false),
        Element::Bits { value, quality } => (PointValue::Int(i64::from(value)), quality, quality.octet(), false),
        Element::Normalized { value, quality } => {
            let q = quality.unwrap_or_default();
            (PointValue::Float(f64::from(value) / 32768.0), q, q.octet(), false)
        }
        Element::Scaled { value, quality } => (PointValue::Int(i64::from(value)), quality, quality.octet(), false),
        Element::Float { value, quality } => (PointValue::Float(f64::from(value)), quality, quality.octet(), false),
        Element::Counter { value, sequence, carry, adjusted, invalid } => {
            let q = asdu::Quality { invalid, ..Default::default() };
            let flags = sequence
                | if carry { 0x20 } else { 0 }
                | if adjusted { 0x40 } else { 0 }
                | if invalid { 0x80 } else { 0 };
            (PointValue::Int(i64::from(value)), q, flags, invalid)
        }
    }
}

impl Station {
    /// A new connection: the points and interrogations of the last one are forgotten, the counters stay.
    pub fn reset(&mut self) {
        self.points.clear();
        self.interrogated.clear();
        self.refused.clear();
        self.need_interrogation = false;
    }

    pub fn point(&self, common_address: u16, ioa: u32) -> Option<&Point> {
        self.points.get(&(common_address, ioa))
    }

    /// Every point, by common address and address.
    pub fn points(&self) -> impl Iterator<Item = (u16, u32, &Point)> {
        self.points.iter().map(|((c, i), p)| (*c, *i, p))
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    pub fn mark_interrogated(&mut self, common_address: u16) {
        self.interrogated.insert(common_address);
        self.refused.remove(&common_address);
        self.counters.interrogations += 1;
    }

    pub fn mark_refused(&mut self, common_address: u16, cause: u8) {
        self.refused.insert(common_address, cause);
    }

    pub fn refused(&self, common_address: u16) -> Option<u8> {
        self.refused.get(&common_address).copied()
    }

    /// Take in one ASDU that arrived at `now`.
    pub fn apply(&mut self, asdu: &Asdu, now: Timestamp, time: TimeSettings) -> Vec<Notice> {
        self.counters.asdus += 1;
        let h = &asdu.header;
        match &asdu.body {
            Body::Objects(objects) => {
                match h.cause {
                    asdu::cot::SPONTANEOUS => self.counters.spontaneous += 1,
                    asdu::cot::PERIODIC => self.counters.periodic += 1,
                    asdu::cot::INTERROGATED_BY_STATION..=asdu::cot::INTERROGATED_BY_GROUP_16
                    | asdu::cot::REQUESTED_BY_COUNTER_INTERROGATION => self.counters.interrogated += 1,
                    _ => {}
                }
                let info = asdu::type_info(h.type_id);
                for o in objects {
                    let (value, quality, flags, counter_invalid) = value_of(&o.element);
                    let device_time = utc_of(&o.time, now, time.zone);
                    if o.time.is_some() && device_time.is_none() {
                        self.counters.device_time_rejected += 1;
                    }
                    let source_ts = device_time.filter(|_| time.use_device_time).unwrap_or(now);
                    self.points.insert(
                        (h.common_address, o.ioa),
                        Point {
                            type_id: info.map_or(h.type_id, |i| i.id),
                            family: o.element.family(),
                            value,
                            quality,
                            flags,
                            source_ts,
                            device_time,
                            arrived: now,
                            cause: h.cause,
                            counter_invalid,
                        },
                    );
                }
                Vec::new()
            }
            Body::EndOfInitialisation { cause, .. } => {
                self.counters.initialisations += 1;
                self.need_interrogation = true;
                // what was known before the restart is no longer known to be current
                self.interrogated.remove(&h.common_address);
                vec![Notice::EndOfInitialisation { cause: *cause }]
            }
            Body::Interrogation { .. } | Body::CounterInterrogation { .. } => {
                if (asdu::cot::UNKNOWN_TYPE..=asdu::cot::UNKNOWN_OBJECT_ADDRESS).contains(&h.cause) {
                    vec![Notice::Negative { type_id: h.type_id, common_address: h.common_address, cause: h.cause }]
                } else {
                    Vec::new()
                }
            }
            Body::Unsupported => {
                if (asdu::cot::UNKNOWN_TYPE..=asdu::cot::UNKNOWN_OBJECT_ADDRESS).contains(&h.cause) {
                    return vec![Notice::Negative {
                        type_id: h.type_id,
                        common_address: h.common_address,
                        cause: h.cause,
                    }];
                }
                self.counters.unknown_types += 1;
                vec![Notice::UnknownType(h.type_id)]
            }
        }
    }

    pub fn note_undecodable(&mut self, why: &str) -> Notice {
        self.counters.undecodable += 1;
        Notice::Undecodable(why.to_string())
    }

    /// The value of a tag that reads `address` as `dtype`.
    pub fn read(&self, address: &PointAddress, dtype: DType) -> TagValue {
        let ca = address.common_address;
        let Some(point) = self.point(ca, address.ioa) else {
            // the station sends every point it has in a general interrogation
            let quality = if self.refused.contains_key(&ca) || self.interrogated.contains(&ca) {
                Quality::BadConfig
            } else {
                Quality::Stale
            };
            return TagValue::bad(quality, None);
        };
        let ts = point.source_ts;
        if address.family.is_some_and(|f| f != point.family) {
            return TagValue::bad(Quality::BadDecode, Some(ts));
        }
        let tag_value = |value: Option<Value>| match value {
            Some(v) => TagValue::good(v, ts),
            None => TagValue::bad(Quality::BadDecode, Some(ts)),
        };
        match address.attribute {
            Attribute::Value => match quality_of(point) {
                Quality::Good => tag_value(convert(point.value, dtype)),
                bad => TagValue::bad(bad, Some(ts)),
            },
            Attribute::Flags => tag_value(integer(point.flags.into(), dtype).ok()),
            Attribute::Flag(flag) => tag_value(Some(Value::Bool(point.flags & flag.mask() != 0))),
            Attribute::Time => match point.device_time {
                None => TagValue::bad(Quality::Stale, None),
                Some(t) => tag_value(instant(t, dtype).ok()),
            },
        }
    }
}

/// IEC 104 quality bits to opentag quality (docs/spikes/iec104.md §5.1). IV wins over NT, which wins over OV. SB
/// (substituted) and BL (blocked) leave the value good: an operator or a function set it, it is the current value, and
/// the bits can be read as tags of their own. A measurand that is not a number is not usable either.
pub fn quality_of(point: &Point) -> Quality {
    let q = point.quality;
    if q.invalid || point.counter_invalid {
        Quality::BadDecode
    } else if q.not_topical {
        Quality::Stale
    } else if q.overflow || matches!(point.value, PointValue::Float(x) if !x.is_finite()) {
        Quality::BadDecode
    } else {
        Quality::Good
    }
}

/// A point's value as the tag's data type; `None` when it does not fit (out of range, a fraction for an integer
/// tag, an intermediate or indeterminate double point for a bool, a number for a bool).
pub fn convert(value: PointValue, dtype: DType) -> Option<Value> {
    match (value, dtype) {
        (PointValue::Bool(b), DType::Bool) => Some(Value::Bool(b)),
        (PointValue::Bool(b), _) => integer(b.into(), dtype).ok(),
        (PointValue::Double(1), DType::Bool) => Some(Value::Bool(false)),
        (PointValue::Double(2), DType::Bool) => Some(Value::Bool(true)),
        (PointValue::Double(state), _) => integer(state.into(), dtype).ok(),
        (PointValue::Int(n), DType::Float32 | DType::Float64) => Some(Value::Float(n as f64)),
        (PointValue::Int(n), _) => integer(n.into(), dtype).ok(),
        (PointValue::Float(x), DType::Float32 | DType::Float64) => float(x, dtype).ok(),
        (PointValue::Float(x), _) => integer(whole(x)?, dtype).ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn berlin() -> Zone {
        "Europe/Berlin".parse().unwrap()
    }

    #[test]
    fn eight_bit_integers_fit_or_are_no_value() {
        assert_eq!(convert(PointValue::Int(-128), DType::Int8), Some(Value::Int(-128)));
        assert_eq!(convert(PointValue::Int(255), DType::Uint8), Some(Value::Int(255)));
        assert_eq!(convert(PointValue::Int(128), DType::Int8), None);
        assert_eq!(convert(PointValue::Int(-1), DType::Uint8), None);
        assert_eq!(convert(PointValue::Int(12), DType::Bcd16), None, "the planner refuses it; never a wrong number");
    }

    #[allow(clippy::too_many_arguments)]
    fn cp56(day: u8, month: u8, year: u8, hour: u8, minute: u8, millis: u16, summer: bool, invalid: bool) -> Cp56 {
        Cp56 { millis, minute, invalid, hour, summer, day, weekday: 0, month, year }
    }

    #[test]
    fn cp56_in_utc_and_in_a_zone() {
        let t = cp56(15, 6, 26, 12, 30, 1500, false, false);
        assert_eq!(
            cp56_utc(&t, Zone::UTC),
            Some(Timestamp::utc(2026, 6, 15, 12, 30, 1).unwrap() + Span::from_millis(500))
        );
        // Berlin is UTC+2 in June
        assert_eq!(cp56_utc(&t, berlin()).unwrap().civil().time_text(), "10:30:01");
        assert_eq!(cp56_utc(&cp56(15, 6, 26, 12, 30, 0, false, true), Zone::UTC), None);
        assert_eq!(cp56_utc(&cp56(31, 2, 26, 0, 0, 0, false, false), Zone::UTC), None);
        assert_eq!(cp56_utc(&cp56(1, 1, 99, 0, 0, 0, false, false), Zone::UTC).unwrap().civil().year, 2099);
    }

    #[test]
    fn the_autumn_hour_that_occurs_twice_is_told_apart_by_su() {
        // 2026-10-25 02:30 happens twice in Berlin: 00:30 UTC (summer) and 01:30 UTC
        let summer = cp56(25, 10, 26, 2, 30, 0, true, false);
        let winter = cp56(25, 10, 26, 2, 30, 0, false, false);
        assert_eq!(cp56_utc(&summer, berlin()).unwrap().civil().time_text(), "00:30:00");
        assert_eq!(cp56_utc(&winter, berlin()).unwrap().civil().time_text(), "01:30:00");
        // 02:30 on the day clocks go forward does not exist
        let gap = cp56(29, 3, 26, 2, 30, 0, false, false);
        assert_eq!(cp56_utc(&gap, berlin()), None);
    }

    #[test]
    fn cp24_takes_the_hour_nearest_now() {
        let now = Timestamp::utc(2026, 6, 15, 12, 2, 0).unwrap();
        // 59 minutes: an hour ago, not in 57 minutes
        let t = Cp24 { millis: 0, minute: 59, invalid: false };
        assert_eq!(cp24_utc(&t, now, Zone::UTC), Some(Timestamp::utc(2026, 6, 15, 11, 59, 0).unwrap()));
        let t = Cp24 { millis: 500, minute: 3, invalid: false };
        assert_eq!(
            cp24_utc(&t, now, Zone::UTC).unwrap(),
            Timestamp::utc(2026, 6, 15, 12, 3, 0).unwrap() + Span::from_millis(500)
        );
        assert_eq!(cp24_utc(&Cp24 { millis: 0, minute: 3, invalid: true }, now, Zone::UTC), None);
    }

    #[test]
    fn quality_mapping_priority() {
        let mut p = Point {
            type_id: 13,
            family: Family::Float,
            value: PointValue::Float(1.0),
            quality: asdu::Quality::default(),
            flags: 0,
            source_ts: Timestamp::now(),
            device_time: None,
            arrived: Timestamp::now(),
            cause: 3,
            counter_invalid: false,
        };
        assert_eq!(quality_of(&p), Quality::Good);
        p.quality = asdu::Quality { substituted: true, blocked: true, ..Default::default() };
        assert_eq!(quality_of(&p), Quality::Good);
        p.quality = asdu::Quality { overflow: true, ..Default::default() };
        assert_eq!(quality_of(&p), Quality::BadDecode);
        p.quality = asdu::Quality { overflow: true, not_topical: true, ..Default::default() };
        assert_eq!(quality_of(&p), Quality::Stale);
        p.quality = asdu::Quality { overflow: true, not_topical: true, invalid: true, ..Default::default() };
        assert_eq!(quality_of(&p), Quality::BadDecode);
        p.quality = Default::default();
        p.value = PointValue::Float(f64::NAN);
        assert_eq!(quality_of(&p), Quality::BadDecode);
    }

    #[test]
    fn conversions() {
        assert_eq!(convert(PointValue::Double(2), DType::Bool), Some(Value::Bool(true)));
        assert_eq!(convert(PointValue::Double(3), DType::Bool), None);
        assert_eq!(convert(PointValue::Double(3), DType::Uint16), Some(Value::Int(3)));
        assert_eq!(convert(PointValue::Int(40000), DType::Int16), None);
        assert_eq!(convert(PointValue::Int(-1), DType::Uint32), None);
        assert_eq!(convert(PointValue::Float(2.0), DType::Int16), Some(Value::Int(2)));
        assert_eq!(convert(PointValue::Float(2.5), DType::Int16), None);
        assert_eq!(convert(PointValue::Int(1), DType::Bool), None);
        assert_eq!(convert(PointValue::Float(0.5), DType::Float32), Some(Value::Float(0.5)));
        assert_eq!(convert(PointValue::Int(4_000_000_000), DType::Uint32), Some(Value::Int(4_000_000_000)));
    }
}
