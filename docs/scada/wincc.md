# Siemens WinCC (V7, V8, Unified, OA)

**Verified:** not verified. Sources are linked in the
[compatibility matrix](https://github.com/openscada-projects/OpenTag/blob/main/docs/architecture/scada-compatibility.md).

## OPC UA

- **WinCC V7.4 and newer, V8:** use the "OPC UA WinCC Channel", which is [new in V7.4](https://cache.industry.siemens.com/dl/files/216/109736216/att_879785/v1/WinCC_GeneralInfo_Installation_Readme_en-US_en-US.pdf). Create a connection with the
  endpoint `opc.tcp://<opentag host>:4840/opentag`, security `Basic256Sha256` `Sign & Encrypt`, and a user. Trust the
  certificates on both sides as on the [index page](index.md#connection-settings-that-apply-to-every-opc-ua-client).
  Tag addresses use the NodeId form `ns=2;s=Channel.Device.Tag`.
- **WinCC Unified:** add an **OPC UA** connection in the device's connections and select tags from the server browse.
  Siemens' [guide](https://support.industry.siemens.com/cs/attachments/109990876/WinCC_OPCUAClient_Manual_en.pdf) shows a tag address made of the server's application URI and the NodeId.
- **WinCC OA:** use its OPC UA client driver with the same endpoint and security settings; MQTT is an alternative.

## OPC DA (older V7 installations)

WinCC's classic OPC channel reads an OPC DA server. OpenTag has no DA server yet: see
[RFC 0004](https://github.com/openscada-projects/OpenTag/blob/main/docs/rfc/0004-opc-da-bridge.md). Move such a project to the OPC UA channel, or keep KEPServerEX until the bridge
exists.

## Notes

OpenTag serves an array as one OPC UA array. In WinCC V7 and V8
[one tag holds one element](https://support.industry.siemens.com/cs/attachments/109746486/109746486_WinCCV7_OPCUAclient_Arrays_en.pdf), not the whole array: make a WinCC tag for each
element you need. OpenTag answers a read or a subscription of a single element.
