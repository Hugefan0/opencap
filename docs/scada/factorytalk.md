# Rockwell FactoryTalk

**Verified:** not verified.

## What works today

FactoryTalk products that act as an **OPC UA client** can read OpenTag's OPC UA server the way any UA client does (endpoint,
`Basic256Sha256` Sign & Encrypt, trusted certificates: see the [index](index.md#connection-settings-that-apply-to-every-opc-ua-client)).
For FactoryTalk View SE that is the **FactoryTalk Linx OPC UA Connector**: add it to the FactoryTalk directory, then
[add an OPC UA server](https://www.rockwellautomation.com/en-hu/docs/factorytalk-services-platform/6-60/factorytalk-services-platform-help-ditamap/-ftsp--help/build-a--ft--system/manage-servers/add-a--ftlx---opc--ua-connector/add-an--opc--ua-server.html)
to it. Rockwell recommends `Basic256Sha256` there. FactoryTalk Linx **Gateway** is not what you need: it is a server that gives Rockwell data to others.
FactoryTalk Optix has an [OPC UA client](https://www.rockwellautomation.com/en-nl/docs/factorytalk-optix/current/contents-ditamap/creating-projects/opc-ua/opcua-client/add-an-opc-ua-client.html) of its own. For FactoryTalk View **ME** no page was found that says it reads OPC UA; its (old) [user guide](https://literature.rockwellautomation.com/idc/groups/literature/documents/um/viewme-um004_-en-e.pdf)
allows OPC on PanelView Plus terminals with KEPServer Enterprise only.

## What does not work yet

A FactoryTalk View application can read KEPServerEX as an **OPC DA** data server, too (an *OPC server* in the application's tag
setup). **OpenTag has no OPC DA server.** The design is [RFC 0004](https://github.com/openscada-projects/OpenTag/blob/main/docs/rfc/0004-opc-da-bridge.md);
it needs decisions from the owner (licence of the DA proxy/stub files, a Windows build and test machine). Until it is built,
a View application that reads from KEPServerEX over OPC DA has to move to the OPC UA Connector first, if its version has it.

## Rockwell PLCs themselves

For ControlLogix, CompactLogix, Micro800, SLC and MicroLogix, OpenTag talks to the PLC directly with its `ab_logix`,
`ab_pccc` and `ab_df1` drivers; FactoryTalk is not in the path.
