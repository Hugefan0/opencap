# OPC UA client

![OPC UA client settings in the New Device wizard](../../assets/drivers/opcua-client.png)
*The OPC UA client settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*


| key | type | default | Notes (KEPServerEX source) |
|---|---|---|---|
| `endpoint` | str | `opc.tcp://<host>:<port>` | `opcuaclient.CHANNEL_UA_SERVER_ENDPOINT_URL` (channel level) |
| `security_policy` | str | "None" | `opcuaclient.CHANNEL_UA_SERVER_SECURITY_POLICY` |
| `message_mode` | str | "None" | `opcuaclient.CHANNEL_UA_SERVER_MESSAGE_MODE` |
| `username_env` | str \| null | null | set only when the channel has a username: name of the env var holding it |
| `password_env` | str \| null | null | set only when the channel has a password: name of the env var holding it |
| `update_mode` | str | "poll" | — (`poll`: the Read service at the scan rate; `subscribe`: monitored items, see **Subscriptions** below. KEPServerEX's name `exception` is accepted for `subscribe`. The import does not set it.) |
| `publishing_interval_ms` | int \| null | null | `opcuaclient.DEVICE_SUBSCRIPTION_PUBLISHING_INTERVAL_MILLISECONDS` (subscribe mode; null = the device's fastest rate group, at most 5000) |
| `sampling_interval_ms` | int \| null | null | `opcuaclient.DEVICE_MONITORED_ITEMS_SAMPLE_INTERVAL_MILLISECONDS` (subscribe mode; null = each tag's rate, 0 = as fast as the server samples, -1 = the publishing interval) |
| `queue_size` | int \| null | null | — (subscribe mode; monitored item queue, the oldest value is discarded when it is full; null = the samples of one publishing interval and one more, 2 to 1000, or 10 with `sampling_interval_ms: 0`) |
| `keepalive_ms` | int | 5000 | — (subscribe mode; a subscription without changes sends a keep-alive about this often; at least 100) |
| `max_items_per_subscription` | int \| null | null | — (subscribe mode; null = one subscription for the device) |
| `channel_lifetime_ms` | int \| null | null | — (requested lifetime of the secure channel's security token, at least 1000; the stack renews the token after three quarters of it; null = 60000. Only a secure policy renews anything worth testing; a short value is for tests and slow links.) |
| `certificate` | str \| null | null | — (client certificate path, DER or PEM; needed by a security policy other than None) |
| `private_key` | str \| null | null | — (its key; a self-signed pair is generated at both paths when both files are missing) |
| `private_key_password_env` | str \| null | null | — (name of the env var with the password of the encrypted key, see **A private key with a password**) |
| `server_certificate` | str \| null | null | — (path of the one certificate the server must have, DER or PEM, instead of `pki_dir/trusted`; needs a security policy, see **A pinned server**) |
| `pki_dir` | str \| null | null | — (the client's certificate store: `trusted/`, `rejected/`; null = `opentag/opcua-client-pki` in the user's state directory: `$XDG_STATE_HOME` or `~/.local/state` on Linux, `%LOCALAPPDATA%` on Windows, kept across restarts; it must belong to the user running the engine and not be writable by others, or the connection is refused (D-658). Give a folder of your own in production) |
| `trust_server_certs` | bool | false | — (accept a server certificate that is not in `trusted/`; off = fail closed, see **Secure sessions**) |
| `allow_insecure_password` | bool | false | — (send the user name and password over security policy None, where everybody on the network can read them; off = the device does not connect and its last error says why, D-737) |
| `application_uri` | str | "urn:opentag:client" | — (must match the client certificate's URI) |
| `max_items` | int | 100 | — (monitored items per CreateMonitoredItems, nodes per Read, tags per block) |
| `session_timeout_ms` | int | 60000 | — (requested session timeout; a dropped session is cleaned up on the server after it) |
| `bind_address` | str \| null | null | local IP address to connect from ([more](../../driver_params.md#local-address-and-host-names)) |

Credentials are **never** copied from the KEPServer export into any generated file.

opcua_client addresses are NodeIds: `ns=7;s=LTI002_PV`, `i=2258`, `ns=4;g=<guid>`. The forms
`b=<base64>` and `nsu=<namespace uri>` are refused. Params named `username`, `password` (or
`user`, `passwd`, `private_key_password`) are rejected: put secrets in environment variables
and name them in the `*_env` params. Security policy names: `None`, `Basic256Sha256`,
`Aes128_Sha256_RsaOaep`, `Aes256_Sha256_RsaPss` (case and underscores do not matter); message
mode `None`, `Sign` or `SignAndEncrypt`.

**Browse and tag generation.** The Browse service lists the server's Objects and Variables (hierarchical references, one
folder at a time) and each variable's built-in DataType; the web UI (device > **Browse tags**),
`opentag-engine browse "<channel>/<device>"` and `GET /api/v1/devices/{id}/browse` show it, and the chosen variables become
tags whose address is the NodeId (D-240). Array variables and types other than booleans, integers, floats and strings are
listed but not selectable (an array variable is added by hand as an array tag, below).

**Timestamps and staleness.** A tag's `source_ts` is the server's SourceTimestamp (the ServerTimestamp when the server sends
none), so it is the time the value last changed at its source and can be much older than the last scan. A tag goes `stale`
when it has had no good read within 3 x its scan rate, not because that time is old (D-326).

8-bit and date types (D-470): `int8` and `uint8` take any integer value that fits (SByte and Byte fit by nature); `date`
takes a DateTime node, or a String node that holds an ISO 8601 date and time, and stores it in UTC. `bcd16` and `bcd32`
are refused when the tags are planned: a server says the type of every value and none of them is BCD.

**Array tags (D-472).** A tag with `"array": [n]` reads a node whose value is an array of n elements; `"array": [rows,
cols]` one whose ArrayDimensions are those. Each element is read as the tag's `dtype` like a single value; a ByteString
is the array of its bytes. The shape must be the node's own: another length, a single value on an array tag or an
array on a single-value tag is `bad_decode`. A polled read and a subscription (`update_mode: subscribe`) deliver the
same value. An array tag has at most 1000 elements: the OPC UA stack does not decode a longer array, so a longer one is
refused when the tags are planned.

## Subscriptions

By default the driver polls: one Read request per block at the scan rate. With `update_mode: subscribe` on the device it
creates a subscription instead, with one monitored item per node, and the server reports changes by itself. The values
reach the tag store when they arrive, not at the next scan, each with the server's own timestamp, so the data logger and
the streams see every change in order (D-460, D-461). The driver still only reads: CreateSubscription and
CreateMonitoredItems are subscribe services, and nothing is written to the server.

```json
{
  "driver": "opcua_client",
  "host": "192.0.2.20",
  "port": 4840,
  "scan_ms": 1000,
  "params": { "update_mode": "subscribe", "sampling_interval_ms": 100 }
}
```

(`sampling_interval_ms` is optional; here the server samples ten times per scan period.)

What is asked of the server:

- **Publishing interval:** `publishing_interval_ms`, or the fastest scan rate of the device's tags, but at least every
  5 s. This is how long a change may wait at the server before it is sent.
- **Sampling interval:** `sampling_interval_ms`, or each tag's own scan rate. With the default, a subscribed tag is
  sampled as often as it would be polled; the gain is no request traffic and the server's exact time for each change. Set
  it lower than the scan rate to see changes between scans, or to 0 for every change the server can detect.
- **Queue:** each monitored item queues the samples of one publishing interval and one more (`queue_size` overrides).
  When the queue is full the server discards the oldest sample, so the newest value always arrives.
- **Keep-alive and lifetime:** the server sends a keep-alive when nothing changed for about `keepalive_ms`. The lifetime
  is three keep-alives, the shortest OPC UA allows, so a subscription the engine no longer uses is removed quickly.
- At most 1000 values per publish response; the server sends the rest in the next one.

The server may revise each of these; the driver uses the server's values.

What to expect:

- **A tag the server refuses to monitor is polled.** The refusal (the server's status, for example
  `BadTooManyMonitoredItems` or `BadNodeIdUnknown`) is logged once as `device.subscribe_refused` and listed under
  `push.refused` in `GET /api/v1/devices/{id}` (beside `push.live` and `push.subscribed_tags`). The tag is then read
  with the Read service at its scan rate like a polled tag. A server that has no subscription service at all gets every
  tag polled. `GET /api/v1/devices/{id}/plan` marks each block `"delivery": "subscribed"` or `"polled"` as planned.
- **An unchanged value is not stale.** While keep-alives or data arrive, every subscribed tag counts as read. A
  subscription that is silent for two keep-alives plus the device timeout is treated as dead.
- **A lost server makes the tags `bad_comm`,** as for a polled device. When the session ends, the server ends the
  subscription, a keep-alive is overdue or a notification is missing (a gap in the sequence numbers), the driver connects
  again and creates the subscriptions again; the server then reports every item's current value. Nothing has to be done
  by hand. The first reconnect is tried at once, later ones at the scan rate with the usual backoff.
- **`opentag-engine check`** shows which tags will be subscribed (`subscribed: N tags delivered by subscription, M
  polled`, and `[1000ms subscribed] UA monitor 100 nodes` with `-v`) without connecting. A subscribed block counts no
  request per scan. `opentag-engine read` reads the nodes once with the Read service.
- **`/metrics`:** `push_updates_total{device}` counts the values received by notification,
  `push_overflow_total{device}` those dropped because the engine could not keep up (the newest value of each tag is
  never dropped), `push_subscribed_tags{device}` the tags being delivered by subscription now.

**Secure sessions and the certificate store.** With a security policy other than `None` the client has a certificate
(`certificate` and `private_key`, generated at those paths when both are missing) and a store (`pki_dir`). The server's
certificate must be in `<pki_dir>/trusted/` or the connection is refused (fail closed) unless `trust_server_certs` is
true. A refused certificate is kept in `<pki_dir>/rejected/`, the tags go `bad_comm` and the device's last error says so,
for example `connect failed: BadSecurityChecksFailed (a certificate was refused: this client keeps the server's
certificate in .../rejected, move it to .../trusted to trust it, or set trust_server_certs; ...)`. **Move** the file from
`rejected/` to `trusted/` (a certificate that is still in `rejected/` stays refused); the driver's next attempt uses it, no
restart. The server has a list of its own: the client's certificate must be trusted there, and OpenTag's own server shows
a refused one under `rejected` in its trust list (northbound OPC UA server page). A user name and password need a
policy other than `None`, or `allow_insecure_password: true`. A wrong user name or password is
refused as `BadUserAccessDenied` or `BadIdentityTokenRejected` (the password is never in the message) and the driver
tries again at the scan rate until it is corrected. `channel_lifetime_ms` sets the requested lifetime of the secure
channel's token; the channel renews it in place after three quarters of it, with the subscription kept.

**A private key with a password.** `private_key_password_env` names the environment variable with the password of `private_key`. The file is an encrypted PKCS #8 key in PEM form
(`-----BEGIN ENCRYPTED PRIVATE KEY-----`, AES with PBKDF2-SHA256 or scrypt, as OpenSSL 1.1 and later write it). The key is decrypted in memory only. If both files are missing, the pair is made
and its key is encrypted with the password. Without the variable, or with a wrong password, the device does not connect and its last error says why. A key in the old form of OpenSSL
(`Proc-Type: 4,ENCRYPTED`) or with 3DES is refused; convert it with `openssl pkcs8 -topk8 -v2 aes-256-cbc -in OLD.pem -out NEW.pem`. A key that has no password is read all the same, and the log warns
that the password protects nothing (`opcua_client.private_key_not_encrypted`): encrypt it with the same command (D-802).

**A pinned server.** `server_certificate` names a file with the certificate of the server. The device then talks to a server with exactly this certificate and to no other, whatever is in `trusted/` and
`rejected/` and whatever `trust_server_certs` says, and it does not add the certificate to `trusted/`. The certificate must still be in its time and have the server's host name and application URI. When the server gets a new
certificate, put that into the file; the next attempt uses it. The error for another certificate has the thumbprints of both. With `security_policy` `None` the device does not connect: a server proves nothing there,
so a pin would only look like protection (D-803).

!!! warning "Before version 3.2 both settings were ignored"
    If a device has `private_key_password_env` or `server_certificate` from before, it takes effect with the update. Check that the variable is set and that the file is the certificate the server has now, or
    remove the setting. A device that no longer connects says in its last error which of the two it is.

Limits: one or more subscriptions on one session per device; no deadband or other filter (a change of value or status is
reported); `update_mode` is not set by the KEPServerEX import, so an imported device is polled until it is set. A change
that comes inside a monitored item's sampling interval is reported at the next sample, and the tag's source time is
then that sample's, not the change's (the OPC UA server built into OpenTag does this since D-490; an earlier version
held such a change back until the node changed again). For every change with its own time, ask for
`sampling_interval_ms: 0`.

### What the subscriptions are tested against

All of it is simulation, none of it a real PLC or a commercial server (nothing here is field validation):

- **OpenTag's own OPC UA server** (`engine/north/opcua`, async-opcua 0.19, the same stack as this driver, so a misreading
  both share would pass): security policy `None` and anonymous (`tests/subscriptions.rs`, `tests/arrays.rs`), and
  `Basic256Sha256`, `Aes128_Sha256_RsaOaep`, `Aes256_Sha256_RsaPss` with SignAndEncrypt (and `Basic256Sha256` Sign) with a
  user name and password (`tests/subscriptions_secure.rs`, D-503): values in order with their source times, the trust flow
  of both ends, a wrong password, the renewal of the secure channel's token with a 2 s lifetime while the subscription
  lives, a cut link, a silent link whose session the server drops, and a restarted server.
- The same server with a private key that has a password, and as a pinned server: right, wrong, missing and unreadable, and a second server that takes the session behind the pinned one's endpoints (D-802,
  D-803).
- **open62541 v1.4.22** (C, an independent stack that shares no code with this driver; MPL-2.0, a separate test process
  built by `tests/scada/open62541-server/build.sh`, `.github/workflows/opcua-peer.yml`, `tests/open62541_peer.rs`, D-504):
  every scalar type, strings, arrays, a timer-driven counter, changes with the server's own source times, the intervals the
  server revises, a missing node refused with `BadNodeIdUnknown`, more items than the server's subscription holds
  (`BadTooManyMonitoredItems`, polled; or split by `max_items_per_subscription`), a killed and restarted server, keep-alives
  without changes, and one secured session (`Basic256Sha256`, SignAndEncrypt, user name and password) with a wrong password.
  The tests are skipped where the server is not built; the CI job sets `OPENTAG_REQUIRE_OPCUA_PEER` so it cannot go missing.

Not tested: a deadband (the driver has none), Sign-only or the Aes policies against open62541, a server that revises the
queue size, TransferSubscriptions, certificates issued by a CA, X.509 user tokens, and any product of a PLC maker.
