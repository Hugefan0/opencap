# The OpenTag engine (`engine/`)

The engine is the program of OpenTag: one binary, `opentag-engine`, written in Rust. It polls PLCs, meters and controllers,
keeps the last value of every tag with its quality, and passes the values on: MQTT (JSON or Sparkplug B), servers for SCADA
clients (OPC UA, Modbus TCP, IEC 60870-5-104, DNP3), a data logger, output streams, alarms. It also serves the HTTP API and
the web UI, which is compiled in.

This page is for somebody who opens this folder for the first time. How the parts depend on each other, where a new thing
goes and the rules the code is written by are in the [coding guidelines](../docs/architecture/coding-guidelines.md); the
design is in [docs/architecture](../docs/architecture/README.md) and [RFC 0001](../docs/rfc/0001-rust-engine.md).

- [Build and run](#build-and-run)
- [What it reads](#what-it-reads)
- [Health, API and secrets](#health-api-and-secrets)
- [PLC writes](#plc-writes)
- [The crates](#the-crates)
- [Cargo features](#cargo-features)
- [Add a driver](#add-a-driver)
- [Tests](#tests)
- [Benchmarks](#benchmarks)

## Build and run

Needed: Rust 1.85 or newer and a C compiler (SQLite and libplctag are compiled from C). Packages per system, Windows and the
container image: [Build from source](../docs/build.md).

```bash
cd engine
cargo build --release --locked
./target/release/opentag-engine check --config ../demo/config -v                 # validate, print the read plan
./target/release/opentag-engine read "Water Plant/Tank1" --config ../demo/config  # read one device once, no MQTT
cp -r ../demo/config my-demo                                         # the engine keeps the project in a database there
./target/release/opentag-engine run --config my-demo        # poll, publish, serve the API
```

`demo/config` has two simulated devices, so nothing else is needed. The web UI is then at <http://127.0.0.1:8080/ui/>.
Without an MQTT broker the messages wait in the outbox, `data/saf.sqlite` in the working directory.

`--config` (`-c`) is `config` when it is left out. The commands, with all their options in
`opentag-engine <command> --help`:

| Command | What it does |
|---|---|
| `check` | Loads the configuration without opening a connection; prints the read plan and the estimated cycle time. `-v` prints every block, `--site NAME` one channel |
| `run` | Polls, publishes and serves the API until it is stopped. `--site NAME` polls only that channel (repeatable) |
| `read "<channel>/<device>"` | Reads a device once and prints the values; exit code 3 when a tag is not good. `--tag NAME` prints one tag |
| `browse`, `identity` | What a device has in it (`--parent`, `--depth`, `--out`); its vendor, model and firmware, if the protocol tells |
| `discover` | Asks each address of a range who it is and lists the EtherNet/IP devices that answer; needs no project ([finding devices](../docs/configuration/discovery.md)) |
| `field-check` | The first check against a real device, with a report ([field check](../docs/commissioning/field-check.md)) |
| `init` | Writes an empty project into an empty folder |
| `import-kep`, `tags import`, `tags export`, `tags generate` | KEPServerEX projects and tag lists ([import](../docs/import/index.md)), tags from a template |
| `modbus-map generate` | A register map for the Modbus TCP server from the tags of the project |
| `drivers`, `info` | The drivers of this build (JSON); a summary for a support request, without addresses, host names or secrets |
| `healthcheck` | Exit code 0 when the API answers (the `HEALTHCHECK` of the container) |
| `audit-verify` | Checks the hash chain of the audit log |
| `user` | The accounts of this node: `add`, `password`, `role`, `disable`, `enable`, `remove`, `list` |
| `witness` | The third party of a redundant pair ([redundancy](../docs/configuration/redundancy.md)) |
| `service` | Windows only: install, uninstall and run as a service |

`SIGTERM` and `SIGINT` stop `run` cleanly: it says `offline` on MQTT and the outbox stays on disk. `SIGHUP`,
`POST /reload` and `POST /api/v1/reload` read the configuration again; only the channels that changed are restarted.
Logs are JSON lines on stdout. Under systemd `run` reports readiness and feeds the watchdog (`deploy/linux`,
[deployment](../docs/deployment.md)).

## What it reads

A configuration is two documents, kept in the database `opentag.db` of the configuration folder. Nobody edits that file: a change goes
through the web UI, the API or `opentag-engine config`, which check it and record who made it. `project.json` and `node.yaml` that lie in the
folder at the first start are moved into it and kept as `*.imported`
([where the configuration is kept](../docs/configuration/index.md#where-it-is-kept)).

| Document | What is in it |
|---|---|
| `project.json` | The project: channels, devices and tags, streams, derived tags, alarms, log groups. The pages of the web UI edit it |
| `node.yaml` | This node: MQTT broker, outbox, API, servers, connections of the streams and the logger, redundancy. Empty is all defaults. The page Settings |

Unknown keys are errors. A folder in the old layout (`poller.yaml`, `devices.json`, `devices_map.yaml`,
`overrides.yaml`) is refused with a message that names `init` (D-424). Every key is described in
[Configuration](../docs/configuration/index.md), the parameters and addresses of a driver on its page in
[Drivers](../docs/drivers/index.md), the JSON Schemas in [`schema/`](../schema/README.md).

## Health, API and secrets

| Address | Answer |
|---|---|
| `/health/live` | 200 while the process answers |
| `/health/ready` | 200 once the configuration is loaded, the north side is started and every enabled device has finished one cycle (or is demoted); until then 503 with the devices it waits for. It does not go back when a device fails later (D-075) |
| `/health` | How the node is, in detail |
| `/metrics` | Prometheus metrics |
| `/api/v1/...` | The API; its contract is [`api/openapi.json`](../api/openapi.json) |
| `/ui/` | The web UI |

The first four, `/api/v1/about` and the web UI's own files need nobody signed in. For everything else there are user accounts in
`users.json` next to the database ([RFC 0005](../docs/rfc/0005-user-accounts.md)). An account has a role: `viewer` reads, `operator`
may also acknowledge alarms and ask for a write, `admin` may do everything but switch PLC writes on for the node; you can make
roles of your own ([Roles](../docs/configuration/users.md#roles)). The first one is made in the web UI on this computer, with
`opentag-engine user add <name> --role admin`, or from `OPENTAG_ADMIN_PASSWORD`. Until then the API is read-only and answers only
requests to `localhost`; one that listens on the network answers the first four rows and nothing else, and goes on reading its PLCs.

```bash
curl -u anna http://localhost:8080/api/v1/channels   # a script; the web UI signs in with POST /api/v1/login
```

A configuration never holds a secret, only the **name** of the environment variable that does: `OPENTAG_MQTT_PASSWORD` for the
broker unless the settings name another. The first-time setup in the web UI writes it to `opentag.ui.env` in that folder, and
the logins of connections made in the web UI go there too; a variable that is set already wins. More: [the web UI](../docs/web-ui.md).

## PLC writes

The engine reads. A value reaches a PLC in one way only, and that way is closed until somebody opens it on purpose
([ADR-0008](../docs/adr/0008-read-only-by-default.md), design in [RFC 0002](../docs/rfc/0002-write-safety.md)):

- The write path is the Cargo feature `writes`. It is in every default build and **off at run time** (D-420). A write
  needs the switch of the node (`writes.enabled`), the switch of the device with its pinned identity, a `write` grant on
  the tag, a user whose role the grant lists, and a writable audit log. An admin makes the grant on the page
  Writes or its own API route (D-757), or it comes with a `project.json` that is taken in on the command line; no import or ordinary edit can make one.
- It is asked for over the REST API (the web UI uses that too). The drivers that can write are `modbus_tcp`, `modbus_rtu`,
  `ab_logix`, `melsec_mc` and `s7`, and `simulator` as the test double; one driver is opened at a time (D-590, `WRITE_DRIVERS` in
  `crates/opentag-core/src/config/grants.rs`).
- The `Driver` trait has no write method: a writer is a trait and a module of its own. Every server on the north side
  refuses writes and commands of its clients, and no crate in `north/` can reach a driver.

Tests hold all of this, among them `crates/opentag-core/tests/no_write_in_driver_trait.rs`, `no_grants_from_code.rs`
next to it, `crates/opentag-north/tests/no_write_path.rs` and the `tests/read_only.rs` that most drivers have. How to
switch a write on: [PLC writes](../docs/configuration/writes.md).

## The crates

### `crates/`: the engine and what several parts share

| Crate | What it is |
|---|---|
| [`opentag-core`](crates/opentag-core) | The configuration (models, loader, edits, KEPServerEX import), the table of the drivers, the tag store and its change bus (ADR-0005), the `Driver` trait, the worker of a channel (schedule, retries, demotion, scaling), health, metrics, system tags, the write pipeline |
| [`opentag-drivers`](crates/opentag-drivers) | The registry: one line for each driver crate, each behind a Cargo feature |
| [`opentag-north`](crates/opentag-north) | What every plugin of the north side needs: the plugin contract, the SQLite outbox, the MQTT link; and the MQTT publisher with its two JSON payloads |
| [`opentag-api`](crates/opentag-api) | The HTTP API and the files of the web UI. It sees the engine only through the trait `EngineView` |
| [`opentag-engine`](crates/opentag-engine) | The program: the commands, the runtime that puts the parts together, the redundant pair, the sinks of the streams, the Windows service |
| [`opentag-serial`](crates/opentag-serial) | Serial lines and what stands in for them (TCP gateways, RFC 2217), and one line shared by several devices; used by `modbus_rtu` and `ab_df1` |
| [`opentag-bacnet`](crates/opentag-bacnet) | BACnet/IP codec, no I/O (ADR-0016) |
| [`opentag-dnp3`](crates/opentag-dnp3) | DNP3 codec for a master and an outstation, no I/O (ADR-0015) |
| [`opentag-tls`](crates/opentag-tls) | TLS with a certificate on both sides, from three files; for the IEC 104 driver and server (D-772) |
| [`opentag-iec104`](crates/opentag-iec104) | IEC 60870-5-104 codec for a controlling and a controlled station, no I/O (ADR-0017) |
| [`opentag-plctag-sys`](crates/opentag-plctag-sys) | The binding to the C library libplctag (`vendor/libplctag`), only its functions that read (D-121) |
| [`opentag-ab-server`](crates/opentag-ab-server) | Tests only: libplctag's PLC simulator `ab_server`, and the tests that run against it |
| [`opentag-conformance`](crates/opentag-conformance) | Tests only: loads the shared vectors of [`tests/conformance`](../tests/conformance/README.md) and compares |
| [`opentag-shared`](crates/opentag-shared) | What the desktop app uses too: files written as a whole, locks, logs, an engine that another program starts and stops |
| [`opentag-testkit`](crates/opentag-testkit) | Tests only: simulated devices, a TCP proxy that counts what is on the wire, a small MQTT broker, waiting without a sleep, guards that read the sources |

### `drivers/`: one protocol towards devices each

The package of `drivers/<name>` is `opentag-driver-<name>` with dashes. Every driver has a `catalogue.json` with its
parameters, from which the web UI makes the form. Addresses, parameters and limits are on the linked pages.

| Crate | Protocol |
|---|---|
| [`modbus_tcp`](../docs/drivers/modbus-tcp/index.md) | Modbus TCP. Its planner and decoder serve `modbus_rtu` as well |
| [`modbus_rtu`](../docs/drivers/modbus-rtu/index.md) | Modbus RTU on a serial line or over TCP |
| [`ab_logix`](../docs/drivers/ab-logix/index.md) | Allen-Bradley ControlLogix, CompactLogix and Micro800 tags over EtherNet/IP; native CIP client |
| [`ab_pccc_eip`](../docs/drivers/ab-pccc/index.md) | The driver `ab_pccc`: SLC 500, MicroLogix and PLC-5 over EtherNet/IP, through libplctag (D-121) |
| [`ab_df1`](../docs/drivers/ab-df1/index.md) | The same controllers over DF1 full duplex on a serial line or a gateway (D-120) |
| `ab_pccc` | Not a driver: addresses, planner and decoder shared by the two above; no I/O |
| [`s7`](../docs/drivers/s7/index.md) | Siemens S7-300, 400, 1200 and 1500 over ISO-on-TCP; native S7comm client |
| [`melsec_mc`](../docs/drivers/melsec-mc/index.md) | Mitsubishi MELSEC, MC protocol 3E frame over TCP or UDP |
| [`omron_fins`](../docs/drivers/omron-fins/index.md) | Omron CS1, CJ1 and CJ2, FINS over UDP or TCP |
| [`ads`](../docs/drivers/ads/index.md) | Beckhoff TwinCAT, ADS over TCP: polled or by notification (ADR-0020) |
| [`enip`](../docs/drivers/enip/index.md) | Any EtherNet/IP device: assemblies and attributes by explicit messages (ADR-0022) |
| [`opcua_client`](../docs/drivers/opcua-client/index.md) | OPC UA servers: polled or by subscription (D-124, D-461) |
| [`bacnet_ip`](../docs/drivers/bacnet-ip/index.md) | BACnet/IP over `opentag-bacnet`: polled or change of value |
| [`dnp3`](../docs/drivers/dnp3/index.md) | DNP3 outstations over TCP, over `opentag-dnp3` |
| [`iec104`](../docs/drivers/iec104/index.md) | IEC 60870-5-104 stations, over `opentag-iec104` |
| [`snmp`](../docs/drivers/snmp/index.md) | SNMP v1, v2c and v3 agents (ADR-0019) |
| [`simulator`](../docs/drivers/simulator/index.md) | Computed values, no network: demos, tests, load (D-071) |

### `north/`: one way for values to leave each

None of them is built with a driver.

| Crate | What it is |
|---|---|
| [`opcua`](../docs/northbound/opcua-server/index.md) (`opentag-north-opcua`) | OPC UA server: the tags under KEPServerEX style node ids, alarms as events (D-123) |
| [`modbus`](../docs/northbound/modbus-server.md) (`opentag-north-modbus`) | Modbus TCP server with a configured register map |
| [`iec104`](../docs/northbound/iec104-server.md) (`opentag-north-iec104`) | IEC 60870-5-104 controlled station (D-530 to D-533) |
| [`dnp3`](../docs/northbound/dnp3-outstation.md) (`opentag-north-dnp3`) | DNP3 outstation (D-540 to D-545) |
| [`sparkplug`](../docs/spec/payload-sparkplug.md) (`opentag-north-sparkplug`) | Sparkplug B 3.0 edge node; its types are made at build time from [`proto/third_party`](../proto/third_party/README.md) |
| [`streams`](../docs/configuration/streams.md) (`opentag-streams`) | The output streams (RFC 0006: what is taken, when, in which shape) and the [derived tags](../docs/spec/derived-tags.md). It makes the messages and sends none: the sinks (MQTT, HTTP, file, SQL, Kafka, NATS) are in `crates/opentag-engine/src/streams` |
| [`datalogger`](../docs/configuration/data-logger.md) (`opentag-datalogger`) | Log groups to CSV, SQLite, PostgreSQL or ODBC |
| [`alarms`](../docs/configuration/alarms.md) (`opentag-alarms`) | The state of every alarm and its history |

### The other folders

| Folder | What it is |
|---|---|
| `ui/` | The web UI: plain JavaScript without a build step, compiled into the program. `ui-vendor/` builds its script editor |
| `vendor/` | libplctag as it is compiled in, an empty list of root certificates in place of `webpki-roots` (D-602), and `async-opcua-crypto` with two functions more (D-802) |
| `peers/bacnet/` | A workspace of its own: the BACnet driver against a second implementation, tests only (D-301) |
| `spikes/`, `ui-spike/` | Experiments behind a decision. Not part of the engine |

## Cargo features

Features of `opentag-engine` ([its `Cargo.toml`](crates/opentag-engine/Cargo.toml)):

| Feature | Default | What it compiles in |
|---|---|---|
| `driver-<name>`, with dashes: `driver-modbus-tcp`, `driver-s7`, ... | all 16 | One driver. `driver-ab-pccc` is the crate `drivers/ab_pccc_eip` |
| `writes` | yes | The [write path](#plc-writes), off until it is configured |
| `logger-odbc` | no | The ODBC destination of the data logger. Needs the headers of unixODBC to build, and the library and a driver to run |

```bash
cargo build --release --locked -p opentag-engine --no-default-features --features driver-modbus-tcp   # one driver, no writes
```

A build without a driver still knows its name: `check` says that it is not compiled in, and its devices are not polled.

## Add a driver

The steps are in [CONTRIBUTING.md, "How to add a driver"](../CONTRIBUTING.md#how-to-add-a-driver). For a server, a sink,
a route or anything else see the table
["Where to add what"](../docs/architecture/coding-guidelines.md#2-where-to-add-what).

## Tests

What CI runs for every change of the engine:

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo deny check licenses bans sources        # licences (ADR-0007); needs cargo-deny
```

The write path must also stay out of a build that does not want it, so CI tests these packages by themselves, without the
feature `writes`, and builds an engine with one driver:

```bash
cargo test --locked -p opentag-core -p opentag-api -p opentag-driver-simulator -p opentag-driver-modbus-tcp \
  -p opentag-driver-modbus-rtu -p opentag-driver-melsec-mc -p opentag-driver-ab-logix -p opentag-driver-s7
cargo build --locked -p opentag-engine --no-default-features --features driver-simulator
```

`cargo test` needs no network and no other program: the devices are simulated in the test process or beside it. The
parsers, planners and decoders are also held to the shared [conformance vectors](../tests/conformance/README.md), which
are the contract for exact results and error texts (`cargo test -p opentag-conformance`, and the `vectors.rs` or
`conformance.rs` of a crate). The web UI has browser tests against a real engine in `tests/ui`
([`run_all.sh`](../tests/ui/run_all.sh)); what a person would try there is a list that runs by itself,
[`checklist.yaml`](../tests/ui/checklist.yaml).

**Tests that need a server** are `#[ignore]`d. Run them by name with `-- --ignored`:

| Needs | Tests | Where it is found |
|---|---|---|
| Mosquitto | `-p opentag-engine --test mqtt_outbox_e2e`, `sparkplug_outbox_e2e`, `redundancy_mqtt_e2e` | `mosquitto` on the `PATH`, or `OPENTAG_TEST_MOSQUITTO` |
| PostgreSQL | `-p opentag-datalogger --test postgres`; `-p opentag-engine --test logger_pg_e2e`, `streams_pg_e2e` | the installed server programs, or `OPENTAG_TEST_PG_*` |
| PostgreSQL and psqlodbc | `-p opentag-datalogger --features odbc --test odbc_pg` | the same |
| SQL Server | `-p opentag-engine --test streams_mssql_e2e` | `OPENTAG_TEST_MSSQL_*` |
| MySQL or MariaDB | `-p opentag-engine --test streams_mysql_e2e` | `OPENTAG_TEST_MYSQL_*`; with TLS `tests/scada/mariadb-tls-server.sh` |
| opendnp3 | `-p opentag-driver-dnp3 --test opendnp3_peer`; `-p opentag-north-dnp3 --test opendnp3_master` | built by the `build.sh` next to the test; `OPENTAG_DNP3_PEER`, `OPENTAG_DNP3_MASTER` |

**Tests against somebody else's implementation** that is not on the machine say so on stderr and pass. This holds for
Kafka and NATS (`streams_kafka_e2e`, `streams_nats_e2e`), lib60870 (IEC 104), pyads and ads-client (ADS), pycomm3
(Logix), open62541 and Milo (OPC UA) and net-snmp. A passing run is therefore no proof that they ran: `--nocapture`
shows it, and in CI a variable (`OPENTAG_REQUIRE_...`, `OPENTAG_TEST_REQUIRE_BROKERS`) makes a missing one a failure.
The first lines of each test file say what it needs. Which workflow runs what: [docs/ci.md](../docs/ci.md).

## Benchmarks

Measurements, not checks; the results are in [Scale and reliability](../docs/architecture/04-scale-reliability.md),
section 4.1.

```bash
cargo bench -p opentag-core --bench store          # tag store and change bus, single operations (Criterion)
cargo bench -p opentag-core --bench store_load     # 250,000 tags, 8 writers, 4 subscribers, one of them slow
cargo test --release -p opentag-north-opcua --test bench -- --ignored --nocapture     # OPC UA server under load
cargo test --release -p opentag-north-opcua --test scale -- --ignored --nocapture     # OPC UA server with 100,000 tags
```

`OPENTAG_BENCH_SECONDS` sets how long `store_load` runs per scenario (10 by default).
