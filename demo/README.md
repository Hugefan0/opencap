# OpenTag demo: a working system in one command

Two simulated devices (a water tank and a pump, 12 tags, no PLC needed) polled by the real
OpenTag poller and published to an MQTT broker, with the admin API and web UI running.

```bash
# opentag-engine from a release archive, or: cargo build --release --manifest-path engine/Cargo.toml -p opentag-engine
PATH="$PWD/engine/target/release:$PATH" demo/run_demo.sh        # also needs mosquitto: apt install mosquitto
```

The script starts a throwaway broker on `127.0.0.1:1883` if none is running, then `opentag-engine run`.
Each device publishes one SubDevice JSON every 2 s to `opentag/water_plant/<device>/data`:

```json
{"SubDeviceId": "DEMO_TANK_1", "FirmVersion": "opentag-3.2.0", "Env": "demo", "isSecure": false,
 "DataValid": true, "Data": {"Level_pct": 56.0474, "Temp_C": 25.9989, "Inflow_lps": 2,
 "HighLevel": false, "Setpoint_pct": 70.0, "Heartbeat": 10, "SampleTime": "2026-11-26T19:27:59.630Z"},
 "DateTime": "2026-11-27 00:57:59"}
```

## What to look at

| What | How |
|---|---|
| Messages | `mosquitto_sub -h 127.0.0.1 -t 'opentag/#' -v` |
| Health | `curl -s localhost:8080/health` (status, MQTT link, queue depth, device states) |
| Devices (needs an account) | `curl -s -u admin:demo-password localhost:8080/api/v1/devices` |
| Web UI | `http://127.0.0.1:8080/ui/` (user name `admin`, password `demo-password`) |
| Config check, no network | `opentag-engine check --config demo/config` |
| One read, no MQTT | `opentag-engine read "Water Plant/Tank1" --config demo/config` |

Without a user name and a password the API answers `401`; `/health` and `/metrics` stay open by design. The script makes the account with the
variable `OPENTAG_ADMIN_PASSWORD`; set your own before you start it. The project and the account are kept in `demo/data/config`, a copy of `demo/config`: delete
that folder to begin again. Everything about accounts: [User accounts](../docs/configuration/users.md).

## The store-and-forward test (the point of the project)

1. Run the demo and watch `curl -s localhost:8080/health`: `mqtt_connected: true`, `saf_queue: 0`.
2. `pkill mosquitto`. The poller keeps polling; `mqtt_connected` goes `false` and `saf_queue` climbs
   (every message is written to the SQLite outbox first and deleted only after the broker's PUBACK).
3. Start the broker again. `saf_queue` returns to 0 and the whole backlog arrives in order, with
   unbroken `SampleTime` stamps and nothing missing.

Checked on 2026-11-26 with this exact config: a 12 s outage queued 12 messages (6 per device);
after the broker returned all 12 were delivered in order, 2 s apart with no gap.

## Files

`config/project.json` (the devices, their tags and SubDeviceIds, `driver: simulator`) and `config/node.yaml`
(broker, API). The simulator driver is described in
`docs/driver_params.md`. Swap a device's `driver`, `host`, `port` and addresses for a real PLC to use
the same setup against hardware; OpenTag is read-only toward PLCs by design.
