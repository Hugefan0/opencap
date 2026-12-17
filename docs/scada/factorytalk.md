# Rockwell FactoryTalk

**Verified:** not verified.

## What works today

FactoryTalk products that act as an **OPC UA client** can read opencap's OPC UA server the way any UA client does (endpoint,
`Basic256Sha256` Sign & Encrypt, trusted certificates: see the [index](index.md#connection-settings-that-apply-to-every-opc-ua-client)).
Which FactoryTalk products and versions contain a UA client (for example through FactoryTalk Linx Gateway or FactoryTalk
Optix) depends on the release: check Rockwell's documentation for yours.

## What does not work yet

FactoryTalk View SE/ME reaches KEPServerEX mostly as an **OPC DA** data server (an *OPC server* in the application's tag
setup, or through FactoryTalk Linx). **opencap has no OPC DA server.** The design is [RFC 0004](https://github.com/openscada-projects/opencap/blob/main/docs/rfc/0004-opc-da-bridge.md);
it needs decisions from the owner (licence of the DA proxy/stub files, a Windows build and test machine). Until it is built,
a View application that reads from KEPServerEX over OPC DA cannot be repointed to opencap.

## Rockwell PLCs themselves

For ControlLogix, CompactLogix, Micro800, SLC and MicroLogix, opencap talks to the PLC directly with its `ab_logix`,
`ab_pccc` and `ab_df1` drivers; FactoryTalk is not in the path.
