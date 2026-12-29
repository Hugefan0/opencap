# RFC 0003: redundancy (active and warm standby)

- Status: **Accepted** (2026-12-12). The owner answered the questions of §14 (recorded there). All phases (R1 to R5) are built.
- Note (3.0.0): `POST /redundancy/force-active` and `opentag check --peer` are not built, `/health` does not become `degraded` when the
  witness is away, and the duty can move when the witness comes back. What holds is in
  [Redundancy](../configuration/redundancy.md#known-limits).
- Date: 2026-12-12
- Builds on: [ADR-0012](../adr/0012-redundancy-warm-standby.md) (the decision: two nodes, one active, the standby never
  polls), [ADR-0011](../adr/0011-store-and-forward.md) outboxes, [RFC 0002](0002-write-safety.md) (writes),
  [RFC 0006](0006-output-streams.md) (streams). Roadmap item "Redundancy / failover".
- Requirement: failover within 15 s (NFR-7); **never two pollers** for longer than one detection interval;
  no PLC is asked to serve more connections than with one node.

## Summary

KEPServerEX offers a Redundancy Master. OpenTag's version is a **pair of nodes with one project**. Exactly one node, the
**active**, polls PLCs and publishes north. The other, the **standby**, runs everything else (API, UI, config sync,
the OPC UA endpoint with a low `ServiceLevel`) and takes over when the active dies.

The hard part is not detecting a dead node; it is **not taking over from a node that is alive** (a network split, a
frozen process that wakes up) because two pollers can starve a Micro800 and two publishers double every message. The
design therefore rests on four ideas:

1. **A node polls only while it holds the lease.** The lease has an epoch (a number that only grows). A node that cannot
   prove it holds the lease stops polling; it does not wait to be told.
2. **Two sources of truth for liveness**: the peer heartbeat and a **witness** that both nodes can reach. A node takes
   over only if the peer is silent *and* the witness agrees. A node that loses both stops.
3. **Fencing by epoch.** Every north message and every API answer carries the epoch. A frozen old active that wakes up
   sees a higher epoch at its first check and demotes itself before it polls again.
4. **Standby is cold for values, warm for everything else.** After takeover the tags are stale for one scan, not for the
   time it takes to start a process.

## 1. Scope

In: two nodes of one project; takeover and give-back; the witness; project synchronisation; what each north interface
does in each role; the API, health and metrics; the tests (§11).

Out (each a later RFC): more than two nodes, N+1 groups; hot-hot polling; shared storage; media-level redundancy
(alternate paths to one device, independent and per device); stretching a pair across sites with high latency.

## 2. Terms

| Term | Meaning |
|---|---|
| node | one `opentag-engine` with its own `node.yaml`, outboxes, alarm store and logger positions |
| pair | two nodes with the same `pair.id` and the same project |
| role | `active`, `standby`, or `isolated` (§4) |
| epoch | a 64-bit counter, +1 at every change of the active node |
| lease | "node X is active in epoch E", renewed by X every `lease_ms` |
| witness | a third party both nodes can ask: the MQTT broker (default), a witness host, or nothing (§5) |
| priority | `primary` or `secondary` in `node.yaml`; only a tie-break and the preferred side |

## 3. Configuration

`node.yaml` (a node's own file; never in `project.json`, so copying a project cannot change roles):

```yaml
redundancy:
  enabled: true
  pair: plant-a                    # the pair id; the two nodes must agree
  priority: primary                # primary | secondary
  peer: 192.0.2.12:4850            # the other node's redundancy port
  listen: 0.0.0.0:4850
  secret_env: OPENTAG_PAIR_SECRET  # HMAC key for every peer message; the name of an environment variable
  heartbeat_ms: 1000
  takeover_ms: 6000                # silence of the peer before this node considers taking over
  witness:
    kind: mqtt                     # mqtt | host | none
    # host: 192.0.2.30:4851        # for kind: host
  give_back: manual                # manual | auto (§7)
```

`opentag check` validates the pair: the same `pair`, different `priority`, `takeover_ms >= 3 * heartbeat_ms`,
`takeover_ms + witness timeout + start-up of the polling <= 15 s`, a secret that is set.

## 4. Roles and the state machine

```
            start
              |
        [ starting ] --- no peer, no witness answer ---> [ isolated ]   (does not poll)
              |
   asks peer and witness for the lease
      /                           \
[ active ]  <--- takeover --- [ standby ]
     |  ---- demote (higher epoch seen, or lease cannot be renewed) ----> |
     v
[ isolated ] --- witness or peer answers again ---> [ standby | active ]
```

- **active**: holds the lease; polls; publishes north; serves writes (if enabled); logs to databases; evaluates alarms.
- **standby**: does not poll, publish, write, log or raise alarms. Serves the API and UI (reads, and config edits are
  refused with `409 standby`: §8), receives the project from the active, keeps its OPC UA endpoint up with
  `ServiceLevel` low, and watches the lease.
- **isolated**: a node that is neither sure it is active nor sure the peer is. It behaves like a standby for the south
  and north sides, and says why in `/health`. It leaves `isolated` when it can ask again.

A node never goes from `standby` to `active` on one signal. Takeover needs **all** of:

1. no valid heartbeat from the peer for `takeover_ms` (monotonic clock, not wall time);
2. the witness says the lease is free or held by the silent peer *and expired* (§5);
3. its own checks are fine: config loaded, outboxes writable (a node with a full disk should not take over a healthy
   duty from a peer that is merely slow);
4. it wins the **claim**: it writes `{holder: me, epoch: E+1}` to the witness and reads it back as its own.

An **active** node demotes itself when: it cannot renew its lease with the witness for `lease_ms * 3` *and* has no
peer heartbeat; or it sees a message with a higher epoch from anyone. Polling stops at once (workers paused; the
connection to each PLC is closed, so the PLC's connection slot is free for the other node within its own timeout).

Both nodes starting at once: neither has a lease; the `primary` claims first, the `secondary` waits `takeover_ms`.

## 5. The witness

The witness is what turns "I cannot hear the peer" into "the peer is dead" or "the network is split". Without one,
two nodes can only guess.

| Kind | How | Needs | Split-brain protection |
|---|---|---|---|
| `mqtt` (default) | a retained message on `<prefix>/_pair/<pair>/lease` with `{holder, epoch, expires}`; each node's will clears nothing (a will would let a *live but disconnected* active look dead); renewal every `lease_ms` | the broker both nodes already use for north | only as good as the broker: MQTT has no compare-and-set, so a claim is *write, wait 2 x RTT, read back*; two nodes that claim in the same instant both read back the later writer. Documented as "best effort, no stronger than the broker" |
| `host` | `opentag-engine witness` on a third machine: a tiny TCP service holding the lease in memory (epoch persisted in a file), answering `claim`, `renew`, `read`. It is the single arbiter, so claims are atomic | one more machine (a Raspberry Pi is enough) | strong: one arbiter, epoch only grows |
| `none` | peer heartbeat only | nothing | none: a network split gives two actives. Allowed only with `i_accept_split_brain: true`, for sites with a dedicated direct cable between the nodes |

A node that cannot reach the witness (broker down) and can still hear the peer **keeps its role**: the heartbeat is
enough while both are alive and in contact. A node that can reach neither is `isolated` after `lease_ms * 3`. This
means a broker outage does not stop polling while the pair is healthy; and the active node in a broker outage keeps
collecting into its outboxes, which is the point of store and forward. (ADR-0012 said such a node "stays standby"; this
RFC refines it for the case where it was active and still hears its peer.)

## 6. The peer link

One TCP connection per direction pair on `listen` (TLS with the pair secret as a pre-shared key, or HMAC-SHA256 on every
message if TLS is off) plus a UDP heartbeat on the same port so a stuck TCP stream cannot hide a dead peer. Messages:

| Message | Content |
|---|---|
| `hello` | pair, node id, priority, version, project revision, epoch, role |
| `heartbeat` | seq, role, epoch, `ready` (polling cycle completed in the last 3 scans), monotonic uptime |
| `project` | full project plus node-independent files, with revision, from active to standby (§8) |
| `alarms` | alarm state delta (phase 3, §9) |
| `switch` | admin switchover request and answer |

Rules: a message with a wrong HMAC or another pair is dropped and counted. A different major version is refused
(`pair.version_mismatch`) and both nodes say so in `/health`. Clock differences are irrelevant: only monotonic
timers and epochs are compared.

## 7. Takeover and give-back

**Takeover** (active died): standby detects after `takeover_ms`, claims, starts the polling workers, publishes `online`,
bumps the OPC UA `ServiceLevel`. Budget: heartbeat 1 s x 6 = 6 s detection, claim 1 s, workers start and first scan
about 3 s, so about 10 s; the limit is 15 s.

**Give-back** (old active returns): it comes up as `standby` (the lease is held, at a higher epoch, by the other node).
With `give_back: manual` (default) it stays standby until an admin presses *switch over* (audited). With `auto` the
primary, once it has been `ready` for `give_back_after` (default 5 min), asks for a switchover at a quiet moment
(never during a reload and not while an alarm is unacknowledged and shelved timers run; §9).

**Switchover** is a graceful takeover: the active finishes its cycle, closes its PLC connections, sends `switch`, the
standby claims `E+1` and starts. Gap: about one scan.

## 8. What synchronises

| Item | Direction | How | Note |
|---|---|---|---|
| `project.json` and the files next to it | active -> standby | pushed after every config change and on `hello` when revisions differ; checked by revision (`If-Match` semantics) | the standby applies it by the ordinary reload path; if the project does not load, it says so and keeps the old one |
| `node.yaml` | none | each node has its own | host names, secrets, outbox paths, `priority` differ by design |
| user accounts (`users.json`) | none | per node | same reason; [RFC 0005](0005-user-accounts.md), [User accounts](../configuration/users.md#the-file) |
| tag values | none | the standby starts cold | one scan of `stale` after takeover |
| outboxes | none | per node | a backlog on a dead node stays there until it returns, then drains late (§10) |
| alarm state (active, acked, shelved) | active -> standby | phase 3 | before phase 3 an unacknowledged alarm is raised again after takeover |
| logger position | none | the standby does not log | the database gets a gap of at most the takeover time |

A config edit through the UI on the standby is refused (`409`, with the other node's address in the answer); edits go to the
active, so the project cannot fork. Two admins editing during a split are covered by the revision check.

## 9. North interfaces by role

| Interface | active | standby |
|---|---|---|
| MQTT (SubDevice JSON, IoT Gateway JSON) | connects, publishes, `online` retained | publishes no data; the node's own status topic (one per instance) still says the process is up, and an MQTT witness uses a client of its own (as built, R4) |
| Sparkplug B | edge node connects, births | does not connect (a second edge node with the same id would take the first one's session); births after takeover |
| OPC UA server | `ServiceLevel` 200 | `ServiceLevel` 100 (0 while starting or isolated); every tag `BadWaitingForInitialData`; non-transparent redundancy by ServiceLevel, no `ServerUriArray` (as built, R4) |
| Streams, data logger | run | do not run (a log group never writes twice) |
| Alarms | evaluate | do not evaluate; hold the replicated state (phase 3) |
| Writes | accepted | `409 standby` |
| API and UI | full | reads; config edits and writes refused |

Every status and event message carries `pair`, `node`, `epoch`, so a consumer can discard a message from an old epoch.

## 10. Failure analysis

| Case | What happens |
|---|---|
| active process killed | peer silent, witness lease expires, standby claims after `takeover_ms` |
| active host loses power | the same |
| active frozen (SIGSTOP, VM pause) then resumed | its lease expired and the epoch moved on; at its first tick it reads a higher epoch (witness read before the first poll, the check is the first thing the poll loop does after a pause longer than `lease_ms`) and demotes without sending a request |
| network cut between the nodes only | both hear the witness: the lease holder keeps it; the standby does not claim (the witness says the lease is held and renewed). No takeover, a `pair.link_down` event |
| network cut between the active and everything (broker and peer) | the active becomes `isolated` after `lease_ms * 3` and stops polling; the standby claims after `takeover_ms` if it reaches the witness. Both the cut node's outboxes and its PLC connections are quiet |
| network cut isolating the standby | the standby cannot claim without the witness: stays standby or isolated |
| witness down, pair healthy | roles stay (§5) |
| witness down and a node dies | the survivor cannot prove the peer dead, so it does not take over; with `witness.kind: mqtt` this is a documented limit, with `host` the witness is the thing to make reliable. An admin can force the role (`POST /redundancy/force-active`, audited, refuses while the peer answers) |
| both nodes restart at once | the primary claims first |
| the standby's disk full or project broken | it reports `ready: false`; the active does not hand over to it on a switchover request; a takeover by a not-ready standby happens only if there is no other choice |
| backlog on the failed node | stays in its outbox; after its return it drains to the broker or database, late and after newer data. Consumers key on the source timestamp, which the SubDevice and Sparkplug payloads already carry |
| active's PLC connections still open when it is cut off | closed on demotion; a PLC that holds a dead session until its own timeout (Micro800) is the PLC's limit; `takeover_ms` plus the first connect attempts handle it with the existing backoff |

## 11. Tests (acceptance)

Each test uses real processes, the simulators and the testkit's TCP proxy (`opentag-testkit/src/proxy.rs`, which can cut
and delay a link) and checks time with the monotonic clock.

| Id | Scenario | Pass |
|---|---|---|
| R-01 | kill -9 the active | standby is polling within 15 s; the simulator device sees at most one client at any moment (counted by the simulator, with the sampling gap documented) |
| R-02 | SIGSTOP the active for 30 s, then SIGCONT | the standby took over; the old active demotes before it sends a request to the simulator |
| R-03 | cut the peer link only (proxy) | no takeover, `pair.link_down` event, the PLC still sees one client |
| R-04 | cut the active from broker and peer | the active stops polling within `lease_ms * 3`; the standby takes over; never two clients at once |
| R-05 | broker killed with both nodes healthy | roles unchanged, polling uninterrupted, outboxes grow and drain after the broker returns |
| R-06 | witness `host` killed and then the active killed | the standby does not take over by itself; `force-active` works only when the peer is silent |
| R-07 | both nodes started within 100 ms | exactly one active, the primary |
| R-08 | project edited on the active | the standby has the same revision within 5 s; an edit on the standby is refused |
| R-09 | switchover | gap at most 2 scans; the epoch is +1; one audit record |
| R-10 | randomised: kill, stop, cut, delay for 10 minutes | an invariant checker over both nodes' logs and the simulator's connection log: at no time two pollers for longer than `takeover_ms`; epochs only grow; no message with an older epoch after a newer one |
| R-11 | OPC UA client (asyncua) with both endpoints | follows the `ServiceLevel` to the active after takeover |
| R-12 | wrong secret, other pair, other version | refused and counted, no role change |

R-10 is the test that matters; the others each pin one case of §10.

## 12. Observability

- `GET /api/v1/redundancy`: role, epoch, peer state (`up`, `silent_for_ms`, `version`), witness state, `ready`, last
  takeover (time, reason), `give_back`.
- `/health` gains `role`, `epoch`, `pair_ok`; `status: degraded` while the peer is down or the witness is unreachable.
- Prometheus: `redundancy_role{role}`, `redundancy_epoch`, `redundancy_takeovers_total{reason}`,
  `redundancy_peer_rtt_ms`, `redundancy_heartbeats_missed_total`, `redundancy_split_demotions_total`.
- System tags `_System/Redundancy/Role`, `Epoch`, `PeerUp`.
- Events: `pair.takeover`, `pair.demoted`, `pair.isolated`, `pair.link_down`, `pair.link_up`, `pair.version_mismatch`,
  `pair.switchover`, each with the reason.
- UI: a banner with the role, the peer's state and a *switch over* button for admins.

## 13. Phases

| Phase | Content | Done when |
|---|---|---|
| R1 | `redundancy:` config and `check`; peer link (heartbeat, HMAC); roles; gating of polling, publishing, logger, streams, alarms and writes by role; `/api/v1/redundancy`, health, metrics | R-01, R-07, R-12 with `witness: none`, and a split that heals (the higher epoch wins) |
| R2 | the witness: broker lease and `opentag-engine witness`; claim, fencing, `isolated`; give-back and switchover | R-02, R-03, R-04 to R-06, R-09, R-10 |
| R3 | project synchronisation and the standby's read-only config API | R-08 |
| R4 | OPC UA `ServiceLevel` and `ServerUriArray`; Sparkplug and MQTT role behaviour; the UI banner | R-11 |
| R5 | alarm state replication | an alarm acknowledged on the active is still acknowledged after takeover |

R1 and R2 are the safety-critical part and ship together as "redundancy (beta)". R3 to R5 follow.

## 14. Decisions of the owner

| # | Question | Decision |
|---|---|---|
| 1 | Witness default | **`mqtt` is the default; the `host` witness is recommended** (and documented as the setup for sites where two pollers would hurt, for example Micro800) |
| 2 | `witness: none` | **Allowed**, with `i_accept_split_brain: true`, for a pair on a direct cable |
| 3 | Give-back | **Manual by default**; `give_back: auto` is available |
| 4 | A standby that is not ready when the active dies | **Takes over anyway** and alarms loudly (`pair.takeover` with the reason, `/health` degraded); a planned switchover still refuses a not-ready target |
| 5 | Alarm state on takeover | **Accepted for the first release**: unacknowledged alarms are raised again until R5 |
| 6 | Peer link security | **Pre-shared secret with HMAC**; mutual TLS with certificates in a later phase (built for the TCP connection: D-807) |
| 7 | Licence of the witness | The same binary and licence; no separate product |

Consequence for the phases: with `witness: none` the peer link is the only evidence, so R-03 (a cut of the peer link
alone causes no takeover) needs a witness and moves from R1 to R2. R1 tests the behaviour of a pair **without** a witness,
including how a split heals (§4: the higher epoch wins, the primary on a tie).

## 15. Risks

- **A subtle split brain** in the broker lease. Mitigation: R-10 as a gate, `host` witness as the documented
  recommendation, `redundancy_split_demotions_total` to make near misses visible.
- **Takeover slower than 15 s** on a PLC that holds sessions (Micro800). Mitigation: close connections on demotion;
  measure in the field check; the PLC's session timeout is documented per driver.
- **Config drift** between the nodes' `node.yaml`. Mitigation: `opentag check --peer` compares the node-independent
  parts of both sides and reports differences (listen ports, device paths, outbox paths).
- **Complexity** reaching into every north module. Mitigation: one `RoleGate` the supervisor and the poller consult,
  so a module asks "may I run?" and nothing else (the same shape as the write gates of RFC 0002).
