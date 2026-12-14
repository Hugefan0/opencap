# Known gaps and untested areas

Recorded when PR #431 (redundancy, SQL stream sinks, JS shapes, crash harness) was merged. Each line says what is missing and why.

## Accepted risks (decisions)

- **RUSTSEC-2026-0346, RUSTSEC-2026-0349** (rustls 0.21 via tiberius, SQL Server sink): ignored in `engine/deny.toml`, D-128. Remove when
  tiberius moves to rustls >= 0.23.
- **MySQL/MariaDB sink has no TLS** (`tls: true` is refused). Needs `webpki-roots` (CDLA-Permissive-2.0) allowed in `deny.toml`, or a
  native-roots TLS build. Use a private network or a tunnel meanwhile.
- Yanked-crate warnings (serde and others) are warnings only; not reviewed.

## Not tested

- **Clock steps** (NTP jump, manual change, DST): still not run with a stepped clock (no libfaketime in the test environment).
  Audited by reading instead, and held by `engine/crates/opencap-engine/tests/clock_audit.rs`, which fails when wall-clock time
  enters the timing code: the redundancy leases, the witness table and the alarm delays and rate windows run on the monotonic
  clock; the wall clock only stamps records, alarm events and the "last synced" labels. **One wall-clock decision remains:** the
  logger's retention cutoff (`retain_days`, SQLite and PostgreSQL) is `now - days`, so a clock that jumps far forward and stays
  there makes the next hourly prune delete rows that are younger than `retain_days` by the true time. Nothing guards it yet; keep
  the clock disciplined (NTP/chrony with a step limit) on a node that logs with retention on.
- **ODBC** data-logger destination and its tests: not run on the development machine (no unixODBC); they are in the
  `logger-postgres` CI job (`--features odbc`, SQLite and PostgreSQL through psqlodbc), which has not run on GitHub yet.
- **PostgreSQL TLS** logger test: skipped (needs a non-root `initdb`).
- **CI jobs** added in `.github/workflows/rust-engine.yml` (`streams-sql-servers` with SQL Server and MariaDB service containers, the
  mosquitto step, the witness unit check): written and each step run by hand locally, but the workflow itself has not run on GitHub.
- Redundancy was tested on one machine with UDP relays to cut links; not on two hosts, real switches or real PLCs. The MQTT witness
  has an inherent same-instant claim race (best effort by design).
- SQL Server and MariaDB sinks were tested against one server version each (SQL Server 2022-class container build, MariaDB).
- Browser suite covers the UI flows listed in `tests/ui`; the standby banner and switch-over button are covered, the translated
  (non-English) layouts are not.

## Not built

- JS shapes: `persist: true` does not persist `ctx.state`; script `file:` is refused (inline `source` only); `ctx.tags` sees only the
  frame's own samples; a shape runs on a blocking thread.
- Logger retention (`retain_days`) prunes PostgreSQL and SQLite only; ODBC and CSV are not pruned. No start/stop or condition
  triggers; no KEPServerEX log-group import. No Oracle sink.
- Redundancy: no mutual TLS (HMAC pre-shared secret only), no OPC UA `ServerUriArray`.
