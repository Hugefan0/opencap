# PLC writes (RFC 0002, phase 1)

**Everything is off by default.** opencap reads PLCs; it writes only where an engineer switched on every layer
below, on a build that was compiled for it. [RFC 0002](../rfc/0002-write-safety.md) is the design, D-115 the decision.
Phase 1 is REST writes (the web UI comes later) with a confirmation step and a two-person rule, for the
**Modbus TCP** and **Logix** drivers, both native (no libplctag). Phase 3 adds drivers one at a time, each with its own
simulator and its own tests and no shortcut past any layer (D-590): **Modbus RTU** (D-591) and **MELSEC MC** (D-592) so far. Every
other driver is read-only: a grant on it is refused when the project loads. The **simulator** driver is the test double.

!!! warning "Two known gaps"
    1. **Untested on a real PLC.** Every write path has been tested against simulators only (a Modbus TCP slave, a Modbus
       RTU slave, a MELSEC MC PLC and a ControlLogix simulator, with a counter on the wire). It has not run against a real controller until
       you run the [live check](../plan/writes-live-check.md) (written for Modbus TCP: one spare register, kill switch
       tested first; use the same steps for another driver) and send back what you saw.
    2. **No fence between two nodes.** If two nodes both have writes on and a grant for the same tag, both can write it, and
       nothing makes one stand down (the fence of ADR-0012 is not built). **Enable writes on one node per plant.**

## 1. A build that can write

The write path is the cargo feature `writes`, and it is **compiled into every build** (the release binaries, the container
image and the desktop installers): PLC writes ship in the first release (owner decision, D-420, which amends D-115 and
ADR-0008). **Compiled in is not on.** With the default configuration the node answers `enabled: false` (`GET /api/v1/whoami` and
`/api/v1/writes/status`, `opencap-engine info` says `plc writes: built in`) and every write route refuses with
`write.node_disabled`, until the node switch, the device switch, a grant on the tag and a role the grant lists are all present
(section 2). A build for a site that must not contain the code at all can drop it:

```bash
cargo build --release -p opencap-engine --no-default-features --features driver-modbus-tcp   # no writes feature
```
Without the feature there is no `Writer`, no pipeline and no `/api/v1/writes` route (`GET /api/v1/writes/status` answers 404).

## 2. The layers, all off by default

A write goes through only when **all** of these are on, and the first one that is off refuses it with a reason code:

| Layer | Where | Default |
|---|---|---|
| the build | the `writes` feature, compiled into every build ([§1](#1-a-build-that-can-write)) | on |
| the node | `writes.enabled: true` in `node.yaml` (and `writes.interfaces: [rest]`) | off |
| the kill switch | no file `writes.disabled` next to `node.yaml` | (file absent) |
| the device | `writes: {enabled: true, identity: ...}` in `project.json` | off |
| the tag | its own `write` block ([grants](index.md#write-grants)): roles, `min`/`max`, `max_step`, interlocks, `confirm` | none |
| the person | a token whose role (`operator` or `admin`) the tag's `write.roles` lists | viewers never write |
| the audit log | `api.audit_log` set and writable: no audit line, no write | |

A node that writes keeps its grants in the project (`project.json` +
`node.yaml`). Grants are edited in the file on the node and take effect on reload; the configuration API cannot
create them.

```yaml
# node.yaml
api:
  tokens:                                  # one name per token: a principal is its token name
    - {name: olga, role: operator, token_env: OPENCAP_TOKEN_OLGA}
    - {name: ada,  role: admin,    token_env: OPENCAP_TOKEN_ADA}
  audit_log: data/audit.jsonl
writes:
  enabled: true
  interfaces: [rest]
```

### Authoring a grant: a worked example

A grant is written **by hand, in the files on the node**. No API route, UI screen or import creates, changes or
removes one: the configuration API refuses an edit that does (`422 write grants cannot be added or changed through the
API; set them in project.json on the node`), and an edit that does not mention a grant leaves it untouched. So a device
or tag can be edited in the UI without losing its grants, and a grant is changed only by someone who can edit the file.

The example makes one Modbus TCP holding register, `40121`, a speed setpoint that an operator may write between 0 and
60 in steps of at most 5, after a confirmation.

1. **Tokens and node switch** in `node.yaml`. A principal is a token's `name`; the roles are `viewer`, `operator`, `admin`.

    ```yaml
    api:
      tokens:
        - {name: olga, role: operator, token_env: OPENCAP_TOKEN_OLGA}
        - {name: ada,  role: admin,    token_env: OPENCAP_TOKEN_ADA}
      audit_log: data/audit.jsonl
    writes:
      enabled: true
      interfaces: [rest]
    ```

2. **The device switch and the tag's grant** in `project.json`, written by hand (the API and an import cannot create a grant). The
   device says `writes.enabled` and pins `identity: "none"` (Modbus has no identity to pin); the tag has its own `write` block.

    ```json
    {"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "modbus_tcp", "host": "192.0.2.10", "port": 502,
     "params": {"unit_id": 1}, "scan_ms": 1000, "publish": {"sub_device_id": "PLC1"},
     "writes": {"enabled": true, "identity": "none"},
     "tags": [
       {"name": "SPEED_FB", "address": "400122", "dtype": "uint16"},
       {"name": "SPEED_SP", "address": "400121", "dtype": "uint16",
        "write": {"roles": ["operator", "admin"], "interfaces": ["rest"],
                  "min": 0, "max": 60, "max_step": 5, "max_per_minute": 6,
                  "confirm": "single", "interlocks": ["SPEED_FB != 255"], "read_back": true}}]}
    ```

    The address `400121` is the holding register at PLC address 40121 (the tag's address follows the driver's
    addressing for reads; the Modbus write goes to the same register, FC06 for a 16-bit register). `min` and `max` are required for a number
    and are in engineering units; `max_step` is checked against the **current good value**, so the tag must be polled and fresh.
    An interlock names another good, fresh tag on the same device; `SPEED_FB != 255` here is the "not faulted" test of this example.

3. **Check it** without starting anything: `opencap-engine check --config <dir>`. It loads both files and prints every
   problem (a grant on a disabled tag, a role that does not exist, `interfaces` the node does not list, a tag whose scale
   cannot be inverted, a driver that cannot write). Fix until it is quiet.

4. **Load it**: restart the node, or `POST /api/v1/reload` (admin). A reload that fails keeps the old configuration. Then
   `GET /api/v1/writes/status` shows `enabled: true`, and `GET /api/v1/whoami` tells each token whether it can write.

5. **Write**: request, then confirm (§3). Each layer you leave out refuses with its own reason: no `writes.enabled` on the
   node `write.node_disabled`, no device switch `write.device_disabled`, no grant `write.no_grant`, a role not in `roles`
   `write.role`. To take a grant away, delete the `write` block from the file and reload. To stop everything at once, use the
   [kill switch](#4-the-kill-switch).

Keep `project.json` under version control or back it up before editing: the node keeps the file as it was before each
API change in `project.json.bak`, but not before your own edit.

## 3. Writing over REST

Every request needs a token, an `Idempotency-Key` header (used once, remembered 24 h, also across restarts) and a
`Date` header within 60 s of the node's clock (a browser cannot set `Date`: it sends `X-Request-Date` with the same format instead; if both are present they must be the same time).

```bash
DATE() { date -u -R | sed 's/+0000/GMT/'; }
# 1. ask: the answer is the preview (`confirm: single`) with a token valid 60 s
curl -s -XPOST -H "Authorization: Bearer $OLGA" -H "Idempotency-Key: $(uuidgen)" -H "Date: $(DATE)" \
  localhost:8080/api/v1/writes/request -d '{"device":"Plant A/PLC1","tag":"SPEED_SP","value":42.5}'
# 2. confirm with the token and the value typed again (only the requester, once)
curl -s -XPOST -H "Authorization: Bearer $OLGA" localhost:8080/api/v1/writes/$ID/confirm -d '{"token":"...","value":42.5}'
```

| `confirm` | What happens |
|---|---|
| `single` (default) | request → preview with current value, age, quality, identity and the raw value → confirm |
| `two_person` | request answers 202 `pending`; a **different** principal approves within 5 minutes with `POST /api/v1/writes/{id}/approve`; the checks run again with fresh values; the requester can `POST .../cancel` |
| `none` | the request writes at once |

Other routes: `GET /api/v1/writes?state=pending`, `GET /api/v1/writes/{id}`, `GET /api/v1/writes/status` (any
role: built, enabled, kill switch, counters), `POST /api/v1/writes/maintenance` and `.../maintenance/close`
(admin). The contract is in `api/openapi.json`.

### What is checked, in order

node switch, kill switch, interface, device switch, tag grant, role, suspension, active node, audit available,
**type** (exactly the tag's type; no string to number), **range** (refused, never clamped), inverse scaling,
allowed set, bit-in-a-word, the **current value must be good and fresh** (at most 2 × its scan period) and within
`max_step`, **interlocks** (`TAG == value && OTHER != value`, on good and fresh values; unknown means refused),
the maintenance window, rate limits (per tag, device, principal and node), replay (`Idempotency-Key`, `Date`),
the pinned device identity, and the confirmation. Then the audit line `write.sending` is written (if that fails, nothing
is sent), the driver sends **one** frame (never retried), the tag is read back, and `write.done` is written.
A timeout after sending is **unknown**, not failed: the read-back decides. A read-back that differs from the
requested value is reported as `read_back_mismatch`.

Reason codes (`reason` in the answer and the audit line) are the closed list `write.*` in `reasons.rs`. Repeated
refusals (20 in a minute by default) suspend that client for 10 minutes.

### Maintenance windows

A tag with `maintenance_only: true` is writable only inside a window an `admin` opens on its device, with a
reason, for at most `writes.maintenance_max_hours` (8). Windows end by themselves and are not kept across a
restart.

### Modbus TCP

The function code follows the tag: a coil is written with FC05, a 16-bit holding register with FC06, a 32-bit
integer or float with FC16 (two registers in the tag's word order), and a bit inside a register only with FC22 when the
device sets `params.write_mask_register: true` (otherwise refused: a read-modify-write could overwrite a change the PLC made
in between). Devices that lack FC05 or FC06 can set `write_use_fc15` or `write_use_fc16`. Discrete inputs, input
registers, 64-bit types, strings and arrays are never written. The write is sent once; no answer after sending is
**unknown**, settled by the read-back, never retried. Modbus has no device identity to pin: use `identity: "none"`.

### Modbus RTU

Modbus RTU (a serial line, or RTU frames over a TCP socket to a serial gateway) is written the way Modbus TCP is: the same
address forms (`0xxxxx` coils, `4xxxxx` holding registers), the same function codes (FC05, FC06, FC16, and FC22 with
`params.write_mask_register`; `write_use_fc15` and `write_use_fc16` for devices that lack the single writes), the same value
encodings (word and byte order as for reads), and the same refusals: discrete inputs, input registers, 64-bit types, strings,
arrays, BCD and a bit inside a register without FC22 are never written. The write is sent once; no answer after sending is
**unknown**, settled by the read-back, never retried. What a serial line changes:

- **The unit id is checked first.** `unit_id` must be 1 to 247. Unit 0 is the broadcast address: every device on the line would
  carry out the write and none would answer, so a device with `unit_id` 0 (the default) or above 247 is refused before anything is
  sent, with the reason. Set the device's own unit id. Every write carries the device's unit id, even when several units share a
  line.
- **One request at a time on the line.** A write waits for the line like a read does, and keeps the inter-frame gap
  (`inter_frame_ms`).
- **A write that gets no answer closes the line**, whatever `close_on_timeout` says (RTU has no transaction id, so a late reply
  could be taken for the next request's), and the other units on that line reconnect on their next request. A reply from another
  unit or with another function code is handled the same way.
- **Identity.** An RTU device answers FC43/14 (read device identification) only if it implements it; many serial devices do not.
  Pin `{"vendor": "..."}` (any of the keys it reports: `vendor`, `product_code`, `revision`, ...) when yours answers, otherwise
  use `"none"`.

Tested against an RTU-over-TCP simulator only (the serial port itself, `transport: serial`, shares the code path but was never
written to).

### MELSEC (Mitsubishi MC, 3E frame)

A word or a bit is written with the MC **batch write** (command 1401), one request, never retried: `D`, `W`, `R` and `ZR` with
`int16`/`uint16` (one word) or `int32`/`uint32`/`float32` (two words, in the order of `first_word_low`), and `M`, `L` and `B` with `bool` (one
bit, a native bit write). Everything else is refused before the socket: the inputs and outputs `X`, `Y`, `DX`, `DY`, the special and system
devices (`SM`, `SD`, `SB`, `SW`), `F`, `V`, timers and counters, a bit inside a word (`D100.5`, because the MC protocol has no masked write),
word access to a bit device, 64-bit types, strings, arrays and BCD. An error end code is a rejection (`write.device_rejected`, the end code in the
text); no answer after sending is **unknown**, the socket is closed (3E replies carry no sequence number) and the read-back decides. The device's
identity can be pinned on what the PLC itself reports, `cpu_type` and `cpu_code` (for example `"identity": {"cpu_type": "Q03UDVCPU"}`); the other
keys of `opencap-engine identity` (`plc_type`, `protocol`, `frame`) are the device's configuration and prove nothing. The MC reference does not
say whether a rejected write of two words leaves both untouched: look at the value after a rejected 32-bit write. The PLC itself may refuse
writes from the Ethernet module (its remote-password and write-in-RUN settings). Tested against a simulated PLC only.

### Logix (ControlLogix, CompactLogix)

A tag is written with the CIP **Write Tag** service (one request, by symbolic path, on the connection the driver already has),
and only when the controller's own tag list says the tag has the type the config says: `bool` is a BOOL, `int16` an INT,
`int32` a DINT, `float32` a REAL. Any other combination is refused before the socket (`write.not_sent`), and so are strings,
structures, arrays and array elements, unsigned and 64-bit types, and a bit of an integer (`Tag.5`). The device's identity
(from the controller itself) can be pinned, for example `"identity": {"product_name": "1756-L83E/B", "revision": "32.11"}`:
every key of the pin must equal what the controller reports now. A CIP error status is a rejection (`write.device_rejected`);
no answer after sending is **unknown**, settled by the read-back, never retried. Micro800 and PCCC are not written.

## 4. The kill switch

`POST /api/v1/writes/off` (any write role or admin) creates `writes.disabled` next to `node.yaml`, cancels
everything waiting, refuses new requests and raises an error event. A write already on the wire finishes and is
audited. **The file survives restarts and reloads, and no API turns writes back on:** the operator deletes the file
on the node. Runbook after a stop: export the audit log, compare written values with the plant historian, rotate
tokens, review grants, then delete the file.

## 5. The audit log

Every attempt and its outcome is a hash-chained line in `api.audit_log` (the same file as configuration changes):
`write.request`, `write.sending`, `write.done`, `write.refused`, `write.cancelled`, `write.maintenance_open`,
`write.killswitch`. A line carries who and role, the approver, the client address, the device with its pinned
and observed identity, the tag and address, the requested and raw value, the previous good value with its age, the
interlock results, the idempotency key, the config revision, the outcome with the wire status, and the latency.
`opencap-engine audit-verify` checks the chain. If a `write.request` or `write.sending` line cannot be written, the
write is refused (fail closed); a `write.done` line that cannot be written is carried in the next line as
`unlogged_outcome` and raises an error event.

The ways a write could arrive unintentionally, and the test that closes each, are in [the threat model](../plan/writes-threat-model.md); read its open gaps before enabling writes on a node.

## 6. For a client: `GET /api/v1/whoami`

`whoami` has a `writes` object in every build, so a UI shows or hides write controls without guessing:
`{"built": true, "enabled": true, "kill_switch": false, "interfaces": ["rest"], "can_write": true, "can_maintain": false}`.
`can_write` is true for an operator or admin token when writes are built, enabled and not killed; `can_maintain` for an
admin. A tag still needs its own grant: ask the pipeline (a request answers with the reason).
