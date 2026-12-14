# OPC UA server: where it stands against KEPServerEX (IF-06 to IF-09)

Written honestly, from the code and its tests (`engine/north/opcua/`), after the work of D-395 to D-402. The server is built on
async-opcua 0.19 (MPL-2.0, already a dependency); no other stack was considered (D-396).

## Done

| Row | What | How it is checked |
|---|---|---|
| IF-08 (#50) | Session, subscription, monitored-item and queue limits: configurable (11 keys), enforced with the OPC UA status codes, revised where the specification says revise, shown in status, metrics, the project config schema and on the settings page. | `engine/north/opcua/tests/limits.rs` (session n+1, subscription n+1, items over the server-wide cap, revised intervals and queue sizes, unknown nodes), `many_items.rs` (3000 items sampled at 100 ms), `tests/ui/opcua_server.js`, config conformance vectors. |
| IF-07 | Policies None (only when listed), Basic256Sha256 and the Aes policies the stack offers; anonymous and user name toggles; credentials from environment variables; a client certificate must be trusted; the trust list is managed from the API and the page. | `tests/security.rs` (a trusted and an untrusted certificate, wrong password, anonymous refused, None not offered), `trust.rs` unit tests, the API tests. |
| IF-07 (D-518) | X.509 user tokens (`x509_users: true`): a user is a certificate (`.der`, `.pem` or `.crt`) in `<pki_dir>/users/`; the user logs in by signing with its key, on the endpoints that sign (Sign or SignAndEncrypt). The file name is the user name. Certificates are read when the server starts: reload after adding one. A refused login is counted like any other. | `tests/security.rs` (a listed user reads; an unlisted certificate and anonymous are refused and counted). |
| IF-06 | Writes are refused with `BadNotWritable`, unknown nodes with `BadNodeIdUnknown`, for every user. | `tests/limits.rs`, `tests/security.rs`, `tests/server.rs`. |
| IF-09 (#28) | `EURange`, `EngineeringUnits` and `Description`; percent deadband on a ranged tag. | `tests/props.rs`. |

## Not done, and why

| Gap | Why | Where it goes |
|---|---|---|
| Writes from OPC UA clients, write-back from alarms or the logger | ADR-0008 and RFC 0002: a tag is writable only through the write path, which serves `rest` only. All variables stay `CurrentRead`. | RFC 0002 phase 2. |
| OPC UA Alarms and Conditions | Looked at again (D-523): async-opcua 0.19 has the event types and can deliver events to event monitors, but no condition instances, no `ConditionRefresh`, no `Acknowledge`/`Confirm`/`AddComment` methods. Events alone would lose every alarm that went active before a client connected. The alarm MQTT and state paths stay. | D-523 lists the smallest honest build (a retained-condition table from `north/alarms`, `ConditionRefresh`, live events, read-only); a feature row of its own. |
| `_System` nodes per device and the `_OpcClientNames` style diagnostics | Not built; the same values are available as system tags and on `/metrics`. | IF-18. |
| Structures; IndexRange per dimension | Array tags are served as arrays (D-471): `ValueRank` 1 or 2, `ArrayDimensions`, the element type as `DataType`, and one element or a slice of a one-dimensional array by `IndexRange` on a read or a monitored item. Not done: structures (the tag types have none), and an `IndexRange` with a range per dimension (`0,1:2`) on a two-dimensional array, which the stack applies to the elements in row order instead of per dimension. | A structured tag type; upstream for the matrix range. |
| A minimum session timeout | The stack has a maximum (`max_session_timeout_s`) and no minimum hook. | Upstream. |
| Counting refused sessions and subscriptions | The stack refuses them with the right code but does not count; only refused items and refused logins are counted. | Upstream, or a hook in the session manager. |
| A separate retransmit queue limit | async-opcua derives it from the publish requests (twice the count); `max_queued_notifications` bounds what is queued while a client is slow. | Upstream. |
| Basic128Rsa15 and Basic256 | Deprecated policies, not offered (IF-07 allows leaving them out). | By request only. |
| Editing security settings from the page or API | Security is a node setting kept out of API reach, like the stream connections and logger destinations (D-399). | Not planned. |
| An independent non-Rust client in CI | Done for open62541 (D-522): `tests/open62541_client.rs` runs the open62541 scenario client (browse, read, subscribe, writes refused) in `.github/workflows/opcua-clients.yml`. Not done: Eclipse Milo (`tests/scada/milo-client`, needs Maven/Java and a Rust driver for its report), asyncua (removed with the Python suite, D-156), a secure-channel run with a user. The test has not run against the real client on the machine that wrote it; the first CI run is the check. | Milo as a second job when a SCADA product's stack is the question. |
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
