# DNP3 outstation

OpenTag can serve its tags as a **DNP3 outstation** over TCP or UDP (IEEE 1815), so a utility SCADA master (Geo SCADA, VTScada,
zenon, or any other DNP3 master) can poll them with **quality flags and time stamps**. It is **read-only**: a master reads
points, and every control, write, freeze, restart or file request is refused with the answer the standard gives for it and
never reaches the tag store, a driver or a PLC (ADR-0008).

It is off by default. It runs on the active node of a redundant pair only; a standby refuses connections, so a master that
retries finds the other node.

> **Field-untested.** Proven against OpenTag's own DNP3 master and against opendnp3 3.1.2 (the reference C++ stack, as a
> master), not yet against Geo SCADA, VTScada or zenon. See [Check on site](#check-on-site).

## Configure

In `node.yaml`:

```yaml
dnp3_server:
  enabled: true
  bind: 127.0.0.1            # default; anything else needs allow_remote: true
  port: 20000                # the standard DNP3 port
  outstation_address: 10     # the data link address of this outstation: what the master sets as its destination
  master_addresses: [1]      # the masters' link addresses that are served; [] serves any
  map:
    - {tag: "Water Plant.Tank1.Level_pct",  type: analog_input,   index: 0}
    - {tag: "Water Plant.Tank1.Temp_C",     type: analog_input,   index: 1, class: 2, deadband: 0.5, scale: 10, variation: 1}
    - {tag: "Water Plant.Tank1.HighLevel",  type: binary_input,   index: 0}
    - {tag: "Water Plant.Pump1.Starts",     type: counter,        index: 0}
    - {tag: "Water Plant.Pump1.StartsLast", type: frozen_counter, index: 0}
```

| Setting | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Start the outstation. |
| `transport` | `tcp` | `tcp` or `udp` ([below](#udp)). |
| `bind`, `port` | `127.0.0.1`, `20000` | Where it listens. |
| `allow_remote` | `false` | Required to bind to anything but loopback. DNP3 as served here has no authentication or encryption. |
| `allowed_clients` | `[]` | Client IP addresses that may connect (exact addresses); empty: any. Use it, and a firewall, on a network. |
| `outstation_address` | `10` | The data link address of this outstation (0 to 65519). A frame for another address is dropped. |
| `master_addresses` | `[1]` | The link addresses of the masters that are served; a frame from any other source is dropped. `[]`: any. |
| `max_connections` | `4` | More connections are closed at once. Each connection is a master of its own, see [Events](#events). |
| `idle_timeout_s` | `600` | A connection that sends nothing for this long is closed; `0`: never (not with `udp`). Counted from the last byte the master sent. |
| `confirm_timeout_s` | `10` | How long a response waits for the master's CONFIRM. |
| `unsolicited` | `false` | Answer ENABLE_UNSOLICITED and send events to a master that asked for them, without a poll ([below](#unsolicited-responses)). Off: ENABLE_UNSOLICITED gets IIN2.0 and the master polls. |
| `max_fragment_size` | `2048` | The largest application fragment sent (249 to 4096). A longer response is sent in several fragments. |
| `event_buffer_size` | `1000` | Events kept **per class and per connection** (1 to 10000). |
| `map` | `[]` | The point map. |

A map entry:

| Key | Meaning |
|---|---|
| `tag` | `<channel>.<device>.<tag>`, as in the OPC UA address space and the Modbus server. |
| `type` | `binary_input` (g1, events g2), `analog_input` (g30, events g32), `counter` (g20, events g22) or `frozen_counter` (g21, no events). Each type has its own index space. |
| `index` | The point index, 0 to 65535. One entry per type and index. A tag may feed several points. |
| `class` | The event class 1, 2 or 3, or `0` for none: the point then changes in an integrity poll only. Defaults: binary 1, analog 2, counter 3, frozen counter 0. |
| `variation` | The static variation the point is read in unless the master asks for another (below). |
| `event_variation` | The event variation. Default: the one with a time. |
| `deadband` | Analog inputs and counters: an event only when the value moved by more than this since the last event (in reported units, after `scale`). `0`: every change. |
| `scale` | Analog inputs: the tag value is multiplied by this before it is reported (`21.37` with `scale: 100` is `2137`). |

Defaults by type: binary input g1v2 and g2v2; analog input g30v5 and g32v7 for a tag of type float32 or float64, g30v1 and
g32v3 (32-bit integers) for any other; counter g20v1 and g22v5; frozen counter g21v1. A map entry whose tag is not in the
project (a device was renamed or removed) is skipped with a log line (`dnp3_server_tag_not_in_project`) instead of
stopping the outstation. Mistakes in the file (a duplicate index, a variation the type does not have, a bind to the
network without `allow_remote`) are refused when it loads.

### UDP

With `transport: udp` the outstation answers datagrams on `bind` and `port` instead of TCP connections. Each address a master sends from
counts as a connection: it has its own events, and it is forgotten after `idle_timeout_s`. A master that starts again usually sends from
another port. When all `max_connections` places are taken, it gets the one of its own host that has been silent for longest.

Whoever can send a datagram can also put somebody else's address on it, and the answer is much longer than the question. So list the masters in
`allowed_clients` and let a firewall drop everything else. A serial line is not served.

## What a master can read

| Request | Answer |
|---|---|
| Class 0 (g60v1), the **integrity poll** with classes 1, 2, 3 | Every static point, in the order g1, g20, g21, g30, by index. |
| Class 1, 2, 3 (g60v2 to v4), also `g2`, `g22`, `g32` with variation 0, with all objects or a count | The events of the class (or of the type), in the order they happened. |
| A range or a list of indices of g1, g20, g21 or g30 (qualifiers 0x00, 0x01, 0x17, 0x28, 0x06) | The points that exist in it; IIN2.2 if some do not. |
| Another variation than the point's own, if the type has it | The point in that variation. A value too large for it is saturated and flagged. |
| Any other object (binary outputs g10, analog outputs g40, double-bit g3, time g50, IIN g80, ...) | IIN2.1 OBJECT_UNKNOWN; the rest of the request is still answered. |

Static objects and their variations:

| Type | Variations | Notes |
|---|---|---|
| binary input | g1v1 (packed bits), g1v2 | g2v1, g2v2 (with time) for events |
| analog input | g30v1 (32-bit), v2 (16-bit), v3, v4 (the same without flags), v5 (float), v6 (double) | events g32v1 to v8, with time in v3, v4, v7, v8 |
| counter | g20v1 (32-bit), v2 (16-bit), v5, v6 (without flags) | events g22v1, v2, v5, v6 (with time in v5, v6) |
| frozen counter | g21v1, v2, v5, v6 (with time), v9, v10 (without flags) | static only; OpenTag never freezes a counter, the tag holds the frozen value |

A variation without a flags octet (g1v1, g20v5, g20v6, g21v9, g21v10, g30v3, g30v4) cannot say that a point is not good, so
**a point that is not good is sent in the variation of the same type that has flags**; every response is self describing.
Analog values are rounded to whole numbers for integer variations; a count is cut at the width of its variation.

## Quality and time

| OpenTag quality | Flags sent | Value sent |
|---|---|---|
| `good` | ONLINE | the value |
| `bad_comm` | COMM_LOST (ONLINE clear) | the last value |
| `stale` with a value | COMM_LOST (ONLINE clear) | the last value |
| `stale`, never read | RESTART (ONLINE clear) | 0 |
| `bad_config` | ONLINE clear | 0 |
| `bad_decode`, analog input | ONLINE and REFERENCE_ERR | the last value, else 0 |
| `bad_decode`, other points | ONLINE clear | the last value, else 0 |
| a value that cannot be reported (a string, NaN, a negative count) | ONLINE clear | 0 |
| a value too large for the variation | the flags above and bit 5 (OVER_RANGE of an analog, ROLLOVER of a counter) | the largest the variation holds |

This is the table of the design (`docs/spikes/dnp3.md`, section 5.3). It is lossy in a round trip: an OpenTag master reads
`stale` with a value back as `bad_comm`.

Static data carries no time. An **event carries the tag's source time** (the time of the value as the driver stamped it, in
milliseconds since 1970 UTC), or the time it was noticed if the tag has none. The outstation never asks for time
synchronisation (IIN1.4 stays clear) and never sets any clock: OpenTag uses the clock of the node it runs on. Keep it
synchronised (NTP): a master that compares event times with its own sees any offset.

## Events

Events are made from changes in the tag store, as they happen. For every mapped point whose tag changes:

- a **binary input** has an event when its state or flags change;
- an **analog input** or **counter** has an event when its flags change or its value moves by more than `deadband` since
  the last event of the point (for an integer variation, whole numbers are compared);
- a point with `class: 0` makes none.

**Every connection is a master of its own** and has its own event buffers (`event_buffer_size` per class), so a primary
and a backup SCADA each get every event, and one that confirms does not take the other's. A connection starts at the
moment it is accepted: it gets no events from before, and it sees IIN1.7 DEVICE_RESTART, so a master does an integrity poll.
The master clears the bit by writing g80v1 index 7 to 0 (the one write this outstation accepts, see below).

- A response that carries events asks for a **CONFIRM** (CON set). The events are removed from the buffer when the
  confirm comes. If it does not come within `confirm_timeout_s`, or the master sends a new request instead, they go back
  into the buffer and are sent again. A master that never confirms sees the same events at every poll.
- A response longer than `max_fragment_size` is sent in fragments, each asking for a confirm before the next one is sent.
- IIN1.1, 1.2 and 1.3 say that events of class 1, 2 or 3 are waiting.
- When a class is full the **oldest event of the class is dropped** and IIN2.3 EVENT_BUFFER_OVERFLOW is set. It stays set
  until the buffer has been emptied by a confirm or the master has read class 0 (the response that reports the overflow
  carries the bit, the next one does not): the master then has the current state of every point, which is what the lost
  events would have told it. The same bit is set if the change bus skipped changes because a connection was too slow.
  Dropped events are counted (`events_dropped` in the stop log line).

Static data is read from the tag store when the request arrives, so it can be newer than the events in the buffer. That is
how DNP3 works: the events are the history, the static value is the present.

## Read-only: what every other request gets

| Request | Answer |
|---|---|
| SELECT, OPERATE, DIRECT_OPERATE of a control relay output block (g12) or analog output (g41) | The control objects echoed back with **status NOT_SUPPORTED (4)** in every one. |
| DIRECT_OPERATE_NR, the other "no response" functions (IMMED_FREEZE_NR, FREEZE_CLEAR_NR, FREEZE_AT_TIME_NR, AUTHENTICATION_REQUEST_NO_ACK) | Refused and, as the standard says for these, **no response at all**. Counted. |
| WRITE of the internal indications g80v1, index 7, value 0 | Done: it clears this connection's IIN1.7. It changes nothing but that bit. |
| WRITE of g80v1 of any other index or value 1 | IIN2.2 PARAMETER_ERROR. |
| WRITE of the time and date (g50) | IIN2.0 NO_FUNC_CODE_SUPPORT. The host clock is **never** set. |
| WRITE of anything else (binary outputs, analog outputs, octet strings, objects of unknown size) | IIN2.1 OBJECT_UNKNOWN. |
| IMMED_FREEZE, FREEZE_CLEAR, FREEZE_AT_TIME | IIN2.0 NO_FUNC_CODE_SUPPORT. |
| COLD_RESTART, WARM_RESTART, INITIALIZE_DATA, INITIALIZE_APPLICATION, START_APPLICATION, STOP_APPLICATION, SAVE_CONFIGURATION, ACTIVATE_CONFIG | IIN2.0. |
| ASSIGN_CLASS, RECORD_CURRENT_TIME | IIN2.0. (Classes come from the map only.) |
| ENABLE_UNSOLICITED, DISABLE_UNSOLICITED | With `unsolicited: true`: the classes named (g60v2 to v4, all objects) are switched and the answer carries the IIN; anything else in the request (class 0, a range, another object) is refused as a whole, IIN2.2 or IIN2.1, and nothing is switched. Without it: IIN2.0, see [Unsolicited responses](#unsolicited-responses). |
| OPEN_FILE, CLOSE_FILE, DELETE_FILE, GET_FILE_INFO, AUTHENTICATE_FILE, ABORT_FILE | IIN2.0. |
| AUTHENTICATION_REQUEST (Secure Authentication) and any unassigned function code | IIN2.0. |
| A control with objects that are not controls | IIN2.1; with a qualifier a control does not have, IIN2.2. |
| DELAY_MEASURE | g52v2 with a delay of 0 ms. It measures; it sets nothing. |

The answer to every refusal also carries the connection's own IIN (restart, class events, overflow). Each refusal is
counted by function code, and logged once per connection and function code (`dnp3_server_request_refused`), so a master that
retries does not fill the log. The crate (`engine/north/dnp3`) has no dependency on a driver, the serial crate or the `writes`
feature, its sources name nothing that could write to the tag store, and a test fails otherwise (`engine/crates/opentag-north/tests/no_write_path.rs`).

## Unsolicited responses

With `unsolicited: true` a master can ask for events to be sent as they happen instead of polling for them
(ENABLE_UNSOLICITED of class 1, 2 and 3, g60v2 to v4; DISABLE_UNSOLICITED switches them off again). Nothing changes for a master that
does not ask. What the outstation does, per connection (each master has its own buffers and its own enabled classes):

- Events of an enabled class are sent in an UNSOLICITED_RESPONSE (function 0x82; FIR, FIN, CON and UNS set; a sequence
  number of its own, apart from the master's) as soon as there are some. The fragment is no larger than `max_fragment_size`; what
  does not fit goes in the next one.
- **One at a time.** The next goes when the master has answered with a CONFIRM that has UNS set and the same sequence number. A
  CONFIRM of another number is ignored. While one is in flight, a poll does not get its events; they are the response's until it is
  confirmed or missed.
- **No confirm** within `confirm_timeout_s`: the events go back into the buffer (and `unsolicited.timeouts` counts it), and
  are offered again after another `confirm_timeout_s`, for as long as the master does not answer. Events beyond
  `event_buffer_size` are dropped as for any class (IIN2.3).
- A solicited response that waits for its CONFIRM holds unsolicited reporting back until it is confirmed or missed.
- A class the master did not enable stays for its polls. IIN1.1 to 1.3 still show the classes with events waiting.
- The outstation does not send a "null" unsolicited response after a restart: it reports when a master has enabled a class, and
  opendnp3 and the masters that follow the usual start-up (DISABLE_UNSOLICITED, clear IIN1.7, integrity poll, ENABLE_UNSOLICITED) do
  that on their own. A master that waits for a null unsolicited response before it does anything will not get one and
  must be told not to (most have a setting for it).

**Not yet checked** against a second DNP3 stack or a commercial master: it is tested against OpenTag's own master driver over a
socket (`tests/master.rs`) and by the session's own tests, not yet against opendnp3 or a product. Try it on a test bench first.

## Not supported

- **Unsolicited responses unless `unsolicited: true`.** Off by default: a master that sends ENABLE_UNSOLICITED (opendnp3
  does at start-up) gets IIN2.0 and polls instead. It keeps working: opendnp3 logs the failed task and goes on with its
  integrity and event polls.
- **Time synchronisation** (WRITE g50, RECORD_CURRENT_TIME, NEED_TIME): refused, see above. The outstation has no clock of
  its own to set and never changes the host's; IIN1.4 stays clear, so a master that follows the IIN does not try. DELAY_MEASURE
  is answered (a delay of 0 ms), so a master that measures the line before it sends its time still works. Keep the node on NTP.
- **Freezing counters, controls, restarts, file transfer, data sets, device attributes (g0)**, and the objects binary output
  status (g10), analog output status (g40), double-bit binary (g3), octet strings and time-and-interval.
- **Secure Authentication, TLS, serial lines and UDP.** TCP only. Restrict who can connect with `allowed_clients` and a
  firewall, or run it on loopback behind a tunnel.
- **Broadcast** requests (destination 0xFFFC to 0xFFFF) are dropped without an answer.
- The settings are read from `node.yaml` only; the status page and API show what the outstation does and change nothing. It also
  logs `dnp3_server_started` (with the number of mapped and skipped tags) and `dnp3_server_stopped` (connections, requests,
  refusals, events dropped).

## Status

The node says whether the outstation listens, what it serves, which masters are connected and what it has done, and why it is
not listening when it is not. The settings stay in `node.yaml`; nothing here changes them.

- **Web UI:** the [North servers](../web-ui.md#north-servers) page has a card for the outstation: listening or not (a failure to start
  in red, with the reason), the address and port, the points and the map entries that did not resolve, each master with its link
  address and the events waiting for it, the counters, the refusals by function code.
- **API:** `GET /api/v1/dnp3-server/status` (any account), and `GET /api/v1/north-servers` for this server and the three others in one list.
- **`/health`:** `north_servers.dnp3`. **`/metrics`:** `dnp3_server_connections`, `dnp3_server_points`, `dnp3_server_running`,
  `dnp3_server_requests_total{result="answered"|"refused"}`, `dnp3_server_refused_commands_total`,
  `dnp3_server_connections_total`, `dnp3_server_connections_refused_total` and `dnp3_server_bytes_total{direction}`.

The answer has the fields every north server has (`running`, `listen`, `since`, `last_error`, `points`, `connections`, `requests`,
`bytes`; they are described on the [Modbus page](modbus-server.md#status)) and these:

| Field | Meaning |
|---|---|
| `connections.listed[].master` | the master's link address, once it has sent a frame (`null` before). `event_buffer`: events waiting in this connection's buffer. |
| `requests.answered` | READs, CONFIRMs, DELAY_MEASURE, the clearing of IIN1.7, and the link-layer frames the outstation answers (reset link states, request link status, test link states: `link_replies`). |
| `requests.refused` | every request refused with an IIN or a control status (table above), including the ones that get no response. `refused_by_function` counts them by function code. |
| `requests.refused_commands` | of the refused, WRITE, SELECT, OPERATE, DIRECT_OPERATE and DIRECT_OPERATE_NR, the freezes and the restarts. Unsolicited reporting, class assignment, file, application and authentication functions are refused too, but are not commands. |
| `events` | `buffered`: events put into the buffers of the connections; `confirmed`: events a master confirmed and so took; `overflowed`: events dropped because a class of a buffer was full (the master is told with IIN2.3); `buffer_size`: events kept per class. |
| `reads`, `confirms`, `confirm_timeouts` | READs and CONFIRMs handled; responses abandoned because the master did not confirm them in time (their events go back into the buffer). |
| `unsolicited` | `enabled`: the `unsolicited` setting; `sent`: unsolicited responses sent; `confirmed`: the ones the master confirmed; `timeouts`: the ones it did not confirm in time. |
| `frames_dropped`, `ignored_fragments` | link frames for another station or from a master that is not listed, and fragments that were not requests. |

The counters start at zero when the server starts, and again at every reload that changes the server or the devices.

## Check it

```bash
opentag-engine check --config /etc/opentag          # the map is validated with the rest of node.yaml
```

Read it with any DNP3 master. With opendnp3's example master, or with OpenTag's own DNP3 driver pointed at it (host and
port, `master_address` as one of `master_addresses`, `outstation_address` as the outstation's):

```json
{"id": "Plant/Self", "channel": "Plant", "name": "Self", "driver": "dnp3", "host": "127.0.0.1", "port": 20000,
 "params": {"master_address": 1, "outstation_address": 10}}
```

## Check on site

Before relying on it: the link addresses and port the master uses; that every wanted point has the class and variation the
master expects (many masters ask for the outstation's default variation and need analog values as 32-bit integers or
floats, set with `variation`); that the master confirms events (a master that does not will see them again at every poll);
whether the master should use unsolicited reporting (`unsolicited: true`: enable it only when the master asks, and check that it confirms with UNS set) or poll (leave it off: it keeps what the master does with IIN2.0 for the unsolicited functions it sends at start-up); the clocks of the node and the master
(event times are the node's); behaviour after a cable pull and after `opentag-engine` restarts (a master gets IIN1.7 and
should do an integrity poll).

## Tests

- `engine/crates/opentag-dnp3`: the codec, with hex worked out from the layouts of IEEE 1815 and a bit-by-bit CRC
  (`tests/outstation.rs`).
- `engine/north/dnp3/tests/session.rs`: every request and its answer without a socket, and the unsolicited state machine (enable, send, confirm, missed confirm and retry, refusals).
- `engine/north/dnp3/tests/server.rs`: raw frames over a real socket, including a refusal for **every** function code, a
  check that the tag store was not touched, link addressing, events from the change bus, two masters, limits.
- `engine/north/dnp3/tests/master.rs`: read by OpenTag's own DNP3 master driver, including an unsolicited response it enables and confirms.
- `engine/north/dnp3/tests/opendnp3_master.rs`: read by **opendnp3 3.1.2 as the master**, built from source (CI job
  "dnp3 outstation against opendnp3"): integrity and event polls, ranges and variations, quality, a long response in
  fragments, every control refused with NOT_SUPPORTED, opendnp3's own start-up with the unsolicited requests refused.
- `engine/crates/opentag-north/tests/no_write_path.rs`: the read-only guard of ADR-0008, for every crate in `north/`.
