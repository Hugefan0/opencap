# BACnet/IP

![BACnet/IP settings in the New Device wizard](../../assets/drivers/bacnet-ip.png)
*The BACnet/IP settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*

![BACnet/IP live values](../../assets/drivers/bacnet-ip-values.png)
*The BACnet/IP device with live values in the web UI.*

![Browsing a BACnet/IP device](../../assets/drivers/bacnet-ip-browse.png)
*Browse tags: tick what you want and OpenTag writes the tag list for you.*


Driver `bacnet_ip`: a read-only client for BACnet/IP devices (building controllers, chillers, meters,
BACnet gateways). It reads analog, binary and multistate objects (and any other property you name), takes
changes of value (COV), and lists a device's objects so tags can be generated from them.

!!! warning "Field-untested"
    The driver is tested against OpenTag's own simulator and a second, independent BACnet stack. It has
    not yet been checked against a real controller. Compare one `read` with a value you know before
    relying on the numbers.

OpenTag never writes a BACnet property: it sends Who-Is, ReadProperty, ReadPropertyMultiple,
SubscribeCOV and a foreign device registration, and nothing else.

## A device

```json
{
  "id": "BMS/AHU1", "channel": "BMS", "name": "AHU1", "driver": "bacnet_ip",
  "host": "192.0.2.20", "port": 47808,
  "params": {"device_instance": 1201},
  "scan_ms": 2000,
  "tags": [
    {"name": "SupplyTemp", "address": "AI:1", "dtype": "float32"},
    {"name": "FanRun", "address": "BI:3 COV", "dtype": "bool"},
    {"name": "Mode", "address": "MV:2", "dtype": "uint32"},
    {"name": "ModeNames", "address": "MV:2.StateText", "dtype": "string"}
  ]
}
```

`host` and `port` are the device's address (47808 is the standard BACnet port). `device_instance` is the
number of its Device object; it is optional, and OpenTag checks it when you give it.

## Addresses

`<type>:<instance>[.<property>][[index]] [COV]`

| Part | Values |
|---|---|
| type | `AI` `AO` `AV` `BI` `BO` `BV` `MI` `MO` `MV` `DEV`, KEPServerEX names (`AnalogInput`, `MultiStateValue`, `Device`, ...), or a number for any other type |
| instance | 0 to 4194303 |
| property | left out: the present value. A name (`PV`, `StatusFlags`/`SF`, `Units`, `ObjectName`/`Name`, `Description`, `OutOfService`, `Reliability`, `StateText`, `PriorityArray`, ...) or a number |
| index | an array element from 1; `[0]` is the length. Without it a whole array is read |
| `COV` | subscribe instead of polling (present value and status flags of analog, binary and multistate objects) |

KEPServerEX's form is read as it is: `AnalogValue.100.PresentValue`, `AnalogValue.100.PriorityArray [4]`,
`BinaryInput.3.PresentValue COV`. A numeric form reaches proprietary objects and properties: `2.100.85`,
`300:7.512`. The write modifiers `PRIORITY` and `RELINQUISH` are refused.

## Data types

| Value on the wire | Usual dtype |
|---|---|
| analog present value (REAL) | `float32` (a whole number also fits an integer dtype; a fraction in an integer dtype is `bad_decode`) |
| binary present value | `bool` (or an integer: 0 and 1) |
| multistate present value | `uint32` (the state number from 1) |
| `StatusFlags` | `uint16` (bit 0 in-alarm, 1 fault, 2 overridden, 3 out-of-service) or `string` (`0100`) |
| `Units` | `string` (`degrees-celsius`) or `uint16` (62) |
| names and descriptions, `StateText` | `string` |

Any value can also be read as `string`. A priority-array slot that is relinquished (Null) is `bad_decode`
in a numeric dtype.

`int8` and `uint8` are integer dtypes like the others (a value outside the range is `bad_decode`). `bcd16`, `bcd32` and
`date` are refused when the tags are planned (D-470): BACnet numbers are binary, and a Date and a Time are separate
values without a time zone, which read as `string`.

## Quality

A present value takes its quality from the object's `StatusFlags` and, in fault, its `Reliability`:

| Condition | Quality |
|---|---|
| reliability communication-failure | `bad_comm` |
| reliability configuration-error | `bad_config` |
| any other reliability, or the FAULT flag | `bad_decode` |
| OUT_OF_SERVICE | `stale` |
| in alarm or overridden only | `good` (the value is current) |

An unknown object or property makes only its own tags `bad_config`. BACnet present values carry no time;
a tag's source time is when the reply or notification arrived.

## Parameters

| key | type | default | meaning |
|---|---|---|---|
| `device_instance` | int 0-4194302 | the device at `host` | instance of the Device object; checked against what answers |
| `max_apdu` | int 50-1476 | 1476 | largest APDU accepted and planned for, bytes; the device's own limit is learned when connecting |
| `segmentation` | bool | true | accept segmented replies |
| `max_per_request` | int 1-200 | 20 | properties per ReadPropertyMultiple |
| `read_method` | `auto` \| `multiple` \| `single` | `auto` | `auto`: ReadPropertyMultiple, ReadProperty for a device without it |
| `read_reliability` | bool | false | read Reliability with every present value, not only when FAULT is set |
| `network` | int 1-65534 | none | network number of a device behind a router (`host` is the router) |
| `mac` | hex text | learned with Who-Is | the device's address on that network, e.g. `0B` |
| `discover` | bool | false | find the device with Who-Is: `host` is a broadcast address (not used with `bbmd`); needs `device_instance` |
| `bbmd` | `host` or `host:port` | none | register with this BBMD as a foreign device |
| `bbmd_ttl` | int 10-65535 | 600 | foreign device time-to-live, s; renewed at half |
| `local_port` | int | 0 (any; `port` for a broadcast `discover`) | local UDP port; devices that name the same port share one socket |
| `cov_lifetime` | int 10-86400 | 300 | SubscribeCOV lifetime of `COV` tags, s; renewed at half |
| `cov_poll` | int 0-86400 | 60 | read a COV object anyway after this long without news, s; 0 = never |
| `bind_address` | str \| null | null | local IP address to connect from (IPv4; not with `discover` without `bbmd`) ([more](../../driver_params.md#local-address-and-host-names)) |

The ones you are most likely to need:

- **A device behind a BACnet router** (an MS/TP trunk, another BACnet network): `host` is the router,
  `network` the network number, and `device_instance` or `mac` names the device.
- **Another IP subnet behind a BBMD:** `bbmd` registers OpenTag as a foreign device. With
  `"discover": true` the device is found with Who-Is through the BBMD, and `host` is not used.
- **Finding a device by instance on the local subnet:** `"discover": true` with `host` set to the
  subnet's broadcast address. OpenTag then listens on UDP 47808 (`port`), so nothing else on the machine
  may hold it.
- **Firewalls that expect port 47808:** `local_port: 47808`. Devices that name the same local port share
  one socket.

## How it reads

- Polled tags are read with ReadPropertyMultiple, split to fit the device's maximum APDU. A segmented
  reply is reassembled. A reply the device cannot send halves the request. A device without
  ReadPropertyMultiple is read one property at a time.
- `COV` tags are subscribed to on the engine's push path (D-493): a notification becomes the tag's value
  when it arrives, not at the next scan, and between notifications a scan sends nothing. Notifications that
  the device sends confirmed are acknowledged at once (the subscription asks for unconfirmed ones; some
  devices send confirmed ones anyway). A tag whose address names a `COV` has no other switch: `COV` on the
  address is the setting, and a device without any `COV` tag is polled exactly as before.
  - The wire work of the subscriptions (renewals, the check reads below) is done by the engine's worker
    under the channel's wire lock, between the scans of the device and never during one, so nothing of it
    overlaps a request of a scan on the socket.
  - The subscription is renewed at half `cov_lifetime`. The object is read anyway after `cov_poll`
    seconds without news: an analog object changes smaller than its COV increment reach OpenTag this
    way, and a device that restarted and forgot the subscription is found by it (a binary or multistate
    object whose state differs from the last notification; an analog one is subscribed again at the next
    renewal, so after a restart its changes below the increment are the only ones that come late). The
    value of such a read is delivered like a notification.
  - A device that refuses SubscribeCOV for an object, and a tag on a property a notification does not
    carry (only the present value and the status flags are notified), are polled at the device's scan
    rate; the device status lists them with the reason.
  - A fault is delivered at once from the status flags (`bad_decode`); the object's Reliability is then
    read once and the quality follows it (`bad_comm` for communication-failure).
  - A subscription counts as alive while notifications, renewals or check reads come in; a renewal or check
    that gets no answer ends it, the connection is made again and the device's tags are `bad_comm` until it
    is. A device that dies silently keeps its `COV` tags good until that renewal or check fails (at most
    half `cov_lifetime`, or `cov_poll` if that is shorter and not 0).
- `opentag-engine check` shows the requests without touching the network; `opentag-engine identity` reads
  the vendor, model, firmware and APDU limits of the device.

## Browsing and generating tags

**Browse tags** (and **Auto-generate tags**) in the web UI, or `opentag-engine browse BMS/AHU1`, read the
device's object list and show a folder per object type with one tag per object: the name is the object's
`Object_Name`, the address `AI:1`, and the description the object's description with its unit
(`Supply air temperature [°C]`). Other objects (trend logs, schedules, ...) are counted in a note, not
listed; their properties can still be addressed by hand.

## Array tags (D-506)

`"array": [n]` on the address of a BACnet array or list reads it whole, in the same ReadPropertyMultiple as the other
properties, and decodes each element as a single value of the tag's `dtype`. The properties are `PriorityArray` (16
slots), `StateText` and `ObjectList` (dtype `string`: its elements are object identifiers). The device must hold
exactly n elements, or the tag is `bad_decode`. An index (`[3]`) is a single element and a tag of its own, so an array
tag with one is refused, as is `array` on any other property, a COV tag and two dimensions. A slot of a priority array
nobody has written is Null: **no number stands for it**, so a numeric array holding one is `bad_decode` and the message
names the priority; read the array with dtype `string`, where a Null is the text `null`, or read the present value.
An array tag is always polled: COV notifies the present value and the status flags only. Without `array`, these three
properties read as a list of whatever length the device holds, as before. Checked against the testkit's BACnet
device, not a real one.

## Importing from KEPServerEX

A KEPServerEX BACnet/IP device is named by its network and device instance (`1.100`) and found with Who-Is, so the export holds
no IP address. A network other than the channel's own becomes `params.network`. The importer writes `device_instance`, `discover: true` and the broadcast address
`255.255.255.255`, and says so in the report: set your subnet's broadcast address, or the device's own
address with `discover: false`. Tag addresses are kept as they are. Port and BBMD settings of the
channel are not converted (they are kept in the device's `source` for you to enter).

## Limits

BACnet/IP over IPv4 only: no BACnet/SC, MS/TP (except through a router) or IPv6. Subscriptions ask for
unconfirmed notifications (no switch for confirmed ones; a confirmed one a device sends is acknowledged), no
COV increment is set by OpenTag (the object's own applies), no alarm and event services, no trend log reading,
no segmented requests. Writing is not possible: the only frames OpenTag sends are the read, subscribe and
Who-Is requests, a foreign device registration, SegmentACKs and the SimpleACK of a confirmed notification.
