# 4. Scale and reliability

## 4.1 Load model

Polling is **latency-bound per channel**, not CPU-bound. With one request on the wire per
channel (KEPServerEX semantics, D-015):

```
cycle_time(device) ≈ Σ over blocks (RTT + device processing) × attempts
feasible  ⇔  cycle_time ≤ scan rate          (else overruns, counted in poll_overrun_total)
channel capacity ≈ 1 / (RTT + processing)    requests/s   (≈ 16 req/s at 60 ms RTT)
```

`opentag-engine check` computes this per device with `check.est_rtt_ms`.

### Reference project (real KEPServerEX export, kept private; numbers from `docs/decisions.md`)
| Driver | Devices | Planned blocks / requests | Note |
|---|---|---|---|
| Modbus TCP | 29 | 268 blocks | 32-register blocks from the KEPServerEX device setting (D-005) |
| AB Logix / Micro800 | 69 (66 Micro800) | 6,727 requests per pass unbatched, ~511 batched | Micro800 batching is the single biggest lever (D-008, D-025) |
| AB PCCC | 30 (10,320 tags) | 694 blocks → ~691 req/s at 1 s | ~23 blocks/device × 60 ms ≈ 1.4 s per cycle: these devices overrun a 1 s scan over the VPN, as they do under KEPServerEX |
| All | 144 publishing devices | ~15 MQTT msg/s at a 10 s interval (D-016) | ~30 KB/s north |

### Target node (NFR-1)
2,000 devices × 125 tags = 250,000 tags at 1 s; ~25 tags per request on average. The table is the estimate the design started
from; what has been measured since is below and in [the stress test](../stress-test.md) (250,000 tags at 1 s hold; about 2 KB of
RAM per tag for the whole process).

| Quantity | Estimate | Basis |
|---|---|---|
| Wire requests | ~10,000 req/s total, ~5 req/s per channel | 250k tags / 25 per request; one device per channel |
| Channel busy time | ~0.3 s per second at 60 ms RTT | feasible, 3× headroom |
| CPU, south | ~0.3 core | ~20 µs per request (syscalls, framing), ~0.5 µs per tag (decode, scale, store) |
| CPU, north MQTT | < 0.1 core | 2,000 devices / 10 s = 200 msg/s, ~4 KB each |
| CPU, OPC UA server | ~1 core | 250k monitored items sampled from the store at 1 s; notifications only on change |
| Memory, tag store | ~17 MB (measured, #41) | 64 B per `TagValue` (two timestamps), 68 B per tag with the slot |
| Memory, definitions + plans | ~50 MB | ~200 B per tag; of which the store's names and name index measure 102 B per tag (#41) |
| Memory, OPC UA address space | 150–500 MB | ~0.6–2 KB per node depending on the stack: **the dominant cost**; measured below |
| MQTT bandwidth | ~800 KB/s (~6.4 Mbit/s) | ~30 B per tag in SubDevice JSON |

### Measured: tag store and change-event bus (#41)

`cargo bench -p opentag-core --bench store_load` (paced scenario) and `--bench store`
(Criterion), on a 4 vCPU x86-64 cloud VM (Xeon @ 2.1 GHz), tokio runtime with 4 worker
threads, 10 s per scenario. There are no ARM64 figures for NFR-2 yet.

**Load:** 250,000 tags on 2,000 devices (125 tags each); 250,000 tag updates/s from 8 writer
tasks, each owning 250 devices; one write = one 25-tag block (10,000 writes/s); every value
changes on every write. Subscribers count the changes they receive; the slow one sleeps 1 ms
after every batch (so it can take ~1,000 of the 10,000 batches/s) and resynchronises from
snapshots of all 2,000 devices when it lags.

| Scenario | Updates/s achieved | Write p50 | Write p99 | Write p99.9 | Process CPU | Subscribers |
|---|---|---|---|---|---|---|
| No subscribers | 250,000 | 1.4 µs | 3.4 µs | 20–25 µs | 0.07 core | — |
| 4 fast | 250,000 | 2.3 µs | 11.8–14.0 µs | 35–40 µs | 0.11 core | none lagged |
| 3 fast + 1 slow | 250,000 | 2.7 µs | 14.2–14.6 µs | 36–38 µs | 0.13 core | fast: none lagged; slow: 23 resyncs, 94.5k of 100k batches skipped |

Ranges are two runs. **The slow subscriber does not move the writer's p99** beyond
run-to-run noise (11.8–14.0 µs with 4 fast subscribers, 14.2–14.6 µs with 3 fast + 1 slow);
the fast subscribers never lag. The step from no subscribers to some (3.4 → ~13 µs p99) is the
cost of waking parked subscriber tasks inside `send`, which does not depend on subscriber
speed. Maxima (1.5–6 ms) are OS scheduling preemptions on a shared VM and occur in every
scenario. Before the receiver jumped to the newest batch on `Lagged` (tokio resumes at the
oldest slot, which the next send overwrites), the slow subscriber resynchronised 150 times
a second and pushed p99 to 32 µs (D-066).

| Criterion micro-benchmark (mean) | 25 tags | 125 tags |
|---|---|---|
| `update_indexed`, no subscriber | 0.34 µs | 1.56 µs |
| `update` by name, no subscriber | 1.05 µs | 4.2 µs |
| `update_indexed`, 4 subscribers that never read (every send overwrites a batch) | 1.08 µs | 4.3 µs |
| `update_indexed`, 4 live subscribers, one slow (back-to-back writes) | 2.9 µs | 7.5 µs |
| `snapshot` of a device | — | 2.6 µs |
| `get` of one tag | 71 ns | — |

**Memory per tag** (RSS deltas, float values): values 68 B (`TagValue` is 64 B: value 32,
two timestamps 12 each, quality), names and name index 102 B (each name allocated once,
shared by the layout and the index). The bus keeps only batches some subscriber has not read
yet: at most `capacity` × batch size, 4,096 × ~1.9 KB ≈ 7.6 MB for 25-tag batches, reached
only by a subscriber a full ring behind.

### Measured: the OPC UA server at 100,000 tags (D-580)

`cargo test --release -p opentag-north-opcua --test scale -- --ignored --nocapture` (same VM class as above, 4 vCPU Xeon @ 2.3
GHz, rustc 1.97.0, 2026-12-16; the async-opcua client in the same process). 100,000 tags in 100 devices, 111,105 nodes:

| | Measured |
|---|---|
| Address space built; all values served | about 0.4 s; about 0.5 s |
| Memory of the address space | **1.92 KB per node** (+209 MB over the 69 MB tag store, 278 MB in all); the estimate above was 0.6 to 2 KB |
| Browse of every node, 50 references a page with continuation points | 0.36 to 0.56 s |
| Read of 10,000 nodes in one request | 13 to 18 ms |
| 100,000 monitored items, every tag changing every 2 s | 58,300 notifications/s; p99 latency 1.1 to 1.3 s on a 1 s interval; 0.27 to 0.30 cores of the process (client, server and writer together) |

The CPU row is lower than the "about 1 core" estimate for 250,000 monitored items sampled at 1 s in the target-node table; the test
does not reach 250,000 tags. Details, the one slow case and what the test does not show: `docs/northbound/opcua-server/gaps.md`.

### Store-and-forward sizing
```
outage covered = max_bytes / (msg/s × avg message bytes)
```
- Reference project: 2 GiB / (15 msg/s × 2 KB) ≈ 19 h.
- Target node: 2 GiB / (200 msg/s × 4 KB) ≈ 45 min. Size `max_bytes` per site for the
  longest WAN outage expected; the UI shows "outage covered" from the live rates.
- The drain after recovery sends in order, at most `mqtt.max_inflight` (64) messages ahead of the acknowledgements, so its rate
  is at most `max_inflight` / round trip time (D-620). At least 3,000 msg/s were measured against Mosquitto on the same machine;
  at that rate a 45-minute backlog (540,000 messages) drains in about 3 min while new data keeps flowing.
- SQLite in WAL with `synchronous=NORMAL` does not fsync per commit, so a commit is cheap. `saf.sync: full` flushes each batch.

## 4.2 Scaling

1. **Vertical first.** One async process; channels are tasks; no shared lock on the hot path
   (single writer per device, ADR-0005). The target is 250k tags on 4 cores.
2. **Partition by channel across nodes.** A site too big for one node runs several nodes,
   each owning disjoint channels (`opentag-engine run --site …`, repeatable, polls only the named
   channels). The desktop app keeps a profile of each node and shows its health; splitting one project over
   nodes is not built. No cluster consensus: nodes are independent, which keeps failure domains small.
3. **Fan-out at the broker, not in OpenTag.** Many consumers subscribe to the MQTT broker;
   OpenTag publishes once.
4. **Bound north servers.** OPC UA: `max_sessions`, `max_monitored_items`, minimum
   sampling/publishing intervals; device reads served from cache (03 §3.5).
5. **Per-channel concurrency** (opt-in, not built) for protocols with transaction ids (Modbus TCP,
   OPC UA, S7 with multiple PDUs) when a site has many devices behind one gateway.

## 4.3 Failover and redundancy

Single node: the service manager restarts a crashed engine after 5 s: systemd with `Restart=on-failure` and no start limit
([`deploy/opentagd.service`](../../deploy/opentagd.service)), on Windows the recovery actions of the service. The outbox and the
project survive; after a restart every tag is `stale` until its first good read; the north status topics show `offline` (LWT)
during the gap.

Redundant pair ([ADR-0012](../adr/0012-redundancy-warm-standby.md), [RFC 0003](../rfc/0003-redundancy.md), how to set it up:
[Redundancy](../configuration/redundancy.md)): active/warm-standby with a lease that carries an epoch, a heartbeat between the nodes
(`heartbeat_ms`, 1 s) and a witness against split brain. The standby never polls (Micro800s and many PLCs allow very few
connections). A takeover takes about `takeover_ms` (6 s) plus one scan. OPC UA: both servers run and `ServiceLevel` says which node
is active; there is no `ServerUriArray`, so a client needs both endpoints. MQTT/Sparkplug: one publisher at a time, the outbox is
not shared (each node publishes what it polled).

Media-level redundancy (alternate hosts or routes for one device) is not built.

## 4.4 Failure modes

| Failure | Detection | Behaviour | Visible as |
|---|---|---|---|
| PLC off / unreachable | connect fails | backoff 1 → 60 s; demotion | `device_state`, status topic `offline`, `_Error` |
| PLC slow or silent after TCP accept | timeouts | retries, then demotion; slows its channel (known limit) | `poll_requests_total{result="timeout"}` |
| PLC rejects addresses | exception / status codes | block disabled until reload | `bad_config` tags, the reason in the device's status |
| VPN / WAN down (north side) | publish fails | outbox fills; ordered drain on recovery | `saf_queue_messages`, `north_backlog_age_seconds` |
| Broker restart | link drops | reconnect, re-drain; QoS 1 duplicates possible | `mqtt_connected` in `/health` |
| Outbox at its size cap | `saf.max_bytes` | drop oldest, count | `saf_dropped_total` |
| Disk nearly full | free space below `saf.min_free_bytes` | the queue stops growing: drop oldest, or refuse the new message (`saf.disk_policy`) | `saf_dropped_disk_total`, `saf_disk_free_bytes` |
| Outbox file cannot be opened or written | write error | messages wait in memory (at most `saf.memory_max_messages`), the file is tried again | `saf_dropped_memory_total`, `GET /api/v1/outboxes` |
| Engine crash | service manager | restart after 5 s | LWT, the service manager's log |
| Bad config pushed | validation | rejected, old config kept | API `400`, event log |
| The task of a north agent ends by an error or a panic | supervisor of the agents | started again after 5 s, doubling to 60 s | `/health` is `degraded` and names it |
| North consumer too slow | bus lag | resync from snapshot | `north_lagged_total` |
| OPC UA client flood | limits | refuse sessions/items beyond limits | `opcua_refused_total` |
| Clock jump | monotonic scheduling | timestamps follow wall clock; schedules unaffected | — |
| Memory growth | the platform (the engine exports no process metrics) | a limit and restart policy of the service manager or container | — |
| Active node of a pair fails | heartbeat + witness | standby takes over after about `takeover_ms` plus one scan | `/health`, `/api/v1/redundancy`, `ServiceLevel` |

## 4.5 Monitoring

- **Metrics** (Prometheus, `GET /metrics`):
    - polling: `poll_requests_total{device,result}`, `poll_cycle_seconds`, `poll_overrun_total`, `poll_failed_reads_total`,
      `device_state`, `driver_panics_total`; values pushed by devices: `push_updates_total`, `push_overflow_total`,
      `push_subscribed_tags`
    - MQTT: `mqtt_published_total`, `mqtt_inflight`, `mqtt_ack_seconds`, `mqtt_resent_total`, `saf_queue_messages`,
      `saf_dropped_total`
    - the program: `engine_worker_threads`, `engine_runtime_threads`
    - per north agent: `north_backlog_messages`, `north_backlog_bytes`, `north_backlog_age_seconds`, `north_dropped_total`,
      `north_lagged_total`; per stream: `stream_state`, `stream_count`, `stream_lag_seconds`, `stream_outbox_messages`
    - OPC UA server: `opcua_sessions`, `opcua_monitored_items`, `opcua_refused_total`, `opcua_auth_failures_total`
- **Health:** `/health` for people, `/health/live` and `/health/ready` for container orchestration (ready = started, and every
  device has finished its first scan or failed; a standby is ready at once).
- **System tags** (FR-10): the same numbers as tags, so SCADA can alarm on them without
  Prometheus.
- **Logs:** structured (`tracing`), state changes at INFO only, one `device.stats`
  line per device every 5 min (D-023), DEBUG logs every request.
- **Event log:** the last 5,000 log lines in memory, shown in the UI (`GET /api/v1/events`; KEPServerEX event log). The lines
  themselves go to the log of the platform.
- **Alert rules:** none are shipped. Worth one: a device demoted for more than 10 min (`device_state` = 2), an outbox older than
  5 min, an outbox that drops, overruns that rise, an engine that restarts.
