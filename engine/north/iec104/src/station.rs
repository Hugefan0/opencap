//! One master request to the ASDUs that answer it, and a queue of points to ASDUs. Pure: the values come from a
//! [`TagSource`] that can only read, nothing is written anywhere (ADR-0008).
//!
//! | request | answer |
//! |---|---|
//! | C_IC_NA_1 activation, QOI 20 or 21 to 36 | ACT_CON, the points of the station or the group (cause 20 or 21 to 36, no time tag), ACT_TERM |
//! | C_CI_NA_1 activation, FRZ 0, RQT 1 to 5 | ACT_CON, the counters (cause 37 to 41), ACT_TERM |
//! | C_RD_NA_1 request | the object with cause 5, or cause 47 negative when no such object |
//! | any command, set point, clock, reset, parameter, file ASDU | the request's octets with cause 7 and P/N (negative confirmation); cause 9 for a deactivation, 45 for any other cause |
//! | any other type id | the request's octets with cause 44 and P/N |
//! | an interrogation or read of a common address with no point | cause 46 and P/N |
//! | an interrogation with another cause than an activation, a counter interrogation that freezes or resets (FRZ not 0) | cause 45 and P/N, or ACT_CON and P/N |

use std::collections::VecDeque;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use opencap_core::store::TagStoreReader;
use opencap_core::value::{Quality, TagValue};
use opencap_iec104::asdu::{cot, parse_header, type_id, Element, Header, Object, Time, TimeTag};
use opencap_iec104::encode::{encode_asdu, max_objects, mirror, type_for, Cot};
use opencap_iec104::time::Cp56;

use crate::points::Points;
use crate::refuse;
use crate::time::cp56;
use crate::value::{element, family};

/// The global common address: every station of the server.
pub const GLOBAL_ADDRESS: u16 = 65535;

/// Where a request gets a tag's value. It can only read.
pub trait TagSource: Send + Sync {
    fn get(&self, device: &str, tag: &str) -> Option<TagValue>;
}

impl TagSource for TagStoreReader {
    fn get(&self, device: &str, tag: &str) -> Option<TagValue> {
        TagStoreReader::get(self, device, tag)
    }
}

/// One object to send: which point, with which cause, the element, and the time tag if the type has one.
#[derive(Debug, Clone, PartialEq)]
pub struct PointMsg {
    pub point: usize,
    pub cause: u8,
    pub originator: u8,
    pub element: Element,
    pub time: Option<Cp56>,
}

/// What waits to be sent: an ASDU as it is, or a point to be packed with its neighbours.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Raw(Vec<u8>),
    Point(PointMsg),
}

/// What a request was, for the counters and the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Handled {
    /// Too short to be anything, or nothing to say.
    #[default]
    Ignored,
    GeneralInterrogation,
    CounterInterrogation,
    Read,
    /// A command, set point, clock synchronisation, reset, parameter or file ASDU of this type id: refused.
    Refused(u8),
    /// An answer with a negative confirmation or an error cause to a request the server does understand.
    Negative,
    /// A type id the server does not know (cause 44).
    UnknownType(u8),
}

/// The answer to one request.
#[derive(Debug, Default)]
pub struct Outcome {
    /// In the order they are sent.
    pub items: Vec<Item>,
    /// The points whose current value `items` carry, ascending: a spontaneous change of one of them that is still
    /// waiting to be sent is older than this answer and must not follow it.
    pub covered: Vec<usize>,
    pub what: Handled,
}

impl Outcome {
    fn negative(asdu: &[u8], cause: u8, what: Handled) -> Outcome {
        Outcome { items: mirror(asdu, cause, true).map(Item::Raw).into_iter().collect(), covered: Vec::new(), what }
    }
}

/// The point map with what is needed to send it.
#[derive(Debug, Clone)]
pub struct Station {
    pub points: Points,
    pub zone: Tz,
    /// Send a spontaneous change with CP56Time2a.
    pub time_tags: bool,
}

/// What may share one ASDU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Key {
    ca: u16,
    cause: u8,
    originator: u8,
    type_id: u8,
}

impl Station {
    pub fn new(points: Points, zone: Tz, time_tags: bool) -> Self {
        Self { points, zone, time_tags }
    }

    /// The current element of point `i`.
    pub fn read(&self, i: usize, src: &dyn TagSource) -> Option<Element> {
        let p = self.points.get(i)?;
        let tv = src.get(&p.device, &p.tag);
        Some(element(p.kind, tv.as_ref()))
    }

    /// The points `indices` with their current values, as messages with `cause` and no time tag.
    pub fn scan(&self, indices: &[usize], cause: u8, originator: u8, src: &dyn TagSource) -> Vec<Item> {
        indices
            .iter()
            .filter_map(|&i| {
                self.read(i, src)
                    .map(|element| Item::Point(PointMsg { point: i, cause, originator, element, time: None }))
            })
            .collect()
    }

    /// A spontaneous message for point `i` whose tag is now `tv` (`None`: not in the store). The time tag is the
    /// source time of a good value, and the time the store noticed the change for a quality that is not good; with
    /// none to be had it is `now` with the IV bit.
    pub fn spontaneous(&self, i: usize, tv: Option<&TagValue>, now: DateTime<Utc>) -> Option<PointMsg> {
        let p = self.points.get(i)?;
        let element = element(p.kind, tv);
        let time = self.time_tags.then(|| {
            let at =
                tv.and_then(|t| if t.quality == Quality::Good { t.source_ts } else { t.server_ts.or(t.source_ts) });
            match at {
                Some(at) => cp56(at, self.zone, false),
                None => cp56(now, self.zone, true),
            }
        });
        Some(PointMsg { point: i, cause: cot::SPONTANEOUS, originator: 0, element, time })
    }

    fn key(&self, m: &PointMsg) -> Option<Key> {
        let p = self.points.get(m.point)?;
        let tag = if m.time.is_some() { TimeTag::Cp56 } else { TimeTag::None };
        Some(Key { ca: p.ca, cause: m.cause, originator: m.originator, type_id: type_for(family(p.kind), tag)? })
    }

    /// The next ASDU of the queue: an ASDU that is already one, or the run of points at the front that can share one
    /// (same common address, cause, originator and type, as many as fit).
    pub fn next_asdu(&self, q: &mut VecDeque<Item>) -> Option<Vec<u8>> {
        while let Some(item) = q.pop_front() {
            let first = match item {
                Item::Raw(bytes) => return Some(bytes),
                Item::Point(m) => m,
            };
            let Some(key) = self.key(&first) else { continue };
            let max = max_objects(key.type_id).unwrap_or(1);
            let mut messages = vec![first];
            while messages.len() < max {
                let same = matches!(q.front(), Some(Item::Point(m)) if self.key(m) == Some(key));
                if !same {
                    break;
                }
                if let Some(Item::Point(m)) = q.pop_front() {
                    messages.push(m);
                }
            }
            let objects: Vec<Object> = messages
                .iter()
                .filter_map(|m| {
                    let p = self.points.get(m.point)?;
                    Some(Object { ioa: p.ioa, element: m.element, time: m.time.map(Time::Cp56) })
                })
                .collect();
            if let Ok(bytes) = encode_asdu(key.type_id, Cot::new(key.cause, key.originator, key.ca), &objects) {
                return Some(bytes);
            }
        }
        None
    }

    /// The stations an address names: the one, or all for the global address; `None` for a common address with no
    /// point.
    fn stations(&self, ca: u16) -> Option<Vec<u16>> {
        if ca == GLOBAL_ADDRESS {
            Some(self.points.common_addresses().iter().copied().collect())
        } else if self.points.common_addresses().contains(&ca) {
            Some(vec![ca])
        } else {
            None
        }
    }

    /// Answer one ASDU a master sent (the octets after the APCI control field).
    pub fn handle(&self, asdu: &[u8], src: &dyn TagSource) -> Outcome {
        let Ok(h) = parse_header(asdu) else { return Outcome::default() };
        match h.type_id {
            type_id::C_IC_NA_1 => self.general_interrogation(&h, asdu, src),
            type_id::C_CI_NA_1 => self.counter_interrogation(&h, asdu, src),
            type_id::C_RD_NA_1 => self.read_command(&h, asdu, src),
            id if refuse::name(id).is_some() => {
                Outcome::negative(asdu, refuse::answer_cause(h.cause), Handled::Refused(id))
            }
            id => Outcome::negative(asdu, cot::UNKNOWN_TYPE, Handled::UnknownType(id)),
        }
    }

    /// ACT_CON, the points, ACT_TERM.
    fn burst(
        &self,
        asdu: &[u8],
        h: &Header,
        indices: Vec<usize>,
        cause: u8,
        src: &dyn TagSource,
        what: Handled,
    ) -> Outcome {
        let (Some(con), Some(term)) =
            (mirror(asdu, cot::ACTIVATION_CON, false), mirror(asdu, cot::ACTIVATION_TERM, false))
        else {
            return Outcome::default();
        };
        let mut items = vec![Item::Raw(con)];
        items.extend(self.scan(&indices, cause, h.originator, src));
        items.push(Item::Raw(term));
        Outcome { items, covered: indices, what }
    }

    fn general_interrogation(&self, h: &Header, asdu: &[u8], src: &dyn TagSource) -> Outcome {
        if asdu.len() < 10 {
            return Outcome::default();
        }
        if h.cause != cot::ACTIVATION {
            return Outcome::negative(asdu, cot::UNKNOWN_CAUSE, Handled::Negative);
        }
        let Some(cas) = self.stations(h.common_address) else {
            return Outcome::negative(asdu, cot::UNKNOWN_COMMON_ADDRESS, Handled::Negative);
        };
        let qoi = asdu[9];
        let group = match qoi {
            20 => None,
            21..=36 => Some(qoi - 20),
            // not a qualifier of interrogation this station has: refused with a negative confirmation
            _ => return Outcome::negative(asdu, cot::ACTIVATION_CON, Handled::Negative),
        };
        let indices = self
            .points
            .select(|p| cas.contains(&p.ca) && !p.kind.is_counter() && group.is_none_or(|g| p.group == Some(g)));
        self.burst(asdu, h, indices, qoi, src, Handled::GeneralInterrogation)
    }

    fn counter_interrogation(&self, h: &Header, asdu: &[u8], src: &dyn TagSource) -> Outcome {
        if asdu.len() < 10 {
            return Outcome::default();
        }
        if h.cause != cot::ACTIVATION {
            return Outcome::negative(asdu, cot::UNKNOWN_CAUSE, Handled::Negative);
        }
        let Some(cas) = self.stations(h.common_address) else {
            return Outcome::negative(asdu, cot::UNKNOWN_COMMON_ADDRESS, Handled::Negative);
        };
        let (request, freeze) = (asdu[9] & 0x3F, asdu[9] >> 6);
        // a freeze or a reset changes the counter: this server only reads
        if freeze != 0 || !(1..=5).contains(&request) {
            return Outcome::negative(asdu, cot::ACTIVATION_CON, Handled::Negative);
        }
        let group = (request <= 4).then_some(request);
        let indices = self
            .points
            .select(|p| cas.contains(&p.ca) && p.kind.is_counter() && group.is_none_or(|g| p.group == Some(g)));
        let cause = cot::REQUESTED_BY_COUNTER_INTERROGATION + group.unwrap_or(0);
        self.burst(asdu, h, indices, cause, src, Handled::CounterInterrogation)
    }

    fn read_command(&self, h: &Header, asdu: &[u8], src: &dyn TagSource) -> Outcome {
        if asdu.len() < 9 {
            return Outcome::default();
        }
        if h.cause != cot::REQUEST {
            return Outcome::negative(asdu, cot::UNKNOWN_CAUSE, Handled::Negative);
        }
        let ioa = u32::from_le_bytes([asdu[6], asdu[7], asdu[8], 0]);
        let Some(i) = self.points.find(h.common_address, ioa) else {
            let cause = if self.points.common_addresses().contains(&h.common_address) {
                cot::UNKNOWN_OBJECT_ADDRESS
            } else {
                cot::UNKNOWN_COMMON_ADDRESS
            };
            return Outcome::negative(asdu, cause, Handled::Negative);
        };
        let items = self.scan(&[i], cot::REQUEST, h.originator, src);
        Outcome { items, covered: vec![i], what: Handled::Read }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use opencap_core::config::iec104_server::{Iec104MapEntry, Iec104Type};
    use opencap_core::config::{DType, Device, Tag};
    use opencap_core::value::{now_utc, Value};
    use opencap_iec104::asdu::{parse_asdu, Body};

    use super::*;

    /// A tag source that counts every read, to show that a request does not touch the store at all.
    #[derive(Default)]
    struct Fake {
        values: HashMap<(String, String), TagValue>,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl Fake {
        fn set(&mut self, tag: &str, v: Value) {
            self.values.insert(("S/P".into(), tag.into()), TagValue::new(Some(v), Quality::Good, Some(now_utc())));
        }
        fn reads(&self) -> usize {
            self.reads.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl TagSource for Fake {
        fn get(&self, device: &str, tag: &str) -> Option<TagValue> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.values.get(&(device.to_string(), tag.to_string())).cloned()
        }
    }

    fn entry(tag: &str, ca: Option<i64>, ioa: i64, kind: Iec104Type, group: Option<i64>) -> Iec104MapEntry {
        Iec104MapEntry { tag: format!("S.P.{tag}"), ca, ioa, kind, group, deadband: 0.0 }
    }

    fn station() -> Station {
        let tags = ["Level", "Run", "Pos", "Count", "Temp", "Other"]
            .iter()
            .map(|n| Tag::new(n, "40001", DType::Float32))
            .collect();
        let device = Device::new("S/P", "S", "P", "modbus_tcp", "192.0.2.1", 502, tags);
        let (points, skipped) = Points::build(
            &[
                entry("Level", None, 1001, Iec104Type::Float, Some(1)),
                entry("Temp", None, 1002, Iec104Type::Float, Some(2)),
                entry("Run", None, 2001, Iec104Type::SinglePoint, None),
                entry("Pos", None, 2002, Iec104Type::DoublePoint, Some(1)),
                entry("Count", None, 3001, Iec104Type::Counter, Some(2)),
                entry("Other", Some(2), 1, Iec104Type::Scaled, None),
            ],
            1,
            &[device],
        );
        assert!(skipped.is_empty());
        Station::new(points, Tz::UTC, true)
    }

    fn source() -> Fake {
        let mut f = Fake::default();
        f.set("Level", Value::Float(12.5));
        f.set("Temp", Value::Float(-3.0));
        f.set("Run", Value::Bool(true));
        f.set("Pos", Value::Bool(false));
        f.set("Count", Value::Int(1234));
        f.set("Other", Value::Int(-7));
        f
    }

    fn bytes(items: &[Item]) -> Vec<Vec<u8>> {
        let mut q: VecDeque<Item> = items.iter().cloned().collect();
        let st = station();
        let mut out = Vec::new();
        while let Some(a) = st.next_asdu(&mut q) {
            out.push(a);
        }
        out
    }

    /// (type id, cause, negative, common address, objects as (ioa, element)) of one ASDU of an outcome.
    type Read = (u8, u8, bool, u16, Vec<(u32, Element)>);

    fn read_back(items: &[Item]) -> Vec<Read> {
        bytes(items)
            .iter()
            .map(|b| {
                let a = parse_asdu(b).unwrap();
                let objects = match a.body {
                    Body::Objects(o) => o.iter().map(|o| (o.ioa, o.element)).collect(),
                    _ => Vec::new(),
                };
                (a.header.type_id, a.header.cause, a.header.negative, a.header.common_address, objects)
            })
            .collect()
    }

    fn request(type_id: u8, cause: u8, ca: u16, tail: &[u8]) -> Vec<u8> {
        let ca = ca.to_le_bytes();
        let mut v = vec![type_id, 1, cause, 0, ca[0], ca[1]];
        v.extend(tail);
        v
    }

    fn gi(qoi: u8, ca: u16) -> Vec<u8> {
        request(100, 6, ca, &[0, 0, 0, qoi])
    }

    #[test]
    fn a_station_interrogation_is_confirmed_answered_by_address_and_terminated() {
        let st = station();
        let src = source();
        let out = st.handle(&gi(20, 1), &src);
        assert_eq!(out.what, Handled::GeneralInterrogation);
        let r = read_back(&out.items);
        // ACT_CON, floats (one ASDU), single point, double point, ACT_TERM; counters and station 2 are not in it
        assert_eq!(r.len(), 5, "{r:?}");
        assert_eq!((r[0].0, r[0].1, r[0].2), (100, 7, false));
        assert_eq!((r[1].0, r[1].1, r[1].3), (13, 20, 1), "M_ME_NC_1 with cause 20, no time tag");
        assert_eq!(r[1].4.iter().map(|o| o.0).collect::<Vec<_>>(), [1001, 1002], "in address order");
        assert!(matches!(r[1].4[0].1, Element::Float { value, .. } if value == 12.5));
        assert_eq!((r[2].0, r[2].1), (1, 20));
        assert!(matches!(r[2].4[0].1, Element::Single { on: true, .. }));
        assert_eq!((r[3].0, r[3].1), (3, 20));
        assert!(matches!(r[3].4[0].1, Element::Double { state: 1, .. }), "false is off");
        assert_eq!((r[4].0, r[4].1, r[4].2), (100, 10, false));
        assert_eq!(out.covered, [0, 1, 2, 3]);
        // the confirmation and the termination are the request with another cause
        let raw = bytes(&out.items);
        assert_eq!(raw[0], [100, 1, 7, 0, 1, 0, 0, 0, 0, 20]);
        assert_eq!(raw[4], [100, 1, 10, 0, 1, 0, 0, 0, 0, 20]);
    }

    #[test]
    fn a_group_interrogation_answers_its_group_with_its_cause() {
        let st = station();
        let src = source();
        let r = read_back(&st.handle(&gi(21, 1), &src).items); // group 1: Level and Pos
        assert_eq!(r.len(), 4, "{r:?}");
        assert_eq!((r[1].0, r[1].1), (13, 21));
        assert_eq!(r[1].4.iter().map(|o| o.0).collect::<Vec<_>>(), [1001]);
        assert_eq!((r[2].0, r[2].1), (3, 21));
        // an empty group is confirmed and terminated
        let r = read_back(&st.handle(&gi(36, 1), &src).items);
        assert_eq!(r.iter().map(|x| x.1).collect::<Vec<_>>(), [7, 10]);
    }

    #[test]
    fn the_global_address_answers_every_station_and_an_unknown_one_is_refused() {
        let st = station();
        let src = source();
        let r = read_back(&st.handle(&gi(20, 65535), &src).items);
        assert!(r.iter().any(|x| x.3 == 2 && x.0 == 11), "station 2's scaled value: {r:?}");
        assert!(r.iter().any(|x| x.3 == 1 && x.0 == 13));
        assert_eq!(r.first().map(|x| (x.0, x.1, x.3)), Some((100, 7, 65535)), "confirmed on the address asked");
        let out = st.handle(&gi(20, 9), &src);
        assert_eq!(out.items.len(), 1, "a mirror only");
        assert_eq!(bytes(&out.items)[0], [100, 1, 0x40 | 46, 0, 9, 0, 0, 0, 0, 20]);
        assert_eq!(out.what, Handled::Negative);
    }

    #[test]
    fn a_bad_interrogation_is_answered_negatively() {
        let st = station();
        let src = source();
        let neg = |req: Vec<u8>| bytes(&st.handle(&req, &src).items).remove(0);
        assert_eq!(neg(gi(37, 1))[2], 0x40 | 7, "a qualifier this station does not have");
        assert_eq!(neg(gi(0, 1))[2], 0x40 | 7);
        assert_eq!(neg(request(100, 8, 1, &[0, 0, 0, 20]))[2], 0x40 | 45, "deactivation: unknown cause");
        assert_eq!(neg(request(100, 3, 1, &[0, 0, 0, 20]))[2], 0x40 | 45);
        // too short: nothing to answer with
        assert!(st.handle(&request(100, 6, 1, &[0, 0]), &src).items.is_empty());
        assert!(st.handle(&[100, 1], &src).items.is_empty());
    }

    #[test]
    fn a_counter_interrogation_answers_counters_only_and_never_freezes() {
        let st = station();
        let src = source();
        let ci = |qcc: u8| request(101, 6, 1, &[0, 0, 0, qcc]);
        let r = read_back(&st.handle(&ci(5), &src).items);
        assert_eq!(r.iter().map(|x| (x.0, x.1)).collect::<Vec<_>>(), [(101, 7), (15, 37), (101, 10)]);
        assert!(matches!(r[1].4[0].1, Element::Counter { value: 1234, .. }));
        // group 2 holds the counter, group 1 nothing
        let r = read_back(&st.handle(&ci(2), &src).items);
        assert_eq!((r[1].0, r[1].1), (15, 39), "cause 37 + group");
        let r = read_back(&st.handle(&ci(1), &src).items);
        assert_eq!(r.len(), 2);
        // FRZ 1 (freeze without reset), 2 (freeze and reset), 3 (reset) and RQT 0 or 6: negative, nothing read
        let reads = src.reads();
        for qcc in [0x45u8, 0x85, 0xC5, 0x00, 0x06, 0x3F] {
            let out = st.handle(&ci(qcc), &src);
            let b = bytes(&out.items);
            assert_eq!(b.len(), 1, "qcc {qcc:#x}");
            assert_eq!(b[0][2], 0x40 | 7, "qcc {qcc:#x}: negative confirmation");
            assert_eq!(b[0][9], qcc);
        }
        assert_eq!(src.reads(), reads, "a refused counter interrogation reads nothing");
    }

    #[test]
    fn a_read_command_answers_one_object_or_says_why_not() {
        let st = station();
        let src = source();
        let rd = |ca: u16, ioa: u32| request(102, 5, ca, &ioa.to_le_bytes()[..3]);
        let out = st.handle(&rd(1, 2001), &src);
        let r = read_back(&out.items);
        assert_eq!(out.what, Handled::Read);
        assert_eq!((r[0].0, r[0].1, r[0].3, r[0].4[0].0), (1, 5, 1, 2001));
        // an object that is not there: 47, a station that is not there: 46, any other cause: 45
        assert_eq!(bytes(&st.handle(&rd(1, 7), &src).items)[0][2], 0x40 | 47);
        assert_eq!(bytes(&st.handle(&rd(9, 2001), &src).items)[0][2], 0x40 | 46);
        assert_eq!(bytes(&st.handle(&rd(65535, 2001), &src).items)[0][2], 0x40 | 46, "no read of the global address");
        assert_eq!(bytes(&st.handle(&request(102, 6, 1, &[0xD1, 0x07, 0]), &src).items)[0][2], 0x40 | 45);
    }

    #[test]
    fn every_command_is_refused_with_a_negative_confirmation_and_the_store_is_not_touched() {
        let st = station();
        let src = source();
        for (id, name) in refuse::REFUSED {
            for (cause, answer) in [(6u8, 7u8), (8, 9), (5, 45), (7, 45), (0, 45), (20, 45)] {
                // a plausible body: the address of a mapped point and a value
                let req = request(id, cause, 1, &[0xD1, 0x07, 0x00, 0x81]);
                let out = st.handle(&req, &src);
                assert_eq!(out.what, Handled::Refused(id), "{name}");
                assert!(out.covered.is_empty());
                let b = bytes(&out.items);
                assert_eq!(b.len(), 1, "{name} cause {cause}: one answer");
                assert_eq!(b[0][0], id, "{name}: the request's type id");
                assert_eq!(b[0][2] & 0x7F, 0x40 | answer, "{name} cause {cause}: P/N and cause {answer}");
                assert_eq!(b[0][3..], req[3..], "{name}: the rest of the request, so that the master can match it");
            }
        }
        assert_eq!(src.reads(), 0, "a command never reaches the tag source, not even to read");
    }

    #[test]
    fn an_unknown_type_gets_cause_44() {
        let st = station();
        let src = source();
        for id in [0u8, 1, 13, 36, 52, 70, 99, 108, 114, 128, 255] {
            let out = st.handle(&request(id, 6, 1, &[0, 0, 0, 1]), &src);
            assert_eq!(out.what, Handled::UnknownType(id));
            assert_eq!(bytes(&out.items)[0][2], 0x40 | 44, "{id}");
        }
        assert_eq!(src.reads(), 0);
    }

    #[test]
    fn the_test_bit_and_originator_come_back() {
        let st = station();
        let src = source();
        let mut req = gi(20, 1);
        req[2] |= 0x80;
        req[3] = 9;
        let out = st.handle(&req, &src);
        let raw = bytes(&out.items);
        assert_eq!((raw[0][2], raw[0][3]), (0x87, 9));
        let data = parse_asdu(&raw[1]).unwrap();
        assert_eq!(data.header.originator, 9, "the data carries the originator of the request");
    }

    #[test]
    fn points_are_packed_by_type_and_split_at_the_size_limit() {
        // 100 floats at consecutive addresses: 5 + 3 octets each, 30 to an ASDU (243 / 8)
        let tags: Vec<Tag> = (0..100).map(|i| Tag::new(&format!("T{i}"), "40001", DType::Float32)).collect();
        let device = Device::new("S/P", "S", "P", "modbus_tcp", "192.0.2.1", 502, tags);
        let entries: Vec<Iec104MapEntry> =
            (0..100).map(|i| entry(&format!("T{i}"), None, 100 + i, Iec104Type::Float, None)).collect();
        let (points, _) = Points::build(&entries, 1, &[device]);
        let st = Station::new(points, Tz::UTC, true);
        let src = Fake::default();
        let out = st.handle(&gi(20, 1), &src);
        let mut q: VecDeque<Item> = out.items.into_iter().collect();
        let mut counts = Vec::new();
        while let Some(a) = st.next_asdu(&mut q) {
            assert!(a.len() <= 249);
            let p = parse_asdu(&a).unwrap();
            counts.push((
                p.header.type_id,
                match p.body {
                    Body::Objects(o) => o.len(),
                    _ => 0,
                },
            ));
        }
        assert_eq!(counts, [(100, 0), (13, 30), (13, 30), (13, 30), (13, 10), (100, 0)]);
    }

    #[test]
    fn a_spontaneous_message_has_the_source_time_and_cp56() {
        let st = station();
        let at = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 6, 15, 12, 30, 1).unwrap();
        let tv = TagValue::new(Some(Value::Float(1.5)), Quality::Good, Some(at));
        let m = st.spontaneous(0, Some(&tv), now_utc()).unwrap();
        assert_eq!((m.cause, m.originator), (3, 0));
        let t = m.time.unwrap();
        assert_eq!((t.hour, t.minute, t.millis, t.invalid), (12, 30, 1000, false));
        let r = read_back(&[Item::Point(m)]);
        assert_eq!((r[0].0, r[0].1), (36, 3), "M_ME_TF_1, spontaneous");
        // a quality that is not good is stamped with the time the store noticed, and nothing at all is `now` with IV
        let mut bad = TagValue::new(Some(Value::Float(1.5)), Quality::BadComm, Some(at));
        bad.server_ts = Some(at + chrono::Duration::seconds(5));
        assert_eq!(st.spontaneous(0, Some(&bad), now_utc()).unwrap().time.unwrap().millis, 6000);
        let none = st.spontaneous(0, None, now_utc()).unwrap();
        assert!(none.time.unwrap().invalid);
        // no time tags: an M_ME_NC_1
        let plain = Station::new(st.points.clone(), Tz::UTC, false);
        let m = plain.spontaneous(0, Some(&tv), now_utc()).unwrap();
        assert!(m.time.is_none());
        assert_eq!(read_back(&[Item::Point(m)])[0].0, 13);
    }
}
