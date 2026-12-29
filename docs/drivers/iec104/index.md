# IEC 60870-5-104

![IEC 60870-5-104 settings in the New Device wizard](../../assets/drivers/iec104.png)
*The IEC 60870-5-104 settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*

![IEC 60870-5-104 live values](../../assets/drivers/iec104-values.png)
*The IEC 60870-5-104 device with live values in the web UI.*

![Browsing a IEC 60870-5-104 device](../../assets/drivers/iec104-browse.png)
*Browse tags: tick what you want and OpenTag writes the tag list for you.*


Driver `iec104`: a read-only **controlling station** (client) for RTUs, substation gateways and protection relays that speak
IEC 60870-5-104 over TCP (port 2404). It starts data transfer, interrogates the station, and keeps the latest value of every
information object the station reports, whether the station sends it spontaneously, periodically or in answer to an
interrogation.

!!! warning "Field-untested"
    The driver is tested against OpenTag's own station simulator, against **lib60870-C 2.4.1** (a mature CS 104 server
    written by someone else, run as a separate process in CI), and with frames captured from that server. **Nothing has
    run against a real RTU or relay.** Compare a value with the one the device shows before relying on the numbers. The
    KEPServerEX address syntax of the "IEC 60870-5-104 Client" driver has not been checked against a real export.

OpenTag never controls anything. The only ASDUs it sends are the general interrogation (C_IC_NA_1), the counter
interrogation (C_CI_NA_1, always with FRZ = 0: read, never freeze or reset) and the read command (C_RD_NA_1), besides the
link frames STARTDT, STOPDT, TESTFR and the S frame that acknowledges. Single, double and regulating-step commands, set
points, clock synchronisation, reset process and parameter commands cannot be built, and a test fails if the source names
them (ADR-0017, D-341).

## A device

```json
{
  "id": "RTU/Feeder1", "channel": "RTU", "name": "Feeder1", "driver": "iec104",
  "host": "10.0.0.20", "port": 2404,
  "params": {"common_addresses": [47], "time_zone": "Europe/Berlin"},
  "scan_ms": 1000,
  "tags": [
    {"name": "Voltage", "address": "47.1001", "dtype": "float32"},
    {"name": "Breaker", "address": "47.1003.SP", "dtype": "bool"},
    {"name": "Energy", "address": "47.1005.IT", "dtype": "int32"}
  ]
}
```

`host` and `port` are the station's TCP address. `common_addresses` lists the stations (ASDU common addresses) behind that
address; every one is interrogated, the common addresses the tags name are added to the list, and an address without a
common address means the first of the list (default `[1]`).

## Addresses

`[<CA>.]<IOA>[.<TYPE>][.<ATTRIBUTE>]`

- `CA` is the common address, 1 to 65534 (0 is unused, 65535 is the global address). `IOA` is the information object
  address, 0 to 16777215.
- `TYPE` says what the point must be: `SP`, `DP`, `ST`, `BO`, `NA`, `NB`, `NC`, `IT`, or an ASDU type name such as
  `M_ME_NC_1` (a name with a time tag, `M_ME_TF_1`, means the same measurand). A point of another kind reads as
  `bad_decode`. Without a type the point is read as whatever the station sends.
- `ATTRIBUTE`: `VALUE` (default), `FLAGS` (the quality octet), `IV`, `NT`, `SB`, `BL`, `OV` (one quality bit, a `bool`)
  and `TIME` (the station's time tag: epoch milliseconds in an `int64` or `float64` tag, ISO text in a `string` tag).

| Address | Meaning |
|---|---|
| `47.1001` | common address 47, object 1001, whatever type the station sends |
| `47.1001.M_ME_NC_1` or `47.1001.NC` | the same, which must be a short float |
| `1001.SP` | object 1001 of the device's first common address, which must be a single point |
| `47.1001.NT` | the "not topical" bit of that object (`bool`) |
| `47.1001.FLAGS` | the quality octet (an integer tag) |
| `47.1001.TIME` | the object's time tag |

`write:`, `set:`, `select:`, `cmd:`, `sync:`, `reset:`, `freeze:` and similar prefixes are refused when the address is
checked, with the reason ("this driver only reads"). The address vectors are `tests/conformance/iec104/addresses/`.

## Types, values and quality

| ASDU types | Family | Usual dtype | Value |
|---|---|---|---|
| 1, 2, 30 `M_SP_*` | single point | `bool` | on / off |
| 3, 4, 31 `M_DP_*` | double point | `bool` or `uint16` | `bool`: on (state 2); `uint16`: the state, 0 intermediate, 1 off, 2 on, 3 indeterminate |
| 5, 6, 32 `M_ST_*` | step position | `int16` | -64 to +63 |
| 7, 8, 33 `M_BO_*` | bitstring | `uint32` | the 32 bits |
| 9, 10, 34 `M_ME_*A/D` and 21 `M_ME_ND_1` | normalised | `float32`, `float64` | raw / 32768, -1.0 to 0.99997 |
| 11, 12, 35 `M_ME_*B/E` | scaled | `int16` | the 16-bit integer |
| 13, 14, 36 `M_ME_*C/F` | short float | `float32`, `float64` | IEEE 754 |
| 15, 16, 37 `M_IT_*` | integrated totals | `int32` | the counter reading |

Objects with `SQ = 1` (a run of consecutive addresses) are read like the others. M_EI_NA_1 (end of initialisation) makes the
driver interrogate again. Any other type is counted (`unknown_types` in the identity) and ignored.

| Station says | Tag quality |
|---|---|
| IV (invalid), OV (overflow), an invalid counter, a value that is not a finite number | `bad_decode` |
| NT (not topical) | `stale` |
| SB (substituted), BL (blocked) | `good` (the bits are available as `.SB` and `.BL`) |
| the point has a different type than the address names, or does not fit the dtype | `bad_decode` |
| the station finished a full interrogation and never reported the object | `bad_config` |
| no interrogation has finished yet | `stale` |
| the station refused the common address (COT 46) | `bad_config` for that station's tags |

### Time

An ASDU with a time tag gives the tag `source_ts` (CP56Time2a is converted with `time_zone`, UTC unless the setting says
otherwise: the standard does not say which zone a station uses, so ask the vendor). The SU bit tells which hour of the
repeated autumn hour it is. A time tag with its IV bit, or an implausible one, is replaced by the arrival time and counted
(`device_time_rejected`). CP24Time2a holds minutes only: the hour nearest to now is used (plus or minus 30 minutes).
`use_device_time: false` always uses the arrival time. The engine counts a tag's staleness from the read, not from the
station's time (`stale_by_read_time`).

The types of D-470: `int8` and `uint8` are integer types like the others (a value outside the range is `bad_decode`). A
`date` tag reads a point's `.TIME` (`1.1001.TIME`), the station's time tag as an instant in UTC. `bcd16` and `bcd32` are
refused when the tags are planned: the values of IEC 104 are binary.

## Parameters

| key | type | default | meaning |
|---|---|---|---|
| `common_addresses` | list of int 1-65534 | `[1]` | the stations that are interrogated |
| `originator_address` | int 0-255 | 0 | originator address sent in every request |
| `k` | int | 12 | most I frames sent and not yet acknowledged |
| `w` | int | 8 | received I frames after which an S frame is sent (not above `k`) |
| `t0_s` | seconds | 30 | establishing the TCP connection |
| `t1_s` | seconds | 15 | an I frame, STARTDT or TESTFR must be acknowledged within this time, or the connection is closed |
| `t2_s` | seconds | 10 | received I frames are acknowledged after this long (smaller than `t1_s`) |
| `t3_s` | seconds | 20 | idle time before a TESTFR is sent |
| `gi_interval_s` | int | 3600 | seconds between general interrogations (0: only at connect and after an end of initialisation) |
| `counter_interval_s` | int | 0 | seconds between counter interrogations (0: only at connect); sent only when a tag reads integrated totals |
| `gi_timeout_s` | seconds | 30 | an interrogation must be confirmed and terminated within this time |
| `time_zone` | IANA name | `UTC` | the zone of the station's time tags |
| `use_device_time` | bool | true | use the station's time tags as `source_ts` |
| `standby_connections` | list of str | `[]` | more connections to the **same station**, `host` or `host:port` each (IPv6 as `[2001:db8::7]:2404`), at most 7: a [redundancy group](#redundancy-group) |
| `standby_retry_s` | seconds | 10 | how long after it failed a connection that is not in use is opened again |
| `tls` | bool | false | speak [TLS](#tls) with a certificate on both sides (IEC 62351-3; the usual port is 19998) |
| `tls_server_name` | str \| null | null | the name or address in the station's certificate; null: the host of the connection |
| `ca_file` | str \| null | null | path of the certificates of the authorities that sign the station's certificate; needed with `tls` |
| `certificate`, `private_key` | str \| null | null | paths of OpenTag's certificate (with its chain) and key; needed with `tls` |
| `bind_address` | str \| null | null | local IP address to connect from (all connections of a group) ([more](../../driver_params.md#local-address-and-host-names)) |

The timers have the names and the defaults of IEC 60870-5-104 (k, w, t0 to t3). Fractions of a second down to 0.05 are
accepted for tests. The device's `timeout_ms` is not used by the link: t1 is.

## How it reads

- One connection, or several with a [redundancy group](#redundancy-group). After TCP connects the driver sends STARTDT act and waits for the confirmation (t1), then
  sends a general interrogation (QOI 20) for each common address, one at a time. The station answers with ACT_CON, the
  objects (cause 20) and ACT_TERM; a missing ACT_TERM is accepted once `gi_timeout_s` has passed with the objects in.
- The station's values are kept as they arrive: spontaneous (3), periodic (1), background (2) and interrogation (20 to 36,
  37 to 41 for counters) are all stored, so a read returns the latest value without asking the station. The next general
  interrogation is due after `gi_interval_s`.
- Sequence numbers are checked: a frame out of order, an acknowledgement for a frame that was never sent, more than `k`
  unacknowledged frames, or a STOPDT from the station closes the connection. The next scan reconnects.
- The `w` window and t2 decide when an S frame goes out; t3 sends TESTFR on an idle line; t1 expiry (nothing acknowledged)
  closes the connection.
- A station that refuses every common address blocks the device (a configuration error). One that refuses a common address
  makes that station's tags `bad_config`.
- `opentag-engine identity` (and **Test connection**) returns the common addresses, the number of objects known, and counters:
  `asdus`, `spontaneous`, `periodic`, `interrogations`, `counter_interrogations`, `initialisations`, `unknown_types`,
  `undecodable`, `device_time_rejected`.

## Redundancy group

Many stations have two network cards, or let the control centre in over two networks. In IEC 60870-5-104 these connections are a
**redundancy group**: all are open, one has data transfer.

```json
"host": "192.0.2.20", "port": 2404,
"params": {"standby_connections": ["198.51.100.20"], "t1_s": 5}
```

- `host` comes first, then the standbys in their order. OpenTag opens all of them, starts data transfer (STARTDT) on one and keeps the
  others alive with test frames (TESTFR, every `t3_s`).
- When the connection in use closes, or does not answer within `t1_s`, the next one that is open is started and the **station is interrogated
  again**. The tags keep their values and quality while that lasts. They get `bad_comm` only when no connection is left.
- So `t1_s` says how long a dead network goes unnoticed: with the default up to 15 s, after up to `t3_s` of silence.
- OpenTag does not go back by itself when the first connection returns. It is a standby then.
- The log has `iec104.switchover`, `iec104.standby_lost` and `iec104.standby_ready`. `identity` and **Test connection** list the
  connections with their state and count the switch-overs.

**A redundancy group or a second address?** Use `standby_connections` for the connections of **one** station, which knows all of them and has the
same data on each. For two separate stations or gateways, or a station that lets only one connection in, do not: give the
device [other addresses](../../configuration/paths.md) (`hosts`), which are tried only after the first has failed
([D-767](../../decisions.md)). A device cannot have both: the configuration is refused, because the standbys belong
to the station at `host`.

## TLS

```json
"host": "192.0.2.20", "port": 19998,
"params": {
  "tls": true,
  "ca_file": "/etc/opentag/iec104/ca.pem",
  "certificate": "/etc/opentag/iec104/opentag.pem",
  "private_key": "/etc/opentag/iec104/opentag.key"
}
```

- **Both sides show a certificate.** OpenTag accepts a station whose certificate an authority in `ca_file` signed, and shows its own. There is no
  setting that skips the check.
- The certificate of the station has to have the host of the connection, name or IP address, as a *subject alternative name*. The common name
  does not count. If it has another name in it, say which in `tls_server_name`.
- TLS 1.2 and 1.3, with ECDHE key exchange and AES-GCM or ChaCha20-Poly1305. A station that has only the older suites without ECDHE, or
  wants to renegotiate, does not work. Keys may be RSA (2048 bits or more), ECDSA P-256 or P-384, or Ed25519. Some stations take RSA only.
- PEM or DER files; the key has no passphrase, so let only the user of the engine read it.
- **The files are chosen on the computer of the engine,** with `opentag-engine config import project.json`. The web UI and the API show the paths and
  change everything else, but refuse a path that the project does not have yet. Exports have the paths and never what is in the files.
- The files are read again for every connection. After a certificate was renewed, the next connection uses it.
- `tls` holds for the standby connections, too.

## Browsing and generating tags

**Browse tags** (and **Auto-generate tags**), or `opentag-engine browse RTU/Feeder1`, list what the station reported in its
general interrogation: a folder per common address, an entry per information object with its type, current value and
quality in the description. A tag generated from it has the address `CA.IOA` and a dtype that follows the family (`bool`,
`uint16` for a double point, `int16`, `uint32`, `float32`, `int16`, `int32`). Browsing asks for a counter interrogation too,
so counters are listed. An object the device already has a tag for is marked. The station is the only source: an object
that is not in its interrogation answer cannot be found.

## Importing from KEPServerEX

A device of the KEPServerEX driver "IEC 60870-5-104 Client" is imported as `iec104` (port 2404 unless it names another).
The host, the port, the common address, k, w, the timers, the originator address and the interrogation periods are taken over
([which key becomes what](../../driver_params.md)). The keys are **not verified against a real export**, and
the report says so. It also names what is left out: clock synchronisation, the test command, and the time zone, which you set as `time_zone`. The tag addresses are converted with the table of PTC's manual (2025, pages 18 to 23); the tag CSV of such a device, too:

| KEPServerEX | OpenTag |
|---|---|
| `M_SP`, `M_DP`, `M_ST`, `M_BO` (`M_DP.200.Value`) | `200.SP`, `200.DP`, `200.ST`, `200.BO` |
| `M_ME_NV`, `M_ME_SV`, `M_ME_FV` | `700.NA`, `700.NB`, `700.NC` |
| `M_IT.800.Value` | `800.IT` |
| `.Timestamp` | `.TIME` |
| `.QualityDesc` | `.FLAGS` (not for a counter) |
| `.CurrentValue`, `.CurrentTimestamp`, `.CurrentQualityDesc` | the same as without `Current`: OpenTag keeps the newest value |

Imported disabled, with the address and a line in the report: `C_*` and `Command.*` (OpenTag never sends a command), one bit
of a bit string (`M_BO.4.Value.0`), `COT`, `Transient`, and `SQ` and `QualityDesc` of a counter. An address in another form is
kept as it is.

## Limits

- Controlling station only (client). The IEC 104 server for SCADA is a separate feature: [IEC 60870-5-104 server](../../northbound/iec104-server.md).
- No commands of any kind, no clock synchronisation, no parameter loading, no file transfer, no reset process.
- Redundancy groups and TLS are tested against the simulator and lib60870-C only. Certificate revocation lists are not read.
- Not read: types outside the table above (protection events 38 to 40, packed status 20, 31's variants of other profiles,
  commands echoed by a station); they are counted and ignored.
- Tested against the simulator and lib60870-C only; a real device may differ in its time zone, in how it terminates an
  interrogation, in the quality bits it sets and in the object addresses it exposes.

## Array tags: none (D-507)

An IEC 60870-5-104 point is one information object with its own address, delivered by interrogation or
spontaneously. There is no array of information objects: make one tag per information object address. That costs no
extra request, because an interrogation returns every point of the station.
A tag with `array` on this driver is refused when the project loads, with this advice in the message.
