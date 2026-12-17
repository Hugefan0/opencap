# GE Vernova Proficy iFIX and CIMPLICITY

**Verified:** not verified.

- **iFIX** newer than the version of your installation may include an **OPC UA client** driver; use it with the endpoint and
  security settings of the [index](index.md#connection-settings-that-apply-to-every-opc-ua-client). iFIX's native IGS
  interface is proprietary and is not offered. Sites that run **IGS** (an OEM build of KEPServerEX) keep their PLC drivers
  by importing the IGS project with `opencap import-kep` and repointing iFIX's driver to OPC UA.
- **CIMPLICITY** has an OPC UA client (check the version); same settings.
- Older versions of both read **OPC DA**: not available until [RFC 0004](https://github.com/openscada-projects/opencap/blob/main/docs/rfc/0004-opc-da-bridge.md) is built.
