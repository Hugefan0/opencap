# Roadmap: replacing KEPServerEX

The goal: everything a typical KEPServerEX installation does for data collection, in an
open-source server you can read, test and run anywhere. Each item has an **acceptance
criterion**: the item is done when that criterion is met by tests in CI (simulators, not
real plants), plus the listed field check where one is needed. A field check is run with
`opencap-engine field-check` ([docs/commissioning/field-check.md](docs/commissioning/field-check.md)); its results are
recorded in [docs/drivers/field-validation.md](docs/drivers/field-validation.md), where every driver still reads "not yet validated".

Status: ✅ done · 🚧 in progress (open pull request) · 📋 next · 💡 later

**Read from `main` on 2026-12-17** (after PR #436). Released: `v1.0.1` (2026-12-11). Every CI job on `main` is green,
including the peer jobs that had never run on GitHub before #436 (Eclipse Milo and open62541 OPC UA clients, Kafka and
NATS brokers, SQL Server and MariaDB, PostgreSQL ODBC). What is left is summarised in [What is left](#what-is-left) at
the end of this page.

The engineering plan behind this page (milestones M1–M5, the Python → Rust migration, the
architecture and its decision records) is in
[docs/architecture/](docs/architecture/06-roadmap-and-migration.md); every item below is
broken into one-PR issues on the [program board](https://github.com/openscada-projects/opencap/issues/1)
([mirror](docs/BOARD.md)).

Design rules that hold for every item: drivers stay behind the `Driver` interface; tests
come first for parsers and planners; protocol tests run against simulators that the real
client library talks to unmodified; deviations are recorded in
[docs/decisions.md](docs/decisions.md); no real site data in the repository.

## Done

| Item | Status | Acceptance criterion |
|---|---|---|
| Core polling engine | ✅ | One request on the wire per channel; retries, reconnect backoff (1 s → 60 s), auto-demotion and one probe, stale marking at 3 × rate, scaling. 30 simulated devices poll at production timing with no unexpected stale tags. |
| `opencap check` | ✅ | Block plan, `bad_config` tags and estimated cycle time for every device, without opening a socket and without the protocol library installed. |
| Modbus TCP driver | ✅ | KEPServerEX planning semantics (block size, gaps, word/byte/bit order, strings, zero-based addressing); round trips against the Modbus simulator; exception codes map to `bad_config` / `bad_comm`. |
| Allen-Bradley Logix / Micro800 driver | ✅ | Symbolic reads against the CIP simulator through stock pycomm3; tag-list upload cached across reconnects; Micro800 batching probed and used when accepted (11 vs 402 requests per pass in simulation). |
| Allen-Bradley PCCC driver (SLC / MicroLogix) | ✅ | Data-table reads against the PCCC simulator through stock pycomm3; the processor file-directory check (`file_check`) is not implemented: libplctag does not expose the directory, so a block for a missing or short file is rejected by the PLC itself (`bad_config`), and an explicit `file_check: true` warns at load (D-599, #440). |
| MQTT with store-and-forward | ✅ | SQLite outbox, QoS 1, in-order drain, delete only after PUBACK; a broker outage loses no message and keeps order (acceptance test with a cut network, up to 10 minutes). Every durable agent (MQTT, Sparkplug B, each logger destination) has its own outbox: it keeps the node running when its file cannot be opened (degraded, memory queue), stops growing below a free-disk reserve, shows backlog bytes, age and capacity in `/health`, `/metrics`, the API, the system tags and the Data Logger status page, and an admin can pause, resume or purge it (audited). `opencap check` sizes it for an outage. Since 2026-12-17 the drain is a **sliding window** of up to `mqtt.max_inflight` (default 64) unacknowledged messages instead of 32 at a time with a stop between windows (D-620 to D-623): the old drain was capped at about 720 messages/s by TCP Nagle and delayed ACKs against Mosquitto's defaults; the outbox still deletes only the contiguous acknowledged prefix, in order, after the PUBACK, and a crash or cut may now repeat up to `max_inflight` messages (at-least-once, as before). Measured 997 msg/s with no backlog at 100,000 tags and 2,979 msg/s at 300,000 tags, the polling limit coming first ([stress test](docs/stress-test.md)). Open: the Sparkplug B drain is still one message at a time. Memory per tag fell from about 11.9 KB to about 2.2 KB on 2026-12-17 (the north agents shared one device set instead of keeping five serialized copies, `Tag` shrank from 360 to 136 bytes; D-630 to D-633): 1,000,000 simulator tags now use 1.8 GB instead of 11 GB ([stress test](docs/stress-test.md)). |
| KEPServerEX project import | ✅ | `opencap import-kep` turns a `project.json` export into a project (`project.json` with generated SubDeviceIds) and review reports. It never copies credentials and never overwrites hand edits. Into an empty directory, or `--into <dir> [--dry-run]` into an existing project (three-way merge against the last import, conflicts reported, operator edits win; D-412), also in the API and the UI import page. |
| Admin API and metrics | ✅ | `/health`, `/metrics` open; devices, values, read-once and reload behind a bearer token; refuses a non-loopback bind without a token; Prometheus metrics for requests, cycles, states and outbox. |
| Config reload | ✅ | SIGHUP or `POST /reload` restarts only the channels whose config changed; a bad config keeps the old one running. |
| Project infrastructure | ✅ | Apache-2.0 license, CI on Python 3.12 and 3.13, container image, systemd unit, Windows service definition, configurable MQTT topic prefix. |
| Modbus RTU driver (`modbus_rtu`) | ✅ | Same planning as Modbus TCP over a serial line or RTU over TCP; round trips against pymodbus' RTU server on TCP and behind a pty; one connection and one request at a time per line. Field check on a real RS-485 slave still to do. |
| Allen-Bradley DF1 driver (`ab_df1`) | ✅ | SLC/MicroLogix data-table reads over DF1 full duplex (own link layer: BCC/CRC, ACK/NAK/ENQ, retries, duplicate detection) against a DF1 simulator on TCP and behind a pty; KEPServerEX DF1 devices are imported and polled once they have the transport, host and port of their COM port. Field check on a real MicroLogix/SLC and the site gateways still to do. |
| Simulator driver (`simulator`) | ✅ | RAMP, SINE, RANDOM, SQUARE, CONST, memory registers, TIME and COUNTER computed from the address with an injected clock (no network); fault switches for every quality; 50 simulator devices run through the poller, cache, publisher and API with no socket but the broker's and the API's; shared conformance vectors for the Rust port. |

## Built in the second wave (all merged)

| Item | Status | Acceptance criterion |
|---|---|---|
| Siemens S7 driver (`s7`) | ✅ (field check still to do) | S7-300/400/1200/1500 DB, M, I, Q addresses planned into PDU-sized reads; round trips against a simulator that stock python-snap7 talks to; KEPServerEX Siemens TCP/IP Ethernet devices import and poll. |
| Mitsubishi MC driver (`melsec_mc`) | ✅ (field check still to do) | 3E-frame batch reads of word and bit devices (D, M, X, Y, ...) against a simulator that the client library talks to unmodified; KEPServerEX Mitsubishi Ethernet devices import and poll. |
| OPC UA client driver (`opcua_client`) | ✅ (field check still to do) | Reads (and subscriptions where configured: `update_mode: subscribe`, D-461, tested against our own OPC UA server) from an asyncua test server with security policies None and Basic256Sha256; credentials from environment variables only. |
| OPC UA server (north side) | ✅ (off by default; hardening in the next row) | SCADA/HMI clients browse `channel/device/tag` and read live values with quality and source timestamps (array tags as arrays, D-471); read-only address space; authenticated, encrypted endpoints. |
| Web UI and config API | ✅ | Browse channels, devices and live values; edit channels, devices, tags and their publish settings through a validated API that writes `project.json` atomically; changes go live through reload; first-login page sets the token and the MQTT broker. |

## Rust engine, desktop apps and SCADA connectivity

The production engine moves to Rust ([ADR-0002](docs/adr/0002-rust-engine-python-reference.md)).
The Python implementation stays as the reference and as the simulator and acceptance-test
harness. Both engines read the same config and serve the same API.

| Item | Status | Acceptance criterion |
|---|---|---|
| Rust engine core (`engine/`) | ✅ (#64; conformance vectors #39/#40 to come) | Reads the shared config schema; Modbus TCP, MQTT with outbox and the admin API pass the Python Phase 1 acceptance suite against the Rust binary; conformance vectors pass in both engines. |
| Rust ports of every Python driver | ✅ | Every driver is native Rust and passes its simulator suite and conformance vectors. The Python implementation is removed ([ADR-0018](docs/adr/0018-rust-only-engine.md)). |
| Rust engine as default (cut-over) | ✅ | The Rust engine is the only engine ([ADR-0018](docs/adr/0018-rust-only-engine.md)). |
| Desktop apps (Linux, Windows) | ✅ | A Tauri app that shows the web UI and bundles the engine as a sidecar; MSI, deb and AppImage built in CI. |
| OPC UA server hardening | ✅ (D-395 to D-402, D-518, D-522, D-580 to D-582; the Milo and open62541 CI jobs pass on `main` since #436) | KEPServerEX-compatible NodeIds (`ns=2;s=Channel.Device.Tag` option), security policies and users, limits, 100k-node scale; level-L1 compatibility suite green with Eclipse Milo (Ignition's stack), open62541 and asyncua clients. Added 2026-12-16: a 100,000-tag scale gate with measured numbers (address space built in 0.3 to 0.4 s, whole-tree browse 0.4 to 0.6 s, a 10,000-node read 13 to 18 ms, 100,000 monitored items at 58k notifications/s with p99 about 1.2 s, 1.9 KB per node; 4 vCPU; D-580), a passing Eclipse Milo client run locally and in a new CI job (D-581), and read-only Alarms & Conditions with `ConditionRefresh` (D-582; Acknowledge, Confirm and AddComment answer BadUserAccessDenied; no condition nodes, limit alarm types or event history). Open: no real SCADA client (Ignition, UaExpert) was used. Fixed after that: `TranslateBrowsePaths` into a 100,000-tag folder (13.8 to 15.7 s for 200 paths, 78 to 119 ms with the browse-name index, D-600). |
| Modbus TCP server (north) | ✅ (D-517; a check with a commercial SCADA client open) | Tags served as a configurable register map (four tables, int/uint 16/32/64, float32/64, bits, either word order); write function codes answered with exception 01; tested with an independent Modbus client (`tokio-modbus`) and raw frames. [Docs](docs/northbound/modbus-server.md). Open: authentication and TLS are not part of Modbus. Status API (`/api/v1/<server>-server/status`, `/api/v1/north-servers`), `/health` and `/metrics`, and a **North servers** page in the web UI (D-610 to D-613). |
| IEC 60870-5-104 server (north) | ✅ (D-530 to D-533; a check with a commercial master open) | Utility SCADA masters (Geo SCADA, VTScada, zenon) read tags with quality and CP56 time stamps through interrogation and spontaneous data; every command is answered with a negative confirmation and reaches nothing. Tested with opencap's own client and lib60870-C. [Docs](docs/northbound/iec104-server.md). Open: TLS, redundancy groups. Status API (`/api/v1/<server>-server/status`, `/api/v1/north-servers`), `/health` and `/metrics`, and a **North servers** page in the web UI (D-610 to D-613). |
| DNP3 outstation (north) | ✅ (D-540 to D-545; a check with a commercial master open) | Class 0/1/2/3 polls and events with time stamps; every control and write refused (IIN2.0 or NOT_SUPPORTED). Tested with opencap's own master and opendnp3 3.1.2. [Docs](docs/northbound/dnp3-outstation.md). Open: unsolicited responses, time sync, secure authentication, serial and UDP. Status API (`/api/v1/<server>-server/status`, `/api/v1/north-servers`), `/health` and `/metrics`, and a **North servers** page in the web UI (D-610 to D-613). |
| OPC DA server bridge (Windows, north) | 📋 (design written: [RFC 0004](docs/rfc/0004-opc-da-bridge.md), draft; **nothing built**) | FactoryTalk View, iFIX, older WinCC and AVEVA (through OI Gateway) browse, read and subscribe to opencap tags over OPC DA 2.05a/3.0; read-only. Blocked on the owner's answers in RFC 0004 §9 (licence of the OPC Foundation proxy/stub files, values source, first target client, a Windows test machine). |
| SCADA compatibility matrix | 🚧 recipes written, **no product verified** | [docs/architecture/scada-compatibility.md](docs/architecture/scada-compatibility.md) verified per product, with a connection recipe for each. Done: a recipe page per product family under [docs/scada](docs/scada/index.md) and an [L2 checklist](docs/scada/l2-checklist.md). Open: the L2 run against each real product (owner's lab); every page says "not verified" until then. |

## Next

| Item | Status | Acceptance criterion |
|---|---|---|
| Derived / expression tags (Advanced Tags equivalent) | ✅ (D-260 to D-264, D-570, D-571; totalizer reset D-600) | Engine, API and UI done on this branch (D-260 to D-264, [spec](docs/spec/derived-tags.md)); time-window aggregates and a persisted totalizer are not. Acceptance: Tags computed from other tags (arithmetic, min/max/average, totalizers, bit extraction, conditional), evaluated after each cycle in a sandboxed expression language (no `eval`); quality propagates (any bad input → bad output); imported from KEPServerEX Advanced Tags where possible. Added: time-window aggregates (`window` kind: avg, min, max, sum, count, rate over a sliding or tumbling window on a monotonic clock, bad samples excluded, an empty window is bad; D-570) and a persisted totalizer (`derived-state.json`, written every 10 s and at a clean stop, a crash loses at most one interval, a corrupt file is moved aside; D-571). Open: history that survives a restart, wall-clock-aligned windows; the UI fields were not browser-tested. A totalizer can be reset from the API (`POST /api/v1/derived/{id}/reset-total`, admin, audited) and the UI (D-601). |
| Output streams (RFC 0006) | ✅ first release plus HTTP and file sinks and jq shapes (D-419 to D-441) | Several streams, each with its own select, trigger, template and MQTT connection; delivery through a per-connection outbox with `rate_limit`, `drop`, `durable: false` (memory queue) and dead letters; pause, resume, test message and a dry-run preview; counters as system tags, `stream_*` metrics and `stream.faulted` and `stream.recovered` events; a UI page and docs ([Output streams](docs/configuration/streams.md)). Sinks: MQTT, HTTP (retry and dead letters, idempotency key) and rotating files; shapes: templates and jq. The node's own MQTT and Sparkplug outputs are listed as read-only built-in presets (D-441). SQL sink for PostgreSQL, MySQL/MariaDB and SQL Server (a statement per message, a transaction per batch, savepoints, dead letters). JavaScript shapes (QuickJS sandbox; `persist` and script files still open). Open: copying a preset into a stream, the Kafka and NATS sinks, inbound sources. Kafka (`rskafka`, acks=all, keyed partitioning) and NATS JetStream sinks (D-560 to D-564), tested against Apache Kafka 3.9.2 and nats-server 2.15.4 with outage, TLS and SASL tests, in CI on `main` since #436 together with the SQL Server and MariaDB job; Redpanda, clusters and client-certificate TLS are untried. The MySQL/MariaDB sink now has TLS (`tls`, `ca_file`, `trust_server_certificate`, system trust store; D-602; tested against a real MariaDB 10.11), with an empty stand-in crate for `webpki-roots` so the CDLA-licensed Mozilla list is not compiled in (owner to confirm, see D-602). |
| Alarms | ✅ | Limit (HI/HIHI/LO/LOLO with deadband and delay), digital and rate-of-change alarms per tag; active/cleared/acknowledged state survives restart; alarm events published to MQTT (retained state topic plus event topic) and shown in the API. |
| Data logger (SQL / CSV) | ✅ | Log selected tags on interval or change to CSV, SQLite, PostgreSQL or any ODBC database, with store-and-forward when the database is down; no row lost across a database outage in the acceptance test ([Data logger](docs/configuration/data-logger.md)). Retention (`retain_days`) now prunes CSV and ODBC destinations too and is guarded against wall-clock steps (D-550, D-551); `condition` triggers and `run` start/stop windows (D-553). ODBC was run against SQLite and PostgreSQL only (the `logger-postgres` CI job passes on `main`); the SQL Server, MySQL, Oracle and generic dialects are tested as SQL text. |
| Sparkplug B | ✅ (compatibility check open) | Sparkplug B 3.0 edge node: NBIRTH/DBIRTH with metric aliases, DDATA on change, NDEATH as LWT, rebirth on request; passes the Eclipse Tahu compatibility checks; runs alongside or instead of the SubDevice JSON payload. |
| PLC writes (RFC 0002) | ✅ Modbus TCP, Modbus RTU, MELSEC MC and Logix, simulators only (D-590 to D-592; live check on a real PLC open) | Modbus TCP and Logix writes through REST and the web UI, **compiled into every build and off by default** (D-420): a write needs the node switch, the device switch with its pinned identity, a `write` grant on the tag and a role the grant lists. Value range and step checks, interlocks, a rate limit, a kill switch, optional two-person confirmation, an append-only audit log. Documented in [PLC writes](docs/configuration/writes.md); the real-PLC check is [docs/plan/writes-live-check.md](docs/plan/writes-live-check.md). Open: other drivers, the redundancy fence, the OPC UA server and other interfaces as write paths. Phase 3 (RFC 0002 §15) started on the owner's chat request of 2026-12-16: Modbus RTU and Mitsubishi MC through the same gates, tested against the testkit RTU slave and `McSim`; the board record of that approval is still to be made. Every other driver stays read-only, pinned by `opencap-drivers/tests/writers.rs`. |
| Redundancy / failover | ✅ beta (RFC 0003 phases R1 to R5 built and tested on the wire: witness (host or broker), epoch lease, switchover, give-back, project and alarm state copied to the standby, OPC UA ServiceLevel, UI banner, random-fault test: [docs](docs/configuration/redundancy.md)). Open: a field check on real PLCs, mutual TLS on the peer link | Two instances, active and warm standby ([ADR-0012](docs/adr/0012-redundancy-warm-standby.md)): only the active one polls and publishes; takeover within about the configured time; split-brain prevented by the witness; tested with killed, frozen and cut processes. |
| Omron FINS driver | ✅ (field check open) | FINS/TCP and FINS/UDP reads of DM, CIO, W, H areas against a simulator; KEPServerEX Omron FINS Ethernet devices import. |
| BACnet/IP driver | ✅ (field check open) | Read present-value (and status flags) of analog/binary/multistate objects via ReadPropertyMultiple; device discovery with Who-Is; COV subscription optional; tested against a BACnet simulator. Built (D-300 to D-305, [driver page](docs/drivers/bacnet-ip/index.md)); a check against a real controller is still to do. |
| SNMP driver | ✅ (D-360 to D-366; field check open) | Read-only SNMP v1, v2c and v3 (GET, GETNEXT, GETBULK walk) on the `snmp2` crate; credentials only from environment variables; browse walks the agent and generates tags. Done: the `snmp` driver ([docs](docs/drivers/snmp/index.md), [ADR-0019](docs/adr/0019-snmp-on-snmp2.md)), tested against the testkit agent and net-snmp `snmpd`. Open: a check on a real device; AES-192/256 and SHA-2 against an independent agent; MIB files; traps. |
| Beckhoff ADS / TwinCAT driver | ✅ (D-380 to D-389; field check open) | Read-only ADS over TCP 48898 with a native codec (three request types; a test fails if the source can send Write, WriteControl, ReadWrite or notifications); reads by symbol name, index group and offset or `%M` address, merged into few Reads; symbol table upload, cached and version-checked, drives browse and tag generation. Done: the `ads` driver ([docs](docs/drivers/ads/index.md), [ADR-0020](docs/adr/0020-ads-native-codec.md)), tested against the testkit device, the pyads test server, AdsLib request frames and ads-rs. Open: a check on a real PLC; the symbol upload against an independent server (none exists in open source); notifications. |
| DNP3 driver | ✅ (D-320 to D-325; field check open) | DNP3 outstation polling over TCP (class 0/1/2/3 polls, event buffers, time sync off by default) against a simulated outstation; quality flags map to opencap quality. Done: the `dnp3` driver ([docs](docs/drivers/dnp3/index.md)), tested against the testkit outstation and opendnp3 3.1.2. Open: a check on a real outstation; serial and UDP; every event of a point between two scans (sequence of events). |
| IEC 60870-5-104 driver | ✅ (D-340 to D-351; field check open) | Read-only controlling station over TCP 2404 with a native codec: STARTDT/STOPDT/TESTFR, general and counter interrogation (FRZ 0), spontaneous and periodic values, 25 monitor types with CP24/CP56 times, IV/NT/SB/BL/OV mapped to the five qualities, k/w and t0 to t3, several common addresses, browse. Tested against the simulator and lib60870-C (GPL, CI-only separate process); a test fails if the source can encode a command. No redundancy groups or TLS yet; KEPServerEX address syntax unverified. |
| EtherNet/IP generic (CIP explicit / assembly) driver | ✅ (D-519 to D-521; field check open) | Read-only assembly instances and generic CIP attributes of non-Logix EtherNet/IP devices (drives, I/O blocks) over unconnected explicit messaging: Get_Attribute_Single and Get_Attributes_All, one request per object, byte offset, bit and string forms. Native codec with four request types (a test fails if the source can send Set_Attribute, Forward_Open, a Multiple Service Packet or any other service). Done: the `enip` driver ([docs](docs/drivers/enip/index.md), [ADR-0022](docs/adr/0022-enip-native-codec.md)), tested against the testkit device and request frames from a second encoder. Open: a check on a real drive or I/O block; an independent open-source peer (OpENer or cpppo in CI); Multiple Service Packet reads; ListIdentity discovery. |
| OPC DA client driver (Windows, south) | 📋 | Reads classic OPC DA servers through COM and feeds opencap as a driver, so DA-only data sources can migrate; documented 32/64-bit and DCOM setup. Built on the COM layer of the OPC DA server bridge; no GPL code (OpenOPC is GPL-2.0, so [ADR-0007](docs/adr/0007-oss-licence-policy.md) excludes it). |
| Installers: Windows service / MSI | ✅ (D-390 to D-393; clean-VM check and signing open) | The engine is a native Windows service (`windows-service` crate; automatic start, restart on failure, LocalService, restrictive ACLs under `C:\ProgramData\opencap`, Event Log) and an MSI (WiX 5) installs it with a Start menu entry for the web UI, optional firewall rules and an uninstall that keeps the project data; a portable zip does the same with scripts. Built and installed, upgraded and removed on windows-latest in CI, attached to the release. Done: [Install on Windows](docs/install-windows.md), [ADR-0021](docs/adr/0021-windows-service-and-msi.md). Open: code signing (owner decision), a hand check on a clean Windows 11 VM and a domain machine, the oldest supported Windows version. |
| Installers: Linux deb / rpm | ✅ (amd64; arm64, signing and a package repository open) | deb and rpm packages that create the `opencap` user, install the systemd unit and config templates, and upgrade without losing config or outbox; built and install-tested in CI ([Install](docs/install.md#linux-deb-and-rpm), `deploy/linux/`). |
| Documentation site | ✅ | Published docs (configuration, drivers, migration, deployment, API) built from the repository in CI, versioned per release. |

## Later

| Item | Status | Acceptance criterion |
|---|---|---|
| Releases and a container registry | ✅ (`v1.0.0`, `v1.0.1`; signing open) | Tagged releases publish from CI: Linux and Windows engine archives, the engine MSI, the desktop installers (MSI, deb, AppImage), a multi-arch image (amd64, arm64) on GHCR with SBOMs, and `SHA256SUMS`; release notes in [docs/releases.md](docs/releases.md). The PyPI wheel was dropped with the Python engine ([ADR-0018](docs/adr/0018-rust-only-engine.md)). Open: code signing (owner decision). |
| Config UI import wizard | ✅ (D-412) | Upload a KEPServerEX export in the web UI, review the import report, and confirm devices without editing YAML. Done as the staged import page with a three-way merge for re-imports (see the KEPServerEX project import row). |
| More KEPServerEX import coverage | 🚧 | Advanced Tags, alarms and IoT Gateway agent settings are imported into their opencap equivalents once those exist. Done: Data Logger log groups, imported disabled with no credentials copied (D-572, D-573); the log-group shape is checked against one sanitised real group only, the unit and trigger codes are inferred. Still open: Advanced Tags, alarms, IoT Gateway agents. |

## What is left

Read from `main` on 2026-12-17. Nothing below is started unless it says so.

**Waiting on the owner** (these cannot be done in CI):

- **Field checks.** Every driver still reads "not yet validated" in
  [docs/drivers/field-validation.md](docs/drivers/field-validation.md). The first one is the Phoenix Contact PLC; run
  `opencap-engine field-check` ([how](docs/commissioning/field-check.md)) and record the result.
- **PLC writes on a real PLC** ([docs/plan/writes-live-check.md](docs/plan/writes-live-check.md)), and a board record
  of the phase 3 approval (D-590 notes the approval came by chat only).
- **SCADA L2 runs** against each real product ([L2 checklist](docs/scada/l2-checklist.md)); every recipe page says
  "not verified" until then.
- **OPC DA bridge:** the answers to [RFC 0004](docs/rfc/0004-opc-da-bridge.md) §9 (licence of the proxy/stub files,
  values source, first target client, a Windows test machine).
- **Release decisions:** code signing (Windows MSI, Linux packages), a package repository for deb/rpm.
- Checks on a clean Windows 11 VM and a domain machine for the MSI; redundancy on two real hosts.

**Engineering that can start now:**

| Item | Where it comes from |
|---|---|
| OPC UA `TranslateBrowsePaths` into a 100,000-tag folder (13 s for 200 paths) | OPC UA server hardening row, D-580; #438 |
| A reset action for totalizers in the API and UI; browser test of the derived-tag fields; history that survives a restart; wall-clock-aligned windows | Derived tags row; #439 |
| KEPServerEX import of Advanced Tags, alarms and IoT Gateway agents | More KEPServerEX import coverage row |
| Device map and overrides editable in the web UI | [docs/roadmap.md](docs/roadmap.md), Web UI |
| Output streams: copy a built-in preset into a stream; inbound sources; JS shapes `persist` and script files | Output streams row, [known gaps](docs/known-gaps.md) |
| Dynamic tags: an OPC UA client addresses a device directly, off by default | owner decision D-593; #118 |
| OPC DA client driver (Windows) | its row above; builds on the bridge's COM layer |
| arm64 deb/rpm packages | Linux installers row |
| Mutual TLS on the redundancy peer link; OPC UA `ServerUriArray` | Redundancy row, [known gaps](docs/known-gaps.md) |
| MySQL/MariaDB sink TLS; an Oracle sink; data-logger time-of-day triggers and nested conditions | [known gaps](docs/known-gaps.md) |
| Status APIs and UI pages for the Modbus, IEC 104 and DNP3 servers; DNP3 outstation unsolicited responses and time sync | their rows above |
| Writes for other drivers, one per change (D-590); the fence between two redundant nodes | PLC writes row |

**Housekeeping:** the open issues were triaged on 2026-12-17 (37 closed, 32 kept with a decision comment, follow-ups
#438 to #443 filed; see [docs/BOARD.md](docs/BOARD.md)).
[plan/checklist.md](plan/checklist.md) (the KEPServerEX manual checklist) has not been brought up to date with the work
since November.
