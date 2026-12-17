# Geo SCADA and other DNP3 or IEC 60870-5-104 masters

**Verified:** not verified against a commercial master. The servers are tested in CI against opencap's own master drivers
and, where the workflow says so, an independent stack (opendnp3 for DNP3, lib60870 for IEC 104).

Use these when the SCADA is a utility or energy master (Schneider Geo SCADA, VTScada, zenon, many RTU masters).

| Master | Server | Setup |
|---|---|---|
| DNP3 master | [DNP3 outstation](../northbound/dnp3-outstation.md) | master address, outstation address and TCP port from the opencap config; class 0 and event polls; unsolicited is off by default |
| IEC 104 master | [IEC 104 server](../northbound/iec104-server.md) | common address, TCP 2404, STARTDT then interrogation; information object addresses from the point map |

Both are **read-only**: every control request is refused. Geo SCADA's DNP3 outstation configuration lists the points
(index, type, class): copy them from the opencap point map.
