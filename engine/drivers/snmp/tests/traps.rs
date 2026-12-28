//! Notifications on the push path (D-500): the driver against the testkit's agent and notification sender, on loopback.
//! Each test waits for the value or the counter it expects, never for a fixed time.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::{Driver, SubscribeGroup, SubscribeRequest, Subscribed};
use opentag_core::push::{PushQueue, PushUpdate};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_driver_snmp::trap::{self, Event};
use opentag_driver_snmp::{EnvFn, SnmpDriver};
use opentag_testkit::snmp::notify::{self, Sender};
use opentag_testkit::wait::eventually;
use opentag_testkit::{SimValue, SnmpOptions, SnmpSim};
use serde_json::json;

const E: &str = "1.3.6.1.4.1.54321";
const TRAP_OID: &str = "1.3.6.1.4.1.54321.0.1";

fn env() -> EnvFn {
    Arc::new(|n| match n {
        "POLL_COMMUNITY" => Some("public".into()),
        "TRAP_COMMUNITY" => Some("trapcomm".into()),
        _ => None,
    })
}

fn tags() -> Vec<Tag> {
    vec![
        Tag::new("Int", &format!("{E}.1.0"), DType::Int32),
        Tag::new("Gauge", &format!("{E}.2.0"), DType::Uint32),
        Tag::new("Text", &format!("{E}.9.0"), DType::String),
        Tag::new("Narrow", &format!("{E}.3.0"), DType::Uint8),
        Tag::new("TrapOid", "1.3.6.1.6.3.1.1.4.1.0", DType::String),
        Tag::new("Last", "trap.last_oid", DType::String),
        Tag::new("Count", "trap.count", DType::Uint32),
    ]
}

fn device(host: &str, port: u16, params: serde_json::Value, tags: Vec<Tag>) -> Device {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("T{n}");
    let mut d = Device::new(&format!("NET/{name}"), "NET", &name, "snmp", host, i64::from(port), tags);
    let mut p = json!({"traps": true, "trap_port": 0, "trap_bind": "127.0.0.1",
        "community_env": "POLL_COMMUNITY", "trap_community_env": "TRAP_COMMUNITY"});
    p.as_object_mut().unwrap().extend(params.as_object().unwrap().clone());
    d.params = p.as_object().unwrap().clone();
    (d.scan_ms, d.min_scan_ms, d.timeout_ms) = (60_000, 100, 1000);
    d
}

async fn sim_on(ip: &str) -> SnmpSim {
    let sim = SnmpSim::start_on(SnmpOptions::default(), ip).await.unwrap().with_system("Simulated agent", "r1");
    sim.set(&format!("{E}.1.0"), SimValue::Integer(42));
    sim.set(&format!("{E}.2.0"), SimValue::Gauge32(7));
    sim
}

struct Up {
    driver: SnmpDriver,
    queue: Arc<PushQueue>,
    subscribed: Subscribed,
}

impl Up {
    async fn start(sim: &SnmpSim, host: &str, params: serde_json::Value) -> Up {
        let dev = device(host, sim.port(), params, tags());
        let mut driver = SnmpDriver::with_env(&dev, env()).unwrap();
        driver.connect().await.expect("connect");
        let refs: Vec<&Tag> = dev.tags.iter().collect();
        let plan = driver.plan(&refs);
        assert!(plan.invalid.is_empty(), "{:?}", plan.invalid);
        assert!(driver.pushes());
        let blocks = plan.blocks.iter().filter(|b| b.subscribed()).cloned().collect();
        let request = SubscribeRequest { groups: vec![SubscribeGroup { rate_ms: 60_000, blocks }] };
        let queue = PushQueue::new(1024);
        let subscribed = driver.subscribe(&request, queue.open()).await.expect("subscribe");
        Up { driver, queue, subscribed }
    }

    fn port(&self) -> u16 {
        self.driver.trap_addr().expect("a listener").port()
    }

    fn addr(&self) -> std::net::SocketAddr {
        self.driver.trap_addr().expect("a listener")
    }

    /// Updates delivered so far, until `n` are there.
    async fn take(&self, n: usize) -> Vec<PushUpdate> {
        let mut got = Vec::new();
        let t0 = Instant::now();
        while got.len() < n {
            got.extend(self.queue.take());
            assert!(t0.elapsed() < Duration::from_secs(5), "waited for {n} updates, have {got:?}");
            if got.len() < n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        got
    }

    fn stat(&self, e: Event) -> u64 {
        self.driver.trap_stats().expect("a listener").get(e)
    }

    async fn wait_stat(&self, e: Event, n: u64) {
        let t0 = Instant::now();
        while self.stat(e) < n {
            assert!(t0.elapsed() < Duration::from_secs(5), "{e:?} is {}, wanted {n}", self.stat(e));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn by_tag(updates: &[PushUpdate]) -> HashMap<String, TagValue> {
    updates.iter().map(|u| (u.tag.clone(), u.value.clone())).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_v2c_trap_gives_its_values_at_once_decoded_like_a_get_and_stamped_with_the_arrival() {
    let sim = sim_on("127.0.0.1").await;
    let up = Up::start(&sim, "127.0.0.1", json!({})).await;
    assert!(up.subscribed.refused.is_empty() && up.subscribed.keepalive.is_none());
    // the subscription starts the count at 0
    let first = up.take(1).await;
    assert_eq!((first[0].tag.as_str(), first[0].value.value.clone()), ("Count", Some(Value::Int(0))));
    let agent = Sender::bind("127.0.0.1").await.unwrap();
    let before = chrono::Utc::now();
    let t0 = Instant::now();
    let binds = [
        (&format!("{E}.1.0")[..], SimValue::Integer(99)),
        (&format!("{E}.2.0")[..], SimValue::Gauge32(4_000_000_000)),
        (&format!("{E}.9.0")[..], SimValue::text("alarm")),
        (&format!("{E}.3.0")[..], SimValue::Integer(300)),
        (&format!("{E}.77.0")[..], SimValue::Integer(1)),
    ];
    agent.send(up.port(), &notify::v2c_trap("trapcomm", 1, &binds, TRAP_OID, 123_456)).await.unwrap();
    // Int, Gauge, Text, Narrow, TrapOid, Last, Count
    let got = by_tag(&up.take(7).await);
    assert!(t0.elapsed() < Duration::from_secs(2), "far inside the 60 s scan");
    assert_eq!(got["Int"].value, Some(Value::Int(99)));
    assert_eq!(got["Gauge"].value, Some(Value::Int(4_000_000_000)));
    assert_eq!(got["Text"].value, Some(Value::Str("alarm".into())));
    assert_eq!(got["Narrow"].quality, Quality::BadDecode, "300 does not fit uint8, as for a GET");
    assert_eq!(got["TrapOid"].value, Some(Value::Str(TRAP_OID.into())));
    assert_eq!(got["Last"].value, Some(Value::Str(TRAP_OID.into())));
    assert_eq!(got["Count"].value, Some(Value::Int(1)));
    let ts = got["Int"].source_ts.expect("the receive time");
    assert!(ts >= before && ts <= chrono::Utc::now(), "stamped when it arrived, not with the agent's uptime");
    // sysUpTime, the object nobody reads, and the .77 binding: counted, not stored
    up.wait_stat(Event::VarbindUnmatched, 2).await;
    assert_eq!(up.stat(Event::Accepted), 1);
    assert!(up.queue.take().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_v1_trap_is_translated_and_reaches_the_same_tags() {
    let sim = sim_on("127.0.0.1").await;
    let up = Up::start(&sim, "127.0.0.1", json!({})).await;
    up.take(1).await;
    let agent = Sender::bind("127.0.0.1").await.unwrap();
    let binds = [(&format!("{E}.1.0")[..], SimValue::Integer(5))];
    agent.send(up.port(), &notify::v1_trap("trapcomm", E, [192, 0, 2, 7], 6, 17, 360_000, &binds)).await.unwrap();
    let got = by_tag(&up.take(4).await);
    assert_eq!(got["Int"].value, Some(Value::Int(5)));
    assert_eq!(got["TrapOid"].value, Some(Value::Str(format!("{E}.0.17"))), "enterprise.0.specific (RFC 3584)");
    assert_eq!(got["Last"].value, Some(Value::Str(format!("{E}.0.17"))));
    // a generic trap
    agent.send(up.port(), &notify::v1_trap("trapcomm", E, [192, 0, 2, 7], 2, 0, 10, &[])).await.unwrap();
    let got = by_tag(&up.take(3).await);
    assert_eq!(got["TrapOid"].value, Some(Value::Str("1.3.6.1.6.3.1.1.5.3".into())), "linkDown");
    assert_eq!(got["Count"].value, Some(Value::Int(2)));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inform_is_acknowledged_each_time_and_applied_once() {
    let sim = sim_on("127.0.0.1").await;
    let up = Up::start(&sim, "127.0.0.1", json!({})).await;
    up.take(1).await;
    let agent = Sender::bind("127.0.0.1").await.unwrap();
    let binds = [(&format!("{E}.1.0")[..], SimValue::Integer(11))];
    let inform = notify::v2c_inform("trapcomm", 4711, &binds, TRAP_OID, 5);
    agent.send(up.port(), &inform).await.unwrap();
    let ack = agent.receive(2000).await.expect("an acknowledgement");
    let (sent, got) = (notify::decode(&inform).unwrap(), notify::decode(&ack).unwrap());
    assert_eq!((got.pdu, got.version, got.community.clone()), (0xa2, 1, b"trapcomm".to_vec()), "a Response");
    assert_eq!((got.request_id, got.error_status, got.error_index), (4711, 0, 0));
    assert_eq!(got.bindings, sent.bindings, "the sender's own bindings");
    assert_eq!(ack.len(), inform.len(), "no longer than the request: nothing to amplify");
    assert!(agent.receive(200).await.is_none(), "exactly one acknowledgement");
    let applied = up.take(4).await;
    assert_eq!(by_tag(&applied)["Int"].value, Some(Value::Int(11)));
    // the agent did not get the acknowledgement and sends it again: acknowledged again, not applied again
    agent.send(up.port(), &inform).await.unwrap();
    let again = agent.receive(2000).await.expect("acknowledged again");
    assert_eq!(notify::decode(&again).unwrap(), got);
    up.wait_stat(Event::Repeated, 1).await;
    assert!(up.queue.take().is_empty(), "not applied twice");
    assert_eq!(up.stat(Event::Accepted), 1);
    // a new inform (another request id) is applied
    agent.send(up.port(), &notify::v2c_inform("trapcomm", 4712, &binds, TRAP_OID, 6)).await.unwrap();
    assert!(agent.receive(2000).await.is_some());
    assert_eq!(by_tag(&up.take(4).await)["Count"].value, Some(Value::Int(2)));
    assert_eq!(up.stat(Event::Acknowledged), 3);
    assert_eq!(sim.counters().set, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_that_fails_a_test_is_answered_and_every_drop_is_counted() {
    let sim = sim_on("127.0.0.1").await;
    let up = Up::start(&sim, "127.0.0.1", json!({})).await;
    up.take(1).await;
    let agent = Sender::bind("127.0.0.1").await.unwrap();
    let good = notify::v2c_inform("trapcomm", 1, &[], TRAP_OID, 5);
    // wrong community, for a trap and an inform
    agent.send(up.port(), &notify::v2c_inform("guess", 2, &[], TRAP_OID, 5)).await.unwrap();
    agent.send(up.port(), &notify::v2c_trap("guess", 3, &[], TRAP_OID, 5)).await.unwrap();
    up.wait_stat(Event::BadCommunity, 2).await;
    // the poll community is not the notification community
    agent.send(up.port(), &notify::v2c_inform("public", 4, &[], TRAP_OID, 5)).await.unwrap();
    up.wait_stat(Event::BadCommunity, 3).await;
    // malformed: cut short, trailing bytes, a bad length, noise, empty
    agent.send(up.port(), &good[..good.len() - 3]).await.unwrap();
    let mut trailing = good.clone();
    trailing.push(0);
    agent.send(up.port(), &trailing).await.unwrap();
    let mut bad_len = good.clone();
    bad_len[1] = 0x7f;
    agent.send(up.port(), &bad_len).await.unwrap();
    agent.send(up.port(), &[0xff; 40]).await.unwrap();
    agent.send(up.port(), &[]).await.unwrap();
    up.wait_stat(Event::Malformed, 5).await;
    // an inform with a nonzero error status is not one
    let mut err = good.clone();
    let at = err.windows(3).position(|w| w == [0x02, 0x01, 0x00]).unwrap();
    let at2 = err[at + 3..].windows(3).position(|w| w == [0x02, 0x01, 0x00]).unwrap() + at + 3;
    err[at2 + 2] = 5;
    agent.send(up.port(), &err).await.unwrap();
    up.wait_stat(Event::Malformed, 6).await;
    // SNMPv3, and a version that does not exist
    let mut v3 = good.clone();
    v3[4] = 3;
    agent.send(up.port(), &v3).await.unwrap();
    let mut v9 = good.clone();
    v9[4] = 9;
    agent.send(up.port(), &v9).await.unwrap();
    up.wait_stat(Event::Version3, 1).await;
    up.wait_stat(Event::UnsupportedVersion, 1).await;
    // a request and a response are not notifications; a SET least of all
    for pdu in [0xa0u8, 0xa1, 0xa2, 0xa3, 0xa5, 0xa8] {
        let mut other = good.clone();
        let at = other.iter().position(|b| *b == 0xa6).unwrap();
        other[at] = pdu;
        agent.send(up.port(), &other).await.unwrap();
    }
    up.wait_stat(Event::NotNotification, 6).await;
    // too many bindings
    let many: Vec<(String, SimValue)> = (0..200).map(|i| (format!("{E}.50.{i}"), SimValue::Integer(i))).collect();
    let refs: Vec<(&str, SimValue)> = many.iter().map(|(o, v)| (o.as_str(), v.clone())).collect();
    agent.send(up.port(), &notify::v2c_inform("trapcomm", 5, &refs, TRAP_OID, 5)).await.unwrap();
    up.wait_stat(Event::TooManyVarbinds, 1).await;
    // too long
    agent.send(up.port(), &vec![0x30; 9000]).await.unwrap();
    up.wait_stat(Event::Oversize, 1).await;
    // not one of those datagrams was answered, and nothing reached the store
    assert!(agent.receive(300).await.is_none(), "never answered");
    assert!(up.queue.take().is_empty());
    assert_eq!(up.stat(Event::Accepted), 0);
    // and the listener still works
    agent.send(up.port(), &good).await.unwrap();
    assert!(agent.receive(2000).await.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_devices_share_a_listener_and_are_told_apart_by_source_address() {
    let (sim1, sim2) = (sim_on("127.0.0.1").await, sim_on("127.0.0.2").await);
    let one = Up::start(&sim1, "127.0.0.1", json!({})).await;
    let two = Up::start(&sim2, "127.0.0.2", json!({"trap_port": one.port()})).await;
    assert_eq!(one.addr(), two.addr(), "one socket");
    one.take(1).await;
    two.take(1).await;
    let (a1, a2) = (Sender::bind("127.0.0.1").await.unwrap(), Sender::bind("127.0.0.2").await.unwrap());
    let bind = |v: i64| [(format!("{E}.1.0"), SimValue::Integer(v))];
    let b1 = bind(1);
    let b2 = bind(2);
    a1.send(one.port(), &notify::v2c_trap("trapcomm", 1, &[(b1[0].0.as_str(), b1[0].1.clone())], TRAP_OID, 1))
        .await
        .unwrap();
    a2.send(one.port(), &notify::v2c_trap("trapcomm", 1, &[(b2[0].0.as_str(), b2[0].1.clone())], TRAP_OID, 1))
        .await
        .unwrap();
    assert_eq!(by_tag(&one.take(4).await)["Int"].value, Some(Value::Int(1)));
    assert_eq!(by_tag(&two.take(4).await)["Int"].value, Some(Value::Int(2)));
    assert!(one.queue.take().is_empty() && two.queue.take().is_empty(), "each got only its own");
    // an agent nobody configured: dropped before anything is parsed, not answered
    let stranger = Sender::bind("127.0.0.3").await.unwrap();
    stranger.send(one.port(), &notify::v2c_inform("trapcomm", 9, &[], TRAP_OID, 1)).await.unwrap();
    one.wait_stat(Event::UnknownSource, 1).await;
    assert!(stranger.receive(300).await.is_none());
    // the first leaves: the socket stays for the second; the last closes it and the port is free again
    let addr = one.addr();
    let Up { mut driver, .. } = one;
    driver.close().await;
    a2.send(addr.port(), &notify::v2c_trap("trapcomm", 2, &[], TRAP_OID, 1)).await.unwrap();
    two.take(2).await;
    let Up { driver: mut d2, .. } = two;
    d2.close().await;
    assert!(trap::listener_stats(addr).await.is_none());
    std::net::UdpSocket::bind(addr).expect("the port can be bound again");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trap_that_overtakes_a_poll_is_not_overwritten_by_it() {
    let sim = sim_on("127.0.0.1").await;
    let mut up = Up::start(&sim, "127.0.0.1", json!({})).await;
    up.take(1).await;
    let dev_tags = tags();
    let refs: Vec<&Tag> = dev_tags.iter().collect();
    let plan = up.driver.plan(&refs);
    let block = plan.blocks.iter().find(|b| !b.subscribed()).expect("a polled block").clone();
    let agent = Sender::bind("127.0.0.1").await.unwrap();
    // the poll is on the wire (the agent holds its answer back); the agent's trap says Int is 99
    sim.delay_answers(600);
    let seen = sim.received();
    let port = up.port();
    let trapper = async {
        let t0 = Instant::now();
        while sim.received() == seen {
            assert!(t0.elapsed() < Duration::from_secs(5), "the poll never reached the agent");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let binds = [(&format!("{E}.1.0")[..], SimValue::Integer(99))];
        agent.send(port, &notify::v2c_trap("trapcomm", 1, &binds, TRAP_OID, 1)).await.unwrap();
    };
    let (read, ()) = tokio::join!(up.driver.read(block.as_ref()), trapper);
    let read = read.expect("the poll answered");
    let pushed = by_tag(&up.take(4).await);
    assert_eq!(pushed["Int"].value, Some(Value::Int(99)));
    assert_eq!(read["Int"].value, Some(Value::Int(99)), "the poll gave way to the trap that came during it");
    assert_eq!(read["Int"].source_ts, pushed["Int"].source_ts, "the same time: the store does not go backwards");
    // a poll that starts after the trap is the newer value and stands
    sim.delay_answers(0);
    let later = up.driver.read(block.as_ref()).await.unwrap();
    assert_eq!(later["Int"].value, Some(Value::Int(42)));
    assert!(later["Int"].source_ts >= pushed["Int"].source_ts);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listener_that_cannot_open_refuses_what_needs_it_and_tries_again() {
    let sim = sim_on("127.0.0.1").await;
    let squatter = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = squatter.local_addr().unwrap().port();
    let mut up = Up::start(&sim, "127.0.0.1", json!({"trap_port": port})).await;
    assert!(up.driver.trap_addr().is_none());
    assert!(up.subscribed.service_in.is_some(), "tries again");
    assert!(up.subscribed.refused["Count"].contains("cannot listen"), "{:?}", up.subscribed.refused);
    assert!(up.subscribed.refused.contains_key("Last"));
    // the device is still polled
    let dev_tags = tags();
    let refs: Vec<&Tag> = dev_tags.iter().collect();
    let plan = up.driver.plan(&refs);
    let polled = plan.blocks.iter().find(|b| !b.subscribed()).unwrap();
    assert_eq!(up.driver.read(polled.as_ref()).await.unwrap()["Int"].value, Some(Value::Int(42)));
    assert!(up.driver.service().await.unwrap().is_some(), "still in use");
    drop(squatter);
    assert_eq!(up.driver.service().await.unwrap(), None);
    assert_eq!(up.driver.trap_addr().unwrap().port(), port);
    let agent = Sender::bind("127.0.0.1").await.unwrap();
    agent.send(port, &notify::v2c_trap("trapcomm", 1, &[], TRAP_OID, 1)).await.unwrap();
    assert_eq!(by_tag(&up.take(3).await)["Count"].value, Some(Value::Int(1)));
    up.driver.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_without_traps_opens_no_socket_and_has_no_push_path() {
    let sim = sim_on("127.0.0.1").await;
    let dev = device("127.0.0.1", sim.port(), json!({"traps": false}), tags()[..3].to_vec());
    let driver = SnmpDriver::with_env(&dev, env()).unwrap();
    assert!(!driver.pushes());
    assert!(driver.trap_addr().is_none());
    // its special tags say why they cannot work, and nothing is subscribed
    let all = device("127.0.0.1", sim.port(), json!({"traps": false}), tags());
    let driver = SnmpDriver::with_env(&all, env()).unwrap();
    let refs: Vec<&Tag> = all.tags.iter().collect();
    let plan = driver.plan(&refs);
    assert!(plan.invalid["Count"].contains("traps"), "{:?}", plan.invalid);
    assert!(plan.blocks.iter().all(|b| !b.subscribed()));
    // with traps on, only the special tags are subscribed; the rest stay polled
    let on = SnmpDriver::with_env(&device("127.0.0.1", sim.port(), json!({}), tags()), env()).unwrap();
    let plan = on.plan(&refs);
    let sub: Vec<_> = plan.blocks.iter().filter(|b| b.subscribed()).collect();
    assert_eq!(sub.len(), 1);
    let mut names: Vec<&String> = sub[0].tags().iter().collect();
    names.sort();
    assert_eq!(names, ["Count", "Last"]);
    assert!(plan.blocks.iter().filter(|b| !b.subscribed()).flat_map(|b| b.tags()).any(|t| t == "Int"));
}

/// The whole engine path with a scan period of 60 s: a trap's value is in the tag store within moments, a worker stop
/// closes the socket, and the polled tags are still read by the scan.
#[tokio::test(flavor = "multi_thread")]
async fn under_the_worker_a_trap_reaches_the_store_long_before_the_next_scan() {
    use opentag_core::config::Channel;
    use opentag_core::driver::DriverFactory;
    use opentag_core::registry::plan_device;
    use opentag_core::store::TagStore;
    use opentag_core::worker::{ChannelWorker, WorkerOptions};

    std::env::set_var("POLL_COMMUNITY", "public");
    std::env::set_var("TRAP_COMMUNITY", "trapcomm");
    let sim = sim_on("127.0.0.1").await;
    let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let dev = device("127.0.0.1", sim.port(), json!({"trap_port": port}), tags());
    let id = dev.id.clone();
    let factory: DriverFactory = Arc::new(|d| Ok(Box::new(SnmpDriver::new(d)?) as Box<dyn Driver>));
    let plans = [(id.clone(), Arc::new(plan_device(&dev, &factory)))].into_iter().collect();
    let channel = Channel { name: "NET".into(), enabled: true, description: None, devices: vec![dev] };
    let store = Arc::new(TagStore::new());
    let opts = WorkerOptions { start_jitter: 0.0, stats_interval_s: 0.0, ..Default::default() };
    let worker = ChannelWorker::new(&channel, &plans, store.clone(), factory, opts);
    worker.start();
    let has = |tag: &'static str, want: Value| {
        let (store, id) = (store.clone(), id.clone());
        move || store.get(&id, tag).is_some_and(|v| v.quality == Quality::Good && v.value == Some(want.clone()))
    };
    // the first scan reads the polled tags
    eventually("the first scan", 10, has("Int", Value::Int(42))).await;
    let local: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
    eventually("the listener", 10, move || std::net::UdpSocket::bind(local).is_err()).await;
    // a trap: the value is in the store at once, the next scan is a minute away
    let agent = Sender::bind("127.0.0.1").await.unwrap();
    let binds = [(&format!("{E}.1.0")[..], SimValue::Integer(77))];
    agent.send(port, &notify::v2c_trap("trapcomm", 1, &binds, TRAP_OID, 1)).await.unwrap();
    let t0 = Instant::now();
    eventually("the trap's value", 10, has("Int", Value::Int(77))).await;
    assert!(t0.elapsed() < Duration::from_secs(5));
    eventually("the special tags", 10, has("Last", Value::Str(TRAP_OID.into()))).await;
    eventually("the count", 10, has("Count", Value::Int(1))).await;
    assert_eq!(sim.counters().get, 2, "the connect probe and one scan: the trap cost no request");
    worker.stop().await;
    std::net::UdpSocket::bind(local).expect("stopping the worker closed the socket");
}
