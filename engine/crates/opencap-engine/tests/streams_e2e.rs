//! The output streams of a real `opencap-engine run` (RFC 0006 P1): a project v2 with streams over a simulator
//! device is started, the streams' numbers are read from `/api/v1/streams/_status`, and a reload changes what runs.
//! Messages go through the outbox of the stream's connection to a small MQTT broker of the test.

use serde_json::{json, Value};

mod common;
use common::minibroker::MiniBroker;
use common::Node;

fn project() -> Value {
    json!({"version": 2, "revision": 1, "name": "streams-e2e", "title": "", "channels": [{"name": "Plant", "devices": [{
    "id": "Plant/Pump1", "channel": "Plant", "name": "Pump1", "driver": "simulator", "host": "sim", "port": 0,
    "scan_ms": 100, "min_scan_ms": 100,
    "publish": {"sub_device_id": "PUMP_1"},
    "tags": [{"name": "Level", "address": "SINE(2000, 0, 100)", "dtype": "float32"}]}]}],
    "streams": [
        {"id": "every-second", "select": {"include": ["Plant/**"]}, "trigger": {"kind": "interval", "every_ms": 200},
         "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
         "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/data"}},
        {"id": "needs-script", "select": {"include": ["Plant/**"]}, "trigger": {"kind": "interval", "every_ms": 200},
         "shape": {"kind": "script", "source": "return null;"},
         "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/script"}},
        {"id": "off", "enabled": false, "select": {"include": ["Plant/**"]}, "trigger": {"kind": "interval", "every_ms": 200},
         "shape": {"kind": "template", "content_type": "json", "template": "{}"},
         "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/off"}}
    ]})
}

fn status(n: &Node, token: &str) -> Value {
    n.http("GET", "/api/v1/streams/_status", token, None).1
}

fn stream(st: &Value, id: &str) -> Value {
    st["streams"].as_array().unwrap().iter().find(|s| s["id"] == id).cloned().unwrap_or(Value::Null)
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let t0 = std::time::Instant::now();
    while !ok() {
        assert!(t0.elapsed() < std::time::Duration::from_secs(30), "timed out waiting for {what}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn streams_run_report_their_numbers_and_follow_a_reload() {
    let mut n = Node::prepare("streams", project(), false);
    let node = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&node).unwrap();
    std::fs::write(&node, format!("{text}connections:\n  hist: {{type: mqtt, host: 192.0.2.30}}\n")).unwrap();
    n.start();

    // the streams that can run do, the one that cannot says why, the disabled one is listed as such
    wait_for("the first messages", || {
        stream(&status(&n, "vera"), "every-second")["messages"].as_u64().unwrap_or(0) >= 2
    });
    let st = status(&n, "vera");
    assert_eq!(st["running"], json!(true), "{st}");
    let s = stream(&st, "every-second");
    assert_eq!((s["state"].clone(), s["selected_tags"].clone()), (json!("running"), json!(1)), "{s}");
    let script = stream(&st, "needs-script");
    assert_eq!(script["state"], json!("error"), "{script}");
    assert!(script["reason"].as_str().unwrap().contains("export default"), "{script}");
    assert_eq!(stream(&st, "off")["state"], json!("disabled"));
    // the old MQTT output is listed as a built-in preset, and Sparkplug (off) is not
    let builtin: Vec<&str> = st["builtin"].as_array().unwrap().iter().map(|b| b["id"].as_str().unwrap()).collect();
    assert_eq!(builtin, ["_default"], "{st}");
    assert_eq!(st["builtin"][0]["preset"], json!("subdevice_json"), "{st}");
    // it keeps counting
    let first = s["messages"].as_u64().unwrap();
    wait_for("more messages", || stream(&status(&n, "vera"), "every-second")["messages"].as_u64().unwrap() > first);

    // disable it through the API and reload: it stops, and the other streams are as they were
    let rev = n.http("GET", "/api/v1/project/status", "ada", None).1["revision"].as_str().unwrap().to_string();
    let mut body = project()["streams"][0].clone();
    body["enabled"] = json!(false);
    let put = n
        .try_http(
            "PUT",
            "/api/v1/streams/every-second",
            Some("ada"),
            &[("If-Match", format!("\"{rev}\""))],
            Some(&body),
        )
        .unwrap();
    assert_eq!(put.0, 200, "{}", put.1);
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    wait_for("the stream to stop", || stream(&status(&n, "vera"), "every-second")["state"] == json!("disabled"));
    let st = status(&n, "vera");
    assert_eq!(st["running"], json!(true), "the script stream is still enabled: {st}");

    // the node's switch turns every stream off
    let text = std::fs::read_to_string(&node).unwrap();
    std::fs::write(&node, format!("{text}streams:\n  enabled: false\n")).unwrap();
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    wait_for("the switch", || status(&n, "vera")["running"] == json!(false));
    assert!(status(&n, "vera")["reason"].as_str().unwrap().contains("streams.enabled"));
}

/// The broker is away when the stream starts: its messages wait in the connection's outbox (`streams-<name>`), and
/// reach the broker, with the stream's topic, QoS and retain flag, once it is there. The outbox shows in the outbox
/// API; paused, nothing is sent.
#[test]
fn a_message_waits_in_the_outbox_until_the_broker_is_there() {
    let port = common::free_port();
    let mut p = project();
    p["streams"] = json!([{"id": "to-hist", "select": {"include": ["Plant/**"]},
        "trigger": {"kind": "interval", "every_ms": 200},
        "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
        "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/{{device.name | slug}}/level", "qos": 1, "retain": true},
        "delivery": {"retry": {"initial_ms": 100, "max_ms": 500}}}]);
    let mut n = Node::prepare("streams-outbox", p, false);
    let node = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&node).unwrap();
    std::fs::write(&node, format!("{text}connections:\n  hist: {{type: mqtt, host: 127.0.0.1, port: {port}}}\n"))
        .unwrap();
    n.start();

    // no broker: the messages are queued, and the connection says it is not connected
    wait_for("queued messages", || stream(&status(&n, "vera"), "to-hist")["queued"].as_u64().unwrap_or(0) >= 3);
    let st = status(&n, "vera");
    assert_eq!(st["connections"][0]["agent"], json!("streams-hist"), "{st}");
    assert_eq!(st["connections"][0]["connected"], json!(false));
    let ob = n.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1;
    assert!(ob["messages"].as_u64().unwrap() >= 3, "{ob}");
    assert_eq!(ob["kind"], json!("streams"));

    // the broker comes up: everything queued arrives, in order, with the stream's topic, QoS and retain flag
    let broker = MiniBroker::start(port);
    wait_for("delivery", || broker.published().len() >= 3);
    let got = broker.published();
    assert!(got.iter().all(|m| m.topic == "plant/pump1/level" && m.qos == 1 && m.retain), "{got:?}");
    assert!(got.iter().all(|m| m.client_id.ends_with("-hist")), "{:?}", got[0]);
    assert!(got.iter().all(|m| serde_json::from_slice::<Value>(&m.payload).unwrap()["v"].is_number()));
    // and not the node's own status: this broker is somebody else's
    assert!(got.iter().all(|m| !m.topic.contains("status")), "{got:?}");
    wait_for("the outbox to drain", || {
        n.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1["messages"].as_u64() == Some(0)
    });
    assert_eq!(status(&n, "vera")["connections"][0]["connected"], json!(true));

    // paused, the outbox keeps what the stream makes and sends none of it
    assert_eq!(n.http("POST", "/api/v1/north/streams-hist/outbox/pause", "ada", None).0, 200);
    std::thread::sleep(std::time::Duration::from_millis(600));
    let sent = broker.published().len();
    wait_for("messages to wait", || {
        n.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1["messages"].as_u64().unwrap_or(0) >= 2
    });
    assert_eq!(broker.published().len(), sent, "a paused outbox sends nothing");
    assert_eq!(n.http("POST", "/api/v1/north/streams-hist/outbox/resume", "ada", None).0, 200);
    wait_for("the backlog to go out", || broker.published().len() >= sent + 2);
}

/// Test-publish sends one message of the saved stream through its own connection; pause stops a stream (a reload
/// keeps the pause), resume starts it again. Only an admin may do either.
#[test]
fn test_publish_and_pause_act_on_a_running_stream() {
    let broker = MiniBroker::start(0);
    let mut p = project();
    p["streams"] = json!([{"id": "to-hist", "select": {"include": ["Plant/**"]},
        "trigger": {"kind": "interval", "every_ms": 200},
        "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
        "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/{{device.name | slug}}/level", "qos": 1}}]);
    let mut n = Node::prepare("streams-ctl", p, false);
    let node = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&node).unwrap();
    std::fs::write(
        &node,
        format!("{text}connections:\n  hist: {{type: mqtt, host: 127.0.0.1, port: {}}}\n", broker.port),
    )
    .unwrap();
    n.start();
    wait_for("delivery", || broker.published().len() >= 2);

    // a test message: the stream's topic, one more message at the broker; an operator may not
    let url = "/api/v1/streams/to-hist/test-publish";
    assert_eq!(n.http("POST", url, "olga", None).0, 403);
    assert_eq!(n.http("POST", "/api/v1/streams/nope/test-publish", "ada", None).0, 404);
    let (st, out) = n.http("POST", url, "ada", Some(&json!({"frame": null})));
    assert_eq!(st, 200, "{out}");
    assert_eq!((out["topic"].clone(), out["queued"].clone()), (json!("plant/pump1/level"), json!(true)));
    assert!(n.audit_lines().iter().any(|l| l["action"] == "stream.test_publish" && l["target"] == "to-hist"));

    // pause: nothing more reaches the broker, the stream says so, and a reload keeps it paused
    assert_eq!(n.http("POST", "/api/v1/streams/to-hist/pause", "olga", None).0, 403);
    assert_eq!(n.http("POST", "/api/v1/streams/to-hist/pause", "ada", None).0, 200);
    wait_for("paused", || stream(&status(&n, "vera"), "to-hist")["state"] == json!("paused"));
    std::thread::sleep(std::time::Duration::from_millis(500));
    let sent = broker.published().len();
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert_eq!(broker.published().len(), sent, "a paused stream sends nothing");
    assert!(stream(&status(&n, "vera"), "to-hist")["paused_dropped"].as_u64().unwrap() > 0);
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    wait_for("the reload", || status(&n, "vera")["streams"][0]["frames"].as_u64().is_some());
    assert_eq!(stream(&status(&n, "vera"), "to-hist")["state"], json!("paused"), "a reload keeps the pause");

    // resume
    assert_eq!(n.http("POST", "/api/v1/streams/to-hist/resume", "ada", None).0, 200);
    wait_for("messages again", || broker.published().len() > sent + 1);
    let actions: Vec<String> = n.audit_lines().iter().filter_map(|l| l["action"].as_str().map(String::from)).collect();
    for a in ["stream.pause", "stream.resume", "stream.test_publish"] {
        assert!(actions.iter().any(|x| x == a), "{a} is audited: {actions:?}");
    }
    assert!(n.audit_verify());
}

fn raw_get(n: &Node, path: &str) -> String {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", n.port)).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer t-vera\r\n\r\n").unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    raw
}

/// A stream's numbers are system tags (`_System._Streams.<id>.*`, RFC 0006 §11.1) and `stream_*` series of
/// `/metrics`; a stream with no broker is `connecting`, then `ok` once the broker is there and the outbox drained.
#[test]
fn a_streams_numbers_are_system_tags_and_prometheus_series() {
    let port = common::free_port();
    let mut p = project();
    p["streams"] = json!([{"id": "to-hist", "select": {"include": ["Plant/**"]},
        "trigger": {"kind": "interval", "every_ms": 200},
        "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
        "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/data", "qos": 1},
        "delivery": {"retry": {"initial_ms": 100, "max_ms": 500}}}]);
    let mut n = Node::prepare("streams-systags", p, false);
    let node = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&node).unwrap();
    std::fs::write(&node, format!("{text}connections:\n  hist: {{type: mqtt, host: 127.0.0.1, port: {port}}}\n"))
        .unwrap();
    n.start();

    let tag = |name: &str| -> Option<Value> {
        let (_, tags) = n.http("GET", "/api/v1/system/tags", "vera", None);
        let want = format!("_System._Streams.to-hist.{name}");
        tags["items"]
            .as_array()?
            .iter()
            .find(|i| i["name"] == want || i["path"] == want || i.to_string().contains(&want))
            .cloned()
    };
    wait_for("the stream folder", || tag("_State").is_some());
    wait_for("queued messages", || stream(&status(&n, "vera"), "to-hist")["queued"].as_u64().unwrap_or(0) >= 3);
    wait_for("connecting", || {
        tag("_State").is_some_and(|t| t.to_string().contains("connecting") || t.to_string().contains("backlog"))
    });
    for name in [
        "_Published",
        "_Dropped",
        "_Skipped",
        "_ScriptErrors",
        "_Rejected",
        "_Lag",
        "_OutboxCount",
        "_OutboxBytes",
        "_RatePerS",
        "_LastError",
        "_LastErrorTime",
        "_Frames",
        "_Messages",
        "_Filtered",
        "_RateLimited",
        "_PausedDropped",
    ] {
        assert!(tag(name).is_some(), "{name} is a system tag");
    }
    let metrics = raw_get(&n, "/metrics");
    for series in [
        "stream_published{stream=\"to-hist\"}",
        "stream_dropped{stream=\"to-hist\"}",
        "stream_outbox_messages{stream=\"to-hist\"}",
        "stream_lag_seconds{stream=\"to-hist\"}",
        "stream_rate_per_second{stream=\"to-hist\"}",
        "stream_state{state=\"",
        "stream_count{counter=\"frames\"",
    ] {
        assert!(metrics.contains(series), "{series} in /metrics:\n{metrics}");
    }

    // the broker comes up and the backlog drains: the state is ok
    let broker = MiniBroker::start(port);
    wait_for("delivery", || broker.published().len() >= 3);
    wait_for("ok", || tag("_State").is_some_and(|t| t.to_string().contains("\"ok\"")));
}

fn stream_of(n: &Node, id: &str) -> Value {
    stream(&status(n, "vera"), id)
}

/// `delivery.durable: false`: the stream's messages wait in memory, not in the outbox: with no broker the outbox of
/// the connection stays empty, and once the broker is there the stream's messages reach it.
#[test]
fn a_non_durable_stream_waits_in_memory_not_in_the_outbox() {
    let port = common::free_port();
    let mut p = project();
    p["streams"] = json!([{"id": "volatile", "select": {"include": ["Plant/**"]},
        "trigger": {"kind": "interval", "every_ms": 200},
        "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
        "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/volatile", "qos": 0},
        "delivery": {"durable": false, "max_bytes": 1048576, "retry": {"initial_ms": 100, "max_ms": 500}}}]);
    let mut n = Node::prepare("streams-volatile", p, false);
    let node = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&node).unwrap();
    std::fs::write(&node, format!("{text}connections:\n  hist: {{type: mqtt, host: 127.0.0.1, port: {port}}}\n"))
        .unwrap();
    n.start();

    wait_for("queued messages", || stream_of(&n, "volatile")["queued"].as_u64().unwrap_or(0) >= 3);
    let ob = n.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1;
    assert_eq!(ob["messages"], json!(0), "a non-durable stream does not use the outbox: {ob}");

    let broker = MiniBroker::start(port);
    wait_for("delivery", || broker.published().len() >= 3);
    assert!(broker.published().iter().all(|m| m.topic == "plant/volatile" && m.qos == 0));
    assert_eq!(n.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1["messages"], json!(0));
}

fn events(n: &Node) -> Vec<Value> {
    let (_, body) = n.http("GET", "/api/v1/events?limit=500", "vera", None);
    body["items"].as_array().or(body.as_array()).cloned().unwrap_or_default()
}

/// The routes of one stream: PATCH is a merge patch with the rules of a replacement, `/metrics`, `/outbox` and
/// `/dead` read what the stream and its connection did, and the Event Log says when a stream is faulted (its broker is
/// away) and when it has recovered.
#[test]
fn a_stream_has_a_patch_metrics_outbox_dead_letters_and_events() {
    let port = common::free_port();
    let mut p = project();
    p["streams"] = json!([{"id": "to-hist", "select": {"include": ["Plant/**"]},
        "trigger": {"kind": "interval", "every_ms": 200},
        "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
        "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/data", "qos": 1},
        "delivery": {"retry": {"initial_ms": 100, "max_ms": 500}}}]);
    let mut n = Node::prepare("streams-routes", p, false);
    let node = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&node).unwrap();
    std::fs::write(&node, format!("{text}connections:\n  hist: {{type: mqtt, host: 127.0.0.1, port: {port}}}\n"))
        .unwrap();
    n.start();
    wait_for("queued", || stream_of(&n, "to-hist")["queued"].as_u64().unwrap_or(0) >= 2);

    // metrics, outbox and dead letters (none)
    assert_eq!(n.http("GET", "/api/v1/streams/nope/metrics", "vera", None).0, 404);
    let m = n.http("GET", "/api/v1/streams/to-hist/metrics", "vera", None).1;
    assert!(m["published"].as_u64().unwrap() >= 2 && m["outbox_messages"].as_u64().unwrap() >= 2, "{m}");
    assert!(matches!(m["state"].as_str(), Some("connecting" | "backlog")), "{m}");
    assert_eq!(m["connection"], json!("hist"));
    let o = n.http("GET", "/api/v1/streams/to-hist/outbox?limit=5", "vera", None).1;
    assert_eq!((o["connection"].clone(), o["dead_letters"]["count"].clone()), (json!("hist"), json!(0)), "{o}");
    assert!(o["outbox"]["messages"].as_u64().unwrap() >= 2, "{o}");
    let d = n.http("GET", "/api/v1/streams/to-hist/dead", "vera", None).1;
    assert_eq!((d["count"].clone(), d["items"].clone()), (json!(0), json!([])), "{d}");
    assert_eq!(n.http("GET", "/api/v1/streams/nope/dead", "vera", None).0, 404);

    // clearing dead letters is an admin's, audited
    assert_eq!(n.http("DELETE", "/api/v1/streams/to-hist/dead", "olga", None).0, 403);
    let c = n.http("DELETE", "/api/v1/streams/to-hist/dead", "ada", None);
    assert_eq!((c.0, c.1["deleted"].clone()), (200, json!(0)), "{}", c.1);
    assert!(n.audit_lines().iter().any(|l| l["action"] == "stream.clear_dead" && l["target"] == "to-hist"));

    // PATCH: a merge patch of the stored stream, validated like a replacement
    let rev = n.http("GET", "/api/v1/project/status", "ada", None).1["revision"].as_str().unwrap().to_string();
    let im = [("If-Match", format!("\"{rev}\""))];
    let patch = |body: Value, headers: &[(&str, String)]| {
        n.try_http("PATCH", "/api/v1/streams/to-hist", Some("ada"), headers, Some(&body)).unwrap()
    };
    assert_eq!(patch(json!({"sink": {"topic": "plant/patched"}}), &[]).0, 428, "If-Match is required");
    let bad = patch(json!({"trigger": {"kind": "interval", "every_ms": 1}}), &im);
    assert_eq!(bad.0, 422, "{}", bad.1);
    assert_eq!(patch(json!({"id": "other"}), &im).0, 422);
    let done = patch(json!({"sink": {"topic": "plant/patched"}, "delivery": {"dead_max": 7}}), &im);
    assert_eq!(done.0, 200, "{}", done.1);
    let got = n.http("GET", "/api/v1/streams/to-hist", "vera", None).1;
    assert_eq!(got["sink"]["topic"], json!("plant/patched"));
    assert_eq!(got["sink"]["connection"], json!("hist"), "what the patch did not name is kept: {got}");
    assert_eq!(got["delivery"]["dead_max"], json!(7));
    assert_eq!(got["select"]["include"], json!(["Plant/**"]));
    assert_eq!(patch(json!({"name": "x"}), &im).0, 412, "the revision moved");
    assert_eq!(
        n.try_http("PATCH", "/api/v1/streams/nope", Some("ada"), &[("If-Match", "\"x\"".into())], Some(&json!({})))
            .unwrap()
            .0,
        412
    );
    assert!(n.audit_lines().iter().any(|l| l["action"] == "stream.update" && l["target"] == "to-hist"));

    // events: faulted while the broker is away, recovered once it is there and the outbox is drained
    wait_for("the faulted event", || events(&n).iter().any(|e| e["event"] == "stream.faulted"));
    let broker = MiniBroker::start(port);
    wait_for("delivery", || broker.published().len() >= 2);
    wait_for("the recovered event", || events(&n).iter().any(|e| e["event"] == "stream.recovered"));
}

/// A web server of the test: answers each request with the next status of `statuses` (the last one repeats) and keeps
/// what it was asked: `METHOD path`, the headers in lower case, and the body.
struct Web {
    port: u16,
    seen: std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
}

impl Web {
    fn start(statuses: Vec<u16>) -> Web {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for (n, c) in l.incoming().enumerate() {
                let Ok(mut c) = c else { break };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut want = None;
                loop {
                    let k = c.read(&mut chunk).unwrap_or(0);
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..k]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        want = Some(i + 4 + len);
                    }
                    if want.is_some_and(|w| buf.len() >= w) {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&buf).into_owned();
                let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
                let req = head.lines().next().unwrap_or("").split(' ').take(2).collect::<Vec<_>>().join(" ");
                log.lock().unwrap().push((req, head.to_lowercase(), body.to_string()));
                let status = statuses[n.min(statuses.len() - 1)];
                let _ = c.write_all(
                    format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
                );
            }
        });
        Web { port, seen }
    }

    fn seen(&self) -> Vec<(String, String, String)> {
        self.seen.lock().unwrap().clone()
    }
}

/// Streams to a web service and to a file (RFC 0006 P2). The service answers 503 twice: the stream's first message
/// waits at the head of its connection's outbox, then goes, with the stream's method, path, header and an
/// idempotency key. A file stream writes a header and one line per message under the connection's directory, and a
/// test message goes through the stream's own sink.
#[test]
fn http_and_file_streams_deliver_through_their_connections() {
    let web = Web::start(vec![503, 503, 200]);
    let mut p = project();
    p["streams"] = json!([
        {"id": "to-erp", "select": {"include": ["Plant/**"]}, "trigger": {"kind": "interval", "every_ms": 200},
         "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
         "sink": {"type": "http", "connection": "erp", "path": "v1/{{device.name | slug}}/level?src=opencap",
                  "method": "PUT", "headers": {"X-Site": "plant"}},
         "delivery": {"retry": {"initial_ms": 100, "max_ms": 300}}},
        {"id": "jq-to-erp", "select": {"include": ["Plant/**"]}, "trigger": {"kind": "interval", "every_ms": 200},
         "shape": {"kind": "jq", "program": "{tag: .samples[0].tag, v: .samples[0].value, n: (.samples | length)}"},
         "sink": {"type": "http", "connection": "erp", "path": "jq/in"}},
        {"id": "to-csv", "select": {"include": ["Plant/**"]}, "trigger": {"kind": "interval", "every_ms": 200},
         "shape": {"kind": "template", "content_type": "csv", "template": "{{at | iso}},{{value}}"},
         "sink": {"type": "file", "connection": "exports", "path": "{{device.name | slug}}/level.csv",
                  "header": "ts,value"}}
    ]);
    let mut n = Node::prepare("streams-web", p, false);
    let exports = n.dir.join("exports");
    let node = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&node).unwrap();
    std::fs::write(
        &node,
        format!(
            "{text}connections:\n  erp: {{type: http, base_url: \"http://127.0.0.1:{}/api/\", timeout_ms: 2000}}\n  exports: {{type: file, directory: '{}'}}\n",
            web.port,
            exports.display()
        ),
    )
    .unwrap();
    n.start();

    wait_for("web requests", || web.seen().len() >= 4);
    let seen = web.seen();
    let (req, head, body) = &seen[0];
    assert_eq!(req, "PUT /api/v1/pump1/level?src=opencap", "{seen:?}");
    assert!(head.contains("x-site: plant") && head.contains("content-type: application/json"), "{head}");
    assert!(head.contains("idempotency-key: to-erp:"), "{head}");
    assert!(serde_json::from_str::<Value>(body).unwrap()["v"].is_number(), "{body}");
    // the 503s kept the first message at the head: it was sent three times, with the same key
    let key = |h: &str| h.lines().find(|l| l.starts_with("idempotency-key:")).unwrap().to_string();
    assert!(key(&seen[0].1) == key(&seen[1].1) && key(&seen[1].1) == key(&seen[2].1), "{seen:?}");
    assert_ne!(key(&seen[2].1), key(&seen[3].1), "the next message has its own key");

    // a stream shaped by a jq program sends what the program made
    wait_for("the jq stream's request", || web.seen().iter().any(|(r, _, _)| r == "POST /api/jq/in"));
    let jq = web.seen().into_iter().find(|(r, _, _)| r == "POST /api/jq/in").unwrap();
    assert_eq!(serde_json::from_str::<Value>(&jq.2).unwrap()["tag"], json!("Level"), "{jq:?}");
    assert!(jq.1.contains("content-type: application/json"), "{}", jq.1);

    // the file stream wrote its header once and a line per message
    let csv = exports.join("pump1/level.csv");
    wait_for("the csv file", || std::fs::read_to_string(&csv).is_ok_and(|t| t.lines().count() >= 3));
    let text = std::fs::read_to_string(&csv).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("ts,value"));
    assert_eq!(text.matches("ts,value").count(), 1, "{text}");
    assert!(lines.all(|l| l.split(',').count() == 2 && l.contains('T')), "{text}");

    // the connections are listed with their types, and the numbers are the streams'
    wait_for("both connections", || {
        let st = status(&n, "vera");
        st["connections"].as_array().is_some_and(|c| c.len() == 2 && c.iter().all(|c| c["connected"] == json!(true)))
    });
    let st = status(&n, "vera");
    let types: Vec<(String, String)> = st["connections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap().to_string(), c["type"].as_str().unwrap().to_string()))
        .collect();
    assert!(
        types.contains(&("erp".into(), "http".into())) && types.contains(&("exports".into(), "file".into())),
        "{types:?}"
    );
    wait_for("three queued messages", || stream(&status(&n, "vera"), "to-erp")["queued"].as_u64().unwrap_or(0) >= 3);
    assert_eq!(stream(&st, "to-csv")["state"], json!("running"));

    // a test message goes through the stream's own sink (here: one more request with the stream's header)
    let before = web.seen().len();
    let (code, out) = n.http("POST", "/api/v1/streams/to-erp/test-publish", "ada", Some(&json!({"frame": null})));
    assert_eq!(code, 200, "{out}");
    wait_for("the test request", || web.seen().len() > before);
    // each connection has its outbox, like an MQTT one
    let ob = n.http("GET", "/api/v1/north/streams-erp/outbox", "vera", None).1;
    assert_eq!(ob["kind"], json!("streams"), "{ob}");
}
