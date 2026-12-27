# Live check of PLC writes on the Phoenix ILC 151

For the owner, on site. One Modbus TCP write, to **one spare register**, with the kill switch tested first. About an
hour. Read all of it once before you start.

## What this is, and what it is not

- **Nothing in this write path has been tested on a real PLC.** It was built and tested against simulators only (a Modbus
  TCP slave and a ControlLogix simulator, with a counter on the wire that proves nothing is sent when a layer is off).
  This procedure is the first time a write leaves the software and reaches a real device. Treat it that way.
- **Two nodes that are not a pair do not know of each other.** Two OpenTag nodes that both have writes on and a grant for the
  same tag can both write it. For this check enable writes on exactly one node.
- Writes are **off by default**. Nothing below turns on anything but the one register you pick.

## 0. Before you start

You need:

- the OpenTag node build that says `plc writes: built in` in `opentag-engine info` (any release build does);
- the ILC 151 reachable from the node with Modbus TCP, port 502, unit 1. This page has the example address `192.0.2.10`: put in the one of
  your PLC everywhere;
- **a spare holding register**: one that no program on the PLC reads, no output, no setpoint and no interlock uses,
  that accepts Modbus writes, and that you can also see on the PLC side (PC WORX online, or another Modbus client such
  as `mbpoll`), so the value is confirmed by something other than OpenTag. Write down its address and its current value;
- a person at the machine who can pull the Ethernet cable or stop the PLC. The machine should be in a state where a wrong
  value in this register changes nothing;
- two [user accounts](../configuration/users.md) on the node: an operator (`olga` below) and an admin (`ada`);
- optional but recommended: Wireshark (or `tcpdump`) on the node's interface with the filter
  `tcp.port == 502 && ip.addr == 192.0.2.10`. The function code of every request is visible (`modbus.func_code`). Reads
  are 3 (and 43); a write is 5, 6, 15, 16 or 22. **With writes off or the kill switch on you must see none of them.**

## 1. Read only first (writes off)

The two accounts, on the node (each command asks for a password; for a service `--config /etc/opentag` and `sudo`). `--keep-password`
because this check signs in with `curl` only; otherwise a person chooses their own password first:

```bash
opentag-engine user add ada  --role admin    --keep-password --config <dir>
opentag-engine user add olga --role operator --keep-password --config <dir>
```

In the node's configuration directory (`node.yaml`, `project.json`; a project v2):

```yaml
# node.yaml: writes switched OFF (this is also the default)
api:
  audit_log: data/audit.jsonl
writes:
  enabled: false
```

```json
{"id": "Phoenix/ILC151", "channel": "Phoenix", "name": "ILC151", "driver": "modbus_tcp",
 "host": "192.0.2.10", "port": 502, "params": {"unit_id": 1}, "scan_ms": 1000,
 "publish": {"sub_device_id": "ILC151"},
 "tags": [{"name": "SPARE", "address": "4XXXXX", "dtype": "uint16"}]}
```

Replace `4XXXXX` with the spare register in OpenTag's notation (holding register 40121 is `400121`). Run
`opentag-engine check --config <dir>` and then start the node.

**Expect:** `GET /api/v1/devices/Phoenix%2FILC151/values` shows `SPARE` with good quality and the value you wrote down.
If the value is off by one register (it shows the neighbour's value), the PLC numbers from 0 or 1 differently from the
tag's address: fix the address, or see `zero_based` in [the configuration](../configuration/index.md). **Do not go on until the value
is exactly the one you see on the PLC side.** Run for a few minutes: quality stays good, the value is steady.

## 2. Switch the layers on, and test the kill switch before any write

Add the three switches, in this order, and the grant on the tag. Pick limits around the current value that you are
happy to see in the register: here 0 to 100, at most 10 per write. Below, `<NEW>` is the value you write: **a number between 0
and 100 that is at most 10 away from what the register holds now** (a bigger jump is refused by `max_step`, which is the
limit working).

```yaml
# node.yaml
writes:
  enabled: true
  interfaces: [rest]
```

```json
"writes": {"enabled": true, "identity": "none"},
"tags": [{"name": "SPARE", "address": "4XXXXX", "dtype": "uint16",
          "write": {"roles": ["operator", "admin"], "interfaces": ["rest"],
                    "min": 0, "max": 100, "max_step": 10, "confirm": "single", "read_back": true}}]
```

(`"writes"` goes in the device object, next to `"host"`; the grant is inside the tag.) Run `opentag-engine check`, then
restart the node. In a shell (`curl` asks for the password of the account at each call, and there is no HTTPS: work on the node itself or on
the plant network):

```bash
H=http://<node>:8080
DATE() { date -u -R | sed 's/+0000/GMT/'; }   # the clock of this shell must be within 60 s of the node's
KEY() { echo "live-$(date +%s%N)"; }           # any text not used before
curl -s -u ada $H/api/v1/writes/status        # built: true, enabled: true, kill_switch: false
```

**Kill switch first.** Pull it, and show that a write is then refused and nothing is sent:

```bash
curl -s -u olga -XPOST $H/api/v1/writes/off -d '{"reason":"live check"}'
curl -s -u olga -XPOST -H "Idempotency-Key: $(KEY)" -H "Date: $(DATE)" \
  $H/api/v1/writes/request -d '{"device":"Phoenix/ILC151","tag":"SPARE","value":<NEW>}'
```

**Expect:** the second call answers 403 with `"reason": "write.killswitch"`; the file `writes.disabled` exists next to
`node.yaml`; the capture shows **no** function code 5, 6, 15, 16 or 22; the value on the PLC side is unchanged. Now
restart the node: the request is **still** refused (the kill switch survives a restart, unless the answer to the first call said
`"persistent": false`: the engine cannot write its configuration folder then, and this check needs one that it can). Only deleting the file on the
node turns writes back on; there is no API for it. **If any of this is not as described, stop here: do not go on.**

Delete the file (`rm <dir>/writes.disabled`) and continue.

## 3. One write

```bash
# 1. ask: this only previews (current value, its age, quality), nothing is sent
curl -s -u olga -XPOST -H "Idempotency-Key: $(KEY)" -H "Date: $(DATE)" \
  $H/api/v1/writes/request -d '{"device":"Phoenix/ILC151","tag":"SPARE","value":<NEW>}'
# note "request_id" and "token"; the capture still shows no write
# 2. confirm: the token and the value typed again, within 60 s
curl -s -u olga -XPOST $H/api/v1/writes/<request_id>/confirm -d '{"token":"<token>","value":<NEW>}'
```

**Expect:** `"state": "written"` and, under `result`, `"wire_status": "FC06 ok"` and `"read_back": {"matches": true}`. The capture shows **exactly
one** request with function code 6 and its reply. The register on the PLC side now holds `<NEW>`, seen by something other than
OpenTag. `GET /api/v1/writes/status` counts one `written`.

Then, each of these must be **refused with no frame on the wire**:

| Try | Expect |
|---|---|
| a value of 101 (the grant's `max`) | 422 `write.range` |
| a value more than 10 from the current one | 422 `write.step` |
| the same `Idempotency-Key` again | 409 `write.replay` |
| the same request from a viewer's account | 403 |
| a string, `"5"`, for a number | 422 `write.type` |

Write the original value back with the same two calls, so the register ends as it started.

## 4. Finish

1. `opentag-engine audit-verify --config <dir>`: every line chained. The log has a `write.request`, `write.sending` and
   `write.done` line for each write, with who made it.
2. Switch writes off again unless you mean to keep them: `writes.enabled: false` in `node.yaml` (or remove the tag's
   `write` block) and reload or restart.
3. Send back: the node version (`opentag-engine info`), the `/api/v1/writes/status` output, the audit file, the capture if you
   took one, and what you saw against each "Expect". Anything different from the expected result is the finding.

## Abort list: stop and pull the kill switch when

- the value on the PLC side is not the value you asked for, or changes without a request from you;
- a frame with function code 5, 6, 15, 16 or 22 appears **before** a confirmed write, or more than one for one write;
- the PLC shows a fault, a mode change, or a machine behaves differently;
- the answer is not one of the documented ones (`written`, a `write.*` refusal), or `unknown` (no answer after sending:
  the outcome is not known, look at the PLC and do not repeat it);
- the read of `SPARE` goes bad or stale, or reads a different value from the PLC side;
- anything in this list you are unsure about.

**How to stop:** `POST /api/v1/writes/off` (any operator or admin); if the API does not answer, create the file
`writes.disabled` next to `node.yaml` on the node (`touch <dir>/writes.disabled`; it is checked on every request, no restart
needed); if that is not possible, stop the node (`opentag-engine` process) or pull the Ethernet cable. Do not retry a write
that ended `unknown`: first look at the PLC.

## What the simulators already showed

The rest of this page is the record of the simulator runs (not a real PLC): the same flows run on every change in
`engine/crates/opentag-engine/tests/` (`writes_e2e.rs`, `writes_modbus_e2e.rs`, `writes_logix_e2e.rs`).

### Simulator run: REST on simulator devices

Run on 2026-12-01 against a real `opentag-engine run` (debug build, `--features writes`) on a copy of
`quickstart/config-sim` turned into a project v2 (`project.json` + `node.yaml`): simulator devices, an admin `ada`,
operators `olga` and `omar`, a viewer `vera`, `api.audit_log`, `writes: {enabled: true, interfaces: [rest]}`, grants on
`Tank1/Setpoint_pct` (`single`) and `Pump1/RunHours` (`two_person`), driven with `curl`. The same flow runs on every PR
as `engine/crates/opentag-engine/tests/writes_e2e.rs`. Simulators only: nothing here reached a PLC.

| Check | Seen |
|---|---|
| viewer asks for a write | 403, role viewer |
| operator asks, `single` | `previewed`, the value on the device is unchanged |
| confirm with the token and the value typed again | `written`, read-back matches, the device value is the new one |
| confirm with another value, another principal, or twice | 409 / 403 / 409, nothing written |
| `two_person` request | 202 `pending`; the requester's own approval is refused (`write.same_principal`); `ada` approves, `written`, `approver: ada` |
| value out of range, a string for a float, a tag without a grant | 422 `write.range`, 422 `write.type`, 403 `write.no_grant` |
| `Idempotency-Key` used twice, `Date` missing | 409 `write.replay`, 422 `write.bad_request` |
| operator calls `POST /api/v1/reload` | 403 (operators are not admins) |
| maintenance window by an operator, by an admin for 9 h, for 8 h | 403, 422, 200; `maintenance_only` tag writable only inside |
| `POST /api/v1/writes/off` by an operator | `writes.disabled` created, pending requests cancelled, next request 403 `write.killswitch` |
| restart, then `POST /api/v1/reload` | still 403 `write.killswitch`; no route turns writes on (404/405) |
| delete `writes.disabled` on the node | writes work again |
| `opentag-engine audit-verify` | 15 lines, 15 chained; `write.request`, `write.sending`, `write.done`, `write.refused`, `write.killswitch` with who and role |
| engine log | one `error` line (the kill switch), none otherwise |

Not covered here (later steps): Modbus TCP and Logix on the wire through the counting proxy, the web UI, `opentag writes`
on the command line, a failover. **Nothing is validated on a real PLC**: commissioning there is on site, by the owner.

### Simulator run: Modbus TCP on the wire

Run on 2026-12-01 against a real `opentag-engine run` (`--features writes`) polling a Modbus slave **through a counting TCP
proxy** (`cargo run -p opentag-testkit --example modbus_slave` starts both and prints the function codes it saw; a
`modbus_tcp` device points at the proxy). The same checks run on every PR in
`engine/crates/opentag-engine/tests/writes_modbus_e2e.rs` and `engine/drivers/modbus_tcp/tests/modbus_write.rs`.

| Check | Seen |
|---|---|
| polling alone | only FC03 (and FC43 for the identity); `non-read []` |
| `single` write of an int16 (`SP_INT`, interlock `STATUS == 1`), confirm | preview sends nothing; confirm: `FC06 ok`, slave holds 640, read-back `matches: true`, the poll shows 640; proxy saw one FC06 |
| `two_person` write of a float32 | pending; the requester's own approval refused (`write.same_principal`); the admin approves: `FC16 ok`; the slave holds 12.25 as two registers, low word first |
| a bit in a register (`400030.3`) with no `write_mask_register` | 422 `write.bit_in_word`, no frame |
| a discrete input, 64-bit, string and array tags with a grant | refused by the driver before the socket |
| value out of range | 422 `write.range`, no frame |
| kill switch, then another request | 403 `write.killswitch`; at the end the proxy had seen exactly `[6, 16]` as non-read frames |
| with each of node switch, kill switch, device switch, tag grant, role off alone (and in all 32 combinations) | no write frame at the proxy; only the all-on combination puts exactly one FC06 on the wire |
| a slave that answers a write with an exception | 502 `write.device_rejected`, the slave keeps its value, one frame |
| a slave that stores a write and never answers | one frame, no retry; the read-back shows the value, so the outcome is `written` ("unknown, confirmed by the read-back") |
| a slave that neither stores nor answers | one frame, no retry; outcome `unknown`, not `failed` |
| `opentag-engine audit-verify` | 11 lines, 11 chained |

Not covered: a real PLC (nothing is validated on one; on-site commissioning is the owner's), Logix (step 6), the web UI.

### Simulator run: Logix on the wire

Run on 2026-12-01 against a real `opentag-engine run` (`--features writes`) polling a small ControlLogix simulator **through a
counting proxy** (`cargo run -p opentag-testkit --example logix_sim` starts both and prints the CIP services it saw; an `ab_logix`
device points at the proxy). The same checks run on every PR in `engine/crates/opentag-engine/tests/writes_logix_e2e.rs` and
`engine/drivers/ab_logix/tests/logix_write.rs`. The device identity is pinned to the controller's own (`1756-L83E/B`, `32.11`).

| Check | Seen |
|---|---|
| polling alone | only Get Attributes All, Multiple Service Packet, Read Tag and the tag-list service; `non-read []` |
| `single` write of a DINT (`SP`, interlock `Status == 1`), confirm | the preview shows the controller's identity and sends nothing; confirm: `CIP Write Tag ok`, the controller holds 640, read-back `matches: true`; the proxy saw one `0x4D` |
| `two_person` write of a REAL | pending; the requester's own approval refused; the admin approves: `CIP Write Tag ok`, the controller holds 12.25 |
| a bit of an integer (`SP.3`) with a grant | 422 `write.bit_in_word`, no frame |
| a tag the controller holds as an INT but the config says int32 | 502 `write.not_sent`, no frame |
| a wrong identity pin (revision 99.9) | 403 `write.identity`, no frame |
| value out of range | 422 `write.range`, no frame |
| kill switch, then another request | 403 `write.killswitch`; at the end the proxy had seen exactly two `0x4D` |
| with each of node switch, kill switch, device switch, tag grant, role and identity pin off alone (and in all 64 combinations) | no Write Tag at the proxy; only the all-on combination puts exactly one `0x4D` on the wire |
| a CIP error status (permission denied) | 502 `write.device_rejected`, the controller keeps its value, one frame |
| a controller that stores a write and never answers | one frame, no retry; the read-back shows the value, so the outcome is `written` ("unknown, confirmed by the read-back") |
| a controller that neither stores nor answers | one frame, no retry; outcome `unknown`, not `failed` |
| `opentag-engine audit-verify` | 11 lines, 11 chained |

Not covered: a real controller (nothing is validated on one; on-site commissioning is the owner's), Micro800, the web UI.

### Simulator run: Modbus RTU on the wire

Run on 2026-12-16 (phase 3, D-590 and D-591) against a real `opentag-engine run` polling a Modbus RTU slave (RTU frames on a TCP socket,
as a serial gateway in transparent mode carries them) **through a counting proxy that parses the RTU frames**; the slave and the proxy are
in `opentag-testkit` (`ModbusSlave::start_rtu`, `CountingProxy::start_rtu`). The same checks run on every PR in
`engine/crates/opentag-engine/tests/writes_rtu_e2e.rs` and `engine/drivers/modbus_rtu/tests/rtu_write.rs`. The device pins its identity
to what the slave reports through FC43/14. **This is not a serial port and not a real device.** This page's procedure (section 0 to 4) is for
Modbus TCP; for an RTU device the same steps apply with the RTU device in place of `Phoenix/ILC151`, `unit_id` set to the device's own
number (1 to 247) and a serial capture instead of Wireshark on port 502, and nobody has run it.

| Check | Seen |
|---|---|
| polling alone | only FC03 (and FC43 for the identity); `non-read []`; every request carries the device's unit id |
| `single` write of an int16, a float32 (FC16, low word first), a scaled uint16 (inverse scaling), a coil after a preview | `FC06 ok`, `FC16 ok`, `FC06 ok`, `FC05 ok`; the proxy saw exactly `[6, 16, 6, 5]`; a preview sent nothing; each read-back `matches: true` |
| a bit in a register, a discrete input | 422 `write.bit_in_word`, no frame |
| `unit_id` 0 (broadcast), 248 to 255 (reserved) | refused with the reason, no frame |
| with each of node switch, kill switch, device switch, tag grant, role, identity pin off alone (and in all 64 combinations) | no write frame at the proxy; only the all-on combination puts exactly one FC06 on the wire |
| wrong identity pin, a value out of range, a step above `max_step`, a string for a number, a scaled value out of range | 403 `write.identity`, 422 `write.range`, 422 `write.step`, 422 `write.type`, 422 `write.range`; no frame |
| a slave that answers a write with an exception | 502 `write.device_rejected`, the slave keeps its value, one frame, the line stays open |
| a slave that stores a write and never answers | one frame, no retry, the line is closed; the read-back shows the value, so the outcome is `written` ("unknown, confirmed by the read-back") |
| a slave that neither stores nor answers | one frame, no retry; outcome `unknown`, not `failed` |
| a slave that answers "done" and keeps the old value | one frame; the read-back differs: state `read_back_mismatch` |
| two units on one line, written in turn | each frame carries its own unit id; one unit's unanswered write closes the line for both |
| two-person write, kill switch then a restart | the requester cannot approve; nothing goes out after the kill switch, also after a restart |
| `opentag-engine audit-verify` | every line chained; the done lines list `failed`, `written`, `unknown`, `read_back_mismatch` in order |

Not covered: a real device or serial port (nothing is validated on one; on-site commissioning is the owner's), `transport: serial`, a gateway.

### Simulator run: MELSEC MC on the wire

Run on 2026-12-16 (phase 3, D-590 and D-592) against a real `opentag-engine run` polling a simulated MELSEC PLC (MC protocol, 3E binary frame, over TCP) **through a counting
proxy that parses the 3E frames and records each request's command and subcommand**; the PLC and the proxy are in `opentag-testkit` (`McSim`, `CountingProxy::start_mc`). The
same checks run on every PR in `engine/crates/opentag-engine/tests/writes_melsec_e2e.rs` and `engine/drivers/melsec_mc/tests/mc_write.rs`. The device pins its identity to the
CPU the PLC reports (`cpu_type`). **This is not a real PLC.** This page's procedure is for Modbus TCP; nobody has run it for a MELSEC PLC.

| Check | Seen |
|---|---|
| polling alone | only 0401 (batch read) and 0101 (read CPU model); `non-read []` |
| `single` write of an int16 (interlock `STATUS == 1`), a float32, a uint32 (two words, low word first), a scaled uint16 (inverse scaling), then a bit (`M10`) after a preview | `MC 1401 ok` each; one 1401 per write: four with subcommand 0000, one with 0001; the preview sent nothing; each read-back `matches: true`; the PLC held the words and only bit 10 of the M range |
| a bit inside a word (`D140.3`), an input (`X10`) with a grant | 422 `write.bit_in_word`, no command |
| with each of node switch, kill switch, device switch, tag grant, role, identity pin off alone (and in all 64 combinations) | no write command at the proxy; only the all-on combination puts exactly one 1401 on the wire |
| wrong identity pin, a value out of range, a step above `max_step`, a string for a number, a scaled value out of range | 403 `write.identity`, 422 `write.range`, 422 `write.step`, 422 `write.type`, 422 `write.range`; no command |
| a PLC that answers a write with an error end code (0xC05C) | 502 `write.device_rejected` with the end code, the PLC keeps its value, one command |
| a PLC that stores a write and never answers | one command, no retry, the socket is closed; the read-back shows the value, so the outcome is `written` ("unknown, confirmed by the read-back") |
| a PLC that neither stores nor answers | one command, no retry; outcome `unknown`, not `failed` |
| a PLC that answers "done" and keeps the old value | one command; the read-back differs: state `read_back_mismatch` |
| two-person write, kill switch then a restart | the requester cannot approve; nothing goes out after the kill switch, also after a restart |
| `opentag-engine audit-verify` | every line chained; the done lines list `failed`, `written`, `unknown`, `read_back_mismatch` in order |

Not covered: a real PLC (nothing is validated on one; on-site commissioning is the owner's), UDP, a PLC whose Ethernet module refuses writes.

### Simulator run: Siemens S7 on the wire

The same checks run on every PR for S7 (D-758), against a simulated PLC behind the counting proxy (`S7Sim`, `CountingProxy::start_s7`):
`engine/crates/opentag-engine/tests/writes_s7_e2e.rs` and `engine/drivers/s7/tests/s7_write.rs`. The device pins its identity to the order
code. **This is not a real PLC**, and nobody has run this page's procedure on one. Not covered: a real S7-300, 400, 1200 or 1500, a CPU
without PUT/GET access, a protected or optimized data block.
