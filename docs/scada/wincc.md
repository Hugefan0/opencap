# Siemens WinCC (V7, V8, Unified, OA)

**Verified:** not verified. Which WinCC releases include an OPC UA *client* differs: check your version's documentation
before planning a migration; the matrix lists the minimum version as *to verify*.

## OPC UA

- **WinCC V7.x / V8:** use the OPC UA channel of the version you run, where one exists. Create a connection with the
  endpoint `opc.tcp://<opencap host>:4840/opencap`, security `Basic256Sha256` `Sign & Encrypt`, and a user. Trust the
  certificates on both sides as on the [index page](index.md#connection-settings-that-apply-to-every-opc-ua-client).
  Tag addresses use the NodeId form `ns=2;s=Channel.Device.Tag`.
- **WinCC Unified:** add an **OPC UA** connection in the device's connections and select tags from the server browse.
- **WinCC OA:** use its OPC UA client driver with the same endpoint and security settings; MQTT is an alternative.

## OPC DA (older V7 installations)

WinCC's classic OPC channel reads an OPC DA server. opencap has no DA server yet: see
[RFC 0004](https://github.com/openscada-projects/opencap/blob/main/docs/rfc/0004-opc-da-bridge.md). Move such a project to the OPC UA channel, or keep KEPServerEX until the bridge
exists.

## Notes

Arrays are served as OPC UA arrays; if a WinCC version reads them as scalars, split the array into tags.
