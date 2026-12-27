# Redundancy (active and standby)

Two nodes of one project can run as a **pair**: the **active** node polls the PLCs and publishes north, the **standby** does
neither and takes over when the active stops. Design, failure analysis and the tests: [RFC 0003](../rfc/0003-redundancy.md).

> **Status: all phases of RFC 0003 are built (beta).** The witness, the lease with its epoch, planned switchover, give-back,
> the copy of the project and of the alarm state to the standby, the OPC UA `ServiceLevel` and the banner in the web UI are
> tested on the wire, including a minute of random kills, freezes and cuts. What is still missing, and when both nodes can poll for some
> seconds, is under [Known limits](#known-limits).

## How it decides

The two nodes exchange a signed heartbeat. That alone cannot tell "my peer is dead" from "the network between us is cut", and
two nodes polling one PLC is the failure to prevent. So a third party, the **witness**, holds one **lease**: *which node is active,
at which epoch, until when*. A node polls only while it holds the lease.

- The active node **renews** the lease every heartbeat, and **stops polling by itself** before the lease can run out at the witness
  (two heartbeats earlier), so the successor does not poll while the old active still does. When several connections fail in the same
  seconds both can poll [for a short time](#both-nodes-can-poll-for-some-seconds). A node that cannot renew is `isolated`.
- A standby **claims** the lease only when it is free or expired **and** the peer is not an active node, and, after the witness
  was out of reach, only after two quiet heartbeats.
- Every claim raises the **epoch**. A witness host keeps it in a file, so it never goes back. A broker keeps it in the lease message: let the
  broker save retained messages on disk, or the epoch starts again at 1 when the broker and the active node are restarted together. A
  heartbeat from an active node at a higher epoch makes the other one stand by.
- A frozen active finds, when it wakes, that its lease ran out while it slept, and stops at its first look, **if its clock went on
  meanwhile.** In a computer that was suspended, and in a virtual machine that some hosts pause, the clock can stand still too. Then the
  node polls on, and can still send a [PLC write](writes.md) that was waiting, until it hears the other node or the witness, normally
  within a heartbeat. **Do not suspend or pause the computer of a node: stop the engine first.**

| Witness | What it is | Strength |
|---|---|---|
| `host` (**recommended**) | `opentag-engine witness` on a **third machine** (a Raspberry Pi is enough): one arbiter, so a claim is atomic | strong: it never grants the lease to two nodes at once, unless it was just started again |
| `mqtt` (the default) | a retained message on the MQTT broker both nodes already use: `<mqtt.topic_prefix>/_pair/<pair>/lease`. **The broker must run on a third machine, not on one of the two nodes:** when that computer fails, the other node loses its peer and its witness at once, and nobody polls until the broker is back | best effort, no stronger than the broker: a broker has no compare-and-set, so two nodes that claim in the same instant could both be told yes. Use `host` where two pollers would hurt, for example a Micro800 |
| `none` | the peer heartbeat only | none: a cut between the nodes lets both poll until it heals (the higher epoch then stays). Needs `i_accept_split_brain: true`, for a pair on a direct cable |

## Set it up

Each node has its own `node.yaml`; the **project** is made once, on the active node, and copied to the standby (next section):

```yaml
# node A (the primary)
redundancy:
  enabled: true
  pair: plant-a                      # the same on both nodes (and on the witness: --pair)
  priority: primary                  # primary | secondary
  peer: 192.0.2.12:4850              # the other node's redundancy port (UDP)
  listen: 0.0.0.0:4850
  secret_env: OPENTAG_PAIR_SECRET    # the NAME of the variable that holds the shared secret
  heartbeat_ms: 1000
  takeover_ms: 6000                  # the lease lasts this long; keep it at 6 x heartbeat_ms or more (see Known limits)
  witness: {kind: host, host: 192.0.2.30:4851}     # or {kind: mqtt}, or {kind: none, i_accept_split_brain: true}
  give_back: manual                  # or auto (needs a witness)
  give_back_after_s: 300             # auto: how long the primary stands by, ready, before it asks for the duty back
  project_sync: true                 # the standby copies the active node's project (the default)
```

Node B is the same with `priority: secondary` and the addresses the other way round. `heartbeat_ms` and `takeover_ms` must be the
same on both nodes: each counts on the times of the other, and nothing checks it. The witness machine runs
`opentag-engine witness --pair plant-a --listen 0.0.0.0:4851 --state-dir /var/lib/opentag-witness` with the **same**
`OPENTAG_PAIR_SECRET` ([`deploy/opentag-witness.service`](https://github.com/openscada-projects/OpenTag/blob/main/deploy/opentag-witness.service)).
Every message to the other node and to a witness host carries an HMAC-SHA256 under that secret; a datagram that is not signed
with it is dropped, and so is a heartbeat of the other node that is replayed. Open UDP `4850` between the nodes and `4851` to the witness
and nowhere else. **The lease on a broker is not signed:** whoever can publish on `<mqtt.topic_prefix>/_pair/#` can stop the polling of
both nodes, so let the broker accept only the two nodes there.
The load refuses a pair that is not consistent, with a plain sentence.

## The project is copied, `node.yaml` is not

The standby **pulls the project of the active node** whenever their revisions differ (each heartbeat carries the revision of
`project.json` and `scripts/`): at the start, and after every change made on the active node, through the UI, the API or
the command line. What is copied is the project only; **`node.yaml` is never copied** (hosts, secrets, outbox paths, the pair's own
settings differ by design). The copy travels over TCP on the redundancy port, signed with the pair's secret.

- A project is **checked before it is written**: it is loaded with this node's own settings by the ordinary
  loader. One that does not load here (an unknown driver, a stream that names a connection this node lacks) is refused; the
  project that runs stays; `status.project_sync_error` says why, and clears when the active node's project loads here or the
  two agree again.
- **Each node has its own [user accounts and roles](users.md).** `users.json` is not copied. Make each change on both nodes, in the web UI of each or with
  `opentag-engine user` on each computer; both remind you of it. A standby can change its own accounts. Somebody who has an account on one
  node only cannot sign in to the other one after a takeover.
- **Each node has its own [kill switch](writes.md#4-the-kill-switch) for PLC writes.** To stop the writes in a plant, pull it on both nodes.
- The project that was replaced is a version in the [history](index.md#where-it-is-kept) of the standby; a script the active node no longer has is removed.
- A change of the project **on a standby is refused**: `409`, naming the active node, because it would be overwritten. This is
  every route that edits channels, devices, tags, streams, alarms, log groups and derived tags, and an import. Per-node
  controls (reload, outboxes, pause a stream, test messages, browse) still work. After a takeover the new active node
  takes the edits.
- Node-specific things go in `node.yaml`, not in the project: for example the connections of streams (`connections:`) and
  the destinations of the data logger are per node, so name them the same on both nodes (a stream that names a connection the
  standby lacks is refused there).
- `project_sync: false` turns all of this off (the standby keeps its own project and takes edits). Use it only if something
  else, for example configuration management, keeps the two projects equal.

## Alarms keep their state across a takeover

The standby also copies the **alarm state** of the active node: what stands, what was acknowledged by whom and when (with the
comment), the occurrence counts. A copy is checked for what this version can read, writes no history and publishes nothing
(the alarm history of a node is its own). After a takeover the new active node goes on where the old one was: an alarm that
was acknowledged and whose condition still holds stays **acknowledged**, it is not raised again; one that cleared in the
meantime clears as usual. `status.alarm_syncs`, `alarm_synced_at` and `alarm_sync_error` show it. It follows `project_sync`.

## OPC UA: two servers, one ServiceLevel

Both nodes run their OPC UA server (the `opcua_server:` section is per node, with its own endpoint). Each shows its place in
`Server/ServiceLevel`: **200** on the active node, **100** on a standby, **0** on a node that is starting or isolated. A client that
follows the ServiceLevel (every client with a non-transparent redundancy setting does) connects to the higher one, and moves when
it changes: the old active node drops to 100 the moment it stops being active, the new one rises to 200 once it polls. The standby
answers, but every tag it serves has the status `BadWaitingForInitialData` until the node becomes active: a standby never offers
a value that is not real. (The server does not publish a `ServerUriArray`: give your SCADA both endpoints.)

## The web UI

Every page of a node that belongs to a pair shows a **banner**: whether this node is the active one or a standby (and, on a
standby, that changes are made on the active node), its epoch, and whether the other node is up. An admin gets a **Switch over**
button on the active node when the pair has a witness and the other node is ready; a viewer sees the banner only.

## What each role does

| | active | standby, isolated |
|---|---|---|
| polling the PLCs | yes | **no**: it sends no request, so a PLC with few connection slots is not asked twice |
| MQTT data, Sparkplug B | yes | not running: a standby publishes no data and Sparkplug does not connect (the node's own `.../poller/<instance>/status` topic still says the process is up) |
| OPC UA server | yes, `ServiceLevel` 200 | running, `ServiceLevel` 100 (isolated: 0), tags Bad (see below) |
| alarms, data logger, streams, derived tags | yes | not running |
| writes | accepted | refused (`write.standby`, or `write.unknown_device` when the node has not been active since its start). What waited for a confirmation or an approval is cancelled when the node stops being the active one: ask again on the other node |
| [looking for devices](discovery.md) in the web UI or over the API | yes | refused. A search ends when its node stops being the active one, and does not go on later |
| web UI, API, `/health` | yes | yes (`/health/ready` is 200 and says `role: standby`) |

A standby that becomes active starts all of this from its own copy of the project; its tag values are stale for one scan. A
configuration reload on a standby keeps the new project and polls nothing until the node is active.

## Takeover, hand-over and give-back

- **Start.** The primary claims the lease at once, the secondary waits two heartbeats; a node that finds the lease held by its peer
  stands by. A node that starts beside an active peer stands by, whatever its priority. Only when the witness has just come back
  can a node that starts, or was started while the witness was away, take the duty from the active one, whatever its priority.
- **Takeover.** When the active node dies or is cut off, its lease runs out (at most `takeover_ms`), the standby claims it and starts
  polling: about `takeover_ms` plus one scan. A standby takes over even if it is itself unhealthy (a broken project, a full disk):
  data from a degraded node is better than none, and `/health` says `degraded`.
- **Without the witness.** While the witness is down and both nodes are healthy and hear each other, the active node keeps polling, because
  the standby also cannot reach it. (A broker that hangs is different: see [Known limits](#known-limits).) When the witness is back, the duty [can move](#known-limits) to the standby. If the active node dies
  while the witness is down, the standby does **not** take over (it cannot prove the active is dead); when the witness is back it
  claims after two quiet heartbeats.
- **Planned switchover.** `POST /api/v1/redundancy/switchover` (admin) on the active node: it stops polling and every north agent,
  releases the lease, and the peer claims it (about one scan without data). The node that handed over does not claim again for
  three lease times. Refused with 409 on a node that is not active, has no witness, or whose peer is not up and ready. It is **not**
  refused while a node does not reach the witness. While the witness is down, nobody polls until it is back; when only the other node
  does not reach it, nobody polls for three lease times (18 seconds with the defaults). So look at `witness_ok` of **both** nodes first.
- **Give-back.** `give_back: manual` (the default): a returning primary stays standby until an admin switches over.
  `give_back: auto`: after the primary has stood by, ready, for `give_back_after_s`, it asks the active secondary to hand over. It does
  so also while the witness is down, and then nobody polls until the witness is back.

## What to read

- `GET /api/v1/redundancy` (viewer): `{enabled, pair, priority, witness, status: {role, epoch, since_ms, reason, peer_node, peer_role,
  peer_epoch, peer_silent_for_ms, peer_up, witness, witness_ok, lease_holder, sent, received, rejected_*, takeovers, demotions,
  switchovers}}`.
- `/health` gains `role` (`active`, `standby`, `isolated`, `starting`), `epoch` and `pair_ok`; its `status` is `degraded` while the
  peer is silent. It stays `ok` while the witness is down, although nobody takes over then: watch `status.witness_ok` of
  `GET /api/v1/redundancy` on both nodes too.
- The log: `pair.started`, `pair.role_changed` (with the reason: `claimed`, `takeover`, `peer_holds_lease`, `lease_lost`,
  `lease_unrenewed`, `peer_has_higher_epoch`, `switchover`, `giveback`), `pair.witness_unreachable`, `pair.bad_mac`, `pair.no_witness`;
  `node_active` and `node_standby` when the node starts or stops its work.
- The log of the witness: `witness.started`, `witness.lease_changed` (with the new holder and the epoch), `witness.bad_mac` and
  `witness.other_pair` for a request it does not answer, `witness.receive_failed`, `witness.epoch_not_saved`.

## Known limits

- **A restart of the witness or of the broker can move the duty** to the standby although both nodes are healthy, when the standby
  reaches the witness first. In a simulation with the default times it happened in 35 of 500 restarts. Nobody polls for about a
  second then. With `give_back: auto` the duty goes back to the primary later.
- **A broker that hangs** without closing its connections (its computer lost its power, or its process froze) is no longer a witness for
  the active node, while the standby still takes itself for connected for some seconds. That is enough: the active node stops polling, and
  nobody polls until the broker is back. In our tests that began 3 to 4 seconds after the broker hung.
- **`takeover_ms` below six heartbeats:** the active node can stop polling when the witness goes away, and stays stopped until the witness
  is back. With three heartbeats, which the load accepts, nobody polled for more than half of the time in our tests although nothing was
  wrong: do not use it.
- A frozen active that wakes up sends no request if its clock went on while it slept ([see above](#how-it-decides)): every poller checks a fence (the lease expiry minus a safety margin) before each
  request, so a node whose lease ran out while it slept stays silent until it renews. A pair without a witness still
  polls twice until a cut heals.
- The witness is one machine. While it is down, nobody takes over from an active node that fails, **and the active node stops polling when
  it does not hear the standby for some seconds,** for example because the standby is being updated. Both last until the witness is back
  (by design: without it a node cannot tell a dead peer from a cut network). So do not stop or restart a node while `witness_ok` is
  false, and make the witness reliable.
- The alarm **history** and the data logger's and streams' outboxes are per node; a backlog on a node that failed drains when it
  returns, late and after newer data (consumers key on the source timestamp).
- No `ServerUriArray` and no transparent OPC UA redundancy: the client chooses by ServiceLevel.
- A change of the project made on the active node reaches a standby that is down when it returns; two active nodes (a split
  without a witness) can each be edited, and the one that ends up standby then takes the other's project.

### Both nodes can poll for some seconds

With a `host` witness no single failure (one node, one connection or the witness) made both nodes poll in our tests, except a pause of
the active node in which its [clock stood still](#how-it-decides). Two or more failures within the same seconds did, for up to `takeover_ms`; then the old active node stops by itself. These are the combinations we know of:

- The nodes stop hearing each other in the seconds in which the witness comes back, and the standby reaches it first.
- A node is started while the witness is away or just back, and the nodes do not hear each other.
- The witness is started again within about a second while the nodes do not hear each other, and the active node does not reach the new
  one. The witness keeps the epoch in its file but not who held the lease.

With a broker as witness the same can happen, and also when both nodes claim in the same instant.

In that time both nodes poll and publish, and both accept [PLC writes](writes.md) if they are switched on. So do not
restart the witness, a node and the network between them at the same time: work on one, and wait until `/health` of both nodes
says `pair_ok` and `GET /api/v1/redundancy` of both says `witness_ok` before the next. Give the nodes a connection to each other
that does not run over the switch of the witness, where you can.
