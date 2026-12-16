//! The Kafka sink of the output streams (RFC 0006 §6): one record per stream message, produced with `acks=all`.
//!
//! Delivery, with the outbox in front of it:
//!
//! - A message leaves the outbox only after the brokers **acknowledged** its produce request. The client is `rskafka`, which
//!   asks for `acks=-1` (all in-sync replicas) and returns once the partition leader has the answer (D-560).
//! - Each message is produced and acknowledged before the next one is taken, so a partition receives its messages in the
//!   outbox's order, and a failure at message *n* leaves *n* at the head of the outbox with everything before it acknowledged.
//!   (A request per message is the price; the HTTP sink has the same shape. Batching is not done.)
//! - The partition is chosen here: the hash of the record key (Java's `murmur2`, as Kafka's own producer does it) modulo the
//!   topic's partition count, so the records of one key stay in one partition, in order, and agree with other producers. A
//!   message without a key goes to the first partition: the stream stays in order, which a null key's spreading would not.
//! - **What waits** (the message stays at the head of the outbox and is tried again with the stream's backoff): a broker that
//!   is away, a timeout, a refused login (SASL), a refused TLS handshake, a topic that does not exist, a user that may not
//!   write to it, a partition without a leader, too few in-sync replicas. A wrong password, a missing topic and a missing ACL
//!   are the operator's to fix, and the message is not at fault: turning the backlog into dead letters would lose data
//!   (the HTTP sink treats 401 and 403 the same way, D-439, and the SQL sinks a missing table, D-560).
//! - **What is rejected for good** (a dead letter, and the stream goes on): a record the broker says is too large, corrupt or
//!   invalid, a topic name that is not one, a timestamp the topic refuses.
//! - The sink creates no topic. TLS is rustls with ring, verified against `ca_file` or the system's authorities; SASL PLAIN,
//!   SCRAM-SHA-256 and SCRAM-SHA-512 take the user and the password from environment variables, read at each connect.
//! - Delivery is **at least once**: a request whose answer was lost is sent again (rskafka has no idempotent producer). Every
//!   record carries the header `idempotency-key`, the same at every retry, for a consumer that wants to drop repeats.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use opencap_core::config::streams::{kafka_topic_ok, ConnectionCfg, KafkaSasl, SinkSpec};
use rskafka::client::error::{Error as KafkaError, ProtocolError};
use rskafka::client::partition::{Compression, PartitionClient, UnknownTopicHandling};
use rskafka::client::{Client, ClientBuilder, Credentials, SaslConfig};
use rskafka::record::Record;
use rskafka::BackoffConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use tokio::runtime::Handle;

use crate::streams_out::{Item, SendError, Sender};

#[derive(Default)]
struct State {
    client: Option<Arc<Client>>,
    /// The partitions of each topic the brokers have told us about, in order.
    topics: HashMap<String, Vec<i32>>,
    /// One client per partition: a connection to the partition's leader.
    clients: HashMap<(String, i32), Arc<PartitionClient>>,
}

pub struct KafkaSender {
    handle: Handle,
    brokers: Vec<String>,
    tls: bool,
    ca_file: Option<String>,
    sasl: KafkaSasl,
    user_env: Option<String>,
    password_env: Option<String>,
    timeout: Duration,
    sinks: Arc<RwLock<HashMap<String, SinkSpec>>>,
    state: tokio::sync::Mutex<State>,
}

impl KafkaSender {
    /// Call from inside the runtime: the sender keeps its handle to drive the client from the drain's blocking threads.
    pub fn new(cfg: &ConnectionCfg, sinks: Arc<RwLock<HashMap<String, SinkSpec>>>) -> Option<KafkaSender> {
        let ConnectionCfg::Kafka { brokers, tls, ca_file, sasl, user_env, password_env, timeout_ms } = cfg else {
            return None;
        };
        // the node's TLS provider (the MQTT link and the other sinks install it too)
        let _ = rustls::crypto::ring::default_provider().install_default();
        Some(KafkaSender {
            handle: Handle::try_current().ok()?,
            brokers: brokers.iter().map(|b| with_port(b)).collect(),
            tls: *tls,
            ca_file: ca_file.clone(),
            sasl: *sasl,
            user_env: user_env.clone(),
            password_env: password_env.clone(),
            timeout: Duration::from_millis(u64::try_from(*timeout_ms).unwrap_or(10_000)),
            sinks,
            state: tokio::sync::Mutex::new(State::default()),
        })
    }

    fn variable(name: &Option<String>) -> Result<String, SendError> {
        let n = name.as_deref().unwrap_or_default();
        std::env::var(n)
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| SendError::Retry(format!("the environment variable {n} is not set")))
    }

    async fn connect(&self) -> Result<Client, SendError> {
        let credentials = || -> Result<Credentials, SendError> {
            Ok(Credentials::new(Self::variable(&self.user_env)?, Self::variable(&self.password_env)?))
        };
        let sasl = match self.sasl {
            KafkaSasl::None => None,
            KafkaSasl::Plain => Some(SaslConfig::Plain(credentials()?)),
            KafkaSasl::ScramSha256 => Some(SaslConfig::ScramSha256(credentials()?)),
            KafkaSasl::ScramSha512 => Some(SaslConfig::ScramSha512(credentials()?)),
        };
        let mut b = ClientBuilder::new(self.brokers.clone()).client_id("opencap").backoff_config(self.backoff());
        if self.tls {
            b = b.tls_config(tls_config(self.ca_file.as_deref()).map_err(SendError::Retry)?);
        }
        if let Some(sasl) = sasl {
            b = b.sasl_config(sasl);
        }
        match tokio::time::timeout(self.timeout, b.build()).await {
            Ok(Ok(c)) => Ok(c),
            Ok(Err(e)) => Err(classify(&e, &format!("cannot connect to {}", self.brokers.join(", ")))),
            Err(_) => Err(SendError::Retry(format!("kafka: no connection to {} in time", self.brokers.join(", ")))),
        }
    }

    /// rskafka retries a request that fails with a broken connection or a moving leader by itself (a leader election
    /// takes a moment, and the retry costs the message nothing). The deadline hands what is still wrong to the drain's own
    /// backoff after a few seconds, which also reports it in the connection's status.
    fn backoff(&self) -> BackoffConfig {
        BackoffConfig {
            init_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(1),
            base: 2.0,
            deadline: Some(self.timeout.min(Duration::from_secs(3))),
        }
    }

    /// Produce one record. The state (connection, partition lists) is kept between messages and dropped when something
    /// went wrong, so the next attempt starts from the brokers' metadata again.
    async fn produce(&self, item: &Item, topic: &str) -> Result<(), SendError> {
        let mut st = self.state.lock().await;
        let r = self.produce_on(&mut st, item, topic).await;
        if matches!(r, Err(SendError::Retry(_))) {
            *st = State::default();
        }
        r
    }

    async fn produce_on(&self, st: &mut State, item: &Item, topic: &str) -> Result<(), SendError> {
        if st.client.is_none() {
            st.client = Some(Arc::new(self.connect().await?));
        }
        let client = st.client.clone().expect("a client");
        let partitions = match st.topics.get(topic) {
            Some(p) => p.clone(),
            None => {
                // the metadata of every topic is asked for once, and again when a topic is not in it
                let listed = tokio::time::timeout(self.timeout, client.list_topics())
                    .await
                    .map_err(|_| {
                        SendError::Retry("kafka: the brokers did not answer the metadata request in time".into())
                    })?
                    .map_err(|e| classify(&e, "cannot read the topics"))?;
                for t in listed {
                    st.topics.insert(t.name, t.partitions.into_iter().collect());
                }
                match st.topics.get(topic) {
                    Some(p) if !p.is_empty() => p.clone(),
                    _ => {
                        return Err(SendError::Retry(format!(
                            "kafka: the topic {topic:?} does not exist on {} (create it; the sink creates none); the message waits",
                            self.brokers.join(", ")
                        )))
                    }
                }
            }
        };
        let record_key = item.env.record_key.as_deref();
        let partition = partition_for(record_key, &partitions);
        let pc = match st.clients.get(&(topic.to_string(), partition)) {
            Some(c) => c.clone(),
            None => {
                let c = tokio::time::timeout(
                    self.timeout,
                    client.partition_client(topic.to_string(), partition, UnknownTopicHandling::Error),
                )
                .await
                .map_err(|_| SendError::Retry("kafka: no connection to the partition's leader in time".into()))?
                .map_err(|e| classify(&e, &format!("cannot reach partition {partition} of {topic:?}")))?;
                let c = Arc::new(c);
                st.clients.insert((topic.to_string(), partition), c.clone());
                c
            }
        };
        let record = record_of(item, record_key);
        let what = format!("cannot produce to {topic:?} partition {partition}");
        match tokio::time::timeout(
            self.timeout + Duration::from_secs(1),
            pc.produce(vec![record], Compression::NoCompression),
        )
        .await
        {
            Ok(Ok(_offsets)) => Ok(()),
            Ok(Err(e)) => {
                let r = classify(&e, &what);
                if matches!(&e, KafkaError::ServerError { protocol_error: ProtocolError::UnknownTopicOrPartition, .. })
                {
                    // the topic was deleted (or never was): look at the metadata again next time
                    st.topics.remove(topic);
                }
                Err(r)
            }
            Err(_) => Err(SendError::Retry(format!("kafka: {what}: no acknowledgement in time"))),
        }
    }
}

/// `host` -> `host:9092`, `host:port` as it is.
fn with_port(b: &str) -> String {
    let has_port = match b.strip_prefix('[') {
        Some(rest) => rest.contains("]:"),
        None => b.contains(':'),
    };
    if has_port {
        b.to_string()
    } else {
        format!("{b}:9092")
    }
}

/// rustls with the CA file's authorities, or the system's.
fn tls_config(ca_file: Option<&str>) -> Result<Arc<rustls::ClientConfig>, String> {
    let mut roots = rustls::RootCertStore::empty();
    match ca_file {
        Some(path) => {
            for cert in CertificateDer::pem_file_iter(path).map_err(|e| format!("ca_file {path}: {e}"))? {
                let cert = cert.map_err(|e| format!("ca_file {path}: {e}"))?;
                roots.add(cert).map_err(|e| format!("ca_file {path}: {e}"))?;
            }
        }
        None => {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        }
    }
    if roots.is_empty() {
        return Err("kafka: no certificate authority to verify the brokers with".into());
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Java's `Utils.murmur2`, the hash behind Kafka's default partitioner.
pub fn murmur2(data: &[u8]) -> i32 {
    const M: i32 = 0x5bd1_e995;
    const R: u32 = 24;
    let len = data.len();
    let mut h: i32 = (0x9747_b28c_u32 as i32) ^ (len as i32);
    for chunk in data.chunks_exact(4) {
        let mut k = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        k = k.wrapping_mul(M);
        k ^= ((k as u32) >> R) as i32;
        k = k.wrapping_mul(M);
        h = h.wrapping_mul(M);
        h ^= k;
    }
    let tail = &data[len & !3..];
    if tail.len() >= 3 {
        h ^= i32::from(tail[2]) << 16;
    }
    if tail.len() >= 2 {
        h ^= i32::from(tail[1]) << 8;
    }
    if !tail.is_empty() {
        h ^= i32::from(tail[0]);
        h = h.wrapping_mul(M);
    }
    h ^= ((h as u32) >> 13) as i32;
    h = h.wrapping_mul(M);
    h ^= ((h as u32) >> 15) as i32;
    h
}

/// The partition of a record: `toPositive(murmur2(key)) % count` over the topic's partitions, as Kafka's producer
/// does; no key, the first partition.
pub fn partition_for(key: Option<&str>, partitions: &[i32]) -> i32 {
    match (key, partitions.len()) {
        (Some(k), n) if n > 0 => partitions[(murmur2(k.as_bytes()) & 0x7fff_ffff) as usize % n],
        _ => partitions.first().copied().unwrap_or(0),
    }
}

/// The record of a message: its payload, the record key, its own headers and the two the sink adds.
fn record_of(item: &Item, key: Option<&str>) -> Record {
    let mut headers: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (k, v) in &item.env.headers {
        if !k.is_empty() {
            headers.insert(k.clone(), v.clone().into_bytes());
        }
    }
    if let Some(ct) = &item.env.content_type {
        headers.insert("content-type".into(), ct.clone().into_bytes());
    }
    headers.insert("idempotency-key".into(), item.key.clone().into_bytes());
    Record {
        key: key.map(|k| k.as_bytes().to_vec()),
        value: Some(item.payload.clone()),
        headers,
        timestamp: DateTime::parse_from_rfc3339(&item.env.at).map_or_else(|_| Utc::now(), |t| t.with_timezone(&Utc)),
    }
}

/// What the brokers' answer means for the message: the errors about the record are dead letters; everything else, the
/// login, the topic, the leader, the network, waits.
fn classify(e: &KafkaError, what: &str) -> SendError {
    let why = format!("kafka: {what}: {}", detail(e));
    match e {
        KafkaError::ServerError { protocol_error, .. } if refuses_record(protocol_error) => SendError::Reject(why),
        _ => SendError::Retry(why),
    }
}

/// The error and what is behind it (the client's errors say only "connection error" at the top).
fn detail(e: &KafkaError) -> String {
    let mut out = e.to_string();
    let mut cur = std::error::Error::source(e);
    while let Some(c) = cur {
        let t = c.to_string();
        if !out.contains(&t) {
            out.push_str(": ");
            out.push_str(&t);
        }
        cur = c.source();
    }
    out
}

/// The protocol errors that are about the record and not about the cluster, the login or the topic: it is too large,
/// corrupt or invalid, or the topic's timestamp rules refuse it.
pub fn refuses_record(e: &ProtocolError) -> bool {
    matches!(
        e,
        ProtocolError::MessageTooLarge
            | ProtocolError::RecordListTooLarge
            | ProtocolError::InvalidRecord
            | ProtocolError::CorruptMessage
            | ProtocolError::InvalidTopicException
            | ProtocolError::UnsupportedForMessageFormat
            | ProtocolError::InvalidTimestamp
    )
}

impl Sender for KafkaSender {
    fn send(&self, item: &Item) -> Result<(), SendError> {
        let sink = self.sinks.read().unwrap_or_else(|e| e.into_inner()).get(&item.env.stream).cloned();
        let Some(SinkSpec::Kafka { .. }) = sink else {
            return Err(SendError::Reject(format!(
                "the stream {:?} is not part of the project any more",
                item.env.stream
            )));
        };
        // checked when the topic was rendered; a row from an older version is not trusted
        if !kafka_topic_ok(&item.target) {
            return Err(SendError::Reject(format!("not a Kafka topic name: {:?}", item.target)));
        }
        let all = self.timeout * 4;
        self.handle
            .block_on(async { tokio::time::timeout(all, self.produce(item, &item.target)).await })
            .unwrap_or_else(|_| Err(SendError::Retry("kafka: the produce did not finish in time".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams_out::Envelope;

    fn env() -> Envelope {
        Envelope { stream: "s".into(), at: "2026-12-01T10:00:00.250Z".into(), dead_max: 10, ..Default::default() }
    }

    fn item(env: Envelope) -> Item {
        Item { id: 7, target: "plant-a".into(), env, payload: b"{\"v\":1}".to_vec(), key: "s:node:7".into() }
    }

    /// The vectors of Kafka's own `UtilsTest.testMurmur2`.
    #[test]
    fn murmur2_is_javas() {
        for (input, want) in [
            (&b"21"[..], -973_932_308),
            (b"foobar", -790_332_482),
            (b"a-little-bit-long-string", -985_981_536),
            (b"a-little-bit-longer-string", -1_486_304_829),
            (b"lkjh234lh9fiuh90y23oiuhsafujhadof229phr9h19h89h8", -58_897_971),
            (b"abc", 479_470_107),
        ] {
            assert_eq!(murmur2(input), want, "{}", String::from_utf8_lossy(input));
        }
    }

    #[test]
    fn a_key_picks_its_partition_as_kafkas_producer_does() {
        // toPositive(murmur2(key)) % count, worked out from the hashes of Kafka's own test: "21" is 1173551340, "foobar"
        // 1357151166 and "abc" 479470107 once the sign bit is cleared
        let parts: Vec<i32> = (0..8).collect();
        assert_eq!(partition_for(Some("21"), &parts), 4);
        assert_eq!(partition_for(Some("foobar"), &parts), 6);
        assert_eq!(partition_for(Some("abc"), &parts), 3);
        assert_eq!(partition_for(Some("abc"), &parts[..5]), 2);
        assert_eq!(partition_for(Some("abc"), &parts[..7]), 4);
        let parts = [0, 1, 2, 3, 4, 5];
        // the same key, the same partition, every time; another count, another partition
        assert_eq!(partition_for(Some("Plant A/PLC1"), &parts), partition_for(Some("Plant A/PLC1"), &parts));
        // no key: the first partition, so the stream stays in order
        assert_eq!(partition_for(None, &parts), 0);
        assert_eq!(partition_for(None, &[]), 0);
        assert_eq!(partition_for(Some("x"), &[7]), 7);
        // partitions are the topic's own numbers, not positions
        assert!([10, 11].contains(&partition_for(Some("x"), &[10, 11])));
    }

    #[test]
    fn a_record_carries_the_payload_the_key_the_time_and_the_two_headers_of_the_sink() {
        let mut e = env();
        e.content_type = Some("application/json".into());
        e.headers = vec![("x-site".into(), "plant-a".into()), ("idempotency-key".into(), "forged".into())];
        let r = record_of(&item(e), Some("Plant A/PLC1"));
        assert_eq!(r.key.as_deref(), Some(&b"Plant A/PLC1"[..]));
        assert_eq!(r.value.as_deref(), Some(&b"{\"v\":1}"[..]));
        assert_eq!(r.headers["content-type"], b"application/json");
        assert_eq!(r.headers["idempotency-key"], b"s:node:7", "a message cannot set the key the sink sets");
        assert_eq!(r.headers["x-site"], b"plant-a");
        assert_eq!(r.timestamp.to_rfc3339(), "2026-12-01T10:00:00.250+00:00");
        // no key, no time that parses: the record has none, and the time is now
        let mut e = env();
        e.at = "yesterday".into();
        let r = record_of(&item(e), None);
        assert!(r.key.is_none() && (Utc::now() - r.timestamp).num_seconds().abs() < 5);
    }

    #[test]
    fn a_broker_without_a_port_gets_9092() {
        assert_eq!(with_port("kafka.example"), "kafka.example:9092");
        assert_eq!(with_port("kafka.example:9093"), "kafka.example:9093");
        assert_eq!(with_port("[::1]"), "[::1]:9092");
        assert_eq!(with_port("[::1]:9093"), "[::1]:9093");
    }

    #[test]
    fn what_the_brokers_say_about_the_record_and_what_about_themselves() {
        for refused in [
            ProtocolError::MessageTooLarge,
            ProtocolError::RecordListTooLarge,
            ProtocolError::InvalidRecord,
            ProtocolError::CorruptMessage,
            ProtocolError::InvalidTopicException,
            ProtocolError::UnsupportedForMessageFormat,
            ProtocolError::InvalidTimestamp,
        ] {
            assert!(refuses_record(&refused), "{refused:?}");
        }
        // a topic that does not exist, a login or an ACL that is wrong, a leader that moved, brokers that are short of
        // replicas: all of them are the cluster's or the operator's, and the message waits
        for waits in [
            ProtocolError::UnknownTopicOrPartition,
            ProtocolError::TopicAuthorizationFailed,
            ProtocolError::ClusterAuthorizationFailed,
            ProtocolError::SaslAuthenticationFailed,
            ProtocolError::UnsupportedSaslMechanism,
            ProtocolError::IllegalSaslState,
            ProtocolError::LeaderNotAvailable,
            ProtocolError::NotLeaderOrFollower,
            ProtocolError::NotEnoughReplicas,
            ProtocolError::NotEnoughReplicasAfterAppend,
            ProtocolError::RequestTimedOut,
            ProtocolError::NetworkException,
            ProtocolError::KafkaStorageError,
            ProtocolError::UnsupportedVersion,
            ProtocolError::InvalidRequest,
            ProtocolError::UnknownServerError,
            ProtocolError::Unknown(12345),
        ] {
            assert!(!refuses_record(&waits), "{waits:?}");
        }
        let e = KafkaError::ServerError {
            protocol_error: ProtocolError::MessageTooLarge,
            error_message: None,
            request: rskafka::client::error::RequestContext::Topic("t".into()),
            response: None,
            is_virtual: false,
        };
        assert!(matches!(classify(&e, "x"), SendError::Reject(m) if m.contains("MessageTooLarge")));
        assert!(matches!(classify(&KafkaError::Timeout, "x"), SendError::Retry(_)));
        let e = KafkaError::ServerError {
            protocol_error: ProtocolError::TopicAuthorizationFailed,
            error_message: None,
            request: rskafka::client::error::RequestContext::Topic("t".into()),
            response: None,
            is_virtual: false,
        };
        assert!(matches!(classify(&e, "x"), SendError::Retry(_)));
    }

    #[test]
    fn a_stream_that_is_not_in_the_project_any_more_and_a_bad_topic_are_dead_letters() {
        let cfg: ConnectionCfg =
            serde_json::from_value(serde_json::json!({"type": "kafka", "brokers": ["127.0.0.1:1"]})).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _guard = rt.enter();
        let sinks = Arc::new(RwLock::new(HashMap::from([(
            "s".to_string(),
            serde_json::from_value::<SinkSpec>(serde_json::json!({"type": "kafka", "connection": "c", "topic": "t"}))
                .unwrap(),
        )])));
        let sender = KafkaSender::new(&cfg, sinks).unwrap();
        let mut gone = item(env());
        gone.env.stream = "gone".into();
        assert!(matches!(sender.send(&gone), Err(SendError::Reject(m)) if m.contains("not part of the project")));
        for topic in ["a/b", "a b", "", "..", &"x".repeat(250)] {
            let mut bad = item(env());
            bad.target = topic.into();
            assert!(matches!(sender.send(&bad), Err(SendError::Reject(_))), "{topic:?}");
        }
    }

    #[test]
    fn brokers_that_are_away_are_a_retry_and_a_missing_login_variable_is_too() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let _guard = rt.enter();
        let sinks = Arc::new(RwLock::new(HashMap::from([(
            "s".to_string(),
            serde_json::from_value::<SinkSpec>(serde_json::json!({"type": "kafka", "connection": "c", "topic": "t"}))
                .unwrap(),
        )])));
        let cfg: ConnectionCfg = serde_json::from_value(
            serde_json::json!({"type": "kafka", "brokers": [format!("127.0.0.1:{port}")], "timeout_ms": 500}),
        )
        .unwrap();
        let e = KafkaSender::new(&cfg, sinks.clone()).unwrap().send(&item(env())).unwrap_err();
        assert!(matches!(&e, SendError::Retry(m) if m.contains("kafka")), "{e:?}");
        let cfg: ConnectionCfg =
            serde_json::from_value(serde_json::json!({"type": "kafka", "brokers": ["127.0.0.1:1"],
            "tls": true, "sasl": "scram_sha_256", "user_env": "OPENCAP_TEST_NO_SUCH_KAFKA_USER",
            "password_env": "OPENCAP_TEST_NO_SUCH_KAFKA_PASSWORD", "timeout_ms": 500}))
            .unwrap();
        let e = KafkaSender::new(&cfg, sinks).unwrap().send(&item(env())).unwrap_err();
        assert!(matches!(&e, SendError::Retry(m) if m.contains("OPENCAP_TEST_NO_SUCH_KAFKA_USER is not set")), "{e:?}");
    }
}
