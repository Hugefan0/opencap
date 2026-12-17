//! Responses as an **outstation** builds them: the fragment header with its IIN, the static and event objects of binary,
//! counter, frozen counter and analog points, the echo of a refused control and the delay measurement.
//!
//! No policy lives here: the caller decides which points, which variation and which IIN. Nothing here reads a request
//! ([`crate::request`] does) or touches a socket. The object table is written out again, apart from the one the master
//! side decodes with, so that a mistake in one of them shows when the two are made to meet (`tests/outstation.rs`, and the
//! independent hex vectors there).

use crate::request::{Block, Range};
pub use crate::response::{flags, Iin, RESPONSE, UNSOLICITED_RESPONSE};

/// The first octet of an application response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Control {
    pub fir: bool,
    pub fin: bool,
    /// The outstation wants a CONFIRM.
    pub con: bool,
    pub uns: bool,
    pub seq: u8,
}

impl Control {
    pub fn octet(self) -> u8 {
        u8::from(self.fir) << 7
            | u8::from(self.fin) << 6
            | u8::from(self.con) << 5
            | u8::from(self.uns) << 4
            | (self.seq & 0x0F)
    }
}

/// Bytes before the objects of a response fragment: control, function code, IIN1, IIN2.
pub const HEADER: usize = 4;

/// One application fragment: `CONTROL FUNCTION IIN1 IIN2` and the objects.
pub fn fragment(control: Control, function: u8, iin: Iin, objects: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + objects.len());
    out.push(control.octet());
    out.push(function);
    out.extend_from_slice(&iin.octets());
    out.extend_from_slice(objects);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Num {
    /// The state is bit 7 of the flags octet.
    State,
    I32,
    I16,
    U32,
    U16,
    F32,
    F64,
}

#[derive(Debug, Clone, Copy)]
struct Spec {
    group: u8,
    variation: u8,
    flags: bool,
    num: Num,
    /// A six-octet absolute time after the value.
    time: bool,
}

const fn s(group: u8, variation: u8, flags: bool, num: Num, time: bool) -> Spec {
    Spec { group, variation, flags, num, time }
}

use Num::{State, F32, F64, I16, I32, U16, U32};

/// Every object this crate can encode. g1v1 (packed bits) is not here: see [`pack_bits`].
static SPECS: &[Spec] = &[
    s(1, 2, true, State, false),
    s(2, 1, true, State, false),
    s(2, 2, true, State, true),
    s(20, 1, true, U32, false),
    s(20, 2, true, U16, false),
    s(20, 5, false, U32, false),
    s(20, 6, false, U16, false),
    s(21, 1, true, U32, false),
    s(21, 2, true, U16, false),
    s(21, 5, true, U32, true),
    s(21, 6, true, U16, true),
    s(21, 9, false, U32, false),
    s(21, 10, false, U16, false),
    s(22, 1, true, U32, false),
    s(22, 2, true, U16, false),
    s(22, 5, true, U32, true),
    s(22, 6, true, U16, true),
    s(30, 1, true, I32, false),
    s(30, 2, true, I16, false),
    s(30, 3, false, I32, false),
    s(30, 4, false, I16, false),
    s(30, 5, true, F32, false),
    s(30, 6, true, F64, false),
    s(32, 1, true, I32, false),
    s(32, 2, true, I16, false),
    s(32, 3, true, I32, true),
    s(32, 4, true, I16, true),
    s(32, 5, true, F32, false),
    s(32, 6, true, F64, false),
    s(32, 7, true, F32, true),
    s(32, 8, true, F64, true),
];

fn spec(group: u8, variation: u8) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.group == group && s.variation == variation)
}

/// The groups of event objects this crate can encode.
pub fn is_event_group(group: u8) -> bool {
    matches!(group, 2 | 22 | 32)
}

/// The group of the static objects of an event group (g2 is g1, g22 is g20, g32 is g30).
pub fn static_group(event_group: u8) -> Option<u8> {
    match event_group {
        2 => Some(1),
        22 => Some(20),
        32 => Some(30),
        _ => None,
    }
}

/// Whether (group, variation) is an object this crate encodes (g1v1 included).
pub fn is_known(group: u8, variation: u8) -> bool {
    (group, variation) == (1, 1) || spec(group, variation).is_some()
}

/// Whether the object has a flags octet (g1v1, packed bits, has none).
pub fn has_flags(group: u8, variation: u8) -> bool {
    spec(group, variation).is_some_and(|s| s.flags)
}

/// The variation of the same group and value type that has a flags octet, for a point whose quality is not good: a
/// variation without flags could not say so. A variation that has flags stays as it is.
pub fn flagged_variation(group: u8, variation: u8) -> u8 {
    match (group, variation) {
        (1, 1) => 2,
        (20, 5 | 6) => variation - 4,
        (21, 9 | 10) => variation - 8,
        (30, 3 | 4) => variation - 2,
        _ => variation,
    }
}

/// Octets of one object of (group, variation), or `None` for g1v1 and objects this crate does not encode.
pub fn object_size(group: u8, variation: u8) -> Option<usize> {
    let s = spec(group, variation)?;
    let value = match s.num {
        State => 0,
        I16 | U16 => 2,
        I32 | U32 | F32 => 4,
        F64 => 8,
    };
    Some(usize::from(s.flags) + value + if s.time { 6 } else { 0 })
}

/// The value of a point as the codec takes it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reading {
    State(bool),
    Analog(f64),
    Count(u64),
}

/// Whether `reading` is outside what (group, variation) can carry, so that [`encode_object`] has to saturate it. The
/// caller then sets the over-range flag.
pub fn saturates(group: u8, variation: u8, reading: Reading) -> bool {
    let Some(s) = spec(group, variation) else { return false };
    match (s.num, reading) {
        (I32, Reading::Analog(v)) => {
            v.is_finite() && (v.round() < f64::from(i32::MIN) || v.round() > f64::from(i32::MAX))
        }
        (I16, Reading::Analog(v)) => {
            v.is_finite() && (v.round() < f64::from(i16::MIN) || v.round() > f64::from(i16::MAX))
        }
        (F32, Reading::Analog(v)) => v.is_finite() && (v as f32).is_infinite(),
        (U32, Reading::Count(c)) => c > u64::from(u32::MAX),
        (U16, Reading::Count(c)) => c > u64::from(u16::MAX),
        _ => false,
    }
}

/// One object. `flags` is the quality octet (its bit 7 is ignored for a binary point, whose state goes there);
/// `time_ms` is milliseconds since 1970 for the variations that carry a time. `None` when the reading does not fit the
/// variation (a count for an analog object, say) or the object is not known.
pub fn encode_object(group: u8, variation: u8, reading: Reading, flags: u8, time_ms: u64) -> Option<Vec<u8>> {
    let s = spec(group, variation)?;
    let mut out = Vec::with_capacity(object_size(group, variation)?);
    let mut octet = flags & 0x7F;
    if s.num == State {
        let Reading::State(on) = reading else { return None };
        if on {
            octet |= 0x80;
        }
    }
    if s.flags {
        out.push(octet);
    }
    match (s.num, reading) {
        (State, _) => {}
        (I32, Reading::Analog(v)) => {
            out.extend_from_slice(&(v.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32).to_le_bytes())
        }
        (I16, Reading::Analog(v)) => {
            out.extend_from_slice(&(v.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16).to_le_bytes())
        }
        (F32, Reading::Analog(v)) => {
            let f = v as f32;
            let f = if v.is_finite() && f.is_infinite() { f32::MAX.copysign(f) } else { f };
            out.extend_from_slice(&f.to_le_bytes());
        }
        (F64, Reading::Analog(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (U32, Reading::Count(c)) => out.extend_from_slice(&u32::try_from(c).unwrap_or(u32::MAX).to_le_bytes()),
        (U16, Reading::Count(c)) => out.extend_from_slice(&u16::try_from(c).unwrap_or(u16::MAX).to_le_bytes()),
        _ => return None,
    }
    if s.time {
        out.extend_from_slice(&time_ms.to_le_bytes()[..6]);
    }
    Some(out)
}

/// Bits packed least significant first, as g1v1 carries them.
pub fn pack_bits(bits: &[bool]) -> Vec<u8> {
    let mut out = vec![0u8; bits.len().div_ceil(8)];
    for (i, on) in bits.iter().enumerate() {
        if *on {
            out[i / 8] |= 1 << (i % 8);
        }
    }
    out
}

/// A finished fragment's objects and the caller's tags of the events in it (event ids, to be confirmed).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Part {
    pub objects: Vec<u8>,
    pub tags: Vec<u64>,
}

/// Puts object blocks into fragments of at most `max_fragment` octets (header included), starting a new fragment when
/// the next object does not fit. A run of points is cut where the fragment ends and goes on in the next one.
#[derive(Debug)]
pub struct Builder {
    room: usize,
    done: Vec<Part>,
    cur: Part,
}

impl Builder {
    pub fn new(max_fragment: usize) -> Self {
        Self { room: max_fragment.saturating_sub(HEADER).max(16), done: Vec::new(), cur: Part::default() }
    }

    fn left(&self) -> usize {
        self.room - self.cur.objects.len()
    }

    fn flush(&mut self) {
        self.done.push(std::mem::take(&mut self.cur));
    }

    /// Whether any object was added.
    pub fn is_empty(&self) -> bool {
        self.done.is_empty() && self.cur.objects.is_empty()
    }

    /// Points `start..` of one (group, variation), `size` octets each, in `objects`; the qualifier is a start and stop
    /// index of one octet when both fit one, else of two.
    pub fn range(&mut self, group: u8, variation: u8, start: u32, size: usize, objects: &[u8]) {
        let total = objects.len() / size.max(1);
        let mut done = 0usize;
        while done < total {
            let first = start + done as u32;
            let (n, wide) = self.fit(first, size, total - done);
            if n == 0 {
                if self.cur.objects.is_empty() {
                    return; // an object larger than a whole fragment: nothing can be done with it
                }
                self.flush();
                continue;
            }
            let last = first + n as u32 - 1;
            self.header(group, variation, first, last, wide);
            self.cur.objects.extend_from_slice(&objects[done * size..(done + n) * size]);
            done += n;
        }
    }

    /// Packed bits (g1v1, one bit per point, no flags).
    pub fn packed(&mut self, group: u8, variation: u8, start: u32, bits: &[bool]) {
        let mut done = 0usize;
        while done < bits.len() {
            let first = start + done as u32;
            let remaining = bits.len() - done;
            let mut wide = first + remaining as u32 > 256;
            let mut n = self.packed_fit(wide, remaining);
            if !wide && first + n as u32 > 256 {
                wide = true;
                n = self.packed_fit(true, remaining);
            }
            if n == 0 {
                if self.cur.objects.is_empty() {
                    return;
                }
                self.flush();
                continue;
            }
            let last = first + n as u32 - 1;
            self.header(group, variation, first, last, wide);
            self.cur.objects.extend(pack_bits(&bits[done..done + n]));
            done += n;
        }
    }

    fn packed_fit(&self, wide: bool, remaining: usize) -> usize {
        let head = if wide { 7 } else { 5 };
        self.left().checked_sub(head).map_or(0, |bytes| (bytes * 8).min(remaining))
    }

    /// How many of `remaining` points of `size` octets starting at `first` fit the room that is left, and whether
    /// two-octet indices are needed for them (when the run reaches past index 255).
    fn fit(&self, first: u32, size: usize, remaining: usize) -> (usize, bool) {
        let narrow = self.left().checked_sub(5).map_or(0, |b| (b / size).min(remaining));
        if narrow > 0 && first + narrow as u32 - 1 <= 255 {
            return (narrow, false);
        }
        let wide = self.left().checked_sub(7).map_or(0, |b| (b / size).min(remaining));
        (wide, true)
    }

    fn header(&mut self, group: u8, variation: u8, first: u32, last: u32, wide: bool) {
        let o = &mut self.cur.objects;
        if wide {
            o.extend_from_slice(&[group, variation, 0x01]);
            o.extend_from_slice(&(first as u16).to_le_bytes());
            o.extend_from_slice(&(last as u16).to_le_bytes());
        } else {
            o.extend_from_slice(&[group, variation, 0x00, first as u8, last as u8]);
        }
    }

    /// Objects of one (group, variation), each with its point index in front (events); `tags[i]` goes with `indices[i]`.
    /// A one-octet prefix and count (qualifier 0x17) when every index and the count fit, else two (0x28).
    pub fn prefixed(&mut self, group: u8, variation: u8, size: usize, indices: &[u32], tags: &[u64], objects: &[u8]) {
        let wide = indices.iter().any(|i| *i > 255);
        let (prefix, count_octets, max_count) = if wide { (2usize, 2usize, 65535usize) } else { (1, 1, 255) };
        let head = 3 + count_octets;
        let mut done = 0usize;
        while done < indices.len() {
            let fit = self
                .left()
                .checked_sub(head)
                .map_or(0, |b| (b / (prefix + size)).min(indices.len() - done).min(max_count));
            if fit == 0 {
                if self.cur.objects.is_empty() {
                    return;
                }
                self.flush();
                continue;
            }
            let o = &mut self.cur.objects;
            o.extend_from_slice(&[group, variation, if wide { 0x28 } else { 0x17 }]);
            o.extend_from_slice(&(fit as u16).to_le_bytes()[..count_octets]);
            for i in done..done + fit {
                o.extend_from_slice(&indices[i].to_le_bytes()[..prefix]);
                o.extend_from_slice(&objects[i * size..(i + 1) * size]);
                self.cur.tags.push(tags[i]);
            }
            done += fit;
        }
    }

    /// Octets that already are objects (a time delay, say), kept whole in one fragment.
    pub fn raw(&mut self, bytes: &[u8]) {
        if bytes.len() > self.left() {
            self.flush();
        }
        self.cur.objects.extend_from_slice(bytes);
    }

    /// The fragments, always at least one (an empty one for a response without objects).
    pub fn finish(mut self) -> Vec<Part> {
        if !self.cur.objects.is_empty() || self.done.is_empty() {
            self.flush();
        }
        self.done
    }
}

/// The time delay object (g52v2) of a DELAY_MEASURE response: one count of milliseconds.
pub fn time_delay_fine(ms: u16) -> Vec<u8> {
    let d = ms.to_le_bytes();
    vec![52, 2, 0x07, 1, d[0], d[1]]
}

/// Status codes of a control object.
pub mod control_status {
    pub const SUCCESS: u8 = 0;
    pub const FORMAT_ERROR: u8 = 3;
    pub const NOT_SUPPORTED: u8 = 4;
}

/// Where the status octet is in a control object, and how long the object is: g12v1 (a control relay output block) and
/// g41v1 to g41v4 (analog outputs).
fn control_layout(group: u8, variation: u8) -> Option<(usize, usize)> {
    match (group, variation) {
        (12, 1) => Some((11, 10)),
        (41, 1) | (41, 3) => Some((5, 4)),
        (41, 2) => Some((3, 2)),
        (41, 4) => Some((9, 8)),
        _ => None,
    }
}

/// Whether (group, variation) is a control object [`echo_controls`] can answer.
pub fn is_control_object(group: u8, variation: u8) -> bool {
    control_layout(group, variation).is_some()
}

/// The answer to a SELECT, OPERATE or DIRECT_OPERATE: the request's blocks echoed back with `status` in the status
/// octet of every object (what a control handler that refuses answers). `None` when a block is not a prefixed block of
/// objects [`is_control_object`] knows.
pub fn echo_controls(blocks: &[Block<'_>], status: u8) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for b in blocks {
        let (size, at) = control_layout(b.group, b.variation)?;
        let Range::Prefixed { prefix, count } = b.range else { return None };
        out.extend_from_slice(&[b.group, b.variation, b.qualifier]);
        let count_octets = match b.qualifier & 0x0F {
            7 => 1,
            8 => 2,
            9 => 4,
            _ => return None,
        };
        out.extend_from_slice(&count.to_le_bytes()[..count_octets]);
        for item in b.data.chunks_exact(prefix + size) {
            let start = out.len();
            out.extend_from_slice(item);
            out[start + prefix + at] = status;
        }
    }
    Some(out)
}
