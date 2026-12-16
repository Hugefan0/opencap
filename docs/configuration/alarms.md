# Alarms

opencap raises alarms from tag values: limits (HIHI, HI, LO, LOLO), digital states and rate of change, each with a
deadband, on and off delays and a severity from 1 to 1000. The state of every alarm survives a restart, an operator
acknowledges it, and changes go to MQTT and the REST API. This is the counterpart of the KEPServerEX Alarms & Events
plug-in. OPC AE is not offered.

**Alarms never write to a PLC.** An acknowledgement is stored in opencap only.

Alarms are part of the project (`project.json`).

## Define an alarm

In `project.json`:

```json
{
  "alarms": [
    {"id": "tank1-level", "tag": "Plant A/PLC1/LEVEL", "type": "limit",
     "limits": {"hihi": {"value": 95}, "hi": {"value": 85, "message": "Tank 1 level high"}, "lo": {"value": 10}},
     "deadband": 1.0, "on_delay_ms": 2000},
    {"id": "pump1-trip", "tag": "Plant A/PLC1/PUMP1_TRIP", "type": "digital", "state": true, "severity": 900},
    {"id": "tank1-fill", "tag": "Plant A/PLC1/LEVEL", "type": "rate_of_change", "rate": 5.0, "per": "minute",
     "direction": "rise", "window_ms": 10000, "on_bad_quality": "raise"}
  ]
}
```

or through the API (admin token, with the revision of your last read as `If-Match`):
`POST /api/v1/alarms/definitions`. A change takes effect at the next reload. A derived tag's path works like any other
tag.

| Field | Meaning |
|---|---|
| `limits` | a high limit raises at or above its value and clears below the value less the deadband; low limits mirror it. Each configured limit is an alarm of its own. |
| `state` | digital: the value that is the alarm (`true` by default, or `false`, a number, a text). |
| `rate`, `per`, `direction`, `window_ms` | the change over at least `window_ms`, per second, minute or hour. |
| `on_delay_ms`, `off_delay_ms` | how long the condition must hold, or be gone. |
| `on_bad_quality` | `hold` (default): a lost link neither raises nor clears. `raise`: an extra alarm while the quality is bad. |

## In the web UI

![Current alarms](../assets/features/alarms-current.png)
*Current alarms, with an Acknowledge button.*

![Alarm definitions](../assets/features/alarms-definitions.png)

![Alarm editor](../assets/features/alarms-editor.png)
*The alarm editor of one tag.*

![Alarm history](../assets/features/alarms-history.png)


**Alarms & Events** (top menu, and a node of the project tree) shows the current alarms with an **Acknowledge** button,
the event history, and the definitions. **New alarm…**, or the **Alarms…** button of a tag selected in the project tree,
opens the alarm editor of that tag. Reload after saving.

## States and acknowledgement

| State | Meaning |
|---|---|
| `active` | the condition is met, nobody has acknowledged it |
| `acknowledged` | met and acknowledged |
| `unacked_cleared` | gone again before anybody acknowledged it |

Acknowledging needs an `operator` or `admin` token. Who did it, and when, is in the audit log.

```bash
curl -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8080/api/v1/alarms
curl -X POST -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8080/api/v1/alarms/tank1-level:hi/ack
curl -X POST -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8080/api/v1/alarms/ack-all
curl -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:8080/api/v1/alarms/history?limit=50"
```

Replace the host and port with your node's `api.bind` and `api.port`.

## MQTT

For each device with alarms, under the node's topic prefix:

- `<prefix>/<channel>/<device>/alarms/state` (retained): every alarm of the device that is not cleared.
- `<prefix>/<channel>/<device>/alarms/event`: one message per change.

Both carry the envelope of the SubDevice JSON payload (`SubDeviceId`, `FirmVersion`, `Env`, `isSecure`, `DateTime`).
Events are kept while the broker is away and are delivered at least once, in order; `Seq` identifies a repeat.
Sparkplug and the OPC UA server do not publish alarms.

## Node settings

In `node.yaml`:

```yaml
alarms:
  path: data/alarms.sqlite     # default: alarms.sqlite next to the outbox (saf.path)
  history_max_rows: 200000     # oldest rows go first
  mqtt: true                   # false: API only
```

Back the file up with the node: it holds the standing alarms and their history.

## Not available yet

Deviation alarms, shelving and suppression, alarm areas, notifications by e-mail or SMS, acknowledging from an OPC UA client (the OPC UA server shows the alarms as events and answers `ConditionRefresh`, read-only),
and importing KEPServerEX Alarms & Events conditions.
