# Data logger (the KEPServerEX DataLogger equivalent)

Status: draft v1 (D-284, API D-285, page D-286; ODBC D-442; CSV and ODBC retention and the clock guard D-550 and D-551; condition
triggers and run windows D-552 and D-553). Config types: `opencap-core::config::logger`. Engine and sinks:
`engine/north/datalogger` (`opencap-datalogger`).

The logger writes selected tag values to **CSV files**, a **SQLite** database, **PostgreSQL**, or any database with an
**ODBC** driver, on an interval, on change or on a condition. Every row goes through a store-and-forward outbox first, so a database that is down loses nothing: the rows
wait and are written, in order, when it is back. The logger reads the tag store only; it depends on no driver crate and
on no write path to a device (a test walks its dependency tree).

## 1. Destinations (node settings)

Where data may go is a property of the node, never of the project: a project file, which an admin can edit through the
API, cannot make a node send data to an address or a file of its own choosing. In `node.yaml`:

```yaml
logger:
  outbox_dir: data/logger              # default: logger/ in the directory of saf.path
  outbox_max_bytes: 536870912          # per destination, default 512 MiB
  destinations:
    historian:
      type: postgres
      host: 192.0.2.20
      port: 5432                       # default
      database: plant
      user_env: OPENCAP_PG_USER        # the NAMES of environment variables
      password_env: OPENCAP_PG_PASSWORD
      tls: true                        # default; ca_file: /path/ca.pem for a private CA
    local:
      type: sqlite
      path: data/log.sqlite
    files:
      type: csv
      directory: data/logs
      max_bytes: 10485760              # rotate at this size (default 10 MiB)
      max_age_s: 86400                 # or at this age (default one day, 0: size only)
      keep_files: 0                    # rotated files kept per table, 0: all
  prune_step_limit_s: 3600             # section 5a: 60 to 604800, default 3600
```

**Credentials come only from environment variables.** There is no field for a user name or a password; `user_env` and
`password_env` are variable names (a value that is not a variable name is a load error, which catches a pasted secret).
`tls: true` verifies the server certificate (system roots, or `ca_file`); `tls: false` has to be written out. Names are
slugs of 1 to 40 characters `[a-z0-9-]`.

## 1a. ODBC destinations

For a database without a destination of its own (SQL Server, MySQL, Oracle, and PostgreSQL by its ODBC driver), as the
KEPServerEX DataLogger reaches every database. The node goes through the system's driver manager (unixODBC on Linux,
odbc32 on Windows), which must be installed with the driver; the data source is the operator's, never the project's.

```yaml
    mes:
      type: odbc
      dsn: PlantHistorian              # a data source name of the node's odbc.ini (a System DSN on Windows)
      user_env: OPENCAP_ODBC_USER      # optional: the DSN may carry its own login
      password_env: OPENCAP_ODBC_PASSWORD
      dialect: auto                    # auto | postgres | sqlserver | mysql | oracle | sqlite | generic
      login_timeout_s: 10              # 1 to 300
      query_timeout_s: 30              # 1 to 3600
      batch_rows: 500                  # rows in one array insert; unset: 500 for postgres and sqlite, else 1 (see "Writing")
      text_encoding: auto              # auto | utf8 | utf16 (see "Writing")
      at_least_once: false             # see "Transactions"
    erp:
      type: odbc
      connection_string_env: OPENCAP_ERP_CONNECTION   # the whole string, login included, in the environment
```

- **Exactly one** of `dsn` and `connection_string_env`. `user_env` and `password_env` go with `dsn` only; a connection
  string carries its own login. There is no field for a user name, a password or a string: they are names of variables, and
  a value that is not a variable name is a load error.
- **A `dsn` is a name**, 1 to 64 characters of `[A-Za-z0-9_. -]`. A `;`, `=` or `{` is a load error: it could add a
  `SERVER=` or a `DRIVER=`. The node connects the DSN with `SQLConnect` (name, user and password as arguments of their own),
  so nothing in a value is ever parsed as a connection string.
- **`target`** (API, section 8) is `odbc:<dsn>`, or a fixed text for a connection string; never the string, a user or the name
  of a variable.
- **`dialect: auto`** asks the driver for the name of the database when it connects. The dialect fixes the column types,
  the quoting (`"name"`, backticks for MySQL), the statement that makes a missing table and how a time is written. A
  database that is none of the listed ones is `generic` (ANSI types, `varchar(4000)` for text; a longer text is a refused
  row).
- `schema.table` is allowed (as for PostgreSQL), but not when `dialect` is set to `sqlite`, which has no schemas (`a.b`
  there is a table of an attached database, and a typo). Names are quoted: on Oracle they are case-sensitive, lower case as
  in the group.

| | postgres | sqlserver | mysql | oracle | sqlite | generic |
|---|---|---|---|---|---|---|
| time (UTC) | timestamptz | datetime2(6) | datetime(6) | timestamp(6) | TEXT (ISO-8601) | timestamp |
| text | text | nvarchar(max) | longtext | varchar2(4000) | TEXT | varchar(4000) |
| float | double precision | float | double | binary_double | REAL | double precision |
| bool | boolean | bit | tinyint(1) | number(1) | INTEGER | smallint |
| int64 | bigint | bigint | bigint | number(19) | INTEGER | bigint |
| uint64 | numeric(20,0) | decimal(20,0) | decimal(20,0) | number(20) | TEXT | decimal(20,0) |

**Writing.** Every value is sent as text and the database converts it; PostgreSQL gets a `CAST(? AS type)` for each column
but text, Oracle a `TO_TIMESTAMP` for the time. A firing's rows go as array inserts of `batch_rows`.

- **`batch_rows` and a refused row.** An ODBC driver may carry on past a parameter set that failed and report success, marking
  the failed sets only in a status array; the rows would then be missing while the position moves on. The node does not read
  that array (odbc-api does not bind it and this crate has no `unsafe`), so the default is long only for the databases whose
  driver is tested to fail the whole array (PostgreSQL by `psqlodbc`, SQLite): 500 for them and **1 for every other
  database**. Setting a longer `batch_rows` on SQL Server, MySQL or Oracle is the operator's decision, to be made after
  checking how that driver treats a failed row of an array.
- **`text_encoding`.** Text goes as UTF-16 (`utf16`, SQL_C_WCHAR) or UTF-8 (`utf8`, SQL_C_CHAR); times and numbers always go
  narrow. `auto` is `utf16` on Windows, where a narrow value is read in the client's ANSI code page, and for `sqlserver`,
  whose driver reads it in the locale (not UTF-8 in a container without one); otherwise `utf8`, because the PostgreSQL
  driver converts wide text with the C library's locale, and a process that never set one (this node) fails on the first
  character beyond ASCII.
- **Oracle.** The session is set to `NLS_NUMERIC_CHARACTERS = '.,'` when it connects: a text number follows that setting, and
  `'12.5'` is ORA-01722 (class 22, a refused firing) on a session with a comma for the decimal point. Tables are made before the
rows, each outside the transaction of the rows (some drivers refuse DDL in one, and MySQL and Oracle commit by themselves);
where the database has no `CREATE TABLE IF NOT EXISTS` (Oracle, generic) the node looks first and makes the table on SQLSTATE
`42S02`.

**Transactions.** The rows of a write and the position (`opencap_logger_state`, section 5) are one commit, so section 5 holds
as for PostgreSQL. A driver that reports no transactions is refused, with the reason in the status, because "no
duplicates" cannot hold on it; `at_least_once: true` accepts it. Each array insert then commits by itself and the
position is saved after every firing, so a crash or an outage repeats at most the rows of the firing being written. A firing
that is refused part-way is moved to the refused-rows log but the rows of it that were already inserted stay in the table.

**Errors.** SQLSTATE class 22 (data) or 23 (constraint) means the rows are refused (section 5). The SQLite driver reports
everything as `HY000`; there the driver's own code (SQLite's result code 18, 19, 20 in the low byte) is used. Every other error
(connection, login, timeout, deadlock, missing table or column, permission) keeps the rows and is retried. A driver that
reports a refused row as `HY000`, as other drivers than SQLite may, keeps the rows and retries: the status shows the last error
and the backlog route the firing, and it blocks that destination until the cause is removed.

**Build.** `cargo build --features logger-odbc` (the engine) or `--features odbc` (the crate), with the headers of the driver
manager (`unixodbc-dev`). Without the feature an ODBC destination loads and its sink answers "this build has no ODBC
support": the rows wait. The container image takes `--build-arg ODBC=1 --build-arg FEATURES="--features logger-odbc"`.

## 2. Log groups

`project.json`, key `log_groups` (left out while empty):

```json
{"log_groups": [
  {"id": "tanks-1s", "select": {"include": ["Plant A/PLC1/*"]},
   "trigger": {"kind": "interval", "every_ms": 1000},
   "destination": "historian", "table": "plant.tanks"},
  {"id": "pumps", "select": {"include": ["Plant A/PLC1/RUN", "Plant A/PLC1/SPEED"]},
   "trigger": {"kind": "on_change", "deadband": 0.5},
   "destination": "files", "table": "pumps", "layout": "wide",
   "columns": {"Plant A/PLC1/RUN": "running", "Plant A/PLC1/SPEED": "speed_rpm"}}
]}
```

| Field | Rule |
|---|---|
| `id` | slug of 1 to 40 characters, unique. |
| `name`, `description` | free text, at most 120 and 500 characters. |
| `enabled` | default `true`. |
| `select` | which tags, with the patterns of the streams (`docs/rfc/0006`, section 3): `include`, `exclude`, `system`, `quality` (`any`, `good`, `not_bad`). Derived tags are tags. Events cannot be logged. |
| `trigger` | `{"kind": "interval", "every_ms": N}` (100 to 86 400 000), `{"kind": "on_change", "deadband": D, "heartbeat_ms": H}` (`D >= 0`, default 0; `H` optional, 1000 to 86 400 000) or `{"kind": "condition", "when": C, "mode": "rising" \| "while_true", "every_ms": N}` (section 4a; `every_ms` with `while_true` only, and then required). |
| `run` | `{"start": C, "stop": C}` (`stop` optional): the group runs only inside this window (section 4b). Absent: always. |
| `retain_days` | 1 to 36 500: rows (CSV: finished files) older than this are deleted (section 5a). Absent: never. |
| `destination` | the name of a node destination; unknown: the configuration does not load. |
| `table` | `table` or `schema.table` (PostgreSQL only), each part `[A-Za-z_][A-Za-z0-9_]{0,62}`. For CSV it names the files. |
| `layout` | `narrow` (default) or `wide`. |
| `time_column` | default `time`. |
| `columns` | narrow: renames of `tag`, `value`, `text`, `quality`. wide: `{tag path: column name}`. |
| `create_table` | default `true`: the table is created when it is missing. `false`: it must exist with these columns. |

Two groups may share a table only when they write the same columns. At most 200 groups and 20 000 selected tags a node.

## 3. Rows

**Narrow**: one row per tag and firing.

| column | type | content |
|---|---|---|
| `time` | timestamp with time zone | when the group fired (UTC) |
| `tag` | text | `Channel/Device/Tag` |
| `value` | double precision | numbers; bools as 0 and 1; empty for text, arrays and a value that is not good |
| `text` | text | text values, arrays as JSON, and 64-bit integers beyond 2^53 exactly; else empty |
| `quality` | text | `good`, `bad_comm`, `bad_config`, `bad_decode`, `stale` |

**Wide**: one row per firing, `time` and one column per tag, typed by the tag's data type: bool `boolean`, 16- and
32-bit integers and int64 `bigint`, uint64 `numeric(20)`, floats `double precision`, text `text`; an array tag is one
`text` column holding the JSON list (D-471). A value that is not
good is empty (NULL). Wide needs exact tag paths in `include` (no patterns); the column of a tag is `columns[path]`, by
default the tag name in lower case with everything but `[a-z0-9_]` replaced by `_`; two tags with one column name is a
load error.

`quality` in `select` filters the rows of a narrow group; a wide row always has all its columns.

A value that is not a finite number is empty. SQLite stores the same columns (times as ISO-8601 text, booleans as 0/1,
uint64 as text).

## 4. Triggers

- **interval**: the first row one period after the start; one row (set) per period; a missed period is skipped, never
  made up in a burst. Nothing is logged until at least one of the group's tags has been read once.
- **on_change**: a tag is logged when its quality changes between good and not good (or between kinds of bad), or its
  good value moves by more than `deadband` (absolute) from the value last logged; text and bools on any difference; the
  first good value is logged. In `wide`, any such change logs one row with all the group's tags. `heartbeat_ms` logs the
  group again after that long without a row.
- **condition** (4a): every tag of the group when a condition turns true, or at once and then every period while it holds.

Rows are made from the tag store, so scaling is applied.

### 4a. Conditions

A condition is `C ::= T | {"and": [T, T]} | {"or": [T, T]}` with `T ::= {"tag": "Channel/Device/Tag", "op": O, "value": V}`,
`O` one of `==`, `!=`, `<`, `<=`, `>`, `>=`, and `V` a number, a bool or a text (at most 200 characters). The form is closed on
purpose: it is validated when the configuration loads (an exact tag path with no pattern; a bool or a text only with `==` and `!=`;
`and` and `or` take exactly two terms), it is stored and written back as it was (an integer stays an integer), and the page edits
it as fields. (The derived tags' expression language lives in `opencap-streams` and binds names to inputs; a condition that names
its tags and cannot hold a statement is simpler to check and to show, D-553.) Whether the tags exist is known when the logger
starts: a group whose condition names a tag that is not in the running configuration is reported (`error` in the status) and does
not run.

A term is **true** only when the tag's quality is `good` and its value compares: a number against `Int`, `UInt`, `Float` and a bool
(as 1 and 0), a bool against a bool or a number (non-zero is true), a text against a text. A tag that is not good (`bad_comm`,
`bad_config`, `bad_decode`, `stale`, never read), not there, not a number (`NaN`) or of another kind than the value is **false**, for
every operator including `!=`. A condition that is false logs nothing and is never an error.

`mode: rising` logs one firing (every tag of the group, as an interval firing does) each time the condition turns from false to
true. `mode: while_true` logs a firing at once at that edge, then one every `every_ms` while it holds (a missed period is skipped);
when it turns false nothing more is logged. The starting point is what the conditions say when the logger starts or restarts at a
reload: a condition that is true then, with a good value, is not an edge (a `while_true` group's first row is one period later); a
tag not yet read is false, so the first reading that makes it true is an edge. A tag that goes bad and comes back is false and then
true: an edge. The condition is looked at when the tag store reports a change of one of its tags (and at each period of a
`while_true` group), against the store's values at that moment.

### 4b. Run window

`run.start` alone: the group runs exactly while `start` holds. With `run.stop`: it starts when `start` turns true (a `start` that is
true when the logger starts counts as that turn) and ends when `stop` holds; `stop` wins when both hold, and a `start` that is
still true after a stop does not start it again. While it is not running a group logs nothing: no interval row, no change, no
heartbeat, no edge (a condition keeps its state, so an edge that came while the window was closed is not logged when it opens). When
it starts, an on_change group logs what it sees as at the start of the logger, an interval group's first row is one period later
and a `while_true` group logs at once if its condition holds; when it ends its timers stop. The status shows `active`.

## 5. Store and forward

Each destination has its own outbox (the SQLite outbox of the MQTT link, `docs/decisions.md` D-016, one file per
destination in `logger.outbox_dir`): a firing is appended there and the destination's writer takes the oldest rows,
writes them and removes them. So:

- **Nothing is lost** while a destination is down, up to `outbox_max_bytes`; beyond it the oldest rows are dropped,
  counted and logged (as the MQTT outbox does).
- **Order is kept**: rows are written strictly in the order they were made.
- **No duplicates**: each destination remembers the last outbox row it has written. PostgreSQL and SQLite keep it in
  the table `opencap_logger_state`, in the same transaction as the rows; CSV in a state file written after the data is
  on disk, and a restart cuts off anything beyond it. (Delete an outbox file and the destination starts over with it.)
- The writer retries after 1 s, doubling to 30 s.

A firing the database refuses for what it is (a data or constraint error, SQLSTATE class 22 or 23) is moved to
`<destination>.rejected.jsonl` in the outbox directory, counted and logged, so one bad row cannot block the rest. Any
other error (connection, login, missing table, permission) keeps the rows and retries.

A reload keeps the outboxes; rows already queued are written with the table and columns they were made for. Removing a
destination leaves its outbox file in place.

## 5a. Retention (`retain_days`) and the clock

A group with `retain_days` has the rows (CSV: the finished files) of its table older than that many days, by the group's time column,
deleted, at most once an hour by each destination, in every destination type. PostgreSQL and SQLite: `DELETE ... LIMIT`-style chunks
of 10 000 rows (`ctid`/`rowid` subselect), at most 50 chunks (500 000 rows) per table and pass. ODBC: the `DELETE` of the dialect
(`odbc_dialect::prune_sql`: a `ctid`/`rowid` subselect for PostgreSQL and SQLite, `LIMIT` for MySQL, `TOP (n)` for SQL Server,
`ROWNUM <= n` for Oracle, one unbounded `DELETE` for `generic`), the cutoff sent as a text cast to a time as the column is written
(`CAST(? AS timestamptz)`, `datetime2(6)`, `DATETIME(6)`, `TO_TIMESTAMP`, `timestamp`), each chunk its own transaction; a missing table
or column (`42S02`, `42S22`, `42P01`, `42703`, or `HY000` saying so) is skipped. CSV: a finished file `<table>-<UTC start>[-n].csv`
whose **last record** is older than the cutoff is deleted; the file is read once (a quote-aware pass over its first cells, so a text
with a line break is not taken for a record) and only when the start in its name is already older than the cutoff. Never deleted: the
current file `<table>.csv`, a link, a directory, a file that is not named like a finished file of a table with a rule, and a file
whose last record cannot be read as a time (`logger.prune_unreadable`); a file with a header and no record is dated by its name. A
file that cannot be deleted is logged (`logger.prune_failed`) and does not make the destination unavailable.

**The cutoff is the node's wall clock minus `retain_days`, and the wall clock can step.** `sink::prune::PruneGuard` (one per process,
so a reload does not forget) is asked before every pass. It keeps the wall and the monotonic time of the last allowed pass; the pass
is **refused** when `(wall now - wall then) - (mono now - mono then)` is more than `logger.prune_step_limit_s` away from zero, in
either direction. A refused pass deletes nothing, is counted, logged (`logger.prune_skipped`, with the drift) and shown in the
destination's status under `retention`: `rules`, `passes`, `skipped`, `last_pass`, `last_skip {time, drift_s}`, `holding`,
`step_limit_s`. The reference is not moved by a refused pass, so a step that stays is refused at every pass; the passes go on when
the drift is back within the limit, and after **24 hours** of refusals (from the first) the new clock is taken as the truth
(`logger.prune_clock_accepted`). The first pass of a process has nothing to compare with and is allowed. The clocks are injected
(`Clock`), so the tests move the wall clock by days without waiting: `tests/retention.rs`, `clock_audit.rs`.

## 6. CSV files

`<directory>/<table>.csv` is the current file, with a header row (RFC 4180 quoting, UTF-8, `\n`). At `max_bytes` or
`max_age_s`, or when the columns change, it is renamed atomically to `<table>-<UTC start>.csv` (a number is appended
when that name exists; a file is never overwritten) and a new current file starts. A rotated file is complete: nothing
writes it again. `keep_files` removes the oldest rotated files of the table beyond that count; `retain_days` (5a) removes the ones whose last
record is old.

## 7. Events and status

Log lines: `logger.connected`, `logger.disconnected` (warning, once per outage), `logger.rows_rejected`,
`logger.config_failed`, `logger.outbox_failed`, `logger.rotated`, `logger.pruned`, `logger.prune_skipped` (warning, the clock
guard of 5a), `logger.prune_clock_accepted`, `logger.prune_unreadable`, `logger.prune_failed`. A disconnection is a state change: the log's flood
control never drops it. Status (API, section 8): per destination connected, queued rows and bytes,
age of the oldest, written, rejected, dropped, last error, `retention` (5a); per group rows made and the time of the last, `active`
(inside its run window; `null` without one) and `condition` (whether the condition of its trigger held at the last look; `null`
without one).

## 8. API

`/api/v1/logger/...` (D-285; contract in `api/openapi.json`). Any token reads; changing groups needs an admin token and
the `If-Match` revision, as for alarm definitions and streams.

| Route | What |
|---|---|
| `GET /logger/status` | The running logger: `{running, reason?, destinations: [...], groups: [...]}`; the fields of section 7. It describes the configuration loaded at the last reload; `running` is false, with the reason, when the node has no destination. |
| `GET /logger/destinations` | The node's destinations: `{name, type, target, used_by, running, status}`. Read only: `target` says where (`host:port/database`, a file, a directory), never a user, a password or the name of a variable. |
| `GET /logger/destinations/{name}/backlog?limit=` | The firings still waiting in the outbox of the destination, oldest first (`id`, `group`, `table`, `rows`, `time`; `limit` 1 to 500, default 50), the destination's status, and the last firings the database refused (`rejected_recent`). 404 for a destination the running logger does not have. |
| `GET /logger/groups`, `GET /logger/groups/{id}` | The groups of the project and the revision (also as `ETag`). `supported` is always true. |
| `POST /logger/groups`, `PUT /logger/groups/{id}`, `DELETE /logger/groups/{id}` | Create (409 when the id exists), replace (404 when there is none) and delete one group. The new `project.json` is validated by loading the whole directory with it, so an enabled group that names a destination the node does not have (a disabled one may: an imported group does until its destination is defined, D-572), a trigger out of range or a wide layout with a pattern is a 422 that names the field and writes nothing. Audited as `logger.group.create`, `.update` and `.delete`; the change takes effect at the next reload. |

There is no route to create, change or delete a destination: where data may go is a node setting (section 1), so no
token and no project edit can make the node write to an address or a file of its own choosing. Deleting a group does
not delete what it queued: the firings stay in the outbox of their destination and are written.

## 9. Not in v1

Dialects beyond section 1a, and drivers that report refused rows as `HY000` (only SQLite's is told apart); a connection pool;
triggers at a time of day; conditions of more than two terms, nested, or between two tags; custom SQL. The retention `DELETE`s of SQL Server, MySQL, Oracle and `generic` ODBC destinations are generated and
tested as text only (D-550). (The import of KEPServerEX DataLogger log groups exists since D-572: `docs/import/index.md`; a disabled group may name a destination the node does not have yet, an enabled one may not.)
