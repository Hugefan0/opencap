//! Application responses and unsolicited responses.
//!
//! A fragment is `CONTROL FUNCTION IIN1 IIN2` and then object headers `GROUP VARIATION QUALIFIER [range]`, each
//! followed by its objects. Objects carry no length, so one the codec does not know makes the rest of the fragment
//! unreadable: the whole fragment is refused ([`ParseError::UnknownObject`]). Objects whose size is known but which
//! opencap does not serve (command events, time delays, IIN bits, octet strings, time objects) are skipped.

use std::fmt;

pub const RESPONSE: u8 = 0x81;
pub const UNSOLICITED_RESPONSE: u8 = 0x82;

/// Quality flag bits, common to all point types in bits 0..4.
pub mod flags {
    pub const ONLINE: u8 = 0x01;
    pub const RESTART: u8 = 0x02;
    pub const COMM_LOST: u8 = 0x04;
    pub const REMOTE_FORCED: u8 = 0x08;
    pub const LOCAL_FORCED: u8 = 0x10;
    /// Bit 5: binary CHATTER_FILTER, analog OVER_RANGE, counter ROLLOVER.
    pub const CHATTER_OVERRANGE_ROLLOVER: u8 = 0x20;
    /// Bit 6: analog REFERENCE_ERR, counter DISCONTINUITY.
    pub const REFERENCE_DISCONTINUITY: u8 = 0x40;
}

/// Internal indications: IIN1 in the low byte, IIN2 in the high byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Iin(pub u16);

impl Iin {
    const NAMES: [(u16, &'static str); 14] = [
        (0x0001, "BROADCAST"),
        (0x0002, "CLASS_1_EVENTS"),
        (0x0004, "CLASS_2_EVENTS"),
        (0x0008, "CLASS_3_EVENTS"),
        (0x0010, "NEED_TIME"),
        (0x0020, "LOCAL_CONTROL"),
        (0x0040, "DEVICE_TROUBLE"),
        (0x0080, "DEVICE_RESTART"),
        (0x0100, "NO_FUNC_CODE_SUPPORT"),
        (0x0200, "OBJECT_UNKNOWN"),
        (0x0400, "PARAMETER_ERROR"),
        (0x0800, "EVENT_BUFFER_OVERFLOW"),
        (0x1000, "ALREADY_EXECUTING"),
        (0x2000, "CONFIG_CORRUPT"),
    ];

    /// The bits as masks, for an outstation that builds a response (the master side only reads them).
    pub const BROADCAST: Iin = Iin(0x0001);
    pub const CLASS_1_EVENTS: Iin = Iin(0x0002);
    pub const CLASS_2_EVENTS: Iin = Iin(0x0004);
    pub const CLASS_3_EVENTS: Iin = Iin(0x0008);
    pub const NEED_TIME: Iin = Iin(0x0010);
    pub const LOCAL_CONTROL: Iin = Iin(0x0020);
    pub const DEVICE_TROUBLE: Iin = Iin(0x0040);
    pub const DEVICE_RESTART: Iin = Iin(0x0080);
    pub const NO_FUNC_CODE_SUPPORT: Iin = Iin(0x0100);
    pub const OBJECT_UNKNOWN: Iin = Iin(0x0200);
    pub const PARAMETER_ERROR: Iin = Iin(0x0400);
    pub const EVENT_BUFFER_OVERFLOW: Iin = Iin(0x0800);
    pub const ALREADY_EXECUTING: Iin = Iin(0x1000);
    pub const CONFIG_CORRUPT: Iin = Iin(0x2000);

    /// The union of two sets of bits.
    pub fn with(self, other: Iin) -> Iin {
        Iin(self.0 | other.0)
    }

    /// Whether every bit of `other` is set.
    pub fn has(self, other: Iin) -> bool {
        self.0 & other.0 == other.0
    }

    /// The class event bit of class 1, 2 or 3 (nothing for any other number).
    pub fn class(class: u8) -> Iin {
        if (1..=3).contains(&class) {
            Iin(1 << class)
        } else {
            Iin(0)
        }
    }

    /// IIN1 and IIN2 as they go on the wire.
    pub fn octets(self) -> [u8; 2] {
        self.0.to_le_bytes()
    }

    fn bit(self, mask: u16) -> bool {
        self.0 & mask != 0
    }

    /// Events of class 1, 2 or 3 are waiting.
    pub fn class_events(self, class: u8) -> bool {
        (1..=3).contains(&class) && self.bit(1 << class)
    }

    pub fn need_time(self) -> bool {
        self.bit(0x0010)
    }

    pub fn local_control(self) -> bool {
        self.bit(0x0020)
    }

    pub fn device_trouble(self) -> bool {
        self.bit(0x0040)
    }

    pub fn device_restart(self) -> bool {
        self.bit(0x0080)
    }

    pub fn no_func_code(self) -> bool {
        self.bit(0x0100)
    }

    pub fn object_unknown(self) -> bool {
        self.bit(0x0200)
    }

    pub fn parameter_error(self) -> bool {
        self.bit(0x0400)
    }

    pub fn event_buffer_overflow(self) -> bool {
        self.bit(0x0800)
    }
}

impl fmt::Display for Iin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = Self::NAMES.iter().filter(|(m, _)| self.bit(*m)).map(|(_, n)| *n).collect();
        if names.is_empty() {
            f.write_str("none")
        } else {
            f.write_str(&names.join("|"))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PointKind {
    BinaryInput,
    DoubleBitInput,
    BinaryOutput,
    Counter,
    FrozenCounter,
    AnalogInput,
    AnalogOutput,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointValue {
    Binary(bool),
    /// 0 intermediate, 1 off, 2 on, 3 indeterminate.
    DoubleBit(u8),
    Count(u32),
    Int(i32),
    Float(f64),
}

/// The time an event carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventTime {
    /// Milliseconds since 1970-01-01 00:00 UTC.
    pub ms: u64,
    /// `false` for a time relative to a common time of occurrence the outstation marks unsynchronised (g51v2).
    pub synchronized: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Measurement {
    pub kind: PointKind,
    pub index: u32,
    pub value: PointValue,
    /// `None` for variations without a flags octet (the point is then taken to be on line).
    pub flags: Option<u8>,
    /// From an event object (groups 2, 4, 11, 22, 23, 32, 42).
    pub event: bool,
    pub time: Option<EventTime>,
    pub group: u8,
    pub variation: u8,
}

impl Measurement {
    /// A static measurement without a time.
    pub fn fixed(kind: PointKind, index: u32, value: PointValue, flags: Option<u8>, group: u8, variation: u8) -> Self {
        Self { kind, index, value, flags, event: false, time: None, group, variation }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub fir: bool,
    pub fin: bool,
    /// The outstation wants a CONFIRM.
    pub con: bool,
    pub uns: bool,
    pub seq: u8,
    pub function: u8,
    pub iin: Iin,
    /// In the order of the fragment (events in the order they happened).
    pub measurements: Vec<Measurement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    Truncated,
    NotAResponse(u8),
    UnknownObject {
        group: u8,
        variation: u8,
    },
    BadQualifier {
        group: u8,
        variation: u8,
        qualifier: u8,
    },
    /// A stop index below the start index.
    BadRange {
        group: u8,
        variation: u8,
    },
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            ParseError::Truncated => write!(f, "the application fragment ends inside an object"),
            ParseError::NotAResponse(fc) => write!(f, "application function code 0x{fc:02X} is not a response"),
            ParseError::UnknownObject { group, variation } => {
                write!(f, "unknown object g{group}v{variation}: the fragment cannot be decoded")
            }
            ParseError::BadQualifier { group, variation, qualifier } => {
                write!(f, "object g{group}v{variation} with qualifier 0x{qualifier:02X} cannot be decoded")
            }
            ParseError::BadRange { group, variation } => {
                write!(f, "object g{group}v{variation} has a stop index below its start index")
            }
        }
    }
}

impl std::error::Error for ParseError {}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Number {
    /// The state is bit 7 of the flags octet.
    State,
    /// The state is bits 6 and 7 of the flags octet.
    DoubleState,
    I16,
    I32,
    U16,
    U32,
    F32,
    F64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Clock {
    None,
    Absolute,
    Relative,
}

#[derive(Debug, Clone, Copy)]
struct Layout {
    kind: PointKind,
    flags: bool,
    number: Number,
    clock: Clock,
    event: bool,
}

impl Layout {
    fn size(&self) -> usize {
        let value = match self.number {
            Number::State | Number::DoubleState => 0,
            Number::I16 | Number::U16 => 2,
            Number::I32 | Number::U32 | Number::F32 => 4,
            Number::F64 => 8,
        };
        let time = match self.clock {
            Clock::None => 0,
            Clock::Absolute => 6,
            Clock::Relative => 2,
        };
        usize::from(self.flags) + value + time
    }
}

enum Object {
    /// One measurement per object.
    Point(Layout),
    /// Packed bits (`width` per point) of a range, no flags.
    Packed { kind: PointKind, width: usize },
    /// Bit fields opencap does not serve (g80v1).
    SkipBits,
    /// A common time of occurrence (g51).
    CommonTime { synchronized: bool },
    /// Known size, not served.
    Skip(usize),
}

fn point(kind: PointKind, flags: bool, number: Number, clock: Clock, event: bool) -> Object {
    Object::Point(Layout { kind, flags, number, clock, event })
}

fn object(group: u8, variation: u8) -> Option<Object> {
    use Clock::{Absolute, None as NoTime, Relative};
    use Number::*;
    use PointKind::*;
    let o = match (group, variation) {
        (1, 1) => Object::Packed { kind: BinaryInput, width: 1 },
        (1, 2) => point(BinaryInput, true, State, NoTime, false),
        (2, v @ 1..=3) => point(BinaryInput, true, State, [NoTime, Absolute, Relative][usize::from(v - 1)], true),
        (3, 1) => Object::Packed { kind: DoubleBitInput, width: 2 },
        (3, 2) => point(DoubleBitInput, true, DoubleState, NoTime, false),
        (4, v @ 1..=3) => {
            point(DoubleBitInput, true, DoubleState, [NoTime, Absolute, Relative][usize::from(v - 1)], true)
        }
        (10, 1) => Object::Packed { kind: BinaryOutput, width: 1 },
        (10, 2) => point(BinaryOutput, true, State, NoTime, false),
        (11, v @ 1..=2) => point(BinaryOutput, true, State, if v == 2 { Absolute } else { NoTime }, true),
        (20, 1) => point(Counter, true, U32, NoTime, false),
        (20, 2) => point(Counter, true, U16, NoTime, false),
        (20, 5) => point(Counter, false, U32, NoTime, false),
        (20, 6) => point(Counter, false, U16, NoTime, false),
        (21, 1) => point(FrozenCounter, true, U32, NoTime, false),
        (21, 2) => point(FrozenCounter, true, U16, NoTime, false),
        (21, 5) => point(FrozenCounter, true, U32, Absolute, false),
        (21, 6) => point(FrozenCounter, true, U16, Absolute, false),
        (21, 9) => point(FrozenCounter, false, U32, NoTime, false),
        (21, 10) => point(FrozenCounter, false, U16, NoTime, false),
        (g @ (22 | 23), v @ (1 | 2 | 5 | 6)) => point(
            if g == 22 { Counter } else { FrozenCounter },
            true,
            if v == 1 || v == 5 { U32 } else { U16 },
            if v >= 5 { Absolute } else { NoTime },
            true,
        ),
        (30, 1) => point(AnalogInput, true, I32, NoTime, false),
        (30, 2) => point(AnalogInput, true, I16, NoTime, false),
        (30, 3) => point(AnalogInput, false, I32, NoTime, false),
        (30, 4) => point(AnalogInput, false, I16, NoTime, false),
        (30, 5) => point(AnalogInput, true, F32, NoTime, false),
        (30, 6) => point(AnalogInput, true, F64, NoTime, false),
        (g @ (32 | 42), v @ 1..=8) => point(
            if g == 32 { AnalogInput } else { AnalogOutput },
            true,
            match v {
                1 | 3 => I32,
                2 | 4 => I16,
                5 | 7 => F32,
                _ => F64,
            },
            if matches!(v, 3 | 4 | 7 | 8) { Absolute } else { NoTime },
            true,
        ),
        (40, 1) => point(AnalogOutput, true, I32, NoTime, false),
        (40, 2) => point(AnalogOutput, true, I16, NoTime, false),
        (40, 3) => point(AnalogOutput, true, F32, NoTime, false),
        (40, 4) => point(AnalogOutput, true, F64, NoTime, false),
        // command events (a control someone else sent): status, value, time
        (13, 1) => Object::Skip(1),
        (13, 2) => Object::Skip(7),
        (43, v @ 1..=8) => Object::Skip([5, 3, 11, 9, 5, 9, 11, 15][usize::from(v - 1)]),
        (50, 1 | 3) => Object::Skip(6),
        (50, 4) => Object::Skip(11),
        (51, 1) => Object::CommonTime { synchronized: true },
        (51, 2) => Object::CommonTime { synchronized: false },
        (52, 1 | 2) => Object::Skip(2),
        (80, 1) => Object::SkipBits,
        // octet strings: the variation is the length
        (110 | 111, v @ 1..) => Object::Skip(usize::from(v)),
        _ => return None,
    };
    Some(o)
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn left(&self) -> usize {
        self.data.len() - self.at
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ParseError> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.data.len()).ok_or(ParseError::Truncated)?;
        let out = &self.data[self.at..end];
        self.at = end;
        Ok(out)
    }

    /// A little-endian number of `n` (at most 8) bytes.
    fn number(&mut self, n: usize) -> Result<u64, ParseError> {
        let mut b = [0u8; 8];
        b[..n].copy_from_slice(self.take(n)?);
        Ok(u64::from_le_bytes(b))
    }
}

/// Where the points of an object header are numbered from.
enum Numbering {
    /// Consecutive from the start index.
    Range { start: u32, count: u64 },
    /// `count` objects, each with an index prefix of `size` bytes (0: none).
    Count { count: u64, prefix: usize },
}

fn numbering(r: &mut Reader<'_>, group: u8, variation: u8, qualifier: u8) -> Result<Numbering, ParseError> {
    let bad = ParseError::BadQualifier { group, variation, qualifier };
    let prefix = match qualifier >> 4 {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        _ => return Err(bad),
    };
    match qualifier & 0x0F {
        code @ 0..=2 if prefix == 0 => {
            let size = 1 << code;
            let (start, stop) = (r.number(size)?, r.number(size)?);
            if stop < start {
                return Err(ParseError::BadRange { group, variation });
            }
            Ok(Numbering::Range { start: start as u32, count: stop - start + 1 })
        }
        code @ 7..=9 => Ok(Numbering::Count { count: r.number(1 << (code - 7))?, prefix }),
        _ => Err(bad),
    }
}

fn time_at(r: &mut Reader<'_>, clock: Clock, common: Option<EventTime>) -> Result<Option<EventTime>, ParseError> {
    Ok(match clock {
        Clock::None => None,
        Clock::Absolute => Some(EventTime { ms: r.number(6)?, synchronized: true }),
        Clock::Relative => {
            let offset = r.number(2)?;
            common.map(|c| EventTime { ms: c.ms + offset, synchronized: c.synchronized })
        }
    })
}

fn measurement(
    r: &mut Reader<'_>,
    layout: Layout,
    index: u32,
    common: Option<EventTime>,
    group: u8,
    variation: u8,
) -> Result<Measurement, ParseError> {
    let flag = if layout.flags { Some(r.number(1)? as u8) } else { None };
    let (value, flags) = match layout.number {
        Number::State => {
            let f = flag.unwrap_or_default();
            (PointValue::Binary(f & 0x80 != 0), Some(f & 0x7F))
        }
        Number::DoubleState => {
            let f = flag.unwrap_or_default();
            (PointValue::DoubleBit(f >> 6), Some(f & 0x3F))
        }
        Number::I16 => (PointValue::Int(i32::from(r.number(2)? as u16 as i16)), flag),
        Number::I32 => (PointValue::Int(r.number(4)? as u32 as i32), flag),
        Number::U16 | Number::U32 => {
            (PointValue::Count(r.number(if layout.number == Number::U16 { 2 } else { 4 })? as u32), flag)
        }
        Number::F32 => (PointValue::Float(f64::from(f32::from_bits(r.number(4)? as u32))), flag),
        Number::F64 => (PointValue::Float(f64::from_bits(r.number(8)?)), flag),
    };
    let time = time_at(r, layout.clock, common)?;
    Ok(Measurement { kind: layout.kind, index, value, flags, event: layout.event, time, group, variation })
}

/// Decode one application fragment of a response or unsolicited response.
pub fn parse_response(fragment: &[u8]) -> Result<Response, ParseError> {
    let mut r = Reader { data: fragment, at: 0 };
    let head = r.take(2)?;
    let (control, function) = (head[0], head[1]);
    if function != RESPONSE && function != UNSOLICITED_RESPONSE {
        return Err(ParseError::NotAResponse(function));
    }
    let iin = Iin(r.number(2)? as u16);
    let mut measurements = Vec::new();
    let mut common: Option<EventTime> = None;
    while r.left() > 0 {
        let h = r.take(3)?;
        let (group, variation, qualifier) = (h[0], h[1], h[2]);
        let kind = object(group, variation).ok_or(ParseError::UnknownObject { group, variation })?;
        let numbering = numbering(&mut r, group, variation, qualifier)?;
        let bad = ParseError::BadQualifier { group, variation, qualifier };
        match kind {
            Object::Packed { kind, width } => {
                let Numbering::Range { start, count } = numbering else { return Err(bad) };
                let bytes = r.take(packed_len(count, width)?)?;
                for i in 0..count as usize {
                    let bits = (bytes[i * width / 8] >> (i * width % 8)) & ((1 << width) - 1);
                    let value = if width == 1 { PointValue::Binary(bits != 0) } else { PointValue::DoubleBit(bits) };
                    let index = start.wrapping_add(i as u32);
                    measurements.push(Measurement::fixed(kind, index, value, None, group, variation));
                }
            }
            Object::SkipBits => {
                let Numbering::Range { count, .. } = numbering else { return Err(bad) };
                r.take(packed_len(count, 1)?)?;
            }
            Object::Point(layout) => match numbering {
                Numbering::Range { start, count } => {
                    fits(&r, count, layout.size())?;
                    for i in 0..count as u32 {
                        let index = start.wrapping_add(i);
                        measurements.push(measurement(&mut r, layout, index, common, group, variation)?);
                    }
                }
                Numbering::Count { count, prefix } => {
                    // a count without index prefixes does not say which points these are
                    if prefix == 0 {
                        return Err(bad);
                    }
                    fits(&r, count, prefix + layout.size())?;
                    for _ in 0..count {
                        let index = r.number(prefix)? as u32;
                        measurements.push(measurement(&mut r, layout, index, common, group, variation)?);
                    }
                }
            },
            Object::CommonTime { synchronized } => {
                let Numbering::Count { count, prefix: 0 } = numbering else { return Err(bad) };
                fits(&r, count, 6)?;
                for _ in 0..count {
                    common = Some(EventTime { ms: r.number(6)?, synchronized });
                }
            }
            Object::Skip(size) => match numbering {
                Numbering::Range { count, .. } => {
                    fits(&r, count, size)?;
                    r.take(count as usize * size)?;
                }
                Numbering::Count { count, prefix } => {
                    fits(&r, count, prefix + size)?;
                    r.take(count as usize * (prefix + size))?;
                }
            },
        }
    }
    Ok(Response {
        fir: control & 0x80 != 0,
        fin: control & 0x40 != 0,
        con: control & 0x20 != 0,
        uns: control & 0x10 != 0,
        seq: control & 0x0F,
        function,
        iin,
        measurements,
    })
}

/// `count` objects of `size` bytes must be left in the fragment (checked before anything is allocated or looped).
fn fits(r: &Reader<'_>, count: u64, size: usize) -> Result<(), ParseError> {
    match count.checked_mul(size.max(1) as u64) {
        Some(n) if n <= r.left() as u64 => Ok(()),
        _ => Err(ParseError::Truncated),
    }
}

fn packed_len(count: u64, width: usize) -> Result<usize, ParseError> {
    count
        .checked_mul(width as u64)
        .map(|bits| bits.div_ceil(8))
        .and_then(|n| usize::try_from(n).ok())
        .ok_or(ParseError::Truncated)
}
