//! The MQTT outbox drain against a **real Mosquitto at its default network settings** (Nagle's algorithm on, the case that
//! used to cap the drain at about 720 messages a second): 20,000 sequenced rows are put in the outbox of a real
//! `opencap-engine run` before it starts, and a subscriber that is not the engine says what arrived.
//!
//! - ORDER: the first arrival of every sequence number is in strictly increasing order, none is missing, none arrives twice
//!   (no fault), and the outbox ends empty;
//! - THROUGHPUT: the drain runs at no less than 3,000 messages a second (the old ceiling was about 720; a debug build on a
//!   slow runner stays above this);
//! - OUTAGE: Mosquitto is stopped in the middle of the drain and started again: every sequence number arrives, the first
//!   arrivals stay in order, and at most `max_inflight` messages arrive a second time;
//! - KILL: the engine is killed (SIGKILL) three times in the middle of the drain and started again: the same, with at most
//!   `max_inflight` repeats per kill, and the outbox ends empty.
//!
//! The broker is stopped with SIGTERM and has persistence on, and the subscriber has a persistent session: Mosquitto then
//! keeps what it had acknowledged but not yet handed on, so "every sequence number arrives" can be checked exactly. (A broker
//! killed with SIGKILL loses that queue, whatever the engine does: the engine's contract ends at the PUBACK.) Its queue
//! limit is raised for the same reason; nothing else is changed from the defaults.
//!
//! Ignored in the ordinary run because it needs the `mosquitto` program (`OPENCAP_TEST_MOSQUITTO` names it; else the PATH;
//! without it the tests say so and pass): `cargo test -p opencap-engine --test mqtt_outbox_e2e -- --ignored --nocapture`
//! (`--nocapture` shows the measured rate and the repeats).

#![cfg(unix)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opencap_north::saf::StoreAndForward;
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use serde_json::json;

mod common;
use common::Node;

const ROWS: u32 = 20_000;
/// `mqtt.max_inflight` the engine runs with (the default, written out so a change of the default shows here).
const MAX_INFLIGHT: u32 = 64;
const TOPIC: &str = "e2e/seq";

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
        // the defaults, plus what makes "every message arrives" checkable: the broker keeps its queues over a restart, and a
        // slow subscriber's queue is not cut at 1000 messages
        std::fs::write(
            &conf,
            format!(
                "listener {port} 127.0.0.1\nallow_anonymous true\npersistence true\npersistence_location {}/\n\
                 max_queued_messages 1000000\nlog_type error\nlog_type warning\n",
                dir.join("db").display()
            ),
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

    /// SIGTERM: Mosquitto disconnects everybody and writes its queues to disk, like a service restart.
    fn terminate(&mut self) {
        let Some(mut c) = self.child.take() else { return };
        let _ = Command::new("kill").arg("-TERM").arg(c.id().to_string()).status();
        let t = Instant::now();
        while c.try_wait().ok().flatten().is_none() {
            if t.elapsed() > Duration::from_secs(15) {
                let _ = c.kill();
                let _ = c.wait();
                panic!("mosquitto did not stop on SIGTERM");
            }
            std::thread::sleep(Duration::from_millis(20));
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

/// What the subscriber saw of `e2e/seq`.
#[derive(Default)]
struct Seen {
    subscribed: bool,
    /// Sequence numbers in the order they first arrived.
    firsts: Vec<u32>,
    known: HashSet<u32>,
    first_at: Option<Instant>,
    last_new_at: Option<Instant>,
    /// Arrivals of a number already seen without the DUP flag: the engine sent that row again.
    repeats: u32,
    /// Arrivals with the DUP flag: the broker's own redelivery to the subscriber after its restart.
    redelivered: u32,
    unreadable: u32,
}

struct Subscriber {
    seen: Arc<Mutex<Seen>>,
    stop: Arc<AtomicBool>,
    client: AsyncClient,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Subscriber {
    /// A client that is not the engine: persistent session, QoS 1, comes back by itself when the broker does.
    fn start(port: u16) -> Subscriber {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (s2, stop2) = (seen.clone(), stop.clone());
        let mut mo = MqttOptions::new("e2e-subscriber", "127.0.0.1", port);
        mo.set_clean_session(false).set_keep_alive(Duration::from_secs(5));
        let (client, mut el) = AsyncClient::new(mo, 1000);
        let c2 = client.clone();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                while !stop2.load(Ordering::SeqCst) {
                    match el.poll().await {
                        Ok(Event::Incoming(Packet::ConnAck(_))) => {
                            let _ = c2.subscribe(TOPIC, QoS::AtLeastOnce).await;
                        }
                        Ok(Event::Incoming(Packet::SubAck(_))) => s2.lock().unwrap().subscribed = true,
                        Ok(Event::Incoming(Packet::Publish(p))) => {
                            let now = Instant::now();
                            let mut s = s2.lock().unwrap();
                            let Some(n) = std::str::from_utf8(&p.payload).ok().and_then(|t| t.get(..6)?.parse().ok())
                            else {
                                s.unreadable += 1;
                                continue;
                            };
                            if s.known.insert(n) {
                                s.firsts.push(n);
                                s.first_at.get_or_insert(now);
                                s.last_new_at = Some(now);
                            } else if p.dup {
                                s.redelivered += 1;
                            } else {
                                s.repeats += 1;
                            }
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(100)).await, // the broker is away
                        _ => {}
                    }
                }
            });
        });
        Subscriber { seen, stop, client, thread: Some(thread) }
    }

    fn distinct(&self) -> u32 {
        self.seen.lock().unwrap().firsts.len() as u32
    }
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.client.try_disconnect(); // wakes the event loop, which then sees the flag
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
    broker: Broker,
    sub: Subscriber,
    node: Node,
}

/// A node with no device (so nothing but the test's rows is in its outbox), its MQTT pointed at a real Mosquitto, and
/// `ROWS` rows `e2e/seq` = `<six digits>|<padding>` in its outbox. The engine is not started.
fn rig(name: &str) -> Option<Rig> {
    let Some(exe) = Broker::find() else {
        eprintln!("mosquitto is not installed (set OPENCAP_TEST_MOSQUITTO): {name} skipped");
        return None;
    };
    let node =
        Node::prepare(name, json!({"version": 2, "revision": 1, "name": "mqtt-outbox-e2e", "channels": []}), false);
    let port = common::free_port();
    let yaml = node.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&yaml).unwrap();
    assert!(text.contains("port: 1, client_id: e2e"), "the node file changed: {text}");
    std::fs::write(
        &yaml,
        text.replace(
            "port: 1, client_id: e2e",
            &format!("port: {port}, client_id: e2e-out, max_inflight: {MAX_INFLIGHT}"),
        ),
    )
    .unwrap();
    let mut outbox = StoreAndForward::open(node.dir.join("saf.sqlite"), 4 << 30).unwrap();
    for i in 0..ROWS {
        outbox.put(TOPIC, format!("{i:06}|{}", "x".repeat(90)).as_bytes(), 1, false).unwrap();
    }
    assert_eq!(outbox.count(), i64::from(ROWS));
    outbox.close();
    drop(outbox);
    let broker = Broker::start(&exe, port, &node.dir.join("broker"));
    let sub = Subscriber::start(port);
    until("the subscriber to be subscribed", 20, || sub.seen.lock().unwrap().subscribed);
    Some(Rig { broker, sub, node })
}

/// Wait until every row has arrived; when it does not, say what is missing and what the engine and the broker think.
fn wait_for_all(rig: &Rig, secs: u64) {
    let t = Instant::now();
    while rig.sub.distinct() < ROWS {
        if t.elapsed() > Duration::from_secs(secs) {
            let s = rig.sub.seen.lock().unwrap();
            let missing: Vec<u32> = (0..ROWS).filter(|n| !s.known.contains(n)).collect();
            panic!(
                "after {secs} s {} of {ROWS} rows have arrived; missing {} (first {:?}, last {:?}); the engine's outbox holds {}; \
                 repeats {}, redelivered {}; the broker's log:\n{}",
                s.firsts.len(),
                missing.len(),
                missing.first(),
                missing.last(),
                outbox_messages(&rig.node),
                s.repeats,
                s.redelivered,
                std::fs::read_to_string(rig.node.dir.join("broker/mosquitto.log")).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn outbox_messages(n: &Node) -> u64 {
    n.http("GET", "/api/v1/north/mqtt/outbox", "vera", None).1["messages"].as_u64().unwrap_or(u64::MAX)
}

/// Every number arrived, the first arrivals are in order; returns (repeats by the engine, redeliveries by the broker).
fn check_delivery(sub: &Subscriber) -> (u32, u32) {
    let s = sub.seen.lock().unwrap();
    assert_eq!(s.unreadable, 0);
    assert_eq!(
        s.firsts.len() as u32,
        ROWS,
        "missing: {:?}",
        (0..ROWS).filter(|n| !s.known.contains(n)).take(20).collect::<Vec<_>>()
    );
    let out_of_order = s.firsts.windows(2).find(|w| w[0] >= w[1]);
    assert!(out_of_order.is_none(), "the first arrivals are not in order: {out_of_order:?}");
    assert_eq!(s.firsts, (0..ROWS).collect::<Vec<_>>());
    (s.repeats, s.redelivered)
}

#[test]
#[ignore = "needs mosquitto: cargo test -p opencap-engine --test mqtt_outbox_e2e -- --ignored"]
fn order_and_throughput_against_a_default_mosquitto() {
    let _serial = one_at_a_time();
    let Some(mut rig) = rig("mqttbox-order") else { return };
    rig.node.start();
    wait_for_all(&rig, 60);
    until("the outbox to empty", 30, || outbox_messages(&rig.node) == 0);
    let (repeats, _) = check_delivery(&rig.sub);
    assert_eq!(repeats, 0, "no fault: no row twice");
    let s = rig.sub.seen.lock().unwrap();
    let took = s.last_new_at.unwrap().duration_since(s.first_at.unwrap()).as_secs_f64();
    let rate = f64::from(ROWS - 1) / took;
    eprintln!("MQTT outbox drain: {ROWS} messages in {took:.2} s = {rate:.0} messages/s (max_inflight {MAX_INFLIGHT}, default Mosquitto)");
    assert!(rate >= 3000.0, "{rate:.0} messages/s is below 3,000 (the stop-and-wait drain did about 720)");
}

#[test]
#[ignore = "needs mosquitto: cargo test -p opencap-engine --test mqtt_outbox_e2e -- --ignored"]
fn a_broker_restart_in_the_middle_of_the_drain_loses_nothing_and_repeats_at_most_the_window() {
    let _serial = one_at_a_time();
    let Some(mut rig) = rig("mqttbox-outage") else { return };
    rig.node.start();
    until("the drain to be under way", 120, || rig.sub.distinct() >= 3000);
    assert!(
        rig.sub.distinct() < ROWS - 2000,
        "the drain was over before the broker went: the test cannot interrupt it"
    );
    rig.broker.terminate();
    let at_stop = rig.sub.distinct();
    std::thread::sleep(Duration::from_millis(1500));
    rig.broker.up();
    wait_for_all(&rig, 60);
    until("the outbox to empty", 30, || outbox_messages(&rig.node) == 0);
    let (repeats, redelivered) = check_delivery(&rig.sub);
    eprintln!("outage at {at_stop} of {ROWS}: the engine repeated {repeats} rows, the broker redelivered {redelivered} to the subscriber");
    assert!(
        repeats <= MAX_INFLIGHT,
        "{repeats} rows arrived twice after one outage: more than max_inflight {MAX_INFLIGHT}"
    );
}

#[test]
#[ignore = "needs mosquitto: cargo test -p opencap-engine --test mqtt_outbox_e2e -- --ignored"]
fn an_engine_killed_three_times_in_the_middle_of_the_drain_loses_nothing_and_repeats_at_most_the_window() {
    let _serial = one_at_a_time();
    let Some(mut rig) = rig("mqttbox-kill") else { return };
    rig.node.start();
    for (kill, at) in [(1, 1500u32), (2, 3500), (3, 5500)] {
        until("the drain to be under way", 120, || rig.sub.distinct() >= at);
        assert!(
            rig.sub.distinct() < ROWS - 1500,
            "the drain was over before kill {kill}: the test cannot interrupt it"
        );
        rig.node.stop(); // SIGKILL
        let distinct = rig.sub.distinct();
        std::thread::sleep(Duration::from_millis(300));
        eprintln!(
            "kill {kill} at {distinct} (+{} that were still on their way) of {ROWS}",
            rig.sub.distinct() - distinct
        );
        rig.node.start();
    }
    wait_for_all(&rig, 60);
    until("the outbox to empty", 30, || outbox_messages(&rig.node) == 0);
    let (repeats, _) = check_delivery(&rig.sub);
    eprintln!("three kills: {repeats} rows arrived twice");
    assert!(
        repeats <= 3 * MAX_INFLIGHT,
        "{repeats} repeats after three kills: more than 3 x max_inflight {MAX_INFLIGHT}"
    );
}
