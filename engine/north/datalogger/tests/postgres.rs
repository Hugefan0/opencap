//! The PostgreSQL sink against a real server (docs/spec/data-logger.md sections 3 and 5). Ignored in the ordinary test
//! run because it needs a server; the CI job `data logger against PostgreSQL` runs it with `-- --ignored`.

use std::process::Command;
use std::sync::Arc;

use opentag_core::config::logger::DestinationCfg;
use opentag_core::time::{self, Digits, Timestamp};
use opentag_datalogger::sink::{self, Entry, Env, SinkError};
use opentag_datalogger::{Cell, ColType, Column, Record};

mod clock;
use clock::{control, t0, ManualClock, HOUR};
mod pg;
use pg::Pg;

fn destination(pg: &Pg, tls: bool, ca_file: Option<String>) -> (DestinationCfg, Env) {
    let cfg = DestinationCfg::Postgres {
        host: pg.host.clone(),
        port: pg.port,
        database: pg.database.clone(),
        user_env: "T_USER".into(),
        password_env: pg.password.as_ref().map(|_| "T_PASSWORD".into()),
        tls,
        ca_file,
    };
    let (user, password) = (pg.user.clone(), pg.password.clone());
    let env: Env = Arc::new(move |name| match name {
        "T_USER" => Some(user.clone()),
        "T_PASSWORD" => password.clone(),
        _ => None,
    });
    (cfg, env)
}

fn record(table: &str, rows: Vec<Vec<Option<&str>>>) -> Record {
    Record {
        group: "g".into(),
        table: table.into(),
        create: true,
        columns: vec![
            Column::new("time", ColType::Time),
            Column::new("name", ColType::Text),
            Column::new("value", ColType::Float),
            Column::new("Run", ColType::Bool),
            Column::new("count", ColType::Int),
            Column::new("big", ColType::Numeric),
        ],
        rows: rows.into_iter().map(|r| r.into_iter().map(|c| c.map(str::to_string) as Cell).collect()).collect(),
    }
}

fn entry(id: i64, table: &str, name: &str) -> Entry {
    let row = vec![
        Some("2026-12-03T10:00:00.123456Z"),
        Some(name),
        Some("1.5"),
        Some("true"),
        Some("-9223372036854775808"),
        Some("18446744073709551615"),
    ];
    Entry { id, record: record(table, vec![row]) }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a PostgreSQL server (CI job: data logger against PostgreSQL)"]
async fn typed_rows_once_in_order_refused_rows_and_a_stopped_server() {
    let mut server = Pg::from_env_or_local("sink");
    for t in ["logger_sink", "logger_checked", "public.logger_schema"] {
        server.query(&format!("DROP TABLE IF EXISTS {t}"));
    }
    server.query("DROP TABLE IF EXISTS opentag_logger_state");
    let (cfg, env) = destination(&server, false, None);
    let mut s = sink::open(&cfg, env);

    // types, NULLs, quoting, a thousand-row statement and a retry
    let mut many = entry(2, "logger_sink", "many");
    many.record.rows = (0..2500)
        .map(|i| {
            let mut row = many.record.rows[0].clone();
            row[4] = Some(i.to_string());
            row
        })
        .collect();
    let nulls = Entry {
        id: 3,
        record: record(
            "logger_sink",
            vec![vec![Some("2026-12-03T10:00:01Z"), Some("it's \"x\"; --"), None, None, None, None]],
        ),
    };
    let batch = [entry(1, "logger_sink", "first"), many, nulls];
    s.write("w", &batch).await.unwrap();
    s.write("w", &batch).await.unwrap();
    assert_eq!(server.query("SELECT count(*) FROM logger_sink"), ["2502"]);
    assert_eq!(
        server.query(
            "SELECT value, \"Run\", count, big, extract(microseconds FROM time) FROM logger_sink WHERE name = 'first'"
        ),
        ["1.5|t|-9223372036854775808|18446744073709551615|123456"]
    );
    assert_eq!(server.query("SELECT name FROM logger_sink WHERE value IS NULL AND count IS NULL"), ["it's \"x\"; --"]);
    assert_eq!(server.query("SELECT count(*) FROM logger_sink WHERE name = 'many'"), ["2500"]);
    assert_eq!(server.query("SELECT writer, last_id FROM opentag_logger_state"), ["w|3"]);
    s.write("w", &[entry(4, "public.logger_schema", "s")]).await.unwrap();
    assert_eq!(server.query("SELECT count(*) FROM public.logger_schema"), ["1"]);

    // a constraint refuses a row: the whole batch is rolled back and it is not "unavailable"
    server.query(
        "CREATE TABLE logger_checked (time timestamptz, name text CHECK (name <> 'bad'), value double precision, \
         \"Run\" boolean, count bigint, big numeric(20,0))",
    );
    let batch = [entry(5, "logger_checked", "ok"), entry(6, "logger_checked", "bad")];
    assert!(matches!(s.write("w", &batch).await, Err(SinkError::Rejected(_))));
    assert_eq!(server.query("SELECT count(*) FROM logger_checked"), ["0"]);
    s.write("w", &batch[..1]).await.unwrap();

    // the server stops and comes back: unavailable meanwhile, and the same sink goes on afterwards
    server.stop();
    let late = [entry(7, "logger_checked", "late")];
    assert!(matches!(s.write("w", &late).await, Err(SinkError::Unavailable(_))));
    assert!(matches!(s.write("w", &late).await, Err(SinkError::Unavailable(_))));
    server.start();
    s.write("w", &late).await.unwrap();
    assert_eq!(server.query("SELECT name FROM logger_checked ORDER BY name"), ["late", "ok"]);

    // a variable that is not set is "unavailable": the rows wait
    let (cfg, _) = destination(&server, false, None);
    let mut unset = sink::open(&cfg, Arc::new(|_| None));
    let e = unset.write("w", &late).await.unwrap_err();
    assert!(matches!(&e, SinkError::Unavailable(m) if m.contains("T_USER")), "{e}");
}

fn openssl(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("openssl").current_dir(dir).args(args).output().expect("openssl");
    assert!(out.status.success(), "openssl {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A certificate authority and a server certificate for 127.0.0.1, made for this run only.
fn certificates(dir: &std::path::Path, ca: &str) {
    let key = |n: &str| format!("{n}.key");
    openssl(
        dir,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            &format!("/CN=test {ca}"),
            "-keyout",
            &key(ca),
            "-out",
            &format!("{ca}.pem"),
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign",
        ],
    );
    openssl(
        dir,
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=127.0.0.1",
            "-keyout",
            &key(&format!("{ca}-server")),
            "-out",
            &format!("{ca}.csr"),
        ],
    );
    std::fs::write(
        dir.join(format!("{ca}.ext")),
        "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();
    openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            &format!("{ca}.csr"),
            "-CA",
            &format!("{ca}.pem"),
            "-CAkey",
            &key(ca),
            "-CAcreateserial",
            "-days",
            "1",
            "-extfile",
            &format!("{ca}.ext"),
            "-out",
            &format!("{ca}-server.pem"),
        ],
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the PostgreSQL server programs and openssl (CI job: data logger against PostgreSQL)"]
async fn tls_verifies_the_server() {
    let certs = std::env::temp_dir().join(format!("opentag-logger-tls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&certs);
    std::fs::create_dir_all(&certs).unwrap();
    certificates(&certs, "good");
    certificates(&certs, "other");
    let key = certs.join("good-server.key");
    // PostgreSQL refuses a key that others can read (Unix only; Windows has no such check)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = &key;
    // a local cluster of its own: a CI service container serves no TLS
    let server = Pg::local(
        "tls",
        &format!(
            "ssl = on\nssl_cert_file = '{}'\nssl_key_file = '{}'",
            certs.join("good-server.pem").display(),
            key.display()
        ),
    );
    let ca = |n: &str| Some(certs.join(format!("{n}.pem")).display().to_string());
    let (cfg, env) = destination(&server, true, ca("good"));
    sink::open(&cfg, env).write("w", &[entry(1, "logger_tls", "secure")]).await.unwrap();
    assert_eq!(server.query("SELECT name FROM logger_tls"), ["secure"]);
    // another authority: the certificate is refused, nothing is written
    let (cfg, env) = destination(&server, true, ca("other"));
    let e = sink::open(&cfg, env).write("w2", &[entry(1, "logger_tls", "forged")]).await.unwrap_err();
    assert!(
        matches!(&e, SinkError::Unavailable(m) if m.to_lowercase().contains("certificate") || m.contains("tls") || m.contains("TLS")),
        "{e}"
    );
    assert_eq!(server.query("SELECT count(*) FROM logger_tls"), ["1"]);
    let _ = std::fs::remove_dir_all(&certs);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a PostgreSQL server (CI job: data logger against PostgreSQL)"]
async fn old_rows_are_pruned_in_chunks_and_a_table_without_a_rule_is_left_alone() {
    use opentag_datalogger::sink::Retention;
    let pg = Pg::from_env_or_local("prune");
    for t in ["prune_t", "prune_other"] {
        pg.query(&format!("DROP TABLE IF EXISTS {t}"));
    }
    let (cfg, env) = destination(&pg, false, None);
    // the destination remembers each writer's position: a name of this run, so a rerun starts from the beginning
    let writer = format!("prune-{}", std::process::id());
    let mut sink = opentag_datalogger::sink::open(&cfg, env);
    let aged = |id: i64, table: &str, name: &str, days: i64| {
        let mut e = entry(id, table, name);
        e.record.rows[0][0] = Some((Timestamp::now() - time::days(days)).rfc3339(Digits::Micros));
        e
    };
    sink.set_retention(vec![
        Retention { table: "prune_t".into(), time_column: "time".into(), days: 30 },
        Retention { table: "prune_missing".into(), time_column: "time".into(), days: 30 },
    ]);
    sink.write(
        &writer,
        &[aged(1, "prune_t", "old", 100), aged(2, "prune_t", "edge", 29), aged(3, "prune_t", "new", 0)],
    )
    .await
    .unwrap();
    sink.write(&writer, &[aged(4, "prune_other", "ancient", 900)]).await.unwrap();
    sink.idle().await.unwrap();
    assert_eq!(pg.query("SELECT name FROM prune_t ORDER BY time"), ["edge", "new"]);
    assert_eq!(pg.query("SELECT name FROM prune_other"), ["ancient"]);
}

/// A pass on a wall clock that has stepped deletes nothing (docs/spec/data-logger.md section 5a), on a real server.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a PostgreSQL server (CI job: data logger against PostgreSQL)"]
async fn a_pass_on_a_stepped_wall_clock_deletes_nothing() {
    use opentag_core::time::{days, Span};
    use opentag_datalogger::sink::Retention;
    let pg = Pg::from_env_or_local("prune_guard");
    pg.query("DROP TABLE IF EXISTS prune_guard_t");
    let (cfg, env) = destination(&pg, false, None);
    let writer = format!("prune-guard-{}", std::process::id());
    let clock = ManualClock::new(t0());
    let (ctl, stats) = control(&clock);
    let mut sink = opentag_datalogger::sink::open(&cfg, env);
    sink.set_prune_control(ctl);
    sink.set_retention(vec![Retention { table: "prune_guard_t".into(), time_column: "time".into(), days: 1 }]);
    let aged = |id: i64, name: &str, ago: Span| {
        let mut e = entry(id, "prune_guard_t", name);
        e.record.rows[0][0] = Some((t0() - ago).rfc3339(Digits::Micros));
        e
    };
    sink.write(&writer, &[aged(1, "old", days(5)), aged(2, "young", Span::from_hours(10))]).await.unwrap();
    // the first look, with the right clock: the old row goes
    sink.idle().await.unwrap();
    assert_eq!(pg.query("SELECT name FROM prune_guard_t"), ["young"]);
    // two days ahead in a moment: by that clock the young row is old, and it stays
    clock.step_wall(days(2));
    clock.pass(HOUR);
    sink.idle().await.unwrap();
    assert_eq!(pg.query("SELECT name FROM prune_guard_t"), ["young"]);
    assert_eq!((stats.passes(), stats.skipped()), (1, 1));
    // put right, a day passes: now it is old by the true time too
    clock.step_wall(-days(2));
    clock.pass(HOUR * 24);
    sink.idle().await.unwrap();
    assert!(pg.query("SELECT name FROM prune_guard_t").is_empty());
    assert_eq!((stats.passes(), stats.skipped()), (2, 1));
}
