# Conformance vectors

Test vectors for what the engine must get exactly right: how an address is parsed, which blocks are planned, what a
reply decodes to, which bytes are published ([ADR-0014](../../docs/adr/0014-conformance-by-simulators-and-vectors.md)).
A vector is one input and the exact result for it, written as JSON, so it does not depend on the code it checks, and
another implementation can be held to the same files.

The files are the definition and are edited by hand. Many were first computed by an older engine that has been removed
(ADR-0018, D-159): there `generated_by` names a script that is gone. It says where the file came from, not how to make
it again. The others were written from a standard or a manual, or captured from somebody else's implementation of the
protocol.

- [Areas and the tests that read them](#areas-and-the-tests-that-read-them)
- [File format](#file-format)
- [What each area holds](#what-each-area-holds)
- [Files with a shape of their own](#files-with-a-shape-of-their-own)
- [Adding or changing a vector](#adding-or-changing-a-vector)
- [Reading an area in a test](#reading-an-area-in-a-test)

## Areas and the tests that read them

An area is a directory. The tests are named from `engine/`; `conformance.rs`, `ab_df1.rs`, `ab_pccc.rs` and `system_tags.rs`
without a path are in `crates/opentag-conformance/tests/`.

| Area | What it pins | Read by |
|---|---|---|
| `modbus/plan` | Modbus block planning (D-005, D-006) | `conformance.rs` |
| `modbus/decode` | registers and bits to values (D-006), BCD (D-470) | `conformance.rs` |
| `ab_logix/plan` | Logix and Micro800 read groups and packing (D-008, D-025) | `conformance.rs` |
| `ab_logix/decode` | Logix values coerced to the configured dtype | `conformance.rs` |
| `ab_pccc/plan` | PCCC (SLC, MicroLogix, PLC-5) addresses and file blocks (D-008, D-027) | `ab_pccc.rs` |
| `ab_pccc/decode` | PCCC words, bits, floats, strings, timer and counter elements | `ab_pccc.rs` |
| `ab_df1/frame` | DF1 frames: DLE stuffing, BCC, CRC-16 (#68) | `ab_df1.rs` |
| `ab_df1/receive` | the DF1 receiver: frames, ACK/NAK/ENQ symbols, noise, bad and split frames | `ab_df1.rs` |
| `ab_df1/request` | PCCC typed reads (FNC A2/A1) for the planned blocks | `ab_df1.rs` |
| `ab_df1/values` | DF1 reply bytes to values | `ab_df1.rs` |
| `melsec_mc/plan` | MELSEC addresses, block planning, parameters (D-054, D-055) | `conformance.rs` |
| `melsec_mc/decode` | MELSEC words to values | `conformance.rs` |
| `melsec_mc/frame` | MC 3E batch read requests, the bytes pymcprotocol builds | `conformance.rs` |
| `melsec_mc/reply` | MC 3E replies: checks, end codes and whether they are a config or a comm error | `conformance.rs` |
| `s7/plan` | S7 addresses, block planning per area, DB and PDU, parameters (D-049, D-051) | `conformance.rs` |
| `s7/decode` | S7 bytes to values (byte order, BCD timers and counters, strings) | `conformance.rs` |
| `s7/frame` | S7 connection request, setup, read var and SZL frames, the bytes python-snap7 builds | `conformance.rs` |
| `s7/reply` | S7 read var replies: data, item return codes, header errors, malformed replies | `conformance.rs` |
| `omron_fins/addresses` | KEPServerEX Omron FINS addresses (#13, #166); see [its README](omron_fins/README.md) | `drivers/omron_fins/tests/address_vectors.rs` |
| `snmp/addresses` | SNMP OIDs: numbers, names with an index, `next:`, refused write prefixes (D-361) | `drivers/snmp/tests/vectors.rs` |
| `snmp/values` | SNMP values to values and quality (D-363) | the same |
| `snmp/frames` | v2c replies captured from net-snmp's `snmpd`, traps and informs from `snmptrap` and `snmpinform` (D-362) | the same |
| `ads/addresses` | ADS symbols, index group and offset, `%M`; refused write prefixes (D-382) | `drivers/ads/tests/vectors.rs` |
| `ads/values` | ADS bytes to values and quality (D-384) | the same |
| `ads/frames` | requests as Beckhoff's AdsLib builds them, replies of the pyads test server (D-383) | the same |
| `enip/addresses` | EtherNet/IP `asm:`, `attr:` and `all:` addresses; refused write prefixes (D-519) | `drivers/enip/tests/vectors.rs` |
| `enip/values` | bytes of a CIP reply to values and quality (D-520) | the same |
| `enip/frames` | EtherNet/IP and CIP requests and replies from an independent encoder, not from a device (D-521) | the same |
| `bacnet_ip/addresses` | BACnet addresses, KEPServerEX and short forms | `drivers/bacnet_ip/tests/vectors.rs` |
| `bacnet_ip/quality` | status flags, reliability and error codes to quality | the same |
| `bacnet_ip/frames` | datagrams captured from bacpypes3 | `crates/opentag-bacnet/tests/frames.rs` |
| `dnp3/addresses`, `dnp3/decode` | DNP3 point addresses (D-325), responses captured from opendnp3 (D-321); see [its README](dnp3/README.md) | `drivers/dnp3/tests/conformance.rs` |
| `iec104/addresses` | IEC 104 `[CA.]IOA[.TYPE][.ATTR]` addresses; refused write prefixes (D-343) | `drivers/iec104/tests/conformance.rs` |
| `iec104/frames` | ASDUs to objects: captured from lib60870-C 2.4.1 (`lib60870.json`), laid out by hand (the others); APCI frames (D-342, D-348) | the same |
| `scaling` | tag scaling: linear, square root, clamps, negate | `conformance.rs` |
| `payload` | the bytes of the SubDevice JSON payload (D-017) | `conformance.rs` |
| `payload/iotgw` | the bytes of the KEPServerEX IoT Gateway JSON payload | `conformance.rs` |
| `quality` | quality to OPC UA, OPC DA, Sparkplug and SubDevice JSON; the worst of several (ADR-0006) | the Sparkplug column of `map.json` only: `north/sparkplug/tests/vectors.rs` |
| `reasons` | a driver error to its stable reason code (LOG-R6) | `conformance.rs` |
| `system_tags` | system and diagnostic tags: engine state to tags, device event sequences; see [its README](system_tags/README.md) | `system_tags.rs` |
| `timezones/device_time` | local time of a device to UTC around a change of the clock (DEV-13) | `conformance.rs` |

These have a [shape of their own](#files-with-a-shape-of-their-own):

| Files | What they pin | Read by |
|---|---|---|
| `config/valid`, `config/invalid` | configurations the engine loads or refuses; see [`schema/README.md`](../../schema/README.md#conformance-fixtures) | `config_conformance.rs`, `schema_drift.rs` and `project_v2.rs` in `crates/opentag-core/tests/` |
| `check/*.json` | what `opentag-engine check` advises (D-776) | `crates/opentag-engine/src/check/advice/tests.rs` |
| `derived/*.json` | derived tags: expressions, time windows, the state file of the totalizers | `north/streams/src/derived/tests.rs` |
| `kep_import/*.json` | what the KEPServerEX importer makes of two exports | `kep_import.rs` and `kep_real_shape.rs` in `crates/opentag-core/tests/` |
| `simulator/vectors.json` | addresses and values of the simulator driver (D-071); see [its README](simulator/README.md) | `drivers/simulator/tests/vectors.rs` |
| `sparkplug/*.json`, `sparkplug_b.desc` | Sparkplug B payloads, topics and STATE, and the compiled schema | `north/sparkplug/tests/vectors.rs` |
| `system_tags_catalogue.json` | every system tag as data | `system_tags.rs` |
| `tag_generate/templates.json` | tags made from a template (TAG-09, D-240) | `crates/opentag-core/tests/tag_generate_vectors.rs` |
| `timezones/zones.json` | the names `payload.timezone` accepts and refuses (LOG-21) | `crates/opentag-core/tests/config_conformance.rs` |

`quality/worst.json` and the columns `opcua`, `opcda` and `subdevice` of `quality/map.json` have no test that reads
them. The status codes of the OPC UA server follow the table by hand (`status_code` in `north/opcua/src/values.rs`).

## File format

Every `*.json` file of an area has this shape (format 1):

```json
{
 "format": 1,
 "area": "modbus/plan",
 "description": "Block merging by function code, max_gap and overlaps (D-006).",
 "generated_by": "scripts/gen_conformance.py",
 "vectors": [
  {"id":"contiguous","description":"Adjacent float32, float32, uint16 merge ...","input":{...},"expected":{...}},
  ...
 ]
}
```

- `area` equals the directory of the file relative to `tests/conformance/`.
- `id` is unique in its file and matches `[a-z0-9][a-z0-9_.-]*`. The key of a vector is `<file without .json>/<id>`, for
  example `modbus/plan/merge_and_gaps/contiguous`. Failure messages give it together with the `description`, which is
  required.
- `generated_by` says where the vectors came from. It may be left out; no test reads it.
- One vector per line, so a change shows up as a diff of one line for each vector it touches.
- A loader must refuse a `format` it does not know rather than guess.

### Values

Tag values (decoded values, input and output of the scaling, the values of a payload) use a tagged encoding that keeps
the exact type and bits. Plain JSON cannot tell `1` from `1.0`, has no NaN or infinity, and many parsers lose integers
above 2^53 or the last bit of a double.

| Encoding | Meaning |
|---|---|
| `{"t":"none"}` | no value |
| `{"t":"bool","v":true}` | boolean |
| `{"t":"int","v":"-32768"}` | integer as decimal text, any size (uint64 and int64 included) |
| `{"t":"float","v":"0.1"}` | IEEE 754 double: the shortest text that parses back to the same double, in the form of Python's `repr`; also `"nan"`, `"inf"`, `"-inf"`, `"-0.0"`, `"1e+16"` |
| `{"t":"str","v":"text"}` | string |
| `{"t":"list","v":[...]}` | array tag; nested lists for two dimensions |
| `{"t":"decode_error","v":"reason"}` | this one tag could not be decoded, and why |

The text of a float is written by `py_float_repr` in `engine/crates/opentag-core/src/pyfmt.rs`. The payloads use the
same function, so the form is part of what consumers get. The golden file of the SubDevice payload,
`engine/crates/opentag-north/tests/golden/payload_cases.json`, uses this encoding too (without `decode_error`).

The areas of `ads`, `bacnet_ip`, `dnp3`, `enip`, `iec104` and `snmp` write a value as plain JSON; their tests know the
dtype.

Numbers in configuration objects (`params`, `scale`, `cfg`) are plain JSON numbers. Write only ones that every JSON
parser reads back exactly (at most 15 significant digits, a decimal exponent within ±22); whatever needs exact bits is a
tagged value.

### Comparing

The result is compared with `expected` by structure: object keys in any order, arrays in order, strings and numbers
exactly, encoded values by their text (so `-0.0` differs from `0.0`, an int never equals a float, and `"nan"` equals
`"nan"`). Every field of `expected` is part of the contract, **error and reason texts included**: people see them in the
plan report, the UI and the logs. The code follows the vectors, never the other way round: when a vector fails, the code
is wrong, unless the behaviour was changed on purpose ([below](#adding-or-changing-a-vector)). Never skip a vector
silently.

## What each area holds

The `input` a test hands to the code and the `expected` it must get back.

### `modbus/plan`

Planning of a `modbus_tcp` device (`modbus_rtu` shares the same planner).

- `input`: `{"params": {...}, "tags": [{"name", "address", "dtype", "enabled"?}]}`.
  `params` is the device's `params` object exactly as it stands in `project.json` (unknown keys ignored,
  `null` = default, `0`/`1` accepted for booleans). Tags are `Tag` objects
  of the configuration; `enabled` defaults to `true`.
- `expected`, when the params are accepted:
  `{"blocks": [{"fc": 3, "start": 44, "count": 2, "tags": ["FLOW_1"]}], "invalid": {"TAG": "reason"}}`.
  `blocks` are in plan order (by function code, then start address); `start` is the protocol
  address on the wire, `count` registers (FC03/04) or bits (FC01/02); `tags` is the sorted list
  of names the block serves. `invalid` maps each tag that cannot be read to its reason.
  Disabled tags appear in neither.
- `expected`, when the params are refused (the driver cannot be built): `{"error": "reason"}`.

### `modbus/decode`

Decoding of one block reply.

- `input`: `{"params": {...}, "tags": [...], "reply": {"registers": [u16, ...]}}` or
  `... "reply": {"bits": [bool, ...]}}`. The tags always plan to exactly one block with no invalid
  tag: plan them as above, then decode that block's reply. Registers are unsigned 16-bit
  numbers in wire order (high byte first); bit replies may be padded to a multiple of 8, as
  Modbus servers send them. Replies may be shorter or longer than the block.
- `expected`: `{"values": {"TAG": <value>, ...}}` with one entry per tag of the block (aliases
  included): the decoded value, or a `decode_error` with its reason. No scaling is applied.

### `scaling`

`Scale` applied to one raw value, as the channel worker does after decoding.

- `input`: `{"scale": {"type", "raw_lo", "raw_hi", "eng_lo", "eng_hi", "clamp_lo", "clamp_hi",
  "negate", "units"}, "raw": <value>}`. Every scale field is given explicitly.
- `expected`: `{"value": <value>}`, or `{"error": "reason"}` when scaling fails (the worker
  then gives the tag quality `bad_decode`). Numbers are scaled; arrays element by element;
  bool, string and none pass through untouched (an array fails as a whole if one element fails).

### `payload`

The SubDevice JSON message for one device, byte for byte.

- `input`: `{"firm_version", "device", "values", "cfg", "is_secure", "now"}`.
  `device` is a `Device` of the configuration (fields at their default are left out, as in `project.json`);
  `values` maps tag name to `{"value": <value>, "quality": "good|bad_comm|bad_config|bad_decode|stale",
  "source_ts": "<ISO-8601 with offset>" | null}` (a snapshot of the tag store); `cfg` is the full
  `PayloadCfg`; `now` (ISO-8601) is the time used when no tag is good.
- `expected`: `{"bytes": "..."}`, the UTF-8 text of the encoded payload. The message contains
  `"FirmVersion":"<firm_version>"`; the test puts the version of the vector in place of the engine's
  own in that one field before it compares, as the payload golden test does.

### `payload/iotgw`

The KEPServerEX IoT Gateway "standard template" message for one device (`publish.format:
iotgw_json`), byte for byte. Same `input` as `payload` minus `firm_version` and `is_secure`:
`{"device", "values", "cfg", "now"}`; `now` is the message `timestamp` (the publish time) and the
`t` of a tag with no source timestamp. `expected` is `{"bytes": "..."}`. There is no
version field to replace. Format and rules: `docs/spec/payload-iotgw-json.md`.

### `ab_logix/plan`

Planning of an `ab_logix` device (ControlLogix/CompactLogix and Micro800, symbolic tags).

- `input`: `{"params": {...}, "tags": [...]}` as for Modbus. Params that matter: `micro800`
  (truth value), `max_batch` (names per read, default 40; `0`/`null` = default),
  `connection_size` (default 4000 B, 500 B on Micro800), plus `batching`, `slot` and `path`,
  which are only validated.
- `expected`: `{"blocks": [...], "invalid": {...}}`, or `{"error": "reason"}` when the params are
  refused (when the driver is built or the plan made). Each block is one read of several names:
  - `reads`: the distinct names in read order (sorted by code point), each with `data_size`
    (estimated reply bytes: dtype size, a `.n` bit's host as at least 4 B, the largest per name)
    and `path_size` (request path bytes);
  - `items`: `{"tag", "index", "bit"}`, the read each tag takes its value from and its `.n` bit,
    ordered by read then tag name;
  - `tags`, `micro800`, `connection_size`;
  - `wire_requests`: the estimated CIP round trips: one request per name on Micro800 or for a
    single name, otherwise Multiple Service Packets packed greedily by response size against
    the connection size, and fragmented reads for an entry larger than the connection.

### `ab_logix/decode`

- `input`: `{"params", "tags", "values"}`. The tags plan to exactly one block; `values` is a
  tagged value: the list of the values that were read, aligned with the block's `reads` (a
  `none` element: no value for that name), or `none` for no reply at all.
- `expected`: `{"values": {"TAG": <value>}}`, each tag coerced to its dtype (integers wrap to
  the dtype's width, `.n` bits taken from the integer) or a `decode_error`.

### `ab_pccc/plan`

Planning of an `ab_pccc` device (SLC 500, MicroLogix, PLC-5 data tables; `ab_df1` shares it).

- `input`: `{"params": {...}, "tags": [...]}`. Params: `max_elements` (100), `max_gap` (4),
  `request_size` (232 B, clamped to the 255-byte PCCC limit), plus `file_check` and `path`,
  which are only validated.
- `expected`: `{"blocks": [...], "invalid": {...}}` or `{"error": "reason"}`. Each block is one
  PCCC read: `address` (the read string, `N7:0{3}`), `file_type`, `file_number`, `slot` (I/O
  only, else null), `field` (T/C sub-element, else null), `start` (first element, or word in
  the slot), `count`, `elem_size`, `tags`, and `items` `{"tag", "offset", "bit"}` ordered by
  offset, bit (none first) and tag name.

### `ab_pccc/decode`

- `input`: `{"params", "tags", "value"}`. The tags plan to exactly one block; `value` is the
  tagged value read for its address, in the shape the pycomm3 library gives it: a scalar for one
  element, a list for `{n}`, or `none`. N/B/S/I/O words come back signed.
- `expected`: `{"values": {"TAG": <value>}}`: words masked or sign-extended to the dtype, bits
  taken from the whole word, T/C bits already extracted (any non-zero is true), or a
  `decode_error`.

### `system_tags`

System and diagnostic tags ([`docs/spec/system-tags.md`](../../docs/spec/system-tags.md)): the tags for one state of the
engine (`kind: snapshot`), and the tags of a device after each event of a sequence (`kind: device_sequence`). `expected`
holds only the tags the vector is about; each has its `dtype` next to the tagged value. The shape of the state, the
events and the catalogue are in [`system_tags/README.md`](system_tags/README.md).

### `quality`

The one table of ADR-0006 that maps a quality to every interface. Two kinds of input:

- `{"op": "map", "quality": "<quality>", "ever_good": bool}` ->
  `{"opcua": <StatusCode as an integer>, "opcua_name": "UncertainLastUsableValue", "opcda": <byte>,
  "sparkplug": {"is_null": bool, "Quality": <byte>}, "subdevice": "Data" | "BadTags"}`.
  `ever_good` is whether the tag has a last good value (it decides between
  UncertainLastUsableValue and BadWaitingForInitialData for `stale`, and whether a Sparkplug
  metric can carry a value); it is ignored for `good`. Codes are those of OPC 10000-6 Annex A
  (`UA-Nodeset/Schema/StatusCode.csv`); the OPC DA byte doubles as the Sparkplug `Quality`
  property Ignition reads.
- `{"op": "worst", "qualities": ["<quality>", ...]}` -> `{"worst": "<quality>"}`, by
  bad_config > bad_decode > bad_comm > stale > good; the worst of none is good.

### `omron_fins/addresses`

KEPServerEX Omron FINS address parsing for CS1, CJ1 and CJ2. The syntax and ranges come from PTC's manual and the area codes
from Omron's W342; [`docs/protocols/omron-fins.md`](../../docs/protocols/omron-fins.md) §5 summarises them.

- `input`: `{"address", "dtype"?, "model"?}`.
  - `dtype` is an OpenTag name (`bcd16` and `bcd32` are KEPServerEX BCD and LBCD). Without it, the
    address's KEPServerEX default type applies.
  - `model` is `CS1`, `CJ1` or `CJ2` (default `CJ1`).
- `expected` for an accepted address:
  `{"area_code": "0x82", "word", "bit", "kind", "dims", "str_len", "str_order", "bcd", "words"}`.
  - `word` is the FINS word address on the wire: counter *n* is `0x8000 + n`, IR *n* is
    `0x0100 + n` and DR *n* is `0x0200 + n`.
  - `kind` is `word`, `bit`, `flag` or `string`.
  - `words` is how many elements a read covers.
- `expected` for a refused address: `{"error": "syntax" | "range" | "unsupported"}`, a category
  rather than a message.

### `melsec_mc/plan`, `melsec_mc/decode`

- plan `input`: `{"params", "tags"}`; `expected`: `{"blocks": [{device, start, count, head_number, last_number,
  describe, tags, items: [{names, offset, text, dtype, words, bit, dims, str_len, str_order}]}], "invalid"}`
  or `{"error"}` when the params are refused.
- decode `input`: `{"params", "tags", "reply": {"words": [u16, ...]}}` (tags plan to one block);
  `expected`: `{"values": {...}}`.

### `melsec_mc/frame`, `melsec_mc/reply`

- frame `input`: `{"params", "tags", "timeout_ms"}`; `expected`: `{"requests": [hex per block], "cpu_model": hex}`,
  the 3E binary request frames as the pymcprotocol library builds them.
- reply `input`: `{"frame": hex, "words": n}`; `expected`: `{"frame_error"}`, `{"end_code", "kind": "config"|"comm",
  "message"}` or `{"words": [...]}` (exactly `n` words, never zero-filled).

### `s7/plan`, `s7/decode`

- plan `input`: `{"params", "tags"}`; `expected`: `{"blocks": [{area, db, start, count, describe, tags, items:
  [{names, offset, text, dtype, kind, size, elements, bit, dims, str_len}]}], "invalid"}` or `{"error"}`. Blocks are
  per (area, DB) in the order C, DB, I, M, Q, T. `count` is bytes, or timers/counters for T/C.
- decode `input`: `{"params", "tags", "reply": {"bytes": hex}}` (tags plan to one block); `expected`: `{"values"}`.

### `s7/frame`, `s7/reply`

- frame `input`: `{"params", "tags", "pdu"}` (`pdu`: the negotiated PDU the blocks are split for, null = max_pdu);
  `expected`: `{"connection_request", "setup", "szl": [0x001C, 0x0011, 0x0424 requests], "requests": [[read var PDU hex per
  request] per block]}`; PDU references count from 1 per block (SZL and setup: 1).
- reply `input`: `{"pdu": hex, "word_len", "count"}` (an S7 reply PDU to a one-item read var); `expected`:
  `{"return_code", "data": hex}` (an item return code other than 0xFF has no data), `{"header_error", "message"}` or
  `{"bad_reply": reason}`.

### `ab_df1/frame`

DF1 full-duplex framing (`ab_df1` driver, D-120). Bytes are lower-case hex pairs separated by spaces.

- `input`: `{"check": "crc" | "bcc", "app": "<hex>"}` (the application bytes: DST SRC CMD STS TNS ...).
- `expected`: `{"frame": "<hex>"}`: `10 02`, the application bytes with every `10` doubled, `10 03`, then the
  BCC (two's complement of the byte sum) or the CRC-16/ARC over the unstuffed bytes plus ETX, low byte first,
  never stuffed. `{"error": "reason"}` for an unknown check.

### `ab_df1/receive`

- `input`: `{"check", "chunks": ["<hex>", ...]}`: one receiver fed the chunks in order; a frame may span chunks.
- `expected`: `{"events": [{"kind", "data", "reason"}], "noise": n}`. `kind` is `ack`, `nak`, `enq` (a DLE
  response symbol, inside or outside a frame), `frame` (`data` = the unstuffed application bytes) or `bad`
  (`reason` says why: check mismatch, DLE STX restart, invalid DLE pair, too short, too long; `data` = the bytes
  of a frame that failed its check). `noise` counts the bytes skipped outside frames. Or `{"error"}`.

### `ab_df1/request`

- `input`: `{"params", "tags"}` as for `ab_pccc/plan` (`ab_df1` plans with ab_pccc's planner); `params` may
  set `read_fnc` (`a2`, default, or `a1`).
- `expected`: `{"requests": [{"address", "tags", "fnc"}], "invalid"}`: per block, the PCCC function code and
  function data of the protected typed logical read (`fnc`, hex: FNC, byte count, file number, file type code,
  element, and the sub-element unless FNC A1 is allowed). `{"error"}` when the params are refused.

### `ab_df1/values`

- `input`: `{"params", "tags", "reply": "<hex>"}`. The tags plan to exactly one block; `reply` is the reply's
  data bytes.
- `expected`: `{"raw": <value>, "values": {"TAG": <value>}}`: `raw` is what pycomm3 returns for the block's
  address (a scalar, a list for several elements, or none), `values` each tag decoded from it as in
  `ab_pccc/decode`.

### Addresses, values and frames of the other drivers

`ads`, `bacnet_ip`, `enip`, `iec104` and `snmp` share a pattern; the test of the driver has the exact fields. For `dnp3` see
[its README](dnp3/README.md).

- `addresses`: `input` is `{"address"}`, with `dtype` where the meaning depends on it; `expected` is the parsed address or
  `{"error"}` with the kind of the error, not its text.
- `values`: `input` is the bytes (`hex`) or the raw value (`raw`) with the `dtype` of the tag; `expected` is `{"value"}` or
  `{"quality"}`.
- `frames`: bytes in hex with what they decode to, and for a request (`requests.json`) what it is built from.

### `reasons`

- `input`: `{"class", "error"}`: the class of a driver error (`CommError`, `ConnectionLost`, ...) and its text.
- `expected`: `{"reason"}`, one of the codes in `engine/crates/opentag-core/src/reasons.rs`.

### `timezones/device_time`

- `input`: `{"zone", "local"}`: an IANA name or a fixed offset, and a local time without one.
- `expected`: `{"ok": true, "utc", "fold"}` or `{"ok": false}` for a zone that does not exist. `fold` is `none`, `gap`
  (a time the clock skipped: read with the offset before the jump) or `ambiguous` (a time that came twice: the first
  one).

## Files with a shape of their own

They have no `format` and no `area`.

- **`config/`**: `{"document", "data"}` and for a refused one `expected_error`. [`schema/README.md`](../../schema/README.md)
  describes them.
- **`check/`**: `node` and `channels` are a configuration, `hints` what the validate route answers for it; the command line prints the `text` of each.
- **`derived/`** ([spec](../../docs/spec/derived-tags.md)): `functions.json` has expressions, each run on the plain path
  and in the script engine, which must agree; `window.json` has time windows with an injected clock (and those on the clock of the wall with its time);
  `totalizer_state.json` has contents of the state file and what the engine must make of them, a broken file included.
- **`kep_import/`**: `project_sample.expected.json` is what the importer makes of `tests/fixtures/project_sample.json`:
  the channels and devices without nulls and `generated_at`, the summary with its list of problems, the CSV of tags with
  the same address (D-177). `real_shape.expected.json` is the summary for `tests/fixtures/kep_real_shape.json`, which
  has the shape of a large real export with invented names.
- **`simulator/`**: see [its README](simulator/README.md).
- **`sparkplug/`** ([spec](../../docs/spec/payload-sparkplug.md)): payloads as base64 of their bytes, next to what they
  mean. They were computed on Google's protobuf library, not with this engine's codec. `proto_sha256` names the `.proto`
  they belong to. `sparkplug_b.desc` is the compiled schema; a test compares it with the one the build makes from
  `proto/third_party`.
- **`system_tags_catalogue.json`**: level, name, dtype, update class and presence of every system tag; see
  [`system_tags/README.md`](system_tags/README.md#the-catalogue).
- **`tag_generate/`**: a template and the tags it makes, or a text its refusal must contain.
- **`timezones/zones.json`**: two lists of names, `valid` and `invalid`.

## Adding or changing a vector

Edit the file by hand. A file made from the output of the code under test would bless its mistakes.

1. Work out `expected` from something other than the code under test: the specification or manual, a captured frame, a
   second implementation. If the specification does not say, settle it there first.
2. Add one line with a new `id` and a `description` that says what the vector is for. Run the test of the table above.
3. When behaviour changes on purpose, change every vector it touches in the same commit, look at each line of the diff,
   and say why in [`docs/decisions.md`](../../docs/decisions.md).
4. Names are invented and addresses are from the documentation ranges (`Plant A/PLC1`, `192.0.2.x`). Never data of a
   real site.

A few files can be made again, each with its own tool:

| Files | How |
|---|---|
| `enip/*` | `python3 tests/conformance/enip/make_vectors.py`; it has the values and an encoder of its own |
| `ads/frames/*` | `tests/conformance/ads/capture_frames.py`, with pyads 3.6.0 in a virtual environment |
| `iec104/frames/lib60870.json` | `tests/conformance/iec104/capture_frames.py`, against the lib60870-C station in `engine/drivers/iec104/tests/lib60870_peer` |
| `sparkplug/sparkplug_b.desc` | `OPENTAG_BLESS=1 cargo test -p opentag-north-sparkplug --test vectors descriptor`, after a new `.proto` |
| `kep_import/real_shape.expected.json` | `OPENTAG_UPDATE_GOLDEN=1 cargo test -p opentag-core --test kep_real_shape`; read the diff, this one is the importer's own output |

The first lines of each script say how it is run. The scripts that captured the BACnet and SNMP frames were not kept.
For more fragments like those of `dnp3/decode`, run `engine/drivers/dnp3/tests/opendnp3_peer.rs` with
`OPENTAG_DNP3_CAPTURE=<file>`: it appends what the opendnp3 station sends to that file.

## Reading an area in a test

`engine/crates/opentag-conformance` loads format 1, has the codec for the tagged values and compares. A test gives it
the area and a closure that turns `input` into a result in the shape of `expected`:

```rust
use opentag_conformance::run_area;

#[test]
fn reason_code_vectors() {
    run_area("reasons", |input| {
        let class = input["class"].as_str().ok_or("class")?;
        let text = input["error"].as_str().ok_or("error")?;
        Ok(json!({"reason": opentag_core::reasons::classify(class, text)}))
    });
}
```

`run_area` goes over the files in sorted order and refuses an unknown `format`, a wrong `area` and a duplicate `id`. It
runs every vector and fails once at the end, with the key, the description and the differences of each one that failed.
An area without vectors fails too, so a renamed directory cannot pass unnoticed.

A driver may keep the test in its own crate, as the drivers in the table do. Then it has to do the same: check `format` and
`area`, run every vector before it fails, and assert that there were some.

```bash
cd engine
cargo test -p opentag-conformance          # the areas read through run_area
```
