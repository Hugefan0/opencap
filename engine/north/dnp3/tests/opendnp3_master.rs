//! The outstation against **opendnp3** 3.1.2 (Apache-2.0), the reference C++ stack, as a MASTER: a second, independent
//! implementation of the other end. The peer is `tests/opendnp3_master/master.cpp`, built by `build.sh` beside it:
//!
//! ```bash
//! north/dnp3/tests/opendnp3_master/build.sh /tmp/dnp3-peer-build
//! OPENTAG_DNP3_MASTER=/tmp/dnp3-peer-build/dnp3-master cargo test -p opentag-north-dnp3 --test opendnp3_master -- --ignored
//! ```
//!
//! CI runs it in the job "dnp3 outstation against opendnp3" (`.github/workflows/rust-engine.yml`). The tests are
//! `#[ignore]`d for a plain `cargo test`, which has no C++ toolchain to rely on; asked for without the peer they fail,
//! they never pass by doing nothing.
//!
//! What the peer prints is what opendnp3 decoded: one line per measurement (value, flags, time, group and variation, event
//! or not) and a `done <result>` line per command, with the status of every control it sent.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use opentag_core::time::Timestamp;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use opentag_core::config::dnp3_server::Dnp3ServerCfg;
use opentag_core::config::{DType, Device, Tag};
use opentag_core::health::{HealthStatus, State};
use opentag_core::store::{DeviceWriter, TagStore, TagStoreReader};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opentag_north::server::Server;
use opentag_north_dnp3::{Dnp3North, Dnp3Status};

const DEVICE: &str = "SITE/PLC";
const OUTSTATION: u16 = 10;
const MASTER: u16 = 1;
/// 2026-01-02 03:04:05.678 UTC, in milliseconds since 1970.
const T0: i64 = 1_767_323_045_678;

// --- the outstation under test, in this process -----------------------------------------------------------------

struct Rig {
    port: u16,
    writer: DeviceWriter,
    reader: TagStoreReader,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    status: Dnp3Status,
}

impl Rig {
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }

    fn set_at(&self, tag: &str, v: Value, ms: i64) {
        let tv = TagValue::new(Some(v), Quality::Good, Some(Timestamp::from_unix_millis(ms).unwrap()));
        assert!(self.writer.update([(tag, &tv)]));
    }

    fn version(&self) -> u64 {
        self.reader.snapshot(DEVICE).version()
    }
}

async fn rig(edit: impl FnOnce(&mut Dnp3ServerCfg)) -> Rig {
    let tags = vec![
        Tag::new("Level", "40001", DType::Float32),
        Tag::new("Count", "40003", DType::Uint32),
        Tag::new("Temp", "40005", DType::Int16),
        Tag::new("Run", "00001", DType::Bool),
        Tag::new("Alarm", "10001", DType::Bool),
        Tag::new("Total", "40007", DType::Uint32),
        Tag::new("Flow", "40009", DType::Int32),
    ];
    let dev = Device::new(DEVICE, "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags);
    let mut cfg: Dnp3ServerCfg = serde_json::from_value(json!({
        "enabled": true, "outstation_address": OUTSTATION, "master_addresses": [MASTER],
        "map": [
            {"tag": "SITE.PLC.Run",   "type": "binary_input",   "index": 0},
            {"tag": "SITE.PLC.Alarm", "type": "binary_input",   "index": 1, "class": 2},
            {"tag": "SITE.PLC.Level", "type": "analog_input",   "index": 0},
            {"tag": "SITE.PLC.Temp",  "type": "analog_input",   "index": 1, "variation": 2, "event_variation": 4},
            {"tag": "SITE.PLC.Flow",  "type": "analog_input",   "index": 2},
            {"tag": "SITE.PLC.Count", "type": "counter",        "index": 0},
            {"tag": "SITE.PLC.Total", "type": "frozen_counter", "index": 0}
        ]
    }))
    .unwrap();
    edit(&mut cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let store = Arc::new(TagStore::with_options(64, None));
    let writer = store.register(&dev);
    let north = Dnp3North::new(cfg, &[dev]).unwrap().with_listener(listener);
    let status = north.status();
    let st = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("dnp3", store.reader(), st);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        Box::new(north).run(ctx).await.unwrap();
    });
    let r = Rig { port, writer, reader: store.reader(), shutdown, task, status };
    r.set_at("Level", Value::Float(12.5), T0);
    r.set_at("Count", Value::Int(4_000_000_000), T0);
    r.set_at("Temp", Value::Int(-40), T0);
    r.set_at("Run", Value::Bool(true), T0);
    r.set_at("Alarm", Value::Bool(false), T0);
    r.set_at("Total", Value::Int(77), T0);
    r.set_at("Flow", Value::Int(123_456), T0);
    r
}

// --- the opendnp3 master ----------------------------------------------------------------------------------------

struct Peer {
    child: Child,
    input: ChildStdin,
    lines: Receiver<String>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One measurement line of the peer.
#[derive(Debug, Clone, PartialEq)]
struct Point {
    kind: String,
    index: u32,
    value: f64,
    flags: u8,
    time_ms: u64,
    gv: String,
    event: bool,
}

fn point(line: &str) -> Option<Point> {
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() != 8 || !["bi", "dbi", "ai", "cnt", "fcnt", "bo", "ao"].contains(&f[0]) {
        return None;
    }
    Some(Point {
        kind: f[0].into(),
        index: f[1].parse().ok()?,
        value: f[2].parse().ok()?,
        // opendnp3 keeps the state of a binary point in bit 7 of its flags
        flags: u8::from_str_radix(f[3].trim_start_matches("0x"), 16).ok()?,
        time_ms: f[4].parse().ok()?,
        gv: f[6].into(),
        event: f[7] == "1",
    })
}

fn find<'a>(points: &'a [Point], kind: &str, index: u32) -> &'a Point {
    points.iter().find(|p| p.kind == kind && p.index == index).unwrap_or_else(|| panic!("{kind} {index} in {points:?}"))
}

impl Peer {
    fn start(port: u16, mode: &str) -> Self {
        let binary = std::env::var("OPENTAG_DNP3_MASTER")
            .expect("set OPENTAG_DNP3_MASTER to the binary built by tests/opendnp3_master/build.sh");
        let mut child = Command::new(binary)
            .args([port.to_string(), OUTSTATION.to_string(), MASTER.to_string(), mode.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start the opendnp3 master");
        let input = child.stdin.take().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut peer = Peer { child, input, lines };
        assert_eq!(peer.next_line(Duration::from_secs(20)).as_deref(), Some("ready"), "the peer says ready");
        peer
    }

    fn next_line(&mut self, wait: Duration) -> Option<String> {
        match self.lines.recv_timeout(wait) {
            Ok(l) => Some(l),
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    /// Send a command and collect what the peer prints up to and including its `done` line.
    fn command(&mut self, command: &str) -> Vec<String> {
        writeln!(self.input, "{command}").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut out = Vec::new();
        while let Some(line) = self.next_line(deadline.saturating_duration_since(Instant::now())) {
            let done = line.starts_with("done");
            out.push(line);
            if done {
                return out;
            }
        }
        panic!("no `done` for {command:?}; got {out:?}");
    }

    /// Run a command that has to end in `done SUCCESS` and return the measurements it printed.
    fn scan(&mut self, command: &str) -> Vec<Point> {
        let lines = self.command(command);
        assert_eq!(lines.last().unwrap(), "done SUCCESS", "{command}: {lines:?}");
        lines.iter().filter_map(|l| point(l)).collect()
    }

    fn open(&mut self) {
        let lines = self.command("wait-open");
        assert_eq!(lines.last().map(String::as_str), Some("done open"), "{lines:?}");
    }

    /// Wait until a line the master prints satisfies `want` (the master's own start-up tasks print as they go).
    fn wait_for(&mut self, what: &str, want: impl Fn(&str) -> bool) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut seen = Vec::new();
        while let Some(line) = self.next_line(deadline.saturating_duration_since(Instant::now())) {
            let hit = want(&line);
            seen.push(line);
            if hit {
                return seen;
            }
        }
        panic!("{what}: not seen in {seen:?}");
    }
}

fn counted(r: &Rig, code: u8) -> u64 {
    r.status.refusals.lock().unwrap().get(&code).copied().unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the opendnp3 master peer: OPENTAG_DNP3_MASTER, see the module documentation"]
async fn opendnp3_reads_every_point_type_in_an_integrity_poll() {
    let r = rig(|_| {}).await;
    let mut peer = Peer::start(r.port, "quiet");
    peer.open();
    let points = peer.scan("integrity");
    let bi0 = find(&points, "bi", 0);
    assert_eq!((bi0.value, bi0.flags & 0x7F, bi0.event, bi0.gv.as_str()), (1.0, 0x01, false, "Group1Var2"));
    assert_eq!(find(&points, "bi", 1).value, 0.0);
    let ai0 = find(&points, "ai", 0);
    assert_eq!((ai0.value, ai0.flags, ai0.gv.as_str()), (12.5, 0x01, "Group30Var5"), "a float tag is a float point");
    let ai1 = find(&points, "ai", 1);
    assert_eq!((ai1.value, ai1.gv.as_str()), (-40.0, "Group30Var2"), "the variation of the map");
    let ai2 = find(&points, "ai", 2);
    assert_eq!((ai2.value, ai2.gv.as_str()), (123_456.0, "Group30Var1"), "an integer tag is a 32-bit point");
    let cnt = find(&points, "cnt", 0);
    assert_eq!((cnt.value, cnt.gv.as_str()), (4_000_000_000.0, "Group20Var1"));
    assert_eq!(find(&points, "fcnt", 0).value, 77.0);
    assert_eq!(points.len(), 7, "{points:?}");
    // class 0 alone and a class 1 poll with nothing in it
    assert_eq!(peer.scan("class 0").len(), 7);
    assert!(peer.scan("class 1").is_empty());
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the opendnp3 master peer: OPENTAG_DNP3_MASTER, see the module documentation"]
async fn opendnp3_reads_ranges_and_other_variations() {
    let r = rig(|_| {}).await;
    let mut peer = Peer::start(r.port, "quiet");
    peer.open();
    let pts = peer.scan("range 30 0 1 2");
    assert_eq!(pts.iter().map(|p| p.index).collect::<Vec<_>>(), vec![1, 2]);
    // g30v3: 32-bit without flags; opendnp3 takes the value as online
    let pts = peer.scan("all 30 3");
    assert_eq!(find(&pts, "ai", 2).value, 123_456.0);
    assert_eq!(find(&pts, "ai", 2).gv, "Group30Var3");
    assert_eq!(find(&pts, "ai", 0).value, 13.0, "12.5 as a whole number");
    // g30v6, a double
    let pts = peer.scan("range 30 6 0 0");
    assert_eq!((pts[0].value, pts[0].gv.as_str()), (12.5, "Group30Var6"));
    // packed bits and 16-bit counters
    let pts = peer.scan("all 1 1");
    assert_eq!(
        pts.iter().map(|p| (p.index, p.value, p.gv.clone())).collect::<Vec<_>>(),
        vec![(0, 1.0, "Group1Var1".to_string()), (1, 0.0, "Group1Var1".to_string())]
    );
    let pts = peer.scan("all 20 2");
    assert_eq!(
        (pts[0].value, pts[0].flags & 0x20),
        (65535.0, 0x20),
        "saturated at 16 bits, and the rollover flag says so"
    );
    // a request for objects the outstation does not serve: it answers IIN2.1 (nothing to read), opendnp3 gets no points
    let lines = peer.command("all 10 2");
    assert!(lines.iter().all(|l| point(l).is_none()), "{lines:?}");
    // and the connection is fine after it
    assert_eq!(peer.scan("class 0").len(), 7);
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the opendnp3 master peer: OPENTAG_DNP3_MASTER, see the module documentation"]
async fn opendnp3_gets_events_with_their_time_and_confirms_them() {
    let r = rig(|_| {}).await;
    let mut peer = Peer::start(r.port, "quiet");
    peer.open();
    peer.scan("integrity");
    r.set_at("Run", Value::Bool(false), T0 + 1000); // class 1
    r.set_at("Temp", Value::Int(7), T0 + 2000); // class 1, 16-bit
    r.set_at("Level", Value::Float(20.25), T0 + 3000); // class 2, float
    r.set_at("Alarm", Value::Bool(true), T0 + 4000); // class 2
    r.set_at("Count", Value::Int(4_000_000_001), T0 + 5000); // class 3
    r.set_at("Flow", Value::Int(124_000), T0 + 6000); // class 2, 32-bit
    std::thread::sleep(Duration::from_millis(300));
    let ev = peer.scan("events");
    let at = |kind: &str, i: u32| find(&ev, kind, i).clone();
    let run = at("bi", 0);
    assert_eq!((run.value, run.event, run.time_ms, run.gv.as_str()), (0.0, true, (T0 + 1000) as u64, "Group2Var2"));
    let temp = at("ai", 1);
    assert_eq!((temp.value, temp.time_ms, temp.gv.as_str()), (7.0, (T0 + 2000) as u64, "Group32Var4"));
    let level = at("ai", 0);
    assert_eq!((level.value, level.time_ms, level.gv.as_str()), (20.25, (T0 + 3000) as u64, "Group32Var7"));
    assert_eq!(at("bi", 1).time_ms, (T0 + 4000) as u64);
    let flow = at("ai", 2);
    assert_eq!((flow.value, flow.gv.as_str()), (124_000.0, "Group32Var3"));
    let count = at("cnt", 0);
    assert_eq!((count.value, count.time_ms, count.gv.as_str()), (4_000_000_001.0, (T0 + 5000) as u64, "Group22Var5"));
    assert!(ev.iter().all(|p| p.event), "{ev:?}");
    assert_eq!(ev.len(), 6);
    // in the order they happened: opendnp3 hands them over in the order they arrived
    assert_eq!(
        ev.iter().map(|p| p.time_ms).collect::<Vec<_>>(),
        (1..=6).map(|n| (T0 + n * 1000) as u64).collect::<Vec<_>>()
    );
    // the master confirmed them: a second poll has nothing
    assert!(peer.scan("events").is_empty());
    // a single class
    r.set_at("Run", Value::Bool(true), T0 + 7000);
    r.set_at("Level", Value::Float(1.0), T0 + 8000);
    std::thread::sleep(Duration::from_millis(300));
    let c1 = peer.scan("class 1");
    assert_eq!(c1.len(), 1);
    assert_eq!(peer.scan("class 2").len(), 1);
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the opendnp3 master peer: OPENTAG_DNP3_MASTER, see the module documentation"]
async fn opendnp3_sees_quality_as_flags() {
    let r = rig(|_| {}).await;
    let mut peer = Peer::start(r.port, "quiet");
    peer.open();
    peer.scan("class 0"); // the connection is served: its events start from here
    let tv = TagValue::bad(Quality::BadComm, Some(Timestamp::from_unix_millis(T0 + 10).unwrap()));
    assert!(r.writer.update([("Level", &tv)]));
    let tv = TagValue::new(Some(Value::Int(3)), Quality::Stale, Some(Timestamp::from_unix_millis(T0 + 11).unwrap()));
    assert!(r.writer.update([("Temp", &tv)]));
    std::thread::sleep(Duration::from_millis(300));
    let pts = peer.scan("class 0");
    assert_eq!(find(&pts, "ai", 0).flags, 0x04, "COMM_LOST");
    assert_eq!(find(&pts, "ai", 1).flags, 0x04, "stale with a value: COMM_LOST");
    assert_eq!(find(&pts, "ai", 1).value, -40.0, "the store keeps the last good value of a tag that went stale");
    assert_eq!(find(&pts, "ai", 2).flags, 0x01);
    // the change of quality was an event too
    let ev = peer.scan("events");
    assert_eq!(ev.iter().filter(|p| p.event).count(), 2);
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the opendnp3 master peer: OPENTAG_DNP3_MASTER, see the module documentation"]
async fn opendnp3_controls_are_refused_with_status_not_supported_and_change_nothing() {
    let r = rig(|_| {}).await;
    let mut peer = Peer::start(r.port, "quiet");
    peer.open();
    peer.scan("integrity");
    let before = (r.version(), r.reader.get(DEVICE, "Run"), r.reader.get(DEVICE, "Level"));
    // SELECT and OPERATE of a control relay output block: the select is refused, so no operate follows
    let lines = peer.command("crob 0");
    let last = lines.last().unwrap();
    assert!(last.starts_with("done") && last.contains("NOT_SUPPORTED"), "{lines:?}");
    // DIRECT_OPERATE of a CROB and of an analog output
    let lines = peer.command("direct 0");
    assert!(lines.last().unwrap().contains("status=NOT_SUPPORTED"), "{lines:?}");
    let lines = peer.command("aout 0 5.5");
    assert!(lines.last().unwrap().contains("status=NOT_SUPPORTED"), "{lines:?}");
    // the other functions a master can send
    for command in ["freeze", "restart cold", "restart warm", "unsol", "disable-unsol"] {
        let lines = peer.command(command);
        assert_ne!(lines.last().unwrap(), "done SUCCESS", "{command}: {lines:?}");
    }
    assert!(counted(&r, 3) >= 1, "SELECT was refused");
    assert_eq!(counted(&r, 5), 2, "DIRECT_OPERATE twice");
    for (code, name) in [
        (7u8, "IMMED_FREEZE"),
        (13, "COLD_RESTART"),
        (14, "WARM_RESTART"),
        (20, "ENABLE_UNSOLICITED"),
        (21, "DISABLE_UNSOLICITED"),
    ] {
        assert!(counted(&r, code) >= 1, "{name} refused and counted: {:?}", r.status.refusals.lock().unwrap());
    }
    // nothing reached the store, and the connection and the data are as before
    assert_eq!((r.version(), r.reader.get(DEVICE, "Run"), r.reader.get(DEVICE, "Level")), before);
    let pts = peer.scan("integrity");
    assert_eq!(find(&pts, "bi", 0).value, 1.0);
    assert_eq!(find(&pts, "ai", 0).value, 12.5);
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the opendnp3 master peer: OPENTAG_DNP3_MASTER, see the module documentation"]
async fn opendnp3_delay_measurement_is_answered() {
    let r = rig(|_| {}).await;
    let mut peer = Peer::start(r.port, "quiet");
    peer.open();
    let lines = peer.command("delay");
    // opendnp3's generic function task does not read the delay object, so it may call the response unexpected; what
    // matters is that the outstation did not refuse it and nothing changed
    assert!(lines.last().unwrap().starts_with("done"), "{lines:?}");
    assert_eq!(counted(&r, 23), 0, "DELAY_MEASURE is not refused");
    assert_eq!(peer.scan("class 0").len(), 7);
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the opendnp3 master peer: OPENTAG_DNP3_MASTER, see the module documentation"]
async fn opendnp3_with_its_default_start_up_polls_and_clears_the_restart_bit() {
    let r = rig(|_| {}).await;
    // opendnp3's own settings: DISABLE_UNSOLICITED, a write of IIN1.7, an integrity poll, ENABLE_UNSOLICITED
    let mut peer = Peer::start(r.port, "defaults");
    let seen = peer.wait_for("the start-up integrity poll", |l| l.starts_with("ai 2 123456"));
    assert!(
        seen.iter().any(|l| l.starts_with("ai 0 12.5")) && seen.iter().any(|l| l.starts_with("cnt 0 4000000000")),
        "{seen:?}"
    );
    // the first response (to DISABLE_UNSOLICITED) says restart, IIN1.7, and no function code support, IIN2.0: both reach opendnp3
    assert!(seen.iter().any(|l| l == "iin 0x80 0x01"), "{seen:?}");
    assert!(seen.iter().any(|l| l == "task DISABLE_UNSOLICITED FAILURE_BAD_RESPONSE"), "{seen:?}");
    // the master wrote IIN1.7 to 0 and the outstation did it: the indications go to none, and its task succeeded
    assert!(seen.iter().any(|l| l == "task CLEAR_RESTART SUCCESS"), "{seen:?}");
    assert!(seen.iter().any(|l| l == "iin 0x00 0x00"), "{seen:?}");
    assert!(
        seen.iter().position(|l| l == "iin 0x00 0x00") < seen.iter().position(|l| l.starts_with("bi 0")),
        "cleared before the poll: {seen:?}"
    );
    // the master asked for the unsolicited reports the outstation does not have, and was refused, and went on
    peer.wait_for("ENABLE_UNSOLICITED refused", |l| l.starts_with("task ENABLE_UNSOLICITED"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while (counted(&r, 20) == 0 || counted(&r, 21) == 0) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(counted(&r, 20) >= 1 && counted(&r, 21) >= 1, "{:?}", r.status.refusals.lock().unwrap());
    // and nothing else was refused: the write of IIN1.7 was no refusal
    let others: Vec<u8> = r.status.refusals.lock().unwrap().keys().copied().filter(|k| *k != 20 && *k != 21).collect();
    assert!(
        others.is_empty(),
        "opendnp3's start-up sends only READ, WRITE of IIN1.7, DISABLE and ENABLE_UNSOLICITED: {others:?}"
    );
    peer.open();
    // events still reach it, and the class bit of IIN1 shows
    r.set_at("Run", Value::Bool(false), T0 + 500);
    std::thread::sleep(Duration::from_millis(300));
    let ev = peer.scan("events");
    assert!(ev.iter().any(|p| p.kind == "bi" && p.index == 0 && p.event && p.value == 0.0), "{ev:?}");
    r.stop().await;
}

/// Unsolicited responses sent, confirmed and not confirmed in time, as the status counts them.
fn unsolicited(r: &Rig) -> (u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let c = &r.status.counters;
    (c.unsolicited_sent.load(Relaxed), c.unsolicited_confirmed.load(Relaxed), c.unsolicited_timeouts.load(Relaxed))
}

/// Wait until the status counts `want` unsolicited responses confirmed (the peer's CONFIRM reaches the outstation a moment
/// after the peer printed the data).
fn wait_confirmed(r: &Rig, want: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while unsolicited(r).1 < want && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the opendnp3 master peer: OPENTAG_DNP3_MASTER, see the module documentation"]
async fn opendnp3_with_unsolicited_on_enables_it_at_start_up_and_is_sent_events_without_polling() {
    let r = rig(|c| c.unsolicited = true).await;
    // opendnp3's own settings: DISABLE_UNSOLICITED, a write of IIN1.7, an integrity poll, ENABLE_UNSOLICITED. With the
    // setting on, none of them is refused, so none of the tasks fails
    let mut peer = Peer::start(r.port, "defaults");
    let seen = peer.wait_for("ENABLE_UNSOLICITED answered", |l| l.starts_with("task ENABLE_UNSOLICITED"));
    assert!(seen.iter().any(|l| l == "task DISABLE_UNSOLICITED SUCCESS"), "{seen:?}");
    assert!(seen.iter().any(|l| l == "task CLEAR_RESTART SUCCESS"), "{seen:?}");
    assert!(seen.iter().any(|l| l == "task ENABLE_UNSOLICITED SUCCESS"), "{seen:?}");
    assert!(
        r.status.refusals.lock().unwrap().is_empty(),
        "nothing is refused: {:?}",
        r.status.refusals.lock().unwrap()
    );
    peer.open();

    // an event of class 2 (the Alarm point) arrives on its own: the master never polls for it
    r.set_at("Alarm", Value::Bool(true), T0 + 1000);
    let seen = peer.wait_for("the unsolicited event", |l| l.starts_with("bi 1 1 ") && l.ends_with(" 1"));
    assert!(
        seen.iter().any(|l| l == "fragment fir fin unsolicited"),
        "it came in an unsolicited response, not a poll: {seen:?}"
    );
    wait_confirmed(&r, 1);
    assert_eq!(unsolicited(&r), (1, 1, 0), "one response, which opendnp3 confirmed with UNS set");
    assert!(r.status.counters.events_confirmed.load(std::sync::atomic::Ordering::Relaxed) >= 1);

    // a second change is another response (the first was confirmed), and the static value is the present one
    r.set_at("Run", Value::Bool(false), T0 + 2000);
    peer.wait_for("the second unsolicited event", |l| l.starts_with("bi 0 0 ") && l.ends_with(" 1"));
    wait_confirmed(&r, 2);
    assert_eq!(unsolicited(&r), (2, 2, 0));
    let pts = peer.scan("class 0");
    assert_eq!(find(&pts, "bi", 1).value, 1.0);
    assert_eq!(find(&pts, "bi", 0).value, 0.0);
    assert!(r.status.refusals.lock().unwrap().is_empty(), "still nothing refused");
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the opendnp3 master peer: OPENTAG_DNP3_MASTER, see the module documentation"]
async fn opendnp3_disable_and_enable_unsolicited_switch_the_reports_off_and_on() {
    let r = rig(|c| c.unsolicited = true).await;
    // opendnp3's own start-up enables all three classes (the master is set up for unsolicited reports)
    let mut peer = Peer::start(r.port, "defaults");
    peer.wait_for("ENABLE_UNSOLICITED answered", |l| l == "task ENABLE_UNSOLICITED SUCCESS");
    peer.open();

    // DISABLE_UNSOLICITED: a change is not sent, it waits for a poll
    let lines = peer.command("disable-unsol");
    assert_eq!(lines.last().unwrap(), "done SUCCESS", "{lines:?}");
    r.set_at("Alarm", Value::Bool(true), T0 + 1000); // class 2
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(unsolicited(&r), (0, 0, 0), "nothing is sent after DISABLE_UNSOLICITED");

    // ENABLE_UNSOLICITED again: the event that was waiting goes out on its own
    let mut seen = peer.command("unsol");
    assert_eq!(seen.last().unwrap(), "done SUCCESS", "{seen:?}");
    // it is on its way at once, so the peer prints it before or after the `done` of the command
    let waiting = |l: &str| l.starts_with("bi 1 1 ") && l.ends_with(" 1");
    if !seen.iter().any(|l| waiting(l)) {
        seen.extend(peer.wait_for("the waiting event", waiting));
    }
    assert!(seen.iter().any(|l| l == "fragment fir fin unsolicited"), "{seen:?}");
    wait_confirmed(&r, 1);
    assert_eq!(unsolicited(&r), (1, 1, 0));

    // all three classes are on: classes 1 and 3 are sent as well
    r.set_at("Run", Value::Bool(false), T0 + 2000); // class 1
    r.set_at("Count", Value::Int(4_000_000_001), T0 + 3000); // class 3
    peer.wait_for("the class 3 event", |l| l.starts_with("cnt 0 4000000001 "));
    // classes 1 and 3 may go out in one response or two: wait until every response sent so far is confirmed
    let deadline = Instant::now() + Duration::from_secs(10);
    while {
        let (sent, confirmed, _) = unsolicited(&r);
        sent < 2 || confirmed < sent
    } && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    let (sent, confirmed, timeouts) = unsolicited(&r);
    assert!(sent >= 2 && confirmed == sent && timeouts == 0, "{:?}", unsolicited(&r));

    // off again, and the change is still there for the master's own poll
    let lines = peer.command("disable-unsol");
    assert_eq!(lines.last().unwrap(), "done SUCCESS", "{lines:?}");
    let before = unsolicited(&r);
    r.set_at("Level", Value::Float(20.25), T0 + 4000); // class 2
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(unsolicited(&r), before, "nothing is sent while it is off");
    let ev = peer.scan("events");
    assert!(ev.iter().any(|p| p.kind == "ai" && p.index == 0 && p.event && p.value == 20.25), "{ev:?}");
    assert!(
        r.status.refusals.lock().unwrap().is_empty(),
        "nothing is refused: {:?}",
        r.status.refusals.lock().unwrap()
    );
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the opendnp3 master peer: OPENTAG_DNP3_MASTER, see the module documentation"]
async fn opendnp3_reads_a_long_response_in_many_fragments() {
    let entries: Vec<serde_json::Value> = (0..300)
        .map(|i| json!({"tag": "SITE.PLC.Flow", "type": "analog_input", "index": i, "variation": 1, "class": 0}))
        .collect();
    let r = rig(|c| {
        c.map = serde_json::from_value(serde_json::Value::Array(entries)).unwrap();
        c.max_fragment_size = 400;
    })
    .await;
    let mut peer = Peer::start(r.port, "quiet");
    peer.open();
    let pts = peer.scan("integrity");
    assert_eq!(pts.len(), 300);
    assert_eq!(pts.iter().map(|p| p.index).collect::<Vec<_>>(), (0..300).collect::<Vec<u32>>());
    assert!(pts.iter().all(|p| p.value == 123_456.0));
    assert!(
        r.status.counters.confirms.load(std::sync::atomic::Ordering::Relaxed) >= 3,
        "each fragment but the last was confirmed"
    );
    r.stop().await;
}
