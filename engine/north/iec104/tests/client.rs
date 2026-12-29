//! The IEC 104 server read by opentag's own IEC 104 client driver (`opentag-driver-iec104`), which has its own decoder, its
//! own APCI state machine and its own station model: STARTDT, general and counter interrogation, a station the server
//! does not have, spontaneous changes with quality and time, a counter. The driver is a dev-dependency only: this crate
//! depends on no driver (`no_write_path.rs` of `opentag-north`).
//!
//! The driver reads the server's tag-store values through a socket; nothing here is shared between the two but the wire.

mod rig;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::Driver;
use opentag_core::time::Span;
use opentag_core::value::{Quality, TagValue, Value};
use opentag_driver_iec104::Iec104Driver;
use opentag_north::server::ServerReport;
use serde_json::json;

use rig::*;

fn device(port: u16, cas: &[u16], tags: Vec<Tag>) -> Device {
    let mut d = Device::new("S/Server", "S", "Server", "iec104", "127.0.0.1", i64::from(port), tags);
    d.params =
        json!({"common_addresses": cas, "time_zone": "UTC", "t1_s": 5, "t2_s": 1, "t3_s": 30, "gi_timeout_s": 5})
            .as_object()
            .unwrap()
            .clone();
    (d.scan_ms, d.min_scan_ms, d.timeout_ms) = (200, 100, 5000);
    d
}

fn tag(name: &str, address: &str, dtype: DType) -> Tag {
    Tag::new(name, address, dtype)
}

async fn read(d: &mut Iec104Driver, tags: &[Tag]) -> HashMap<String, TagValue> {
    let refs: Vec<&Tag> = tags.iter().collect();
    let plan = d.plan(&refs);
    assert!(plan.invalid.is_empty(), "{:?}", plan.invalid);
    d.read(&*plan.blocks[0]).await.expect("read")
}

fn float(v: &TagValue) -> f64 {
    match &v.value {
        Some(Value::Float(f)) => *f,
        other => panic!("not a float: {other:?}"),
    }
}

/// Read until `done` holds for the values, or fail after 10 s.
async fn until(
    d: &mut Iec104Driver,
    tags: &[Tag],
    what: &str,
    done: impl Fn(&HashMap<String, TagValue>) -> bool,
) -> HashMap<String, TagValue> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let v = read(d, tags).await;
        if done(&v) {
            return v;
        }
        assert!(Instant::now() < deadline, "{what}: not seen within 10 s, last read {v:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn the_client_driver_reads_the_server_values_qualities_and_counters() {
    let r = rig(|_| {}).await;
    let tags = vec![
        tag("level", "1.1001", DType::Float32),
        tag("level_nt", "1.1001.NT", DType::Bool),
        tag("temp", "1.1002", DType::Int16),
        tag("run", "1.2001.SP", DType::Bool),
        tag("pos", "1.2002.DP", DType::Bool),
        tag("pos_state", "1.2002.DP", DType::Uint16),
        tag("count", "1.3001.IT", DType::Int32),
        tag("gone", "1.9999", DType::Float32),
        tag("nobody", "3.1", DType::Float32),
    ];
    let mut d = Iec104Driver::new(&device(r.port, &[1, 3], tags.clone())).unwrap();
    d.connect().await.expect("connect: STARTDT, then a general interrogation of every common address");
    let v = read(&mut d, &tags).await;

    assert_eq!((float(&v["level"]), v["level"].quality), (12.5, Quality::Good));
    assert_eq!(v["level_nt"].value, Some(Value::Bool(false)));
    assert_eq!((v["temp"].value.clone(), v["temp"].quality), (Some(Value::Int(-40)), Quality::Good));
    assert_eq!(v["run"].value, Some(Value::Bool(true)));
    // double point: false is "off", state 1
    assert_eq!(v["pos"].value, Some(Value::Bool(false)));
    assert_eq!(v["pos_state"].value, Some(Value::Int(1)));
    // the counter came with the counter interrogation the driver sends because a tag reads one (cause 37)
    assert_eq!((v["count"].value.clone(), v["count"].quality), (Some(Value::Int(123_456)), Quality::Good));
    // an object the server does not have, after a complete interrogation; and a station it does not have (cause 46)
    assert_eq!(v["gone"].quality, Quality::BadConfig);
    assert_eq!(v["nobody"].quality, Quality::BadConfig);

    let c = &r.status.counters;
    use std::sync::atomic::Ordering::Relaxed;
    assert_eq!(c.interrogations.load(Relaxed), 1, "station 1; station 3 does not exist and is not counted");
    assert_eq!(c.counter_interrogations.load(Relaxed), 1, "station 1");
    assert!(c.negative.load(Relaxed) >= 1, "station 3 was refused with cause 46");
    assert_eq!(c.commands_refused.load(Relaxed), 0, "the client sends no command");
    d.close().await;
    r.stop().await;
}

#[tokio::test]
async fn a_spontaneous_change_reaches_the_client_with_its_quality_and_source_time() {
    let r = rig(|_| {}).await;
    let tags = vec![
        tag("level", "1.1001", DType::Float32),
        tag("level_time", "1.1001.TIME", DType::String),
        tag("run", "1.2001.SP", DType::Bool),
    ];
    let mut d = Iec104Driver::new(&device(r.port, &[1], tags.clone())).unwrap();
    d.connect().await.expect("connect");
    assert_eq!(float(&read(&mut d, &tags).await["level"]), 12.5);

    // a change beyond the deadband: M_ME_TF_1, cause 3, with the time the tag store holds
    let t1 = t0() + Span::from_mins(5);
    r.set_at("Level", Value::Float(20.25), t1);
    let v = until(&mut d, &tags, "the new level", |v| v["level"].value == Some(Value::Float(20.25))).await;
    assert_eq!(v["level"].quality, Quality::Good);
    assert_eq!(v["level"].source_ts, Some(t1), "the source time came through CP56Time2a, to the millisecond");
    assert_eq!(v["level_time"].value, Some(Value::Str("2026-06-15T12:35:01.500Z".into())));

    // a single point: M_SP_TB_1
    r.set_at("Run", Value::Bool(false), t1);
    let v = until(&mut d, &tags, "the run bit", |v| v["run"].value == Some(Value::Bool(false))).await;
    assert_eq!(v["run"].source_ts, Some(t1));

    // quality: bad_comm reaches the client as IV (bad_decode in its model; the client keeps no value for it)
    r.set_quality("Level", Quality::BadComm);
    until(&mut d, &tags, "IV", |v| v["level"].quality == Quality::BadDecode).await;
    // stale is NT: stale
    r.set_quality("Level", Quality::Stale);
    until(&mut d, &tags, "NT", |v| v["level"].quality == Quality::Stale).await;
    // good again
    r.set_at("Level", Value::Float(20.25), t1 + Span::from_secs(1));
    until(&mut d, &tags, "good again", |v| v["level"].quality == Quality::Good).await;

    // the value came by itself: one general interrogation only, and the server counted its spontaneous objects
    use std::sync::atomic::Ordering::Relaxed;
    assert_eq!(r.status.counters.interrogations.load(Relaxed), 1);
    assert!(r.status.counters.spontaneous.load(Relaxed) >= 5);
    d.close().await;
    r.stop().await;
}

#[tokio::test]
async fn a_client_that_reconnects_is_served_again_and_a_stopped_server_is_a_lost_connection() {
    let r = rig(|_| {}).await;
    let tags = vec![tag("level", "1.1001", DType::Float32)];
    let mut d = Iec104Driver::new(&device(r.port, &[1], tags.clone())).unwrap();
    d.connect().await.expect("connect");
    assert_eq!(float(&read(&mut d, &tags).await["level"]), 12.5);
    d.close().await;
    // STOPDT and a new connection
    let mut d = Iec104Driver::new(&device(r.port, &[1], tags.clone())).unwrap();
    d.connect().await.expect("connect again");
    assert_eq!(float(&read(&mut d, &tags).await["level"]), 12.5);
    assert_eq!(r.status.core().connections_total(), 2);
    r.stop().await;
    assert!(
        {
            // the server closed the connection: the driver notices at its next read or reconnects and fails
            let refs: Vec<&Tag> = tags.iter().collect();
            let plan = d.plan(&refs);
            tokio::time::sleep(Duration::from_millis(300)).await;
            d.read(&*plan.blocks[0]).await.is_err() || d.connect().await.is_err()
        },
        "a stopped server is an error for the client"
    );
}
