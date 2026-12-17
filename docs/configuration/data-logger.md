# Data logger (SQL and CSV)

opencap can log tag values to **CSV files**, a **SQLite** file, **PostgreSQL** or any database with an **ODBC** driver (SQL
Server, MySQL, Oracle, ...), on an interval, on change or when a condition on tags holds, and only while a start condition
holds if you say so. It is the counterpart of the KEPServerEX DataLogger plug-in.

**No row is lost while a database is down**: rows wait in an outbox on the node and are written in order when it is
back, each exactly once. The wait is limited by the outbox size (512 MiB per destination by default); beyond it the
oldest rows are dropped and counted.

The logger only reads tags.

![Data Logger status](../assets/features/logger-status.png)
*The Data Logger Status tab: destinations, backlog and the Store and forward table.*

![Log groups](../assets/features/logger-groups.png)

![Table mapping](../assets/features/logger-mapping.png)

## 1. Say where data may go (`node.yaml`)

```yaml
logger:
  destinations:
    historian:
      type: postgres
      host: 192.0.2.20
      database: plant
      user_env: OPENCAP_PG_USER          # names of environment variables
      password_env: OPENCAP_PG_PASSWORD
      tls: true                          # the default; ca_file: /etc/opencap/ca.pem for a private CA
    local:
      type: sqlite
      path: data/log.sqlite
    files:
      type: csv
      directory: data/logs
      max_bytes: 10485760                # a new file at 10 MiB ...
      max_age_s: 86400                   # ... or after a day
      keep_files: 30                     # 0: keep all
  prune_step_limit_s: 3600               # see "Keeping the database small"; default one hour
```

User names and passwords come from environment variables only; the file has no field for them. Set them where the
service gets its environment (for the systemd unit, an `EnvironmentFile`).

## 2. Say what is logged (`project.json`)

```json
{"log_groups": [
  {"id": "tanks-1s", "select": {"include": ["Plant A/PLC1/*"]},
   "trigger": {"kind": "interval", "every_ms": 1000},
   "destination": "historian", "table": "tanks"},
  {"id": "pumps", "select": {"include": ["Plant A/PLC1/RUN", "Plant A/PLC1/SPEED"]},
   "trigger": {"kind": "on_change", "deadband": 0.5},
   "destination": "files", "table": "pumps", "layout": "wide",
   "columns": {"Plant A/PLC1/RUN": "running", "Plant A/PLC1/SPEED": "speed_rpm"}}
]}
```

Then reload.

| Layout | Table |
|---|---|
| `narrow` (default) | one row per tag: `time`, `tag`, `value` (number), `text`, `quality` |
| `wide` | one row per firing: `time` and one column per tag; list the tags exactly |

A table is created when it is missing (`"create_table": false` to require an existing one). A database user needs
`SELECT`, `INSERT` and `UPDATE` on the logger's own table `opencap_logger_state`, `INSERT` on the logged tables, and
`CREATE` if opencap should make them.

Example query on a narrow table:

```sql
SELECT time, value FROM tanks WHERE tag = 'Plant A/PLC1/LEVEL' AND quality = 'good' ORDER BY time;
```

### Triggers: when a group logs

| `trigger` | Logs |
|---|---|
| `{"kind": "interval", "every_ms": 1000}` | every tag of the group, once a period (100 ms to 24 h) |
| `{"kind": "on_change", "deadband": 0.5, "heartbeat_ms": 60000}` | the tags that moved by more than the deadband (all of them in a `wide` table); `heartbeat_ms` logs again after that long without a row |
| `{"kind": "condition", "when": <condition>}` | every tag of the group each time the condition **turns true** |
| `{"kind": "condition", "when": <condition>, "mode": "while_true", "every_ms": 1000}` | every tag, **at once when the condition turns true and then every period while it stays true** |

A **condition** compares one tag with a value, or joins two such comparisons with `and` or `or`. It is written out in full, so
that it is checked when the configuration loads and edited as plain fields on the Data Logger page:

```json
{"tag": "Plant A/PLC1/RUN", "op": "==", "value": true}
{"and": [{"tag": "Plant A/PLC1/LEVEL", "op": ">=", "value": 80.5},
         {"tag": "Plant A/PLC1/MODE", "op": "!=", "value": "manual"}]}
```

- `tag` is the exact path `Channel/Device/Tag` (derived tags too), no pattern. `op` is `==`, `!=`, `<`, `<=`, `>` or `>=`. `value` is a
  number, `true`/`false` or a text; a text or a bool is compared with `==` and `!=` only. A bool tag compares with `1` and `0` too.
- **A tag whose quality is not good makes its comparison false**, whatever the operator (`!=` too), and a value of another kind than
  the one it is compared with (a text against a number) is false as well. Nothing extra is logged for it. A condition that
  falls because of a communication fault and holds again afterwards is an edge like any other: a `rising` group logs when it recovers.
- A condition that is already true when the logger starts (or when a reload restarts it) and whose tag has a good value is **not**
  an edge; a `rising` group does not log it. A tag that has not been read yet counts as false, so after a restart of the node the
  first reading that makes the condition true is an edge.
- The logger looks at a condition when the tag store reports a change of one of its tags, and reads the values as they are at that
  moment; a pulse shorter than the logger's own reaction time (a fraction of a millisecond when it is idle) can be missed.
- A group whose condition names a tag that is not in the configuration does not run; the Data Logger page and
  `/api/v1/logger/status` say which tag. Renaming a tag that a condition names renames it there too; deleting it is refused while a
  condition names it (as for alarms and derived tags).

### Run only while a condition holds: `run`

```json
{"id": "batch-log", "select": {"include": ["Plant A/PLC1/*"]}, "trigger": {"kind": "interval", "every_ms": 1000},
 "destination": "historian", "table": "batch",
 "run": {"start": {"tag": "Plant A/PLC1/BATCH_RUNNING", "op": "==", "value": true}}}
```

Without `run` a group always runs. With `run.start` alone it runs exactly while the condition holds. With `run.stop` as well it
starts when `start` turns true and goes on until `stop` is true; a `start` that is still true after a stop does not start it
again, only its next turn from false to true does. While a group is not running it logs nothing (no interval row, no change, no
heartbeat, no edge). When it starts, an on-change group logs everything it sees once, as at the start of the logger, and an interval
group's first row comes one period later; a `while_true` group logs at once. The group's state on the page is "Waiting for its start
condition", and `active` in `/api/v1/logger/status` is `false`. A start condition that is true when the logger starts runs the
group at once.

### Keeping the database small: `retain_days`

```json
{"id": "tanks-1s", "select": {"include": ["Plant A/PLC1/*"]}, "trigger": {"kind": "interval", "every_ms": 1000},
 "destination": "historian", "table": "tanks", "retain_days": 90}
```

Rows older than `retain_days` (by the group's time column) are deleted, for every kind of destination:

- **PostgreSQL, SQLite and ODBC**: the rows of the table whose time is older than the cutoff, 10 000 at a time (at most 500 000 per
  table in a pass, the rest in the next one) so a pass never holds a lock for long. A table or column that does not exist yet is
  skipped. ODBC uses the `DELETE` of the database's dialect (`LIMIT`, `TOP`, `ROWNUM`, or a subselect of the row's address); for a
  `generic` dialect it is one plain `DELETE`.
- **CSV**: a finished file `<table>-<UTC start>.csv` (see section 5) is deleted when **its last row** is older than the cutoff. The
  file being written (`<table>.csv`) is never deleted, nor is a link, a directory, a file of another table or anything else that is
  not named like a finished file of a table with `retain_days`; a file whose last row cannot be read as a time is kept (the log says
  `logger.prune_unreadable`). `keep_files` is a separate limit and both apply.

The node looks at most once an hour and logs `logger.pruned` with the count. Without `retain_days` nothing is ever deleted. Several
groups may write one table: give them the same `retain_days`, or the smallest one wins.

**A clock that jumps does not delete young rows.** The cutoff is the node's clock minus `retain_days`, and a clock that has stepped
forward (NTP, a manual change, a virtual machine that was suspended) would make the next pass delete rows that are not old at all.
So before every pass the node compares how far the wall clock has moved with how far the monotonic clock has moved since the last
pass; when they differ by more than `logger.prune_step_limit_s` (default 3600, in `node.yaml`) **the pass is skipped**: nothing is
deleted, `logger.prune_skipped` is logged and the destination's status shows it:

```json
"retention": {"rules": 2, "passes": 14, "skipped": 3, "last_skip": {"time": "2026-12-03T09:00:00.000Z", "drift_s": 172800.0},
              "holding": true, "step_limit_s": 3600, "last_pass": "2026-12-02T08:00:00.000Z"}
```

A step that stays is skipped on every pass (once an hour), compared with the last pass that was allowed. The passes go on by
themselves when the clock is back within the limit; if it stays away for 24 hours the new clock is taken as the truth
(`logger.prune_clock_accepted`), so that a node whose clock was corrected for good does not stop pruning for ever. A restart of the node starts
without a reference: its first pass is allowed, so keep the clock disciplined (NTP/chrony) on a node that logs with retention on.

## 3. When something is wrong

- The database cannot be reached, the login fails, a table or a right is missing: the rows wait; the log says
  `logger.disconnected` once with the reason, and `logger.connected` when it works again.
- The database refuses a row for what it is (a constraint, a type): that firing is moved to
  `<destination>.rejected.jsonl` in the outbox directory and logged as `logger.rows_rejected`; the others go on.
- The outbox directory is `logger/` next to the MQTT outbox (`saf.path`); `logger.outbox_dir` moves it. Include it in
  backups only if you need the rows that are still waiting.

## 4. ODBC (SQL Server, MySQL, Oracle, ...)

Like the KEPServerEX DataLogger, the node reaches the database through an ODBC data source. Install the driver manager and the
driver on the node (Linux: `unixodbc` and, for example, `odbc-postgresql` or Microsoft's `msodbcsql18`), define the data source
in `/etc/odbc.ini` (a *System DSN* on Windows), and name it in `node.yaml`:

```yaml
logger:
  destinations:
    mes:
      type: odbc
      dsn: PlantHistorian
      user_env: OPENCAP_ODBC_USER
      password_env: OPENCAP_ODBC_PASSWORD
```

- Or give a whole connection string, login included, in an environment variable: `connection_string_env: OPENCAP_MES_CONNECTION`.
- A project cannot choose the data source: only `node.yaml` and the node's own `odbc.ini` say where data goes.
- `dialect: auto` finds the database by its driver; set it (`sqlserver`, `mysql`, `oracle`, `postgres`, `sqlite`, `generic`) if the
  driver names it in an unusual way.
- The rows and the position are written in one transaction, so no row is lost or repeated. A driver without transactions
  (a text-file or dBase driver) is refused unless you set `at_least_once: true`.
- `batch_rows` (rows per statement) is 500 for PostgreSQL and SQLite and **1 for the other databases** unless you set it: a
  driver may continue past a failed row of an array and say nothing, and the node cannot tell. Raise it only after trying
  your driver with a bad row.
- `text_encoding: auto` sends text as UTF-16 on Windows and to SQL Server and as UTF-8 elsewhere (the PostgreSQL driver
  cannot take UTF-16 in this process); set `utf8` or `utf16` if your driver shows garbled non-ASCII text.
- A text longer than 4000 bytes into Oracle or a `generic` database is a refused row (it goes to `.rejected.jsonl`).
- This needs a build with ODBC (`--features logger-odbc`; the container image with `--build-arg ODBC=1`). Without it the
  destination loads and shows "this build has no ODBC support" while its rows wait.

## 5. CSV files

`<directory>/<table>.csv` is being written; `<table>-<UTC start>.csv` files are finished and never change again, so
they are safe to copy or move away.

## Not available yet

A trigger at a time of day.

## Coming from KEPServerEX

`opencap-engine import-kep` turns the log groups of a KEPServerEX project into log groups here: their tags, an interval or
on-change trigger, the table name and a destination. They are imported **disabled**, and the data source name, user name and
password of a KEPServerEX log group are **never copied**; define the destinations in `node.yaml` (the import report gives
the text to start from) and enable the groups. What is and is not carried over, and what is unverified, is in
[Import from KEPServerEX](../import/index.md#data-logger-log-groups).
