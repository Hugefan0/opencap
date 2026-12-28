//! The driver against a **lib60870-C** 2.4.1 station, a CS 104 server written by someone else (ADR-0017, D-348).
//!
//! lib60870 is GPL-3.0. It is used here only as an independent test peer: `tests/lib60870_peer/build.sh` clones and
//! builds it in CI into a throwaway executable (`peer.c` is ours, it only calls lib60870's API), and this test starts
//! that executable as a **separate process** and talks to it over TCP. Nothing of lib60870 is linked into opentag,
//! copied into the repository or shipped (owner decision, `docs/adr/0017-iec104-native-rust-subset.md`).
//!
//! The peer prints every message it receives. Only I frames of type 100 (general interrogation) and 101 (counter
//! interrogation) may arrive, and the peer prints `FORBIDDEN` for any command it is asked to execute.
//!
//! `OPENTAG_IEC104_PEER` names the executable. Without it the tests print that they are skipped and pass, unless
//! `OPENTAG_REQUIRE_IEC104_PEER` is set: `.github/workflows/iec104-peer.yml` builds the peer and sets both, so a
//! missing peer fails there instead of skipping.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::Driver;
use opentag_core::value::{Quality, TagValue, Value};
use opentag_driver_iec104::Iec104Driver;
use opentag_testkit::pki::Authority;
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};

struct Peer {
    child: Child,
    port: u16,
    log: PathBuf,
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.log);
    }
}

impl Peer {
    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    /// The octets of every message the peer received.
    fn received(&self) -> Vec<Vec<u8>> {
        self.lines()
            .iter()
            .filter_map(|l| l.strip_prefix("RCVD: "))
            .map(|h| (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).expect("hex")).collect())
            .collect()
    }

    /// Type ids of the I frames the peer received.
    fn asdu_types(&self) -> Vec<u8> {
        self.received().iter().filter(|f| f.len() > 6 && f[2] & 1 == 0).map(|f| f[6]).collect()
    }
}

fn required() -> bool {
    std::env::var_os("OPENTAG_REQUIRE_IEC104_PEER").is_some()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn start() -> Option<Peer> {
    start_with(&[])
}

fn start_with(options: &[&str]) -> Option<Peer> {
    let Some(exe) = std::env::var_os("OPENTAG_IEC104_PEER").filter(|p| std::path::Path::new(p).is_file()) else {
        assert!(!required(), "OPENTAG_REQUIRE_IEC104_PEER is set but OPENTAG_IEC104_PEER names no executable");
        eprintln!("skipped: no lib60870 peer (tests/lib60870_peer/build.sh <dir>, then OPENTAG_IEC104_PEER=<dir>/iec104-peer)");
        return None;
    };
    let port = free_port();
    let log = std::env::temp_dir().join(format!("opentag-iec104-peer-{}-{port}.log", std::process::id()));
    let out = std::fs::File::create(&log).expect("log file");
    // CP56Time2a of the peer is local time: the vectors are UTC
    let child = Command::new(exe)
        .arg(port.to_string())
        .args(options)
        .env("TZ", "UTC")
        .stdout(Stdio::from(out))
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start the peer");
    let peer = Peer { child, port, log };
    // not a TCP connect: a station of one redundancy group would take it for the controlling station
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until {
        if peer.lines().iter().any(|l| l.starts_with("listening on")) {
            return Some(peer);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the peer did not report that it listens on port {port}");
}

fn device(port: u16, cas: &[u16], tags: Vec<Tag>) -> Device {
    let mut d = Device::new("S/Peer", "S", "Peer", "iec104", "127.0.0.1", i64::from(port), tags);
    d.params = json!({"common_addresses": cas, "time_zone": "UTC", "t1_s": 5, "t2_s": 1, "t3_s": 30,
        "gi_timeout_s": 5})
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

fn tags() -> Vec<Tag> {
    vec![
        tag("f", "1.100", DType::Float32),
        tag("iv", "1.101", DType::Float32),
        tag("nt", "1.102", DType::Float32),
        tag("iv_bit", "1.101.IV", DType::Bool),
        tag("nt_bit", "1.102.NT", DType::Bool),
        tag("f56", "1.103", DType::Float32),
        tag("f56_time", "1.103.TIME", DType::String),
        tag("f24", "1.110", DType::Float32),
        tag("dp", "1.104.DP", DType::Bool),
        tag("st", "1.105", DType::Int16),
        tag("na", "1.106", DType::Float64),
        tag("nb", "1.107.NB", DType::Int16),
        tag("bo", "1.108.BO", DType::Uint32),
        tag("sp", "1.109", DType::Bool),
        tag("sb", "1.109.SB", DType::Bool),
        tag("bl", "1.109.BL", DType::Bool),
        tag("it", "1.200.IT", DType::Int32),
        tag("ca2", "2.1", DType::Float32),
        tag("ca3", "3.1", DType::Float32),
        tag("gone", "1.999", DType::Float32),
    ]
}

fn float(v: &TagValue) -> f64 {
    match &v.value {
        Some(Value::Float(f)) => *f,
        other => panic!("not a float: {other:?}"),
    }
}

#[tokio::test]
async fn values_qualities_and_times_come_from_a_foreign_station() {
    let Some(peer) = start() else { return };
    let tags = tags();
    let mut d = Iec104Driver::new(&device(peer.port, &[1, 2, 3], tags.clone())).unwrap();
    d.connect().await.expect("connect to the peer");
    let v = read(&mut d, &tags).await;

    assert_eq!((float(&v["f"]), v["f"].quality), (231.5, Quality::Good));
    // IV makes the value bad, NT makes it stale; the quality bits read back as bits
    assert_eq!(v["iv"].quality, Quality::BadDecode);
    assert_eq!(v["nt"].quality, Quality::Stale);
    assert_eq!(v["iv_bit"].value, Some(Value::Bool(true)));
    assert_eq!(v["nt_bit"].value, Some(Value::Bool(true)));
    // CP56Time2a, as lib60870 encoded 2026-06-15 12:30:01.500 UTC
    assert_eq!(float(&v["f56"]), 3.25);
    assert_eq!(v["f56"].source_ts.unwrap().to_rfc3339(), "2026-06-15T12:30:01.500+00:00");
    assert_eq!(v["f56_time"].value, Some(Value::Str("2026-06-15T12:30:01.500Z".into())));
    // CP24Time2a: minute 30, 1.500 s, in the hour nearest now
    assert_eq!(float(&v["f24"]), 4.5);
    let t = v["f24"].source_ts.unwrap();
    assert_eq!(
        (t - chrono::DurationRound::duration_trunc(t, chrono::Duration::hours(1)).unwrap()).num_milliseconds(),
        30 * 60_000 + 1500
    );
    assert!((chrono::Utc::now() - t).num_minutes().abs() <= 31);

    assert_eq!(v["dp"].value, Some(Value::Bool(true)));
    assert_eq!(v["st"].value, Some(Value::Int(-5)));
    assert_eq!(float(&v["na"]), 0.5);
    assert_eq!(v["nb"].value, Some(Value::Int(-1234)));
    assert_eq!(v["bo"].value, Some(Value::Int(0xDEAD_BEEF)));
    // SB and BL are information, not a bad value
    assert_eq!((v["sp"].value.clone(), v["sp"].quality), (Some(Value::Bool(true)), Quality::Good));
    assert_eq!(v["sb"].value, Some(Value::Bool(true)));
    assert_eq!(v["bl"].value, Some(Value::Bool(true)));
    // the counter interrogation
    assert_eq!((v["it"].value.clone(), v["it"].quality), (Some(Value::Int(123_456)), Quality::Good));
    // a second common address, and one the station does not know (COT 46)
    assert_eq!(float(&v["ca2"]), 7.0);
    assert_eq!(v["ca3"].quality, Quality::BadConfig, "the station refused common address 3");
    assert_eq!(v["gone"].quality, Quality::BadConfig, "an object the station does not report");

    d.close().await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !peer.received().iter().any(|f| f.get(2) == Some(&0x13)) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // what the peer saw: a read-only controlling station
    let lines = peer.lines();
    assert!(!lines.iter().any(|l| l.starts_with("FORBIDDEN")), "the peer was sent a command: {lines:?}");
    let types = peer.asdu_types();
    assert!(types.contains(&100) && types.contains(&101), "{types:?}");
    assert!(types.iter().all(|t| [100, 101].contains(t)), "an ASDU other than an interrogation was sent: {types:?}");
    assert!(lines.iter().any(|l| l == "COUNTER qcc=5"), "RQT 5 (general counter request), FRZ 0: {lines:?}");
    let u: Vec<u8> = peer.received().iter().filter(|f| f.len() == 6 && f[2] & 3 == 3).map(|f| f[2]).collect();
    assert!(u.contains(&0x07) && u.contains(&0x13), "STARTDT act and STOPDT act: {u:x?}");
}

#[tokio::test]
async fn a_spontaneous_update_arrives_without_a_new_interrogation() {
    let Some(peer) = start() else { return };
    let tags = vec![tag("f", "1.100", DType::Float32)];
    let mut d = Iec104Driver::new(&device(peer.port, &[1], tags.clone())).unwrap();
    d.connect().await.expect("connect");
    let first = float(&read(&mut d, &tags).await["f"]);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let now = float(&read(&mut d, &tags).await["f"]);
        if now > first {
            break;
        }
        assert!(Instant::now() < deadline, "the peer's spontaneous update (COT 3) never arrived");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let interrogations = peer.asdu_types().iter().filter(|t| **t == 100).count();
    assert_eq!(interrogations, 1, "the update came by itself, not from another interrogation");
    d.close().await;
}

#[tokio::test]
async fn a_station_that_is_not_there_is_a_connection_error() {
    let port = free_port();
    let tags = vec![tag("f", "1.100", DType::Float32)];
    let mut d = Iec104Driver::new(&device(port, &[1], tags)).unwrap();
    assert!(d.connect().await.is_err());
}

#[tokio::test]
async fn a_foreign_station_is_read_over_tls_1_2_and_1_3_and_wants_a_certificate() {
    let (ca, other) = (Authority::new(), Authority::new());
    let (station, client, stranger) = (ca.sign("station"), ca.sign("client"), other.sign("stranger"));
    for version in ["12", "13"] {
        let options = ["tls", &ca.ca_file, &station.certificate, &station.private_key, version];
        let Some(peer) = start_with(&options) else { return };
        let tags = vec![tag("ca2", "2.1", DType::Float32)];
        let over_tls = |trusted: &Authority, own: &opentag_testkit::pki::Signed| {
            let mut d = device(peer.port, &[2], tags.clone());
            for (key, value) in [
                ("tls", json!(true)),
                ("ca_file", json!(trusted.ca_file)),
                ("certificate", json!(own.certificate)),
                ("private_key", json!(own.private_key)),
            ] {
                d.params.insert(key.into(), value);
            }
            Iec104Driver::new(&d).unwrap()
        };
        let mut d = over_tls(&ca, &client);
        d.connect().await.unwrap_or_else(|e| panic!("TLS {version}: {e}"));
        assert_eq!(float(&read(&mut d, &tags).await["ca2"]), 7.0, "TLS {version}");
        d.close().await;
        assert!(over_tls(&ca, &stranger).connect().await.is_err(), "TLS {version}: a client of another authority");
        assert!(over_tls(&other, &client).connect().await.is_err(), "TLS {version}: a station of another authority");
    }
}

#[tokio::test]
async fn a_foreign_station_gives_its_data_to_the_standby_connection_when_the_first_breaks() {
    let Some(peer) = start() else { return };
    // the first connection goes through a relay, which breaks
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (first, port) = (relay.local_addr().unwrap().port(), peer.port);
    let path = tokio::spawn(async move {
        let (mut near, _) = relay.accept().await.unwrap();
        let mut far = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
    });
    let tags = vec![tag("f", "1.100", DType::Float32)];
    let mut device = device(first, &[1], tags.clone());
    device.params.insert("standby_connections".into(), json!([format!("127.0.0.1:{port}")]));
    let mut d = Iec104Driver::new(&device).unwrap();
    d.connect().await.expect("connect");
    let deadline = Instant::now() + Duration::from_secs(20);
    let wait_for = async |states: [&str; 2], d: &mut Iec104Driver| loop {
        assert_eq!(read(d, &tags).await["f"].quality, Quality::Good);
        let connections = d.identity().await["connections"].clone();
        if [0, 1].map(|i| connections[i]["state"].clone()) == states {
            break;
        }
        assert!(Instant::now() < deadline, "not {states:?}: {connections}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    wait_for(["active", "standby"], &mut d).await;
    path.abort();
    wait_for(["down", "active"], &mut d).await;
    let interrogations = || peer.asdu_types().iter().filter(|t| **t == 100).count();
    let interrogated = Instant::now() + Duration::from_secs(10);
    while interrogations() < 2 {
        assert!(Instant::now() < interrogated, "the station is interrogated again after the switch-over");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    d.close().await;
}
