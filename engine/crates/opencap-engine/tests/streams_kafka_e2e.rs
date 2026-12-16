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
    // the value 5 makes a record of 1.5 MB, which the broker (message.max.bytes is 1 MiB by default) refuses for good
    let mut sink = json!({"type": "kafka", "connection": "bus", "topic": topic});
    for (k, v) in extra_sink.as_object().into_iter().flatten() {
        sink[k] = v.clone();
    }
    json!({"version": 2, "revision": 1, "name": "streams-kafka-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 200, "min_scan_ms": 200,
        "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"}]}]}],
    "streams": [{"id": "to-kafka", "select": {"include": ["Sim/S1/N"]}, "trigger": {"kind": "on_change"},
        "shape": {"kind": "jq", "program": "if .samples[0].value == 5 then (\"x\" * 1500000) else {n: .samples[0].value} end"},
        "sink": sink,
        "delivery": {"retry": {"initial_ms": 100, "max_ms": 500}}}]})
}

fn with_connection(node: &Node, line: &str) {
    let yaml = node.dir.join("cfg/node.yaml");
    let mut text = std::fs::read_to_string(&yaml).unwrap();
    // the 1.5 MB message of the value 5 is more than the default limit of what one frame may make
    text.push_str(&format!(
        "streams:\n  script: {{output_max_bytes: 4194304, wall_ms: 1000}}\nconnections:\n  bus: {line}\n"
    ));
    std::fs::write(&yaml, text).unwrap();
}

#[test]
fn a_stream_produces_every_message_in_order_through_an_outage_a_kill_and_a_refused_record() {
    let Some(mut kafka) = Kafka::find("outage") else { return };
    let rt = rt();
    create_topic(&rt, &kafka.broker, "opencap-e2e", 1);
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
    // at least once: a produce whose answer was lost with the broker may be sent again, and each message is sent before the
    // next one is taken, so a repeat is a record right after its twin. Nothing may be missing, and what is there is in order
    // once the repeats are taken out.
    let mut distinct = values.clone();
    distinct.dedup();
    let repeats = values.len() - distinct.len();
    eprintln!("kafka outage test: {} records, {repeats} repeats", values.len());
    let r = runs(&distinct);
    assert_eq!(r.len(), 2, "one run per life of the engine: {values:?}");
    for run in &r {
        assert!(run[0] <= 6, "a life of the engine starts at its first counter values: {values:?}");
        for w in run.windows(2) {
            let gap_is_the_refused_five = w[0] == 4 && w[1] == 6;
            assert!(w[1] == w[0] + 1 || gap_is_the_refused_five, "a value is missing: {values:?}");
        }
    }
    assert!(!values.contains(&5), "the refused value was stored: {values:?}");
    // the sink's own: the device path is the key, the content type and a stable key travel as headers
    for r in &recs {
        assert_eq!(r.key.as_deref(), Some("Sim/S1"), "{r:?}");
        assert_eq!(r.header("content-type"), Some("application/json"));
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
    until("the backlog to be delivered", 90, || {
        records(&rt, &kafka.broker, "opencap-late").iter().filter_map(Rec::n).count() >= 12
    });
    node.stop();
    let values: Vec<i64> = records(&rt, &kafka.broker, "opencap-late").iter().filter_map(Rec::n).collect();
    // the stream may start a few scans (200 ms each) after the node is ready on a slow runner, so the first message it sees is
    // not always 1 or 2; a sink that dropped the oldest while the topic was missing would start at 20 or more
    assert!(values[0] <= 6, "the first message made while the topic was missing is the first stored: {values:?}");
    for w in values.windows(2) {
        assert!(w[1] == w[0] + 1 || (w[0] == 4 && w[1] == 6), "order or a message lost: {values:?}");
    }
}

/// A key that has to end up where Apache Kafka's own producer puts it: the stream's literal key is produced with the
/// engine, the same key with the distribution's console producer (the Java client's default partitioner), and the two
/// records must be in the same partition of a topic with several.
#[test]
fn the_test_message_goes_through_the_connection_topic_and_key_and_the_partition_is_kafkas_own() {
    let Some(kafka) = Kafka::find("keys") else { return };
    let rt = rt();
    create_topic(&rt, &kafka.broker, "opencap-keys", 7);
    // an hourly stream with a literal key: it makes nothing in the time of the test, so what arrives is the test message
    let keys = ["plant-key-1", "Plant A/PLC1", "21", "foobar", "Ünïcode-Schlüssel", "a-little-bit-long-string"];
    let mut streams = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        streams.push(json!({"id": format!("k{i}"), "select": {"include": ["Sim/S1/N"]},
            "trigger": {"kind": "interval", "every_ms": 3_600_000},
            "shape": {"kind": "template", "content_type": "json", "template": format!("{{\"stream\":\"k{i}\"}}")},
            "sink": {"type": "kafka", "connection": "bus", "topic": "opencap-keys", "key": key}}));
    }
    let mut project = project("unused", json!({}));
    project["streams"] = json!(streams);
    let mut node = Node::prepare("streams-kafka-keys", project, false);
    with_connection(&node, &format!("{{type: kafka, brokers: ['{}'], timeout_ms: 5000}}", kafka.broker));
    node.start();
    assert_eq!(node.http("POST", "/api/v1/streams/k0/test-publish", "vera", None).0, 403);
    for i in 0..keys.len() {
        let id = format!("k{i}");
        until("the stream to run", 30, || {
            node.http("GET", &format!("/api/v1/streams/{id}/metrics"), "vera", None).1["state"] != "faulted"
        });
        let (status, body) = node.http("POST", &format!("/api/v1/streams/{id}/test-publish"), "ada", None);
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["topic"], "opencap-keys", "{body}");
    }
    until("the test messages in the topic", 60, || records(&rt, &kafka.broker, "opencap-keys").len() == keys.len());
    node.stop();
    let recs = records(&rt, &kafka.broker, "opencap-keys");
    for (i, key) in keys.iter().enumerate() {
        let r = recs.iter().find(|r| r.payload.contains(&format!("\"k{i}\""))).expect("the record of the stream");
        assert_eq!(r.key.as_deref(), Some(*key), "the stream's key");
        assert!(r.header("idempotency-key").is_some_and(|k| k.starts_with(&format!("k{i}:"))), "{r:?}");
        assert_eq!(r.header("content-type"), Some("application/json"));
    }
    // the same keys through Kafka's own producer; the console producer reads `key<TAB>value` lines
    let Some(tool) = kafka.tool_prefix("kafka-console-producer.sh") else {
        eprintln!("SKIPPED (the second half): no Kafka tools to run (set OPENCAP_TEST_KAFKA_HOME or OPENCAP_TEST_KAFKA_TOOLS); the key and test message were checked");
        return;
    };
    let lines: String = keys.iter().enumerate().map(|(i, k)| format!("{k}\tjava-{i}\n")).collect();
    let mut child = std::process::Command::new(&tool[0])
        .args(&tool[1..])
        .args([
            "--bootstrap-server",
            &kafka.broker,
            "--topic",
            "opencap-keys",
            "--property",
            "parse.key=true",
            "--property",
            "key.separator=\t",
        ])
        .env("KAFKA_HEAP_OPTS", "-Xms64m -Xmx128m")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("kafka-console-producer");
    {
        use std::io::Write;
        child.stdin.take().unwrap().write_all(lines.as_bytes()).unwrap();
    }
    assert!(child.wait().unwrap().success(), "the console producer failed");
    until("the records of the console producer", 60, || {
        records(&rt, &kafka.broker, "opencap-keys").len() == 2 * keys.len()
    });
    let recs = records(&rt, &kafka.broker, "opencap-keys");
    for (i, key) in keys.iter().enumerate() {
        let ours = recs.iter().find(|r| r.payload.contains(&format!("\"k{i}\""))).unwrap();
        let java = recs.iter().find(|r| r.payload == format!("java-{i}")).unwrap();
        assert_eq!(java.key.as_deref(), Some(*key), "the console producer's key");
        assert_eq!(
            ours.partition, java.partition,
            "the partition of the key {key:?}: ours {}, Kafka's {}",
            ours.partition, java.partition
        );
    }
    let spread: std::collections::BTreeSet<i32> = recs.iter().map(|r| r.partition).collect();
    assert!(
        spread.len() >= 3,
        "the six keys are spread over several partitions, or the check proves little: {spread:?}"
    );
}

/// SASL over TLS, with each mechanism the sink has: the login comes from environment variables, TLS is verified against the
/// test's own authority, and a wrong password is the operator's to fix: the messages wait in the outbox (none is a dead letter,
/// none is lost) and go out, in order, once the password is right.
#[test]
fn sasl_over_tls_logs_in_from_the_environment_and_a_wrong_password_waits() {
    let dir = std::env::temp_dir().join(format!("opencap-kafka-pki-{}", std::process::id()));
    let Some(pki) = common::brokers::Pki::make(&dir) else { return };
    let Some(kafka) = Kafka::secure("secure", &pki) else { return };
    let rt = rt();
    for (n, mechanism) in ["scram_sha_256", "scram_sha_512", "plain"].into_iter().enumerate() {
        let topic = format!("opencap-sasl-{n}");
        create_topic(&rt, &kafka.broker, &topic, 1);
        let mut node = Node::prepare(&format!("streams-kafka-{mechanism}"), project(&topic, json!({})), false);
        with_connection(
            &node,
            &format!(
                "{{type: kafka, brokers: ['{}'], tls: true, ca_file: '{}', sasl: {mechanism}, user_env: E2E_KAFKA_USER, password_env: E2E_KAFKA_PASSWORD, timeout_ms: 5000}}",
                kafka.client,
                pki.ca.display()
            ),
        );
        node.set_env("E2E_KAFKA_USER", "alice");
        node.set_env("E2E_KAFKA_PASSWORD", "wrong-password");
        node.start();
        let mut why = String::new();
        until("the connection to say why it waits", 60, || {
            let st = node.http("GET", "/api/v1/streams/_status", "vera", None).1;
            let conn = st["connections"]
                .as_array()
                .and_then(|c| c.iter().find(|c| c["name"] == "bus"))
                .cloned()
                .unwrap_or_default();
            why = conn["last_error"].as_str().unwrap_or_default().to_string();
            conn["connected"] == false && why.starts_with("kafka:")
        });
        eprintln!("{mechanism}: a wrong password is reported as: {why}");
        until("messages waiting in the outbox", 30, || {
            node.http("GET", "/api/v1/north/streams-bus/outbox", "vera", None).1["messages"].as_u64().unwrap_or(0) >= 4
        });
        let dead = node.http("GET", "/api/v1/streams/to-kafka/dead", "vera", None).1;
        assert_eq!(dead["count"], 0, "a refused login is not the message's fault: {dead}");
        assert!(records(&rt, &kafka.broker, &topic).is_empty(), "nothing is produced while the login is refused");
        node.stop();
        // the password is put right: the first life's messages come first, in order, then the second life's own
        node.set_env("E2E_KAFKA_PASSWORD", "alice-secret");
        node.start();
        until("the messages", 90, || records(&rt, &kafka.broker, &topic).iter().filter_map(Rec::n).count() >= 10);
        node.stop();
        let mut values: Vec<i64> = records(&rt, &kafka.broker, &topic).iter().filter_map(Rec::n).collect();
        values.dedup();
        let r = runs(&values);
        assert_eq!(r.len(), 2, "{mechanism}: the first life's messages came first, nothing lost: {values:?}");
        assert!(r[0].len() >= 2, "{mechanism}: the first life made messages while the login was refused: {values:?}");
        for run in &r {
            for w in run.windows(2) {
                assert!(w[1] == w[0] + 1 || (w[0] == 4 && w[1] == 6), "{mechanism}: {values:?}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A short soak and a rate, for the numbers in the decision log (D-564): fifty counters change every 100 ms (about 500 messages a
/// second offered), each its own message, for thirty seconds, keyed by device, in a topic of three partitions.
/// `OPENCAP_SOAK_TAGS=300` for a rate above what the sink can take: the outbox grows and drains afterwards.
/// `cargo test -p opencap-engine --test streams_kafka_e2e soak -- --ignored --nocapture`
#[test]
#[ignore = "a measurement and a soak, not a check of the ordinary run"]
fn soak_counters_for_thirty_seconds() {
    let Some(kafka) = Kafka::find("soak") else { return };
    let rt = rt();
    create_topic(&rt, &kafka.broker, "opencap-soak", 3);
    let tags: Vec<_> = (0..std::env::var("OPENCAP_SOAK_TAGS").ok().and_then(|v| v.parse().ok()).unwrap_or(50))
        .map(|i| json!({"name": format!("T{i:02}"), "address": "COUNTER", "dtype": "int32"}))
        .collect();
    let project = json!({"version": 2, "revision": 1, "name": "soak",
        "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
            "host": "sim", "port": 0, "scan_ms": 100, "min_scan_ms": 100, "tags": tags}]}],
        "streams": [{"id": "soak", "select": {"include": ["Sim/S1/*"]}, "trigger": {"kind": "on_change"},
            "shape": {"kind": "template", "content_type": "json", "template": "{\"t\":\"{{tag}}\",\"n\":{{value}}}"},
            "sink": {"type": "kafka", "connection": "bus", "topic": "opencap-soak", "key": "{{path}}"}}]});
    let mut node = Node::prepare("streams-kafka-soak", project, false);
    with_connection(&node, &format!("{{type: kafka, brokers: ['{}'], timeout_ms: 5000}}", kafka.broker));
    node.start();
    let started = Instant::now();
    let count = || -> i64 {
        rt.block_on(async {
            let client = ClientBuilder::new(vec![kafka.broker.clone()]).build().await.expect("connect");
            let mut n = 0;
            for p in 0..3 {
                let pc =
                    client.partition_client("opencap-soak", p, UnknownTopicHandling::Retry).await.expect("partition");
                n += pc.get_offset(rskafka::client::partition::OffsetAt::Latest).await.expect("offset");
            }
            n
        })
    };
    let mut last = 0;
    for _ in 0..6 {
        std::thread::sleep(Duration::from_secs(5));
        let (n, q) = (
            count(),
            node.http("GET", "/api/v1/north/streams-bus/outbox", "vera", None).1["messages"].as_u64().unwrap_or(0),
        );
        eprintln!(
            "{:>3} s: {n} stored ({} a second), {q} waiting in the outbox",
            started.elapsed().as_secs(),
            (n - last) / 5
        );
        last = n;
    }
    // the stream is paused so that what it made is final, and the outbox is let to drain: then the account must balance exactly
    assert_eq!(node.http("POST", "/api/v1/streams/soak/pause", "ada", None).0, 200);
    until("the outbox to drain", 900, || {
        node.http("GET", "/api/v1/north/streams-bus/outbox", "vera", None).1["messages"].as_u64() == Some(0)
    });
    let m = node.http("GET", "/api/v1/streams/soak/metrics", "vera", None).1;
    node.stop();
    let recs = records(&rt, &kafka.broker, "opencap-soak");
    let mut per_tag: std::collections::BTreeMap<String, Vec<(i32, i64, String)>> = Default::default();
    for r in &recs {
        let v: serde_json::Value = serde_json::from_str(&r.payload).unwrap();
        per_tag.entry(v["t"].as_str().unwrap().to_string()).or_default().push((
            r.partition,
            v["n"].as_i64().unwrap(),
            r.header("idempotency-key").unwrap_or_default().to_string(),
        ));
    }
    // at least once: a record can come twice with the same key (a produce whose answer was lost); a value that comes twice
    // with different keys is the stream's own (after a lag of the tag bus it starts again from the current values)
    let (mut gaps, mut resent, mut repeated) = (0, 0, 0);
    for (tag, ns) in &per_tag {
        assert!(ns.iter().all(|(p, _, _)| *p == ns[0].0), "{tag}: one key, one partition");
        for w in ns.windows(2) {
            assert!(w[1].1 >= w[0].1, "{tag}: a record is out of order: {:?} then {:?}", w[0], w[1]);
            resent += usize::from(w[1].1 == w[0].1 && w[1].2 != w[0].2);
            repeated += usize::from(w[1].1 == w[0].1 && w[1].2 == w[0].2);
            gaps += usize::from(w[1].1 > w[0].1 + 1);
        }
    }
    eprintln!("{repeated} records came twice with the same key (at least once), {resent} values were made twice by the stream after a lag of the tag bus, {gaps} were never made");
    let made = m["published"].as_u64().unwrap();
    eprintln!(
        "the stream put {made} messages into the outbox, {} are stored; {gaps} counter values were never made; metrics: {m}",
        recs.len()
    );
    assert_eq!(made + repeated as u64, recs.len() as u64, "every message the stream queued is stored, once or twice");
    assert_eq!(m["dropped"], 0);
    eprintln!("{} records in 30 s over {} tags, each tag's in order in its partition", recs.len(), per_tag.len());
}
