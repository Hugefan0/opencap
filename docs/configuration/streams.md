# Output streams

An **output stream** (RFC 0006) selects tags, says when to send, shapes the data into a message and names where it goes.
Each stream is an entry of `streams` in `project.json`; where the messages go is a **connection** in
`node.yaml`. A node with no stream behaves exactly as without the feature: the MQTT agent, Sparkplug B and the data logger
are separate and unchanged.

A stream shapes with a **template** or a **jq program** and sends to an **MQTT broker**, a **web service (HTTP)**, a
**file**, a **PostgreSQL, MySQL/MariaDB or SQL Server database** (one SQL statement per message), an **Apache Kafka** topic
or a **NATS JetStream** subject. Shapes can also be **JavaScript**. InfluxDB as a sink of its own and the built-in presets come
later (InfluxDB can be fed through the HTTP sink with a template that writes line protocol); a stream
that asks for what this build cannot do is listed with its reason and the others run.

## How a stream works

1. **Select**: tag patterns (`Plant A/**`, `group:...`, `device:...`, `event:...`), exceptions, a quality filter, and `system: true` for system tags.
2. **Trigger**: `on_change` (deadband, heartbeat), `interval` (optionally aligned to the wall clock), `quality_change`, `event`, `batch`, or `any_of`; every period is at least 50 ms.
3. **Shape**: a template or a jq program writes the message (and the sink's target, a topic, path or file name, is a template of its own). A message the shape cannot render is dropped and counted as a shape error.
4. **Deliver**: the message goes into the outbox of the stream's connection and the connection's sender takes it from there: the MQTT link, the HTTP client, the file writer, the database client, the Kafka producer or the NATS publisher. While the broker or the web service is away the messages wait on disk (`<streams.outbox_dir>/<connection>.sqlite`, agent `streams-<connection>`) and are sent in order when it is back, at least once (MQTT QoS 1, HTTP, file, Kafka and NATS always; NATS drops the repeats the server can see) or at most once (MQTT QoS 0). A message leaves the outbox only after the broker or the service has **acknowledged** it.

## Configuration

`project.json`:

```json
"streams": [{
  "id": "plant-a-json",
  "select":   {"include": ["Plant A/**"], "exclude": ["**/_Debug*"], "quality": "any"},
  "trigger":  {"kind": "on_change", "deadband": {"percent": 0.5}, "heartbeat_ms": 60000},
  "shape":    {"kind": "template", "content_type": "json", "template": "{\"v\": {{value}}}"},
  "sink":     {"type": "mqtt", "connection": "historian", "topic": "plant-a/{{device.name | slug}}/data", "qos": 1, "retain": false},
  "delivery": {"durable": true, "max_bytes": 268435456, "drop": "oldest",
               "rate_limit": {"messages_per_s": 200}, "retry": {"initial_ms": 500, "max_ms": 30000}, "dead_max": 1000}
}]
```

`node.yaml` holds the **connections** (MQTT, HTTP, PostgreSQL, MySQL, SQL Server, Kafka, NATS and file) and the limits. A stream names a connection, never a host: a project that is copied or
imported cannot make the node send data to an address of its own choosing.

```yaml
connections:
  historian: {type: mqtt, host: 192.0.2.30, port: 8883, tls: true, username: opencap, password_env: HISTORIAN_PASSWORD, client_id: opencap-historian}
  erp:       {type: http, base_url: "https://erp.example/api/", auth: bearer_env, token_env: ERP_TOKEN, timeout_ms: 5000}
  exports:   {type: file, directory: /var/lib/opencap/exports}
  reports:   {type: postgres, host: 192.0.2.20, database: plant, user_env: PG_USER, password_env: PG_PASSWORD}
  events:    {type: kafka, brokers: ["192.0.2.40:9093", "192.0.2.41:9093"], tls: true, ca_file: /etc/opencap/kafka-ca.pem, sasl: scram_sha_256, user_env: KAFKA_USER, password_env: KAFKA_PASSWORD}
  bus:       {type: nats, servers: ["tls://192.0.2.50:4222"], ca_file: /etc/opencap/nats-ca.pem, auth: token_env, token_env: NATS_TOKEN}
streams:
  enabled: true            # false stops every stream
  max_streams: 64
  outbox_dir: data/outbox  # one outbox file per connection, and dead.sqlite
```

- A stream id is a slug (`[a-z0-9-]`, up to 40); ids starting with `_` are reserved for the built-in presets.
- No secret in a project: a stream has no host, user or password field (an unknown key is an error); a connection names the **environment variable** that holds its password. `GET /api/v1/connections` lists the connections without secrets, and which streams use each.
- The link of a connection belongs to somebody else's broker: it publishes no `online`/`offline` status and leaves no will on the node's status topic.
- The load refuses: an unknown or wrong-typed connection, a duplicate id, a trigger below the floor, a topic with `+` or `#`, a script path that leaves `scripts/`, more streams than `streams.max_streams`.

### Sinks

| `sink.type` | Fields of the stream | Connection (`node.yaml`) | What the sink does |
|---|---|---|---|
| `mqtt` | `topic` (template), `qos` 0-2, `retain` | `host`, `port`, `tls`, `username`, `password_env`, `client_id` | publishes through the connection's MQTT 3.1.1 link |
| `http` | `path` (template, joined to `base_url`), `method` `POST` (default), `PUT` or `PATCH`, `headers` | `base_url` (`http://` or `https://`, the only host a stream can reach), `auth` `none`, `bearer_env` (`token_env`) or `basic_env` (`username`, `password_env`), `timeout_ms` (100-600 000, default 5000) | one request per message with the payload as the body, the shape's content type, the stream's `headers` and `Idempotency-Key: <stream>:<instance>:<outbox row id>` |
| `file` | `path` (template, relative, under the connection's directory), `rotate`, `max_files`, `header` | `directory` | appends the payload and a newline; `header` is written as the first line of every new file |
| `kafka` | `topic` (template), `key` (template, optional) | `brokers` (`host` or `host:port`), `tls`, `ca_file`, `sasl` `none`, `plain`, `scram_sha_256` or `scram_sha_512` (`user_env`, `password_env`), `timeout_ms` (100-600 000, default 10 000) | produces one record per message with `acks=all`, to the partition of the key's hash (see below) |
| `nats` | `subject` (template) | `servers` (`nats://host[:port]` or `tls://host[:port]`), `tls`, `ca_file`, `auth` `none`, `token_env` (`token_env`) or `user_env` (`user_env`, `password_env`), `timeout_ms` (100-600 000, default 5000) | publishes one message to a JetStream stream and waits for the stream's acknowledgement (see below) |
| `sql` | `statement` (one SQL statement), `params` (a field of the shaped message for each parameter) | type `postgres`, `mysql` (MariaDB too) or `sqlserver`: `host`, `port` (5432, 3306, 1433), `database`, `user_env`, `password_env`, `tls` (true), `ca_file`, `statement_timeout_ms` (30 000); `mysql` and `sqlserver` also `trust_server_certificate` | runs the statement once per message, in a transaction per batch (see below) |

**HTTP.** `2xx` is accepted. `401`, `403`, `408`, `425`, `429`, any `5xx`, a timeout and a refused connection **wait**: the
message stays at the head of its connection's outbox and is tried again with the backoff of `delivery.retry`, so a wrong
token or a busy service costs time, not data (the RFC rejects `401` and `403` for good; this build does not, so a rotated
token does not turn the backlog into dead letters). Any other `4xx` and a redirect (never followed: it would leave the
one host the stream may reach) **reject** the message for good: it becomes a dead letter and the stream goes on. The
token or password is read from the environment at each request and never stored. HTTPS uses the bundled web PKI roots
(a private CA is not supported yet); the `Authorization` header and `Idempotency-Key` cannot be set in `headers`.

**File.** `rotate` is `{"by": "none"}` (the default, one file), `{"by": "size", "max_bytes": 10485760}`, `{"by": "hourly"}`
or `{"by": "daily"}`. A full file is renamed atomically to `<name>.<stamp>.<ext>` before the next line is written, and the
oldest rotated files go past `max_files` (0 keeps all). The file path is checked after the template is rendered: an
absolute path, an empty part, `.` or `..` makes the message a shape error, so a tag name cannot write outside the
directory. Lines are synced to disk before they leave the outbox; after a crash the last batch may be written twice.
One writer per node writes a file; do not point two connections at the same directory.

**SQL (PostgreSQL).** The shape makes a JSON object, and `params` says which field of it becomes each `$n`; a dotted name
(`sample.value`) reaches into an object, a JSON `null` is SQL `NULL`, an object or array arrives as its JSON text, and `_key`,
`_stream` and `_at` are the message's own stable key, stream id and time. Every parameter is sent as **text**, so the
statement casts it. The user and the password come from environment variables named by the connection, TLS with
certificate checks is on unless `tls: false`, and a statement is one statement (no `;` followed by more).

```json
{"id": "levels-to-db",
 "select": {"include": ["Plant A/**/LEVEL"]}, "trigger": {"kind": "on_change"},
 "shape": {"kind": "jq", "program": "{ts: .at, tag: .samples[0].path, value: .samples[0].value}"},
 "sink": {"type": "sql", "connection": "reports",
          "statement": "INSERT INTO levels (key, ts, tag, value) VALUES ($1, $2::timestamptz, $3, $4::double precision) ON CONFLICT (key) DO NOTHING",
          "params": ["_key", "ts", "tag", "value"]}}
```

- **Delivery.** The messages of a batch run in one transaction that is committed before they leave the outbox; each message
  runs under a savepoint. A lost connection, a stopped or crashed server, a timeout, a missing table or a wrong statement
  **waits**: the message stays at the head of the outbox and is retried, and the reason shows in the connection's status.
  What the database refuses for what it is (SQLSTATE class 22 data, 23 constraint) becomes a **dead letter** with the
  database's message, and the stream goes on.
- **At least once.** After a crash between the commit and the outbox delete a batch is run again. Put `_key` in a unique column with
  `ON CONFLICT (key) DO NOTHING` to make it exactly once; the key is the same at every retry.
- **MySQL and MariaDB: TLS** (`tls: true`, the default; D-602). The connection is upgraded to TLS in the MySQL handshake (rustls with
  ring, like every other connection of the node) and the server's certificate is verified **and its name is checked against `host`**.
  The authorities are the **operating system's trust store** (the certificate store of Windows and macOS, `/etc/ssl/certs` on Linux) or, with
  `ca_file` (a PEM file, possibly with several authorities, or one DER certificate), **only** those in the file: a private authority
  replaces the system's, as for PostgreSQL and SQL Server. `trust_server_certificate: true` encrypts without verifying anything
  (a server with a self-signed certificate that is a test server, never a plant); it cannot be combined with `ca_file`, and neither
  works with `tls: false`. `tls: false` is plain TCP (the password is hashed in the handshake, the rows are not encrypted): use it
  on purpose for a database on the same machine or a closed network. A server that does not offer TLS refuses a `tls: true`
  connection instead of falling back to plain TCP. A refused certificate is the reason the stream shows while its messages wait
  (`invalid peer certificate: UnknownIssuer`, or `certificate not valid for name "127.0.0.1"; certificate is only valid for DnsName("localhost")` when the name in `host` is not one the certificate has); a `ca_file` that is missing or holds no certificate is named in it.
  The library's own list of authorities (`webpki-roots`, a licence the project does not accept) is not part of the build: an
  empty crate of that name replaces it (`engine/vendor/webpki-roots-empty`, D-602). Client certificates (a user that requires
  `X509`) are not supported. Tested against MariaDB 10.11 (`streams_mysql_e2e`, `tests/scada/mariadb-tls-server.sh`); MySQL 8 was
  not tried.
- **MySQL and MariaDB** work the same way with `?` as the placeholder, `SAVEPOINT`s inside a transaction per batch, and
  `INSERT ... ON DUPLICATE KEY UPDATE k = k` (or `INSERT IGNORE`) for exactly once. A duplicate key (1062), a NOT NULL (1048),
  a value out of range, truncated or too long (1264, 1265, 1292, 1366, 1406), a foreign key (1451, 1452) and a CHECK (3819, 4025)
  make the message a dead letter; a deadlock, a lost connection or a missing table wait. Cast text explicitly
  (`CAST(? AS DATETIME(3))`) and keep the server in strict mode (the default since MySQL 5.7) so a value that does not
  fit is refused and not changed. `streams_mysql_e2e` is the acceptance test (outage, killed node, refused row).
- **SQL Server** is reached natively over TDS: no ODBC driver to install on the node. The placeholders are `@P1`, `@P2`, ... (all sent as
  text, so `CAST(@P2 AS datetime2)`, `CAST(@P3 AS float)`); the batch runs in one `BEGIN TRANSACTION`, committed before the outbox
  delete, each message after a `SAVE TRANSACTION`. A duplicate key (2601, 2627), a NOT NULL (515), a CHECK or foreign key (547), a
  value that does not convert, is out of range or is too long (241, 242, 245, 220, 8114, 8115, 8152, 2628) make the message a dead
  letter; a deadlock victim, a lost connection, a missing table or a wrong statement wait. Exactly once: a `MERGE`, or
  `INSERT ... SELECT ... WHERE NOT EXISTS (SELECT 1 FROM t WHERE k = @P1)` on a unique column filled from `_key`.
  `tls: true` (the default) encrypts the connection and verifies the server's certificate against the system's authorities or
  `ca_file`; SQL Server's own self-signed certificate needs `trust_server_certificate: true` (encrypted, server not verified: a
  test server, not a plant) or the certificate's authority in `ca_file`. `tls: false` encrypts the login only (a server on the same
  machine or a closed network). `streams_mssql_e2e` is the acceptance test (outage, killed node, refused row).
- The statement and the table are yours: the sink creates nothing. Give the database user `INSERT` (and `UPDATE` for an upsert) on
  the table and nothing else.
- The acceptance test (`streams_pg_e2e`) stops the database, crashes the server and kills the node while a stream writes a
  counter, and finds every value once, in order, with the refused value as a dead letter.

**Apache Kafka.** One record per message, produced to the brokers with `acks=all` (every in-sync replica has it) through a pure-Rust
client (`rskafka`). A message leaves the outbox only when the brokers have answered, and each message is produced and acknowledged before the
next is taken, so a partition receives its records in the order of the outbox.

```json
{"id": "levels-to-kafka",
 "select": {"include": ["Plant A/**/LEVEL"]}, "trigger": {"kind": "on_change"},
 "shape": {"kind": "template", "content_type": "json", "template": "{\"tag\": \"{{path}}\", \"v\": {{value | json}}, \"at\": \"{{at | iso}}\"}"},
 "sink": {"type": "kafka", "connection": "events", "topic": "plant-a.levels", "key": "{{path}}"}}
```

- **Topic.** A template whose result has letters, digits, `.`, `_` and `-` only (at most 249 characters, not `.` or `..`); anything else is a
  shape error (the message is dropped and counted), so a tag name cannot send a record to a topic nobody chose. **The sink creates no
  topic**: create it with the partition count and replication you want (`min.insync.replicas` of 2 with a replication factor of 3 is what
  `acks=all` is for; on a single broker `acks=all` waits for that one).
- **Key and partition.** The record key is the stream's `key` template; without one it is the **device path** of the frame, `Channel/Device`
  (`{{path}}` keys by tag). The partition is the hash of the key (Java's `murmur2`, the one Kafka's own producer uses) modulo the topic's
  partitions, so one key stays in one partition, in order, and agrees with other producers. A frame without a device (an event frame) has no
  key and goes to the first partition. A script's own `key` replaces the template.
- **Headers.** `content-type`, `idempotency-key` (`<stream>:<instance>:<outbox row id>`, the same at every retry, or the shape's own key) and the
  headers a script sets. The record's time is the frame's time.
- **Waits** (the message stays at the head of the outbox and is tried again with `delivery.retry`, the cause shows in the connection's status and
  as `stream.faulted`): a broker that is away, a timeout, a refused login (a wrong user or password), a refused certificate, **a topic that does not
  exist**, a user without the right to write to it, no leader for the partition, too few in-sync replicas. These are for the operator to fix, and the
  message is not at fault: turning a backlog into dead letters would lose it (the HTTP sink waits on 401 and 403 and the SQL sinks on a missing
  table for the same reason). **Dead letters:** a record the broker says is too large (`message.max.bytes`, the topic's `max.message.bytes`),
  corrupt or invalid, a topic name that is not one, a timestamp the topic refuses.
- **At least once.** A request whose answer was lost is sent again, and the producer is not idempotent: a consumer that cannot take a repeat uses
  `idempotency-key`. The sink does not batch (a request per record): on a development machine (a debug build, the broker on the same four cores)
  it kept up with 500 messages a second and, offered 3000, sent about 1100 a second while the outbox grew and then drained, with nothing lost or
  out of order. Over a network each record costs a round trip: a stream that makes thousands a second uses a `batch` trigger.
- **Login.** `sasl: plain`, `scram_sha_256` and `scram_sha_512` take the user and the password from the environment variables `user_env` and
  `password_env`, read at each connect and never stored. `plain` sends the password as it is, so the load refuses it without `tls: true`; SCRAM sends a
  proof, not the password. TLS (`tls: true`) verifies the brokers' certificates against `ca_file` or the system's authorities. A plaintext connection
  (the default) is for a closed network.
- Tested against Apache Kafka 3.9.2 (KRaft) with the broker stopped and restarted, the engine killed, a topic made late, a record the broker
  refuses, the partition of six keys checked against Kafka's own console producer, and SASL over TLS (PLAIN, SCRAM-SHA-256, SCRAM-SHA-512, a
  certificate authority of the test's own, a wrong password that waits). Redpanda and Kafka 4 were not tried.

**NATS JetStream.** One JetStream message per message. The sink publishes it and waits for the **acknowledgement of the JetStream stream that
stores it**; only then does the message leave the outbox. There is no plain, unacknowledged publish: it has no answer, so a message that was lost
could not be told from one that was delivered.

```json
{"id": "levels-to-nats",
 "select": {"include": ["Plant A/**/LEVEL"]}, "trigger": {"kind": "on_change"},
 "shape": {"kind": "template", "content_type": "json", "template": "{\"v\": {{value | json}}}"},
 "sink": {"type": "nats", "connection": "bus", "subject": "plant-a.{{device | slug}}.level"}}
```

- **Subject.** A template whose result has tokens joined by `.`, none empty, no `*` or `>`, no space, not starting with `$` (so a tag cannot
  publish to `$JS.API...` or `$SYS...`), at most 255 bytes. A JetStream stream of the server must store the subject; the sink creates none. Until
  one does, the server answers "no responders" and the messages **wait** (they are not dead letters); they are delivered in order once it exists.
- **Duplicates.** A message carries `Nats-Msg-Id: <stream>:<instance>:<outbox row id>@<frame time>`, the same at every retry, so the server drops a repeat that
  comes inside its duplicate window (two minutes by default; `duplicate_window` of the JetStream stream): a message whose acknowledgement was lost is not
  stored twice. A key a shape chose is sent as `Opencap-Key` and is not the message id (a script's key is rarely unique, and the server would discard the
  second message with it). Headers of a message that start with `Nats-` are not passed on. The content type is the `Content-Type` header.
- **Order.** Each message is published and acknowledged before the next, so the stream stores them in the outbox's order.
- **Waits:** a server that is away, a timeout, a refused login, a subject no stream stores, a full or failing stream, no acknowledgement in time.
  **Dead letters:** a message the server's `max_payload` or the stream's `max_msg_size` cannot take.
- **Login.** `auth: token_env` (the token) or `auth: user_env` (a user and a password), from environment variables read at each connect. The server
  gets them as they are, so the load refuses them without TLS (`tls: true`, or `tls://` addresses). TLS verifies the server against `ca_file` or the
  system's authorities. NKeys, credentials files and client certificates are not supported yet.
- **Durability.** The acknowledgement says the stream has written the message, not that the server's disk has it: JetStream syncs its files every two
  minutes by default (`sync_interval`). Set `sync_interval: always` on the server, and replicate the stream, when a power cut must not lose
  acknowledged messages.
- Tested against `nats-server` 2.15.4 with JetStream with the server killed and restarted, the engine killed, a subject without a stream, a message
  the stream refuses, TLS with an authority of the test's own and a token (right and wrong). With a request and its acknowledgement per message it
  kept up with 500 messages a second and, offered 3000, stored about 900 a second while the outbox grew and then drained, with nothing lost, repeated
  or out of order (a development machine, a debug build, the server on the same four cores).

The outbox of an HTTP, file, SQL, Kafka or NATS connection is the same SQLite outbox as an MQTT one (`GET /api/v1/north/streams-<connection>/outbox`,
pause, resume, purge). A non-durable stream (`delivery.durable: false`) is for MQTT only; the load refuses it for the others. The **test message**
of a Kafka or NATS stream goes through the same connection, topic or subject and key as its own messages.

### Shapes

**Template.** `{{ }}` text, see the [template language](#templates-level-1-shaping). **jq.** `"shape": {"kind": "jq",
"program": "{site: .samples[0].channel, data: (.samples | map({(.tag): .value}) | add)}"}`: the frame (JSON) goes in,
every output is a message. A string output is sent as it is (`text/plain`), any other value as compact JSON
(`application/json`), `null` and `empty` send nothing (counted `skipped`). The sink's topic, path or file name is the
sink's template, as with a template shape. The program is compiled with [jaq](https://github.com/01mf02/jaq) when the
stream is built and a compile error names the line and column; `env`, `$ENV`, `input`, `debug`, `stderr` and `halt` are not
available, `now` and the date, string, math and regex functions are. Limits (node `streams.script`): `wall_ms` for one
frame (default 50), `output_max_bytes` for everything one frame makes, 1000 messages per frame. A program that does not
answer within `wall_ms` (plus a quarter of a second for the thread to be scheduled) three frames in a row is **suspended**:
its stream reports the error for every frame until the next reload, so it cannot stall the other streams; one slow frame is
only an error of that frame. Because jaq cannot be interrupted, the worker thread of such a program keeps running until the
node restarts; the node allows four of them, and after that no new jq program is built (the preview and a reload say why).
Fix the program and restart. jaq is not 100 % jq (see its manual for the differences).

**JavaScript.** `"shape": {"kind": "script", "source": "..."}`: one file with one `export default function (frame, ctx)` (the
editor has a Script tab with completion for the API in [`schema/opencap-script.d.ts`](https://github.com/openscada-projects/opencap/blob/main/schema/opencap-script.d.ts)).

```js
export default function (frame, ctx) {
  ctx.state.n = (ctx.state.n || 0) + 1;                  // kept across calls, up to 64 KiB
  const out = {};
  for (const s of frame.samples) out[s.tag] = ctx.units.convert(s.value, "degC", "degF");
  return { payload: { seq: ctx.state.n, at: frame.at, data: out }, key: "seq-" + ctx.state.n };
}
```

- **Returns** a message (`{payload, topic?, key?, headers?, contentType?, file?, table?}`), an array of messages, a payload alone
  (a string is sent as text, a `Uint8Array` as bytes, anything else as JSON) or `null` (nothing to send). `ctx.emit(message)` adds a message
  as well. A topic or file name the script sets passes the same checks as the sink's own; with none, the sink's template is used.
- **`ctx`**: `now` (the frame's time), `stream`, `state`, `log` (to the node's log, at most 20 lines a call), `units.convert`, `text`
  (`utf8Encode`, `utf8Decode`, `hex`, `base64`, `fromBase64`), `tags.get` and `tags.find` (**the samples of this frame only**, not the whole tag
  store, in this release), `emit`.
- **Sandbox.** It runs in QuickJS on its own thread. No `eval`, `Function`, `fetch`, `require`, `process`, timers or modules; `Date` is the
  frame's time and `Math.random` a seeded generator, so a call is repeatable. A script cannot write to a tag or a device. Limits (node `streams.script`):
  `wall_ms` per call, 16 MiB of heap, `output_max_bytes` and 1000 messages per call. A call over a limit is dropped and counted as a script error
  and the script is built again (its `ctx.state` is lost); ten failed calls in a row suspend it for a minute.
- **Not yet:** `persist: true` is accepted but `ctx.state` is lost at a reload or restart; `kind: "script"` with a `file` is refused (use
  `source`); `ctx.tags` does not reach tags outside the frame.

### Delivery

| Field | Default | Meaning |
|---|---|---|
| `durable` | `true` | `true`: messages wait in the connection's outbox on disk and survive a restart. `false`: they wait in a bounded **memory queue** (size `max_bytes`) that is sent ahead of the outbox and lost when the node stops or a connection breaks while they are in flight; for low-value telemetry. |
| `max_bytes` | 256 MiB | the stream's share of the outbox (the sum of a connection's durable streams sets the file's cap), or the memory queue of a non-durable stream |
| `drop` | `oldest` | when full: `oldest` makes room by dropping the oldest, `newest` refuses the new message (counted `refused`) |
| `rate_limit.messages_per_s` | none | a token bucket (burst of one second); what exceeds it is dropped and counted `rate_limited` |
| `retry.initial_ms`, `retry.max_ms` | 500, 30 000 | the link's reconnect backoff to this connection (the smallest and largest of its streams) |
| `dead_max` | 1000 | how many **dead letters** are kept for the stream (0 keeps none but counts them), at most 100 000 |

A **dead letter** is a message the sink can never send (an invalid topic, a packet over the link's limit). It is not queued and
does not block the stream: it is counted (`rejected`), kept in `<streams.outbox_dir>/dead.sqlite` and listed with its reason
at `GET /api/v1/streams/{id}/dead`. Over MQTT this is rare, because the shaper already refuses a topic with a wildcard, a
leading `$` or `/`, or an empty level.

## Controls and what to read

| What | How |
|---|---|
| Every stream and what it did since the last reload | `GET /api/v1/streams/_status` (any token) |
| One stream's numbers | `GET /api/v1/streams/{id}/metrics` |
| The outbox of a stream's connection and its dead letters | `GET /api/v1/streams/{id}/outbox[?limit=]`; pause, resume and purge the outbox itself at `/api/v1/north/streams-<connection>/outbox/...` (it is shared by the streams of the connection) |
| Dead letters | `GET /api/v1/streams/{id}/dead[?limit=]`, `DELETE` to clear them (admin, audited) |
| Pause and resume one stream | `POST /api/v1/streams/{id}/pause` and `/resume` (admin, audited): what the stream makes is dropped and counted (`paused_dropped`); a reload keeps the pause, a restart does not |
| One test message | `POST /api/v1/streams/{id}/test-publish` (admin, audited): shapes one message of the saved definition from the live values and queues it through the stream's own connection, topic, QoS and retain flag, also while paused |
| The dry run behind the editor | `POST /api/v1/streams/_preview` (admin): send a draft stream (and optionally a frame) and get the selected tags, the frame, the messages it would send and the errors by stage, with line and column. Nothing is stored or sent. |
| Create, replace, change, delete | `POST /api/v1/streams`, `PUT`, `PATCH` (a JSON merge patch), `DELETE /api/v1/streams/{id}`: admin, `If-Match`, audited as `stream.create`, `stream.update`, `stream.delete`; each shows as a pending reload |

The numbers are also **system tags** (`_System._Streams.<id>.*`, see [system tags](../system-tags.md); other streams can select
them) and **Prometheus** series (`stream_*{stream="..."}`, see the [API reference](../api/index.md)). A stream's `state` is
`ok`, `connecting` (its broker is not reachable), `backlog` (messages wait in the outbox), `paused`, `faulted` (it could not be
built), `idle` (streams are off or none is enabled) or `disabled`.

The **Event Log** has `stream.faulted` (a stream cannot reach its broker, or cannot be built; with the reason) and
`stream.recovered` (it can again), `stream.dead_letter` and `stream.not_running`.

## In the web UI

**Streams** in the top bar lists the streams with their state, what they did, and buttons to pause, resume, send a test
message, disable and delete; the editor has one form per stream with a live preview. See [Web UI](../web-ui.md#streams).

## The built-in outputs

The outputs a node has without any stream stay as they are: the MQTT agent (device data as SubDevice JSON or IoT Gateway JSON,
chosen per device by `publish.format`, and the status topics) and, when `sparkplug.enabled`, Sparkplug B. They keep their own
settings and send exactly the bytes they always did; golden tests compare those bytes with the independent Python reference
(`opencap-north` `payload_golden`, the `payload/iotgw` conformance area and the Sparkplug vectors). They are never run through
templates. `GET /api/v1/streams/_status` lists them under `builtin` (`_default` and `_sparkplug`: preset, state, messages
published, queued for the broker, and for `_default` how many devices use each format), and the Streams page shows them in a
read-only **Built in** table.

## Limits of this release

- Shapes: templates, jq and JavaScript (see the limits above).
- Sinks: MQTT (3.1.1), HTTP, file, SQL (PostgreSQL, MySQL/MariaDB and SQL Server natively; Oracle goes through the data logger's ODBC destination for now), Apache Kafka and NATS JetStream. InfluxDB as a sink of its own is planned. Kafka: a record per request (no batching), at least once, no compression, no Kerberos or OAuth login. NATS: JetStream only, no NKeys, credentials files or client certificates. Because the MQTT link is 3.1.1, the idempotency key is not sent as an MQTT 5 user property (HTTP sends it as `Idempotency-Key`); put `{{stream.id}}` and `{{count}}` in the payload if an MQTT consumer needs one.
- HTTP: no `batch_max` (one request per message), no private CA, `expect` is fixed to 2xx.
- The outbox is per connection, not per stream.
- The built-in presets are reported, not run by the stream engine (see below). They cannot be copied into a stream (`copy_of` is not built).

### Templates (level 1 shaping)

A stream with `"shape": {"kind": "template", ...}` writes its message from text with `{{ }}` holes. They are checked when the engine starts (a mistake names the line and column), cannot read the environment, and are escaped for the content type, so a tag name with a quote cannot break a JSON document.

```
{"site":"{{channel}}","ts":"{{at | iso}}",
 "data":{ {{#each samples}}"{{tag | slug}}":{{value | round 2 | json}}{{#unless @last}},{{/unless}}{{/each}} }}
```

- **Names:** `at`, `now`, `trigger`, `stream.id`, `resync`, `count`, `samples`, `changed`; outside a loop also the fields of the first sample (`channel`, `device`, `tag`, `path`, `dtype`, `value`, `quality`, `ts`, `unit`, `prev.value`). `device.name` and `tag.name` are the same text as `device` and `tag`. A name that does not exist is empty.
- **Blocks:** `{{#each samples}}…{{/each}}` (also `changed`; `this`, `@index`, `@first`, `@last`), `{{#if cond}}…{{else}}…{{/if}}`, `{{#unless cond}}…{{/unless}}`; conditions use `== != < <= > >=`, `and`, `or`, `not`. `{{! note }}` is a comment, `\{{` a literal `{{`.
- **Filters** (`{{value | round 2 | json}}`): `round N` (floats only), `json` (a JSON literal, never escaped again), `iso`, `epoch_ms`, `local "Asia/Kolkata"`, `date "%Y-%m-%d"`, `slug`, `upper`, `lower`, `default x`, `rename {"FLOW_1":"flow"}`, `unit "degC" "degF"` (temperature, pressure, flow, volume, length, speed, energy; another pair is an error at start), `scale a b` (`value*a+b`).
- **Escaping:** `json` content escapes string contents, `csv` quotes a field with a comma, quote or line break, `text` writes as is. 64-bit integers stay exact unless a numeric filter rounds them (then the message gets a `precision_loss` warning).
- The sink's `topic` is a template of its own (text); a result with `+`, `#`, an empty level or a leading `$` drops the frame and counts it.
