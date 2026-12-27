# 2. High-level design

## 2.1 Components

One engine process per node (`opentag-engine`; the Linux service is called `opentagd`). Everything runs in it: the
drivers, the processing and the north side are crates compiled into one binary. Other processes are optional: the desktop
app and the witness of a redundant pair.

```mermaid
flowchart LR
  subgraph clients[Clients]
    UI[Web UI<br/>static SPA]
    DESK[Desktop app<br/>Tauri]
    CLI[CLI]
  end

  subgraph engine[opentag-engine process]
    API[Admin + config API<br/>HTTP/JSON + WebSocket<br/>auth, audit log]
    CFG[Configuration<br/>project and node files, validation,<br/>revision, diff reload]
    REG[Address space<br/>tag registry, ids, block plans]
    SCHED[Scheduler<br/>one worker per channel]
    DRV[Drivers<br/>one crate per protocol]
    STORE[(Tag store<br/>current values)]
    BUS{{Change-event bus}}
    PROC[Processing<br/>derived tags,<br/>system tags]
    WR[Write pipeline<br/>off by default]
    subgraph north[North agents]
      MQTT[MQTT publisher<br/>SubDevice JSON, IoT GW JSON]
      SPB[Sparkplug B]
      UA[OPC UA server]
      SRV[Modbus TCP server,<br/>DNP3 outstation,<br/>IEC 104 server]
      STR[Output streams<br/>MQTT, HTTP, file, SQL, Kafka, NATS]
      ALM[Alarms]
      LOG[Data logger]
    end
    OUTBOX[(Outboxes<br/>SQLite, one per durable agent)]
    OBS[Metrics, logs, event log]
  end

  PEER[Peer node and witness<br/>of a redundant pair]
  PLC[(PLCs and field devices)]
  SCADA[(SCADA, historians,<br/>MQTT brokers, databases)]

  UI & DESK & CLI --> API
  API --> CFG --> REG --> SCHED
  SCHED --> DRV --> PLC
  API --> WR --> SCHED
  DRV --> STORE --> BUS
  BUS --> PROC --> STORE
  BUS --> MQTT & SPB & UA & SRV & STR & ALM & LOG
  ALM --> UA
  MQTT & SPB & STR & LOG --> OUTBOX
  MQTT & SPB & UA & SRV & STR & LOG --> SCADA
  API --> STORE
  engine <-.-> PEER
  engine -.-> OBS
```

| Component | Responsibility | Where (from `engine/`; `api/` and `desktop/` are at the root) |
|---|---|---|
| Configuration | Load, validate, diff, persist whole or not at all, with every version; the project (`project.json`) and the node (`node.yaml`); edits and imports | `crates/opentag-core/src/config/` |
| Address space / registry | Canonical tag paths, internal ids, rate groups, block plans | `crates/opentag-core/src/registry.rs` |
| Scheduler + channel workers | Rate groups, one request on the wire per channel, retries, backoff, demotion, stale | `crates/opentag-core/src/scheduler.rs`, `worker.rs` |
| Drivers | Protocol: pure `plan()`, one-attempt `read()`, `connect/close/identity/browse`, subscriptions | `drivers/<name>` crates behind `driver-<name>` features, listed by `crates/opentag-drivers` (#67); what the engine knows about a driver without building one: `crates/opentag-core/src/config/drivers.rs` |
| Tag store and change-event bus | Current value, quality and timestamps of every tag; device-batch change events to every consumer, south never blocks on north | `crates/opentag-core/src/store.rs` ([ADR-0005](../adr/0005-north-plugins-tag-store-event-bus.md)) |
| Processing | Derived tags and system tags, written back as virtual devices | `north/streams/src/derived/`, `crates/opentag-engine/src/runtime/derived.rs`; `crates/opentag-core/src/system_tags.rs`, `crates/opentag-engine/src/systags.rs` |
| Write pipeline | The only way to a PLC write ([RFC 0002](../rfc/0002-write-safety.md)), behind the cargo feature `writes` | `crates/opentag-core/src/writes.rs`, `writes/` |
| North agents | Publish/serve values to SCADA and IT systems; alarms and data logger | one crate per protocol in `north/`; the contract, the MQTT link and publisher, and the outbox in `crates/opentag-north`; how each is started in `crates/opentag-engine/src/runtime/` |
| Outbox | Durable queue per agent that must not lose data | `crates/opentag-north/src/saf.rs` (D-016, [ADR-0011](../adr/0011-store-and-forward-outbox-per-agent.md)) |
| Admin + config API | Status, values, demand read, reload, config CRUD, live feed, auth, audit | `crates/opentag-api` (axum); contract `api/openapi.json` |
| Web UI | Configuration, Quick Client, diagnostics | `ui/`, embedded in the binary and served by the engine |
| Redundancy | Pair of nodes with a lease, copy of the project and of the alarm state | `crates/opentag-engine/src/redundancy/` ([RFC 0003](../rfc/0003-redundancy.md)) |
| Desktop app | Web UI in a native shell, local engine as sidecar, connect to remote nodes | `desktop/` (Tauri 2, [ADR-0010](../adr/0010-one-ui-web-and-tauri.md)) |
| OPC DA bridge | Windows COM server exposing the address space as OPC DA | not built: a draft, [RFC 0004](../rfc/0004-opc-da-bridge.md) ([ADR-0009](../adr/0009-scada-connectivity-strategy.md)) |

An out-of-process plugin host (gRPC, [ADR-0004](../adr/0004-driver-contract-and-plugin-model.md)) existed only for the drivers
of the former Python engine and was removed with it (D-170).

## 2.2 Data flow

```mermaid
sequenceDiagram
  participant CFG as Config manager
  participant REG as Registry
  participant W as Channel worker
  participant D as Driver
  participant S as Tag store
  participant B as Event bus
  participant N as North plugin
  CFG->>REG: validated project (revision r)
  REG->>D: plan(tags) (pure)
  D-->>REG: blocks + invalid tags (bad_config)
  loop every rate-group slot
    W->>D: read(block) under the channel wire lock
    D-->>W: values or DriverError (Comm, ConnectionLost, BlockConfig)
    W->>W: retries, scaling, quality, demotion
    W->>S: update(device, batch)
    S->>B: ChangeBatch(device, version, changed tags)
  end
  B-->>N: batch (or "lagged": resync from snapshot)
  N->>S: snapshot(device) when it needs the full state
  N-->>N: payload / OPC UA notification / register image
```

1. **Configure.** The loader reads `project.json` and `node.yaml` into the models, which refuse unknown keys and check
   every rule, resolves secrets (they hold environment variable names only), and hands an immutable revision to the
   registry.
2. **Plan.** The registry calls each driver's pure `plan()`. Unusable tags become
   `bad_config` once and never reach the wire (D-001).
3. **Poll.** One worker per channel runs the rate groups. Each request takes the channel's
   FIFO wire lock (D-015). Retries, reconnect backoff (1 s → 60 s), demotion and stale
   marking are the worker's job, never the driver's.
4. **Store.** Results are scaled, given a quality and written to the tag store as one batch
   per cycle of the rate group. The store bumps the device version.
5. **Notify.** The store emits one change event per batch. Consumers that fall behind are
   told they lagged and resynchronise from a snapshot; the scan loop never waits for them.
6. **Process.** Derived tags and system tags consume events and write their own outputs back to the store as virtual
   devices. Alarms consume events too and keep their state and history in a file of their own.
7. **Publish/serve.** North plugins turn events and snapshots into MQTT payloads, Sparkplug
   metrics, OPC UA data-change notifications, Modbus register images, database rows.
   Agents that must not lose data write to their own outbox first (D-016).

## 2.3 API contracts

| Contract | Where it is defined | Consumers | Versioning |
|---|---|---|---|
| Driver contract (plan/connect/read/close/identity/browse/subscribe, error taxonomy) | the trait `Driver` in `engine/crates/opentag-core/src/driver.rs`; [03 §3.3](03-deep-dive.md#33-driver-contract) | core, every driver | trait changes need an ADR |
| North plugin contract | [03 §3.5](03-deep-dive.md#35-north-plugin-contract) | all north agents | ADR |
| Config schema (project, node settings) | the Rust models in `engine/crates/opentag-core/src/config/`, and the JSON Schema in `schema/`, edited by hand with them and held to them by `opentag-core/tests/schema_drift.rs` (D-157, [ADR-0003](../adr/0003-shared-config-schema.md)) | importer, loader, config API, UI forms, editors | `version` of each schema file; additive changes are minor; breaking changes bump `version` and ship a migration |
| Admin + config REST API | `api/openapi.json`, edited by hand with the code and drift-tested (`opentag-api/tests/api/openapi_drift.rs`) | UI, desktop, CLI, your own tools | `/api/v1/…`; additive only within v1. The older routes without the prefix (`/channels`, `/devices/…`, `/reload`) stay |
| Payload formats (SubDevice JSON, IoT Gateway JSON, Sparkplug B) | `docs/spec/payload-iotgw-json.md`, `docs/spec/payload-sparkplug.md`; SubDevice JSON in `opentag-north/src/payload.rs`; the exact bytes in `tests/conformance/payload/` | MQTT consumers | format name in config |
| External tag path | `Channel.Device[.Group…].Tag`, KEPServerEX-compatible; OPC UA `ns=<idx>;s=<path>` ([ADR-0009](../adr/0009-scada-connectivity-strategy.md)) | every north server, UI, API | fixed |
| Quality and timestamps | [ADR-0006](../adr/0006-quality-and-timestamps.md) mapping table | every north server | ADR |

## 2.4 Storage

| Data | Store | Why |
|---|---|---|
| Project (channels, devices, tags, derived tags, alarms, streams, logger groups) | `opentag.db` (SQLite) in the config directory, each device a row of its own, with the last 500 versions; `scripts/` beside it | An edit of a large project writes little, history and undo, no database server on an edge box; exported as `project.json` for Git; see [ADR-0024](../adr/0024-configuration-database.md) |
| Node settings (bind addresses, brokers and servers, paths, instance name, names of secret env vars) | The same database | Differ per node of a redundant pair; the project does not |
| Secrets | Environment variables or files named by the configuration; `opentag.ui.env` (mode 0600) for what the web UI and the API set (`opentag_core::secrets` knows both) | Never in `node.yaml`, `project.json`, logs, payloads, the repo |
| Current values | In memory (tag store) | Rebuilt by polling after a restart; stale until the first good read |
| Outboxes | One SQLite file (WAL) per durable agent | Ordered, crash-safe, survives restarts (D-016) |
| Audit log | Append-only JSON Lines with a hash chain and size-based rotation (`data/audit.jsonl`) | Simple, greppable; an edited or removed line is found |
| Event log | The last 5,000 log lines in memory (`GET /api/v1/events`); the lines themselves go to the log of the platform | The platform rotates and ships logs |
| Logged values (FR-6) | SQLite, CSV, PostgreSQL or ODBC destinations of the data logger | Embedded; external databases for scale |
| Alarm state and history | SQLite, next to the outbox | An acknowledgement survives a restart |
| OPC UA PKI | the directory `opcua_server.pki_dir` (`trusted/`, `rejected/`, `users/`, the server's own certificate) | Standard OPC UA layout, manageable from the UI |

## 2.5 Deployment views

| View | Shape |
|---|---|
| Edge box (Linux) | the systemd service `opentagd`, MQTT/Sparkplug to a central broker over VPN, OPC UA for a local HMI |
| Windows server next to SCADA | the Windows service `opentag-engine`, OPC UA to the SCADA on the same host |
| Container | Docker image (multi-arch), config and data volumes |
| Desktop all-in-one | Tauri app with the engine as a sidecar: configure, test with the Quick Client |
| Redundant pair | Two nodes, one active, and a witness; the standby does not poll ([ADR-0012](../adr/0012-redundancy-warm-standby.md), [Redundancy](../configuration/redundancy.md)) |
| Large site | Several nodes, each owning a disjoint set of channels; the desktop app manages them all |
