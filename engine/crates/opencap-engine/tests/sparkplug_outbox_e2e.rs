//! The Sparkplug edge node's outbox replay against a **real Mosquitto at its defaults** (`max_queued_messages` 1000, which is
//! what dropped 53 % of an unlimited replay of 62,000 rows, D-640): 20,000 held history rows are put in the outbox of a real
//! `opencap-engine run` before it starts, and a subscriber that is not the engine says what arrived.
//!
//! - AT THE DEFAULT `replay_rate` (1000 messages a second): the NBIRTH comes first, then every row exactly once in id order
//!   (no loss, no repeat), with contiguous `seq` through the 255 wrap, and the outbox ends empty;
//! - WITH `replay_rate: 0` (unlimited): rows may be lost (the broker's queue is 1000, QoS 0), but the order and births first
//!   hold; this test asserts the order only and prints the loss.
//!
//! Ignored in the ordinary run because it needs the `mosquitto` program (`OPENCAP_TEST_MOSQUITTO` names it; else the PATH;
//! without it the tests say so and pass): `cargo test -p opencap-engine --test sparkplug_outbox_e2e -- --ignored --nocapture`.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opencap_north::saf::StoreAndForward;
use opencap_north_sparkplug::message::{decode_payload, encode_payload};
use opencap_north_sparkplug::proto::payload::metric::Value as MV;
use opencap_north_sparkplug::topic::{MessageType, Topic};
use opencap_north_sparkplug::{DataType, Metric, Payload};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use serde_json::json;

mod common;
use common::Node;

const ROWS: u32 = 20_000;
const GROUP: &str = "G";
const EDGE: &str = "E";
const DEVICE_TOPIC: &str = "spBv1.0/G/DDATA/E/P.D";

/// The tests measure the machine and each starts a broker and an engine: one at a time, whatever `--test-threads` says.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where a program name resolves on the PATH (or itself, when it is a path).
fn which_exe(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|d| d.join(name)).find(|c| c.is_file()))
}

struct Broker {
    child: Option<Child>,
    port: u16,
    conf: PathBuf,
    exe: PathBuf,
}

impl Broker {
    fn find() -> Option<PathBuf> {
        which_exe(&std::env::var("OPENCAP_TEST_MOSQUITTO").unwrap_or_else(|_| "mosquitto".into()))
    }

    fn start(exe: &Path, port: u16, dir: &Path) -> Broker {
        std::fs::create_dir_all(dir.join("db")).unwrap();
        // Mosquitto started as root drops to its own user before it writes its queues at SIGTERM: without room to write, it
        // loses them ("Error: Permission denied" in its log) and the check "every row arrives" fails for the broker's sake
        std::fs::set_permissions(dir.join("db"), std::os::unix::fs::PermissionsExt::from_mode(0o777)).unwrap();
        let conf = dir.join("mosquitto.conf");
        // the DEFAULTS (`max_queued_messages` 1000 among them: that is the point of this test), a listener and no passwords
        std::fs::write(
            &conf,
            format!("listener {port} 127.0.0.1\nallow_anonymous true\nlog_type error\nlog_type warning\n"),
        )
        .unwrap();
        // a private copy of the program: a distribution may confine `/usr/sbin/mosquitto` by its path (see redundancy_mqtt_e2e)
        let private = dir.join("mosquitto-test-copy");
        let exe = std::fs::copy(exe, &private).map(|_| private).unwrap_or_else(|_| exe.to_path_buf());
        let mut b = Broker { child: None, port, conf, exe };
        b.up();
        b
    }

    fn up(&mut self) {
        let log = self.conf.with_file_name("mosquitto.log");
        let sink = std::fs::OpenOptions::new().create(true).append(true).open(&log).expect("the mosquitto log");
        // "Text file busy": another thread forked while this one had the private copy open for writing; it lets go in a moment
        let mut tries = 0;
        let child = loop {
            let spawned = Command::new(&self.exe)
                .arg("-c")
                .arg(&self.conf)
                .stdout(Stdio::from(sink.try_clone().unwrap()))
                .stderr(Stdio::from(sink.try_clone().unwrap()))
                .spawn();
            match spawned {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 50 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                other => break other.expect("start mosquitto"),
            }
        };
        self.child = Some(child);
        let t = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", self.port)).is_err() {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "the broker did not start on port {}; its output:\n{}",
                self.port,
                std::fs::read_to_string(&log).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// One Sparkplug message the subscriber got.
#[derive(Debug, Clone)]
struct Got {
    kind: MessageType,
    seq: Option<u64>,
    /// The value of the first metric of a history row (the row's number).
    row: Option<u32>,
}

/// A client that is not the engine: clean session, QoS 0 (what the host of a Sparkplug network does), subscribed to the
/// whole namespace before the engine starts.
struct Subscriber {
    got: Arc<Mutex<Vec<Got>>>,
    subscribed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    client: AsyncClient,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Subscriber {
    fn start(port: u16) -> Subscriber {
        let got = Arc::new(Mutex::new(Vec::new()));
        let subscribed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (g2, sub2, stop2) = (got.clone(), subscribed.clone(), stop.clone());
        let mut mo = MqttOptions::new("e2e-sparkplug-subscriber", "127.0.0.1", port);
        mo.set_clean_session(true).set_keep_alive(Duration::from_secs(5));
        let (client, mut el) = AsyncClient::new(mo, 1000);
        let c2 = client.clone();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                while !stop2.load(Ordering::SeqCst) {
                    match el.poll().await {
                        Ok(Event::Incoming(Packet::ConnAck(_))) => {
                            let _ = c2.subscribe("spBv1.0/#", QoS::AtMostOnce).await;
                        }
                        Ok(Event::Incoming(Packet::SubAck(_))) => sub2.store(true, Ordering::SeqCst),
                        Ok(Event::Incoming(Packet::Publish(p))) => {
                            let Ok(Topic::Node { kind, .. } | Topic::Device { kind, .. }) = Topic::parse(&p.topic)
                            else {
                                continue;
                            };
                            let Ok(payload) = decode_payload(&p.payload) else { continue };
                            let row = payload.metrics.first().and_then(|m| match m.value {
                                Some(MV::IntValue(v)) if m.is_historical == Some(true) => Some(v),
                                _ => None,
                            });
                            g2.lock().unwrap().push(Got { kind, seq: payload.seq, row });
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                        _ => {}
                    }
                }
            });
        });
        Subscriber { got, subscribed, stop, client, thread: Some(thread) }
    }

    fn rows(&self) -> Vec<u32> {
        self.got.lock().unwrap().iter().filter_map(|g| g.row).collect()
    }
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.client.try_disconnect();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out after {secs} s waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct Rig {
    _broker: Broker,
    sub: Subscriber,
    node: Node,
}

/// A node with no device (so nothing but the test's rows is in its Sparkplug outbox), its MQTT pointed at a real
/// Mosquitto, the edge node enabled with `replay_rate`, and `ROWS` history rows in its outbox. The engine is not started.
fn rig(name: &str, replay_rate: u32) -> Option<Rig> {
    let Some(exe) = Broker::find() else {
        eprintln!("mosquitto is not installed (set OPENCAP_TEST_MOSQUITTO): {name} skipped");
        return None;
    };
    let node = Node::prepare(
        name,
        json!({"version": 2, "revision": 1, "name": "sparkplug-outbox-e2e", "channels": []}),
        false,
    );
    let port = common::free_port();
    let yaml = node.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&yaml).unwrap();
    assert!(text.contains("port: 1, client_id: e2e"), "the node file changed: {text}");
    let outbox_path = node.dir.join("sparkplug-outbox.sqlite");
    std::fs::write(
        &yaml,
        format!(
            "{}sparkplug:\n  enabled: true\n  group_id: {GROUP}\n  edge_node_id: {EDGE}\n  outbox: {}\n  replay_rate: {replay_rate}\n",
            text.replace("port: 1, client_id: e2e", &format!("port: {port}, client_id: e2e-out")),
            outbox_path.display()
        ),
    )
    .unwrap();
    let mut outbox = StoreAndForward::open(&outbox_path, 4 << 30).unwrap();
    for i in 0..ROWS {
        let m = Metric {
            alias: Some(10),
            timestamp: Some(1_000 + u64::from(i)),
            datatype: Some(DataType::Int32 as u32),
            value: Some(MV::IntValue(i)),
            is_historical: Some(true),
            ..Default::default()
        };
        let p = Payload { timestamp: Some(1_000 + u64::from(i)), metrics: vec![m], seq: None, uuid: None, body: None };
        outbox.put(DEVICE_TOPIC, &encode_payload(&p), 0, false).unwrap();
    }
    assert_eq!(outbox.count(), i64::from(ROWS));
    outbox.close();
    drop(outbox);
    let broker = Broker::start(&exe, port, &node.dir.join("broker"));
    let sub = Subscriber::start(port);
    until("the subscriber to be subscribed", 20, || sub.subscribed.load(Ordering::SeqCst));
    Some(Rig { _broker: broker, sub, node })
}

fn outbox_messages(n: &Node) -> u64 {
    n.http("GET", "/api/v1/north/sparkplug/outbox", "vera", None).1["messages"].as_u64().unwrap_or(u64::MAX)
}

/// Births first (the NBIRTH is the first Sparkplug message and no history row precedes it), rows in strictly increasing order.
fn check_order(got: &[Got]) {
    assert_eq!(got.first().map(|g| g.kind), Some(MessageType::NBirth), "the NBIRTH comes first");
    assert_eq!(got[0].seq, Some(0));
    let rows: Vec<u32> = got.iter().filter_map(|g| g.row).collect();
    let bad = rows.windows(2).find(|w| w[0] >= w[1]);
    assert!(bad.is_none(), "the rows are not in order: {bad:?}");
}

#[test]
#[ignore = "needs mosquitto: cargo test -p opencap-engine --test sparkplug_outbox_e2e -- --ignored"]
fn the_default_replay_rate_delivers_every_row_once_in_order_to_a_default_mosquitto() {
    let _serial = one_at_a_time();
    let Some(mut rig) = rig("spbox-default", 1000) else { return };
    let t = Instant::now();
    rig.node.start();
    until("every row", 120, || rig.sub.rows().len() as u32 >= ROWS);
    eprintln!("Sparkplug replay at the default rate: {ROWS} rows in {:.1} s", t.elapsed().as_secs_f64());
    until("the outbox to empty", 30, || outbox_messages(&rig.node) == 0);
    std::thread::sleep(Duration::from_millis(500));
    let got = rig.sub.got.lock().unwrap().clone();
    check_order(&got);
    let rows: Vec<u32> = got.iter().filter_map(|g| g.row).collect();
    assert_eq!(rows, (0..ROWS).collect::<Vec<_>>(), "every row exactly once, in order");
    // seq: 0 (NBIRTH), then 1, 2, ... one per message, 255 wraps to 0
    let mut expect = 1u64;
    for g in got.iter().filter(|g| g.kind != MessageType::NBirth) {
        assert_eq!(g.seq, Some(expect), "{g:?}");
        expect = (expect + 1) % 256;
    }
}

#[test]
#[ignore = "needs mosquitto: cargo test -p opencap-engine --test sparkplug_outbox_e2e -- --ignored"]
fn an_unlimited_replay_may_lose_rows_but_keeps_the_order_and_the_births_first() {
    let _serial = one_at_a_time();
    let Some(mut rig) = rig("spbox-unlimited", 0) else { return };
    rig.node.start();
    until("the outbox to empty", 120, || outbox_messages(&rig.node) == 0);
    // the subscriber is quiet for a second
    let mut last = 0;
    until("the subscriber to be idle", 60, || {
        std::thread::sleep(Duration::from_millis(1000));
        let n = rig.sub.rows().len();
        let idle = n == last;
        last = n;
        idle
    });
    let got = rig.sub.got.lock().unwrap().clone();
    check_order(&got);
    let n = rig.sub.rows().len();
    eprintln!("Sparkplug replay, unlimited: {n} of {ROWS} rows arrived ({} lost)", ROWS as usize - n);
    assert!(n > 0);
}
