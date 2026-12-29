//! The iec104 driver against the testkit station: every monitor type, quality and time, several common addresses,
//! the windows and timers, and the faults (D-342).

use opentag_core::time::{Digits, Timestamp};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::{BrowseRequest, Driver, DriverError};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_driver_iec104::Iec104Driver;
use opentag_testkit::iec104::{Data, Point, Tag as Time, BL, IV, NT, OV, SB};
use opentag_testkit::wait::eventually;
use opentag_testkit::Iec104Sim;
use serde_json::{json, Value as Json};

fn tag(name: &str, address: &str, dtype: DType) -> Tag {
    Tag::new(name, address, dtype)
}

fn device(port: u16, params: Json, tags: Vec<Tag>) -> Device {
    let mut d = Device::new("S/A", "S", "A", "iec104", "127.0.0.1", i64::from(port), tags);
    let mut p = params.as_object().cloned().unwrap_or_default();
    // quick timers, still ordered t2 < t1
    for (k, v) in [("t1_s", json!(2)), ("t2_s", json!(0.5)), ("t3_s", json!(30)), ("gi_timeout_s", json!(3))] {
        p.entry(k).or_insert(v);
    }
    d.params = p;
    d
}

async fn read(driver: &mut Iec104Driver, tags: &[Tag]) -> Result<HashMap<String, TagValue>, DriverError> {
    let refs: Vec<&Tag> = tags.iter().collect();
    let plan = driver.plan(&refs);
    assert!(plan.invalid.is_empty(), "{:?}", plan.invalid);
    driver.read(&*plan.blocks[0]).await
}

fn float(v: &TagValue) -> f64 {
    match &v.value {
        Some(Value::Float(f)) => *f,
        other => panic!("not a float: {other:?} ({v:?})"),
    }
}

async fn station() -> Iec104Sim {
    let sim = Iec104Sim::start().await.unwrap();
    sim.set(1, 100, Point::new(Data::Single(true)));
    sim.set(1, 101, Point::new(Data::Double(2)));
    sim.set(1, 102, Point::new(Data::Step(-5, false)));
    sim.set(1, 103, Point::new(Data::Bits(0xDEAD_BEEF)));
    sim.set(1, 104, Point::new(Data::Normalized(16384)));
    sim.set(1, 105, Point::new(Data::Scaled(-1234)));
    sim.set(1, 106, Point::new(Data::Float(231.5)));
    sim.set(1, 107, Point::new(Data::Counter(123_456)));
    sim.set(1, 108, Point::new(Data::NormalizedNoQuality(-32768)));
    sim
}

fn all_tags() -> Vec<Tag> {
    vec![
        tag("sp", "1.100", DType::Bool),
        tag("dp", "1.101.DP", DType::Bool),
        tag("st", "1.102", DType::Int16),
        tag("bo", "1.103", DType::Uint32),
        tag("na", "1.104", DType::Float64),
        tag("nb", "1.105.NB", DType::Int16),
        tag("nc", "1.106.M_ME_NC_1", DType::Float32),
        tag("it", "1.107.IT", DType::Int32),
        tag("nd", "1.108", DType::Float64),
    ]
}

#[tokio::test]
async fn every_monitor_type_is_read_after_the_interrogation() {
    let sim = station().await;
    let tags = all_tags();
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    let v = read(&mut d, &tags).await.unwrap();
    assert_eq!(v["sp"].value, Some(Value::Bool(true)));
    assert_eq!(v["dp"].value, Some(Value::Bool(true)));
    assert_eq!(v["st"].value, Some(Value::Int(-5)));
    assert_eq!(v["bo"].value, Some(Value::Int(0xDEAD_BEEF)));
    assert_eq!(float(&v["na"]), 0.5);
    assert_eq!(v["nb"].value, Some(Value::Int(-1234)));
    assert_eq!(float(&v["nc"]), 231.5);
    assert_eq!(v["it"].value, Some(Value::Int(123_456)));
    assert_eq!(float(&v["nd"]), -1.0);
    assert!(v.values().all(|t| t.quality == Quality::Good), "{v:?}");
    let seen = sim.seen();
    assert_eq!(seen.interrogations, [(1, 20)], "one general interrogation of the station (QOI 20)");
    assert_eq!(seen.counter_interrogations, [(1, 5)], "a counter tag asks for a counter interrogation (RQT 5, FRZ 0)");
    assert!(seen.forbidden.is_empty() && seen.freezes == 0);
    d.close().await;
    eventually("STOPDT", 10, || sim.seen().stopdt == 1).await;
    assert_eq!(sim.seen().startdt, 1);
}

#[tokio::test]
async fn no_counter_tag_no_counter_interrogation() {
    let sim = station().await;
    let tags = vec![tag("sp", "1.100", DType::Bool)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    read(&mut d, &tags).await.unwrap();
    assert!(sim.seen().counter_interrogations.is_empty());
}

#[tokio::test]
async fn the_originator_address_goes_out_and_the_default_common_address_is_used() {
    let sim = station().await;
    let tags = vec![tag("sp", "100", DType::Bool)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({"originator_address": 9}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    assert_eq!(sim.seen().originators, [9]);
    assert_eq!(read(&mut d, &tags).await.unwrap()["sp"].value, Some(Value::Bool(true)));
}

#[tokio::test]
async fn quality_bits_map_to_the_five_qualities() {
    let sim = Iec104Sim::start().await.unwrap();
    sim.set(1, 1, Point::new(Data::Float(1.0)).with_quality(IV));
    sim.set(1, 2, Point::new(Data::Float(2.0)).with_quality(NT));
    sim.set(1, 3, Point::new(Data::Float(3.0)).with_quality(OV));
    sim.set(1, 4, Point::new(Data::Float(4.0)).with_quality(SB | BL));
    sim.set(1, 5, Point::new(Data::Float(5.0)).with_quality(IV | NT | OV));
    sim.set(1, 6, Point::new(Data::Single(true)).with_quality(NT | BL));
    let tags = vec![
        tag("iv", "1.1", DType::Float32),
        tag("nt", "1.2", DType::Float32),
        tag("ov", "1.3", DType::Float32),
        tag("sb", "1.4", DType::Float32),
        tag("all", "1.5", DType::Float32),
        tag("sp_nt", "1.6", DType::Bool),
        tag("sb_flag", "1.4.SB", DType::Bool),
        tag("bl_flag", "1.4.BL", DType::Bool),
        tag("iv_flag", "1.1.IV", DType::Bool),
        tag("flags", "1.5.FLAGS", DType::Uint16),
        tag("missing", "1.99", DType::Float32),
    ];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    let v = read(&mut d, &tags).await.unwrap();
    let q = |n: &str| v[n].quality;
    assert_eq!(q("iv"), Quality::BadDecode);
    assert_eq!(q("nt"), Quality::Stale);
    assert_eq!(q("ov"), Quality::BadDecode);
    assert_eq!(q("sb"), Quality::Good);
    assert_eq!(float(&v["sb"]), 4.0);
    assert_eq!(q("all"), Quality::BadDecode, "IV wins");
    assert_eq!(q("sp_nt"), Quality::Stale);
    assert_eq!(v["sb_flag"].value, Some(Value::Bool(true)));
    assert_eq!(v["bl_flag"].value, Some(Value::Bool(true)));
    assert_eq!(v["iv_flag"].value, Some(Value::Bool(true)));
    assert_eq!(v["flags"].value, Some(Value::Int(0xC1)));
    assert_eq!(q("missing"), Quality::BadConfig, "an object the station never reports after a complete interrogation");
}

#[tokio::test]
async fn time_tags_become_source_ts_in_the_devices_zone() {
    let sim = Iec104Sim::start().await.unwrap();
    let t = |hour, invalid| Time::Cp56 {
        millis: 1500,
        minute: 30,
        hour,
        day: 15,
        month: 6,
        year: 26,
        summer: false,
        invalid,
    };
    sim.set(1, 1, Point::new(Data::Float(1.0)).with_tag(t(12, false)));
    sim.set(1, 2, Point::new(Data::Float(2.0)).with_tag(t(12, true)));
    sim.set(1, 3, Point::new(Data::Single(true)).with_tag(Time::Cp24 { millis: 0, minute: 0, invalid: false }));
    let tags = vec![
        tag("a", "1.1", DType::Float32),
        tag("b", "1.2", DType::Float32),
        tag("c", "1.3", DType::Bool),
        tag("t", "1.1.TIME", DType::String),
        tag("td", "1.1.TIME", DType::Date),
        tag("a8", "1.1", DType::Uint8),
    ];
    let mut berlin =
        Iec104Driver::new(&device(sim.port(), json!({"time_zone": "Europe/Berlin"}), tags.clone())).unwrap();
    berlin.connect().await.unwrap();
    let v = read(&mut berlin, &tags).await.unwrap();
    assert_eq!(v["a"].source_ts.unwrap().rfc3339(Digits::Millis), "2026-06-15T10:30:01.500Z");
    assert_eq!(v["t"].value, Some(Value::Str("2026-06-15T10:30:01.500Z".into())));
    assert_eq!(v["td"].value, Some(Value::Str("2026-06-15T10:30:01.500Z".into())), "a date tag (D-470)");
    assert_eq!(v["a8"].value, Some(Value::Int(1)));
    let now = Timestamp::now();
    let age = |t: &TagValue| (now - t.source_ts.unwrap()).as_secs().abs();
    assert!(age(&v["b"]) < 30, "an invalid time tag is replaced by the arrival time");
    assert!(age(&v["c"]) < 3700 && v["c"].value == Some(Value::Bool(true)), "CP24 takes the hour nearest now");
    let mut plain = Iec104Driver::new(&device(sim.port(), json!({"use_device_time": false}), tags.clone())).unwrap();
    plain.connect().await.unwrap();
    let v = read(&mut plain, &tags).await.unwrap();
    assert!(age(&v["a"]) < 30, "use_device_time false stamps the arrival");
    assert_eq!(
        v["t"].value,
        Some(Value::Str("2026-06-15T12:30:01.500Z".into())),
        "the time attribute still reads the tag"
    );
}

#[tokio::test]
async fn several_common_addresses_and_one_that_does_not_exist() {
    let sim = Iec104Sim::start().await.unwrap();
    sim.set(1, 1, Point::new(Data::Float(1.0)));
    sim.set(2, 1, Point::new(Data::Float(2.0)));
    let tags = vec![tag("a", "1.1", DType::Float32), tag("b", "2.1", DType::Float32), tag("c", "7.1", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    let v = read(&mut d, &tags).await.unwrap();
    assert_eq!((float(&v["a"]), float(&v["b"])), (1.0, 2.0));
    assert_eq!(v["c"].quality, Quality::BadConfig, "its common address was refused (COT 46)");
    assert_eq!(sim.seen().interrogations.len(), 3);
    // a station the tags do not name but the device lists is interrogated too
    let mut d =
        Iec104Driver::new(&device(sim.port(), json!({"common_addresses": [1, 2]}), vec![tags[0].clone()])).unwrap();
    d.connect().await.unwrap();
    assert_eq!(sim.seen().interrogations.len(), 5);
    let b = d.browse(&BrowseRequest { depth: 2, ..BrowseRequest::default() }).await.unwrap();
    assert_eq!(b.nodes.iter().filter(|n| n.selectable()).count(), 2);
}

#[tokio::test]
async fn every_common_address_refused_is_a_block_config_error() {
    let sim = Iec104Sim::start().await.unwrap();
    sim.set(1, 1, Point::new(Data::Float(1.0)));
    let tags = vec![tag("a", "9.1", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    match read(&mut d, &tags).await {
        Err(DriverError::BlockConfig(e)) => assert!(e.contains("9: unknown common address"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_negative_confirmation_is_refused_too() {
    let sim = station().await;
    sim.set_behaviour(|b| b.negative_gi = true);
    let tags = vec![tag("a", "1.100", DType::Bool)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    match read(&mut d, &tags).await {
        Err(DriverError::BlockConfig(e)) => assert!(e.contains("negative confirmation"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn spontaneous_and_periodic_values_reach_the_next_scan() {
    let sim = station().await;
    let tags = vec![tag("nc", "1.106", DType::Float32), tag("sp", "1.100", DType::Bool)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    sim.spontaneous(1, 106, Point::new(Data::Float(240.25)));
    sim.report(1, 1, 100, Point::new(Data::Single(false)));
    let start = Instant::now();
    loop {
        let v = read(&mut d, &tags).await.unwrap();
        if float(&v["nc"]) == 240.25 && v["sp"].value == Some(Value::Bool(false)) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "no update: {v:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let id = d.identity().await;
    assert_eq!(id["spontaneous"], 1);
    assert_eq!(id["periodic"], 1);
    assert_eq!(sim.seen().interrogations.len(), 1, "a spontaneous value needs no interrogation");
}

#[tokio::test]
async fn the_w_window_sends_s_frames_and_t2_sends_the_rest() {
    let sim = Iec104Sim::start().await.unwrap();
    sim.set(1, 1, Point::new(Data::Float(0.0)));
    let tags = vec![tag("a", "1.1", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({"w": 4, "k": 12, "t2_s": 0.4}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    let before = sim.seen().s_frames.len();
    for n in 1..=10u8 {
        sim.spontaneous(1, 1, Point::new(Data::Float(f32::from(n))));
    }
    // 10 frames with w = 4: S frames after the 4th and 8th at once, then the last two after t2
    eventually("the last value", 10, || sim.seen().s_frames.len() >= before + 3).await;
    let s = &sim.seen().s_frames;
    let first = s[before];
    assert_eq!(s[before + 1], first + 4);
    assert_eq!(s[before + 2], first + 8, "N(R) counts the acknowledged frames");
    // the last two were acknowledged by t2
    eventually("the t2 acknowledgement", 10, || sim.seen().s_frames.len() >= before + 3).await;
    let v = read(&mut d, &tags).await.unwrap();
    assert_eq!(float(&v["a"]), 10.0);
    assert!(sim.seen().bad_client_sequence == 0);
}

#[tokio::test]
async fn t3_sends_testfr_and_the_station_s_testfr_is_answered() {
    let sim = Iec104Sim::start().await.unwrap();
    sim.set(1, 1, Point::new(Data::Float(0.0)));
    let tags = vec![tag("a", "1.1", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({"t3_s": 0.3}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    eventually("TESTFR act from the client", 10, || sim.seen().testfr_act >= 1).await;
    sim.send_testfr();
    eventually("TESTFR con from the client", 10, || sim.seen().testfr_con >= 1).await;
    assert!(d.connected());
    read(&mut d, &tags).await.unwrap();
}

#[tokio::test]
async fn an_unanswered_testfr_closes_the_connection_after_t1() {
    let sim = Iec104Sim::start().await.unwrap();
    sim.set(1, 1, Point::new(Data::Float(0.0)));
    let tags = vec![tag("a", "1.1", DType::Float32)];
    let mut d =
        Iec104Driver::new(&device(sim.port(), json!({"t3_s": 0.2, "t1_s": 0.6, "t2_s": 0.2}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    sim.set_behaviour(|b| b.ignore_testfr = true);
    eventually("the connection to be given up", 10, || !d.connected()).await;
    assert!(matches!(read(&mut d, &tags).await, Err(DriverError::ConnectionLost(_))));
}

#[tokio::test]
async fn a_silent_station_fails_connect_at_t1() {
    let sim = Iec104Sim::start().await.unwrap();
    sim.set(1, 1, Point::new(Data::Float(0.0)));
    sim.set_behaviour(|b| b.no_startdt_con = true);
    let tags = vec![tag("a", "1.1", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({"t1_s": 0.5, "t2_s": 0.2}), tags)).unwrap();
    let start = Instant::now();
    match d.connect().await {
        Err(DriverError::ConnectionLost(e)) => assert!(e.contains("STARTDT"), "{e}"),
        other => panic!("{other:?}"),
    }
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(!d.connected());
}

#[tokio::test]
async fn an_interrogation_nobody_acknowledges_ends_in_t1() {
    let sim = Iec104Sim::start().await.unwrap();
    sim.set(1, 1, Point::new(Data::Float(0.0)));
    sim.set_behaviour(|b| b.mute = true);
    let tags = vec![tag("a", "1.1", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({"t1_s": 0.5, "t2_s": 0.2}), tags)).unwrap();
    match d.connect().await {
        Err(DriverError::ConnectionLost(e)) => assert!(e.contains("t1"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_bad_sequence_number_closes_the_connection_and_a_reconnect_recovers() {
    let sim = station().await;
    let tags = vec![tag("a", "1.106", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    sim.set_behaviour(|b| b.bad_sequence = true);
    sim.spontaneous(1, 106, Point::new(Data::Float(1.0)));
    eventually("the sequence error", 10, || !d.connected()).await;
    assert!(matches!(read(&mut d, &tags).await, Err(DriverError::ConnectionLost(_))));
    d.connect().await.unwrap();
    assert_eq!(float(&read(&mut d, &tags).await.unwrap()["a"]), 1.0, "the new connection interrogates again");
    assert_eq!(sim.seen().connections, 2);
}

#[tokio::test]
async fn an_acknowledgement_of_frames_never_sent_closes_the_connection() {
    let sim = station().await;
    let tags = vec![tag("a", "1.106", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    sim.set_behaviour(|b| b.bad_ack = true);
    // the station's next S frame comes after the client's next I frame: provoke one
    sim.restart(1);
    eventually("the end of initialisation to be taken in", 10, || {
        d.station().lock().unwrap().counters.initialisations == 1
    })
    .await;
    let _ = read(&mut d, &tags).await;
    eventually("the sequence error", 10, || !d.connected()).await;
}

#[tokio::test]
async fn the_station_hanging_up_is_a_lost_connection() {
    let sim = station().await;
    let tags = vec![tag("a", "1.106", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    sim.disconnect();
    eventually("the close", 10, || !d.connected()).await;
    assert!(matches!(read(&mut d, &tags).await, Err(DriverError::ConnectionLost(_))));
}

#[tokio::test]
async fn an_asdu_of_an_unknown_type_and_a_truncated_one_are_ignored() {
    let sim = station().await;
    sim.set_behaviour(|b| {
        b.unknown_type = true;
        b.truncated_asdu = true;
    });
    let tags = vec![tag("a", "1.106", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    assert_eq!(float(&read(&mut d, &tags).await.unwrap()["a"]), 231.5);
    assert!(d.connected());
    let id = d.identity().await;
    assert_eq!((id["unknown_types"].as_u64(), id["undecodable"].as_u64()), (Some(1), Some(1)));
}

#[tokio::test]
async fn a_truncated_frame_and_garbage_close_the_connection() {
    let sim = station().await;
    let tags = vec![tag("a", "1.106", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    // a frame that claims 3 octets: shorter than a control field
    sim.send_raw(&[0x68, 3, 0, 0, 0]);
    eventually("the framing error", 10, || !d.connected()).await;
    d.connect().await.unwrap();
    sim.send_raw(&[0x55, 0x55]);
    eventually("the framing error", 10, || !d.connected()).await;
    // a frame cut short and then nothing: the connection stays up until t3 finds the station silent
    d.connect().await.unwrap();
    sim.send_raw(&[0x68, 20, 0, 0]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(d.connected());
}

#[tokio::test]
async fn an_end_of_initialisation_triggers_a_new_interrogation() {
    let sim = station().await;
    let tags = vec![tag("a", "1.106", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    assert_eq!(sim.seen().interrogations.len(), 1);
    sim.set(1, 106, Point::new(Data::Float(77.0)));
    sim.restart(1);
    let start = Instant::now();
    loop {
        let v = read(&mut d, &tags).await.unwrap();
        if float(&v["a"]) == 77.0 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(sim.seen().interrogations.len(), 2);
}

#[tokio::test]
async fn the_general_interrogation_period_repeats_it() {
    let sim = station().await;
    let tags = vec![tag("a", "1.106", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({"gi_interval_s": 1}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    read(&mut d, &tags).await.unwrap();
    assert_eq!(sim.seen().interrogations.len(), 1);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    read(&mut d, &tags).await.unwrap();
    assert_eq!(sim.seen().interrogations.len(), 2);
}

#[tokio::test]
async fn a_station_that_never_terminates_still_delivers_its_values() {
    let sim = station().await;
    sim.set_behaviour(|b| b.no_term = true);
    let tags = vec![tag("a", "1.106", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({"gi_timeout_s": 0.5}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    assert_eq!(float(&read(&mut d, &tags).await.unwrap()["a"]), 231.5);
}

#[tokio::test]
async fn a_slow_termination_and_a_tiny_window_still_work() {
    let sim = station().await;
    sim.set(2, 1, Point::new(Data::Float(2.0)));
    sim.set_behaviour(|b| {
        b.term_delay = Duration::from_millis(150);
        b.objects_per_asdu = 1;
    });
    let tags = vec![tag("a", "1.106", DType::Float32), tag("b", "2.1", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({"k": 1, "w": 1}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    let v = read(&mut d, &tags).await.unwrap();
    assert_eq!((float(&v["a"]), float(&v["b"])), (231.5, 2.0));
}

#[tokio::test]
async fn frames_split_into_single_bytes_and_sequences_are_read() {
    let sim = station().await;
    for a in 200..210 {
        sim.set(1, a, Point::new(Data::Scaled(a as i16)));
    }
    sim.set_behaviour(|b| {
        b.split = true;
        b.sequence = true;
    });
    let tags = vec![tag("a", "1.203", DType::Int16), tag("b", "1.209", DType::Int16)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    d.connect().await.unwrap();
    let v = read(&mut d, &tags).await.unwrap();
    assert_eq!((v["a"].value.clone(), v["b"].value.clone()), (Some(Value::Int(203)), Some(Value::Int(209))));
}

#[tokio::test]
async fn a_type_that_is_not_what_the_address_says_is_bad_decode() {
    let sim = station().await;
    let tags = vec![
        tag("a", "1.100.NC", DType::Float32),
        tag("b", "1.106.NC", DType::Bool),
        tag("c", "1.105.NB", DType::Int16),
        tag("d", "1.106", DType::Int16),
    ];
    let refs: Vec<&Tag> = tags.iter().collect();
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags.clone())).unwrap();
    let plan = d.plan(&refs);
    assert!(plan.invalid.contains_key("b"), "a measurand as a bool is refused when planned: {:?}", plan.invalid);
    d.connect().await.unwrap();
    let ok: Vec<Tag> = vec![tags[0].clone(), tags[2].clone(), tags[3].clone()];
    let v = read(&mut d, &ok).await.unwrap();
    assert_eq!(v["a"].quality, Quality::BadDecode, "a single point where a float was said");
    assert_eq!(v["c"].value, Some(Value::Int(-1234)));
    assert_eq!(v["d"].quality, Quality::BadDecode, "231.5 does not fit an integer");
}

#[tokio::test]
async fn the_station_sees_only_interrogations() {
    let sim = station().await;
    let tags = all_tags();
    let mut d =
        Iec104Driver::new(&device(sim.port(), json!({"gi_interval_s": 1, "counter_interval_s": 1}), tags.clone()))
            .unwrap();
    d.connect().await.unwrap();
    for _ in 0..3 {
        read(&mut d, &tags).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    d.close().await;
    eventually("stop", 10, || sim.seen().stopdt == 1).await;
    let s = sim.seen();
    assert!(s.forbidden.is_empty(), "commands reached the station: {:?}", s.forbidden);
    assert!(s.types.keys().all(|t| [100, 101].contains(t)), "{:?}", s.types);
    assert_eq!(s.freezes, 0);
    assert!(s.interrogations.len() >= 2 && s.counter_interrogations.len() >= 2);
}

#[tokio::test]
async fn browse_lists_the_objects_by_common_address() {
    let sim = station().await;
    sim.set(2, 5, Point::new(Data::Float(1.5)).with_quality(NT));
    let tags = vec![tag("a", "1.106", DType::Float32), tag("b", "2.5", DType::Float32)];
    let mut d = Iec104Driver::new(&device(sim.port(), json!({}), tags)).unwrap();
    d.connect().await.unwrap();
    let root = d.browse(&BrowseRequest::default()).await.unwrap();
    let names: Vec<_> = root.nodes.iter().map(|n| (n.id.clone(), n.has_children)).collect();
    assert_eq!(names, [("1".to_string(), true), ("2".to_string(), true)]);
    let ca1 = d.browse(&BrowseRequest { parent: Some("1".into()), ..BrowseRequest::default() }).await.unwrap();
    assert_eq!(ca1.nodes.len(), 9);
    let nc = ca1.nodes.iter().find(|n| n.id == "1.106").unwrap();
    assert_eq!((nc.address.as_deref(), nc.dtype), (Some("1.106"), Some(DType::Float32)));
    assert!(nc.description.as_deref().unwrap().starts_with("M_ME_NC_1, now 231.5"), "{:?}", nc.description);
    let it = ca1.nodes.iter().find(|n| n.id == "1.107").unwrap();
    assert_eq!(it.dtype, Some(DType::Int32));
    let ca2 = d.browse(&BrowseRequest { parent: Some("2".into()), ..BrowseRequest::default() }).await.unwrap();
    assert!(ca2.nodes[0].description.as_deref().unwrap().contains("stale"));
    assert!(d.browse(&BrowseRequest { parent: Some("9".into()), ..BrowseRequest::default() }).await.is_err());
}
