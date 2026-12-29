//! The output streams of a real `opentag-engine run` (RFC 0006 P1): a project v2 with streams over a simulator
//! device is started, the streams' numbers are read from `/api/v1/streams/_status`, and a reload changes what runs.
//! Messages go through the outbox of the stream's connection to a small MQTT broker of the test.

use serde_json::{json, Value};

mod common;
use common::minibroker::MiniBroker;
use common::{until, Node};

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

/// The connection `hist` to a broker of the test on this port.
fn hist(n: &Node, port: u16) {
    n.add_yaml(&format!("connections:\n  hist: {{type: mqtt, host: 127.0.0.1, port: {port}}}\n"));
}

fn status(n: &Node, token: &str) -> Value {
    n.http("GET", "/api/v1/streams/_status", token, None).1
}

fn stream(st: &Value, id: &str) -> Value {
    st["streams"].as_array().unwrap().iter().find(|s| s["id"] == id).cloned().unwrap_or(Value::Null)
}

#[test]
fn streams_run_report_their_numbers_and_follow_a_reload() {
    let mut n = Node::prepare("streams", project(), false);
    n.add_yaml("connections:\n  hist: {type: mqtt, host: 192.0.2.30}\n");
    n.start();

    // the streams that can run do, the one that cannot says why, the disabled one is listed as such
    until("the first messages", 30, || {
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
    until("more messages", 30, || stream(&status(&n, "vera"), "every-second")["messages"].as_u64().unwrap() > first);

    // disable it through the API and reload: it stops, and the other streams are as they were
    let mut body = project()["streams"][0].clone();
    body["enabled"] = json!(false);
    let pending = || n.http("GET", "/api/v1/project/pending", "ada", None).1["pending_reload"].clone();
    assert_eq!(pending(), json!(false));
    let put = n.change("PUT", "/api/v1/streams/every-second", Some(&body));
    assert_eq!(put.0, 200, "{}", put.1);
    // a saved stream alone is a change the node has not applied (D-685)
    assert_eq!(pending(), json!(true));
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    assert_eq!(pending(), json!(false));
    until("the stream to stop", 30, || stream(&status(&n, "vera"), "every-second")["state"] == json!("disabled"));
    let st = status(&n, "vera");
    assert_eq!(st["running"], json!(true), "the script stream is still enabled: {st}");

    // the node's switch turns every stream off
    n.add_yaml("streams:\n  enabled: false\n");
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the switch", 30, || status(&n, "vera")["running"] == json!(false));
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
    hist(&n, port);
    n.start();

    // no broker: the messages are queued, and the connection says it is not connected
    until("queued messages", 30, || stream(&status(&n, "vera"), "to-hist")["queued"].as_u64().unwrap_or(0) >= 3);
    let st = status(&n, "vera");
    assert_eq!(st["connections"][0]["agent"], json!("streams-hist"), "{st}");
    assert_eq!(st["connections"][0]["connected"], json!(false));
    let ob = n.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1;
    assert!(ob["messages"].as_u64().unwrap() >= 3, "{ob}");
    assert_eq!(ob["kind"], json!("streams"));

    // the broker comes up: everything queued arrives, in order, with the stream's topic, QoS and retain flag
    let broker = MiniBroker::start(port);
    until("delivery", 30, || broker.published().len() >= 3);
    let got = broker.published();
    assert!(got.iter().all(|m| m.topic == "plant/pump1/level" && m.qos == 1 && m.retain), "{got:?}");
    assert!(got.iter().all(|m| m.client_id.ends_with("-hist")), "{:?}", got[0]);
    assert!(got.iter().all(|m| serde_json::from_slice::<Value>(&m.payload).unwrap()["v"].is_number()));
    // and not the node's own status: this broker is somebody else's
    assert!(got.iter().all(|m| !m.topic.contains("status")), "{got:?}");
    until("the outbox to drain", 30, || {
        n.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1["messages"].as_u64() == Some(0)
    });
    assert_eq!(status(&n, "vera")["connections"][0]["connected"], json!(true));

    // paused, the outbox keeps what the stream makes and sends none of it
    assert_eq!(n.http("POST", "/api/v1/north/streams-hist/outbox/pause", "ada", None).0, 200);
    std::thread::sleep(std::time::Duration::from_millis(600));
    let sent = broker.published().len();
    until("messages to wait", 30, || {
        n.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1["messages"].as_u64().unwrap_or(0) >= 2
    });
    assert_eq!(broker.published().len(), sent, "a paused outbox sends nothing");
    assert_eq!(n.http("POST", "/api/v1/north/streams-hist/outbox/resume", "ada", None).0, 200);
    until("the backlog to go out", 30, || broker.published().len() >= sent + 2);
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
    hist(&n, broker.port);
    n.start();
    until("delivery", 30, || broker.published().len() >= 2);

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
    until("paused", 30, || stream(&status(&n, "vera"), "to-hist")["state"] == json!("paused"));
    std::thread::sleep(std::time::Duration::from_millis(500));
    let sent = broker.published().len();
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert_eq!(broker.published().len(), sent, "a paused stream sends nothing");
    assert!(stream(&status(&n, "vera"), "to-hist")["paused_dropped"].as_u64().unwrap() > 0);
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the reload", 30, || status(&n, "vera")["streams"][0]["frames"].as_u64().is_some());
    assert_eq!(stream(&status(&n, "vera"), "to-hist")["state"], json!("paused"), "a reload keeps the pause");

    // resume
    assert_eq!(n.http("POST", "/api/v1/streams/to-hist/resume", "ada", None).0, 200);
    until("messages again", 30, || broker.published().len() > sent + 1);
    let actions: Vec<String> = n.audit_lines().iter().filter_map(|l| l["action"].as_str().map(String::from)).collect();
    for a in ["stream.pause", "stream.resume", "stream.test_publish"] {
        assert!(actions.iter().any(|x| x == a), "{a} is audited: {actions:?}");
    }
    assert!(n.audit_verify());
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
    hist(&n, port);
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
    until("the stream folder", 30, || tag("_State").is_some());
    until("queued messages", 30, || stream(&status(&n, "vera"), "to-hist")["queued"].as_u64().unwrap_or(0) >= 3);
    until("connecting", 30, || {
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
    let metrics = n.metrics();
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
    until("delivery", 30, || broker.published().len() >= 3);
    until("ok", 30, || tag("_State").is_some_and(|t| t.to_string().contains("\"ok\"")));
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
    hist(&n, port);
    n.start();

    until("queued messages", 30, || stream_of(&n, "volatile")["queued"].as_u64().unwrap_or(0) >= 3);
    let ob = n.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1;
    assert_eq!(ob["messages"], json!(0), "a non-durable stream does not use the outbox: {ob}");

    let broker = MiniBroker::start(port);
    until("delivery", 30, || broker.published().len() >= 3);
    assert!(broker.published().iter().all(|m| m.topic == "plant/volatile" && m.qos == 0));
    assert_eq!(n.http("GET", "/api/v1/north/streams-hist/outbox", "vera", None).1["messages"], json!(0));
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
    hist(&n, port);
    n.start();
    until("queued", 30, || stream_of(&n, "to-hist")["queued"].as_u64().unwrap_or(0) >= 2);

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
    let im = [("If-Match", format!("\"{}\"", n.revision()))];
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
    until("the faulted event", 30, || n.events().iter().any(|e| e["event"] == "stream.faulted"));
    let broker = MiniBroker::start(port);
    until("delivery", 30, || broker.published().len() >= 2);
    until("the recovered event", 30, || n.events().iter().any(|e| e["event"] == "stream.recovered"));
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
         "sink": {"type": "http", "connection": "erp", "path": "v1/{{device.name | slug}}/level?src=opentag",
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
    n.add_yaml(&format!(
        "connections:\n  erp: {{type: http, base_url: \"http://127.0.0.1:{}/api/\", timeout_ms: 2000}}\n  exports: {{type: file, directory: '{}'}}\n",
        web.port,
            exports.display()
    ));
    n.start();

    until("web requests", 30, || web.seen().len() >= 4);
    let seen = web.seen();
    let (req, head, body) = &seen[0];
    assert_eq!(req, "PUT /api/v1/pump1/level?src=opentag", "{seen:?}");
    assert!(head.contains("x-site: plant") && head.contains("content-type: application/json"), "{head}");
    assert!(head.contains("idempotency-key: to-erp:"), "{head}");
    assert!(serde_json::from_str::<Value>(body).unwrap()["v"].is_number(), "{body}");
    // the 503s kept the first message at the head: it was sent three times, with the same key
    let key = |h: &str| h.lines().find(|l| l.starts_with("idempotency-key:")).unwrap().to_string();
    assert!(key(&seen[0].1) == key(&seen[1].1) && key(&seen[1].1) == key(&seen[2].1), "{seen:?}");
    assert_ne!(key(&seen[2].1), key(&seen[3].1), "the next message has its own key");

    // a stream shaped by a jq program sends what the program made
    until("the jq stream's request", 30, || web.seen().iter().any(|(r, _, _)| r == "POST /api/jq/in"));
    let jq = web.seen().into_iter().find(|(r, _, _)| r == "POST /api/jq/in").unwrap();
    assert_eq!(serde_json::from_str::<Value>(&jq.2).unwrap()["tag"], json!("Level"), "{jq:?}");
    assert!(jq.1.contains("content-type: application/json"), "{}", jq.1);

    // the file stream wrote its header once and a line per message
    let csv = exports.join("pump1/level.csv");
    until("the csv file", 30, || std::fs::read_to_string(&csv).is_ok_and(|t| t.lines().count() >= 3));
    let text = std::fs::read_to_string(&csv).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("ts,value"));
    assert_eq!(text.matches("ts,value").count(), 1, "{text}");
    assert!(lines.all(|l| l.split(',').count() == 2 && l.contains('T')), "{text}");

    // the connections are listed with their types, and the numbers are the streams'
    until("both connections", 30, || {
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
    until("three queued messages", 30, || stream(&status(&n, "vera"), "to-erp")["queued"].as_u64().unwrap_or(0) >= 3);
    assert_eq!(stream(&st, "to-csv")["state"], json!("running"));

    // a test message goes through the stream's own sink (here: one more request with the stream's header)
    let before = web.seen().len();
    let (code, out) = n.http("POST", "/api/v1/streams/to-erp/test-publish", "ada", Some(&json!({"frame": null})));
    assert_eq!(code, 200, "{out}");
    until("the test request", 30, || web.seen().len() > before);
    // each connection has its outbox, like an MQTT one
    let ob = n.http("GET", "/api/v1/north/streams-erp/outbox", "vera", None).1;
    assert_eq!(ob["kind"], json!("streams"), "{ob}");
}

/// `select.system` and patterns that name system tags (D-788): streams, the preview and a log group get their values, on an
/// interval and as they change.
#[test]
fn system_tags_reach_streams_the_preview_and_log_groups() {
    let mut p = project();
    let jq = |id: &str, select: Value, trigger: Value| {
        json!({"id": id, "select": select, "trigger": trigger,
               "shape": {"kind": "jq", "program": "{seen: [.samples[] | {key: (.channel + \"/\" + .device + \"/\" + .tag), value: [.value, .quality]}] | from_entries}"},
               "sink": {"type": "file", "connection": "exports", "path": format!("{id}.jsonl")}})
    };
    let every = json!({"kind": "interval", "every_ms": 200});
    let node_tags = json!({"include": ["_System/_Streams/device._*", "_System/_North/streams-exports.*"]});
    let device = jq(
        "device",
        json!({"include": ["Plant/**"], "exclude": ["**/_System._LastGood"], "system": true}),
        every.clone(),
    );
    p["streams"] = json!([
        device,
        jq("changes", json!({"include": ["Plant/*/_Statistics._RequestsOk"]}), json!({"kind": "on_change"})),
        jq("node", node_tags, every.clone()),
        jq("plain", json!({"include": ["Plant/**"]}), every),
    ]);
    p["log_groups"] = json!([
        {"id": "log", "select": {"include": ["Plant/Pump1/Level"], "system": true}, "destination": "files", "table": "log",
         "trigger": {"kind": "interval", "every_ms": 250}}]);
    let mut n = Node::prepare("streams-system", p, false);
    let (exports, files) = (n.dir.join("exports"), n.dir.join("csv"));
    n.add_yaml(&format!(
        "connections:\n  exports: {{type: file, directory: '{}'}}\nlogger:\n  destinations:\n    files: {{type: csv, directory: '{}'}}\n",
        exports.display(),
        files.display()
    ));
    n.start();

    // the values of the tags `stream` sent last; a line that is being written is left for the next look
    let last = |stream: &str| -> Value {
        let text = std::fs::read_to_string(exports.join(format!("{stream}.jsonl"))).unwrap_or_default();
        let whole = text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).next_back();
        whole.map_or(Value::Null, |v| v["seen"].clone())
    };
    let good = |v: Value| json!([v, "good"]);
    until("the state of the device", 30, || last("device")["Plant/Pump1/_System._State"] == good(json!("ok")));
    let seen = last("device");
    assert_eq!(seen["Plant/Pump1/_System._Error"], good(json!(false)), "{seen}");
    assert_eq!(seen["Plant/Pump1/_System._Driver"], good(json!("simulator")), "{seen}");
    assert!(seen["Plant/Pump1/Level"][0].is_number() && seen.get("Plant/Pump1/_System._LastGood").is_none(), "{seen}");
    let all_read = seen.as_object().unwrap().values().all(|v| v[1] == "good");
    assert!(all_read, "every tag that is listed is in the store: {seen}");

    let requests = || last("changes")["Plant/Pump1/_Statistics._RequestsOk"][0].as_u64();
    until("a count that changes", 30, || requests().is_some());
    let first = requests();
    until("its next value", 30, || requests() > first);

    until("the numbers of a stream", 30, || {
        last("node")["_System/_Streams/device._Published"][0].as_u64().is_some_and(|n| n > 0)
    });
    let seen = last("node");
    assert_eq!(seen["_System/_North/streams-exports._OutboxAvailable"], good(json!(true)), "{seen}");
    assert_eq!(last("plain").as_object().unwrap().keys().collect::<Vec<_>>(), ["Plant/Pump1/Level"]);

    // the dry run finds the same tags, with the values of now
    let body = json!({"stream": device});
    let (code, out) = n.http("POST", "/api/v1/streams/_preview", "ada", Some(&body));
    assert_eq!((code, &out["ok"], &out["frame_source"]), (200, &json!(true), &json!("live")), "{out}");
    let sent: Value = serde_json::from_str(out["messages"][0]["payload"].as_str().unwrap()).unwrap();
    assert_eq!(sent["seen"]["Plant/Pump1/_System._State"], good(json!("ok")), "{out}");
    let listed = stream(&status(&n, "vera"), "device")["selected_tags"].clone();
    assert_eq!(out["select"]["matched"], listed, "{out}");

    let logged = || -> String {
        let mut text = String::new();
        let mut folders = vec![files.clone()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                match entry.path() {
                    path if path.is_dir() => folders.push(path),
                    path => text += &std::fs::read_to_string(path).unwrap_or_default(),
                }
            }
        }
        text
    };
    until("the rows of the log group", 30, || {
        logged().lines().any(|l| l.contains("Plant/Pump1/_System._State") && l.contains(",ok,"))
    });
}

// ------------------------------------------------------------------------- script state and script files (D-700..)

/// A connection comes in over the API with its secret, and a new secret counts from the next reload: the engine is not
/// started again, and only `opentag.ui.env` has the secret.
#[test]
fn a_connection_made_over_the_api_sends_with_the_secret_that_was_typed_last() {
    let web = Web::start(vec![200]);
    let mut p = project();
    p["streams"] = json!([]);
    let mut n = Node::prepare("streams-connections", p, false);
    n.start();
    let reload = || assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    let sent_with = |token: &str| {
        let login = format!("authorization: bearer {token}");
        web.seen().iter().any(|(asked, head, _)| asked == "POST /in" && head.contains(&login))
    };

    let mut erp = json!({"name": "erp", "type": "http", "base_url": format!("http://127.0.0.1:{}", web.port),
                         "auth": "bearer_env", "token": "first-token"});
    let (status, tried) = n.http("POST", "/api/v1/connections/_test", "ada", Some(&erp));
    assert_eq!((status, &tried["ok"]), (200, &json!(true)), "{tried}");
    assert_eq!(web.seen()[0].0, "HEAD /");
    let (status, made) = n.change("POST", "/api/v1/connections", Some(&erp));
    assert_eq!(status, 201, "{made}");
    let mut to_erp = project()["streams"][0].clone();
    to_erp["sink"] = json!({"type": "http", "connection": "erp", "path": "in"});
    assert_eq!(n.change("POST", "/api/v1/streams", Some(&to_erp)).0, 201);
    reload();
    until("messages with the first token", 30, || sent_with("first-token"));

    erp["token"] = json!("second-token");
    let (status, changed) = n.change("PUT", "/api/v1/connections/erp", Some(&erp));
    // a new secret has a name of its own, so node.yaml is written too (D-746)
    assert_eq!((status, &changed["files"]), (200, &json!(["opentag.ui.env", "node.yaml"])), "{changed}");
    let pending = || n.http("GET", "/api/v1/project/pending", "ada", None).1["pending_reload"].clone();
    assert_eq!(pending(), json!(true));
    assert!(!sent_with("second-token"));
    reload();
    assert_eq!(pending(), json!(false));
    until("messages with the second token", 30, || sent_with("second-token"));

    // the saved one is tried with the secret it has
    erp.as_object_mut().unwrap().remove("token");
    let tried = n.http("POST", "/api/v1/connections/_test", "ada", Some(&erp)).1;
    assert_eq!(tried["ok"], json!(true), "{tried}");
    assert!(web.seen().iter().any(|(asked, head, _)| asked == "HEAD /" && head.contains("bearer second-token")));
    assert_eq!(n.change("DELETE", "/api/v1/connections/erp", None).0, 409);

    let events = n.events();
    let said = format!("{made} {changed} {tried} {:?} {events:?}", n.audit_lines());
    let node_yaml = opentag_core::config::store::text(&n.dir.join("cfg"), "node.yaml").unwrap();
    for token in ["first-token", "second-token"] {
        assert!(!said.contains(token) && !node_yaml.contains(token), "{said}");
    }
}

#[cfg(unix)]
fn counts(broker: &MiniBroker) -> Vec<(i64, i64)> {
    broker
        .published()
        .iter()
        .filter_map(|m| serde_json::from_slice::<Value>(&m.payload).ok())
        .filter_map(|v| Some((v["n"].as_i64()?, v["v"].as_i64()?)))
        .collect()
}

/// A stream whose script lives in `scripts/count.js` and keeps a counter in `ctx.state` (`persist: true`): the counter
/// goes on after a clean stop and start, after a reload, and when the script file changes (a reload reads it again).
#[cfg(unix)]
#[test]
fn a_persisted_script_counter_survives_a_restart_a_reload_and_a_changed_file() {
    let broker = MiniBroker::start(0);
    let mut p = project();
    p["streams"] = json!([{"id": "counter", "select": {"include": ["Plant/**"]},
        "trigger": {"kind": "interval", "every_ms": 100},
        "shape": {"kind": "script", "file": "scripts/count.js", "persist": true},
        "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/count"}}]);
    let mut n = Node::prepare("streams-script-state", p, false);
    let script = |v: i32| {
        format!("export default (frame, ctx) => {{ ctx.state.n = (ctx.state.n || 0) + 1; return {{n: ctx.state.n, v: {v}}}; }}")
    };
    std::fs::create_dir_all(n.dir.join("cfg/scripts")).unwrap();
    std::fs::write(n.dir.join("cfg/scripts/count.js"), script(1)).unwrap();
    // an hour between writes: the clean stop is what writes the state
    n.add_yaml("derived:\n  persist_interval_s: 3600\n");
    hist(&n, broker.port);
    let state_file = n.dir.join("data/outbox/script-state/counter.json");
    n.start();
    until("the first messages", 30, || counts(&broker).len() >= 3);
    assert_eq!(counts(&broker)[0], (1, 1), "{:?}", counts(&broker));
    assert!(!state_file.exists(), "nothing is written before the interval or a stop");

    // a clean stop writes the state; the start after it goes on from there
    n.terminate();
    let saved: Value =
        serde_json::from_slice(&std::fs::read(&state_file).expect("a clean stop writes the state")).unwrap();
    let last = saved["state"]["n"].as_i64().unwrap();
    assert!(last >= 3 && saved["stream"] == json!("counter") && saved["format"] == json!(1), "{saved}");
    let seen = counts(&broker).len();
    n.start();
    until("messages after the restart", 30, || counts(&broker).len() >= seen + 2);
    let after = counts(&broker)[seen].0;
    assert!(after > last && after <= last + 3, "the counter goes on: saved {last}, first after the restart {after}");

    // the script file changes: it is a pending change of the project, and a reload runs the new text with the old state
    let before = n.revision();
    std::fs::write(n.dir.join("cfg/scripts/count.js"), script(2)).unwrap();
    assert_ne!(n.revision(), before, "a script file is part of the revision");
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the new script", 30, || counts(&broker).iter().any(|(_, v)| *v == 2));
    let all = counts(&broker);
    let before_change = all.iter().rev().find(|(_, v)| *v == 1).unwrap().0;
    let first_new = all.iter().find(|(_, v)| *v == 2).unwrap().0;
    assert!(
        first_new > before_change && first_new <= before_change + 6,
        "the state went through the reload: {before_change} -> {first_new}"
    );
    n.stop();
}

/// `check` and the validate API report a script file that is missing; the stream says so at run time and the rest runs.
#[test]
fn a_missing_script_file_is_a_check_error_and_a_stream_in_error() {
    let mut p = project();
    p["streams"] = json!([{"id": "lost", "select": {"include": ["Plant/**"]},
        "trigger": {"kind": "interval", "every_ms": 200},
        "shape": {"kind": "script", "file": "scripts/lost.js"},
        "sink": {"type": "mqtt", "connection": "hist", "topic": "plant/lost"}}]);
    let mut n = Node::prepare("streams-script-missing", p, false);
    n.add_yaml("connections:\n  hist: {type: mqtt, host: 192.0.2.30}\n");
    let (code, err) = n.cli(&["check"]);
    assert!(code != 0 && err.contains("script error: stream lost") && err.contains("scripts/lost.js"), "{err}");
    n.start();
    let v = n.http("GET", "/api/v1/project/validate", "ada", None).1;
    assert_eq!(v["ok"], json!(false), "{v}");
    assert!(v["errors"][0].as_str().unwrap().contains("scripts/lost.js"), "{v}");
    until("the stream to report", 30, || stream(&status(&n, "vera"), "lost")["state"] == json!("error"));
    let s = stream(&status(&n, "vera"), "lost");
    assert!(s["reason"].as_str().unwrap().contains("does not exist"), "{s}");
}

/// The keys of an object in their order, all the way down, and what is behind those that are the same in every message. The
/// system tags are sorted: their order is a difference that the copy announces (`system_order`).
fn outline(message: &Value) -> Value {
    match message {
        Value::Object(fields) => {
            let same =
                |key: &str| ["Fixed", "SubDeviceId", "FirmVersion", "Env", "isSecure", "DataValid"].contains(&key);
            let inner = |(key, v): (&String, &Value)| json!([key, if same(key) { v.clone() } else { outline(v) }]);
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by_key(|(key, _)| if key.starts_with('_') { key.as_str() } else { "" });
            fields.into_iter().map(inner).collect()
        }
        // an entry of the IoT Gateway message
        Value::Array(items) => items.iter().map(|i| json!([i["id"], i["q"], outline(i)])).collect(),
        Value::Number(_) => json!("number"),
        Value::String(_) => json!("text"),
        other => other.clone(),
    }
}

/// `copy_of` (D-812 to D-816): the copy of the MQTT output is off and warns when it is switched on, sends the messages of the
/// original to its topics over a login of its own, and goes on alone when the devices stop publishing.
#[test]
fn a_copy_of_the_mqtt_output_sends_what_it_sends_and_takes_over() {
    let broker = MiniBroker::start(0);
    let mut p = project();
    p["streams"] = json!([]);
    p["channels"][0]["devices"][0]["publish"] =
        json!({"sub_device_id": "PUMP_1", "env": "test", "interval_ms": 200, "include_system_tags": true});
    let fixed = json!({"name": "Fixed", "address": "CONST(12.5)", "dtype": "float32"});
    p["channels"][0]["devices"][0]["tags"].as_array_mut().unwrap().push(fixed);
    let mut second = p["channels"][0]["devices"][0].clone();
    (second["id"], second["name"]) = (json!("Plant/Pump2"), json!("Pump2"));
    second["publish"] =
        json!({"format": "iotgw_json", "mode": "on_change", "heartbeat_ms": 500, "topic": "gateway/pump2"});
    p["channels"][0]["devices"].as_array_mut().unwrap().push(second);
    let mut n = Node::prepare("streams-copy", p, false);
    n.change_yaml("port: 1,", &format!("port: {}, username: edge, password_env: E2E_COPY_PASSWORD,", broker.port));
    n.set_env("E2E_COPY_PASSWORD", "not-in-any-answer");
    n.start();
    const TOPICS: [&str; 2] = ["opentag/plant/pump1/data", "gateway/pump2"];
    let sent = |by_copy: bool, topic: &str| {
        let mut got = broker.published();
        got.retain(|m| m.topic == topic && m.client_id.ends_with("-mqtt") == by_copy);
        got
    };
    for topic in TOPICS {
        until("the original", 30, || sent(false, topic).len() >= 2);
    }

    // one copy for each way the devices send; both are off
    let copy = |id: &str, device: &str| json!({"copy_of": "_default", "id": id, "device": device});
    for (id, device, files) in [("first", "Plant/Pump1", 2), ("second", "Plant/Pump2", 1)] {
        let (code, made) = n.change("POST", "/api/v1/streams", Some(&copy(id, device)));
        assert_eq!((code, made["files"].as_array().map(Vec::len)), (201, Some(files)), "{made}");
        assert_eq!(made["copy"]["differences"].to_string().contains("system_order"), id == "first", "{made}");
        assert!(!made.to_string().contains("E2E_COPY_PASSWORD") && !made.to_string().contains("not-in-any"), "{made}");
    }
    let reload = || assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    reload();
    until("the copies to be known", 30, || stream_of(&n, "second")["state"] == json!("disabled"));
    assert!(broker.published().iter().all(|m| !m.client_id.ends_with("-mqtt")), "a copy that is off sends nothing");

    // on: a warning, and both send to the same topics
    for id in ["first", "second"] {
        let (code, on) = n.change("PATCH", &format!("/api/v1/streams/{id}"), Some(&json!({"enabled": true})));
        let warned = on["warnings"].to_string().contains(&format!("stream {id}: sends to topics the built-in"));
        assert!(code == 200 && warned, "{on}");
    }
    reload();
    for topic in TOPICS {
        until("the copy", 30, || sent(true, topic).len() >= 3);
        // the last: the first ones of a start may be of tags that are not read yet
        let (theirs, ours) = (sent(false, topic).pop().unwrap(), sent(true, topic).pop().unwrap());
        assert_eq!((theirs.qos, theirs.retain), (ours.qos, ours.retain));
        let parse = |m: &[u8]| serde_json::from_slice::<Value>(m).unwrap();
        let (theirs, ours) = (parse(&theirs.payload), parse(&ours.payload));
        assert_eq!(outline(&theirs), outline(&ours), "\n{theirs}\n{ours}");
    }
    let last = sent(true, TOPICS[0]).pop().unwrap();
    assert!(String::from_utf8(last.payload).unwrap().contains("\"_System._Connected\":true"));

    // the devices stop publishing: the copies go on, and the original keeps to its status messages
    for device in ["Pump1", "Pump2"] {
        let off = json!({"publish": {"enabled": false}});
        let (code, done) = n.change("PATCH", &format!("/api/v1/devices/Plant%2F{device}"), Some(&off));
        assert_eq!(code, 200, "{done}");
        assert!(device == "Pump1" || !done["warnings"].to_string().contains("built-in MQTT output sends"), "{done}");
    }
    let statuses = || broker.published().iter().filter(|m| m.topic == "opentag/plant/pump1/status").count();
    let before = statuses();
    reload();
    let count = |by_copy| TOPICS.map(|topic| sent(by_copy, topic).len());
    // what the original still had on its way is there once its new session has sent a status
    until("the status messages of the new run", 30, || statuses() > before);
    let (original, copies) = (count(false), count(true));
    until("the copies to go on", 30, || count(true).iter().zip(copies).all(|(now, then)| *now >= then + 4));
    assert_eq!(count(false), original, "the original sends no data");
}
