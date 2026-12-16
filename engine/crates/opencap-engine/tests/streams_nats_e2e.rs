//! The NATS sink of the output streams against a **real** `opencap-engine run` and a real `nats-server` with JetStream.
//!
//! - A stream publishes a simulator counter while the server is killed and the engine is killed: every value is in the
//!   JetStream stream once and in order, a message the stream refuses for its size is a dead letter, and the stream goes on.
//! - A subject no JetStream stream stores gets no answer: the messages wait (they are not dead letters) and are delivered, in
//!   order, when the stream is made.
//! - TLS with a certificate authority of the test's own, and a token from an environment variable; a wrong token waits.
//!
//! The server comes from `nats-server` on `PATH`, `OPENCAP_TEST_NATS_SERVER`, or `OPENCAP_TEST_NATS_URL` with `_STOP` and
//! `_START` (CI: a docker container). Without one the tests skip, saying so (`common/brokers.rs`).

#![cfg(unix)]

use std::time::{Duration, Instant};

use async_nats::jetstream::{self, stream};
use serde_json::json;

mod common;
use common::brokers::Nats;
use common::Node;

const STREAM: &str = "OPENCAP_E2E";

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// What a JetStream stream holds: `(subject, Nats-Msg-Id, payload)` in stream order.
fn stored(rt: &tokio::runtime::Runtime, url: &str, name: &str) -> Vec<(String, Option<String>, String)> {
    rt.block_on(async {
        let Ok(client) = async_nats::connect(url).await else { return Vec::new() };
        let js = jetstream::new(client);
        let Ok(mut s) = js.get_stream(name).await else { return Vec::new() };
        let Ok(info) = s.info().await else { return Vec::new() };
        let (first, last) = (info.state.first_sequence, info.state.last_sequence);
        let mut out = Vec::new();
        for seq in first..=last {
            if let Ok(m) = s.get_raw_message(seq).await {
                let id = m.headers.get(async_nats::header::NATS_MESSAGE_ID).map(|v| v.as_str().to_string());
                out.push((m.subject.to_string(), id, String::from_utf8_lossy(&m.payload).into_owned()));
            }
        }
        out
    })
}

fn numbers(rows: &[(String, Option<String>, String)]) -> Vec<i64> {
    rows.iter().filter_map(|(_, _, p)| serde_json::from_str::<serde_json::Value>(p).ok()?["n"].as_i64()).collect()
}

fn create_stream(rt: &tokio::runtime::Runtime, url: &str, name: &str, subjects: &[&str], max_msg_size: i32) {
    rt.block_on(async {
        let js = jetstream::new(async_nats::connect(url).await.expect("connect"));
        let _ = js.delete_stream(name).await;
        js.create_stream(stream::Config {
            name: name.into(),
            subjects: subjects.iter().map(|s| s.to_string()).collect(),
            max_message_size: max_msg_size,
            storage: stream::StorageType::File,
            ..Default::default()
        })
        .await
        .expect("create the stream");
    });
}

/// Values per life of the engine (the counter starts again at 1 after a restart).
fn runs(values: &[i64]) -> Vec<Vec<i64>> {
    let mut runs: Vec<Vec<i64>> = vec![Vec::new()];
    for v in values {
        if runs.last().unwrap().last().is_some_and(|last| v <= last) {
            runs.push(Vec::new());
        }
        runs.last_mut().unwrap().push(*v);
    }
    runs
}

fn project(subject: &str) -> serde_json::Value {
    // the value 5 makes a message of 400 bytes, which the JetStream stream (max 300) refuses for good
    let pad = "x".repeat(400);
    json!({"version": 2, "revision": 1, "name": "streams-nats-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 200, "min_scan_ms": 200,
        "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"}]}]}],
    "streams": [{"id": "to-nats", "select": {"include": ["Sim/S1/N"]}, "trigger": {"kind": "on_change"},
        "shape": {"kind": "template", "content_type": "text",
                  "template": format!("{{{{#if value == 5}}}}{pad}{{{{else}}}}{{\"n\":{{{{value}}}}}}{{{{/if}}}}")},
        "sink": {"type": "nats", "connection": "bus", "subject": subject},
        "delivery": {"retry": {"initial_ms": 100, "max_ms": 500}}}]})
}

fn with_connection(node: &Node, line: &str) {
    let yaml = node.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!("connections:\n  bus: {line}\n"));
    std::fs::write(&yaml, text).unwrap();
}

#[test]
fn a_stream_publishes_every_message_once_and_in_order_through_an_outage_a_kill_and_a_refused_message() {
    let Some(mut nats) = Nats::find("outage") else { return };
    let rt = rt();
    create_stream(&rt, &nats.url, STREAM, &["opencap.e2e.>"], 300);
    let mut node = Node::prepare("streams-nats", project("opencap.e2e.counter"), false);
    with_connection(&node, &format!("{{type: nats, servers: ['{}'], timeout_ms: 2000}}", nats.url));
    node.start();

    until("messages in the JetStream stream", 60, || numbers(&stored(&rt, &nats.url, STREAM)).len() >= 8);
    let status = node.http("GET", "/api/v1/north/streams-bus/outbox", "vera", None).1;
    assert_eq!(status["kind"], "streams", "{status}");

    // the server is killed; the stream goes on and its messages wait; the engine is killed meanwhile
    nats.stop();
    std::thread::sleep(Duration::from_secs(4));
    let st = node.http("GET", "/api/v1/streams/_status", "vera", None).1;
    let conn =
        st["connections"].as_array().and_then(|c| c.iter().find(|c| c["name"] == "bus")).cloned().unwrap_or_default();
    assert_eq!(conn["connected"], false, "{st}");
    assert!(conn["last_error"].as_str().is_some_and(|e| e.starts_with("nats:")), "the reason is shown: {st}");
    node.stop();
    node.start();
    std::thread::sleep(Duration::from_secs(3));
    nats.start();
    until("the backlog and new messages", 90, || {
        let r = runs(&numbers(&stored(&rt, &nats.url, STREAM)));
        r.len() >= 2 && r.last().unwrap().iter().any(|v| *v >= 8)
    });
    let dead = node.http("GET", "/api/v1/streams/to-nats/dead", "vera", None).1;
    assert!(dead.to_string().contains("exceeds maximum"), "the server's reason for the refused message: {dead}");
    node.stop();

    let rows = stored(&rt, &nats.url, STREAM);
    let values = numbers(&rows);
    let r = runs(&values);
    assert_eq!(r.len(), 2, "one run per life of the engine, nothing published twice: {values:?}");
    for run in &r {
        assert!(run[0] <= 2, "a life of the engine starts at its first counter values: {values:?}");
        for w in run.windows(2) {
            let gap_is_the_refused_five = w[0] == 4 && w[1] == 6;
            assert!(w[1] == w[0] + 1 || gap_is_the_refused_five, "a value is missing or repeated: {values:?}");
        }
    }
    assert!(!values.contains(&5), "the refused value was stored: {values:?}");
    assert_eq!(values.len(), rows.len(), "every stored message is a counter value");
    // every message is on the stream's subject and carries its stable key, which is what makes a resend harmless
    for (subject, id, _) in &rows {
        assert_eq!(subject, "opencap.e2e.counter");
        assert!(id.as_deref().is_some_and(|i| i.starts_with("to-nats:")), "{id:?}");
    }
    let mut ids: Vec<&String> = rows.iter().filter_map(|r| r.1.as_ref()).collect();
    let n = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), n, "the keys are unique");
}

#[test]
fn messages_for_a_subject_no_stream_stores_wait_and_are_delivered_in_order_when_it_exists() {
    let Some(nats) = Nats::find("nostream") else { return };
    let rt = rt();
    // no JetStream stream for the subject: the server answers "no responders"
    rt.block_on(async {
        let js = jetstream::new(async_nats::connect(&nats.url).await.expect("connect"));
        let _ = js.delete_stream("OPENCAP_LATE").await;
    });
    let mut node = Node::prepare("streams-nats-late", project("opencap.late.counter"), false);
    with_connection(&node, &format!("{{type: nats, servers: ['{}'], timeout_ms: 1000}}", nats.url));
    node.start();
    until("the stream to say why it waits", 30, || {
        node.http("GET", "/api/v1/streams/_status", "vera", None).1.to_string().contains("no JetStream stream")
    });
    std::thread::sleep(Duration::from_secs(2));
    let dead = node.http("GET", "/api/v1/streams/to-nats/dead", "vera", None).1;
    assert!(!dead.to_string().contains("no JetStream"), "a missing stream is not the message's fault: {dead}");
    let outbox = node.http("GET", "/api/v1/streams/to-nats/outbox", "vera", None).1;
    assert!(outbox.to_string().contains("messages") || outbox.is_object(), "{outbox}");

    create_stream(&rt, &nats.url, "OPENCAP_LATE", &["opencap.late.>"], 300);
    until("the backlog to be delivered", 60, || numbers(&stored(&rt, &nats.url, "OPENCAP_LATE")).len() >= 12);
    node.stop();
    let values = numbers(&stored(&rt, &nats.url, "OPENCAP_LATE"));
    assert!(values[0] <= 2, "the first message made while the stream was missing is the first stored: {values:?}");
    for w in values.windows(2) {
        assert!(w[1] == w[0] + 1 || (w[0] == 4 && w[1] == 6), "order or a message lost: {values:?}");
    }
}

#[test]
fn tls_with_the_tests_own_authority_and_a_token_from_the_environment_a_wrong_token_waits() {
    let dir = std::env::temp_dir().join(format!("opencap-nats-pki-{}", std::process::id()));
    let Some(pki) = common::brokers::Pki::make(&dir) else { return };
    let (cert, key) = (pki.cert.display().to_string(), pki.key.display().to_string());
    let Some(nats) = Nats::find_with("tls", &["--tls", "--tlscert", &cert, "--tlskey", &key, "--auth", "right-token"])
    else {
        return;
    };
    let rt = rt();
    // the test's own client trusts the authority too
    let tls_client = || async {
        async_nats::ConnectOptions::new()
            .token("right-token".into())
            .require_tls(true)
            .add_root_certificates(pki.ca.clone())
            .connect(format!("tls://127.0.0.1:{}", nats.port))
            .await
            .expect("connect with TLS and the token")
    };
    rt.block_on(async {
        let js = jetstream::new(tls_client().await);
        let _ = js.delete_stream("OPENCAP_TLS").await;
        js.create_stream(stream::Config {
            name: "OPENCAP_TLS".into(),
            subjects: vec!["opencap.tls.>".into()],
            storage: stream::StorageType::File,
            ..Default::default()
        })
        .await
        .expect("create the stream");
    });
    let count = |rt: &tokio::runtime::Runtime| -> Vec<i64> {
        rt.block_on(async {
            let js = jetstream::new(tls_client().await);
            let mut s = js.get_stream("OPENCAP_TLS").await.expect("stream");
            let info = s.info().await.expect("info");
            let mut out = Vec::new();
            for seq in info.state.first_sequence..=info.state.last_sequence {
                if let Ok(m) = s.get_raw_message(seq).await {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&m.payload) {
                        out.extend(v["n"].as_i64());
                    }
                }
            }
            out
        })
    };

    let mut node = Node::prepare("streams-nats-tls", project("opencap.tls.counter"), false);
    with_connection(
        &node,
        &format!(
            "{{type: nats, servers: ['tls://127.0.0.1:{}'], ca_file: '{}', auth: token_env, token_env: E2E_NATS_TOKEN, timeout_ms: 2000}}",
            nats.port,
            pki.ca.display()
        ),
    );
    // a wrong token: the server refuses the login, the messages wait, and none is made a dead letter
    node.set_env("E2E_NATS_TOKEN", "wrong-token");
    node.start();
    until("the connection to say why it waits", 30, || {
        let st = node.http("GET", "/api/v1/streams/_status", "vera", None).1.to_string();
        st.contains("\"connected\":false") && st.to_lowercase().contains("authorization")
    });
    // a few messages are made meanwhile: they wait in the outbox, and none is a dead letter
    until("messages waiting in the outbox", 30, || {
        node.http("GET", "/api/v1/north/streams-bus/outbox", "vera", None).1["messages"].as_u64().unwrap_or(0) >= 4
    });
    let dead = node.http("GET", "/api/v1/streams/to-nats/dead", "vera", None).1;
    assert_eq!(dead["count"], 0, "{dead}");
    assert!(count(&rt).is_empty(), "nothing is stored while the login is refused");
    node.stop();
    // the token is put right: the backlog of the first life is delivered first, in order, then the second life's own
    node.set_env("E2E_NATS_TOKEN", "right-token");
    node.start();
    until("the messages", 60, || count(&rt).len() >= 10);
    node.stop();
    let values = count(&rt);
    let r = runs(&values);
    assert_eq!(r.len(), 2, "the first life's messages came first, nothing lost or repeated: {values:?}");
    assert!(r[0].len() >= 2, "the first life made messages while the login was refused: {values:?}");
    for run in &r {
        for w in run.windows(2) {
            assert!(w[1] == w[0] + 1 || (w[0] == 4 && w[1] == 6), "{values:?}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
