# AVEVA PI (OSIsoft)

**Verified:** not verified.

- **AVEVA Adapter for OPC UA** (or the older PI Connector): switch on
  [`UseSecureConnection`](https://docs.aveva.com/bundle/adapter-configuration-utility/page/1612856.html), which AVEVA leaves off only for tests, and add a data source with the endpoint `opc.tcp://<opentag host>:4840/opentag`,
  `Basic256Sha256` Sign & Encrypt, and the user ([index](index.md#connection-settings-that-apply-to-every-opc-ua-client)).
  Select the points from the browse; they are named `Channel.Device.Tag`.
- **PI Adapter for MQTT:** an alternative, reading OpenTag's MQTT JSON payload.
- **PI Interface for OPC DA:** needs the not-yet-built [OPC DA bridge](https://github.com/openscada-projects/OpenTag/blob/main/docs/rfc/0004-opc-da-bridge.md).
