# Roadmap: replacing KEPServerEX

The goal: everything a typical KEPServerEX installation does for data collection, in an
open-source server you can read, test and run anywhere. Each item has an **acceptance
criterion**: the item is done when that criterion is met by tests in CI (simulators, not
real plants), plus the listed field check where one is needed. A field check is run with
`opencap-engine field-check` ([docs/commissioning/field-check.md](docs/commissioning/field-check.md)); its results are
recorded in [docs/drivers/field-validation.md](docs/drivers/field-validation.md), where every driver still reads "not yet validated".

Status: ✅ done · 🚧 in progress (open pull request) · 📋 next · 💡 later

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
| Allen-Bradley PCCC driver (SLC / MicroLogix) | ✅ | Data-table reads against the PCCC simulator through stock pycomm3; file-directory check rejects blocks for missing or short files before sending. |
| MQTT with store-and-forward | ✅ | SQLite outbox, QoS 1, in-order drain, delete only after PUBACK; a broker outage loses no message and keeps order (acceptance test with a cut network, up to 10 minutes). Every durable agent (MQTT, Sparkplug B, each logger destination) has its own outbox: it keeps the node running when its file cannot be opened (degraded, memory queue), stops growing below a free-disk reserve, shows backlog bytes, age and capacity in `/health`, `/metrics`, the API, the system tags and the Data Logger status page, and an admin can pause, resume or purge it (audited). `opencap check` sizes it for an outage. |
| KEPServerEX project import | ✅ | `opencap import-kep` turns a `project.json` export into a project (`project.json` with generated SubDeviceIds) and review reports. It never copies credentials and never overwrites hand edits. Into an empty directory, or `--into <dir> [--dry-run]` into an existing project (three-way merge against the last import, conflicts reported, operator edits win; D-412), also in the API and the UI import page. |
| Admin API and metrics | ✅ | `/health`, `/metrics` open; devices, values, read-once and reload behind a bearer token; refuses a non-loopback bind without a token; Prometheus metrics for requests, cycles, states and outbox. |
| Config reload | ✅ | SIGHUP or `POST /reload` restarts only the channels whose config changed; a bad config keeps the old one running. |
| Project infrastructure | ✅ | Apache-2.0 license, CI on Python 3.12 and 3.13, container image, systemd unit, Windows service definition, configurable MQTT topic prefix. |
| Modbus RTU driver (`modbus_rtu`) | ✅ | Same planning as Modbus TCP over a serial line or RTU over TCP; round trips against pymodbus' RTU server on TCP and behind a pty; one connection and one request at a time per line. Field check on a real RS-485 slave still to do. |
| Allen-Bradley DF1 driver (`ab_df1`) | ✅ | SLC/MicroLogix data-table reads over DF1 full duplex (own link layer: BCC/CRC, ACK/NAK/ENQ, retries, duplicate detection) against a DF1 simulator on TCP and behind a pty; KEPServerEX DF1 devices are imported and polled once they have the transport, host and port of their COM port. Field check on a real MicroLogix/SLC and the site gateways still to do. |
| Simulator driver (`simulator`) | ✅ | RAMP, SINE, RANDOM, SQUARE, CONST, memory registers, TIME and COUNTER computed from the address with an injected clock (no network); fault switches for every quality; 50 simulator devices run through the poller, cache, publisher and API with no socket but the broker's and the API's; shared conformance vectors for the Rust port. |

## In progress (parallel pull requests)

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
| OPC UA server hardening | 🚧 (limits, trust list and settings page done: D-395 to D-402; X.509 user tokens D-518; independent open62541 client in CI D-522 (Milo open); Alarms & Conditions assessed, not built: D-523; see `docs/northbound/opcua-server/gaps.md`) | KEPServerEX-compatible NodeIds (`ns=2;s=Channel.Device.Tag` option), security policies and users, limits, 100k-node scale; level-L1 compatibility suite green with Eclipse Milo (Ignition's stack), open62541 and asyncua clients. |
| Modbus TCP server (north) | ✅ (D-517; a check with a commercial SCADA client open) | Tags served as a configurable register map (four tables, int/uint 16/32/64, float32/64, bits, either word order); write function codes answered with exception 01; tested with an independent Modbus client (`tokio-modbus`) and raw frames. [Docs](docs/northbound/modbus-server.md). Open: a status API, authentication and TLS are not part of Modbus. |
| DNP3 outstation and IEC 60870-5-104 server (north) | 📋 | Utility SCADA (Geo SCADA, VTScada, zenon) reads tags with quality and time stamps; control requests rejected. |
| OPC DA server bridge (Windows, north) | 📋 | FactoryTalk View, iFIX, older WinCC and AVEVA (through OI Gateway) browse, read and subscribe to opencap tags over OPC DA 2.05a/3.0; read-only. Design and licence questions first (RFC 0004). |
| SCADA compatibility matrix | 📋 | [docs/architecture/scada-compatibility.md](docs/architecture/scada-compatibility.md) verified per product, with a connection recipe for each. |

## Next

| Item | Status | Acceptance criterion |
|---|---|---|
| Derived / expression tags (Advanced Tags equivalent) | 🚧 | Engine, API and UI done on this branch (D-260 to D-264, [spec](docs/spec/derived-tags.md)); time-window aggregates and a persisted totalizer are not. Acceptance: Tags computed from other tags (arithmetic, min/max/average, totalizers, bit extraction, conditional), evaluated after each cycle in a sandboxed expression language (no `eval`); quality propagates (any bad input → bad output); imported from KEPServerEX Advanced Tags where possible. |
| Output streams (RFC 0006) | ✅ first release plus HTTP and file sinks and jq shapes (D-419 to D-441) | Several streams, each with its own select, trigger, template and MQTT connection; delivery through a per-connection outbox with `rate_limit`, `drop`, `durable: false` (memory queue) and dead letters; pause, resume, test message and a dry-run preview; counters as system tags, `stream_*` metrics and `stream.faulted` and `stream.recovered` events; a UI page and docs ([Output streams](docs/configuration/streams.md)). Sinks: MQTT, HTTP (retry and dead letters, idempotency key) and rotating files; shapes: templates and jq. The node's own MQTT and Sparkplug outputs are listed as read-only built-in presets (D-441). SQL sink for PostgreSQL, MySQL/MariaDB and SQL Server (a statement per message, a transaction per batch, savepoints, dead letters). JavaScript shapes (QuickJS sandbox; `persist` and script files still open). Open: copying a preset into a stream, the Kafka and NATS sinks, inbound sources. |
| Alarms | ✅ | Limit (HI/HIHI/LO/LOLO with deadband and delay), digital and rate-of-change alarms per tag; active/cleared/acknowledged state survives restart; alarm events published to MQTT (retained state topic plus event topic) and shown in the API. |
| Data logger (SQL / CSV) | ✅ | Log selected tags on interval or change to CSV, SQLite, PostgreSQL or any ODBC database, with store-and-forward when the database is down; no row lost across a database outage in the acceptance test ([Data logger](docs/configuration/data-logger.md)). |
| Sparkplug B | ✅ (compatibility check open) | Sparkplug B 3.0 edge node: NBIRTH/DBIRTH with metric aliases, DDATA on change, NDEATH as LWT, rebirth on request; passes the Eclipse Tahu compatibility checks; runs alongside or instead of the SubDevice JSON payload. |
| PLC writes (RFC 0002) | ✅ (live check on a real PLC open) | Modbus TCP and Logix writes through REST and the web UI, **compiled into every build and off by default** (D-420): a write needs the node switch, the device switch with its pinned identity, a `write` grant on the tag and a role the grant lists. Value range and step checks, interlocks, a rate limit, a kill switch, optional two-person confirmation, an append-only audit log. Documented in [PLC writes](docs/configuration/writes.md); the real-PLC check is [docs/plan/writes-live-check.md](docs/plan/writes-live-check.md). Open: other drivers, the redundancy fence, the OPC UA server and other interfaces as write paths. |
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
| Releases on PyPI and a container registry | 💡 | Tagged releases publish a wheel to PyPI and a multi-arch image (amd64, arm64) from CI, with a changelog. |
| Config UI import wizard | 💡 | Upload a KEPServerEX export in the web UI, review the import report, and confirm devices without editing YAML. |
| More KEPServerEX import coverage | 💡 | Advanced Tags, alarms and IoT Gateway agent settings are imported into their opencap equivalents once those exist. |
