# Features

Everything OpenTag 3.2.0 does today, grouped by what you want to do. Each section links to the page that explains it.
What is planned is on the [roadmap](roadmap.md).

!!! warning "Early release"
    Every driver is tested against simulators and, where one exists, an independent implementation of the protocol.
    No driver has been validated on field equipment yet. Run [`opentag-engine field-check`](commissioning/field-check.md)
    against your device before you rely on the numbers.

## Collect

| Feature | What it does | Page |
|---|---|---|
| **16 drivers** | Modbus TCP and RTU, Allen-Bradley Logix, PCCC and DF1, Siemens S7, Mitsubishi MC, Omron FINS, DNP3, BACnet/IP, SNMP, IEC 60870-5-104, Beckhoff ADS, generic EtherNet/IP, OPC UA client and a built-in simulator | [Drivers](drivers/index.md) |
| **Polling engine** | One request on the wire per channel, retries with backoff, automatic demotion of a failing device, stale marking, scaling | [Configuration](configuration/index.md) |
| **Push updates** | Subscriptions for OPC UA client, BACnet COV, DNP3 events, ADS notifications and SNMP traps and informs | [Drivers](drivers/index.md) |
| **Data types** | Integers, floats, strings, BCD, dates and one- and two-dimensional arrays | [Configuration](configuration/index.md) |
| **Tag groups** | Group tags under a device, with an `enabled` switch and their own scan rate | [Configuration](configuration/index.md) |
| **Browse** | List the tags of a device (Logix, OPC UA, DNP3, BACnet, SNMP, ADS, IEC 104) and generate tags from them | [Web UI guide](web-ui.md) |
| **Derived tags** | Tags computed from other tags: arithmetic, min, max, average, bit extraction, conditions, time-window aggregates, totalizers that survive a restart. Quality carries through | [Configuration](configuration/index.md) |
| **System tags** | Health and statistics of the node, channels and devices as ordinary tags under `_System` | [System tags](system-tags.md) |

## Check before it runs

| Feature | What it does | Page |
|---|---|---|
| **`check`** | Validates the configuration and prints each device's read plan and estimated cycle time without opening a socket | [Install and run](install.md) |
| **`read`, `identity`, `drivers`, `info`** | Read one device once, ask it who it is, list the drivers in the build | [Troubleshooting](commissioning/index.md) |
| **`discover`** | Asks each address of a range who it is, slowly and without a broadcast, and lists the EtherNet/IP devices that answer. The [web UI](web-ui.md) and the API have the same search for an administrator, and the web UI adds the devices that you pick | [Finding devices](configuration/discovery.md) |
| **`field-check`** | A read-only first check of a driver against a real device, with Markdown and JSON reports | [Field check](commissioning/field-check.md) |

## Publish

| Feature | What it does | Page |
|---|---|---|
| **MQTT, QoS 1** | One JSON message per device, retained status topics and a last-will message | [MQTT and payload](northbound/index.md) |
| **Store and forward** | A local outbox keeps messages while the broker is away and deletes them only after the broker acknowledges. Each outbox has a disk reserve, a degraded mode, and pause, resume and purge for an admin | [MQTT and payload](northbound/index.md) |
| **Sparkplug B and IoT Gateway JSON** | Alternative payload formats | [IoT Gateway JSON](northbound/payload-iotgw-json.md) |
| **Output streams** | Several streams to MQTT brokers, HTTP services, databases, Kafka, NATS and rotating files. Each selects tags, picks its trigger, shapes the message with a table of fields, a template, a jq program or JavaScript and delivers through its own outbox, with dead letters, pause and a test message | [Output streams](configuration/streams.md) |
| **OPC UA server** | Serves the same values to SCADA and HMI clients with KEPServerEX-style NodeIds. Off by default, read-only unless you [let clients write](configuration/writes.md#7-writing-over-opc-ua) single tags, with limits and a trusted-clients list | [OPC UA server](northbound/opcua-server/index.md) |

## Alarms and logging

| Feature | What it does | Page |
|---|---|---|
| **Alarms** | Limit (HI, HIHI, LO, LOLO with deadband and delay), digital and rate-of-change alarms per tag. State and acknowledgement survive a restart; events go to MQTT and the event log | [Alarms](configuration/alarms.md) |
| **Data logger** | Log tags on an interval or on change to CSV, SQLite, PostgreSQL or any ODBC database. No row is lost while the database is down | [Data logger](configuration/data-logger.md) |

## Write to a PLC (off by default)

| Feature | What it does | Page |
|---|---|---|
| **PLC writes** | Modbus TCP, Modbus RTU, MELSEC MC, Siemens S7 and Logix tags can be written through REST and the web UI. A write needs the node switch, the device switch with its pinned identity, a `write` grant on the tag and a role the grant lists. Range and step checks, interlocks, a rate limit, optional two-person confirmation, a kill switch and an append-only audit log | [PLC writes](configuration/writes.md) |

Writes are compiled into every build and do nothing until you switch every layer on. They have only been tested against
simulators; run the live check before you use them on a real PLC.

## Operate

| Feature | What it does | Page |
|---|---|---|
| **Web UI** | Project tree, wizards, tag editor, Quick Client, diagnostics, event log, alarms, data logger, trends, streams, OPC UA server page, import, audit log, dark theme | [Web UI guide](web-ui.md) |
| **First login** | A fresh node asks for the first admin's user name and password, and for the MQTT broker, in the browser | [User accounts](configuration/users.md#the-first-account) |
| **User accounts** | People and scripts sign in with a name and a password. Three built-in roles (viewer, operator, admin) and your own, made of twelve permissions; or Read, Write and Edit for some stations only; managed in the web UI, over the API or with `opentag-engine user` and `role` | [User accounts](configuration/users.md) |
| **REST API** | The same API the UI uses, with `If-Match` revisions on every write | [API reference](api/index.md) |
| **Health and metrics** | `/health`, `/health/ready`, `/health/live` and Prometheus `/metrics` | [Install and run](install.md) |
| **Audit and event logs** | A hash-chained audit log of every configuration change and an event log of the node | [Web UI guide](web-ui.md) |
| **Reload** | A changed config restarts only the channels that changed; a bad config keeps the old one running | [Configuration](configuration/index.md) |
| **Revisions** | Every change is a version in the database of the node, with who made it. The page History shows the differences and goes back to any of the last 500 | [Configuration](configuration/index.md) |

## Install and run

| Feature | What it does | Page |
|---|---|---|
| **One binary** | `opentag-engine` for Linux and Windows with the web UI built in; no language runtime | [Install and run](install.md) |
| **Windows service and MSI** | Installs the service as LocalService with restricted ACLs and a Start menu entry | [Install on Windows](install-windows.md) |
| **Container image** | `ghcr.io/openscada-projects/opentag` | [Install and run](install.md) |
| **Desktop app** | A native window with connection profiles for local and remote engines, tray icon and start at login | [Web UI guide](web-ui.md#desktop-app) |
| **Build from source** | A plain `cargo build`, with drivers you can leave out | [Build from source](build.md) |

## Migrate

| Feature | What it does | Page |
|---|---|---|
| **KEPServerEX import** | `import-kep` turns an export into a project and a review report; importing again merges three ways and keeps your edits. Credentials are never copied and no write grant is created | [Import](import/index.md) |
