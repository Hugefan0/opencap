//! The driver against the testkit's DNP3 outstation, over whichever transport the caller names (`tests/outstation.rs` runs it
//! over TCP, UDP and a serial line, D-773): every point type, flags and times, events,
//! multi-fragment responses, unsolicited reports, link requests, restarts, overflow, faults, browse, and that
//! nothing but READ, CONFIRM and (when asked for) ENABLE_UNSOLICITED ever reaches the outstation.

use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value as Json};

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::{BlockRef, BrowseRequest, Driver, DriverError, ReadResult};
use opentag_core::value::{now_utc, Quality, TagValue, Value};
use opentag_driver_dnp3::DnpDriver;
use opentag_testkit::dnp3::{Transport, Type, COMM_LOST, ONLINE, OVER_RANGE, REMOTE_FORCED, RESTART};
use opentag_testkit::wait::eventually;
use opentag_testkit::Dnp3Outstation;

const T0_MS: u64 = 1_767_323_045_678; // 2026-01-02 03:04:05.678 UTC

fn t(ms: u64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms as i64).unwrap()
}

/// An outstation without points.
pub async fn bare(over: Transport) -> Dnp3Outstation {
    let o = match over {
        Transport::Tcp => Dnp3Outstation::start(4, 3).await,
        Transport::Udp => Dnp3Outstation::start_udp(4, 3).await,
        #[cfg(unix)]
        Transport::Serial => Dnp3Outstation::start_serial(4, 3).await,
        #[cfg(not(unix))]
        Transport::Serial => panic!("there are no pseudo terminals here"),
    };
    o.unwrap()
}

pub async fn outstation(over: Transport) -> Dnp3Outstation {
    let o = bare(over).await;
    o.set(Type::Binary, 0, 1.0, ONLINE);
    o.set(Type::Binary, 1, 1.0, ONLINE | COMM_LOST);
    o.set(Type::Binary, 2, 0.0, RESTART);
    o.set(Type::DoubleBit, 0, 2.0, ONLINE);
    o.set(Type::BinaryOutput, 0, 1.0, ONLINE);
    o.set(Type::Counter, 0, 4_000_000_000.0, ONLINE);
    o.set(Type::FrozenCounter, 0, 77.0, ONLINE);
    o.set(Type::Analog, 0, 250.0, ONLINE);
    o.set(Type::Analog, 1, 12.5, ONLINE);
    o.configure(Type::Analog, 1, 5, 7, 2);
    o.set(Type::Analog, 2, 99.0, ONLINE | OVER_RANGE);
    o.set(Type::Analog, 3, -5.0, ONLINE | REMOTE_FORCED);
    o.set(Type::AnalogOutput, 7, 42.0, ONLINE);
    o
}

pub fn device(o: &Dnp3Outstation, params: Json) -> Device {
    let mut d = Device::new("SITE/RTU", "SITE", "RTU", "dnp3", o.host(), i64::from(o.port()), vec![]);
    d.timeout_ms = 1500;
    d.params = params.as_object().unwrap().clone();
    if o.transport() != Transport::Tcp {
        d.params.insert("transport".into(), json!(o.transport().as_str())); // tcp is the default
    }
    d
}

pub fn driver(o: &Dnp3Outstation, params: Json) -> DnpDriver {
    DnpDriver::new(&device(o, params)).unwrap()
}

pub fn plan(drv: &DnpDriver, tags: &[(&str, &str, DType)]) -> BlockRef {
    let tags: Vec<Tag> = tags.iter().map(|(n, a, d)| Tag::new(n, a, *d)).collect();
    let refs: Vec<&Tag> = tags.iter().collect();
    let p = drv.plan(&refs);
    assert!(p.invalid.is_empty(), "{:?}", p.invalid);
    assert_eq!(p.blocks.len(), 1);
    p.blocks[0].clone()
}

pub async fn connected(o: &Dnp3Outstation, params: Json) -> DnpDriver {
    let mut d = driver(o, params);
    d.connect().await.unwrap();
    d
}

pub async fn read(d: &mut DnpDriver, block: &BlockRef) -> std::collections::HashMap<String, TagValue> {
    d.read(block.as_ref()).await.unwrap()
}

/// Read until `done` accepts the values (an event or report that is still on its way).
async fn read_until(
    d: &mut DnpDriver,
    block: &BlockRef,
    what: &str,
    done: impl Fn(&std::collections::HashMap<String, TagValue>) -> bool,
) -> std::collections::HashMap<String, TagValue> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let v = read(d, block).await;
        if done(&v) {
            return v;
        }
        assert!(tokio::time::Instant::now() < deadline, "{what}: {v:?}");
        tokio::task::yield_now().await;
    }
}

const ALL: &[(&str, &str, DType)] = &[
    ("bi", "BI:0", DType::Bool),
    ("bi_lost", "BI:1", DType::Bool),
    ("bi_new", "BI:2", DType::Bool),
    ("dbi", "DBI:0", DType::Uint16),
    ("dbi_bool", "DBI:0", DType::Bool),
    ("bo", "BO:0", DType::Bool),
    ("cnt", "CNT:0", DType::Uint32),
    ("cnt16", "CNT:0", DType::Int16),
    ("fcnt", "FCNT:0", DType::Uint64),
    ("ai", "AI:0", DType::Int32),
    ("ai_f", "AI:1", DType::Float32),
    ("ai_frac", "AI:1", DType::Int32),
    ("ai_over", "AI:2", DType::Float64),
    ("ai_forced", "AI:3", DType::Float64),
    ("ai_forced_flag", "AI:3.REMOTE_FORCED", DType::Bool),
    ("over_flags", "AI:2.FLAGS", DType::Uint16),
    ("bi_flags", "1.2.0.Value", DType::Uint16),
    ("ao", "40.0.7.Value", DType::Float32),
    ("missing", "AI:500", DType::Float64),
];

fn value(v: &std::collections::HashMap<String, TagValue>, name: &str) -> (Quality, Option<Value>) {
    let t = &v[name];
    (t.quality, t.value.clone())
}

pub async fn every_point_type_reads_with_its_flags_as_quality(over: Transport) {
    let o = outstation(over).await;
    let mut d = connected(&o, json!({})).await;
    let block = plan(&d, ALL);
    let before = now_utc();
    let v = read(&mut d, &block).await;
    let good = |x: Value| (Quality::Good, Some(x));
    assert_eq!(value(&v, "bi"), good(Value::Bool(true)));
    assert_eq!(value(&v, "bi_lost"), (Quality::BadComm, None));
    assert_eq!(value(&v, "bi_new"), (Quality::Stale, None));
    assert_eq!(value(&v, "dbi"), good(Value::Int(2)));
    assert_eq!(value(&v, "dbi_bool"), good(Value::Bool(true)));
    assert_eq!(value(&v, "bo"), good(Value::Bool(true)));
    assert_eq!(value(&v, "cnt"), good(Value::Int(4_000_000_000)));
    assert_eq!(value(&v, "cnt16"), (Quality::BadDecode, None), "out of range");
    assert_eq!(value(&v, "fcnt"), good(Value::Int(77)));
    assert_eq!(value(&v, "ai"), good(Value::Int(250)));
    assert_eq!(value(&v, "ai_f"), good(Value::Float(12.5)));
    assert_eq!(value(&v, "ai_frac"), (Quality::BadDecode, None), "12.5 is not an integer");
    assert_eq!(value(&v, "ai_over"), (Quality::BadDecode, None), "OVER_RANGE");
    assert_eq!(value(&v, "ai_forced"), good(Value::Float(-5.0)), "forced is the current value");
    assert_eq!(value(&v, "ai_forced_flag"), good(Value::Bool(true)));
    assert_eq!(value(&v, "over_flags"), good(Value::Int(i64::from(ONLINE | OVER_RANGE))));
    assert_eq!(value(&v, "bi_flags"), good(Value::Int(0x81)), "flags with the state bit");
    assert_eq!(value(&v, "ao"), good(Value::Float(42.0)));
    assert_eq!(value(&v, "missing"), (Quality::BadConfig, None), "never reported");
    // static data is stamped on arrival (ADR-0006)
    assert!(v["bi"].source_ts.unwrap() >= before - chrono::Duration::seconds(5));
    let seen = o.seen();
    assert_eq!(seen.reads, vec![vec![(60, 2), (60, 3), (60, 4), (60, 1)]], "the integrity poll: classes 1 2 3 then 0");
    assert_eq!(seen.forbidden, Vec::<u8>::new());
    assert_eq!(seen.functions.keys().copied().collect::<Vec<_>>(), vec![0x01], "READ only: nothing to confirm");
}

pub async fn events_bring_the_device_time_are_confirmed_and_are_not_sent_twice(over: Transport) {
    let o = outstation(over).await;
    let mut d = connected(&o, json!({})).await;
    let block = plan(
        &d,
        &[
            ("bi", "BI:0", DType::Bool),
            ("ai", "AI:1", DType::Float64),
            ("when", "AI:1.TIME", DType::String),
            ("when_ms", "1.0.0.Timestamp", DType::Int64),
            ("when_date", "AI:1.TIME", DType::Date),
            ("ai_i8", "AI:1", DType::Int8),
            ("bi_u8", "BI:0", DType::Uint8),
        ],
    );
    let first = read(&mut d, &block).await;
    assert_eq!(first["when"].quality, Quality::Stale, "no event yet: no time");
    o.change(Type::Binary, 0, 0.0, ONLINE, T0_MS);
    o.change(Type::Analog, 1, 13.25, ONLINE, T0_MS + 1);
    o.change(Type::Analog, 1, 14.5, ONLINE, T0_MS + 2);
    assert_eq!(o.pending_events(), 3);
    let v = read(&mut d, &block).await;
    assert_eq!((v["bi"].value.clone(), v["bi"].source_ts), (Some(Value::Bool(false)), Some(t(T0_MS))));
    assert_eq!((v["ai"].value.clone(), v["ai"].source_ts), (Some(Value::Float(14.5)), Some(t(T0_MS + 2))));
    assert_eq!(v["when"].value, Some(Value::Str("2026-01-02T03:04:05.680Z".into())));
    assert_eq!(v["when_ms"].value, Some(Value::Int(T0_MS as i64)));
    assert_eq!(v["when_date"].value, Some(Value::Str("2026-01-02T03:04:05.680Z".into())), "a date tag (D-470)");
    assert_eq!(v["ai_i8"].quality, Quality::BadDecode, "14.5 is not a whole number");
    assert_eq!(v["bi_u8"].value, Some(Value::Int(0)));
    eventually("the events are confirmed", 5, || o.pending_events() == 0).await;
    let seen = o.seen();
    assert_eq!(seen.reads[1], vec![(60, 2), (60, 3), (60, 4)], "an event poll");
    assert_eq!(seen.functions[&0x00], 1, "one CONFIRM");
    // an unchanged static report keeps the event's time
    d.station().lock().unwrap().need_integrity = true;
    let again = read(&mut d, &block).await;
    assert_eq!(again["bi"].source_ts, Some(t(T0_MS)));
    assert_eq!(again["ai"].source_ts, Some(t(T0_MS + 2)));
    assert_eq!(o.seen().reads[2].len(), 4);
}

pub async fn relative_times_and_an_unsynchronised_clock(over: Transport) {
    let o = outstation(over).await;
    o.configure(Type::Binary, 0, 2, 3, 1); // g2v3: relative to a common time of occurrence
    o.configure(Type::DoubleBit, 0, 2, 3, 3);
    let mut d = connected(&o, json!({})).await;
    let tags = [("bi", "BI:0", DType::Bool), ("dbi", "DBI:0", DType::Uint16), ("t", "BI:0.TIME", DType::Int64)];
    let block = plan(&d, &tags);
    read(&mut d, &block).await;
    o.change(Type::Binary, 0, 0.0, ONLINE, T0_MS);
    o.change(Type::DoubleBit, 0, 1.0, ONLINE, T0_MS + 40);
    let v = read(&mut d, &block).await;
    assert_eq!(v["bi"].source_ts, Some(t(T0_MS)));
    assert_eq!((v["dbi"].value.clone(), v["dbi"].source_ts), (Some(Value::Int(1)), Some(t(T0_MS + 40))));
    // g51v2: the outstation says its time base is not synchronised
    o.set_behaviour(|b| b.unsynchronised_cto = true);
    let before = now_utc();
    o.change(Type::Binary, 0, 1.0, ONLINE, T0_MS + 100);
    let v = read(&mut d, &block).await;
    assert!(v["bi"].source_ts.unwrap() >= before - chrono::Duration::seconds(5), "the arrival time");
    assert_eq!(v["t"].value, Some(Value::Int(T0_MS as i64 + 100)), "the reported time stays readable");
    assert_eq!(d.station().lock().unwrap().counters.device_time_rejected, 1);
}

pub async fn device_time_never_and_need_time_use_the_arrival_time(over: Transport) {
    for (params, need_time, device_time) in [
        (json!({"device_time": "never"}), false, false),
        (json!({}), true, false),
        (json!({"device_time": "always"}), true, true),
    ] {
        let o = outstation(over).await;
        o.set_behaviour(|b| b.need_time = need_time);
        let mut d = connected(&o, params.clone()).await;
        let block = plan(&d, &[("bi", "BI:0", DType::Bool)]);
        read(&mut d, &block).await;
        o.change(Type::Binary, 0, 0.0, ONLINE, T0_MS);
        let v = read(&mut d, &block).await;
        assert_eq!(v["bi"].source_ts == Some(t(T0_MS)), device_time, "{params} need_time={need_time}");
        // NEED_TIME never makes the master set the clock
        assert_eq!(o.seen().forbidden, Vec::<u8>::new());
    }
}

pub async fn a_response_in_many_fragments_is_confirmed_one_by_one(over: Transport) {
    let o = bare(over).await;
    for i in 0..200 {
        o.set(Type::Analog, i, f64::from(i) * 10.0, ONLINE);
    }
    o.set_behaviour(|b| b.fragment = 300);
    let mut d = connected(&o, json!({})).await;
    let tags = [("first", "AI:0", DType::Int32), ("last", "AI:199", DType::Int32)];
    let block = plan(&d, &tags);
    let v = read(&mut d, &block).await;
    assert_eq!(v["last"].value, Some(Value::Int(1990)));
    assert_eq!(d.station().lock().unwrap().len(), 200);
    let confirms = o.seen().functions[&0x00];
    assert!(confirms >= 3, "{confirms} confirms");
    // many events too, in many fragments
    for i in 0..60 {
        o.change(Type::Analog, i, -1.0, ONLINE, T0_MS + u64::from(i));
    }
    let v = read(&mut d, &block).await;
    assert_eq!(v["first"].value, Some(Value::Int(-1)));
    eventually("all events confirmed", 5, || o.pending_events() == 0).await;
    assert_eq!(d.station().lock().unwrap().counters.events, 60);
}

pub async fn replies_cut_into_single_bytes_and_confirmed_link_data_work(over: Transport) {
    let o = outstation(over).await;
    o.set_behaviour(|b| {
        b.split = true;
        b.confirmed_link = true;
    });
    let mut d = connected(&o, json!({})).await;
    let block = plan(&d, &[("cnt", "CNT:0", DType::Uint32)]);
    assert_eq!(read(&mut d, &block).await["cnt"].value, Some(Value::Int(4_000_000_000)));
    eventually("RESET_LINK_STATES and the user data are acknowledged", 5, || o.seen().link_acks >= 2).await;
    o.request_link_status();
    eventually("LINK_STATUS", 5, || o.seen().link_status_replies == 1).await;
}

pub async fn unsolicited_reports_are_confirmed_and_read_at_the_next_scan(over: Transport) {
    let o = outstation(over).await;
    let mut d = connected(&o, json!({})).await;
    assert!(!o.seen().functions.contains_key(&0x14), "unsolicited reporting is off by default");
    let block = plan(&d, &[("bi", "BI:0", DType::Bool)]);
    read(&mut d, &block).await;
    o.change(Type::Binary, 0, 0.0, ONLINE, T0_MS);
    o.send_unsolicited();
    // confirmed between two scans, by the connection itself
    eventually("confirmed", 5, || o.seen().unsolicited_confirms == 1).await;
    assert_eq!(o.pending_events(), 0);
    let v = read(&mut d, &block).await;
    assert_eq!((v["bi"].value.clone(), v["bi"].source_ts), (Some(Value::Bool(false)), Some(t(T0_MS))));
    assert_eq!(d.station().lock().unwrap().counters.unsolicited_responses, 1);
}

pub async fn unsolicited_reporting_is_asked_for_only_when_set(over: Transport) {
    let o = outstation(over).await;
    let mut d = connected(&o, json!({"unsolicited": true, "class2_events": false})).await;
    let block = plan(&d, &[("bi", "BI:0", DType::Bool)]);
    read(&mut d, &block).await;
    read(&mut d, &block).await;
    let seen = o.seen();
    assert_eq!(seen.functions[&0x14], 1);
    assert_eq!(seen.reads.last().unwrap(), &vec![(60, 2), (60, 4)], "only the selected classes are polled");
    assert_eq!(seen.forbidden, Vec::<u8>::new());
    // an outstation that refuses it is still polled
    let o = outstation(over).await;
    o.set_behaviour(|b| b.refuse_unsolicited = true);
    let mut d = connected(&o, json!({"unsolicited": true})).await;
    let block = plan(&d, &[("bi", "BI:0", DType::Bool)]);
    assert_eq!(read(&mut d, &block).await["bi"].quality, Quality::Good);
}

pub async fn without_event_classes_every_scan_reads_the_static_data(over: Transport) {
    let o = outstation(over).await;
    let mut d = connected(&o, json!({"class1_events": false, "class2_events": false, "class3_events": false})).await;
    let block = plan(&d, &[("ai", "AI:0", DType::Int32)]);
    read(&mut d, &block).await;
    o.set(Type::Analog, 0, 7.0, ONLINE);
    assert_eq!(read(&mut d, &block).await["ai"].value, Some(Value::Int(7)));
    assert_eq!(o.seen().reads[1], vec![(60, 1)]);
}

pub async fn an_analog_variation_asks_for_decimals_and_is_dropped_when_refused(over: Transport) {
    let o = outstation(over).await;
    // AI:0 reports g30v1 (int32) by default: 250.75 would arrive as 250
    o.set(Type::Analog, 0, 250.75, ONLINE);
    let mut d = connected(&o, json!({"analog_variation": 5})).await;
    let block = plan(&d, &[("ai", "AI:0", DType::Float32)]);
    assert_eq!(read(&mut d, &block).await["ai"].value, Some(Value::Float(250.75)));
    assert_eq!(o.seen().reads[0].last(), Some(&(30, 5)));
    let o = outstation(over).await;
    o.set_behaviour(|b| b.refuse_analog_variation = Some(6));
    let mut d = connected(&o, json!({"analog_variation": 6, "integrity_interval_s": 0})).await;
    d.station().lock().unwrap().need_integrity = true;
    let block = plan(&d, &[("ai", "AI:0", DType::Float64)]);
    read(&mut d, &block).await;
    read(&mut d, &block).await; // consumes the fresh integrity poll of connect, then polls again
    d.station().lock().unwrap().need_integrity = true;
    assert_eq!(read(&mut d, &block).await["ai"].value, Some(Value::Float(250.0)));
    assert_eq!(o.seen().reads.last().unwrap().len(), 4, "g30v6 is no longer asked for");
}

pub async fn an_event_buffer_overflow_calls_for_an_integrity_poll(over: Transport) {
    let o = outstation(over).await;
    let mut d = connected(&o, json!({})).await;
    let block = plan(&d, &[("ai", "AI:0", DType::Int32)]);
    read(&mut d, &block).await;
    o.set_event_limit(3);
    for i in 0..10 {
        o.change(Type::Analog, 0, f64::from(i), ONLINE, T0_MS + i as u64);
    }
    read(&mut d, &block).await; // the event poll sees IIN2.3
    {
        let station = d.station();
        let station = station.lock().unwrap();
        assert_eq!(station.counters.event_buffer_overflows, 1);
        assert!(station.need_integrity);
    }
    assert_eq!(read(&mut d, &block).await["ai"].value, Some(Value::Int(9)));
    assert_eq!(o.seen().reads.last().unwrap().len(), 4, "an integrity poll");
    let identity = d.identity().await;
    assert_eq!(identity["event_buffer_overflows"], json!(1));
}

pub async fn a_restart_indication_calls_for_an_integrity_poll_and_is_not_cleared(over: Transport) {
    let o = outstation(over).await;
    o.set_restart_indication(false);
    let mut d = connected(&o, json!({})).await;
    let block = plan(&d, &[("bi", "BI:0", DType::Bool)]);
    read(&mut d, &block).await;
    o.set_restart_indication(true);
    read(&mut d, &block).await; // an event poll sees IIN1.7
    read(&mut d, &block).await; // so this is an integrity poll
    read(&mut d, &block).await; // and the bit staying set does not repeat it
    let lengths: Vec<usize> = o.seen().reads.iter().map(Vec::len).collect();
    assert_eq!(lengths, vec![4, 3, 4, 3]);
    assert_eq!(o.seen().forbidden, Vec::<u8>::new(), "no WRITE to clear the bit");
    if over != Transport::Tcp {
        return; // there is no connection that a restart could drop
    }
    // a restart that drops the connection: reconnect, integrity poll
    o.restart();
    eventually("the connection ends", 5, || !d.connected()).await;
    assert!(matches!(d.read(block.as_ref()).await, Err(DriverError::ConnectionLost(_))));
    d.connect().await.unwrap();
    assert_eq!(read(&mut d, &block).await["bi"].quality, Quality::Good);
    assert_eq!(o.seen().connections, 2);
}

pub async fn the_integrity_interval_repeats_the_integrity_poll(over: Transport) {
    let o = outstation(over).await;
    let mut d = connected(&o, json!({"integrity_interval_s": 1})).await;
    let block = plan(&d, &[("bi", "BI:0", DType::Bool)]);
    read(&mut d, &block).await;
    read(&mut d, &block).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    read(&mut d, &block).await;
    let lengths: Vec<usize> = o.seen().reads.iter().map(Vec::len).collect();
    assert_eq!(lengths, vec![4, 3, 4]);
}

pub fn comm(r: ReadResult) -> String {
    match r {
        Err(DriverError::Comm(e)) => e,
        other => panic!("expected CommError, got {other:?}"),
    }
}

pub async fn faults_map_to_the_driver_errors(over: Transport) {
    let o = outstation(over).await;
    let mut d = driver(&o, json!({}));
    let block = plan(&d, &[("bi", "BI:0", DType::Bool)]);
    assert!(matches!(d.read(block.as_ref()).await, Err(DriverError::ConnectionLost(_))), "not connected");
    d.connect().await.unwrap();
    read(&mut d, &block).await;

    o.set_behaviour(|b| b.mute = true);
    let e = comm(d.read(block.as_ref()).await);
    assert!(e.contains("no reply") && e.contains("outstation 4"), "{e}");
    o.set_behaviour(|b| b.mute = false);
    assert_eq!(read(&mut d, &block).await["bi"].quality, Quality::Good, "the next scan recovers");

    o.set_behaviour(|b| b.corrupt_crc = true);
    comm(d.read(block.as_ref()).await);
    o.set_behaviour(|b| b.corrupt_crc = false);
    read(&mut d, &block).await;

    o.set_behaviour(|b| b.unknown_object = true);
    let e = comm(d.read(block.as_ref()).await);
    assert!(e.contains("g70v5"), "{e}");
    o.set_behaviour(|b| b.unknown_object = false);
    read(&mut d, &block).await;

    if over == Transport::Tcp {
        o.set_behaviour(|b| b.hang_up = true);
        assert!(matches!(d.read(block.as_ref()).await, Err(DriverError::ConnectionLost(_))));
        assert!(!d.connected());
        d.connect().await.unwrap();
        assert_eq!(read(&mut d, &block).await["bi"].quality, Quality::Good);
    }
    assert_eq!(o.seen().forbidden, Vec::<u8>::new());
}

/// A TCP connection that is open but dead (the outstation rebooted without closing it, a gateway lost its far side)
/// would otherwise time out for as long as TCP keeps it.
pub async fn two_requests_in_a_row_without_a_reply_give_up_the_connection(over: Transport) {
    let o = outstation(over).await;
    let mut device = device(&o, json!({}));
    device.timeout_ms = 500; // generous for a loaded CI runner
    let mut d = DnpDriver::new(&device).unwrap();
    d.connect().await.unwrap();
    let block = plan(&d, &[("bi", "BI:0", DType::Bool)]);
    read(&mut d, &block).await;
    o.set_behaviour(|b| b.mute = true);
    comm(d.read(block.as_ref()).await);
    assert!(d.connected(), "one lost reply keeps the connection");
    o.set_behaviour(|b| b.mute = false);
    read(&mut d, &block).await; // a reply in between starts the count again
    o.set_behaviour(|b| b.mute = true);
    comm(d.read(block.as_ref()).await);
    assert!(d.connected());
    comm(d.read(block.as_ref()).await);
    assert!(!d.connected(), "the second in a row closes it");
    o.set_behaviour(|b| b.mute = false);
    d.connect().await.unwrap();
    assert_eq!(read(&mut d, &block).await["bi"].quality, Quality::Good);
    let connections = if over == Transport::Serial { 1 } else { 2 }; // on a line there is nothing to count
    assert_eq!(o.seen().connections, connections);
}

/// The first scan is answered by the integrity poll of the connect only while that is recent.
pub async fn a_late_first_read_polls_again_instead_of_serving_the_connects_data(over: Transport) {
    let o = outstation(over).await;
    let mut device = device(&o, json!({}));
    device.timeout_ms = 500; // generous for a loaded CI runner
    let mut d = DnpDriver::new(&device).unwrap();
    d.connect().await.unwrap();
    let block = plan(&d, &[("ai", "AI:0", DType::Int32)]);
    o.change(Type::Analog, 0, 5.0, ONLINE, T0_MS);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(read(&mut d, &block).await["ai"].value, Some(Value::Int(5)));
    assert_eq!(o.seen().reads.len(), 2);
}

pub async fn a_wrong_address_or_nobody_listening_fails_the_connect(over: Transport) {
    let o = outstation(over).await;
    let mut d = driver(&o, json!({"outstation_address": 5}));
    match d.connect().await {
        Err(DriverError::ConnectionLost(e)) => assert!(e.contains("no reply") && e.contains("outstation 5"), "{e}"),
        other => panic!("{other:?}"),
    }
    assert!(!d.connected());
    assert!(d.identity().await.is_empty());
    let mut device = device(&o, json!({}));
    if over == Transport::Serial {
        device.host = "/dev/opentag-no-such-tty".into();
    } else {
        device.port = 1;
    }
    let mut d = DnpDriver::new(&device).unwrap();
    assert!(matches!(d.connect().await, Err(DriverError::ConnectionLost(_))));
}

pub async fn browse_lists_the_points_the_outstation_reports(over: Transport) {
    let o = outstation(over).await;
    let mut d = connected(&o, json!({})).await;
    let top = d.browse(&BrowseRequest::default()).await.unwrap();
    let names: Vec<&str> = top.nodes.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "Binary inputs",
            "Double-bit inputs",
            "Binary output status",
            "Counters",
            "Frozen counters",
            "Analog inputs",
            "Analog output status"
        ]
    );
    assert!(top.nodes.iter().all(|n| n.has_children));
    let analogs = d.browse(&BrowseRequest { parent: Some("AI".into()), ..Default::default() }).await.unwrap().nodes;
    let got: Vec<(&str, &str, DType)> =
        analogs.iter().map(|n| (n.name.as_str(), n.address.as_deref().unwrap(), n.dtype.unwrap())).collect();
    assert_eq!(got[..2], [("AI0", "AI:0", DType::Int32), ("AI1", "AI:1", DType::Float32)]);
    assert!(analogs[0].selectable());
    let all = d.browse(&BrowseRequest { depth: 2, ..Default::default() }).await.unwrap();
    assert_eq!(all.nodes.len(), 7 + 12);
    let few = d.browse(&BrowseRequest { depth: 2, limit: 3, parent: None }).await.unwrap();
    assert!(few.truncated);
    assert!(d.browse(&BrowseRequest { parent: Some("X".into()), ..Default::default() }).await.is_err());
    // every browsed tag plans and reads
    let tags: Vec<(String, String, DType)> = all
        .nodes
        .iter()
        .filter(|n| n.selectable())
        .map(|n| (n.name.clone(), n.address.clone().unwrap(), n.dtype.unwrap()))
        .collect();
    let refs: Vec<(&str, &str, DType)> = tags.iter().map(|(n, a, d)| (n.as_str(), a.as_str(), *d)).collect();
    let block = plan(&d, &refs);
    let v = read(&mut d, &block).await;
    assert_eq!(v.len(), 12);
    // the browsed data types read every point; AI:2 is over range on purpose
    assert!(v.values().all(|t| t.quality != Quality::BadConfig));
    let bad: Vec<&String> = v.iter().filter(|(_, t)| t.quality == Quality::BadDecode).map(|(n, _)| n).collect();
    assert_eq!(bad, ["AI2"]);
    assert_eq!(o.seen().forbidden, Vec::<u8>::new());
}

pub async fn identity_reports_what_the_master_learnt(over: Transport) {
    let o = outstation(over).await;
    let mut d = connected(&o, json!({})).await;
    let id = d.identity().await;
    assert_eq!((id["outstation_address"].clone(), id["master_address"].clone()), (json!(4), json!(3)));
    assert_eq!(id["points"], json!(12));
    assert_eq!(id["iin"], json!("DEVICE_RESTART"));
    assert_eq!(id["integrity_polls"], json!(1));
}

pub async fn a_point_that_appears_later_leaves_bad_config(over: Transport) {
    let o = outstation(over).await;
    let mut d = connected(&o, json!({})).await;
    let block = plan(&d, &[("late", "AI:9", DType::Float64)]);
    assert_eq!(read(&mut d, &block).await["late"].quality, Quality::BadConfig);
    o.set(Type::Analog, 9, 1.0, ONLINE);
    o.change(Type::Analog, 9, 2.0, ONLINE, T0_MS);
    let v = read_until(&mut d, &block, "the event brings the point", |v| v["late"].quality == Quality::Good).await;
    assert_eq!(v["late"].value, Some(Value::Float(2.0)));
}
