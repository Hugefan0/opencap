# EtherNet/IP (generic CIP)

Driver `enip`: a read-only client for **non-Logix EtherNet/IP devices**: drives, I/O blocks, meters, sensors, gateways,
anything that lists its data as CIP objects in an EDS file. It reads the data of **assembly instances** and any **CIP
attribute** with the two read services of explicit messaging, Get_Attribute_Single and Get_Attributes_All, over TCP port
44818. Allen-Bradley Logix controllers have symbolic tags and their own driver ([`ab_logix`](../ab-logix/index.md)); SLC,
MicroLogix and PLC-5 use [`ab_pccc`](../ab-pccc/index.md).

!!! warning "Field-untested"
    The driver is tested against OpenTag's own simulator and against request frames built by a second encoder written from
    the specification (`tests/conformance/enip/make_vectors.py`). **No independent open-source EtherNet/IP stack was
    available to check against, and nothing has run against a real device.** The byte layout of a device's assemblies is in
    its manual or EDS file and is yours to get right: compare one `read` with a value you know before relying on the
    numbers.

OpenTag never writes to a device: the codec can encode four requests, RegisterSession and UnregisterSession (the
encapsulation session) and the CIP services Get_Attribute_Single (0x0E) and Get_Attributes_All (0x01) inside SendRRData.
There is no Set_Attribute, no Reset, Start or Stop, no Multiple Service Packet (which can carry any service) and no
connected messaging (Forward_Open), so **no I/O connection is opened and nothing cyclic is exchanged with the device**. A
test fails if the driver's source names any of them (ADR-0022, D-520).

## A device

```json
{
  "id": "Drives/Pump1", "channel": "Drives", "name": "Pump1", "driver": "enip",
  "host": "192.168.1.30", "port": 44818,
  "scan_ms": 1000,
  "tags": [
    {"name": "Status",  "address": "asm:100",         "dtype": "uint16"},
    {"name": "Speed",   "address": "asm:100+2",       "dtype": "float32"},
    {"name": "Running", "address": "asm:100+12.0",    "dtype": "bool"},
    {"name": "Rpm",     "address": "attr:0x0F/7/2",   "dtype": "uint16"},
    {"name": "Model",   "address": "attr:0x01/1/7",   "dtype": "string"}
  ]
}
```

`host` and `port` are the device's TCP address (44818 is the standard EtherNet/IP port). There is no password and no
route to configure: whoever can reach the port can read. Use the network (VLANs, firewalls) to say who may.

## Address syntax

```text
address := object [ "+" offset ] [ "." bit ] [ ":" text ]
object  := "asm:" instance                                assembly data: class 0x04, attribute 3
         | "attr:" class "/" instance "/" attribute       one attribute (also bare: class/instance/attribute)
         | "all:" class "/" instance                      every attribute of an instance (Get_Attributes_All)
```

| Part | Meaning |
|---|---|
| numbers | decimal or `0x` hexadecimal; the prefixes are not case sensitive; spaces are ignored |
| `asm:100` | the data of assembly instance 100 (what the manual calls an input, output, configuration or status assembly) |
| `attr:0x01/1/7` | class 0x01 (Identity), instance 1, attribute 7 (Product Name). Instance 0 is the class itself (`attr:0x04/0/1` is the class revision) |
| `all:0x01/1` | the reply of Get_Attributes_All: the attributes of the instance one after the other, in the order the object defines |
| `+offset` | byte offset into the data the device returns (0 to 65535). A tag reads as many bytes as its `dtype` is wide, from there |
| `.bit` | a bit of the byte at the offset, counted from its least significant bit, 0 to 63 (the byte is `offset + bit / 8`); only for `dtype: bool`. `asm:100+2.3` and `asm:100.19` are the same bit |
| `:short`, `:string`, `:ascii` | the form of a `dtype: string`: SHORT_STRING (one length byte then the characters; the default), STRING (a 16-bit length) or the characters up to the first NUL |

Data is **little-endian**, as CIP defines it. Supported dtypes: `bool`, `int8`, `uint8`, `int16`, `uint16`, `int32`,
`uint32`, `int64`, `uint64`, `float32`, `float64`, `string`. `bool` without a bit is true when the byte is not zero. BCD,
dates and arrays are not read: `bcd16`, `bcd32` and `date` are refused when the tags are planned, with what to use instead
(read the number as `uint16` or `uint32`); an array is one tag per element (`asm:100+0`, `asm:100+2`, ...).

An address that asks for anything but a read (`write:`, `set:`, `svc:`, `reset:` ...) is refused by name:
"this driver is read-only".

### How the reads are made

One request reads a whole object, so **all the tags of one assembly or attribute are one request per scan**, whatever their
offsets. Tags of different objects are different requests (one after the other: the driver sends no Multiple Service
Packet). `opentag-engine check --verbose` shows them: `Get_Attribute_Single 0x04/100/3 (3 tags, 13 bytes)`. A tag that
reaches past `max_reply_bytes` is refused at planning.

### Where the numbers are

The layout of an assembly is the device's: its manual, or the EDS file of the device (the `[Assembly]` section lists each
instance and its members, the `[Params]` section the parameters with their class, instance and attribute). Common starting
points:

| Object | Address | What |
|---|---|---|
| Identity | `all:0x01/1`, `attr:0x01/1/1` ... `7` | vendor id, device type, product code, revision, status, serial number, product name (`attr:0x01/1/7`, a SHORT_STRING) |
| Assembly | `asm:<instance>` | the instances in the EDS file |
| Parameter object (0x0F), vendor classes | `attr:0x0F/<n>/1` ... | what the manual lists |

## Qualities

| What happened | Quality |
|---|---|
| Value read | `good` |
| The device answered with a CIP status that says the address is wrong: path destination unknown (0x05), path segment error (0x04), object does not exist (0x16), attribute not supported (0x14), service not supported (0x08), privilege violation (0x0F), invalid parameter (0x20), path size invalid (0x26) | `bad_config` |
| Another CIP status | `bad_comm` |
| The reply is shorter than the tag needs, or a float is not a number, or a string's length is past the data | `bad_decode` |
| No answer within `timeout_ms`, or the connection broke | the connection is closed and opened again by the worker; the tags are `bad_comm` |

## Identity

`opentag-engine identity <device>` (and the web UI) read the Identity object (class 0x01, instance 1) with
Get_Attributes_All: vendor id (and its name for Rockwell/Allen-Bradley), product name as `model`, revision as `firmware`,
device type, product code, serial number and status.

## Not done

- Browse and tag generation: a device describes its objects in an EDS file, not over the wire, so there is nothing to list.
- Routing through a backplane or a bridge (Unconnected_Send): the device must be the one at `host`. A card in a Logix
  chassis is reached through the Logix driver.
- Connected (class 3) messaging, Multiple Service Packet, I/O connections (Forward_Open): see above, not sent on purpose.
- Looking for devices with a broadcast: [**Discover devices…** in the web UI and `opentag-engine discover`](../../configuration/discovery.md) ask each address of a range.
- Writes (a write would be a Set_Attribute_Single; none exists in the driver).
- A KEPServerEX import: KEPServerEX has no generic EtherNet/IP device, so there is no mapping.

## Parameters

See [Driver parameters](../../driver_params.md): `max_reply_bytes`, and `bind_address`
([local address](../../driver_params.md#local-address-and-host-names)).
