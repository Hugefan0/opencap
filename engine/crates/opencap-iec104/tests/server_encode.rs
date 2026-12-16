//! What the controlled-station encoders can and cannot produce (ADR-0008, ADR-0017). The server answers a master; it
//! never frames a command, a set point or a clock synchronisation of its own. `tests/read_only.rs` of this crate also
//! scans `encode.rs` for the names of those ASDUs.

use opencap_iec104::asdu::{cot, parse_asdu, Body, Element, Object, Quality, Time, TimeTag, TYPES};
use opencap_iec104::encode::{encode_asdu, encode_end_of_initialisation, mirror, Cot, MIRROR_CAUSES};
use opencap_iec104::time::Cp56;

fn object_for(id: u8) -> Vec<Object> {
    // one object per family and time tag, as `encode_asdu` wants them
    let info = TYPES.iter().find(|t| t.id == id).unwrap();
    let q = Quality::default();
    let element = match info.family {
        opencap_iec104::asdu::Family::SinglePoint => Element::Single { on: true, quality: q },
        opencap_iec104::asdu::Family::DoublePoint => Element::Double { state: 2, quality: q },
        opencap_iec104::asdu::Family::StepPosition => Element::Step { value: 1, transient: false, quality: q },
        opencap_iec104::asdu::Family::Bitstring => Element::Bits { value: 1, quality: q },
        opencap_iec104::asdu::Family::Normalized => Element::Normalized { value: 1, quality: (id != 21).then_some(q) },
        opencap_iec104::asdu::Family::Scaled => Element::Scaled { value: 1, quality: q },
        opencap_iec104::asdu::Family::Float => Element::Float { value: 1.0, quality: q },
        opencap_iec104::asdu::Family::IntegratedTotals => {
            Element::Counter { value: 1, sequence: 0, carry: false, adjusted: false, invalid: false }
        }
    };
    let cp56 =
        Cp56 { millis: 0, minute: 0, invalid: false, hour: 0, summer: false, day: 1, weekday: 1, month: 1, year: 26 };
    let time = match info.time {
        TimeTag::None => None,
        TimeTag::Cp24 => Some(Time::Cp24(opencap_iec104::time::Cp24 { millis: 0, minute: 0, invalid: false })),
        TimeTag::Cp56 => Some(Time::Cp56(cp56)),
    };
    vec![Object { ioa: 1, element, time }]
}

#[test]
fn encode_asdu_writes_the_monitor_types_and_no_other_type_id() {
    let monitor: Vec<u8> = TYPES.iter().map(|t| t.id).collect();
    let mut written = Vec::new();
    for id in 0..=255u8 {
        // a candidate element for every id, so that only the type id decides
        let objects = if monitor.contains(&id) { object_for(id) } else { object_for(13) };
        match encode_asdu(id, Cot::new(cot::SPONTANEOUS, 0, 1), &objects) {
            Ok(b) => {
                assert_eq!(b[0], id);
                written.push(id);
            }
            Err(_) => assert!(!monitor.contains(&id), "type {id} should encode"),
        }
    }
    assert_eq!(written, monitor, "exactly the monitor types");
    assert!(written.iter().all(|id| (1..=40).contains(id)), "{written:?}");
    // the three interrogation ASDUs, every command, set point, clock, reset, parameter and file type id: refused
    for id in (45..=51).chain(58..=64).chain(100..=113).chain(120..=127) {
        assert!(encode_asdu(id, Cot::new(cot::ACTIVATION_CON, 0, 1), &object_for(13)).is_err(), "type {id}");
    }
}

#[test]
fn a_mirror_is_the_request_with_one_of_seven_causes() {
    // every type id a master might send, every cause, both polarities
    for id in 0..=255u8 {
        let request = [id, 1, cot::ACTIVATION, 4, 9, 0, 1, 2, 3, 0x55];
        for cause in 0..=63u8 {
            for negative in [false, true] {
                let r = mirror(&request, cause, negative);
                if !MIRROR_CAUSES.contains(&cause) {
                    assert_eq!(r, None, "cause {cause} must not be produced");
                    continue;
                }
                let r = r.unwrap();
                assert_eq!(r.len(), request.len());
                assert_eq!(r[0], id, "the type id is the request's");
                assert_eq!(r[2] & 0x3F, cause);
                assert_eq!(r[2] & 0x40 != 0, negative);
                assert_eq!(r[3..], request[3..], "everything but the cause octet is the request's");
            }
        }
    }
    assert_eq!(MIRROR_CAUSES, [7, 9, 10, 44, 45, 46, 47]);
}

#[test]
fn end_of_initialisation_is_the_only_other_asdu() {
    let b = encode_end_of_initialisation(0, 1, 0, false);
    assert_eq!(b[0], 70);
    assert!(matches!(parse_asdu(&b).unwrap().body, Body::EndOfInitialisation { .. }));
}
