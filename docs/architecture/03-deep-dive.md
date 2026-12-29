# 3. Deep dive

This file describes the engine as it is built, from its first design in [RFC 0001](../rfc/0001-rust-engine.md). Where a
thing is a plan, the text says so. Paths are from the root of the repository.

## 3.1 Data model

### Identity and naming
| Concept | In the configuration | In memory | External (north, UI, API) |
|---|---|---|---|
| Channel | `Channel.name` | the same name | `Channel` |
| Device | `Device.id = "<channel>/<device>"` | `DeviceId(u32)` | `Channel.Device` |
| Tag | `Tag.name` (group path dot-joined, e.g. `LTI002.Pv`) | `TagIndex` (`u32`): dense device-local index into the device's slot (#41) | `Channel.Device.Group.Tag` |
| OPC UA node | — | — | `ns=<idx>;s=Channel.Device.Group.Tag` (KEPServerEX uses the same string form, so SCADA tag references survive the migration; ADR-0009) |
| MQTT topic | — | — | `opentag/<slug(channel)>/<slug(device)>/data` (D-012; `opentag` is `mqtt.topic_prefix`, D-028) |

Internal integer ids mean nothing outside the process: a `DeviceId` is stable for the life of the tag store, a `TagIndex`
only while the device keeps its tags. Nothing persistent or external may store them; external interfaces always use
the dotted path.

### Tag definition (config)
`Tag(name, address, dtype, scan_ms, scale, enabled, description, write, array)`
(`engine/crates/opentag-core/src/config/models.rs`). `array` is the shape of an array tag, `[n]` or `[rows, cols]` (D-471); an
address suffix can give it too (`400001[4]`). `write` is the write grant of [RFC 0002](../rfc/0002-write-safety.md); absent means
read-only. The name holds the group path, dot-joined; what a group itself says (description, `enabled`, `scan_ms`) is in the
`groups` of the device (`TagGroup`, D-511, D-512). Alarms and log groups name the tag, not the other way round.

### Tag value (runtime)
```
TagValue {
  value:      Option<Value>    // Bool | Int(i64) | UInt(u64) | Float(f64) | Str | List(Value[]); None = never read good
  quality:    Quality          // good | bad_comm | bad_config | bad_decode | stale  (ADR-0006)
  source_ts:  Option<UtcTime>  // when the reply arrived, or the device's own timestamp when the protocol has one
  server_ts:  Option<UtcTime>  // when the store last accepted a write for the tag (None = never written)
}
```
Narrower integers and floats are carried in the wide variants; the dtype of the tag says what they are. `server_ts` is set by
the store on every write it accepts (good, bad, or expired to stale). The OPC UA server sends it; it is not part of the
admin API's JSON or of the SubDevice payload.
The rules of the store: a good value replaces value, quality and `source_ts`; any other quality keeps the last value and the
last good `source_ts` and changes only the quality; never-read tags are `(None, stale, None)`. Published numbers and texts
have one exact form (`opentag_core::pyfmt`), which the vectors in `tests/conformance/` pin.

## 3.2 Tag store and change-event bus
([ADR-0005](../adr/0005-north-plugins-tag-store-event-bus.md))

As built in `engine/crates/opentag-core/src/store.rs` (#41; deviations in D-066):

- **Layout.** One `DeviceSlot` per device: a contiguous `Vec<TagValue>` indexed by the
  device-local `TagIndex` (enabled tags in config order, `TagLayout`), a monotonic
  `version: u64`, `last_good`. Slots live in a `Vec` indexed by `DeviceId`; a device keeps
  its id for the life of the process. Measured: 68 B per tag for the values, 102 B per tag
  for the names and name index (04 §4.1).
- **Writers.** Exactly one writer per device: its channel worker (or, for virtual devices,
  the task that owns them: derived tags, system tags). `TagStore::register(device)` returns the device's only
  valid `DeviceWriter`; registering it again (reload) makes earlier writers stale, so a
  worker that is still stopping cannot write over its successor. A write
  (`update`/`update_indexed`/`expire`) is one batch under a short per-device
  `std::sync::Mutex`; no global lock is on the write path. The channel worker writes once
  per cycle (all blocks of the rate group) and, for a device whose driver delivers values
  between scans, once for each run of pushed values in which no tag occurs twice (§3.3 push
  drivers, D-460).
- **Readers.** `get(device, tag)`, `snapshot(device)`; a snapshot is a copy taken under the
  device lock (125 tags: 2.6 µs). The guard is not `Send`, so no task can hold it across an
  await. North plugins get a read-only `TagStoreReader`.
- **Events.** After each write the writer publishes `Arc<ChangeBatch { device, layout,
  version, full, changes: [(TagIndex, TagValue)] }>` on a bounded `tokio::sync::broadcast`
  channel (default 4,096 batches) while it still holds the device lock, so one device's
  batches are on the bus in version order. `changes` holds the tags whose value, quality or
  `source_ts` changed, with their stored values; a write that changed nothing publishes
  nothing. `register` publishes the whole device (`full: true`) when its tags are new or
  changed. `send` never waits: writer methods are plain functions.
- **Lag.** A subscriber that falls more than the capacity behind receives `Lagged(n)`; its
  receiver jumps to the newest batch, and the subscriber resynchronises from `snapshot()`
  of the devices it serves, then ignores batches whose `version` is not newer than the
  snapshot's: conflation to the latest value, bounded memory (only unread batches are kept),
  and the scan loop never blocks. Skipped batches are counted in
  `north_lagged_total{agent}`; a `north.lagged` warning is logged at most every 10 s per
  subscriber.
- **Lossless consumers** (MQTT agents in interval/on-change mode, Sparkplug, data logger)
  turn events into outbox rows as fast as they arrive; the outbox, not the bus, absorbs
  downstream outages. If such a consumer still lags (CPU starvation), it logs a
  `north.lagged` event, increments `north_lagged_total` and resynchronises; that is the
  only path on which intermediate changes can be skipped, and it is observable.
- **The MQTT publisher** uses the bus only as its wake-up signal and compares snapshots with what it last published, so what
  it sends does not depend on how the changes were batched.

## 3.3 Driver contract

The trait `Driver` in `engine/crates/opentag-core/src/driver.rs` (abridged; the comments there are the contract):

```rust
#[async_trait]
pub trait Driver: Send {
    fn name(&self) -> &'static str;
    /// Pure: parse addresses, merge tags into wire blocks. No I/O.
    fn plan(&self, tags: &[&Tag]) -> Plan;                        // Plan { blocks, invalid: tag -> reason }
    fn connected(&self) -> bool { false }
    fn reports_connection(&self) -> bool { false }                // is `connected()` meaningful?
    fn stale_by_read_time(&self) -> bool { false }                // `source_ts` may be the device's own time of change
    fn connect_timeout(&self) -> Option<Duration> { None }        // e.g. Logix tag-list upload
    async fn connect(&mut self) -> Result<(), DriverError>;       // ONE attempt
    async fn close(&mut self) {}                                  // idempotent, never fails
    async fn read(&mut self, block: &dyn Block) -> ReadResult;    // ONE attempt; every tag of the block, any quality
    fn supports_batch(&self) -> bool { false }                    // `read_many` packs several blocks into one request
    async fn read_many(&mut self, blocks: &[&dyn Block]) -> Vec<ReadResult>;    // default: one `read` per block
    fn pushes(&self) -> bool { false }                            // unsolicited values without subscribed blocks
    async fn subscribe(&mut self, request: &SubscribeRequest, sink: PushSink)   // after every connect; default: nothing
        -> Result<Subscribed, DriverError>;                       // Subscribed { refused, keepalive, service_in }
    async fn service(&mut self) -> Result<Option<Duration>, DriverError>;       // wire work of a live subscription
    async fn browse(&mut self, request: &BrowseRequest) -> Result<BrowseResult, DriverError>;    // default: NotImplemented
    async fn identity(&mut self) -> Map<String, Json>;            // empty when the device reports none
    #[cfg(feature = "writes")]
    fn as_writer(&mut self) -> Option<&mut dyn Writer> { None }   // RFC 0002; None = the driver cannot write
}
pub trait Block { /* tags, describe, wire_requests, as_any */ fn subscribed(&self) -> bool { false } }
pub enum DriverError { Comm(String), ConnectionLost(String), BlockConfig(String), NotImplemented(String), Other(String) }
```

- Per-tag outcomes are expressed as the returned `TagValue`'s quality (`good`, `bad_decode`,
  and, where a protocol reports per-item errors such as Logix CIP status, `bad_config` or
  `bad_comm`).
- **`browse()`** (automatic tag generation) lists the address space of the device one node at a time: read and list
  services only, on a connected driver. `ab_logix` answers from the tag list uploaded at connect, without a request. The
  default says the protocol has no browse service; `modbus_tcp`, `modbus_rtu` and `s7` override it with the reason.
- **Crates:** each driver is a crate of its own, `engine/drivers/<name>`, behind a cargo feature `driver-<name>` (#67). How to
  add one: [CONTRIBUTING.md](../../CONTRIBUTING.md#how-to-add-a-driver).
- There is **no write method** on the trait, and a test keeps it so. A driver that can write hands out a separate `Writer`
  through `as_writer`, which exists only with the cargo feature `writes`; what it may send is a `WriteFrame`, and only the
  write pipeline can build one ([RFC 0002](../rfc/0002-write-safety.md), [threat model](../plan/writes-threat-model.md)).
- **Push drivers** (OPC UA client subscriptions, BACnet COV, DNP3 unsolicited responses, ADS notifications, SNMP traps;
  D-460; users: `snmp` with `traps: true`, D-500, `ads` with `update_mode: subscribe`, D-497, `opcua_client` with
  `update_mode: subscribe`, D-461, `bacnet_ip` for `COV` tags, D-493, and `dnp3` with `update_mode: subscribe`, D-495):
  the plan marks the blocks a driver will have delivered by subscription (`Block::subscribed`, pure, so `check` shows them
  without a connection). After every successful connect the worker calls `subscribe(request, sink)` under the channel's
  wire lock; the driver then hands values to the `PushSink` from its own task whenever the device sends them. They wait in
  a bounded per-device queue (four values per tag, at least 1,024 and above 65,536 one per tag; when it is full the newest
  value of every tag is kept and older ones are dropped and counted in `push_overflow_total{device}`), and a pump task
  writes them through the same code as a polled value (scaling, quality, `source_ts`), each value of a tag as a store
  update of its own, in order. The pump holds neither the device's state lock nor the wire lock, so a scan and a push
  never wait for each other; the wire rule (one request of the engine on the channel at a time) covers `subscribe` like
  `connect` and `read`, not the receiving. Subscribed blocks are not polled; tags the device refuses are planned again and
  polled at their rate. A subscribed tag is not stale while its subscription shows signs of life within the keep-alive the
  driver named; a subscription that is silent, reported lost or whose connection closed is dropped, the worker connects
  and subscribes again, and if that fails the tags go `bad_comm` like polled ones. The worker still owns connection state,
  reconnect and backoff, health and demotion. Subscribing is a read-side service.
- **Sync libraries:** libplctag, the one C library a driver uses (`ab_pccc_eip`), is called in `spawn_blocking`; every other
  driver does its own async I/O.
- **Registration.** The compiled-in drivers are listed in `DRIVERS` of `engine/crates/opentag-drivers/src/lib.rs`. No dynamic
  loading of Rust code (Rust has no stable ABI).
- **Out-of-process drivers** do not exist. A gRPC plugin host ([ADR-0004](../adr/0004-driver-contract-and-plugin-model.md))
  ran the drivers of the former Python engine and was removed with it (D-170); a device that still says `plugin:` is refused at
  load.

## 3.4 Error and retry handling

| Condition | Raised as | Worker action | Tag quality |
|---|---|---|---|
| Address cannot be used (parse, type, size) | `Plan.invalid` (config time) | never sent | `bad_config` once |
| Device permanently rejects the block (Modbus 01/02/03, PCCC STS 0x10, CIP 0x04/0x05) | `DriverError::BlockConfig` | block disabled until reload; cycle *neutral* | `bad_config` |
| One attempt failed (timeout, transient device error) | `DriverError::Comm` | retry up to `retries`; a closed socket is reopened once inside the same budget | `bad_comm` after the last retry |
| Connection gone (refused, reset, peer close) | `DriverError::ConnectionLost` | close; reconnect with backoff 1 s → 60 s, reset on success | `bad_comm` |
| Value undecodable | the `TagValue` the driver returns | none | `bad_decode` for that tag only |
| No good read within 3 × effective rate | stale tick | none | `stale` |
| `demote_after` consecutive failed cycles | — | device demoted for `demote_for_ms`, then one probe | unchanged |
| Driver call exceeds its safety net (`timeout × 1.25 + 0.1 s` × wire requests) | treated as `Comm` | connection closed | `bad_comm` |
| The loop of a device panics | caught at the device task boundary | device loop resumes after 1 s, `device.loop_error` event logged, `driver_panics_total{device}` (#66) | `bad_comm` until recovered |
| The task of a north agent ends by an error or a panic | the supervisor of the agents | started again after 5 s, doubling to 60 s; `/health` is `degraded` and names it | — |
| Broker / database / north peer down | north agent | outbox keeps rows, link retries with backoff | — |
| Outbox full (`max_bytes`) | outbox | drop oldest, `saf_dropped_total` | — |
| Disk nearly full (`min_free_bytes`) | outbox | drop oldest or refuse the new message (`disk_policy`) | — |
| Outbox file cannot be opened or written | outbox | messages wait in memory (`memory_max_messages`), the file is tried again | — |
| Invalid config on reload | loader | reload rejected, old config keeps running | — |
| Clock jump | — | schedules use the monotonic clock; timestamps use UTC wall time | — |

Known limit (D-015, same as KEPServerEX): a device that accepts TCP but never answers slows
the other devices on its channel until it is demoted. Sites with one device per channel are
not affected; for the others an opt-in concurrency per channel (FR-3) would help, which is not built.

## 3.5 North plugin contract

```rust
#[async_trait]
pub trait NorthPlugin: Send {
    fn kind(&self) -> &'static str;                                // "mqtt", "sparkplug", "opcua", ...
    async fn run(self: Box<Self>, ctx: NorthContext) -> Result<(), NorthError>;   // until ctx.shutdown
}
pub struct NorthContext {
    pub agent: String,                       // agent name: north_lagged_total{agent}, logs
    pub store: TagStoreReader,               // get / snapshot / address-space browse
    pub events: ChangeReceiver,              // bounded broadcast; Lagged(n) => resync
    pub outbox: Option<Outbox>,              // present when the agent's config says durable
    pub status: DeviceStatusReader,          // health per device for status topics / system tags
    pub shutdown: CancellationToken,
}
```

In `engine/crates/opentag-north/src/plugin.rs` (#41): `NorthContext::new(agent,
store, status)` subscribes to the bus (start from snapshots taken after it);
`plugin::spawn(plugin, ctx)` runs a plugin on its own task and `NorthHandle::stop(grace)`
cancels `shutdown`, then aborts after the grace period. How a plugin is built from the project, when it is started again on a
reload, whether it runs on the standby of a pair and what it shows of itself is the trait `NorthAgent` in
`engine/crates/opentag-engine/src/runtime/agent.rs`, one implementation per agent. What the servers for SCADA clients have in
common is the trait `Server` in `engine/crates/opentag-north/src/server.rs`.

- **Caching and device reads.** Every north read is served from the tag store (KEPServerEX "initial updates from cache"),
  also an OPC UA `Read` with `maxAge = 0`. This protects PLCs with few connections from SCADA clients. A read of the device on
  demand is `POST /api/v1/devices/{id}/read-once`, for an admin.
- **Dynamic tags** (TAG-13, D-650): an OPC UA client may ask for an address that is no tag of the project. The channel worker
  polls it at the scan rate of the device while a client uses it (`engine/crates/opentag-core/src/dynamic.rs`).
- **Client-driven scan rate** (FR-3) is not built: a tag is polled at its own rate, whatever sampling interval a client asks for.
- **Address space** for servers is generated from the registry: folders for channels,
  devices and groups; variables for tags with `DataType`, `AccessLevel = CurrentRead`, `Description`, and
  `EURange` and `EngineeringUnits` for scaled tags; `_System`/`_Statistics` virtual devices.

<a id="36-configuration-api-contract-for-the-web-ui-pr-and-both-engines"></a><!-- ADR-0010 links here -->
## 3.6 Configuration API

The contract is [`api/openapi.json`](../../api/openapi.json), edited by hand with the code and drift-tested; the guide is
[API reference](../api/index.md). The rules behind it (D-039 to D-044):

- Resources under `/api/v1`: `channels`, `devices` with their `tags` and `groups`, `streams`, `derived`, `alarms/definitions`,
  `logger/groups`, and `project` (the whole document, `status`, `pending`, `schema`, `revisions`, `validate`, and the staged
  `import` of a KEPServerEX project with `/{id}/apply`, D-087, D-412).
- Reads return the resource plus `revision`, with an `ETag`; writes require `If-Match: <revision>` and fail with `428` without it
  and with `412` on a conflict (optimistic concurrency: two people editing never silently overwrite each other).
- Every write is checked with the same models and rules as the loader, persisted atomically and appended to the audit log
  (who, when, the fields before and after). It changes the files only; `POST /api/v1/reload` applies it with the diff-based
  reload (only changed channels restart). An import can do both in one request (`?apply=true`).
- What no route can do: change `node.yaml` (except the first login and the limits of the OPC UA server), or add, change or
  drop a write grant (a grant goes only with the tag or the device that is deleted).
- Live data: `GET /api/v1/devices/{id}/values`, and the WebSocket `GET /api/v1/ws` (D-067: subscribe to devices or tags, a snapshot,
  then changes conflated to one message per device per 250 ms), the Quick Client feed.
- Auth ([RFC 0005](../rfc/0005-user-accounts.md)): user accounts with a role, `viewer`, `operator` or `admin`. `POST /api/v1/login` gives a session
  for the header `X-OpenTag-Session`; scripts send HTTP Basic. Open without either: `/health`, `/health/live`,
  `/health/ready`, `/metrics` and what the login page needs (`engine/crates/opentag-api/src/paths.rs`).
- The web UI (`/ui/`, [ADR-0010](../adr/0010-one-ui-web-and-tauri.md)) uses only these routes.

## 3.7 Security

| Surface | Mechanism |
|---|---|
| Admin/config API | User accounts with the roles viewer / operator / admin, passwords as argon2id hashes in `users.json`, wrong passwords have to wait; without an account it answers this machine only and changes nothing but the first login; no HTTPS, by decision (D-744): a plant network or a VPN, or TLS by a reverse proxy |
| OPC UA server | Security policies None (the default, on loopback only unless `allow_insecure_remote`), Basic256Sha256, Aes128_Sha256_RsaOaep, Aes256_Sha256_RsaPss; anonymous off by default; username/password and X.509 user tokens; trust list managed from the UI and the API |
| MQTT/Sparkplug | TLS with CA file, username + password from env; no client certificates |
| Modbus/DNP3/IEC 104 servers | Off by default, on loopback unless `allow_remote`, `allowed_clients` by IP address; IEC 104 with TLS and certificates on both sides if wanted (IEC 62351-3); no DNP3 Secure Authentication |
| Secrets | Env vars or files named in config; never logged, never answered by the API |
| Audit | Every config change, first login, alarm acknowledgement, outbox, stream and certificate action, and every request for a PLC write; a hash chain shows an edited or removed line. A PLC write that the pipeline refuses is in the audit too; every sign-in and every change of an account too. Refused sign-ins, requests refused for the role, and refused configuration changes, are only in the log |
| Supply chain | Licence and advisory gate (`cargo-deny`), pinned lockfiles, no telemetry |
