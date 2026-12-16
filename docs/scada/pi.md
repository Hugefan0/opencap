# AVEVA PI (OSIsoft)

**Verified:** not verified.

- **PI Connector or Adapter for OPC UA:** add a data source with the endpoint `opc.tcp://<opencap host>:4840/opencap`,
  `Basic256Sha256` Sign & Encrypt, and the user ([index](index.md#connection-settings-that-apply-to-every-opc-ua-client)).
  Select the points from the browse; they are named `Channel.Device.Tag`.
- **PI Adapter for MQTT:** an alternative, reading opencap's MQTT JSON payload.
- **PI Interface for OPC DA:** needs the not-yet-built [OPC DA bridge](https://github.com/openscada-projects/opencap/blob/main/docs/rfc/0004-opc-da-bridge.md).
