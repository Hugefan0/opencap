# Derived tags (the KEPServerEX Advanced Tags equivalent)

Status: draft v1 (D-260), extended with the `window` kind (D-570), persisted totalizers (D-571), the reset of a total (D-601), and windows that
follow the clock or survive a restart (D-774). Engine:
`opentag-streams::derived` (RFC 0006 §9.4). Vectors: `tests/conformance/derived/`.

A **derived tag** is a tag whose value is computed from other tags of the same node. It exists in the tag store only: it is
never written to a PLC (ADR-0008, RFC 0002 §14: link tags that copy a value to a device stay forbidden, so KEPServerEX's
Link Tag has no equivalent here). To every reader it looks like any other tag: MQTT payloads, the OPC UA server, the REST
values routes, the Quick Client, streams and other derived tags all see it.

## 1. Names

- `id`: a slug of 1 to 40 characters `[a-z0-9-]`, unique among derived tags. It names the tag in the API and in events.
- `path`: `Channel/Device/Tag`, the same shape as a PLC tag path, so every consumer addresses it the same way. The tag part
  may contain groups with dots (`Totals.Flow`). Rules:
  - `Channel/Device` is the **virtual device** that holds the tag. It must not be a device of the project (one writer per
    device, ADR-0005). Several derived tags may share a virtual device; that is how they are grouped. The channel may be a
    channel of the project (the virtual device then shows under it in the OPC UA address space) or a new name.
  - the names follow the naming rules of channels, devices and tags (no `/` in a part, not empty, 1 to 128 characters),
    and the reserved words of the system-tag folders (`_System`, `_Statistics`).
  - the UI proposes `Derived/Calc/<name>`.
  - two derived tags cannot have the same `path`, and a path cannot equal a tag path of the project.
- `inputs`: `{name: path}`. A name is an identifier `[A-Za-z_][A-Za-z0-9_]{0,31}` (so the expression can use it), not a
  reserved word of the language, at most 64 inputs per tag. A path is a tag path of the project or another derived tag
  (the tag of a disabled device or a disabled tag cannot be an input). **System tags as inputs are deferred**: their
  store folders are not addressed by `Channel/Device/Tag`.
- `dtype`: `bool`, `int16`, `uint16`, `int32`, `uint32`, `int64`, `uint64`, `float32`, `float64`, `string`. A numeric result is **rounded half away from zero** for an integer `dtype` and must fit it (else it is an evaluation error); `float32`
  rounds to 32 bits. `unit`
  (optional) is shown by the UIs and sent as the OPC UA engineering unit; it does not convert anything.

## 2. Kinds

| `kind` | what it computes | needs |
|---|---|---|
| `expression` (default) | one expression of the inputs | `expression` |
| `script` | a JavaScript function body of the inputs, with `ctx.state` between calls | `script` |
| `totalizer` | the integral of a rate input over time, with an optional reset input; kept across restarts | `rate`, `per`, optional `reset`, optional `persist` |
| `window` | an aggregate (average, minimum, maximum, sum, count, rate of change) of one input over a time window | `aggregate`, `window_ms`, optional `window_mode`, `window_align` with `time_zone`, `persist`, `per` for a rate; exactly one input |

### 2.1 Expressions

The language is a JavaScript expression (RFC 0006 §9.1). The **plain** subset runs without a JavaScript context, in a few
microseconds:

- numbers (`12`, `0.5`, `1e3`, `0x1F`), `true`, `false`, the inputs by name, parentheses (no strings: a tag with a text
  input takes the script engine);
- `+ - * / % **`, `< <= > >= == != === !==` (as JavaScript: `==` of a number and a boolean converts), `&& || !` (they
  give an operand, as JavaScript does), the conditional `c ? a : b`;
- the functions of section 2.2.

Anything else (bitwise operators, arrow functions, `Math.sin`, member access, `let`) makes the tag a **script-engine
expression**: the same expression runs in a QuickJS context with the limits of section 7. The user does not choose; the
editor shows which path a tag takes. Both paths give the same answer for the plain subset (a conformance vector checks it).

Numbers are 64-bit floats on both paths. A 64-bit integer input beyond 2^53 loses precision; the engine says so once, as
a `precision_loss` warning of the tag.

### 2.2 Functions

All of them exist on both paths with the same meaning. `x` and the arguments are numbers unless said otherwise.

| function | meaning |
|---|---|
| `avg(a, b, ...)` | mean of the arguments (aggregate) |
| `min(a, b, ...)`, `max(a, b, ...)` | smallest, largest |
| `sum(a, b, ...)` | sum |
| `count(a, b, ...)` | how many arguments are `true` or non-zero |
| `abs(x)`, `sign(x)`, `sqrt(x)`, `pow(x, y)`, `exp(x)`, `ln(x)`, `log10(x)` | the usual |
| `round(x)`, `round(x, digits)`, `floor(x)`, `ceil(x)`, `trunc(x)` | rounding; `round` is half away from zero |
| `clamp(x, lo, hi)` | `x` limited to `lo..hi` |
| `scale(x, in_lo, in_hi, out_lo, out_hi)` | linear scaling, no clamping (`in_lo == in_hi` is an error) |
| `bit(x, n)` | bit `n` (0 to 63) of the integer `x`, as a boolean |
| `bits(x, lo, width)` | the `width` bits of `x` from bit `lo`, as an integer (extraction) |
| `between(x, lo, hi)` | `lo <= x && x <= hi` |
| `good(x)` | `true` when the input `x` has a value (a not-good input reads as `NaN`; see section 3) |

`bit` and `bits` take the integer part of `x` as a 64-bit integer (two's complement for negatives); a non-integer or a
value outside the 64-bit range is an error of the evaluation (section 3). An empty argument list of `avg`, `min`, `max`
is an error, `sum()` is 0.

**Conditionals** are the `?:` operator (and `&&`, `||` as in JavaScript). A conditional picks a **value**; it is not a
quality rule.

**Scaling** is `scale()` (or plain `x * k + b`). A tag's own `scale` block (TAG-10) is a property of a PLC tag and does not
apply to a derived tag.

### 2.3 Scripts

`script` is a function body. The parameters are the inputs by name and `ctx`:

```js
// inputs: a, b
const r = a - b;
ctx.state.max = Math.max(ctx.state.max ?? r, r);
return ctx.state.max;           // a number, string or boolean; or {value, quality}
```

`ctx` is the subset of the script API (`schema/opentag-script.d.ts`) that makes sense without a frame: `ctx.now` (the
evaluation time), `ctx.state` (kept between calls, lost at a reload) and `ctx.log` (does nothing yet); `ctx.units.convert`
throws. There is no way to read another tag by path (so the
dependency graph is exactly `inputs`) and no way to write anything.

### 2.4 Totalizer

`{"kind": "totalizer", "inputs": {"flow": "Plant A/PLC1/FLOW"}, "rate": "flow", "per": "hour", "reset": "rst"}`

The total grows by `rate * elapsed` with the rate held from the previous evaluation (rectangle rule): a flow in m3/h
for 90 s adds `flow * 90 / 3600`. `per` is the time unit of the rate: `second`, `minute`, `hour` or `day`. `reset`
names a boolean or numeric input: the total goes to 0 on its rising edge (false to true, 0 to non-zero). The default
trigger is `interval` 1000 ms (an `on_change` totalizer would stop counting while the rate stays constant).

While the rate input is bad the total is **held** (output bad, see 3) and the time of the bad period is not integrated: when
the input is good again, integration restarts from that moment. A gap longer than 10 trigger periods (the engine was
stopped or starved) is treated as a bad period, never integrated. A reload of the configuration keeps the total.

**Persistence (D-571).** A totalizer keeps its total across a **restart** of the engine too, unless it says
`"persist": false`. The totals are in a small JSON file, `derived-state.json` next to the outbox (`saf.path`; the node
setting `derived.state_file` moves it):

```json
{"format": 1, "saved_at": "2026-12-01T10:00:00Z",
 "totals": {"flow-total": {"total": 1234.5, "reset_high": false, "fp": "rate=Plant A/PLC1/FLOW;per=hour"}}}
```

- **When it is written.** Every `derived.persist_interval_s` seconds (default 10, 1 to 3600), **and only if a total
  changed**, and once more when the engine stops cleanly (SIGTERM, a service stop). The write is atomic: a temporary
  file in the same directory, `fsync`, a rename over the old file, `fsync` of the directory. A reader, and a crash, see
  the old file or the new one, never half of one.
- **The recorded risk.** A crash of the engine, a power loss or a `kill -9` loses what accumulated since the last write: **at
  most one `persist_interval_s`** of counting (10 s by default, which at a rate of 100 m3/h is under 0.3 m3). A clean stop
  loses nothing. The stretch the engine was *not running* is never counted, because nothing was measured; a restart is a
  gap like any other (the first evaluation after it only sets the baseline). If the total is a figure of record, copy
  the file with your backups and lower the interval.
- **What is kept.** The total, whether the reset input was high at the last evaluation (so a reset input that stays high
  across a restart is not a new rising edge), and a fingerprint of what the total counts: the rate input's path and its
  unit (`per`). When either changed (a different tag, a different unit) the old total counted something else and is
  **dropped with a warning**; an edit that touches neither (the description, the trigger, the dtype) keeps it.
- **A file that cannot be read** is never a reason not to start. A file that is not JSON, not this format, or empty is
  moved aside to `derived-state.json.corrupt` (kept for a look), the totals start at 0, and the reason is in the log and
  in `GET /api/v1/derived/_state` (`persistence.problem`). An entry whose total is not a finite number is skipped; the
  others are read. A file that cannot be *written* (a full disk, no right) is counted in `persistence.last_error` and
  logged once; the totals go on in memory.
- **A tag the project no longer has** (deleted, or its kind changed) is forgotten, so the file does not keep a total for
  ever. A disabled totalizer keeps its total. `persist: false` starts at 0 at every restart, as before D-571.
- **A reset by the operator (D-601).** `POST /api/v1/derived/{id}/reset-total` (admin only, audited) puts the total back to
  0, or to the number of an optional `{"value": n}` body (a meter was swapped: the total is made to read what the new one
  reads). It acts on the node's running state, not on the project, so it needs **no `If-Match`**, writes no
  `project.json`, and is accepted by a standby node too (whose total is its own: reset both nodes of a pair). The record
  `derived.reset_total` is written to the audit log **first**, with the previous total and the new one (if it cannot be
  written, 503 and nothing is changed); then the total is set and the state file is written **at once** with the atomic
  write above (a crash a moment later brings back the reset total, not the old one; the answer says `saved`); the tag
  evaluates immediately and shows the new total whatever its trigger. The totalizer counts on from that moment: what
  flowed since its last evaluation is not added to the new total, so the tag reads exactly the number set. The reset input
  is the other way to reset and is unchanged; a reset input that is high stays a level, not a new edge. A total that does
  not persist (`persist: false`) is reset in memory and `saved` is false. A disabled totalizer is reset as well (its state
  is kept). Answers: 404 for an id the running configuration does not have (reload after creating a tag), 409 for a tag that
  is not a totalizer, 422 for a body that is not an object with at most `value`, or a `value` that is not a finite number,
  500 if the total was reset but the state file could not be written (the next periodic write tries again). The web UI has
  **Reset total** on the row of a totalizer in the Derived Tags table: it asks first and takes an optional new total.
- **Not done:** synchronising totals between the two nodes of a redundant pair (the standby has its own file, written
  while it is active, and a reset is made on the node that receives it); counting increments of a counter instead of
  integrating a rate.

### 2.5 Time windows

`{"kind": "window", "inputs": {"t": "Plant A/PLC1/TEMP"}, "aggregate": "avg", "window_ms": 60000}`

A window tag aggregates **one input** over the last `window_ms` (1 s to 7 days). It exists because an expression is
stateless: `avg(a, b)` averages tags *now*, a window averages one tag *over time*. A window tag is a derived tag like
any other, so another derived tag can use it (`max_5m - min_5m`), a stream can send it and an alarm can watch it.

| `aggregate` | the result over the good samples of the window |
|---|---|
| `avg` | the mean of the samples |
| `min`, `max`, `sum` | smallest, largest, sum |
| `count` | how many good samples the window holds (`bool` samples count; their value does not) |
| `rate` | `(newest - oldest) / (t_newest - t_oldest)`, in units of the input **per** `per` (`second`, `minute`, `hour`, `day`): the rate of change of a counter. It needs two samples at two times; with fewer it is `stale`. A counter that was reset inside the window gives a negative rate |

- **Samples.** The tag takes one sample of its input at each evaluation. It is evaluated **on a timer** (default `interval`
  1000 ms; `on_change` is refused, because a window must age while its input stays still). So the average is the mean of
  the readings at the evaluations, which is the time average to the precision of the interval. A `bool` input counts as
  0 or 1 (the average is the share of the window it was true).
- **`window_mode: "sliding"` (default).** The window at time `now` is `(now - window_ms, now]`: a sample exactly
  `window_ms` old has left, one a millisecond younger has not. Recomputed at every evaluation.
- **`window_mode: "tumbling"`.** Consecutive windows `[start, start + window_ms)` from the **first evaluation of the tag**
  (the window of an hourly average starts when the engine does, not on the hour, unless `window_align` says `clock`: below). The output
  is the aggregate of the **last window that ended** and does not move until the next one ends; before the first
  one ends there is no value (`stale`). If the engine did not evaluate for whole windows, the ones nobody sampled are
  empty, so the answer is bad until the next window ends.
- **Quality.** A sample that is not good (any quality but `good`, or a tag never read) is **left out**; it does not make
  the window bad. A window with **no good sample** is bad, with the quality of the newest sample that was left out
  (`stale` if there was none). This replaces the rule of section 3 (the worst input quality): a window answers from the
  samples it has. `quality: "expression"` is refused for a window.
- **`window_align: "clock"` (D-774)**, for a tumbling window: the windows begin at round times of the clock in `time_zone` (an
  IANA name, default `UTC`): on the hour, at midnight, on Monday at midnight. `window_ms` divides a day evenly (1, 5, 10, 15 or
  30 minutes, 1, 2, 3, 4, 6, 8 or 12 hours, a day, and every other even part) or is 7 days; anything else is refused.
  - **Which samples.** A sample belongs to the window the clock was in when it was taken. The result appears at the first
    evaluation after the end, so with a trigger of a second at most a second late. The window that is open when the tag starts
    has the samples from then on: its result covers less than a whole window, unless `persist` brings the earlier ones back.
  - **Daylight saving.** The hour that is skipped has no window: the day has 23 hours, and a longer window with that hour in it is
    shorter. The hour that comes twice is two windows when `window_ms` is no longer than the change (hours and
    parts of an hour) and otherwise one longer window: four hours last five, the day has 25.
  - **A clock that is set** (NTP, by hand). Forward: the open window ends early, and windows that were jumped over are empty, so the
    answer is `stale` until the next one ends. Back by up to one window: no window is opened a second time; the samples
    count for the one that is open, which lasts longer. Back by more: the clock was wrong before, and the
    windows start over without a value. A `rate` is measured with the monotonic clock in every case.
- **The clock** of all other windows, and of the trigger, is the **monotonic** clock of the engine (milliseconds from an arbitrary origin), so a step of the wall
  clock (NTP, a changed time zone, a VM resume) neither adds nor drops samples. The `source_ts` of the output is the
  evaluation time, as for an interval tag. The tests inject the clock (`DerivedState::mono`).
- **Memory is bounded when the project loads.** A sliding window holds one 16-byte sample per evaluation, so
  `window_ms / every_ms + 1` samples: **at most 10 000 per tag** (a day at one second is 86 401 and is refused: use a longer
  interval or a tumbling window) and **1 000 000 over the node** (16 MB). A tumbling window is one accumulator whatever
  its length. The ring also has a hard cap that drops the oldest sample and counts it, so a stuck clock cannot grow it.
- **Reload and restart.** A reload that does not change the window's definition (`aggregate`, `window_ms`,
  `window_mode`, `window_align`, `time_zone`, input, interval, `per`) keeps its samples; changing one starts a new window. A
  **restart begins with an empty window** unless the tag has `"persist": true`: the output is computed from the samples since the
  start (a 60 s average is the average of what there is after 10 s; `sum` and `count` are low until a whole window has passed).
- **`persist: true` (D-774)** keeps the samples across a restart. The default is `false`, as it was before: a short window
  is cheap to refill.
  - **The time the engine was off is a gap, and nothing is made up for it.** The samples grow older meanwhile, and what is older than the
    window has left it. `avg`, `min` and `max` are those of the samples there are, from before and after the gap; `sum`
    and `count` are low by the samples that were never taken; a `rate` is measured across the gap, which is right for a
    counter that went on counting in the PLC. A tumbling window goes on where it was: it ends when it would have ended, and
    when whole windows went by, the last one is empty (`stale`). The value of the last window that ended is shown again at once.
  - **The length of the gap** comes from the clock on the wall, the only one that runs while the engine is off. When that clock is more than 10 s
    behind the time in the file (a computer without a battery for its clock), nobody can tell how old the samples are: the
    windows start empty, and `GET /api/v1/derived/_state` and the event `derived.windows_unusable` say so.
  - **The file** is beside the state file of the totalizers and named after it: `derived-state.windows.json`. It is written
    every `derived.window_persist_interval_s` seconds (default 60, 10 to 3600) if a window changed, and at a clean stop. A crash loses the samples since the last write.
  - **It is bounded.** The windows with `persist` hold at most **100 000 samples** together, or the project does not load. That is a file of
    about 3 MB, and one that large is written less often than the interval: on average at most 16 KiB a second go to the
    disk. Ten windows of a minute at one sample a second make a file of about 15 kB.
  - A file or an entry that cannot be read costs the samples and not the start: a broken file is moved to `*.corrupt`.
  - The two nodes of a redundant pair do not share it, as with the totals.
- `dtype`: a number (an integer or a float type). An integer type rounds half away from zero. The input must be numeric
  (a text tag is refused when the tag is built).

## 3. Quality and timestamp

The qualities of the tag store are `good`, `stale` (never read, or older than allowed: "uncertain"), `bad_comm`,
`bad_config`, `bad_decode`. A derived tag's quality is:

1. **`quality: "propagate"` (default).** The output takes the **worst quality of its inputs**, in the order
   good < stale < bad_decode < bad_config < bad_comm. With any input not good the expression is **not evaluated**; the tag is written with that
   quality and, as for a PLC tag, the store keeps the last good value beside it. An input that has never had a value counts as `stale`. This is the rule of ROADMAP "any bad input gives
   a bad output".
2. **`quality: "expression"`.** The tag is evaluated whatever the inputs' quality; a not-good input has the value
   `NaN` (on both paths), and the expression can ask `good(a)`. The result is `good` unless a script returns `{value,
   quality}` (`good`, `stale`, `bad_comm`, `bad_config` or `bad_decode`). This is how to write "the average of the
   inputs that are good": `avg`, `min`, `max` and `sum` skip `NaN` arguments (`avg` and `min`/`max` give an error when
   none is left).
3. **An evaluation error** (division by zero, a non-finite result, a conversion that does not fit `dtype`, a script
   exception, a limit hit) gives `bad_decode` (the store keeps the last good value beside it), counts in the tag's error counter and keeps the last
   message, which the API shows (`last_error`). The tag carries on at the next evaluation.
4. **A tag that cannot be built** (syntax error, unknown function or input) is `bad_config`, listed under `problems` of
   the API, and does not stop any other derived tag.

The **timestamp** (`source_ts`) is the newest `source_ts` of the inputs; for an `interval` trigger, a totalizer and a
window it is the evaluation time. The `server_ts` is set by the store, as for every tag.

A derived tag is **written to the store only when its reading changes** (value, quality or timestamp, like any tag).

## 4. Triggers

- `{"kind": "on_change"}` (default): evaluate when any input changed. Changes that arrive together (one device batch,
  or the earlier tags of a chain) are evaluated once per batch, in dependency order.
- `{"kind": "interval", "every_ms": N}`: evaluate every `N` ms (50 to 86 400 000), whatever the inputs did.

An evaluation also happens once at start and after a config reload, so a derived tag is never missing from the store.

## 5. The dependency graph

Derived tags may use derived tags as inputs. The graph must be a **DAG**:

- a **cycle** (including a tag naming itself) is a **load error**: the project does not load, and the message names the
  cycle (`derived tags form a cycle: a -> b -> a`);
- a **depth above 8** (the longest chain of derived tags above a PLC tag) is a load error;
- an input path that is neither a tag, a system tag nor a derived tag is a load error that names the tag and the input.

One pass evaluates the tags in topological order, so a chain settles in one pass and a derived tag is never computed from
a half-updated chain.

## 6. In the tag store

Each virtual device (`Channel/Device`) is registered in the tag store with one layout holding its derived tags. The
derived task is its **one writer**; nobody else can write to it. It is **read-only for clients** by construction: the OPC
UA server exposes the nodes read-only (as all nodes), the write routes of the REST API refuse a path that is not a tag
of a project device (404), and no derived tag can be given a `write` grant.

## 7. Limits

| | default | where |
|---|---|---|
| expression length | 4 KiB | project validation |
| script length | 64 KiB | project validation |
| inputs per tag | 64 | project validation |
| derived tags per node | 10 000 | project validation |
| window | 1 s to 7 days | project validation |
| samples of a sliding window | 10 000 per tag, 1 000 000 per node | project validation |
| samples of the windows with `persist` | 100 000 per node | project validation |
| window file write | every 60 s (10 to 3600), at most 16 KiB/s on average, and at a clean stop | `derived.window_persist_interval_s` in the node file |
| totalizer state file write | every 10 s (1 to 3600) and at a clean stop | `derived.persist_interval_s` in the node file |
| script CPU budget per call | 1 000 000 ticks (one tick is one call of QuickJS's interrupt handler, every 10 000 operations) | `streams.script.call_budget` in the node file |
| script wall time per call | 50 ms | `streams.script.wall_ms` |
| script heap per tag | 16 MiB | `streams.script.memory_mib` |
| `ctx.state` | 64 KiB serialised | engine |
| script tags per node | 1000 (each has a runtime of about 200 KiB) | engine |
| script threads | 1 (`streams.script.threads` applies when streams get scripts) | engine |
| failures in a row before a script tag is suspended | 10 (for 60 s) | engine |

A script has no clock (`Date.now()` is the evaluation time), no `Math.random` that differs between runs (a PRNG seeded with the tag id), no `eval`, no `Function`, no I/O. The sandbox rules of RFC 0006 §9.2 apply
unchanged.

## 8. KEPServerEX Advanced Tags: adopted, adapted, deferred

The KEPServerEX Advanced Tags plug-in builds tags from other tags. The names below are the plug-in's tag types as the
owner's brief and the KEPServerEX manual describe them; the exact property names of an exported project are read by the
importer (`import-kep`, see `docs/import/index.md`) and anything it does not recognise is kept in the import report.

| KEPServerEX type | here | status |
|---|---|---|
| Average Tag, Min-Max Tag (over several tags) | `avg()`, `min()`, `max()`, `sum()` in an expression | adopted |
| Average / Min-Max **over a time window** | the `window` kind (section 2.5) | adopted (D-570) |
| Math Tag, Complex Tag (an equation of several tags) | `expression` | adopted |
| Derived Tag (a value chosen by conditions) | `?:` in an `expression` | adopted |
| Totalizer (rate to total) | `totalizer` kind, persisted across restarts (section 2.4) | adopted (D-571) |
| Reference Tag (a second name for a tag) | an `expression` that names one input | adapted (the alias map, TAG-16, is the proper home) |
| bit extraction | `bit()`, `bits()` | adopted |
| scaling | `scale()` | adopted |
| Link Tag (copies a value to another tag, a PLC register included) | none | **out of scope**: it writes to devices (ADR-0008) |

Deferred: the
synchronisation of totals and windows between the two nodes of a redundant pair; counting the increments of a counter. None of them blocks the use of a tag as an input of a stream or of an alarm.

## 9. API and project file

The project's `derived` list (a node without derived tags has no `derived` key):

```json
"derived": [{
  "id": "flow-total", "path": "Derived/Calc/FLOW_TOTAL", "dtype": "float64", "unit": "m3/h",
  "inputs": {"a": "Plant A/PLC1/FLOW_1", "b": "Plant A/PLC2/FLOW_1"},
  "trigger": {"kind": "on_change"},
  "expression": "a + b"
}]
```

`GET /api/v1/derived`, `GET|PUT|PATCH|DELETE /api/v1/derived/{id}`, `POST /api/v1/derived`: the rules of the streams
routes (admin, `If-Match`: 428 and 412, one audited atomic write, 422 with a `loc`). `GET /api/v1/derived/_state` tells what the engine runs: for each tag the evaluation path (`plain`, `script` or
`totalizer`), `evaluations`, `errors` and `last_error`, and the tags it could not build (`problems`). The readings are the
values of the virtual device (`GET /api/v1/devices/Derived%2FCalc/values`). `GET /api/v1/derived/_state` also has a `persistence` block (`running`, `file`, `interval_s`, `restored` totals read at start,
`last_saved`, `last_error`, `problem`), and in it `windows` with the same for the file of the windows. `POST /api/v1/derived/{id}/reset-total` puts a totalizer's total back to 0 or to `{"value": n}` (admin, audited, no `If-Match`: section 2.4). `POST /api/v1/derived/_preview` evaluates a
draft against the live inputs and stores nothing (a window shows its first sample: it has no history yet); writes check that an expression compiles (a syntax error or an unknown
name is a 422 with line and column). 

Examples of the new kinds:

```json
{"id": "temp-avg-1m", "path": "Derived/Calc/TEMP_AVG_1M", "dtype": "float64", "kind": "window",
 "inputs": {"t": "Plant A/PLC1/TEMP"}, "aggregate": "avg", "window_ms": 60000},
{"id": "pulses-per-min", "path": "Derived/Calc/PULSES_PER_MIN", "dtype": "float64", "kind": "window",
 "inputs": {"c": "Plant A/PLC1/PULSES"}, "aggregate": "rate", "per": "minute", "window_ms": 60000,
 "trigger": {"kind": "interval", "every_ms": 5000}},
{"id": "flow-hour", "path": "Derived/Calc/FLOW_HOUR", "dtype": "float64", "kind": "window",
 "inputs": {"f": "Plant A/PLC1/FLOW"}, "aggregate": "avg", "window_ms": 3600000, "window_mode": "tumbling",
 "window_align": "clock", "time_zone": "Europe/Berlin", "persist": true},
{"id": "volume", "path": "Derived/Calc/VOLUME", "dtype": "float64", "kind": "totalizer",
 "inputs": {"f": "Plant A/PLC1/FLOW"}, "rate": "f", "per": "hour"}
```

and in the settings of the node (all keys optional):

```yaml
derived:
  state_file: data/derived-state.json   # default: derived-state.json next to saf.path
  persist_interval_s: 10                # 1 to 3600; a crash loses at most this much counting
  window_persist_interval_s: 60         # 10 to 3600; the samples of the windows with persist
```
