//! Redundancy groups and TLS of the iec104 driver against the testkit station with several ports (D-772).

use std::collections::HashMap;
use std::time::Duration;

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::{Driver, DriverError};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_driver_iec104::Iec104Driver;
use opentag_testkit::iec104::{Data, Point};
use opentag_testkit::pki::{Authority, Signed};
use opentag_testkit::wait::eventually;
use opentag_testkit::{log, Iec104Sim};
use serde_json::{json, Value as Json};
use tokio_rustls::rustls::version;

fn tags() -> Vec<Tag> {
    vec![Tag::new("level", "1.100", DType::Float32), Tag::new("total", "1.107.IT", DType::Int32)]
}

/// The device of `sim`: its first port, and the others as standbys.
fn device(sim: &Iec104Sim, standbys: usize, params: Json) -> Device {
    let mut d = Device::new("S/A", "S", "A", "iec104", "127.0.0.1", i64::from(sim.port()), tags());
    let mut p = params.as_object().cloned().unwrap();
    let ports: Vec<String> = (1..=standbys).map(|i| format!("127.0.0.1:{}", sim.port_of(i))).collect();
    p.entry("standby_connections").or_insert(json!(ports));
    for (k, v) in [("t1_s", 1.0), ("t2_s", 0.3), ("t3_s", 30.0), ("gi_timeout_s", 3.0), ("standby_retry_s", 0.05)] {
        p.entry(k).or_insert(json!(v));
    }
    d.params = p;
    d
}

async fn station(ports: usize) -> Iec104Sim {
    let sim = Iec104Sim::start_redundant(ports, None).await.unwrap();
    fill(&sim);
    sim
}

fn fill(sim: &Iec104Sim) {
    sim.set(1, 100, Point::new(Data::Float(1.5)));
    sim.set(1, 107, Point::new(Data::Counter(7)));
}

async fn read(d: &mut Iec104Driver) -> Result<HashMap<String, TagValue>, DriverError> {
    let tags = tags();
    let plan = d.plan(&tags.iter().collect::<Vec<_>>());
    d.read(&*plan.blocks[0]).await
}

async fn states(d: &mut Iec104Driver) -> Vec<String> {
    let id = d.identity().await;
    let list = id.get("connections").and_then(Json::as_array).cloned().unwrap_or_default();
    list.iter().map(|c| c["state"].as_str().unwrap().to_string()).collect()
}

/// Read as the engine does until the connections are in these states; every value on the way must be good.
async fn until(d: &mut Iec104Driver, wanted: &[&str]) {
    let mut last = Vec::new();
    for _ in 0..1000 {
        let values = read(d).await.expect("the group is there, so a scan does not fail");
        assert!(values.values().all(|v| v.quality == Quality::Good), "{values:?}");
        assert!(d.connected());
        last = states(d).await;
        if last == wanted {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the connections are {last:?}, not {wanted:?}");
}

/// Wait for the `n`th switch-over to be done. A connection is `active` as soon as it is started; the switch-over is counted when
/// the station has been interrogated over it.
async fn switched_over(d: &mut Iec104Driver, n: u64) {
    for _ in 0..1000 {
        if d.identity().await["switchovers"] == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no switch-over {n}: {:?}", d.identity().await);
}

#[tokio::test]
async fn one_connection_is_started_and_the_others_carry_test_frames_only() {
    let sim = station(3).await;
    let mut d = Iec104Driver::new(&device(&sim, 2, json!({"t3_s": 0.1}))).unwrap();
    d.connect().await.unwrap();
    until(&mut d, &["active", "standby", "standby"]).await;
    eventually("test frames on every connection", 10, || (0..3).all(|i| sim.seen_of(i).testfr_act >= 3)).await;
    assert_eq!((0..3).map(|i| sim.seen_of(i).startdt).collect::<Vec<_>>(), [1, 0, 0]);
    assert_eq!(
        (0..3).map(|i| sim.seen_of(i).i_frames).collect::<Vec<_>>(),
        [2, 0, 0],
        "both interrogations on the first"
    );
    assert_eq!(d.identity().await["switchovers"], 0);
    d.close().await;
    eventually("STOPDT", 10, || sim.seen().stopdt == 1).await;
}

#[tokio::test]
async fn a_muted_connection_is_replaced_after_t1_and_the_station_interrogated_over_the_next() {
    let log = log::capture();
    let sim = station(2).await;
    let mut d = Iec104Driver::new(&device(&sim, 1, json!({"t3_s": 0.2, "t1_s": 0.4, "t2_s": 0.1}))).unwrap();
    d.connect().await.unwrap();
    until(&mut d, &["active", "standby"]).await;

    // the first connection stays open and says nothing any more; a value changes meanwhile
    sim.set_behaviour_of(0, |b| (b.mute, b.ignore_testfr) = (true, true));
    sim.set(1, 100, Point::new(Data::Float(2.5)));
    until(&mut d, &["down", "active"]).await;
    eventually("the switch-over", 10, || log.of("iec104.switchover").len() == 1).await;

    let other = sim.seen_of(1);
    assert_eq!((other.startdt, other.interrogations, other.counter_interrogations), (1, vec![(1, 20)], vec![(1, 5)]));
    assert_eq!(read(&mut d).await.unwrap()["level"].value, Some(Value::Float(2.5)), "the interrogation brought it");
    assert_eq!(d.identity().await["switchovers"], 1);
    let line = &log.of("iec104.switchover")[0];
    assert_eq!((&line["device"], &line["switchovers"]), (&json!("S/A"), &json!(1)));
    assert_eq!(line["from"], format!("127.0.0.1:{}", sim.port_of(0)));
    assert_eq!(line["to"], format!("127.0.0.1:{}", sim.port_of(1)));
    assert!(line["error"].as_str().unwrap().contains("no TESTFR confirmation within t1"), "{line}");
    assert!((0..2).all(|i| sim.seen_of(i).forbidden.is_empty() && sim.seen_of(i).not_started == 0));
}

#[tokio::test]
async fn a_lost_connection_is_replaced_at_once_and_comes_back_as_a_standby() {
    let log = log::capture();
    let mut sim = station(2).await;
    let mut d = Iec104Driver::new(&device(&sim, 1, json!({}))).unwrap();
    d.connect().await.unwrap();
    until(&mut d, &["active", "standby"]).await;

    sim.unplug(0);
    until(&mut d, &["down", "active"]).await;
    sim.spontaneous(1, 100, Point::new(Data::Float(3.5)));
    for _ in 0..500 {
        if read(&mut d).await.unwrap()["level"].value == Some(Value::Float(3.5)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(read(&mut d).await.unwrap()["level"].value, Some(Value::Float(3.5)), "data comes over the second");

    sim.plug_in(0).await.unwrap();
    until(&mut d, &["standby", "active"]).await;
    assert_eq!(sim.seen_of(0).startdt, 1, "it is not started again only because it is back");

    sim.unplug(1);
    until(&mut d, &["active", "down"]).await;
    eventually("the second switch-over", 10, || log.of("iec104.switchover").len() == 2).await;
    assert_eq!(d.identity().await["switchovers"], 2);
}

#[tokio::test]
async fn a_standby_that_goes_and_comes_is_in_the_log_once_each_time() {
    let log = log::capture();
    let mut sim = station(2).await;
    let mut d = Iec104Driver::new(&device(&sim, 1, json!({}))).unwrap();
    d.connect().await.unwrap();
    eventually("the standby", 10, || log.of("iec104.standby_ready").len() == 1).await;
    sim.unplug(1);
    eventually("the lost standby", 10, || log.of("iec104.standby_lost").len() == 1).await;
    until(&mut d, &["active", "down"]).await;
    sim.plug_in(1).await.unwrap();
    until(&mut d, &["active", "standby"]).await;
    let (ready, lost) = (log.of("iec104.standby_ready"), log.of("iec104.standby_lost"));
    assert_eq!((ready.len(), lost.len()), (2, 1), "every try that failed in between is not a line");
    assert_eq!(lost[0]["connection"], format!("127.0.0.1:{}", sim.port_of(1)));
    assert!(log.of("iec104.switchover").is_empty());
}

#[tokio::test]
async fn a_standby_that_does_not_confirm_startdt_is_passed_over() {
    let sim = station(3).await;
    sim.set_behaviour_of(1, |b| b.no_startdt_con = true);
    let mut d = Iec104Driver::new(&device(&sim, 2, json!({"t1_s": 0.4, "t2_s": 0.1}))).unwrap();
    d.connect().await.unwrap();
    until(&mut d, &["active", "standby", "standby"]).await;
    sim.set_behaviour_of(0, |b| b.hang_up = true);
    // the next interrogation meets a station that hangs up
    d.station().lock().unwrap().need_interrogation = true;
    for _ in 0..1000 {
        read(&mut d).await.expect("a scan while others take over");
        if states(&mut d).await[2] == "active" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(states(&mut d).await[2], "active");
    assert_eq!((sim.seen_of(1).startdt, sim.seen_of(2).startdt), (1, 1));
    switched_over(&mut d, 1).await;
}

#[tokio::test]
async fn a_station_that_does_not_answer_the_interrogation_after_a_switch_over_keeps_its_values() {
    let log = log::capture();
    let mut sim = station(2).await;
    let mut d = Iec104Driver::new(&device(&sim, 1, json!({"gi_timeout_s": 0.2}))).unwrap();
    d.connect().await.unwrap();
    until(&mut d, &["active", "standby"]).await;
    sim.set_behaviour_of(1, |b| b.gi_delay = Duration::from_millis(500));
    sim.unplug(0);
    eventually("the interrogation nobody answers", 10, || log.of("iec104.interrogation_unanswered").len() == 1).await;
    eventually("the switch-over", 10, || log.of("iec104.switchover").len() == 1).await;
    assert!(d.connected());
    // the next scan asks again, and says what is wrong as it does without a group
    assert!(matches!(read(&mut d).await, Err(DriverError::Comm(e)) if e.contains("no answer within 0.2 s")));
}

#[tokio::test]
async fn the_connection_is_lost_when_none_is_left_and_the_error_names_each() {
    let mut sim = station(2).await;
    let mut d = Iec104Driver::new(&device(&sim, 1, json!({"standby_retry_s": 60}))).unwrap();
    d.connect().await.unwrap();
    until(&mut d, &["active", "standby"]).await;
    sim.unplug(1);
    until(&mut d, &["active", "down"]).await;
    sim.unplug(0);
    let mut error = None;
    for _ in 0..500 {
        error = read(&mut d).await.err();
        if error.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let Some(DriverError::ConnectionLost(error)) = error else { panic!("{error:?}") };
    assert!((0..2).all(|i| error.contains(&format!("127.0.0.1:{}: ", sim.port_of(i)))), "{error}");
    assert!(!d.connected());
    let Err(DriverError::ConnectionLost(error)) = d.connect().await else { panic!("nobody is there") };
    assert!(error.contains("connect failed") && error.contains("; 127.0.0.1:"), "{error}");
    sim.plug_in(1).await.unwrap();
    d.connect().await.expect("the second alone is enough");
    assert_eq!(states(&mut d).await, ["down", "active"]);
}

fn with_tls(ca: &Authority, own: &Signed) -> Json {
    json!({"tls": true, "ca_file": ca.ca_file, "certificate": own.certificate, "private_key": own.private_key})
}

#[tokio::test]
async fn a_station_is_read_over_tls_1_2_and_1_3_with_a_certificate_on_both_sides() {
    let ca = Authority::new();
    let (rtu, client) = (ca.sign("rtu"), ca.sign("client"));
    for version in [&version::TLS12, &version::TLS13] {
        let sim = Iec104Sim::start_tls(ca.server(&rtu, version)).await.unwrap();
        fill(&sim);
        let mut d = Iec104Driver::new(&device(&sim, 0, with_tls(&ca, &client))).unwrap();
        d.connect().await.unwrap();
        assert_eq!(read(&mut d).await.unwrap()["level"].value, Some(Value::Float(1.5)), "{version:?}");
        assert!(sim.seen().tls_refused.is_empty() && sim.seen().forbidden.is_empty());
        d.close().await;
    }
}

#[tokio::test]
async fn a_redundancy_group_switches_over_with_tls_too() {
    let ca = Authority::new();
    let tls = ca.server(&ca.sign("rtu"), &version::TLS13);
    let mut sim = Iec104Sim::start_redundant(2, Some(tls)).await.unwrap();
    fill(&sim);
    let mut d = Iec104Driver::new(&device(&sim, 1, with_tls(&ca, &ca.sign("client")))).unwrap();
    d.connect().await.unwrap();
    until(&mut d, &["active", "standby"]).await;
    sim.unplug(0);
    until(&mut d, &["down", "active"]).await;
    switched_over(&mut d, 1).await;
    assert_eq!(sim.seen_of(1).interrogations, [(1, 20)]);
}

#[tokio::test]
async fn neither_side_takes_a_certificate_it_does_not_trust_and_no_message_has_a_key_in_it() {
    let log = log::capture();
    let (ca, other) = (Authority::new(), Authority::new());
    let client = ca.sign("client");
    for version in [&version::TLS12, &version::TLS13] {
        let sim = Iec104Sim::start_tls(ca.server(&ca.sign("rtu"), version)).await.unwrap();
        let connect = async |params: Json| {
            let mut d = Iec104Driver::new(&device(&sim, 0, params)).unwrap();
            d.connect().await.expect_err("refused").to_string()
        };
        let e = connect(with_tls(&other, &client)).await;
        assert!(e.contains("TLS: ") && e.contains("UnknownIssuer"), "the station is a stranger: {e}");
        connect(with_tls(&ca, &other.sign("stranger"))).await;
        eventually("the station refuses a stranger", 10, || sim.seen().tls_refused.len() == 2).await;
        let mut params = with_tls(&ca, &client);
        params["tls_server_name"] = json!("another-rtu");
        let e = connect(params).await;
        assert!(e.contains("another-rtu"), "a certificate for somebody else: {e}");
        let mut params = with_tls(&ca, &client);
        params["private_key"] = json!(ca.ca_file);
        let e = connect(params).await;
        assert!(e.contains(&format!("private_key {}: no private key", ca.ca_file)), "{e}");
        assert_eq!((sim.seen().startdt, sim.seen().i_frames), (0, 0), "no byte of the protocol without TLS");
    }
    let key = std::fs::read_to_string(&client.private_key).unwrap();
    assert!(!log.text().contains(key.lines().nth(1).unwrap()));
}

#[tokio::test]
async fn the_station_may_have_another_name_than_the_address_it_is_reached_at() {
    let ca = Authority::new();
    let sim = Iec104Sim::start_tls(ca.server(&ca.sign_for("rtu", &["rtu-7.example"]), &version::TLS13)).await.unwrap();
    let mut params = with_tls(&ca, &ca.sign("client"));
    let mut d = Iec104Driver::new(&device(&sim, 0, params.clone())).unwrap();
    assert!(d.connect().await.is_err(), "the certificate is not for 127.0.0.1");
    params["tls_server_name"] = json!("rtu-7.example");
    fill(&sim);
    let mut d = Iec104Driver::new(&device(&sim, 0, params)).unwrap();
    d.connect().await.unwrap();
}
