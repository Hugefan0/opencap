//! Data logger configuration (`docs/spec/data-logger.md`): the node's `logger` section (where data may go) and the
//! `log_groups` of a project v2 (what is logged). Schema and validation only; the engine and the sinks are in
//! `engine/north/datalogger`.
//!
//! Rules that need only the groups are in [`validate_log_groups`] (run with the project); rules that need the node (the
//! destination exists, a schema only for PostgreSQL) are in [`check_log_groups`] (run in `finalize_project`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::alarms::split_tag_path;
use super::streams::{check_pattern, is_env_name, SelectSpec};

pub const MAX_GROUPS: usize = 200;
const MAX_ID: usize = 40;
const MAX_IDENT: usize = 63;
const MIN_PERIOD_MS: i64 = 100;
const MIN_HEARTBEAT_MS: i64 = 1000;
const MAX_PERIOD_MS: i64 = 86_400_000;
pub const DEFAULT_OUTBOX_BYTES: i64 = 512 * 1024 * 1024;
pub const DEFAULT_CSV_BYTES: i64 = 10 * 1024 * 1024;
const DEFAULT_CSV_AGE_S: i64 = 86_400;
pub const DEFAULT_ODBC_LOGIN_S: i64 = 10;
pub const DEFAULT_ODBC_QUERY_S: i64 = 30;
/// How far the wall clock may move against the monotonic clock between two retention passes before the pass is refused
/// (`logger.prune_step_limit_s`, spec section 5a).
pub const DEFAULT_PRUNE_STEP_LIMIT_S: i64 = 3600;
/// The columns of a narrow table besides the time.
pub const NARROW_COLUMNS: [&str; 4] = ["tag", "value", "text", "quality"];
/// The table in which a database destination keeps the last outbox row it wrote.
pub const STATE_TABLE: &str = "opencap_logger_state";

fn d_true() -> bool {
    true
}
fn is_true(b: &bool) -> bool {
    *b
}
fn d_port() -> u16 {
    5432
}
fn d_outbox_bytes() -> i64 {
    DEFAULT_OUTBOX_BYTES
}
fn d_csv_bytes() -> i64 {
    DEFAULT_CSV_BYTES
}
fn d_csv_age() -> i64 {
    DEFAULT_CSV_AGE_S
}
fn d_odbc_login() -> i64 {
    DEFAULT_ODBC_LOGIN_S
}
fn d_odbc_query() -> i64 {
    DEFAULT_ODBC_QUERY_S
}
fn d_prune_step() -> i64 {
    DEFAULT_PRUNE_STEP_LIMIT_S
}
fn is_default_prune_step(v: &i64) -> bool {
    *v == DEFAULT_PRUNE_STEP_LIMIT_S
}
fn is_default_dialect(d: &OdbcDialect) -> bool {
    *d == OdbcDialect::Auto
}
fn is_default_encoding(e: &OdbcTextEncoding) -> bool {
    *e == OdbcTextEncoding::Auto
}
fn is_default_login(v: &i64) -> bool {
    *v == DEFAULT_ODBC_LOGIN_S
}
fn is_default_query(v: &i64) -> bool {
    *v == DEFAULT_ODBC_QUERY_S
}
fn is_zero_f(v: &f64) -> bool {
    *v == 0.0
}

/// The SQL dialect an ODBC destination speaks: the types of the columns, the quoting of names and the statements that
/// differ between databases. `auto` asks the driver (`SQL_DBMS_NAME`) when it connects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OdbcDialect {
    #[default]
    Auto,
    Postgres,
    Sqlserver,
    Mysql,
    Oracle,
    Sqlite,
    /// ANSI types and quoting, for a database that is none of the above.
    Generic,
}

/// How an ODBC destination sends text. `utf16` (SQL_C_WCHAR) does not depend on the process's locale or the client's
/// code page; `utf8` (SQL_C_CHAR) is what a driver that converts wide text with the C library's locale needs (the
/// PostgreSQL driver on Linux, in a process that never set a locale).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OdbcTextEncoding {
    /// `utf16` on Windows and for `sqlserver`, `utf8` otherwise.
    #[default]
    Auto,
    Utf8,
    Utf16,
}

/// One place data may be written to (spec section 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum DestinationCfg {
    Postgres {
        host: String,
        #[serde(default = "d_port")]
        port: u16,
        database: String,
        /// The NAME of the environment variable that holds the user name.
        user_env: String,
        /// The NAME of the environment variable that holds the password; unset: none is sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_env: Option<String>,
        #[serde(default = "d_true")]
        tls: bool,
        /// A PEM file with the certificate authority of the server; unset: the system's roots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ca_file: Option<String>,
    },
    Sqlite {
        path: String,
    },
    Csv {
        directory: String,
        #[serde(default = "d_csv_bytes")]
        max_bytes: i64,
        #[serde(default = "d_csv_age")]
        max_age_s: i64,
        #[serde(default)]
        keep_files: i64,
    },
    /// Any database with an ODBC driver (spec section 1a). Exactly one of `dsn` and `connection_string_env`.
    Odbc {
        /// A data source name of the node's `odbc.ini` (a System DSN on Windows).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dsn: Option<String>,
        /// The NAME of the environment variable that holds a whole connection string (login included).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection_string_env: Option<String>,
        /// The NAME of the environment variable that holds the user name (with `dsn` only); unset: the DSN's own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_env: Option<String>,
        /// The NAME of the environment variable that holds the password (with `dsn` only).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_env: Option<String>,
        #[serde(default, skip_serializing_if = "is_default_dialect")]
        dialect: OdbcDialect,
        #[serde(default, skip_serializing_if = "is_default_encoding")]
        text_encoding: OdbcTextEncoding,
        #[serde(default = "d_odbc_login", skip_serializing_if = "is_default_login")]
        login_timeout_s: i64,
        #[serde(default = "d_odbc_query", skip_serializing_if = "is_default_query")]
        query_timeout_s: i64,
        /// Rows sent in one array insert; 1: one statement a row. Unset: 500 for PostgreSQL and SQLite, whose drivers fail
        /// a whole array when a row is refused, and 1 for every other database, whose driver may carry on past a
        /// failed row and report success (spec section 1a).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch_rows: Option<i64>,
        /// Write to a driver without transactions (a text or dBase driver): a crash can then repeat the rows of the
        /// firing being written. Without this such a driver is refused, because "no duplicates" cannot hold.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        at_least_once: bool,
    },
}

impl DestinationCfg {
    pub fn kind(&self) -> &'static str {
        match self {
            DestinationCfg::Postgres { .. } => "postgres",
            DestinationCfg::Sqlite { .. } => "sqlite",
            DestinationCfg::Csv { .. } => "csv",
            DestinationCfg::Odbc { .. } => "odbc",
        }
    }

    /// What may be shown to a client: no environment values, only where and what kind.
    pub fn target(&self) -> String {
        match self {
            DestinationCfg::Postgres { host, port, database, .. } => format!("{host}:{port}/{database}"),
            DestinationCfg::Sqlite { path } => path.clone(),
            DestinationCfg::Csv { directory, .. } => directory.clone(),
            // never the connection string, which may name a server and a login
            DestinationCfg::Odbc { dsn: Some(dsn), .. } => format!("odbc:{dsn}"),
            DestinationCfg::Odbc { .. } => "odbc:(connection string from the environment)".into(),
        }
    }

    fn validate(&self, at: &str) -> Result<(), String> {
        let path = |field: &str, v: &str| {
            if v.trim().is_empty() || v.contains('\0') {
                Err(format!("{at}.{field}: must be a path"))
            } else {
                Ok(())
            }
        };
        match self {
            DestinationCfg::Postgres { host, port, database, user_env, password_env, tls, ca_file } => {
                if host.trim().is_empty()
                    || host.chars().any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '@')
                {
                    return Err(format!("{at}.host: must be a host name or an address, without scheme, user or path"));
                }
                if *port == 0 {
                    return Err(format!("{at}.port: must be 1 to 65535"));
                }
                if database.trim().is_empty() || database.chars().any(char::is_control) {
                    return Err(format!("{at}.database: must be a database name"));
                }
                for (field, name) in
                    std::iter::once(("user_env", user_env)).chain(password_env.iter().map(|p| ("password_env", p)))
                {
                    if !is_env_name(name) {
                        return Err(format!(
                            "{at}.{field}: must be the NAME of an environment variable (letters, digits, '_'), never the value itself"
                        ));
                    }
                }
                if let Some(f) = ca_file {
                    if !*tls {
                        return Err(format!("{at}.ca_file: only with tls: true"));
                    }
                    path("ca_file", f)?;
                }
                Ok(())
            }
            DestinationCfg::Sqlite { path: p } => path("path", p),
            DestinationCfg::Csv { directory, max_bytes, max_age_s, keep_files } => {
                path("directory", directory)?;
                if !(1024..=(1 << 40)).contains(max_bytes) {
                    return Err(format!("{at}.max_bytes: {max_bytes} is not between 1024 and 1 TiB"));
                }
                if !(0..=366 * 86_400).contains(max_age_s) {
                    return Err(format!("{at}.max_age_s: {max_age_s} is not between 0 and a year"));
                }
                if !(0..=1_000_000).contains(keep_files) {
                    return Err(format!("{at}.keep_files: {keep_files} is not between 0 and 1000000"));
                }
                Ok(())
            }
            DestinationCfg::Odbc {
                dsn,
                connection_string_env,
                user_env,
                password_env,
                login_timeout_s,
                query_timeout_s,
                batch_rows,
                ..
            } => {
                match (dsn, connection_string_env) {
                    (Some(_), Some(_)) | (None, None) => {
                        return Err(format!("{at}: give exactly one of dsn and connection_string_env"));
                    }
                    (Some(d), None) => {
                        // a `;`, `=` or `{` here could add a DRIVER= or SERVER= to the connection string
                        if d.is_empty()
                            || d.len() > 64
                            || !d.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | ' '))
                        {
                            return Err(format!(
                                "{at}.dsn: must be a data source name of 1 to 64 characters (letters, digits, '_', '.', '-', ' '), not a connection string"
                            ));
                        }
                    }
                    (None, Some(_)) => {
                        if user_env.is_some() || password_env.is_some() {
                            return Err(format!(
                                "{at}: user_env and password_env go with dsn; with connection_string_env the string carries the login"
                            ));
                        }
                    }
                }
                for (field, name) in connection_string_env
                    .iter()
                    .map(|n| ("connection_string_env", n))
                    .chain(user_env.iter().map(|n| ("user_env", n)))
                    .chain(password_env.iter().map(|n| ("password_env", n)))
                {
                    if !is_env_name(name) {
                        return Err(format!(
                            "{at}.{field}: must be the NAME of an environment variable (letters, digits, '_'), never the value itself"
                        ));
                    }
                }
                if !(1..=300).contains(login_timeout_s) {
                    return Err(format!("{at}.login_timeout_s: {login_timeout_s} is not between 1 and 300"));
                }
                if !(1..=3600).contains(query_timeout_s) {
                    return Err(format!("{at}.query_timeout_s: {query_timeout_s} is not between 1 and 3600"));
                }
                if let Some(n) = batch_rows.filter(|n| !(1..=10_000).contains(n)) {
                    return Err(format!("{at}.batch_rows: {n} is not between 1 and 10000"));
                }
                Ok(())
            }
        }
    }
}

/// The `logger` section of the node settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoggerNodeCfg {
    /// Unset: `logger/` in the directory of `saf.path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbox_dir: Option<String>,
    #[serde(default = "d_outbox_bytes")]
    pub outbox_max_bytes: i64,
    /// A retention pass (`retain_days`) is refused when the wall clock has moved against the monotonic clock by more than
    /// this many seconds since the last pass: a clock that jumped forward would make the cutoff delete rows that are
    /// younger than `retain_days`.
    #[serde(default = "d_prune_step", skip_serializing_if = "is_default_prune_step")]
    pub prune_step_limit_s: i64,
    #[serde(default)]
    pub destinations: BTreeMap<String, DestinationCfg>,
}

impl Default for LoggerNodeCfg {
    fn default() -> Self {
        Self {
            outbox_dir: None,
            outbox_max_bytes: DEFAULT_OUTBOX_BYTES,
            prune_step_limit_s: DEFAULT_PRUNE_STEP_LIMIT_S,
            destinations: BTreeMap::new(),
        }
    }
}

impl LoggerNodeCfg {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn directory(&self, saf_path: &str) -> PathBuf {
        match &self.outbox_dir {
            Some(d) => d.into(),
            None => Path::new(saf_path).with_file_name("logger"),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.outbox_dir.as_deref().is_some_and(|d| d.trim().is_empty() || d.contains('\0')) {
            return Err("logger.outbox_dir: must be a directory path".into());
        }
        if !((1 << 20)..=(1 << 40)).contains(&self.outbox_max_bytes) {
            return Err(format!("logger.outbox_max_bytes: {} is not between 1 MiB and 1 TiB", self.outbox_max_bytes));
        }
        if !(60..=7 * 86_400).contains(&self.prune_step_limit_s) {
            return Err(format!(
                "logger.prune_step_limit_s: {} is not between 60 and {}",
                self.prune_step_limit_s,
                7 * 86_400
            ));
        }
        for (name, d) in &self.destinations {
            if !is_slug(name) {
                return Err(format!(
                    "logger.destinations.{name}: the name must be a slug of 1 to 40 characters [a-z0-9-]"
                ));
            }
            d.validate(&format!("logger.destinations.{name}"))?;
        }
        Ok(())
    }
}

/// A comparison of a condition (spec section 4a).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CmpOp {
    #[serde(rename = "==")]
    Eq,
    #[serde(rename = "!=")]
    Ne,
    #[serde(rename = "<")]
    Lt,
    #[serde(rename = "<=")]
    Le,
    #[serde(rename = ">")]
    Gt,
    #[serde(rename = ">=")]
    Ge,
}

impl CmpOp {
    pub fn as_str(self) -> &'static str {
        match self {
            CmpOp::Eq => "==",
            CmpOp::Ne => "!=",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
        }
    }

    /// `==` and `!=`: the only comparisons of a text or a bool.
    pub fn is_equality(self) -> bool {
        matches!(self, CmpOp::Eq | CmpOp::Ne)
    }
}

/// What a tag is compared with: a number (an integer stays one when written back), a bool or a text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CondValue {
    Bool(bool),
    Number(serde_json::Number),
    Text(String),
}

/// `tag op value`: true while the tag's value is good and the comparison holds. A tag whose quality is not good makes the
/// term false, whatever the operator (so `!=` is false too).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CondTerm {
    /// `Channel/Device/Tag`, exactly (no pattern).
    pub tag: String,
    pub op: CmpOp,
    pub value: CondValue,
}

/// A condition: one term, or two terms joined by `and` or by `or`. A closed form on purpose, so that it is checked when the
/// configuration loads and edited as three fields (spec section 4a).
#[derive(Debug, Clone, PartialEq)]
pub enum Condition {
    Term(CondTerm),
    And(CondTerm, CondTerm),
    Or(CondTerm, CondTerm),
}

/// How a condition is written: `{tag, op, value}`, `{"and": [term, term]}` or `{"or": [term, term]}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCondition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    op: Option<CmpOp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<CondValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    and: Option<Vec<CondTerm>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    or: Option<Vec<CondTerm>>,
}

impl TryFrom<RawCondition> for Condition {
    type Error = String;

    fn try_from(r: RawCondition) -> Result<Self, String> {
        const FORMS: &str = "a condition is {tag, op, value}, or {and: [term, term]}, or {or: [term, term]}";
        let pair = |list: Vec<CondTerm>, word: &str| -> Result<(CondTerm, CondTerm), String> {
            let n = list.len();
            let mut it = list.into_iter();
            match (it.next(), it.next(), it.next()) {
                (Some(a), Some(b), None) => Ok((a, b)),
                _ => Err(format!("{word} takes exactly two terms, got {n}")),
            }
        };
        let term = r.tag.is_some() || r.op.is_some() || r.value.is_some();
        match (term, r.and, r.or) {
            (true, None, None) => match (r.tag, r.op, r.value) {
                (Some(tag), Some(op), Some(value)) => Ok(Condition::Term(CondTerm { tag, op, value })),
                _ => Err(format!("a comparison needs tag, op and value; {FORMS}")),
            },
            (false, Some(list), None) => pair(list, "and").map(|(a, b)| Condition::And(a, b)),
            (false, None, Some(list)) => pair(list, "or").map(|(a, b)| Condition::Or(a, b)),
            _ => Err(FORMS.into()),
        }
    }
}

impl From<Condition> for RawCondition {
    fn from(c: Condition) -> Self {
        let blank = RawCondition { tag: None, op: None, value: None, and: None, or: None };
        match c {
            Condition::Term(t) => RawCondition { tag: Some(t.tag), op: Some(t.op), value: Some(t.value), ..blank },
            Condition::And(a, b) => RawCondition { and: Some(vec![a, b]), ..blank },
            Condition::Or(a, b) => RawCondition { or: Some(vec![a, b]), ..blank },
        }
    }
}

impl Serialize for Condition {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        RawCondition::from(self.clone()).serialize(s)
    }
}

impl<'de> Deserialize<'de> for Condition {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Condition::try_from(RawCondition::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

impl CondTerm {
    fn validate(&self, at: &str) -> Result<(), String> {
        if self.tag.contains(['*', '?', '[']) || split_tag_path(&self.tag).is_none() || self.tag.len() > 400 {
            return Err(format!(
                "{at}.tag: {:?} must be the exact path of a tag, Channel/Device/Tag (no pattern)",
                self.tag
            ));
        }
        match &self.value {
            CondValue::Number(_) => {}
            CondValue::Bool(_) | CondValue::Text(_) => {
                if !self.op.is_equality() {
                    return Err(format!(
                        "{at}.op: a text or a bool is compared with == or !=, not {}",
                        self.op.as_str()
                    ));
                }
                if let CondValue::Text(t) = &self.value {
                    if t.chars().count() > 200 || t.chars().any(char::is_control) {
                        return Err(format!("{at}.value: a text of at most 200 printable characters"));
                    }
                }
            }
        }
        Ok(())
    }
}

impl Condition {
    pub fn terms(&self) -> Vec<&CondTerm> {
        match self {
            Condition::Term(t) => vec![t],
            Condition::And(a, b) | Condition::Or(a, b) => vec![a, b],
        }
    }

    pub fn validate(&self, at: &str) -> Result<(), String> {
        match self {
            Condition::Term(t) => t.validate(at),
            Condition::And(a, b) => {
                a.validate(&format!("{at}.and[0]"))?;
                b.validate(&format!("{at}.and[1]"))
            }
            Condition::Or(a, b) => {
                a.validate(&format!("{at}.or[0]"))?;
                b.validate(&format!("{at}.or[1]"))
            }
        }
    }
}

/// What a `condition` trigger logs (spec section 4a).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CondMode {
    /// One firing (every tag of the group) each time the condition turns from false to true.
    #[default]
    Rising,
    /// A firing when it turns true, then one every `every_ms` while it stays true.
    WhileTrue,
}

impl CondMode {
    fn is_rising(&self) -> bool {
        *self == CondMode::Rising
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LogTrigger {
    Interval {
        every_ms: i64,
    },
    OnChange {
        #[serde(default, skip_serializing_if = "is_zero_f")]
        deadband: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heartbeat_ms: Option<i64>,
    },
    /// Log when a condition on tags holds (spec section 4a).
    Condition {
        when: Condition,
        #[serde(default, skip_serializing_if = "CondMode::is_rising")]
        mode: CondMode,
        /// With `while_true` only: the period.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        every_ms: Option<i64>,
    },
}

/// A group that runs only while a condition holds (spec section 4b): it starts when `start` is true and, with a `stop`
/// condition, goes on until `stop` is true; without one it runs exactly while `start` is true.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunWindow {
    pub start: Condition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Condition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    #[default]
    Narrow,
    Wide,
}

impl Layout {
    fn is_narrow(&self) -> bool {
        *self == Layout::Narrow
    }
}

/// One log group (spec section 2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogGroup {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default = "d_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    pub select: SelectSpec,
    pub trigger: LogTrigger,
    pub destination: String,
    pub table: String,
    #[serde(default, skip_serializing_if = "Layout::is_narrow")]
    pub layout: Layout,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_column: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub columns: BTreeMap<String, String>,
    #[serde(default = "d_true", skip_serializing_if = "is_true")]
    pub create_table: bool,
    /// Rows older than this many days are deleted from the table (PostgreSQL and SQLite destinations; a CSV
    /// destination keeps `keep_files` instead). Absent: nothing is ever deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_days: Option<u32>,
    /// The group runs only while this holds. Absent: always.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunWindow>,
}

impl LogGroup {
    /// Every tag a condition of the group names (the trigger's and the run window's), with the field it is in.
    pub fn condition_tags(&self) -> Vec<(String, &str)> {
        fn take<'a>(out: &mut Vec<(String, &'a str)>, field: &str, c: &'a Condition) {
            match c {
                Condition::Term(t) => out.push((format!("{field}.tag"), t.tag.as_str())),
                Condition::And(a, b) => {
                    out.push((format!("{field}.and[0].tag"), a.tag.as_str()));
                    out.push((format!("{field}.and[1].tag"), b.tag.as_str()));
                }
                Condition::Or(a, b) => {
                    out.push((format!("{field}.or[0].tag"), a.tag.as_str()));
                    out.push((format!("{field}.or[1].tag"), b.tag.as_str()));
                }
            }
        }
        let mut out = Vec::new();
        if let LogTrigger::Condition { when, .. } = &self.trigger {
            take(&mut out, "trigger.when", when);
        }
        if let Some(run) = &self.run {
            take(&mut out, "run.start", &run.start);
            if let Some(stop) = &run.stop {
                take(&mut out, "run.stop", stop);
            }
        }
        out
    }

    pub fn time_column(&self) -> &str {
        self.time_column.as_deref().unwrap_or("time")
    }

    /// The column names of a narrow group: time, tag, value, text, quality.
    pub fn narrow_columns(&self) -> [String; 5] {
        let name = |k: &str| self.columns.get(k).cloned().unwrap_or_else(|| k.to_string());
        [self.time_column().to_string(), name("tag"), name("value"), name("text"), name("quality")]
    }

    /// The column of one tag of a wide group.
    pub fn wide_column(&self, path: &str) -> String {
        self.columns.get(path).cloned().unwrap_or_else(|| default_column(path))
    }

    pub fn validate(&self, at: &str) -> Result<(), String> {
        if !is_slug(&self.id) {
            return Err(format!("{at}.id: {:?} must be a slug of 1 to {MAX_ID} characters [a-z0-9-]", self.id));
        }
        let at = &format!("{at} ({})", self.id);
        let printable = |field: &str, v: &str, max: usize| {
            if v.chars().count() > max || v.chars().any(|c| c.is_control() && c != '\n') {
                Err(format!("{at}.{field}: at most {max} printable characters"))
            } else {
                Ok(())
            }
        };
        if let Some(n) = &self.name {
            printable("name", n, 120)?;
        }
        printable("description", &self.description, 500)?;
        if self.select.include.is_empty() {
            return Err(format!("{at}.select.include: name at least one tag or pattern"));
        }
        for (list, patterns) in [("include", &self.select.include), ("exclude", &self.select.exclude)] {
            if patterns.len() > 1000 {
                return Err(format!("{at}.select.{list}: at most 1000 patterns"));
            }
            for (i, p) in patterns.iter().enumerate() {
                if p.starts_with("event:") {
                    return Err(format!("{at}.select.{list}[{i}]: events cannot be logged"));
                }
                check_pattern(p).map_err(|e| format!("{at}.select.{list}[{i}]: {e}"))?;
            }
        }
        if let Some(days) = self.retain_days {
            if !(1..=36_500).contains(&days) {
                return Err(format!("{at}.retain_days: {days} is not between 1 and 36500"));
            }
        }
        match &self.trigger {
            LogTrigger::Interval { every_ms } => {
                if !(MIN_PERIOD_MS..=MAX_PERIOD_MS).contains(every_ms) {
                    return Err(format!(
                        "{at}.trigger.every_ms: {every_ms} is not between {MIN_PERIOD_MS} and {MAX_PERIOD_MS}"
                    ));
                }
            }
            LogTrigger::Condition { when, mode, every_ms } => {
                when.validate(&format!("{at}.trigger.when"))?;
                match (mode, every_ms) {
                    (CondMode::Rising, Some(_)) => {
                        return Err(format!(
                            "{at}.trigger.every_ms: only with mode while_true (rising logs once per edge)"
                        ));
                    }
                    (CondMode::WhileTrue, None) => {
                        return Err(format!("{at}.trigger.every_ms: mode while_true needs the period"));
                    }
                    (CondMode::WhileTrue, Some(every)) if !(MIN_PERIOD_MS..=MAX_PERIOD_MS).contains(every) => {
                        return Err(format!(
                            "{at}.trigger.every_ms: {every} is not between {MIN_PERIOD_MS} and {MAX_PERIOD_MS}"
                        ));
                    }
                    _ => {}
                }
            }
            LogTrigger::OnChange { deadband, heartbeat_ms } => {
                if !deadband.is_finite() || *deadband < 0.0 {
                    return Err(format!("{at}.trigger.deadband: must be a number of 0 or more"));
                }
                if let Some(h) = heartbeat_ms {
                    if !(MIN_HEARTBEAT_MS..=MAX_PERIOD_MS).contains(h) {
                        return Err(format!(
                            "{at}.trigger.heartbeat_ms: {h} is not between {MIN_HEARTBEAT_MS} and {MAX_PERIOD_MS}"
                        ));
                    }
                }
            }
        }
        if let Some(run) = &self.run {
            run.start.validate(&format!("{at}.run.start"))?;
            if let Some(stop) = &run.stop {
                stop.validate(&format!("{at}.run.stop"))?;
            }
        }
        if !is_slug(&self.destination) {
            return Err(format!("{at}.destination: {:?} is not the name of a destination", self.destination));
        }
        let parts: Vec<&str> = self.table.split('.').collect();
        if parts.len() > 2 || !parts.iter().all(|p| is_ident(p)) {
            return Err(format!(
                "{at}.table: {:?} must be table or schema.table, each [A-Za-z_][A-Za-z0-9_]{{0,62}}",
                self.table
            ));
        }
        if parts.last().is_some_and(|t| t.eq_ignore_ascii_case(STATE_TABLE)) {
            return Err(format!("{at}.table: {STATE_TABLE} is the logger's own table"));
        }
        self.validate_columns(at)
    }

    fn validate_columns(&self, at: &str) -> Result<(), String> {
        for (key, column) in &self.columns {
            if !is_ident(column) {
                return Err(format!(
                    "{at}.columns.{key}: {column:?} is not a column name [A-Za-z_][A-Za-z0-9_]{{0,62}}"
                ));
            }
        }
        if !is_ident(self.time_column()) {
            return Err(format!("{at}.time_column: {:?} is not a column name", self.time_column()));
        }
        let mut names: Vec<(String, String)> = vec![("time_column".into(), self.time_column().into())];
        match self.layout {
            Layout::Narrow => {
                if let Some(k) = self.columns.keys().find(|k| !NARROW_COLUMNS.contains(&k.as_str())) {
                    return Err(format!(
                        "{at}.columns.{k}: a narrow table has the columns {}",
                        NARROW_COLUMNS.join(", ")
                    ));
                }
                let all = self.narrow_columns();
                names.extend(NARROW_COLUMNS.iter().zip(all.iter().skip(1)).map(|(k, v)| (k.to_string(), v.clone())));
            }
            Layout::Wide => {
                for (i, p) in self.select.include.iter().enumerate() {
                    if p.contains('*') || p.starts_with("group:") || split_tag_path(p).is_none() {
                        return Err(format!(
                            "{at}.select.include[{i}]: a wide table needs exact tag paths Channel/Device/Tag, got {p:?}"
                        ));
                    }
                }
                if !self.select.exclude.is_empty() || self.select.system {
                    return Err(format!("{at}.select: a wide table lists its tags in include only"));
                }
                if let Some(k) = self.columns.keys().find(|k| !self.select.include.contains(k)) {
                    return Err(format!("{at}.columns.{k}: not one of the tags in select.include"));
                }
                names.extend(self.select.include.iter().map(|p| (p.clone(), self.wide_column(p))));
            }
        }
        let mut seen: HashMap<String, &str> = HashMap::new();
        for (key, column) in &names {
            // SQL treats unquoted and, in SQLite, quoted names without regard to case
            if let Some(other) = seen.insert(column.to_ascii_lowercase(), key) {
                return Err(format!(
                    "{at}.columns: {key} and {other} would both be the column {column:?}; rename one in columns"
                ));
            }
        }
        Ok(())
    }
}

/// The default column of a tag in a wide table: the tag name in lower case, other characters as `_`.
pub fn default_column(path: &str) -> String {
    let tag = split_tag_path(path).map_or(path, |(_, t)| t);
    let mut out: String =
        tag.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect();
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert_str(0, "t_");
    }
    out.truncate(MAX_IDENT);
    out
}

pub fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    s.len() <= MAX_IDENT
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ID
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
}

/// The `log_groups` of a project: each group, unique ids, and groups that share a table agree on its columns.
pub fn validate_log_groups(groups: &[LogGroup]) -> Result<(), String> {
    if groups.len() > MAX_GROUPS {
        return Err(format!("log_groups: {} groups, more than {MAX_GROUPS}", groups.len()));
    }
    let mut ids = HashSet::new();
    let mut tables: HashMap<(String, String), &LogGroup> = HashMap::new();
    for (i, g) in groups.iter().enumerate() {
        g.validate(&format!("log_groups[{i}]"))?;
        if !ids.insert(g.id.as_str()) {
            return Err(format!("log_groups[{i}].id: {:?} is used by another log group", g.id));
        }
        let key = (g.destination.clone(), g.table.to_ascii_lowercase());
        if let Some(other) = tables.insert(key, g) {
            let same = g.layout == other.layout
                && g.time_column() == other.time_column()
                && g.columns == other.columns
                && (g.layout == Layout::Narrow || g.select == other.select);
            if !same {
                return Err(format!(
                    "log_groups[{i}] ({}).table: {:?} is also written by {} with other columns",
                    g.id, g.table, other.id
                ));
            }
        }
    }
    Ok(())
}

/// The rules that need the node: each destination exists, and only PostgreSQL has schemas.
pub fn check_log_groups(groups: &[LogGroup], node: &LoggerNodeCfg) -> Result<(), String> {
    for (i, g) in groups.iter().enumerate() {
        let at = format!("log_groups[{i}] ({})", g.id);
        // a disabled group writes nothing: it may name a destination the node does not have yet (an imported group
        // does, D-572); enabling it is checked again by the API
        if !g.enabled && !node.destinations.contains_key(&g.destination) {
            continue;
        }
        let Some(d) = node.destinations.get(&g.destination) else {
            let known: Vec<&str> = node.destinations.keys().map(String::as_str).collect();
            let known =
                if known.is_empty() { "the node has none".into() } else { format!("known: {}", known.join(", ")) };
            return Err(format!(
                "{at}.destination: no destination named {:?} in node.yaml logger.destinations ({known})",
                g.destination
            ));
        };
        // an ODBC destination set to `sqlite` reads `a.b` as a table of an attached database: a typo, not a schema
        if g.table.contains('.') && matches!(d, DestinationCfg::Odbc { dialect: OdbcDialect::Sqlite, .. }) {
            return Err(format!(
                "{at}.table: schema.table is not for {:?}: its dialect is sqlite, which has no schemas",
                g.destination
            ));
        }
        if g.table.contains('.') && !matches!(d.kind(), "postgres" | "odbc") {
            return Err(format!(
                "{at}.table: schema.table is for PostgreSQL and ODBC; {:?} is {}",
                g.destination,
                d.kind()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn group(extra: Value) -> Result<LogGroup, String> {
        let mut v = json!({"id": "g1", "select": {"include": ["P/D/*"]}, "trigger": {"kind": "interval", "every_ms": 1000},
                           "destination": "db", "table": "t"});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        let g: LogGroup = serde_json::from_value(v).map_err(|e| e.to_string())?;
        g.validate("log_groups[0]")?;
        Ok(g)
    }

    #[test]
    fn groups_parse_with_defaults_and_stay_quiet_when_written_back() {
        let g = group(json!({})).unwrap();
        assert!(g.enabled && g.create_table && g.layout == Layout::Narrow);
        assert_eq!(g.narrow_columns(), ["time", "tag", "value", "text", "quality"].map(String::from));
        let text = serde_json::to_string(&g).unwrap();
        for absent in ["enabled", "create_table", "layout", "columns", "time_column", "description"] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
        let w = group(json!({"layout": "wide", "select": {"include": ["P/D/RUN", "P/D/Pump.Speed", "P/D/1st"]},
                             "columns": {"P/D/RUN": "running"}, "time_column": "ts",
                             "trigger": {"kind": "on_change", "deadband": 0.5}}))
        .unwrap();
        assert_eq!(
            ["P/D/RUN", "P/D/Pump.Speed", "P/D/1st"].map(|p| w.wide_column(p)),
            ["running", "pump_speed", "t_1st"].map(String::from)
        );
        assert_eq!(group(json!({"table": "plant.tanks"})).unwrap().table, "plant.tanks");
    }

    #[test]
    fn bad_groups_are_refused_with_the_field() {
        let wide = |extra: Value| {
            let mut v = json!({"layout": "wide", "select": {"include": ["P/D/A", "P/E/A"]}});
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            group(v)
        };
        let cases: Vec<(Result<LogGroup, String>, &str)> = vec![
            (group(json!({"id": "A b"})), ".id"),
            (group(json!({"select": {"include": []}})), "at least one"),
            (group(json!({"select": {"include": ["event:device_status_changed"]}})), "events cannot be logged"),
            (group(json!({"trigger": {"kind": "interval", "every_ms": 99}})), "every_ms"),
            (group(json!({"trigger": {"kind": "on_change", "deadband": -1}})), "deadband"),
            (group(json!({"trigger": {"kind": "on_change", "heartbeat_ms": 10}})), "heartbeat_ms"),
            (group(json!({"trigger": {"kind": "daily"}})), "unknown variant"),
            (group(json!({"table": "a.b.c"})), ".table"),
            (group(json!({"table": "t; drop table x"})), ".table"),
            (group(json!({"table": "OPENCAP_LOGGER_STATE"})), "own table"),
            (group(json!({"columns": {"value": "a b"}})), "not a column name"),
            (group(json!({"columns": {"speed": "s"}})), "a narrow table has"),
            (group(json!({"columns": {"value": "TAG"}})), "would both be"),
            (group(json!({"time_column": "quality"})), "would both be"),
            (group(json!({"layout": "wide"})), "exact tag paths"),
            (wide(json!({})), "would both be"),
            (wide(json!({"columns": {"P/D/Z": "z", "P/E/A": "b"}})), "not one of the tags"),
            (group(json!({"extra": 1})), "unknown field"),
        ];
        for (r, want) in cases {
            let e = r.unwrap_err();
            assert!(e.contains(want), "{want}: {e}");
        }
        wide(json!({"columns": {"P/E/A": "a_of_e"}})).unwrap();
    }

    fn term(tag: &str, op: &str, value: Value) -> Value {
        json!({"tag": tag, "op": op, "value": value})
    }

    #[test]
    fn conditions_are_a_term_or_two_terms_joined_and_are_written_back_as_they_came() {
        let one = term("P/D/RUN", "==", json!(true));
        let both = json!({"and": [term("P/D/LEVEL", ">=", json!(5)), term("P/D/MODE", "!=", json!("off"))]});
        let either = json!({"or": [term("P/D/A", "<", json!(1.5)), term("P/D/B", "==", json!(0))]});
        for (when, mode, every) in [
            (one.clone(), None, None),
            (both.clone(), Some("rising"), None),
            (either.clone(), Some("while_true"), Some(1000)),
        ] {
            let mut trigger = json!({"kind": "condition", "when": when});
            if let Some(m) = mode {
                trigger["mode"] = json!(m);
            }
            if let Some(e) = every {
                trigger["every_ms"] = json!(e);
            }
            let g = group(json!({"trigger": trigger.clone()})).unwrap();
            let mut written = serde_json::to_value(&g.trigger).unwrap();
            // `rising` is the default and is not written
            if mode == Some("rising") {
                trigger.as_object_mut().unwrap().remove("mode");
            }
            assert_eq!(written.take(), trigger, "an integer stays an integer, a default is left out");
        }
        let g = group(json!({"run": {"start": one, "stop": both}})).unwrap();
        assert_eq!(
            g.condition_tags(),
            [
                ("run.start.tag".to_string(), "P/D/RUN"),
                ("run.stop.and[0].tag".to_string(), "P/D/LEVEL"),
                ("run.stop.and[1].tag".to_string(), "P/D/MODE")
            ]
        );
        let text = serde_json::to_string(&g).unwrap();
        assert!(text.contains(r#""stop":{"and":[{"tag":"P/D/LEVEL","op":">=","value":5}"#), "{text}");
    }

    #[test]
    fn bad_conditions_and_triggers_are_refused_with_the_field() {
        let cond = |when: Value| group(json!({"trigger": {"kind": "condition", "when": when}}));
        let t = || term("P/D/RUN", "==", json!(1));
        let cases: Vec<(Result<LogGroup, String>, &str)> = vec![
            (cond(json!({})), "a condition is {tag, op, value}"),
            (cond(json!({"tag": "P/D/A", "op": "=="})), "needs tag, op and value"),
            (cond(json!({"and": [t()]})), "and takes exactly two terms, got 1"),
            (cond(json!({"or": [t(), t(), t()]})), "or takes exactly two terms, got 3"),
            (cond(json!({"and": [t(), t()], "or": [t(), t()]})), "a condition is {tag, op, value}"),
            (cond(json!({"and": [t(), t()], "tag": "P/D/A", "op": "==", "value": 1})), "a condition is"),
            (cond(json!({"not": t()})), "unknown field"),
            (cond(term("P/D/*", "==", json!(1))), "exact path of a tag"),
            (cond(term("P/D", "==", json!(1))), "exact path of a tag"),
            (cond(term("P/D/A", "~=", json!(1))), "unknown variant"),
            (cond(term("P/D/A", ">", json!("x"))), "a text or a bool is compared with == or !="),
            (cond(term("P/D/A", "<=", json!(true))), "a text or a bool is compared with == or !="),
            (cond(term("P/D/A", "==", json!(null))), "needs tag, op and value"),
            (cond(json!({"and": [t(), term("P/D/*", "==", json!(1))]})), "when.and[1].tag"),
            (
                group(json!({"trigger": {"kind": "condition", "when": t(), "every_ms": 1000}})),
                "only with mode while_true",
            ),
            (group(json!({"trigger": {"kind": "condition", "when": t(), "mode": "while_true"}})), "needs the period"),
            (
                group(json!({"trigger": {"kind": "condition", "when": t(), "mode": "while_true", "every_ms": 50}})),
                "every_ms",
            ),
            (group(json!({"trigger": {"kind": "condition", "when": t(), "mode": "sometimes"}})), "unknown variant"),
            (group(json!({"trigger": {"kind": "condition"}})), "missing field"),
            (group(json!({"run": {"stop": t()}})), "missing field"),
            (group(json!({"run": {"start": term("a/b", "==", json!(1))}})), "run.start.tag"),
            (group(json!({"run": {"start": t(), "stop": term("P/D/*", "==", json!(1))}})), "run.stop.tag"),
            (group(json!({"run": {"start": t(), "latch": true}})), "unknown field"),
        ];
        for (r, want) in cases {
            let e = r.unwrap_err();
            assert!(e.contains(want), "{want}: {e}");
        }
        // a text is compared with == and !=, and the longest values are allowed
        cond(term("P/D/MODE", "!=", json!("auto"))).unwrap();
        group(json!({"trigger": {"kind": "condition", "when": t(), "mode": "while_true", "every_ms": 100}})).unwrap();
    }

    #[test]
    fn groups_that_share_a_table_agree_on_its_columns_and_the_node_knows_the_destination() {
        let a = group(json!({})).unwrap();
        let b = LogGroup { id: "g2".into(), ..a.clone() };
        validate_log_groups(&[a.clone(), b.clone()]).unwrap();
        let other = LogGroup { time_column: Some("ts".into()), ..b.clone() };
        assert!(validate_log_groups(&[a.clone(), other]).unwrap_err().contains("other columns"));
        assert!(validate_log_groups(&[a.clone(), a.clone()]).unwrap_err().contains("used by another"));
        let node: LoggerNodeCfg =
            serde_json::from_value(json!({"destinations": {"db": {"type": "sqlite", "path": "x"}}})).unwrap();
        check_log_groups(std::slice::from_ref(&a), &node).unwrap();
        assert!(check_log_groups(std::slice::from_ref(&a), &LoggerNodeCfg::default())
            .unwrap_err()
            .contains("the node has none"));
        let schema = LogGroup { table: "s.t".into(), ..a.clone() };
        assert!(check_log_groups(std::slice::from_ref(&schema), &node).unwrap_err().contains("PostgreSQL"));
        // ODBC takes a schema, except when it is set to the dialect of SQLite
        let odbc = |dialect: &str| -> LoggerNodeCfg {
            serde_json::from_value(json!({"destinations": {"db": {"type": "odbc", "dsn": "a", "dialect": dialect}}}))
                .unwrap()
        };
        let to_db = LogGroup { destination: "db".into(), ..schema };
        check_log_groups(std::slice::from_ref(&to_db), &odbc("sqlserver")).unwrap();
        check_log_groups(std::slice::from_ref(&to_db), &odbc("auto")).unwrap();
        assert!(check_log_groups(std::slice::from_ref(&to_db), &odbc("sqlite")).unwrap_err().contains("no schemas"));
    }

    #[test]
    fn destinations_take_environment_variable_names_only() {
        let node = |d: Value| -> Result<(), String> {
            let n: LoggerNodeCfg =
                serde_json::from_value(json!({"destinations": {"db": d}})).map_err(|e| e.to_string())?;
            n.validate()
        };
        let pg = |extra: Value| {
            let mut v = json!({"type": "postgres", "host": "192.0.2.20", "database": "plant", "user_env": "PG_USER"});
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            node(v)
        };
        pg(json!({"password_env": "PG_PASSWORD"})).unwrap();
        pg(json!({"tls": false})).unwrap();
        for (r, want) in [
            (pg(json!({"password": "hunter2"})), "unknown field"),
            (pg(json!({"user": "admin"})), "unknown field"),
            (pg(json!({"password_env": "p@ss word!"})), "NAME of an environment variable"),
            (pg(json!({"user_env": ""})), "NAME of an environment variable"),
            (pg(json!({"host": "postgres://u:p@h"})), ".host"),
            (pg(json!({"port": 0})), ".port"),
            (pg(json!({"tls": false, "ca_file": "ca.pem"})), "only with tls"),
            (node(json!({"type": "sqlite", "path": " "})), ".path"),
            (node(json!({"type": "csv", "directory": "d", "max_bytes": 10})), "max_bytes"),
            (node(json!({"type": "oracle"})), "unknown variant"),
            (node(json!({"type": "odbc"})), "exactly one of dsn"),
            (node(json!({"type": "odbc", "dsn": "a", "connection_string_env": "CS"})), "exactly one of dsn"),
            (node(json!({"type": "odbc", "dsn": "a;SERVER=evil"})), ".dsn"),
            (node(json!({"type": "odbc", "dsn": "DRIVER={x}"})), ".dsn"),
            (node(json!({"type": "odbc", "dsn": "a", "password": "hunter2"})), "unknown field"),
            (node(json!({"type": "odbc", "dsn": "a", "password_env": "p@ss"})), "NAME of an environment variable"),
            (node(json!({"type": "odbc", "connection_string_env": "DSN=a;PWD=x"})), "NAME of an environment variable"),
            (node(json!({"type": "odbc", "connection_string_env": "CS", "user_env": "U"})), "go with dsn"),
            (node(json!({"type": "odbc", "dsn": "a", "batch_rows": 0})), ".batch_rows"),
            (node(json!({"type": "odbc", "dsn": "a", "login_timeout_s": 0})), ".login_timeout_s"),
            (node(json!({"type": "odbc", "dsn": "a", "dialect": "db2"})), "unknown variant"),
        ] {
            let e = r.unwrap_err();
            assert!(e.contains(want), "{want}: {e}");
        }
        node(json!({"type": "odbc", "dsn": "Plant Historian", "user_env": "U", "password_env": "P"})).unwrap();
        node(json!({"type": "odbc", "connection_string_env": "OPENCAP_CS", "dialect": "sqlserver", "batch_rows": 1}))
            .unwrap();
        node(json!({"type": "odbc", "dsn": "a"})).unwrap();
        let n = LoggerNodeCfg::default();
        assert_eq!(n.directory("data/saf.sqlite"), PathBuf::from("data/logger"));
    }

    #[test]
    fn an_odbc_destination_shows_where_never_the_login() {
        let cfg: DestinationCfg =
            serde_json::from_value(json!({"type": "odbc", "dsn": "Hist", "user_env": "SECRET_NAME"})).unwrap();
        assert_eq!((cfg.kind(), cfg.target().as_str()), ("odbc", "odbc:Hist"));
        let cfg: DestinationCfg =
            serde_json::from_value(json!({"type": "odbc", "connection_string_env": "SECRET_NAME"})).unwrap();
        assert!(!cfg.target().contains("SECRET_NAME"), "{}", cfg.target());
        // defaults are not written back
        let v = serde_json::to_value(&cfg).unwrap();
        assert_eq!(v, json!({"type": "odbc", "connection_string_env": "SECRET_NAME"}));
    }
}
