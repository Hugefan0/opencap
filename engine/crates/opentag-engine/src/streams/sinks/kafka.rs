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
//!   SCRAM-SHA-256 and SCRAM-SHA-512 take the user and the password from environment variables, read when the connection is opened.
//! - Delivery is **at least once**: a request whose answer was lost is sent again (rskafka has no idempotent producer). Every
//!   record carries the header `idempotency-key`, the same at every retry, for a consumer that wants to drop repeats.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opentag_core::config::streams::{kafka_topic_ok, KafkaConnection, KafkaSasl, SinkSpec};
use opentag_core::sync::lock;
use opentag_core::time::Timestamp;
use opentag_datalogger::sink::ca_file;
use rskafka::client::error::{Error as KafkaError, ProtocolError};
use rskafka::client::partition::{Compression, PartitionClient, UnknownTopicHandling};
use rskafka::client::{Client, ClientBuilder, Credentials, SaslConfig};
use rskafka::record::Record;
use rskafka::BackoffConfig;
use tokio::runtime::Handle;

use super::{millis, wait, with_causes, Secrets};
use crate::streams::out::{Item, SendError, Sender};

/// What is known of the cluster. It is kept between messages and dropped when something went wrong, so the next attempt starts
/// from the brokers' metadata again.
#[derive(Default)]
struct State {
    client: Option<Arc<Client>>,
    /// The partitions of each topic the brokers have told us about, in order.
    topics: HashMap<String, Vec<i32>>,
    /// One client per partition: a connection to the partition's leader.
    leaders: HashMap<(String, i32), Arc<PartitionClient>>,
}

pub struct KafkaSender {
    cfg: KafkaConnection,
    /// `brokers` of the connection, each with a port.
    brokers: Vec<String>,
    timeout: Duration,
    secrets: Secrets,
    state: Mutex<State>,
}

impl KafkaSender {
    pub fn new(cfg: &KafkaConnection, secrets: Secrets) -> KafkaSender {
        KafkaSender {
            cfg: cfg.clone(),
            brokers: cfg.brokers.iter().map(|b| with_port(b)).collect(),
            timeout: millis(cfg.timeout_ms),
            secrets,
            state: Mutex::default(),
        }
    }

    /// Produce one record.
    async fn produce(&self, st: &mut State, item: &Item) -> Result<(), SendError> {
        let topic = &item.target;
        let client = self.client(st).await?;
        let key = item.env.record_key.as_deref();
        let partition = partition_for(key, self.partitions(st, &client, topic).await?);
        let leader = self.leader(st, &client, topic, partition).await?;
        let produced = leader.produce(vec![record_of(item, key)], Compression::NoCompression);
        let what = format!("cannot produce to {topic:?} partition {partition}");
        match tokio::time::timeout(self.timeout + Duration::from_secs(1), produced).await {
            Ok(Ok(_offsets)) => Ok(()),
            Ok(Err(e)) => Err(classify(&e, &what)),
            Err(_) => Err(SendError::Retry(format!("kafka: {what}: no acknowledgement in time"))),
        }
    }

    async fn client(&self, st: &mut State) -> Result<Arc<Client>, SendError> {
        if let Some(client) = &st.client {
            return Ok(client.clone());
        }
        let client = Arc::new(self.connect().await?);
        st.client = Some(client.clone());
        Ok(client)
    }

    async fn connect(&self) -> Result<Client, SendError> {
        let mut builder = ClientBuilder::new(self.brokers.clone()).client_id("opentag").backoff_config(self.backoff());
        if let Some(sasl) = self.sasl().map_err(SendError::Retry)? {
            builder = builder.sasl_config(sasl);
        }
        if self.cfg.tls {
            builder = builder.tls_config(tls_config(self.cfg.ca_file.as_deref()).map_err(SendError::Retry)?);
        }
        let brokers = self.brokers.join(", ");
        self.in_time(&format!("no connection to {brokers}"), builder.build())
            .await?
            .map_err(|e| classify(&e, &format!("cannot connect to {brokers}")))
    }

    fn sasl(&self) -> Result<Option<SaslConfig>, String> {
        let secret = |name| self.secrets.required(name);
        let login = || Ok::<_, String>(Credentials::new(secret(&self.cfg.user_env)?, secret(&self.cfg.password_env)?));
        Ok(match self.cfg.sasl {
            KafkaSasl::None => None,
            KafkaSasl::Plain => Some(SaslConfig::Plain(login()?)),
            KafkaSasl::ScramSha256 => Some(SaslConfig::ScramSha256(login()?)),
            KafkaSasl::ScramSha512 => Some(SaslConfig::ScramSha512(login()?)),
        })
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

    /// Every topic that this login may see, with its partitions.
    async fn topics(&self, client: &Client) -> Result<HashMap<String, Vec<i32>>, SendError> {
        let listed = self
            .in_time("the brokers did not answer the metadata request", client.list_topics())
            .await?
            .map_err(|e| classify(&e, "cannot read the topics"))?;
        Ok(listed.into_iter().map(|t| (t.name, t.partitions.into_iter().collect())).collect())
    }

    /// The partitions of `topic`: every topic is asked for once, and again when this one is not among them.
    async fn partitions<'s>(&self, st: &'s mut State, client: &Client, topic: &str) -> Result<&'s [i32], SendError> {
        if !st.topics.contains_key(topic) {
            st.topics = self.topics(client).await?;
        }
        st.topics.get(topic).map(Vec::as_slice).filter(|p| !p.is_empty()).ok_or_else(|| {
            SendError::Retry(format!(
                "kafka: the topic {topic:?} does not exist on {} (create it; the sink creates none); the message waits",
                self.brokers.join(", ")
            ))
        })
    }

    /// The connection to the leader of a partition.
    async fn leader(
        &self,
        st: &mut State,
        client: &Client,
        topic: &str,
        partition: i32,
    ) -> Result<Arc<PartitionClient>, SendError> {
        let id = (topic.to_string(), partition);
        if let Some(leader) = st.leaders.get(&id) {
            return Ok(leader.clone());
        }
        let connecting = client.partition_client(topic, partition, UnknownTopicHandling::Error);
        let leader = self
            .in_time("no connection to the partition's leader", connecting)
            .await?
            .map_err(|e| classify(&e, &format!("cannot reach partition {partition} of {topic:?}")))?;
        let leader = Arc::new(leader);
        st.leaders.insert(id, leader.clone());
        Ok(leader)
    }

    /// `late` says what is missing when the time is up.
    async fn in_time<T>(&self, late: &str, work: impl std::future::Future<Output = T>) -> Result<T, SendError> {
        tokio::time::timeout(self.timeout, work).await.map_err(|_| SendError::Retry(format!("kafka: {late} in time")))
    }
}

impl Sender for KafkaSender {
    fn send(&self, item: &Item, sink: &SinkSpec) -> Result<(), SendError> {
        let SinkSpec::Kafka(_) = sink else { return Err(item.orphaned()) };
        // checked when the topic was rendered; a row from an older version is not trusted
        if !kafka_topic_ok(&item.target) {
            return Err(SendError::Reject(format!("not a Kafka topic name: {:?}", item.target)));
        }
        let mut state = lock(&self.state);
        let sent = Handle::current()
            .block_on(async { tokio::time::timeout(self.timeout * 4, self.produce(&mut state, item)).await })
            .unwrap_or_else(|_| Err(SendError::Retry("kafka: the produce did not finish in time".into())));
        if matches!(sent, Err(SendError::Retry(_))) {
            *state = State::default();
        }
        sent
    }

    /// Asks for the metadata of the topics.
    fn probe(&self, limit: Duration) -> Result<String, String> {
        let asked = async { self.topics(&self.connect().await?).await };
        let found = wait(limit, async { asked.await.map_err(SendError::into_text) })?;
        Ok(format!("the brokers answer; the login can see {} topics", found.len()))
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
    let roots = ca_file::roots(ca_file).map_err(|why| format!("kafka: {why}"))?;
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Java's `Utils.murmur2`, the hash behind Kafka's default partitioner.
fn murmur2(data: &[u8]) -> i32 {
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
fn partition_for(key: Option<&str>, partitions: &[i32]) -> i32 {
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
        timestamp: std::time::SystemTime::from(Timestamp::parse(&item.env.at).unwrap_or_else(|_| Timestamp::now()))
            .into(),
    }
}

/// What the brokers' answer means for the message: the errors about the record are dead letters; everything else, the
/// login, the topic, the leader, the network, waits.
fn classify(e: &KafkaError, what: &str) -> SendError {
    let why = format!("kafka: {what}: {}", with_causes(e));
    match e {
        KafkaError::ServerError { protocol_error, .. } if refuses_record(protocol_error) => SendError::Reject(why),
        _ => SendError::Retry(why),
    }
}

/// The protocol errors that are about the record and not about the cluster, the login or the topic: it is too large,
/// corrupt or invalid, or the topic's timestamp rules refuse it.
fn refuses_record(e: &ProtocolError) -> bool {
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::streams::samples::read;

    fn item() -> Item {
        Item::sample("plant-a", b"{\"v\":1}")
    }

    fn sink() -> SinkSpec {
        read(json!({"type": "kafka", "connection": "c", "topic": "t"}))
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
        let mut item = item();
        item.env.content_type = Some("application/json".into());
        item.env.headers = vec![("x-site".into(), "plant-a".into()), ("idempotency-key".into(), "forged".into())];
        let r = record_of(&item, Some("Plant A/PLC1"));
        assert_eq!(r.key.as_deref(), Some(&b"Plant A/PLC1"[..]));
        assert_eq!(r.value.as_deref(), Some(&b"{\"v\":1}"[..]));
        assert_eq!(r.headers["content-type"], b"application/json");
        assert_eq!(r.headers["idempotency-key"], b"s:node:7", "a message cannot set the key the sink sets");
        assert_eq!(r.headers["x-site"], b"plant-a");
        assert_eq!(r.timestamp.to_rfc3339(), "2026-12-01T10:00:00.250+00:00");
        // no key, no time that parses: the record has none, and the time is now
        item.env.at = "yesterday".into();
        let r = record_of(&item, None);
        assert!(r.key.is_none() && (Timestamp::now().unix_secs() - r.timestamp.timestamp()).abs() < 5);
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
    fn a_bad_topic_is_a_dead_letter() {
        let sender = KafkaSender::new(&read(json!({"brokers": ["127.0.0.1:1"]})), Secrets::default());
        for topic in ["a/b", "a b", "", "..", &"x".repeat(250)] {
            let bad = Item::sample(topic, b"{}");
            assert!(matches!(sender.send(&bad, &sink()), Err(SendError::Reject(_))), "{topic:?}");
        }
    }

    #[test]
    fn brokers_that_are_away_are_a_retry_and_a_missing_login_variable_is_too() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let _guard = rt.enter();
        let cfg = read(json!({"brokers": ["127.0.0.1:1"], "timeout_ms": 500}));
        let e = KafkaSender::new(&cfg, Secrets::default()).send(&item(), &sink()).unwrap_err();
        assert!(matches!(&e, SendError::Retry(m) if m.contains("kafka")), "{e:?}");
        let cfg = read(json!({"brokers": ["127.0.0.1:1"],
            "tls": true, "sasl": "scram_sha_256", "user_env": "OPENTAG_TEST_NO_SUCH_KAFKA_USER",
            "password_env": "OPENTAG_TEST_NO_SUCH_KAFKA_PASSWORD", "timeout_ms": 500}));
        let e = KafkaSender::new(&cfg, Secrets::default()).send(&item(), &sink()).unwrap_err();
        assert!(matches!(&e, SendError::Retry(m) if m.contains("OPENTAG_TEST_NO_SUCH_KAFKA_USER is not set")), "{e:?}");
    }
}
