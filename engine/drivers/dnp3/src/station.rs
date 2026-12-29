//! What the master knows about one outstation: the latest report of every point, the internal indications and the
//! counters. Pure (time is passed in); the connection task applies every response and unsolicited response to it.
//!
//! A scan sees the latest report of a point, so events that arrive between two reads are coalesced. A device that
//! subscribes (D-495) installs a [`Listener`]: every measurement of every response, in the order it arrived, is then
//! also handed to the push sink as one update per tag of its point, with the point's own time.

use std::collections::BTreeMap;

use opentag_core::time::Timestamp;

use opentag_core::config::DType;
use opentag_core::decode::{float, instant, integer, whole};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_dnp3::response::{flags, Iin, Measurement, PointKind, PointValue, Response};

use crate::address::{Attribute, PointAddress};
use crate::params::DeviceTime;
use crate::subscribe::Listener;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub value: PointValue,
    pub flags: Option<u8>,
    /// What the value is stamped with: the outstation's event time or the arrival of the report.
    pub source_ts: Timestamp,
    /// The time of the last report that carried one, whatever `device_time` says.
    pub event_time: Option<Timestamp>,
    /// `source_ts` came from the outstation.
    pub device_stamped: bool,
    pub group: u8,
    pub variation: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    pub events: u64,
    pub unsolicited_responses: u64,
    pub event_buffer_overflows: u64,
    pub restarts: u64,
    pub integrity_polls: u64,
    /// Event times replaced by the arrival time (`device_time`).
    pub device_time_rejected: u64,
}

/// A point as one measurement left it, and whether the measurement was an event.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Change {
    pub kind: PointKind,
    pub index: u16,
    pub point: Point,
    pub event: bool,
}

/// Something in a response the operator should hear about, once per occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// IIN2.3 came on: the outstation dropped events.
    EventBufferOverflow,
    /// IIN1.7 came on.
    DeviceRestart,
    /// IIN1.4 came on: the outstation's clock is not set.
    NeedTime,
    /// An unsolicited response without objects: the outstation has (re)started. Its unsolicited reporting is off
    /// again until enabled, and events may have been lost; IIN1.7 alone cannot say it (the bit stays on, because
    /// opentag never clears it).
    UnsolicitedStartup,
}

#[derive(Debug, Default)]
pub struct Station {
    points: BTreeMap<(PointKind, u16), Point>,
    pub iin: Option<Iin>,
    /// The outstation calls for an integrity poll (restart or overflow seen).
    pub need_integrity: bool,
    /// At least one integrity poll was answered on this connection.
    pub complete: bool,
    /// The outstation restarted since unsolicited reporting was last asked for: ask again (when the device wants it).
    pub need_unsolicited: bool,
    pub counters: Counters,
    /// Where every measurement goes too, when the device subscribes.
    pub listener: Option<Listener>,
}

fn utc(ms: u64) -> Option<Timestamp> {
    Timestamp::from_unix_millis(i64::try_from(ms).ok()?)
}

impl Station {
    /// A new connection: the points and indications of the last one are forgotten, the counters stay.
    pub fn reset(&mut self) {
        self.points.clear();
        self.iin = None;
        self.need_integrity = false;
        self.need_unsolicited = false;
        self.complete = false;
        self.listener = None;
    }

    pub fn point(&self, kind: PointKind, index: u16) -> Option<&Point> {
        self.points.get(&(kind, index))
    }

    /// Every point, by type and index.
    pub fn points(&self) -> impl Iterator<Item = (PointKind, u16, &Point)> {
        self.points.iter().map(|((k, i), p)| (*k, *i, p))
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    pub fn integrity_done(&mut self) {
        self.complete = true;
        self.counters.integrity_polls += 1;
    }

    /// Take in one response or unsolicited response that arrived at `now`. With a listener installed the
    /// measurements are delivered to it in order, under the same lock as the update, so a reader of the station and
    /// the push sink never disagree about which is newer.
    pub fn apply(&mut self, response: &Response, now: Timestamp, policy: DeviceTime) -> Vec<Notice> {
        let mut notices = self.indications(response.iin);
        if response.uns {
            self.counters.unsolicited_responses += 1;
            if response.measurements.is_empty() {
                notices.push(Notice::UnsolicitedStartup);
                self.need_unsolicited = true;
                self.need_integrity |= self.complete;
            }
        }
        let changes: Vec<Change> =
            response.measurements.iter().filter_map(|m| self.measurement(m, response.iin, now, policy)).collect();
        if let Some(listener) = &self.listener {
            listener.deliver(&changes);
            if self.need_integrity || self.need_unsolicited {
                listener.wake();
            }
        }
        notices
    }

    /// IIN bits that came on since the last response of this connection.
    fn indications(&mut self, iin: Iin) -> Vec<Notice> {
        let before = self.iin.replace(iin).unwrap_or_default();
        let mut out = Vec::new();
        if iin.event_buffer_overflow() && !before.event_buffer_overflow() {
            self.counters.event_buffer_overflows += 1;
            self.need_integrity = true;
            out.push(Notice::EventBufferOverflow);
        }
        if iin.device_restart() && !before.device_restart() {
            self.counters.restarts += 1;
            // the first response of a connection is the integrity poll itself
            if self.complete {
                self.need_integrity = true;
                self.need_unsolicited = true;
            }
            out.push(Notice::DeviceRestart);
        }
        if iin.need_time() && !before.need_time() {
            out.push(Notice::NeedTime);
        }
        out
    }

    fn measurement(&mut self, m: &Measurement, iin: Iin, now: Timestamp, policy: DeviceTime) -> Option<Change> {
        let index = u16::try_from(m.index).ok()?;
        if m.event {
            self.counters.events += 1;
        }
        let event_time = m.time.and_then(|t| utc(t.ms));
        let trusted = match (m.time, policy) {
            (None, _) | (_, DeviceTime::Never) => false,
            (_, DeviceTime::Always) => true,
            (Some(t), DeviceTime::Auto) => t.synchronized && !iin.need_time(),
        };
        if m.time.is_some() && !trusted && policy == DeviceTime::Auto {
            self.counters.device_time_rejected += 1;
        }
        let old = self.points.get(&(m.kind, index));
        // static data repeating what an event said keeps the event's time: nothing changed
        let unchanged = m.time.is_none()
            && !m.event
            && old.is_some_and(|o| o.value == m.value && o.flags == m.flags && o.device_stamped);
        let (source_ts, device_stamped) = match (unchanged, old, event_time.filter(|_| trusted)) {
            (true, Some(o), _) => (o.source_ts, true),
            (_, _, Some(t)) => (t, true),
            _ => (now, false),
        };
        let point = Point {
            value: m.value,
            flags: m.flags,
            source_ts,
            event_time: event_time.or_else(|| old.and_then(|o| o.event_time)),
            device_stamped,
            group: m.group,
            variation: m.variation,
        };
        self.points.insert((m.kind, index), point);
        Some(Change { kind: m.kind, index, point, event: m.event })
    }

    /// The value of a tag that reads `address` as `dtype`.
    pub fn read(&self, address: &PointAddress, dtype: DType) -> TagValue {
        match self.point(address.kind, address.index) {
            Some(point) => tag_value(point, address, dtype),
            // every point an outstation serves is in its integrity poll
            None => TagValue::bad(if self.complete { Quality::BadConfig } else { Quality::Stale }, None),
        }
    }
}

/// The value of a tag that reads `address` as `dtype` when its point is as `point` says.
pub fn tag_value(point: &Point, address: &PointAddress, dtype: DType) -> TagValue {
    let ts = point.source_ts;
    let tag_value = |value: Option<Value>| match value {
        Some(v) => TagValue::good(v, ts),
        None => TagValue::bad(Quality::BadDecode, Some(ts)),
    };
    match address.attribute {
        Attribute::Value => match quality_of(address.kind, point.flags) {
            Quality::Good => tag_value(convert(point.value, dtype)),
            bad => TagValue::bad(bad, Some(ts)),
        },
        Attribute::Flags => tag_value(integer(octet(point).into(), dtype).ok()),
        Attribute::Flag(mask) => tag_value(Some(Value::Bool(point.flags.unwrap_or(flags::ONLINE) & mask != 0))),
        Attribute::Time => match point.event_time {
            None => TagValue::bad(Quality::Stale, None),
            Some(t) => tag_value(instant(t, dtype).ok()),
        },
    }
}

/// The flags octet as it is on the wire: with the state in the top bits of binary and double-bit points. A
/// variation without flags says the point is on line.
fn octet(point: &Point) -> u8 {
    let f = point.flags.unwrap_or(flags::ONLINE);
    match point.value {
        PointValue::Binary(on) => f | (u8::from(on) << 7),
        PointValue::DoubleBit(state) => f | (state << 6),
        _ => f,
    }
}

/// DNP3 flags to opentag quality (docs/spikes/dnp3.md §5.1). The order matters: COMM_LOST wins over RESTART, which
/// wins over a point that is off line. Forced points, chatter, rollover and discontinuity stay good: the value is
/// the current one, and the flag can be read as a tag of its own.
pub fn quality_of(kind: PointKind, point_flags: Option<u8>) -> Quality {
    let Some(f) = point_flags else { return Quality::Good };
    let analog = matches!(kind, PointKind::AnalogInput | PointKind::AnalogOutput);
    if f & flags::COMM_LOST != 0 {
        Quality::BadComm
    } else if f & flags::RESTART != 0 || f & flags::ONLINE == 0 {
        Quality::Stale
    } else if analog && f & (flags::CHATTER_OVERRANGE_ROLLOVER | flags::REFERENCE_DISCONTINUITY) != 0 {
        Quality::BadDecode
    } else {
        Quality::Good
    }
}

/// A point's value as the tag's data type; `None` when it does not fit (out of range, a fraction for an integer
/// tag, an intermediate or indeterminate double-bit state for a bool).
pub fn convert(value: PointValue, dtype: DType) -> Option<Value> {
    match (value, dtype) {
        (PointValue::Binary(b), DType::Bool) => Some(Value::Bool(b)),
        (PointValue::Binary(b), _) => integer(b.into(), dtype).ok(),
        (PointValue::DoubleBit(1), DType::Bool) => Some(Value::Bool(false)),
        (PointValue::DoubleBit(2), DType::Bool) => Some(Value::Bool(true)),
        (PointValue::DoubleBit(state), _) => integer(state.into(), dtype).ok(),
        (PointValue::Count(n), DType::Float32 | DType::Float64) => Some(Value::Float(f64::from(n))),
        (PointValue::Count(n), _) => integer(n.into(), dtype).ok(),
        (PointValue::Int(n), DType::Float32 | DType::Float64) => Some(Value::Float(f64::from(n))),
        (PointValue::Int(n), _) => integer(n.into(), dtype).ok(),
        (PointValue::Float(x), DType::Float32 | DType::Float64) => float(x, dtype).ok(),
        (PointValue::Float(x), _) => integer(whole(x)?, dtype).ok(),
    }
}
