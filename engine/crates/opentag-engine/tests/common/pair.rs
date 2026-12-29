//! A pair of nodes (RFC 0003) for the end-to-end tests of its phases: two real `opentag-engine run` processes on loopback, and
//! what the PLC they poll has seen of each.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use opentag_testkit::ModbusSlave;
use serde_json::{json, Value};

use super::{until, Node, ENGINE};

pub const SECRET: &str = "pair-secret-for-tests";

/// One node of the pair `plant-a`. A test names what it is about; the rest is what most of them need.
pub struct Member<'a> {
    pub project: Value,
    pub primary: bool,
    /// the UDP port it listens on, and the one it sends to: its peer's, or that of a relay the test can cut
    pub listen: u16,
    pub peer: u16,
    pub secret: &'a str,
    pub witness: &'a str,
    pub heartbeat_ms: u64,
    pub takeover_ms: u64,
    pub project_sync: bool,
    pub writes: bool,
}

impl Default for Member<'_> {
    fn default() -> Self {
        Member {
            project: Value::Null,
            primary: true,
            listen: 0,
            peer: 0,
            secret: SECRET,
            witness: "{kind: none, i_accept_split_brain: true}",
            heartbeat_ms: 200,
            takeover_ms: 1000,
            project_sync: true,
            writes: false,
        }
    }
}

impl Member<'_> {
    /// The node, not started.
    pub fn prepare(self, name: &str) -> Node {
        let mut n = Node::prepare(name, self.project, self.writes);
        n.add_yaml(&format!(
            "redundancy:\n  enabled: true\n  pair: plant-a\n  priority: {}\n  peer: 127.0.0.1:{}\n  listen: 127.0.0.1:{}\n  secret_env: PAIR_SECRET\n  heartbeat_ms: {}\n  takeover_ms: {}\n  witness: {}\n",
            if self.primary { "primary" } else { "secondary" },
            self.peer,
            self.listen,
            self.heartbeat_ms,
            self.takeover_ms,
            self.witness
        ));
        if !self.project_sync {
            n.add_yaml("  project_sync: false\n"); // on when nothing is said
        }
        n.set_env("PAIR_SECRET", self.secret);
        n
    }
}

/// A child process that is killed when the test ends.
pub struct Proc(pub Option<Child>);

impl Proc {
    pub fn kill(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The witness of the pair, which keeps its epoch in `dir`.
pub fn witness(port: u16, dir: &Path) -> Proc {
    let child = Command::new(ENGINE)
        .args(["witness", "--listen", &format!("127.0.0.1:{port}"), "--pair", "plant-a", "--state-dir"])
        .arg(dir)
        .env("OPENTAG_PAIR_SECRET", SECRET)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the witness");
    std::thread::sleep(Duration::from_millis(300));
    Proc(Some(child))
}

/// Start both and wait until `a`, the primary, is active and `b` stands by.
pub fn start(a: &mut Node, b: &mut Node) {
    a.start();
    b.start();
    until("a to be active and b to stand by", 30, || (role(a), role(b)) == ("active".into(), "standby".into()));
}

pub fn role(n: &Node) -> String {
    n.health()["role"].as_str().unwrap_or("?").to_string()
}

pub fn epoch(n: &Node) -> u64 {
    n.health()["epoch"].as_u64().unwrap_or(0)
}

/// What the node says about the pair.
pub fn status(n: &Node) -> Value {
    n.get("/api/v1/redundancy")["status"].clone()
}

/// A project with one Modbus device that is read ten times a second. Each node has a unit id of its own, so the slave can say
/// which of them asked.
pub fn modbus_project(port: u16, unit: u8, tag: &str) -> Value {
    json!({"version": 2, "revision": 1, "name": "pair-e2e", "channels": [{"name": "Plant", "devices": [
        {"id": "Plant/PLC1", "channel": "Plant", "name": "PLC1", "driver": "modbus_tcp", "host": "127.0.0.1", "port": port,
         "scan_ms": 100, "min_scan_ms": 100, "timeout_ms": 500, "retries": 0, "params": {"unit_id": unit},
         "tags": [{"name": tag, "address": "400001", "dtype": "uint16"}]}]}]})
}

/// When the slave was asked for `unit`.
pub fn polls(slave: &ModbusSlave, unit: u8) -> Vec<Instant> {
    slave.requests().into_iter().filter(|(_, u)| *u == unit).map(|(t, _)| t).collect()
}

/// Both nodes (the units 1 and 2) polling in the same moment: at least `run` consecutive 200 ms buckets that hold a request of
/// each. A clean hand-over, a kill or the instant a frozen node wakes up never makes three of them.
pub fn dual_polling(slave: &ModbusSlave, run: usize) -> Option<Duration> {
    let log = slave.requests();
    let &(t0, _) = log.first()?;
    let bucket = |t: Instant| (t.duration_since(t0).as_millis() / 200) as usize;
    let last = log.iter().map(|(t, _)| bucket(*t)).max().unwrap_or(0);
    let mut has = vec![(false, false); last + 1];
    for (t, u) in &log {
        let b = &mut has[bucket(*t)];
        match u {
            1 => b.0 = true,
            _ => b.1 = true,
        }
    }
    let (mut streak, mut best) = (0usize, 0usize);
    for (a, b) in has {
        streak = if a && b { streak + 1 } else { 0 };
        best = best.max(streak);
    }
    (best >= run).then(|| Duration::from_millis(best as u64 * 200))
}
