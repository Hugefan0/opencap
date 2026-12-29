# PLC writes (RFC 0002)

**Everything is off by default.** OpenTag reads PLCs; it writes only where an engineer switched on every layer
below, on a build that was compiled for it. [RFC 0002](../rfc/0002-write-safety.md) is the design, D-115 the decision.
A write is a request over the REST API or in the web UI, with a confirmation step and a two-person rule, or the value that a SCADA system writes over [OPC UA](#7-writing-over-opc-ua). The drivers that can
write are **Modbus TCP** and **Logix**, both native (no libplctag), **Modbus RTU** (D-591), **MELSEC MC** (D-592) and **Siemens S7** (D-758); more are
added one at a time, each with its own simulator and its own tests and no shortcut past any layer (D-590). Every
other driver is read-only: a grant on it is refused when the project loads. The **simulator** driver is the test double.

!!! warning "Two known gaps"
    1. **Untested on a real PLC.** Every write path has been tested against simulators only (a Modbus TCP slave, a Modbus
       RTU slave, a MELSEC MC PLC, an S7 PLC and a ControlLogix simulator, with a counter on the wire). It has not run against a real controller until
       you run the [live check](../plan/writes-live-check.md) (written for Modbus TCP: one spare register, kill switch
       tested first; use the same steps for another driver) and send back what you saw.
    2. **Two nodes that are not a pair do not know of each other.** If both have writes on and a grant for the same tag, both
       can write it: enable writes on one of them only. In a [redundant pair](redundancy.md) the standby refuses every write
       (`write.standby`, or `write.unknown_device` when it has not been active since its start); a pair without a witness on a third host can still have two active nodes while they are cut off
       from each other, and any pair can have them
       [for some seconds](redundancy.md#both-nodes-can-poll-for-some-seconds) when two things fail at the same time, or when the
       computer of the active node was suspended or paused. Each node of a pair has its own [kill switch](#4-the-kill-switch).

## 1. A build that can write

The write path is the cargo feature `writes`, and it is **compiled into every build** (the release binaries, the container
image and the desktop installers): PLC writes ship in the first release (owner decision, D-420, which amends D-115 and
ADR-0008). **Compiled in is not on.** With the default configuration the node answers `enabled: false` (`GET /api/v1/whoami` and
`/api/v1/writes/status`, `opentag-engine info` says `plc writes: built in`) and every write route refuses with
`write.node_disabled`, until the node switch, the device switch, a grant on the tag and a role the grant lists are all present
(section 2). A build for a site that must not contain the code at all can drop it:

```bash
cargo build --release -p opentag-engine --no-default-features --features driver-modbus-tcp   # no writes feature
```
Without the feature there is no `Writer`, no pipeline and no `/api/v1/writes` route (`GET /api/v1/writes/status` answers 404).

## 2. The layers, all off by default

A write goes through only when **all** of these are on, and the first one that is off refuses it with a reason code:

| Layer | Where | Default |
|---|---|---|
| the build | the `writes` feature, compiled into every build ([§1](#1-a-build-that-can-write)) | on |
| the node | the setting `writes.enabled: true` | off |
| the interface | `writes.interfaces` of the node, and `interfaces` of the tag: `rest` (the API and the web UI), `opcua_server` | none |
| the kill switch | no file `writes.disabled` in the configuration folder | (file absent) |
| the device | `writes: {enabled: true, identity: ...}` in `project.json` | off |
| the tag | its own `write` block ([grants](index.md#write-grants)): roles, `min`/`max`, `max_step`, interlocks, `confirm` | none |
| the person | an [account](users.md) whose role may ask for writes (`plc.write`) **and** is in the tag's `write.roles`. **Write** for the station of the device ([access by station](users.md#access-by-station)) counts as `operator` | viewers never write. Over OPC UA: a user of that server with a `write_role` |
| the audit log | `api.audit_log` set and writable: no audit line, no write | |

**The node switch.** An admin opens the page **Writes**, types their password once more and clicks *Switch writes on*. The audit log has it
(`writes.switch_on`). This also takes the kill switch away. The page **Settings** and going back to an older version never switch writes on.

An admin can let somebody else do it: make a [role](users.md#roles) with the permission `writes.switch` and give it to them. Over the API it is
`POST /api/v1/writes/on` with `{"password": "..."}`, and on the computer of the engine:

```bash
sudo opentag-engine config set writes.interfaces '[rest]' --config /etc/opentag
sudo opentag-engine config set writes.enabled true --config /etc/opentag         # then reload
```

Everything about the device and the tag is set by an admin in the web UI ([below](#making-a-tag-writable)).

**Who makes tags writable.** With writes on, an admin decides that in the web UI, and can give the right to write to their own role. The audit
log has every such change. If that is not enough on your site, set `writes.manage_grants` to `file`: then the rules can only be changed
in a `project.json` that is taken in with `opentag-engine config import`, by somebody who can log on to the computer (D-757), and an admin cannot set it back in the web UI. Taking a rule away is always possible.

**Who makes accounts.** An admin can make two operators and be both, and so get past the two-person rule, or past a grant that leaves admins
out. The audit log shows the accounts being made. If that is not enough on your site, set `api.manage_users: command_line`: then only
somebody who can log on to the computer changes accounts ([who may change accounts](users.md#who-may-change-accounts)).

### Making a tag writable

On the page **Writes** of the web UI, an admin clicks *Make a tag writable…*, picks the device and the tag, and says:

- **Values.** For a number the lowest and the highest value, or *Only certain values*: a list, each with a name if you like. The names are
  yours: `0` *Off*, `1` *Hand*, `2` *Auto*, or `true` *Open*, `false` *Closed*. People then see and pick the name; the PLC gets the value. For a text the most characters.
- **Who may write**, by their roles, and whether one person confirms, a second one approves, or nobody. Where the node lets OPC UA clients write, also where the tag can be written
  from: this web UI and the API, OPC UA clients, or both.
- **The device.** *Allow writes to …* is the switch of the device. When it is switched on, the PLC is asked who it is. What stays ticked is compared before every write, so that
  a value does not go to another PLC at the same address. A PLC that does not say who it is, or is not connected, is written without that check, and the dialog says so. To pin it later, switch
  the device off, save, and switch it on again.
- **More rules:** interlocks, the most writes a minute, only in a maintenance window, reading back.

*Save* puts the rules into the project and reloads. If other changes of the project are waiting for a reload, they are not loaded with it: *Reload now* does that when you are ready.
The same dialog is in the project tree: right-click a tag, *Make writable…* or *Writing rules…*. *Make read-only* takes the rules away.

The page lists every writable tag with its value, what is allowed, the last request and, where it cannot be written now, why. An operator clicks
the value (or *Change value…*), looks at the preview, and confirms.

**Over the API**, for an admin, each with `If-Match` as every change of the project, then `POST /api/v1/reload`:

| Route | |
|---|---|
| `PUT /api/v1/devices/{channel/device}/write-grants/{tag}` | the whole `write` block of the tag ([its keys](index.md#write-grants)) |
| `DELETE` of the same | the tag is read-only |
| `PUT /api/v1/devices/{channel/device}/writes` | the switch of the device: `{"enabled": true, "identity": {...}}`, or `"identity": "none"` |
| `DELETE` of the same | off |

They answer 409 while writes are off on the node or `writes.manage_grants` is `file`. The audit log has them as `write_grant.set`, `write_grant.remove`,
`device_writes.set` and `device_writes.remove`. An ordinary edit of a device or a tag, and an import, still cannot add, change or drop a rule (422).

### In the file: a worked example

What the dialog saves can also be written in a file and taken in with `opentag-engine config import project.json`; with `manage_grants: file` only so. An edit of a device or a tag that does not mention its rules leaves them
untouched.

The example makes one Modbus TCP holding register, `40121`, a speed setpoint that an operator may write between 0 and
60 in steps of at most 5, after a confirmation.

1. **People and node switch.** Who asks for a write is known by the name of their account. An admin makes one for the operator `olga`, in the
   web UI or on the computer of the engine (`--config` as [your installation](users.md#managing-accounts) has it):

    ```bash
    sudo opentag-engine user add olga --role operator --config /etc/opentag
    ```

   She has to sign in once and choose her own password before she can ask for a write. In `node.yaml`, or with `config set`:

    ```yaml
    api:
      audit_log: data/audit.jsonl
    writes:
      enabled: true
      interfaces: [rest]
    ```

2. **The device switch and the tag's grant** in `project.json`. The
   device says `writes.enabled` and pins `identity: "none"` (this PLC does not say who it is); the tag has its own `write` block.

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

3. **Take it in:** `opentag-engine config import project.json node.yaml --config <dir>`. It checks both as `opentag-engine check` does and names the
   first problem it finds (a grant on a disabled tag, a role that does not exist, `interfaces` the node does not list, a tag whose scale
   cannot be inverted, a driver that cannot write). Fix it and run it again until it is quiet.

4. **Load it**: restart the node, or `POST /api/v1/reload` (admin). A reload that fails keeps the old configuration. Then
   `GET /api/v1/writes/status` shows `enabled: true`, and `GET /api/v1/whoami` tells each account whether it can write.

5. **Write**: request, then confirm (§3). Each layer you leave out refuses with its own reason: no `writes.enabled` on the
   node `write.node_disabled`, no device switch `write.device_disabled`, no grant `write.no_grant`, a role not in `roles`
   `write.role`. A device with `enabled: false` is `write.device_disabled` too, and one
   on a disabled channel `write.unknown_device`. To take a grant away, use *Make read-only*, or take in a
   file without the `write` block and reload. To stop everything at once, use the [kill switch](#4-the-kill-switch), on both
   nodes if they are a pair.

Get the current file with `opentag-engine config export` before you edit it. Every change makes a version that you can
[go back to](index.md#where-it-is-kept).

## 3. Writing over REST

Every request needs somebody who is signed in, an `Idempotency-Key` header (used once, remembered 24 h, also across restarts) and a
`Date` header within 60 s of the node's clock (a browser cannot set `Date`: it sends `X-Request-Date` with the same format instead; if both are present they must be the same time).

```bash
DATE() { date -u -R | sed 's/+0000/GMT/'; }
# 1. ask: the answer is the preview (`confirm: single`) with a confirmation token valid 60 s
curl -s -u olga -XPOST -H "Idempotency-Key: $(uuidgen)" -H "Date: $(DATE)" \
  localhost:8080/api/v1/writes/request -d '{"device":"Plant A/PLC1","tag":"SPEED_SP","value":42}'
# 2. confirm with the token and the value typed again (only the requester, once)
curl -s -u olga -XPOST localhost:8080/api/v1/writes/$ID/confirm -d '{"token":"...","value":42}'
```

**A write needs its people until it is sent.** When an account is deleted, disabled, or gets another role or a password from somebody else, its
waiting requests are cancelled. Right before a value goes to the PLC, requester and approver are looked up once more
([the last look](#the-last-look)); a write whose people are not what they were is refused with `write.account`, also when an account of the
same name and role is there again.

| `confirm` | What happens |
|---|---|
| `single` (default) | request → preview with current value, age, quality, identity and the raw value → confirm |
| `two_person` | request answers 202 `pending`; a **different** principal approves within 5 minutes with `POST /api/v1/writes/{id}/approve`; the checks run again with fresh values; the requester can `POST .../cancel` |
| `none` | the request writes at once |

### Several values at once

A recipe or a set of setpoints is one request (D-759). On the page **Writes**, click *Change several…*, enter the new values, and check
them all in one preview. Over REST:

```bash
# 1. ask: one preview of every value, with one token (the headers are those of a single request)
curl -s -u olga -XPOST -H "Idempotency-Key: $(uuidgen)" -H "Date: $(DATE)" localhost:8080/api/v1/writes/batch \
  -d '{"items":[{"device":"Plant A/PLC1","tag":"SPEED_SP","value":42},{"device":"Plant A/PLC1","tag":"MODE","value":2}]}'
# 2. confirm with the token and the values typed again, in the same order
curl -s -u olga -XPOST localhost:8080/api/v1/writes/batch/$BATCH_ID/confirm -d '{"token":"...","values":[42,2]}'
```

- **Asking is all or nothing.** Every value goes through all the checks of a single request, with room in the rate limits for all of them. If
  one is refused, nothing is written, and `items` in the answer has the reason of each.
- **Writing is not.** A PLC has no transaction over several values. They are written one after the other in the order you gave, each checked
  again, sent once and read back. At the first one that is not `written` the rest is cancelled. **What was written until then stays
  written.** The batch is then `stopped`: look at the `state` of each item. If the order matters to the machine, put the value that starts something last.
- **The answer is 200 also when it stopped.** `state` is `written` only if every value was written and read back.
- When no tag of the batch wants a confirmation (`none`), it is written at once. When one does, all of them wait for it.
- A tag with `two_person` cannot be in a batch: ask for it on its own.
- At most 50 values, each tag once. Each value counts in the rate limits: with the defaults one person writes 30 values a minute, so raise
  `writes.limits.per_principal_per_min` for longer recipes.
- Each value has its own lines in the audit log, with the `batch_id` in all of them. Cancelling one of the requests cancels the batch.

### Other routes

`GET /api/v1/writes/tags` (operator or admin: every writable tag with its rules, its value, its last request, and `can_write` with the reason if not), `GET /api/v1/writes?state=pending`, `GET /api/v1/writes/{id}`, `GET /api/v1/writes/status` (any
role: built, enabled, kill switch, counters), `POST /api/v1/writes/maintenance` and `.../maintenance/close`
(admin). The contract is in `api/openapi.json`.

### What is checked, in order

The time of the request (`Date`, within 60 s), node switch, kill switch, interface, device switch, tag grant, role, suspension, active node, audit available,
**type** (exactly the tag's type; no string to number), **range** (refused, never clamped), inverse scaling,
allowed set, bit-in-a-word, the **current value must be good and fresh** (at most 2 × its scan period) and within
`max_step`, **interlocks** (`TAG == value && OTHER != value`, on good and fresh values; unknown means refused),
the maintenance window, rate limits (per tag, device, principal and node), the pinned device identity, replay
(`Idempotency-Key`), and the confirmation. Then the audit line `write.sending` is written (if that fails, nothing
is sent), the write waits for its turn on the channel, [the last look](#the-last-look) is taken, the driver sends **one** frame
(never retried), the tag is read back, and `write.done` is written.
A timeout after sending is **unknown**, not failed: the read-back decides. A read-back that differs from the
requested value is reported as `read_back_mismatch`.

Reason codes (`reason` in the answer and the audit line) are the closed list `write.*` in `reasons.rs`. Repeated
refusals (20 in a minute by default) suspend that client for 10 minutes.

### The last look

A channel carries one request at a time, so a write waits for the reads in front of it. That is short on most channels. Behind a PLC that
does not answer it is the timeout of that request, and behind a browse of the tags it can be five minutes. With Modbus RTU it also waits
until the serial line is free and `inter_frame_ms` have passed. When its turn has come, directly before the value is sent, the engine asks
once more for everything in the list above that it can answer without the PLC: all of it but the rate limits, the request's key and time,
the identity and the confirmation (of a device with [other addresses](paths.md) also that the identity was read on this very connection). It also asks whether this node still holds the lease of its [pair](redundancy.md), whether a reload has
changed the device or a grant, and whether the engine is being stopped. The kill switch is among the last things it asks.

If anything is not as it has to be, **nothing is sent.** The answer begins with `nothing was sent:` and has the reason of the check, for
example `write.killswitch`, `write.interlock` or `write.stale` (`write.state` when a reload changed something). `write.done` in the audit
log has it too. It does not count towards the suspension. The write is not tried again: look at the plant, and ask again if you still want
the value, with a new `Idempotency-Key`. The old one is used up, and the answer to it would be `write.replay`.

**After a reload** that starts a channel again, its tags are read first. Until then a write to its devices is refused with `write.stale` or
`write.interlock_unknown`: the values from before can be from another address or another PLC. Wait for the new value before you ask again,
because these refusals count towards the suspension. A channel in which nothing changed is not started again, and its writes go on. But a
preview is for the configuration that it shows: when the reload changed anything, also on another channel, ask again.

**When `write.stale` comes often,** the channel is too slow for its scan times. While a write waits, its device is not read, and after 2 ×
the scan period the current value is too old. Raise `scan_ms`, or put devices that do not answer on a channel of their own. Against
simulators, a channel that needed up to 80 % of the scan period to read all its devices refused no write for this. While somebody browses
the tags of a PLC on the same channel, a write that has to wait longer than that is refused too: ask again when the browse has ended.

**When the serial line stays busy** for longer than an answer may take (1.25 × `timeout_ms` + 0.1 s), because a device of another channel or a
connection test has it, the write is refused with `write.not_sent`. It has not left the engine, and does not go out later.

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
**unknown**, settled by the read-back, never retried. A device that answers FC43/14
(read device identification) can be pinned on it; for one that does not, use `identity: "none"`.

An exception answer is a rejection (`write.device_rejected`), except two that do not say that the device did not write: 05 (it has the
request and is still working on it) and 0B (a gateway heard nothing from the device behind it). They are **unknown** too, and the read-back
decides.

### Modbus RTU

Modbus RTU (a serial line, or RTU frames over a TCP socket to a serial gateway) is written the way Modbus TCP is: the same
address forms (`0xxxxx` coils, `4xxxxx` holding registers), the same function codes (FC05, FC06, FC16, and FC22 with
`params.write_mask_register`; `write_use_fc15` and `write_use_fc16` for devices that lack the single writes), the same value
encodings (word and byte order as for reads), and the same refusals: discrete inputs, input registers, 64-bit types, strings,
arrays, BCD and a bit inside a register without FC22 are never written. The write is sent once; no answer after sending is
**unknown**, settled by the read-back, never retried, and so are the exceptions 05 and 0B. What a serial line changes:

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
keys of `opentag-engine identity` (`plc_type`, `protocol`, `frame`) are the device's configuration and prove nothing. The MC reference does not
say whether a rejected write of two words leaves both untouched: look at the value after a rejected 32-bit write. The PLC itself may refuse
writes from the Ethernet module (its remote-password and write-in-RUN settings). Tested against a simulated PLC only.

### Siemens S7

A value is written with the S7 service **write var** (0x05), one item in one request, never retried, to a data block or to the bit
memory `M`:

| Address | Type | Written as |
|---|---|---|
| `DB1,X0.3`, `M10.3` | `bool` | one bit |
| `DB1,W4.2` (a bit of a byte, word or double word) | `bool` | one bit: S7 can write a single bit, so nothing else in the word changes |
| `B` | `int16`, `uint16`, `int32`, `uint32` | one byte; a value that does not fit is refused |
| `W`, `INT` | `int16`, `uint16` | two bytes |
| `D`, `DINT` | `int32`, `uint32`, `float32` | four bytes |
| `REAL` | `float32` | four bytes |

`byte_order_big` applies as it does to a read. Refused before the socket: the inputs `I` and outputs `Q`, timers and counters, arrays, strings,
64-bit types, `int8` and `uint8`, BCD and dates.

- **S7-1200 and S7-1500 need two settings in the TIA Portal:** *Permit access with PUT/GET communication from remote partner* on the CPU
  (Protection & Security), and *Optimized block access* off for the data block. Reading needs the same two, so a tag that OpenTag reads has them.
  PUT/GET has no password: with it on, **anybody** who reaches the CPU on the network can write to it, past every layer on this page. Keep
  the CPU on a network of its own.
- **Identity.** The CPU can be pinned on `order_code` and `serial_number`, for example `"identity": {"order_code": "6ES7 511-1AK02-0AB0"}`.
  A CPU that does not report them needs `"none"`.
- A refusal of the PLC is a rejection (`write.device_rejected`, with the code in the text). No answer, or one that makes no sense, is
  **unknown**: the connection is closed and the read-back decides.
- **The PLC program can overwrite the value** in its next cycle. The read-back shows that as `read_back_mismatch` if it happens before the read.

Tested against a simulated PLC only.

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
everything waiting for a confirmation or an approval, also what is still being checked and would wait then, refuses new requests and
raises an error event. A confirmed write that still waits for its turn on the channel is refused by [the last look](#the-last-look). Only a
request that is already on its way to the PLC finishes, and is audited: look at `write.done` after a stop. A `writes.disabled` that the
engine cannot look at, because the folder or the disk does not let it, counts as there. **Keep the configuration folder of a node that
writes on a local disk, not on a network share:** the engine looks for the file directly before each value is sent, and while the share
does not answer, the channel of that write is not read.
**The file survives restarts and reloads, and no API turns writes back on:** the operator deletes the file
on the node.

**A `writes.disabled` that you make by hand cancels nothing.** It refuses every write while it is there, but what waited can be confirmed or
approved again if the file is removed before the request expires (60 s, with `two_person` 5 minutes). Leave the file there for longer, or
cancel the requests.

**If the engine cannot write its configuration folder, the stop ends with the next restart.** That is so in a container with the folder
mounted `:ro`, and for a service that may not write there. The switch is in memory only then; the answer has `"persistent": false` and a
`warning`, and the web UI says so. Create the file `writes.disabled` in that folder yourself, on the host: it holds at once, without a
restart, and stays.

**In a [redundant pair](redundancy.md) each node has its own kill switch, and it is not copied.** After a takeover or a
switchover the other node accepts writes if they are switched on there; what waited for a confirmation or an approval is cancelled. So
pull it on both nodes: a standby takes `POST /api/v1/writes/off` too. Runbook after a stop: export the audit log, compare written values
with the plant historian, look through the accounts and give new passwords where needed, review grants, then delete the file.

## 5. The audit log

Every attempt and its outcome is a hash-chained line in `api.audit_log` (the same file as configuration changes):
`write.request`, `write.sending`, `write.done`, `write.refused`, `write.cancelled`, `write.maintenance_open`,
`write.maintenance_close`, `write.killswitch`, `write.node_state` (a reload switched writes on or off). A line carries who and role, the approver, the client address, the device with its pinned
and observed identity, the tag and address, the requested and raw value, the previous good value with its age, the
interlock results, the idempotency key, the config revision, the outcome with the wire status, and the latency.
`opentag-engine audit-verify` checks the chain. If a `write.request` or `write.sending` line cannot be written, the
write is refused (fail closed); a `write.done` line that cannot be written is carried in the next line as
`unlogged_outcome` and raises an error event.

The ways a write could arrive unintentionally, and the test that closes each, are in [the threat model](../plan/writes-threat-model.md); read its open gaps before enabling writes on a node.

## 6. For a client: `GET /api/v1/whoami`

`whoami` has a `writes` object in every build, so a UI shows or hides write controls without guessing:
`{"built": true, "enabled": true, "kill_switch": false, "interfaces": ["rest"], "can_write": true, "can_maintain": false}`.
`can_write` is true for an operator or an admin when writes are built, enabled and not killed; `can_maintain` for an
admin. A tag still needs its own grant: ask the pipeline (a request answers with the reason).

## 7. Writing over OPC UA

A SCADA system can write setpoints through the [OPC UA server](../northbound/opcua-server/index.md). It is off by default like everything here, and needs all of the layers of
[section 2](#2-the-layers-all-off-by-default).

!!! warning "Nobody is asked again"
    An OPC UA client writes in one step. There is no preview and no confirmation: `confirm: single` means nothing here, and the value goes to the PLC at once. A tag with
    `confirm: two_person` cannot be written over OPC UA; the project is refused if its grant names `opcua_server`. Whoever has the password of the SCADA user and a trusted certificate can write
    every tag that is granted to the role of that user.

    It has been tested with three client stacks (open62541, Eclipse Milo and async-opcua) against simulated PLCs, never with a SCADA product and never on a real PLC.

**1. In `node.yaml`:** a policy that signs and encrypts, and a user with a role. The names in `*_env` are those of environment variables.

```yaml
writes:
  enabled: true
  interfaces: [rest, opcua_server]
opcua_server:
  enabled: true
  endpoint: "opc.tcp://0.0.0.0:4840/opentag"
  pki_dir: /var/lib/opentag/pki
  security_policies: [Basic256Sha256_SignAndEncrypt]
  users:
    - {username_env: SCADA_USER, password_env: SCADA_PASSWORD, write_role: operator}   # writes as an operator
    - {username_env: HISTORIAN_USER, password_env: HISTORIAN_PASSWORD}                 # reads
```

`write_role` is a role of the node: `operator`, `admin`, or [one of your own](users.md#roles) that has `plc.write`. A user without one reads. The user of `username_env` at the top level of
`opcua_server` always only reads. For a user with a certificate (`x509_users: true`) it is `x509_write_roles: {<name of the certificate file>: operator}`. Who may write is set in this file only,
not over the API.

**2. On the tag:** `opcua_server` in the `interfaces` of its grant, or *OPC UA clients* in the [dialog](#making-a-tag-writable).

**3. Trust the certificate** of the client ([how](../northbound/opcua-server/index.md)).

A writable tag has the `AccessLevel` `CurrentRead | CurrentWrite`, and its `UserAccessLevel` says whether this user can write it. A client writes the **value** only, in exactly the data type of the
variable: no part of an array, no timestamp, no other status than Good. The values of one request are written in their order, each with an answer of its own. The new value comes with the next
read of the tag.

| Answer | Why |
|---|---|
| `Good` | the PLC took it. With `read_back` it also had the value afterwards, or could not be read: the audit log says which |
| `BadNotWritable` | nobody can write this tag over OPC UA: no grant for it, or the device or the node has writes off |
| `BadUserAccessDenied` | this user cannot: anonymous, no `write_role`, a role that the grant does not have, a session that is not signed **and** encrypted, a certificate that is not trusted any more, or the user is suspended after too many refusals |
| `BadTypeMismatch` | not the data type of the variable, or NaN |
| `BadOutOfRange` | outside `min` and `max`, not one of the `allowed` values, or too large a step |
| `BadWriteNotSupported` | a part of an array, a timestamp or a status |
| `BadInvalidState` | not now: the kill switch, an interlock, a current value that is bad or too old, no maintenance window, a standby node, settings that are just being loaded, or it came too late |
| `BadTooManyOperations` | a rate limit |
| `BadResourceUnavailable` | the audit log cannot take the line, so nothing is written |
| `BadNoCommunication` | the PLC cannot be reached; nothing was sent |
| `BadDeviceFailure` | the PLC refused it |
| `BadTimeout` | the PLC did not answer. **It may have been written.** Look at the value before you write again |
| `Uncertain` | written, and the PLC had another value when it was read back |

**What is late is not written.** A value is not sent when the client has given up (its request timeout is over), its session has ended, or more than 10 seconds have passed since it asked. When the
**connection** ends and the session does not, the server cannot tell that the client has gone, and the value can still be sent within those 10 seconds. Nothing is ever tried again. Once a value is on its way to the PLC its outcome is recorded, whether the client waits or not.
A client that writes the same tag twice should wait for the first answer: requests that are sent without waiting are taken in the order in which the server gets to them.

**The audit log** has the same lines as for the API with `via: opcua_server`, the name of the user, and what the client says it is: application, application URI, the thumbprint of its
certificate, and the session. It does **not** have the network address of the client, which the OPC UA stack does not tell. A user that is suspended has the 1st, 10th, 100th … refused write
recorded, with the count, so that a script cannot fill the disk.
