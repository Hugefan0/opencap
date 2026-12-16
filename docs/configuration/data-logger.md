# Data logger (SQL and CSV)

opencap can log tag values to **CSV files**, a **SQLite** file, **PostgreSQL** or any database with an **ODBC** driver (SQL
Server, MySQL, Oracle, ...), on an interval or on change. It is the counterpart of the KEPServerEX DataLogger plug-in.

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

### Keeping the database small: `retain_days`

```json
{"id": "tanks-1s", "select": {"include": ["Plant A/PLC1/*"]}, "trigger": {"kind": "interval", "every_ms": 1000},
 "destination": "historian", "table": "tanks", "retain_days": 90}
```

Rows of the table older than `retain_days` (by the group's time column) are deleted, **PostgreSQL and SQLite only** (a CSV
destination keeps `keep_files` files instead; an ODBC destination is not pruned: use the database's own job). The node
looks at most once an hour, deletes 10 000 rows at a time (at most 500 000 per table in a pass, the rest in the next one)
so a pass never holds a lock for long, skips a table that does not exist yet, and logs `logger.pruned` with the row count.
Without `retain_days` nothing is ever deleted. Several groups may write one table: give them the same `retain_days`, or the
smallest one wins.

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

Start and stop triggers and triggers on a condition; pruning of ODBC destinations.

## Coming from KEPServerEX

`opencap-engine import-kep` turns the log groups of a KEPServerEX project into log groups here: their tags, an interval or
on-change trigger, the table name and a destination. They are imported **disabled**, and the data source name, user name and
password of a KEPServerEX log group are **never copied**; define the destinations in `node.yaml` (the import report gives
the text to start from) and enable the groups. What is and is not carried over, and what is unverified, is in
[Import from KEPServerEX](../import/index.md#data-logger-log-groups).
