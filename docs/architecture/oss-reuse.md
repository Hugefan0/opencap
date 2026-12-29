# Build vs reuse (OSS) with licence check

Policy: [ADR-0007](../adr/0007-oss-licence-policy.md). Decisions: **Adopt** (use in the
product), **Evaluate** (candidate, decided by the named issue with a benchmark or conformance
run), **Test-only** (dev/CI tool, never shipped), **Isolated** (only as a separately shipped
out-of-process plugin, owner approval needed), **Avoid**, **Build** (no suitable library).

The **Verified** column is `yes` only when the licence was checked against the project's
own `LICENSE` file at a pinned version. Every `no` must be verified by the PR that first
adds the dependency (CI licence gate, board issue). The per-feature build-vs-reuse study
(every KEPServerEX driver and plug-in, existing OSS gateways) is RFC 0001 §3; this file is the
policy-level summary, reconciled with it after #64.

## Python reference (shipped dependencies)

| Purpose | Library | Licence | Verified | Decision |
|---|---|---|---|---|
| Config models | pydantic | MIT | no | Adopt (in use) |
| CLI | typer | MIT | no | Adopt (in use) |
| YAML | PyYAML | MIT | no | Adopt (in use) |
| Logging | structlog | MIT or Apache-2.0 | no | Adopt (in use) |
| Modbus | pymodbus | BSD-3-Clause | no | Adopt (in use) |
| Allen-Bradley CIP/PCCC | pycomm3 | MIT | no | Adopt (in use) |
| Siemens S7 | python-snap7 ≥ 3.5 | MIT (3.x is pure Python: `py3-none-any` wheel, no bundled LGPL snap7 library) | yes (3.5.0 metadata + LICENSE) | Adopt (in use, #95) |
| Mitsubishi MC | pymcprotocol 0.3 | MIT | yes (0.3.0 metadata + LICENSE) | Adopt (in use, #95; driver overrides its socket I/O) |
| OPC UA client and server | asyncua 2.1 (pinned `>=2.1,<2.2`: the driver touches internals) | LGPL-3.0-or-later | no | Adopt (#96): imported unmodified, separately installed (LGPL OK); not vendored; ADR-0007 exception in `licenses/python-allow.toml` |
| MQTT | aiomqtt + paho-mqtt | BSD-3-Clause; EPL-2.0 or EDL-1.0 | no | Adopt (EDL-1.0 = BSD-3) |
| API | FastAPI, uvicorn | MIT; BSD-3-Clause | no | Adopt (in use) |
| WebSocket server for uvicorn (`/api/v1/ws`, Quick Client) | websockets | BSD-3-Clause ([`LICENSE` at 15.0.1](https://github.com/python-websockets/websockets/blob/15.0.1/LICENSE)) | yes (15.0.1) | Adopt (`north` extra; D-067) |
| Serial ports (modbus_rtu, ab_df1) | pyserial 3.5 | BSD-3-Clause (SPDX header in `serial/__init__.py`; LICENSE.txt at tag v3.5) | yes | Adopt (optional `serial` extra, #62) |
| YAML edits that keep comments (config API) | ruamel.yaml | MIT ([PyPI 0.19.1](https://pypi.org/project/ruamel.yaml/0.19.1/), `LICENSE` in the wheel) | yes (0.19.1) | Adopt (`north` extra; D-041) |
| Web UI framework, vendored in `src/opentag/api/ui/vendor/` | Alpine.js 3.17.5, CSP build | MIT ([LICENSE.md](https://github.com/alpinejs/alpine/blob/v3.17.5/LICENSE.md)) | yes (3.17.5) | Adopt (vendored, listed in `NOTICE`; D-044) |
| Metrics | prometheus-client | Apache-2.0 | no | Adopt (in use) |
| Test broker | amqtt | MIT | no | Test-only |
| Sparkplug conformance vectors (`tests/helpers/sparkplug_ref.py`) | protobuf (Google's Python runtime) | BSD-3-Clause | yes (7.36 metadata) | Test-only (`dev` extra, #51) |

## Rust engine

| Purpose | Library | Licence | Verified | Decision |
|---|---|---|---|---|
| Async runtime | tokio | MIT | no | Adopt |
| Cancellation token (north plugins) | tokio-util 0.7 (`default-features = false`) | MIT | yes (cargo-deny) | Adopt (#41; already in the tree through rumqttc and tokio-modbus) |
| Benchmarks (dev-dependency only) | criterion 0.7 (`default-features = false`) | MIT or Apache-2.0; its tree is MIT/Apache-2.0, `ciborium` Apache-2.0, `walkdir`/`same-file`/`winapi-util` Unlicense or MIT | yes (cargo-deny) | Adopt (#41; 0.8 needs Rust 1.86, the workspace declares 1.85) |
| HTTP API, WebSocket | axum (+ tower, hyper; `ws` feature: tungstenite, sha1, data-encoding) | MIT / MIT-or-Apache-2.0 | no | Adopt |
| Accept loop of the API | hyper 1.12.0, hyper-util 0.1.21, socket2 0.6.5 | MIT, MIT, MIT or Apache-2.0 | yes (cargo-deny, `engine/deny.toml`) | Adopt (D-728; axum brings all three) |
| Compressed web UI | flate2 1.1.11 (`zlib`) | MIT or Apache-2.0 | yes (cargo-deny, `engine/deny.toml`) | Adopt (D-734) |
| File locks | fs4 1.1.1 | MIT or Apache-2.0 | yes (cargo-deny, both `deny.toml`) | Adopt (D-731) |
| Serialisation | serde, serde_json, serde_yaml successor | MIT or Apache-2.0 | no | Adopt |
| Schema → types | typify | Apache-2.0 | no | Not used: #64 hand-writes serde types with `deny_unknown_fields`; #39 adds the schema drift check |
| Logging | tracing, tracing-subscriber | MIT | no | Adopt |
| Metrics | prometheus (rust-prometheus) 0.14 | Apache-2.0 | no | Adopt (#64; exposition identical to Python's, RFC 0001 §10 Q2) |
| Config YAML | serde_yaml_ng | MIT | no | Adopt (#64; YAML 1.2, see D-032) |
| TLS | rustls + ring | Apache-2.0 / ISC-style | no | Adopt (#64; allowed by `engine/deny.toml`) |
| CLI | clap | MIT or Apache-2.0 | no | Adopt (#64) |
| Calendar and time zones | jiff 1.1 (with the IANA database compiled in) | Unlicense OR MIT | yes (`cargo deny`) | Adopt (#80, D-785): used only by `opentag_core::time`. chrono and chrono-tz, which it replaces, are unmaintained (RUSTSEC-2026-0543, -0555); chrono is still in the lock file below async-opcua and rskafka |
| JavaScript engine for derived tags and stream scripts | rquickjs 0.15 (QuickJS through C FFI; 12 crates) | MIT (QuickJS: MIT) | no | Adopt (D-210 spike, D-262): Boa has no wall-time interrupt and no memory cap. Used only by `opentag-streams` (`derived::js`), on a dedicated thread, with limits and a hardened global object; the workspace keeps `unsafe_code = "forbid"` because the unsafe lives in the crate, not in ours |
| SQLite outbox | rusqlite (bundled SQLite) | MIT (SQLite: public domain) | no | Adopt |
| gRPC plugin protocol | tonic 0.14.5 (pinned: later 0.14 releases need Rust 1.88), prost 0.14, tonic-prost; protox 0.10 to compile the `.proto` at build time (no `protoc`) | MIT; Apache-2.0; MIT; MIT or Apache-2.0 | yes (cargo-deny) | Adopt (#49) |
| gRPC plugin protocol, Python host | grpcio, protobuf; grpcio-tools for the stub drift test (dev) | Apache-2.0; BSD-3-Clause; Apache-2.0 | yes (licence gate) | Adopt (#49; `plugin` extra) |
| Modbus TCP/RTU client and server | tokio-modbus | MIT or Apache-2.0 | no | Adopt |
| Serial ports | tokio-serial / serialport | MIT; MPL-2.0 | no | Adopt (MPL-2.0 is file-level copyleft: OK unmodified) |
| MQTT | rumqttc | Apache-2.0 | no | Adopt |
| HTTP client (stream sink) | ureq 3 (`rustls-no-provider` only; blocking, run on a blocking thread) | MIT OR Apache-2.0 | yes (crates.io metadata of the whole new tree checked against the `deny.toml` allow list; `cargo deny` itself was not available when this was added, CI runs it) | Adopt (D-439, RFC 0006 §6): small, no async runtime of its own, uses the node's rustls + ring and the operating system's trust store through rustls-native-certs (the `rustls` feature of ureq would add webpki-roots, CDLA-Permissive-2.0, which `deny.toml` does not allow). `hyper`/`reqwest` were not needed: one request per message |
| Stream SQL sink, PostgreSQL | tokio-postgres 0.7 + tokio-postgres-rustls 0.14 (already used by the data logger's PostgreSQL destination) | MIT or Apache-2.0; MIT | yes (cargo-deny) | Adopt (RFC 0006 §6): the same client as the data logger, with its TLS connector (`datalogger::sink::postgres::tls_connector`) |
| Stream SQL sink, MySQL and MariaDB | mysql_async 0.36 (`minimal` only, with mysql_common, lru, btoi, twox-hash and others) | MIT OR Apache-2.0 | yes (crates.io metadata of the new tree checked against the allow list; `cargo deny`) | Adopt (RFC 0006 §6): pure Rust, async, no C client library. **With its `rustls-tls` feature (D-602)**, whose dependency `webpki-roots` (the Mozilla CA list as data, CDLA-Permissive-2.0, a licence `engine/deny.toml` does not list) is replaced by an empty crate of that name (`engine/vendor/webpki-roots-empty`, a `[patch.crates-io]` entry), so the list is neither in the dependency graph nor in the binary; the sink verifies the server against the operating system's trust store (`rustls-native-certs`) or `ca_file`, and never uses the library's own list. No exception was added to `deny.toml` |
| Stream SQL sink, SQL Server | tiberius 0.12 (`tds73` + `rustls`; with enumflags2, connection-string, asynchronous-codec, pretty-hex, encoding_rs and an older rustls 0.21 line) | MIT OR Apache-2.0; encoding_rs (Apache-2.0 OR MIT) AND BSD-3-Clause | yes (crates.io metadata, as above; `cargo deny`) | Adopt (RFC 0006 §6): native TDS, no ODBC driver to install on the node. Pulls the older rustls 0.21 and rustls-webpki 0.101 next to the engine's rustls 0.23 (multiple versions are allowed by `deny.toml`). **Owner decision D-128 (ignored with a removal condition):** tiberius 0.12.3 is the latest release and pins rustls 0.21, which `cargo deny check advisories` reports with RUSTSEC-2026-0346 (`Debug` of TLS client session values prints secrets: this code never formats them) and RUSTSEC-2026-0349 (an unauthenticated ServerHello can downgrade *later* connections to classical key exchange). Both are in `[[advisories.ignore]]` in `deny.toml` (as D-127 did for rsa) until tiberius moves to rustls 0.23 |
| Stream Kafka sink | rskafka 0.6 (`default-features = false`, `transport-tls`; with rsasl 2.3 for SASL PLAIN and SCRAM, crc32c, integer-encoding) | MIT OR Apache-2.0; rsasl Apache-2.0 OR MIT; integer-encoding MIT | yes (crates.io metadata of the new tree; `cargo deny check licenses bans sources` passes with the unchanged `deny.toml`) | Adopt (D-560, RFC 0006 §6 and Q8): pure Rust, async, rustls 0.23 with ring as the rest of the node, `acks=-1` on every produce, SASL PLAIN, SCRAM-SHA-256 and SCRAM-SHA-512. Without its compression features (lz4, zstd and snappy are C code and more crates for a feature the sink does not use). Tested against Apache Kafka 3.9.2 (KRaft), not Redpanda or Kafka 4. Not taken: `rdkafka` 0.40 (librdkafka through FFI: a C build, cmake, and OpenSSL and SASL libraries on every build machine; ADR-0018 allows it only when no usable Rust crate exists, and rskafka passed the broker tests), `kafka` 0.10 (kafka-rust, no SASL). A producer that is idempotent or batches is not in rskafka; the sink is at least once and one record per request (D-560) |
| Stream NATS sink | async-nats 0.46 (`jetstream`, `ring`, `server_2_10`; with time, tryhard, serde_nanos, serde_repr; no nkeys (D-801), kv, object store or websockets) | Apache-2.0; the new crates MIT OR Apache-2.0 | yes (as above) | Adopt (D-561, RFC 0006 §6): the NATS project's own Rust client. JetStream publish and the stream's acknowledgement are the delivery guarantee; `Nats-Msg-Id` makes a resend harmless inside the server's duplicate window. 0.46 is the newest release whose rust-version (1.79) fits the workspace's 1.85; 0.53 needs 1.89 |
| Memory allocator of the engine | mimalloc 0.1.52 with libmimalloc-sys 0.1.49 (the C code of Microsoft's mimalloc v3, compiled in; [LICENSE](https://github.com/microsoft/mimalloc/blob/main/LICENSE)) | MIT | yes (cargo-deny) | Adopt (D-818): a third of the memory under heavy load. The C code is built from the crate by `cc`, as SQLite is |
| Pair messages (redundancy, RFC 0003) | hmac 0.12, sha2 0.10 (HMAC-SHA256 of every heartbeat, witness call and project transfer) | MIT OR Apache-2.0 | yes (cargo-deny) | Adopt: RustCrypto; already in the lock file through async-opcua |
| OPC UA client for tests | async-opcua with its `client` feature (dev-dependency of `opentag-engine`, `redundancy_opcua_e2e`) | MPL-2.0 | yes (cargo-deny) | Adopt for tests only; the server side already ships (`opentag-north-opcua`) |
| jq mapping (stream shape level 2) | jaq-core 3, jaq-std 3, jaq-json 2 | MIT | yes (crates.io metadata, as above) | Adopt (D-440, RFC 0006 §5.4): pure Rust, no I/O of its own; `env`, `debug`, `stderr` and `halt` are removed by the host |
| Data logger ODBC destination | odbc-api 30.1.0 (optional cargo feature `odbc`; links the system driver manager, unixODBC or odbc32), odbc-sys 0.31.3, atoi 3.1.1 | MIT; MIT; MIT | yes (crates.io metadata and the `LICENSE` of odbc-sys at the pinned version, against the `deny.toml` allow list; `cargo deny` itself was not available) | Adopt (D-442): the unixODBC library and the database drivers are the operator's install, not shipped or linked statically; RFC 0001 §3 had it as "Evaluate" |
| Sparkplug B payload | `sparkplug_b.proto` (Eclipse Tahu v1.0.19, vendored unmodified in `proto/third_party/`) + prost 0.14 | EPL-2.0 (the .proto, file-level: [header](https://github.com/eclipse-tahu/tahu/blob/v1.0.19/sparkplug_b/sparkplug_b.proto)); prost Apache-2.0 | yes (v1.0.19 file + SHA-256) | Adopt (#51, `engine/north/sparkplug`, listed in `NOTICE`). The `srad` crates (MIT OR Apache-2.0) were evaluated and not used: pre-1.0 (0.4 → 0.7 in eight months), and `srad-types` ships prost code generated from the EPL proto under MIT/Apache with no EPL notice (D-090) |
| Protobuf code generation (build time only) | prost-build 0.14 + protox 0.10 (pure-Rust protobuf compiler: no system `protoc`) | Apache-2.0; MIT OR Apache-2.0 | yes (crates.io metadata; `cargo deny` passes) | Adopt (#51, build-dependencies of `opentag-north-sparkplug`) |
| OPC UA client + server | async-opcua 0.19 (successor of locka99/opcua) | MPL-2.0 | yes (cargo info) | Adopt for the server (D-123, #50) and the client (D-124, #46): passes the memory gate, 1.87 KB per node at 250k. Its crate `async-opcua-crypto` is copied to `engine/vendor` with two functions more until 0.20 (D-802); `pkcs8` with `encryption` reads a key with a password |
| OPC UA (alternative) | open62541 via FFI | MPL-2.0 | no | Not needed: a usable Rust crate exists (ADR-0018 order, D-123) |
| EtherNet/IP, Logix, PCCC | native CIP client (RFC 0001 default) vs rseip / rust-ethernet-ip | — ; MIT (*verify*) | no | **Decided in #43: native CIP client, no new dependency** (D-076) |
| EtherNet/IP, Logix, PCCC (alternative) | libplctag via FFI | MPL-2.0 or LGPL-2.0+ | no | Adopt for SLC/MicroLogix/PLC-5 over EtherNet/IP (D-121, #48): vendored v2.7.2, static, MPL-2.0, read-only FFI. D-076 superseded by ADR-0018. No serial DF1: DF1 is native (D-120) |
| EtherNet/IP PCCC (Rust crate) | ciplink 0.3.7 | MIT | yes (cargo info) | Rejected on maturity (Oct 2026, 122 downloads), not benchmarked (D-121) |
| libplctag simulator | ab_server (libplctag 2.7.2) | MPL-2.0 OR LGPL-2+ | yes | Test-only: built by cargo in `crates/opentag-ab-server`, never shipped (D-121) |
| Allen-Bradley DF1 (serial) | none found (libplctag has no DF1) | — | — | Build: native full-duplex link layer on opentag-serial (D-120) |
| Siemens S7comm | — (rust-snap7 is MulanPSL-2.0: Avoid) | — | — | Build: native read subset (COTP, S7 setup, read var); snap7 server as Test-only peer |
| Mitsubishi MC 3E/4E | — | — | — | Build: native (simple framing) |
| Omron FINS | — | — | — | Build: native (#54); notes in `docs/protocols/omron-fins.md` (#13) |
| Beckhoff ADS | ads (ads-rs) 0.4.4 | MIT/Apache-2.0 | yes (cargo-deny 2026-12-03) | Not adopted as the driver (blocking client with write, write_control and notifications in its API; ADR-0020, D-380); **test oracle** (dev-dependency): its decoder reads the symbol tables the simulator uploads (`tests/oracle.rs`). Build: native read-only codec |
| DNP3 | opendnp3 (C++) | Apache-2.0 ([3.1.2](https://github.com/dnp3/opendnp3/blob/3.1.2/LICENSE); archived 2022) | yes (#14) | Not adopted (EOL C++, no C ABI); design reference allowed. Build: native Rust read subset ([ADR-0015](../adr/0015-dnp3-native-rust-subset.md)) |
| DNP3 | stepfunc `dnp3` (Rust) | custom non-commercial licence ([1.8.0](https://github.com/stepfunc/dnp3/blob/1.8.0/LICENSE.txt); never OSS in any version) | yes (#14) | **Avoid** in every role, including as a test peer (its §2.6); do not read its source |
| DNP3 | `opendnp3` / `opendnp3-tokio` 0.1.1 (Rust rewrite, levyks/opendnp3-rs) | MIT OR Apache-2.0 (crate metadata; no licence file in the published crate) | yes (D-320, 2026-12-03) | Not adopted (published 2026-11-27, one release, no field use); watch. Native codec `opentag-dnp3` and driver built |
| IEC 60870-5-104 | lib60870-C | GPL-3.0 or commercial ([v2.4.1](https://github.com/mz-automation/lib60870/blob/v2.4.1/COPYING)) | yes (#16) | Not used in any shipped form. Build: native Rust client and server ([ADR-0017](../adr/0017-iec104-native-rust-subset.md)). **Owner decision 2026-12-04:** allowed as a CI test peer only, as a separate process built from source (see the test-peer table); never linked, vendored or shipped |
| IEC 60870-5-104 | igs-iec104 | Apache-2.0 ([c586279](https://github.com/aklira/igs-iec104/blob/c586279f0634ecebb411079c23e316f63af892c0/LICENSE)) | yes (#16) | Test-only peer (igs104-server/-client); revisit as a dependency at 1.0 |
| IEC 61850 MMS | libiec61850 | GPL-3.0 or commercial | no | Isolated only |
| BACnet/IP | bacnet-stack | mixed: core `GPL-2.0-or-later WITH GCC-exception-2.0`, 2 plain GPL-2.0 files, rest MIT/BSD/Apache ([1.7.0](https://github.com/bacnet-stack/bacnet-stack/blob/bacnet-stack-1.7.0/license/readme.txt)) | yes (#15) | **Avoid** in the default build (no client segmentation either); demo apps Test-only. Build: native Rust read subset ([ADR-0016](../adr/0016-bacnet-native-rust-client.md)) |
| BACnet/IP | rusty-bacnet | MIT ([v0.15.0](https://github.com/jscott3201/rusty-bacnet/blob/v0.15.0/LICENSE)) | yes (#15; cargo-deny 2026-12-03) | Test-only second peer (`engine/peers/bacnet`, its server crate); revisit as a dependency at 1.0 (single main author, MSRV 1.95; D-300) |
| BACnet/IP | rustbac 0.4.1, bacnet-rs 0.3.2 | MIT OR Apache-2.0 | yes (cargo-deny 2026-12-03) | Not adopted: rustbac has had no commit since 2026-05, bacnet-rs needs Rust 1.88 and lacks segmentation (D-300) |
| SNMP | snmp2 0.5.3 | MIT OR Apache-2.0 | yes (cargo-deny 2026-12-03) | **Adopted** (ADR-0019, D-360): v1/v2c/v3 with pure Rust crypto (`crypto-rust`, no OpenSSL); only its read calls are used, a test enforces it |
| SNMP | csnmp 1.6 | CC0-1.0 | yes (cargo-deny 2026-12-03) | Not adopted: no SNMPv3 (D-360) |
| SNMP | net-snmp (`snmpd`, `snmpget`) | BSD-style | n/a | Test-only second peer, run as a separate process from apt (`snmp-peer.yml`, D-362) |
| Expression engine | own grammar (Pratt parser) or rhai | — ; MIT or Apache-2.0 | no | Decide in the derived-tags spec; **Avoid evalexpr** until its current licence is verified (reported to have moved to AGPL) |
| Password hashing | [argon2 0.6.0](https://crates.io/crates/argon2/0.6.0) (`alloc`, `password-hash`; with blake2 0.11.0, password-hash 0.6.1 and phc 0.6.1) | MIT or Apache-2.0 | yes (the `LICENSE-MIT` and `LICENSE-APACHE` of all four crates; cargo-deny, `engine/deny.toml`) | Adopt (RFC 0005, D-739) |
| Asking for a password in a terminal | [rpassword 7.5.5](https://crates.io/crates/rpassword/7.5.5) (with rtoolbox 0.0.7) | Apache-2.0 | yes (the `LICENSE-APACHE` of both crates; cargo-deny, `engine/deny.toml`) | Adopt (`opentag-engine user`, D-739) |
| Windows service | windows-service | MIT or Apache-2.0 | no | Adopt |
| Windows COM (OPC DA bridge) | windows (windows-rs) | MIT or Apache-2.0 | no | Adopt |
| OPC DA proxy/stub, OpcEnum | OPC Foundation Core Components | OPC Foundation redistributable licence | no | **Owner decision** (OPC DA RFC) |
| Desktop shell | Tauri 2.12.6 (+ tauri-build 2.7.5) | MIT or Apache-2.0; pulls in MPL-2.0 `cssparser`, `cssparser-macros`, `selectors`, `dtoa-short`, `option-ext` (unmodified; allowed per crate in `desktop/deny.toml`, ADR-0007) | yes (cargo-deny, `desktop/deny.toml`, #90) | Adopt (#87) |
| Desktop keychain | keyring 3.6.3 | MIT or Apache-2.0 | yes (cargo-deny, `desktop/deny.toml`, #90) | Adopt (#87; Secret Service, Credential Manager, Keychain) |
| Desktop HTTP checks | ureq 3.5.2, rustls-native-certs 0.8 (the certificates of the system; by `opentag-shared`) | MIT or Apache-2.0; Apache-2.0 or ISC or MIT | yes (cargo-deny, `desktop/deny.toml`) | Adopt (D-732) |
| Desktop folders of the person | dirs 7.0.0 | MIT or Apache-2.0 | yes (cargo-deny, `desktop/deny.toml`) | Adopt (D-732; Tauri brings it) |
| Licence gate | cargo-deny | MIT or Apache-2.0 | no | Test-only |
| YAML of the web UI checklist | yaml 2.9.1 (npm) | ISC | yes (its `package.json`) | Test-only (D-736) |

## Test and CI tools (never shipped)

| Purpose | Tool | Licence | Decision |
|---|---|---|---|
| OPC UA client (Ignition's stack), L1 SCADA suite | Eclipse Milo 0.6.16 (`sdk-client`, from Maven Central; [LICENSE](https://github.com/eclipse-milo/milo/blob/v0.6.16/LICENSE)) | EPL-2.0 | Test-only: built in CI from `tests/scada/milo-client/pom.xml` (#29) |
| Milo's runtime dependencies (L1 suite) | Netty 4.1, Guava, digitalpetri strict-machine / netty-channel-fsm; BouncyCastle 1.78 (bcprov, bcpkix, bcutil); JAXB runtime 2.3 / Jakarta XML Bind / Activation; slf4j-api + slf4j-simple 1.7.36 | Apache-2.0; Bouncy Castle Licence (MIT-style); EDL-1.0 (BSD-3-Clause); MIT | Test-only (Maven scope `runtime` of the Milo client, #29) |
| OPC UA client, L1 SCADA suite | open62541 v1.4.22 (commit `a9d7e2f2`, built with OpenSSL; [LICENSE](https://github.com/open62541/open62541/blob/v1.4.22/LICENSE)) | MPL-2.0 (OpenSSL 3: Apache-2.0) | Test-only: built in CI by `tests/scada/open62541-client/build.sh` (#29) |
| OPC UA client driver peer tests (a server) | open62541 v1.4.22 (the same build) | MPL-2.0 (OpenSSL 3: Apache-2.0) | Test-only: a separate process built in CI by `tests/scada/open62541-server/build.sh`, never linked or vendored (D-504) |
| OPC UA client, L1 SCADA suite | asyncua 2.1 (the `opcua` extra) | LGPL-3.0-or-later | Test-only use of a dependency already adopted above (#29) |
| Sparkplug conformance | Eclipse Sparkplug TCK, Eclipse Tahu | EPL-2.0 | Test-only |
| NATS server for the NATS sink tests | nats-server 2.15.4 (the official release binary, `nats-server-v2.15.4-linux-amd64.tar.gz`, checked against the release's SHA256SUMS; [LICENSE](https://github.com/nats-io/nats-server/blob/v2.15.4/LICENSE)) | Apache-2.0 | Test-only: a separate process started by `engine/crates/opentag-engine/tests/streams_nats_e2e.rs` (a binary on PATH or `OPENTAG_TEST_NATS_SERVER`), fetched in CI (D-564); never linked or shipped |
| Kafka broker for the Kafka sink tests | Apache Kafka 3.9.2 (KRaft, one node; from the image `apache/kafka`, pinned by its digest, with a JVM) | Apache-2.0 | Test-only: a separate process started by `engine/crates/opentag-engine/tests/streams_kafka_e2e.rs` from `OPENTAG_TEST_KAFKA_HOME`, fetched in CI (D-564); never linked or shipped |
| MQTT broker with persistence | Eclipse Mosquitto | EPL-2.0 or EDL-1.0 | Test-only (and recommended in production) |
| BACnet golden frames | bacpypes3 0.1.0 | MIT declared in [pyproject@v0.1.0](https://github.com/JoelBender/BACpypes3/blob/v0.1.0/pyproject.toml); **no licence file shipped** (classifier says BSD) | Not run in CI and not a dependency: its encoders produced the frame vectors once (D-301); the lead accepted the declared MIT for test use (#15, spike §6 Q1) |
| BACnet units table | `bacnet-types` 0.15.0 (rusty-bacnet) | MIT | The unit numbers and names in `opentag-bacnet::units` were taken from it (D-300) |
| ADS test server | pyads 3.6.0 (testserver; wraps Beckhoff's AdsLib) | MIT | yes (PyPI metadata, 2026-12-03) | Test-only independent peer, run as a separate process from a venv (`ads-peer.yml`, D-383); partial: exact-address reads only, symbol upload is a stub; its AdsLib builds the golden request frames |
| Logix test client (the request path of an element-addressed read, the Wall Clock Time as a date) | pycomm3 1.2.14 | MIT ([LICENSE in the 1.2.14 wheel](https://pypi.org/project/pycomm3/1.2.14/), "Copyright (c) 2020 Ian Ottoway, (c) 2014 Agostino Ruscito") | yes (PyPI metadata and the wheel's LICENSE, 2026-12-10) | Test-only independent client, run as a separate process from a venv, pinned (`logix-peer.yml`, D-509); the Python reference already used it as a shipped dependency, the Rust engine does not. It reads no tag from a server in these tests (see D-509) |
| ADS date and time types (encoder and decoder) | ads-client 2.2.0 (npm; jisotalo/ads-client) with its five dependencies (debug, ms, iconv-lite, safer-buffer: MIT; long: Apache-2.0), from the lock file `engine/drivers/ads/tests/peer_node/package-lock.json` | MIT ([LICENSE.txt in the 2.2.0 package](https://www.npmjs.com/package/ads-client/v/2.2.0)) | yes (the package's LICENSE.txt and the `license` field of each of the six packages in the lock file, 2026-12-10) | Test-only independent encoder and decoder, run as a separate Node process, installed by `npm ci --ignore-scripts` in `ads-peer.yml`, never shipped (D-509) |
| Logix test server (evaluated, not used) | cpppo 5.8.0 | GPL-3.0-or-later or proprietary (PyPI metadata: "Dual License; GPLv3 and Proprietary") | yes (metadata, 2026-12-10) | Not used: its tag lookup takes only the FIRST element index of a path (`device.py` `resolve_element`), so it cannot serve a multi-dimensional array; as a GPL separate process it would have been allowed (D-509) |
| SNMP agent simulator | snmpsim | BSD-2-Clause (*verify*) | Not used: the testkit has its own agent and net-snmp `snmpd` is the independent peer (D-362) |
| IEC 104 test peer and test master | lib60870-C 2.4.1 from source (commit `7a388e3e`) with our `peer.c` (a station, for the driver) and `client.c` (a master, for the server, D-531), which only call its API | GPL-3.0 ([COPYING@v2.4.1](https://github.com/mz-automation/lib60870/blob/v2.4.1/COPYING)) | yes (D-348) | **Test-only, GPL, owner-approved 2026-12-04 (ADR-0017 §6):** built by `engine/drivers/iec104/tests/lib60870_peer/build.sh` and `engine/north/iec104/tests/lib60870_client/build.sh` on the CI runner (`iec104-peer.yml`) into throwaway executables that the tests run as separate processes over TCP; never linked, vendored, copied into the repo or shipped; no GPL crate in `Cargo.toml` |
| IEC 104 test peer (planned, dropped) | c104 2.2.1 (Python, wraps lib60870) | GPL-3.0 ([v2.2.1](https://github.com/Fraunhofer-FIT-DIEN/iec104-python/blob/v2.2.1/LICENSE), verified #16) | Not used: lib60870-C itself is the peer (D-348) |
| S7 test server | python-snap7 server | MIT | Test-only |
| Omron FINS client (validated the first simulator, which is gone) | fins-driver 0.3.1 | MIT ([LICENSE at v0.3.1](https://github.com/indrarudianto/fins-driver/blob/v0.3.1/LICENSE), verified) | Test-only (FINS/UDP only: its "tcp" mode lacks the FINS/TCP header) |
| DNP3 outstation peer | opendnp3 3.1.2 from source (commit `26b4c01e`), with asio 1.16.0 ([BSL-1.0](https://github.com/chriskohlhoff/asio/blob/asio-1-16-0/asio/LICENSE_1_0.txt)), ser4cpp and exe4cpp at its pins (BSD-3-Clause) | Apache-2.0 ([LICENSE@3.1.2](https://github.com/dnp3/opendnp3/blob/3.1.2/LICENSE)) | yes (D-321) | Test-only: built by `engine/drivers/dnp3/tests/opendnp3_peer/build.sh` in CI, never vendored or shipped |
| DNP3 master/outstation peer (opendnp3) | yadnp3 3.2.1.5 | Apache-2.0 ([v3.2.1.5](https://github.com/f0rw4rd/opendnp3/blob/v3.2.1.5/LICENSE), verified #14) | Spike #14 only; not used (ADR-0018, D-321) |
| DNP3 master/outstation peer (pure Python) | dnp3py 0.6.0 | MIT ([v0.6.0](https://github.com/craigpnnl/dnp3py/blob/v0.6.0/LICENSE), verified #14) | Spike #14 only; not used (ADR-0018, D-321) |
| Docs site | mkdocs-material | MIT | Test-only (build tool) |
| Python licence report | pip-licenses | MIT | Test-only |
| MSI build | WiX Toolset | MS-RL (*verify*) | Build tool only; output is not encumbered (*verify*) |
