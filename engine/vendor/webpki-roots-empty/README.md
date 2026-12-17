# webpki-roots (empty)

Not the `webpki-roots` crate. An empty list of trust anchors under its name, selected by `[patch.crates-io]` in
`engine/Cargo.toml`, so that the Mozilla CA list (licence `CDLA-Permissive-2.0`, not accepted by ADR-0007 and not in
`engine/deny.toml`) is neither in the dependency graph nor in the binary.

**Why it exists.** TLS to MySQL and MariaDB (`connections.<name>.tls`, D-602) is done by `mysql_async`, whose only rustls
feature (`rustls-tls`) depends on `webpki-roots` to build a default root store. The engine does not want that store: the
servers it talks to are verified against the operating system's trust store or a `ca_file` the operator names, as the HTTP,
PostgreSQL and SQL Server sinks do. `streams_mysql.rs` therefore always calls `SslOpts::with_disable_built_in_roots(true)`.

**What it must keep doing.** Nothing but be empty. If a future dependency starts to use `webpki_roots::TLS_SERVER_ROOTS`
for real, it gets no roots and trusts no server (it fails closed). Remove this crate and the `[patch]` when `mysql_async`
(or a replacement) has a TLS feature without `webpki-roots`.

`cargo tree -i webpki-roots` shows this crate; `cargo deny check licenses` must pass without `CDLA-Permissive-2.0`.
