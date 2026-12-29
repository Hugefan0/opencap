# Known gaps and untested areas

Recorded when PR #431 (redundancy, SQL stream sinks, JS shapes, crash harness) was merged; brought up to date with `main` on
2026-12-17 (after PR #436). Each line says what is missing and why.

## Accepted risks (decisions)

- **RUSTSEC-2026-0346, RUSTSEC-2026-0349** (rustls 0.21 via tiberius, SQL Server sink): ignored in `engine/deny.toml`, D-128. Remove when
  tiberius moves to rustls >= 0.23.
- **MySQL/MariaDB sink TLS** (D-602) is built (`tls: true`, `ca_file`, `trust_server_certificate`, the operating system's trust
  store) and was tested against one MariaDB 10.11 on one machine; not against MySQL 8, a server that demands a client certificate,
  or on Windows and macOS (where the trust store is the system's, through `rustls-native-certs`). It relies on an **empty
  stand-in for the `webpki-roots` crate** (`engine/vendor/webpki-roots-empty`, a `[patch.crates-io]` entry) because the library's rustls
  feature cannot be had without it and the Mozilla list's licence (CDLA-Permissive-2.0) is not allowed. The CI step that starts the
  TLS server (`streams-sql-servers`, `tests/scada/mariadb-tls-server.sh`) was written and its script run here, not run on GitHub.
- Yanked-crate warnings (serde and others) are warnings only; not reviewed.

## Not tested

- **Clock steps** (NTP jump, manual change, DST): still not run with a stepped clock of the whole engine (no libfaketime in the test
  environment). Audited by reading instead, and held by `engine/crates/opentag-engine/tests/clock_audit.rs`, which fails when
  wall-clock time enters the timing code: the redundancy leases, the witness table and the alarm delays and rate windows run on the
  monotonic clock; the wall clock only stamps records, alarm events and the "last synced" labels. The one wall-clock decision, the
  data logger's retention cutoff (`now - retain_days`), is guarded (D-551): a pass is refused when the wall clock has moved against
  the monotonic clock by more than `logger.prune_step_limit_s` since the last allowed pass, with the clocks injected in
  `north/datalogger/tests/retention.rs` and in `clock_audit.rs`. **What is left:** the guard has no reference on the first pass after
  a restart of the node, so a clock that is already wrong when the node starts is trusted once; a step that stays is taken as the
  truth after 24 hours; a CSV file closes after `max_age_s` by the wall clock (a step closes it early or late and deletes nothing);
  the logger reads a condition's tags when the store reports a change, so a pulse shorter than its reaction time can be missed.
- **ODBC** data-logger destination: run on the development machine for the first time with the change that added its retention
  (D-550), against SQLite through the SQLite3 ODBC driver and PostgreSQL through psqlodbc 16 (`tests/odbc.rs`, `tests/odbc_pg.rs`,
  `cargo test -p opentag-datalogger --features odbc`; unixODBC from apt). **Never run against SQL Server, MySQL, Oracle or a
  `generic` driver:** their column types, their text encodings and the `DELETE` of their retention (`TOP`, `LIMIT`, `ROWNUM`, the
  casts) are generated text, checked by unit tests in `odbc_dialect.rs` only. The `logger-postgres` CI job runs the PostgreSQL and
  SQLite ODBC tests and passes on `main`. The SQL Server and MariaDB stream-sink job, the mosquitto redundancy step and the
  witness unit check also run on GitHub and pass since PR #436.
- **PostgreSQL TLS** logger test: skipped (needs a non-root `initdb`).
- Redundancy was tested on one machine with UDP relays to cut links; not on two hosts, real switches or real PLCs. The MQTT witness
  has an inherent same-instant claim race (best effort by design).
- SQL Server and MariaDB sinks were tested against one server version each (SQL Server 2022-class container build, MariaDB). The INSERT that
  OpenTag writes for a named table (D-684) was run against PostgreSQL 16, MariaDB 10.11 and SQL Server 2025, never against MySQL 8.
- Browser suite covers the UI flows listed in `tests/ui` and in its checklist, `tests/ui/checklist.yaml`; the standby banner and switch-over button are covered, the translated
  (non-English) layouts are not.

## Not built

- JS shapes: `ctx.tags` sees only the frame's own samples; a shape runs on a blocking thread.
- Streams to a database table: no table is created and the preview does not check that it exists or fits.
- Data logger: no trigger at a time of day; conditions are one comparison or two joined by `and`/`or` (no nesting, no tag against a
  tag). No Oracle sink.
- Redundancy: no OPC UA `ServerUriArray`. TLS covers the copy of the project and of the alarm state; the heartbeats and the calls to a witness host are signed but readable, and a heartbeat
  recorded before the last start of the peer is not recognised as a replay. The permissions of a TLS key file are checked for the pair on Unix only, and not for IEC 104.
- Certificates: no revocation lists, no passphrase for the keys of stream connections, no client certificates for databases, Kafka and MQTT, no `ca_file` for the MQTT connections of streams.
  NATS has no credentials files and no NKeys (D-801). `check` does not report an OPC UA `server_certificate` with the security policy None; the connect does.
- Copy of the built-in MQTT output (`copy_of`): it does not follow later changes of the original, and Sparkplug B cannot be copied. Integers above 2^53 lose digits in stream scripts.
- Large projects: without enough CPU MQTT falls behind the polling; the lower priority of the API's threads is Linux only; the first change after an import and a change of a channel check the whole project;
  heavy API load takes more than 4 GB at 200,000 tags; the page of one device reads all its values every 2 s (2.2 MB at 20,000 tags).
- [User accounts](configuration/users.md): no HTTPS (the owner's decision, D-744), no users from Active Directory or OAuth, rights for
  a station (a channel) and not for one device. Signed-in people have to sign in again after a restart of the engine, and behind a reverse proxy all share the limits on
  wrong passwords.
