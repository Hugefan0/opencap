# Alarms (the KEPServerEX Alarms & Events equivalent)

Status: draft v1 (D-280). Config types: `opencap-core::config::alarms`. State machine, evaluation, persistence and engine:
`engine/north/alarms` (`opencap-alarms`).

opencap raises alarms from tag values, keeps their state across restarts, lets an operator acknowledge them, and
publishes them over MQTT and the REST API. Alarms are **read-only toward PLCs**: nothing here writes to a device, an
acknowledgement is stored in opencap only, and no code path sends an acknowledgement to a PLC (ADR-0008). The crate that
holds the alarm engine depends on no driver crate and on no write path (a test walks its dependency tree).

OPC AE (IF-05 in `plan/features/02-client-interfaces.md`) stays deferred. Sparkplug publishes tags, not alarms. The OPC UA
server shows the alarms as Alarms & Conditions events, read-only (`docs/northbound/opcua-server/index.md`, D-582): an
`AlarmConditionType` event on every change, `ConditionRefresh` for a client that connects later; acknowledging stays here.

## 1. Definitions

Alarms live in the project (`project.json`, key `alarms`, left out while empty). A v1 project has none: the API
answers `supported: false` and a write is a 409 (there is no project).

```json
{
  "alarms": [
    {"id": "tank1-level", "tag": "Plant A/PLC1/LEVEL", "type": "limit",
     "limits": {"hihi": {"value": 95}, "hi": {"value": 85, "message": "Tank 1 level high"}, "lo": {"value": 10}},
     "deadband": 1.0, "on_delay_ms": 2000, "off_delay_ms": 5000},
    {"id": "pump1-trip", "tag": "Plant A/PLC1/PUMP1_TRIP", "type": "digital", "state": true, "severity": 900},
    {"id": "tank1-fill-rate", "tag": "Plant A/PLC1/LEVEL", "type": "rate_of_change", "rate": 5.0, "per": "minute",
     "direction": "rise", "window_ms": 10000, "on_bad_quality": "raise"}
  ]
}
```

| Field | Types | Rule |
|---|---|---|
| `id` | all | slug of 1 to 40 characters `[a-z0-9-]`, unique among alarms. |
| `tag` | all | `Channel/Device/Tag` (the tag part may hold dots), the engineering (scaled) value of that tag. A derived tag's path works as any other. |
| `type` | all | `limit`, `digital`, `rate_of_change`. |
| `enabled` | all | default `true`. |
| `description` | all | free text, at most 500 characters. |
| `message` | all | the alarm text, at most 200 characters; empty: opencap writes one (`LEVEL HI limit 85`). |
| `severity` | all | 1 to 1000 (the OPC AE scale). Default: 600 digital, 500 rate of change; limits have their own defaults. |
| `limits` | limit | at least one of `hihi`, `hi`, `lo`, `lolo`, each `{value, severity?, message?}`. Default severity: `hihi` and `lolo` 900, `hi` and `lo` 600 (the definition's `severity` overrides the default, a limit's own severity wins). Values are finite and ordered: `lolo <= lo < hi <= hihi` over the limits given. |
| `deadband` | limit, rate | `>= 0`, in the tag's units (for rate of change: in rate units). Default 0. |
| `state` | digital | the value that is the alarm: `true` (default), `false`, a number or a text. |
| `rate` | rate | the limit, `> 0`, units of the tag per `per`. |
| `per` | rate | `second` (default), `minute`, `hour`. |
| `direction` | rate | `rise`, `fall` or `both` (default). |
| `window_ms` | rate | the time over which the rate is measured, 100 to 3 600 000, default 1000. |
| `on_delay_ms` | all | the condition must hold this long before the alarm is raised. 0 to 86 400 000, default 0. |
| `off_delay_ms` | all | the condition must be gone this long before the alarm clears. Same range, default 0. |
| `on_bad_quality` | all | `hold` (default) or `raise` (section 4). |
| `bad_severity` | all | severity of the bad-quality condition, 1 to 1000, default 500. |

A field of another type (a `limits` on a digital alarm) is a validation error, as is an unknown field. Limit and rate of
change need a numeric tag (a bool or string tag is refused). A digital alarm on a string tag needs a text `state`; on a
bool or numeric tag a bool or number.

A definition whose tag does not exist (deleted or renamed since) does not stop the project from loading: the load warns,
the API lists it under `problems`, and its conditions keep their last state until the definition is fixed or removed.
Creating or changing a definition through the API with an unknown tag is refused (422). At most 10 000 definitions.

## 2. Conditions

One definition makes one or more **conditions**, each with its own state and its own acknowledgement. The key of a
condition is `<id>:<condition>`:

| `type` | conditions |
|---|---|
| `limit` | `hihi`, `hi`, `lo`, `lolo` (those configured). They are independent: above `hihi` both `hi` and `hihi` are active. |
| `digital` | `state` |
| `rate_of_change` | `rate` |
| any, with `on_bad_quality: raise` | additionally `bad` |

## 3. Evaluation

Each new reading gives every condition one of three answers: **set** (the alarm condition is met), **reset** (it is
gone) or **hold** (neither: keep things as they are).

| condition | set | reset | hold |
|---|---|---|---|
| `hi`, `hihi` | `v >= limit` | `v < limit - deadband` | between |
| `lo`, `lolo` | `v <= limit` | `v > limit + deadband` | between |
| `state` | the value equals `state` | otherwise | |
| `rate` | `r >= rate` | `r < rate - deadband` | between, or not enough history |

A bool `state` compares a number as true when it is not zero. `r` is `(v - v_ref) / (t - t_ref)` scaled to `per`, where
`(t_ref, v_ref)` is the newest sample at least `window_ms` older than `(t, v)`; `r` is negated for `fall` and taken
absolute for `both`. Until a sample that old exists the answer is hold (so a rate alarm says nothing for the first
`window_ms` after a start or after a bad period). A value that is not a finite number is hold.

**Delays.** A condition that is not active is raised once the answer has been **set** continuously for `on_delay_ms`; any
other answer starts the wait again. An active condition clears once the answer has been **reset** continuously for
`off_delay_ms`; any other answer starts the wait again. The engine wakes itself for a pending delay: no new reading is
needed.

## 4. Quality

A reading whose quality is not `good` gives **hold** to every process condition (`hi`, `state`, `rate`, ...): a lost
link never clears an alarm and never raises a process alarm; pending delays start again; the rate history is dropped.

With `on_bad_quality: raise` the definition also has the condition `bad`: **set** while the quality is `bad_comm`,
`bad_config`, `bad_decode`, or `stale` after the tag has had a value; **reset** while it is `good`. The delays apply to
it too. A tag that has never been read since the start is hold: a restart raises no bad-quality alarms.

## 5. States and acknowledgement

| state | meaning |
|---|---|
| `cleared` | the condition is gone and nothing is waiting (normal; not in the active list) |
| `active` | the condition is met and nobody has acknowledged it |
| `acknowledged` | the condition is met and it is acknowledged |
| `unacked_cleared` | the condition went away before anybody acknowledged it |

| from | raised | goes away | acknowledged |
|---|---|---|---|
| `cleared` | `active` (new occurrence) | | refused |
| `active` | | `unacked_cleared` | `acknowledged` |
| `acknowledged` | | `cleared` | refused |
| `unacked_cleared` | `active` (new occurrence) | | `cleared` |

Each time a condition is raised it gets the next **occurrence** number (1, 2, ...). An acknowledgement may name the
occurrence the operator saw; if the condition has been raised again meanwhile the acknowledgement is refused (409), so
nobody acknowledges an alarm they have not seen. An acknowledgement carries the user (the API token's name), the time and
an optional comment of at most 500 characters.

Besides `activated`, `cleared` and `acknowledged`, the history records `removed` (the definition or the limit was
deleted, or the definition now names another tag) and `disabled`: both drop the condition's state.

## 6. Persistence

State and history are in a SQLite file next to the outbox: `alarms.path` of the node settings, by default
`alarms.sqlite` in the directory of `saf.path`. A state change and its history row are written in one transaction
(WAL, `synchronous=FULL`) before anything is sent.

After a restart every condition has the state, occurrence, times and acknowledgement it had. Conditions that are still
met stay as they are without a new event; ones that went away while opencap was down clear after the first good reading
(and the off delay). Pending delays and the rate history are not kept: they start again.

History is kept to `alarms.history_max_rows` (default 200 000, 1000 to 10 000 000), oldest rows first; rows that have
not yet been handed to MQTT are never pruned.

If the file cannot be opened, the engine logs `alarm.store_failed`, runs without alarms and the alarm routes answer
503 with the reason; polling and publishing are not affected.

## 7. Events in the log

Each change is also one log line, so it shows in `GET /api/v1/events` and the UI's event log:
`alarm.activated` (level `warning`, reason `alarm`), `alarm.cleared`, `alarm.acknowledged`, `alarm.removed`,
`alarm.disabled` (level `info`), with `alarm` (the key), `device`, `tag`, `state`, `alarm_severity` (the log's own
`severity` is the level), `occurrence` and, for an acknowledgement, `who`. An activation is a state change: the log's
flood control never drops one.

## 8. API

Reading needs any token; acknowledging needs the `operator` or `admin` role; changing definitions needs `admin` and
`If-Match`. With no token configured the API is read-only, so nothing can be acknowledged.

| Route | Does |
|---|---|
| `GET /api/v1/alarms` | the conditions that are not `cleared`. Query: `state` (comma list), `min_severity`, `alarm` (definition id), `tag` (substring, case ignored), `sort` (`severity` default, `since`, `tag`, `state`), `order`, `limit`, `offset`. Answers `{supported, items, total, limit, offset, summary: {active, acknowledged, unacked_cleared, unacknowledged, highest_severity}}`. |
| `GET /api/v1/alarms/history` | events newest first. Query: `from`, `to` (RFC 3339), `alarm`, `key`, `tag` (substring), `event` (comma list), `min_severity`, `limit` (1 to 1000, default 100), `before` (the previous page's `next_before`). |
| `POST /api/v1/alarms/{key}/ack` | body `{comment?, occurrence?}`. 200 with the condition; 404 no such condition; 409 nothing to acknowledge, or `occurrence` is not the current one. |
| `POST /api/v1/alarms/ack-all` | body `{comment?, min_severity?, alarm?, tag?}`: acknowledges every unacknowledged condition that matches. Answers `{acknowledged, keys}`. |
| `GET /api/v1/alarms/definitions` | `{revision, supported, total, definitions, problems: [{id, message}]}`. |
| `POST /api/v1/alarms/definitions` | create (201). |
| `GET\|PUT\|DELETE /api/v1/alarms/definitions/{id}` | read, replace, delete. |

An item of the active list:

```json
{"key": "tank1-level:hi", "alarm": "tank1-level", "condition": "hi", "tag": "Plant A/PLC1/LEVEL",
 "state": "active", "severity": 600, "priority": "high", "message": "Tank 1 level high", "value": 86.4,
 "quality": "good", "occurrence": 3, "active_since": "2026-12-03T10:15:00.123Z", "cleared_at": null,
 "ack_by": null, "ack_at": null, "comment": null, "last_change": "2026-12-03T10:15:00.123Z"}
```

`value` is the value at the last state change; `priority` names the severity band: 1 to 250 `low`, 251 to 500 `medium`,
501 to 750 `high`, 751 to 1000 `critical`. A history row has the same fields plus `seq`, `event`, `time`, `who`.

Every acknowledgement is written to the **audit log** (action `alarm.ack`, target the key, with who, role, time,
occurrence and comment) before it is applied; if the audit line cannot be written, nothing is acknowledged. Definition
changes are audited as `alarm.create`, `alarm.update`, `alarm.delete` like every configuration write, and take effect at
the next reload.

## 9. MQTT

Alarms go to the node's MQTT broker through the same store-and-forward outbox as data (switch: `alarms.mqtt`, default
`true`). The topics follow the status topic's shape, `<prefix>/<channel>/<device>/...`, and the bodies carry the same
envelope as the SubDevice JSON payload (`SubDeviceId`, `FirmVersion`, `Env`, `isSecure`, `DateTime` in
`payload.timezone`), so a consumer of that payload reads them the same way. The data payload itself does not change.

**State** (retained): `<prefix>/<channel>/<device>/alarms/state`, every condition of the device that is not `cleared`
(an empty list when there is none). Sent at start, after a reload and after every change.

```json
{"SubDeviceId":"SUB_PLC1","FirmVersion":"opencap-1.0.1","Env":"prod","isSecure":false,"Alarms":[
 {"Id":"tank1-level:hi","Tag":"LEVEL","Condition":"hi","State":"active","Severity":600,"Message":"Tank 1 level high",
  "Value":86.4,"Quality":"good","Occurrence":3,"ActiveSince":"2026-12-03 15:45:00","ClearedAt":null,"AckBy":null,
  "AckTime":null}],"DateTime":"2026-12-03 15:45:00"}
```

**Events** (not retained): `<prefix>/<channel>/<device>/alarms/event`, one message per change: the same envelope with
`"Alarm": {...the fields above..., "Event": "activated", "Seq": 42}` in place of `"Alarms"`.

Events are sent **at least once, in order**: a history row is marked as sent only after the message is in the outbox, so
a crash in between sends it again after the restart. `Seq` (the history row number) lets a consumer drop a repeat.

## 10. Not in v1

Deviation alarms (against a setpoint tag), shelving and suppression, alarm areas and groups, acknowledgement required per
alarm, notifications (e-mail, SMS), OPC AE, acknowledging from an OPC UA client, Sparkplug alarm metrics, alarms as stream
triggers, import of KEPServerEX Alarms & Events conditions.
