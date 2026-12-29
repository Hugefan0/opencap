//! The NATS sink of the output streams against a **real** `opentag-engine run` and a real `nats-server` with JetStream.
//!
//! - A stream publishes a simulator counter while the server is killed and the engine is killed: every value is in the
//!   JetStream stream once and in order, a message the stream refuses for its size is a dead letter, and the stream goes on.
//! - A subject no JetStream stream stores gets no answer: the messages wait (they are not dead letters) and are delivered, in
//!   order, when the stream is made.
//! - TLS with a certificate authority of the test's own, and a token from an environment variable; a wrong token waits.
//! - A client certificate, a credentials file (operator mode, with JWTs made here) and an NKey, each right and wrong.
//!
//! The server comes from `nats-server` on `PATH`, `OPENTAG_TEST_NATS_SERVER`, or `OPENTAG_TEST_NATS_URL` with `_STOP` and
//! `_START` (CI: a docker container). Without one the tests skip, saying so (`common/brokers.rs`).

#![cfg(unix)]

use std::time::{Duration, Instant};

use async_nats::jetstream::{self, stream};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use nkeys::KeyPair;
use opentag_testkit::pki::{Authority, Signed};
use serde_json::{json, Value};

mod common;
use common::brokers::{rt, runs, Nats};
use common::{until, Node};

const STREAM: &str = "OPENTAG_E2E";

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
    node.add_yaml(&format!("connections:\n  bus: {line}\n"));
}

#[test]
fn a_stream_publishes_every_message_once_and_in_order_through_an_outage_a_kill_and_a_refused_message() {
    let Some(mut nats) = Nats::find("outage") else { return };
    let rt = rt();
    create_stream(&rt, &nats.url, STREAM, &["opentag.e2e.>"], 300);
    let mut node = Node::prepare("streams-nats", project("opentag.e2e.counter"), false);
    with_connection(&node, &format!("{{type: nats, servers: ['{}'], timeout_ms: 2000}}", nats.url));
    node.start();
    let (works, found) = node.try_connection("bus");
    assert!(works, "{found}");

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
        assert!(run[0] <= 6, "a life of the engine starts at its first counter values: {values:?}");
        for w in run.windows(2) {
            let gap_is_the_refused_five = w[0] == 4 && w[1] == 6;
            assert!(w[1] == w[0] + 1 || gap_is_the_refused_five, "a value is missing or repeated: {values:?}");
        }
    }
    assert!(!values.contains(&5), "the refused value was stored: {values:?}");
    assert_eq!(values.len(), rows.len(), "every stored message is a counter value");
    // every message is on the stream's subject and carries its stable key, which is what makes a resend harmless
    for (subject, id, _) in &rows {
        assert_eq!(subject, "opentag.e2e.counter");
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
        let _ = js.delete_stream("OPENTAG_LATE").await;
    });
    let mut node = Node::prepare("streams-nats-late", project("opentag.late.counter"), false);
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

    create_stream(&rt, &nats.url, "OPENTAG_LATE", &["opentag.late.>"], 300);
    until("the backlog to be delivered", 60, || numbers(&stored(&rt, &nats.url, "OPENTAG_LATE")).len() >= 12);
    node.stop();
    let values = numbers(&stored(&rt, &nats.url, "OPENTAG_LATE"));
    // the stream may start a few scans (200 ms each) after the node is ready on a slow runner, so the first message it sees is
    // not always 1 or 2; a sink that dropped the oldest while the topic was missing would start at 20 or more
    assert!(values[0] <= 6, "the first message made while the stream was missing is the first stored: {values:?}");
    for w in values.windows(2) {
        assert!(w[1] == w[0] + 1 || (w[0] == 4 && w[1] == 6), "order or a message lost: {values:?}");
    }
}

#[test]
fn tls_with_the_tests_own_authority_and_a_token_from_the_environment_a_wrong_token_waits() {
    let dir = std::env::temp_dir().join(format!("opentag-nats-pki-{}", std::process::id()));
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
        let _ = js.delete_stream("OPENTAG_TLS").await;
        js.create_stream(stream::Config {
            name: "OPENTAG_TLS".into(),
            subjects: vec!["opentag.tls.>".into()],
            storage: stream::StorageType::File,
            ..Default::default()
        })
        .await
        .expect("create the stream");
    });
    let count = |rt: &tokio::runtime::Runtime| -> Vec<i64> {
        rt.block_on(async {
            let js = jetstream::new(tls_client().await);
            let mut s = js.get_stream("OPENTAG_TLS").await.expect("stream");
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

    let mut node = Node::prepare("streams-nats-tls", project("opentag.tls.counter"), false);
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
    let (works, why) = node.try_connection("bus");
    assert!(!works && why.to_lowercase().contains("authorization") && !why.contains("wrong-token"), "{why}");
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
    // the backlog of the first life can be any size: a number of messages does not say that the second has sent its own
    until("messages of the second life", 60, || runs(&count(&rt)).len() == 2);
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

#[test]
fn the_test_message_of_the_api_goes_through_the_streams_own_connection_and_subject() {
    let Some(nats) = Nats::find("testmsg") else { return };
    let rt = rt();
    create_stream(&rt, &nats.url, "OPENTAG_TM", &["opentag.tm.>"], -1);
    // an hourly stream: it makes nothing in the time of the test, so what arrives is the test message
    let mut project = project("opentag.tm.{{tag | slug}}");
    project["streams"][0]["trigger"] = json!({"kind": "interval", "every_ms": 3_600_000});
    project["streams"][0]["shape"] = json!({"kind": "template", "content_type": "json", "template": "{\"n\":{{value | json}},\"from\":\"{{stream.id}}\"}"});
    let mut node = Node::prepare("streams-nats-testmsg", project, false);
    with_connection(&node, &format!("{{type: nats, servers: ['{}'], timeout_ms: 2000}}", nats.url));
    node.start();
    // only an admin may send one
    assert_eq!(node.http("POST", "/api/v1/streams/to-nats/test-publish", "vera", None).0, 403);
    until("the stream to run", 30, || {
        node.http("GET", "/api/v1/streams/_status", "vera", None).1["streams"][0]["state"] == "running"
    });
    let (status, body) = node.http("POST", "/api/v1/streams/to-nats/test-publish", "ada", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["topic"], "opentag.tm.n", "{body}");
    until("the test message in the JetStream stream", 30, || stored(&rt, &nats.url, "OPENTAG_TM").len() == 1);
    node.stop();
    let rows = stored(&rt, &nats.url, "OPENTAG_TM");
    assert_eq!(rows[0].0, "opentag.tm.n", "the stream's own subject, made from the live values");
    assert!(rows[0].1.as_deref().is_some_and(|i| i.starts_with("to-nats:")), "{:?}", rows[0]);
    let payload: serde_json::Value = serde_json::from_str(&rows[0].2).unwrap();
    assert_eq!(payload["from"], "to-nats", "{payload}");
    // the audit log has who sent it
    assert!(node.audit_lines().iter().any(|l| l.to_string().contains("test_publish")), "audited");
}

/// A connection to `port` over TLS, with `more` settings, as a line of `node.yaml`.
fn secure(port: u16, ca_file: &str, more: Value) -> String {
    let mut c = json!({"type": "nats", "servers": [format!("tls://127.0.0.1:{port}")], "ca_file": ca_file,
                       "timeout_ms": 3000});
    c.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    c.as_object_mut().unwrap().retain(|_, value| !value.is_null());
    c.to_string()
}

fn node_with(name: &str, connections: &[(&str, String)]) -> Node {
    let node = Node::prepare(name, json!({"version": 2, "revision": 1, "name": "secure-nats", "channels": []}), false);
    let lines: String = connections.iter().map(|(name, c)| format!("  {name}: {c}\n")).collect();
    node.add_yaml(&format!("connections:\n{lines}"));
    node
}

fn tls_server(name: &str, own: &Signed, more: &[&str]) -> Option<Nats> {
    let tls = ["--tls", "--tlscert", &own.certificate, "--tlskey", &own.private_key];
    Nats::find_with(name, &[&tls[..], more].concat())
}

#[test]
fn a_server_that_wants_a_certificate_and_every_way_in_which_the_two_do_not_know_each_other() {
    let (ca, other) = (Authority::new(), Authority::new());
    let wants_one = ["--tlsverify", "--tlscacert", &ca.ca_file];
    let Some(nats) = tls_server("mtls", &ca.sign("server"), &wants_one) else { return };
    let elsewhere = tls_server("elsewhere", &ca.sign_for("elsewhere", &["nats.example"]), &[]).unwrap();
    let old = tls_server("old", &ca.sign_expired("old-server", &["127.0.0.1", "localhost"]), &[]).unwrap();
    let own = |signed: Signed| json!({"certificate": signed.certificate, "private_key": signed.private_key});
    let trusting = json!({"ca_file": null, "trust_server_certificate": true});
    let mut node = node_with(
        "nats-mtls",
        &[
            ("right", secure(nats.port, &ca.ca_file, own(ca.sign("line")))),
            ("wrong-ca", secure(nats.port, &other.ca_file, own(ca.sign("line-2")))),
            ("no-certificate", secure(nats.port, &ca.ca_file, json!({}))),
            ("stranger", secure(nats.port, &ca.ca_file, own(other.sign("stranger")))),
            ("expired", secure(nats.port, &ca.ca_file, own(ca.sign_expired("expired", &["127.0.0.1", "localhost"])))),
            ("wrong-host", secure(elsewhere.port, &ca.ca_file, json!({}))),
            ("old-server", secure(old.port, &ca.ca_file, json!({}))),
            ("trusting", secure(old.port, "", trusting)),
        ],
    );
    node.start();
    for name in ["right", "trusting"] {
        let (works, why) = node.try_connection(name);
        assert!(works, "{name}: {why}");
    }
    for (name, says) in [
        ("wrong-ca", "UnknownIssuer"),
        ("no-certificate", "set certificate and private_key"),
        ("stranger", "does not accept the certificate"),
        ("expired", "does not accept the certificate"),
        ("wrong-host", "not valid for name"),
        ("old-server", "certificate expired"),
    ] {
        let (works, why) = node.try_connection(name);
        // the reason of a server that closes at once can be lost on the way
        let lost = ["no-certificate", "stranger", "expired"].contains(&name)
            && why.contains("the server ended the connection: it may want a certificate");
        assert!(!works && (why.contains(says) || lost), "{name}: {why}");
    }
}

/// A JWT of the NATS account system: `of` is who it is about, `signer` who vouches for it.
fn nats_jwt(kind: &str, of: &KeyPair, signer: &KeyPair, mut claims: Value) -> String {
    claims["type"] = kind.into();
    claims["version"] = 2.into();
    let body = json!({"jti": format!("{kind}-{}", of.public_key()), "iat": 1_760_000_000, "iss": signer.public_key(),
                      "name": kind, "sub": of.public_key(), "nats": claims});
    let part = |v: Value| URL_SAFE_NO_PAD.encode(v.to_string());
    let signed = format!("{}.{}", part(json!({"typ": "JWT", "alg": "ed25519-nkey"})), part(body));
    let signature = URL_SAFE_NO_PAD.encode(signer.sign(signed.as_bytes()).unwrap());
    format!("{signed}.{signature}")
}

fn creds(jwt: &str, user: &KeyPair) -> String {
    format!(
        "-----BEGIN NATS USER JWT-----\n{jwt}\n------END NATS USER JWT------\n\n\
         -----BEGIN USER NKEY SEED-----\n{}\n------END USER NKEY SEED------\n",
        user.seed().unwrap()
    )
}

#[test]
fn a_stream_logs_in_with_a_credentials_file_and_a_user_of_another_account_waits() {
    let ca = Authority::new();
    let dir = std::env::temp_dir().join(format!("opentag-nats-creds-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, text: String| {
        let path = dir.join(name).display().to_string();
        std::fs::write(&path, text).unwrap();
        path
    };
    let (operator, system, account, user) =
        (KeyPair::new_operator(), KeyPair::new_account(), KeyPair::new_account(), KeyPair::new_user());
    let unlimited = json!({"limits": {"subs": -1, "data": -1, "payload": -1, "imports": -1, "exports": -1,
        "wildcards": true, "conn": -1, "leaf": -1, "mem_storage": -1, "disk_storage": -1, "streams": -1, "consumer": -1}});
    let of_account = |a: &KeyPair, claims: Value| nats_jwt("account", a, &operator, claims);
    let plain = json!({"limits": {"subs": -1, "data": -1, "payload": -1, "imports": -1, "exports": -1,
        "wildcards": true, "conn": -1, "leaf": -1}});
    let conf = write(
        "server.conf",
        format!(
            "operator: \"{}\"\nsystem_account: {}\nresolver: MEMORY\nresolver_preload: {{\n  {}: \"{}\"\n  {}: \"{}\"\n}}\n",
            nats_jwt("operator", &operator, &operator, json!({})),
            system.public_key(),
            system.public_key(),
            of_account(&system, plain),
            account.public_key(),
            of_account(&account, unlimited),
        ),
    );
    let of_user = |signer: &KeyPair| {
        nats_jwt("user", &user, signer, json!({"pub": {}, "sub": {}, "subs": -1, "data": -1, "payload": -1}))
    };
    let right = write("right.creds", creds(&of_user(&account), &user));
    let stranger = write("stranger.creds", creds(&of_user(&KeyPair::new_account()), &user));
    let stolen = write("stolen.creds", creds(&of_user(&account), &KeyPair::new_user()));
    let Some(nats) = tls_server("creds", &ca.sign("server"), &["-c", &conf]) else { return };

    let rt = rt();
    let client = || async {
        let options = async_nats::ConnectOptions::with_credentials_file(&right).await.unwrap();
        let options = options.require_tls(true).add_root_certificates(ca.ca_file.clone().into());
        jetstream::new(options.connect(format!("tls://127.0.0.1:{}", nats.port)).await.expect("connect"))
    };
    rt.block_on(async {
        let config = stream::Config {
            name: "OPENTAG_CREDS".into(),
            subjects: vec!["opentag.creds.>".into()],
            ..Default::default()
        };
        client().await.create_stream(config).await.expect("create the stream");
    });
    let with = |file: &str| secure(nats.port, &ca.ca_file, json!({"auth": "creds_file", "creds_file": file}));
    let mut node = Node::prepare("streams-nats-creds", project("opentag.creds.counter"), false);
    node.add_yaml(&format!(
        "connections:\n  bus: {}\n  stranger: {}\n  stolen: {}\n",
        with(&right),
        with(&stranger),
        with(&stolen)
    ));
    node.start();
    let (works, why) = node.try_connection("bus");
    assert!(works, "{why}");
    until("messages in the JetStream stream", 30, || {
        rt.block_on(async {
            let mut s = client().await.get_stream("OPENTAG_CREDS").await.expect("stream");
            s.info().await.expect("info").state.messages >= 3
        })
    });
    let seed = user.seed().unwrap();
    for name in ["stranger", "stolen"] {
        let (works, why) = node.try_connection(name);
        assert!(!works && why.to_lowercase().contains("authorization") && !why.contains(&seed), "{name}: {why}");
    }
    // the file is read and named, and what is in it is nowhere
    let shown = node.http("GET", "/api/v1/connections/bus", "ada", None).1.to_string();
    assert!(shown.contains("right.creds") && !shown.contains(&seed) && !shown.contains("eyJ"), "{shown}");
    let log = node.log();
    assert!(!log.contains(&seed) && !log.contains(&of_user(&account)), "neither the seed nor the JWT is in the log");
    node.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_nkey_signs_in_and_its_seed_is_shown_nowhere() {
    let ca = Authority::new();
    let (user, other) = (KeyPair::new_user(), KeyPair::new_user());
    let conf = std::env::temp_dir().join(format!("opentag-nats-nkey-{}.conf", std::process::id()));
    std::fs::write(&conf, format!("authorization {{ users = [ {{ nkey: {} }} ] }}\n", user.public_key())).unwrap();
    let conf_file = conf.display().to_string();
    let Some(nats) = tls_server("nkey", &ca.sign("server"), &["-c", &conf_file]) else { return };
    let with = |variable: &str| secure(nats.port, &ca.ca_file, json!({"auth": "nkey_env", "nkey_env": variable}));
    let names = ["E2E_NKEY", "E2E_OTHER_NKEY", "E2E_NO_NKEY"];
    let mut node =
        node_with("nats-nkey", &[("right", with(names[0])), ("other", with(names[1])), ("nonsense", with(names[2]))]);
    node.set_env(names[0], &user.seed().unwrap());
    node.set_env(names[1], &other.seed().unwrap());
    node.set_env(names[2], "SUNOTASEEDATALL");
    node.start();
    let (works, why) = node.try_connection("right");
    assert!(works, "{why}");
    let (works, why) = node.try_connection("other");
    assert!(!works && why.to_lowercase().contains("authorization"), "{why}");
    let (works, why) = node.try_connection("nonsense");
    assert!(!works && why.contains("the value of E2E_NO_NKEY is not the seed of an NKey"), "{why}");
    let log = node.log();
    for seed in [user.seed().unwrap(), other.seed().unwrap(), "SUNOTASEEDATALL".into()] {
        assert!(!log.contains(&seed) && !why.contains(&seed), "a seed is shown");
    }
    node.stop();
    let _ = std::fs::remove_file(conf);
}

/// A short soak and a rate, for the numbers in the decision log (D-564): fifty counters change every 100 ms (about 500 messages a
/// second offered), each its own message, for thirty seconds. Every tag's messages must be there in order, whatever the rate.
/// `OPENTAG_SOAK_TAGS=300` for a rate above what the sink can take: the outbox grows and drains afterwards.
/// `cargo test -p opentag-engine --test streams_nats_e2e soak -- --ignored --nocapture`
#[test]
#[ignore = "a measurement and a soak, not a check of the ordinary run"]
fn soak_counters_for_thirty_seconds() {
    let Some(nats) = Nats::find("soak") else { return };
    let rt = rt();
    create_stream(&rt, &nats.url, "OPENTAG_SOAK", &["opentag.soak.>"], -1);
    let tags: Vec<_> = (0..std::env::var("OPENTAG_SOAK_TAGS").ok().and_then(|v| v.parse().ok()).unwrap_or(50))
        .map(|i| json!({"name": format!("T{i:02}"), "address": "COUNTER", "dtype": "int32"}))
        .collect();
    let project = json!({"version": 2, "revision": 1, "name": "soak",
        "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
            "host": "sim", "port": 0, "scan_ms": 100, "min_scan_ms": 100, "tags": tags}]}],
        "streams": [{"id": "soak", "select": {"include": ["Sim/S1/*"]}, "trigger": {"kind": "on_change"},
            "shape": {"kind": "template", "content_type": "json", "template": "{\"t\":\"{{tag}}\",\"n\":{{value}}}"},
            "sink": {"type": "nats", "connection": "bus", "subject": "opentag.soak.{{tag | lower}}"}}]});
    let mut node = Node::prepare("streams-nats-soak", project, false);
    with_connection(&node, &format!("{{type: nats, servers: ['{}'], timeout_ms: 2000}}", nats.url));
    node.start();
    let started = Instant::now();
    let count = || -> u64 {
        rt.block_on(async {
            let js = jetstream::new(async_nats::connect(&nats.url).await.expect("connect"));
            js.get_stream("OPENTAG_SOAK").await.expect("stream").info().await.expect("info").state.messages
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
    let rows = stored(&rt, &nats.url, "OPENTAG_SOAK");
    let mut per_tag: std::collections::BTreeMap<String, Vec<(i64, String)>> = Default::default();
    for (_, id, p) in &rows {
        let v: serde_json::Value = serde_json::from_str(p).unwrap();
        per_tag
            .entry(v["t"].as_str().unwrap().to_string())
            .or_default()
            .push((v["n"].as_i64().unwrap(), id.clone().unwrap_or_default()));
    }
    // a value that comes twice is the stream's own doing when the two messages have different keys (after a lag of the tag bus
    // the stream starts again from the current values, RFC 0006 section 4); the same key twice would be the sink's
    let (mut gaps, mut resent) = (0, 0);
    for (tag, ns) in &per_tag {
        for w in ns.windows(2) {
            assert!(w[1].0 >= w[0].0, "{tag}: a message is out of order: {:?} then {:?}", w[0], w[1]);
            assert!(w[1].0 > w[0].0 || w[1].1 != w[0].1, "{tag}: the server stored one message twice: {:?}", w[0]);
            resent += usize::from(w[1].0 == w[0].0);
            gaps += usize::from(w[1].0 > w[0].0 + 1);
        }
    }
    eprintln!("{resent} values were made twice by the stream after a lag of the tag bus (different keys), {gaps} were never made");
    // the sink's own account: what the stream made is in the JetStream stream, once each
    let made = m["published"].as_u64().unwrap();
    eprintln!(
        "the stream put {made} messages into the outbox, {} are stored; {gaps} counter values were never made; metrics: {m}",
        rows.len()
    );
    assert_eq!(made, rows.len() as u64, "every message the stream queued is stored once");
    assert_eq!(m["dropped"], 0);
    eprintln!("{} messages in 30 s over {} tags, every tag's in order", rows.len(), per_tag.len());
}
