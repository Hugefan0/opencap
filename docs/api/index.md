# API reference

![Health endpoint](../assets/guide/t-health.png)
*Nobody has to sign in for `/health/ready` and `/health/live`.*


The engine serves an HTTP API on `api.bind:api.port` (default `127.0.0.1:8080`), the web UI under `/ui/`, and the routes below.

Bind the API to localhost, a plant network or a VPN address: it has no HTTPS. `/health` and `/metrics` are open, for
monitoring. Every other route needs a [user account](../configuration/users.md) with the role for it.

## Signing in

| Who | How |
|---|---|
| `curl` and scripts | HTTP Basic with each request: `curl -u anna http://127.0.0.1:8080/api/v1/channels` asks for the password; [a file for a script](../configuration/users.md#scripts) |
| programs that ask often, the web UI | `POST /api/v1/login` with `{"name", "password"}` gives a `session`, which goes with each request in the header `X-OpenTag-Session` |
| the WebSocket `/api/v1/ws` from a browser | the subprotocol `opentag.session.<session>` beside `opentag.v1`. The close code 4401 means: sign in again |

| Method and path | What |
|---|---|
| `GET /api/v1/auth-info` | whether there are accounts, and where the first one can be made (open) |
| `POST /api/v1/login` · `POST /api/v1/logout` | begins a session (open) · ends it |
| `GET`, `POST /api/v1/setup` | the first login: name and password of the first admin, and the MQTT broker; on the computer of the engine only, while there is no account |
| `PUT /api/v1/account/password` | `{"current", "new"}`: your own password. Your other sessions end |
| `GET`, `POST /api/v1/users` · `PATCH`, `DELETE /api/v1/users/{name}` | the accounts (admin). They have no `If-Match`: the last change wins |

A refusal has a `reason` beside its `detail`, for programs: `sign_in`, `session_ended`, `wrong_password`, `tokens_are_gone` (401), `role`,
`change_password`, `no_accounts`, `origin`, `command_line` (403), `last_admin`, `own_account`, `name_taken`, `first_admin` (409), `try_later` (429,
with `Retry-After`), `accounts_unreadable`, `accounts_read_only`, `not_recorded` (503). [What to do about them](../configuration/users.md#when-it-does-not-work).
The contract with every field is [`api/openapi.json`](https://github.com/openscada-projects/OpenTag/blob/main/api/openapi.json).

## The running engine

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

Device ids contain `/` and spaces: `curl -u anna 'http://127.0.0.1:8080/devices/Plant%20A/PLC1/values'`.

| Metric | Type | Labels |
|---|---|---|
| `poll_requests_total` | counter | `device`, `result` = `ok`, `timeout`, `conn_error`, `bad_config`, `error` |
| `poll_cycle_seconds` | histogram | `device` |
| `poll_overrun_total` | counter | `device` (cycles longer than their scan rate) |
| `device_state` | gauge | `device` (0 ok, 1 offline, 2 demoted) |
| `device_path_switches_total` | counter | `device`: changes to the next of its [addresses](../configuration/paths.md); only for devices with `hosts` |
| `serialization_turns_total`, `serialization_owned_seconds_total` | counter | `channel`: its turns in its [`serialization_group`](../configuration/shared-medium.md) and the seconds they took; only for channels with one |
| `push_updates_total` | counter | `device`: values a driver delivered between scans (a subscription, D-460); only for devices that subscribe |
| `push_overflow_total` | counter | `device`: pushed values dropped because the engine's queue was full (the newest value of each tag is kept) |
| `driver_events_total` | counter | `driver`, `event`: things a driver counts on its own; the SNMP trap listener (D-500) counts `trap_accepted`, `inform_acknowledged`, `inform_repeated`, `varbind_unmatched` and each reason a datagram was dropped (`unknown_source`, `bad_community`, `malformed`, `oversize`, `rate_limited`, ...). Series appear with the first event |
| `push_subscribed_tags` | gauge | `device`: tags delivered by a live subscription now, not polled |
| `mqtt_published_total` | counter | messages acknowledged by the broker |
| `mqtt_inflight` | gauge | `agent`: MQTT messages sent and not yet acknowledged, the drain's window (at most [`mqtt.max_inflight`](../northbound/index.md#how-fast-it-drains)); `mqtt` for the node's link, `streams-<connection>` for a stream's MQTT connection |
| `mqtt_ack_seconds` | histogram | `agent`: seconds from sending an MQTT message to the broker's acknowledgement (the round trip, plus any wait for the broker) |
| `mqtt_resent_total` | counter | `agent`: outbox rows that were in flight when an MQTT session ended; the next session sends them again, so the broker can get at most that many a second time |
| `engine_worker_threads` | gauge | threads that poll the devices ([the setting](../deployment.md#threads)) |
| `engine_runtime_threads` | gauge | `runtime` = `polls`, `engine`, `api`: threads of each [group](../deployment.md#threads) |
| `saf_queue_messages` | gauge | messages waiting in the outbox |
| `saf_dropped_total` | counter | messages dropped by the `saf.max_bytes` cap |
| `stream_count` | gauge | `stream`, `counter` = `frames`, `messages`, `skipped`, `filtered`, `errors`, `queued`, `rate_limited`, `refused`, `paused_dropped`: what an [output stream](../configuration/streams.md) did since the last reload |
| `stream_published`, `stream_dropped`, `stream_skipped`, `stream_script_errors`, `stream_rejected` | gauge | `stream`: the same numbers as the `_System._Streams.<id>` system tags |
| `stream_outbox_messages`, `stream_outbox_bytes` | gauge | `stream`: the backlog of the stream's connection outbox (shared by the streams of one connection) |
| `stream_lag_seconds`, `stream_rate_per_second` | gauge | `stream`: age of the oldest unsent message (0 when drained); messages a second over the last minute |
| `stream_state` | gauge | `stream`, `state` = `ok`, `connecting`, `backlog`, `paused`, `faulted`, `idle`, `disabled`: 1 for the current state |


## Configuration API (`/api/v1`)

Reads return the config `revision` (also as `ETag`). **Every write needs `If-Match: <revision>`**: 428 without it, 412 when
the config changed since you read it. What a change needs is a permission of the caller's
[role](../configuration/users.md#roles) (`x-permission` in the contract); An account with [access by station](../configuration/users.md#access-by-station) gets what `x-station` says, at its stations only: another one answers 404. "admin" below means the built-in role that has them all. `PUT` replaces, `PATCH` is a JSON merge patch (`null`
removes a key).

| Method and path | What |
|---|---|
| `GET /api/v1/about`, `/whoami` | version and API versions (open) · your name and role, whether you have to choose a password (`change_password`), and `config_writable` |
| `GET /api/v1/status` | health, every polled device and the pending reload in one call |
| `GET /api/v1/outboxes`, `GET /api/v1/north/{agent}/outbox` | every durable agent's outbox: state, backlog, capacity, disk, drops (any account) |
| `POST /api/v1/north/{agent}/outbox/pause`, `/resume`, `/purge` | hold back, release or delete an outbox (admin, audited; purge needs `If-Match: <messages seen>`); see [store-and-forward](../northbound/index.md#store-and-forward) |
| `GET /api/v1/events` | the engine's recent log lines, newest first. Query: `since` (RFC 3339), `severity` (`debug`, `info`, `warning`, `error`), `source`, `limit` (default 100, max 1000), `before` (the previous page's `next_before`) |
| `GET /api/v1/drivers` · `GET /api/v1/drivers/{name}` | the drivers this build can poll: name, transport, `supports_identity`, `supports_browse`, `supports_discovery`; the entry adds the JSON Schema of the device's `params`, the dtypes and address examples. An unknown or not compiled-in driver is 404 |
| `GET /api/v1/drivers/{name}/address-help` | how an address of the driver is written: `forms` (`area`, `form`, `example`, `dtype` to begin with), `examples` and `dtypes` |
| `GET /api/v1/browse?path=` | what is directly at a path of the project: channels, then devices, tag groups and tags, derived tags where they appear. Take the `path` of an entry to go on. `q` or `all=true` lists the tags on all levels below instead; `include_system=true` adds the system tags; `limit` (default 500) and `offset` page. Any account; one with access by station sees its stations only. A level of a project with 250 000 tags takes less than 100 ms and a search less than 2 s, not counting the first request after a change of the project, which reads it |
| `POST /api/v1/devices/{id}/tags/validate` | would the driver read this tag? Send a draft (`address`, `dtype`); the answer is `{"ok", "reason"}`. Nothing is written and the device is not asked (needs `project.edit`) |
| `GET /api/v1/project/schema` | the JSON Schemas of `channel`, `device`, `tag` and `publish` (each with its `$defs`), the same documents as `schema/*.json` |
| `GET /api/v1/channels`, `/channels/{channel}`, `/devices` | read channels and devices; a channel comes with its `description`, the `drivers` of its devices, `tags` (configured) and `tags_enabled` (on by their own switch and their groups) |
| `POST /api/v1/channels` · `PATCH`, `DELETE /api/v1/channels/{channel}` | create, change (`enabled`, `name`, `description`) and delete channels; another `name` needs `project.edit` for the whole node, and [what names its tags follows](../configuration/index.md#renaming-a-channel-or-a-device-and-moving-a-device-to-another-channel), `?dry_run=true` shows what; a delete is refused (409, `detail` lists each) while something of the project names a tag of a device in the channel |
| `POST /api/v1/channels/{channel}/devices` · `PUT`, `PATCH`, `DELETE /api/v1/devices/{id}` | create, replace, merge-patch, rename and move (`name`, `channel`; `?dry_run=true` shows what follows) and delete devices; a delete, or a `PUT`/`PATCH` that leaves out a tag, is refused (409, `detail` lists each) while an alarm, derived input, log column, exact `select` entry or interlock names the tag ([details](../configuration/index.md#deleting-a-device-or-a-channel-and-replacing-a-device)) |
| `POST`, `GET`, `DELETE /api/v1/channels/{channel}/discover` | look for EtherNet/IP devices in a range of addresses: start a search, see how far it is and who has answered, end it (admin, also to read). [More below](#looking-for-devices) |
| `POST /api/v1/devices/{id}/tags` (one tag or a list) · `PUT`, `PATCH`, `DELETE /api/v1/devices/{id}/tags/{tag}` | create, replace, merge-patch and delete tags; admin, `If-Match`, audited. A tag name the device has is 409. A rename (`PATCH` with `name`) rewrites what names the tag literally (alarm `tag`, derived input, wide log group column, `select` entry) in the same audited write and lists it as `references_updated` next to `data`; a `select` pattern is not rewritten and a warning says when the new name enters or leaves it. A rename or delete that would leave a name dangling, or that touches a write grant, is 409 with `detail` as a list of `{loc, msg, type}` and nothing written; there is no `force` ([renaming and deleting one tag](../configuration/index.md#renaming-and-deleting-one-tag)). `DELETE /api/v1/devices/{id}/tags` with a list is checked the same way. The device's driver plans the tag first: an address or dtype it cannot read is 422 with its message and nothing is stored |
| `GET`, `POST /api/v1/devices/{id}/groups` · `GET`, `PATCH`, `DELETE /api/v1/devices/{id}/groups/{path}` | [tag groups](../configuration/index.md#tag-groups) of a device. The list (any account) has every group, named by a tag or listed as an object, with `path`, `name`, `parent`, `description`, `explicit`, `enabled`, `scan_ms`, `effective_enabled` and `effective_scan_ms` (what the groups above make of it), and the counts `tags` (directly in it), `total_tags` and `groups`; `q`, `sort` (`path`, `name`, `tags`, `total_tags`, `groups`), `order`, `limit` and `offset` as on the other lists. `POST` creates a group object (`{"path": "Line1.Pumps"}` or `{"name": "Pumps", "parent": "Line1"}`, with an optional `description`, `enabled` and `scan_ms`); a path that is a tag or a group already is 409. `PATCH` sets the `description` (`null` clears it), `enabled` (`false` stops the tags in and below the group from being read, exactly as if each had `enabled: false`) and `scan_ms` (the rate of the tags in and below it that have none of their own; `null` or 0 clears it; negative is 422), and renames or moves the group (`name`, `parent` with `""` for the device level, or the whole `path`): every tag below it is renamed in the same change, what names those tags follows or the change is refused with the list (409). `DELETE` removes the group; one with tags or groups in it needs `?recursive=true`. Writes: admin, `If-Match`, one revision, one audit entry (`group.create`, `group.update`, `group.rename`, `group.delete`), applied by `POST /api/v1/reload`. There is no `PUT` |
| `GET /api/v1/devices/{id}/dynamic-tags` | the dynamic tags OPC UA clients hold on the device now (TAG-13): `enabled`, `max`, `idle_s`, `count` and `items` (`key`, `address`, `dtype`, `dims`, `created`, `last_used`, `items` = monitored items holding it, `value`, `quality`). They are not in `/values`. 404 for a device that is not polled or has the feature off |
| `GET /api/v1/devices/{id}/status`, `/values`, `/plan`, `/identity`, `/tags` · `POST …/read-once` | the running device; `/status` has the number of tags of each quality (`qualities`); `/values?include_system=true` adds the system tags, and `/values?tag=A&tag=B` answers for these tags only (a name the device does not have is left out) |
| `GET /api/v1/system/tags` | all [system tags](../system-tags.md); `prefix` for those whose path begins with it. With `q` (part of the path, whatever the case), `limit` (1 to 10,000, 500 by default) or `offset` the answer is a page of the list sorted by path, with `total`, `limit` and `offset`; `at=<path>` gives the page that has this tag. On a large project ask for pages: the whole list is 8.5 MB at 200,000 tags in 2,000 devices |
| `GET /api/v1/project[?download=true]`, `/project/status`, `/project/pending`, `/project/revisions` | the whole config; summary and warnings; pending-reload status; revisions |
| `GET /api/v1/history?tag=&from=&to=` | what the data logger wrote to a SQLite destination for one tag: its rows, or with `interval` buckets with `min`, `max`, `avg`, `first`, `last`, `count` and `quality`; `before=true` adds the last row before the range (any account; [data logger](../configuration/data-logger.md#reading-the-values-back-get-apiv1history)) |
| `GET /api/v1/history/tags` | the tags that can be read back so, with `q`, `limit` and `offset` as on the other lists, `tag` for one tag and `all=true` for the tags nothing writes as well; each with its dtype, unit, description and log groups, and what each group does (`writes`, `every_ms`, `retain_days`) (any account) |
| `GET`, `PUT`, `PATCH /api/v1/node/settings` | the settings of the node: all with their values and the text; replace the text (`{"text": "…"}`); change some by path (`{"mqtt.port": 8883, "log_level": null}`). `403` with type `locked` for one that changes on the computer of the engine only; the answer of a change lists in `restart_needed` the blocks that a reload does not put in force. A secret is named by the variable that holds it, never written out (422) |
| `GET /api/v1/config/versions[?limit=&before=]`, `…/{id}`, `…/{id}/files/{name}` | who changed the configuration; what a version changed and what going back to it would change; its `project.json` or `node.yaml` |
| `POST /api/v1/config/versions/{id}/restore` | go back to it, with `If-Match` (`current_revision` of the version). `409` when it allows other PLC writes than now and the body does not say `{"writes": "as_now"}` or `"as_then"` |
| `GET`, `POST /api/v1/roles` · `PUT`, `DELETE /api/v1/roles/{name}` | the [roles](../configuration/users.md#roles) of the node (`users.manage`) |
| `POST /api/v1/writes/on` | switch PLC writes on, with the password of the caller (`writes.switch`) |
| `GET /api/v1/audit` | the audit log (who, when, what); changes of accounts and sign-ins only for an admin |
| `POST /api/v1/reload` | apply the config; only changed channels restart |
| `GET /api/v1/support` | a support summary that hides addresses (any account) |

A path takes the methods the contract lists for it; any other answers `405`, with the ones it takes in `Allow`.

With `{"name": "anna", "password": "..."}` in the file `login.json`:

```bash
API=http://127.0.0.1:8080/api/v1
H="X-OpenTag-Session: $(curl -s -H 'Content-Type: application/json' -d @login.json $API/login | jq -r .session)"
REV=$(curl -s -H "$H" $API/project/status | grep -o '"revision":"\?[^,"}]*' | cut -d: -f2 | tr -d '"')
curl -s -H "$H" -H "If-Match: $REV" -H 'Content-Type: application/json' -X PATCH \
  -d '{"timeout_ms": 1500}' "$API/devices/Plant%20A/PLC1"
curl -s -H "$H" -X POST $API/reload
curl -s -H "$H" -X POST $API/logout
```

Every change is checked by loading the result as the engine would (a tag address is not parsed per driver); a `422` lists each error with
its field. Every version can be had back, bodies are limited to 1 MiB, and every accepted change and reload is in
the audit log. If the config directory is read-only, writes answer `503` with the path.

## Looking for devices

`POST /api/v1/channels/{channel}/discover` starts a search and answers `202` at once. `GET` on the same path tells how far it is,
`DELETE` ends it. All three need an admin. Which addresses are asked, why a device can be missing and what the people who own the network
have to know: [Finding devices](../configuration/discovery.md).

```bash
curl -u anna -H 'Content-Type: application/json' -d '{"driver": "ab_logix", "range": "192.168.1.0/24"}' \
  http://127.0.0.1:8080/api/v1/channels/Line%201/discover
```

- **What is sent:** one UDP datagram that asks "who are you?" (EtherNet/IP List Identity), to one address of the range every 300
  ms, at most twice to each. It opens no connection and changes nothing in a device.
- **`range`:** `192.168.1.0/24`, `192.168.1.10-192.168.1.40`, `192.168.1.10-40` or one address, in private networks only. Of
  more than 256 addresses the first 256 are asked, and `limit_reached` is true. The network and the broadcast address of the range
  are left out, and so is every address that ends in `.0` or `.255`.
- **`timeout_ms`:** how long the search waits for answers after each of its two rounds: 500 to 5000, 2500 without it.
- **`state`:** `idle` (no search of this channel is known), `running`, `done`, `cancelled` or `failed` (then `error` says why).
  The engine runs one search at a time and keeps the last one until the next one starts or the engine stops.
- **`devices`:** who has answered, with the `identity` of each, the `driver` and the `params` to add it with, a free `name`, and
  in `present` the id of a device of the project that has this address already. Without one the project can still have the
  device, by a host name. A `hint` of `slot` means: set the slot of the controller if it is not 0. A device that does not answer
  is not in the list; it can be there all the same.

A search adds nothing to the project. To add a device, send its `name`, `driver`, `host`, `port` and `params` with `"tags": []` to
`POST /api/v1/channels/{channel}/devices`, and reload.

`409` means that the driver cannot look for devices (`supports_discovery` is false), that a search is running, that this node is
not the active one of its pair, or that the engine is stopping. `503` means that the start could not be written to the audit log,
or that the node keeps none (`api.audit_log` is empty). In all these cases nothing is sent. The audit log has `discovery.start`,
and `discovery.cancel` when somebody ended a search.

## Long actions: jobs

A request that waits for a device can be asked not to wait. With the header `Prefer: respond-async` the answer is `202` at
once, with a job and its address in `Location`. Today this is offered by the browse of a device:
`POST /api/v1/devices/{id}/browse` and `POST /api/v1/devices/browse`. Without the header both answer as before.

```bash
curl -u anna -i -X POST -H 'Prefer: respond-async' http://127.0.0.1:8080/api/v1/devices/Plant%20A/PLC1/browse
curl -u anna http://127.0.0.1:8080/api/v1/jobs/<id>
```

`GET /api/v1/jobs/{id}` answers `{id, href, action, device, started_by, ttl_s, state, error, result}`. `state` is `running`,
`done` (then `result` is what the request would have answered) or `failed` (then `error` says why). A finished job is kept for
`ttl_s` seconds (30 without it, at most 300; a number in the body or the query of the request), then it is `404`. Jobs are in
memory: a restart forgets them. At most 4 browse jobs run at once, one more is `429` with `Retry-After`; of the finished ones
the last 16 are held. A job is shown to whoever has `devices.probe` at the station of its device, and one about a device that is
not saved only to whoever started it; everybody else gets `404`.

The search for devices has its own start and `GET` ([above](#looking-for-devices)): there is one for the whole engine, it
belongs to a channel, shows what it has found while it runs and can be ended.

## Plug-ins

`/api/v1/plugins/{kind}/{name}` is reserved for the settings of plug-ins. There is no kind yet, and nothing answers there.
The north side of this node (MQTT, Sparkplug B, the OPC UA, Modbus, IEC 104 and DNP3 servers) is configured in the
[settings of the node](#configuration-api-apiv1), output streams and their connections with their own routes.
`/api/v1/north/{agent}/...` is what an agent does, not how it is set up.
