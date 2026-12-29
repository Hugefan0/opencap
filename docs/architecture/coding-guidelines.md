# Coding guidelines

How the code of OpenTag is put together, where a new thing goes, and the rules it is written by. The rules of the project
(no real site data, no writes to a PLC outside RFC 0002, licences, pull requests) are in
[CONTRIBUTING.md](../../CONTRIBUTING.md) and come first.

Paths are from `engine/` unless they start with `docs/`, `api/`, `schema/`, `tests/` or `desktop/`. A name like
`crates/opentag-core/tests/list_edit.rs::every_list` is a file and a test or macro in it.

The one idea behind most of what follows: **a new thing is a new file and one line in a list.** When adding something means
finding five places that name its neighbours, the code is wrong, not the person who forgot the fifth. Then make the list first.

## Contents

1. [The parts and who may use whom](#1-the-parts-and-who-may-use-whom)
2. [Where to add what](#2-where-to-add-what)
3. [Rules for all code](#3-rules-for-all-code)
4. [Async, threads and time](#4-async-threads-and-time)
5. [Drivers](#5-drivers)
6. [The north side](#6-the-north-side)
7. [The API](#7-the-api)
8. [Changes of the project](#8-changes-of-the-project)
9. [The web UI](#9-the-web-ui)
10. [Safety guards](#10-safety-guards)
11. [Tests](#11-tests)
12. [Making a change](#12-making-a-change)

## 1. The parts and who may use whom

| Part | What it is | May use |
|---|---|---|
| `crates/opentag-shared` | What the desktop app uses too: files, locks, logs, an engine that another program starts ([ADR-0023](../adr/0023-shared-crate-and-child-engine.md)) | nothing of ours |
| `crates/opentag-core` | The configuration, the tag store, the driver trait, the worker of a channel, what drivers decode with, the write pipeline | shared |
| `crates/opentag-<protocol>` (`-bacnet`, `-dnp3`, `-iec104`) | A codec. No I/O, no knowledge of tags | nothing of ours |
| `crates/opentag-serial` | Serial lines and what stands in for them | core |
| `drivers/<name>` | One protocol towards devices | core, its codec, serial, and the driver it shares code with (`ab_logix`, `ab_pccc`, `modbus_tcp`) |
| `crates/opentag-drivers` | The registry: which drivers this build has | core, serial, every driver |
| `crates/opentag-north` | What every plugin of the north side needs: the plugin contract, the outbox, the MQTT link, the frame of a server | core |
| `north/<name>` | One way for values to leave: a server, a publisher, the logger, the alarms, the streams | core, `opentag-north`, its codec, and the crate whose data it carries (`north/opcua` the alarms, `north/datalogger` the streams); never a driver |
| `crates/opentag-api` | The HTTP API and the files of the web UI. It sees the engine only through the trait `EngineView` | shared, core, `north/alarms`, `north/streams` |
| `crates/opentag-engine` | The program: it puts the parts together and runs them | everything |
| `crates/opentag-testkit` | Test servers, guards, waiting | only in `[dev-dependencies]` |
| `crates/opentag-conformance` | Runs the vectors of `tests/conformance/` | core; only in `[dev-dependencies]` |
| `crates/opentag-plctag-sys`, `crates/opentag-ab-server` | The binding to the C library libplctag, for `drivers/ab_pccc_eip` alone, and its test server | nothing of ours |

An arrow never goes back. The core has a table of facts about the drivers and the settings of the servers, and none of their
code; a driver does not know the API; nothing knows the engine. What a lower part has to be told, it is handed as a value, a
function or a trait (`ConfigWriter::with_tag_check`, `EngineView`, `DriverFactory`).

## 2. Where to add what

Every row ends with a decision entry when a reader would ask why, and with its page in the user docs.

| You add | You write | You add a line to |
|---|---|---|
| **A driver** | a crate in `drivers/`, its `catalogue.json`, its tests | the six steps in [CONTRIBUTING.md](../../CONTRIBUTING.md#how-to-add-a-driver) |
| **A fact about drivers** | a column in `DriverInfo` with a value for every row | `DRIVERS` in `crates/opentag-core/src/config/drivers.rs` |
| **A parameter of a driver** | its reading with `Params` in the driver | `catalogue.json` of the driver (the UI builds its form from it); `docs/driver_params.md` and the page of the driver; for a byte order, non-normal floats or a serial line also its row of `DRIVERS` |
| **A driver whose devices can be looked for** | `src/discover.rs` with its `SEARCH`: the question and how to read an answer (`crates/opentag-core/src/discover.rs`) | `discovery()` in `crates/opentag-drivers/src/lib.rs` |
| **A driver that can write** | `src/write.rs` behind the feature `writes`, handed out by `Driver::as_writer` (RFC 0002); what its frame has to wait for goes into `Writer::prepare`, before the last look (D-753) | `WRITE_DRIVERS` in `crates/opentag-core/src/config/grants.rs`, after a decision of the owner |
| **Settings of the node** | a struct with its `validate()` in `crates/opentag-core/src/config/` | `PollerConfig`; the call of `validate()` in `node_model` (`config/loader.rs`) and in `crates/opentag-core/tests/config_conformance.rs`; `schema/node.schema.json` and `schema/poller.schema.json`; a fixture in `tests/conformance/config/valid/` that sets every key |
| **A server for SCADA clients** | a crate in `north/` that implements `Server`; its settings, as above | `all()` in `crates/opentag-engine/src/runtime/servers.rs`; its status in `crates/opentag-api/src/routes/north.rs` and `api/openapi.json`; `ui/northservers.js` |
| **Another agent of the north side** | a crate in `north/` that implements `NorthPlugin`; its settings, as above; one file in `crates/opentag-engine/src/runtime/` that implements `NorthAgent` | its field in `Poller` (`runtime.rs`); `Poller::agents()` in `runtime/agent.rs`; when it has an outbox, `agent_files` in `crates/opentag-core/src/config/outbox_layout.rs` |
| **A sink of the streams** | a struct with its own `check` in `crates/opentag-core/src/config/streams/connection.rs` and one in `sink.rs`; one file in `crates/opentag-engine/src/streams/sinks/` that implements `Sender`, with a `probe` that sends no data | the two enums there; `SinkSpec::accepts`; `TargetKind::of` in `north/streams/src/shape.rs`; `sender_for` in `crates/opentag-engine/src/streams/sinks.rs`; `schema/node.schema.json`, `schema/project.schema.json`; `SinkSpec` and `ConnectionList` in `api/openapi.json`; the form of the stream in `ui/index.html` and `ui/app.js`; `KINDS` in `ui/connections.js` with its texts |
| **A database for the sink `sql`** | its struct in `connection.rs`; a `Dialect` in `north/streams/src/table.rs`; one file in `streams/sinks/` that implements `Database` | the enum `ConnectionCfg`; `SinkSpec::accepts`; `sender_for`; `schema/node.schema.json`; `ConnectionList` in `api/openapi.json`; `connectionTypes` in `ui/app.js`; `KINDS` and `DATABASES` in `ui/connections.js` with its texts |
| **A list in the project** (like the streams or the alarms) | one `impl ListItem` in `crates/opentag-core/src/config/` | `ProjectV2` with its `validate`; `LoadedConfig` and `finalize_project` (`config/loader.rs`); `every_list!` in `crates/opentag-core/tests/list_edit.rs`; when its entries name tags, `SECTIONS` in `config/references.rs` and `Protect::from_project` in `config/import_merge.rs`; two routes made by `crates/opentag-api/src/routes/lists.rs`; `is_project_edit` in `crates/opentag-api/src/paths.rs`; `schema/project.schema.json`, `api/openapi.json` |
| **A route of the API** | the handler in the file of its resource in `crates/opentag-api/src/routes/` | `routes()` of that file, `routes::all` for a new file; `api/openapi.json`; for everything that is not a read, `paths.rs` (chapter 7) |
| **Something about a device in the API** | a function in the file of its kind in `crates/opentag-api/src/routes/devices/` (`running.rs`: what the engine has in memory, `probe.rs`: what is asked of the device, `tags.rs` and `groups.rs`: the project) | the enum `Part` in `crates/opentag-api/src/routes/devices.rs`; `api/openapi.json`; `paths.rs` as above |
| **Something the API asks the engine** | a method of `EngineView` **with a default** in `crates/opentag-api/src/view.rs`, implemented in `crates/opentag-engine/src/runtime/view.rs` | |
| **A page of the web UI** | `ui/<page>.js`, its markup in `ui/index.html`, its texts in `ui/i18n/en.json`, a test in `tests/ui/` | `FILES` in `crates/opentag-api/src/ui.rs`; the script tags of `ui/index.html`, before `app.js`; `tests=` in `tests/ui/run_all.sh` |
| **A command of the program** | its file in `crates/opentag-engine/src/` | the enum of commands in `main.rs` |
| **An event of the log** (INFO or above) | the line, called `<source>.<what>`; a test that expects it | its entry in `schema/events.json` (cause and fix; the rules are in [schema/README.md](../../schema/README.md#events)), then the page of the docs is made again |
| **A reason code** (`reason` of a log line, a refused write) | | the closed lists in `crates/opentag-core/src/reasons.rs`; its meaning in `reasons` of `schema/events.json` (not for `write.*`); for an error of a driver a rule in `classify` and a vector in `tests/conformance/reasons/`; for a refused write the enum `Code` in `crates/opentag-core/src/writes.rs` |

**What no test reminds you of:** the row of a sink or of a database in `api/openapi.json`; `Part` in `api/openapi.json`; `SECTIONS`,
`Protect::from_project` and `agent_files`; a key in `schema/` that no fixture sets; a step in `.github/workflows/` for a test that
needs a server.

When you add something that is not in this table, look for the list its neighbours are in. If there is none, there are now two
of a kind: make the list, and add a row here.

## 3. Rules for all code

**Files.** A module with files of its own is `name.rs` next to `name/`, never `mod.rs` (except the shared helpers of tests in
a folder below `tests/`: a file directly in `tests/` would be a test program of its own). One file is about one thing and
says in its first lines what that is and what its rules are. A file that has to be scrolled to be understood wants to be a
folder. Unit tests stand at the end of the file.

**Names** say what a thing is for, not how it is made. A test is named by the sentence it proves:
`a_standby_takes_no_new_tags`, not `test_standby_2`.

**Comments** say what the code cannot: the contract, the unit, the trap, the reason, with the number of the decision
(`D-424`). They describe the code as it is, not what it was before or will be. Short, plain sentences.

**Types.** One struct with its own `check` for each kind of a tagged configuration, not one struct with ten optional fields.
A closed set is an enum. Where each variant needs an answer of its own, its `match` has no `_` arm, so that the compiler lists
the places when it grows; `_` is for "none of these" and has to stay right for a variant nobody has thought of yet. Use `DType`
and its methods (`bits`, `bytes`, `int_range`), not its name as a text.

**Errors.** No `unwrap` or `expect` on anything that comes from outside: the wire, a file, a request. `expect` is for what this
code has just established, and its text says what that is. An error a person will read names the thing (`device "P/PLC"`), what
is wrong with it and, if it is not obvious, what to do. **The texts of errors and reasons that the vectors in
`tests/conformance/` hold are a contract:** the code follows them, never the other way round.

**What there is already.** Look here before you write a helper. Two copies of something are the moment to move it here.

| For | Use |
|---|---|
| reading `Device.params` | `opentag_core::params::Params` (`ab_logix`, `ab_pccc`, `modbus_rtu` and `opentag-serial` still read the map themselves: do not copy them) |
| turning bytes into values | `opentag_core::decode`, `opentag_core::dtypes` |
| the text of a socket error | `opentag_core::driver::io_error_text` |
| something the desktop app needs too | `crates/opentag-shared` ([ADR-0023](../adr/0023-shared-crate-and-child-engine.md)); it depends on almost nothing, and a test holds what |
| writing a whole file | `opentag_core::files::replace`, `replace_private` for a secret: a crash leaves the old file or the new one |
| something one program at a time may use | `opentag_shared::lock::FileLock` |
| the value of a secret that the configuration names | `opentag_core::secrets::value`, never `std::env::var`: the web UI keeps some in a file (D-745) |
| changing a block of `node.yaml` | `opentag-core/src/config/node_text.rs`: the rest of the file stays as it is |
| the certificates of a `ca_file` | `opentag_datalogger::sink::ca_file`: no error of it quotes the file |
| hexadecimal, a field of a CSV file | `opentag_core::text` |
| locking what threads share | `opentag_core::sync::{lock, rlock, wlock}` |
| numbers and texts in published payloads | `opentag_core::pyfmt`: the exact form is part of the contract |
| an answer of the API | `crates/opentag-api/src/answer.rs` |
| waiting in a test | `opentag_testkit::wait::{until, eventually}` |
| looking at sources in a guard test | `opentag_testkit::guard` |

**Dead code** goes. A field, an option or a function nobody uses is deleted, not kept for later. Before you remove something
that looks unused, compile it for Windows, with the feature `writes` and with the feature `odbc` of `opentag-datalogger`: code
behind a `cfg` looks unused elsewhere.

**Unsafe code** is forbidden (`[workspace.lints]` in `Cargo.toml`; a new crate has `[lints] workspace = true`). The two crates
around the C library libplctag are the exceptions: the binding, `crates/opentag-plctag-sys`, and the test server,
`crates/opentag-ab-server`.

**Dependencies.** Ask first whether the standard library does it. A new one names its licence
([ADR-0007](../adr/0007-oss-licence-policy.md)), comes with `default-features = false` unless they are needed, and stands in
`[workspace.dependencies]` of `Cargo.toml` when two crates use it.

## 4. Async, threads and time

- **There are three async runtimes** (D-789): `polls` for the channel workers and their drivers, `api` for connections, reads and live
  feeds, `engine` for everything else and for the requests that change something. A task, a timer and a socket stay on the runtime
  they were made on: work for another one is spawned on its `Handle`. The threads of `api` have a lower priority (D-790), so take no
  lock there for longer than a few lines, and start nothing there that the engine needs.
- **Do not hold up an async thread.** A task that computes for a second is an MQTT message or a poll that comes a second late.
  Reading files, SQL, hashing, walking every tag of a project go to `spawn_blocking`; in the API that is
  `work::off_runtime` (computes much; limited to half the cores) and `work::blocking` (waits for a disk or a lock). The few rows an
  agent puts into its own outbox or takes out of it are the exception. Async code reads the whole configuration with
  `config::read_config`; code that is on a blocking thread already, with `load_config` (D-656, D-728).
- **A lock is held for a few lines and never across an `await`.** Only `tokio::sync::Mutex` may be, and only to have one thing at
  a time on purpose. Take `channels` before `loaded` in the engine, and never `rlock` the same lock twice in one call path: a
  writer that waits in between blocks both.
- **A future can end at every `await`.** The one of a request ends when its client leaves. What must not stop halfway (a change,
  a reload, an exchange with a device) runs in a task of its own (`tokio::spawn`) and is waited for (D-724).
- **Every wait on the outside has a limit:** a connect, a statement, an answer. So does everything a client can make long or
  many: bodies, frames, connections, lists (D-728).
- **A loop that accepts or receives does not end at an error.** It logs, waits a moment and goes on (D-720).
- **A long task is a struct with a method for each step**, and its decisions are a machine without I/O that is handed the time
  (`crates/opentag-engine/src/redundancy/task.rs` and `machine.rs`).
- **Time that decides something is monotonic** (`Instant`). The clock of the wall is for what people read, and jumps. For the
  redundancy pair, the alarms and the data logger the test `crates/opentag-engine/tests/clock_audit.rs` lists every use of it;
  elsewhere it still decides when a value is stale, a write request or a staged import expires, and a file of a stream is
  rotated.
- **What grows with the number of tags is written for 200,000 of them.** Look things up in a map or a set. Clone an `Arc`, not a
  tag. Do not build text for a log line nobody has asked for.

## 5. Drivers

The steps are in [CONTRIBUTING.md](../../CONTRIBUTING.md#how-to-add-a-driver); the contract is
`crates/opentag-core/src/driver.rs`.

- **No code outside the crate of a driver compares the name of a driver.** What the rest has to know is a column of the table.
  Which drivers may write is a list of its own on purpose (`WRITE_DRIVERS`): it grows by a decision, not with a crate.
- `plan()` is pure and complete: every fault in an address that can be seen without the device is found there, with a reason that
  says what to write instead. A name only the device knows (a Logix tag, an ADS symbol) is looked up in `read()`.
- `read()` makes one attempt and gives every tag of the block a value or a `DecodeError`. A driver that decodes bytes ends with
  `decode::tag_values`. Retries, backoff, demotion and scaling belong to the worker.
- The error tells the worker what to do: transient (try again), connection lost (connect anew), rejected (the block is not asked
  for again until a reload). **After a timeout or a cancelled exchange the connection is closed,** because a late answer would
  be taken for the next one. Two things make that unnecessary: every answer carries the number of its request, or, on a serial
  line several devices share, what came late is thrown away first (`opentag_serial::FlushBeforeWrite`).
- The socket is used in one place, `conn.rs` in a new driver. What can be sent is a closed enum of requests without a write, or
  every frame passes a read-only check just before the socket. Code that writes stands in `src/write.rs` and nowhere else.

## 6. The north side

- A plugin gets a `NorthContext`: the tag store to read from, its changes and the health of the devices. It has no way to a
  driver, and `crates/opentag-north/tests/no_write_path.rs` holds every crate in `north/` to that from its first day (ADR-0008).
- It runs until `ctx.shutdown` is cancelled and then returns within five seconds, or it is ended by force. After `Change::Lagged`
  it takes the values again from `ctx.store.snapshot()` and ignores what is not newer; without that, changes are lost silently.
- Clients of a server can only read. A write or a command one of them sends is refused in the way the protocol has for it, and
  counted.
- An agent with clients or a session goes on running when a reload does not concern it: hand `Slot::restart_from` the settings and
  the devices it is built from. An agent that records or judges values returns `true` from `NorthAgent::is_witness`: it is stopped
  before a reload replaces the workers, so that none of them raises an alarm or leaves a row on its way out.
- A standby runs no agent, unless its protocol can tell a client that this node is not the active one (`on_standby`).
- What must arrive goes through an outbox. The sender of a stream answers for each message `Retry` (it waits), `Reject` (it can
  never be sent: a dead letter with the reason) or `Declined` (the service answered and said no: a dead letter, and proof that the
  connection works). It deletes nothing itself: the rows go right after its `flush`, so one that collects commits there.
- Delivery is at least once. Pass on the stable key of a message where the service has a place for it (a header, a parameter);
  MQTT and files have none.
- A message that has to wait holds up what comes after it on the same connection, nothing before it and no other connection
  (D-727).

## 7. The API

- `api/openapi.json` is the contract and is written by hand, together with the code. Within `/api/v1` nothing is removed or
  given another meaning; what is added raises the minor version in `info.version` ([api/README.md](../../api/README.md)).
  3.0.0 is the one exception: accounts replaced the API tokens (RFC 0005).
- **Who asks** is a user account or nobody: `auth.rs` and its files decide it before a byte of the body is read, and look again
  when the body is there. A handler that needs more than the name and the role in `Caller` takes `Who`. A refusal that a program
  has to understand gets a `reason` beside its text (`Problem::because`). A password is hashed in `work::hashing` only, which
  bounds how many are hashed at once.
- A handler takes what it needs as arguments: `Caller`, `Params`, `JsonBody`, `Edit` (a change of the configuration), `Act` (an
  action that is recorded). Only `Params` and `JsonBody` refuse a request, in the order of the arguments, which is
  therefore part of the contract; `If-Match` is checked when the change is made. The handler returns `Answer` and uses `?`; how a
  failure of a resource becomes a status stands once, as `From<…> for Problem`.
- Write the path as a literal where it is routed, so that a search finds it.
- An unknown path is 404 (401 for somebody who is not signed in, like every path). A path that does not take a method is 405 with `Allow`. Nothing
  answers 501.
- **Who may do something is decided in `paths.rs`,** not in the handler, and an admin is the default. For everything that is not a
  read it says three things: whether it changes the project (`is_project_edit`; a standby refuses it) or acts on this node (a line
  in `ON_THIS_NODE` of its test), whether an operator may do it (`is_for_operators`), and whether nobody has to sign in for it
  (`OPEN`). What everybody who is signed in may do, also before they have a password of their own, is `is_for_everybody`. A
  test goes over the contract and asks the first question; the others nobody asks for you, nor the first for a new action below
  `/streams/{id}`, `/derived/{id}` or `/devices/{id}`, which counts as an edit until it is named.
- **Every role may read.** A read that is not for all, because it asks a device or shows a staged import, calls
  `caller.must_be_admin(…)` first; the accounts and what a search for devices found are for an admin by `paths.rs`
  (`is_for_admins_to_read`), so that they are not open while there is no account either.
- A change takes `Edit` and an action takes `Act`: both write the audit log with who asked. A few older actions (reload,
  switchover, the probes of a device) only write a log line; that is not the example to follow.

## 8. Changes of the project

- Every edit of `project.json` goes through `crates/opentag-core/src/config/change.rs`: the revision is checked, the result is
  loaded as the engine would load it, then the file is replaced and the audit log written. Four others write the file as a whole:
  the import (`import_project.rs`), the commands `import-kep` and `init`, and a standby that takes over the project of the active
  node (`redundancy/copy.rs`). There is no need for a fifth.
- An edit changes the entry it is about and no other, does not copy the whole document, and keeps the order of the keys
  (`shift_remove`: `remove` puts the last key into the gap).
- A saved change is not a loaded one: the engine goes on as it is until a reload.
- **No edit, import or default can create or change a write grant, or take it from a tag that stays** (RFC 0002 §14; `Grants` in
  `change.rs`, and `crates/opentag-core/tests/no_grants_from_code.rs` for the code).
- A new field is optional and has a default that keeps the old behaviour. It is written in the model, in the docs and in
  `schema/`: a field of a device or a tag in `devices.schema.json` and `project.schema.json`, one of the node in
  `node.schema.json` and `poller.schema.json`. The test `schema_drift.rs` compares model and schema for the keys a fixture in
  `tests/conformance/config/valid/` sets, so it comes with one.

## 9. The web UI

Plain JavaScript in `ui/`, compiled into the program, without a build step. Alpine.js runs as its CSP build: no inline scripts, and
the expressions in `index.html` stay simple (a property, a comparison, the call of a method).

- A new page or feature is a file of its own, like `alarms.js`. `app.js` has what several of them need, and the older pages. The
  markup of all is in `index.html`.
- A test in `crates/opentag-api/src/ui.rs` limits how many bytes a browser loads to open the web UI. A line that is nothing but a
  `//` comment costs next to nothing: it is sent empty, so a comment belongs on lines of its own. No such line may stand inside a
  string, a template literal or a block comment, and a test in `crates/opentag-api/src/ui/script.rs` finds one that does.
- Every text people see is in `ui/i18n/en.json`; `crates/opentag-api/tests/api/ui_strings.rs` finds a missing and a left-over
  one.
- Forms for drivers and their parameters come from the catalogue. The code knows no driver by name, except the one a new device
  starts with; a driver has one text of its own, the help on its addresses (`help.addr_<name>`).
- A list draws a fixed number of rows at most, says how many more there are and has a filter that finds them. Try a page with a
  project of 200,000 tags.
- A browser test in `tests/ui/` drives it against a real engine. `tests/ui/run_all.sh <programs> <results>` runs them all, and
  `ONLY="streams"` one of them; it needs Node.js with `playwright` and `yaml`, the engine and the simulators
  (`cargo build -p opentag-engine`, `cargo build -p opentag-testkit --examples`; `<programs>` is then `engine/target/debug`).
- What a person would try gets a few lines in `tests/ui/checklist.yaml`. It says who does what and what must be seen, needs no
  JavaScript, and leaves `report.md` with a picture of each check. `ONLY="checklist"` runs it.
- A dialog that opens calls `focusDialog` with its id, so that what is typed goes into it.

**The desktop app** ([`desktop/README.md`](../../desktop/README.md)) shows this same UI. What the app itself does goes into
`desktop/core`, with a test, a field in `State` and an entry in `Action`; `desktop/src-tauri` and `desktop/launcher` only draw.
What the engine does the same way goes into `crates/opentag-shared`. A colour is named in `ui/tokens.css`, for both.

## 10. Safety guards

Some tests read the sources instead of running them: that a driver names no write service and only one of its files writes to the
socket (`tests/read_only.rs` of the driver, which a new one writes for itself), that no server can reach a driver, that code
cannot grant a write. They exist because "nobody would do that" does not hold for ten years.

- Write one for every rule whose breach would harm a plant, on `opentag_testkit::guard`.
- **A guard counts only when it has been seen to fail.** Break the rule once and look.
- Go over a list the build gives you (`guard::Packages`, a folder), not over names you wrote down, so that a new crate is held
  to it from its first day.
- A guard that is in your way is a question to the owner of the rule, not a line to delete.

## 11. Tests

- **Behaviour, not lines.** A test that still passes when the code is broken is worth nothing. Break it once.
- Parsers, planners and decoders first, exhaustively: they are pure and cheap. What another implementation must do the same way is
  a vector in `tests/conformance/`.
- A driver is tested against a server that somebody else's client talks to unmodified, over a real socket.
- No sleeps to wait for something. `wait::until` and `wait::eventually` name what they wait for and give up; wait for the very
  thing the test asserts, not for something that usually comes earlier.
- Port 0 to listen on, port 1 where nobody is to answer (a free port that was closed again can be another test's by then), a
  temporary folder of the test's own, no order between tests, no network.
- What is there to build on:

| To test | Use |
|---|---|
| the engine as a program | `Node` in `crates/opentag-engine/tests/common/mod.rs`, with its neighbours for a pair, brokers, devices |
| the runtime in one process | `Rig` in `crates/opentag-engine/src/runtime/tests.rs` |
| the API | `Api` and `Dir` in `crates/opentag-api/tests/api/client.rs`, with a fake engine that has only the methods the test is about |
| edits of a project | `crates/opentag-core/tests/common/mod.rs` |
| a sender of the streams | `Drain` in `crates/opentag-engine/src/streams/samples.rs` |

- A test that needs a server is `#[ignore]` with what it needs as the reason. **CI runs only those that a step in
  `.github/workflows/rust-engine.yml` names,** so add the step.

## 12. Making a change

- **One commit, one thing,** in a state that builds and passes. Its subject is a sentence about what is true now;
  the title of a pull request has the form in [CONTRIBUTING.md](../../CONTRIBUTING.md), because it becomes the message on `main`.
- **A fix is a commit of its own** with a test that failed before. When people can see a difference, it has an entry in
  [decisions.md](../decisions.md): what was decided, why, and what else changed.
- **A refactoring changes no behaviour.** Prove it for what has many inputs (parsers, the configuration, the API) by running the
  old code and the new one on the same inputs and comparing. A fault you find on the way gets its own commit after it.
- Before a pull request, in `engine/`:

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo clippy --locked -p opentag-core -p opentag-api --all-targets -- -D warnings       # without the write path
cargo test --locked -p opentag-core -p opentag-api
cargo build --locked -p opentag-engine --no-default-features --features driver-simulator
```

- After a change in `ui/` also `tests/ui/run_all.sh`, in the docs `mkdocs build --strict`, with a new dependency
  `cargo deny check`.

- For the reviewer: is there a second place that must now be kept in step? Does it hold for a new driver, server or sink without
  being touched? What happens when the other side is silent, slow, or gone in the middle? What does it cost with 200,000 tags?
  Which test fails when it is wrong?
