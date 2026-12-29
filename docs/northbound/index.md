# MQTT and payload

OpenTag publishes one JSON message per device to an MQTT broker, plus retained status topics. Delivery is QoS 1 through a local outbox ([store-and-forward](#store-and-forward)). Broker settings are in [Configuration](../configuration/index.md#nodeyaml-this-node).

| Topic | Retained | Content |
|---|---|---|
| `<prefix>/<channel>/<device>/data`, or the device's `topic` | no | SubDevice JSON, below |
| `<prefix>/<channel>/<device>/status` | yes | `{"state": "ok" \| "offline" \| "demoted", "last_good": "<ISO-8601 UTC>", "errors": N}` |
| `<prefix>/poller/<instance>/status` | yes | `online` after each connect; `offline` on a clean stop, and as the LWT |

`<prefix>` is `mqtt.topic_prefix` (default `opentag`). It is used verbatim and may have
several levels; it must not contain `+`, `#`, empty levels, or start with `$`. Channel,
device and instance names are slugged: lowercase, and anything outside `[a-z0-9._-]`
becomes `_` (`Plant A` → `plant_a`).

```json
{"SubDeviceId": "PLANT_A_PLC1", "FirmVersion": "opentag-3.2.0", "Env": "prod",
 "isSecure": true, "DataValid": false,
 "Data": {"FLOW_1": 12.5, "PUMP_1_RUN": true},
 "DateTime": "2026-11-16 15:45:01", "BadTags": ["LEVEL_1"]}
```

- `Data` holds only tags with good quality. `DataValid` is false when any enabled tag is not
  good, and `BadTags` lists those tags.
- `DateTime` is the time of the newest good read (or now, if no tag is good), in `payload.timezone`.
- A device with no good read since start publishes only status messages.
- QoS 1 means at least once: after a reconnect a message can arrive twice.

## Store-and-forward

Every message is written to the outbox (`saf.path`, a SQLite file) first and deleted only after the broker's
acknowledgement. If the broker is down, messages queue (up to `saf.max_bytes`; the oldest are dropped first, counted by
`saf_dropped_total`) and are sent after the reconnect, oldest first. To test it, run OpenTag with a publishing device,
stop the broker for 30 seconds, start it again, and watch the gap arrive.

Every agent that sends data north has an outbox of its own, so one that is stuck never holds up another:

| Agent | Outbox file |
|---|---|
| `mqtt` | `saf.path` (default `data/saf.sqlite`) |
| `sparkplug` | `sparkplug.outbox`, else `<saf.dir>/sparkplug.sqlite` (`saf.dir` defaults to `data/outbox`). An outbox of an earlier version, `data/sparkplug-outbox.sqlite`, is moved there at the first start, without losing a message |
| `logger-<destination>` | `<logger.outbox_dir>/<destination>.sqlite` |

A node file in which two agents name one file is refused.

### Settings

| Setting | Default | Meaning |
|---|---|---|
| `saf.path`, `saf.max_bytes` | `data/saf.sqlite`, 2 GiB | the MQTT outbox and its size cap |
| `saf.dir` | `data/outbox` | where agents without a setting of their own keep their outbox |
| `saf.min_free_bytes` | 500 MiB | free disk to keep: below it an outbox stops growing |
| `saf.disk_policy` | `drop_oldest` | below the reserve: `drop_oldest` pushes out as much of the oldest as a new message adds; `refuse` does not queue the new message. Both are counted |
| `saf.memory_max_messages` | 10000 | messages kept in memory while the outbox file cannot be used (the oldest are dropped and counted) |
| `check.outage_hours` | 24 | the outage `opentag-engine check` sizes the outboxes for |

All of them need a restart.

### How fast it drains

The outbox is drained in order, with a **sliding window**: OpenTag keeps up to `mqtt.max_inflight` QoS 1 messages sent
and not yet acknowledged (default 64, 1 to 1024) and sends the next one as soon as a slot frees up, without waiting for
the rest of a batch. The broker's acknowledgements are matched to the rows in the order the messages were sent; a row is
deleted only when it **and every row before it** has been acknowledged, so an acknowledgement that comes out of order
waits for the ones before it, and the outbox is always a contiguous run of rows.

The rate is therefore at most `max_inflight` / round trip time: 64 in flight over a 5 ms link allows about 12,800
messages a second, over a 50 ms link about 1,280, over a 200 ms satellite link 320. Raise `mqtt.max_inflight` for a
long link, or lower it where the broker allows fewer unacknowledged messages: **AWS IoT Core allows 100 unacknowledged
QoS 1 messages per connection**, so keep it at or below 100 there. Two numbers on `/metrics` show the window working:
`mqtt_inflight` (messages in flight now: it should sit at `max_inflight` while a backlog drains) and `mqtt_ack_seconds`
(from sending to the acknowledgement: the round trip, plus any wait the broker adds).

If the connection breaks, or the broker does not acknowledge the oldest message within 30 seconds, the session ends and
the next one starts again from the oldest row that was not deleted. Up to `max_inflight` messages the broker had
already received can therefore arrive a second time (QoS 1 is at least once); `mqtt_resent_total` counts the rows that
were in flight when a session ended.

OpenTag sets `TCP_NODELAY` on its connection to the broker, so its own small publishes are not held back by Nagle's
algorithm while an earlier packet waits for the broker's delayed ACK. **Mosquitto** does not set it on its sockets by
default: the last PUBACKs of a burst can then wait about 40 ms for the client's delayed ACK, which caps any client that
waits for acknowledgements in windows to about 25 windows a second. Add `set_tcp_nodelay true` to `mosquitto.conf` (a
global option; Mosquitto 2.0.18 accepts it) and that stall is gone for every client of the broker, OpenTag's or not.

### When the outbox cannot be used

If the outbox file cannot be opened (a directory that does not exist or is not writable, a corrupt file, a full disk),
OpenTag does **not** stop. It keeps polling and serving the API, queues messages in memory (bounded by
`saf.memory_max_messages`), tries again every 30 seconds, and moves them into the file, in order, when it opens. A
corrupt file is moved aside (`<file>.corrupt-<time>`), never deleted. While it lasts, `/health` says `"status":
"degraded"` with `saf_ok: false` and `saf_problem` (`unavailable` or `disk_low`), the event log has `saf.open_failed`
(or `saf.disk_low`, `saf.write_failed`) with the agent and the reason, and `GET /api/v1/outboxes` shows
`state: degraded` and the messages held in memory. When it is fixed, `saf.recovered` is logged and the state returns to `ok`.
Messages that are only in memory are lost if the process dies in the meantime.

`opentag-engine check` reports an outbox location that cannot work (an error, exit code 1) and one that defeats durability (a
warning: a network file system or a UNC path, a RAM disk). A Windows mapped drive and removable media are not detected.

### How big, and for how long

`opentag-engine check` prints, for the MQTT agent and the Sparkplug node, the expected messages per second, bytes per message and
the bytes a `check.outage_hours` outage would queue, against the size cap and the free disk, and warns when it does not
fit. It is an estimate (a fixed size plus a share per tag; an on-change device is counted at one message per scan, the
worst case). The running node's own figure is `outage_covered_s` in `GET /api/v1/outboxes`, from the last five minutes.

### Looking at it

![Store and forward running](../assets/features/outbox-running.png)
*A healthy outbox.*

![Store and forward degraded](../assets/features/outbox-degraded.png)
*An outbox that cannot be written: OpenTag keeps running in memory and says why.*


- `GET /api/v1/outboxes` and `GET /api/v1/north/{agent}/outbox` (any account): `state` (`ok`, `paused`, `disk_low`,
  `degraded`), `messages`, `bytes`, `oldest_age_s`, `capacity_bytes`, `disk_usable_bytes`, `dropped`, `dropped_disk`,
  `memory_messages`, `last_error`, `outage_covered_s`.
- `/metrics`, per agent: `north_backlog_messages`, `north_backlog_bytes`, `north_backlog_age_seconds`,
  `north_backlog_capacity_bytes`, `saf_disk_free_bytes`, `saf_full`, `saf_available`, `saf_paused`, `saf_disk_low`, and
  the counters `north_dropped_total`, `saf_dropped_disk_total`, `saf_dropped_memory_total`.
- System tags `_System._North.<agent>._Outbox*` ([System tags](../system-tags.md)).
- The **Store and forward** table on the Data Logger page, Status tab, with the same numbers.

### Pause, resume, purge

An admin can hold an outbox back and let it go on, or delete what it holds:

```bash
curl -u anna -X POST localhost:8080/api/v1/north/mqtt/outbox/pause       # anna: your admin account; curl asks for the password
curl -u anna -X POST localhost:8080/api/v1/north/mqtt/outbox/resume
# purge: say how many messages you saw (GET /api/v1/north/mqtt/outbox), or it is refused (412; 428 without If-Match)
curl -u anna -X POST -H 'If-Match: 1234' localhost:8080/api/v1/north/mqtt/outbox/purge
```

A paused outbox keeps queueing and sends nothing; the pause is **not** kept over a restart. Every action is in the audit
log (`outbox.pause`, `outbox.resume`, `outbox.purge`); a purge whose audit record cannot be written deletes nothing.
Operators and viewers get 403. The agent names are `mqtt`, `sparkplug` and `logger-<destination>`.

## When data is published

Per device, in the device's `publish` block: `mode: interval` publishes every `interval_ms`;
`mode: on_change` publishes when a value changes by more than `deadband`, and at least every `heartbeat_ms`. A device that
has never had a good read publishes only its status topic.

`enabled: false` (**Publish data** in the device's publishing settings) stops the data messages of the device and leaves its status topic as it is, for a device whose
values an [output stream](../configuration/streams.md#a-copy-that-you-can-change) sends in its place. The default is `true`.

## Other payload formats

- **`subdevice_json`** (default): the message above.
- **`iotgw_json`**: set `publish.format: iotgw_json` on a device for the [IoT Gateway JSON payload](payload-iotgw-json.md).
- **Sparkplug B**: set `sparkplug.enabled: true` in `node.yaml` to publish an edge node (`group_id`, optional
  `edge_node_id`, `primary_host_id`, and a `devices` map from OpenTag device id to Sparkplug device id; the default
  device id is `<channel>.<device>`). It uses its own connection to the same broker and its own outbox
  (`sparkplug.outbox`, else `<saf.dir>/sparkplug.sqlite`; `sparkplug.outbox_max_bytes`, 64 MiB by default). After an outage the held history is replayed after the births at
  `sparkplug.replay_rate` messages per second (0 to 100,000; 0 is unlimited; default 1000, a guess: use what your primary host can
  consume); a row is deleted once the connection has written it. Sparkplug messages follow the Eclipse Sparkplug 3.0 topic namespace
  `spBv1.0/<group_id>/...`.

## Servers for SCADA and HMI

Besides MQTT, OpenTag serves its tag store to clients that connect to it. All of them are off by default and read-only (ADR-0008); only the OPC UA server can [let clients write](../configuration/writes.md#7-writing-over-opc-ua),
and run on the active node of a redundant pair.

| Server | For | Page |
|---|---|---|
| OPC UA | HMI and SCADA clients that browse and subscribe | [OPC UA server](opcua-server/index.md) |
| Modbus TCP | SCADA, HMI and PLCs that read registers | [Modbus TCP server](modbus-server.md) |
| IEC 60870-5-104 | utility SCADA masters (Geo SCADA, VTScada, zenon) that need quality and time tags | [IEC 60870-5-104 server](iec104-server.md) |
| DNP3 | utility SCADA masters (Geo SCADA, VTScada, zenon) that need quality, time stamps and events | [DNP3 outstation](dnp3-outstation.md) |

The node shows all four in one place: the **North servers** page of the [web UI](../web-ui.md#north-servers) (OPC UA has its own page
as well), `GET /api/v1/north-servers` (name, enabled, listening, port, clients), `north_servers` in `/health`, and the series
`modbus_server_*`, `iec104_server_*` and `dnp3_server_*` in `/metrics`. Each socket server also has a status route with its connections and
counters (`/api/v1/modbus-server/status`, `/api/v1/iec104-server/status`, `/api/v1/dnp3-server/status`): see the *Status* section of its page.
A server whose port is taken, or whose settings are refused, says why there and keeps being started again while the node runs.
