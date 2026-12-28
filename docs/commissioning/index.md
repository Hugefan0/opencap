# Commissioning and troubleshooting

## Commissioning a new PLC

1. **Describe it.** Add the device in the [web UI](../web-ui.md) or in `project.json`, with the driver's `params` from its
   [driver page](../drivers/index.md), and one or two tags whose value you know from the PLC. If you do not know the address of an
   EtherNet/IP device (an Allen-Bradley controller, a drive), [look for it](../configuration/discovery.md).
2. **Check.** `opentag-engine check --config DIR -v` validates everything, prints the read plan and an estimated cycle time,
   and reports tags the driver cannot read (`bad_config`) before anything touches the network. Compare the estimate with
   `scan_ms`; `check.est_rtt_ms` sets the assumed round trip.
3. **Read once.** `opentag-engine read "<channel>/<device>" --config DIR` reads the device and prints every value with its
   quality. Compare with the PLC's own display. `opentag-engine identity "<channel>/<device>"` prints vendor, model and
   firmware if the PLC reports them.
4. **Tags from the PLC.** For an Allen-Bradley Logix controller or an OPC UA server, list what the device offers and add the
   tags you want instead of typing addresses: in the web UI, open the device and use **Browse tags**; on the command line
   `opentag-engine browse "<channel>/<device>" --config DIR` prints the tree (`--out tags.json` writes the proposed tags),
   and `POST /api/v1/devices/{id}/tags:generate` adds them in one audited change (a dry run first). Many similar tags
   (registers 40001 to 40100, `DB1,REAL0` ...) come from a template: `opentag-engine tags generate "<channel>/<device>"
   template.json` previews it and marks the addresses the driver cannot read. Browsing only reads and lists; it never writes
   to the PLC. S7 and Modbus have no tag list to browse: their addresses are typed or generated from a pattern.
5. **Run.** `opentag-engine run`, then watch `mosquitto_sub -t '#' -v`, the Event Log and `/health/ready`.
6. **Siemens S7 and Mitsubishi.** On the first real PLC, confirm rack and slot (S7) or `plc_type` (MELSEC), that the PLC
   allows PUT/GET or MC protocol access, and that data blocks are not optimized-access.
7. **The first device of a kind.** `opentag-engine field-check "<channel>/<device>" --config DIR --expect expected.csv`
   runs steps 2 and 3, timed read cycles, a comparison with values you know, a reconnect and a browse probe in one go, and
   writes a redacted report: see [Field check](field-check.md), which also lists what to verify per driver.

## Commands to start with

![Output of read](../assets/guide/t-read.png)
*`read` does one read of a device and prints each tag with its quality.*

![Device diagnostics](../assets/ui/diag-device.png)
*The Diagnostics tab of a device in the web UI.*


```bash
./opentag-engine check --config DIR -v          # config errors, driver not built in, read plan
./opentag-engine read "Plant/PLC1" --config DIR # does one read work?
./opentag-engine identity "Plant/PLC1" --config DIR
./opentag-engine field-check "Plant/PLC1" --config DIR  # every step with a verdict, and a report (field-check.md)
./opentag-engine browse "Plant/PLC1" --config DIR  # the device's tag list (Logix, OPC UA)
./opentag-engine discover --driver ab_logix --range 192.0.2.0/28  # which EtherNet/IP devices are there? (../configuration/discovery.md)
./opentag-engine info                           # support summary
./opentag-engine drivers                        # which drivers this build has
curl localhost:8080/health/ready                # 503 lists the devices still waiting
curl localhost:8080/health/live                 # the process is up
```

The engine logs JSON lines on stdout (`log_level: DEBUG` in `node.yaml` logs every request).

## Common problems

What a line of the event log means and what to do about it: [Event log messages](event-log.md).

| Symptom | Likely cause and fix |
|---|---|
| `check` says a driver is not built in | `opentag-engine drivers` shows what this build has; use a release that includes it |
| Quality `bad_comm` | the device does not answer: check IP and port, firewall, the PLC's allowed connections (Micro800 and S7 allow few), `timeout_ms`; a serial line: baud, parity, station or unit id |
| Quality `bad_config` | the address or data type is not valid for the driver; `check -v` names the tag |
| Browse answers 409 | the driver has no browse service (S7, Modbus, MELSEC, FINS, PCCC, DF1): the text says so; use a template (`tags:generate`) or a CSV import |
| Browse answers 502 | the device did not answer: the same causes as `bad_comm`; browsing opens one connection and, on a Logix, uploads the tag list first (up to a minute on a big controller) |
| Quality `bad_decode` | the reply did not fit the data type; check `dtype` and word or byte order (`params`) |
| Quality `stale` | no good read for three scan periods |
| Device `demoted` | it failed `demote_after` cycles in a row and is now read every `demote_for_ms`; fix the cause and it recovers by itself |
| Modbus value is off by one register | `zero_based` (default true) decides whether `400001` is wire address 0 or 1; compare one `read` with the PLC |
| Modbus `uint32` is wrong | check word order in the driver's `params` |
| Nothing on MQTT | `/health` shows `mqtt_connected`; check host, port, TLS, user and the password variable. Messages queue in the outbox meanwhile |
| `/health/ready` returns 503 | some devices have not finished their first cycle; the body lists them |
| Nobody can sign in, a password is forgotten, a script gets 401 or 403 | the `reason` in the answer says why: [User accounts](../configuration/users.md#when-it-does-not-work) |
| From another computer the API answers `/health` and `/metrics` only | there is no user account yet: [make the first one](../configuration/users.md#the-first-account) on the computer of the engine |
| The web UI cannot be reached from another computer | `api.bind` is `127.0.0.1`, or a firewall: [On the network](../configuration/users.md#on-the-network) |
| The web UI is read-only | your account is no admin, there is no account yet, or the config directory is not writable |
| Config write answers 412 | someone changed the config after you read it: reload the page and retry |
| Config written but nothing changed | apply it: Runtime > Reload, `POST /api/v1/reload` or SIGHUP |
| Stopping takes about ten seconds | normal: the engine closes connections before it exits |

## When you ask for help

Send the output of `check -v`, of `read`, the first 30 lines of `run`, and `opentag-engine info --config DIR` (it hides
addresses). Read the output before you post it anywhere public.
