//! RFC 0003 phase R2 with the **broker as the witness** (the default): a pair of real `opencap-engine run` processes and a
//! real Mosquitto, polling one Modbus slave (each node has its own unit id). The lease is a retained message on
//! `<prefix>/_pair/<pair>/lease`; a broker has no compare-and-set, so this is the best-effort witness of RFC 0003 §5.
//!
//! Ignored in the ordinary run because it needs the `mosquitto` program (`OPENCAP_TEST_MOSQUITTO` names it; else the
//! PATH): `cargo test -p opencap-engine --test redundancy_mqtt_e2e -- --ignored`.

#![cfg(unix)]

use std::net::UdpSocket;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use opencap_testkit::ModbusSlave;
use serde_json::{json, Value};

mod common;
use common::Node;

const SECRET: &str = "pair-secret-for-tests";

/// Where a program name resolves on the PATH (or itself, when it is a path).
fn which_exe(name: &str) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(name);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|d| d.join(name)).find(|c| c.is_file()))
}

struct Broker {
    child: Option<Child>,
    port: u16,
    conf: std::path::PathBuf,
}

impl Broker {
    fn start(port: u16, dir: &std::path::Path) -> Broker {
        std::fs::create_dir_all(dir).unwrap();
        let conf = dir.join("mosquitto.conf");
        std::fs::write(&conf, format!("listener {port} 127.0.0.1\nallow_anonymous true\npersistence false\n")).unwrap();
        let mut b = Broker { child: None, port, conf };
        b.up();
        b
    }

    fn up(&mut self) {
        let exe = std::env::var("OPENCAP_TEST_MOSQUITTO").unwrap_or_else(|_| "mosquitto".into());
        // run a private copy: a distribution may confine `/usr/sbin/mosquitto` by its path (a profile that lets it read only its
        // own directories), and then it cannot open the configuration file the test wrote in a temporary directory (the Ubuntu
        // runner of the GitHub CI answered "Unable to open config file" for a file that was there). A copy elsewhere is the
        // same program under no profile.
        let private = self.conf.with_file_name("mosquitto-test-copy");
        let exe = match which_exe(&exe).and_then(|found| std::fs::copy(found, &private).ok().map(|_| private.clone())) {
            Some(copy) => copy.to_string_lossy().into_owned(),
            None => exe,
        };
        // the broker's own words go to a file so that a failed start says why (it was thrown away, and the CI run that
        // failed on a runner said only "the broker did not start")
        let log = self.conf.with_file_name("mosquitto.log");
        let sink = std::fs::File::create(&log).expect("create the mosquitto log");
        // "Text file busy": the other test of this file is copying its own binary at the same time, and a process this test
        // forks meanwhile holds that file open for writing until it execs. The condition passes in milliseconds: try again.
        let mut attempts = 0;
        let child = loop {
            let spawned = Command::new(&exe)
                .arg("-v")
                .arg("-c")
                .arg(&self.conf)
                .stdout(Stdio::from(sink.try_clone().expect("clone the log")))
                .stderr(Stdio::from(sink.try_clone().expect("clone the log")))
                .spawn();
            match spawned {
                Ok(child) => break child,
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 100 => {
                    attempts += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("start mosquitto: {e}"),
            }
        };
        self.child = Some(child);
        let t = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", self.port)).is_err() {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "the broker did not start on port {} with {}; its output:\n{}\nwho and what: {}",
                self.port,
                self.conf.display(),
                std::fs::read_to_string(&log).unwrap_or_else(|e| format!("(no log: {e})")),
                Command::new("sh")
                    .arg("-c")
                    .arg(format!(
                        "id; ls -ld {0} {1}; cat /proc/self/attr/current 2>&1",
                        self.conf.display(),
                        self.conf.parent().unwrap().display()
                    ))
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                    .unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn down(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.down();
    }
}

fn free_udp() -> u16 {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn free_tcp() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn project(modbus: u16, unit: u8) -> Value {
    json!({"version": 2, "revision": 1, "name": "pair-mqtt-e2e", "channels": [{"name": "Plant", "devices": [
        {"id": "Plant/PLC1", "channel": "Plant", "name": "PLC1", "driver": "modbus_tcp", "host": "127.0.0.1", "port": modbus,
         "scan_ms": 100, "min_scan_ms": 100, "timeout_ms": 500, "retries": 0, "params": {"unit_id": unit},
         "tags": [{"name": "N", "address": "400001", "dtype": "uint16"}]}]}]})
}

fn node(name: &str, unit: u8, modbus: u16, broker: u16, primary: bool, mine: u16, theirs: u16) -> Node {
    let mut n = Node::prepare(name, project(modbus, unit), false);
    let yaml = n.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    // the node's own MQTT is the witness: the real broker, and a client id of its own
    text = text.replace("port: 1, client_id: e2e", &format!("port: {broker}, client_id: e2e-{name}"));
    text.push_str(&format!(
        "redundancy:\n  enabled: true\n  pair: plant-a\n  priority: {}\n  peer: 127.0.0.1:{theirs}\n  listen: 127.0.0.1:{mine}\n  secret_env: PAIR_SECRET\n  heartbeat_ms: 300\n  takeover_ms: 1800\n  witness: {{kind: mqtt}}\n  project_sync: false\n",
        if primary { "primary" } else { "secondary" }
    ));
    std::fs::write(&yaml, text).unwrap();
    n.set_env("PAIR_SECRET", SECRET);
    n
}

fn health(n: &Node) -> Value {
    n.try_http("GET", "/health", None, &[], None).map(|(_, v)| v).unwrap_or(Value::Null)
}

fn role(n: &Node) -> String {
    health(n)["role"].as_str().unwrap_or("?").to_string()
}

fn epoch(n: &Node) -> u64 {
    health(n)["epoch"].as_u64().unwrap_or(0)
}

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) -> Duration {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out after {secs} s waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
    t.elapsed()
}

fn polls(slave: &ModbusSlave, unit: u8) -> Vec<Instant> {
    slave.requests().into_iter().filter(|(_, u)| *u == unit).map(|(t, _)| t).collect()
}

/// The longest time without a request of `unit` between its first and last request.
fn longest_silence(slave: &ModbusSlave, unit: u8) -> Duration {
    let p = polls(slave, unit);
    p.windows(2).map(|w| w[1].duration_since(w[0])).max().unwrap_or_default()
}

fn dual(slave: &ModbusSlave) -> bool {
    let log = slave.requests();
    let Some(&(t0, _)) = log.first() else { return false };
    let bucket = |t: Instant| (t.duration_since(t0).as_millis() / 200) as usize;
    let last = log.iter().map(|(t, _)| bucket(*t)).max().unwrap_or(0);
    let mut has = vec![(false, false); last + 1];
    for (t, u) in &log {
        let b = &mut has[bucket(*t)];
        if *u == 1 {
            b.0 = true;
        } else {
            b.1 = true;
        }
    }
    let (mut streak, mut best) = (0, 0);
    for (a, b) in has {
        streak = if a && b { streak + 1 } else { 0 };
        best = best.max(streak);
    }
    best >= 3
}

struct Rig {
    _rt: tokio::runtime::Runtime,
    slave: ModbusSlave,
    broker: Broker,
    a: Node,
    b: Node,
}

fn rig(name: &str) -> Rig {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let slave = rt.block_on(ModbusSlave::start()).unwrap();
    let modbus = slave.addr().port();
    let dir = std::env::temp_dir().join(format!("opencap-mosquitto-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let broker = Broker::start(free_tcp(), &dir);
    let (pa, pb) = (free_udp(), free_udp());
    let mut a = node(&format!("{name}-a"), 1, modbus, broker.port, true, pa, pb);
    let mut b = node(&format!("{name}-b"), 2, modbus, broker.port, false, pb, pa);
    a.start();
    b.start();
    until("a active and b standby", 30, || (role(&a), role(&b)) == ("active".into(), "standby".into()));
    Rig { _rt: rt, slave, broker, a, b }
}

#[test]
#[ignore = "needs the mosquitto program (OPENCAP_TEST_MOSQUITTO, or on the PATH)"]
fn the_broker_as_witness_gives_one_active_replaces_a_killed_one_and_hands_over_on_request() {
    let mut r = rig("mq1");
    std::thread::sleep(Duration::from_secs(2));
    assert!(!polls(&r.slave, 1).is_empty() && polls(&r.slave, 2).is_empty());
    let st = r.b.http("GET", "/api/v1/redundancy", "vera", None).1["status"].clone();
    assert_eq!((st["witness"].clone(), st["witness_ok"].clone()), (json!("mqtt"), json!(true)), "{st}");
    assert_eq!(st["lease_holder"], health(&r.a)["instance"]);
    let e0 = epoch(&r.a);

    // a planned switchover
    let (code, body) = r.a.try_http("POST", "/api/v1/redundancy/switchover", Some("ada"), &[], None).unwrap();
    assert_eq!(code, 200, "{body}");
    until("b to be active", 30, || role(&r.b) == "active"); // 15 s timed out on a GitHub runner, where this test had never passed
    until("b to poll", 10, || !polls(&r.slave, 2).is_empty());
    assert!(polls(&r.slave, 1).into_iter().max().unwrap() < polls(&r.slave, 2).into_iter().min().unwrap());
    assert_eq!(epoch(&r.b), e0 + 1);

    // the active (now b) is killed: a takes over, and the broker never lets both poll
    r.b.stop();
    let took = until("a to take over", 20, || role(&r.a) == "active");
    assert!(took < Duration::from_secs(15), "{took:?}");
    until("a to poll again", 10, || {
        polls(&r.slave, 1).into_iter().any(|t| t > polls(&r.slave, 2).into_iter().max().unwrap())
    });
    r.b.start();
    until("b to stand by", 20, || role(&r.b) == "standby");
    std::thread::sleep(Duration::from_secs(3));
    assert!(!dual(&r.slave), "never two pollers");
    assert_eq!(epoch(&r.a), epoch(&r.b));
}

#[test]
#[ignore = "needs the mosquitto program (OPENCAP_TEST_MOSQUITTO, or on the PATH)"]
fn a_broker_that_restarts_does_not_stop_the_active_node_and_a_dead_active_is_not_replaced_while_it_is_down() {
    let mut r = rig("mq2");
    std::thread::sleep(Duration::from_secs(2));
    let e0 = epoch(&r.a);
    // the broker goes away and comes back (its memory, and the lease message with it, is lost): the active node polls on
    let t0 = Instant::now();
    r.broker.down();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!((role(&r.a), role(&r.b)), ("active".into(), "standby".into()));
    r.broker.up();
    until("the nodes to see the broker again", 20, || {
        r.a.http("GET", "/api/v1/redundancy", "vera", None).1["status"]["witness_ok"] == json!(true)
    });
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!((role(&r.a), role(&r.b)), ("active".into(), "standby".into()), "the broker's restart changed no role");
    assert_eq!(epoch(&r.a), e0, "no takeover");
    assert!(
        longest_silence(&r.slave, 1) < Duration::from_secs(3),
        "a kept polling: {:?}",
        longest_silence(&r.slave, 1)
    );
    assert_eq!(polls(&r.slave, 2).len(), 0, "b never polled ({:?} since the outage)", t0.elapsed());

    // with the broker down the active node dies: the standby cannot prove it and does not take over
    r.broker.down();
    r.a.stop();
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(role(&r.b), "standby");
    assert_eq!(polls(&r.slave, 2).len(), 0);
    r.broker.up();
    until("b to take over once the broker is back", 30, || role(&r.b) == "active");
    assert!(epoch(&r.b) > e0);
    assert!(!dual(&r.slave));
}
