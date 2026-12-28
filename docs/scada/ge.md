# GE Vernova Proficy iFIX and CIMPLICITY

**Verified:** not verified.

- **iFIX** has an **OPC UA client** driver, [installed by default from 6.5](https://www.gevernova.com/software/documentation/ifix/version2024/pdf/OPC%20UA%20Client%20Driver.pdf) and set up in the Configuration Hub; use it with the endpoint and
  security settings of the [index](index.md#connection-settings-that-apply-to-every-opc-ua-client). iFIX's native IGS
  interface is proprietary and is not offered. Sites that run **IGS** (an OEM build of KEPServerEX) keep their PLC drivers
  by importing the IGS project with `opentag-engine import-kep` and repointing iFIX's driver to OPC UA.
- **CIMPLICITY** has an OPC UA client [from 9.5](https://digitalsupport.ge.com/communities/en_US/Article/Where-to-find-the-certificate-for-CIMPLICITY-OPC-UA-client-server); same settings.
  Its certificate is in the `PKI` folder of the project.
- Older versions of both read **OPC DA**: not available until [RFC 0004](https://github.com/openscada-projects/OpenTag/blob/main/docs/rfc/0004-opc-da-bridge.md) is built.
