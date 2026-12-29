//! The driver against **opendnp3** 3.1.2 (Apache-2.0), the reference C++ stack: a second, independent outstation.
//! The peer is `tests/opendnp3_peer/peer.cpp`, built by `build.sh` beside it:
//!
//! ```bash
//! drivers/dnp3/tests/opendnp3_peer/build.sh /tmp/dnp3-peer-build
//! OPENTAG_DNP3_PEER=/tmp/dnp3-peer-build/dnp3-peer cargo test -p opentag-driver-dnp3 --test opendnp3_peer -- --ignored
//! ```
//!
//! CI runs it in the job "dnp3 against opendnp3". The tests are `#[ignore]`d for a plain `cargo test`, which has no
//! C++ toolchain to rely on; asked for without the peer they fail, they never pass by doing nothing.
//!
//! Between the two sits a relay that decodes what the master sends, so "only READ, CONFIRM and ENABLE_UNSOLICITED"
//! is checked on the wire as well as by the outstation's own handlers. With `OPENTAG_DNP3_CAPTURE=<file>` the relay
//! appends every response fragment of the outstation as hex (the source of `tests/conformance/dnp3/decode`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opentag_core::time::{Span, Timestamp};
use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::{BlockRef, BrowseRequest, Driver};
use opentag_core::value::{now_utc, Quality, TagValue, Value};
use opentag_dnp3::link::Decoder;
use opentag_dnp3::transport::Reassembler;
use opentag_driver_dnp3::DnpDriver;
use opentag_testkit::wait::eventually;

const T0: i64 = 1_767_323_045_678;

fn t(ms: i64) -> Timestamp {
    Timestamp::from_unix_millis(ms).unwrap()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
}

struct Peer {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    port: u16,
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How long the peer gets to print `ready`, and how many ports are tried.
const READY_TIMEOUT: Duration = Duration::from_secs(20);
const START_ATTEMPTS: usize = 8;

impl Peer {
    /// Start the peer on a free port and wait for its `ready` line.
    ///
    /// The port comes from `free_port()`, which closes it again, so another test (or its relay, or any client
    /// socket) can take it before the peer binds; opendnp3 then throws at `AddTCPServer` and the process dies
    /// with nothing on stdout. That is a startup race, not a verdict on the driver: a peer that exits or says
    /// nothing within `READY_TIMEOUT` is killed and started again on a new port. Its stderr is kept and
    /// reported if every attempt fails.
    fn start(events: u16, fragment: u32) -> Self {
        let binary = std::env::var("OPENTAG_DNP3_PEER")
            .expect("set OPENTAG_DNP3_PEER to the binary built by tests/opendnp3_peer/build.sh");
        Self::start_binary(&binary, events, fragment, &[])
    }

    /// The peer over UDP, answering to the port `master`, or on the serial port `master`.
    fn start_over(transport: &str, master: &str) -> Self {
        let binary = std::env::var("OPENTAG_DNP3_PEER")
            .expect("set OPENTAG_DNP3_PEER to the binary built by tests/opendnp3_peer/build.sh");
        Self::start_binary(&binary, 50, 2048, &[transport, master])
    }

    fn start_binary(binary: &str, events: u16, fragment: u32, transport: &[&str]) -> Self {
        let mut failures = Vec::new();
        for attempt in 1..=START_ATTEMPTS {
            let port = free_port();
            let mut child = Command::new(binary)
                .args([port.to_string(), "4".into(), "3".into(), events.to_string(), fragment.to_string()])
                .args(transport)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("start the opendnp3 peer");
            let input = child.stdin.take().unwrap();
            let stderr = Arc::new(Mutex::new(String::new()));
            let drain = stderr.clone();
            let mut err = child.stderr.take().unwrap();
            std::thread::spawn(move || {
                let mut text = String::new();
                let mut buf = [0u8; 512];
                while let Ok(n @ 1..) = std::io::Read::read(&mut err, &mut buf) {
                    text.push_str(&String::from_utf8_lossy(&buf[..n]));
                    *drain.lock().unwrap() = text.clone();
                }
            });
            let mut out = BufReader::new(child.stdout.take().unwrap());
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut line = String::new();
                let read = out.read_line(&mut line);
                let _ = tx.send((read, line, out));
            });
            match rx.recv_timeout(READY_TIMEOUT) {
                Ok((Ok(_), line, output)) if line.trim() == "ready" => {
                    return Self { child, input, output, port };
                }
                Ok((read, line, _)) => {
                    let _ = child.wait();
                    failures.push(format!(
                        "attempt {attempt} (port {port}): read {read:?} line {line:?}, exit {:?}, stderr {:?}",
                        child.try_wait().ok().flatten(),
                        stderr.lock().unwrap().trim()
                    ));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    failures.push(format!(
                        "attempt {attempt} (port {port}): no `ready` within {READY_TIMEOUT:?}, stderr {:?}",
                        stderr.lock().unwrap().trim()
                    ));
                }
            }
            std::thread::sleep(Duration::from_millis(100 * attempt as u64));
        }
        panic!("the opendnp3 peer did not start:\n{}", failures.join("\n"));
    }

    fn ask(&mut self, command: &str) -> String {
        writeln!(self.input, "{command}").unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        line.trim().to_string()
    }

    fn apply(&mut self, command: &str) {
        assert_eq!(self.ask(command), "ok", "{command}");
    }
}

#[derive(Default)]
struct Wire {
    /// Application function codes the master sent.
    master: Vec<u8>,
    /// Response fragments of the outstation.
    outstation: Vec<Vec<u8>>,
    /// Link function codes of the outstation's primary frames.
    outstation_link: Vec<u8>,
    /// Link function codes of the outstation's answers to the master's frames.
    outstation_answers: Vec<u8>,
}

/// A relay on a free port that decodes both directions.
async fn relay(to: u16) -> (u16, Arc<Mutex<Wire>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let wire = Arc::new(Mutex::new(Wire::default()));
    let shared = wire.clone();
    tokio::spawn(async move {
        while let Ok((master, _)) = listener.accept().await {
            let mut tries = 0;
            let outstation = loop {
                match TcpStream::connect(("127.0.0.1", to)).await {
                    Ok(s) => break s,
                    Err(e) => {
                        tries += 1;
                        assert!(tries < 200, "the peer does not listen: {e}");
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            };
            let (mr, mw) = master.into_split();
            let (or, ow) = outstation.into_split();
            tokio::spawn(pump(mr, ow, shared.clone(), true));
            tokio::spawn(pump(or, mw, shared.clone(), false));
        }
    });
    (port, wire)
}

async fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    wire: Arc<Mutex<Wire>>,
    from_master: bool,
) {
    let mut buf = [0u8; 2048];
    let mut frames = Decoder::new();
    let mut fragments = Reassembler::new(65536);
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        frames.push(&buf[..n]);
        while let Some(frame) = frames.next_frame() {
            let mut w = wire.lock().unwrap();
            if !frame.is_primary() {
                if !from_master {
                    w.outstation_answers.push(frame.function());
                }
                continue;
            }
            if !from_master {
                w.outstation_link.push(frame.function());
            }
            if matches!(frame.function(), 3 | 4) {
                if let Ok(Some(apdu)) = fragments.push(&frame.data) {
                    if from_master {
                        w.master.push(apdu[1]);
                    } else {
                        if let Ok(path) = std::env::var("OPENTAG_DNP3_CAPTURE") {
                            let hex: String = apdu.iter().map(|b| format!("{b:02X}")).collect();
                            let file = std::fs::OpenOptions::new().append(true).create(true).open(path);
                            writeln!(file.unwrap(), "{hex}").unwrap();
                        }
                        w.outstation.push(apdu);
                    }
                }
            }
        }
        if to.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
}

fn driver(port: u16, params: Json) -> DnpDriver {
    let mut d = Device::new("SITE/RTU", "SITE", "RTU", "dnp3", "127.0.0.1", i64::from(port), vec![]);
    d.timeout_ms = 3000;
    d.params = params.as_object().unwrap().clone();
    DnpDriver::new(&d).unwrap()
}

fn plan(drv: &DnpDriver, tags: &[(String, String, DType)]) -> BlockRef {
    let tags: Vec<Tag> = tags.iter().map(|(n, a, d)| Tag::new(n, a, *d)).collect();
    let refs: Vec<&Tag> = tags.iter().collect();
    let p = drv.plan(&refs);
    assert!(p.invalid.is_empty(), "{:?}", p.invalid);
    p.blocks[0].clone()
}

fn tags(list: &[(&str, DType)]) -> Vec<(String, String, DType)> {
    list.iter().map(|(a, d)| (a.to_string(), a.to_string(), *d)).collect()
}

async fn read(d: &mut DnpDriver, block: &BlockRef) -> HashMap<String, TagValue> {
    d.read(block.as_ref()).await.unwrap()
}

fn read_only(peer: &mut Peer, wire: &Mutex<Wire>, unsolicited: bool) {
    assert_eq!(peer.ask("report"), "controls 0 writes 0");
    let w = wire.lock().unwrap();
    assert!(w.master.iter().all(|f| matches!(f, 0x00 | 0x01) || (unsolicited && *f == 0x14)), "{:?}", w.master);
}

fn static_tags() -> Vec<(String, String, DType)> {
    let mut list = tags(&[
        ("BI:0", DType::Bool),
        ("BI:1", DType::Bool),
        ("BI:2", DType::Bool),
        ("BI:3", DType::Bool),
        ("BI:4", DType::Bool),
        ("BI:5", DType::Bool),
        ("DBI:0", DType::Uint16),
        ("BO:0", DType::Bool),
        ("AI:0", DType::Int32),
        ("AI:1", DType::Float32),
        ("AI:2", DType::Float64),
        ("AI:3", DType::Int16),
        ("AI:4", DType::Int32),
        ("AI:5", DType::Int16),
        ("AI:6", DType::Float64),
        ("AI:7", DType::Float64),
        ("AO:0", DType::Int32),
        ("AO:1", DType::Int16),
        ("AO:2", DType::Float32),
        ("AO:3", DType::Float64),
        ("CNT:0", DType::Uint32),
        ("CNT:1", DType::Uint16),
        ("CNT:2", DType::Uint32),
        ("CNT:3", DType::Uint16),
        ("FCNT:0", DType::Uint32),
        ("FCNT:1", DType::Uint16),
        ("FCNT:2", DType::Uint32),
        ("FCNT:3", DType::Uint16),
        ("FCNT:4", DType::Uint32),
        ("FCNT:5", DType::Uint16),
    ]);
    list.push(("BI:6".into(), "BI:6".into(), DType::Bool)); // never updated
    list
}

fn load(peer: &mut Peer) {
    let online = 1;
    for c in [
        format!("bi 0 1 {online} {T0}"),
        format!("bi 1 1 5 {T0}"),
        format!("bi 2 0 {online} {T0}"),
        format!("bi 3 1 {online} {T0}"),
        format!("bi 4 1 {online} {T0}"),
        format!("bi 5 1 9 {T0}"),
        format!("dbi 0 2 {online} {T0}"),
        format!("bo 0 1 {online} {T0}"),
        format!("ai 0 -123456 {online} {T0}"),
        format!("ai 1 12.5 {online} {T0}"),
        format!("ai 2 3.141592653589793 {online} {T0}"),
        format!("ai 3 -321 {online} {T0}"),
        format!("ai 4 100000 {online} {T0}"),
        format!("ai 5 1234 {online} {T0}"),
        format!("ai 6 1000000000000 {online} {T0}"),
        format!("ai 7 1.5 33 {T0}"),
        format!("ao 0 -7 {online} {T0}"),
        format!("ao 1 -8 {online} {T0}"),
        format!("ao 2 2.25 {online} {T0}"),
        format!("ao 3 1e300 {online} {T0}"),
        format!("cnt 0 4000000000 {online} {T0}"),
        format!("cnt 1 65535 {online} {T0}"),
        format!("cnt 2 12345 {online} {T0}"),
        format!("cnt 3 54321 {online} {T0}"),
        format!("cnt 4 44 {online} {T0}"),
        format!("cnt 5 55 {online} {T0}"),
    ] {
        peer.apply(&c);
    }
    for i in 0..6 {
        peer.apply(&format!("freeze {i}"));
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the opendnp3 peer (tests/opendnp3_peer/build.sh) in OPENTAG_DNP3_PEER"]
async fn opendnp3_static_values_flags_and_every_variation() {
    let mut peer = Peer::start(50, 2048);
    load(&mut peer);
    let (port, wire) = relay(peer.port).await;
    // classes 1..3 off: the values below must come from the static data alone
    let mut d = driver(port, json!({}));
    d.connect().await.unwrap();
    let block = plan(&d, &static_tags());
    let v = read(&mut d, &block).await;
    let got = |a: &str| (v[a].quality, v[a].value.clone());
    let int = |a: &str, n: i64| assert_eq!(got(a), (Quality::Good, Some(Value::Int(n))), "{a}");
    let float = |a: &str, x: f64| assert_eq!(got(a), (Quality::Good, Some(Value::Float(x))), "{a}");
    let boolean = |a: &str, b: bool| assert_eq!(got(a), (Quality::Good, Some(Value::Bool(b))), "{a}");
    boolean("BI:0", true);
    assert_eq!(got("BI:1"), (Quality::BadComm, None), "COMM_LOST");
    boolean("BI:2", false);
    boolean("BI:3", true);
    boolean("BI:4", true);
    boolean("BI:5", true); // remote forced: sent with flags although the variation asks for packed
    assert_eq!(got("BI:6"), (Quality::Stale, None), "RESTART: never updated");
    int("DBI:0", 2);
    boolean("BO:0", true);
    int("AI:0", -123_456);
    float("AI:1", 12.5);
    float("AI:2", std::f64::consts::PI);
    int("AI:3", -321);
    int("AI:4", 100_000);
    int("AI:5", 1234);
    // g30v1 cannot hold 1e12: opendnp3 reports the point over range
    assert_eq!(got("AI:6").0, Quality::BadDecode);
    assert_eq!(got("AI:7").0, Quality::BadDecode, "OVER_RANGE set by the application");
    int("AO:0", -7);
    int("AO:1", -8);
    float("AO:2", 2.25);
    float("AO:3", 1e300);
    int("CNT:0", 4_000_000_000);
    int("CNT:1", 65_535);
    int("CNT:2", 12_345);
    int("CNT:3", 54_321);
    int("FCNT:0", 4_000_000_000);
    int("FCNT:1", 65_535);
    int("FCNT:2", 12_345);
    int("FCNT:3", 54_321);
    int("FCNT:4", 44);
    int("FCNT:5", 55);
    let nodes = d.browse(&BrowseRequest { depth: 2, ..Default::default() }).await.unwrap().nodes;
    assert_eq!(nodes.iter().filter(|n| n.parent.is_none()).count(), 7);
    assert_eq!(nodes.len(), 7 + 7 * 8, "eight points of each of the seven types");
    read_only(&mut peer, &wire, false);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the opendnp3 peer (tests/opendnp3_peer/build.sh) in OPENTAG_DNP3_PEER"]
async fn opendnp3_events_times_and_confirms() {
    let mut peer = Peer::start(50, 2048);
    load(&mut peer);
    let (port, wire) = relay(peer.port).await;
    let mut d = driver(port, json!({}));
    d.connect().await.unwrap();
    let block = plan(
        &d,
        &tags(&[
            ("BI:0", DType::Bool),
            ("BI:3", DType::Bool),
            ("DBI:3", DType::Uint16),
            ("BO:0", DType::Bool),
            ("AI:0", DType::Int32),
            ("AI:1", DType::Float32),
            ("AI:2", DType::Float64),
            ("AI:3", DType::Int16),
            ("AO:0", DType::Int32),
            ("AO:2", DType::Float32),
            ("CNT:0", DType::Uint32),
            ("CNT:1", DType::Uint16),
        ]),
    );
    read(&mut d, &block).await;
    // loading the peer queued events too; they came with the integrity poll of the connect
    let counted = |d: &DnpDriver| d.station().lock().unwrap().counters.events;
    let loaded = counted(&d);
    let t1 = T0 + 60_000;
    let before = now_utc();
    for c in [
        format!("bi 0 0 1 {t1}"),
        format!("bi 3 0 1 {}", t1 + 1),
        format!("dbi 3 1 1 {}", t1 + 2),
        format!("bo 0 0 1 {}", t1 + 3),
        format!("ai 0 5 1 {}", t1 + 4),
        format!("ai 1 6.5 1 {}", t1 + 5),
        format!("ai 2 7.5 1 {}", t1 + 6),
        format!("ai 3 8 1 {}", t1 + 7),
        format!("ao 0 9 1 {}", t1 + 8),
        format!("ao 2 10.5 1 {}", t1 + 9),
        format!("cnt 0 11 1 {}", t1 + 10),
        format!("cnt 1 12 1 {}", t1 + 11),
    ] {
        peer.apply(&c);
    }
    let v = read(&mut d, &block).await;
    let ts = |a: &str| v[a].source_ts.unwrap();
    assert_eq!(v["BI:0"].value, Some(Value::Bool(false)));
    assert_eq!(ts("BI:0"), t(t1), "g2v2");
    assert_eq!(ts("BI:3"), t(t1 + 1), "g2v3 against the common time of occurrence");
    assert_eq!((v["DBI:3"].value.clone(), ts("DBI:3")), (Some(Value::Int(1)), t(t1 + 2)), "g4v3");
    assert_eq!(ts("BO:0"), t(t1 + 3), "g11v2");
    assert!(ts("AI:0") >= before - Span::from_secs(5), "g32v1 has no time: arrival");
    assert_eq!((v["AI:1"].value.clone(), ts("AI:1")), (Some(Value::Float(6.5)), t(t1 + 5)), "g32v7");
    assert_eq!((v["AI:2"].value.clone(), ts("AI:2")), (Some(Value::Float(7.5)), t(t1 + 6)), "g32v8");
    assert_eq!((v["AI:3"].value.clone(), ts("AI:3")), (Some(Value::Int(8)), t(t1 + 7)), "g32v4");
    assert_eq!(ts("AO:0"), t(t1 + 8), "g42v3");
    assert_eq!(ts("AO:2"), t(t1 + 9), "g42v7");
    assert_eq!((v["CNT:0"].value.clone(), ts("CNT:0")), (Some(Value::Int(11)), t(t1 + 10)), "g22v5");
    assert_eq!((v["CNT:1"].value.clone(), ts("CNT:1")), (Some(Value::Int(12)), t(t1 + 11)), "g22v6");
    assert_eq!(counted(&d) - loaded, 12);
    // confirmed: the next event poll brings nothing again
    read(&mut d, &block).await;
    assert_eq!(counted(&d) - loaded, 12);
    read_only(&mut peer, &wire, false);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the opendnp3 peer (tests/opendnp3_peer/build.sh) in OPENTAG_DNP3_PEER"]
async fn opendnp3_multi_fragment_responses_overflow_and_link_keep_alive() {
    // a small fragment size forces many confirmed fragments; a small buffer overflows
    let mut peer = Peer::start(5, 249);
    load(&mut peer);
    let (port, wire) = relay(peer.port).await;
    let mut d = driver(port, json!({}));
    d.connect().await.unwrap();
    let block = plan(&d, &static_tags());
    let v = read(&mut d, &block).await;
    assert_eq!(v["FCNT:5"].value, Some(Value::Int(55)));
    assert!(wire.lock().unwrap().outstation.iter().filter(|f| f[0] & 0x40 == 0).count() >= 2, "several fragments");
    // (loading the peer overflowed the five-event buffers as well; let that integrity poll pass first)
    read(&mut d, &block).await;
    let overflows = |d: &DnpDriver| d.station().lock().unwrap().counters.event_buffer_overflows;
    let before = overflows(&d);
    for i in 0..20 {
        peer.apply(&format!("ai 0 {i} 1 {}", T0 + 100_000 + i));
    }
    let v = read(&mut d, &block).await;
    assert_eq!(v["AI:0"].value, Some(Value::Int(19)));
    assert_eq!(overflows(&d), before + 1);
    assert!(d.station().lock().unwrap().need_integrity);
    read(&mut d, &block).await;
    assert!(!d.station().lock().unwrap().need_integrity);
    // opendnp3 sends REQUEST_LINK_STATUS after two idle seconds and closes a link that does not answer
    eventually("a link status request", 10, || wire.lock().unwrap().outstation_link.contains(&9)).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(d.connected(), "the link was kept");
    read(&mut d, &block).await;
    read_only(&mut peer, &wire, false);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the opendnp3 peer (tests/opendnp3_peer/build.sh) in OPENTAG_DNP3_PEER"]
async fn opendnp3_unsolicited_reports_when_asked_for() {
    let mut peer = Peer::start(50, 2048);
    load(&mut peer);
    let (port, wire) = relay(peer.port).await;
    let mut d = driver(port, json!({"unsolicited": true}));
    d.connect().await.unwrap();
    let block = plan(&d, &tags(&[("BI:0", DType::Bool)]));
    read(&mut d, &block).await;
    let station = d.station();
    let reports = || station.lock().unwrap().counters.unsolicited_responses;
    // the events left over from loading, if any, are reported once unsolicited reporting is enabled
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = reports();
    peer.apply(&format!("bi 0 0 1 {}", T0 + 200_000));
    eventually("an unsolicited report", 10, || reports() > before).await;
    // read without the driver polling for it: the value was pushed
    let v = station.lock().unwrap().read(&opentag_driver_dnp3::parse_point("BI:0").unwrap(), DType::Bool);
    assert_eq!((v.value, v.source_ts), (Some(Value::Bool(false)), Some(t(T0 + 200_000))));
    // confirmed in time: opendnp3 does not send it again
    let count = reports();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(reports(), count, "no retransmission");
    read_only(&mut peer, &wire, true);
}

/// A subscribing driver on its own (no worker): connect, subscribe, and the queue the worker would give it.
async fn subscribed(
    port: u16,
    params: Json,
    list: &[(&str, DType)],
) -> (DnpDriver, Arc<opentag_core::push::PushQueue>) {
    let mut params = params;
    params.as_object_mut().unwrap().insert("update_mode".into(), json!("subscribe"));
    let mut d = driver(port, params);
    d.connect().await.unwrap();
    let block = plan(&d, &tags(list));
    assert!(block.subscribed());
    // The outstation reports its start once, before the integrity poll of the connect is answered or just after it. In the
    // second case the driver owes another integrity poll, which repeats the values: it is done before a test counts them.
    let station = d.station();
    let settled = || {
        let s = station.lock().unwrap();
        s.counters.unsolicited_responses > 0 && !s.need_integrity
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while !settled() {
            // a read right after a poll is answered from it, so one may not be enough
            d.read(block.as_ref()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the outstation reports its start and answers the integrity poll");
    let request = opentag_core::driver::SubscribeRequest {
        groups: vec![opentag_core::driver::SubscribeGroup { rate_ms: 60_000, blocks: vec![block] }],
    };
    let queue = opentag_core::push::PushQueue::new(1024);
    let outcome = d.subscribe(&request, queue.open()).await.unwrap();
    assert!(outcome.refused.is_empty(), "{outcome:?}");
    (d, queue)
}

/// Call `service` as the worker would until `done` accepts what the queue delivered.
async fn serve_until(
    d: &mut DnpDriver,
    queue: &opentag_core::push::PushQueue,
    what: &str,
    mut done: impl FnMut(&[opentag_core::push::PushUpdate]) -> bool,
) -> Vec<opentag_core::push::PushUpdate> {
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            got.extend(queue.take());
            if done(&got) {
                return;
            }
            let next = d.service().await.unwrap().expect("a subscription keeps asking to be served");
            tokio::time::sleep(next.clamp(Duration::from_millis(10), Duration::from_millis(100))).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}: {got:?}"));
    got
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the opendnp3 peer (tests/opendnp3_peer/build.sh) in OPENTAG_DNP3_PEER"]
async fn opendnp3_events_between_scans_are_delivered_in_order_with_their_times() {
    let mut peer = Peer::start(50, 2048);
    load(&mut peer);
    let (port, wire) = relay(peer.port).await;
    let (mut d, queue) =
        subscribed(port, json!({"event_poll_ms": 100}), &[("AI:1", DType::Float64), ("BI:0", DType::Bool)]).await;
    // the integrity poll of the connect gave both tags a value
    let initial = queue.take();
    assert_eq!(initial.len(), 2, "{initial:?}");
    assert!(initial.iter().all(|u| u.value.quality == Quality::Good));
    // three changes of one point and one of another, each with its own outstation time
    let t1 = T0 + 70_000;
    for (n, v) in [1.5, 2.5, 3.5].into_iter().enumerate() {
        peer.apply(&format!("ai 1 {v} 1 {}", t1 + n as i64));
    }
    peer.apply(&format!("bi 0 0 1 {}", t1 + 10));
    let got = serve_until(&mut d, &queue, "four updates", |g| g.len() >= 4).await;
    let of = |tag: &str| -> Vec<(Option<Value>, Option<Timestamp>)> {
        got.iter().filter(|u| u.tag == tag).map(|u| (u.value.value.clone(), u.value.source_ts)).collect()
    };
    assert_eq!(
        of("AI:1"),
        vec![
            (Some(Value::Float(1.5)), Some(t(t1))),
            (Some(Value::Float(2.5)), Some(t(t1 + 1))),
            (Some(Value::Float(3.5)), Some(t(t1 + 2))),
        ],
        "every event of the point, in order, with the outstation's time (g32v7)"
    );
    assert_eq!(of("BI:0"), vec![(Some(Value::Bool(false)), Some(t(t1 + 10)))]);
    // confirmed: nothing comes twice
    for _ in 0..5 {
        d.service().await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    assert!(queue.take().is_empty(), "the events were confirmed, so the next event polls bring nothing");
    read_only(&mut peer, &wire, false);
    d.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the opendnp3 peer (tests/opendnp3_peer/build.sh) in OPENTAG_DNP3_PEER"]
async fn opendnp3_unsolicited_events_reach_the_sink_without_a_request_of_ours() {
    let mut peer = Peer::start(50, 2048);
    load(&mut peer);
    let (port, wire) = relay(peer.port).await;
    // no event polls: only the outstation's unsolicited responses bring events
    let (d, queue) = subscribed(port, json!({"event_poll_ms": 0, "unsolicited": true}), &[("BI:0", DType::Bool)]).await;
    let reads = |wire: &Mutex<Wire>| wire.lock().unwrap().master.iter().filter(|f| **f == 0x01).count();
    let before = reads(&wire);
    assert_eq!(queue.take().len(), 1, "the initial value");
    let t1 = T0 + 80_000;
    for n in 0..3 {
        peer.apply(&format!("bi 0 {} 1 {}", n % 2, t1 + n));
    }
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while got.len() < 3 {
            got.extend(queue.take());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("three events by unsolicited response");
    assert_eq!(
        got.iter().map(|u| (u.value.value.clone(), u.value.source_ts)).collect::<Vec<_>>(),
        vec![
            (Some(Value::Bool(false)), Some(t(t1))),
            (Some(Value::Bool(true)), Some(t(t1 + 1))),
            (Some(Value::Bool(false)), Some(t(t1 + 2))),
        ]
    );
    assert_eq!(reads(&wire), before, "no READ went out for them");
    // confirmed in time, so opendnp3 does not send them again
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(queue.take().is_empty(), "no retransmission");
    assert!(d.station().lock().unwrap().counters.unsolicited_responses >= 1);
    read_only(&mut peer, &wire, true);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the opendnp3 peer (tests/opendnp3_peer/build.sh) in OPENTAG_DNP3_PEER"]
async fn opendnp3_event_buffer_overflow_leads_to_an_integrity_poll() {
    let mut peer = Peer::start(5, 2048);
    load(&mut peer);
    let (port, wire) = relay(peer.port).await;
    let (mut d, queue) =
        subscribed(port, json!({"event_poll_ms": 100}), &[("AI:0", DType::Int32), ("AI:1", DType::Float64)]).await;
    // loading the peer overflowed its buffers too: let an event poll or two see (and clear) that first
    for _ in 0..4 {
        d.service().await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    queue.take();
    let polls = |d: &DnpDriver| d.station().lock().unwrap().counters.integrity_polls;
    let (before, overflows) = (polls(&d), d.station().lock().unwrap().counters.event_buffer_overflows);
    // an event of ai 1, then so many of ai 0 that it is pushed out of the five-event buffer
    peer.apply(&format!("ai 1 77.5 1 {}", T0 + 90_000));
    for i in 0..20 {
        peer.apply(&format!("ai 0 {i} 1 {}", T0 + 90_001 + i));
    }
    let got = serve_until(&mut d, &queue, "the integrity poll", |g| {
        g.iter().any(|u| u.tag == "AI:1" && u.value.value == Some(Value::Float(77.5)))
    })
    .await;
    assert_eq!(d.station().lock().unwrap().counters.event_buffer_overflows, overflows + 1);
    assert_eq!(polls(&d), before + 1, "one integrity poll for the overflow");
    assert!(!d.station().lock().unwrap().need_integrity);
    let last = got.iter().rev().find(|u| u.tag == "AI:0").unwrap();
    assert_eq!(last.value.value, Some(Value::Int(19)), "the newest value of the point");
    let id = d.identity().await;
    assert_eq!(id["integrity_pending"], json!(false));
    read_only(&mut peer, &wire, false);
}

/// The startup race is handled: a peer that dies before `ready` (as one does when its port was taken) is started
/// again, and the second one is used. Runs without the real peer, with a shell script in its place.
#[cfg(unix)]
#[test]
fn a_peer_that_dies_before_ready_is_started_again() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("opentag-dnp3-peer-retry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("peer.sh");
    let counter = dir.join("starts");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho x >> {c}\nif [ \"$(wc -l < {c})\" -lt 3 ]; then echo \"cannot listen on port $1\" >&2; exit 3; fi\necho ready\nwhile read line; do echo ok; done\n",
            c = counter.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut peer = Peer::start_binary(script.to_str().unwrap(), 4, 2048, &[]);
    assert_eq!(std::fs::read_to_string(&counter).unwrap().lines().count(), 3, "two failed starts, then one that works");
    assert_eq!(peer.ask("report"), "ok");
    drop(peer);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Read everything, take an event and read again; the peer saw no control.
async fn reads_and_takes_events(peer: &mut Peer, mut d: DnpDriver) -> DnpDriver {
    eventually_connected(&mut d).await;
    let block = plan(&d, &static_tags());
    let v = read(&mut d, &block).await;
    assert_eq!(v["FCNT:5"].value, Some(Value::Int(55)));
    peer.apply(&format!("bi 0 0 1 {}", T0 + 60_000));
    let v = read(&mut d, &block).await;
    assert_eq!((v["BI:0"].value.clone(), v["BI:0"].source_ts), (Some(Value::Bool(false)), Some(t(T0 + 60_000))));
    d
}

/// The peer opens a serial port half a second after it says `ready`.
async fn eventually_connected(d: &mut DnpDriver) {
    for _ in 0..5 {
        if d.connect().await.is_ok() {
            return;
        }
    }
    d.connect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the opendnp3 peer (tests/opendnp3_peer/build.sh) in OPENTAG_DNP3_PEER"]
async fn opendnp3_acknowledges_confirmed_user_data() {
    let mut peer = Peer::start(50, 2048);
    load(&mut peer);
    let (port, wire) = relay(peer.port).await;
    let mut d = reads_and_takes_events(&mut peer, driver(port, json!({"link_confirm": true}))).await;
    // The driver hands over what it read as soon as its last fragment, the confirm of the events, is sent. The answer of the link to
    // that one is still to come, and may not come any more when the connection is closed.
    let answered = || {
        let w = wire.lock().unwrap();
        w.master.last() == Some(&0) && w.outstation_answers.len() > w.master.len()
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while !answered() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await; // the comparison says what is missing
    d.close().await;
    {
        let w = wire.lock().unwrap();
        // RESET_LINK_STATES, then every fragment of the master; no NACK, so the frame count bit was right each time
        assert_eq!(w.outstation_answers, vec![0; w.master.len() + 1]);
    }
    read_only(&mut peer, &wire, false);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the opendnp3 peer (tests/opendnp3_peer/build.sh) in OPENTAG_DNP3_PEER"]
async fn opendnp3_over_udp() {
    for link_confirm in [false, true] {
        let local = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
        let mut peer = Peer::start_over("udp", &local.to_string());
        load(&mut peer);
        let params = json!({"transport": "udp", "local_port": local, "link_confirm": link_confirm});
        let d = driver(peer.port, params);
        reads_and_takes_events(&mut peer, d).await.close().await;
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the opendnp3 peer (tests/opendnp3_peer/build.sh) in OPENTAG_DNP3_PEER"]
async fn opendnp3_over_a_serial_line() {
    use opentag_testkit::serial::SerialBus;
    for link_confirm in [false, true] {
        // a cable: two pseudo terminals, end to end
        let (ours, theirs) = (SerialBus::open(false).unwrap(), SerialBus::open(false).unwrap());
        let (mut a, mut b) = (ours.attach().await, theirs.attach().await);
        let cable = tokio::spawn(async move { tokio::io::copy_bidirectional(&mut a, &mut b).await });
        let mut peer = Peer::start_over("serial", theirs.path().to_str().unwrap());
        load(&mut peer);
        let mut device = Device::new("SITE/RTU", "SITE", "RTU", "dnp3", ours.path().to_str().unwrap(), 0, vec![]);
        device.timeout_ms = 3000;
        device.params = json!({"transport": "serial", "link_confirm": link_confirm}).as_object().unwrap().clone();
        reads_and_takes_events(&mut peer, DnpDriver::new(&device).unwrap()).await.close().await;
        cable.abort();
    }
}
