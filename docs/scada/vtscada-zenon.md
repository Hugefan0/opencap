# VTScada (Trihedral) and COPA-DATA zenon

**Verified:** not verified.

## VTScada

Use VTScada's [OPC UA client driver](https://www.vtscada.com/help/Content/D_Tags/D_OPCUA_Tag.htm) with OpenTag's OPC UA endpoint ([index](index.md#connection-settings-that-apply-to-every-opc-ua-client)),
or its DNP3 driver against OpenTag's [DNP3 outstation](../northbound/dnp3-outstation.md) (utility sites), its [IEC 60870-5-104 driver](https://www.vtscada.com/help/Content/D_Tags/Dev_IEC_Driver.htm) against the [IEC 104 server](../northbound/iec104-server.md), or Modbus TCP
against the [Modbus server](../northbound/modbus-server.md).

## zenon

Use zenon's OPC UA driver (`OPCUA32`) for general data, or its [IEC 60870-5-104 driver](https://download.copadata.com/fileadmin/user_upload/Downloads/Dokumentation/820SP0/ENGLISH/Driver/IEC870.pdf) (`IEC870`) against OpenTag's
[IEC 104 server](../northbound/iec104-server.md) in energy projects (set the common address and information object
addresses from the OpenTag point map). A DNP3 driver (`DNP3_TG`) is available against the DNP3 outstation.
