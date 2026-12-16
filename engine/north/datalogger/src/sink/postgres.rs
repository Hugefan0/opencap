//! PostgreSQL (`docs/spec/data-logger.md` sections 3 and 5), with tokio-postgres: the rows and the last outbox row go
//! in one transaction, so a lost connection or a stopped server loses and repeats nothing. Every value is sent as text
//! and cast in the statement. User and password come from environment variables only.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use tokio_postgres::config::SslMode;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Config, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;

use opencap_core::config::logger::{DestinationCfg, STATE_TABLE};

use super::{quoted, quoted_table, Entry, Env, Sink, SinkError};
use crate::record::{ColType, Record};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// Most parameters of one statement (the protocol allows 65535).
const MAX_PARAMS: usize = 30_000;
const MAX_ROWS: usize = 1000;

fn sql_type(kind: ColType) -> &'static str {
    match kind {
        ColType::Time => "timestamptz",
        ColType::Text => "text",
        ColType::Float => "double precision",
        ColType::Bool => "boolean",
        ColType::Int => "bigint",
        ColType::Numeric => "numeric(20,0)",
    }
}

fn cast(kind: ColType) -> &'static str {
    match kind {
        ColType::Time => "::text::timestamptz",
        ColType::Text => "::text",
        ColType::Float => "::text::double precision",
        ColType::Bool => "::text::boolean",
        ColType::Int => "::text::bigint",
        ColType::Numeric => "::text::numeric",
    }
}

pub(crate) fn create_sql(r: &Record) -> String {
    let columns: Vec<String> = r.columns.iter().map(|c| format!("{} {}", quoted(&c.name), sql_type(c.kind))).collect();
    format!("CREATE TABLE IF NOT EXISTS {} ({})", quoted_table(&r.table), columns.join(", "))
}

/// One INSERT of `rows` rows.
pub(crate) fn insert_sql(r: &Record, rows: usize) -> String {
    let names: Vec<String> = r.columns.iter().map(|c| quoted(&c.name)).collect();
    let width = r.columns.len();
    let tuples: Vec<String> = (0..rows)
        .map(|row| {
            let cells: Vec<String> = r
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| format!("${}{}", row * width + i + 1, cast(c.kind)))
                .collect();
            format!("({})", cells.join(", "))
        })
        .collect();
    format!("INSERT INTO {} ({}) VALUES {}", quoted_table(&r.table), names.join(", "), tuples.join(", "))
}

/// SQLSTATE classes 22 (data) and 23 (constraint): the rows themselves are refused.
pub fn refuses_rows(code: &str) -> bool {
    code.starts_with("22") || code.starts_with("23")
}

/// What a PostgreSQL error says, with its SQLSTATE (also used by the streams' SQL sink).
pub fn described(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => format!("postgres: {} ({})", db.message(), db.code().code()),
        None => match std::error::Error::source(e) {
            Some(cause) => format!("postgres: {e}: {cause}"),
            None => format!("postgres: {e}"),
        },
    }
}

fn unavailable(e: tokio_postgres::Error) -> SinkError {
    SinkError::Unavailable(described(&e))
}

fn insert_failed(e: tokio_postgres::Error) -> SinkError {
    match e.code() {
        Some(code) if refuses_rows(code.code()) => SinkError::Rejected(described(&e)),
        _ => unavailable(e),
    }
}

/// A rustls connector that verifies the server against `ca_file` or the system's authorities (also used by the
/// streams' SQL sink).
pub fn tls_connector(ca_file: Option<&str>) -> Result<MakeRustlsConnect, SinkError> {
    let bad = |m: String| SinkError::Unavailable(m);
    let mut roots = rustls::RootCertStore::empty();
    match ca_file {
        Some(path) => {
            for cert in CertificateDer::pem_file_iter(path).map_err(|e| bad(format!("ca_file {path}: {e}")))? {
                let cert = cert.map_err(|e| bad(format!("ca_file {path}: {e}")))?;
                roots.add(cert).map_err(|e| bad(format!("ca_file {path}: {e}")))?;
            }
        }
        None => {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        }
    }
    if roots.is_empty() {
        return Err(bad("no certificate authority to verify the server with".into()));
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| bad(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(MakeRustlsConnect::new(config))
}

struct Session {
    client: Client,
    /// Tables this session has already made sure of.
    ensured: HashSet<String>,
    connection: tokio::task::JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

pub struct PostgresSink {
    cfg: DestinationCfg,
    env: Env,
    session: Option<Session>,
    pruner: super::Pruner,
}

impl PostgresSink {
    pub fn new(cfg: DestinationCfg, env: Env) -> Self {
        Self { cfg, env, session: None, pruner: super::Pruner::default() }
    }

    /// Delete what the retention rules say, at most once an hour and only while the wall clock can be trusted (the
    /// pruner says), in chunks so no pass holds a lock for long.
    async fn prune(&mut self) -> Result<(), SinkError> {
        let Some(now) = self.pruner.begin() else { return Ok(()) };
        let session = match self.session.take() {
            Some(s) if !s.client.is_closed() => s,
            _ => self.connect().await?,
        };
        let mut result = Ok(());
        'rules: for r in self.pruner.rules() {
            let cutoff = opencap_core::value::iso_utc(now - chrono::Duration::days(i64::from(r.days)));
            let (t, c) = (quoted_table(&r.table), quoted(&r.time_column));
            let sql = format!(
                "DELETE FROM {t} WHERE ctid IN (SELECT ctid FROM {t} WHERE {c} < $1::text::timestamptz LIMIT {})",
                super::PRUNE_CHUNK
            );
            let mut total = 0;
            for _ in 0..super::PRUNE_MAX_CHUNKS {
                let run = async {
                    session.client.batch_execute("SET statement_timeout = '60s'").await?;
                    session.client.execute(&sql, &[&cutoff]).await
                };
                match tokio::time::timeout(WRITE_TIMEOUT, run).await {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => total += n,
                    // 42P01 no such table, 42703 no such column: nothing to prune yet
                    Ok(Err(e)) if matches!(e.code().map(|c| c.code()), Some("42P01" | "42703")) => break,
                    Ok(Err(e)) => {
                        result = Err(unavailable(e));
                        break 'rules;
                    }
                    Err(_) => {
                        result = Err(SinkError::Unavailable("postgres: pruning timed out".into()));
                        break 'rules;
                    }
                }
            }
            if total > 0 {
                tracing::info!(table = %r.table, rows = total, days = r.days, "logger.pruned");
            }
        }
        if result.is_ok() {
            self.session = Some(session);
        }
        result
    }

    async fn connect(&self) -> Result<Session, SinkError> {
        let DestinationCfg::Postgres { host, port, database, user_env, password_env, tls, ca_file } = &self.cfg else {
            return Err(SinkError::Unavailable("not a PostgreSQL destination".into()));
        };
        let variable = |name: &str| {
            (self.env)(name)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| SinkError::Unavailable(format!("the environment variable {name} is not set")))
        };
        let mut config = Config::new();
        config
            .host(host)
            .port(*port)
            .dbname(database)
            .user(variable(user_env)?)
            .connect_timeout(CONNECT_TIMEOUT)
            .application_name("opencap-logger");
        if let Some(name) = password_env {
            config.password(variable(name)?);
        }
        let session = |client, connection| Session { client, ensured: HashSet::new(), connection };
        let session = if *tls {
            config.ssl_mode(SslMode::Require);
            let (client, connection) = config.connect(tls_connector(ca_file.as_deref())?).await.map_err(unavailable)?;
            session(client, tokio::spawn(async move { drop(connection.await) }))
        } else {
            config.ssl_mode(SslMode::Disable);
            let (client, connection) = config.connect(NoTls).await.map_err(unavailable)?;
            session(client, tokio::spawn(async move { drop(connection.await) }))
        };
        session
            .client
            .batch_execute(&format!(
                "CREATE TABLE IF NOT EXISTS {STATE_TABLE} (writer text PRIMARY KEY, last_id bigint NOT NULL)"
            ))
            .await
            .map_err(unavailable)?;
        Ok(session)
    }

    async fn apply(session: &mut Session, writer: &str, entries: &[Entry]) -> Result<(), SinkError> {
        let tx = session.client.transaction().await.map_err(unavailable)?;
        tx.batch_execute("SET LOCAL statement_timeout = '30s'").await.map_err(unavailable)?;
        let mut last: i64 = tx
            .query_opt(&format!("SELECT last_id FROM {STATE_TABLE} WHERE writer = $1 FOR UPDATE"), &[&writer])
            .await
            .map_err(unavailable)?
            .map_or(0, |row| row.get(0));
        let mut made = Vec::new();
        for e in entries {
            if e.id <= last {
                continue;
            }
            let r = &e.record;
            if r.create && !session.ensured.contains(&r.table) && !made.contains(&r.table) {
                tx.batch_execute(&create_sql(r)).await.map_err(unavailable)?;
                made.push(r.table.clone());
            }
            let per = (MAX_PARAMS / r.columns.len()).clamp(1, MAX_ROWS);
            for chunk in r.rows.chunks(per) {
                let params: Vec<&(dyn ToSql + Sync)> =
                    chunk.iter().flatten().map(|c| c as &(dyn ToSql + Sync)).collect();
                tx.execute(&insert_sql(r, chunk.len()), &params).await.map_err(insert_failed)?;
            }
            last = e.id;
        }
        tx.execute(
            &format!(
                "INSERT INTO {STATE_TABLE} (writer, last_id) VALUES ($1, $2) \
                 ON CONFLICT (writer) DO UPDATE SET last_id = excluded.last_id"
            ),
            &[&writer, &last],
        )
        .await
        .map_err(unavailable)?;
        // a deferred constraint speaks up here
        tx.commit().await.map_err(insert_failed)?;
        session.ensured.extend(made);
        Ok(())
    }
}

#[async_trait]
impl Sink for PostgresSink {
    fn set_retention(&mut self, rules: Vec<super::Retention>) {
        self.pruner.set_rules(rules);
    }

    fn set_prune_control(&mut self, control: super::PruneControl) {
        self.pruner.set_control(control);
    }

    async fn idle(&mut self) -> Result<(), SinkError> {
        self.prune().await
    }

    async fn write(&mut self, writer: &str, entries: &[Entry]) -> Result<(), SinkError> {
        let work = async {
            let mut session = match self.session.take() {
                Some(s) if !s.client.is_closed() => s,
                _ => self.connect().await?,
            };
            let result = Self::apply(&mut session, writer, entries).await;
            // after a refused row the connection is fine; after anything else it is made anew (and the tables looked
            // at again: one may have been dropped)
            if !matches!(result, Err(SinkError::Unavailable(_))) {
                self.session = Some(session);
            }
            result
        };
        tokio::time::timeout(WRITE_TIMEOUT, work)
            .await
            .unwrap_or_else(|_| Err(SinkError::Unavailable("postgres: the write timed out".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Column;

    #[test]
    fn statements_quote_names_and_cast_every_parameter() {
        let r = Record {
            group: "g".into(),
            table: "plant.tanks".into(),
            create: true,
            columns: vec![Column::new("time", ColType::Time), Column::new("odd\"name", ColType::Numeric)],
            rows: vec![],
        };
        assert_eq!(
            create_sql(&r),
            r#"CREATE TABLE IF NOT EXISTS "plant"."tanks" ("time" timestamptz, "odd""name" numeric(20,0))"#
        );
        assert_eq!(
            insert_sql(&r, 2),
            r#"INSERT INTO "plant"."tanks" ("time", "odd""name") VALUES ($1::text::timestamptz, $2::text::numeric), ($3::text::timestamptz, $4::text::numeric)"#
        );
        assert!(refuses_rows("23505") && refuses_rows("22P02") && !refuses_rows("42P01") && !refuses_rows("08006"));
    }
}
