# Allen-Bradley Logix (ControlLogix, CompactLogix, Micro800)

![Allen-Bradley Logix settings in the New Device wizard](../../assets/drivers/ab-logix.png)
*The Allen-Bradley Logix settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*


| key | type | default | Notes (KEPServerEX source) |
|---|---|---|---|
| `micro800` | bool | false | true when the KEPServer driver is "Allen-Bradley Micro800 Ethernet" |
| `path` | str \| null | null | CIP route after the IP in `DEVICE_ID_STRING`, e.g. `"1,0"` from `<ip>,1,0` |
| `slot` | int \| null | null | last element of `path` (backplane slot), e.g. 0 |
| `max_batch` | int | 40 | — (tags per `plc.read(*tags)` call) |
| `batching` | "auto" \| "on" \| "off" | "auto" | — (Micro800 Multiple Service Packet: auto = probe on connect) |
| `connection_size` | int \| null | null | `controllogix_ethernet.DEVICE_CONNECTION_SIZE_BYTES` (wire estimate; also the Forward Open size: above 511 B a Large Forward Open is tried first) |
| `bind_address` | str \| null | null | local IP address to connect from ([more](../../driver_params.md#local-address-and-host-names)) |

**Browse and tag generation.** The driver uploads the controller's tag list when it connects (read services only). The web UI
(device > **Browse tags**), `opentag-engine browse "<channel>/<device>"` and `GET /api/v1/devices/{id}/browse` list it as
programs, tags, structure members and array elements (arrays show their first 1000 elements); the chosen tags are added with
`tags:generate`. Tags with External Access "None" are left out. A BOOL, SINT, INT, DINT, LINT (and their unsigned forms), REAL, LREAL and a Logix
STRING are offered; other CIP types are listed but not selectable (D-240).

8-bit, BCD and date types (D-470): `int8` and `uint8` read a SINT or USINT (a wider tag whose value does not fit 8 bits
is `bad_decode`, it is never wrapped); browse proposes them for SINT and USINT tags. `bcd16` and `bcd32` read the bits of
an INT or DINT as binary-coded decimal (a digit above 9 is `bad_decode`). `date` reads a LINT as microseconds since
1970-01-01 UTC, the form of the controller's wall-clock time. pycomm3 decodes the controller's wall-clock time the same way
(D-509); no controller has been read, so check it against one before relying on it (recipe in
[field-check](../../commissioning/field-check.md#array-order-and-date-types)).
None of them reads from a bit address (`Word.3`).

**Finding controllers.** [**Discover devices…** in the web UI, or `opentag-engine discover`](../../configuration/discovery.md), asks a range of addresses who is there and lists the
controllers and Ethernet modules that answer.

**Identity.** `identity` reports vendor, product name and code, revision, serial, product type, program name, the connection size and, on Logix controllers, `keyswitch`: `RUN`, `PROGRAM` or `REMOTE` from bits 12-13 of the Identity status word (`UNKNOWN` when they are 0). Micro800 has no keyswitch and the field is left out.

**Array tags (D-472).** A tag with `"array": [n]` reads n elements of a controller array in one request (the element
count of CIP Read Tag); `"array": [rows, cols]` reads `rows * cols` elements and gives them as rows, the last index
fastest, as the controller stores them. The address says where the read starts: `Recipe` is from the first element,
`Recipe[4]` from element 4, so `{"address": "Recipe[4]", "array": [4]}` is elements 4 to 7. An array longer than the
connection carries is read in parts (Read Tag Fragmented). Tags on the same name share one read of the most elements
any of them asks for; if that is more than the controller's array holds, all of them are `bad_config`. Not read as
arrays: BOOL (a BOOL array is 32-bit words in the controller: read it as a `uint32` array, or address one bit),
strings, structures (address a member of one element), and a bit address. A tag that addresses a whole structure (a UDT, or an array of them) other than a STRING is `bad_config` as soon as the tag list is known, before any request is sent for it, and the message names the tag and says to address a member; the other tags of the device keep polling. A tag that the controller's tag list shows
is not an array is `bad_config` without being asked. The element path (one segment per index) is byte for byte the one pycomm3 builds, and
libplctag's `ab_server` stores and addresses a two-dimensional array with the last index fastest, as the driver reads it (D-509; `ab_server`
is by the author of libplctag, so that is one reading, not two, and neither is a Rockwell controller). Not read from a real controller:
compare one array with the controller's own view before relying on it, a two-dimensional one above all
([recipe](../../commissioning/field-check.md#array-order-and-date-types)). The driver does not compare the configured shape with the
controller's dimensions: a `[4,3]` tag on a `[3,4]` array reads the same elements relabelled.
