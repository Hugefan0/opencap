# Drivers

![The driver page of the New Channel wizard](../assets/guide/08-wizard-driver.png)
*In the web UI wizard you pick the driver; picking one fills in its usual port and shows its own settings.*

![opentag-engine drivers](../assets/guide/t-drivers.png)
*`opentag-engine drivers` lists the drivers in your build.*

See the [roadmap](../roadmap.md) for the status of each driver and the drivers that are planned.

Each device in `project.json` names a `driver`; each tag's `address` is written in that driver's
syntax. `opentag-engine drivers` prints the drivers your build includes.

| Driver | Protocol | Typical devices | Page |
|---|---|---|---|
| `modbus_tcp` | Modbus TCP | any Modbus TCP server or gateway | [Modbus TCP](modbus-tcp/index.md) |
| `modbus_rtu` | Modbus RTU, serial or over TCP | RTU devices, serial gateways | [Modbus RTU](modbus-rtu/index.md) |
| `ab_logix` | EtherNet/IP, CIP symbolic tags | ControlLogix, CompactLogix, Micro800 | [Allen-Bradley Logix](ab-logix/index.md) |
| `ab_pccc` | EtherNet/IP, PCCC | SLC 500, MicroLogix, PLC-5 | [Allen-Bradley PCCC](ab-pccc/index.md) |
| `ab_df1` | DF1 full duplex, serial | SLC 500, MicroLogix | [Allen-Bradley DF1](ab-df1/index.md) |
| `s7` | S7comm (ISO-on-TCP) | S7-300, 400, 1200, 1500 | [Siemens S7](s7/index.md) |
| `melsec_mc` | MC protocol, 3E frame | MELSEC Q, L, iQ-R | [Mitsubishi MC](melsec-mc/index.md) |
| `omron_fins` | FINS over UDP or TCP | CS1, CJ1, CJ2 | [Omron FINS](omron-fins/index.md) |
| `dnp3` | DNP3 (IEEE 1815) master over TCP, serial lines and UDP | RTUs, IEDs, relays, meters | [DNP3](dnp3/index.md) |
| `bacnet_ip` | BACnet/IP: reads and COV | building controllers, BACnet gateways and routers | [BACnet/IP](bacnet-ip/index.md) |
| `snmp` | SNMP v1, v2c and v3: GET, GETNEXT, walk (read-only) | switches, UPSs, power meters, PDUs, anything with an SNMP agent | [SNMP](snmp/index.md) |
| `iec104` | IEC 60870-5-104 controlling station over TCP: interrogation, spontaneous values, quality and time tags (read-only) | RTUs, substation gateways, protection relays | [IEC 60870-5-104](iec104/index.md) |
| `enip` | Generic EtherNet/IP: assembly instances and CIP attributes (read-only) | drives, I/O blocks, meters, any non-Logix EtherNet/IP device | [EtherNet/IP](enip/index.md) |
| `ads` | Beckhoff ADS over TCP: reads by symbol name or index group (read-only) | TwinCAT 2 and 3 PLCs, CX controllers | [Beckhoff ADS](ads/index.md) |
| `opcua_client` | OPC UA, polled reads or subscriptions | any OPC UA server | [OPC UA client](opcua-client/index.md) |
| `simulator` | none (computed values) | demos and testing | [Simulator](simulator/index.md) |

Serial devices (`modbus_rtu`, `ab_df1`) also need the settings on the [Serial lines](serial/index.md) page.

## Common device fields

Every device has these fields regardless of driver (see [Configuration](../configuration/index.md)):

| Field | Meaning |
|---|---|
| `host`, `port` | where the PLC (or gateway) is |
| `params` | the driver's own keys, described on each driver page |
| `scan_ms`, `min_scan_ms` | how often to read; a tag polls at `max(tag.scan_ms or device.scan_ms, device.min_scan_ms)` |
| `scan_mode` | who decides when to read: `periodic` (default), `demand` or `client` ([scan mode](../configuration/index.md#scan-mode)) |
| `timeout_ms`, `retries` | how long to wait for a reply and how many times to retry before the read is `bad_comm` |
| `demote_after`, `demote_for_ms` | after this many failed cycles the device is read only every `demote_for_ms` until it answers |

## Data types and quality

`dtype` is one of `bool`, `int16`, `uint16`, `int32`, `uint32`, `int64`, `uint64`, `float32`,
`float64`, `string`, `int8`, `uint8`, `bcd16`, `bcd32` and `date`, subject to what the driver supports.

The last five are the KEPServerEX types Char, Byte, BCD, LBCD and Date (D-470). A driver reads each of them where its
protocol has a natural form and refuses it otherwise when the tags are planned, with the reason (`check` shows it):

| driver | `int8`, `uint8` | `bcd16`, `bcd32` | `date` |
|---|---|---|---|
| Modbus TCP, Modbus RTU | no (a register is 16 bits) | yes | no |
| Siemens S7 | yes (`B`, `C`) | yes (`W`, `D`) | yes (`DT`, `DTL`, `DATE`) |
| Allen-Bradley Logix | yes (SINT, USINT) | yes (INT, DINT) | yes (LINT, microseconds since 1970) |
| Allen-Bradley PCCC, DF1 | no | yes | no |
| MELSEC MC | no | yes | no |
| Omron FINS | no | yes | no |
| Beckhoff ADS | yes | no | yes (`DT`, `DATE`, `LDT`, `LDATE` symbols) |
| OPC UA client | yes | no | yes (DateTime) |
| BACnet/IP, SNMP | yes (range checked) | no | no |
| DNP3, IEC 104 | yes (range checked) | no | yes (a point's `.TIME`) |
| Simulator | yes | yes | yes |

A `bcd16` tag is 0 to 9999 and a `bcd32` tag 0 to 99999999; the value is the decoded number, and a word that holds a
digit above 9 is `bad_decode`. A `date` value is an instant in UTC, carried as ISO 8601 text with milliseconds
(`2026-11-16T10:15:00.000Z`): that is what the API, MQTT payloads and derived tags see; the OPC UA server serves a
DateTime, Sparkplug a DateTime metric and the data logger fills a timestamp column. A tag of one of these five types
cannot be written, and `bcd16`, `bcd32` and `date` cannot be the type of a derived tag.

Of the date forms, the Logix LINT and the ADS 32-bit `DT`, `DATE_AND_TIME` and `DATE` were compared with other implementations
(pycomm3, ads-client, pyads), and the two-dimensional Logix array order with libplctag's `ab_server` (D-509, 2026-12-10). The 64-bit ADS
dates have no independent comparison, and none of it has been read from real equipment: the recipes are in
[field check](../commissioning/field-check.md#array-order-and-date-types).

### Array tags

A tag can be an array of its `dtype` (D-471, D-472, D-505 to D-507): `"array": [n]` for a list of n elements, `"array": [rows, cols]` for
two dimensions. The value is a JSON list (a list of rows for two dimensions) with one quality and one timestamp for
the whole tag; scaling applies to each element.

| driver | arrays | how |
|---|---|---|
| Modbus TCP, Modbus RTU, Siemens S7, MELSEC MC, Omron FINS | yes | the `array` field, or the same shape at the end of the address (`400001[4]`, `DB1,INT0[2][3]`), as before; a tag that says both must say the same |
| Simulator | yes | the `array` field (the elements differ, see the simulator page) |
| Allen-Bradley Logix | yes | the `array` field: that many elements of the tag in one read, from the element in the address when it has one (`Recipe[4]` with `"array": [4]` is elements 4 to 7). Not arrays of BOOL, strings or structures |
| Beckhoff ADS | yes | the `array` field on a symbol address: the whole array variable in one read. The shape is the variable's own (`ARRAY [1..3] OF INT` is `[3]`) |
| OPC UA client | yes | the `array` field: the node's value is an array of that shape, read or subscribed; at most 1000 elements |
| Allen-Bradley PCCC (`ab_pccc`), DF1 (`ab_df1`) | yes (D-505) | the `array` field on a data-table address: that many consecutive elements of the file from the address (`N7:0` with `[10]` is `N7:0` to `N7:9`); two dimensions are row by row. Not timers, counters or bits |
| BACnet/IP | yes, for three properties (D-506) | the `array` field `[n]` on `PriorityArray`, `StateText` or `ObjectList`, read whole, exactly n elements; polled, never COV |
| SNMP, DNP3, IEC 104 | no (D-507) | one tag per OID, per point, per information object address: the error says so |
| every other driver | no | the project does not load when a tag of the device has `array`; the error names the tag |

`GET /api/v1/drivers` says the same per driver (`arrays`), and the tag dialog of the UI offers the Array field only
where it is true. `opentag-engine check` counts a device's array tags and the values they hold.

What takes an array tag: the API, the MQTT payloads and the UI show the list; the OPC UA server serves an array
variable (`ValueRank`, `ArrayDimensions`, one element or a slice by `IndexRange`); Sparkplug publishes the array
datatype of the element type (two dimensions row by row, since a Sparkplug array has one); the data logger writes the
JSON list into a text column. What needs a single value refuses an array tag when the project loads: an alarm (reported
as a problem of that alarm), an input of a derived tag, and a write grant.

A value carries a quality:
`good`, `bad_comm` (the device did not answer), `bad_config` (the address cannot be read; `check`
reports it before anything goes on the wire), `bad_decode` (the reply did not fit the data type)
and `stale` (no good read for three scan periods).

## Ready for the field?

Modbus TCP, Modbus RTU and the Allen-Bradley drivers are the best exercised. S7, MELSEC, FINS, BACnet/IP
and OPC UA have been tested against simulators and still need a check against real equipment: compare
one `read` with a value you know from the PLC before relying on the numbers.

[`opentag-engine field-check`](../commissioning/field-check.md) does that comparison as a fixed sequence of steps and
writes a report; [Field validation](field-validation.md) lists which driver has been checked against which real device
(none yet).
