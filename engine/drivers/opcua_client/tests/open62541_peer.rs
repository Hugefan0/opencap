//! The driver's subscriptions against open62541, an OPC UA server that shares no code with opentag's own (D-504).
//!
//! The server is `tests/scada/open62541-server/peer_server.c` (open62541 v1.4.22, MPL-2.0, built by `build.sh` next to it,
//! a separate process that is never linked). The tests start it on a loopback port, give it values through its stdin
//! (opentag writes to no server) and wait on conditions.
//!
//! Where the binary is: `OPENTAG_OPEN62541_SERVER`, else the build directory of the script. Without it the tests print
//! that they are skipped and pass, unless `OPENTAG_REQUIRE_OPCUA_PEER` is set: `.github/workflows/opcua-peer.yml` builds
//! the server and sets it, so the peer is never silently missing in CI. Windows and macOS have no build of it here.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::{Driver, SubscribeGroup, SubscribeRequest};
use opentag_core::health::State;
use opentag_core::push::PushQueue;
use opentag_core::time::Span;
use opentag_core::value::{mono, now_utc, Quality, Value};
use opentag_driver_opcua_client::{keys, EnvFn, OpcUaClientDriver};
use opentag_testkit::wait::eventually;

use common::*;

const USER: &str = "operator";
const PASSWORD: &str = "peer-Pa55word";

/// The path of the built server, or `None` when this machine has none (and none is required).
fn binary() -> Option<PathBuf> {
    let path = std::env::var_os("OPENTAG_OPEN62541_SERVER").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../tests/scada/open62541-server/build/opentag_peer_server")
    });
    if cfg!(unix) && path.is_file() {
        return Some(path);
    }
    assert!(
        std::env::var_os("OPENTAG_REQUIRE_OPCUA_PEER").is_none(),
        "OPENTAG_REQUIRE_OPCUA_PEER is set and the open62541 peer server is not built at {} (tests/scada/open62541-server/build.sh)",
        path.display()
    );
    eprintln!("skipped: the open62541 peer server is not built (tests/scada/open62541-server/build.sh)");
    None
}

/// A running peer server and its side channel.
struct Peer {
    bin: PathBuf,
    args: Vec<String>,
    port: u16,
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

impl Peer {
    /// Start the server with `args` on a free port, or on `port` when the test restarts it.
    fn start(bin: &PathBuf, args: &[&str], port: Option<u16>) -> Peer {
        let mut last = String::new();
        for _ in 0..20 {
            let port = port.unwrap_or_else(free_port);
            match Self::spawn(bin, args, port) {
                Ok(p) => return p,
                Err(e) => last = e,
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        panic!("the peer server did not start: {last}");
    }

    fn spawn(bin: &PathBuf, args: &[&str], port: u16) -> Result<Peer, String> {
        let mut child = Command::new(bin)
            .args(["--port", &port.to_string()])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("{}: {e}", bin.display()))?;
        let stdin = child.stdin.take().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            // open62541 logs to stdout as well: only the lines of the side channel are the test's
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let ours = ["ready", "ok", "error"].iter().any(|p| line.starts_with(p));
                if ours && tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut peer = Peer {
            bin: bin.clone(),
            args: args.iter().map(|a| a.to_string()).collect(),
            port,
            child,
            stdin,
            lines: rx,
        };
        // (a server that cannot start says why on stderr and exits: do not wait the whole time for it)
        let mut waited = 0;
        let first = loop {
            match peer.lines.recv_timeout(Duration::from_millis(100)) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    if waited < 100 && peer.child.try_wait().unwrap().is_none() =>
                {
                    waited += 1;
                }
                other => break other,
            }
        };
        match first {
            Ok(l) if l.starts_with("ready") => Ok(peer),
            other => {
                let _ = peer.child.kill();
                let _ = peer.child.wait();
                Err(format!("no `ready` line from the server on port {port}: {other:?}"))
            }
        }
    }

    /// One command of the side channel; the server's answer (`ok ...`).
    fn cmd(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
        let answer = self.lines.recv_timeout(Duration::from_secs(10)).expect("no answer from the peer server");
        assert!(answer.starts_with("ok"), "`{line}`: {answer}");
    }

    /// Kill the process (no goodbye, as a power cut) and return the server's port and arguments.
    fn kill(mut self) -> (PathBuf, Vec<String>, u16) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let (bin, args, port) = (self.bin.clone(), self.args.clone(), self.port);
        (bin, args, port)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn restart(old: (PathBuf, Vec<String>, u16)) -> Peer {
    let args: Vec<&str> = old.1.iter().map(String::as_str).collect();
    Peer::start(&old.0, &args, Some(old.2))
}

fn node(name: &str) -> String {
    format!("ns=2;s={name}")
}

/// A subscribing device with tags `(name, node, dtype)`.
fn device(port: u16, tags: Vec<Tag>, scan_ms: i64, params: serde_json::Value) -> Device {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let name = format!("O{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let mut d = Device::new(&format!("S/{name}"), "S", &name, "opcua_client", "127.0.0.1", i64::from(port), tags);
    d.timeout_ms = 5000;
    d.scan_ms = scan_ms;
    d.min_scan_ms = 1;
    d.demote_for_ms = 500;
    d.params.insert("endpoint".into(), json!(format!("opc.tcp://127.0.0.1:{port}")));
    d.params.insert("pki_dir".into(), json!(scratch("peer-client").to_string_lossy()));
    d.params.insert("update_mode".into(), json!("subscribe"));
    for (k, v) in params.as_object().unwrap() {
        d.params.insert(k.clone(), v.clone());
    }
    d
}

fn tag(name: &str, dtype: DType) -> Tag {
    Tag::new(name, &node(name), dtype)
}

fn fast() -> serde_json::Value {
    json!({"publishing_interval_ms": 50, "sampling_interval_ms": 0})
}

#[tokio::test(flavor = "multi_thread")]
async fn every_scalar_type_a_string_and_the_arrays_arrive_as_their_initial_values() {
    let Some(bin) = binary() else { return };
    let peer = Peer::start(&bin, &["--counter-ms", "0", "--many", "0"], None);
    let mut tags = vec![
        tag("Bool", DType::Bool),
        tag("SByte", DType::Int8),
        tag("Byte", DType::Uint8),
        tag("Int16", DType::Int16),
        tag("UInt16", DType::Uint16),
        tag("Int32", DType::Int32),
        tag("UInt32", DType::Uint32),
        tag("Int64", DType::Int64),
        tag("UInt64", DType::Uint64),
        tag("Float", DType::Float32),
        tag("Double", DType::Float64),
        tag("String", DType::String),
        tag("Text", DType::String),
        tag("Time", DType::Date),
    ];
    for (name, dtype, len) in [("Ints", DType::Int32, 4), ("Doubles", DType::Float64, 3), ("Strings", DType::String, 2)]
    {
        tags.push(Tag { array: Some(vec![len]), ..tag(name, dtype) });
    }
    let c = Client::start(device(peer.port, tags, 60_000, fast()));
    c.subscribed().await;
    let push = c.push();
    assert_eq!((push.subscribed_tags, push.refused.len()), (17, 0), "{push:?}");
    eventually("the initial values", 30.0, || c.int("Int32").is_some() && c.get("Strings").quality == Quality::Good)
        .await;
    let v = |t: &str| c.get(t).value;
    assert_eq!(v("Bool"), Some(Value::Bool(true)));
    assert_eq!(v("SByte"), Some(Value::Int(-5)));
    assert_eq!(v("Byte"), Some(Value::Int(200)));
    assert_eq!(v("Int16"), Some(Value::Int(-1234)));
    assert_eq!(v("UInt16"), Some(Value::Int(54321)));
    assert_eq!(v("Int32"), Some(Value::Int(-123_456)));
    assert_eq!(v("UInt32"), Some(Value::Int(4_000_000_000)));
    assert_eq!(v("Int64"), Some(Value::Int(-9_000_000_000_000)));
    assert_eq!(v("UInt64"), Some(Value::Int(9_000_000_000_000)));
    assert_eq!(v("Float"), Some(Value::Float(1.5)));
    assert_eq!(v("Double"), Some(Value::Float(2.25)));
    assert_eq!(v("String"), Some(Value::Str("hello peer".into())));
    assert_eq!(v("Text"), Some(Value::Str("Pumpe 7: Grenzwert überschritten".into())), "UTF-8 survives");
    assert_eq!(v("Time"), Some(Value::Str("2026-01-02T03:04:05.000Z".into())));
    let list = |items: &[Value]| Some(Value::List(items.to_vec()));
    assert_eq!(v("Ints"), list(&[Value::Int(10), Value::Int(20), Value::Int(30), Value::Int(40)]));
    assert_eq!(v("Doubles"), list(&[Value::Float(0.5), Value::Float(1.5), Value::Float(2.5)]));
    assert_eq!(v("Strings"), list(&[Value::Str("alpha".into()), Value::Str("beta".into())]));
    for t in ["Int32", "Double", "Ints"] {
        assert_eq!(c.get(t).quality, Quality::Good, "{t}");
    }
    c.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_arrive_in_order_with_the_servers_own_source_timestamps_and_arrays_and_strings_follow() {
    let Some(bin) = binary() else { return };
    let mut peer = Peer::start(&bin, &["--counter-ms", "0", "--many", "0"], None);
    let tags = vec![
        tag("Int32", DType::Int32),
        tag("Text", DType::String),
        Tag { array: Some(vec![4]), ..tag("Ints", DType::Int32) },
    ];
    let c = Client::start(device(peer.port, tags, 60_000, fast()));
    c.subscribed().await;
    eventually("the initial values", 30.0, || c.int("Int32").is_some() && c.get("Ints").quality == Quality::Good).await;
    let mut rx = c.store.subscribe("peer");
    let mut sent = Vec::new();
    for i in 1..=5i64 {
        let before = now_utc();
        peer.cmd(&format!("set Int32 {}", 1000 + i));
        let after = now_utc();
        sent.push((1000 + i, before, after));
        // each one is seen before the next is made: pacing the stimulus by its outcome
        eventually("the change", 30.0, || c.int("Int32") == Some(1000 + i)).await;
    }
    let mut seen = Vec::new();
    changes_of(&mut rx, "Int32", &mut seen);
    let got: Vec<i64> =
        seen.iter().filter_map(|tv| if let Some(Value::Int(v)) = tv.value { Some(v) } else { None }).collect();
    assert_eq!(got, vec![1001, 1002, 1003, 1004, 1005], "every change once, in order");
    for (tv, (_, before, after)) in seen.iter().zip(&sent) {
        // the server's time for the change, written by its own clock inside the interval of the command
        let ts = tv.source_ts.expect("a source timestamp");
        let slack = Span::from_millis(2);
        assert!(ts >= *before - slack && ts <= *after + slack, "{ts:?} is outside [{before:?}, {after:?}]");
    }
    peer.cmd("sets Text Pumpe 8: ok");
    peer.cmd("seta Ints 4,3,2,1");
    eventually("the string", 30.0, || c.get("Text").value == Some(Value::Str("Pumpe 8: ok".into()))).await;
    eventually("the array", 30.0, || c.get("Ints").value == Some(Value::List([4, 3, 2, 1].map(Value::Int).to_vec())))
        .await;
    assert_eq!(c.push().overflow, 0);
    c.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_variable_the_server_changes_on_a_timer_counts_up_without_repeats_or_reordering() {
    let Some(bin) = binary() else { return };
    let peer = Peer::start(&bin, &["--counter-ms", "100", "--many", "0"], None);
    let c = Client::start(device(peer.port, vec![tag("Counter", DType::Int32)], 60_000, fast()));
    c.subscribed().await;
    let mut rx = c.store.subscribe("counter");
    let mut seen = Vec::new();
    eventually("twenty values", 60.0, || {
        changes_of(&mut rx, "Counter", &mut seen);
        seen.len() >= 20
    })
    .await;
    let values: Vec<i64> =
        seen.iter().filter_map(|tv| if let Some(Value::Int(v)) = tv.value { Some(v) } else { None }).collect();
    assert!(values.windows(2).all(|w| w[0] < w[1]), "each value once, in order: {values:?}");
    // sampled at 0 (as fast as the server can) the counter loses nothing between publishes
    assert!(values.windows(2).all(|w| w[1] - w[0] == 1), "a count was lost: {values:?}");
    let times: Vec<_> = seen.iter().filter_map(|tv| tv.source_ts).collect();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "the server's timestamps run backwards: {times:?}");
    c.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_intervals_the_server_revises_are_the_ones_the_driver_goes_by() {
    let Some(bin) = binary() else { return };
    // the server publishes no faster than every 400 ms and samples no faster than every 300 ms
    let peer =
        Peer::start(&bin, &["--counter-ms", "100", "--many", "0", "--min-publish", "400", "--min-sample", "300"], None);
    let tags = vec![tag("Counter", DType::Int32), tag("Int32", DType::Int32)];
    let dev = device(
        peer.port,
        tags,
        1000,
        json!({"publishing_interval_ms": 50, "sampling_interval_ms": 50, "keepalive_ms": 1000}),
    );

    // the driver alone: asked for 50 ms and a keep-alive after 20 publishes (1 s), the server says 400 ms, so the keep-alive
    // is 20 x 400 ms = 8 s and the subscription is dead after two of them and the 3 s timeout (not after 2 x 1 s + 3 s)
    let mut d = OpcUaClientDriver::new(&{
        let mut d = dev.clone();
        d.timeout_ms = 3000;
        d
    })
    .unwrap();
    let all: Vec<&Tag> = dev.tags.iter().collect();
    let plan = d.plan(&all);
    let request = SubscribeRequest { groups: vec![SubscribeGroup { rate_ms: 1000, blocks: plan.blocks.clone() }] };
    let queue = PushQueue::new(64);
    d.connect().await.unwrap();
    let outcome = d.subscribe(&request, queue.open()).await.unwrap();
    assert!(outcome.refused.is_empty(), "{outcome:?}");
    assert_eq!(outcome.keepalive, Some(Duration::from_secs(19)), "{outcome:?}");

    // and the values: the counter ticks every 100 ms, the server samples every 300 ms, so each notification is
    // about three counts after the one before, and never one
    let mut got: Vec<i64> = Vec::new();
    eventually("six counter values", 60.0, || {
        for u in queue.take() {
            if let (true, Some(Value::Int(v))) = (u.tag == "Counter", u.value.value) {
                got.push(v);
            }
        }
        got.len() >= 6
    })
    .await;
    let steps: Vec<i64> = got.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(steps.iter().all(|s| (2..=5).contains(s)), "the server's 300 ms sampling is not what arrived: {got:?}");
    d.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_the_server_has_not_is_refused_with_the_reason_and_the_other_tags_work() {
    let Some(bin) = binary() else { return };
    let mut peer = Peer::start(&bin, &["--counter-ms", "0", "--many", "0"], None);
    let tags = vec![tag("Int32", DType::Int32), tag("DoesNotExist", DType::Int32), tag("Double", DType::Float64)];
    let c = Client::start(device(peer.port, tags, 200, fast()));
    c.subscribed().await;
    eventually("the nodes that exist", 30.0, || {
        c.int("Int32") == Some(-123_456) && c.get("Double").value == Some(Value::Float(2.25))
    })
    .await;
    let push = c.push();
    assert_eq!(push.subscribed_tags, 2, "{push:?}");
    assert_eq!(push.refused.len(), 1, "{push:?}");
    assert!(push.refused["DoesNotExist"].contains("BadNodeIdUnknown"), "{push:?}");
    eventually("the missing node's quality", 30.0, || c.get("DoesNotExist").quality == Quality::BadConfig).await;
    peer.cmd("set Int32 5");
    eventually("a change on the monitored node", 30.0, || c.int("Int32") == Some(5)).await;
    c.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn more_items_than_one_subscription_holds_are_polled_or_split_by_max_items_per_subscription() {
    let Some(bin) = binary() else { return };
    const N: usize = 150;
    let mut peer =
        Peer::start(&bin, &["--counter-ms", "0", "--many", "150", "--max-items-per-subscription", "100"], None);
    let names: Vec<String> = (0..N).map(|i| format!("Many{i:04}")).collect();
    let tags = |names: &[String]| names.iter().map(|n| tag(n, DType::Int32)).collect::<Vec<_>>();

    // one subscription for the device: the server takes 100 and refuses the rest, which are polled and report why
    let one = Client::start(device(peer.port, tags(&names), 200, fast()));
    one.subscribed().await;
    eventually("every tag has its value", 60.0, || names.iter().enumerate().all(|(i, n)| one.int(n) == Some(i as i64)))
        .await;
    let push = one.push();
    assert_eq!((push.subscribed_tags, push.refused.len()), (100, 50), "{push:?}");
    assert!(push.refused.values().all(|why| why.contains("BadTooManyMonitoredItems")), "{push:?}");
    let (polled, monitored) = (
        push.refused.keys().next().unwrap().clone(),
        names.iter().find(|n| !push.refused.contains_key(*n)).unwrap().clone(),
    );
    peer.cmd(&format!("set {polled} 7001"));
    peer.cmd(&format!("set {monitored} 7002"));
    eventually("the polled one", 30.0, || one.int(&polled) == Some(7001)).await;
    eventually("the monitored one", 30.0, || one.int(&monitored) == Some(7002)).await;
    one.worker.stop().await;

    // the device split over two subscriptions of 100: all 150 arrive by notification
    let two = Client::start(device(
        peer.port,
        tags(&names),
        60_000,
        json!({"publishing_interval_ms": 50, "sampling_interval_ms": 0, "max_items_per_subscription": 100}),
    ));
    two.subscribed().await;
    eventually("every tag, pushed", 60.0, || names.iter().all(|n| two.int(n).is_some())).await;
    let push = two.push();
    assert_eq!((push.subscribed_tags, push.refused.len()), (N as u64, 0), "{push:?}");
    peer.cmd("set Many0149 9");
    eventually("a change on the second subscription", 30.0, || two.int("Many0149") == Some(9)).await;
    two.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_and_restarted_server_gets_its_subscription_again_and_its_final_value_arrives_once() {
    let Some(bin) = binary() else { return };
    let mut peer = Peer::start(&bin, &["--counter-ms", "0", "--many", "0"], None);
    let c = Client::start(device(peer.port, vec![tag("Int32", DType::Int32), tag("Text", DType::String)], 200, fast()));
    c.subscribed().await;
    eventually("the initial value", 30.0, || c.int("Int32") == Some(-123_456)).await;
    peer.cmd("set Int32 5");
    eventually("a change", 30.0, || c.int("Int32") == Some(5)).await;

    let old = peer.kill();
    eventually("bad_comm without a server", 30.0, || c.get("Int32").quality == Quality::BadComm).await;
    assert_eq!(c.get("Int32").value, Some(Value::Int(5)), "the last value is kept");
    assert!(!c.push().live);
    let mut rx = c.store.subscribe("restart");

    let mut peer = restart(old);
    // the new process starts from its own initial values; the client's subscription is made again by itself
    c.subscribed().await;
    eventually("the new server's value", 30.0, || c.int("Int32") == Some(-123_456)).await;
    peer.cmd("set Int32 6");
    eventually("a change from the new subscription", 30.0, || c.int("Int32") == Some(6)).await;
    eventually("state ok", 30.0, || c.worker.device_status(&c.dev.id).unwrap().state == State::Ok).await;
    let mut seen = Vec::new();
    changes_of(&mut rx, "Int32", &mut seen);
    let good: Vec<i64> = seen
        .iter()
        .filter_map(|tv| match (&tv.value, tv.quality) {
            (Some(Value::Int(v)), Quality::Good) => Some(*v),
            _ => None,
        })
        .collect();
    assert_eq!(good, vec![-123_456, 6], "the new server's value once, then the change: {good:?}");
    c.worker.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unchanged_value_stays_good_across_keep_alives_and_the_session_is_not_made_again() {
    let Some(bin) = binary() else { return };
    let peer = Peer::start(&bin, &["--counter-ms", "0", "--many", "0"], None);
    // stale after 600 ms without a read; a keep-alive every 300 ms; dead after 2 x 300 ms and the 1 s timeout
    let mut dev = device(
        peer.port,
        vec![tag("Int32", DType::Int32)],
        200,
        json!({"publishing_interval_ms": 100, "keepalive_ms": 300, "sampling_interval_ms": 0}),
    );
    dev.timeout_ms = 1000;
    let c = Client::start(dev);
    c.subscribed().await;
    eventually("the initial value", 30.0, || c.int("Int32") == Some(-123_456)).await;
    let mut rx = c.store.subscribe("quiet");
    let mut seen = Vec::new();
    let until = mono() + 4.0; // nothing changes: only keep-alives arrive for 4 s
    while mono() < until {
        changes_of(&mut rx, "Int32", &mut seen);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(seen.is_empty(), "an unchanged value went stale, or the subscription was made again: {seen:?}");
    assert_eq!(c.get("Int32").quality, Quality::Good);
    let status = c.worker.device_status(&c.dev.id).unwrap();
    assert_eq!((status.state, status.errors), (State::Ok, 0), "{status:?}");
    c.worker.stop().await;
}

/// The same certificates for both ends, made once.
fn pair(dir: &std::path::Path, name: &str, uri: &str) -> (PathBuf, PathBuf) {
    let (c, k) = (dir.join(format!("{name}.der")), dir.join(format!("{name}.pem")));
    keys::ensure_keypair(&c.to_string_lossy(), &k.to_string_lossy(), uri, None).unwrap();
    (c, k)
}

/// The stack writes its private key as one line (`-----BEGIN PRIVATE KEY-----MII...-----END PRIVATE KEY-----`), which OpenSSL
/// and so open62541 cannot read: the same key with the line breaks of RFC 7468. (The stack reads only its own form of
/// the file when it is wrapped by hand, so the driver does not rewrite the key it generates: D-504.)
fn wrapped(pem: &std::path::Path) -> PathBuf {
    let text = std::fs::read_to_string(pem).unwrap();
    let body = text
        .replace("-----BEGIN PRIVATE KEY-----", "")
        .replace("-----END PRIVATE KEY-----", "")
        .replace(['\r', '\n'], "");
    let lines: Vec<&str> = body.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect();
    let out = pem.with_extension("wrapped.pem");
    std::fs::write(&out, format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", lines.join("\n")))
        .unwrap();
    out
}

/// The key in `open` encrypted with `password`, as `openssl pkcs8 -topk8` does it.
fn lock(open: &std::path::Path, password: &str, to: &std::path::Path) {
    let der = opcua::crypto::CertificateStore::read_pkey(open).unwrap().to_der().unwrap();
    let how = pkcs8::pkcs5::pbes2::Parameters::pbkdf2_sha256_aes256cbc(2048, &[5; 16], &[6; 16]).unwrap();
    let locked = pkcs8::PrivateKeyInfo::try_from(der.as_bytes()).unwrap().encrypt_with_params(how, password).unwrap();
    std::fs::write(to, locked.to_pem("ENCRYPTED PRIVATE KEY", pkcs8::LineEnding::LF).unwrap()).unwrap();
}

fn trust_file(cert: &std::path::Path, trusted: &std::path::Path) {
    let der = std::fs::read(cert).unwrap();
    let c = opcua::crypto::X509::from_der(&der).unwrap();
    std::fs::create_dir_all(trusted).unwrap();
    std::fs::write(trusted.join(opcua::crypto::CertificateStore::cert_file_name(&c)), der).unwrap();
}

/// Basic256Sha256 with SignAndEncrypt and a user, on open62541's security stack (OpenSSL): the session, the user token,
/// a subscription, a change; a wrong password is refused with the server's status.
#[tokio::test(flavor = "multi_thread")]
async fn a_secured_session_with_a_user_works_against_open62541_and_a_wrong_password_is_refused() {
    let Some(bin) = binary() else { return };
    let dir = scratch("peer-pki");
    let (server_cert, server_key) = pair(&dir, "server", "urn:open62541.server.application");
    let (client_cert, client_key) = pair(&dir, "client", "urn:opentag:test:peer-client");
    let mut peer = Peer::start(
        &bin,
        &[
            "--counter-ms",
            "0",
            "--many",
            "0",
            "--cert",
            &server_cert.to_string_lossy(),
            "--key",
            &wrapped(&server_key).to_string_lossy(),
            "--trust",
            &client_cert.to_string_lossy(),
            "--user",
            &format!("{USER}:{PASSWORD}"),
        ],
        None,
    );
    let port = peer.port;
    let secured = |password: &'static str| -> (Device, EnvFn) {
        let pki = dir.join(format!("client-pki-{password}"));
        trust_file(&server_cert, &pki.join("trusted"));
        let dev = device(
            port,
            vec![tag("Int32", DType::Int32)],
            200,
            json!({
                "publishing_interval_ms": 50, "sampling_interval_ms": 0,
                "security_policy": "Basic256Sha256", "message_mode": "SignAndEncrypt",
                "certificate": client_cert.to_string_lossy(), "private_key": client_key.to_string_lossy(),
                "application_uri": "urn:opentag:test:peer-client", "pki_dir": pki.to_string_lossy(),
                "username_env": "PEER_USER", "password_env": "PEER_PASSWORD",
            }),
        );
        let env: EnvFn = Arc::new(move |n| match n {
            "PEER_USER" => Some(USER.into()),
            "PEER_PASSWORD" => Some(password.into()),
            _ => None,
        });
        (dev, env)
    };
    let (dev, env) = secured(PASSWORD);
    let c = Client::start_with_env(dev, env);
    c.subscribed().await;
    eventually("the initial value", 30.0, || c.int("Int32") == Some(-123_456)).await;
    peer.cmd("set Int32 11");
    eventually("a change over the secured session", 30.0, || c.int("Int32") == Some(11)).await;
    c.worker.stop().await;

    // the same with the key of the client encrypted (D-802) and the server pinned instead of trusted (D-803)
    let locked = dir.join("locked.pem");
    lock(&client_key, "key-Pa55-Test", &locked);
    let (mut dev, env) = secured(PASSWORD);
    let empty = dir.join("client-pki-pinned");
    for (key, value) in [
        ("pki_dir", empty.to_string_lossy()),
        ("private_key", locked.to_string_lossy()),
        ("private_key_password_env", "PEER_KEY".into()),
        ("server_certificate", server_cert.to_string_lossy()),
    ] {
        dev.params.insert(key.into(), json!(value));
    }
    let env: EnvFn = Arc::new(move |n| if n == "PEER_KEY" { Some("key-Pa55-Test".into()) } else { env(n) });
    let c = Client::start_with_env(dev.clone(), env.clone());
    c.subscribed().await;
    eventually("the value with an encrypted key and a pinned server", 30.0, || c.int("Int32") == Some(11)).await;
    c.worker.stop().await;
    dev.params.insert("server_certificate".into(), json!(client_cert.to_string_lossy()));
    let c = Client::start_with_env(dev, env);
    eventually("the refusal of a server that is not the pinned one", 30.0, || {
        c.last_error().is_some_and(|e| e.contains("another certificate than server_certificate pins"))
    })
    .await;
    c.worker.stop().await;

    let (dev, env) = secured("wrong-password");
    let bad = Client::start_with_env(dev, env);
    eventually("the refusal", 30.0, || bad.last_error().is_some()).await;
    let why = bad.last_error().unwrap();
    assert!(
        why.contains("connect failed")
            && (why.contains("BadUserAccessDenied") || why.contains("BadIdentityTokenRejected")),
        "{why}"
    );
    assert!(!why.contains("wrong-password"), "{why}");
    assert!(!bad.push().live);
    bad.worker.stop().await;
}
