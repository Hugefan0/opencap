//! The named connections of a node (`connections` of `node.yaml`, RFC 0006 §10.3): the services the sinks of the streams send
//! to, one struct with its own rules for each kind. A stream names a connection and never a host, and a connection names the
//! environment variables of its secrets and never holds one.
//!
//! A new kind is a struct with a `check`, its variant of [`ConnectionCfg`], a line in `kind`, `address`, `secrets` and `check`, and one
//! in `logins` of `connection_edit/draft.rs`; the engine makes its sender in `streams::sinks::sender_for`. No message repeats
//! an address: somebody may have put a password into it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{d_true, is_env_name, is_slug, range};

/// A named connection of the node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConnectionCfg {
    Mqtt(MqttConnection),
    Http(HttpConnection),
    Postgres(PostgresConnection),
    Mysql(MysqlConnection),
    Sqlserver(SqlserverConnection),
    Kafka(KafkaConnection),
    Nats(NatsConnection),
    File(FileConnection),
}

impl ConnectionCfg {
    /// The `type` of the connection.
    pub fn kind(&self) -> &'static str {
        match self {
            ConnectionCfg::Mqtt(_) => "mqtt",
            ConnectionCfg::Http(_) => "http",
            ConnectionCfg::Postgres(_) => "postgres",
            ConnectionCfg::Mysql(_) => "mysql",
            ConnectionCfg::Sqlserver(_) => "sqlserver",
            ConnectionCfg::Kafka(_) => "kafka",
            ConnectionCfg::Nats(_) => "nats",
            ConnectionCfg::File(_) => "file",
        }
    }

    /// Where its messages go, for a person: what the settings say, with none of the secrets.
    pub fn address(&self) -> String {
        match self {
            ConnectionCfg::Mqtt(c) => format!("{}:{}", c.host, c.port),
            ConnectionCfg::Http(c) => c.base_url.clone(),
            ConnectionCfg::Postgres(c) => format!("{}:{}/{}", c.host, c.port, c.database),
            ConnectionCfg::Mysql(c) => format!("{}:{}/{}", c.host, c.port, c.database),
            ConnectionCfg::Sqlserver(c) => format!("{}:{}/{}", c.host, c.port, c.database),
            ConnectionCfg::Kafka(c) => c.brokers.join(", "),
            ConnectionCfg::Nats(c) => c.servers.join(", "),
            ConnectionCfg::File(c) => c.directory.clone(),
        }
    }

    /// The secrets that a connection of this kind can have, each with the variable that holds it. The field of a secret in the
    /// file is its name here with `_env` behind it.
    pub fn secrets(&self) -> Vec<(&'static str, Option<&str>)> {
        let nkey = match self {
            ConnectionCfg::Nats(c) => Some(c.nkey_env.as_ref()),
            _ => None,
        };
        let (user, password, token) = match self {
            ConnectionCfg::Mqtt(c) => (None, Some(&c.password_env), None),
            ConnectionCfg::Http(c) => (None, Some(&c.password_env), Some(&c.token_env)),
            ConnectionCfg::Postgres(c) => (Some(Some(&c.user_env)), Some(&c.password_env), None),
            ConnectionCfg::Mysql(c) => (Some(Some(&c.user_env)), Some(&c.password_env), None),
            ConnectionCfg::Sqlserver(c) => (Some(Some(&c.user_env)), Some(&c.password_env), None),
            ConnectionCfg::Kafka(c) => (Some(c.user_env.as_ref()), Some(&c.password_env), None),
            ConnectionCfg::Nats(c) => (Some(c.user_env.as_ref()), Some(&c.password_env), Some(&c.token_env)),
            ConnectionCfg::File(_) => (None, None, None),
        };
        let secrets = [
            ("user", user),
            ("password", password.map(Option::as_ref)),
            ("token", token.map(Option::as_ref)),
            ("nkey", nkey),
        ];
        secrets.into_iter().filter_map(|(field, name)| Some((field, name?.map(String::as_str)))).collect()
    }

    /// The variables that hold its secrets.
    pub fn variables(&self) -> Vec<&str> {
        self.secrets().into_iter().filter_map(|(_, name)| name).collect()
    }

    /// `at` is `connections.<name>`.
    fn check(&self, at: &str) -> Result<(), String> {
        match self {
            ConnectionCfg::Mqtt(c) => c.check(at),
            ConnectionCfg::Http(c) => c.check(at),
            ConnectionCfg::Postgres(c) => c.check(at),
            ConnectionCfg::Mysql(c) => c.check(at),
            ConnectionCfg::Sqlserver(c) => c.check(at),
            ConnectionCfg::Kafka(c) => c.check(at),
            ConnectionCfg::Nats(c) => c.check(at),
            ConnectionCfg::File(c) => c.check(at),
        }
    }
}

/// `connections` of the node file: validated with the node.
pub fn validate_connections(connections: &BTreeMap<String, ConnectionCfg>) -> Result<(), String> {
    for (name, connection) in connections {
        if !is_slug(name, 40) {
            return Err(format!("connections.{name}: the name must be a slug of 1 to 40 characters [a-z0-9-]"));
        }
        connection.check(&format!("connections.{name}"))?;
    }
    Ok(())
}

// --------------------------------------------------------------------------------- what several kinds have in common

/// The one server of a connection.
fn check_server(at: &str, host: &str, port: u16) -> Result<(), String> {
    if host.trim().is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control() || c == '/') {
        return Err(format!("{at}.host: must be a host name or an address, without scheme or path"));
    }
    if port == 0 {
        return Err(format!("{at}.port: must be 1 to 65535"));
    }
    Ok(())
}

/// A field that names the environment variable of a secret.
fn check_env(at: &str, field: &str, name: &Option<String>) -> Result<(), String> {
    match name {
        Some(name) if !is_env_name(name) => Err(format!(
            "{at}.{field}: must be the NAME of an environment variable (letters, digits, '_'), never the secret itself"
        )),
        _ => Ok(()),
    }
}

fn check_path(at: &str, field: &str, file: &Option<String>) -> Result<(), String> {
    match file {
        Some(file) if file.is_empty() || file.contains('\0') => Err(format!("{at}.{field}: must be a file path")),
        _ => Ok(()),
    }
}

/// The certificate that the engine shows to a server that asks for one: a file with it and one with its key, or neither.
fn check_own_certificate(
    at: &str,
    certificate: &Option<String>,
    private_key: &Option<String>,
    encrypted: bool,
    how: &str,
) -> Result<(), String> {
    check_path(at, "certificate", certificate)?;
    check_path(at, "private_key", private_key)?;
    match (certificate, private_key) {
        (None, None) => Ok(()),
        (Some(_), None) => {
            Err(format!("{at}.certificate: needs private_key, the file with the key that belongs to it"))
        }
        (None, Some(_)) => Err(format!("{at}.private_key: needs certificate, the file with the certificate it is for")),
        (Some(_), Some(_)) if !encrypted => Err(format!("{at}.certificate: needs {how}")),
        (Some(_), Some(_)) => Ok(()),
    }
}

fn check_ca_needs_tls(at: &str, ca_file: &Option<String>, tls: bool) -> Result<(), String> {
    if ca_file.is_some() && !tls {
        return Err(format!("{at}.ca_file: needs tls: true"));
    }
    Ok(())
}

/// The database and the login of a connection to one.
fn check_database(at: &str, name: &str, user_env: &str, password_env: &Option<String>) -> Result<(), String> {
    if name.trim().is_empty() || name.contains('\0') {
        return Err(format!("{at}.database: must name a database"));
    }
    if !is_env_name(user_env) {
        return Err(format!(
            "{at}.user_env: must be the NAME of an environment variable (letters, digits, '_'), never the user itself"
        ));
    }
    check_env(at, "password_env", password_env)
}

/// `ca_file` verifies the server and `trust_server_certificate` does not: at most one of the two, and only with TLS.
fn check_trust(at: &str, tls: bool, ca_file: &Option<String>, trust: bool) -> Result<(), String> {
    check_trust_with(at, tls, ca_file, trust, "tls: true")
}

/// [`check_trust`] where something else than `tls: true` encrypts the connection too: `how` says what.
fn check_trust_with(at: &str, encrypted: bool, ca_file: &Option<String>, trust: bool, how: &str) -> Result<(), String> {
    if (ca_file.is_some() || trust) && !encrypted {
        return Err(format!("{at}: ca_file and trust_server_certificate need {how}"));
    }
    if ca_file.is_some() && trust {
        return Err(format!("{at}: ca_file verifies the server, trust_server_certificate does not: choose one"));
    }
    Ok(())
}

fn check_statement_timeout(at: &str, ms: i64) -> Result<(), String> {
    range(&format!("{at}.statement_timeout_ms"), ms, 100, 600_000)
}

fn check_timeout(at: &str, ms: i64) -> Result<(), String> {
    range(&format!("{at}.timeout_ms"), ms, 100, 600_000)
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

fn d_sql_timeout() -> i64 {
    30_000
}

// ------------------------------------------------------------------------------------------------------------- MQTT

/// Another MQTT broker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MqttConnection {
    pub host: String,
    #[serde(default = "d_mqtt_port")]
    pub port: u16,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tls: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// The environment variable that holds the password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    /// Defaults to `<instance>-<connection name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

fn d_mqtt_port() -> u16 {
    1883
}

impl MqttConnection {
    fn check(&self, at: &str) -> Result<(), String> {
        check_server(at, &self.host, self.port)?;
        check_env(at, "password_env", &self.password_env)?;
        if self.username.as_deref().is_some_and(|u| u.contains('\0')) {
            return Err(format!("{at}.username: must not contain NUL"));
        }
        if self.client_id.as_deref().is_some_and(|id| id.is_empty() || id.len() > 23 * 4 || id.contains('\0')) {
            return Err(format!("{at}.client_id: must be 1 to 92 characters"));
        }
        Ok(())
    }
}

// ------------------------------------------------------------------------------------------------------------- HTTP

/// A web service: a stream's `http` sink adds a path to `base_url`, the only host it can reach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConnection {
    pub base_url: String,
    #[serde(default)]
    pub auth: HttpAuth,
    /// `auth: bearer_env`: the environment variable that holds the token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    /// `auth: basic_env`: the user name; the password is in the variable `password_env`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    /// A PEM or DER file of the authorities that may have signed the server's certificate, and nobody else then; the
    /// system's are used without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    /// Accept any certificate the server shows (a self-signed one): the connection is encrypted but the server is not
    /// verified. A test server; never a plant.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_server_certificate: bool,
    /// The certificate of this engine, for a server that asks for one, and the ones between it and the authority (PEM), with
    /// the file of its key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key: Option<String>,
    #[serde(default = "d_http_timeout")]
    pub timeout_ms: i64,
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

impl HttpConnection {
    pub fn encrypted(&self) -> bool {
        self.base_url.starts_with("https://")
    }

    fn check(&self, at: &str) -> Result<(), String> {
        let base_url = &self.base_url;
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
                "{at}.base_url: must be http:// or https:// with a host, no user name, query or fragment"
            ));
        }
        check_env(at, "token_env", &self.token_env)?;
        check_env(at, "password_env", &self.password_env)?;
        match self.auth {
            HttpAuth::None => {
                if self.token_env.is_some() || self.username.is_some() || self.password_env.is_some() {
                    return Err(format!(
                        "{at}: token_env, username and password_env need auth: bearer_env or basic_env"
                    ));
                }
            }
            HttpAuth::BearerEnv => {
                if self.token_env.is_none() {
                    return Err(format!("{at}.token_env: auth bearer_env needs it"));
                }
            }
            HttpAuth::BasicEnv => {
                if self.username.as_deref().is_none_or(str::is_empty) || self.password_env.is_none() {
                    return Err(format!("{at}: auth basic_env needs username and password_env"));
                }
            }
        }
        let how = "a base_url with https://";
        check_path(at, "ca_file", &self.ca_file)?;
        check_trust_with(at, self.encrypted(), &self.ca_file, self.trust_server_certificate, how)?;
        check_own_certificate(at, &self.certificate, &self.private_key, self.encrypted(), how)?;
        check_timeout(at, self.timeout_ms)
    }
}

// ------------------------------------------------------------------------------------------------------- PostgreSQL

/// A PostgreSQL database a stream's `sql` sink writes to. The user and the password come from environment variables, never from
/// the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostgresConnection {
    pub host: String,
    #[serde(default = "d_postgres_port")]
    pub port: u16,
    pub database: String,
    /// The environment variable that holds the user name.
    pub user_env: String,
    /// The environment variable that holds the password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    /// TLS with certificate checks (the default); `false` only for a database on the same machine or network.
    #[serde(default = "d_true")]
    pub tls: bool,
    /// A PEM file of certificate authorities; the system's are used without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    /// A statement that runs longer than this is cancelled and tried again.
    #[serde(default = "d_sql_timeout")]
    pub statement_timeout_ms: i64,
}

fn d_postgres_port() -> u16 {
    5432
}

impl PostgresConnection {
    fn check(&self, at: &str) -> Result<(), String> {
        check_server(at, &self.host, self.port)?;
        check_database(at, &self.database, &self.user_env, &self.password_env)?;
        check_ca_needs_tls(at, &self.ca_file, self.tls)?;
        check_statement_timeout(at, self.statement_timeout_ms)
    }
}

// ------------------------------------------------------------------------------------------------ MySQL and MariaDB

/// A MySQL or MariaDB database a stream's `sql` sink writes to. The user and the password come from environment variables.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MysqlConnection {
    pub host: String,
    #[serde(default = "d_mysql_port")]
    pub port: u16,
    pub database: String,
    pub user_env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    /// TLS with certificate checks (the default); `false` only for a database on the same machine or a closed network.
    #[serde(default = "d_true")]
    pub tls: bool,
    /// A PEM or DER file of the authority that signed the server's certificate; the operating system's trust store is
    /// used without it (D-602).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    /// Accept any certificate the server shows (a self-signed one): the connection is encrypted but the server is not
    /// verified. A test server; never a plant.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_server_certificate: bool,
    /// A statement that runs longer than this is cancelled and tried again.
    #[serde(default = "d_sql_timeout")]
    pub statement_timeout_ms: i64,
}

fn d_mysql_port() -> u16 {
    3306
}

impl MysqlConnection {
    fn check(&self, at: &str) -> Result<(), String> {
        check_server(at, &self.host, self.port)?;
        check_database(at, &self.database, &self.user_env, &self.password_env)?;
        check_path(at, "ca_file", &self.ca_file)?;
        check_trust(at, self.tls, &self.ca_file, self.trust_server_certificate)?;
        check_statement_timeout(at, self.statement_timeout_ms)
    }
}

// ------------------------------------------------------------------------------------------------------- SQL Server

/// A Microsoft SQL Server a stream's `sql` sink writes to (native TDS, no ODBC driver). The user and the password come from
/// environment variables.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlserverConnection {
    pub host: String,
    #[serde(default = "d_sqlserver_port")]
    pub port: u16,
    pub database: String,
    pub user_env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    /// Encrypt the whole connection (the default). `false` encrypts the login only: for a server on the same machine
    /// or a closed network.
    #[serde(default = "d_true")]
    pub tls: bool,
    /// A PEM or DER file of the authority that signed the server's certificate (the system's are used without it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    /// Accept any certificate the server shows (a self-signed one): the connection is encrypted but the server is not
    /// verified. A test server; never a plant.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_server_certificate: bool,
    /// A statement that runs longer than this is cancelled and tried again.
    #[serde(default = "d_sql_timeout")]
    pub statement_timeout_ms: i64,
}

fn d_sqlserver_port() -> u16 {
    1433
}

impl SqlserverConnection {
    fn check(&self, at: &str) -> Result<(), String> {
        check_server(at, &self.host, self.port)?;
        check_database(at, &self.database, &self.user_env, &self.password_env)?;
        check_trust(at, self.tls, &self.ca_file, self.trust_server_certificate)?;
        check_statement_timeout(at, self.statement_timeout_ms)
    }
}

// ------------------------------------------------------------------------------------------------------------ Kafka

/// A Kafka cluster a stream's `kafka` sink produces to. The login comes from environment variables, never from the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KafkaConnection {
    /// Bootstrap servers, `host` or `host:port` (port 9092 without one). The client learns the others from them.
    pub brokers: Vec<String>,
    /// Encrypt the connections to the brokers and verify their certificates (against `ca_file`, else the system's
    /// authorities). Off by default, as a Kafka listener usually is on a plant network; `sasl: plain` needs it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tls: bool,
    /// A PEM file of certificate authorities for `tls: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    #[serde(default)]
    pub sasl: KafkaSasl,
    /// `sasl` other than `none`: the environment variable that holds the user name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_env: Option<String>,
    /// `sasl` other than `none`: the environment variable that holds the password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    /// Connecting to a broker and one produce request each wait at most this long, then are tried again.
    #[serde(default = "d_kafka_timeout")]
    pub timeout_ms: i64,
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

fn d_kafka_timeout() -> i64 {
    10_000
}

impl KafkaConnection {
    fn check(&self, at: &str) -> Result<(), String> {
        if self.brokers.is_empty() || self.brokers.len() > 32 {
            return Err(format!("{at}.brokers: needs 1 to 32 bootstrap servers, host or host:port"));
        }
        for (i, b) in self.brokers.iter().enumerate() {
            if !broker_address_ok(b) {
                return Err(format!("{at}.brokers[{i}]: must be host or host:port, without scheme or path"));
            }
        }
        check_path(at, "ca_file", &self.ca_file)?;
        check_ca_needs_tls(at, &self.ca_file, self.tls)?;
        check_env(at, "user_env", &self.user_env)?;
        check_env(at, "password_env", &self.password_env)?;
        if self.sasl == KafkaSasl::None {
            if self.user_env.is_some() || self.password_env.is_some() {
                return Err(format!(
                    "{at}: user_env and password_env need a sasl mechanism (plain, scram_sha_256 or scram_sha_512)"
                ));
            }
        } else {
            if self.user_env.is_none() || self.password_env.is_none() {
                return Err(format!(
                    "{at}: sasl needs user_env and password_env (the names of the environment variables)"
                ));
            }
            if self.sasl == KafkaSasl::Plain && !self.tls {
                return Err(format!(
                    "{at}.sasl: plain sends the password as it is: set tls: true, or use scram_sha_256 or scram_sha_512"
                ));
            }
        }
        check_timeout(at, self.timeout_ms)
    }
}

// ------------------------------------------------------------------------------------------------------------- NATS

/// A NATS server (or cluster) with JetStream a stream's `nats` sink publishes to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NatsConnection {
    /// `nats://host[:port]` or `tls://host[:port]` (port 4222 without one); more than one for a cluster. No user name
    /// or password in the address.
    pub servers: Vec<String>,
    /// Require TLS and verify the server's certificate (against `ca_file`, else the system's authorities). Also on
    /// when every address is `tls://`. Every login needs it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tls: bool,
    /// A PEM or DER file of the authorities that may have signed the server's certificate, and nobody else then; the
    /// system's are used without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    /// Accept any certificate the server shows (a self-signed one): the connection is encrypted but the server is not
    /// verified. A test server; never a plant.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_server_certificate: bool,
    /// The certificate of this engine, for a server that asks for one, and the ones between it and the authority (PEM), with
    /// the file of its key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key: Option<String>,
    #[serde(default)]
    pub auth: NatsAuth,
    /// `auth: token_env`: the environment variable that holds the token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    /// `auth: user_env`: the environment variables that hold the user name and the password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    /// `auth: creds_file`: the credentials file of a NATS user (`.creds`: a JWT and the seed that signs for it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creds_file: Option<String>,
    /// `auth: nkey_env`: the environment variable that holds the seed of a user's NKey (`SU...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nkey_env: Option<String>,
    /// Connecting and one publish with its acknowledgement each wait at most this long, then are tried again.
    #[serde(default = "d_nats_timeout")]
    pub timeout_ms: i64,
}

/// How a `nats` connection logs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NatsAuth {
    #[default]
    None,
    TokenEnv,
    UserEnv,
    CredsFile,
    NkeyEnv,
}

fn d_nats_timeout() -> i64 {
    5_000
}

/// `nats://host[:port]` or `tls://host[:port]`.
fn nats_address_ok(a: &str) -> bool {
    a.strip_prefix("nats://").or_else(|| a.strip_prefix("tls://")).is_some_and(broker_address_ok)
}

impl NatsAuth {
    /// Its name in the file, and the fields it needs. No other login takes them.
    fn needs(self) -> (&'static str, &'static [&'static str]) {
        match self {
            NatsAuth::None => ("none", &[]),
            NatsAuth::TokenEnv => ("token_env", &["token_env"]),
            NatsAuth::UserEnv => ("user_env", &["user_env", "password_env"]),
            NatsAuth::CredsFile => ("creds_file", &["creds_file"]),
            NatsAuth::NkeyEnv => ("nkey_env", &["nkey_env"]),
        }
    }
}

impl NatsConnection {
    /// Is every connection of the client encrypted?
    pub fn encrypted(&self) -> bool {
        self.tls || self.servers.iter().all(|a| a.starts_with("tls://"))
    }

    /// The fields of the login that `auth` says, all of them and no other.
    fn check_login(&self, at: &str) -> Result<(), String> {
        let (auth, needs) = self.auth.needs();
        for (field, value) in [
            ("token_env", &self.token_env),
            ("user_env", &self.user_env),
            ("password_env", &self.password_env),
            ("creds_file", &self.creds_file),
            ("nkey_env", &self.nkey_env),
        ] {
            if value.is_none() && needs.contains(&field) {
                return Err(format!("{at}: auth {auth} needs {}", needs.join(" and ")));
            }
            if value.is_some() && !needs.contains(&field) {
                return Err(format!("{at}.{field}: auth {auth} does not use it (one login for a connection)"));
            }
        }
        if self.auth != NatsAuth::None && !self.encrypted() {
            return Err(format!(
                "{at}.auth: somebody on the way could read or use the login: set tls: true (or use tls:// addresses)"
            ));
        }
        Ok(())
    }

    fn check(&self, at: &str) -> Result<(), String> {
        if self.servers.is_empty() || self.servers.len() > 32 {
            return Err(format!("{at}.servers: needs 1 to 32 addresses, nats://host[:port] or tls://host[:port]"));
        }
        for (i, a) in self.servers.iter().enumerate() {
            if !nats_address_ok(a) {
                return Err(format!(
                    "{at}.servers[{i}]: must be nats://host[:port] or tls://host[:port], with no user name, password or path"
                ));
            }
        }
        check_path(at, "ca_file", &self.ca_file)?;
        let how = "tls: true (or tls:// addresses only)";
        check_trust_with(at, self.encrypted(), &self.ca_file, self.trust_server_certificate, how)?;
        check_own_certificate(at, &self.certificate, &self.private_key, self.encrypted(), how)?;
        check_env(at, "token_env", &self.token_env)?;
        check_env(at, "user_env", &self.user_env)?;
        check_env(at, "password_env", &self.password_env)?;
        check_env(at, "nkey_env", &self.nkey_env)?;
        check_path(at, "creds_file", &self.creds_file)?;
        self.check_login(at)?;
        check_timeout(at, self.timeout_ms)
    }
}

// ------------------------------------------------------------------------------------------------------------ files

/// A directory a stream's `file` sink writes under.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConnection {
    pub directory: String,
}

impl FileConnection {
    fn check(&self, at: &str) -> Result<(), String> {
        if self.directory.trim().is_empty() || self.directory.contains('\0') {
            return Err(format!("{at}.directory: must be a directory path"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn connection(v: serde_json::Value) -> Result<(), String> {
        let c: ConnectionCfg = serde_json::from_value(v).map_err(|e| e.to_string())?;
        validate_connections(&BTreeMap::from([("bus".to_string(), c)]))
    }

    fn connections(v: serde_json::Value) -> Result<(), String> {
        validate_connections(&serde_json::from_value(v).map_err(|e| e.to_string())?)
    }

    #[test]
    fn each_kind_says_where_its_messages_go() {
        let database = |kind: &str| json!({"type": kind, "host": "db.example", "database": "plant", "user_env": "U"});
        for (settings, address) in [
            (json!({"type": "mqtt", "host": "192.0.2.30", "username": "u"}), "192.0.2.30:1883"),
            (json!({"type": "http", "base_url": "https://erp.example/in"}), "https://erp.example/in"),
            (database("postgres"), "db.example:5432/plant"),
            (database("mysql"), "db.example:3306/plant"),
            (database("sqlserver"), "db.example:1433/plant"),
            (json!({"type": "kafka", "brokers": ["k1.example", "k2.example:9093"]}), "k1.example, k2.example:9093"),
            (json!({"type": "nats", "servers": ["tls://n.example"]}), "tls://n.example"),
            (json!({"type": "file", "directory": "data/exports"}), "data/exports"),
        ] {
            assert_eq!(serde_json::from_value::<ConnectionCfg>(settings).unwrap().address(), address);
        }
    }

    #[test]
    fn mqtt_connections() {
        connections(json!({"historian": {"type": "mqtt", "host": "192.0.2.30", "port": 8883, "tls": true,
                                   "username": "opentag", "password_env": "HISTORIAN_PASSWORD"}}))
        .unwrap();
        assert!(connections(json!({"Hist": {"type": "mqtt", "host": "h"}})).unwrap_err().contains("slug"));
        assert!(connections(json!({"h": {"type": "mqtt", "host": "mqtts://h"}}))
            .unwrap_err()
            .contains("without scheme"));
        assert!(connections(json!({"h": {"type": "mqtt", "host": "h", "port": 0}})).unwrap_err().contains("port"));
        assert!(connections(json!({"h": {"type": "mqtt", "host": "h", "password_env": "s3cr3t pass!"}}))
            .unwrap_err()
            .contains("NAME of an environment variable"));
        assert!(connections(json!({"h": {"type": "mqtt", "host": "h", "password": "x"}}))
            .unwrap_err()
            .contains("unknown field"));
        assert!(connections(json!({"h": {"type": "ftp", "host": "h"}})).unwrap_err().contains("unknown variant"));
    }

    #[test]
    fn the_connection_of_a_database_is_checked() {
        let ok = json!({"type": "postgres", "host": "db.example", "database": "plant", "user_env": "PG_USER"});
        assert!(connection(ok.clone()).is_ok());
        let mut bad = ok.clone();
        bad["user_env"] = "postgres".into();
        assert!(
            connection(bad).is_ok(),
            "a plain word is a valid variable name; the secret check is on spaces and punctuation"
        );
        let mut bad = ok.clone();
        bad["user_env"] = "my user!".into();
        assert!(connection(bad).unwrap_err().contains("user_env"));
        let mut bad = ok.clone();
        bad["tls"] = false.into();
        bad["ca_file"] = "/etc/ca.pem".into();
        assert!(connection(bad).unwrap_err().contains("ca_file"));
        let ms = json!({"type": "sqlserver", "host": "db", "database": "plant", "user_env": "MS_USER"});
        assert!(connection(ms.clone()).is_ok());
        let mut bad = ms.clone();
        bad["tls"] = false.into();
        bad["trust_server_certificate"] = true.into();
        assert!(connection(bad).unwrap_err().contains("need tls"));
        let mut bad = ms;
        bad["ca_file"] = "/ca.pem".into();
        bad["trust_server_certificate"] = true.into();
        assert!(connection(bad).unwrap_err().contains("choose one"));
        // MySQL and MariaDB (D-602): the same knobs as SQL Server, the same rules
        let my = json!({"type": "mysql", "host": "db", "database": "plant", "user_env": "MY_USER"});
        assert!(connection(my.clone()).is_ok(), "TLS is the default, and it is built");
        let mut with_ca = my.clone();
        with_ca["ca_file"] = "/etc/ca.pem".into();
        assert!(connection(with_ca.clone()).is_ok());
        let mut trusting = my.clone();
        trusting["trust_server_certificate"] = true.into();
        assert!(connection(trusting.clone()).is_ok());
        let mut both = with_ca.clone();
        both["trust_server_certificate"] = true.into();
        assert!(connection(both).unwrap_err().contains("choose one"));
        let mut empty = my.clone();
        empty["ca_file"] = "".into();
        assert!(connection(empty).unwrap_err().contains("must be a file path"));
        let mut plain = my;
        plain["tls"] = false.into();
        assert!(connection(plain.clone()).is_ok(), "tls: false is still allowed, on purpose");
        plain["ca_file"] = "/ca.pem".into();
        assert!(connection(plain.clone()).unwrap_err().contains("need tls"));
        plain.as_object_mut().unwrap().remove("ca_file");
        plain["trust_server_certificate"] = true.into();
        assert!(connection(plain).unwrap_err().contains("need tls"));
        let mut bad = ok;
        bad["password"] = "secret".into();
        assert!(serde_json::from_value::<ConnectionCfg>(bad).is_err(), "no field for a password");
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
        let ConnectionCfg::Kafka(kafka) = &c else { panic!("a kafka connection") };
        assert_eq!((kafka.tls, kafka.sasl, kafka.timeout_ms), (false, KafkaSasl::None, 10_000));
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
        assert!(connection(c).unwrap_err().contains("token_env: auth none does not use it"));
        assert!(
            serde_json::from_value::<ConnectionCfg>(with("token", "s3cret".into())).is_err(),
            "no field for a token"
        );
        assert!(serde_json::from_value::<ConnectionCfg>(with("password", "s3cret".into())).is_err());
        assert!(connection(with("ca_file", "/etc/ca.pem".into())).unwrap_err().contains("need tls: true (or tls://"));
        let mut c = with("servers", json!(["tls://a"]));
        c["ca_file"] = "/etc/ca.pem".into();
        assert!(connection(c).is_ok());
        assert!(connection(with("timeout_ms", 50.into())).unwrap_err().contains("timeout_ms"));
        let c: ConnectionCfg = serde_json::from_value(ok).unwrap();
        let ConnectionCfg::Nats(nats) = &c else { panic!("a nats connection") };
        assert_eq!((nats.tls, nats.auth, nats.timeout_ms), (false, NatsAuth::None, 5_000));
        assert_eq!(c.kind(), "nats");
        let back: ConnectionCfg = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn a_nats_user_logs_in_with_a_credentials_file_or_an_nkey_and_only_with_one_of_them() {
        let with = |settings: serde_json::Value| {
            let mut c = json!({"type": "nats", "servers": ["tls://nats.example"]});
            c.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
            connection(c)
        };
        with(json!({"auth": "creds_file", "creds_file": "/etc/opentag/line.creds"})).unwrap();
        with(json!({"auth": "nkey_env", "nkey_env": "NATS_NKEY"})).unwrap();
        for (settings, want) in [
            (json!({"auth": "creds_file"}), "auth creds_file needs creds_file"),
            (json!({"auth": "nkey_env"}), "auth nkey_env needs nkey_env"),
            (json!({"creds_file": "/a.creds"}), "creds_file: auth none does not use it"),
            (json!({"auth": "nkey_env", "nkey_env": "N", "creds_file": "/a.creds"}), "creds_file: auth nkey_env does"),
            (
                json!({"auth": "creds_file", "nkey_env": "N", "creds_file": "/a.creds"}),
                "nkey_env: auth creds_file does",
            ),
            (json!({"auth": "creds_file", "creds_file": ""}), "creds_file: must be a file path"),
            (json!({"auth": "nkey_env", "nkey_env": "SU not a name"}), "NAME of an environment variable"),
            (json!({"auth": "nkey_env", "nkey_env": "N", "servers": ["nats://a"]}), "set tls: true"),
            (json!({"auth": "creds_file", "creds_file": "/a", "servers": ["nats://a"]}), "set tls: true"),
        ] {
            let e = with(settings.clone()).unwrap_err();
            assert!(e.contains(want), "{settings}: {e}");
        }
    }

    #[test]
    fn the_certificates_of_a_web_service_and_of_nats_follow_the_same_rules() {
        let secure = json!({"type": "http", "base_url": "https://erp.example"});
        let open = json!({"type": "http", "base_url": "http://erp.example"});
        let nats = json!({"type": "nats", "servers": ["nats://n.example"], "tls": true});
        let plain = json!({"type": "nats", "servers": ["tls://n.example", "nats://m.example"]});
        let with = |c: &serde_json::Value, settings: &serde_json::Value| {
            let mut c = c.clone();
            c.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
            connection(c)
        };
        let own = json!({"certificate": "/etc/opentag/line.pem", "private_key": "/etc/opentag/line.key"});
        for fits in [json!({"ca_file": "/etc/ca.pem"}), json!({"trust_server_certificate": true}), own.clone()] {
            for c in [&secure, &nats] {
                with(c, &fits).unwrap();
            }
            let e = with(&open, &fits).unwrap_err();
            assert!(e.contains("a base_url with https://"), "{fits}: {e}");
            let e = with(&plain, &fits).unwrap_err();
            assert!(e.contains("tls: true (or tls:// addresses only)"), "{fits}: {e}");
        }
        for (settings, want) in [
            (json!({"ca_file": "/etc/ca.pem", "trust_server_certificate": true}), "choose one"),
            (json!({"ca_file": ""}), "ca_file: must be a file path"),
            (json!({"certificate": "/a.pem"}), "certificate: needs private_key"),
            (json!({"private_key": "/a.key"}), "private_key: needs certificate"),
            (json!({"certificate": "", "private_key": "/a.key"}), "certificate: must be a file path"),
        ] {
            for c in [&secure, &nats] {
                let e = with(c, &settings).unwrap_err();
                assert!(e.contains(want), "{settings}: {e}");
            }
        }
    }

    #[test]
    fn http_and_file_connections() {
        connections(json!({"erp": {"type": "http", "base_url": "https://erp.example/api/", "auth": "bearer_env",
                             "token_env": "ERP_TOKEN", "timeout_ms": 5000},
                     "wh": {"type": "http", "base_url": "http://10.0.0.5:8080", "auth": "basic_env",
                            "username": "u", "password_env": "WH_PW"},
                     "exports": {"type": "file", "directory": "/var/lib/opentag/exports"}}))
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
            let e = connections(v.clone()).unwrap_err();
            assert!(e.contains(want), "{v}: {e}");
        }
    }
}
