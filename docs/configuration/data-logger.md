# Data logger (SQL and CSV)

OpenTag can log tag values to **CSV files**, a **SQLite** file, **PostgreSQL** or any database with an **ODBC** driver (SQL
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
      user_env: OPENTAG_PG_USER          # names of environment variables
      password_env: OPENTAG_PG_PASSWORD
      tls: true                          # the default; ca_file: /etc/opentag/ca.pem for a private CA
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
`SELECT`, `INSERT` and `UPDATE` on the logger's own table `opentag_logger_state`, `INSERT` on the logged tables, and
`CREATE` if OpenTag should make them.

Example query on a narrow table:

```sql
SELECT time, value FROM tanks WHERE tag = 'Plant A/PLC1/LEVEL' AND quality = 'good' ORDER BY time;
```

### System tags in a log group

`"system": true` in `select` also logs the `_System` and `_Statistics` tags of the devices whose tags are selected, and a path such as `Plant A/PLC1/_System._Error`
logs one of them, also in a wide table. A condition can look at one: `{"tag": "Plant A/PLC1/_System._Error", "op": "==", "value": true}`. The switch is not for
wide tables, which need a column per tag. The statistics change with every poll, so with `on_change` they write a row each time; `"exclude": ["**/_Statistics.*"]`
keeps them out. The other patterns are those of the [streams](streams.md#system-tags), but a log group cannot take the tags of north agents and streams.

### Triggers: when a group logs

| `trigger` | Logs |
|---|---|
| `{"kind": "interval", "every_ms": 1000}` | every tag of the group, once a period (100 ms to 24 h) |
| `{"kind": "on_change", "deadband": 0.5, "heartbeat_ms": 60000}` | the tags that moved by more than the deadband (all of them in a `wide` table); `heartbeat_ms` logs every tag again after that long without a row of any tag of the group |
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
      user_env: OPENTAG_ODBC_USER
      password_env: OPENTAG_ODBC_PASSWORD
```

- Or give a whole connection string, login included, in an environment variable: `connection_string_env: OPENTAG_MES_CONNECTION`.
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

## Reading the values back: `GET /api/v1/history`

Values logged to a **SQLite** destination can be read through the API, with any account, without a database client. The group must be
narrow (the default layout). PostgreSQL, ODBC and CSV destinations are not read by the node: query the database or open the files.

The **[Trends](../web-ui.md#trends)** page of the web UI draws them. What it can show follows from the group:

- **by time:** a stretch without rows is a gap in the line, so the interval is also how soon a gap is seen;
- **on change:** the last value holds until the next row. Set `heartbeat_ms` if a stop of the engine should show as a gap: then the group
  has a row at least that often, of one tag or another, and a stretch without any is a gap. Give such a group a table of its own;
- **`quality`** other than `any` leaves rows out, so a stretch of bad quality looks like one without values. In an on-change group the
  last value then stands for hours of bad quality too: the page draws it dashed, as it does for a group with `run` and no heartbeat;
- **`retain_days`** is how far back a trend goes. For a trend over weeks a second, slower group that keeps more is cheaper than one
  fast group: the page takes the finest group that keeps the whole range, and lets the user choose another.

```
GET /api/v1/history?tag=Plant%20A/PLC1/LEVEL&from=2026-03-01T10:00:00Z&to=2026-03-01T11:00:00Z
GET /api/v1/history?tag=Plant%20A/PLC1/LEVEL&from=2026-03-01T00:00:00Z&to=2026-03-02T00:00:00Z&interval=5m&agg=min,max,avg
```

The first returns the rows (`time`, `value`, `text`, `quality`), oldest first; the second one bucket per five minutes with the
`min`, `max` and `avg` of the good values in it, and `not_good`, the number of rows whose quality was not `good`:

```json
{"tag": "Plant A/PLC1/LEVEL", "logger": "tanks", "table": "plant", "interval_s": 300, "limit": 1000, "retain_days": 30,
 "buckets": [{"start": "2026-03-01T00:00:00.000000Z", "min": 11.8, "max": 13.1, "avg": 12.4, "not_good": 0}],
 "next_cursor": null}
```

- `logger=<group id>` says which group to read; leave it out when only one enabled SQLite group logs the tag (the node says which
  groups when there are several).
- `interval` is `30s`, `5m`, `1h` or `1d` (whole seconds, 1 s to 366 d); buckets start on multiples of it since 1970-01-01 UTC, and a
  bucket with no rows is left out. `agg` is any of `min,max,avg,first,last,count,end,quality`; `end` and `quality` are the
  value and the quality of the last row of the bucket.
- `before=true` adds `before`, the last row before the range: with an on-change group it is the value that held when the range began.
- `silent=5m` adds `silent`, the stretches of more than five minutes in which the table got no row of any tag.
- `GET /api/v1/history/tags` lists the tags that can be read back, with the groups that write each and how (`q=` searches).
- Every answer is bounded: a range of at most 366 days, at most 100 000 buckets in the range, and a page of at most 10 000 rows
  (default 1000) or 5000 buckets. When there is more, `next_cursor` is not `null`: repeat the request with `&cursor=<it>`. A request
  over a limit is a `400` that says which one.
- Rows older than `retain_days` are gone, so an old range is empty. Reading does not slow the logger down: the node reads the file on
  a separate read-only connection and stops a read after 5 s.

## Not available yet

A trigger at a time of day.

## Coming from KEPServerEX

`opentag-engine import-kep` turns the log groups of a KEPServerEX project into log groups here: their tags, an interval or
on-change trigger, the table name and a destination. They are imported **disabled**, and the data source name, user name and
password of a KEPServerEX log group are **never copied**; define the destinations in `node.yaml` (the import report gives
the text to start from) and enable the groups. What is and is not carried over, and what is unverified, is in
[Import from KEPServerEX](../import/index.md#data-logger-log-groups).
