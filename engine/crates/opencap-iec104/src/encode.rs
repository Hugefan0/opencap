//! Encoding for a **controlled station** (the server, ADR-0017): monitor-direction ASDUs and the answers to a
//! master's request. No I/O.
//!
//! - [`encode_asdu`] builds an ASDU of one monitor type (single and double points, step positions, bitstrings,
//!   normalised, scaled and short-float measurands, integrated totals; with no time tag or CP56Time2a) from
//!   [`Object`]s, checking that every element belongs to the type, the count fits and the ASDU fits an APDU.
//! - [`encode_end_of_initialisation`] builds M_EI_NA_1.
//! - [`mirror`] answers a request: the master's ASDU with the cause of transmission replaced, as a positive or
//!   negative confirmation, a termination or an error cause (44 to 47). Only those five causes can be set, so no
//!   function here can produce a command, a set point or any other control-direction message of its own: a request
//!   comes back with its own content, and only as a reply.
//!
//! Written from the layouts of IEC 60870-5-101/104 as summarised in `docs/spikes/iec104.md`.

use std::fmt;

use crate::apci::MAX_LENGTH;
use crate::asdu::{cot, type_id, type_info, Element, Family, Header, Object, Time, TimeTag, HEADER_LEN, TYPES};

/// The most octets of an ASDU: the APDU length counts the 4-octet control field too.
pub const MAX_ASDU_LEN: usize = MAX_LENGTH - 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    /// The type id is not a monitor type this codec writes.
    UnknownType(u8),
    /// No object, or more than the 127 a count can hold.
    BadCount(usize),
    /// An object whose element is of another family than the type, or whose time tag is not the type's.
    Mismatch { ioa: u32 },
    /// An information object address above 24 bits, or a step position outside -64..=63.
    OutOfRange { ioa: u32 },
    /// The ASDU would be longer than an APDU can carry.
    TooLong { need: usize },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::UnknownType(t) => write!(f, "type id {t} is not a monitor type this codec writes"),
            EncodeError::BadCount(n) => write!(f, "{n} objects: an ASDU holds 1 to 127"),
            EncodeError::Mismatch { ioa } => write!(f, "object {ioa}: element or time tag does not belong to the type"),
            EncodeError::OutOfRange { ioa } => {
                write!(f, "object {ioa}: address or value outside what the type can hold")
            }
            EncodeError::TooLong { need } => write!(f, "ASDU of {need} octets exceeds {MAX_ASDU_LEN}"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// Everything of the ASDU header except the type id and the object count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cot {
    /// The cause, 0..=63.
    pub cause: u8,
    /// P/N bit: a negative confirmation.
    pub negative: bool,
    /// T bit: a test.
    pub test: bool,
    pub originator: u8,
    pub common_address: u16,
}

impl Cot {
    pub fn new(cause: u8, originator: u8, common_address: u16) -> Self {
        Self { cause, negative: false, test: false, originator, common_address }
    }

    fn octet(&self) -> u8 {
        (self.cause & 0x3F) | if self.negative { 0x40 } else { 0 } | if self.test { 0x80 } else { 0 }
    }
}

/// The monitor type that carries `family` with `time`. For normalised values this is the type with a quality
/// descriptor (9, 34), never M_ME_ND_1.
pub fn type_for(family: Family, time: TimeTag) -> Option<u8> {
    TYPES.iter().find(|t| t.family == family && t.time == time).map(|t| t.id)
}

/// The most objects of `type_id` that fit one ASDU (SQ = 0), at most 127.
pub fn max_objects(type_id: u8) -> Option<usize> {
    let info = type_info(type_id)?;
    let time = match info.time {
        TimeTag::None => 0,
        TimeTag::Cp24 => 3,
        TimeTag::Cp56 => 7,
    };
    Some(((MAX_ASDU_LEN - HEADER_LEN) / (3 + info.element_len + time)).min(127))
}

/// SIQ and DIQ keep the quality bits in the high nibble; the low bits carry the state.
fn state_quality(q: &crate::asdu::Quality) -> u8 {
    q.octet() & 0xF0
}

/// The information element of one object (without the address and the time tag).
fn element_octets(e: &Element, ioa: u32) -> Result<Vec<u8>, EncodeError> {
    Ok(match *e {
        Element::Single { on, quality } => vec![u8::from(on) | state_quality(&quality)],
        Element::Double { state, quality } => vec![(state & 3) | state_quality(&quality)],
        Element::Step { value, transient, quality } => {
            if !(-64..=63).contains(&value) {
                return Err(EncodeError::OutOfRange { ioa });
            }
            vec![(value as u8 & 0x7F) | if transient { 0x80 } else { 0 }, quality.octet()]
        }
        Element::Bits { value, quality } => {
            let mut v = value.to_le_bytes().to_vec();
            v.push(quality.octet());
            v
        }
        Element::Normalized { value, quality } => {
            let mut v = value.to_le_bytes().to_vec();
            v.extend(quality.map(|q| q.octet()));
            v
        }
        Element::Scaled { value, quality } => {
            let mut v = value.to_le_bytes().to_vec();
            v.push(quality.octet());
            v
        }
        Element::Float { value, quality } => {
            let mut v = value.to_le_bytes().to_vec();
            v.push(quality.octet());
            v
        }
        Element::Counter { value, sequence, carry, adjusted, invalid } => {
            let mut v = value.to_le_bytes().to_vec();
            v.push(
                (sequence & 0x1F)
                    | if carry { 0x20 } else { 0 }
                    | if adjusted { 0x40 } else { 0 }
                    | if invalid { 0x80 } else { 0 },
            );
            v
        }
    })
}

/// One ASDU of monitor type `type_id` holding `objects`, each with its own address (SQ = 0).
pub fn encode_asdu(id: u8, cot: Cot, objects: &[Object]) -> Result<Vec<u8>, EncodeError> {
    let info = type_info(id).ok_or(EncodeError::UnknownType(id))?;
    if objects.is_empty() || objects.len() > 127 {
        return Err(EncodeError::BadCount(objects.len()));
    }
    let mut out = Vec::with_capacity(HEADER_LEN + objects.len() * 16);
    out.extend([id, objects.len() as u8, cot.octet(), cot.originator]);
    out.extend(cot.common_address.to_le_bytes());
    for o in objects {
        if o.ioa > 0x00FF_FFFF {
            return Err(EncodeError::OutOfRange { ioa: o.ioa });
        }
        let belongs = o.element.family() == info.family
            && matches!(
                (&o.time, info.time),
                (None, TimeTag::None) | (Some(Time::Cp24(_)), TimeTag::Cp24) | (Some(Time::Cp56(_)), TimeTag::Cp56)
            )
            // M_ME_ND_1 has no quality descriptor, every other type has one
            && !matches!(o.element, Element::Normalized { quality, .. } if quality.is_none() != (id == type_id::M_ME_ND_1));
        if !belongs {
            return Err(EncodeError::Mismatch { ioa: o.ioa });
        }
        out.extend(&o.ioa.to_le_bytes()[..3]);
        out.extend(element_octets(&o.element, o.ioa)?);
        match &o.time {
            Some(Time::Cp24(t)) => out.extend(t.encode()),
            Some(Time::Cp56(t)) => out.extend(t.encode()),
            None => {}
        }
    }
    if out.len() > MAX_ASDU_LEN {
        return Err(EncodeError::TooLong { need: out.len() });
    }
    Ok(out)
}

/// M_EI_NA_1: end of initialisation (`coi` 0 power on, 1 local manual reset, 2 remote reset; `local_change` is
/// set when the station's parameters were changed locally).
pub fn encode_end_of_initialisation(originator: u8, common_address: u16, coi: u8, local_change: bool) -> Vec<u8> {
    let ca = common_address.to_le_bytes();
    vec![
        type_id::M_EI_NA_1,
        1,
        cot::INITIALISED,
        originator,
        ca[0],
        ca[1],
        0,
        0,
        0,
        (coi & 0x7F) | if local_change { 0x80 } else { 0 },
    ]
}

/// The causes [`mirror`] may set: the confirmations and the error causes.
pub const MIRROR_CAUSES: [u8; 7] = [
    cot::ACTIVATION_CON,
    cot::DEACTIVATION_CON,
    cot::ACTIVATION_TERM,
    cot::UNKNOWN_TYPE,
    cot::UNKNOWN_CAUSE,
    cot::UNKNOWN_COMMON_ADDRESS,
    cot::UNKNOWN_OBJECT_ADDRESS,
];

/// The reply to `request` (an ASDU a master sent): the same octets, with the cause of transmission replaced by
/// `cause` and the P/N bit set to `negative`. The type id, qualifier, common address, originator address, test bit
/// and the object stay as they were, which is what a master matches the reply on. `None` when `request` is shorter
/// than a header or `cause` is not one of [`MIRROR_CAUSES`].
pub fn mirror(request: &[u8], cause: u8, negative: bool) -> Option<Vec<u8>> {
    if request.len() < HEADER_LEN || !MIRROR_CAUSES.contains(&cause) {
        return None;
    }
    let mut out = request.to_vec();
    out[2] = cause | if negative { 0x40 } else { 0 } | (request[2] & 0x80);
    Some(out)
}

/// A header read back from encoded octets; for tests and callers that check what they built.
pub fn header_of(b: &[u8]) -> Option<Header> {
    crate::asdu::parse_header(b).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asdu::{parse_asdu, Body, Quality};
    use crate::time::{Cp24, Cp56};

    fn cp56() -> Cp56 {
        Cp56 { millis: 1500, minute: 3, invalid: false, hour: 4, summer: true, day: 5, weekday: 2, month: 6, year: 26 }
    }

    fn q(iv: bool, nt: bool, sb: bool, bl: bool, ov: bool) -> Quality {
        Quality { invalid: iv, not_topical: nt, substituted: sb, blocked: bl, overflow: ov }
    }

    fn element_for(family: Family, nd: bool) -> Element {
        let qd = q(true, false, true, false, false);
        match family {
            Family::SinglePoint => Element::Single { on: true, quality: qd },
            Family::DoublePoint => Element::Double { state: 2, quality: qd },
            Family::StepPosition => {
                Element::Step { value: -64, transient: true, quality: q(false, true, false, false, true) }
            }
            Family::Bitstring => Element::Bits { value: 0xDEAD_BEEF, quality: q(false, false, false, true, true) },
            Family::Normalized => Element::Normalized { value: -32768, quality: if nd { None } else { Some(qd) } },
            Family::Scaled => Element::Scaled { value: -1234, quality: q(false, true, false, false, true) },
            Family::Float => Element::Float { value: 231.5, quality: q(true, true, true, true, true) },
            Family::IntegratedTotals => {
                Element::Counter { value: -3, sequence: 17, carry: true, adjusted: true, invalid: true }
            }
        }
    }

    #[test]
    fn single_point_bytes_are_the_standard_octets() {
        // M_SP_NA_1, cause 20, CA 1, object 1000 on with NT
        let o = Object {
            ioa: 1000,
            element: Element::Single { on: true, quality: q(false, true, false, false, false) },
            time: None,
        };
        let b = encode_asdu(1, Cot::new(cot::INTERROGATED_BY_STATION, 0, 1), &[o]).unwrap();
        assert_eq!(b, [0x01, 0x01, 0x14, 0x00, 0x01, 0x00, 0xE8, 0x03, 0x00, 0x41]);
    }

    #[test]
    fn a_spontaneous_float_with_cp56_is_laid_out_as_the_standard_says() {
        // M_ME_TF_1, cause 3, originator 7, CA 0x0102, object 0x010203, 1.0f32, IV, 2026-06-05 04:03:01.500 summer time
        let o = Object {
            ioa: 0x010203,
            element: Element::Float { value: 1.0, quality: q(true, false, false, false, false) },
            time: Some(Time::Cp56(cp56())),
        };
        let b = encode_asdu(36, Cot::new(cot::SPONTANEOUS, 7, 0x0102), &[o]).unwrap();
        assert_eq!(
            b,
            [
                36, 1, 3, 7, 0x02, 0x01, // header
                0x03, 0x02, 0x01, // address
                0x00, 0x00, 0x80, 0x3F, 0x80, // 1.0f32 little endian, IV
                0xDC, 0x05, 0x03, 0x84, 0x45, 0x06,
                0x1A, // 1500 ms, minute 3, hour 4 + SU, day 5 + weekday 2, June, 2026
            ]
        );
    }

    #[test]
    fn every_type_round_trips_through_the_parser() {
        for info in TYPES {
            let nd = info.id == type_id::M_ME_ND_1;
            let time = match info.time {
                TimeTag::None => None,
                TimeTag::Cp24 => Some(Time::Cp24(Cp24 { millis: 10_000, minute: 5, invalid: false })),
                TimeTag::Cp56 => Some(Time::Cp56(cp56())),
            };
            let objects: Vec<Object> =
                (0..3).map(|i| Object { ioa: 0x00AB_CD00 + i, element: element_for(info.family, nd), time }).collect();
            let mut cot = Cot::new(cot::SPONTANEOUS, 9, 65534);
            cot.test = true;
            let bytes = encode_asdu(info.id, cot, &objects).unwrap();
            let parsed = parse_asdu(&bytes).unwrap_or_else(|e| panic!("{}: {e}", info.name));
            assert_eq!(parsed.header.type_id, info.id, "{}", info.name);
            assert_eq!((parsed.header.count, parsed.header.sequence), (3, false), "{}", info.name);
            assert_eq!((parsed.header.cause, parsed.header.originator), (3, 9), "{}", info.name);
            assert_eq!(parsed.header.common_address, 65534);
            assert!(parsed.header.test && !parsed.header.negative);
            let Body::Objects(read) = parsed.body else { panic!("{}", info.name) };
            assert_eq!(read, objects, "{}", info.name);
        }
    }

    #[test]
    fn the_element_must_belong_to_the_type() {
        let single = Object { ioa: 1, element: element_for(Family::SinglePoint, false), time: None };
        let c = Cot::new(3, 0, 1);
        assert_eq!(encode_asdu(13, c, &[single]), Err(EncodeError::Mismatch { ioa: 1 }));
        // a time tag the type does not have, and one it needs
        let tagged = Object { time: Some(Time::Cp56(cp56())), ..single };
        assert_eq!(encode_asdu(1, c, &[tagged]), Err(EncodeError::Mismatch { ioa: 1 }));
        assert_eq!(encode_asdu(30, c, &[single]), Err(EncodeError::Mismatch { ioa: 1 }));
        assert_eq!(encode_asdu(2, c, &[tagged]), Err(EncodeError::Mismatch { ioa: 1 }), "CP24 type, CP56 time");
        // the normalised type with a quality byte cannot hold none and M_ME_ND_1 cannot hold one
        let nq = Object { ioa: 2, element: element_for(Family::Normalized, false), time: None };
        let nd = Object { ioa: 2, element: element_for(Family::Normalized, true), time: None };
        assert!(encode_asdu(9, c, &[nq]).is_ok() && encode_asdu(21, c, &[nd]).is_ok());
        assert_eq!(encode_asdu(21, c, &[nq]), Err(EncodeError::Mismatch { ioa: 2 }));
        assert_eq!(encode_asdu(9, c, &[nd]), Err(EncodeError::Mismatch { ioa: 2 }));
    }

    #[test]
    fn counts_ranges_and_sizes_are_checked() {
        let c = Cot::new(3, 0, 1);
        let o = |ioa| Object { ioa, element: element_for(Family::Float, false), time: None };
        assert_eq!(encode_asdu(13, c, &[]), Err(EncodeError::BadCount(0)));
        assert_eq!(encode_asdu(13, c, &[o(0x0100_0000)]), Err(EncodeError::OutOfRange { ioa: 0x0100_0000 }));
        assert_eq!(encode_asdu(200, c, &[o(1)]), Err(EncodeError::UnknownType(200)));
        assert_eq!(encode_asdu(100, c, &[o(1)]), Err(EncodeError::UnknownType(100)), "a command is not a monitor type");
        let step = |v| Object {
            ioa: 3,
            element: Element::Step { value: v, transient: false, quality: Quality::default() },
            time: None,
        };
        assert!(encode_asdu(5, c, &[step(63)]).is_ok() && encode_asdu(5, c, &[step(-64)]).is_ok());
        assert_eq!(encode_asdu(5, c, &[step(64)]), Err(EncodeError::OutOfRange { ioa: 3 }));
        // the most that fit
        for info in TYPES {
            let n = max_objects(info.id).unwrap();
            let nd = info.id == type_id::M_ME_ND_1;
            let time = match info.time {
                TimeTag::None => None,
                TimeTag::Cp24 => Some(Time::Cp24(Cp24 { millis: 0, minute: 0, invalid: false })),
                TimeTag::Cp56 => Some(Time::Cp56(cp56())),
            };
            let make = |n: usize| -> Vec<Object> {
                (0..n).map(|i| Object { ioa: i as u32, element: element_for(info.family, nd), time }).collect()
            };
            let full = encode_asdu(info.id, c, &make(n)).unwrap();
            assert!(full.len() <= MAX_ASDU_LEN, "{}: {}", info.name, full.len());
            if n < 127 {
                assert!(
                    matches!(encode_asdu(info.id, c, &make(n + 1)), Err(EncodeError::TooLong { .. })),
                    "{}: one more must not fit",
                    info.name
                );
            }
        }
        assert_eq!(max_objects(36), Some(16));
        assert_eq!(max_objects(1), Some(60));
        assert_eq!(max_objects(100), None);
    }

    #[test]
    fn type_for_picks_the_quality_carrying_type() {
        assert_eq!(type_for(Family::Normalized, TimeTag::None), Some(9));
        assert_eq!(type_for(Family::Float, TimeTag::Cp56), Some(36));
        assert_eq!(type_for(Family::SinglePoint, TimeTag::Cp56), Some(30));
        assert_eq!(type_for(Family::IntegratedTotals, TimeTag::None), Some(15));
        assert_eq!(type_for(Family::Scaled, TimeTag::Cp24), Some(12));
    }

    #[test]
    fn end_of_initialisation_reads_back() {
        let b = encode_end_of_initialisation(0, 5, 1, true);
        assert_eq!(b, [70, 1, 4, 0, 5, 0, 0, 0, 0, 0x81]);
        assert_eq!(parse_asdu(&b).unwrap().body, Body::EndOfInitialisation { cause: 1, local_change: true });
    }

    #[test]
    fn mirror_changes_the_cause_and_nothing_else() {
        // C_IC_NA_1 activation from originator 3, test bit set
        let request = [100, 1, 0x86, 3, 47, 0, 0, 0, 0, 20];
        assert_eq!(mirror(&request, cot::ACTIVATION_CON, false).unwrap(), [100, 1, 0x87, 3, 47, 0, 0, 0, 0, 20]);
        assert_eq!(mirror(&request, cot::ACTIVATION_CON, true).unwrap(), [100, 1, 0xC7, 3, 47, 0, 0, 0, 0, 20]);
        assert_eq!(mirror(&request, cot::ACTIVATION_TERM, false).unwrap()[2], 0x8A);
        assert_eq!(mirror(&request, cot::UNKNOWN_COMMON_ADDRESS, true).unwrap()[2], 0xC0 | 46);
        let h = header_of(&mirror(&request, cot::UNKNOWN_TYPE, true).unwrap()).unwrap();
        assert!(h.negative && h.test && h.cause == 44 && h.originator == 3 && h.common_address == 47);
    }

    #[test]
    fn mirror_refuses_other_causes_and_short_input() {
        let request = [100, 1, 6, 0, 1, 0, 0, 0, 0, 20];
        for cause in 0..=63u8 {
            let r = mirror(&request, cause, false);
            assert_eq!(r.is_some(), MIRROR_CAUSES.contains(&cause), "cause {cause}");
        }
        assert_eq!(mirror(&request[..5], cot::ACTIVATION_CON, false), None);
        assert_eq!(MIRROR_CAUSES, [7, 9, 10, 44, 45, 46, 47]);
    }
}
