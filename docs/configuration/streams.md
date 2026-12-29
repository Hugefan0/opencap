# Output streams

An **output stream** (RFC 0006) selects tags, says when to send, shapes the data into a message and names where it goes.
Where the messages go is a **connection**: a broker, a web service, a database or a folder, with its address and its login. Both are
made in the web UI, under **Streams**. A stream is stored in `streams` of `project.json`, a connection in `connections` of `node.yaml`. A node with no stream behaves exactly as without the feature: the MQTT agent, Sparkplug B and the data logger
are separate and unchanged.

A stream shapes with a list of **fields**, a **template**, a **jq program** or **JavaScript** and sends to an **MQTT broker**, a
**web service (HTTP)**, a **file**, a **PostgreSQL, MySQL/MariaDB or SQL Server database** (a row of a table, or one SQL
statement of your own, per message), an **Apache Kafka** topic or a **NATS JetStream** subject. InfluxDB as a sink of its own comes
later (InfluxDB can be fed through the HTTP sink with a template that writes line protocol); a stream
that asks for what this build cannot do is listed with its reason and the others run.

## How a stream works

1. **Select**: tag patterns (`Plant A/**`, `group:...`, `device:...`, `event:...`), exceptions, a quality filter, and `system: true` for the [system tags](#system-tags) of the selected devices.
2. **Trigger**: `on_change` (deadband, heartbeat), `interval` (optionally aligned to the wall clock), `quality_change`, `event`, `batch`, or `any_of`; every period is at least 50 ms. `per` says how much a message holds: for `on_change` one changed tag (`tag`, the default), everything that changed (`stream`), or [a whole device](#a-message-per-device) (`device`); for `interval` the whole selection (`stream`, the default) or a device.
3. **Shape**: a list of fields, a template, a jq program or a script writes the message (and the sink's target, a topic, path or file name, is a template of its own). A message the shape cannot render is dropped and counted as a shape error.
4. **Deliver**: the message goes into the outbox of the stream's connection and the connection's sender takes it from there: the MQTT link, the HTTP client, the file writer, the database client, the Kafka producer or the NATS publisher. While the broker or the web service is away the messages wait on disk (`<streams.outbox_dir>/<connection>.sqlite`, agent `streams-<connection>`) and are sent in order when it is back, at least once (MQTT QoS 1, HTTP, file, Kafka and NATS always; NATS drops the repeats the server can see) or at most once (MQTT QoS 0). A message leaves the outbox only after the broker or the service has **acknowledged** it.

## Step by step: readings into a database table

Every value of a few tags as a row of a PostgreSQL table, made in the web UI. MySQL, MariaDB and SQL Server work the same way with the
[table for that database](#a-database-table).

1. **Make the table and a user for OpenTag** in the database. The field names of step 5 are the columns; `uid` has a unique index and is
   filled by OpenTag, so that a row sent twice after an outage is stored once.

    ```sql
    CREATE TABLE readings (uid text PRIMARY KEY, ts timestamptz, tag text, value double precision, quality text);
    CREATE ROLE opentag LOGIN PASSWORD 'choose-one';
    GRANT INSERT, SELECT (uid) ON readings TO opentag;
    ```

2. **Streams > Connections > New connection.** Choose *PostgreSQL*, give the connection a name (`reports`), and fill in the server, the
   database, the user and the password of step 1. **Test connection** says at once whether the login works. **Save.**

    ![The form of a new connection to a PostgreSQL database](../assets/guide/37-connection-form.png)

    The connection uses TLS and checks the server's certificate. When an authority of your own has signed it, give its file under *More
    settings*; take *Encrypted (TLS)* off only for a database on the same machine or in a closed network. The node keeps the password
    itself and shows it nowhere again. The same without the web UI is in [Connections in node.yaml](#connections-in-nodeyaml).

3. **Streams > New stream.** Give it an id (`plant-to-db`) and, under Select, the tags to send: `Plant A/**` is everything in the channel `Plant A`.
4. **Trigger.** *A value changes* writes a row when a tag changes; *Every interval* writes one of every tag each time.
5. **Shape.** The **Fields** tab is open and has `ts`, `tag`, `value` and `quality`. Change the names, choose what goes in and the type, convert a
   unit, set the decimals, add a fixed text such as the site.

    ![The Fields tab of a stream that writes a row of all tags](../assets/guide/34-stream-fields.png)

6. **Sink.** Choose *Database*, the connection `reports`, *a table name*, the table `readings` and the key column `uid`.
7. **Preview.** The statement and the row the database would get, made from the values the tags have now. An error here is one that would
   have cost every message.

    ![The statement and the row in the preview](../assets/guide/35-stream-row.png)

8. **Save, then Reload now.** The list shows the stream running and how many messages it made. If the table or a right is missing, the
   messages wait and the reason is shown; they are written when it is there.

**One row with all tags side by side** instead: set *One row for* to *all tags together*, choose the trigger *Every interval* and press **Add a field for each
selected tag** (the pictures show this form). The table then has a column for each tag.

For a CSV file instead of a database, choose *File* as the sink and `CSV` as the content: the names of the fields are the first line.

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

A stream names a **connection**, never a host: a project that is copied or imported cannot make the node send data to an address of its
own choosing. The kinds are MQTT, HTTP, PostgreSQL, MySQL, SQL Server, Kafka, NATS and file.

### System tags

`select.system: true` (in the web UI *Include the system tags of these devices*) adds the `_System` and `_Statistics` tags of every device that has a
selected tag: some thirty per device, such as its state and its error counts. They are known by the path `Channel/Device/_System._State`. A pattern
that writes the `_` selects single ones, without the switch:

| Pattern | Selects |
|---|---|
| `Plant A/PLC1/_System._Error` | whether this device is in error |
| `Plant A/*/_System.*` | the `_System` tags of every device of the channel |
| `_System/_North/mqtt.*` | the state of a north agent; `_System/_North/**` is all of them |
| `_System/_Streams/to-erp.*` | the numbers of the stream `to-erp` |

- A pattern without the `_`, such as `Plant A/**`, never selects a system tag. What `exclude` names stays out, also with the switch.
- The statistics change with every poll. With the trigger *A value changes* they make a message each time: put `**/_Statistics.*` under `exclude`, or name the tags
  you need.
- The switch adds nothing by itself: a stream needs at least one tag pattern.
- The tags of a whole channel (`Plant A._System.*`) and those directly below `_System` cannot be selected, nor can a device of derived tags have any.
  They are in the API, OPC UA and the web UI ([system tags](../system-tags.md)).
- `_RxBytes` and `_TxBytes` cannot be selected either: which devices count bytes is known only once they run.

### Connections in the web UI

**Streams > Connections** lists the connections of this node: the kind, where it goes, the streams that use it, and whether it is connected
now, with its last error. An admin makes, changes, tries and deletes them there; the other roles see the list.

![The connections of a node](../assets/guide/36-connections.png)

- The form asks for the kind first and then only for what that kind needs. **More settings** has the rest, such as the file of your own
  certificate authority, the certificate this node shows to a web service or a NATS server that asks for one, and the time to wait for an
  answer. Certificates, keys and credentials files are files on the computer of the node: the form takes their path, not the file.
- **Test connection** tries what is in the form, saved or not, and says what happened and how long it took. No data is sent.
- A password or token that is set is never shown. Leave the field empty to keep it. After a change of the address, or with less protection
  than before, it has to be typed again, so that it goes only where it was meant to.
- A connection that a stream uses cannot be deleted; the page names the streams.
- In the form of a stream, **New connection…** beside the choice opens the same form over it: nothing that was typed is lost, and the
  new connection is chosen.
- A change counts from the next reload: the bar at the top has **Reload now**.

### Connections in node.yaml

The connections are the block `connections` of `node.yaml`, and the limits of the streams are beside it. Write it as text for a node that is
set up on the command line (`opentag-engine config import node.yaml`). A secret is not in it: the connection names the environment variable that holds it.

```yaml
connections:
  historian: {type: mqtt, host: 192.0.2.30, port: 8883, tls: true, username: opentag, password_env: HISTORIAN_PASSWORD, client_id: opentag-historian}
  erp:       {type: http, base_url: "https://erp.example/api/", auth: bearer_env, token_env: ERP_TOKEN, timeout_ms: 5000}
  exports:   {type: file, directory: /var/lib/opentag/exports}
  reports:   {type: postgres, host: 192.0.2.20, database: plant, user_env: PG_USER, password_env: PG_PASSWORD}
  events:    {type: kafka, brokers: ["192.0.2.40:9093", "192.0.2.41:9093"], tls: true, ca_file: /etc/opentag/kafka-ca.pem, sasl: scram_sha_256, user_env: KAFKA_USER, password_env: KAFKA_PASSWORD}
  bus:       {type: nats, servers: ["tls://192.0.2.50:4222"], ca_file: /etc/opentag/nats-ca.pem, auth: token_env, token_env: NATS_TOKEN}
  mes:       {type: http, base_url: "https://mes.example/in", ca_file: /etc/opentag/plant-ca.pem, certificate: /etc/opentag/line.pem, private_key: /etc/opentag/line.key}
  site-bus:  {type: nats, servers: ["tls://nats.example:4222"], ca_file: /etc/opentag/nats-ca.pem, auth: creds_file, creds_file: /etc/opentag/line.creds}
streams:
  enabled: true            # false stops every stream
  max_streams: 64
  outbox_dir: data/outbox  # one outbox file per connection, and dead.sqlite
  file_dirs: [data/exports]  # where the API may make a file connection write (see below)
```

Set the variables where the node gets its environment and restart it: a reload reads `node.yaml` again, but a running program does not see new
environment variables. A connection made in the web UI needs no variable and no restart.

- A stream id is a slug (`[a-z0-9-]`, up to 40); ids starting with `_` are reserved for the built-in presets.
- No secret in a project: a stream has no host, user or password field (an unknown key is an error); a connection names the **environment variable** that holds its password. `GET /api/v1/connections` lists the names, types and addresses of the connections and which streams use each.
- The link of a connection belongs to somebody else's broker: it publishes no `online`/`offline` status and leaves no will on the node's status topic.
- **Certificates** are named, never copied: `node.yaml`, the project, the exports and the answers of the API have the path of a file and never what is in
  it. The rules are in [Certificates of a connection](#certificates-of-a-connection).
- The load refuses: an unknown or wrong-typed connection, a duplicate id, a trigger below the floor, a topic with `+` or `#`, a script path that leaves `scripts/`, more streams than `streams.max_streams`.

### Connections over the API

The web UI uses these routes, and a program can too: an admin makes, changes, deletes and tries the connections with `/api/v1/connections` ([contract](https://github.com/openscada-projects/OpenTag/blob/main/api/openapi.json)).
The node writes them into the block `connections` of its own settings; every other line of them stays as it is. Comments **inside** the
block are lost: the answer says so (`comments_lost`), and the version before, on the page **History**, still has them. Each node of a redundant pair has its own
connections, so change them on both. A change counts from the next reload.

- **Secrets go in and never come out.** A body has `user`, `password`, `token` or `nkey` as they are. The node keeps them in `opentag.ui.env`
  (mode 0600) under `OPENTAG_CONN_<NAME>_<FIELD>`, for example `OPENTAG_CONN_ERP_TOKEN`, and `node.yaml` gets that name. A new secret gets a
  new name (`OPENTAG_CONN_ERP_TOKEN_2`), so that a reload at the wrong moment cannot send it to the old server. An answer says only
  whether a secret is set and who keeps it: `ui`, or `environment` when a variable of the engine's own environment has it. A field that is
  left out keeps the secret, `null` takes it away. A connection that names a variable of the environment keeps it until somebody types a
  new secret. Deleting a connection deletes what the node kept for it.
- **Everything else can be read by every role**, as in the rest of the API: the addresses are in the list, and the audit log has every change. A
  key in the path of a `base_url` is no secret there.
- **No names of variables.** `password_env` and the like are refused in a body unless they are what the connection has already. Otherwise an
  admin of the API could have any secret of the machine sent to a server of his own.
- **A kept secret stays with its server.** When `host`, `port`, `base_url`, `brokers` or `servers` changes, or the protection gets weaker (`tls`
  off, `trust_server_certificate` on, another `ca_file`), the secret has to be typed again.
- **Files.** A file connection made here writes only to the folders of `streams.file_dirs` or below them (default `data/exports`, relative to the
  working directory). `..` and symbolic links are followed before that is decided, and a folder that does not answer within 2 seconds, such as
  a share whose server is away, is refused. A connection that came in on the command line may write anywhere, and stays as it is while its
  `directory` does not change. On Windows a path of another computer (`\\server\share`), for `ca_file`, `certificate`, `private_key` and `creds_file`
  too, is taken only where `node.yaml` names that computer already.
- **An admin of the API can use a key or a credentials file of the computer, and cannot read it.** They name it by its path, and the engine proves
  with it who it is to the server that they name. Keep files that the engine has no use for out of reach of the account it runs under.
- **Delete** is refused while a stream, also a disabled one, uses the connection.
- **Try it** (`POST /api/v1/connections/_test`): settings that need not be saved, with the secrets of the saved connection when the body names one and leaves
  them out. The answer is `ok`, a text and the time it took, after 5 seconds at most; two can run at once. Nothing is sent or stored:

| Type | What a try does |
|---|---|
| `mqtt` | logs in with a client id of its own, so the running link stays, and logs out |
| `http` | `HEAD` of `base_url`: any answer means that the server is there; `401` and `403` say that the login is refused |
| `postgres`, `mysql`, `sqlserver` | logs in and runs `SELECT 1` |
| `kafka` | logs in and asks for the metadata |
| `nats` | logs in and flushes |
| `file` | makes the folder if it is missing, writes a file, and removes what it made |

### Sinks

| `sink.type` | Fields of the stream | Connection (`node.yaml`) | What the sink does |
|---|---|---|---|
| `mqtt` | `topic` (template), `qos` 0-2, `retain` | `host`, `port`, `tls`, `username`, `password_env`, `client_id` | publishes through the connection's MQTT 3.1.1 link |
| `http` | `path` (template, joined to `base_url`), `method` `POST` (default), `PUT` or `PATCH`, `headers` | `base_url` (`http://` or `https://`, the only host a stream can reach), `auth` `none`, `bearer_env` (`token_env`) or `basic_env` (`username`, `password_env`), with `https://` `ca_file`, `trust_server_certificate`, `certificate` and `private_key`, `timeout_ms` (100-600 000, default 5000) | one request per message with the payload as the body, the shape's content type, the stream's `headers` and `Idempotency-Key: <stream>:<instance>:<outbox row id>` |
| `file` | `path` (template, relative, under the connection's directory), `rotate`, `max_files`, `header` | `directory` | appends the payload and a newline; `header` is written as the first line of every new file (a CSV of the `fields` shape writes its field names when `header` is not set; `"header": ""` writes none) |
| `kafka` | `topic` (template), `key` (template, optional) | `brokers` (`host` or `host:port`), `tls`, `ca_file`, `sasl` `none`, `plain`, `scram_sha_256` or `scram_sha_512` (`user_env`, `password_env`), `timeout_ms` (100-600 000, default 10 000) | produces one record per message with `acks=all`, to the partition of the key's hash (see below) |
| `nats` | `subject` (template) | `servers` (`nats://host[:port]` or `tls://host[:port]`), `tls`, `ca_file`, `trust_server_certificate`, `certificate` and `private_key`, `auth` `none`, `token_env` (`token_env`), `user_env` (`user_env`, `password_env`), `creds_file` (`creds_file`) or `nkey_env` (`nkey_env`), `timeout_ms` (100-600 000, default 5000) | publishes one message to a JetStream stream and waits for the stream's acknowledgement (see below) |
| `sql` | `table` and `key_column` (with a `fields` shape: OpenTag writes the INSERT), or `statement` (one SQL statement) and `params` (a field of the shaped message for each parameter) | type `postgres`, `mysql` (MariaDB too) or `sqlserver`: `host`, `port` (5432, 3306, 1433), `database`, `user_env`, `password_env`, `tls` (true), `ca_file`, `statement_timeout_ms` (30 000); `mysql` and `sqlserver` also `trust_server_certificate` | runs the statement once per message, in a transaction per batch (see below) |

**HTTP.** `2xx` is accepted. `401`, `403`, `408`, `425`, `429`, any `5xx`, a timeout and a refused connection **wait**: the
message stays at the head of its connection's outbox and is tried again with the backoff of `delivery.retry`, so a wrong
token or a busy service costs time, not data (the RFC rejects `401` and `403` for good; this build does not, so a rotated
token does not turn the backlog into dead letters). Any other `4xx` and a redirect (never followed: it would leave the
one host the stream may reach) **reject** the message for good: it becomes a dead letter and the stream goes on. The
token or password is read when the connection is opened and never written to a log or an answer. HTTPS verifies the server; which certificates count, and
how the node shows one of its own, is in [Certificates of a connection](#certificates-of-a-connection). The `Authorization` header and `Idempotency-Key` cannot be
set in `headers`. nginx answers a client whose certificate is missing or has run out with `400`, the status of a bad message: OpenTag knows its page and lets
the message **wait**. Another web server that does so with a page of its own makes dead letters of the messages, so renew a client certificate in time.

#### Certificates of a connection

An `http` connection with an `https://` address and a `nats` connection with TLS have the same four settings; `ca_file` and `trust_server_certificate` mean what
they mean for a database.

| Setting | What it does |
|---|---|
| `ca_file` | The authorities that may have signed the server's certificate: a PEM file, possibly with several, or one DER certificate. **Only** those count then: a private authority replaces the system's, as for the databases and Kafka. Without it the operating system's trust store counts. To trust both, put both into the file. A server with a self-signed certificate can be given with that certificate itself. |
| `trust_server_certificate` | `true` encrypts and verifies nothing: anybody could answer in the place of the server, and gets the login. For a test server, never for a plant. Not together with `ca_file`. |
| `certificate`, `private_key` | What the node shows to a server that asks its clients for a certificate: a PEM file with the certificate and the ones between it and its authority, and the file of its key (PKCS #8, PKCS #1 or SEC 1, without a passphrase). Both or neither. |

- The name or address in `base_url` or `servers` must be one that the server's certificate has.
- Without encryption (`http://`, or `nats://` without `tls: true`) the load refuses these settings: they would look as if they protected something.
- The files are read when a connection is made and again after a failure, so a renewed file needs no restart. A file that is missing or cannot be
  used, a key that belongs to another certificate, a certificate that has run out or that nobody vouches for: **no connection**, the messages wait, and
  the status of the connection and **Test connection** say why. An error names the file and never what is in it.
- Let only the account of the engine read a key or a credentials file (`chmod 600`).

**File.** `rotate` is `{"by": "none"}` (the default, one file), `{"by": "size", "max_bytes": 10485760}`, `{"by": "hourly"}`
or `{"by": "daily"}`. A full file is renamed atomically to `<name>.<stamp>.<ext>` before the next line is written, and the
oldest rotated files go past `max_files` (0 keeps all). The file path is checked after the template is rendered: an
absolute path, an empty part, `.` or `..` makes the message a shape error, so a tag name cannot write outside the
directory. Lines are synced to disk before they leave the outbox; after a crash the last batch may be written twice.
One writer per node writes a file; do not point two connections at the same directory.

#### A database table

With a [`fields` shape](#shapes) a stream names a `table` and OpenTag writes the INSERT for the database of
its connection: the fields are the columns, each with its type. The table must exist; OpenTag creates nothing.

```json
{"id": "levels-to-db",
 "select": {"include": ["Plant A/**/LEVEL"]}, "trigger": {"kind": "on_change"},
 "shape": {"kind": "fields", "fields": [
   {"name": "ts", "source": "time"},
   {"name": "tag", "source": "path"},
   {"name": "value", "source": "value", "type": "number", "round": 2},
   {"name": "quality", "source": "quality"}]},
 "sink": {"type": "sql", "connection": "reports", "table": "readings", "key_column": "uid"}}
```

```sql
-- PostgreSQL
CREATE TABLE readings (uid text PRIMARY KEY, ts timestamptz, tag text, value double precision, quality text);
-- MySQL and MariaDB
CREATE TABLE readings (uid VARCHAR(190) PRIMARY KEY, ts DATETIME(3), tag VARCHAR(400), value DOUBLE, quality VARCHAR(20));
-- SQL Server
CREATE TABLE readings (uid NVARCHAR(190) PRIMARY KEY, ts DATETIME2(3), tag NVARCHAR(400), value FLOAT, quality NVARCHAR(20));
```

- **`key_column`: each row once.** Delivery is at least once, so a row can be sent again after a crash or a lost connection. Name a text
  column **with a unique index**, here `uid`: OpenTag fills it with the message's `_uid` and leaves a row that is there already as it
  is. It is not one of the fields. Without `key_column` the INSERT is plain and a repeated row is there twice. In PostgreSQL a
  key column without a unique index is an error of the statement: the stream waits and says so.
- **Names** are written in quotes, exactly as you spell them: letters, digits and `_`, at most 63. `plant.readings` is the table
  `readings` of the schema `plant` (of the database `plant` in MySQL). PostgreSQL makes the names of an unquoted `CREATE TABLE`
  lower case, so spell them in lower case here.
- **Rights of the database user.** Without a key column, `INSERT` on the table. With one the database also looks for the row that is there: PostgreSQL needs
  `SELECT` on the key column (`GRANT INSERT, SELECT (uid)`), SQL Server `SELECT` on the table, MySQL and MariaDB `SELECT` and `UPDATE` on the table (the
  `ON DUPLICATE KEY UPDATE` changes nothing, but the right is asked for). Without them every row is refused and waits, with the reason in the status.
- **Types.** Each field of a table has a type: `number` fits every number column, `integer` whole numbers, `boolean`, `text`, and `time`.
  Times are UTC. Use `timestamptz` in PostgreSQL (a `timestamp` without a zone gets the time of the connection's time zone) and
  `DATETIME(3)` in MySQL (a `TIMESTAMP` reads the UTC time as one of the server's zone).
- The **preview** shows the statement and the row it would be given. It does not ask the database: a table or a column that does not
  exist shows in the stream's status when it runs, and the messages wait until it is there.
- `streams_pg_e2e`, `streams_mysql_e2e` and `streams_mssql_e2e` write every type into a named table and send a row twice. They were
  run against PostgreSQL 16, MariaDB 10.11 and SQL Server 2025; MySQL 8 was not tried.

#### A statement of your own

**PostgreSQL.** Any shape that makes a JSON object works, and `params` says which field of it becomes each `$n`; a dotted name
(`sample.value`) reaches into an object, a JSON `null` is SQL `NULL`, an object or array arrives as its JSON text, and `_key`,
`_uid`, `_stream` and `_at` are the message's own stable key, that key with its time, stream id and time. Every parameter is sent as **text**, so the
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
  `_key` counts the messages of the outbox file and starts again when that file is deleted; `_uid` (`<_key>@<_at>`) does not repeat then.
- **A field that is missing** from the message (a misspelt name in `params`) makes every message a dead letter. The preview shows the value
  of each parameter and reports such a name before the stream is saved.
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
- The statement and the table are yours: the sink creates nothing. Give the database user `INSERT` (and `UPDATE` for an upsert,
  and `SELECT` for a statement that looks for its key, [as above](#a-database-table)) on the table and nothing else.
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
  `password_env`, read when the connection is opened and never stored. `plain` sends the password as it is, so the load refuses it without `tls: true`; SCRAM sends a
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
  stored twice. A key a shape chose is sent as `OpenTag-Key` and is not the message id (a script's key is rarely unique, and the server would discard the
  second message with it). Headers of a message that start with `Nats-` are not passed on. The content type is the `Content-Type` header.
- **Order.** Each message is published and acknowledged before the next, so the stream stores them in the outbox's order.
- **Waits:** a server that is away, a timeout, a refused login, a subject no stream stores, a full or failing stream, no acknowledgement in time.
  **Dead letters:** a message the server's `max_payload` or the stream's `max_msg_size` cannot take.
- **Login.** One of these, and the load refuses every one of them without TLS (`tls: true`, or `tls://` addresses only):

    | `auth` | What the connection names |
    |---|---|
    | `token_env` | the variable with the token |
    | `user_env` | the variables with a user (`user_env`) and a password (`password_env`) |
    | `creds_file` | the credentials file of a user (`.creds`, from `nsc generate creds` or the account server), read whenever a connection is made |
    | `nkey_env` | the variable with the seed of the user's NKey (`SU...`); the server has the public key (`U...`) |

    With `creds_file` and `nkey_env` the server never gets the seed: the engine signs a number that the server chose. A server that maps client certificates to users
    (`verify_and_map`) needs `certificate` and `private_key` and `auth: none`.
- **TLS.** See [Certificates of a connection](#certificates-of-a-connection). They count for every server of a cluster, those too that the client only learns of
  from the first one.
- **Durability.** The acknowledgement says the stream has written the message, not that the server's disk has it: JetStream syncs its files every two
  minutes by default (`sync_interval`). Set `sync_interval: always` on the server, and replicate the stream, when a power cut must not lose
  acknowledged messages.
- Tested against `nats-server` 2.15.4 with JetStream with the server killed and restarted, the engine killed, a subject without a stream, a message
  the stream refuses, TLS with an authority of the test's own and a token (right and wrong), a server that wants a client certificate, a credentials file
  (operator mode) and an NKey, each right and wrong. With a request and its acknowledgement per message it
  kept up with 500 messages a second and, offered 3000, stored about 900 a second while the outbox grew and then drained, with nothing lost, repeated
  or out of order (a development machine, a debug build, the server on the same four cores).

The outbox of an HTTP, file, SQL, Kafka or NATS connection is the same SQLite outbox as an MQTT one (`GET /api/v1/north/streams-<connection>/outbox`,
pause, resume, purge). A non-durable stream (`delivery.durable: false`) is for MQTT only; the load refuses it for the others. The **test message**
of a Kafka or NATS stream goes through the same connection, topic or subject and key as its own messages.

### Shapes

**Fields.** A list of named fields, no template or program. It is the first tab of the editor and the way to a database table.

```json
{"kind": "fields", "rows": "per_tag", "content_type": "json", "fields": [
  {"name": "ts", "source": "time"},
  {"name": "tag", "source": "path"},
  {"name": "temp_f", "source": "value", "type": "number", "convert": {"from": "degC", "to": "degF"}, "round": 1},
  {"name": "site", "source": "fixed", "value": "Plant A"}]}
```

- **`rows`**: `per_tag` (the default) makes a message for each tag reading, with its own topic, path and record key; `snapshot` makes one
  message of all tags side by side, where each field names the tag it reads: `{"name": "level", "source": "value", "tag":
  "Plant A/PLC1/LEVEL"}`. A snapshot needs a trigger that brings every tag each time: `interval`, or `event` with `include_values`. Its
  tags must be selected by the stream; renaming a tag renames it here, and a tag a field reads cannot be deleted.
- **`source`**: `value`, `time` (of the reading), `quality`, `unit`, `path` (`Plant A/PLC1/LEVEL`), `tag`, `channel`, `device`, `at` (when the
  message was made), `stream` (its id), or `fixed` with a `value`.
- **`type`**: `number`, `integer`, `boolean`, `text` or `time`. Left out, a value is as the tag has it, a time is ISO 8601 text in UTC, the
  rest is text. A time as `integer` is milliseconds since 1970; a quality as `integer` is 192, 64 or 0 (good, uncertain, bad).
- **`convert`** and **`round`** (0 to 15 decimals) are for a value of type `number`; the units are those of the template filter `unit`.
- A number in an `integer` is rounded to the nearest. **A value that does not fit** its type (the text `off` in a `number`) becomes `null`: the message is sent, and the stream counts an
  error and says which field and tag. The preview warns of it.
- **`content_type`**: `json` (an object) or `csv` (a line; in a file the names of the fields are the first line). A database takes `json`.
- At most 200 fields, and `output_max_bytes` for each message.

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

**JavaScript.** `"shape": {"kind": "script", "source": "..."}` or `"file": "scripts/<name>.js"`: one script with one `export default function (frame, ctx)` (the
editor has a Script tab with completion for the API in [`schema/opentag-script.d.ts`](https://github.com/openscada-projects/OpenTag/blob/main/schema/opentag-script.d.ts)).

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
  store, in this release), `time.local(t, "Asia/Kolkata")` (the time of a sample or a `Date` in a time zone, as text with its offset), `emit`.
- **Sandbox.** It runs in QuickJS on its own thread. No `eval`, `Function`, `fetch`, `require`, `process`, timers or modules; `Date` is the
  frame's time and `Math.random` a seeded generator, so a call is repeatable. A script cannot write to a tag or a device. Limits (node `streams.script`):
  `wall_ms` per call, 16 MiB of heap, `output_max_bytes` and 1000 messages per call. A call over a limit is dropped and counted as a script error
  and the script is built again (its `ctx.state` is lost, or goes back to the last good state with `persist: true`); ten failed calls in a row suspend it for a minute.
- **Not yet:** `ctx.tags` does not reach tags outside the frame.

**Script files.** `"shape": {"kind": "script", "file": "scripts/count.js"}` reads the script from a file of the project (the directory
that holds `project.json`) instead of `source`; a script has `file` or `source`, not both. The path is `scripts/<name>.js` (sub-directories
of `scripts/` are fine), relative, with `/`. The load refuses a path with `..`, a root, a drive or a backslash. At run time the file
is resolved to its real path and must stay inside the project directory: a symbolic link to a file or a directory outside it is refused
(a link that stays inside is fine), and so is a file that is missing, is not a regular file, is empty, is not UTF-8 or is over 256 KiB.
A stream whose file cannot be used is listed with the reason (`state: error`) and the other streams run. `opentag-engine check` and
`GET /api/v1/project/validate` report it before you reload (`script error: stream <id>: the script file scripts/x.js does not exist in the project directory`),
and also a file that does not compile. The script files are part of the project's **revision**, but an edited one is not shown as a pending change:
a reload reads the file again and rebuilds the stream, exactly as it does for an inline `source`. Inside the script nothing changes: no file system, no network.

**Keeping `ctx.state` (`persist: true`).** With `"persist": true` in the shape, `ctx.state` survives a reload and a restart of the node:

- **Where.** One file per stream, `<streams.outbox_dir>/script-state/<stream id>.json` (`data/outbox/script-state/` by default):
  `{"format": 1, "stream": "<id>", "saved_at": "...", "state": {...}}`.
- **When.** The state is written when it changed, every `derived.persist_interval_s` seconds (1 to 3600, default 10; the totalizers' setting, [derived tags](../spec/derived-tags.md)),
  and once more at a clean stop (SIGTERM, a service stop) and at a reload, before the new script starts. The write is atomic (a temporary file, `fsync`, rename, `fsync` of the directory).
  It is read once, when the stream is built. **The recorded risk:** a crash (power loss, `kill -9`) loses the changes of at most one interval; a clean stop loses nothing.
- **Only data.** The state must be plain JSON: `null`, booleans, finite numbers, strings, arrays and plain objects (a property set to `undefined` is left out, as `JSON.stringify` does).
  A function, a `bigint`, a `Date`, a `Map`, a typed array, `NaN` or `Infinity`, a cycle or an object nested over 64 levels fails **that call** with a message that names the property
  (`ctx.state cannot be saved (persist: true): ctx.state.a.b[1] is a function, which JSON cannot hold`); the frame is dropped and counted as a script error, and `ctx.state` goes back to the last state
  that was good. Without `persist`, the state may hold anything the script wants (and is lost at a reload).
- **Size.** At most **64 KiB** of JSON (the limit `ctx.state` has always had). A call that leaves more fails with `ctx.state is larger than 64 KiB`, the script is built again from the last good state,
  and the file is not changed. A state file over the limit is not read (see below). A write that cannot be made (a disk error) is counted and tried again at the next interval.
- **A file that cannot be read** (not JSON, another `format`, no `state` object, over the limit) is moved to `<stream id>.json.corrupt`, the stream starts with an empty state and the node logs `stream.state_corrupt`
  with the file name. The stream's counters have `state_saves`, `state_errors` and the last `state_problem`.
- **A changed script keeps its state.** A script edit, inline or in the file, does not clear the state: a counter should go on when a line of the script is fixed. The script is responsible for what it finds
  in it: write `ctx.state.v = 2` and migrate when you read an older shape. To start empty, delete the file (stop the node, remove `script-state/<id>.json`) or rename the stream.
- **A removed stream loses its state.** When the streams are built, the state files of streams that are not in the project, or that do not have `persist: true` any more, are deleted. A **disabled** stream keeps its file.
  A stream that cannot be built (a missing script file) keeps its file as well.
- **A standby does not copy it.** The state is per node, like the totals of a totalizer ([D-571](../decisions.md)): a standby that takes over starts from its own file.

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
| Every stream and what it did since the last reload | `GET /api/v1/streams/_status` (any account) |
| One stream's numbers | `GET /api/v1/streams/{id}/metrics` |
| The outbox of a stream's connection and its dead letters | `GET /api/v1/streams/{id}/outbox[?limit=]`; pause, resume and purge the outbox itself at `/api/v1/north/streams-<connection>/outbox/...` (it is shared by the streams of the connection) |
| Dead letters | `GET /api/v1/streams/{id}/dead[?limit=]`, `DELETE` to clear them (admin, audited) |
| Pause and resume one stream | `POST /api/v1/streams/{id}/pause` and `/resume` (admin, audited): what the stream makes is dropped and counted (`paused_dropped`); a reload keeps the pause, a restart does not |
| One test message | `POST /api/v1/streams/{id}/test-publish` (admin, audited): shapes one message of the saved definition from the live values and queues it through the stream's own connection, topic, QoS and retain flag, also while paused |
| The dry run behind the editor | `POST /api/v1/streams/_preview` (admin): send a draft stream (and optionally a frame) and get the selected tags, the frame, the messages it would send (for a database the statement and the `row` of parameters of each message) and the errors by stage, with line and column. Nothing is stored or sent. |
| Copy the built-in MQTT output | `GET /api/v1/streams/_copy` (any account) says what a copy would be, `POST /api/v1/streams` with `copy_of` makes it, see [below](#a-copy-that-you-can-change) |
| Create, replace, change, delete | `POST /api/v1/streams`, `PUT`, `PATCH` (a JSON merge patch), `DELETE /api/v1/streams/{id}`: admin, `If-Match`, audited as `stream.create`, `stream.update`, `stream.delete`; each shows as a pending reload |

The numbers are also **system tags** (`_System._Streams.<id>.*`, see [system tags](../system-tags.md); other streams can [select
them](#system-tags)) and **Prometheus** series (`stream_*{stream="..."}`, see the [API reference](../api/index.md)). A stream's `state` is
`ok`, `connecting` (its broker is not reachable), `backlog` (messages wait in the outbox), `paused`, `faulted` (it could not be
built), `idle` (streams are off, none is enabled, or the node is the [standby of a pair](redundancy.md)) or `disabled`.

The **Event Log** has `stream.faulted` (a stream cannot reach its broker, or cannot be built; with the reason) and
`stream.recovered` (it can again), `stream.dead_letter` and `stream.not_running`.

## In the web UI

**Streams** in the top bar lists the streams with their state, what they did, and buttons to pause, resume, send a test
message, disable and delete; the editor has one form per stream with a live preview. The tab **Connections** has
[where they send to](#connections-in-the-web-ui). See [Web UI](../web-ui.md#streams).

## The built-in outputs

The outputs a node has without any stream stay as they are: the MQTT agent (device data as SubDevice JSON or IoT Gateway JSON,
chosen per device by `publish.format`, and the status topics) and, when `sparkplug.enabled`, Sparkplug B. They keep their own
settings and send exactly the bytes they always did; golden tests compare those bytes with the independent Python reference
(`opentag-north` `payload_golden`, the `payload/iotgw` conformance area and the Sparkplug vectors). They are never run through
templates. `GET /api/v1/streams/_status` lists them under `builtin` (`_default` and `_sparkplug`: preset, state, messages
published, queued for the broker, and for `_default` how many devices use each format), and the Streams page shows them in the
**Built in** table.

### A copy that you can change

**Customise…** in the **Built in** table makes an ordinary stream that does what the MQTT output does, to be changed like any other. The dialog
first shows everything the copy does **not** do as the original does, the devices that cannot be copied with the reason, and the connection the
copy sends over. It needs the right to change the project, and the right to change the node's settings when a connection has to be made.

Over the API, `GET /api/v1/streams/_copy` answers what a copy would be, and this makes it:

```json
{"copy_of": "_default", "id": "my-output"}
```

| Key | Meaning |
|---|---|
| `copy_of` | `_default`. **Sparkplug B (`_sparkplug`) cannot be copied**: births, deaths, sequence numbers and aliases belong to one session of the whole node. |
| `id`, `name` | of the new stream; without an `id` it is the first free `mqtt-copy` |
| `device` | the id of a device. Mode, interval, heartbeat, deadband, format and system tags are settings of each device, and a stream has one trigger and one shape: devices that send in the same way are one stream (at most 500). When there is more than one way the answer is a 422 that names a device of each; make a copy for each. |
| `connection` | an `mqtt` connection of the node. Without it the one with the address and login of the `mqtt:` settings is used, or made in `node.yaml` (it names the same `password_env`; no answer has it). With `mqtt.ca_file` nothing is made, because an MQTT connection of the streams cannot check against an authority of your own: name a connection. |

The answer has `copy` with the `differences` (each a `code` and a text), `devices`, `left_out` and a `note`.

**What differs.** A copy does not promise the same bytes. Which of these apply depends on the devices, and the dialog and the answer list only those:

- **Numbers.** A float is written as `5`, not `5.0`, and large or small ones without an exponent where JavaScript does so; one exactly half way is rounded away from zero, not to the even digit; a
  64-bit integer above 2^53 loses its last digits.
- **Data.** Tags whose names are numbers come first; system tags are sorted by name; a bad tag whose last value was NaN or infinite counts as never read.
- **Fixed at the time of the copy:** `SubDeviceId`, `Env`, `FirmVersion`, `isSecure`, decimals, time zone, topics of the devices' own, and the list of devices. A device that is added later is not in it. Devices of derived tags are not in it either.
- **Status.** The status topics and the online/offline message stay with the original.
- **When** (`on_change`). It also sends for a change that the rounding hides; changes within 50 ms are one message; after a start a device is sent with its first change or heartbeat.
- **Delivery.** A login, a client id and an outbox of its own; the order between the two outputs is not kept.

**Changing over.** The copy is created **disabled** and the original goes on, so nothing is sent twice. When it is as you want it:

1. Untick **Publish data** in the publishing settings of the copied devices (`"publish": {"enabled": false}`). The original then sends no data message of them, and goes on with their status messages.
2. Enable the stream.
3. Reload once. Both changes take effect together.

If the stream is enabled while the original still sends to the same topics on the same broker, the answer to the change, `opentag-engine check` and the
load warn and name the devices: every subscriber gets both messages. To go back, tick **Publish data** again and disable or delete the stream.

### A message per device

`"per": "device"` makes a frame of each selected device by itself, with **all** its selected tags:

```json
"trigger": {"kind": "on_change", "per": "device", "deadband": {"absolute": 0.5}, "heartbeat_ms": 60000}
```

- `on_change`: when a tag of a device changes, the whole device is sent; `changed` in the frame lists what did. The heartbeat is counted for each device from its last message. The
  system tags of the device are in the frame and do not start one (they change with every request).
- `interval`: one frame for each device at every turn.
- The stream has one set of numbers and one `ctx.state`. `per: device` cannot be used inside `any_of`.

## Limits of this release

- Certificates: a key with a passphrase is not supported for a stream's connection, and no revocation list is read. MQTT and Kafka connections and those of a database cannot show a client certificate.
- Shapes: fields, templates, jq and JavaScript (see the limits above). Fields: no reading of a tag in another tag's row, no arithmetic beyond units and rounding (a derived tag, jq or JavaScript does it).
- A named table is only added to: no table is created, no row is updated (write the statement yourself for an upsert), and the preview does not ask the database whether the table is there.
- Sinks: MQTT (3.1.1), HTTP, file, SQL (PostgreSQL, MySQL/MariaDB and SQL Server natively; Oracle goes through the data logger's ODBC destination for now), Apache Kafka and NATS JetStream. InfluxDB as a sink of its own is planned. Kafka: a record per request (no batching), at least once, no compression, no Kerberos or OAuth login. NATS: JetStream only. Because the MQTT link is 3.1.1, the idempotency key is not sent as an MQTT 5 user property (HTTP sends it as `Idempotency-Key`); put `{{stream.id}}` and `{{count}}` in the payload if an MQTT consumer needs one.
- HTTP: no `batch_max` (one request per message), `expect` is fixed to 2xx.
- The outbox is per connection, not per stream.
- The built-in outputs are reported, not run by the stream engine (see above). Of them the MQTT output can be copied into a stream, Sparkplug B cannot.

### Templates (level 1 shaping)

A stream with `"shape": {"kind": "template", ...}` writes its message from text with `{{ }}` holes. They are checked when the engine starts (a mistake names the line and column), cannot read the environment, and are escaped for the content type, so a tag name with a quote cannot break a JSON document.

```
{"site":"{{channel}}","ts":"{{at | iso}}",
 "data":{ {{#each samples}}"{{tag | slug}}":{{value | round 2 | json}}{{#unless @last}},{{/unless}}{{/each}} }}
```

- **Names:** `at`, `now`, `trigger`, `stream.id`, `resync`, `count`, `samples`, `changed`; outside a loop also the fields of the first sample (`channel`, `device`, `tag`, `path`, `dtype`, `value`, `quality`, `ts`, `unit`, `prev.value`). `device.name` and `tag.name` are the same text as `device` and `tag`. A name that does not exist is empty.
- **Blocks:** `{{#each samples}}…{{/each}}` (also `changed`; `this`, `@index`, `@first`, `@last`), `{{#if cond}}…{{else}}…{{/if}}`, `{{#unless cond}}…{{/unless}}`; conditions use `== != < <= > >=`, `and`, `or`, `not`. `{{! note }}` is a comment, `\{{` a literal `{{`.
- **Filters** (`{{value | round 2 | json}}`): `round N` (floats only), `json` (a JSON literal, never escaped again), `iso`, `epoch_ms`, `local "Asia/Kolkata"`, `date "%Y-%m-%d"`, `slug`, `topic_level` (a name as the built-in MQTT output writes it in its topics), `upper`, `lower`, `default x`, `rename {"FLOW_1":"flow"}`, `unit "degC" "degF"` (temperature, pressure, flow, volume, length, speed, energy; another pair is an error at start), `scale a b` (`value*a+b`).
- **Escaping:** `json` content escapes string contents, `csv` quotes a field with a comma, quote or line break, `text` writes as is. 64-bit integers stay exact unless a numeric filter rounds them (then the message gets a `precision_loss` warning).
- The sink's `topic` is a template of its own (text); a result with `+`, `#`, an empty level or a leading `$` drops the frame and counts it.
