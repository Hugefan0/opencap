# Roadmap

What OpenTag does today, which drivers are built, and what comes next. The engineering version, with the
acceptance criterion of every item, is [ROADMAP.md](https://github.com/openscada-projects/OpenTag/blob/main/ROADMAP.md)
in the repository. Items are in no fixed order inside a stage.

Legend: ✅ built · 🚧 in progress · 📋 planned · 💡 later

Last brought up to date with `main` on 2026-12-28.

!!! warning "Early release (3.2.0)"
    Every driver below is tested against simulators and, where one exists, an independent implementation of the protocol.
    **No driver has been validated on field equipment yet.** Compare one `read` with a value you know from the PLC before you
    rely on the numbers. [`opentag-engine field-check`](commissioning/field-check.md) is the tool for that first run, and
    [Field validation](drivers/field-validation.md) records the results.

## Drivers that are built

Every driver reads. Writes exist for `modbus_tcp`, `modbus_rtu`, `ab_logix`, `melsec_mc`, `s7` and `simulator` only, and are off by default ([PLC writes](configuration/writes.md)). Every driver is part of the Rust engine and listed by
`opentag-engine drivers`.

| Driver | Protocol | Typical devices | Browse tags | Status |
|---|---|---|:-:|---|
| [`modbus_tcp`](drivers/modbus-tcp/index.md) | Modbus TCP | any Modbus TCP server or gateway | | ✅ tested against simulators |
| [`modbus_rtu`](drivers/modbus-rtu/index.md) | Modbus RTU, serial or over TCP | RTU devices, serial gateways | | ✅ tested against simulators; real RS-485 check open |
| [`ab_logix`](drivers/ab-logix/index.md) | EtherNet/IP, CIP symbolic tags | ControlLogix, CompactLogix, Micro800 | ✅ | ✅ tested against simulators |
| [`ab_pccc`](drivers/ab-pccc/index.md) | EtherNet/IP, PCCC | SLC 500, MicroLogix, PLC-5 | | ✅ tested against simulators |
| [`ab_df1`](drivers/ab-df1/index.md) | DF1 full duplex, serial | SLC 500, MicroLogix | | ✅ tested against simulators |
| [`s7`](drivers/s7/index.md) | S7comm (ISO-on-TCP) | S7-300, 400, 1200, 1500 | | ✅ simulator only, field-untested |
| [`melsec_mc`](drivers/melsec-mc/index.md) | MC protocol, 3E frame | MELSEC Q, L, iQ-R | | ✅ simulator only, field-untested |
| [`omron_fins`](drivers/omron-fins/index.md) | FINS over UDP or TCP | CS1, CJ1, CJ2 | | ✅ simulator only, field-untested |
| [`dnp3`](drivers/dnp3/index.md) | DNP3 master over TCP | RTUs, IEDs, relays, meters | ✅ | ✅ simulator and opendnp3; serial and UDP open |
| [`bacnet_ip`](drivers/bacnet-ip/index.md) | BACnet/IP (reads, COV) | building controllers, gateways | ✅ | ✅ simulator and a second BACnet stack |
| [`snmp`](drivers/snmp/index.md) | SNMP v1, v2c, v3 | switches, UPSs, meters, any SNMP agent | ✅ | ✅ simulator and net-snmp `snmpd`, `snmptrap`, `snmpinform`; v1/v2c traps and informs received (D-500); MIB files and v3 notifications open |
| [`iec104`](drivers/iec104/index.md) | IEC 60870-5-104 controlling station | RTUs, substation gateways, protection relays | ✅ | ✅ simulator and lib60870-C; no redundancy groups or TLS |
| [`ads`](drivers/ads/index.md) | Beckhoff ADS / TwinCAT | TwinCAT 2 and 3 PLCs, CX controllers | ✅ | ✅ simulator, pyads test server and ads-rs; notifications on change (`update_mode: subscribe`, D-497); not field-tested |
| [`enip`](drivers/enip/index.md) | EtherNet/IP generic: assembly instances and CIP attributes (read-only) | drives, I/O blocks, meters, any non-Logix EtherNet/IP device | ✅ | ✅ simulator only; not field-tested |
| [`opcua_client`](drivers/opcua-client/index.md) | OPC UA, polled reads or subscriptions | any OPC UA server | ✅ | ✅ simulator and an independent open62541 server (reads and subscriptions; secured sessions with Basic256Sha256 and the Aes policies against our own server and open62541); no real PLC or commercial server |
| [`simulator`](drivers/simulator/index.md) | none (computed values) | demos and testing | | ✅ built in |

That is **16 drivers**: 15 for real protocols and the simulator.

## Drivers that are planned

| Driver | What it will read | Status |
|---|---|---|
| EtherNet/IP generic (CIP explicit and assembly) | assembly instances and CIP attributes of non-Logix devices: drives, I/O blocks | ✅ built: the `enip` driver (D-519); field check open |
| OPC UA client subscriptions | the existing `opcua_client` driver with subscriptions instead of polled reads | ✅ built: `update_mode: subscribe` (D-461); field check open |
| OPC DA client (Windows) | classic OPC DA servers through COM, so DA-only data sources can migrate | 📋 |
| Field validation of the existing drivers | one real device per driver, starting with S7, MELSEC, FINS and OPC UA; the tool is [`opentag-engine field-check`](commissioning/field-check.md), the results go to [Field validation](drivers/field-validation.md) | 📋 |

## Features

| Area | Built | Planned |
|---|---|---|
| **Collecting** | polling engine with retries, backoff, auto-demotion and stale marking; scaling; `check`, `read`, `identity`, `browse`; config reload without a restart; delays, alternate addresses and channels that take turns for slow and shared links; polling on demand or as clients ask; a local source address per device; a reset action for totalizers | — |
| **Publishing** | MQTT QoS 1 with a store-and-forward outbox; retained status topics and last will; Sparkplug B and IoT Gateway JSON payloads; [output streams](configuration/streams.md) to MQTT, HTTP, files, SQL (PostgreSQL, MySQL/MariaDB, SQL Server), Kafka and NATS JetStream, shaped by a table of fields, templates, jq or JavaScript | Sparkplug B compatibility checks against Eclipse Tahu; copying a built-in output into a stream; inbound sources |
| **For SCADA** | OPC UA server with KEPServerEX-style NodeIds (off by default; clients write single tags where you allow it; array tags as arrays), limits, trust list and a settings page; the alarms as Alarms & Conditions events with `ConditionRefresh` (read-only); dynamic tags (a client can read an address the project does not list, off by default, read-only); Modbus TCP server, IEC 60870-5-104 server and DNP3 outstation (read-only); [connection recipes](scada/index.md) per SCADA product (not yet run against the products) | an OPC DA bridge on Windows ([RFC 0004](rfc/0004-opc-da-bridge.md), design only); acknowledging alarms from an OPC UA client |
| **Web UI** | Project tree, wizards, Quick Client, diagnostics, event log, alarms, data logger, OPC UA server page, trends, users, roles and access by station, settings, configuration history, renaming and moving, import, audit log, dark theme, desktop app | none open |
| **Data features** | derived tags with time-window aggregates (also on the hour, the day or the week, and over a restart) and a persisted totalizer; alarms (limit, digital, rate of change); data logger to CSV, SQLite, PostgreSQL and ODBC, with retention, condition triggers and run windows | KEPServerEX import of Advanced Tags, alarms and IoT Gateway agents |
| **Migration** | `import-kep` and the staged import in the UI, with a three-way merge for re-imports; Data Logger log groups are imported (disabled) | |
| **Operations** | [user accounts](configuration/users.md) with roles and access by station, health endpoints, Prometheus metrics, audit log with a hash chain, Linux archive, container image (amd64 and arm64), Windows service and MSI, deb and rpm packages (amd64); [redundancy](configuration/redundancy.md) with an active and a warm standby node (beta) | code signing; arm64 deb and rpm; mutual TLS between redundant nodes |
| **Writes** | PLC writes for Modbus TCP, Modbus RTU, MELSEC MC, Siemens S7 and Logix (REST and the web UI): off by default, allow-listed per tag, range-checked, confirmed, audited, with a kill switch ([PLC writes](configuration/writes.md)) | live check on a real PLC; writes for the other drivers (one per change, D-590); a fence between two nodes |

## What comes next

Taken from the engineering [ROADMAP.md](https://github.com/openscada-projects/OpenTag/blob/main/ROADMAP.md); no dates are
promised.

| Stage | Contents |
|---|---|
| **Next** | field checks of the built drivers; a run of the SCADA connection recipes against the real products; more KEPServerEX import coverage |
| **After that** | an OPC DA bridge and an OPC DA client on Windows; code signing; arm64 Linux packages |
| **Writes** | a live check on a real PLC; more drivers; the redundancy fence; always off by default |

Open an [issue](https://github.com/openscada-projects/OpenTag/issues) to ask for a driver or a feature.
