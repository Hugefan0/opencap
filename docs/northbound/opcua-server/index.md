# OPC UA server

![OPC UA Server settings](../../assets/features/opcua-general.png)
*The OPC UA Server tab: status, endpoint and limits.*

![OPC UA Server security](../../assets/features/opcua-security.png)

![OPC UA clients](../../assets/features/opcua-clients.png)
*Connected clients.*

![Trusted clients](../../assets/features/opcua-trusted.png)


OpenTag can serve its values to SCADA and other OPC UA clients. In `node.yaml`, `opcua_server` (off by default) serves the latest values, read-only unless you [let clients write](#writes), with KEPServerEX-style NodeIds, `ns=2;s=<channel>.<device>[.<group>].<tag>` (tag groups are folders; a [group object](../../configuration/index.md#tag-groups) gives its folder a Description and makes a group with no tags a folder too), (the per-device `_System` nodes are not served yet, see the gaps). An existing SCADA
client changes only its endpoint URL. A write is answered `BadNotWritable` unless the tag is granted to OPC UA clients; method calls
and node changes are refused. Scaled tags carry `EURange` and `EngineeringUnits` as properties (D-402), and a tag
description is the node's `Description`. An array tag is an array variable (`ValueRank`, `ArrayDimensions`; one element or a slice with `IndexRange`, D-471); structures are not served (the tag types have none); what is and is not
done is in [gaps.md](gaps.md). Secure by default:

- anonymous clients are refused unless `anonymous: true`; set users with
  `username_env` / `password_env` and `users: [{username_env, password_env}]` (environment
  variable names, never values), or X.509 user certificates (`x509_users: true`);
- security policy `None` (plaintext) is refused on an endpoint that is not loopback, unless
  `allow_insecure_remote: true`. For remote SCADA, offer only
  `Basic256Sha256_SignAndEncrypt` (and the `Aes*` policies) with a `pki_dir`: the server
  certificate is generated in `own/`, client certificates are trusted by copying them into
  `trusted/` (CA certificates there, intermediates in `issuers/`), and a refused client's
  certificate is saved in `rejected/`. Trust it from the **OPC UA Server, Trusted Clients** page or with
  `POST /api/v1/opcua-server/certificates/{thumbprint}/trust` (reject and delete likewise); no restart needed. The stack finds
  a trusted certificate by the file name `CN=<name> [<thumbprint>].der`; the page and the server name files that way, and a
  certificate copied in by hand under another name is renamed within five seconds (D-400). A client certificate must always
  be trusted; there is no switch that accepts every certificate. `trusted_certs_dir` (without `pki_dir`) is a folder that is
  mirrored into the trust list and is changed there, not through the API;
- behind NAT or a container port mapping, `advertised_endpoint` is the discovery URL the server lists. The endpoints it returns from GetEndpoints still name the port the server listens on (the stack builds them from its listening port, found by a test in D-503), so a mapping that changes the port does not work for clients that connect to the endpoint URL; keep the same port on both sides;
- limits (D-395), all keys of `opcua_server`, defaults in the annotated `node.yaml` template: `max_sessions`,
  `max_subscriptions_per_session`, `max_monitored_items` (server-wide, over every session),
  `max_monitored_items_per_subscription`, `min_publishing_interval_ms`, `min_sampling_interval_ms`, `max_queue_size`
  (1 to 100), `max_notifications_per_publish`, `max_queued_notifications`, `max_session_timeout_s` and
  `max_references_per_browse`. A client over a limit gets `BadTooManySessions`, `BadTooManySubscriptions` or, per item,
  `BadTooManyMonitoredItems`; a request for a faster interval, a longer queue or a longer session timeout is revised to the
  limit, as the specification allows. A change that comes inside an item's sampling interval is reported at the next
  sample, newest value first (D-490). They are shown, with the live counts, on the status page and in
  `GET /api/v1/opcua-server/status`, and as `opcua_sessions`, `opcua_subscriptions`, `opcua_monitored_items`,
  `opcua_refused_total{reason}` and `opcua_auth_failures_total` on `/metrics`. An admin changes them on the page or with
  `PUT /api/v1/opcua-server/limits` (`If-Match`); they apply at the next reload. Security settings are not changed through the
  API (D-399);
- if the server cannot start, polling and MQTT carry on, and the status page, `/health` and
  `GET /api/v1/opcua-server/status` report `running: false` with the error.

## How big it goes

Measured with `engine/north/opcua/tests/scale.rs` (4 vCPU Xeon 2.3 GHz, release build, 2026-12-16): 100,000 tags (111,105 nodes) are
built in about 0.4 s and served with all values 0.5 s after the start; a client browses the whole tree in 0.4 to 0.6 s (paged, with
continuation points), reads 10,000 nodes in 15 ms and subscribes to all 100,000 tags with a change on every tag every 2 s at
58,000 notifications a second (a 99th-percentile delay of 1.1 to 1.3 s on a 1 s interval); memory is 1.9 KB a node (278 MB with the 69 MB
tag store). The full table, what it does not show, and the one case that was slow (TranslateBrowsePaths of 200 paths into a folder of
100,000 tags took 13 to 15 s and takes about 0.1 s since D-600) are in [gaps.md](gaps.md).

## Alarms and Conditions (read-only)

The alarms of the node (the alarm page, `/api/v1/alarms`, MQTT) are also OPC UA events. A client subscribes to events on the
**Server object** (every alarm) or on a **device folder** (that device's alarms) and gets an `AlarmConditionType` event on each
change: when the alarm goes active, when it is acknowledged (on the page or the API), and when it is cleared or its definition
goes away. The fields are those of `BaseEventType`, `ConditionType`, `AcknowledgeableConditionType` and `AlarmConditionType` that
make sense here: `EventId`, `EventType`, `SourceNode` (the tag's variable), `SourceName` (`Channel/Device/Tag`), `Time`,
`Message`, `Severity` (the alarm's, 1 to 1000), `ConditionName` (`<alarm id>:<condition>`, e.g. `level:hi`), the `ConditionId` (the
`NodeId` attribute), `Retain`, `EnabledState`, `ActiveState/Id`, `AckedState/Id`, `ClientUserId` (who acknowledged), `Comment`,
`InputNode`. `Retain` is true while the alarm is active or not yet acknowledged; an event with `Retain` false means the client may
drop the condition.

A client that connects **after** an alarm went active calls **`ConditionRefresh`** (on `ConditionType`, with its subscription's
id; a client that shows alarms is expected to do it on subscribing, which was not checked here with Ignition or UaExpert; the
Milo test client calls it explicitly) and gets a `RefreshStartEvent`, one event for each retained
condition, and a `RefreshEndEvent`, on that subscription only. `ConditionRefresh2` does the same for one monitored item. The replay
waits for the client to take what it was given, so a client with a short event queue still gets every condition.

It is **read-only**: `Acknowledge`, `Confirm`, `AddComment`, `Enable` and `Disable` are answered `BadUserAccessDenied` for every
user (acknowledge on the alarm page or the API; D-582). What is not built (condition instances as nodes, limit alarm types,
`ConfirmedState`, shelving, event history, an event for a queue that overflowed) is in [gaps.md](gaps.md).

## Writes

By default every variable is `AccessLevel = CurrentRead` for every user and every write is answered `BadNotWritable` (ADR-0008). A client can
write a tag when the node, the device and the tag's `write` grant all say so for `opcua_server`, and the user has a `write_role`, signs in over a
`SignAndEncrypt` connection and has a trusted certificate. **[Writing over OPC UA](../../configuration/writes.md#7-writing-over-opc-ua)** has the settings and what each answer means.
Dynamic tags, system tags, derived tags and alarms are never writable. A refused login
is counted and logged as `opcua_server.login_refused` with the user name's source, never a password.

## Sampling and the scan of the device

A client gets values from the tag store, so its sampling interval does not reach the PLC. The exception is a device with
[`scan_mode: client`](../../configuration/index.md#scan-mode): its tags without a rate of their own are read at the fastest
sampling interval any client asks for, never faster than the device's `min_scan_ms`, and at `scan_ms` again when the item, its
subscription, its session or its connection is gone.

## Dynamic tags

A device with `dynamic_tags.enabled` (an Edit device checkbox, **Dynamic tags (OPC UA)**; [off by default](../../configuration/index.md))
serves a NodeId the project does not hold: a client that reads or monitors

```
ns=2;s=<Channel>.<Device>.<address>[@<type>]      e.g.  ns=2;s=Plant.PLC1.400005   ns=2;s=Plant.PLC1.DB1.DBD0@Float
```

gets the address read from that device, as if it were a tag. The server asks the driver's own planner whether it reads the
address (nothing is sent to the device for that), makes the variable, and the device's channel polls it at the device's scan rate in
blocks of its own, next to the configured tags, on the same connection and under the same wire rules (one request at a time,
demotion, a standby node sends nothing).

- **The NodeId.** The text after `Channel.Device.` is the address as the driver reads it (`400005`, `N7:0`,
  `Program:Main.Tank[3]`, `SINE(0,100,10000)`), unchanged, with an optional `@type`: an OpenTag dtype (`int16`, `float32`, ...) or a
  KEPServerEX name (`Boolean`, `Char`, `Byte`, `Short`, `Word`, `Long`, `DWord`, `LLong`, `QWord`, `Float`, `Double`, `String`, `BCD`,
  `LBCD`, `Date`), in any case. A text after the last `@` that is not one of these is part of the address. Without `@type` the
  default is the one the address says: Modbus `0xxxxx` and `1xxxxx` are `bool`, `3xxxxx` and `4xxxxx` are `uint16` (`.b` a bit,
  `.nnnH` a string), and the simulator is `float64`; **every other driver needs `@type`** (`BadNodeIdInvalid`, "add @Type"). An
  array is the driver's own suffix (`400010[4]`). Two spellings of one address and type are two nodes and one tag. A configured
  tag, folder or property of that NodeId always wins, and a first segment that begins with `_` is never an address.
- **Answers.** Feature off, unknown device, or a text that cannot be an address: `BadNodeIdUnknown`, as before. The planner refuses
  the address (or the driver has no default type): `BadNodeIdInvalid`, remembered for 60 s. The device is at its `max`:
  `BadResourceUnavailable` (one event log line when the cap is first reached; a tag that is there is still served). An anonymous
  session while `opcua_server.dynamic_tags_anonymous` is off: `BadUserAccessDenied`. A Write: `BadNotWritable`, and a write never
  makes a tag. The value's own status is the usual one (`BadWaitingForInitialData`, then the quality of the read).
- **The first Read waits** for the first value, up to the device's request budget (`timeout_ms` x (`retries` + 1) + 1 s, at most 5 s); a
  client whose own request timeout is shorter gets a timeout and finds the value on its next Read. It does not wait for a device that is demoted or on a
  node that does not hold its lease. A monitored item starts at `BadWaitingForInitialData` and gets the value as a data change.
- **Not browsable, not saved.** `Browse` does not list the node and `TranslateBrowsePaths` never finds it; no request but a Read or
  CreateMonitoredItems makes one. The tags are in memory: nothing is written to `project.json`, `GET /api/v1/devices/{id}/values`
  does not list them (`GET /api/v1/devices/{id}/dynamic-tags` does), the REST write path refuses their keys (`unknown_tag`), and
  after a restart there are none. A reload that restarts this server drops every session and with it every dynamic tag; the
  clients make them again when they reconnect. A restart of the channel alone keeps them.
- **Dropped when unused.** A tag with no monitored item left and no Read for `idle_s` is deleted with its node (checked every
  second); the next Read makes it again. A session that closes releases its items.
- **Counted.** `opcua_dynamic_tags` and `opcua_dynamic_refused_total{reason}` (`anonymous`, `cap`, `invalid`) on `/metrics`, and on the
  status page and in `GET /api/v1/opcua-server/status`. The log has `opcua_server.dynamic_tag_added`, `..._removed` and
  `..._refused` (once per 10 s per device).

**Know before you turn it on.** The cap (`max`) is what bounds the load a client can put on a PLC: every tag is a read at the
device's scan rate until it is dropped. A tag is planned alone and merged with its neighbours, so one address the device rejects
turns that block, and the dynamic tags in it, `bad_config` (the configured tags are not touched). On Logix, where any symbolic
name is a valid address, a mistyped name is read until the device rejects it. What KEPServerEX does for the same NodeIds is **not
verified** here: the `@type` names and their case rules, that it applies the driver's default type, that its OPC UA interface (not
only DDE) serves dynamic tags, that it has no per-device cap and no permission switch, what its first read answers, when it drops
a tag, and that a configured tag wins over a dynamic one are taken from its manual and from the design, not from a running
KEPServerEX (D-652).

## Browse options

`EURange` (a `Range` of `eng_lo` and `eng_hi`) and `EngineeringUnits` (an `EUInformation` with the UNECE Recommendation 20
code of `units` where the unit is known, the text always) are properties of a scaled tag, and a percent deadband filter works
on a tag that has a range (without one the stack answers `BadDeadbandFilterInvalid`). No address hint nodes are offered.

## Protocol trace

When a client does not see what you expect, record what it asks. An admin (`node.settings`) opens the **Event Log** in the
tree, the **Trace** tab, and presses *Start trace*; or `POST /api/v1/diagnostics/north/opcua/trace`. A trace ends by itself
(10 minutes by default, at most 60), lives in memory only, and is gone after a restart. Start and stop are in the audit log.

| Setting of the start | Default | Meaning |
| --- | --- | --- |
| `duration_s` | 600 | up to 3600 |
| `max_entries_per_s` | 500 | more are counted and shown as one *N entries dropped* entry |
| `max_nodes` | 10 | nodes named in one entry, up to 100; the rest are counted |
| `include_values` | `false` | the values of Read and Write. Passwords and tokens are never recorded |

Each entry has the time, the service, the session, the user, the status of the answer, the duration and the nodes with their
status. The last 10,000 entries (about 8 MiB) are kept. The tab reads them while the trace runs; *Pause* holds the view
while the node goes on recording. The shown entries can be exported as JSONL and opened again in the tab (read in the browser,
nothing is uploaded), filtered by service (the sets of services are kept in the browser and can be exported), and searched.

**What a trace cannot show.** The OPC UA stack offers no hook for requests, so the node records what it can see and says in
the entry what it cannot:

- **The answers to `Publish`,** and with them the data changes and events sent to a client. A `Publish` is shown when it
  arrives, without status and duration.
- **The status of some answers:** `OpenSecureChannel` and `CloseSecureChannel`, a `CreateSession` or `CloseSession` that
  failed, and a request refused before its service ran (no or an ended session).
- **Nodes the stack answers itself** (namespace 0, such as the server's status): they are not named. Nor are the nodes of
  `HistoryRead` and of the node management services, which this server refuses anyway, or of `BrowseNext` beyond what the
  stack asks of the tag nodes.
- **Which of two requests a node belongs to,** when one session has two of the same service in flight. The nodes then have
  entries of their own.
- **Status of nodes of a `Browse`,** and values of monitored items.
- **The user's name** of a session that was activated before the trace began: the server's own id of the user is shown.

## Enabling it

```yaml
# node.yaml
opcua_server:
  enabled: true
  endpoint: opc.tcp://127.0.0.1:4840/opentag   # the default; loopback only
  anonymous: true                         # for a local test only
```

For a remote SCADA, use a non-loopback endpoint, `security_policies: [Basic256Sha256_SignAndEncrypt]`, a `pki_dir`
and users, as described above. Browse to `ns=2;s=<channel>.<device>.<tag>` (spaces and case as configured).
Which of your SCADA's OPC UA settings to use depends on the product: point its OPC UA client at the endpoint, choose
the security policy you enabled, and trust the server certificate it presents.

Not available yet: OPC DA and the DNP3 outstation. The [Modbus TCP](../modbus-server.md) and [IEC 60870-5-104](../iec104-server.md) servers have their own pages.

