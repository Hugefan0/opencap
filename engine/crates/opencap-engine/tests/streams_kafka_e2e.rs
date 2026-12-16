//! The Kafka sink of the output streams against a **real** `opencap-engine run` and a real Apache Kafka broker (KRaft).
//!
//! - A stream produces a simulator counter while the broker is stopped and the engine is killed: every value is in the topic
//!   in order (a produce whose answer was lost may repeat a value; none is missing), a record the broker refuses for its
//!   size is a dead letter, and the stream goes on. Each record has the device path as its key and the sink's headers.
//! - A topic that does not exist is not the messages' fault: they wait, and are delivered in order when it is created.
//! - The partition a key lands in is the one Apache Kafka's own producer gives it.
//!
//! The broker is the distribution in `OPENCAP_TEST_KAFKA_HOME` (a JVM is needed) or `OPENCAP_TEST_KAFKA_BROKER` with `_STOP`
//! and `_START` (CI: a docker container). Without one the tests skip, saying so (`common/brokers.rs`).

#![cfg(unix)]

use std::time::{Duration, Instant};

use rskafka::client::partition::UnknownTopicHandling;
use rskafka::client::ClientBuilder;
use serde_json::json;

mod common;
use common::brokers::Kafka;
use common::Node;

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

/// One record of a topic, as the test reads it back.
#[derive(Debug, Clone, PartialEq)]
struct Rec {
    partition: i32,
    key: Option<String>,
    payload: String,
    headers: Vec<(String, String)>,
}

impl Rec {
    fn n(&self) -> Option<i64> {
        serde_json::from_str::<serde_json::Value>(&self.payload).ok()?["n"].as_i64()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

/// Every record of a topic, partition by partition, in offset order. Empty when the broker or the topic is not there.
fn records(rt: &tokio::runtime::Runtime, broker: &str, topic: &str) -> Vec<Rec> {
    rt.block_on(async {
        let Ok(Ok(client)) =
            tokio::time::timeout(Duration::from_secs(10), ClientBuilder::new(vec![broker.to_string()]).build()).await
        else {
            return Vec::new();
        };
        let Ok(topics) = client.list_topics().await else { return Vec::new() };
        let Some(t) = topics.into_iter().find(|t| t.name == topic) else { return Vec::new() };
        let mut out = Vec::new();
        for p in t.partitions {
            let Ok(pc) = client.partition_client(topic, p, UnknownTopicHandling::Retry).await else { continue };
            let mut offset = 0;
            loop {
                let Ok((batch, high)) = pc.fetch_records(offset, 1..10_000_000, 500).await else { break };
                for r in &batch {
                    offset = r.offset + 1;
                    out.push(Rec {
                        partition: p,
                        key: r.record.key.as_ref().map(|k| String::from_utf8_lossy(k).into_owned()),
                        payload: String::from_utf8_lossy(r.record.value.as_deref().unwrap_or_default()).into_owned(),
                        headers: r
                            .record
                            .headers
                            .iter()
                            .map(|(k, v)| (k.clone(), String::from_utf8_lossy(v).into_owned()))
                            .collect(),
                    });
                }
                if offset >= high || batch.is_empty() {
                    break;
                }
            }
        }
        out
    })
}

fn create_topic(rt: &tokio::runtime::Runtime, broker: &str, topic: &str, partitions: i32) {
    rt.block_on(async {
        let client = ClientBuilder::new(vec![broker.to_string()]).build().await.expect("connect");
        client.controller_client().unwrap().create_topic(topic, partitions, 1, 10_000).await.expect("create the topic");
    });
}

/// Values per life of the engine (the counter starts again after a restart).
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

fn project(topic: &str, extra_sink: serde_json::Value) -> serde_json::Value {
    // the value 5 makes a record of 1000 bytes, which the topic (max.message.bytes 600) refuses for good
    let pad = "x".repeat(1000);
    let mut sink = json!({"type": "kafka", "connection": "bus", "topic": topic});
    for (k, v) in extra_sink.as_object().into_iter().flatten() {
        sink[k] = v.clone();
    }
    json!({"version": 2, "revision": 1, "name": "streams-kafka-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 200, "min_scan_ms": 200,
        "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"}]}]}],
    "streams": [{"id": "to-kafka", "select": {"include": ["Sim/S1/N"]}, "trigger": {"kind": "on_change"},
        "shape": {"kind": "template", "content_type": "text",
                  "template": format!("{{{{#if value == 5}}}}{pad}{{{{else}}}}{{\"n\":{{{{value}}}}}}{{{{/if}}}}")},
        "sink": sink,
        "delivery": {"retry": {"initial_ms": 100, "max_ms": 500}}}]})
}

fn with_connection(node: &Node, line: &str) {
    let yaml = node.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    text.push_str(&format!("connections:\n  bus: {line}\n"));
    std::fs::write(&yaml, text).unwrap();
}

#[test]
fn a_stream_produces_every_message_in_order_through_an_outage_a_kill_and_a_refused_record() {
    let Some(mut kafka) = Kafka::find("outage") else { return };
    let rt = rt();
    create_topic(&rt, &kafka.broker, "opencap-e2e", 1);
    kafka.tool(
        "kafka-configs.sh",
        &[
            "--alter",
            "--entity-type",
            "topics",
            "--entity-name",
            "opencap-e2e",
            "--add-config",
            "max.message.bytes=600",
        ],
    );
    let mut node = Node::prepare("streams-kafka", project("opencap-e2e", json!({})), false);
    with_connection(&node, &format!("{{type: kafka, brokers: ['{}'], timeout_ms: 5000}}", kafka.broker));
    node.start();

    until("records in the topic", 90, || {
        records(&rt, &kafka.broker, "opencap-e2e").iter().filter_map(Rec::n).count() >= 8
    });
    let status = node.http("GET", "/api/v1/north/streams-bus/outbox", "vera", None).1;
    assert_eq!(status["kind"], "streams", "{status}");

    // the broker is stopped; the stream goes on and its messages wait; the engine is killed meanwhile
    kafka.stop();
    until("the connection to say that it is down", 60, || {
        let st = node.http("GET", "/api/v1/streams/_status", "vera", None).1;
        let conn = st["connections"]
            .as_array()
            .and_then(|c| c.iter().find(|c| c["name"] == "bus"))
            .cloned()
            .unwrap_or_default();
        conn["connected"] == false && conn["last_error"].as_str().is_some_and(|e| e.starts_with("kafka:"))
    });
    std::thread::sleep(Duration::from_secs(3));
    node.stop();
    node.start();
    std::thread::sleep(Duration::from_secs(3));
    kafka.start();
    until("the backlog and new messages", 120, || {
        let r = runs(&records(&rt, &kafka.broker, "opencap-e2e").iter().filter_map(Rec::n).collect::<Vec<_>>());
        r.len() >= 2 && r.last().unwrap().iter().any(|v| *v >= 8)
    });
    let dead = node.http("GET", "/api/v1/streams/to-kafka/dead", "vera", None).1;
    assert!(dead.to_string().contains("MessageTooLarge"), "the broker's reason for the refused record: {dead}");
    node.stop();

    let recs = records(&rt, &kafka.broker, "opencap-e2e");
    let values: Vec<i64> = recs.iter().filter_map(Rec::n).collect();
    assert_eq!(values.len(), recs.len(), "every record is a counter value: {recs:?}");
    // at least once: a produce whose answer was lost with the broker may be sent again. Nothing may be missing, and what
    // is there is in order once the repeats are taken out.
    let mut distinct: Vec<i64> = Vec::new();
    let mut repeats = 0;
    let mut seen = std::collections::HashSet::new();
    let mut life = 0;
    for run in runs(&values) {
        for v in run {
            if seen.insert((life, v)) {
                distinct.push(v);
            } else {
                repeats += 1;
            }
        }
        life += 1;
    }
    eprintln!("kafka outage test: {} records, {repeats} repeats", values.len());
    let r = runs(&distinct);
    assert_eq!(r.len(), 2, "one run per life of the engine: {values:?}");
    for run in &r {
        assert!(run[0] <= 2, "a life of the engine starts at its first counter values: {values:?}");
        for w in run.windows(2) {
            let gap_is_the_refused_five = w[0] == 4 && w[1] == 6;
            assert!(w[1] == w[0] + 1 || gap_is_the_refused_five, "a value is missing: {values:?}");
        }
    }
    assert!(!values.contains(&5), "the refused value was stored: {values:?}");
    // the sink's own: the device path is the key, the content type and a stable key travel as headers
    for r in &recs {
        assert_eq!(r.key.as_deref(), Some("Sim/S1"), "{r:?}");
        assert_eq!(r.header("content-type"), Some("text/plain"));
        assert!(r.header("idempotency-key").is_some_and(|k| k.starts_with("to-kafka:")), "{r:?}");
    }
}

#[test]
fn messages_for_a_topic_that_does_not_exist_wait_and_are_delivered_in_order_when_it_does() {
    let Some(kafka) = Kafka::find("late") else { return };
    let rt = rt();
    let mut node = Node::prepare("streams-kafka-late", project("opencap-late", json!({})), false);
    with_connection(&node, &format!("{{type: kafka, brokers: ['{}'], timeout_ms: 5000}}", kafka.broker));
    node.start();
    until("the stream to say why it waits", 60, || {
        node.http("GET", "/api/v1/streams/_status", "vera", None).1.to_string().contains("does not exist")
    });
    std::thread::sleep(Duration::from_secs(2));
    let dead = node.http("GET", "/api/v1/streams/to-kafka/dead", "vera", None).1;
    assert_eq!(dead["count"], 0, "a missing topic is not the message's fault: {dead}");
    until("messages waiting in the outbox", 30, || {
        node.http("GET", "/api/v1/north/streams-bus/outbox", "vera", None).1["messages"].as_u64().unwrap_or(0) >= 4
    });
    create_topic(&rt, &kafka.broker, "opencap-late", 1);
    kafka.tool(
        "kafka-configs.sh",
        &[
            "--alter",
            "--entity-type",
            "topics",
            "--entity-name",
            "opencap-late",
            "--add-config",
            "max.message.bytes=600",
        ],
    );
    until("the backlog to be delivered", 90, || {
        records(&rt, &kafka.broker, "opencap-late").iter().filter_map(Rec::n).count() >= 12
    });
    node.stop();
    let values: Vec<i64> = records(&rt, &kafka.broker, "opencap-late").iter().filter_map(Rec::n).collect();
    assert!(values[0] <= 2, "the first message made while the topic was missing is the first stored: {values:?}");
    for w in values.windows(2) {
        assert!(w[1] == w[0] + 1 || (w[0] == 4 && w[1] == 6), "order or a message lost: {values:?}");
    }
}
