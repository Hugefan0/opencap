# IEC 60870-5-104 server

OpenTag can serve its tags as an **IEC 60870-5-104 controlled station** (an outstation, "slave"), so that a utility SCADA master
(Geo SCADA, VTScada, zenon and the like) reads them over TCP port 2404 with quality flags and CP56Time2a time tags. It is
**read-only**: a master can start data transfer, interrogate, read an object and receive spontaneous changes; **every command it
sends** (single, double and regulating-step commands, set points, bitstrings, clock synchronisation, reset process, parameters,
file transfer) is answered with a negative confirmation, and nothing reaches the tag store or a PLC (ADR-0008, ADR-0017).

It is off by default. It runs on the active node of a redundant pair only; a standby does not listen, so a master that retries
finds the other node.

!!! warning "Not tried with a commercial master"
    The server is tested against OpenTag's own IEC 104 client driver, against raw frames written from the standard, and in CI
    against **lib60870-C 2.4.1** (a mature CS 104 master written by someone else, run as a separate process). **No Geo SCADA,
    VTScada, zenon or other SCADA master has connected to it.** Check a value in the master against the one OpenTag shows
    before relying on the numbers.

## Configure

In `node.yaml`:

```yaml
iec104_server:
  enabled: true
  bind: 127.0.0.1          # default; anything else needs allow_remote: true
  port: 2404
  common_address: 1        # the station of every entry that names none
  time_zone: UTC           # the zone of the time tags sent
  map:
    - {tag: "Water Plant.Tank1.Level_pct",  ioa: 1001, type: M_ME_NC_1, deadband: 0.5}
    - {tag: "Water Plant.Tank1.Temp_C",     ioa: 1002, type: M_ME_NB_1}
    - {tag: "Water Plant.Tank1.Pump1_Run",  ioa: 2001, type: M_SP_NA_1}
    - {tag: "Water Plant.Tank1.Valve1_Pos", ioa: 2002, type: M_DP_NA_1, group: 1}
    - {tag: "Water Plant.Tank1.Energy_kWh", ca: 2, ioa: 3001, type: M_IT_NA_1}
```

| Setting | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Start the server. |
| `bind`, `port` | `127.0.0.1`, `2404` | Where it listens. |
| `allow_remote` | `false` | Required to bind to anything but loopback. IEC 104 has no authentication or encryption of its own: use [`tls`](#tls). |
| `allowed_clients` | `[]` | Master IP addresses that may connect (exact addresses); empty: any. Use it, and a firewall, on a network. |
| `max_connections` | `8` | More connections are closed at once. Every connection can have data transfer started, except in a redundancy group. |
| `redundancy_groups` | `[]` | Clients of which one connection at a time has data transfer: [below](#redundancy-groups). |
| `tls` | off | `enabled`, `ca_file`, `certificate`, `private_key`: [below](#tls). |
| `common_address` | `1` | The common address (the station, 1 to 65534) of an entry that names none. |
| `k`, `w` | `12`, `8` | At most `k` I frames are sent and not yet acknowledged (the server waits when the window is full); an S frame acknowledges after `w` received I frames (`w` is not above `k`). |
| `t1_s`, `t2_s`, `t3_s` | `15`, `10`, `20` | The standard's timers: a frame not acknowledged within `t1_s` closes the connection; received frames are acknowledged after `t2_s` (shorter than `t1_s`); a test frame goes out after `t3_s` of silence. |
| `time_zone` | `UTC` | The zone of the CP56Time2a time tags. The standard does not say which zone a station uses: ask the master's vendor, and set the master to the same. The summer-time bit follows the zone. |
| `time_tags` | `true` | Send a spontaneous change with a CP56Time2a time tag. |
| `event_queue` | `10000` | Spontaneous changes held per connection while the master is slow; the oldest are dropped (and counted) beyond this. |
| `periodic_s` | `0` | Every this many seconds send every measurand with cause 1 (cyclic). 0: off. |
| `background_s` | `0` | Every this many seconds send every point but the counters, slowly, with cause 2 (background scan). 0: off. |
| `map` | `[]` | The point map. |

A map entry: `tag` is `<channel>.<device>.<tag>` as in the OPC UA address space; `ca` the common address (default
`common_address`); `ioa` the information object address, 1 to 16777215; `type` the ASDU type (below); `group` an interrogation
group, 1 to 16 (for a counter, a counter group 1 to 4); `deadband` for measurands. A common address with an object address is
used once. A mistake is refused when the file loads, a map entry whose tag is not in the project (a device was renamed or
removed) is skipped with a log line (`iec104_server_tag_not_in_project`) instead of stopping the server.

## Redundancy groups

A control centre often connects more than once: over two networks, or from a pair of computers. Say which addresses belong together:

```yaml
iec104_server:
  redundancy_groups:
    - {name: Control centre, clients: [192.0.2.5, 198.51.100.5]}
    - {name: Backup centre, clients: [203.0.113.5]}
```

- Of the connections of a group **one** has data transfer: the one that sent STARTDT last. The one before stays open and answers test
  frames, and gets no data. A request on it closes it, as the standard says for a stopped connection.
- A master interrogates after it switched, and gets every value as it is now. Changes that waited for the old connection are not sent
  again over the new one, so a value that changed twice in that moment is seen once.
- Each group is on its own, and so is each connection of a client in no group.
- `clients` are exact IP addresses. An address is in one group only, and in `allowed_clients` when that is set.
- A switch-over is logged (`iec104_server.switchover`) and counted in the status.

## TLS

```yaml
iec104_server:
  port: 19998                                   # the usual port of IEC 104 over TLS
  bind: 0.0.0.0
  allow_remote: true
  tls:
    enabled: true
    ca_file: /etc/opentag/iec104/ca.pem         # who signs the certificates of the masters
    certificate: /etc/opentag/iec104/server.pem # with the chain
    private_key: /etc/opentag/iec104/server.key # without a passphrase
```

- **Both sides show a certificate** (IEC 62351-3). A master without one that an authority in `ca_file` signed is not let in, and neither is one
  without TLS. That is logged as `iec104_server.tls_refused`.
- TLS 1.2 and 1.3, with ECDHE key exchange and AES-GCM or ChaCha20-Poly1305, and no renegotiation.
- A certificate with an RSA key (2048 bits or more) suits most masters; some refuse ECDSA. Give it the address of the server as a *subject alternative name*.
- The server does not start when it cannot use the files, and says which one. They are read again for every connection, so a renewed
  certificate needs no restart.
- The three paths change on the computer of the engine only (`opentag-engine config set iec104_server.tls.ca_file …`), like every path
  in the settings. No export has the key in it.

## Types and values

| `type` | Time-tagged name (same entry) | The tag's value |
|---|---|---|
| `M_SP_NA_1` single point | `M_SP_TB_1` | a bool; a number is on when it is not 0 |
| `M_DP_NA_1` double point | `M_DP_TB_1` | a bool (on is state 2, off is 1) or the state 0 to 3 |
| `M_ST_NA_1` step position | `M_ST_TB_1` | an integer -64 to 63 |
| `M_BO_NA_1` bitstring | `M_BO_TB_1` | an integer, as its 32 bits (a negative `int32` as two's complement) |
| `M_ME_NA_1` normalised | `M_ME_TD_1` | a fraction -1.0 to 0.99997 (value x 32768) |
| `M_ME_NB_1` scaled | `M_ME_TE_1` | an integer, a float is rounded; -32768 to 32767 |
| `M_ME_NC_1` short float | `M_ME_TF_1` | a float (32 bit) |
| `M_IT_NA_1` integrated totals | `M_IT_TB_1` | an integer, 32 bit, sequence 0, no carry |

The two names of a type are one entry. The time tag follows from what is sent, not from the name: an answer to an interrogation or a
read carries no time tag (as the standard's interrogation types), a spontaneous change carries the source time of the tag value
as CP56Time2a (`time_tags: false` turns it off). A value the type cannot hold (text for a float, 70000 for a scaled value, a
float that is not a number) is never sent as a good value: the nearest value of the type goes out with the invalid bit (IV),
and the overflow bit (OV) for a measurand out of range.

### Quality

| OpenTag quality | Bits sent |
|---|---|
| `good` | none |
| `bad_comm` | not topical (NT) and invalid (IV), the last value |
| `stale`, with a value | not topical (NT), the last value |
| never read, or not in the tag store | IV and NT, value 0 |
| `bad_config`, `bad_decode` | IV |

The substituted (SB) and blocked (BL) bits are never set: the tag store has no such state. A counter has the IV bit only.

## What a master gets

| Request | Answer |
|---|---|
| STARTDT, STOPDT, TESTFR | confirmed; TESTFR also while stopped. An I frame while data transfer is stopped, a sequence number out of step and an acknowledgement of a frame never sent close the connection. |
| General interrogation (C_IC_NA_1), station (QOI 20) or group 1 to 16 (QOI 21 to 36) | activation confirmation, the points of the station or the group in the order of their object addresses with cause 20 (21 to 36), termination. Counters are not in it. The global address 65535 interrogates every station. |
| Counter interrogation (C_CI_NA_1), request 1 to 5, freeze 0 | activation confirmation, the counters with cause 37 (38 to 41 for a group), termination. A freeze or a reset (FRZ not 0) is answered negatively: this server only reads. |
| Read (C_RD_NA_1) | the object with cause 5; cause 47 (no such object) or 46 (no such station), negative. |
| Spontaneous | a change of a point's value or quality bits, with cause 3; a measurand with a `deadband` only when it moved by more than that since the last value sent. Counters are not sent spontaneously. |
| Cyclic, background | with `periodic_s` and `background_s`, causes 1 and 2. |

## Commands are refused

Every control-direction ASDU the master can send is answered with the request's own octets and the cause of transmission 7
(activation confirmation) with the P/N bit set: single command (C_SC_NA_1), double command, regulating step, the three set
points, bitstring command, their time-tagged forms (58 to 64), **clock synchronisation (C_CS_NA_1)**, test command, reset
process, delay acquisition, the parameter commands (110 to 113) and the file transfer ASDUs (120 to 127). A deactivation gets cause 9
(P/N), any other cause 45 (unknown cause, P/N). A type the server does not know at all gets cause 44. The originator address, the test
bit, the common address and the object come back as sent, so the master can match the answer to its request. The refusal is logged
(`iec104_server_command_refused`, with the peer, the type and the common address) and counted; the server's own clock and the tag store
are never set from a master.

Some masters raise an alarm on a negative confirmation of their periodic clock synchronisation: switch the synchronisation off in the master
for this station, or accept the alarm. There is no setting that turns a command on.

## Check it

```bash
opentag-engine check --config /etc/opentag          # the map is validated with the rest of node.yaml
```

With the IEC 104 client of another stack, for example lib60870's `simple_client`, or OpenTag's own `iec104` driver on a second
node (a device with `host` and `port` of this server and a tag `1.1001`).

The server logs `iec104_server_started` (with the number of mapped and skipped points and of stations), each connection
(`iec104_server_data_transfer`, `iec104_server_disconnected` with the reason) and `iec104_server_stopped` (connections, interrogations, refused
commands, spontaneous objects, dropped changes).

## Status

The node says whether the server listens, what it serves, which masters are connected and what it has done, and why it is not
listening when it is not. The settings stay in `node.yaml`; nothing here changes them.

- **Web UI:** the [North servers](../web-ui.md#north-servers) page has a card for the server: listening or not (a failure to start
  in red, with the reason), the address and port, the points and the map entries that did not resolve, each master with its
  STARTDT state, the counters.
- **API:** `GET /api/v1/iec104-server/status` (any account), and `GET /api/v1/north-servers` for this server and the three others in one list.
- **`/health`:** `north_servers.iec104`. **`/metrics`:** `iec104_server_connections`, `iec104_server_points`, `iec104_server_running`,
  `iec104_server_requests_total{result="answered"|"refused"}`, `iec104_server_refused_commands_total`,
  `iec104_server_connections_total`, `iec104_server_connections_refused_total` and `iec104_server_bytes_total{direction}`.

The answer has the fields every north server has (`running`, `listen`, `since`, `last_error`, `points`, `connections`, `requests`,
`bytes`; they are described on the [Modbus page](modbus-server.md#status)) and these:

| Field | Meaning |
|---|---|
| `connections.listed[].started` | data transfer is on for this master (STARTDT confirmed, not stopped since). `queued`: ASDUs waiting for the window of the master to open. |
| `data_transfer_started` | masters with data transfer on. |
| `redundancy_groups` | only with groups in the settings: `name`, `started` (the client whose connection has data transfer, or `null`) and `switchovers`. |
| `requests.answered` | general interrogations, counter interrogations and reads. |
| `requests.refused` | requests answered with a negative confirmation or an error cause: every command, a request for a station or an object the server does not have, a cause it does not know, a type it does not know. |
| `requests.refused_commands` | of the refused, the commands, set points, clock synchronisations and the like (every control-direction ASDU in the table above). Each is also logged with the peer and the type. |
| `interrogations`, `reads` | `general` and `counter` interrogations answered, reads answered. |
| `spontaneous` | `asdus` and `objects` sent with cause 3, and `dropped`: changes thrown away because a master could not take them (queue full, or too slow to follow). |
| `asdus` | `in` received, `out` sent in I frames. `negative_confirmations`, `unknown_types`, `link_errors` count what they say; the last error names the master whose link failed. |

The counters start at zero when the server starts, and again at every reload that changes the server or the devices.

## Limits and not yet

- Read-only by design: no write to a PLC, no command, no clock set from the master.
- Without `tls` there is no authentication: restrict it with `allowed_clients` and a firewall, or run it on loopback behind a tunnel.
- No certificate revocation lists, and no buffer of events that a redundancy group shares.
- No M_EI_NA_1 (end of initialisation) after a start, no packed sequences of objects (SQ = 1), no CP24Time2a types, no protection
  equipment types, no file transfer, no parameter objects, no delay acquisition.
- No integrated totals freeze or reset: a counter is read as the tag holds it.
- Tested against OpenTag's own client driver, raw frames and lib60870-C; not against a commercial SCADA master.
