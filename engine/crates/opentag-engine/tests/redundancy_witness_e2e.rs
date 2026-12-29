//! RFC 0003 phase R2 on the wire: a pair of real `opentag-engine run` processes and a real `opentag-engine witness`,
//! polling one Modbus slave (each node has its own unit id, so the slave's log says who polled and when). The links are
//! UDP relays the test can cut: each node's link to its peer and each node's link to the witness, separately. Loopback only.
//!
//! The case numbers are those of RFC 0003 §11.

#![cfg(unix)]

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use opentag_testkit::{EnipOptions, EnipSim, ModbusSlave, UdpBehaviour};
use serde_json::json;

mod common;
use common::pair::{dual_polling, epoch, modbus_project, polls, role, start, status, witness, Member, Proc};
use common::{free_port, until, Node};

const SECRET: &str = "pair-secret-for-tests";
const HEARTBEAT_MS: u64 = 300;
const TAKEOVER_MS: u64 = 1800;

/// A UDP relay the test can switch off: what the client sends goes to `target`, what `target` answers goes back to the
/// client. Off, it drops both ways.
struct Relay {
    port: u16,
    on: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Relay {
    fn new(target: u16) -> Relay {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let port = socket.local_addr().unwrap().port();
        let (on, stop) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)));
        let (on2, stop2) = (on.clone(), stop.clone());
        let target: SocketAddr = format!("127.0.0.1:{target}").parse().unwrap();
        std::thread::spawn(move || {
            let mut client: Option<SocketAddr> = None;
            let mut buf = vec![0u8; 4096];
            while !stop2.load(Ordering::SeqCst) {
                let Ok((n, from)) = socket.recv_from(&mut buf) else { continue };
                if !on2.load(Ordering::SeqCst) {
                    continue;
                }
                if from == target {
                    if let Some(c) = client {
                        let _ = socket.send_to(&buf[..n], c);
                    }
                } else {
                    client = Some(from);
                    let _ = socket.send_to(&buf[..n], target);
                }
            }
        });
        Relay { port, on, stop }
    }

    fn cut(&self) {
        self.on.store(false, Ordering::SeqCst);
    }

    fn heal(&self) {
        self.on.store(true, Ordering::SeqCst);
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct Pair {
    rt: tokio::runtime::Runtime,
    slave: ModbusSlave,
    a: Node,
    b: Node,
    /// a's link to b, b's link to a, a's link to the witness, b's link to the witness
    ab: Relay,
    ba: Relay,
    aw: Relay,
    bw: Relay,
    w: Proc,
    wdir: std::path::PathBuf,
    wport: u16,
}

/// A node of the pair: it sends to its peer and to the witness through relays. `extra` goes on with its `redundancy` section.
fn node(name: &str, unit: u8, modbus: u16, listen: u16, peer: u16, witness: &str, extra: &str) -> Node {
    let project = modbus_project(modbus, unit, "N");
    let n = Member {
        project,
        primary: unit == 1,
        listen,
        peer,
        secret: SECRET,
        witness,
        heartbeat_ms: HEARTBEAT_MS,
        takeover_ms: TAKEOVER_MS,
        project_sync: false,
        writes: true,
    }
    .prepare(name);
    n.add_yaml(extra);
    n
}

fn pair(name: &str, extra: &str) -> Pair {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let slave = rt.block_on(ModbusSlave::start()).unwrap();
    let modbus = slave.addr().port();
    let (pa, pb, wport) = (free_port(), free_port(), free_port());
    let wdir = std::env::temp_dir().join(format!("opentag-witness-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&wdir);
    let w = witness(wport, &wdir);
    let (ab, ba) = (Relay::new(pb), Relay::new(pa));
    let (aw, bw) = (Relay::new(wport), Relay::new(wport));
    let host = |relay: &Relay| format!("{{kind: host, host: '127.0.0.1:{}'}}", relay.port);
    let a = node(&format!("{name}-a"), 1, modbus, pa, ab.port, &host(&aw), extra);
    let b = node(&format!("{name}-b"), 2, modbus, pb, ba.port, &host(&bw), extra);
    Pair { rt, slave, a, b, ab, ba, aw, bw, w, wdir, wport }
}

fn polls_since(slave: &ModbusSlave, unit: u8, since: Instant) -> usize {
    polls(slave, unit).into_iter().filter(|t| *t > since).count()
}

#[test]
fn with_a_witness_only_the_active_polls_and_a_planned_switchover_hands_over_with_no_overlap() {
    let mut p = pair("sw", "");
    start(&mut p.a, &mut p.b);
    std::thread::sleep(Duration::from_secs(2));
    assert!(!polls(&p.slave, 1).is_empty() && polls(&p.slave, 2).is_empty());
    let st = status(&p.a);
    assert_eq!((st["witness"].clone(), st["witness_ok"].clone()), (json!("host"), json!(true)), "{st}");
    assert_eq!(status(&p.b)["lease_holder"], p.a.health()["instance"], "the standby knows who holds the lease");
    let e0 = epoch(&p.a);

    // R-09: a switchover asked of the standby is refused, asked of the active it works
    let (code, body) = p.b.try_http("POST", "/api/v1/redundancy/switchover", Some("ada"), &[], None).unwrap();
    assert_eq!(code, 409, "{body}");
    let asked = Instant::now();
    let (code, body) = p.a.try_http("POST", "/api/v1/redundancy/switchover", Some("ada"), &[], None).unwrap();
    assert_eq!(code, 200, "{body}");
    until("b to be active", 10, || role(&p.b) == "active");
    until("b to poll", 10, || !polls(&p.slave, 2).is_empty());
    let first_b = polls(&p.slave, 2).into_iter().min().unwrap();
    let last_a = polls(&p.slave, 1).into_iter().max().unwrap();
    assert!(last_a < first_b, "a stopped before b started");
    let gap = first_b.duration_since(last_a);
    assert!(gap < Duration::from_secs(3), "the gap of the hand-over: {gap:?} (asked {:?} ago)", asked.elapsed());
    assert_eq!(role(&p.a), "standby");
    assert_eq!(epoch(&p.b), e0 + 1, "one hand-over is one epoch");
    assert_eq!(status(&p.a)["switchovers"], json!(1));
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(dual_polling(&p.slave, 3), None, "never two pollers");
    assert_eq!(role(&p.a), "standby", "the node that handed over does not take the duty back");
    // a node without a pair or with the witness off says no (the API of a viewer is read only)
    assert_eq!(p.a.try_http("POST", "/api/v1/redundancy/switchover", Some("vera"), &[], None).unwrap().0, 403);
}

/// The device does not answer, so the search would ask it again 5 s after the first time.
#[test]
fn a_search_for_devices_ends_when_the_node_hands_over_and_the_other_one_can_make_the_next() {
    let mut p = pair("search", "");
    let silent = || {
        let device = p.rt.block_on(EnipSim::start(EnipOptions::compact_logix())).unwrap();
        device.set_udp_behaviour(UdpBehaviour::Silent);
        device
    };
    let (first, second) = (silent(), silent());
    start(&mut p.a, &mut p.b);
    const SEARCH: &str = "/api/v1/channels/Plant/discover";
    let search = |node: &Node, device: &EnipSim, timeout_ms: u64| {
        let range = format!("127.0.0.1:{}", device.port());
        let asked = json!({"driver": "enip", "range": range, "timeout_ms": timeout_ms});
        node.http("POST", SEARCH, "ada", Some(&asked)).0
    };
    let state = |node: &Node| node.http("GET", SEARCH, "ada", None).1["state"].clone();

    assert_eq!((search(&p.a, &first, 5000), search(&p.b, &first, 5000)), (202, 409));
    until("the first question", 10, || !first.datagrams().is_empty());
    let asked = first.datagrams()[0].at;
    assert_eq!(p.a.http("POST", "/api/v1/redundancy/switchover", "ada", None).0, 200);
    until("b to be active", 10, || role(&p.b) == "active");
    assert_eq!(state(&p.a), "cancelled");
    let ended = p.a.logged("discovery.cancelled");
    assert_eq!((ended.len(), &ended[0]["by"]), (1, &json!("standby")), "{ended:?}");
    let questions = first.datagrams().len();

    assert_eq!((search(&p.b, &second, 3000), search(&p.a, &second, 3000)), (202, 409));
    until("the search of b to end", 30, || state(&p.b) == "done");
    assert!(asked.elapsed() > Duration::from_secs(5));
    assert_eq!((first.datagrams().len(), second.datagrams().len()), (questions, 2));
}

#[test]
fn a_cut_of_the_peer_link_alone_causes_no_takeover_r03() {
    let mut p = pair("r03", "");
    start(&mut p.a, &mut p.b);
    let e0 = epoch(&p.a);
    // the nodes stop hearing each other; both still reach the witness, which says the lease is held and renewed
    p.ab.cut();
    p.ba.cut();
    std::thread::sleep(Duration::from_millis(TAKEOVER_MS * 3));
    assert_eq!((role(&p.a), role(&p.b)), ("active".into(), "standby".into()));
    assert!(polls_since(&p.slave, 2, p.slave.requests()[0].0) == 0, "the standby never polled");
    assert_eq!(epoch(&p.a), e0, "no takeover, no new epoch");
    assert_eq!(p.b.health()["pair_ok"], json!(false), "the standby reports the peer as silent");
    p.ab.heal();
    p.ba.heal();
    until("the link to be seen again", 10, || p.b.health()["pair_ok"] == json!(true));
    assert_eq!(dual_polling(&p.slave, 2), None);
}

#[test]
fn an_active_cut_from_the_witness_and_its_peer_stops_polling_and_the_standby_takes_over_r04() {
    let mut p = pair("r04", "");
    start(&mut p.a, &mut p.b);
    let cut_at = Instant::now();
    for r in [&p.ab, &p.ba, &p.aw] {
        r.cut();
    }
    // a cannot renew: it fences itself before the lease can run out; b claims after it did
    until("b to take over", 20, || role(&p.b) == "active");
    until("b to poll", 10, || !polls(&p.slave, 2).is_empty());
    assert_eq!(role(&p.a), "isolated", "a knows it is cut off");
    let first_b = polls(&p.slave, 2).into_iter().min().unwrap();
    let last_a = polls(&p.slave, 1).into_iter().max().unwrap();
    assert!(last_a < first_b, "a stopped polling before b started");
    assert!(first_b.duration_since(cut_at) < Duration::from_secs(15), "takeover within 15 s");
    // healing: a learns that b holds the lease and stands by; it never polls again
    for r in [&p.ab, &p.ba, &p.aw] {
        r.heal();
    }
    until("a to stand by", 20, || role(&p.a) == "standby");
    let healed = Instant::now();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(polls_since(&p.slave, 1, healed), 0);
    assert_eq!(dual_polling(&p.slave, 2), None);
    assert!(epoch(&p.a) == epoch(&p.b) && epoch(&p.b) >= 2);
}

#[test]
fn a_frozen_active_that_wakes_up_demotes_itself_and_sends_not_one_request_r02() {
    let mut p = pair("r02", "");
    start(&mut p.a, &mut p.b);
    p.a.signal("STOP");
    until("b to take over", 20, || role(&p.b) == "active");
    until("b to poll", 10, || !polls(&p.slave, 2).is_empty());
    // the instant before it wakes: from here on a must send nothing (its lease ran out while it slept, and the channel
    // workers check the fence before every request)
    let woke = Instant::now();
    p.a.signal("CONT");
    until("a to give up", 10, || role(&p.a) != "active");
    assert!(woke.elapsed() < Duration::from_secs(2), "{:?}", woke.elapsed());
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(polls_since(&p.slave, 1, woke), 0, "a frozen node that wakes sends no request at all");
    assert_eq!(dual_polling(&p.slave, 2), None);
    until("a to stand by", 10, || role(&p.a) == "standby");
}

#[test]
fn a_witness_that_is_down_with_both_nodes_healthy_changes_nothing_r05_and_a_dead_active_is_not_replaced_without_it_r06()
{
    let mut p = pair("r05", "");
    start(&mut p.a, &mut p.b);
    let e0 = epoch(&p.a);
    p.w.kill();
    // R-05: both nodes see it is gone, hear each other, and nothing moves: polling is uninterrupted
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_millis(TAKEOVER_MS * 4));
    assert_eq!((role(&p.a), role(&p.b)), ("active".into(), "standby".into()));
    assert!(polls_since(&p.slave, 1, t0) > 20, "the active kept polling through the outage");
    assert_eq!(polls(&p.slave, 2).len(), 0);
    assert_eq!(status(&p.a)["witness_ok"], json!(false));
    assert_eq!(p.a.health()["status"], json!("ok"), "a witness outage alone is not a fault of the pair");
    // R-06: and now the active dies: nobody can prove it, so the standby does not take over by itself
    p.a.stop();
    std::thread::sleep(Duration::from_millis(TAKEOVER_MS * 3));
    assert_eq!(role(&p.b), "standby", "no witness, no takeover");
    assert_eq!(polls(&p.slave, 2).len(), 0);
    // the witness comes back (on the same port, with its epoch file): b may claim now, after it has settled
    p.w = witness(p.wport, &p.wdir);
    until("b to take over", 20, || role(&p.b) == "active");
    assert!(epoch(&p.b) > e0, "the epoch continues across the witness's restart");
}

#[test]
fn with_give_back_auto_the_primary_gets_the_duty_back_after_it_has_stood_by_for_a_while() {
    let mut p = pair("gb", "  give_back: auto\n  give_back_after_s: 30\n");
    start(&mut p.a, &mut p.b);
    let e0 = epoch(&p.a);
    // the primary dies; the secondary takes over; the primary returns and stands by (no give-back by itself)
    p.a.stop();
    until("b to take over", 20, || role(&p.b) == "active");
    p.a.start();
    until("a to stand by", 20, || role(&p.a) == "standby");
    let returned = Instant::now();
    std::thread::sleep(Duration::from_secs(10));
    assert_eq!(role(&p.b), "active", "ten seconds are not thirty");
    // after give_back_after_s the primary asks, the secondary stops polling and releases the lease, the primary claims
    until("a to be active again", 60, || role(&p.a) == "active");
    assert!(returned.elapsed() >= Duration::from_secs(29), "{:?}", returned.elapsed());
    until("b to stand by", 20, || role(&p.b) == "standby");
    // a is active as soon as it holds the lease; its workers poll a moment later (longer on a busy machine: this assertion
    // failed in CI and in a full local run, and passed alone)
    until("a to poll again", 20, || polls(&p.slave, 1).iter().any(|t| *t > returned));
    let first_a_again = polls(&p.slave, 1).into_iter().filter(|t| *t > returned).min().expect("a polls again");
    let last_b = polls(&p.slave, 2).into_iter().max().unwrap();
    assert!(last_b < first_a_again, "b stopped before a started");
    assert!(epoch(&p.a) >= e0 + 2, "one takeover and one give-back");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(role(&p.b), "standby", "the secondary does not claim the lease back");
    assert_eq!(dual_polling(&p.slave, 3), None);
}

/// RFC 0003 R-10: for a minute, kill and restart the nodes and the witness, freeze nodes, cut and heal every link, at
/// random (a fixed seed: a failure can be run again). At no moment may two nodes poll, the epoch of a node never goes
/// back, and when everything is healed the pair settles with exactly one active node.
#[test]
fn a_minute_of_random_kills_freezes_and_cuts_never_leaves_two_pollers_r10() {
    let mut p = pair("r10", "");
    start(&mut p.a, &mut p.b);
    // OPENTAG_CHAOS_SEED runs another sequence; the default is fixed
    let mut seed: u64 =
        std::env::var("OPENTAG_CHAOS_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(0x2545_F491_4F6C_DD1D);
    assert!(seed != 0, "the seed must not be 0");
    println!("chaos seed {seed}");
    let mut rnd = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    // what is running: a, b (a node that is stopped or frozen is not asked)
    let (mut a_up, mut b_up) = (true, true);
    let (mut a_frozen, mut b_frozen) = (false, false);
    let (mut last_a, mut last_b) = (0u64, 0u64);
    let mut log: Vec<String> = Vec::new();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        let which = rnd(10);
        let who_a = rnd(2) == 0;
        let act = match which {
            0 => {
                let (up, frozen, n) =
                    if who_a { (&mut a_up, &mut a_frozen, &mut p.a) } else { (&mut b_up, &mut b_frozen, &mut p.b) };
                if *up && !*frozen {
                    n.stop();
                    *up = false;
                    "kill"
                } else if !*up {
                    n.start();
                    *up = true;
                    "restart"
                } else {
                    "nothing"
                }
            }
            1 | 2 => {
                let (up, frozen, n) =
                    if who_a { (&mut a_up, &mut a_frozen, &p.a) } else { (&mut b_up, &mut b_frozen, &p.b) };
                if *up && !*frozen {
                    n.signal("STOP");
                    *frozen = true;
                    "freeze"
                } else if *frozen {
                    n.signal("CONT");
                    *frozen = false;
                    "thaw"
                } else {
                    "nothing"
                }
            }
            3 | 4 => {
                let r = if who_a { &p.aw } else { &p.bw };
                if r.on.load(Ordering::SeqCst) {
                    r.cut();
                    "cut witness link"
                } else {
                    r.heal();
                    "heal witness link"
                }
            }
            5 | 6 => {
                let r = if who_a { &p.ab } else { &p.ba };
                if r.on.load(Ordering::SeqCst) {
                    r.cut();
                    "cut peer link"
                } else {
                    r.heal();
                    "heal peer link"
                }
            }
            7 => {
                if p.w.0.is_some() {
                    p.w.kill();
                    "kill witness"
                } else {
                    p.w = witness(p.wport, &p.wdir);
                    "restart witness"
                }
            }
            _ => "nothing",
        };
        log.push(format!("{:>5.1}s {act} {}", started.elapsed().as_secs_f64(), if who_a { "a" } else { "b" }));
        // the epoch of a node that answers never goes back
        for (up, frozen, n, last) in [(a_up, a_frozen, &p.a, &mut last_a), (b_up, b_frozen, &p.b, &mut last_b)] {
            if up && !frozen {
                let e = epoch(n);
                assert!(e >= *last || e == 0, "an epoch went back from {last} to {e}\n{}", log.join("\n"));
                *last = (*last).max(e);
            }
        }
        std::thread::sleep(Duration::from_millis(500 + rnd(2500)));
    }
    assert_eq!(dual_polling(&p.slave, 3), None, "two nodes polled at the same time\n{}", log.join("\n"));

    // everything is healed and restarted: exactly one is active, within a minute
    for r in [&p.ab, &p.ba, &p.aw, &p.bw] {
        r.heal();
    }
    if p.w.0.is_none() {
        p.w = witness(p.wport, &p.wdir);
    }
    for (up, frozen, n) in [(&mut a_up, &mut a_frozen, &mut p.a), (&mut b_up, &mut b_frozen, &mut p.b)] {
        if *frozen {
            n.signal("CONT");
            *frozen = false;
        }
        if !*up {
            n.start();
            *up = true;
        }
    }
    until("exactly one active node", 60, || {
        let r = (role(&p.a), role(&p.b));
        r == ("active".into(), "standby".into()) || r == ("standby".into(), "active".into())
    });
    let settled = Instant::now();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(dual_polling(&p.slave, 3), None, "after healing\n{}", log.join("\n"));
    let now_active = if role(&p.a) == "active" { 1 } else { 2 };
    assert!(polls_since(&p.slave, now_active, settled) > 10, "the active node polls\n{}", log.join("\n"));
    assert_eq!(polls_since(&p.slave, 3 - now_active, settled), 0, "the standby does not\n{}", log.join("\n"));
    println!("chaos log:\n{}", log.join("\n"));
}

/// The control of the detector: without a witness a cut of the peer link makes both nodes poll (the documented cost of
/// `witness: none`), and `dual_polling` must see it; with the witness (the tests above) it never does.
#[test]
fn the_detector_of_two_pollers_does_see_them_when_a_pair_has_no_witness_and_its_link_is_cut() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let slave = rt.block_on(ModbusSlave::start()).unwrap();
    let modbus = slave.addr().port();
    let (pa, pb) = (free_port(), free_port());
    let (ab, ba) = (Relay::new(pb), Relay::new(pa));
    let none = "{kind: none, i_accept_split_brain: true}";
    let mut a = node("ctl-a", 1, modbus, pa, ab.port, none, "");
    let mut b = node("ctl-b", 2, modbus, pb, ba.port, none, "");
    start(&mut a, &mut b);
    ab.cut();
    ba.cut();
    until("b to take over without a witness", 20, || role(&b) == "active");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!((role(&a), role(&b)), ("active".into(), "active".into()), "the split: both are active");
    assert!(dual_polling(&slave, 3).is_some(), "the detector sees two pollers");
}
