//! The search for devices over the API (D-755), end to end: a real `opentag-engine run` asks simulated devices on this computer. What
//! the person sees, what the audit log and the log of the engine say, and, seen from the devices, what was sent and that nothing is
//! sent any more after the end.

use opentag_core::time::Span;
use opentag_testkit::{EnipOptions, EnipSim, UdpBehaviour};
use serde_json::{json, Value};

mod common;
use common::{until, Node};

const SEARCH: &str = "/api/v1/channels/Line%201/discover";

/// A node that runs, with the channels `Line 1` and `Line 2`.
fn node(name: &str) -> Node {
    let mut node =
        Node::prepare_channels(name, json!([{"name": "Line 1", "devices": []}, {"name": "Line 2", "devices": []}]));
    node.start();
    node
}

/// Ada starts a search that waits 500 ms for answers.
fn start(node: &Node, path: &str, range: &str) -> (u16, Value) {
    node.http("POST", path, "ada", Some(&json!({"driver": "ab_logix", "range": range, "timeout_ms": 500})))
}

/// The search of `Line 1`, when it has ended.
fn ended(node: &Node) -> Value {
    let mut last = Value::Null;
    until("the search to end", 60, || {
        last = node.http("GET", SEARCH, "ada", None).1;
        last["state"] != "running"
    });
    last
}

/// The entries of the audit log about searches.
fn recorded(node: &Node) -> Vec<Value> {
    let is_of_a_search = |entry: &Value| entry["action"].as_str().unwrap().starts_with("discovery.");
    node.audit_lines().into_iter().filter(is_of_a_search).collect()
}

#[cfg(not(target_os = "macos"))] // where 127.0.0.1 is the only loopback address
mod range {
    use std::net::Ipv4Addr;

    use opentag_core::time::Timestamp;

    use super::*;

    /// All that a search may send: List Identity, without a session and without data. In its sender context are 500 ms and `OpnTag`.
    const QUESTION: &[u8; 24] = b"\x63\0\0\0\0\0\0\0\0\0\0\0\xF4\x01OpnTag\0\0\0\0";

    fn at(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(127, 0, 0, last)
    }

    /// Eight devices beside each other that never answer, and the range they are in. A search asks them all twice in 5.8 s.
    async fn silent_line() -> ([EnipSim; 8], String) {
        let line = std::array::from_fn(|n| (at(n as u8 + 1), EnipOptions::compact_logix()));
        let line = EnipSim::start_together(line).await.unwrap();
        line.iter().for_each(|device| device.set_udp_behaviour(UdpBehaviour::Silent));
        let range = format!("127.0.0.1-8:{}", line[0].port());
        (line, range)
    }

    /// How many questions came to all of them.
    fn questions(devices: &[EnipSim]) -> usize {
        devices.iter().map(|device| device.datagrams().len()).sum()
    }

    /// What the lines of this event say, without what every line has.
    fn logged<const N: usize>(node: &Node, event: &str, fields: [&str; N]) -> Vec<[Value; N]> {
        node.logged(event).iter().map(|line| fields.map(|field| line[field].clone())).collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn what_a_search_finds_is_added_by_a_person_and_read_then() {
        let devices = [
            (at(1), EnipOptions::compact_logix()),
            (at(3), EnipOptions::control_logix_module()),
            (at(4), EnipOptions::default()),
        ];
        let [plc, module, drive] = EnipSim::start_together(devices).await.unwrap();
        module.set_udp_behaviour(UdpBehaviour::SilentOnce);
        drive.set_assembly(100, &[0x83, 0]);
        let node = node("discover");
        let revision = node.revision();

        // nobody listens at .2, .5 and .6
        let range = format!("127.0.0.0/29:{}", plc.port());
        let (code, begun) = start(&node, SEARCH, &range);
        assert_eq!((code, &begun["state"], &begun["devices"]), (202, &json!("running"), &json!([])), "{begun}");
        let (code, refused) = start(&node, "/api/v1/channels/Line%202/discover", &range);
        assert_eq!((code, &refused["detail"]), (409, &json!("a search is running for channel \"Line 1\"")));

        let end = ended(&node);
        assert_eq!((&end["state"], &end["addresses"], &end["asked"]), (&json!("done"), &json!(6), &json!(6)), "{end}");
        let mut found = end["devices"].as_array().unwrap().clone();
        found.sort_by_key(|device| device["host"].to_string());
        let named = |device: &Value| ["host", "driver", "name", "present"].map(|key| device[key].clone());
        assert_eq!(
            found.iter().map(named).collect::<Vec<_>>(),
            [
                [json!("127.0.0.1"), json!("ab_logix"), json!("1769-L33ER_1"), json!(null)],
                [json!("127.0.0.3"), json!("ab_logix"), json!("1756-EN2T_3"), json!(null)],
                [json!("127.0.0.4"), json!("enip"), json!("PowerFlex_4"), json!(null)],
            ]
        );

        // at the devices: nothing but the question, and no connection
        for (device, times) in [(&plc, 1), (&module, 2), (&drive, 1)] {
            let datagrams = device.datagrams();
            assert!(datagrams.iter().all(|d| d.bytes == QUESTION), "{}: {datagrams:02x?}", device.addr());
            assert_eq!((datagrams.len(), device.counters().connections), (times, 0), "{}", device.addr());
        }

        // who started it is in the audit log, from before the first question on; the start that was refused is not
        let entries = recorded(&node);
        let [entry] = &entries[..] else { panic!("{entries:?}") };
        let of_it = ["who", "action", "target", "detail"].map(|key| entry[key].clone());
        let detail = json!({"driver": "ab_logix", "range": range, "addresses": 6, "timeout_ms": 500});
        assert_eq!(of_it, [json!("ada"), json!("discovery.start"), json!("Line 1"), detail]);
        let written: Timestamp = Timestamp::parse(entry["ts"].as_str().unwrap()).unwrap();
        let asked = Timestamp::now() - Span::try_from(plc.datagrams()[0].at.elapsed()).unwrap();
        assert!(written < asked, "written {written:?}, asked {asked:?}");
        assert!(node.audit_verify());

        let started = logged(&node, "discovery.started", ["level", "who", "channel", "driver", "range", "addresses"]);
        let line = [json!("info"), json!("ada"), json!("Line 1"), json!("ab_logix"), json!(range), json!(6)];
        assert_eq!(started, [line]);
        let completed = logged(&node, "discovery.completed", ["level", "channel", "asked", "found"]);
        assert_eq!(completed, [[json!("info"), json!("Line 1"), json!(6), json!(3)]]);
        assert!(node.logged("discovery.completed")[0]["elapsed_ms"].as_u64().unwrap() >= 1500);
        assert!(node.logged("discovery.limit_reached").is_empty());

        // the project has none of them by itself; one is added, as any new device
        assert_eq!(node.revision(), revision);
        let mut device = named(&found[2]);
        let new = json!({"name": device[2].take(), "driver": device[1].take(), "host": device[0].take(), "port": drive.port(),
                         "params": found[2]["params"], "scan_ms": 200, "min_scan_ms": 100,
                         "tags": [{"name": "Status", "address": "asm:100", "dtype": "uint16"}]});
        let (code, added) = node.change("POST", "/api/v1/channels/Line%201/devices", Some(&new));
        assert_eq!(code, 201, "{added}");
        assert_eq!(node.http("POST", "/api/v1/reload", "ada", None).0, 200);
        until("the first value of the new device", 30, || node.value("Line 1/PowerFlex_4", "Status") == json!(0x83));
        // the list of the last search knows it now
        let known = ended(&node)["devices"].as_array().unwrap().iter().filter(|d| !d["present"].is_null()).count();
        assert_eq!(known, 1);
        assert_eq!((plc.counters().connections, module.counters().connections), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn after_a_delete_no_device_is_asked_any_more() {
        let (line, range) = silent_line().await;
        let node = node("discover-delete");
        assert_eq!(start(&node, SEARCH, &range).0, 202);
        until("the second question", 30, || questions(&line) >= 2);
        let (code, end) = node.http("DELETE", SEARCH, "ada", None);
        assert_eq!((code, &end["state"], &end["warning"]), (200, &json!("cancelled"), &json!(null)), "{end}");
        let asked = end["asked"].as_u64().unwrap();

        // a whole search of another device takes longer than the next question would
        let other = EnipSim::start(EnipOptions::compact_logix()).await.unwrap();
        other.set_udp_behaviour(UdpBehaviour::Silent);
        assert_eq!(start(&node, SEARCH, &format!("127.0.0.1:{}", other.port())).0, 202);
        assert_eq!(ended(&node)["state"], "done");
        assert!((2..8).contains(&asked), "{end}");
        assert_eq!(questions(&line) as u64, asked);

        let cancelled = logged(&node, "discovery.cancelled", ["level", "channel", "asked", "found", "by"]);
        assert_eq!(cancelled, [[json!("info"), json!("Line 1"), json!(asked), json!(0), json!("ada")]]);
        let actions: Vec<Value> = recorded(&node).iter().map(|entry| entry["action"].clone()).collect();
        assert_eq!(actions, ["discovery.start", "discovery.cancel", "discovery.start"]);
    }

    /// All 256 addresses are of this computer, and the search ends at the first ones.
    #[test]
    fn a_range_with_more_addresses_than_a_search_asks_has_a_line_in_the_log() {
        let node = node("discover-limit");
        let range = format!("127.0.0.0/8:{}", common::free_port());
        let (code, begun) = start(&node, SEARCH, &range);
        assert_eq!((code, &begun["addresses"], &begun["limit_reached"]), (202, &json!(256), &json!(true)), "{begun}");
        assert_eq!(node.http("DELETE", SEARCH, "ada", None).1["state"], "cancelled");
        let line = [json!("info"), json!("Line 1"), json!(range), json!(256)];
        assert_eq!(logged(&node, "discovery.limit_reached", ["level", "channel", "range", "limit"]), [line]);
    }

    /// The API waits up to 5 s for the requests that it still has. Nothing may go out to the devices in that time.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stop_ends_the_search_before_it_waits_for_the_requests_of_the_api() {
        use std::io::Write;

        let (line, range) = silent_line().await;
        let mut node = node("discover-stop");
        // this request never gets the rest of its body
        let session = node.session("ada").unwrap();
        let mut request = std::net::TcpStream::connect(("127.0.0.1", node.port)).unwrap();
        let head =
            "POST /api/v1/channels HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 99";
        write!(request, "{head}\r\nX-OpenTag-Session: {session}\r\n\r\n{{").unwrap();

        assert_eq!(start(&node, SEARCH, &range).0, 202);
        until("the second question", 30, || questions(&line) >= 2);
        node.terminate();

        let cancelled = logged(&node, "discovery.cancelled", ["channel", "by"]);
        assert_eq!(cancelled, [[json!("Line 1"), json!("engine_stopping")]]);
        assert_eq!(node.logged("discovery.cancelled")[0]["asked"], json!(questions(&line)));
        let at = |event| Timestamp::parse(node.logged(event)[0]["timestamp"].as_str().unwrap()).unwrap();
        let (stopping, ended, stopped) = (at("poller_stopping"), at("discovery.cancelled"), at("poller_stopped"));
        assert!(stopping <= ended && ended <= stopped);
        assert!((stopped - stopping).as_millis() > 4000, "the request has held up the stop");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_search_goes_on_when_whoever_started_it_has_gone() {
    let device = EnipSim::start(EnipOptions::compact_logix()).await.unwrap();
    device.set_udp_behaviour(UdpBehaviour::SilentOnce);
    let node = node("discover-gone");
    assert_eq!(start(&node, SEARCH, &format!("127.0.0.1:{}", device.port())).0, 202);
    assert_eq!(node.http("POST", "/api/v1/logout", "ada", None).0, 200);
    node.forget_session("ada");
    // nobody asks how far it is
    until("the end in the log", 30, || !node.logged("discovery.completed").is_empty());
    assert_eq!(device.datagrams().len(), 2);
    let end = node.http("GET", SEARCH, "ada", None).1;
    assert_eq!((&end["state"], &end["devices"][0]["name"]), (&json!("done"), &json!("1769-L33ER_1")), "{end}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_standby_of_a_pair_asks_nobody() {
    use common::pair::{self, Member};

    let device = EnipSim::start(EnipOptions::compact_logix()).await.unwrap();
    let range = format!("127.0.0.1:{}", device.port());
    let project = json!({"version": 2, "revision": 1, "name": "x", "channels": [{"name": "Line 1", "devices": []}]});
    let (pa, pb) = (common::free_port(), common::free_port());
    let member =
        |primary, listen, peer| Member { project: project.clone(), primary, listen, peer, ..Default::default() };
    let mut a = member(true, pa, pb).prepare("discover-a");
    let mut b = member(false, pb, pa).prepare("discover-b");
    pair::start(&mut a, &mut b);

    let (code, refused) = start(&b, SEARCH, &range);
    let why = "this node is not the active one of its pair: look for devices on the active node";
    assert_eq!((code, &refused["detail"]), (409, &json!(why)));
    assert_eq!(b.http("GET", SEARCH, "ada", None).1["state"], "idle");
    assert!(recorded(&b).is_empty() && b.logged("discovery.started").is_empty());

    assert_eq!(start(&a, SEARCH, &range).0, 202);
    assert_eq!(ended(&a)["devices"].as_array().unwrap().len(), 1);
    assert_eq!(device.datagrams().len(), 1, "the one question of the active node");
}
