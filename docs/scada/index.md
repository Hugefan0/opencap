# Connecting a SCADA to OpenTag

These pages say how to point an existing SCADA, historian or HMI at OpenTag instead of KEPServerEX. Strategy and the full
matrix: [ADR-0009](https://github.com/openscada-projects/OpenTag/blob/main/docs/adr/0009-scada-connectivity-strategy.md) and the
[compatibility matrix](https://github.com/openscada-projects/OpenTag/blob/main/docs/architecture/scada-compatibility.md).

!!! warning "What has and has not been checked"
    **Nobody has run these recipes against the commercial products.** They were written from the product's published
    behaviour and from what OpenTag's servers do (checked by tests with open-source clients: see "Level L1" below). A menu
    name or a setting may differ in your version. Run the [L2 checklist](l2-checklist.md) against your product and report
    what differs; each page has a "Verified" line that stays *not verified* until someone has done it.

## Which path to use

| Your SCADA speaks | Use | Page |
|---|---|---|
| OPC UA client | OpenTag [OPC UA server](../northbound/opcua-server/index.md) (read-only unless you let it write) | [Ignition](ignition.md), [WinCC](wincc.md), [AVEVA](aveva.md), [iFIX and CIMPLICITY](ge.md), [FactoryTalk](factorytalk.md), [PI](pi.md), [VTScada and zenon](vtscada-zenon.md) |
| DNP3 master | OpenTag [DNP3 outstation](../northbound/dnp3-outstation.md) | [Geo SCADA and other DNP3 masters](dnp3-iec104.md) |
| IEC 60870-5-104 master | OpenTag [IEC 104 server](../northbound/iec104-server.md) | [Geo SCADA and other DNP3 masters](dnp3-iec104.md) |
| Modbus TCP master | OpenTag [Modbus TCP server](../northbound/modbus-server.md) | any |
| MQTT or Sparkplug B | [MQTT outputs](../northbound/index.md) | [Ignition](ignition.md) |
| OPC DA only (FactoryTalk View, older iFIX and WinCC) | **not built**: [RFC 0004](https://github.com/openscada-projects/OpenTag/blob/main/docs/rfc/0004-opc-da-bridge.md) is the design | [FactoryTalk](factorytalk.md) |
| SuiteLink, FastDDE, iFIX native | **not offered**, closed protocols (ADR-0009 §5) | [AVEVA](aveva.md) |

## What stays the same when you leave KEPServerEX

- **Tag paths.** A tag is `Channel.Device[.Group].Tag`. The OPC UA NodeId is `ns=2;s=Channel.Device.Tag`, the same form
  KEPServerEX uses, so a project that references KEPServerEX NodeIds needs only a new endpoint. If your client resolves the
  namespace by URI, set `namespace_uri: KEPServerEX` in `opcua_server` (the configured URI is always index 2).
- **Quality.** OpenTag's qualities map to OPC UA status codes (`engine/north/opcua/src/values.rs`): good is `Good`; a stale tag that still has a value is `UncertainLastUsableValue`; a failed read is `BadCommunicationError`, a bad configuration `BadConfigurationError`, an undecodable value `BadDataEncodingInvalid`.
- **Import.** `opentag-engine import-kep` brings the channels, devices and tags over, so the paths are the ones you had
  ([import guide](../import/index.md)).

## What changes

- OpenTag serves values **read-only** until you say otherwise (ADR-0008). A SCADA that writes setpoints through KEPServerEX can
  [write them over OPC UA](../configuration/writes.md#7-writing-over-opc-ua) once each of those tags is made writable. Tags that were Read/Write in KEPServerEX do not become writable
  by the import. This has not been tried with any of the SCADA products yet.
- The `_System` diagnostic nodes per device are not served over OPC UA yet; the same values are
  [system tags](../system-tags.md) and `/metrics`.
- Security is **on by default**: a remote client needs a secure policy and a trusted certificate; see below.

## Connection settings that apply to every OPC UA client

1. In `node.yaml` enable the server with a non-loopback endpoint, a secure policy and a `pki_dir`:

    ```yaml
    opcua_server:
      enabled: true
      endpoint: opc.tcp://0.0.0.0:4840/opentag
      security_policies: [Basic256Sha256_SignAndEncrypt]
      pki_dir: /var/lib/opentag/pki
      username_env: OPCUA_USER        # names of environment variables, never the values
      password_env: OPCUA_PASSWORD
    ```

2. Point the SCADA at `opc.tcp://<opentag host>:4840/opentag`, choose `Basic256Sha256`, `Sign & Encrypt`, and the user name
   and password (or anonymous only on a closed test network with `anonymous: true`).
3. The SCADA shows the server certificate: trust it on the SCADA side.
4. The first connection is refused by OpenTag because the SCADA's certificate is not trusted. It is saved as *rejected*:
   open **OPC UA Server, Trusted Clients** in the web UI and trust it (or copy the file into `<pki_dir>/trusted/`), then
   connect again. No restart is needed.
5. Browse to the tag, or type the NodeId `ns=2;s=Channel.Device.Tag`.

Time stamps: values carry the source time of the last good read, and the server time of the poll.

## Level L1: what is tested in CI

OpenTag's OPC UA server is run in CI against open-source clients: the OpenTag client's own stack (async-opcua), the
open62541 client and, where the workflow in `.github/workflows/opcua-clients.yml` says so, Eclipse Milo (the stack
Ignition uses). That shows the protocol behaviours SCADA clients rely on (browse, read, subscribe, refused writes, security
policies, trust). It does not show that a given product's own client accepts the server: that is level L2, the
[checklist](l2-checklist.md). Level L3 (OPC Foundation certification) has not been done.
