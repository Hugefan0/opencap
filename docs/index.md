# OpenTag

**OpenTag** is an industrial connectivity server. It polls PLCs over their native protocols,
publishes one JSON message per device to an MQTT broker, and can serve the same values to SCADA
clients over OPC UA. A local outbox keeps messages while the broker is unreachable, so a broker
outage loses no data. It is a single program (`opentag-engine`) with a built-in web UI.

!!! note "Formerly opencap"
    OpenTag was called opencap, and every name changed with it: `opentag-engine`, `opentagd`, `/etc/opentag`,
    `OPENTAG_*`. To upgrade an opencap installation, see [Upgrading from opencap](install.md#upgrading-from-opencap).

- **Install and run:** unpack a tarball, or run the container image, or install the desktop app.
  No language runtime is needed.
- **Many protocols:** Modbus TCP and RTU, Allen-Bradley (Logix, PCCC, DF1), Siemens S7,
  Mitsubishi MELSEC MC, Omron FINS, DNP3, BACnet/IP, SNMP, IEC 60870-5-104, Beckhoff ADS and OPC UA, plus a
  built-in simulator for trying things out. See the [roadmap](roadmap.md) for what is built and what is next.
- **Checked before it runs:** `opentag-engine check` validates your configuration and prints each
  device's read plan and estimated cycle time before anything goes on the wire.
- **Operated from a browser:** the web UI shows channels, devices, tags and live values, and
  edits channels and devices.
- **PLC writes, off by default:** Modbus TCP, Modbus RTU, MELSEC MC, Siemens S7 and Logix tags can be written, only where every safety layer is switched on ([PLC writes](configuration/writes.md)).
- **Observable:** health endpoints, Prometheus metrics, an event log and an audit log of every
  configuration change.

![The OpenTag Project window with live values](assets/guide/27-device-tag-table.png)
*The web UI: channels, devices and tags on the left, live values on the right.*

## Where to start

| I want to... | Go to |
|---|---|
| see data flowing in five minutes, with no PLC | [User guide](user-guide.md) |
| install it on a server | [Install and run](install.md) |
| connect my PLC | [Drivers](drivers/index.md), then [Configuration](configuration/index.md) |
| point SCADA or a broker consumer at it | [MQTT and payload](northbound/index.md), [OPC UA server](northbound/opcua-server/index.md) |
| use the web UI | [Web UI guide](web-ui.md) |
| give people and scripts access, or replace a forgotten password | [User accounts](configuration/users.md) |
| move from KEPServerEX | [Import from KEPServerEX](import/index.md) |
| find out why something does not work | [Troubleshooting](commissioning/index.md) |
| see everything it can do | [Features](features.md) |
| build it from source | [Build from source](build.md) |
| see what is built and what is planned | [Roadmap](roadmap.md) |

## Status

This is version 3.1.0, an early release. Test it on a bench before you rely on it. The
[release notes](releases.md) list what changed and what is known to be limited.

OpenTag is open source under the Apache License 2.0:
[github.com/openscada-projects/OpenTag](https://github.com/openscada-projects/OpenTag).
