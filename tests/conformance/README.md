# Conformance vectors

Language-neutral test vectors for the pure functions both engines must agree on
([ADR-0014](../../docs/adr/0014-conformance-by-simulators-and-vectors.md)). They are generated
from the Python reference, checked by a Python test, and consumed by the Rust engine's tests.
A vector is one input and the exact output the Python reference produces for it.

> **Status: frozen data.** The Python reference (`vectors.py`, `reference.py`), the generators (`scripts/gen_conformance*.py`)
> and the Python checks were removed with the Python engine (D-159). The vectors are now ordinary committed files, edited by
> hand, and the Rust tests read them. Where this page says "generated", "Python reference" or names a script, read it as how
> the files were produced; they are the definition now. The directories without a Rust reader are listed in
> `docs/plan/python-removal.md`.


```
tests/conformance/
  README.md            this file: layout, format, regeneration, how an engine consumes them
  vectors.py           Python loader + value codec (the format, nothing protocol-specific)
  reference.py         Python reference adapter per area: input -> output
  modbus/plan/*.json   Modbus block planning (D-005, D-006)
  modbus/decode/*.json Modbus register/bit decoding (D-006)
  scaling/*.json       tag scaling (linear, sqrt, clamps, negate)
  payload/*.json       SubDevice JSON payload bytes (D-017)
  payload/iotgw/*.json KEPServerEX IoT Gateway JSON payload bytes (docs/spec/payload-iotgw-json.md)
  ab_logix/plan/*.json   Allen-Bradley Logix/Micro800 read groups and packing (D-008, D-025)
  ab_logix/decode/*.json Logix values coerced to the configured dtype
  ab_pccc/plan/*.json    PCCC (SLC/MicroLogix) address parsing and file blocks (D-008, D-027)
  ab_pccc/decode/*.json  PCCC words, bits, floats, strings and T/C sub-elements
  system_tags/*.json   system and diagnostic tags: engine state -> tags, device event sequences (docs/spec/system-tags.md)
  system_tags_catalogue.json  every system tag as data (level, name, dtype, update class, presence)
  quality/*.json       quality -> OPC UA StatusCode, OPC DA byte, Sparkplug, SubDevice JSON; worst-of (ADR-0006)
  omron_fins/addresses/*.json  KEPServerEX Omron FINS address parsing (#13, #166; no Python driver, see below)
  snmp/addresses/*.json    SNMP OIDs: numbers, names with an index, `next:`, refused write prefixes (D-361)
  snmp/values/*.json       SNMP values to opencap values and quality (D-363)
  snmp/frames/*.json       SNMP v2c replies captured from net-snmp's snmpd and what they decode to (D-362)
  ads/addresses/*.json     ADS symbol, index group and offset, and `%M` addresses; refused write prefixes (D-382)
  ads/values/*.json        ADS values to opencap values and quality (D-384)
  iec104/addresses/*.json  IEC 104 `[CA.]IOA[.TYPE][.ATTR]` addresses; refused write prefixes (D-343)
  iec104/frames/*.json     IEC 104 ASDUs to decoded objects: captured from lib60870-C 2.4.1 (`lib60870.json`), hand-laid-out types, SQ, quality bits, CP24/CP56 edge cases, control ASDUs, unreadable ones, and APCI frames (D-342, D-348)
  ads/frames/*.json        ADS request frames as Beckhoff's AdsLib builds them, and pyads server replies with what they decode to (D-383)
  enip/addresses/*.json    EtherNet/IP `asm:`, `attr:` and `all:` addresses; refused write prefixes (D-519)
  enip/values/*.json       bytes of a CIP reply to opencap values and quality (D-520)
  enip/frames/*.json       EtherNet/IP and CIP request frames and replies, built by `make_vectors.py` with an independent encoder (not captured from a device) (D-521)
  dnp3/addresses/*.json    DNP3 point addresses, opencap and KEPServerEX forms (D-325); see dnp3/README.md
  dnp3/decode/*.json       DNP3 response fragments captured from opendnp3 and their points (D-321)
  melsec_mc/plan/*.json    MELSEC MC address parsing, block planning, params (D-054, D-055)
  melsec_mc/decode/*.json  MELSEC words to values
  melsec_mc/frame/*.json   MC 3E batch-read request bytes as pymcprotocol builds them (needs pymcprotocol)
  melsec_mc/reply/*.json   MC 3E reply checks, end codes and their config/comm classification
  s7/plan/*.json           S7 address parsing, block planning per area/DB and PDU span, params (D-049, D-051)
  s7/decode/*.json         S7 block bytes to values (byte order, BCD timers and counters, strings)
  s7/frame/*.json          S7 connection request, setup communication, read var (split by the negotiated PDU) and SZL frames as python-snap7 builds them (needs python-snap7)
  s7/reply/*.json          S7 read var replies: data, item return codes, header errors, malformed replies

  ab_df1/frame/*.json    DF1 frames: DLE stuffing, BCC, CRC-16 (#68)
  ab_df1/receive/*.json  the DF1 receiver: frames, ACK/NAK/ENQ symbols, noise, bad and split frames
  ab_df1/request/*.json  PCCC typed reads (FNC A2/A1) for planned DF1 blocks
  ab_df1/values/*.json   DF1 reply bytes to pycomm3-shaped values and decoded tags
  config/              config model fixtures: an older, separate format, see config/compare.py
  simulator/vectors.json  simulator driver address grammar and values (D-071); see simulator/README.md
```

Generator: [`scripts/gen_conformance.py`](../../scripts/gen_conformance.py) (Allen-Bradley inputs
in [`scripts/gen_conformance_ab.py`](../../scripts/gen_conformance_ab.py), DF1 inputs in
[`scripts/gen_conformance_df1.py`](../../scripts/gen_conformance_df1.py)).
Python checks: [`tests/unit/test_conformance_vectors.py`](../unit/test_conformance_vectors.py) (every
vector, every area) and [`tests/unit/test_conformance_ab.py`](../unit/test_conformance_ab.py).

## File format

Every `*.json` file under an area directory has this shape (format 1):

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

- `area` equals the file's directory relative to `tests/conformance/`.
- `id` is unique in its file and matches `[a-z0-9][a-z0-9_.-]*`. A vector's global key is
  `<file without .json>/<id>`, e.g. `modbus/plan/merge_and_gaps/contiguous`: use it in test names
  and failure messages, together with the `description`.
- One vector per line, so a behaviour change shows up as a one-line diff per affected vector.
- A loader must refuse a `format` it does not know rather than guess.

### Values

Tag values (decoded values, scaling inputs and outputs, payload snapshot values) use a tagged
encoding that keeps the exact type and bits. Plain JSON cannot tell `1` from `1.0`, has no NaN
or infinity, and many parsers lose integers above 2^53 or the last bit of a double.

| encoding                              | meaning                                                      |
|---------------------------------------|--------------------------------------------------------------|
| `{"t":"none"}`                        | no value                                                     |
| `{"t":"bool","v":true}`               | boolean                                                      |
| `{"t":"int","v":"-32768"}`            | integer as decimal text, any size (uint64 and int64 included)|
| `{"t":"float","v":"0.1"}`             | IEEE-754 double as Python `repr()`: the shortest text that parses back to the same double; also `"nan"`, `"inf"`, `"-inf"`, `"-0.0"`, `"1e+16"` |
| `{"t":"str","v":"text"}`              | string                                                       |
| `{"t":"list","v":[...]}`              | array tag; nested lists for 2-D arrays                       |
| `{"t":"decode_error","v":"reason"}`   | a per-tag decode failure (Python `DecodeError`)              |

The payload golden file `engine/crates/opencap-north/tests/golden/payload_cases.json` uses the
same encoding (without `decode_error`).

Numbers in configuration objects (`params`, `scale`, `cfg`) are plain JSON numbers. The
generator only writes ones that every JSON parser reads back exactly (at most 15 significant
digits, decimal exponent within ±22); anything that needs exact bits is a tagged value.

### Comparing

An engine compares its result with `expected` structurally: object keys unordered, arrays in
order, strings and numbers exact, encoded values by their text (so `-0.0` differs from `0.0`,
an int never equals a float, and `"nan"` equals `"nan"`). Every field of `expected` is part of
the contract, error and reason texts included: they are user-visible (plan report, UI, logs),
and the Rust port already mirrors them. If an engine cannot match a vector, that is a bug in
one engine; fix it, in Python too (separate issue) if Python is the wrong one. Never skip a
vector silently.

## Areas

Each area defines the `input` an adapter receives and the `expected` it must produce.
`reference.py` is the Python adapter for each and the executable definition of these rules.

### `modbus/plan`

Planning of a `modbus_tcp` device (`modbus_rtu` shares the same planner).

- `input`: `{"params": {...}, "tags": [{"name", "address", "dtype", "enabled"?}]}`.
  `params` is the device's `params` mapping exactly as it would appear in `devices.json`
  (unknown keys ignored, `null` = default, `0`/`1` accepted for booleans). Tags are config
  `Tag` objects; `enabled` defaults to `true`.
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
  client libraries return them. Replies may be shorter or longer than the block.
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
  `device` is a config `Device` (fields at their default are omitted, as in `devices.json`);
  `values` maps tag name to `{"value": <value>, "quality": "good|bad_comm|bad_config|bad_decode|stale",
  "source_ts": "<ISO-8601 with offset>" | null}` (the cache snapshot); `cfg` is the full
  `PayloadCfg`; `now` (ISO-8601) is the time used when no tag is good.
- `expected`: `{"bytes": "..."}`, the UTF-8 text of the encoded payload. The message contains
  `"FirmVersion":"<firm_version>"`; an engine with another release number replaces that one
  field before comparing, as the payload golden test does.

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
  refused (when the driver is built or the plan made). Each block is one `plc.read(*names)`:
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
  tagged value: the list `plc.read(*names)` returned, aligned with the block's `reads` (a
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
  tagged `.value` pycomm3 returned for its address: a scalar for one element, a list for `{n}`,
  or `none`. N/B/S/I/O words come back signed.
- `expected`: `{"values": {"TAG": <value>}}`: words masked or sign-extended to the dtype, bits
  taken from the whole word, T/C bits already extracted (any non-zero is true), or a
  `decode_error`.

### `system_tags`

System and diagnostic tags ([`docs/spec/system-tags.md`](../../docs/spec/system-tags.md) §13). Two kinds
of `input`, told apart by `kind`; `expected` holds only the tags the vector is about (the full list
would be some 200 tags per device). Values use the tagged encoding above, next to their `dtype`
(`bool`, `uint32`, `uint64`, `float64`, `string`, `datetime`, `string_array`). `datetime` is an ISO-8601
UTC string with milliseconds and `Z`, or `none`. `system_tags_catalogue.json` (one level up) lists
every tag, and a test compares it with the Python engine's table and with the spec.

- `snapshot`: `{"kind", "state", "paths": [...], "absent": [...]}` ->
  `{"tags": {"<path>": {"dtype", "value"}}, "absent": [...]}`: the engine's tag for each listed path,
  and those `absent` paths that really are absent (no tag at the path or below it).


`state` is the engine state at one instant:

```json
{
  "now": "2026-11-18T10:00:00.000Z",
  "node": {"product_version": "0.1.0", "engine": "python", "instance": "opencap-1",
           "project_name": "config", "project_title": "", "project_revision": "…",
           "start_time": "…Z", "timezone": "Asia/Kolkata",
           "sessions": [{"server": "opcua_server", "kind": "opcua_server", "name": "SCADA B"}],
           "redundancy": null},
  "north": [{"name": "mqtt", "kind": "mqtt", "enabled": true, "connected": true, "published": 10,
             "last_error": null,
             "outbox": {"messages": 0, "bytes": 0, "oldest": null, "max_bytes": 2147483648,
                        "full": false, "disk_free_bytes": null, "disk_low": false,
                        "available": true, "dropped": 0, "forward_mode": null}},
            {"name": "opcua_server", "kind": "opcua_server", "enabled": true, "running": true,
             "clients": 1, "last_error": null}],
  "channels": [{"name": "Plant A", "enabled": true, "description": null,
                "in_flight": 0, "max_in_flight": 1,
                "devices": [{"name": "PLC1", "enabled": true, "driver": "modbus_tcp",
                             "host": "192.0.2.10", "port": 502, "params": {},
                             "scan_ms": 1000, "timeout_ms": 3000, "retries": 2,
                             "demote_after": 3, "demote_for_ms": 30000, "description": null,
                             "tags_enabled": 10, "tags_scanned": 10, "counts_bytes": false,
                             "status": {"state": "ok", "consecutive_failures": 0,
                                        "error_since": null, "last_good": "…Z", "errors": 0,
                                        "last_error": null, "cycle_ms": 12.5,
                                        "connected": true, "last_connect_failed": false},
                             "counters": {"ok": 0, "timeout": 0, "conn_error": 0,
                                          "bad_config": 0, "error": 0, "failed_reads": 0,
                                          "overruns": 0, "rx_bytes": 0, "tx_bytes": 0}}]}]
}
```

- Device settings are the *effective* values (overrides and `serial_ports` applied); a missing
  device setting takes the `poller.yaml` default of `DeviceDefaults`; a missing serial param
  takes the driver default (`baudrate` 19200, `bytesize` 8, `parity` `N`, `stopbits` 1;
  `transport` `tcp` for `modbus_rtu`, `unmapped` for `ab_df1`).
- `status` is the device's health plus the two fields of spec §9; it is ignored (and may be
  `null`) for a disabled device or a device on a disabled channel.
- `counters` are the process-lifetime counters behind `/metrics`; missing keys are 0.
- An agent's `outbox` is present only for durable agents.


- `device_sequence`: `{"kind", "device", "start", "steps": [{"at", "event", "error"?, "cycle_ms"?, "observe"?}]}`
  -> `{"steps": {"<index>": {"<name>": {"dtype", "value"}}}}`: for each step that has `observe` (device
  `_System` tag names, no path), the tags after that step's event.

Events, applied in order at their `at` time (monotonic time = seconds since `start`):

| Event | Effect |
|---|---|
| `connect_ok` | `connected` true, `last_connect_failed` false |
| `connect_failed` | `connected` false, `last_connect_failed` true |
| `cycle_good` | `DeviceHealth.record_good`; `error_since` cleared; `last_error` = the step's `error` (null when absent: a fully good cycle clears it) |
| `cycle_failed` | `error_since` = `at` if no failure run is open; `DeviceHealth.record_failure`; `last_error` = `error`; a demotion (or re-demotion) drops the connection |
| `cycle_neutral` | health unchanged; `last_error` = `error` when given |
| `tick` | time passes |

`cycle_ms`, when given, becomes `_CycleMs`. `observe` lists device `_System` names (no path),
evaluated at the step's `at`, after the event.


The inputs are generated from hand-written cases in `scripts/conformance_system_tags/*.json`, which
also carry the values the spec says; `tests/conformance/system_tags/test_system_tag_vectors.py` checks
the engine against those, so regenerating cannot bless a wrong reading of the spec.

### `quality`

The one quality mapping table of ADR-0006 (`opencap.core.quality`). Two kinds of input:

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

KEPServerEX Omron FINS address parsing for CS1, CJ1 and CJ2. The syntax and ranges come from
PTC's manual and the area codes from W342; `docs/protocols/omron-fins.md` §5 summarises them.

There is no Python FINS driver (Rust-first, ADR-0002), so the reference is the FINS simulator's
own parser (`tests/helpers/fins_sim.py`). Each case in `scripts/gen_conformance_fins.py` also
carries a hand-written expectation, and `tests/unit/test_fins_sim.py` checks that the generated
files equal it.

- `input`: `{"address", "dtype"?, "model"?}`.
  - `dtype` is an opencap name, plus `bcd16`/`bcd32` for KEPServerEX BCD/LBCD. Without it, the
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
  the 3E binary request frames (generated through pymcprotocol).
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

DF1 full-duplex framing (`ab_df1` driver, D-037). Bytes are lower-case hex pairs separated by spaces.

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

## Regenerating

```bash
python scripts/gen_conformance.py            # rewrite the files from the current Python code
python scripts/gen_conformance.py --check    # exit 1 if a file is stale, missing or extra
```

The inputs live in the generator (directed cases, one behaviour each, plus seeded random
mixes); every `expected` is computed by `reference.py`. `tests/unit/test_conformance_vectors.py`
fails when the files and the Python code disagree, and also breaks the reference on purpose
(a flipped word order, a wrong bit gap, ...) to prove the vectors catch it. After a deliberate
behaviour change, regenerate, review the diff vector by vector, and name in the PR the engine
issue that ports the change. Never edit a vector file by hand.

Inputs use invented names and documentation addresses only (`Plant A/PLC1`, `192.0.2.x`).

## Consuming the vectors from another engine

1. Walk `tests/conformance/<area>/*.json` for each area you support, in sorted file order.
2. Parse each file, refuse an unknown `format`, check `area` and unique ids (`vectors.py` is
   the reference loader, ~100 lines).
3. Run your adapter for the area on `input`, compare with `expected` as described above.
4. Collect every failure and report its key, `description` and a diff, then fail once at the
   end, so one run shows the whole picture.

The Rust harness is `engine/crates/opencap-conformance` (`cargo test -p opencap-conformance`):
a generic loader and `run_area` plus one adapter per area in its `tests/`. It covers Modbus,
scaling and payload (#40); Allen-Bradley follows in #43. A new area is one adapter closure.

## kep_import

`kep_import/project_sample.expected.json`: what the importer must produce for `tests/fixtures/project_sample.json`
(devices.json without nulls and `generated_at`, the summary with its problem list, the same-address CSV). It was
generated by the Python importer before its removal and checked against the Rust one on several hundred mutated
exports (D-177); `opencap-core/tests/kep_import.rs` runs it.
