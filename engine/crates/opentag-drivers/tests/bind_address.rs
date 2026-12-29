//! `params.bind_address` and host names at every connect (D-781), for each driver family over TCP or UDP: a relay in
//! front of the simulator sees where the connection comes from, and a resolver hook moves a name to a second one.
//! OPC UA has its own file in its driver crate, where the server to test against is.

use std::net::{IpAddr, SocketAddr};

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::{Driver, DriverError};
use opentag_core::net::hooks::resolve_to;
use opentag_drivers::create_driver;
use opentag_testkit::ads::{AdsOptions, AdsSim};
use opentag_testkit::bacnet::{BacnetOptions, BacnetSim};
use opentag_testkit::dnp3::Dnp3Outstation;
use opentag_testkit::enip::{EnipOptions, EnipSim};
use opentag_testkit::iec104::Iec104Sim;
use opentag_testkit::logix::LogixSim;
use opentag_testkit::mc::McSim;
use opentag_testkit::modbus::ModbusSlave;
use opentag_testkit::relay::Relay;
use opentag_testkit::s7::S7Sim;
use opentag_testkit::wait::eventually;
use serde_json::{json, Value as Json};

/// Another loopback address than the one the operating system picks for 127.0.0.1: seen at the other end only when the
/// socket was bound to it. (Linux has all of 127.0.0.0/8; where it is missing these tests are not built.)
const LOCAL: &str = "127.0.0.2";
/// A documentation address: on no computer.
const ELSEWHERE: &str = "192.0.2.9";

/// Keeps the simulator alive.
type Sim = Box<dyn std::any::Any>;

#[derive(Clone)]
struct Case {
    what: &'static str,
    driver: &'static str,
    params: Json,
    /// An address for one tag. It is read after the connect, so that a UDP driver sends something.
    tag: (&'static str, DType),
    udp: bool,
    /// The driver's `connect()` succeeds against the simulator.
    connects: bool,
}

fn case(what: &'static str, driver: &'static str, params: Json, tag: (&'static str, DType)) -> Case {
    Case { what, driver, params, tag, udp: false, connects: true }
}

/// The relay in front of a new simulator of the case.
async fn relay(c: &Case) -> (Relay, Option<Sim>) {
    fn at(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }
    let (upstream, sim): (Option<SocketAddr>, Option<Sim>) = match (c.driver, c.udp) {
        ("modbus_tcp", _) => {
            let s = ModbusSlave::start().await.unwrap();
            (Some(s.addr()), Some(Box::new(s)))
        }
        ("modbus_rtu", _) => {
            let s = ModbusSlave::start_rtu(&[1]).await.unwrap();
            (Some(s.addr()), Some(Box::new(s)))
        }
        ("ab_logix", _) => {
            let s = LogixSim::start(&[]).await.unwrap();
            (Some(s.addr()), Some(Box::new(s)))
        }
        ("enip", _) => {
            let s = EnipSim::start(EnipOptions::default()).await.unwrap();
            (Some(s.addr()), Some(Box::new(s)))
        }
        ("s7", _) => {
            let s = S7Sim::start().await.unwrap();
            (Some(s.addr()), Some(Box::new(s)))
        }
        ("melsec_mc", false) => {
            let s = McSim::start().await.unwrap();
            (Some(s.addr()), Some(Box::new(s)))
        }
        ("ads", _) => {
            let s = AdsSim::start(AdsOptions::default()).await.unwrap();
            (Some(at(s.port())), Some(Box::new(s)))
        }
        ("dnp3", false) => {
            let s = Dnp3Outstation::start(10, 1).await.unwrap();
            (Some(at(s.port())), Some(Box::new(s)))
        }
        ("dnp3", true) => {
            let s = Dnp3Outstation::start_udp(10, 1).await.unwrap();
            (Some(at(s.port())), Some(Box::new(s)))
        }
        ("iec104", _) => {
            let s = Iec104Sim::start().await.unwrap();
            (Some(at(s.port())), Some(Box::new(s)))
        }
        ("bacnet_ip", _) => {
            let s = BacnetSim::start(BacnetOptions::default()).await.unwrap();
            (Some(at(s.port())), Some(Box::new(s)))
        }
        // no simulator here (ab_df1, omron_fins, MC over UDP): the peer address is all that is looked at
        _ => (None, None),
    };
    (Relay::start(upstream).await.unwrap(), sim)
}

fn cases() -> Vec<Case> {
    let word = ("400001", DType::Uint16);
    let dnp3 = json!({"master_address": 1, "outstation_address": 10});
    let mut dnp3_udp = dnp3.clone();
    dnp3_udp["transport"] = json!("udp");
    let quick = json!({"t1_s": 2, "t2_s": 0.5, "t3_s": 30, "gi_timeout_s": 3});
    vec![
        case("Modbus TCP", "modbus_tcp", json!({}), word),
        case("Modbus RTU over TCP", "modbus_rtu", json!({"unit_id": 1}), word),
        case("DF1 over TCP", "ab_df1", json!({"transport": "tcp"}), ("N7:0", DType::Int16)),
        case("CIP, Logix", "ab_logix", json!({}), ("Speed", DType::Int32)),
        case("CIP, EtherNet/IP", "enip", json!({}), ("@1/1/1", DType::Uint16)),
        case("S7", "s7", json!({}), ("DB1.DBW0", DType::Uint16)),
        case("MC over TCP", "melsec_mc", json!({}), ("D100", DType::Uint16)),
        Case { udp: true, ..case("MC over UDP", "melsec_mc", json!({"protocol": "udp"}), ("D100", DType::Uint16)) },
        Case { udp: true, ..case("FINS over UDP", "omron_fins", json!({"dest_node": 1}), ("D100", DType::Uint16)) },
        Case {
            connects: false,
            ..case("FINS over TCP", "omron_fins", json!({"transport": "tcp", "dest_node": 1}), ("D100", DType::Uint16))
        },
        case("ADS", "ads", json!({"ams_net_id": "127.0.0.1.1.1"}), ("MAIN.x", DType::Int16)),
        case("DNP3 over TCP", "dnp3", dnp3, ("AI:0", DType::Float32)),
        Case { udp: true, ..case("DNP3 over UDP", "dnp3", dnp3_udp, ("AI:0", DType::Float32)) },
        case("IEC 104", "iec104", quick, ("1", DType::Float32)),
        Case { udp: true, ..case("BACnet/IP", "bacnet_ip", json!({}), ("AI:1", DType::Float32)) },
    ]
}

fn device(c: &Case, host: &str, port: u16, bind: Option<&str>) -> Device {
    let name = c.what.replace([' ', '/', ','], "_");
    let tags = vec![Tag::new("T", c.tag.0, c.tag.1)];
    let mut d = Device::new(&format!("BIND/{name}"), "BIND", &name, c.driver, host, i64::from(port), tags);
    d.params = c.params.as_object().unwrap().clone();
    if let Some(bind) = bind {
        d.params.insert("bind_address".into(), json!(bind));
    }
    d.timeout_ms = 1500;
    d
}

/// Connect, and for a driver that sends nothing until then, read once (which may time out and drop the connection).
/// Also the address the driver says it reached.
async fn connect(c: &Case, driver: &mut Box<dyn Driver>, device: &Device) -> Option<SocketAddr> {
    let connected: Result<(), DriverError> = driver.connect().await;
    assert_eq!(connected.is_ok(), c.connects, "{}: {connected:?}", c.what);
    let reached = driver.peer_address();
    if c.udp {
        let tags: Vec<&Tag> = device.tags.iter().collect();
        let _ = driver.read(driver.plan(&tags).blocks[0].clone().as_ref()).await;
    }
    reached
}

async fn seen(c: &Case, relay: &Relay) -> Vec<IpAddr> {
    eventually(c.what, 10, || !relay.peers().is_empty()).await;
    relay.peers().iter().map(SocketAddr::ip).collect()
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn every_driver_leaves_from_the_bind_address() {
    let local: IpAddr = LOCAL.parse().unwrap();
    for c in cases() {
        let (relay, _sim) = relay(&c).await;
        let d = device(&c, "127.0.0.1", relay.addr().port(), Some(LOCAL));
        let mut driver = create_driver(&d).unwrap();
        let reached = connect(&c, &mut driver, &d).await;
        let from = seen(&c, &relay).await;
        assert!(from.iter().all(|ip| *ip == local), "{}: came from {from:?}", c.what);
        if c.connects {
            assert_eq!(reached, Some(relay.addr()), "{}", c.what);
        }
        driver.close().await;
        assert_eq!(driver.peer_address(), None, "{}: after close", c.what);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_this_computer_does_not_have_fails_and_nothing_is_sent() {
    for c in cases() {
        let (relay, _sim) = relay(&c).await;
        let d = device(&c, "127.0.0.1", relay.addr().port(), Some(ELSEWHERE));
        let mut driver = create_driver(&d).unwrap();
        match driver.connect().await {
            Err(e) => assert!(e.to_string().contains(ELSEWHERE), "{}: {e}", c.what),
            Ok(()) => panic!("{}: connected", c.what),
        }
        assert_eq!(relay.peers(), Vec::<SocketAddr>::new(), "{}: something was sent over another address", c.what);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_moves_is_looked_up_again_at_the_next_connect() {
    for (i, c) in cases().into_iter().enumerate() {
        let name = format!("moving-{i}.device.invalid");
        let ((first, _a), (second, _b)) = (relay(&c).await, relay(&c).await);
        resolve_to(&name, &[first.addr()]);
        let d = device(&c, &name, first.addr().port(), None);
        let mut driver = create_driver(&d).unwrap();
        connect(&c, &mut driver, &d).await;
        seen(&c, &first).await;
        assert_eq!(second.peers(), Vec::<SocketAddr>::new(), "{}", c.what);
        driver.close().await;

        // the record moves; the same driver object, as the worker keeps it
        resolve_to(&name, &[second.addr()]);
        let reached = connect(&c, &mut driver, &d).await;
        seen(&c, &second).await;
        if c.connects {
            assert_eq!(reached, Some(second.addr()), "{}", c.what);
        }
        driver.close().await;
    }
}

/// libplctag opens its own connection: the driver hands it the address it has just looked up.
#[tokio::test(flavor = "multi_thread")]
async fn pccc_over_ethernet_ip_follows_the_name_too() {
    let c = case("PCCC", "ab_pccc", json!({}), ("N7:0", DType::Int16));
    let name = "moving-pccc.device.invalid";
    let (first, second) = (Relay::start(None).await.unwrap(), Relay::start(None).await.unwrap());
    let mut d = device(&c, name, first.addr().port(), None);
    d.timeout_ms = 300;
    let mut driver = create_driver(&d).unwrap();
    let block = driver.plan(&d.tags.iter().collect::<Vec<_>>()).blocks[0].clone();
    for relay in [&first, &second] {
        resolve_to(name, &[relay.addr()]);
        driver.connect().await.unwrap();
        assert_eq!(driver.peer_address(), Some(relay.addr()));
        let _ = driver.read(block.as_ref()).await; // no answer: a timeout
                                                   // the driver's own probe, and libplctag's session
        eventually("libplctag to connect", 10, || relay.peers().len() >= 2).await;
        driver.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_standby_connections_of_an_iec_104_group_leave_from_the_bind_address_too() {
    #[cfg(target_os = "linux")]
    {
        let c = cases().into_iter().find(|c| c.driver == "iec104").unwrap();
        let sim = Iec104Sim::start_redundant(2, None).await.unwrap();
        let relays = [
            Relay::start(Some(SocketAddr::from(([127, 0, 0, 1], sim.port_of(0))))).await.unwrap(),
            Relay::start(Some(SocketAddr::from(([127, 0, 0, 1], sim.port_of(1))))).await.unwrap(),
        ];
        let mut d = device(&c, "127.0.0.1", relays[0].addr().port(), Some(LOCAL));
        d.params.insert("standby_connections".into(), json!([relays[1].addr().to_string()]));
        let mut driver = create_driver(&d).unwrap();
        driver.connect().await.unwrap();
        for relay in &relays {
            eventually("both connections of the group", 10, || !relay.peers().is_empty()).await;
            assert!(relay.peers().iter().all(|p| p.ip() == LOCAL.parse::<IpAddr>().unwrap()), "{:?}", relay.peers());
        }
        driver.close().await;
    }
}

#[test]
fn a_bind_address_is_refused_where_it_cannot_be_used() {
    let refused = |driver: &str, params: Json| {
        let mut d = Device::new("B/D", "B", "D", driver, "192.0.2.10", 1000, vec![]);
        d.params = params.as_object().unwrap().clone();
        create_driver(&d).err().unwrap_or_else(|| panic!("{driver}: accepted {:?}", d.params))
    };
    // not an address: every driver says so
    for driver in opentag_drivers::compiled_in() {
        let e = refused(driver, json!({"bind_address": "eth0"}));
        assert!(e.contains("params.bind_address: 'eth0' is not an IPv4 or IPv6 address"), "{driver}: {e}");
    }
    // libraries that open their own socket
    assert!(refused("ab_pccc", json!({"bind_address": LOCAL})).contains("libplctag opens its own socket"));
    assert!(refused("snmp", json!({"bind_address": LOCAL})).contains("its SNMP library opens its own socket"));
    let mut serial = Device::new("B/S", "B", "S", "modbus_rtu", "/dev/ttyS0", 0, vec![]);
    serial.params = json!({"transport": "serial", "bind_address": LOCAL}).as_object().unwrap().clone();
    let mut driver = create_driver(&serial);
    let e = match &mut driver {
        Err(e) => e.clone(),
        Ok(d) => tokio::runtime::Runtime::new().unwrap().block_on(d.connect()).unwrap_err().to_string(),
    };
    assert!(e.contains("has no meaning for a serial port"), "{e}");
    // BACnet/IP is IPv4, and a local Who-Is discovery needs to hear broadcasts
    assert!(refused("bacnet_ip", json!({"bind_address": "::1"})).contains("BACnet/IP is IPv4"));
    let discover = json!({"bind_address": LOCAL, "discover": true, "device_instance": 5});
    assert!(refused("bacnet_ip", discover).contains("cannot be used with discover without a bbmd"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_host_of_the_other_family_is_an_error() {
    let c = cases().into_iter().next().unwrap();
    let mut driver = create_driver(&device(&c, "127.0.0.1", 9, Some("::1"))).unwrap();
    let e = driver.connect().await.unwrap_err().to_string();
    assert!(e.contains("has no IPv6 address"), "{e}");
}

/// The device form of the web UI is made from the catalogues: the field is offered exactly where it works.
#[test]
fn the_catalogues_offer_bind_address_where_it_can_be_used() {
    let without: Vec<String> = opentag_drivers::catalogue()
        .iter()
        .filter(|e| e["params_schema"]["properties"]["bind_address"].is_null())
        .map(|e| e["name"].as_str().unwrap().to_string())
        .collect();
    let mut without: Vec<&str> = without.iter().map(String::as_str).collect();
    without.sort_unstable();
    assert_eq!(without, ["ab_pccc", "simulator", "snmp"]);
}
