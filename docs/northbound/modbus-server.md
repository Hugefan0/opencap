# Modbus TCP server

opencap can serve its tags as a **Modbus TCP slave**, so a SCADA, HMI or PLC that speaks Modbus can read them. It is
**read-only**: reads (01, 02, 03, 04) are answered from the tag store, and every other function code, the writes 05, 06, 15,
16, 22 and 23 included, is answered with exception 01 (illegal function). A client cannot reach a PLC through it (ADR-0008).

It is off by default. It runs on the active node of a redundant pair only; a standby refuses connections, so a client that
retries finds the other node.

## Configure

In `node.yaml`:

```yaml
modbus_server:
  enabled: true
  bind: 127.0.0.1          # default; anything else needs allow_remote: true
  port: 5020               # 502 is the standard port but needs a privileged bind
  unit_ids: [1]            # unit ids answered; any other gets exception 0B; [] answers every id
  map:
    - {tag: "Water Plant.Tank1.Level_pct",  table: holding,  address: 0, type: float32}
    - {tag: "Water Plant.Tank1.Heartbeat",  table: holding,  address: 2, type: uint32, word_order: little}
    - {tag: "Water Plant.Tank1.Temp_C",     table: input,    address: 0, type: float32}
    - {tag: "Water Plant.Tank1.HighLevel",  table: coils,    address: 0, type: bool}
```

| Setting | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Start the server. |
| `bind`, `port` | `127.0.0.1`, `5020` | Where it listens. |
| `allow_remote` | `false` | Required to bind to anything but loopback. Modbus has no authentication or encryption. |
| `allowed_clients` | `[]` | Client IP addresses that may connect (exact addresses); empty: any. Use it, and a firewall, on a network. |
| `unit_ids` | `[1]` | MBAP unit identifiers answered. |
| `max_connections` | `16` | More connections are closed at once. |
| `idle_timeout_s` | `300` | A connection that sends nothing for this long is closed; `0`: never. |
| `on_bad_quality` | `exception` | A tag without a good value: `exception` answers 04 (server device failure); `zero` returns zeros. |
| `fill_gaps` | `false` | A read across addresses with no tag returns zeros there instead of exception 02. |
| `map` | `[]` | The register map. |

A map entry: `tag` is `<channel>.<device>.<tag>` as in the OPC UA address space; `table` is `holding` (function 03),
`input` (04), `coils` (01) or `discrete` (02); `address` is the zero-based protocol address; `type` is `bool` (coils and
discrete only) or `int16`, `uint16`, `int32`, `uint32`, `int64`, `uint64`, `float32`, `float64` (holding and input).
A value of more than one register takes consecutive addresses; `word_order: little` puts the low word first (`CDAB`), the
default is the high word first (`ABCD`). Bytes inside a register are always big-endian. Addresses may not overlap within a
table; that and the other mistakes are refused when the file loads.

The values are the tags' engineering values as the tag store holds them (scaling is already applied). A float is rounded to
the nearest integer for an integer type; a value that does not fit its type (a `uint16` of 70000, a string) is not good, and
`on_bad_quality` decides. A tag that is stale or has bad quality is not good either.

A map entry whose tag is not in the project (a device was renamed or removed) is skipped with a log line
(`modbus_server_tag_not_in_project`) instead of stopping the server.

## Exceptions

| Exception | When |
|---|---|
| 01 illegal function | Any function other than 01 to 04, and so every write. |
| 02 illegal data address | The range holds no tag, or has a gap and `fill_gaps` is off. |
| 03 illegal data value | Quantity 0 or above 125 registers (2000 bits); a request of the wrong length. |
| 04 server device failure | A tag in the range has no good value (`on_bad_quality: exception`). |
| 0B gateway target failed | A unit id that is not in `unit_ids`. |

A frame with a protocol id other than 0 or an impossible length closes the connection.

## Check it

```bash
opencap-engine check --config /etc/opencap          # the map is validated with the rest of node.yaml
```

Read it with any Modbus client; `modpoll` from the command line, for example:

```bash
modpoll -m tcp -p 5020 -a 1 -t 4:float -r 1 -c 1 127.0.0.1     # holding register 0 as float32
```

(`modpoll` counts registers from 1, the protocol address is one less.)

## Status

The node says whether the server listens, what it serves and what it has done, and why it is not listening when it is not.
The settings stay in `node.yaml`; nothing here changes them.

- **Web UI:** the [North servers](../web-ui.md#north-servers) page has a card for the server: listening or not (a failure to start
  in red, with the reason), the address and port, the points and the map entries that did not resolve, the connections, the counters.
- **API:** `GET /api/v1/modbus-server/status` (any token), and `GET /api/v1/north-servers` for this server and the three others in one list.
- **`/health`:** `north_servers.modbus` (`enabled`, `running`, `connections`). **`/metrics`:** `modbus_server_connections`,
  `modbus_server_points`, `modbus_server_running`, `modbus_server_requests_total{result="answered"|"refused"}`,
  `modbus_server_refused_commands_total`, `modbus_server_connections_total`, `modbus_server_connections_refused_total` and
  `modbus_server_bytes_total{direction="in"|"out"}`.

```json
{"name": "modbus", "enabled": true, "running": true, "bind": "127.0.0.1", "port": 5020, "listen": "127.0.0.1:5020",
 "since": "2026-12-17T04:09:19.402Z", "last_error": null, "last_error_at": null,
 "points": {"mapped": 2, "unresolved": 1,
            "unresolved_list": [{"tag": "Sim.S1.Gone", "reason": "device Sim.S1 has no tag Gone"}]},
 "connections": {"current": 1, "max": 16, "total": 3, "turned_away": 0, "listed_max": 100, "truncated": false,
                 "listed": [{"peer": "10.0.0.7:50122", "since": "2026-12-17T04:09:20.001Z", "requests": 2, "answered": 1,
                             "refused": 1, "refused_commands": 1, "bytes_in": 24, "bytes_out": 22}]},
 "requests": {"answered": 1, "refused": 1, "refused_commands": 1},
 "exceptions": {"total": 1, "by_code": [{"code": 1, "name": "illegal function", "count": 1}]},
 "malformed_frames": 0, "unit_ids": [1], "bytes": {"in": 24, "out": 22}}
```

| Field | Meaning |
|---|---|
| `running`, `listen`, `since` | the server listens, on which address, since when. A server that is off has `enabled: false` and zeros. |
| `last_error`, `last_error_at` | why the server did not start (the port is taken, the settings are refused): it goes when the server listens. Or the last thing that went wrong while it ran, such as a frame that is not Modbus TCP, with the client's address. |
| `points` | `mapped` points are served; `unresolved` map entries name a tag the project does not have (a renamed or disabled device) and are not served; `unresolved_list` gives each with the reason (at most 100). |
| `connections` | `current` of at most `max`; `total` accepted since the server started; `turned_away` over the limit or from a client that is not in `allowed_clients`. `listed` has at most 100 open connections, the oldest first, each with its own counters. |
| `requests.answered` | requests answered with data. |
| `requests.refused` | requests answered with an exception, whatever the code (`exceptions.by_code`). |
| `requests.refused_commands` | of the refused, the write function codes (05, 06, 15, 16, 21, 22, 23). Another unsupported function is refused too, but is not a command. |
| `malformed_frames` | frames with a protocol id other than 0 or an impossible length (the connection is closed). |

The counters start at zero when the server starts, and again at every reload that changes the server or the devices.

## Limits and not yet

- Read-only by design; there is no setting that turns writes on.
- No authentication, TLS or Modbus/TCP Security: restrict it with `allowed_clients` and a firewall, or run it on loopback
  behind a tunnel.
- Strings and arrays are not mapped; neither is a bit of a register (use a derived tag to extract the bit).
- The settings are read from `node.yaml` only; the status page and API show what the server does and change nothing. The server
  also logs `modbus_server_started` (with the number of mapped and skipped tags) and `modbus_server_stopped` (connections,
  requests, exceptions).
- Tested against `tokio-modbus` and raw frames; not yet against a commercial SCADA or HMI client.
