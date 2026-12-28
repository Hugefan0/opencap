//! Redundancy groups and TLS of the IEC 104 server (D-772): what a control centre with more than one connection sees, from raw
//! octets and from opentag's own client driver.

mod rig;

use std::sync::Arc;
use std::time::Duration;

use opentag_core::config::iec104_server::{Iec104RedundancyGroup, Iec104ServerCfg, Iec104ServerTls};
use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::Driver;
use opentag_core::store::TagStore;
use opentag_core::value::{Quality, Value};
use opentag_driver_iec104::Iec104Driver;
use opentag_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opentag_north::server::{Server, ServerReport};
use opentag_north_iec104::Iec104North;
use opentag_testkit::log;
use opentag_testkit::pki::{Authority, Signed};
use opentag_testkit::wait::eventually;
use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio_rustls::rustls::{version, SupportedProtocolVersion};

use rig::*;

const QUIET: Duration = Duration::from_millis(200);

/// A client that connects from this address of the loopback network.
async fn from(ip: &str, port: u16) -> Raw {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(format!("{ip}:0").parse().unwrap()).unwrap();
    Raw { stream: socket.connect(([127, 0, 0, 1], port).into()).await.unwrap() }
}

async fn start(c: &mut Raw) {
    c.send(&STARTDT_ACT).await;
    assert_eq!(c.frame().await, STARTDT_CON.to_vec());
}

async fn answers_a_test_frame(c: &mut Raw) {
    c.send(&TESTFR_ACT).await;
    assert_eq!(c.frame().await, TESTFR_CON.to_vec());
}

fn group(name: &str, clients: &[&str]) -> Iec104RedundancyGroup {
    Iec104RedundancyGroup { name: name.into(), clients: clients.iter().map(|c| c.to_string()).collect() }
}

fn groups_of(r: &Rig) -> Json {
    r.status.snapshot()["redundancy_groups"].clone()
}

#[tokio::test]
async fn one_connection_of_a_group_has_the_data_and_the_others_carry_test_frames_only() {
    let log = log::capture();
    let r = rig(|c| {
        c.redundancy_groups =
            vec![group("Control centre", &["127.0.0.1", "127.0.0.2"]), group("Backup", &["127.0.0.3"])];
    })
    .await;
    let (mut one, mut two, mut other) =
        (from("127.0.0.1", r.port).await, from("127.0.0.2", r.port).await, from("127.0.0.3", r.port).await);
    start(&mut one).await;
    start(&mut other).await;
    r.set("Run", Value::Bool(false));
    one.next_i().await;
    other.next_i().await;
    answers_a_test_frame(&mut two).await;
    two.silence(QUIET).await;

    // the second is started: the first is as after a STOPDT, and stays open
    start(&mut two).await;
    let running = r.status.clone();
    eventually("one started connection in each group", 5, || running.snapshot()["data_transfer_started"] == 2).await;
    r.set("Run", Value::Bool(true));
    two.next_i().await;
    other.next_i().await;
    answers_a_test_frame(&mut one).await;
    one.silence(QUIET).await;
    let peer = |c: &Raw| json!(c.stream.local_addr().unwrap().to_string());
    assert_eq!(
        groups_of(&r),
        json!([{"name": "Control centre", "started": peer(&two), "switchovers": 1},
               {"name": "Backup", "started": peer(&other), "switchovers": 0}])
    );
    let lines = log.of("iec104_server.switchover");
    assert_eq!(lines.len(), 1);
    assert_eq!(
        (&lines[0]["group"], &lines[0]["peer"], &lines[0]["previous"]),
        (&json!("Control centre"), &peer(&two), &peer(&one))
    );

    // back again, with the interrogation that a master sends after a switch
    start(&mut one).await;
    one.send(&i_frame(0, 1, "64 01 06 00 01 00 00 00 00 14")).await;
    assert_eq!(one.next_i().await.1[0], 0x64);
    assert_eq!(groups_of(&r)[0]["switchovers"], 2);
    // and a request over the one that is stopped now breaks the protocol
    eventually("the second is stopped", 5, || running.snapshot()["data_transfer_started"] == 2).await;
    two.send(&i_frame(0, 1, "64 01 06 00 01 00 00 00 00 14")).await;
    assert!(two.closed().await);
    r.stop().await;
}

#[tokio::test]
async fn a_group_whose_connection_is_gone_has_none_and_the_next_one_counts() {
    let r = rig(|c| c.redundancy_groups = vec![group("A", &["127.0.0.1", "127.0.0.2"])]).await;
    let mut one = from("127.0.0.1", r.port).await;
    start(&mut one).await;
    drop(one);
    let status = r.status.clone();
    eventually("nobody", 5, || status.snapshot()["redundancy_groups"][0]["started"].is_null()).await;
    assert_eq!(r.status.snapshot()["data_transfer_started"], 0);
    // the same client again: a break and no switch-over
    let mut one = from("127.0.0.1", r.port).await;
    start(&mut one).await;
    assert_eq!(groups_of(&r)[0]["switchovers"], 0);
    one.send(&STOPDT_ACT).await;
    assert_eq!(one.frame().await, STOPDT_CON.to_vec());
    assert!(groups_of(&r)[0]["started"].is_null());
    let mut two = from("127.0.0.2", r.port).await;
    start(&mut two).await;
    assert_eq!(groups_of(&r)[0]["switchovers"], 1);
    r.stop().await;
}

#[tokio::test]
async fn clients_in_no_group_all_have_the_data_as_before() {
    let r = rig(|_| {}).await;
    let (mut one, mut two) = (Raw::started(r.port).await, Raw::started(r.port).await);
    r.set("Run", Value::Bool(false));
    one.next_i().await;
    two.next_i().await;
    assert_eq!(r.status.snapshot()["data_transfer_started"], 2);
    assert!(r.status.snapshot().get("redundancy_groups").is_none());
    r.stop().await;
}

// ------------------------------------------------------------------------------------------------------------ TLS

fn tls(ca: &Authority, own: &Signed) -> Iec104ServerTls {
    Iec104ServerTls {
        enabled: true,
        ca_file: Some(ca.ca_file.clone()),
        certificate: Some(own.certificate.clone()),
        private_key: Some(own.private_key.clone()),
    }
}

/// STARTDT and its confirmation over TLS of this version, from a client that is not made with `opentag-tls`.
async fn startdt(ca: &Authority, own: Option<&Signed>, v: &'static SupportedProtocolVersion, port: u16) -> bool {
    let connector = tokio_rustls::TlsConnector::from(ca.client(own, v));
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let Ok(mut s) = connector.connect("localhost".try_into().unwrap(), stream).await else { return false };
    let mut answer = [0; 6];
    let talk = async {
        s.write_all(&STARTDT_ACT).await?;
        s.flush().await?;
        s.read_exact(&mut answer).await
    };
    talk.await.is_ok() && answer == STARTDT_CON
}

#[tokio::test]
async fn a_client_with_a_certificate_of_the_authority_is_served_over_tls_1_2_and_1_3() {
    let ca = Authority::new();
    let r = rig(|c| c.tls = tls(&ca, &ca.sign("server"))).await;
    let client = ca.sign("client");
    assert!(startdt(&ca, Some(&client), &version::TLS12, r.port).await);
    assert!(startdt(&ca, Some(&client), &version::TLS13, r.port).await);
    r.stop().await;
}

#[tokio::test]
async fn a_client_without_such_a_certificate_gets_no_octet_and_is_logged() {
    let log = log::capture();
    let (ca, other) = (Authority::new(), Authority::new());
    let own = ca.sign("server");
    let r = rig(|c| {
        c.tls = tls(&ca, &own);
        c.t1_s = 1.0;
        c.t2_s = 0.5;
    })
    .await;
    for v in [&version::TLS12, &version::TLS13] {
        assert!(!startdt(&ca, None, v, r.port).await, "no certificate");
        assert!(!startdt(&ca, Some(&other.sign("stranger")), v, r.port).await, "one of another authority");
    }
    // no TLS at all
    let mut plain = Raw::connect(r.port).await;
    plain.send(&STARTDT_ACT).await;
    assert!(plain.closed().await);
    // and nothing at all: the place is free again after t1
    let mut silent = Raw::connect(r.port).await;
    assert!(silent.closed().await);
    let status = r.status.clone();
    eventually("every connection ended", 5, || status.snapshot()["connections"]["current"] == 0).await;
    let refused = log.of("iec104_server.tls_refused");
    assert_eq!(refused.len(), 6, "{refused:?}");
    assert!(refused.iter().all(|l| l["peer"].as_str().unwrap().starts_with("127.0.0.1:")));
    assert_eq!(refused[5]["error"], "no TLS handshake within t1");
    let v = r.status.snapshot();
    assert!(v["last_error"].as_str().unwrap().contains("TLS: "), "{v}");
    assert_eq!(v["data_transfer_started"], 0);
    let key = std::fs::read_to_string(&own.private_key).unwrap();
    assert!(!log.text().contains(key.lines().nth(1).unwrap()));
    r.stop().await;
}

#[tokio::test]
async fn a_server_whose_key_cannot_be_read_does_not_start_and_says_which_file() {
    let ca = Authority::new();
    let mut cfg: Iec104ServerCfg = base_cfg();
    cfg.tls = tls(&ca, &ca.sign("server"));
    cfg.tls.private_key = Some("/no/such/server.key".into());
    let north = Iec104North::new(cfg, &[device()]).unwrap();
    let status = north.status();
    let store = Arc::new(TagStore::with_options(64, None));
    let ctx = NorthContext::new("iec104", store.reader(), DeviceStatusReader::new(|_| None));
    let error = Box::new(north).run(ctx).await.unwrap_err().to_string();
    assert!(error.contains("private_key /no/such/server.key"), "{error}");
    let v = status.snapshot();
    assert_eq!(v["running"], false);
    assert!(v["last_error"].as_str().unwrap().contains("/no/such/server.key"), "{v}");
}

#[tokio::test]
async fn the_driver_goes_over_to_its_standby_connection_when_the_path_of_the_first_breaks() {
    let ca = Authority::new();
    let r = rig(|c| {
        c.tls = tls(&ca, &ca.sign("server"));
        c.redundancy_groups = vec![group("A", &["127.0.0.1"])];
    })
    .await;
    // the first connection goes through a relay, which breaks
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (first, port) = (relay.local_addr().unwrap().port(), r.port);
    let path = tokio::spawn(async move {
        let (mut near, _) = relay.accept().await.unwrap();
        let mut far = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
    });
    let client = ca.sign("client");
    let tags = [Tag::new("Level", "1.1001", DType::Float32)];
    let mut d = Device::new("S/Server", "S", "Server", "iec104", "127.0.0.1", i64::from(first), tags.to_vec());
    d.params = json!({
        "standby_connections": [format!("127.0.0.1:{port}")], "standby_retry_s": 0.1, "time_zone": "UTC",
        "t1_s": 2, "t2_s": 1, "t3_s": 5, "gi_timeout_s": 5, "tls": true,
        "ca_file": ca.ca_file, "certificate": client.certificate, "private_key": client.private_key
    })
    .as_object()
    .unwrap()
    .clone();
    let mut driver = Iec104Driver::new(&d).unwrap();
    let plan = driver.plan(&tags.iter().collect::<Vec<_>>());
    driver.connect().await.unwrap();
    let status = r.status.clone();
    eventually("both connections", 10, || status.snapshot()["connections"]["current"] == 2).await;
    assert_eq!(status.snapshot()["data_transfer_started"], 1);

    r.set("Level", Value::Float(20.0));
    path.abort();
    for left in (0..500).rev() {
        let level = driver.read(&*plan.blocks[0]).await.expect("the standby takes over").remove("Level").unwrap();
        assert_eq!(level.quality, Quality::Good);
        if level.value == Some(Value::Float(20.0)) && driver.identity().await["switchovers"] == 1 {
            break;
        }
        assert!(left > 0, "no switch-over: {level:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let started = groups_of(&r)[0]["started"].clone();
    assert!(started.is_string() && status.snapshot()["data_transfer_started"] == 1, "{started}");
    driver.close().await;
    r.stop().await;
}
