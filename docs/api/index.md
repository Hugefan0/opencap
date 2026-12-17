# API reference

![Health endpoint](../assets/guide/t-health.png)
*`/health/ready` and `/health/live` need no token.*


The engine serves an HTTP API on `api.bind:api.port` (default `127.0.0.1:8080`), the web UI under `/ui/`, and the routes below.

Bind the API to localhost or a VPN address only. `/health` and `/metrics` are open, for
monitoring. Every other route needs `Authorization: Bearer <token>` ([tokens and roles](../web-ui.md#tokens-and-roles)). With no token set, the API
starts only on a loopback address.

| Method and path | Returns |
|---|---|
| `GET /health` | version, instance, MQTT connected, outbox size, device counts by state |
| `GET /metrics` | Prometheus text format |
| `GET /health/live` · `GET /health/ready` | process up · 200 once every polled device has finished a cycle, otherwise 503 with the waiting devices (open) |
| `GET /channels` | channels and their devices with state |
| `GET /devices/{id}` | config, block plan, `bad_config` tags, state, cycle time, last error |
| `GET /devices/{id}/values` | cached value, quality and source timestamp per tag |
| `POST /devices/{id}/read-once` | one full read now, serialized with polling |
| `POST /reload` | re-read the config; returns started / restarted / stopped / unchanged channels |

Device ids contain `/` and spaces: `curl -H "Authorization: Bearer $T" 'http://127.0.0.1:8080/devices/Plant%20A/PLC1/values'`.

| Metric | Type | Labels |
|---|---|---|
| `poll_requests_total` | counter | `device`, `result` = `ok`, `timeout`, `conn_error`, `bad_config`, `error` |
| `poll_cycle_seconds` | histogram | `device` |
| `poll_overrun_total` | counter | `device` (cycles longer than their scan rate) |
| `device_state` | gauge | `device` (0 ok, 1 offline, 2 demoted) |
| `push_updates_total` | counter | `device`: values a driver delivered between scans (a subscription, D-460); only for devices that subscribe |
| `push_overflow_total` | counter | `device`: pushed values dropped because the engine's queue was full (the newest value of each tag is kept) |
| `driver_events_total` | counter | `driver`, `event`: things a driver counts on its own; the SNMP trap listener (D-500) counts `trap_accepted`, `inform_acknowledged`, `inform_repeated`, `varbind_unmatched` and each reason a datagram was dropped (`unknown_source`, `bad_community`, `malformed`, `oversize`, `rate_limited`, ...). Series appear with the first event |
| `push_subscribed_tags` | gauge | `device`: tags delivered by a live subscription now, not polled |
| `mqtt_published_total` | counter | messages acknowledged by the broker |
| `mqtt_inflight` | gauge | `agent`: MQTT messages sent and not yet acknowledged, the drain's window (at most [`mqtt.max_inflight`](../northbound/index.md#how-fast-it-drains)); `mqtt` for the node's link, `streams-<connection>` for a stream's MQTT connection |
| `mqtt_ack_seconds` | histogram | `agent`: seconds from sending an MQTT message to the broker's acknowledgement (the round trip, plus any wait for the broker) |
| `mqtt_resent_total` | counter | `agent`: outbox rows that were in flight when an MQTT session ended; the next session sends them again, so the broker can get at most that many a second time |
| `saf_queue_messages` | gauge | messages waiting in the outbox |
| `saf_dropped_total` | counter | messages dropped by the `saf.max_bytes` cap |
| `stream_count` | gauge | `stream`, `counter` = `frames`, `messages`, `skipped`, `filtered`, `errors`, `queued`, `rate_limited`, `refused`, `paused_dropped`: what an [output stream](../configuration/streams.md) did since the last reload |
| `stream_published`, `stream_dropped`, `stream_skipped`, `stream_script_errors`, `stream_rejected` | gauge | `stream`: the same numbers as the `_System._Streams.<id>` system tags |
| `stream_outbox_messages`, `stream_outbox_bytes` | gauge | `stream`: the backlog of the stream's connection outbox (shared by the streams of one connection) |
| `stream_lag_seconds`, `stream_rate_per_second` | gauge | `stream`: age of the oldest unsent message (0 when drained); messages a second over the last minute |
| `stream_state` | gauge | `stream`, `state` = `ok`, `connecting`, `backlog`, `paused`, `faulted`, `idle`, `disabled`: 1 for the current state |


## Configuration API (`/api/v1`)

Reads return the config `revision` (also as `ETag`). **Every write needs `If-Match: <revision>`**: 428 without it, 412 when
the config changed since you read it. Writes need an admin token. `PUT` replaces, `PATCH` is a JSON merge patch (`null`
removes a key).

| Method and path | What |
|---|---|
| `GET /api/v1/about`, `/auth-info`, `/whoami` | version and API versions (open) · whether a token is needed (open) · your token's name and role, and `config_writable` |
| `GET /api/v1/status` | health, every polled device and the pending reload in one call |
| `GET /api/v1/outboxes`, `GET /api/v1/north/{agent}/outbox` | every durable agent's outbox: state, backlog, capacity, disk, drops (any token) |
| `POST /api/v1/north/{agent}/outbox/pause`, `/resume`, `/purge` | hold back, release or delete an outbox (admin, audited; purge needs `If-Match: <messages seen>`); see [store-and-forward](../northbound/index.md#store-and-forward) |
| `GET /api/v1/events` | the engine's recent log lines, newest first. Query: `since` (RFC 3339), `severity` (`debug`, `info`, `warning`, `error`), `source`, `limit` (default 100, max 1000), `before` (the previous page's `next_before`) |
| `GET /api/v1/drivers` · `GET /api/v1/drivers/{name}` | the drivers this build can poll: name, transport, `supports_identity`, `supports_browse`; the entry adds the JSON Schema of the device's `params`, the dtypes and address examples. An unknown or not compiled-in driver is 404 |
| `GET /api/v1/project/schema` | the JSON Schemas of `channel`, `device`, `tag` and `publish` (each with its `$defs`), the same documents as `schema/*.json` |
| `GET /api/v1/channels`, `/channels/{channel}`, `/devices` | read channels and devices |
| `POST /api/v1/channels` · `PATCH`, `DELETE /api/v1/channels/{channel}` | create, change (`enabled`) and delete channels; a delete is refused (409, `detail` lists each) while something of the project names a tag of a device in the channel |
| `POST /api/v1/devices/{id}/tags` (one tag or a list) · `PUT`, `PATCH`, `DELETE /api/v1/devices/{id}/tags/{tag}` | create, replace, merge-patch and delete tags (a rename or delete of a tag that has an override answers 409) |
| `POST /api/v1/channels/{channel}/devices` · `PUT`, `PATCH`, `DELETE /api/v1/devices/{id}` | create, replace, merge-patch and delete devices; a delete, or a `PUT`/`PATCH` that leaves out a tag, is refused (409, `detail` lists each) while an alarm, derived input, log column, exact `select` entry or interlock names the tag ([details](../configuration/index.md#deleting-a-device-or-a-channel-and-replacing-a-device)) |
| `POST /api/v1/devices/{id}/tags` (one tag or a list) · `PUT`, `PATCH`, `DELETE /api/v1/devices/{id}/tags/{tag}` | create, replace, merge-patch and delete tags; admin, `If-Match`, audited. A tag name the device has is 409; renaming or deleting a tag that has an override answers 409 for now. A rename (`PATCH` with `name`) rewrites what names the tag literally (alarm `tag`, derived input, wide log group column, `select` entry) in the same audited write and lists it as `references_updated` next to `data`; a `select` pattern is not rewritten and a warning says when the new name enters or leaves it. A rename or delete that would leave a name dangling, or that touches a write grant, is 409 with `detail` as a list of `{loc, msg, type}` and nothing written; there is no `force` ([renaming and deleting one tag](../configuration/index.md#renaming-and-deleting-one-tag)). `DELETE /api/v1/devices/{id}/tags` with a list is checked the same way. A tag nothing names is renamed and deleted as before The device's driver plans the tag first: an address or dtype it cannot read is 422 with its message and nothing is stored |
| `GET`, `POST /api/v1/devices/{id}/groups` · `GET`, `PATCH`, `DELETE /api/v1/devices/{id}/groups/{path}` | [tag groups](../configuration/index.md#tag-groups) of a device. The list (any token) has every group, named by a tag or listed as an object, with `path`, `name`, `parent`, `description`, `explicit`, `enabled`, `scan_ms`, `effective_enabled` and `effective_scan_ms` (what the groups above make of it), and the counts `tags` (directly in it), `total_tags` and `groups`; `q`, `sort` (`path`, `name`, `tags`, `total_tags`, `groups`), `order`, `limit` and `offset` as on the other lists. `POST` creates a group object (`{"path": "Line1.Pumps"}` or `{"name": "Pumps", "parent": "Line1"}`, with an optional `description`, `enabled` and `scan_ms`); a path that is a tag or a group already is 409. `PATCH` sets the `description` (`null` clears it), `enabled` (`false` stops the tags in and below the group from being read, exactly as if each had `enabled: false`) and `scan_ms` (the rate of the tags in and below it that have none of their own; `null` or 0 clears it; negative is 422), and renames or moves the group (`name`, `parent` with `""` for the device level, or the whole `path`): every tag below it is renamed in the same change, what names those tags follows or the change is refused with the list (409). `DELETE` removes the group; one with tags or groups in it needs `?recursive=true`. Writes: admin, `If-Match`, one revision, one audit entry (`group.create`, `group.update`, `group.rename`, `group.delete`), applied by `POST /api/v1/reload`. There is no `PUT` |
| `GET /api/v1/devices/{id}/dynamic-tags` | the dynamic tags OPC UA clients hold on the device now (TAG-13): `enabled`, `max`, `idle_s`, `count` and `items` (`key`, `address`, `dtype`, `dims`, `created`, `last_used`, `items` = monitored items holding it, `value`, `quality`). They are not in `/values`. 404 for a device that is not polled or has the feature off |
| `GET /api/v1/devices/{id}/status`, `/values`, `/plan`, `/identity`, `/tags` · `POST …/read-once` | the running device; `/values?include_system=true` adds the system tags |
| `GET /api/v1/system/tags` | all [system tags](../system-tags.md) |
| `GET /api/v1/project[?download=true]`, `/project/status`, `/project/pending`, `/project/revisions` | the whole config; summary and warnings; pending-reload status; revisions |
| `GET /api/v1/audit` | the audit log (who, when, what) |
| `POST /api/v1/reload` | apply the config; only changed channels restart |
| `GET /api/v1/support` | a support summary that hides addresses (open) |

Device-map, override and import writes answer `501` for now. A rename of a channel or device, and deleting one that has
map or override entries, answer `409`.

```bash
H="Authorization: Bearer $OPENCAP_TOKEN_ALICE"; API=http://127.0.0.1:8080/api/v1
REV=$(curl -s -H "$H" $API/project/status | grep -o '"revision":"\?[^,"}]*' | cut -d: -f2 | tr -d '"')
curl -s -H "$H" -H "If-Match: $REV" -H 'Content-Type: application/json' -X PATCH \
  -d '{"timeout_ms": 1500}' "$API/devices/Plant%20A/PLC1"
curl -s -H "$H" -X POST $API/reload
```

Every change is checked by loading the result as the engine would (a tag address is not parsed per driver); a `422` lists each error with
its field. The previous version is kept as `<file>.bak`, bodies are limited to 1 MiB, and every accepted change and reload is in
the audit log. If the config directory is read-only, writes answer `503` with the path.
