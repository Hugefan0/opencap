//! The application layer of the outstation without a socket: what each request is answered with. Responses are decoded
//! with the master side of the codec (a second table of the objects) and the refusals are checked against the bytes the
//! standard gives.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentag_core::time::Timestamp;

use opentag_core::config::dnp3_server::Dnp3ServerCfg;
use opentag_core::config::{DType, Device, Tag};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_dnp3::request::function;
use opentag_dnp3::response::{parse_response, Measurement, PointKind, PointValue, Response};
use opentag_north::server::TagSource;
use opentag_north_dnp3::map::PointMap;
use opentag_north_dnp3::session::{Handled, Kind, Session, SessionConfig};

const T0: i64 = 1_767_323_045_678;

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

#[derive(Default)]
struct Mem(Mutex<HashMap<String, TagValue>>);

impl Mem {
    fn set(&self, tag: &str, v: Value) {
        self.put(tag, TagValue::new(Some(v), Quality::Good, Some(Timestamp::from_unix_millis(T0).unwrap())));
    }
    fn put(&self, tag: &str, tv: TagValue) {
        self.0.lock().unwrap().insert(tag.to_string(), tv);
    }
}

impl TagSource for Mem {
    fn get(&self, device: &str, tag: &str) -> Option<TagValue> {
        assert_eq!(device, "SITE/PLC");
        self.0.lock().unwrap().get(tag).cloned()
    }
}

fn device() -> Device {
    let tag = |n: &str, d| Tag::new(n, "40001", d);
    let tags = vec![
        tag("Run", DType::Bool),
        tag("Alarm", DType::Bool),
        tag("Level", DType::Float32),
        tag("Temp", DType::Int16),
        tag("Big", DType::Float64),
        tag("Count", DType::Uint32),
        tag("Frozen", DType::Uint32),
        tag("Name", DType::String),
    ];
    Device::new("SITE/PLC", "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags)
}

fn map(entries: serde_json::Value) -> Arc<PointMap> {
    let cfg: Dnp3ServerCfg = serde_json::from_value(serde_json::json!({"enabled": true, "map": entries})).unwrap();
    cfg.validate().unwrap();
    let (m, skipped) = PointMap::build(&cfg.map, &[device()]);
    assert!(skipped.is_empty(), "{skipped:?}");
    Arc::new(m)
}

fn base_map() -> Arc<PointMap> {
    map(serde_json::json!([
        {"tag": "SITE.PLC.Run",    "type": "binary_input", "index": 0},
        {"tag": "SITE.PLC.Alarm",  "type": "binary_input", "index": 1, "class": 2},
        {"tag": "SITE.PLC.Level",  "type": "analog_input", "index": 0},
        {"tag": "SITE.PLC.Temp",   "type": "analog_input", "index": 1, "variation": 2, "event_variation": 4, "class": 1},
        {"tag": "SITE.PLC.Big",    "type": "analog_input", "index": 2, "variation": 1, "event_variation": 3, "class": 0},
        {"tag": "SITE.PLC.Count",  "type": "counter",      "index": 0},
        {"tag": "SITE.PLC.Frozen", "type": "frozen_counter", "index": 0}
    ]))
}

fn source() -> Mem {
    let m = Mem::default();
    m.set("Run", Value::Bool(true));
    m.set("Alarm", Value::Bool(false));
    m.set("Level", Value::Float(12.5));
    m.set("Temp", Value::Int(-40));
    m.set("Big", Value::Float(3.0e9));
    m.set("Count", Value::Int(7));
    m.set("Frozen", Value::Int(99));
    m
}

struct Rig {
    session: Session,
    src: Mem,
    now: Instant,
}

impl Rig {
    fn new() -> Self {
        Self::with(base_map(), SessionConfig::default())
    }

    fn with(map: Arc<PointMap>, cfg: SessionConfig) -> Self {
        let src = source();
        let mut session = Session::new(map, cfg);
        session.rebaseline(&src, T0 as u64);
        Rig { session, src, now: Instant::now() }
    }

    fn ask(&mut self, fragment: &[u8]) -> Handled {
        self.session.handle(fragment, &self.src, self.now, T0 as u64)
    }

    fn read(&mut self, seq: u8, objects: &str) -> Response {
        let mut f = vec![0xC0 | seq, function::READ];
        f.extend(hex(objects));
        let h = self.ask(&f);
        assert_eq!(h.kind, Kind::Read);
        parse_response(&h.response.expect("a response")).unwrap()
    }

    /// An update from the change bus.
    fn change(&mut self, tag: &str, v: Value, ms: i64) {
        self.change_tv(tag, TagValue::new(Some(v), Quality::Good, Some(Timestamp::from_unix_millis(ms).unwrap())));
    }

    fn change_tv(&mut self, tag: &str, tv: TagValue) {
        self.src.put(tag, tv.clone());
        self.session.on_value("SITE/PLC", tag, &tv, T0 as u64);
    }
}

const INTEGRITY: &str = "3C 02 06 3C 03 06 3C 04 06 3C 01 06";

fn find(r: &Response, kind: PointKind, index: u32) -> &Measurement {
    r.measurements
        .iter()
        .find(|m| m.kind == kind && m.index == index)
        .unwrap_or_else(|| panic!("{kind:?} {index} in {r:?}"))
}

#[test]
fn an_integrity_poll_returns_every_static_point_with_flags_and_the_restart_bit() {
    let mut rig = Rig::new();
    let r = rig.read(3, INTEGRITY);
    assert_eq!((r.fir, r.fin, r.con, r.uns, r.seq, r.function), (true, true, false, false, 3, 0x81));
    assert!(r.iin.device_restart(), "a new connection is a restarted outstation");
    assert!(!r.iin.class_events(1) && !r.iin.need_time() && !r.iin.no_func_code() && !r.iin.object_unknown());
    let kinds: Vec<(PointKind, u32)> = r.measurements.iter().map(|m| (m.kind, m.index)).collect();
    assert_eq!(
        kinds,
        vec![
            (PointKind::BinaryInput, 0),
            (PointKind::BinaryInput, 1),
            (PointKind::Counter, 0),
            (PointKind::FrozenCounter, 0),
            (PointKind::AnalogInput, 0),
            (PointKind::AnalogInput, 1),
            (PointKind::AnalogInput, 2),
        ],
        "g1, g20, g21, g30: the order of a class 0 poll"
    );
    assert_eq!(find(&r, PointKind::BinaryInput, 0).value, PointValue::Binary(true));
    assert_eq!(find(&r, PointKind::BinaryInput, 0).flags, Some(0x01));
    assert_eq!(find(&r, PointKind::BinaryInput, 0).group, 1);
    assert_eq!(find(&r, PointKind::BinaryInput, 0).variation, 2);
    let level = find(&r, PointKind::AnalogInput, 0);
    assert_eq!(
        (level.group, level.variation, level.value),
        (30, 5, PointValue::Float(12.5)),
        "a float tag is a float point"
    );
    let temp = find(&r, PointKind::AnalogInput, 1);
    assert_eq!((temp.group, temp.variation, temp.value), (30, 2, PointValue::Int(-40)));
    let big = find(&r, PointKind::AnalogInput, 2);
    assert_eq!((big.group, big.variation, big.value), (30, 1, PointValue::Int(i32::MAX)), "saturated");
    assert_eq!(big.flags, Some(0x21), "online and over range");
    let count = find(&r, PointKind::Counter, 0);
    assert_eq!((count.group, count.variation, count.value), (20, 1, PointValue::Count(7)));
    let frozen = find(&r, PointKind::FrozenCounter, 0);
    assert_eq!((frozen.group, frozen.variation, frozen.value), (21, 1, PointValue::Count(99)));
}

#[test]
fn the_restart_bit_stays_until_the_master_clears_it_with_a_write() {
    let mut rig = Rig::new();
    assert!(rig.read(0, INTEGRITY).iin.device_restart());
    assert!(rig.read(1, INTEGRITY).iin.device_restart(), "reading does not clear it");
    // WRITE g80v1, index 7, bit 0
    let h = rig.ask(&hex("C2 02 50 01 00 07 07 00"));
    assert_eq!(h.kind, Kind::ClearRestart);
    let r = parse_response(&h.response.unwrap()).unwrap();
    assert_eq!(r.seq, 2);
    assert!(!r.iin.device_restart() && !r.iin.no_func_code() && !r.iin.object_unknown() && !r.iin.parameter_error());
    assert!(!rig.read(3, INTEGRITY).iin.device_restart());
    assert!(!rig.session.restart_flag());
}

#[test]
fn the_restart_bit_cannot_be_set_and_no_other_internal_indication_can_be_written() {
    let mut rig = Rig::new();
    for write in ["50 01 00 07 07 01", "50 01 00 06 06 00", "50 01 00 00 07 00"] {
        let h = rig.ask(&[hex("C0 02"), hex(write)].concat());
        assert_eq!(h.kind, Kind::Refused(function::WRITE), "{write}");
        let r = parse_response(&h.response.unwrap()).unwrap();
        assert!(r.iin.parameter_error(), "{write}");
        assert!(r.iin.device_restart(), "{write}: still set");
    }
    assert!(rig.session.restart_flag());
}

#[test]
fn a_write_of_the_time_is_refused_as_a_function_this_outstation_does_not_have() {
    let mut rig = Rig::new();
    // g50v1 time and date, one object (6 octets)
    let h = rig.ask(&hex("C1 02 32 01 07 01 00 68 E5 CF 8B 01"));
    assert_eq!(h.kind, Kind::Refused(function::WRITE));
    let r = parse_response(&h.response.unwrap()).unwrap();
    assert_eq!(r.seq, 1);
    assert!(r.iin.no_func_code() && !r.iin.need_time(), "the clock is not set, and the outstation does not ask for it");
}

#[test]
fn a_write_of_data_objects_is_refused_with_object_unknown() {
    let mut rig = Rig::new();
    // binary output status g10v1 packed, points 0..0, one bit; analog output g41v1 index 0; an octet string g110v4
    for write in ["0A 01 00 00 00 01", "29 01 17 01 00 00 00 00 00 00", "6E 04 07 01 01 02 03 04", "01 02 00 00 00 81"]
    {
        let h = rig.ask(&[hex("C0 02"), hex(write)].concat());
        assert_eq!(h.kind, Kind::Refused(function::WRITE), "{write}");
        assert!(parse_response(&h.response.unwrap()).unwrap().iin.object_unknown(), "{write}");
    }
    // an object this parser has no size for: also object unknown
    let h = rig.ask(&hex("C0 02 46 01 07 01 00 00 00 00"));
    assert!(parse_response(&h.response.unwrap()).unwrap().iin.object_unknown());
    // a write cut short
    let h = rig.ask(&hex("C0 02 0A 01 00 00"));
    assert!(parse_response(&h.response.unwrap()).unwrap().iin.parameter_error());
}

#[test]
fn select_operate_and_direct_operate_echo_the_control_with_status_not_supported() {
    let mut rig = Rig::new();
    let crob = "0C 01 17 01 05 41 01 E8 03 00 00 00 00 00 00 00";
    let analog = "29 01 17 01 02 10 00 00 00 00";
    for (f, name) in
        [(function::SELECT, "SELECT"), (function::OPERATE, "OPERATE"), (function::DIRECT_OPERATE, "DIRECT_OPERATE")]
    {
        assert_eq!(function::name(f), name);
        let h = rig.ask(&[hex("C5"), vec![f], hex(crob), hex(analog)].concat());
        assert_eq!(h.kind, Kind::Refused(f), "{name}");
        let bytes = h.response.unwrap();
        assert_eq!(bytes[..2], hex("C5 81")[..], "{name}: a response with the request's sequence number");
        // IIN: restart only; the objects: the request with 04 (NOT_SUPPORTED) in the status octets
        assert_eq!(bytes[2..4], [0x80, 0x00], "{name}");
        assert_eq!(
            &bytes[4..],
            hex("0C 01 17 01 05 41 01 E8 03 00 00 00 00 00 00 04  29 01 17 01 02 10 00 00 00 04").as_slice(),
            "{name}"
        );
    }
}

#[test]
fn a_control_with_objects_that_are_not_controls_is_object_unknown_and_a_bad_qualifier_a_parameter_error() {
    let mut rig = Rig::new();
    // a binary output status as the object of an OPERATE
    let h = rig.ask(&hex("C0 04 0A 02 17 01 00 01"));
    assert!(parse_response(&h.response.unwrap()).unwrap().iin.object_unknown());
    // a CROB with a start-stop qualifier (a control has an index in front of every object)
    let h = rig.ask(&hex("C0 05 0C 01 00 00 00 41 01 E8 03 00 00 00 00 00 00 00"));
    assert_eq!(h.kind, Kind::Refused(function::DIRECT_OPERATE));
    assert!(parse_response(&h.response.unwrap()).unwrap().iin.parameter_error());
    // no objects at all
    let h = rig.ask(&hex("C0 05"));
    assert!(parse_response(&h.response.unwrap()).unwrap().iin.parameter_error());
}

#[test]
fn direct_operate_no_response_is_refused_and_answered_with_nothing() {
    let mut rig = Rig::new();
    let h = rig.ask(&hex("C4 06 0C 01 17 01 05 41 01 E8 03 00 00 00 00 00 00 00"));
    assert_eq!(h, Handled { response: None, kind: Kind::RefusedSilently(function::DIRECT_OPERATE_NR) });
    // the other no-response functions
    for f in [
        function::IMMED_FREEZE_NR,
        function::FREEZE_CLEAR_NR,
        function::FREEZE_AT_TIME_NR,
        function::AUTHENTICATION_REQUEST_NO_ACK,
    ] {
        let h = rig.ask(&[0xC0, f, 0x14, 0x00, 0x06]);
        assert_eq!(h, Handled { response: None, kind: Kind::RefusedSilently(f) }, "{}", function::name(f));
    }
    // and the session is intact
    assert_eq!(rig.read(5, "3C 01 06").seq, 5);
}

#[test]
fn every_other_function_code_is_no_func_code_support() {
    let mut rig = Rig::new();
    let refused: Vec<u8> = (0..=255u8)
        .filter(|f| {
            !matches!(
                *f,
                function::CONFIRM
                    | function::READ
                    | function::WRITE
                    | function::SELECT
                    | function::OPERATE
                    | function::DIRECT_OPERATE
                    | function::DELAY_MEASURE
            ) && !function::is_no_response(*f)
                && *f < 0x80
        })
        .collect();
    assert!(refused.contains(&function::COLD_RESTART) && refused.contains(&function::ENABLE_UNSOLICITED));
    assert!(refused.contains(&100), "an unassigned code too");
    for f in refused {
        let h = rig.ask(&[0xC9, f, 0x3C, 0x02, 0x06]);
        assert_eq!(h.kind, Kind::Refused(f), "{}", function::name(f));
        let bytes = h.response.unwrap_or_else(|| panic!("{} has a response", function::name(f)));
        let r = parse_response(&bytes).unwrap();
        assert_eq!(r.seq, 9, "{}", function::name(f));
        assert!(r.iin.no_func_code(), "{}: {}", function::name(f), r.iin);
        assert!(r.measurements.is_empty(), "{}: nothing is returned", function::name(f));
        assert_eq!(bytes.len(), 4, "{}: a response of the header alone", function::name(f));
    }
}

#[test]
fn enable_and_disable_unsolicited_are_refused_so_no_unsolicited_response_is_ever_sent() {
    let mut rig = Rig::new();
    for f in [function::ENABLE_UNSOLICITED, function::DISABLE_UNSOLICITED] {
        let mut request = vec![0xC0, f];
        request.extend(hex("3C 02 06 3C 03 06 3C 04 06"));
        let h = rig.ask(&request);
        assert_eq!(h.kind, Kind::Refused(f));
        let r = parse_response(&h.response.unwrap()).unwrap();
        assert!(r.iin.no_func_code() && !r.uns);
    }
    // events pile up in the buffer and nothing is sent by itself: handle() only answers
    let mut rig = Rig::new();
    rig.change("Alarm", Value::Bool(true), T0 + 1);
    assert_eq!(rig.session.event_counts().0, 1);
}

#[test]
fn delay_measure_is_answered_and_sets_nothing() {
    let mut rig = Rig::new();
    let h = rig.ask(&hex("C6 17"));
    assert_eq!(h.kind, Kind::DelayMeasure);
    let bytes = h.response.unwrap();
    assert_eq!(&bytes[..2], hex("C6 81").as_slice());
    assert_eq!(&bytes[4..], hex("34 02 07 01 00 00").as_slice(), "g52v2, one count, 0 ms");
    // with objects it is not a delay measurement
    let h = rig.ask(&hex("C6 17 34 02 07 01 00 00"));
    assert_eq!(h.kind, Kind::Refused(function::DELAY_MEASURE));
}

#[test]
fn a_read_of_an_object_that_is_not_served_is_object_unknown_and_the_rest_is_still_answered() {
    let mut rig = Rig::new();
    // g10v0 (binary outputs), g40v0 (analog outputs), g50v1 (time), g80v1 (IIN), g3 (double bit), then the counter
    for unknown in ["0A 00 06", "28 00 06", "32 01 06", "50 01 06", "03 00 06", "3C 05 06"] {
        let r = rig.read(0, &format!("{unknown} 14 00 06"));
        assert!(r.iin.object_unknown(), "{unknown}");
        assert_eq!(r.measurements.len(), 1, "{unknown}: the counter is read");
    }
    // a variation that is not the type's
    assert!(rig.read(0, "1E 07 06").iin.object_unknown());
    assert!(rig.read(0, "01 03 06").iin.object_unknown());
    assert!(rig.read(0, "14 03 06").iin.object_unknown());
}

#[test]
fn a_read_with_a_bad_qualifier_or_range_is_a_parameter_error() {
    let mut rig = Rig::new();
    for bad in ["1E 01 07 05", "1E 01 00 05 01", "3C 01 07 03", "3C 02 00 00 01", "1E 01 4B 00", "1E 01 17"] {
        let h = rig.ask(&[hex("C0 01"), hex(bad)].concat());
        let r = parse_response(&h.response.unwrap()).unwrap();
        assert!(r.iin.parameter_error(), "{bad}");
        assert!(r.measurements.is_empty(), "{bad}");
    }
    // headers that are cut off
    let h = rig.ask(&hex("C0 01 1E 01"));
    assert!(parse_response(&h.response.unwrap()).unwrap().iin.parameter_error());
}

#[test]
fn a_range_read_returns_the_points_in_it_and_flags_the_ones_that_are_not_there() {
    let mut rig = Rig::new();
    let r = rig.read(0, "1E 00 00 00 01");
    assert!(!r.iin.parameter_error());
    assert_eq!(r.measurements.iter().map(|m| m.index).collect::<Vec<_>>(), vec![0, 1]);
    let r = rig.read(0, "1E 00 00 01 05");
    assert!(r.iin.parameter_error(), "points 3 to 5 do not exist");
    assert_eq!(r.measurements.iter().map(|m| m.index).collect::<Vec<_>>(), vec![1, 2], "what exists is still returned");
    let r = rig.read(0, "1E 00 00 40 50");
    assert!(r.iin.parameter_error() && r.measurements.is_empty());
    // a list of indices
    let r = rig.read(0, "1E 00 17 02 02 00");
    assert!(!r.iin.parameter_error());
    assert_eq!(r.measurements.iter().map(|m| m.index).collect::<Vec<_>>(), vec![0, 2]);
}

#[test]
fn the_master_may_ask_for_another_variation_of_a_point_the_outstation_can_give() {
    let mut rig = Rig::new();
    // g30v2 for all: 16-bit with flags; 12.5 is rounded, 3.0e9 saturates
    let r = rig.read(0, "1E 02 06");
    let by = |i: u32| find(&r, PointKind::AnalogInput, i);
    assert_eq!((by(0).variation, by(0).value, by(0).flags), (2, PointValue::Int(13), Some(0x01)));
    assert_eq!((by(2).value, by(2).flags), (PointValue::Int(32767), Some(0x21)));
    // g30v6 double
    let r = rig.read(0, "1E 06 06");
    assert_eq!(find(&r, PointKind::AnalogInput, 2).value, PointValue::Float(3.0e9));
    // g1v1 packed bits for the binary inputs
    let r = rig.read(0, "01 01 06");
    assert!(r.measurements.iter().all(|m| m.variation == 1 && m.flags.is_none()));
    assert_eq!(
        r.measurements.iter().map(|m| m.value).collect::<Vec<_>>(),
        vec![PointValue::Binary(true), PointValue::Binary(false)]
    );
}

#[test]
fn a_variation_without_flags_is_never_used_for_a_point_that_is_not_good() {
    let map = map(serde_json::json!([
        {"tag": "SITE.PLC.Run", "type": "binary_input", "index": 0, "variation": 1},
        {"tag": "SITE.PLC.Alarm", "type": "binary_input", "index": 1, "variation": 1},
        {"tag": "SITE.PLC.Temp", "type": "analog_input", "index": 0, "variation": 4},
        {"tag": "SITE.PLC.Big", "type": "analog_input", "index": 1, "variation": 3},
        {"tag": "SITE.PLC.Count", "type": "counter", "index": 0, "variation": 5},
        {"tag": "SITE.PLC.Frozen", "type": "frozen_counter", "index": 0, "variation": 9}
    ]));
    let mut rig = Rig::with(map, SessionConfig::default());
    rig.change("Big", Value::Int(5), T0);
    let r = rig.read(0, "3C 01 06");
    assert!(r.measurements.iter().all(|m| m.flags.is_none()), "all good: the plain variations, no flags octet");
    let plain: Vec<(u8, u8)> = r.measurements.iter().map(|m| (m.group, m.variation)).collect();
    assert_eq!(plain, vec![(1, 1), (1, 1), (20, 5), (21, 9), (30, 4), (30, 3)]);
    // one point of each kind goes bad: it is sent in the variation that can say so
    rig.change_tv("Alarm", TagValue::bad(Quality::BadComm, None));
    rig.change_tv("Temp", TagValue::new(Some(Value::Int(1)), Quality::Stale, None));
    rig.change_tv("Count", TagValue::bad(Quality::BadComm, None));
    let r = rig.read(0, "3C 01 06");
    let at = |k, i| find(&r, k, i);
    assert_eq!(
        (at(PointKind::BinaryInput, 0).variation, at(PointKind::BinaryInput, 0).flags),
        (1, None),
        "Run is still plain"
    );
    assert_eq!((at(PointKind::BinaryInput, 1).variation, at(PointKind::BinaryInput, 1).flags), (2, Some(0x04)));
    assert_eq!((at(PointKind::AnalogInput, 0).variation, at(PointKind::AnalogInput, 0).flags), (2, Some(0x04)));
    assert_eq!(at(PointKind::AnalogInput, 0).value, PointValue::Int(1), "a stale value is still the last value");
    assert_eq!((at(PointKind::Counter, 0).variation, at(PointKind::Counter, 0).flags), (1, Some(0x04)));
    assert_eq!((at(PointKind::AnalogInput, 1).variation, at(PointKind::AnalogInput, 1).flags), (3, None));
}

#[test]
fn quality_becomes_flags_by_the_table_of_the_design() {
    let mut rig = Rig::new();
    rig.change_tv("Level", TagValue::bad(Quality::BadComm, None)); // analog, no value
    rig.change_tv("Temp", TagValue::bad(Quality::BadConfig, None));
    rig.change_tv("Big", TagValue::new(Some(Value::Float(5.0)), Quality::BadDecode, None));
    rig.change_tv("Run", TagValue::new(Some(Value::Bool(true)), Quality::BadDecode, None));
    rig.change_tv("Alarm", TagValue::new(Some(Value::Bool(true)), Quality::Stale, None));
    rig.change_tv("Count", TagValue::bad(Quality::Stale, None));
    let r = rig.read(0, "3C 01 06");
    let f = |k, i| find(&r, k, i).flags.unwrap();
    assert_eq!(f(PointKind::AnalogInput, 0), 0x04, "bad_comm is COMM_LOST, ONLINE clear");
    assert_eq!(f(PointKind::AnalogInput, 1), 0x00, "bad_config is ONLINE clear");
    assert_eq!(find(&r, PointKind::AnalogInput, 1).value, PointValue::Int(0));
    assert_eq!(f(PointKind::AnalogInput, 2), 0x41, "bad_decode of an analog: ONLINE and REFERENCE_ERR");
    assert_eq!(find(&r, PointKind::AnalogInput, 2).value, PointValue::Int(5), "the last value");
    assert_eq!(f(PointKind::BinaryInput, 0), 0x00, "bad_decode of a binary: ONLINE clear");
    assert_eq!(find(&r, PointKind::BinaryInput, 0).value, PointValue::Binary(true), "the last value");
    assert_eq!(f(PointKind::BinaryInput, 1), 0x04, "stale with a value: COMM_LOST");
    assert_eq!(f(PointKind::Counter, 0), 0x02, "stale, never read: RESTART");
    assert_eq!(find(&r, PointKind::Counter, 0).value, PointValue::Count(0));
}

#[test]
fn a_value_that_cannot_be_reported_is_off_line_whatever_the_quality() {
    let mut rig = Rig::new();
    rig.change_tv("Count", TagValue::new(Some(Value::Str("x".into())), Quality::Good, None));
    rig.change_tv("Alarm", TagValue::new(Some(Value::Str("x".into())), Quality::Good, None));
    rig.change_tv("Frozen", TagValue::new(Some(Value::Float(-3.0)), Quality::Good, None));
    rig.change_tv("Level", TagValue::new(Some(Value::Float(f64::NAN)), Quality::Good, None));
    rig.change_tv("Temp", TagValue::new(Some(Value::List(vec![])), Quality::Good, None));
    let r = rig.read(0, "3C 01 06");
    let f = |k, i| find(&r, k, i).flags.unwrap();
    assert_eq!(f(PointKind::Counter, 0), 0x00, "a string is no count");
    assert_eq!(find(&r, PointKind::Counter, 0).value, PointValue::Count(0));
    assert_eq!(f(PointKind::BinaryInput, 1), 0x00, "a string is no state");
    assert_eq!(f(PointKind::FrozenCounter, 0), 0x00, "a negative count is no count");
    assert_eq!(f(PointKind::AnalogInput, 0), 0x00, "NaN is no number");
    assert_eq!(f(PointKind::AnalogInput, 1), 0x00, "a list is no number");
}

#[test]
fn a_tag_that_is_not_in_the_store_is_an_off_line_point() {
    let mut rig = Rig::new();
    rig.src.0.lock().unwrap().remove("Count");
    let r = rig.read(0, "14 00 06");
    assert_eq!(r.measurements[0].flags, Some(0x00));
}

#[test]
fn scale_multiplies_an_analog_value_before_it_is_reported() {
    let map = map(serde_json::json!([
        {"tag": "SITE.PLC.Level", "type": "analog_input", "index": 0, "variation": 1, "scale": 100}
    ]));
    let mut rig = Rig::with(map, SessionConfig::default());
    rig.change("Level", Value::Float(21.37), T0);
    let r = rig.read(0, "1E 00 06");
    assert_eq!(r.measurements[0].value, PointValue::Int(2137));
}

#[test]
fn an_event_is_made_when_a_point_changes_and_read_with_its_time_then_confirmed() {
    let mut rig = Rig::new();
    assert!(!rig.read(0, "3C 02 06").iin.class_events(1));
    rig.change("Run", Value::Bool(false), T0 + 10); // class 1
    rig.change("Alarm", Value::Bool(true), T0 + 20); // class 2
    rig.change("Temp", Value::Int(-41), T0 + 30); // class 1, 16-bit with time
    rig.change("Level", Value::Float(13.0), T0 + 40); // class 2, float with time
    rig.change("Count", Value::Int(8), T0 + 50); // class 3, 32-bit with time
    rig.change("Big", Value::Float(1.0), T0 + 60); // class 0: no event
    let status = rig.read(1, "3C 01 06");
    assert!(status.iin.class_events(1) && status.iin.class_events(2) && status.iin.class_events(3), "{}", status.iin);
    assert_eq!(rig.session.event_counts(), (5, 0));

    let r = rig.read(2, "3C 02 06");
    assert!(r.con, "a response that carries events asks for a confirm");
    assert!(r.fir && r.fin);
    let got: Vec<(u8, u8, u32, PointValue, Option<u64>)> =
        r.measurements.iter().map(|m| (m.group, m.variation, m.index, m.value, m.time.map(|t| t.ms))).collect();
    assert_eq!(
        got,
        vec![
            (2, 2, 0, PointValue::Binary(false), Some(T0 as u64 + 10)),
            (32, 4, 1, PointValue::Int(-41), Some(T0 as u64 + 30)),
        ],
        "class 1 only, in the order they happened"
    );
    assert!(r.measurements.iter().all(|m| m.event));
    assert!(!r.iin.class_events(1), "the selected events no longer count as waiting");
    assert!(r.iin.class_events(2) && r.iin.class_events(3));
    // the confirm removes them
    let h = rig.ask(&hex("C2 00"));
    assert_eq!(h, Handled { response: None, kind: Kind::Confirm });
    assert_eq!(rig.session.event_counts().0, 3);
    assert!(rig.read(3, "3C 02 06").measurements.is_empty());

    let r = rig.read(4, "3C 03 06 3C 04 06");
    let got: Vec<(u8, u8, u32, PointValue)> =
        r.measurements.iter().map(|m| (m.group, m.variation, m.index, m.value)).collect();
    assert_eq!(
        got,
        vec![
            (2, 2, 1, PointValue::Binary(true)),
            (32, 7, 0, PointValue::Float(13.0)),
            (22, 5, 0, PointValue::Count(8))
        ],
        "classes 2 and 3 of one request come out in the order they happened"
    );
    assert_eq!(r.measurements[2].time.unwrap().ms, T0 as u64 + 50);
}

#[test]
fn events_that_are_not_confirmed_are_offered_again_by_the_next_request() {
    let mut rig = Rig::new();
    rig.change("Run", Value::Bool(false), T0 + 10);
    let r = rig.read(1, "3C 02 06");
    assert_eq!(r.measurements.len(), 1);
    // no confirm: the same read again returns the event again
    let r = rig.read(2, "3C 02 06");
    assert_eq!(r.measurements.len(), 1, "an event is not lost because a confirm was");
    assert!(!r.iin.class_events(1), "it is selected again");
    // a confirm with the wrong sequence number is not a confirm of it
    let h = rig.ask(&hex("C7 00"));
    assert!(matches!(h.kind, Kind::Ignored(_)));
    assert_eq!(rig.session.event_counts().0, 1);
    let h = rig.ask(&hex("C2 00"));
    assert_eq!(h.kind, Kind::Confirm);
    assert_eq!(rig.session.event_counts().0, 0);
}

#[test]
fn a_response_that_is_not_confirmed_in_time_gives_its_events_back() {
    let mut rig = Rig::new();
    rig.change("Run", Value::Bool(false), T0 + 10);
    let r = rig.read(1, "3C 02 06");
    assert!(r.con);
    let deadline = rig.session.deadline().expect("waiting for a confirm");
    assert!(deadline > rig.now + Duration::from_secs(5), "the timeout of the session config");
    assert!(!rig.session.on_timeout(rig.now), "not yet");
    assert!(rig.session.on_timeout(deadline));
    assert!(rig.session.deadline().is_none());
    // the events are offered again, and a late confirm of the first response does nothing
    assert!(rig.ask(&hex("C1 00")).response.is_none());
    assert_eq!(rig.session.event_counts().0, 1);
    let r = rig.read(2, "3C 02 06");
    assert_eq!(r.measurements.len(), 1);
    let r = rig.read(3, "3C 02 06");
    assert_eq!(r.measurements.len(), 1);
}

#[test]
fn a_response_without_events_asks_for_no_confirm() {
    let mut rig = Rig::new();
    let r = rig.read(1, INTEGRITY);
    assert!(!r.con);
    assert!(rig.session.deadline().is_none());
}

#[test]
fn an_integrity_poll_returns_the_events_and_then_the_static_data() {
    let mut rig = Rig::new();
    rig.change("Run", Value::Bool(false), T0 + 10);
    let r = rig.read(1, INTEGRITY);
    assert!(r.con);
    assert!(r.measurements[0].event);
    assert!(r.measurements.iter().skip(1).all(|m| !m.event));
    // the static value is the present one
    let run = r.measurements.iter().find(|m| !m.event && m.kind == PointKind::BinaryInput && m.index == 0).unwrap();
    assert_eq!(run.value, PointValue::Binary(false));
}

#[test]
fn a_change_inside_the_deadband_or_the_rounding_is_not_an_event_and_the_deadband_is_from_the_last_event() {
    let map = map(serde_json::json!([
        {"tag": "SITE.PLC.Level", "type": "analog_input", "index": 0, "deadband": 1.0},
        {"tag": "SITE.PLC.Temp", "type": "analog_input", "index": 1, "variation": 1, "event_variation": 3},
        {"tag": "SITE.PLC.Count", "type": "counter", "index": 0, "deadband": 5}
    ]));
    let mut rig = Rig::with(map, SessionConfig::default());
    rig.change("Level", Value::Float(13.0), T0 + 1); // 0.5 from the baseline of 12.5
    rig.change("Level", Value::Float(13.4), T0 + 2); // 0.9
    assert_eq!(rig.session.event_counts().0, 0);
    rig.change("Level", Value::Float(13.6), T0 + 3); // 1.1 from 12.5: an event
    assert_eq!(rig.session.event_counts().0, 1);
    rig.change("Level", Value::Float(14.4), T0 + 4); // 0.8 from 13.6
    assert_eq!(rig.session.event_counts().0, 1, "measured from the value of the last event");
    // an integer event variation: -40 to -40.4 is the same whole number
    rig.change("Temp", Value::Float(-40.4), T0 + 5);
    assert_eq!(rig.session.event_counts().0, 1);
    rig.change("Temp", Value::Float(-41.0), T0 + 6);
    assert_eq!(rig.session.event_counts().0, 2);
    rig.change("Count", Value::Int(11), T0 + 7); // 4 from 7
    assert_eq!(rig.session.event_counts().0, 2);
    rig.change("Count", Value::Int(13), T0 + 8); // 6
    assert_eq!(rig.session.event_counts().0, 3);
}

#[test]
fn a_change_of_quality_alone_is_an_event_with_the_new_flags() {
    let mut rig = Rig::new();
    rig.change_tv("Level", TagValue::bad(Quality::BadComm, None));
    let r = rig.read(1, "3C 03 06");
    assert_eq!(r.measurements.len(), 1);
    assert_eq!((r.measurements[0].group, r.measurements[0].variation, r.measurements[0].flags), (32, 7, Some(0x04)));
}

#[test]
fn an_event_that_saturates_carries_the_over_range_flag() {
    let mut rig = Rig::new();
    rig.change("Temp", Value::Int(70000), T0 + 1); // event variation 4 is 16-bit
    let r = rig.read(1, "3C 02 06");
    assert_eq!((r.measurements[0].value, r.measurements[0].flags), (PointValue::Int(32767), Some(0x21)));
}

#[test]
fn a_full_event_buffer_drops_the_oldest_and_says_so_until_it_is_read() {
    let cfg = SessionConfig { event_capacity: 3, ..SessionConfig::default() };
    let mut rig = Rig::with(base_map(), cfg);
    for n in 0..6 {
        rig.change("Run", Value::Bool(n % 2 == 1), T0 + n);
    }
    assert_eq!(rig.session.event_counts(), (3, 3));
    let r = rig.read(1, "3C 02 06");
    assert!(r.iin.event_buffer_overflow(), "{}", r.iin);
    assert_eq!(r.measurements.len(), 3);
    assert_eq!(
        r.measurements.iter().map(|m| m.time.unwrap().ms).collect::<Vec<_>>(),
        vec![T0 as u64 + 3, T0 as u64 + 4, T0 as u64 + 5],
        "the newest three"
    );
    // still set until the events are confirmed
    assert!(rig.read(2, "3C 02 06").iin.event_buffer_overflow());
    rig.ask(&hex("C2 00"));
    let after = rig.read(3, "3C 02 06");
    assert!(!after.iin.event_buffer_overflow(), "the buffer is empty again: {}", after.iin);
}

#[test]
fn a_class_zero_poll_ends_the_overflow_after_it_reported_it() {
    let cfg = SessionConfig { event_capacity: 1, ..SessionConfig::default() };
    let mut rig = Rig::with(base_map(), cfg);
    rig.change("Run", Value::Bool(false), T0 + 1);
    rig.change("Run", Value::Bool(true), T0 + 2);
    let first = rig.read(1, "3C 01 06");
    assert!(first.iin.event_buffer_overflow(), "reported in the response that carries the poll");
    let second = rig.read(2, "3C 01 06");
    assert!(!second.iin.event_buffer_overflow(), "and not again: the master has the state");
    assert!(second.iin.class_events(1), "the event that is in the buffer is still waiting");
}

#[test]
fn a_lagging_change_bus_is_an_overflow() {
    let mut rig = Rig::new();
    rig.session.lagged(&rig.src, T0 as u64);
    assert!(rig.read(1, "3C 01 06").iin.event_buffer_overflow());
    assert!(!rig.read(2, "3C 01 06").iin.event_buffer_overflow());
}

#[test]
fn events_of_one_type_can_be_read_by_object_group_and_in_a_variation_of_the_master_s_choice() {
    let mut rig = Rig::new();
    rig.change("Run", Value::Bool(false), T0 + 1);
    rig.change("Level", Value::Float(20.0), T0 + 2);
    rig.change("Count", Value::Int(9), T0 + 3);
    // g32v0 (0x20): the analog events, whatever their class, each in its own variation
    let r = rig.read(1, "20 00 06");
    let got: Vec<(u8, u8, PointValue)> = r.measurements.iter().map(|m| (m.group, m.variation, m.value)).collect();
    assert_eq!(got, vec![(32, 7, PointValue::Float(20.0))]);
    assert!(r.con);
    rig.ask(&hex("C1 00"));
    // the others are still there
    assert_eq!(rig.session.event_counts().0, 2);
    let r = rig.read(2, "02 00 06 16 00 06");
    assert_eq!(r.measurements.iter().map(|m| m.group).collect::<Vec<_>>(), vec![2, 22]);
    rig.ask(&hex("C2 00"));
    assert_eq!(rig.session.event_counts().0, 0);
    // g32v3: the master asks for 32-bit values with time
    rig.change("Level", Value::Float(21.0), T0 + 4);
    let r = rig.read(3, "20 03 06");
    assert_eq!(
        (r.measurements[0].group, r.measurements[0].variation, r.measurements[0].value),
        (32, 3, PointValue::Int(21))
    );
    assert_eq!(r.measurements[0].time.unwrap().ms, T0 as u64 + 4);
    // a variation the type has no event in
    assert!(rig.read(4, "02 03 06").iin.object_unknown());
    assert!(rig.read(5, "20 09 06").iin.object_unknown());
}

#[test]
fn a_count_limits_the_events_read() {
    let mut rig = Rig::new();
    for n in 0..5 {
        rig.change("Run", Value::Bool(n % 2 == 1), T0 + n);
    }
    // class 1, at most two
    let r = rig.read(1, "3C 02 07 02");
    assert_eq!(r.measurements.len(), 2);
    assert_eq!(r.measurements[0].time.unwrap().ms, T0 as u64);
    rig.ask(&hex("C1 00"));
    let r = rig.read(2, "3C 02 06");
    assert_eq!(r.measurements.len(), 3, "the rest");
}

#[test]
fn a_long_response_is_sent_in_fragments_each_confirmed_before_the_next() {
    // 300 analog points, 249-byte fragments
    let entries: Vec<serde_json::Value> = (0..300)
        .map(|i| serde_json::json!({"tag": "SITE.PLC.Temp", "type": "analog_input", "index": i, "variation": 1, "class": 0}))
        .collect();
    let cfg = SessionConfig { max_fragment: 249, ..SessionConfig::default() };
    let mut rig = Rig::with(map(serde_json::Value::Array(entries)), cfg);
    let h = rig.ask(&hex("C5 01 3C 01 06"));
    let first = h.response.unwrap();
    assert!(first.len() <= 249);
    let r = parse_response(&first).unwrap();
    assert!((r.fir, r.fin, r.con, r.seq) == (true, false, true, 5), "the first fragment asks for a confirm");
    let mut indices: Vec<u32> = r.measurements.iter().map(|m| m.index).collect();
    let mut seq = 5u8;
    let mut count = 1;
    loop {
        // nothing else is sent until the master confirms
        assert!(rig.session.deadline().is_some());
        let confirm = [0xC0 | seq, 0x00];
        let h = rig.ask(&confirm);
        assert_eq!(h.kind, Kind::Confirm);
        let Some(bytes) = h.response else { break };
        assert!(bytes.len() <= 249);
        let r = parse_response(&bytes).unwrap();
        count += 1;
        seq = (seq + 1) & 0x0F;
        assert_eq!(
            (r.fir, r.seq),
            (false, seq),
            "the next fragment continues the response with the next sequence number"
        );
        indices.extend(r.measurements.iter().map(|m| m.index));
        if r.fin {
            assert!(!r.con, "the last fragment, without events, needs no confirm");
            break;
        }
        assert!(r.con);
    }
    assert!(count > 3, "{count}");
    assert_eq!(indices, (0..300).collect::<Vec<u32>>(), "every point once, in order");
    assert!(rig.session.deadline().is_none());
}

#[test]
fn a_new_request_abandons_the_unfinished_response_and_its_events_are_offered_again() {
    let entries: Vec<serde_json::Value> = (0..60)
        .map(
            |i| serde_json::json!({"tag": "SITE.PLC.Count", "type": "counter", "index": i, "variation": 1, "class": 3}),
        )
        .collect();
    let cfg = SessionConfig { max_fragment: 249, ..SessionConfig::default() };
    let mut rig = Rig::with(map(serde_json::Value::Array(entries)), cfg);
    rig.change("Count", Value::Int(100), T0 + 1);
    assert_eq!(rig.session.event_counts().0, 60, "one event per point the tag feeds");
    let h = rig.ask(&hex("C1 01 3C 04 06"));
    let r = parse_response(&h.response.unwrap()).unwrap();
    assert!(!r.fin && r.con);
    let first = r.measurements.len();
    assert!(first > 0 && first < 60);
    // confirm the first fragment: its events are gone, the next fragment is sent
    let next = rig.ask(&hex("C1 00")).response.unwrap();
    let second = parse_response(&next).unwrap().measurements.len();
    assert_eq!(rig.session.event_counts().0, 60 - first);
    // the master starts over instead of confirming the second fragment
    let again = rig.ask(&hex("C3 01 3C 04 06")).response.unwrap();
    let r = parse_response(&again).unwrap();
    assert_eq!(r.seq, 3);
    assert!(second > 0);
    assert_eq!(rig.session.event_counts().0, 60 - first, "the second fragment's events were not lost");
    let mut seen = r.measurements.len();
    let mut seq = 3u8;
    let mut last = r;
    while !last.fin {
        let bytes = rig.ask(&[0xC0 | seq, 0x00]).response.unwrap();
        seq = (seq + 1) & 0x0F;
        last = parse_response(&bytes).unwrap();
        seen += last.measurements.len();
    }
    rig.ask(&[0xC0 | seq, 0x00]);
    assert_eq!(seen, 60 - first);
    assert_eq!(rig.session.event_counts().0, 0);
}

#[test]
fn what_is_not_a_request_is_ignored() {
    let mut rig = Rig::new();
    for bytes in
        [vec![], vec![0xC0], hex("C0 81 00 00"), hex("40 01 3C 01 06"), hex("80 01 3C 01 06"), hex("D0 01 3C 01 06")]
    {
        let h = rig.ask(&bytes);
        assert!(h.response.is_none() && matches!(h.kind, Kind::Ignored(_)), "{bytes:02X?}");
    }
    // a confirm of nothing
    assert!(matches!(rig.ask(&hex("C0 00")).kind, Kind::Ignored(_)));
}

#[test]
fn only_a_tag_in_the_map_makes_events_and_a_point_may_be_fed_by_a_tag_twice() {
    let map = map(serde_json::json!([
        {"tag": "SITE.PLC.Run", "type": "binary_input", "index": 0},
        {"tag": "SITE.PLC.Run", "type": "counter", "index": 4}
    ]));
    let mut rig = Rig::with(map, SessionConfig::default());
    rig.change("Alarm", Value::Bool(true), T0);
    assert_eq!(rig.session.event_counts().0, 0, "Alarm is not mapped");
    rig.change("Run", Value::Bool(false), T0);
    assert_eq!(rig.session.event_counts().0, 2, "one tag, two points");
}

// --- unsolicited responses (dnp3_server.unsolicited) ----------------------------------------------------------------

fn unsol_cfg() -> SessionConfig {
    SessionConfig { unsolicited: true, ..SessionConfig::default() }
}

fn unsol_rig() -> Rig {
    Rig::with(base_map(), unsol_cfg())
}

/// ENABLE or DISABLE_UNSOLICITED of the classes in `classes` ("3C 02 06" is class 1).
fn unsolicited_request(rig: &mut Rig, f: u8, objects: &str) -> Handled {
    let mut request = vec![0xC0, f];
    request.extend(hex(objects));
    rig.ask(&request)
}

fn confirm_unsolicited(rig: &mut Rig, seq: u8) -> Handled {
    // CONFIRM with FIR, FIN and UNS set
    rig.ask(&[0xD0 | seq, function::CONFIRM])
}

#[test]
fn a_master_that_enables_a_class_gets_its_events_without_polling_and_must_confirm_them() {
    let mut rig = unsol_rig();
    let h = unsolicited_request(&mut rig, function::ENABLE_UNSOLICITED, "3C 03 06"); // class 2: the Alarm point
    assert_eq!(h.kind, Kind::UnsolicitedControl);
    let r = parse_response(&h.response.unwrap()).unwrap();
    assert!(!r.uns && !r.iin.no_func_code() && !r.iin.parameter_error(), "an ordinary response with the IIN");
    assert!(rig.session.poll_unsolicited(rig.now).is_none(), "no event yet: nothing is sent");

    rig.change("Alarm", Value::Bool(true), T0 + 1);
    rig.change("Temp", Value::Int(5), T0 + 2); // class 1: not enabled
    let bytes = rig.session.poll_unsolicited(rig.now).expect("an unsolicited response");
    let r = parse_response(&bytes).unwrap();
    assert_eq!((r.fir, r.fin, r.con, r.uns, r.function), (true, true, true, true, 0x82));
    assert_eq!(r.seq, 0);
    assert_eq!(r.measurements.len(), 1, "only the class that was enabled: {:?}", r.measurements);
    let m = &r.measurements[0];
    assert_eq!((m.kind, m.index, m.event), (PointKind::BinaryInput, 1, true));
    assert!(r.iin.class_events(1), "IIN1.1 still says that class 1 has events: the master did not enable it");

    // nothing more until the master confirms
    rig.change("Alarm", Value::Bool(false), T0 + 3);
    assert!(rig.session.poll_unsolicited(rig.now).is_none(), "one unsolicited response in flight at a time");
    let h = confirm_unsolicited(&mut rig, 0);
    assert_eq!(h.kind, Kind::Confirm);
    assert!(h.response.is_none());
    let next = parse_response(&rig.session.poll_unsolicited(rig.now).expect("the next event")).unwrap();
    assert_eq!(next.seq, 1, "the unsolicited sequence number counts on, apart from the master's");
    assert_eq!(rig.session.unsolicited_totals(), (2, 1, 0));
    assert_eq!(rig.session.event_totals().1, 1, "the first event was confirmed");
}

#[test]
fn an_unconfirmed_unsolicited_response_is_offered_again_after_the_confirm_timeout() {
    let mut rig = unsol_rig();
    unsolicited_request(&mut rig, function::ENABLE_UNSOLICITED, "3C 02 06 3C 03 06 3C 04 06");
    rig.change("Alarm", Value::Bool(true), T0 + 1);
    let first = parse_response(&rig.session.poll_unsolicited(rig.now).unwrap()).unwrap();
    let deadline = rig.session.deadline().expect("it waits for the confirm");
    assert_eq!(deadline, rig.now + Duration::from_secs(10));

    // the master is silent: the events go back, and are not sent again at once
    assert!(rig.session.on_timeout(deadline));
    assert_eq!(rig.session.unsolicited_totals(), (1, 0, 1));
    assert_eq!(rig.session.event_counts().0, 1, "the event is in the buffer again");
    assert!(rig.session.poll_unsolicited(deadline).is_none(), "the retry waits one more confirm timeout");
    let retry_at = rig.session.deadline().expect("the retry time is a deadline too");
    assert_eq!(retry_at, deadline + Duration::from_secs(10));
    assert!(!rig.session.on_timeout(retry_at), "reaching the retry time is no missed confirm");
    let again = parse_response(&rig.session.poll_unsolicited(retry_at).expect("offered again")).unwrap();
    assert_eq!(again.measurements.len(), first.measurements.len());
    assert_eq!(again.seq, 1);
    assert_eq!(rig.session.deadline(), Some(retry_at + Duration::from_secs(10)), "and waits for the confirm again");
}

#[test]
fn a_confirm_of_another_sequence_number_does_not_release_the_events() {
    let mut rig = unsol_rig();
    unsolicited_request(&mut rig, function::ENABLE_UNSOLICITED, "3C 03 06");
    rig.change("Alarm", Value::Bool(true), T0 + 1);
    rig.session.poll_unsolicited(rig.now).unwrap();
    let h = confirm_unsolicited(&mut rig, 7);
    assert!(matches!(h.kind, Kind::Ignored(_)), "{:?}", h.kind);
    assert_eq!(rig.session.unsolicited_totals().1, 0);
    assert!(rig.session.deadline().is_some(), "still waiting for the right one");
    assert_eq!(confirm_unsolicited(&mut rig, 0).kind, Kind::Confirm);
    assert!(rig.session.deadline().is_none());
}

#[test]
fn disable_switches_a_class_off_and_a_poll_still_reads_the_events() {
    let mut rig = unsol_rig();
    unsolicited_request(&mut rig, function::ENABLE_UNSOLICITED, "3C 02 06 3C 03 06 3C 04 06");
    assert_eq!(rig.session.unsolicited_classes(), 0b1110);
    unsolicited_request(&mut rig, function::DISABLE_UNSOLICITED, "3C 03 06");
    assert_eq!(rig.session.unsolicited_classes(), 0b1010);
    rig.change("Alarm", Value::Bool(true), T0 + 1); // class 2, now disabled
    assert!(rig.session.poll_unsolicited(rig.now).is_none());
    let r = rig.read(1, "3C 03 06");
    assert_eq!(r.measurements.len(), 1, "the event waits for a poll");
}

#[test]
fn the_events_of_an_unsolicited_response_in_flight_are_not_given_to_a_poll_and_a_waiting_poll_holds_unsolicited_back() {
    let mut rig = unsol_rig();
    unsolicited_request(&mut rig, function::ENABLE_UNSOLICITED, "3C 03 06");
    rig.change("Alarm", Value::Bool(true), T0 + 1);
    rig.session.poll_unsolicited(rig.now).unwrap();
    let r = rig.read(1, "3C 03 06");
    assert!(r.measurements.is_empty(), "the event is the unsolicited response's until it is confirmed or missed");
    confirm_unsolicited(&mut rig, 0);

    // a solicited response that needs a CONFIRM: no unsolicited response until it is confirmed (or missed)
    rig.change("Alarm", Value::Bool(false), T0 + 2);
    rig.change("Temp", Value::Int(6), T0 + 3); // class 1, not enabled: a poll can read it
    let r = rig.read(2, "3C 02 06");
    assert!(r.con && r.measurements.len() == 1, "the poll carries the class 1 event and asks for a confirm");
    assert!(rig.session.poll_unsolicited(rig.now).is_none(), "a solicited response waits for its confirm");
    assert_eq!(rig.ask(&[0xC2, function::CONFIRM]).kind, Kind::Confirm);
    assert!(rig.session.poll_unsolicited(rig.now).is_some(), "and now the class 2 event goes");
}

#[test]
fn enable_with_anything_but_a_class_is_refused_whole() {
    let mut rig = unsol_rig();
    // class 0 (g60v1), a range of a class, another object, and a request with no objects
    for (objects, want) in [
        ("3C 01 06", "parameter"),
        ("3C 02 00 00 00", "parameter"),
        ("01 02 06", "unknown"),
        ("", "parameter"),
        ("3C 02 06 01 02 06", "unknown"),
    ] {
        let h = unsolicited_request(&mut rig, function::ENABLE_UNSOLICITED, objects);
        assert_eq!(h.kind, Kind::Refused(function::ENABLE_UNSOLICITED), "{objects:?}");
        let r = parse_response(&h.response.unwrap()).unwrap();
        match want {
            "parameter" => assert!(r.iin.parameter_error(), "{objects:?}"),
            _ => assert!(r.iin.object_unknown(), "{objects:?}"),
        }
    }
    assert_eq!(rig.session.unsolicited_classes(), 0, "nothing was switched");
}

#[test]
fn without_the_setting_enable_is_refused_and_nothing_is_sent() {
    let mut rig = Rig::new(); // unsolicited: false
    let h = unsolicited_request(&mut rig, function::ENABLE_UNSOLICITED, "3C 03 06");
    assert_eq!(h.kind, Kind::Refused(function::ENABLE_UNSOLICITED));
    rig.change("Alarm", Value::Bool(true), T0 + 1);
    assert!(rig.session.poll_unsolicited(rig.now).is_none());
}
