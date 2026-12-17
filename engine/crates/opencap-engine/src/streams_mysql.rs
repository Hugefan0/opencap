//! The SQL sink of the output streams for MySQL and MariaDB (RFC 0006 §6): one statement per message, delivered as
//! [`crate::streams_pg`] does for PostgreSQL.
//!
//! - The messages of a batch run in **one transaction**, committed in `flush` before they leave the outbox; each
//!   message runs under a `SAVEPOINT`.
//! - What the database refuses for what it is (a duplicate key, a NOT NULL, a value out of range or too long, a CHECK,
//!   a foreign key) is rolled back alone and becomes a dead letter; the rest of the batch goes on.
//! - A lost connection, a stopped server, a deadlock (the server rolled the transaction back), a timeout, a missing
//!   table or a wrong statement **waits**: the message stays at the head of the outbox and is tried again.
//! - Delivery is at least once; `INSERT ... ON DUPLICATE KEY UPDATE` (or `INSERT IGNORE`) on a unique column filled
//!   from `_key` makes it exactly once.
//! - **TLS** (`tls: true`, the default; D-602): the connection is upgraded in the MySQL handshake (rustls 0.23 with ring, as
//!   every other connection of the node) and the server's certificate is verified against `ca_file` (one or more authorities
//!   in a PEM or DER file) or, without it, the **operating system's trust store** (`rustls-native-certs`), and against the
//!   host name of the connection. `trust_server_certificate: true` encrypts without verifying (a self-signed test server).
//!   `tls: false` is plain TCP, on purpose, for a closed network. The library's own list of authorities (webpki-roots, a
//!   licence the project does not accept) is not used: see [`tls_options`].
//! - The placeholders are `?`; every parameter is sent as text, so the statement casts it (`CAST(? AS DATETIME(3))`).
//!   Run the database in strict mode (`STRICT_TRANS_TABLES`, the default of MySQL 5.7 and later) so that a value that
//!   does not fit is refused instead of changed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Error, OptsBuilder, Params, SslOpts, Value};
use opencap_core::config::streams::{ConnectionCfg, SinkSpec};
use rustls::pki_types::{pem::PemObject, CertificateDer};
use tokio::runtime::Handle;

use crate::streams_out::{Item, SendError, Sender};
use crate::streams_pg::bind;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

struct Session {
    conn: Conn,
    in_tx: bool,
    pending: usize,
}

pub struct MysqlSender {
    handle: Handle,
    host: String,
    port: u16,
    database: String,
    user_env: String,
    password_env: Option<String>,
    tls: bool,
    ca_file: Option<String>,
    trust_server_certificate: bool,
    timeout: Duration,
    sinks: Arc<RwLock<HashMap<String, SinkSpec>>>,
    session: Mutex<Option<Session>>,
    lost: Mutex<Option<String>>,
}

/// SQL errors that are about the message itself, not the server: the message is a dead letter.
fn refuses_row(code: u16) -> bool {
    matches!(
        code,
        1048   // column cannot be null
        | 1062 // duplicate entry
        | 1263 // data truncated (null into NOT NULL)
        | 1264 // out of range
        | 1265 // data truncated
        | 1292 // incorrect datetime value
        | 1366 // incorrect value for a column
        | 1406 // data too long
        | 1451 | 1452 // foreign key
        | 3819 | 4025 // check constraint
    )
}

/// An authority that signs nothing (EC P-256, valid to 2126, its key was not kept): the root of a connection that trusts the server
/// without verifying it, see [`tls_options`].
const PLACEHOLDER_ROOT: &[u8] = include_bytes!("streams_mysql_placeholder_root.der");

/// The certificates of the operating system's trust store that rustls can use (one it cannot parse is left out, as
/// `RootCertStore::add_parsable_certificates` does for the other connections).
fn os_roots() -> Vec<CertificateDer<'static>> {
    rustls_native_certs::load_native_certs()
        .certs
        .into_iter()
        .filter(|c| rustls::RootCertStore::empty().add(c.clone()).is_ok())
        .collect()
}

/// The authorities in `ca_file`: every certificate of a PEM file, or the one of a DER file.
fn read_ca_file(path: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("ca_file {path}: {e}"))?;
    let certs: Vec<CertificateDer<'static>> = if bytes.windows(10).any(|w| w == b"-----BEGIN") {
        CertificateDer::pem_slice_iter(&bytes).collect::<Result<_, _>>().map_err(|e| format!("ca_file {path}: {e}"))?
    } else if bytes.is_empty() {
        Vec::new()
    } else {
        vec![CertificateDer::from(bytes)]
    };
    // a file that is not a certificate is an error here, not a refused handshake later
    for c in &certs {
        rustls::RootCertStore::empty().add(c.clone()).map_err(|e| format!("ca_file {path}: not a certificate: {e}"))?;
    }
    if certs.is_empty() {
        return Err(format!("ca_file {path}: no certificate in the file"));
    }
    Ok(certs)
}

/// The TLS options of a MySQL connection (D-602): what `mysql_async` verifies the server with. The library's own list of
/// authorities is switched off whatever happens (it is an empty list in this build, `vendor/webpki-roots-empty`); the roots are
///
/// - with `trust_server_certificate`: none, and nothing is verified (the connection is encrypted, the server is anyone);
/// - else `ca_file`'s certificates **only** (a private authority replaces the system's, as for PostgreSQL and SQL Server);
/// - else those of the operating system (`os_roots`, a parameter so that a test does not depend on the machine's store).
///
/// The server's name is checked against the connection's `host` unless the certificate is trusted without verification.
fn tls_options(
    ca_file: Option<&str>,
    trust_server_certificate: bool,
    os_roots: impl FnOnce() -> Vec<CertificateDer<'static>>,
) -> Result<SslOpts, String> {
    let ssl = SslOpts::default().with_disable_built_in_roots(true);
    if trust_server_certificate {
        // the library builds a certificate verifier before it knows that it will accept anything, and refuses to build one over an
        // empty store: it is given one authority that signs nothing and is never consulted
        return Ok(ssl.with_danger_accept_invalid_certs(true).with_root_certs(vec![PLACEHOLDER_ROOT.to_vec().into()]));
    }
    let roots = match ca_file {
        Some(path) => read_ca_file(path)?,
        None => os_roots(),
    };
    if roots.is_empty() {
        return Err("the operating system's trust store has no certificate authority to verify the server with (set \
                    ca_file to the authority that signed its certificate)"
            .into());
    }
    Ok(ssl.with_root_certs(roots.into_iter().map(|c| c.to_vec().into()).collect()))
}

fn described(e: &Error) -> String {
    match e {
        Error::Server(s) => format!("mysql: {} ({}, SQLSTATE {})", s.message, s.code, s.state),
        other => format!("mysql: {other}"),
    }
}

impl MysqlSender {
    pub fn new(cfg: &ConnectionCfg, sinks: Arc<RwLock<HashMap<String, SinkSpec>>>) -> Option<MysqlSender> {
        let ConnectionCfg::Mysql {
            host,
            port,
            database,
            user_env,
            password_env,
            tls,
            ca_file,
            trust_server_certificate,
            statement_timeout_ms,
        } = cfg
        else {
            return None;
        };
        let _ = rustls::crypto::ring::default_provider().install_default();
        Some(MysqlSender {
            handle: Handle::try_current().ok()?,
            host: host.clone(),
            port: *port,
            database: database.clone(),
            user_env: user_env.clone(),
            password_env: password_env.clone(),
            tls: *tls,
            ca_file: ca_file.clone(),
            trust_server_certificate: *trust_server_certificate,
            timeout: Duration::from_millis(u64::try_from(*statement_timeout_ms).unwrap_or(30_000)),
            sinks,
            session: Mutex::new(None),
            lost: Mutex::new(None),
        })
    }

    async fn connect(&self) -> Result<Session, SendError> {
        let variable = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| SendError::Retry(format!("the environment variable {name} is not set")))
        };
        let mut opts = OptsBuilder::default()
            .ip_or_hostname(self.host.clone())
            .tcp_port(self.port)
            .db_name(Some(self.database.clone()))
            .user(Some(variable(&self.user_env)?))
            // the statement text and the parameters are ours; a prepared statement cache is not needed
            .stmt_cache_size(0);
        if let Some(name) = &self.password_env {
            opts = opts.pass(Some(variable(name)?));
        }
        if self.tls {
            let ssl = tls_options(self.ca_file.as_deref(), self.trust_server_certificate, os_roots)
                .map_err(|why| SendError::Retry(format!("mysql: {why}")))?;
            opts = opts.ssl_opts(Some(ssl));
        }
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, Conn::new(opts))
            .await
            .map_err(|_| SendError::Retry("mysql: the connection timed out".into()))?
            .map_err(|e| SendError::Retry(described(&e)))?;
        Ok(Session { conn, in_tx: false, pending: 0 })
    }

    fn note_lost(&self, pending: usize) {
        if pending > 0 {
            *self.lost.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(format!("the connection was dropped with {pending} messages not yet committed"));
        }
    }

    async fn run(&self, item: &Item, statement: &str, names: &[String]) -> Result<(), SendError> {
        let params = bind(item, names)?;
        let mut taken = self.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        let result = self.run_on(&mut taken, statement, &params).await;
        // after a refused message the connection is fine; after anything else it is made anew
        match (&result, taken) {
            (Err(SendError::Retry(_)), Some(s)) => self.note_lost(s.pending),
            (_, kept) => *self.session.lock().unwrap_or_else(|e| e.into_inner()) = kept,
        }
        result
    }

    async fn run_on(
        &self,
        slot: &mut Option<Session>,
        statement: &str,
        params: &[Option<String>],
    ) -> Result<(), SendError> {
        if slot.is_none() {
            *slot = Some(self.connect().await?);
        }
        let s = slot.as_mut().expect("a session");
        let retry = |e: Error| SendError::Retry(described(&e));
        let limit = self.timeout;
        let timed = |what: &'static str| move |_| SendError::Retry(format!("mysql: {what} timed out"));
        if !s.in_tx {
            tokio::time::timeout(limit, s.conn.query_drop("START TRANSACTION"))
                .await
                .map_err(timed("START TRANSACTION"))?
                .map_err(retry)?;
            s.in_tx = true;
        }
        tokio::time::timeout(limit, s.conn.query_drop("SAVEPOINT opencap_msg"))
            .await
            .map_err(timed("SAVEPOINT"))?
            .map_err(retry)?;
        let values: Vec<Value> =
            params.iter().map(|p| p.as_ref().map_or(Value::NULL, |t| Value::Bytes(t.clone().into_bytes()))).collect();
        let run = tokio::time::timeout(limit, s.conn.exec_drop(statement, Params::Positional(values))).await;
        match run {
            Ok(Ok(())) => {
                s.pending += 1;
                Ok(())
            }
            Ok(Err(Error::Server(e))) if refuses_row(e.code) => {
                // the statement failed on its own: back to the savepoint, and the message is a dead letter
                match tokio::time::timeout(limit, s.conn.query_drop("ROLLBACK TO SAVEPOINT opencap_msg")).await {
                    Ok(Ok(())) => Err(SendError::Reject(described(&Error::Server(e)))),
                    _ => Err(SendError::Retry(described(&Error::Server(e)))),
                }
            }
            Ok(Err(e)) => {
                // a wrong statement, a missing table, a deadlock: roll back to the savepoint if the server still has
                // the transaction; the caller drops the session on a retry anyway
                Err(retry(e))
            }
            Err(_) => Err(SendError::Retry("mysql: the statement timed out".into())),
        }
    }

    async fn commit(&self) -> Result<(), SendError> {
        let lost = self.lost.lock().unwrap_or_else(|e| e.into_inner()).take();
        let taken = self.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(mut s) = taken else {
            return lost.map_or(Ok(()), |why| Err(SendError::Retry(why)));
        };
        if let Some(why) = lost {
            return Err(SendError::Retry(why));
        }
        if !s.in_tx {
            *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
            return Ok(());
        }
        match tokio::time::timeout(self.timeout, s.conn.query_drop("COMMIT")).await {
            Ok(Ok(())) => {
                s.in_tx = false;
                s.pending = 0;
                *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
                Ok(())
            }
            Ok(Err(e)) => Err(SendError::Retry(described(&e))),
            Err(_) => Err(SendError::Retry("mysql: the commit timed out".into())),
        }
    }
}

impl Sender for MysqlSender {
    fn send(&self, item: &Item) -> Result<(), SendError> {
        let sink = self.sinks.read().unwrap_or_else(|e| e.into_inner()).get(&item.env.stream).cloned();
        let Some(SinkSpec::Sql { statement, params, .. }) = sink else {
            return Err(SendError::Reject(format!(
                "the stream {:?} is not part of the project any more",
                item.env.stream
            )));
        };
        self.handle.block_on(self.run(item, &statement, &params))
    }

    fn flush(&self) -> Result<(), SendError> {
        self.handle.block_on(tokio::time::timeout(Duration::from_secs(60), self.commit())).unwrap_or_else(|_| {
            *self.session.lock().unwrap_or_else(|e| e.into_inner()) = None;
            Err(SendError::Retry("mysql: the commit timed out".into()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two throwaway self-signed authorities (EC P-256, valid to 2126), made for these tests; they sign nothing.
    const CA_ONE: &str = "-----BEGIN CERTIFICATE-----
MIIBrDCCAVOgAwIBAgIUSvPQJFGlLcQm0DcjyO2PjqWALl0wCgYIKoZIzj0EAwIw
IzEhMB8GA1UEAwwYb3BlbmNhcCB1bml0IHRlc3QgQ0Egb25lMCAXDTI2MTIxNzA0
MzY0N1oYDzIxMjYxMTIzMDQzNjQ3WjAjMSEwHwYDVQQDDBhvcGVuY2FwIHVuaXQg
dGVzdCBDQSBvbmUwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAAQOIiWNPdGubhr6
dHHbi9F5EfbB8Ob6u5IqMdudaH11NkD2jkhTR+Sbps1Z/TcMzj37sxvnP/1803Jc
US5zEELKo2MwYTAdBgNVHQ4EFgQU6Z3aNj5SpLK1CMWAEOD1gCxDiGYwHwYDVR0j
BBgwFoAU6Z3aNj5SpLK1CMWAEOD1gCxDiGYwDwYDVR0TAQH/BAUwAwEB/zAOBgNV
HQ8BAf8EBAMCAQYwCgYIKoZIzj0EAwIDRwAwRAIgM5vDlDyKoYgFmh6kHZHS3/+F
Usu73qmKtiFqiEh6RAgCIGY9hsvck3JoBKJFxF18mFBCnnmnw+XQaUXgTpmKu6Nc
-----END CERTIFICATE-----
";
    const CA_TWO: &str = "-----BEGIN CERTIFICATE-----
MIIBrDCCAVOgAwIBAgIUJOIbCYpzUkR6zzCjjdb1EkVAUgwwCgYIKoZIzj0EAwIw
IzEhMB8GA1UEAwwYb3BlbmNhcCB1bml0IHRlc3QgQ0EgdHdvMCAXDTI2MTIxNzA0
MzY0N1oYDzIxMjYxMTIzMDQzNjQ3WjAjMSEwHwYDVQQDDBhvcGVuY2FwIHVuaXQg
dGVzdCBDQSB0d28wWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAASpuYaz5yH7C6AZ
CZrqTuAjXKEdVPYTH0N6EdBNLaqJbn2DO9uvNv1bE0CfB72HmUPquR76tRM7QA67
FiCHvwNqo2MwYTAdBgNVHQ4EFgQUis+0vGQDDqLm5ATMIE43/4NcoGMwHwYDVR0j
BBgwFoAUis+0vGQDDqLm5ATMIE43/4NcoGMwDwYDVR0TAQH/BAUwAwEB/zAOBgNV
HQ8BAf8EBAMCAQYwCgYIKoZIzj0EAwIDRwAwRAIgY2ub3uJMafLcE9ivgugRPsOl
etoGr9CbyyfUzyuDok4CICxXZ4iHlNkK0ws3ElB90V78WAuoSHebidoznaLiKO+G
-----END CERTIFICATE-----
";

    fn file(name: &str, bytes: &[u8]) -> String {
        let dir = std::env::temp_dir().join(format!("opencap-mysql-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path.display().to_string()
    }

    fn der_of(pem: &str) -> Vec<u8> {
        CertificateDer::pem_slice_iter(pem.as_bytes()).next().unwrap().unwrap().to_vec()
    }

    fn never() -> Vec<CertificateDer<'static>> {
        panic!("the operating system's store was read, and this connection does not use it")
    }

    #[test]
    fn a_connection_that_trusts_the_server_verifies_nothing_and_reads_no_roots() {
        let ssl = tls_options(None, true, never).unwrap();
        assert!(ssl.accept_invalid_certs());
        assert!(ssl.disable_built_in_roots(), "the library's list is never used");
        // only the placeholder the library needs to build its verifier, and it is a certificate rustls takes
        assert_eq!(ssl.root_certs().len(), 1);
        assert!(rustls::RootCertStore::empty().add(CertificateDer::from(PLACEHOLDER_ROOT)).is_ok());
        // trust wins over nothing else: a ca_file does not even have to exist (the config refuses both together)
        assert!(tls_options(Some("/no/such/file.pem"), true, never).unwrap().accept_invalid_certs());
    }

    #[test]
    fn a_connection_verifies_against_the_ca_file_alone_and_not_the_system() {
        let path = file("bundle.pem", format!("{CA_ONE}\n{CA_TWO}").as_bytes());
        let ssl = tls_options(Some(&path), false, never).unwrap();
        assert!(!ssl.accept_invalid_certs(), "the server is verified");
        assert!(ssl.disable_built_in_roots());
        assert_eq!(ssl.root_certs().len(), 2, "both authorities of the bundle");
        // each root is the DER of a certificate, which is what the library reads without a PEM header
        assert_eq!(ssl.root_certs(), &[der_of(CA_ONE).into(), der_of(CA_TWO).into()][..]);
        // one authority in DER form
        let der = file("one.der", &der_of(CA_ONE));
        assert_eq!(tls_options(Some(&der), false, never).unwrap().root_certs().len(), 1);
    }

    #[test]
    fn without_a_ca_file_the_operating_systems_authorities_are_the_roots() {
        let ssl = tls_options(None, false, || vec![CertificateDer::from(der_of(CA_ONE))]).unwrap();
        assert_eq!(ssl.root_certs().len(), 1);
        assert!(!ssl.accept_invalid_certs() && ssl.disable_built_in_roots());
        // an empty store is an error that says what to do, never a connection that trusts nobody and fails later
        let e = tls_options(None, false, Vec::new).unwrap_err();
        assert!(e.contains("trust store") && e.contains("ca_file"), "{e}");
    }

    #[test]
    fn a_ca_file_that_cannot_be_used_is_an_error_that_names_it() {
        let e = tls_options(Some("/no/such/ca.pem"), false, never).unwrap_err();
        assert!(e.contains("ca_file /no/such/ca.pem"), "{e}");
        let empty = file("empty.pem", b"");
        assert!(tls_options(Some(&empty), false, never).unwrap_err().contains("no certificate"));
        let text = file("notes.pem", b"-----BEGIN CERTIFICATE-----\nnot base64 at all!\n-----END CERTIFICATE-----\n");
        assert!(tls_options(Some(&text), false, never).unwrap_err().contains("ca_file"));
        let junk = file("junk.der", b"this is not a certificate");
        assert!(tls_options(Some(&junk), false, never).unwrap_err().contains("not a certificate"));
        // a private key is not an authority
        let key =
            file("key.pem", b"-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIA==\n-----END PRIVATE KEY-----\n");
        assert!(tls_options(Some(&key), false, never).unwrap_err().contains("no certificate"));
    }

    #[test]
    fn the_stores_of_this_machine_can_be_read() {
        // not an assertion about what the machine trusts: that the reading works and every certificate it returns is one rustls takes
        for c in os_roots() {
            assert!(rustls::RootCertStore::empty().add(c).is_ok());
        }
    }

    #[test]
    fn what_the_database_says_about_the_row_is_told_from_what_it_says_about_itself() {
        for refused in [1048, 1062, 1264, 1292, 1366, 1406, 1451, 1452, 3819, 4025] {
            assert!(refuses_row(refused), "{refused}");
        }
        // 1146 no such table, 1054 unknown column, 1064 syntax, 1205 lock wait, 1213 deadlock, 2006 gone away
        for waits in [1146, 1054, 1064, 1205, 1213, 2006, 1045, 1049] {
            assert!(!refuses_row(waits), "{waits}");
        }
    }
}
