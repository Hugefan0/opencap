# OPC UA server: where it stands against KEPServerEX (IF-06 to IF-09)

Written honestly, from the code and its tests (`engine/north/opcua/`), after the work of D-395 to D-402, D-580 to D-582 and D-600. The server is built on
async-opcua 0.19 (MPL-2.0, already a dependency); no other stack was considered (D-396).

## Done

| Row | What | How it is checked |
|---|---|---|
| IF-08 (#50) | Session, subscription, monitored-item and queue limits: configurable (11 keys), enforced with the OPC UA status codes, revised where the specification says revise, shown in status, metrics, the project config schema and on the settings page. | `engine/north/opcua/tests/limits.rs` (session n+1, subscription n+1, items over the server-wide cap, revised intervals and queue sizes, unknown nodes), `many_items.rs` (3000 items sampled at 100 ms), `tests/ui/opcua_server.js`, config conformance vectors. |
| IF-07 | Policies None (only when listed), Basic256Sha256 and the Aes policies the stack offers; anonymous and user name toggles; credentials from environment variables; a client certificate must be trusted; the trust list is managed from the API and the page. | `tests/security.rs` (a trusted and an untrusted certificate, wrong password, anonymous refused, None not offered), `trust.rs` unit tests, the API tests. |
| IF-07 (D-518) | X.509 user tokens (`x509_users: true`): a user is a certificate (`.der`, `.pem` or `.crt`) in `<pki_dir>/users/`; the user logs in by signing with its key, on the endpoints that sign (Sign or SignAndEncrypt). The file name is the user name. Certificates are read when the server starts: reload after adding one. A refused login is counted like any other. | `tests/security.rs` (a listed user reads; an unlisted certificate and anonymous are refused and counted). |
| IF-06 | Without a grant for OPC UA clients writes are refused with `BadNotWritable`, unknown nodes with `BadNodeIdUnknown`, for every user. | `tests/limits.rs`, `tests/security.rs`, `tests/server.rs`. |
| Writes (RFC 0002 phase 2, D-820 to D-822) | A user with a write role writes the granted tags over `SignAndEncrypt`, through the write pipeline of the engine. | `tests/writes.rs`, `tests/open62541_client.rs`, `tests/milo_client.rs`, and with a simulated PLC `crates/opentag-engine/src/runtime/client_write_tests.rs`. |
| Alarms & Conditions (D-582) | **Alarms and Conditions, read-only.** The alarms of the node (`opentag-alarms`) are `AlarmConditionType` events: one on every change (active, acknowledged, cleared, removed), delivered to event monitored items on the Server object and on the device folders (which carry the `SubscribeToEvents` bit when alarms are served). A table of the retained conditions (active or not yet acknowledged) is kept from the alarm service's row stream and checked against its state every 2 s. **`ConditionRefresh` and `ConditionRefresh2`** replay it to the one subscription that asks, between a `RefreshStartEvent` and a `RefreshEndEvent`, so a client that connects after an alarm went active sees it; the replay is paced to each item's event queue, because the stack drops the oldest event of a full queue without a signal. `Acknowledge`, `Confirm`, `AddComment`, `Enable` and `Disable` are answered `BadUserAccessDenied` for every user and change nothing. | `tests/conditions.rs` (async-opcua client: live events and their fields, refresh for a late client, a refresh of 150 conditions into a queue of 20, the refused methods, a copied-in standby state, no alarms), `tests/milo_client.rs::milo_gets_an_alarm_that_went_active_before_it_connected_...` (Eclipse Milo over `Basic256Sha256` with a user: refresh, then the acknowledgement and the clearing), unit tests in `src/conditions.rs`, `opentag-alarms` `tests/service.rs` (the row stream). |
| IF-09 (#28) | `EURange`, `EngineeringUnits` and `Description`; percent deadband on a ranged tag. | `tests/props.rs`. |

## Scale: 100,000 tags (measured, D-580)

`engine/north/opcua/tests/scale.rs` serves 100,000 tags and does to them what a SCADA client does, with the async-opcua client
in the same process. The default test (`ten_thousand_tags`, 10,000 tags, a debug build, about 7 s) runs with `cargo test`; the
heavy ones are `#[ignore]`d: `cargo test --release -p opentag-north-opcua --test scale -- --ignored --nocapture --exact <name>`
(`hundred_thousand_tags`, `one_flat_device_of_a_hundred_thousand_tags`, `every_one_of_a_hundred_thousand_tags_monitored`; run them
one at a time, the memory figures are of one process). Each prints one JSON line (`scale-report: {...}`) and asserts bounds that are
about ten times what was measured (memory three to four times), so a noisy runner passes and a quadratic loop or a lock held for
seconds does not.

Measured on a 4-vCPU Intel Xeon @ 2.30 GHz VM, 15 GiB, Linux 6.18, rustc 1.97.0, release build (thin LTO), 2026-12-16; three runs, each
test in its own process; the ranges are the lowest and highest of the three. Server, client and the writer share one process and
the four cores.

**The plant:** 5 channels x 20 devices x 1,000 tags in 10 groups of 100, one tag in twenty scaled (so it has `EURange` and
`EngineeringUnits`): 100,000 tags, 111,105 nodes in the tag namespace.

| Step | Measured |
|---|---|
| Address space built (plugin start until `running`) | 305 to 423 ms |
| First session usable; the last node holds its first value | 451 to 606 ms (both within 1 ms of each other) |
| Browse of the whole tree (111,106 nodes browsed, 50 references a page, 225 Browse and 2 BrowseNext calls) | 359 to 558 ms; the longest call 76 to 133 ms |
| TranslateBrowsePaths, 5,000 paths in one call | 152 to 190 ms |
| Read of 10,000 nodes in one request (every value checked) | 13 to 18 ms |
| Read of all 100,000 nodes, 10,000 a request | 137 to 288 ms |
| Subscription of 5,000 items (500 ms), every tag changing every 2 s | items created in 59 to 71 ms; 2,810 notifications/s; time from the store's update to the client's notification p50 452 to 517 ms, p99 591 to 676 ms; a one-node Read meanwhile p99 6 to 9 ms (largest 52 ms) |
| Every one of the 100,000 tags monitored (40 subscriptions of 2,500, 1,000 ms), every tag changing every 2 s | items created in 1.78 to 1.83 s; 58,300 notifications/s (700,000 in 12 s); latency p50 640 to 874 ms, p99 1,133 to 1,252 ms; a one-node Read meanwhile p99 41 to 57 ms (largest 221 ms); 0.27 to 0.30 cores of the whole process |
| Memory | the tag store alone 69 MB; with the server up and every value served 278 MB, which is +209 MB for 111,105 nodes, **1.92 KB per node**; at the end of the browse and read runs 377 to 383 MB; 580 to 597 MB with 100,000 monitored items (the client's share included) |

**One device with 100,000 tags and no groups** (a single folder): the same, except Browse pages through it in 99 BrowseNext calls
(1,000 references a page, 365 to 498 ms in all) and TranslateBrowsePaths of 200 paths into the folder, which was the one slow service
(**12.9 to 13.6 s** on 2026-12-16, the stack's walk over every child of the folder for every path), is now an index lookup (D-600, bug 10):

| 200 paths `Line0.PLC0.T<n>` into one folder of 100,000 tags, one call, release build | Measured |
|---|---|
| The stack's own walk (`OPENTAG_SCALE_PLAIN_TRANSLATE=1`, the server built with `without_path_index`) | **13.8 to 15.7 s** (four runs, 2026-12-17; 61.5 ms a path element in isolation) |
| With the index (the default) | **78 to 119 ms** (six runs, 2026-12-17), the first request included: it builds the folder's index (72.6 ms in isolation) |
| One lookup in the built index | 695 ns |
| Memory of the index of this folder | 14.3 MB for 100,001 references (143 bytes each; `index_of_100k_children`), built the first time a path goes through the folder and kept |

The same 4-vCPU Xeon 2.30 GHz VM, rustc 1.97.0, release build (thin LTO), 2026-12-17; each figure is one process. Memory of the whole
process with the server up is unchanged (292 MB, 2.09 KB a node: the index does not exist until a path goes through the folder).
A folder with fewer than 32 forward references is walked as before. The default test (`tests/translate.rs`, a debug build, 10,000 tags in
one device) takes 200 paths in about 50 ms the first time and 8 ms the next, against 4.5 s for the stack's walk, with a bound of 2 s (in a release build: 42 to 48 ms against 0.5 to 0.6 s); the
ignored flat 100,000 test bounds the same request at 1.5 s. Memory 2.08 KB per node.

What these do not show: a client over a network (the loopback hides round trips; each Browse of a folder is one), a secure channel
(encryption on every message), more than 100,000 tags (NFR-1 names 250,000; `tests/bench.rs` builds 250,000 variables without a
client, D-490: +527 to +563 MB), a slow or many clients at once, or a node with other work on its cores.

## Not done, and why

| Gap | Why | Where it goes |
|---|---|---|
| What the writes leave out | A client writes the whole value of a scalar tag. An array or a part of one, a timestamp and a status are refused. The **network address of the client is not in the audit log**: the stack does not give it to the server; its certificate, application and session are there. When a client reads a tag directly after it wrote it, it can get the value from before, until the next read of the tag. A client that renews its own channel with less security goes on writing (G13 of the [threat model](../../plan/writes-threat-model.md)). **Not tried with a SCADA product.** | The address and the channel: upstream. |
| Write-back from alarms or the logger | RFC 0002 section 14: only a person or a system that is one of the users writes. | Not planned. |
| What the Alarms and Conditions build leaves out | **Acknowledging from OPC UA** (`Acknowledge`, `Confirm`, `AddComment`, `Enable`, `Disable` are refused; ADR-0008 and RFC 0002 let clients write values of tags and nothing else). **Condition instances are not nodes** of the address space: the `ConditionId` of an event (`ns=2;s=Alarms.<alarm id>:<condition>`) names no node, so a client cannot browse or read it, and a client that calls a method on the instance gets the refusal above. Only `AlarmConditionType` is used (no `ExclusiveLimitAlarmType`, no `LimitState`), no `ConfirmedState`, branches, shelving or suppression; `EnabledState` is always enabled (a disabled alarm is a removed condition). The notifiers are the Server object and the device folders, not the channel folder, and the Server object has no `HasNotifier` reference to them. No event history (`HistoryRead` of events). **A client's event queue can overflow:** the stack drops the oldest event of a full queue and tells nobody (no `EventQueueOverflowEventType`), so a burst of alarms larger than the queue the client asked for (at most `max_queue_size`, 100) loses events for that client; `ConditionRefresh` is the way back, and it is paced so that it does not lose any itself. | A decision of its own for acknowledging; upstream for the overflow event; the rest by request. |
| `_System` nodes per device and the `_OpcClientNames` style diagnostics | Not built; the same values are available as system tags and on `/metrics`. | IF-18. |
| Structures; IndexRange per dimension | Array tags are served as arrays (D-471): `ValueRank` 1 or 2, `ArrayDimensions`, the element type as `DataType`, and one element or a slice of a one-dimensional array by `IndexRange` on a read or a monitored item. Not done: structures (the tag types have none), and an `IndexRange` with a range per dimension (`0,1:2`) on a two-dimensional array, which the stack applies to the elements in row order instead of per dimension. | A structured tag type; upstream for the matrix range. |
| A minimum session timeout | The stack has a maximum (`max_session_timeout_s`) and no minimum hook. | Upstream. |
| Counting refused sessions and subscriptions | The stack refuses them with the right code but does not count; only refused items and refused logins are counted. | Upstream, or a hook in the session manager. |
| A separate retransmit queue limit | async-opcua derives it from the publish requests (twice the count); `max_queued_notifications` bounds what is queued while a client is slow. | Upstream. |
| Basic128Rsa15 and Basic256 | Deprecated policies, not offered (IF-07 allows leaving them out). | By request only. |
| Editing security settings from the page or API | Security is a node setting kept out of API reach, like the stream connections and logger destinations (D-399). | Not planned. |
| An independent non-Rust client in CI | Done for two stacks: open62541 (D-522, `tests/open62541_client.rs`) and **Eclipse Milo 0.6.16, the stack of Ignition** (D-581, `tests/milo_client.rs` and `tests/scada/milo-client`): None and Basic256Sha256 SignAndEncrypt with a trusted certificate and a user, an untrusted certificate and a wrong password refused, browse with continuation points, TranslateBrowsePaths, read (value, data type, access level, `EURange`, units, description), subscribe, writes answered `BadNotWritable`. Both run in `.github/workflows/opcua-clients.yml`. The Milo test **was run on the machine that wrote it** (Java 21, Maven 3.9.11, 17.6 s, 2026-12-16) and passed; the GitHub job has not run yet (it relies on the runner image's Java 17 and Maven). The open62541 test has still not run against the real client (no cmake and no route to its source on that machine); reading it against Milo's result, its expected value of the scaled tag was wrong (50.0 for a store value of 500, which the server serves as it is) and is corrected. Not done: asyncua (removed with the Python suite, D-156), the reconnect and absolute-deadband scenarios of the Milo client (they exist in the client, no Rust test drives them yet), Aes128/Aes256 policies with Milo. | Read the first CI run of both jobs. |
| The default policy | `security_policies` still defaults to `[None]`, loopback only: a non-loopback endpoint is refused unless `allow_insecure_remote` (D-398). Changing the default would break every existing loopback setup. | Revisit with the first-run wizard. |

## Bugs found in the server code on the way

1. A monitored item on a node that does not exist was created Good and never reported a value (the stack default); it is now `BadNodeIdUnknown`.
2. The only item cap was per subscription; nothing bounded the server (a client could open 20 subscriptions of 100000 items). Added the server-wide cap.
3. A write to a read-only variable answered `BadUserAccessDenied`; the specification asks `BadNotWritable` when the node itself is not writable.
4. `running` in the status and `/health` was a fixed `false` with the text "no OPC UA server yet (#46)", although the server runs.
5. A certificate placed by hand in `trusted/` under any name was not trusted: the stack looks for `CN=<name> [<thumbprint>].der`. They are now renamed, and the file name the page writes is the one the stack reads.
6. The stack's defaults decode at most 1000 array elements and 5 chunks of 64 KiB, so a CreateMonitoredItems or Read of about 600 nodes was refused with "Array length exceeds decoding limit". Raised (D-397).
7. Refused logins were invisible: now counted (`opcua_auth_failures_total`) and logged without the password.
8. A monitored item with a sampling interval above 0 did not report a change that came inside the interval of the last reported one until the node changed again (D-462); the node manager now gives such an item the value a second time when the interval has run out (D-490).
9. Stopping the plugin could report `opcua: the server stopped on its own` as an error (found by the 100k run, D-580): the shutdown token also ends the server, and when the plugin's loop was busy both were ready at once and the loop took the wrong branch. The runtime logged an error at a clean shutdown. A stop is now a stop (`tests/shutdown.rs`, which failed in round 12 of 40 before the change).
10. **Fixed (D-600).** TranslateBrowsePathsToNodeIds cost time in proportion to the children of every folder on the path, for every path (the stack walks all references of a node and looks each child up to compare browse names): 60 to 68 ms a path in a folder of 100,000 tags, so a SCADA that resolves its tag list by path (Ignition, WinCC) waited 13 to 15 s for 200 paths at connect time, and a request of 5,000 paths into one such device would have taken about five minutes. The stack gives its in-memory node manager no hook for the service, so the tag node manager is wrapped (`translate.rs`, `IndexedTags`, the pattern of `WithConditions`, D-582): a folder with 32 or more forward references gets an index of its references by the hash of the target's browse name the first time a path goes through it, the candidate is **checked against the node itself**, and everything else (an inverse element, a null name, a small folder, every other service) is the stack's own code. The answer is the stack's answer, not a faster approximation: `tests/translate.rs` asks a server with the index and a server with the stack's walk 49 paths in one call (hits and misses, wrong case, wrong namespace, partial and deep paths, the properties `EURange` and `EngineeringUnits`, a tag to its group and back, reference types with and without subtypes, a type that does not exist, a start node that is not there, the `FolderType` of a folder reached with any reference, an empty path and a null name) and requires every status code and every target to be equal, and the unit tests compare the indexed step with the walk for 17 browse names (one of them null) x 9 reference types (one of them none) x both subtype flags x both directions from each of the 293 nodes of a plant (179,316 questions, each answered twice). The index is dropped whenever the tree changes (`IndexedTags::invalidate`, called after the devices are added and by every node management service). Not indexed: an inverse reference of a node with thousands of inverse references (none exists in this address space), a null browse name (a wildcard, which the service layer refuses anyway as `BadBrowseNameInvalid`).
11. **Found in the stack while building D-582.** (a) The stack validates the select clauses of an event filter against its type tree and *drops* a clause it cannot place, so a client's field list came back one field short and the fields after it shifted. The standard form of the `ConditionId` (the `NodeId` attribute of `ConditionType` with an empty browse path) was one: it is now registered in the type tree at start (`WithConditions::init`; `tests/conditions.rs` fails with 12 fields instead of 13 without it). A client must still read the `selectClauseResults` of its monitored item. (b) The generated event structs answer no value for a `TwoStateVariable` (`ActiveState` as text) and have no `ConditionId`, so the conditions are their own event type (`ConditionEvent`). (c) The core node manager gets a `Call` of a core-namespace method (`ConditionRefresh`) because a `Call` goes to the first node manager that owns the method's NodeId, and answers `BadNotSupported`; the server therefore wraps the core node manager (`WithConditions`, which passes every other service through unchanged) and puts it first.
