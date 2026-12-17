//! Output streams (RFC 0006, P1): the `streams` list of a project v2 and the node's `connections` and `streams`
//! sections. This is **schema and validation only**: no build runs a stream yet, and a project that carries
//! streams loads the same everywhere (the load adds one warning per stream, see [`stream_warnings`]).
//!
//! A stream is `select` (which tags) + `trigger` (when) + `shape` (how it looks) + `sink` (where) + `delivery`
//! (what happens when the sink is down). It names a **connection** of the node, never a host (RFC 0006 §6):
//! a project file cannot make the node send data to an address of its own choosing. Connections and limits are
//! per node and are not part of the project.
//!
//! Rules that need only the stream are in [`validate_streams`] (run with the project); rules that need the node
//! (the connection exists and has the right type, the limits) are in [`check_streams`] (run in `finalize_project`).

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::models::PollerConfig;

/// Floor of every trigger period, as `MIN_PERIOD_MS` of the publisher (RFC 0006 §4).
pub const MIN_TRIGGER_MS: i64 = 50;
/// Events a stream may trigger on or select (`event:<name>`). Alarms follow with the alarm spec.
pub const STREAM_EVENTS: &[&str] = &["device_status_changed"];
const MAX_PATTERNS: usize = 1000;
const MAX_PATTERN_LEN: usize = 512;
const MAX_DAY_MS: i64 = 86_400_000;
const MAX_PERIOD_MS: i64 = 7 * MAX_DAY_MS;
const MAX_TEMPLATE_BYTES: usize = 64 * 1024;
const MAX_ANY_OF: usize = 8;

fn d_true() -> bool {
    true
}

// ---------------------------------------------------------------------------------------------------- select

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityFilter {
    /// Bad samples are delivered with their quality; the shape decides.
    #[default]
    Any,
    Good,
    NotBad,
}

/// What a stream looks at: patterns over tag paths `Channel/Device/Tag` (RFC 0006 §3).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectSpec {
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Add the `_System` / `_Statistics` tags of the selected devices.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub system: bool,
    #[serde(default)]
    pub quality: QualityFilter,
}

// --------------------------------------------------------------------------------------------------- trigger

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Deadband {
    Absolute(f64),
    Percent(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Per {
    /// A change of one tag gives a frame of that tag.
    #[default]
    Tag,
    /// The changes of one batch (one device write) give one frame with all the samples that changed.
    Stream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    #[default]
    None,
    /// Fires at `:00`, `:05` … of the wall clock, so streams and nodes line up.
    WallClock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityTo {
    #[default]
    Any,
    Bad,
    Good,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flush {
    /// One frame per window.
    #[default]
    Window,
    /// One frame when `max_samples` is reached.
    Count,
    /// One frame when the first change arrives, with the window's changes so far.
    First,
}

/// When a frame is produced (RFC 0006 §4). `any_of` combines several; it cannot be nested.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TriggerSpec {
    OnChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadband: Option<Deadband>,
        #[serde(default)]
        per: Per,
        /// A frame of every selected sample at least this often.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heartbeat_ms: Option<i64>,
    },
    Interval {
        every_ms: i64,
        #[serde(default)]
        align: Align,
        #[serde(default)]
        offset_ms: i64,
    },
    QualityChange {
        #[serde(default)]
        to: QualityTo,
    },
    Event {
        events: Vec<String>,
        /// Also put the selected samples in the frame.
        #[serde(default)]
        include_values: bool,
    },
    Batch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_ms: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_samples: Option<i64>,
        #[serde(default)]
        flush: Flush,
    },
    AnyOf {
        triggers: Vec<TriggerSpec>,
    },
}

// ----------------------------------------------------------------------------------------------------- shape

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentType {
    #[default]
    Json,
    Csv,
    Text,
}

/// How a frame becomes messages (RFC 0006 §5): level 1 template, level 2 `jq` mapping, level 3 script.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ShapeSpec {
    Template {
        #[serde(default)]
        content_type: ContentType,
        template: String,
    },
    Jq {
        program: String,
    },
    /// `file` (`scripts/<name>.js` next to the project) or `source`, not both.
    Script {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        /// Keep `ctx.state` across restarts.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        persist: bool,
    },
    /// Built-in presets only (ids starting with `_`); refused in a project file.
    Preset {
        name: String,
    },
}

// ------------------------------------------------------------------------------------------------------ sink

/// Where a message goes (RFC 0006 §6). P1 has the MQTT sink; HTTP, file and the others follow in P2.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SinkSpec {
    Mqtt {
        /// A name in the node's `connections` (type `mqtt`).
        connection: String,
        /// May hold `{{ }}` holes; no wildcards.
        topic: String,
        #[serde(default = "d_qos")]
        qos: u8,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        retain: bool,
    },
    /// A request to the connection's `base_url` plus `path` (RFC 0006 §6): 2xx is accepted, 408/425/429, 5xx and a
    /// timeout wait and are tried again, any other answer rejects the message for good (a dead letter).
    Http {
        /// A name in the node's `connections` (type `http`).
        connection: String,
        /// May hold `{{ }}` holes; it is joined to the connection's `base_url`, never replaces it.
        path: String,
        #[serde(default)]
        method: HttpMethod,
        /// Fixed request headers; a message's own headers are added after these. Never a secret: the connection
        /// holds those.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
    /// One SQL statement per message, run on the connection's PostgreSQL database (RFC 0006 §6). The shaped message
    /// must be a JSON object; `params` names the fields that become `$1`, `$2`, ... Every parameter is sent as text,
    /// so the statement casts it (`$1::timestamptz`). The names `_key` (the message's stable idempotency key, the
    /// same after every retry), `_stream` and `_at` are always available.
    Sql {
        /// A name in the node's `connections` (type `postgres`).
        connection: String,
        /// One statement (INSERT, UPDATE, `INSERT ... ON CONFLICT`, or a call of a function); not a script.
        statement: String,
        /// Field of the shaped JSON object for each `$n`, in order.
        #[serde(default)]
        params: Vec<String>,
    },
    /// Lines appended to a file under the connection's `directory` (RFC 0006 §6).
    File {
        /// A name in the node's `connections` (type `file`).
        connection: String,
        /// May hold `{{ }}` holes; relative, under the connection's `directory`.
        path: String,
        #[serde(default)]
        rotate: FileRotate,
        /// How many rotated files are kept next to the live one (0: all of them).
        #[serde(default)]
        max_files: i64,
        /// The first line of every new file (a CSV header).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        header: Option<String>,
    },
    /// One Kafka record per message (RFC 0006 §6): produced with `acks=all`, deleted from the outbox only after the
    /// brokers acknowledged it. A record that no broker can ever take (too large, an invalid topic name) is a dead
    /// letter; an unknown topic, a refused login and a broker that is away wait (D-560).
    Kafka {
        /// A name in the node's `connections` (type `kafka`).
        connection: String,
        /// May hold `{{ }}` holes; Kafka topic characters only (`a-z A-Z 0-9 . _ -`), at most 249 bytes. The sink
        /// never creates the topic.
        topic: String,
        /// The record key, and with it the partition (the key's hash, as Kafka's own producer does it). May hold
        /// `{{ }}` holes. Without it the key is the device path of the frame, `Channel/Device`, so a device's
        /// messages stay in order; `{{path}}` keys by tag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// One JetStream message per message (RFC 0006 §6): published and **acknowledged** by the stream that stores it before
    /// the message leaves the outbox. There is no plain, unacknowledged publish: it would break the outbox's promise
    /// (D-561).
    Nats {
        /// A name in the node's `connections` (type `nats`).
        connection: String,
        /// May hold `{{ }}` holes; a subject that a JetStream stream of the server stores: tokens joined by `.`, no
        /// wildcard, no `$` first.
        subject: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    #[default]
    Post,
    Put,
    Patch,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            HttpMethod::Post => "POST",
            HttpMethod::Put => "PUT",
            HttpMethod::Patch => "PATCH",
        }
    }
}

/// When a file sink starts a new file.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case", tag = "by", deny_unknown_fields)]
pub enum FileRotate {
    /// One file, grown for ever.
    #[default]
    None,
    /// At `max_bytes` (1 KiB to 1 TiB).
    Size {
        max_bytes: i64,
    },
    Hourly,
    Daily,
}

impl SinkSpec {
    /// The name of the connection the sink sends to.
    pub fn connection(&self) -> &str {
        match self {
            SinkSpec::Mqtt { connection, .. }
            | SinkSpec::Http { connection, .. }
            | SinkSpec::Sql { connection, .. }
            | SinkSpec::File { connection, .. }
            | SinkSpec::Kafka { connection, .. }
            | SinkSpec::Nats { connection, .. } => connection,
        }
    }

    /// `mqtt`, `http`, `sql`, `file`, `kafka` or `nats`: what the sink is (a `sql` sink takes a `postgres`, `mysql` or
    /// `sqlserver` connection).
    pub fn kind(&self) -> &'static str {
        match self {
            SinkSpec::Mqtt { .. } => "mqtt",
            SinkSpec::Http { .. } => "http",
            SinkSpec::Sql { .. } => "sql",
            SinkSpec::File { .. } => "file",
            SinkSpec::Kafka { .. } => "kafka",
            SinkSpec::Nats { .. } => "nats",
        }
    }

    /// Can this sink send through a connection of type `connection_kind`?
    pub fn accepts(&self, connection_kind: &str) -> bool {
        match self {
            SinkSpec::Sql { .. } => matches!(connection_kind, "postgres" | "mysql" | "sqlserver"),
            other => other.kind() == connection_kind,
        }
    }

    /// The template of the topic, subject, path or file name.
    pub fn target(&self) -> &str {
        match self {
            SinkSpec::Mqtt { topic, .. } | SinkSpec::Kafka { topic, .. } => topic,
            SinkSpec::Nats { subject, .. } => subject,
            SinkSpec::Http { path, .. } | SinkSpec::File { path, .. } => path,
            // a SQL message has no target; the outbox row carries this word
            SinkSpec::Sql { .. } => "sql",
        }
    }
}

fn d_qos() -> u8 {
    1
}

// -------------------------------------------------------------------------------------------------- delivery

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropPolicy {
    /// The outbox is full: the oldest messages go (the default, as the SaF of the device payloads).
    #[default]
    Oldest,
    Newest,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    pub messages_per_s: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetrySpec {
    #[serde(default = "d_retry_initial")]
    pub initial_ms: i64,
    #[serde(default = "d_retry_max")]
    pub max_ms: i64,
}

fn d_retry_initial() -> i64 {
    500
}
fn d_retry_max() -> i64 {
    30_000
}

impl Default for RetrySpec {
    fn default() -> Self {
        RetrySpec { initial_ms: d_retry_initial(), max_ms: d_retry_max() }
    }
}

/// What happens to a message while the sink is down (RFC 0006 §7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliverySpec {
    /// Messages are kept in the stream's SQLite outbox until the sink took them (at least once).
    #[serde(default = "d_true")]
    pub durable: bool,
    #[serde(default = "d_outbox_bytes")]
    pub max_bytes: i64,
    #[serde(default)]
    pub drop: DropPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimit>,
    #[serde(default)]
    pub retry: RetrySpec,
    /// How many dead letters (messages the sink can never send) are kept for the stream, newest first; 0 keeps
    /// none but still counts them.
    #[serde(default = "d_dead_max")]
    pub dead_max: i64,
}

fn d_dead_max() -> i64 {
    1000
}

fn d_outbox_bytes() -> i64 {
    256 * 1024 * 1024
}

impl Default for DeliverySpec {
    fn default() -> Self {
        DeliverySpec {
            durable: true,
            max_bytes: d_outbox_bytes(),
            drop: DropPolicy::Oldest,
            rate_limit: None,
            retry: RetrySpec::default(),
            dead_max: d_dead_max(),
        }
    }
}

// ---------------------------------------------------------------------------------------------------- stream

/// One output stream of a project v2 (`streams[]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamSpec {
    /// A slug `[a-z0-9-]{1,40}`, unique; used in the outbox file name, the metrics and the idempotency key.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default = "d_true")]
    pub enabled: bool,
    pub select: SelectSpec,
    pub trigger: TriggerSpec,
    pub shape: ShapeSpec,
    pub sink: SinkSpec,
    #[serde(default)]
    pub delivery: DeliverySpec,
}

// ---------------------------------------------------------------------------------------------------- node

/// A named connection of the node (RFC 0006 §10.3). Secrets are named by environment variable, never held.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConnectionCfg {
    Mqtt {
        host: String,
        #[serde(default = "d_mqtt_port")]
        port: u16,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tls: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        /// The environment variable that holds the password.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_env: Option<String>,
        /// Defaults to `<instance>-<connection name>`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
    },
    /// A web service: a stream's `http` sink adds a path to `base_url`, the only host it can reach.
    Http {
        base_url: String,
        #[serde(default)]
        auth: HttpAuth,
        /// `auth: bearer_env`: the environment variable that holds the token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_env: Option<String>,
        /// `auth: basic_env`: the user name; the password is in the variable `password_env`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_env: Option<String>,
        #[serde(default = "d_http_timeout")]
        timeout_ms: i64,
    },
    /// A PostgreSQL database a stream's `sql` sink writes to. The user and the password come from environment
    /// variables, never from the file.
    Postgres {
        host: String,
        #[serde(default = "d_pg_port")]
        port: u16,
        database: String,
        /// The environment variable that holds the user name.
        user_env: String,
        /// The environment variable that holds the password.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_env: Option<String>,
        /// TLS with certificate checks (the default); `false` only for a database on the same machine or network.
        #[serde(default = "d_true")]
        tls: bool,
        /// A PEM file of certificate authorities; the system's are used without it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ca_file: Option<String>,
        /// A statement that runs longer than this is cancelled and tried again.
        #[serde(default = "d_pg_timeout")]
        statement_timeout_ms: i64,
    },
    /// A MySQL or MariaDB database a stream's `sql` sink writes to. Like `postgres`: user and password come from
    /// environment variables.
    Mysql {
        host: String,
        #[serde(default = "d_mysql_port")]
        port: u16,
        database: String,
        user_env: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_env: Option<String>,
        /// TLS with certificate checks (the default); `false` only for a database on the same machine or a closed network.
        #[serde(default = "d_true")]
        tls: bool,
        /// A PEM or DER file of the authority that signed the server's certificate; the operating system's trust store is
        /// used without it (D-602).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ca_file: Option<String>,
        /// Accept any certificate the server shows (a self-signed one): the connection is encrypted but the server is not
        /// verified. A test server; never a plant.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        trust_server_certificate: bool,
        #[serde(default = "d_pg_timeout")]
        statement_timeout_ms: i64,
    },
    /// A Microsoft SQL Server a stream's `sql` sink writes to (native TDS, no ODBC driver). Like `postgres`: user and
    /// password come from environment variables.
    Sqlserver {
        host: String,
        #[serde(default = "d_mssql_port")]
        port: u16,
        database: String,
        user_env: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_env: Option<String>,
        /// Encrypt the whole connection (the default). `false` encrypts the login only: for a server on the same machine
        /// or a closed network.
        #[serde(default = "d_true")]
        tls: bool,
        /// A PEM or DER file of the authority that signed the server's certificate (the system's are used without it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ca_file: Option<String>,
        /// Accept any certificate the server shows (a self-signed one): the connection is encrypted but the server is not
        /// verified. A test server; never a plant.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        trust_server_certificate: bool,
        /// A statement that runs longer than this is cancelled and tried again.
        #[serde(default = "d_pg_timeout")]
        statement_timeout_ms: i64,
    },
    /// A Kafka cluster a stream's `kafka` sink produces to. The login comes from environment variables, never from the file.
    Kafka {
        /// Bootstrap servers, `host` or `host:port` (port 9092 without one). The client learns the others from them.
        brokers: Vec<String>,
        /// Encrypt the connections to the brokers and verify their certificates (against `ca_file`, else the system's
        /// authorities). Off by default, as a Kafka listener usually is on a plant network; `sasl: plain` needs it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tls: bool,
        /// A PEM file of certificate authorities for `tls: true`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ca_file: Option<String>,
        #[serde(default)]
        sasl: KafkaSasl,
        /// `sasl` other than `none`: the environment variable that holds the user name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_env: Option<String>,
        /// `sasl` other than `none`: the environment variable that holds the password.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_env: Option<String>,
        /// Connecting to a broker and one produce request each wait at most this long, then are tried again.
        #[serde(default = "d_kafka_timeout")]
        timeout_ms: i64,
    },
    /// A NATS server (or cluster) with JetStream a stream's `nats` sink publishes to.
    Nats {
        /// `nats://host[:port]` or `tls://host[:port]` (port 4222 without one); more than one for a cluster. No user name
        /// or password in the address.
        servers: Vec<String>,
        /// Require TLS and verify the server's certificate (against `ca_file`, else the system's authorities). Also on
        /// when every address is `tls://`. A token or a password needs it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tls: bool,
        /// A PEM file of certificate authorities for TLS.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ca_file: Option<String>,
        #[serde(default)]
        auth: NatsAuth,
        /// `auth: token_env`: the environment variable that holds the token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_env: Option<String>,
        /// `auth: user_env`: the environment variables that hold the user name and the password.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_env: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_env: Option<String>,
        /// Connecting and one publish with its acknowledgement each wait at most this long, then are tried again.
        #[serde(default = "d_nats_timeout")]
        timeout_ms: i64,
    },
    /// A directory a stream's `file` sink writes under.
    File { directory: String },
}

/// How a `kafka` connection logs in. `plain` sends the password as it is and so needs `tls: true`; the SCRAM
/// mechanisms prove knowledge of it and send a hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KafkaSasl {
    #[default]
    None,
    Plain,
    #[serde(rename = "scram_sha_256")]
    ScramSha256,
    #[serde(rename = "scram_sha_512")]
    ScramSha512,
}

/// How a `nats` connection logs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NatsAuth {
    #[default]
    None,
    TokenEnv,
    UserEnv,
}

fn d_kafka_timeout() -> i64 {
    10_000
}

fn d_nats_timeout() -> i64 {
    5_000
}

fn d_mssql_port() -> u16 {
    1433
}

fn d_mysql_port() -> u16 {
    3306
}

fn d_pg_port() -> u16 {
    5432
}

fn d_pg_timeout() -> i64 {
    30_000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpAuth {
    #[default]
    None,
    BearerEnv,
    BasicEnv,
}

fn d_http_timeout() -> i64 {
    5000
}

fn d_mqtt_port() -> u16 {
    1883
}

impl ConnectionCfg {
    pub fn kind(&self) -> &'static str {
        match self {
            ConnectionCfg::Mqtt { .. } => "mqtt",
            ConnectionCfg::Http { .. } => "http",
            ConnectionCfg::Postgres { .. } => "postgres",
            ConnectionCfg::Mysql { .. } => "mysql",
            ConnectionCfg::Sqlserver { .. } => "sqlserver",
            ConnectionCfg::Kafka { .. } => "kafka",
            ConnectionCfg::Nats { .. } => "nats",
            ConnectionCfg::File { .. } => "file",
        }
    }
}

/// The `script` limits of the node's `streams` section (RFC 0006 §9.2); the host applies them in P3.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptLimits {
    #[serde(default = "d_threads")]
    pub threads: i64,
    #[serde(default = "d_budget")]
    pub call_budget: i64,
    #[serde(default = "d_wall")]
    pub wall_ms: i64,
    #[serde(default = "d_memory")]
    pub memory_mib: i64,
    #[serde(default = "d_output")]
    pub output_max_bytes: i64,
}

fn d_threads() -> i64 {
    2
}
fn d_budget() -> i64 {
    1_000_000
}
fn d_wall() -> i64 {
    50
}
fn d_memory() -> i64 {
    16
}
fn d_output() -> i64 {
    1_048_576
}

impl Default for ScriptLimits {
    fn default() -> Self {
        ScriptLimits {
            threads: d_threads(),
            call_budget: d_budget(),
            wall_ms: d_wall(),
            memory_mib: d_memory(),
            output_max_bytes: d_output(),
        }
    }
}

/// The `streams` section of `node.yaml` / `poller.yaml`: master switch and limits, per node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamsNodeCfg {
    /// Master switch for user streams (built-in presets are unaffected).
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default = "d_max_streams")]
    pub max_streams: i64,
    #[serde(default = "d_max_tags")]
    pub max_selected_tags: i64,
    #[serde(default = "d_outbox_dir")]
    pub outbox_dir: String,
    #[serde(default)]
    pub script: ScriptLimits,
}

fn d_max_streams() -> i64 {
    64
}
fn d_max_tags() -> i64 {
    100_000
}
fn d_outbox_dir() -> String {
    "data/outbox".into()
}

impl Default for StreamsNodeCfg {
    fn default() -> Self {
        StreamsNodeCfg {
            enabled: true,
            max_streams: d_max_streams(),
            max_selected_tags: d_max_tags(),
            outbox_dir: d_outbox_dir(),
            script: ScriptLimits::default(),
        }
    }
}

impl StreamsNodeCfg {
    pub fn is_default(&self) -> bool {
        *self == StreamsNodeCfg::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        range("streams.max_streams", self.max_streams, 1, 1024)?;
        range("streams.max_selected_tags", self.max_selected_tags, 1, 10_000_000)?;
        if self.outbox_dir.trim().is_empty() || self.outbox_dir.contains('\0') {
            return Err("streams.outbox_dir: must be a directory path".into());
        }
        let s = &self.script;
        range("streams.script.threads", s.threads, 1, 16)?;
        range("streams.script.call_budget", s.call_budget, 1_000, 1_000_000_000)?;
        range("streams.script.wall_ms", s.wall_ms, 1, 10_000)?;
        range("streams.script.memory_mib", s.memory_mib, 1, 1024)?;
        range("streams.script.output_max_bytes", s.output_max_bytes, 1024, 64 * 1024 * 1024)
    }
}

fn env_name(conn: &str, field: &str, v: Option<&str>) -> Result<(), String> {
    match v {
        Some(var) if !is_env_name(var) => Err(format!(
            "connections.{conn}.{field}: must be the NAME of an environment variable (letters, digits, '_'), never the secret itself"
        )),
        _ => Ok(()),
    }
}

/// `connections` of the node file: validated with the node.
pub fn validate_connections(connections: &BTreeMap<String, ConnectionCfg>) -> Result<(), String> {
    for (name, c) in connections {
        if !is_slug(name, 40) {
            return Err(format!("connections.{name}: the name must be a slug of 1 to 40 characters [a-z0-9-]"));
        }
        match c {
            ConnectionCfg::Mqtt { host, port, username, password_env, client_id, .. } => {
                if host.trim().is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control() || c == '/') {
                    return Err(format!(
                        "connections.{name}.host: must be a host name or an address, without scheme or path"
                    ));
                }
                if *port == 0 {
                    return Err(format!("connections.{name}.port: must be 1 to 65535"));
                }
                env_name(name, "password_env", password_env.as_deref())?;
                if username.as_deref().is_some_and(|u| u.contains('\0')) {
                    return Err(format!("connections.{name}.username: must not contain NUL"));
                }
                if let Some(id) = client_id {
                    if id.is_empty() || id.len() > 23 * 4 || id.contains('\0') {
                        return Err(format!("connections.{name}.client_id: must be 1 to 92 characters"));
                    }
                }
            }
            ConnectionCfg::Http { base_url, auth, token_env, username, password_env, timeout_ms } => {
                let rest = base_url.strip_prefix("https://").or_else(|| base_url.strip_prefix("http://"));
                let bad = rest.is_none_or(|r| {
                    r.is_empty()
                        || r.starts_with('/')
                        || r.contains('@')
                        || r.contains(['?', '#'])
                        || r.chars().any(|c| c.is_whitespace() || c.is_control())
                });
                if bad || base_url.len() > 2048 {
                    return Err(format!(
                        "connections.{name}.base_url: must be http:// or https:// with a host, no user name, query or fragment (got {base_url:?})"
                    ));
                }
                env_name(name, "token_env", token_env.as_deref())?;
                env_name(name, "password_env", password_env.as_deref())?;
                match auth {
                    HttpAuth::None => {
                        if token_env.is_some() || username.is_some() || password_env.is_some() {
                            return Err(format!(
                                "connections.{name}: token_env, username and password_env need auth: bearer_env or basic_env"
                            ));
                        }
                    }
                    HttpAuth::BearerEnv => {
                        if token_env.is_none() {
                            return Err(format!("connections.{name}.token_env: auth bearer_env needs it"));
                        }
                    }
                    HttpAuth::BasicEnv => {
                        if username.as_deref().is_none_or(str::is_empty) || password_env.is_none() {
                            return Err(format!("connections.{name}: auth basic_env needs username and password_env"));
                        }
                    }
                }
                range(&format!("connections.{name}.timeout_ms"), *timeout_ms, 100, 600_000)?;
            }
            ConnectionCfg::Sqlserver {
                host,
                port,
                database,
                user_env,
                password_env,
                ca_file,
                trust_server_certificate,
                statement_timeout_ms,
                tls,
            }
            | ConnectionCfg::Mysql {
                host,
                port,
                database,
                user_env,
                password_env,
                ca_file,
                trust_server_certificate,
                statement_timeout_ms,
                tls,
            } => {
                if host.trim().is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control() || c == '/') {
                    return Err(format!(
                        "connections.{name}.host: must be a host name or an address, without scheme or path"
                    ));
                }
                if *port == 0 {
                    return Err(format!("connections.{name}.port: must be 1 to 65535"));
                }
                if database.trim().is_empty() || database.contains('\0') {
                    return Err(format!("connections.{name}.database: must name a database"));
                }
                if !is_env_name(user_env) {
                    return Err(format!(
                        "connections.{name}.user_env: must be the NAME of an environment variable (letters, digits, '_'), never the user itself"
                    ));
                }
                env_name(name, "password_env", password_env.as_deref())?;
                if matches!(c, ConnectionCfg::Mysql { .. })
                    && ca_file.as_deref().is_some_and(|f| f.is_empty() || f.contains('\0'))
                {
                    return Err(format!("connections.{name}.ca_file: must be a file path"));
                }
                if (ca_file.is_some() || *trust_server_certificate) && !*tls {
                    return Err(format!("connections.{name}: ca_file and trust_server_certificate need tls: true"));
                }
                if ca_file.is_some() && *trust_server_certificate {
                    return Err(format!(
                        "connections.{name}: ca_file verifies the server, trust_server_certificate does not: choose one"
                    ));
                }
                range(&format!("connections.{name}.statement_timeout_ms"), *statement_timeout_ms, 100, 600_000)?;
            }
            ConnectionCfg::Postgres {
                host,
                port,
                database,
                user_env,
                password_env,
                ca_file,
                statement_timeout_ms,
                tls,
                ..
            } => {
                if host.trim().is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control() || c == '/') {
                    return Err(format!(
                        "connections.{name}.host: must be a host name or an address, without scheme or path"
                    ));
                }
                if *port == 0 {
                    return Err(format!("connections.{name}.port: must be 1 to 65535"));
                }
                if database.trim().is_empty() || database.contains('\0') {
                    return Err(format!("connections.{name}.database: must name a database"));
                }
                if !is_env_name(user_env) {
                    return Err(format!(
                        "connections.{name}.user_env: must be the NAME of an environment variable (letters, digits, '_'), never the user itself"
                    ));
                }
                env_name(name, "password_env", password_env.as_deref())?;
                if ca_file.is_some() && !*tls {
                    return Err(format!("connections.{name}.ca_file: needs tls: true"));
                }
                range(&format!("connections.{name}.statement_timeout_ms"), *statement_timeout_ms, 100, 600_000)?;
            }
            ConnectionCfg::Kafka { brokers, tls, ca_file, sasl, user_env, password_env, timeout_ms } => {
                if brokers.is_empty() || brokers.len() > 32 {
                    return Err(format!(
                        "connections.{name}.brokers: needs 1 to 32 bootstrap servers, host or host:port"
                    ));
                }
                for (i, b) in brokers.iter().enumerate() {
                    if !broker_address_ok(b) {
                        return Err(format!(
                            "connections.{name}.brokers[{i}]: must be host or host:port, without scheme or path (got {b:?})"
                        ));
                    }
                }
                if ca_file.as_deref().is_some_and(|f| f.is_empty() || f.contains('\0')) {
                    return Err(format!("connections.{name}.ca_file: must be a file path"));
                }
                if ca_file.is_some() && !*tls {
                    return Err(format!("connections.{name}.ca_file: needs tls: true"));
                }
                env_name(name, "user_env", user_env.as_deref())?;
                env_name(name, "password_env", password_env.as_deref())?;
                if *sasl == KafkaSasl::None {
                    if user_env.is_some() || password_env.is_some() {
                        return Err(format!("connections.{name}: user_env and password_env need a sasl mechanism (plain, scram_sha_256 or scram_sha_512)"));
                    }
                } else {
                    if user_env.is_none() || password_env.is_none() {
                        return Err(format!("connections.{name}: sasl needs user_env and password_env (the names of the environment variables)"));
                    }
                    if *sasl == KafkaSasl::Plain && !*tls {
                        return Err(format!(
                            "connections.{name}.sasl: plain sends the password as it is: set tls: true, or use scram_sha_256 or scram_sha_512"
                        ));
                    }
                }
                range(&format!("connections.{name}.timeout_ms"), *timeout_ms, 100, 600_000)?;
            }
            ConnectionCfg::Nats { servers, tls, ca_file, auth, token_env, user_env, password_env, timeout_ms } => {
                if servers.is_empty() || servers.len() > 32 {
                    return Err(format!(
                        "connections.{name}.servers: needs 1 to 32 addresses, nats://host[:port] or tls://host[:port]"
                    ));
                }
                for (i, a) in servers.iter().enumerate() {
                    if !nats_address_ok(a) {
                        return Err(format!(
                            "connections.{name}.servers[{i}]: must be nats://host[:port] or tls://host[:port], with no user name, password or path (got {a:?})"
                        ));
                    }
                }
                if ca_file.as_deref().is_some_and(|f| f.is_empty() || f.contains('\0')) {
                    return Err(format!("connections.{name}.ca_file: must be a file path"));
                }
                let encrypted = *tls || servers.iter().all(|a| a.starts_with("tls://"));
                if ca_file.is_some() && !encrypted {
                    return Err(format!("connections.{name}.ca_file: needs tls: true"));
                }
                env_name(name, "token_env", token_env.as_deref())?;
                env_name(name, "user_env", user_env.as_deref())?;
                env_name(name, "password_env", password_env.as_deref())?;
                match auth {
                    NatsAuth::None => {
                        if token_env.is_some() || user_env.is_some() || password_env.is_some() {
                            return Err(format!(
                                "connections.{name}: token_env, user_env and password_env need auth: token_env or user_env"
                            ));
                        }
                    }
                    NatsAuth::TokenEnv => {
                        if token_env.is_none() || user_env.is_some() || password_env.is_some() {
                            return Err(format!(
                                "connections.{name}: auth token_env needs token_env (and no user_env or password_env)"
                            ));
                        }
                    }
                    NatsAuth::UserEnv => {
                        if user_env.is_none() || password_env.is_none() || token_env.is_some() {
                            return Err(format!(
                                "connections.{name}: auth user_env needs user_env and password_env (and no token_env)"
                            ));
                        }
                    }
                }
                if *auth != NatsAuth::None && !encrypted {
                    return Err(format!(
                        "connections.{name}.auth: the server would get the token or password as it is: set tls: true (or use tls:// addresses)"
                    ));
                }
                range(&format!("connections.{name}.timeout_ms"), *timeout_ms, 100, 600_000)?;
            }
            ConnectionCfg::File { directory } => {
                if directory.trim().is_empty() || directory.contains('\0') {
                    return Err(format!("connections.{name}.directory: must be a directory path"));
                }
            }
        }
    }
    Ok(())
}

/// `host` or `host:port` (a bracketed IPv6 address allowed): what Kafka calls a bootstrap server.
fn broker_address_ok(a: &str) -> bool {
    let (host, port) = match a.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((h, tail)) => (h, tail.strip_prefix(':')),
            None => return false,
        },
        None => match a.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (a, None),
        },
    };
    !host.is_empty()
        && host.len() <= 253
        && !host.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | '?' | '#' | '\\'))
        && (a.starts_with('[') || !host.contains(':'))
        && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|n| n > 0))
}

/// `nats://host[:port]` or `tls://host[:port]`.
fn nats_address_ok(a: &str) -> bool {
    a.strip_prefix("nats://").or_else(|| a.strip_prefix("tls://")).is_some_and(broker_address_ok)
}

// ------------------------------------------------------------------------------------------- validation

fn range(path: &str, v: i64, lo: i64, hi: i64) -> Result<(), String> {
    if v < lo || v > hi {
        return Err(format!("{path}: must be between {lo} and {hi} (got {v})"));
    }
    Ok(())
}

fn is_slug(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
}

pub(crate) fn is_env_name(s: &str) -> bool {
    let mut b = s.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && s.len() <= 128
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// One select pattern: a path pattern with an optional `group:` / `device:` / `event:` prefix.
pub(crate) fn check_pattern(p: &str) -> Result<(), String> {
    if p.trim().is_empty() {
        return Err("is empty".into());
    }
    if p.len() > MAX_PATTERN_LEN {
        return Err(format!("is longer than {MAX_PATTERN_LEN} characters"));
    }
    if p.chars().any(|c| c.is_control()) {
        return Err("contains a control character".into());
    }
    if let Some(name) = p.strip_prefix("event:") {
        return if STREAM_EVENTS.contains(&name) {
            Ok(())
        } else {
            Err(format!("names an unknown event {name:?} (known: {})", STREAM_EVENTS.join(", ")))
        };
    }
    let path = p.strip_prefix("group:").or_else(|| p.strip_prefix("device:")).unwrap_or(p);
    if path.is_empty() {
        return Err("has a prefix but no path".into());
    }
    for level in path.split('/') {
        if level.is_empty() {
            return Err("has an empty level (a leading, trailing or doubled '/')".into());
        }
        if level.contains("**") && level != "**" {
            return Err("uses '**' inside a level: '**' must be a whole level".into());
        }
    }
    Ok(())
}

/// One level of a pattern against one level of a path: `*` is any run of characters, `?` one character, the rest literal
/// (case-sensitive, as names are; RFC 0006, section 3).
fn level_matches(pattern: &str, level: &str) -> bool {
    let (p, l): (Vec<char>, Vec<char>) = (pattern.chars().collect(), level.chars().collect());
    // classic two-cursor wildcard match with one backtrack point
    let (mut pi, mut li, mut star, mut mark) = (0, 0, None, 0);
    while li < l.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == l[li]) && p[pi] != '*' {
            pi += 1;
            li += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = li;
            pi += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            mark += 1;
            li = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Does the path pattern select `path`? Levels are separated by `/`: `*` and `?` match inside one level, a level that is
/// `**` matches any number of levels (also none). The `group:`, `device:` and `event:` prefixes are not handled here.
pub fn path_pattern_matches(pattern: &str, path: &str) -> bool {
    fn go(p: &[&str], s: &[&str]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (None, Some(_)) => false,
            (Some(&"**"), _) => go(&p[1..], s) || (!s.is_empty() && go(p, &s[1..])),
            (Some(_), None) => false,
            (Some(l), Some(x)) => level_matches(l, x) && go(&p[1..], &s[1..]),
        }
    }
    let (p, s): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), path.split('/').collect());
    go(&p, &s)
}

/// Could some path below `prefix` (a channel or a device) be selected by the pattern? For a device that has no tag yet.
pub fn path_pattern_reaches(pattern: &str, prefix: &str) -> bool {
    fn go(p: &[&str], s: &[&str]) -> bool {
        match (p.first(), s.first()) {
            (_, None) => !p.is_empty(),
            (None, Some(_)) => false,
            (Some(&"**"), Some(_)) => go(&p[1..], s) || go(p, &s[1..]),
            (Some(l), Some(x)) => level_matches(l, x) && go(&p[1..], &s[1..]),
        }
    }
    let (p, s): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), prefix.split('/').collect());
    go(&p, &s)
}

fn check_period(path: &str, v: i64) -> Result<(), String> {
    if v < MIN_TRIGGER_MS {
        return Err(format!("{path}: {v} ms is below the floor of {MIN_TRIGGER_MS} ms"));
    }
    if v > MAX_PERIOD_MS {
        return Err(format!("{path}: {v} ms is above 7 days"));
    }
    Ok(())
}

fn check_trigger(path: &str, t: &TriggerSpec, nested: bool) -> Result<(), String> {
    match t {
        TriggerSpec::OnChange { deadband, heartbeat_ms, .. } => {
            match deadband {
                Some(Deadband::Absolute(v)) | Some(Deadband::Percent(v)) if !v.is_finite() || *v < 0.0 => {
                    return Err(format!("{path}.deadband: must be a number of at least 0"));
                }
                Some(Deadband::Percent(v)) if *v > 100.0 => {
                    return Err(format!("{path}.deadband.percent: must be at most 100"));
                }
                _ => {}
            }
            if let Some(h) = heartbeat_ms {
                check_period(&format!("{path}.heartbeat_ms"), *h)?;
            }
        }
        TriggerSpec::Interval { every_ms, offset_ms, .. } => {
            check_period(&format!("{path}.every_ms"), *every_ms)?;
            if *offset_ms < 0 || *offset_ms >= *every_ms {
                return Err(format!("{path}.offset_ms: must be at least 0 and less than every_ms"));
            }
        }
        TriggerSpec::QualityChange { .. } => {}
        TriggerSpec::Event { events, .. } => {
            if events.is_empty() {
                return Err(format!("{path}.events: needs at least one event"));
            }
            for (i, e) in events.iter().enumerate() {
                if !STREAM_EVENTS.contains(&e.as_str()) {
                    return Err(format!(
                        "{path}.events[{i}]: unknown event {e:?} (known: {})",
                        STREAM_EVENTS.join(", ")
                    ));
                }
            }
        }
        TriggerSpec::Batch { window_ms, max_samples, flush } => {
            if window_ms.is_none() && max_samples.is_none() {
                return Err(format!("{path}: a batch needs window_ms, max_samples or both"));
            }
            if let Some(w) = window_ms {
                check_period(&format!("{path}.window_ms"), *w)?;
            }
            if let Some(m) = max_samples {
                range(&format!("{path}.max_samples"), *m, 1, 100_000)?;
            }
            if *flush == Flush::Count && max_samples.is_none() {
                return Err(format!("{path}.flush: \"count\" needs max_samples"));
            }
            if matches!(flush, Flush::Window | Flush::First) && window_ms.is_none() {
                let name = if *flush == Flush::Window { "window" } else { "first" };
                return Err(format!("{path}.flush: \"{name}\" needs window_ms"));
            }
        }
        TriggerSpec::AnyOf { triggers } => {
            if nested {
                return Err(format!("{path}: any_of cannot be nested"));
            }
            if triggers.len() < 2 || triggers.len() > MAX_ANY_OF {
                return Err(format!("{path}.triggers: needs 2 to {MAX_ANY_OF} triggers (got {})", triggers.len()));
            }
            for (i, t) in triggers.iter().enumerate() {
                check_trigger(&format!("{path}.triggers[{i}]"), t, true)?;
            }
        }
    }
    Ok(())
}

/// A relative path inside the project: no `..`, no root, no drive, no backslash, `.js` for scripts.
fn check_script_file(path: &str, file: &str) -> Result<(), String> {
    let bad = file.is_empty()
        || file.starts_with('/')
        || file.contains('\\')
        || file.contains('\0')
        || file.contains(':')
        || file.split('/').any(|l| l.is_empty() || l == "." || l == "..");
    if bad {
        return Err(format!("{path}: must be a relative path inside the project, without '..' (got {file:?})"));
    }
    if !file.starts_with("scripts/") || !file.ends_with(".js") {
        return Err(format!("{path}: must be a file scripts/<name>.js (got {file:?})"));
    }
    Ok(())
}

fn check_shape(path: &str, s: &ShapeSpec) -> Result<(), String> {
    match s {
        ShapeSpec::Template { template, .. } => {
            if template.trim().is_empty() {
                return Err(format!("{path}.template: is empty"));
            }
            if template.len() > MAX_TEMPLATE_BYTES {
                return Err(format!("{path}.template: is longer than {MAX_TEMPLATE_BYTES} bytes"));
            }
        }
        ShapeSpec::Jq { program } => {
            if program.trim().is_empty() {
                return Err(format!("{path}.program: is empty"));
            }
            if program.len() > MAX_TEMPLATE_BYTES {
                return Err(format!("{path}.program: is longer than {MAX_TEMPLATE_BYTES} bytes"));
            }
        }
        ShapeSpec::Script { file, source, .. } => match (file, source) {
            (Some(f), None) => check_script_file(&format!("{path}.file"), f)?,
            (None, Some(s)) if s.trim().is_empty() => return Err(format!("{path}.source: is empty")),
            (None, Some(s)) if s.len() > MAX_TEMPLATE_BYTES => {
                return Err(format!("{path}.source: is longer than {MAX_TEMPLATE_BYTES} bytes; use a file"));
            }
            (None, Some(_)) => {}
            _ => return Err(format!("{path}: a script has either file or source")),
        },
        ShapeSpec::Preset { name } => {
            return Err(format!("{path}: preset {name:?} is built in; a project file cannot declare a preset"));
        }
    }
    Ok(())
}

/// A topic with its `{{ }}` holes replaced by a letter, so the literal parts can be checked.
fn topic_literal(topic: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = topic;
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let j = after.find("}}").ok_or("has a '{{' without a closing '}}'")?;
        out.push('x');
        rest = &after[j + 2..];
    }
    if rest.contains("}}") {
        return Err("has a '}}' without an opening '{{'".into());
    }
    out.push_str(rest);
    Ok(out)
}

/// The number of parameters of a statement: the highest `$n` (PostgreSQL) or `@Pn` (SQL Server), else the number of `?` (MySQL), outside string literals, quoted names, comments and dollar-quoted text; an
/// error when a `;` ends the statement before more text follows (a script is not one statement) or `$0` is used.
pub fn sql_placeholders(sql: &str) -> Result<usize, String> {
    let b = sql.as_bytes();
    let (mut i, mut max, mut ended, mut marks) = (0, 0usize, false, 0usize);
    while i < b.len() {
        let c = b[i];
        if ended && !c.is_ascii_whitespace() && !(c == b'-' && b.get(i + 1) == Some(&b'-')) {
            return Err("one statement only: text follows a ';'".into());
        }
        match c {
            b'\'' | b'"' => {
                i += 1;
                while i < b.len() {
                    if b[i] == c {
                        if b.get(i + 1) == Some(&c) {
                            i += 1; // a doubled quote is a quote
                        } else {
                            break;
                        }
                    }
                    i += 1;
                }
                if i >= b.len() {
                    return Err("a quote is not closed".into());
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = sql[i + 2..].find("*/").ok_or("a comment is not closed")?;
                i += end + 3;
            }
            b';' => ended = true,
            // MySQL's placeholder (a PostgreSQL statement may use `?` as the jsonb operator: `$n` wins when there are any)
            b'?' => marks += 1,
            // SQL Server's placeholder `@P1`; `@@IDENTITY` and other `@@` names are not parameters
            b'@' => {
                if b.get(i + 1) == Some(&b'@') {
                    i += 1;
                } else if matches!(b.get(i + 1), Some(b'P' | b'p')) {
                    let digits = b[i + 2..].iter().take_while(|d| d.is_ascii_digit()).count();
                    if digits > 0 {
                        let n: usize =
                            sql[i + 2..i + 2 + digits].parse().map_err(|_| "a parameter number is too large")?;
                        if n == 0 || n > 64 {
                            return Err(format!("@P{n}: parameters are @P1 to @P64"));
                        }
                        max = max.max(n);
                        i += 1 + digits;
                    }
                }
            }
            b'$' => {
                let digits = b[i + 1..].iter().take_while(|d| d.is_ascii_digit()).count();
                if digits > 0 {
                    let n: usize = sql[i + 1..i + 1 + digits].parse().map_err(|_| "a parameter number is too large")?;
                    if n == 0 || n > 64 {
                        return Err(format!("${n}: parameters are $1 to $64"));
                    }
                    max = max.max(n);
                    i += digits;
                } else {
                    // $$ ... $$ or $tag$ ... $tag$
                    let tag_len = b[i + 1..].iter().take_while(|d| d.is_ascii_alphanumeric() || **d == b'_').count();
                    if b.get(i + 1 + tag_len) == Some(&b'$') {
                        let tag = &sql[i..i + tag_len + 2];
                        let end = sql[i + tag.len()..].find(tag).ok_or("dollar-quoted text is not closed")?;
                        i += tag.len() + end + tag.len() - 1;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(if max > 0 { max } else { marks.min(64) })
}

fn check_sink(path: &str, s: &SinkSpec) -> Result<(), String> {
    if !is_slug(s.connection(), 40) {
        return Err(format!("{path}.connection: must be the name of a connection (a slug)"));
    }
    match s {
        SinkSpec::Mqtt { topic, qos, .. } => {
            let lit = topic_literal(topic).map_err(|e| format!("{path}.topic: {e}"))?;
            let bad = lit.is_empty()
                || lit.contains(['+', '#', '\0'])
                || lit.starts_with('$')
                || lit.starts_with('/')
                || lit.ends_with('/')
                || lit.contains("//")
                || lit.len() > 1024;
            if bad {
                return Err(format!(
                    "{path}.topic: must be a publish topic: no '+' or '#', no '$' first, no empty level, at most 1024 bytes (got {topic:?})"
                ));
            }
            if *qos > 2 {
                return Err(format!("{path}.qos: must be 0, 1 or 2 (got {qos})"));
            }
        }
        SinkSpec::Http { path: p, headers, .. } => {
            let lit = topic_literal(p).map_err(|e| format!("{path}.path: {e}"))?;
            if lit.is_empty()
                || lit.len() > 2048
                || lit.contains(['\0', '\\', ' ', '#'])
                || lit.contains("://")
                || lit.starts_with("//")
                || lit.split(['/', '?']).any(|seg| seg == "..")
                || lit.chars().any(char::is_control)
            {
                return Err(format!(
                    "{path}.path: must be a path (and query) below the connection's base_url: no scheme, no '..', no '#' (got {p:?})"
                ));
            }
            if headers.len() > 32 {
                return Err(format!("{path}.headers: at most 32 headers"));
            }
            for (k, v) in headers {
                let token =
                    !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
                if !token || v.chars().any(|c| c.is_control()) {
                    return Err(format!("{path}.headers.{k}: not a valid header name or value"));
                }
                let low = k.to_ascii_lowercase();
                if ["host", "content-length", "transfer-encoding", "connection", "authorization", "idempotency-key"]
                    .contains(&low.as_str())
                {
                    return Err(format!(
                        "{path}.headers.{k}: set by the connection or by the engine, not by the stream"
                    ));
                }
            }
        }
        SinkSpec::Sql { statement, params, .. } => {
            if statement.trim().is_empty() || statement.len() > 8192 || statement.contains('\0') {
                return Err(format!("{path}.statement: must be one SQL statement of at most 8192 bytes"));
            }
            if params.len() > 64 {
                return Err(format!("{path}.params: at most 64 parameters"));
            }
            for (i, p) in params.iter().enumerate() {
                if p.is_empty() || p.len() > 128 || p.contains('\0') {
                    return Err(format!("{path}.params[{i}]: must be the name of a field, up to 128 bytes"));
                }
            }
            let used = sql_placeholders(statement).map_err(|e| format!("{path}.statement: {e}"))?;
            if used != params.len() {
                return Err(format!(
                    "{path}.params: the statement uses ${used} as its last parameter but {} are named (one field per $n, in order)",
                    params.len()
                ));
            }
        }
        SinkSpec::Kafka { topic, key, .. } => {
            let lit = topic_literal(topic).map_err(|e| format!("{path}.topic: {e}"))?;
            if !kafka_topic_ok(&lit) {
                return Err(format!(
                    "{path}.topic: must be a Kafka topic name: 1 to 249 characters of a-z A-Z 0-9 . _ - and not . or .. (got {topic:?})"
                ));
            }
            if let Some(k) = key {
                let lit = topic_literal(k).map_err(|e| format!("{path}.key: {e}"))?;
                if k.trim().is_empty() || lit.len() > 1024 || lit.contains('\0') {
                    return Err(format!(
                        "{path}.key: must be a template of at most 1024 bytes, or left out (got {k:?})"
                    ));
                }
            }
        }
        SinkSpec::Nats { subject, .. } => {
            let lit = topic_literal(subject).map_err(|e| format!("{path}.subject: {e}"))?;
            if !nats_subject_ok(&lit) {
                return Err(format!(
                    "{path}.subject: must be a subject to publish to: tokens joined by '.', none empty, no '*' or '>', no space, not starting with '$', at most 255 bytes (got {subject:?})"
                ));
            }
        }
        SinkSpec::File { path: p, rotate, max_files, header, .. } => {
            let lit = topic_literal(p).map_err(|e| format!("{path}.path: {e}"))?;
            if lit.is_empty()
                || lit.len() > 512
                || lit.starts_with('/')
                || lit.contains(['\0', '\\', ':'])
                || lit.split('/').any(|seg| seg.is_empty() || seg == ".." || seg == ".")
                || lit.chars().any(char::is_control)
            {
                return Err(format!(
                    "{path}.path: must be a relative file path under the connection's directory: no '..', no empty part (got {p:?})"
                ));
            }
            if let FileRotate::Size { max_bytes } = rotate {
                range(&format!("{path}.rotate.max_bytes"), *max_bytes, 1024, 1 << 40)?;
            }
            range(&format!("{path}.max_files"), *max_files, 0, 100_000)?;
            if header.as_deref().is_some_and(|h| h.contains(['\0', '\n', '\r'])) {
                return Err(format!("{path}.header: must be one line"));
            }
        }
    }
    Ok(())
}

/// A Kafka topic name (`a-z A-Z 0-9 . _ -`, 1 to 249 bytes, not `.` or `..`), as the brokers accept one.
pub fn kafka_topic_ok(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 249
        && t != "."
        && t != ".."
        && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A subject a message can be published to: tokens joined by `.`, none empty, no wildcard, no white space or control
/// character, not under `$` (`$JS.API` and `$SYS` are the server's own), at most 255 bytes.
pub fn nats_subject_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && !s.starts_with('$')
        && s.split('.').all(|tok| !tok.is_empty())
        && !s.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '*' | '>'))
}

fn check_delivery(path: &str, d: &DeliverySpec) -> Result<(), String> {
    range(&format!("{path}.max_bytes"), d.max_bytes, 1024 * 1024, 1 << 40)?;
    range(&format!("{path}.dead_max"), d.dead_max, 0, 100_000)?;
    if let Some(r) = &d.rate_limit {
        if !r.messages_per_s.is_finite() || r.messages_per_s <= 0.0 || r.messages_per_s > 100_000.0 {
            return Err(format!("{path}.rate_limit.messages_per_s: must be above 0 and at most 100000"));
        }
    }
    range(&format!("{path}.retry.initial_ms"), d.retry.initial_ms, 10, 3_600_000)?;
    range(&format!("{path}.retry.max_ms"), d.retry.max_ms, 10, 86_400_000)?;
    if d.retry.max_ms < d.retry.initial_ms {
        return Err(format!("{path}.retry.max_ms: must not be less than initial_ms"));
    }
    Ok(())
}

impl StreamSpec {
    /// The rules that need only this stream. `path` is `streams[<i>]` for the message.
    pub fn validate(&self, path: &str) -> Result<(), String> {
        let at = |rest: &str| format!("{path} ({}){rest}", self.id);
        if !is_slug(&self.id, 40) {
            let hint = if self.id.starts_with('_') {
                " (ids starting with '_' are reserved for the built-in presets)"
            } else {
                ""
            };
            return Err(format!("{path}.id: {:?} must be a slug of 1 to 40 characters [a-z0-9-]{hint}", self.id));
        }
        if let Some(n) = &self.name {
            if n.trim().is_empty() || n.chars().count() > 120 || n.chars().any(|c| c.is_control()) {
                return Err(at(".name: must be 1 to 120 printable characters"));
            }
        }
        let sel = &self.select;
        if sel.include.len() > MAX_PATTERNS || sel.exclude.len() > MAX_PATTERNS {
            return Err(at(&format!(".select: at most {MAX_PATTERNS} patterns per list")));
        }
        for (i, p) in sel.include.iter().enumerate() {
            check_pattern(p).map_err(|e| at(&format!(".select.include[{i}]: {e}")))?;
        }
        for (i, p) in sel.exclude.iter().enumerate() {
            check_pattern(p).map_err(|e| at(&format!(".select.exclude[{i}]: {e}")))?;
            if p.starts_with("event:") {
                return Err(at(&format!(".select.exclude[{i}]: events are selected, not excluded")));
            }
        }
        check_trigger(&at(".trigger"), &self.trigger, false)?;
        check_shape(&at(".shape"), &self.shape)?;
        check_sink(&at(".sink"), &self.sink)?;
        if !self.delivery.durable && self.sink.kind() != "mqtt" {
            return Err(at(&format!(
                ".delivery.durable: false (a memory queue) is only for an mqtt sink; an {} sink always queues in its outbox",
                self.sink.kind()
            )));
        }
        check_delivery(&at(".delivery"), &self.delivery)
    }
}

/// The project-only rules of the `streams` list: each stream, and unique ids.
pub fn validate_streams(streams: &[StreamSpec]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for (i, s) in streams.iter().enumerate() {
        s.validate(&format!("streams[{i}]"))?;
        if !seen.insert(s.id.as_str()) {
            return Err(format!("streams[{i}].id: {:?} is used by another stream", s.id));
        }
    }
    Ok(())
}

/// The rules that need the node: the connection of each sink exists and has the type of the sink, the number of
/// streams is within `streams.max_streams`. Returns warnings.
pub fn check_streams(streams: &[StreamSpec], node: &PollerConfig) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    if streams.len() as i64 > node.streams.max_streams {
        return Err(format!(
            "streams: {} streams, more than the node's streams.max_streams ({})",
            streams.len(),
            node.streams.max_streams
        ));
    }
    for (i, s) in streams.iter().enumerate() {
        let connection = s.sink.connection();
        match node.connections.get(connection) {
            None => {
                let known: Vec<&str> = node.connections.keys().map(String::as_str).collect();
                let known = if known.is_empty() {
                    "the node has none".to_string()
                } else {
                    format!("known: {}", known.join(", "))
                };
                return Err(format!(
                    "streams[{i}] ({}).sink.connection: no connection named {connection:?} in node.yaml ({known})",
                    s.id
                ));
            }
            Some(c) if !s.sink.accepts(c.kind()) => {
                return Err(format!(
                    "streams[{i}] ({}).sink.connection: {connection:?} is a {} connection, the sink is {}",
                    s.id,
                    c.kind(),
                    s.sink.kind()
                ));
            }
            Some(_) => {}
        }
    }
    warnings.extend(stream_warnings(streams, node));
    Ok(warnings)
}

/// One warning per enabled stream while the node's `streams.enabled` is false (none of them runs).
pub fn stream_warnings(streams: &[StreamSpec], node: &PollerConfig) -> Vec<String> {
    let mut w = Vec::new();
    for s in streams.iter().filter(|s| s.enabled) {
        if !node.streams.enabled {
            w.push(format!("stream {}: loaded, but streams.enabled is false in node.yaml", s.id));
        }
    }
    w
}

#[cfg(test)]
mod tests {
    use super::sql_placeholders;

    #[test]
    fn placeholders_are_counted_outside_quotes_comments_and_dollar_quotes() {
        assert_eq!(sql_placeholders("INSERT INTO t VALUES ($1, $2::text, $3)").unwrap(), 3);
        assert_eq!(sql_placeholders("SELECT 1").unwrap(), 0);
        assert_eq!(sql_placeholders("SELECT '$9', \"$8\", 'it''s $7' -- $6\n, $1").unwrap(), 1);
        assert_eq!(sql_placeholders("SELECT /* $5 */ $2, $$ $4 $$, $q$ $3 $q$").unwrap(), 2);
        assert_eq!(sql_placeholders("SELECT $1; ").unwrap(), 1);
        assert_eq!(sql_placeholders("SELECT $1; -- done").unwrap(), 1);
        assert!(sql_placeholders("SELECT $1; SELECT $2").unwrap_err().contains("one statement"));
        assert!(sql_placeholders("SELECT 'open").is_err());
        assert!(sql_placeholders("SELECT /* open").is_err());
        assert!(sql_placeholders("SELECT $0").is_err());
        assert!(sql_placeholders("SELECT $65").is_err());
        // SQL Server's @P1 (and not the @@ globals, nor a variable that merely starts with P)
        assert_eq!(sql_placeholders("INSERT INTO t VALUES (@P1, CAST(@P2 AS float), @@IDENTITY, @Plant)").unwrap(), 2);
        assert_eq!(sql_placeholders("SELECT '@P9', @p3").unwrap(), 3);
        assert!(sql_placeholders("SELECT @P0").is_err());
        // MySQL's `?`, outside quotes; a PostgreSQL statement with `$n` ignores the jsonb operator `?`
        assert_eq!(sql_placeholders("INSERT INTO t VALUES (?, CAST(? AS SIGNED), 'a?b')").unwrap(), 2);
        assert_eq!(sql_placeholders("SELECT $1 WHERE doc ? 'k'").unwrap(), 1);
    }

    #[test]
    fn a_sql_sink_and_its_connection_are_checked() {
        use super::*;
        let sink = |statement: &str, params: &[&str]| SinkSpec::Sql {
            connection: "db".into(),
            statement: statement.into(),
            params: params.iter().map(|p| p.to_string()).collect(),
        };
        assert!(check_sink("s", &sink("INSERT INTO t VALUES ($1::text, $2::float8)", &["tag", "value"])).is_ok());
        let e = check_sink("s", &sink("INSERT INTO t VALUES ($1, $2)", &["tag"])).unwrap_err();
        assert!(e.contains("params"), "{e}");
        assert!(check_sink("s", &sink("", &[])).is_err());
        assert!(check_sink("s", &sink("DELETE FROM t; DROP TABLE t", &[])).is_err());
        let conn = |v: serde_json::Value| {
            let c: ConnectionCfg = serde_json::from_value(v).unwrap();
            validate_connections(&BTreeMap::from([("db".to_string(), c)]))
        };
        let ok =
            serde_json::json!({"type": "postgres", "host": "db.example", "database": "plant", "user_env": "PG_USER"});
        assert!(conn(ok.clone()).is_ok());
        let mut bad = ok.clone();
        bad["user_env"] = "postgres".into();
        assert!(
            conn(bad).is_ok(),
            "a plain word is a valid variable name; the secret check is on spaces and punctuation"
        );
        let mut bad = ok.clone();
        bad["user_env"] = "my user!".into();
        assert!(conn(bad).unwrap_err().contains("user_env"));
        let mut bad = ok.clone();
        bad["tls"] = false.into();
        bad["ca_file"] = "/etc/ca.pem".into();
        assert!(conn(bad).unwrap_err().contains("ca_file"));
        let ms = serde_json::json!({"type": "sqlserver", "host": "db", "database": "plant", "user_env": "MS_USER"});
        assert!(conn(ms.clone()).is_ok());
        let mut bad = ms.clone();
        bad["tls"] = false.into();
        bad["trust_server_certificate"] = true.into();
        assert!(conn(bad).unwrap_err().contains("need tls"));
        let mut bad = ms;
        bad["ca_file"] = "/ca.pem".into();
        bad["trust_server_certificate"] = true.into();
        assert!(conn(bad).unwrap_err().contains("choose one"));
        assert!(sink("SELECT 1", &[]).accepts("sqlserver"));
        // MySQL and MariaDB (D-602): the same knobs as SQL Server, the same rules
        let my = serde_json::json!({"type": "mysql", "host": "db", "database": "plant", "user_env": "MY_USER"});
        assert!(conn(my.clone()).is_ok(), "TLS is the default, and it is built");
        let mut with_ca = my.clone();
        with_ca["ca_file"] = "/etc/ca.pem".into();
        assert!(conn(with_ca.clone()).is_ok());
        let mut trusting = my.clone();
        trusting["trust_server_certificate"] = true.into();
        assert!(conn(trusting.clone()).is_ok());
        let mut both = with_ca.clone();
        both["trust_server_certificate"] = true.into();
        assert!(conn(both).unwrap_err().contains("choose one"));
        let mut empty = my.clone();
        empty["ca_file"] = "".into();
        assert!(conn(empty).unwrap_err().contains("must be a file path"));
        let mut plain = my;
        plain["tls"] = false.into();
        assert!(conn(plain.clone()).is_ok(), "tls: false is still allowed, on purpose");
        plain["ca_file"] = "/ca.pem".into();
        assert!(conn(plain.clone()).unwrap_err().contains("need tls"));
        plain.as_object_mut().unwrap().remove("ca_file");
        plain["trust_server_certificate"] = true.into();
        assert!(conn(plain).unwrap_err().contains("need tls"));
        assert!(sink("SELECT 1", &[]).accepts("postgres") && sink("SELECT 1", &[]).accepts("mysql"));
        assert!(!sink("SELECT 1", &[]).accepts("http"));
        let mut bad = ok;
        bad["password"] = "secret".into();
        assert!(serde_json::from_value::<ConnectionCfg>(bad).is_err(), "no field for a password");
    }

    use super::*;
    use serde_json::json;

    fn sink_of(v: serde_json::Value) -> SinkSpec {
        serde_json::from_value(v).unwrap()
    }

    fn connection(v: serde_json::Value) -> Result<(), String> {
        let c: ConnectionCfg = serde_json::from_value(v).map_err(|e| e.to_string())?;
        validate_connections(&BTreeMap::from([("bus".to_string(), c)]))
    }

    #[test]
    fn a_kafka_sink_names_a_topic_and_a_key_and_a_nats_sink_a_subject() {
        let kafka = |topic: &str, key: Option<&str>| {
            let mut v = json!({"type": "kafka", "connection": "bus", "topic": topic});
            if let Some(k) = key {
                v["key"] = k.into();
            }
            check_sink("s", &sink_of(v))
        };
        assert!(kafka("plant-a.data_1", None).is_ok());
        assert!(kafka("plant-{{device | slug}}", Some("{{channel}}/{{device}}")).is_ok());
        assert!(kafka("{{path}}", Some("{{path}}")).is_ok(), "a hole is checked when it is rendered");
        for bad in ["", ".", "..", "a/b", "a b", "a+b", "a#b", "ü", &"x".repeat(250)] {
            let e = kafka(bad, None).unwrap_err();
            assert!(e.contains("sink.topic") || e.contains(".topic"), "{bad:?}: {e}");
        }
        assert!(kafka("a{{", None).unwrap_err().contains("closing"));
        assert!(kafka("t", Some("  ")).unwrap_err().contains(".key"));
        assert!(kafka("t", Some("{{x")).unwrap_err().contains(".key"));
        assert!(kafka("t", Some(&"k".repeat(1025))).unwrap_err().contains(".key"));
        let s = sink_of(json!({"type": "kafka", "connection": "bus", "topic": "t", "key": "k"}));
        assert_eq!((s.kind(), s.target(), s.connection()), ("kafka", "t", "bus"));
        assert!(s.accepts("kafka") && !s.accepts("nats") && !s.accepts("mqtt"));
        // a sink field it does not know is refused, as for every sink
        assert!(serde_json::from_value::<SinkSpec>(
            json!({"type": "kafka", "connection": "bus", "topic": "t", "acks": 0})
        )
        .is_err());
        assert!(serde_json::from_value::<SinkSpec>(
            json!({"type": "nats", "connection": "bus", "subject": "s", "durable": false})
        )
        .is_err());

        let nats =
            |subject: &str| check_sink("s", &sink_of(json!({"type": "nats", "connection": "bus", "subject": subject})));
        assert!(nats("plant.a.data").is_ok());
        assert!(nats("plant.{{device | slug}}.data").is_ok());
        for bad in
            ["", "a..b", ".a", "a.", "a.*", "a.>", ">", "a b", "$JS.API.INFO", "$SYS.REQ.SERVER.PING", &"x".repeat(256)]
        {
            assert!(nats(bad).unwrap_err().contains(".subject"), "{bad:?}");
        }
        let s = sink_of(json!({"type": "nats", "connection": "bus", "subject": "a.b"}));
        assert_eq!((s.kind(), s.target(), s.connection()), ("nats", "a.b", "bus"));
        assert!(s.accepts("nats") && !s.accepts("kafka"));
    }

    #[test]
    fn neither_sink_can_run_from_memory_only() {
        for sink in [
            json!({"type": "kafka", "connection": "bus", "topic": "t"}),
            json!({"type": "nats", "connection": "bus", "subject": "s"}),
        ] {
            let mut stream = good();
            stream["sink"] = sink;
            stream["delivery"] = json!({"durable": false});
            let e = problem(stream);
            assert!(e.contains("memory queue") && e.contains("only for an mqtt sink"), "{e}");
        }
    }

    #[test]
    fn a_kafka_connection_is_checked_and_holds_no_secret() {
        let ok = json!({"type": "kafka", "brokers": ["kafka-1.example:9092", "kafka-2.example", "[::1]:9093"]});
        assert!(connection(ok.clone()).is_ok());
        let with = |k: &str, v: serde_json::Value| {
            let mut c = ok.clone();
            c[k] = v;
            c
        };
        for bad in [
            json!([]),
            json!(["kafka://host:9092"]),
            json!(["host:99999"]),
            json!(["host:0"]),
            json!(["host/path"]),
            json!(["user@host:9092"]),
            json!([""]),
            json!(["a b:9092"]),
            json!(["a:b:9092"]),
        ] {
            assert!(connection(with("brokers", bad.clone())).unwrap_err().contains("brokers"), "{bad}");
        }
        // SASL: the login is in environment variables, and a password in the clear needs TLS
        let sasl = |mechanism: &str, tls: bool| {
            let mut c = ok.clone();
            c["sasl"] = mechanism.into();
            c["tls"] = tls.into();
            c["user_env"] = "KAFKA_USER".into();
            c["password_env"] = "KAFKA_PASSWORD".into();
            c
        };
        assert!(connection(sasl("scram_sha_256", false)).is_ok(), "a hashed password may cross a closed network");
        assert!(connection(sasl("scram_sha_512", true)).is_ok());
        assert!(connection(sasl("plain", true)).is_ok());
        assert!(connection(sasl("plain", false)).unwrap_err().contains("plain sends the password as it is"));
        let mut c = sasl("scram_sha_256", true);
        c.as_object_mut().unwrap().remove("password_env");
        assert!(connection(c).unwrap_err().contains("needs user_env and password_env"));
        let mut c = ok.clone();
        c["user_env"] = "KAFKA_USER".into();
        assert!(connection(c).unwrap_err().contains("need a sasl mechanism"));
        let mut c = sasl("plain", true);
        c["password_env"] = "my secret!".into();
        assert!(connection(c).unwrap_err().contains("NAME of an environment variable"));
        let mut c = sasl("plain", true);
        c["password"] = "hunter2".into();
        assert!(serde_json::from_value::<ConnectionCfg>(c).is_err(), "no field for a password");
        assert!(connection(with("ca_file", "/etc/ca.pem".into())).unwrap_err().contains("ca_file: needs tls"));
        let mut c = with("ca_file", "/etc/ca.pem".into());
        c["tls"] = true.into();
        assert!(connection(c).is_ok());
        assert!(connection(with("timeout_ms", 50.into())).unwrap_err().contains("timeout_ms"));
        assert!(connection(with("sasl", "gssapi".into())).is_err(), "only the mechanisms the client has");
        // the defaults are what the docs say
        let c: ConnectionCfg = serde_json::from_value(ok).unwrap();
        let ConnectionCfg::Kafka { tls, sasl, timeout_ms, .. } = &c else { panic!("a kafka connection") };
        assert_eq!((*tls, *sasl, *timeout_ms), (false, KafkaSasl::None, 10_000));
        assert_eq!(c.kind(), "kafka");
        // and it round-trips: what is written is what is read
        let back: ConnectionCfg = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn a_nats_connection_is_checked_and_holds_no_secret() {
        let ok = json!({"type": "nats", "servers": ["nats://nats-1.example:4222", "nats://nats-2.example", "tls://[::1]:4223"]});
        assert!(connection(ok.clone()).is_ok());
        let with = |k: &str, v: serde_json::Value| {
            let mut c = ok.clone();
            c[k] = v;
            c
        };
        for bad in [
            json!([]),
            json!(["host:4222"]),
            json!(["http://host:4222"]),
            json!(["nats://user:pass@host:4222"]),
            json!(["nats://token@host"]),
            json!(["nats://host:4222/path"]),
            json!(["nats://"]),
            json!(["ws://host"]),
        ] {
            assert!(connection(with("servers", bad.clone())).unwrap_err().contains("servers"), "{bad}");
        }
        // a token or a password is read from the environment and needs TLS (the field, or every address tls://)
        let token = |tls: bool, servers: serde_json::Value| {
            let mut c = ok.clone();
            c["servers"] = servers;
            c["tls"] = tls.into();
            c["auth"] = "token_env".into();
            c["token_env"] = "NATS_TOKEN".into();
            c
        };
        assert!(connection(token(true, json!(["nats://a"]))).is_ok());
        assert!(connection(token(false, json!(["tls://a", "tls://b:4223"]))).is_ok());
        assert!(connection(token(false, json!(["nats://a"]))).unwrap_err().contains("set tls: true"));
        assert!(connection(token(false, json!(["tls://a", "nats://b"]))).unwrap_err().contains("set tls: true"));
        let mut c = token(true, json!(["nats://a"]));
        c["token_env"] = "the-token-itself!".into();
        assert!(connection(c).unwrap_err().contains("NAME of an environment variable"));
        let mut c = token(true, json!(["nats://a"]));
        c.as_object_mut().unwrap().remove("token_env");
        assert!(connection(c).unwrap_err().contains("needs token_env"));
        let user = |extra: serde_json::Value| {
            let mut c = ok.clone();
            c["tls"] = true.into();
            c["auth"] = "user_env".into();
            for (k, v) in extra.as_object().unwrap() {
                c[k] = v.clone();
            }
            c
        };
        assert!(connection(user(json!({"user_env": "U", "password_env": "P"}))).is_ok());
        assert!(connection(user(json!({"user_env": "U"}))).unwrap_err().contains("needs user_env and password_env"));
        assert!(connection(user(json!({"user_env": "U", "password_env": "P", "token_env": "T"}))).is_err());
        let mut c = ok.clone();
        c["token_env"] = "T".into();
        assert!(connection(c).unwrap_err().contains("need auth"));
        assert!(
            serde_json::from_value::<ConnectionCfg>(with("token", "s3cret".into())).is_err(),
            "no field for a token"
        );
        assert!(serde_json::from_value::<ConnectionCfg>(with("password", "s3cret".into())).is_err());
        assert!(connection(with("ca_file", "/etc/ca.pem".into())).unwrap_err().contains("ca_file: needs tls"));
        let mut c = with("servers", json!(["tls://a"]));
        c["ca_file"] = "/etc/ca.pem".into();
        assert!(connection(c).is_ok());
        assert!(connection(with("timeout_ms", 50.into())).unwrap_err().contains("timeout_ms"));
        let c: ConnectionCfg = serde_json::from_value(ok).unwrap();
        let ConnectionCfg::Nats { tls, auth, timeout_ms, .. } = &c else { panic!("a nats connection") };
        assert_eq!((*tls, *auth, *timeout_ms), (false, NatsAuth::None, 5_000));
        assert_eq!(c.kind(), "nats");
        let back: ConnectionCfg = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn a_stream_of_each_new_sink_loads_with_its_connection_and_only_with_its_own_kind() {
        let mut node = PollerConfig::default();
        node.connections.insert(
            "k".into(),
            serde_json::from_value(json!({"type": "kafka", "brokers": ["kafka.example:9092"]})).unwrap(),
        );
        node.connections.insert(
            "n".into(),
            serde_json::from_value(json!({"type": "nats", "servers": ["nats://nats.example"]})).unwrap(),
        );
        node.connections
            .insert("m".into(), serde_json::from_value(json!({"type": "mqtt", "host": "mqtt.example"})).unwrap());
        let stream = |sink: serde_json::Value| {
            let mut s = good();
            s["sink"] = sink;
            stream_of(s)
        };
        let k = stream(json!({"type": "kafka", "connection": "k", "topic": "t"}));
        let n = stream(json!({"type": "nats", "connection": "n", "subject": "a.b"}));
        validate_streams(std::slice::from_ref(&k)).unwrap();
        validate_streams(std::slice::from_ref(&n)).unwrap();
        check_streams(&[k.clone(), n.clone()], &node).unwrap();
        // a kafka sink on a nats connection, a nats sink on a kafka connection, and either on an mqtt one
        for (sink, wrong) in [
            (json!({"type": "kafka", "connection": "n", "topic": "t"}), "n"),
            (json!({"type": "nats", "connection": "k", "subject": "a.b"}), "k"),
            (json!({"type": "kafka", "connection": "m", "topic": "t"}), "m"),
            (json!({"type": "mqtt", "connection": "k", "topic": "t"}), "k"),
        ] {
            let e = check_streams(&[stream(sink)], &node).unwrap_err();
            assert!(e.contains(&format!("{wrong:?} is a")), "{e}");
        }
    }

    fn stream_of(v: serde_json::Value) -> StreamSpec {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn path_patterns_follow_the_rfc() {
        let m = path_pattern_matches;
        assert!(m("Plant A/**", "Plant A/PLC1/T1") && m("Plant A/**", "Plant A/PLC1/G.T1"));
        assert!(m("Plant B/PLC1/FLOW_*", "Plant B/PLC1/FLOW_IN") && !m("Plant B/PLC1/FLOW_*", "Plant B/PLC1/OTHER"));
        assert!(!m("Plant A/*", "Plant A/PLC1/T1"), "* stays inside one level");
        assert!(m("Plant A/*/T?", "Plant A/PLC1/T1") && !m("Plant A/*/T?", "Plant A/PLC1/T12"));
        assert!(
            m("**/_Debug*", "Plant A/PLC1/_Debug7")
                && m("**/T1", "A/B/T1")
                && m("a/**/z", "a/z")
                && m("a/**/z", "a/b/c/z")
        );
        assert!(!m("plant a/**", "Plant A/PLC1/T1"), "case-sensitive");
        assert!(m("A/B/*x*y", "A/B/zzxqqy") && !m("A/B/*x*y", "A/B/zzyqqx") && m("A/B/a*", "A/B/a"));
        assert!(m("A/B/c.*", "A/B/c.t") && !m("A/B/c.*", "A/B/ct"), "a dot is a dot");
    }

    #[test]
    fn a_pattern_reaches_a_device_with_no_tag_yet() {
        let r = path_pattern_reaches;
        assert!(
            r("Plant A/**", "Plant A/PLC1") && r("Plant A/PLC1/*", "Plant A/PLC1") && r("*/PLC1/T", "Plant A/PLC1")
        );
        assert!(!r("Plant B/**", "Plant A/PLC1") && !r("Plant A/PLC2/*", "Plant A/PLC1"));
        assert!(!r("Plant A/PLC1", "Plant A/PLC1"), "a pattern that ends at the device names no tag below it");
    }

    fn stream(v: serde_json::Value) -> Result<StreamSpec, String> {
        serde_json::from_value::<StreamSpec>(v).map_err(|e| e.to_string())
    }

    fn good() -> serde_json::Value {
        json!({"id": "plant-a-json", "name": "Plant A to the historian",
               "select": {"include": ["Plant A/**"], "exclude": ["**/_Debug*"]},
               "trigger": {"kind": "on_change", "deadband": {"percent": 0.5}, "heartbeat_ms": 60000},
               "shape": {"kind": "template", "content_type": "json", "template": "{\"v\": {{value}}}"},
               "sink": {"type": "mqtt", "connection": "historian", "topic": "plant-a/{{device.name | slug}}/data"}})
    }

    fn with(path: &[&str], v: serde_json::Value) -> serde_json::Value {
        let mut base = good();
        let mut cur = &mut base;
        for k in &path[..path.len() - 1] {
            cur = &mut cur[*k];
        }
        cur[path[path.len() - 1]] = v;
        base
    }

    fn problem(v: serde_json::Value) -> String {
        match stream(v) {
            Ok(s) => s.validate("streams[0]").expect_err("expected a validation error"),
            Err(e) => e,
        }
    }

    #[test]
    fn the_rfc_example_is_valid_and_round_trips() {
        let s = stream(good()).unwrap();
        s.validate("streams[0]").unwrap();
        assert_eq!(s.delivery, DeliverySpec::default());
        assert!(s.enabled);
        let back = serde_json::to_value(&s).unwrap();
        assert_eq!(stream(back.clone()).unwrap(), s);
        // defaults are written out for delivery, left out for the optional parts
        assert!(back["select"].get("system").is_none());
    }

    #[test]
    fn ids_are_slugs_and_underscore_is_reserved() {
        for bad in ["", "A", "a b", "a_b", "_json", "-a", &"x".repeat(41)] {
            assert!(problem(with(&["id"], json!(bad))).contains("slug"), "{bad}");
        }
        assert!(problem(with(&["id"], json!("_iot"))).contains("reserved"));
        for ok in ["a", "plant-a-1", &"x".repeat(40)] {
            stream(with(&["id"], json!(ok))).unwrap().validate("s").unwrap();
        }
    }

    #[test]
    fn duplicate_ids_are_refused() {
        let a = stream(good()).unwrap();
        let e = validate_streams(&[a.clone(), a]).unwrap_err();
        assert!(e.contains("streams[1].id") && e.contains("another stream"), "{e}");
    }

    #[test]
    fn patterns() {
        for ok in [
            "Plant A/**",
            "Plant A/PLC1/FLOW_*",
            "group:Plant A/PLC1/Pumps",
            "device:Plant A/PLC1",
            "a/?b/c",
            "event:device_status_changed",
        ] {
            check_pattern(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for (bad, why) in [
            ("", "empty"),
            ("a//b", "empty level"),
            ("/a", "empty level"),
            ("a/", "empty level"),
            ("a/b**", "whole level"),
            ("group:", "no path"),
            ("event:nope", "unknown event"),
            ("a\nb", "control"),
        ] {
            let e = check_pattern(bad).expect_err(bad);
            assert!(e.contains(why), "{bad}: {e}");
        }
        assert!(problem(with(&["select", "exclude"], json!(["event:device_status_changed"]))).contains("not excluded"));
    }

    #[test]
    fn triggers() {
        let p = |t: serde_json::Value| problem(with(&["trigger"], t));
        assert!(p(json!({"kind": "interval", "every_ms": 10})).contains("below the floor of 50"));
        assert!(p(json!({"kind": "interval", "every_ms": 1000, "offset_ms": 1000})).contains("offset_ms"));
        assert!(p(json!({"kind": "on_change", "deadband": {"percent": 101}})).contains("at most 100"));
        assert!(p(json!({"kind": "on_change", "deadband": {"absolute": -1}})).contains("at least 0"));
        assert!(p(json!({"kind": "on_change", "heartbeat_ms": 49})).contains("floor"));
        assert!(p(json!({"kind": "event", "events": []})).contains("at least one"));
        assert!(p(json!({"kind": "event", "events": ["nope"]})).contains("unknown event"));
        assert!(p(json!({"kind": "batch"})).contains("window_ms, max_samples or both"));
        assert!(p(json!({"kind": "batch", "max_samples": 10, "flush": "window"})).contains("needs window_ms"));
        assert!(p(json!({"kind": "batch", "window_ms": 100, "flush": "count"})).contains("needs max_samples"));
        assert!(p(json!({"kind": "batch", "max_samples": 5, "flush": "first"})).contains("\"first\" needs window_ms"));
        assert!(p(json!({"kind": "any_of", "triggers": [{"kind": "quality_change"}]})).contains("2 to 8"));
        let nested = json!({"kind": "any_of", "triggers": [{"kind": "quality_change"},
            {"kind": "any_of", "triggers": [{"kind": "quality_change"}, {"kind": "interval", "every_ms": 1000}]}]});
        assert!(p(nested).contains("cannot be nested"));
        assert!(p(json!({"kind": "interval", "every_ms": 1000, "bogus": 1})).contains("unknown field"));
        assert!(p(json!({"kind": "cron"})).contains("unknown variant"));
        for ok in [
            json!({"kind": "interval", "every_ms": 5000, "align": "wall_clock", "offset_ms": 1000}),
            json!({"kind": "quality_change", "to": "bad"}),
            json!({"kind": "event", "events": ["device_status_changed"], "include_values": true}),
            json!({"kind": "batch", "window_ms": 1000, "max_samples": 500, "flush": "first"}),
            json!({"kind": "any_of", "triggers": [{"kind": "on_change"}, {"kind": "interval", "every_ms": 60000}]}),
        ] {
            stream(with(&["trigger"], ok.clone())).unwrap().validate("s").unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
    }

    #[test]
    fn shapes() {
        let p = |t: serde_json::Value| problem(with(&["shape"], t));
        assert!(p(json!({"kind": "template", "template": "  "})).contains("is empty"));
        assert!(p(json!({"kind": "jq", "program": ""})).contains("is empty"));
        assert!(p(json!({"kind": "script"})).contains("either file or source"));
        assert!(p(json!({"kind": "script", "file": "scripts/a.js", "source": "x"})).contains("either file or source"));
        for bad in [
            "/etc/passwd",
            "scripts/../x.js",
            "scripts\\a.js",
            "C:/a.js",
            "other/a.js",
            "scripts/a.txt",
            "scripts//a.js",
        ] {
            let e = p(json!({"kind": "script", "file": bad}));
            assert!(e.contains("shape.file"), "{bad}: {e}");
        }
        assert!(p(json!({"kind": "preset", "name": "iot_gateway"})).contains("built in"));
        for ok in [
            json!({"kind": "script", "file": "scripts/plant-a.js", "persist": true}),
            json!({"kind": "script", "source": "export default function shape(f){return null}"}),
            json!({"kind": "jq", "program": ".samples | length"}),
        ] {
            stream(with(&["shape"], ok.clone())).unwrap().validate("s").unwrap();
        }
    }

    #[test]
    fn mqtt_topics() {
        let p = |t: &str| problem(with(&["sink", "topic"], json!(t)));
        for bad in ["", "a/+", "a/#", "$SYS/x", "/a", "a/", "a//b", "a\0b"] {
            assert!(p(bad).contains("sink.topic"), "{bad}");
        }
        assert!(p("a/{{device").contains("without a closing"));
        assert!(p("a/device}}").contains("without an opening"));
        assert!(problem(with(&["sink", "qos"], json!(3))).contains("qos"));
        assert!(problem(with(&["sink", "connection"], json!("My Broker"))).contains("connection"));
        for ok in ["a", "plant/{{device.name}}/{{tag | slug}}", "{{stream.id}}"] {
            stream(with(&["sink", "topic"], json!(ok))).unwrap().validate("s").unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
    }

    #[test]
    fn no_credentials_or_hosts_in_a_stream() {
        // a stream names a connection; every struct refuses unknown keys, so a password, a token or a host cannot appear
        for (path, key) in
            [(vec!["sink"], "password"), (vec!["sink"], "host"), (vec!["sink"], "url"), (vec!["select"], "token")]
        {
            let mut v = good();
            let mut cur = &mut v;
            for k in &path {
                cur = &mut cur[*k];
            }
            cur[key] = json!("x");
            assert!(problem(v).contains("unknown field"), "{key}");
        }
    }

    #[test]
    fn delivery() {
        let p = |v: serde_json::Value| problem(with(&["delivery"], v));
        assert!(p(json!({"max_bytes": 10})).contains("max_bytes"));
        assert!(p(json!({"rate_limit": {"messages_per_s": 0}})).contains("above 0"));
        assert!(p(json!({"retry": {"initial_ms": 1000, "max_ms": 500}})).contains("less than initial_ms"));
        assert!(p(json!({"drop": "random"})).contains("unknown variant"));
        stream(with(
            &["delivery"],
            json!({"durable": false, "drop": "newest", "rate_limit": {"messages_per_s": 200.0}}),
        ))
        .unwrap()
        .validate("s")
        .unwrap();
    }

    #[test]
    fn http_and_file_sinks() {
        let sink = |v: serde_json::Value| {
            let mut j = good();
            j["sink"] = v;
            stream(j).and_then(|s| s.validate("s"))
        };
        sink(json!({"type": "http", "connection": "erp", "path": "v1/{{device | slug}}/data?src=opencap",
                    "method": "PUT", "headers": {"X-Site": "a"}}))
        .unwrap();
        sink(json!({"type": "file", "connection": "exports", "path": "{{device | slug}}/data.csv",
                    "rotate": {"by": "size", "max_bytes": 1048576}, "max_files": 5, "header": "ts,tag,value"}))
        .unwrap();
        sink(json!({"type": "file", "connection": "exports", "path": "a.log", "rotate": {"by": "daily"}})).unwrap();
        let bad = |v: serde_json::Value| sink(v).unwrap_err();
        assert!(
            bad(json!({"type": "http", "connection": "e", "path": "https://evil.example/x"})).contains("sink.path")
                || bad(json!({"type": "http", "connection": "e", "path": "https://evil.example/x"})).contains(".path")
        );
        assert!(bad(json!({"type": "http", "connection": "e", "path": "../x"})).contains("'..'"));
        assert!(bad(json!({"type": "http", "connection": "e", "path": "x", "method": "DELETE"}))
            .contains("unknown variant"));
        assert!(bad(json!({"type": "http", "connection": "e", "path": "x", "headers": {"Authorization": "Bearer x"}}))
            .contains("set by the connection"));
        assert!(bad(json!({"type": "http", "connection": "e", "path": "x", "headers": {"Bad Name": "x"}}))
            .contains("not a valid header"));
        assert!(bad(json!({"type": "file", "connection": "e", "path": "/etc/x"})).contains("relative"));
        assert!(bad(json!({"type": "file", "connection": "e", "path": "a/../../x"})).contains("relative"));
        assert!(bad(json!({"type": "file", "connection": "e", "path": "a", "rotate": {"by": "size", "max_bytes": 5}}))
            .contains("rotate.max_bytes"));
        assert!(bad(json!({"type": "file", "connection": "e", "path": "a", "header": "x\ny"})).contains("one line"));
        // a memory queue is an MQTT notion
        let mut j = good();
        j["sink"] = json!({"type": "file", "connection": "e", "path": "a"});
        j["delivery"] = json!({"durable": false});
        assert!(stream(j).and_then(|s| s.validate("s")).unwrap_err().contains("only for an mqtt sink"));
    }

    #[test]
    fn http_and_file_connections() {
        let conns = |v: serde_json::Value| -> Result<(), String> {
            let m: BTreeMap<String, ConnectionCfg> = serde_json::from_value(v).map_err(|e| e.to_string())?;
            validate_connections(&m)
        };
        conns(json!({"erp": {"type": "http", "base_url": "https://erp.example/api/", "auth": "bearer_env",
                             "token_env": "ERP_TOKEN", "timeout_ms": 5000},
                     "wh": {"type": "http", "base_url": "http://10.0.0.5:8080", "auth": "basic_env",
                            "username": "u", "password_env": "WH_PW"},
                     "exports": {"type": "file", "directory": "/var/lib/opencap/exports"}}))
        .unwrap();
        for (v, want) in [
            (json!({"e": {"type": "http", "base_url": "ftp://x"}}), "base_url"),
            (json!({"e": {"type": "http", "base_url": "https://user:pw@x/"}}), "base_url"),
            (json!({"e": {"type": "http", "base_url": "https://x/?a=1"}}), "base_url"),
            (json!({"e": {"type": "http", "base_url": "https://x", "auth": "bearer_env"}}), "token_env"),
            (
                json!({"e": {"type": "http", "base_url": "https://x", "auth": "basic_env", "username": "u"}}),
                "basic_env",
            ),
            (json!({"e": {"type": "http", "base_url": "https://x", "token_env": "T"}}), "need auth"),
            (
                json!({"e": {"type": "http", "base_url": "https://x", "auth": "bearer_env", "token_env": "s3cr3t pass"}}),
                "NAME",
            ),
            (json!({"e": {"type": "http", "base_url": "https://x", "timeout_ms": 5}}), "timeout_ms"),
            (json!({"e": {"type": "http", "base_url": "https://x", "token": "x"}}), "unknown field"),
            (json!({"e": {"type": "file", "directory": ""}}), "directory"),
        ] {
            let e = conns(v.clone()).unwrap_err();
            assert!(e.contains(want), "{v}: {e}");
        }
    }

    #[test]
    fn a_sink_needs_a_connection_of_its_own_type() {
        let mut j = good();
        j["sink"] = json!({"type": "http", "connection": "historian", "path": "x"});
        let s = stream(j).unwrap();
        let mut node = PollerConfig::default();
        node.connections.insert(
            "historian".into(),
            ConnectionCfg::Mqtt {
                host: "h".into(),
                port: 1883,
                tls: false,
                username: None,
                password_env: None,
                client_id: None,
            },
        );
        let e = check_streams(std::slice::from_ref(&s), &node).unwrap_err();
        assert!(e.contains("is a mqtt connection, the sink is http"), "{e}");
    }

    #[test]
    fn connections_and_node_limits() {
        let conns = |v: serde_json::Value| -> Result<(), String> {
            let m: BTreeMap<String, ConnectionCfg> = serde_json::from_value(v).map_err(|e| e.to_string())?;
            validate_connections(&m)
        };
        conns(json!({"historian": {"type": "mqtt", "host": "192.0.2.30", "port": 8883, "tls": true,
                                   "username": "opencap", "password_env": "HISTORIAN_PASSWORD"}}))
        .unwrap();
        assert!(conns(json!({"Hist": {"type": "mqtt", "host": "h"}})).unwrap_err().contains("slug"));
        assert!(conns(json!({"h": {"type": "mqtt", "host": "mqtts://h"}})).unwrap_err().contains("without scheme"));
        assert!(conns(json!({"h": {"type": "mqtt", "host": "h", "port": 0}})).unwrap_err().contains("port"));
        assert!(conns(json!({"h": {"type": "mqtt", "host": "h", "password_env": "s3cr3t pass!"}}))
            .unwrap_err()
            .contains("NAME of an environment variable"));
        assert!(conns(json!({"h": {"type": "mqtt", "host": "h", "password": "x"}}))
            .unwrap_err()
            .contains("unknown field"));
        assert!(conns(json!({"h": {"type": "ftp", "host": "h"}})).unwrap_err().contains("unknown variant"));
        assert!(StreamsNodeCfg::default().validate().is_ok() && StreamsNodeCfg::default().is_default());
        let mut c = StreamsNodeCfg::default();
        c.script.wall_ms = 0;
        assert!(c.validate().unwrap_err().contains("streams.script.wall_ms"));
        c = StreamsNodeCfg { max_streams: 0, ..Default::default() };
        assert!(c.validate().unwrap_err().contains("max_streams"));
    }

    #[test]
    fn cross_checks_against_the_node() {
        let s = stream(good()).unwrap();
        let mut node = PollerConfig::default();
        let e = check_streams(std::slice::from_ref(&s), &node).unwrap_err();
        assert!(e.contains("no connection named \"historian\"") && e.contains("the node has none"), "{e}");
        node.connections.insert(
            "historian".into(),
            ConnectionCfg::Mqtt {
                host: "192.0.2.30".into(),
                port: 8883,
                tls: true,
                username: None,
                password_env: None,
                client_id: None,
            },
        );
        let w = check_streams(std::slice::from_ref(&s), &node).unwrap();
        assert!(w.is_empty(), "a stream that runs is not a warning: {w:?}");
        node.streams.enabled = false;
        assert!(check_streams(std::slice::from_ref(&s), &node).unwrap()[0].contains("streams.enabled is false"));
        node.streams.max_streams = 1;
        let mut s2 = s.clone();
        s2.id = "other".into();
        assert!(check_streams(&[s, s2], &node).unwrap_err().contains("max_streams"));
    }
}
