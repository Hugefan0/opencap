//! A tag value as a DNP3 point reports it: the reading and the flags octet (opencap quality to DNP3 quality, the table of
//! `docs/spikes/dnp3.md` section 5.3, which ADR-0006 asks for).
//!
//! | opencap quality | flags octet | value |
//! |---|---|---|
//! | good | ONLINE | the value |
//! | bad_comm | COMM_LOST (ONLINE clear) | the last value |
//! | stale, with a value | COMM_LOST (ONLINE clear) | the last value |
//! | stale, never read | RESTART (ONLINE clear) | 0 |
//! | bad_config, no value in the store | ONLINE clear | 0 |
//! | bad_decode, an analog input | ONLINE and REFERENCE_ERR | the last value, else 0 |
//! | bad_decode, any other point | ONLINE clear | the last value, else 0 |
//!
//! A value that cannot be reported (a string for an analog input, NaN, a negative count) is reported as zero with ONLINE
//! clear, so that the master sees an off-line point and not a number.

use opencap_core::config::dnp3_server::Dnp3PointType;
use opencap_core::value::{Quality, TagValue, Value};
use opencap_dnp3::encode::{flags, saturates, Reading};

use crate::map::Point;

/// What a point reports at one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reported {
    pub reading: Reading,
    pub flags: u8,
    /// The time of the value (the tag's source time), milliseconds since 1970.
    pub time_ms: u64,
}

/// The reading of `tv` for `point`; `now_ms` stamps a value that has no time of its own.
pub fn report(point: &Point, tv: Option<&TagValue>, now_ms: u64) -> Reported {
    let (mut octet, value, time_ms) = match tv {
        None => (0, None, now_ms),
        Some(tv) => {
            let octet = match tv.quality {
                Quality::Good => flags::ONLINE,
                Quality::BadComm => flags::COMM_LOST,
                Quality::Stale if tv.value.is_some() => flags::COMM_LOST,
                Quality::Stale => flags::RESTART,
                Quality::BadConfig => 0,
                Quality::BadDecode if point.kind == Dnp3PointType::AnalogInput => {
                    flags::ONLINE | flags::REFERENCE_DISCONTINUITY
                }
                Quality::BadDecode => 0,
            };
            let time = tv.source_ts.map_or(now_ms, |t| u64::try_from(t.timestamp_millis()).unwrap_or(0));
            // a point that was never configured properly has no value to show
            let value = if tv.quality == Quality::BadConfig { None } else { tv.value.as_ref() };
            (octet, value, time)
        }
    };
    let reading = match point.kind {
        Dnp3PointType::BinaryInput => match value.and_then(binary) {
            Some(on) => Reading::State(on),
            None => {
                octet = lose_online(octet, value.is_some());
                Reading::State(false)
            }
        },
        Dnp3PointType::AnalogInput => match value.and_then(Value::as_f64_loose).filter(|v| v.is_finite()) {
            Some(v) => Reading::Analog(v * point.scale),
            None => {
                octet = lose_online(octet, value.is_some());
                Reading::Analog(0.0)
            }
        },
        Dnp3PointType::Counter | Dnp3PointType::FrozenCounter => {
            match value.and_then(Value::as_f64_loose).filter(|v| v.is_finite() && *v > -0.5) {
                Some(v) => Reading::Count(v.round() as u64),
                None => {
                    octet = lose_online(octet, value.is_some());
                    Reading::Count(0)
                }
            }
        }
    };
    Reported { reading, flags: octet, time_ms }
}

/// A value was there but is not one this point can report: it is not good, whatever the tag's quality says.
fn lose_online(octet: u8, had_value: bool) -> u8 {
    if had_value {
        octet & !flags::ONLINE
    } else {
        octet
    }
}

fn binary(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Int(i) => Some(*i != 0),
        Value::UInt(u) => Some(*u != 0),
        Value::Float(f) if !f.is_nan() => Some(*f != 0.0),
        _ => None,
    }
}

trait Loose {
    fn as_f64_loose(&self) -> Option<f64>;
}

impl Loose for Value {
    /// Numbers, and a bool as 0 or 1.
    fn as_f64_loose(&self) -> Option<f64> {
        match self {
            Value::Bool(b) => Some(f64::from(u8::from(*b))),
            other => other.as_f64(),
        }
    }
}

impl Reported {
    /// The flags with bit 5 when `variation` of `group` cannot hold the reading and it was saturated: OVER_RANGE of an
    /// analog value, ROLLOVER of a count (the nearest thing the standard has for a count that does not fit its width).
    pub fn flags_for(&self, group: u8, variation: u8) -> u8 {
        if saturates(group, variation, self.reading) {
            self.flags | flags::CHATTER_OVERRANGE_ROLLOVER
        } else {
            self.flags
        }
    }

    /// Whether a report differs from the last one enough to be an event: another state or flags, or an analog or counter
    /// value that moved by more than the deadband (compared in the units of the event variation: a whole number for an
    /// integer variation).
    pub fn is_event_after(&self, last: &Reported, point: &Point) -> bool {
        if self.flags != last.flags {
            return true;
        }
        match (self.reading, last.reading) {
            (Reading::State(a), Reading::State(b)) => a != b,
            (Reading::Analog(a), Reading::Analog(b)) => {
                let (a, b) = if integer_event(point) { (a.round(), b.round()) } else { (a, b) };
                (a - b).abs() > point.deadband
            }
            (Reading::Count(a), Reading::Count(b)) => a.abs_diff(b) as f64 > point.deadband,
            _ => true,
        }
    }
}

fn integer_event(point: &Point) -> bool {
    matches!(point.event_variation, 1 | 2 | 3 | 4)
}
