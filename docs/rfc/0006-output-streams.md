# RFC 0006: output streams

- Status: **Draft for review** (2026-12-01); §15 answered by the owner's instruction (2026-12-01). What is built is in
  [Output streams](../configuration/streams.md), the copy of a preset (§8) since D-812. Owner decisions already taken (lead, 2026-12-01):
  clients can create **many output streams**, each shaping data the way they need; the scripting language is
  **JavaScript**, with a rich embedded IDE (the UI worker builds the IDE); everything else is proposed here.
- Date: 2026-12-01
- Author: `core` worker
- Number: **0006**, not 0003. RFC 0003 (redundancy), 0004 (OPC DA bridge) and 0005 (users and roles) are already
  referenced from the ADRs, the system-tags spec and RFC 0001, so their numbers stay reserved.
- Builds on: [ADR-0005](../adr/0005-north-plugins-tag-store-event-bus.md) (north plugins, tag store, change bus),
  [ADR-0006](../adr/0006-quality-and-timestamps.md) (qualities), [ADR-0007](../adr/0007-oss-licence-policy.md) and
  [ADR-0018](../adr/0018-rust-only-engine.md) (licences, Rust first, FFI only after a Rust crate was tried),
  [ADR-0008](../adr/0008-read-only-by-default.md) and [RFC 0002](0002-write-safety.md) (nothing here writes to a
  PLC), [ADR-0011](../adr/0011-store-and-forward-outbox-per-agent.md) (one outbox per durable agent),
  [ADR-0013](../adr/0013-project-file-v2.md) (`project.json` + `node.yaml`),
  [system tags](../spec/system-tags.md) (§6 north agents), derived tags (#55, `docs/spec/derived-tags.md` still to be
  written).

## Summary

Today OpenTag has three fixed outputs: the per-device MQTT payload (SubDevice JSON or IoT Gateway JSON) through a
store-and-forward outbox, Sparkplug B, and the OPC UA server. A user who needs another shape, another topic layout,
a second broker, a webhook or a CSV file has no way to get it. This RFC adds **output streams**:

1. **A stream is five small, separate choices:** *select* what data, *trigger* when to send, *shape* how it looks,
   *sink* where it goes, *delivery* how reliably. Each has a simple default, so a first stream is four lines.
2. **Shaping has three levels of power, and a user stays on the lowest that works:** templates, then `jq`-style
   mapping, then JavaScript. All three run in the same sandbox and produce the same thing: a message.
3. **Every stream has its own outbox, its own metrics and its own failure domain.** A slow webhook cannot hold back
   an MQTT broker (ADR-0011 already says so for agents).
4. **The existing outputs become built-in presets of this engine**, and their bytes do not change.
5. **Scripts read, they never write.** A script can compute any payload and any derived tag; it has no way to reach a
   PLC, the file system, the network or the clock of the machine. A test proves the absence (§9.5).
6. **Derived tags (#55) come from the same script engine** and feed streams, the OPC UA server and the UI.

Sections 1–9 describe the design, 10 the configuration, 11 the REST API, 12 the phases, 13 the risks, 14 the tests, 15
what the lead and the owner still have to decide, and 16 the JavaScript engine spike that has to run before P3.

## 1. Scope

In scope:

- many streams per node, defined in the project file, edited through the config API and the UI, hot-reloaded;
- selecting tags, devices, groups, system tags and events; triggers; three shaping levels; sinks (§6);
- per-stream store-and-forward, ordering, rate limits and metrics;
- the script API, its sandbox and a TypeScript definition file for the IDE;
- preview and test-publish APIs;
- derived (computed) tags on the same engine.

Not in scope:

- **Writes.** No stream, script or derived tag changes a PLC value (RFC 0002 §14 stays in force). A stream that
  *receives* data (phase 4) can only feed derived-tag inputs, never a PLC.
- Replacing the OPC UA server or the other southbound/northbound protocol servers (Modbus, DNP3, IEC 104).
- Alarm logic (its own spec); a stream can *trigger on* events and alarms once they exist.
- A historian. The file and SQL sinks are exports with delivery guarantees, not a query engine.

## 2. The model

```
 tag store ──change bus──►  [select] ─► [trigger] ─► frame ─► [shape] ─► message ─► outbox ─► [sink]
 (values,quality,ts)        which tags    when        what       how it     bytes +    per stream   where
 system tags, events                                  changed    looks      topic/key  SQLite       to
```

- A **frame** is what a trigger hands to the shape step: the trigger kind, a time, and a list of **samples**
  `{channel, device, tag, path, dtype, value, quality, ts, prev}` (§5.2). A stream never sees raw wire data: it reads
  the tag store (ADR-0005) and the event log, like every north plugin, and never touches a device.
- A **message** is one output: `payload` (bytes) plus sink-specific fields (`topic`, `key`, `headers`, `file`,
  `table` …) which are templated like the payload.
- One frame can give zero (shape returned nothing), one or many messages.
- A stream has a stable **id** (slug), used in the outbox file name, the metrics and the idempotency key.

The engine is a new crate `opentag-streams` (north side). It consumes the same `NorthContext` as the other north
plugins (store reader, change receiver, status, shutdown). The MQTT agent, the IoT Gateway format and Sparkplug
become **presets** (§8).

## 3. Select

What a stream looks at, as a list of patterns:

```json
"select": {
  "include": ["Plant A/**", "Plant B/PLC1/FLOW_*", "group:Plant A/PLC1/Pumps"],
  "exclude": ["**/_Debug*"],
  "system": false,
  "quality": "any"
}
```

- Patterns are tag paths `Channel/Device/Tag` (a tag in a group is `Channel/Device/Group.Tag`, as in the OPC UA
  NodeId). `*` matches within one level, `**` across levels, `?` one character. `group:` selects a tag group,
  `device:` a device. Matching is case-sensitive, as names are.
- **System tags** are selected with `system: true` (adds `_System`/`_Statistics` tags of the selected devices) or by an
  explicit pattern such as `Plant A/PLC1/_System.*` or `_System/_North/**`.
- **Events** are selected as `event:<name>` (`event:device_status_changed`, later `event:alarm`) and appear in a frame
  as samples with `dtype: "event"` and the log line's fields as `value`.
- `quality`: `any` (default: bad samples are delivered with their quality, the shape decides), `good` (only good
  samples), `not_bad`.
- The selection is **resolved at load and re-resolved at reload and when the tag set changes**. A stream with an
  empty selection loads (with a warning); an invalid pattern does not.
- Wildcards are fine here: they only read. (RFC 0002 forbids wildcard *write grants*; this has none.)
- Cost control: the engine keeps one index `tag → streams` so a change is looked up once, not tested against every
  stream. A limit on selected tags per stream and on streams per node is set in `node.yaml` (§10.3).

## 4. Trigger

When a frame is produced. A stream has one trigger; `any_of` combines several.

| Kind | Settings | Frame holds |
|---|---|---|
| `on_change` | `deadband` (absolute, or `percent`), `per: tag \| stream \| device`, `heartbeat_ms` | the samples that changed beyond the deadband (all selected samples on a heartbeat) |
| `interval` | `every_ms`, `align: none \| wall_clock`, `offset_ms` | all selected samples at that time |
| `quality_change` | `to: any \| bad \| good` | the samples whose quality changed |
| `event` | `events: ["device_status_changed", ...]`, `include_values: false` | the event as one sample (and the selected samples when `include_values`) |
| `batch` | `window_ms` and/or `max_samples`, `flush: window \| count \| first` | every change in the window, one frame per window (empty windows give no frame) |
| `any_of` | a list of the above | the frame of the trigger that fired, with `trigger` naming it |

Rules:

- `on_change` and `batch` use the change bus (ADR-0005); on a lag (`Change::Lagged`) they resynchronise from a
  snapshot and the frame is marked `resync: true`.
- `interval` with `align: wall_clock` fires at `:00`, `:05` … so several nodes and several streams line up.
- `min_interval_ms` (default 50, as `MIN_PERIOD_MS` today) is a floor on every trigger.
- A tag that has never had a good read is not delivered by `on_change` until it has a value (as the device payload
  does today); `interval` delivers it with its quality.

The device-level `publish.mode` (`interval`, `on_change`, `heartbeat_ms`) is exactly this trigger; the presets (§8)
are built from it.

## 5. Shape

### 5.1 Three levels

| Level | Who it is for | What it can do | Cost |
|---|---|---|---|
| 1. **Template** | everybody | text with `{{ }}` holes, loops, filters, rename, unit conversion | a few µs per message, no sandbox needed |
| 2. **Mapping** (`jq` syntax) | users who know `jq`, JSON reshaping | filter, map, group, arithmetic, conditionals on the frame JSON | tens of µs |
| 3. **Script** (JavaScript) | anything else | any logic, state across frames, several outputs | sandbox, limits, ~ms |

All three receive the same frame and give the same result type, so a stream can be moved up a level without changing
its trigger, sink or delivery. The IDE shows the preview of every level.

### 5.2 The frame

```json
{"trigger": "on_change", "at": "2026-12-01T10:00:00.250Z", "resync": false, "stream": "plant-a-json",
 "samples": [
  {"channel": "Plant A", "device": "PLC1", "tag": "FLOW_1", "path": "Plant A/PLC1/FLOW_1", "dtype": "float32",
   "value": 12.5, "quality": "good", "ts": "2026-12-01T10:00:00.200Z", "unit": "m3/h",
   "prev": {"value": 12.1, "quality": "good", "ts": "2026-12-01T09:59:59.200Z"}}],
 "changed": ["Plant A/PLC1/FLOW_1"]}
```

`unit` comes from the tag's scale `units`. 64-bit integers are exact (they are `bigint` in JavaScript, numbers in
templates and `jq`, which may round above 2^53 and say so, §15 Q3).

### 5.3 Level 1: templates

```
{"site":"{{device.channel}}","device":"{{device.name}}","ts":"{{at | iso}}",
 "data":{ {{#each samples}}"{{tag | slug}}":{{value | round 2 | json}}{{#unless @last}},{{/unless}}{{/each}} }}
```

- Holes: `{{tag.name}}`, `{{value}}`, `{{ts}}`, `{{quality}}`, `{{device.name}}`, `{{channel}}`, `{{stream.id}}`, `{{now}}`,
  `{{env.NAME}}` is **not** available (secrets stay out of payloads, §13).
- Loops and conditions: `{{#each samples}}…{{/each}}`, `{{#if quality == "good"}}`, `{{#unless}}`; `@index`, `@first`,
  `@last`.
- Filters: `round N`, `json`, `iso`, `epoch_ms`, `local "Asia/Kolkata"`, `slug`, `topic_level`, `upper`, `lower`, `default x`,
  `rename {"FLOW_1":"flow"}`, `unit "degC" "degF"` (a fixed table: temperature, pressure, flow, volume, length,
  speed, energy; unknown pairs are a load error), `scale a b`.
- Output escaping: the template knows the content type (`json`, `csv`, `text`) and escapes holes accordingly, so
  a tag name with a quote cannot break the JSON.
- Implementation (proposal): a restricted in-house renderer (about 600 lines; no I/O, no recursion, no user-defined
  helpers, output size limit), or the `minijinja` crate (Apache-2.0, pure Rust) with the same syntax restrictions.
  The choice is made in P1 by a one-day comparison on speed and error messages. The `{{ }}` syntax above is the
  contract either way.

### 5.4 Level 2: mapping with `jaq`

The frame is JSON, the mapping is a `jq` program, the result is one or more JSON values (each becomes a message):

```jq
{site: .samples[0].channel, ts: .at,
 data: (.samples | map({(.tag): .value}) | add)}
```

- Engine: the **`jaq`** crate (MIT, pure Rust, `jq`-compatible subset including `limit`, `reduce`, `group_by`,
  string functions and date functions via `jaq-std`). It has no I/O.
- Limits: a step budget and an output size limit per call (§9.2); a program is compiled once at load and a compile
  error (with line and column) is a load error.
- `jaq` is not 100% `jq` (some builtins differ); the documentation lists the differences, and the IDE uses the real
  parser for its errors.

### 5.5 Level 3: JavaScript

```js
// one function; the frame in, a message (or several, or nothing) out
export default function shape(frame, ctx) {
  const out = {};
  for (const s of frame.samples) {
    if (s.quality !== "good") continue;
    out[s.tag.toLowerCase()] = ctx.units.convert(s.value, s.unit, "bar");
  }
  ctx.state.count = (ctx.state.count ?? 0) + 1;
  return { topic: `plant/${frame.samples[0].device}/data`, payload: { ts: frame.at, seq: ctx.state.count, ...out } };
}
```

The script API, the sandbox and the engine choice are §9 and §16.

**Amended (D-683):** a fourth shape, `fields`, comes before the template: a list of named fields with a source, a type, a unit
conversion and rounding, for people who write none of the three. The `table` and `columns` of §6 are its database side (D-684).

### 5.6 What shaping returns

`shape` returns: a string, bytes or JSON value (the payload alone), an object
`{payload, topic?, key?, headers?, contentType?, file?, table?}`, an array of those, or `null` (nothing to send, counted
as `skipped`). Fields a sink does not use are ignored and reported by the preview.

## 6. Sinks

A sink takes a message and says *accepted*, *retry later* or *rejected for good*. It never decides ordering or
persistence: that is delivery (§7). Sinks need **connections**, which are node settings (§10.3), because endpoints and
credentials belong to the node, not to a project that is copied between sites.

| Order | Sink | Settings in the stream | Connection (node) | Notes |
|---|---|---|---|---|
| P1 | **MQTT** | `topic` (template), `qos` 0–2, `retain`, `payload_format` | broker host, port, TLS, `username`, `password_env`, client id | several brokers, per-stream QoS and topic; reuses the existing client (`rumqttc`); the default connection is today's `mqtt:` section |
| P2 | **HTTP** | `path` (template), `method`, `headers` (templates), `batch_max`, `expect: [200..299]` | `base_url` (the only host a stream can reach), TLS, `auth: none \| bearer_env \| basic_env`, timeout | webhook/REST; 4xx except 408/425/429 = rejected for good, 5xx/timeouts = retry; `Idempotency-Key` header = the message key |
| P2 | **File / CSV** | `path` (template, under the connection's directory), `rotate: size \| daily \| hourly`, `max_files`, `csv: {header, delimiter}` | base directory | atomic rename on rotation; one writer per file; no compression until a licence-reviewed crate is chosen |
| P2 | **Kafka**, **NATS** | `topic`/`subject`, `key` | bootstrap servers or URL, TLS, SASL/token from env | NATS: `async-nats` (Apache-2.0); Kafka: a pure-Rust client (`rskafka`, MIT/Apache) first, `librdkafka` FFI only per ADR-0018 c. Each needs its own licence entry in `oss-reuse.md` before any code |
| P2/P3 | **SQL / InfluxDB / TimescaleDB** | `table` or `measurement`, `columns`/`tags`/`fields` mapping | DSN or URL, credentials from env | InfluxDB over its HTTP line protocol (needs no new crate: the HTTP sink with a template); Postgres/Timescale through `tokio-postgres` (MIT/Apache); other SQL on request |
| P4 | inbound MQTT / HTTP | see §12 | | feeds derived-tag inputs only, never a PLC |

Rules:

- **A stream cannot name a host.** It names a connection; the connection has the host. An HTTP stream can only add a
  path to the connection's `base_url`. This is the answer to "a project import must not be able to send data to an
  attacker" (§13).
- A **test publish** (`POST /streams/{id}/test-publish`) sends one message flagged as a test through the real sink
  (§11).
- Every sink reports `connected`, `last_error` and a latency histogram per connection.

## 7. Delivery

- **One outbox per durable stream** (ADR-0011): `data/outbox/<stream-id>.sqlite`, WAL, `synchronous=NORMAL`, ordered
  drain, a row deleted only after the sink's acknowledgement. `durable: false` keeps a bounded in-memory ring instead
  (for low-value telemetry), with the same counters.
- **At-least-once, ordered per stream.** One drain task per stream, in id order; a message that must be retried blocks
  *its* stream (the head of the queue), not others. The order is the trigger order of the frames. Streams are not
  ordered relative to each other.
- **Idempotency key** `<stream-id>:<instance>:<seq>`; it is added to MQTT 5 user properties, HTTP `Idempotency-Key`,
  Kafka headers and SQL as a column when asked. Consumers that cannot dedupe see duplicates after an unclean
  shutdown or a QoS 1 resend, as documented today for MQTT.
- **Retry:** exponential backoff from `retry.initial_ms` (default 500) to `retry.max_ms` (default 30 000), with
  jitter. No limit on attempts for *retry later*; a message **rejected for good** moves to a `dead` table (kept to
  `dead_max` rows, counted, visible in the UI) and the stream continues.
- **Capacity:** `max_bytes` per outbox (default 256 MiB); when full, `drop: oldest` (default) removes the oldest rows
  and counts them in `Dropped`; `drop: newest` refuses new ones. Never blocks the poller or other streams.
- **Rate limit:** `rate_limit: {messages_per_s, bytes_per_s}` token bucket on the drain; a trigger that outruns it
  fills the outbox, it does not drop (until `max_bytes`).
- **Batching:** a sink may take a batch (`batch_max`, HTTP and SQL); one acknowledgement covers the batch.
- **Throughput:** a SQLite outbox is good for about 2 000 msg/s per stream (ADR-0011); a stream above that uses a
  `batch` trigger or `durable: false`. Rows are small (payload bytes + topic/key).
- **Order of shutdown/start:** at start a stream drains its outbox before new frames are appended after it (new
  frames still enter the outbox at once; nothing is reordered).
- **Cut-over of the existing MQTT agent:** the existing outbox file `saf.path` is adopted as the outbox of the default
  stream, so no message is lost at the upgrade (§8).

## 8. Existing outputs as presets

| Today | Becomes | Guarantee |
|---|---|---|
| `mqtt:` + `devices_map.yaml` + device `publish` (SubDevice JSON) | one implicit stream `default` (not editable as a stream; its settings stay where they are): select = all devices, trigger = each device's `publish` mode, shape = `preset: subdevice_json`, sink = the default MQTT connection, delivery = `saf.path` | **byte-identical** topics, payloads, retained status messages, LWT, QoS, outbox order. A golden test records the messages of the current code on the fixtures and compares |
| `publish.format: iotgw_json` | the same stream with `preset: iotgw_json` for those devices | byte-identical |
| `sparkplug:` | a built-in stream `sparkplug` with `preset: sparkplug_b`, which keeps its own state machine (BIRTH/DEATH/DDATA, sequence numbers, primary host) and outbox | byte-identical; it reports the stream metrics but is **not** decomposable into generic select/trigger/shape: Sparkplug has state the generic engine does not model. It stays a special agent that implements the same stream interface |
| OPC UA server | unchanged (it is a server, not a stream) | — |

- The presets appear in the UI as read-only streams ("built in"), with metrics, so one screen shows every output.
- A preset can be **copied** into a normal stream (`POST /streams` with `copy_of: "default"`), which then loses the
  byte-identical promise and can be edited. The UI offers this as "customise".
  **Built (D-812 to D-816)** for the MQTT preset: the id is `_default`, as `_status` lists it; devices that publish in different ways become one stream each; the copy is
  created disabled and its answer lists every difference; a device's `publish.enabled: false` switches the original off. `_sparkplug` is refused.
- Existing configuration files need **no change**. A node that never defines a stream behaves exactly as today. The
  status topics (`<prefix>/<channel>/<device>/status`, `<prefix>/poller/<instance>/status`) remain part of the MQTT
  preset, not of generic streams.

## 9. Scripting

### 9.1 Engine

JavaScript (ES2022 subset). The engine is **`rquickjs`** (QuickJS through C FFI), chosen by the spike in §16 (Boa, pure Rust and the first
choice by ADR-0018, has no wall-time interrupt and no memory cap). The engine is hidden
behind a small trait (`ScriptEngine`: compile, call with a frame, interrupt, memory usage), so the choice can change
without touching streams or derived tags.

### 9.2 Sandbox

| Concern | Rule |
|---|---|
| Capabilities | none: no `fs`, `net`, `process`, `fetch`, `XMLHttpRequest`, timers (`setTimeout`, `setInterval`), `require`/`import`, `eval`, `Function`, `WebAssembly`, `SharedArrayBuffer`, `Atomics`, `Intl`, host objects other than `ctx` |
| Determinism | `Date.now()` and `new Date()` return the frame time (`ctx.now`), not the machine clock; `Math.random` is a seeded PRNG per stream (seed in the project file or the stream id); no locale-dependent functions |
| CPU | an instruction/loop budget per call (default 1 000 000 "ticks", engine-specific unit) and a wall-time watchdog (default 50 ms). Either aborts the call: the frame is dropped and counted (`ScriptErrors`), the stream carries on |
| Memory | a heap limit per script context (default 16 MiB) and a stack depth limit; exceeding it aborts the call and resets the context |
| Output | at most `output_max_bytes` (default 1 MiB) and 1 000 messages per call |
| Threads | scripts run on a small dedicated thread pool (default 2), never on the poller, the tag store or the async runtime's workers, so a runaway script cannot stall polling. A script that fails 10 calls in a row is suspended for 60 s (event + metric) |
| Isolation | one context per stream and per derived tag group; no shared objects; `ctx.state` is per context |
| Who | creating or changing a script needs the `admin` role (RFC 0005 `engineer` later), is audited as `stream.update` with the SHA-256 of the script and the diff, and goes through the same `If-Match` config write as any change |
| Secrets | there is no way to read an environment variable or a secret from a script |

### 9.3 The script API

```ts
// opentag-streams.d.ts (shipped, served at GET /api/v1/scripts/api.d.ts for the IDE)
type Quality = "good" | "bad" | "uncertain";
type Value = number | string | boolean | bigint | null;
interface Sample { channel: string; device: string; tag: string; path: string; dtype: string; value: Value;
                   quality: Quality; ts: string; unit?: string; prev?: { value: Value; quality: Quality; ts: string } }
interface Frame { trigger: "on_change" | "interval" | "quality_change" | "event" | "batch";
                  at: string; resync: boolean; samples: Sample[]; changed: string[]; stream: string }
interface Message { payload: string | Uint8Array | object; topic?: string; key?: string;
                    headers?: Record<string, string>; contentType?: string; file?: string; table?: string }
interface Ctx {
  readonly now: Date;                                   // the frame time, frozen for the call
  readonly stream: { id: string; name: string };
  readonly tags: {                                      // read-only view of the whole tag store, not only the selection
    get(path: string): Sample | undefined;
    find(pattern: string): Sample[];
  };
  state: Record<string, unknown>;                       // kept across calls; reset by a reload unless persist: true
  log: { debug(msg: string, data?: unknown): void; info(...): void; warn(...): void; error(...): void };
  units: { convert(v: number, from: string, to: string): number };
  emit(m: Message | Message[]): void;                   // same as returning them
}
export default function shape(frame: Frame, ctx: Ctx): Message | Message[] | string | object | null;
```

- `ctx.log` goes to the engine log (`event: stream.script_log`, rate-limited) and to the IDE console, never to a sink.
- `ctx.state` is a plain object, at most 64 KiB serialised. With `persist: true` it is saved in the stream's outbox
  database (a `state` table) every N calls and at shutdown.
- **Writing is not possible:** the API has no function that changes a tag, and the scripting crate does not depend
  on any driver crate or on the `writes` feature (§9.5).
- The IDE uses the same `.d.ts` for IntelliSense and the same engine, through `POST /api/v1/scripts/check` and the
  preview (§11), for diagnostics with line and column.

### 9.4 Derived (computed) tags

Derived tags (#55) are defined in the project file and evaluated by the same script engine (or, for a plain
expression, by `jaq`):

```json
"derived": [{
  "id": "plant-a-flow-total", "path": "Plant A/_Calc/FLOW_TOTAL", "dtype": "float64", "unit": "m3/h",
  "inputs": {"a": "Plant A/PLC1/FLOW_1", "b": "Plant A/PLC2/FLOW_1"},
  "trigger": {"kind": "on_change"},
  "expression": "a + b"
}]
```

- `expression` is a JavaScript expression of the inputs (or `script` for a function body or a `.js` file). A
  one-expression derived tag is the common case and costs a few µs.
- Derived tags are **virtual devices in the tag store** (like system tags): one writer (the derived task), read-only
  for everyone else. They can be selected by streams, served by the OPC UA server, shown in the UI and used as inputs
  of other derived tags (a **DAG**: a cycle or a depth above 8 is a load error).
- **Quality:** the worst quality of the inputs (bad > uncertain > good), unless the script sets it; **timestamp:** the
  newest input timestamp. An input that has never had a value gives `bad` with reason `no_input`.
- Not a PLC write: a derived tag lives in the tag store only (ADR-0008, RFC 0002 §14: link tags that copy to a PLC
  stay forbidden).
- The derived-tags spec (`docs/spec/derived-tags.md`, #55) owns names, aggregate functions (average, min/max,
  totaliser, bit mask) and their conformance vectors; this RFC fixes the engine they run on.

### 9.5 Proof that scripts cannot write

- `opentag-streams` has no dependency (direct or transitive) on a driver crate, `opentag-plctag-sys` or the `writes`
  feature. A test walks `cargo metadata` and fails otherwise.
- The script host exposes exactly the symbols in the `.d.ts`; a test enumerates the global object of a context and
  compares it with an allow-list (nothing else is reachable).
- The read-only guard tests (`no_write_in_driver_trait` and the FFI allow-list) keep running unchanged.

## 10. Configuration

### 10.1 In the project file (`project.json`, v2)

```json
{
  "streams": [
    {"id": "plant-a-json", "name": "Plant A to the historian", "enabled": true,
     "select":   {"include": ["Plant A/**"], "exclude": ["**/_Debug*"], "system": false, "quality": "any"},
     "trigger":  {"kind": "on_change", "deadband": {"percent": 0.5}, "heartbeat_ms": 60000},
     "shape":    {"kind": "template", "content_type": "json", "template": "{ ... }"},
     "sink":     {"type": "mqtt", "connection": "historian", "topic": "plant-a/{{device.name | slug}}/data", "qos": 1, "retain": false},
     "delivery": {"durable": true, "max_bytes": 268435456, "drop": "oldest",
                  "rate_limit": {"messages_per_s": 200}, "retry": {"initial_ms": 500, "max_ms": 30000}}},
    {"id": "hourly-csv", "name": "Hourly CSV", "enabled": true,
     "select":   {"include": ["group:Plant A/PLC1/Energy"]},
     "trigger":  {"kind": "interval", "every_ms": 3600000, "align": "wall_clock"},
     "shape":    {"kind": "jq", "program": "..."},
     "sink":     {"type": "file", "connection": "exports", "path": "plant-a/{{at | date \"%Y-%m-%d\"}}.csv", "rotate": "daily"},
     "delivery": {"durable": true}}
  ],
  "derived": []
}
```

- `shape.kind`: `template`, `jq`, `script` (with `file: "scripts/<id>.js"` or `source`), `preset` (built-in only).
- **Scripts live in files** `config/scripts/<stream-id>.js`, not inside the JSON string, so they diff, review and edit
  well. The config revision, export, import and the audit hash cover the directory (§15 Q2).
- **No secret in the project file**, ever: a stream names a *connection*; the connection (node) names an environment
  variable. Validation refuses keys that look like credentials (`password`, `token`, `secret`, `key` with a literal
  value) in streams.
- Names: stream ids are slugs (`[a-z0-9-]{1,40}`), unique; `_`-prefixed ids are reserved for built-in presets.
- The frozen schemas (`schema/project.schema.json`, `node.schema.json`) are extended with the drift test, and
  conformance fixtures (valid and invalid) are added under `tests/conformance/config/`.

### 10.2 Validation at load (all refuse the project, with a path to the field)

unknown keys; an unknown connection or one of the wrong type; an invalid pattern, template, `jq` program or script
(syntax); a trigger below the floor; a sink field the sink does not know; a `file` path that leaves the connection's
directory; a derived-tag cycle; limits above the node's (§10.3); a stream that selects its own metrics (feedback loop,
a warning only for `interval`).

### 10.3 In the node file (`node.yaml`)

```yaml
connections:                    # named, per node; the default MQTT connection is still the `mqtt:` section
  historian: {type: mqtt, host: 192.0.2.30, port: 8883, tls: true, username: opentag, password_env: HISTORIAN_PASSWORD}
  erp:       {type: http, base_url: "https://erp.example/api/", auth: bearer_env, token_env: ERP_TOKEN, timeout_ms: 5000}
  exports:   {type: file, directory: /var/lib/opentag/exports}
streams:
  enabled: true                 # master switch for user streams (presets are unaffected)
  max_streams: 64
  max_selected_tags: 100000
  outbox_dir: data/outbox
  file_dirs: [data/exports]     # where a file connection made over the API may write (D-746)
  script: {threads: 2, call_budget: 1000000, wall_ms: 50, memory_mib: 16, output_max_bytes: 1048576}
```

Connections and limits are per node and are not synced, exported or imported (as the write switches of RFC 0002 §3).
Connections can be edited and tried over the API as well (D-746, D-747); the limits only in the file.

## 11. REST API

All under `/api/v1`, viewer for reads, **admin** for changes (RFC 0005 roles later), `If-Match` and the audit log as
the other config writes (D-119, D-160).

| Route | Purpose |
|---|---|
| `GET /streams`, `GET /streams/{id}` | definitions (presets included, read-only) with their state |
| `POST /streams`, `PUT`, `PATCH`, `DELETE /streams/{id}` | create, replace, merge-patch, delete; validated as at load |
| `POST /streams/{id}/pause`, `/resume` | stop and start a stream without editing it (audited) |
| `POST /streams/{id}/preview` | render the messages from the **current values**, no publish. Body (optional): `{"draft": {...stream...}, "frame": {...}}` to preview an unsaved definition or a given frame (the IDE). Answer: `{messages: [...], skipped, errors: [{line, col, msg}], log: [...], cost: {shape_us, bytes}}`. No outbox, no sink, no `ctx.state` change |
| `POST /streams/{id}/test-publish` | admin; sends **one** message flagged `test: true` (header/key prefix) through the real sink and reports the sink's answer. A body `{"payload": "..."}` overrides the rendered message. Audited with the target. Off with `streams.test_publish: false` in `node.yaml` |
| `GET /streams/{id}/metrics` | the numbers of §12.2 as JSON |
| `GET /streams/{id}/outbox` | count, bytes, oldest age, dead-letter count and the last N dead rows; `DELETE` empties it (admin, audited) |
| `POST /scripts/check` | compile a script and run it once against a sample frame; diagnostics with positions |
| `GET /scripts/api.d.ts` | the TypeScript definitions |
| `GET`, `POST`, `PUT`, `PATCH`, `DELETE /derived[/{id}]` | derived tags, same rules |
| `GET /connections`, `GET /connections/{name}` | names, types, addresses and users of the node's connections, and the settings of one **without secrets** |
| `POST /connections`, `PUT`, `DELETE /connections/{name}` | admin; changes in `node.yaml` (D-746) |
| `POST /connections/_test` | admin; try settings without sending data (D-747) |

Errors follow the other routes: 404 unknown, 409 clash, 412 stale `If-Match`, 422 invalid with the field path (and
`line`/`col` for scripts). The frozen `api/openapi.json` is extended in the PR that adds each route.

### 11.1 Metrics as system tags and Prometheus

Per stream, under `_System._Streams.<stream-id>.*` (a new reserved folder, an amendment of the system-tags spec §3.2
and §6), read-only like all system tags and selectable by other streams:

| Tag | Type | Meaning |
|---|---|---|
| `_State` | string | `ok`, `connecting`, `backlog`, `paused`, `faulted` |
| `_Published` | uint64 | messages accepted by the sink since start |
| `_Dropped` | uint64 | dropped by the outbox limit or `drop` policy |
| `_Skipped` | uint64 | frames the shape step turned into nothing |
| `_ScriptErrors` | uint64 | shape/script failures (timeouts, exceptions, limits) |
| `_Rejected` | uint64 | messages rejected for good (dead letters) |
| `_Lag` | float64 | seconds between the oldest unsent message's frame time and now (0 when drained) |
| `_OutboxCount`, `_OutboxBytes` | uint64 | backlog |
| `_RatePerS` | float64 | messages/s over the last minute |
| `_LastError`, `_LastErrorTime` | string, datetime | last sink or script error |
| `_ShapeUsP99` | float64 | shape time p99, µs |

`/metrics` gets the same as `opentag_stream_*{stream="…"}` counters and gauges (a label per stream; the number of
streams is capped by `max_streams`). The Event Log gets `stream.*` events (`stream.faulted`, `stream.recovered`,
`stream.script_suspended`, `stream.dead_letter`).

## 12. Phases

| Phase | Content | Done when |
|---|---|---|
| **P1** | the `opentag-streams` engine; select, triggers, templates and `jaq`; **MQTT sink with several connections**; per-stream outbox; metrics and system tags; REST CRUD, preview, pause; **presets** (SubDevice JSON, IoT Gateway JSON, Sparkplug B as built-ins) with the byte-identical golden tests | a user defines two MQTT streams to two brokers with different topics and payloads from the UI, and a node with no streams behaves as before |
| **P2** | HTTP sink, file/CSV sink, test-publish; then Kafka and NATS; then SQL/InfluxDB/Timescale. Each sink needs its licence entry and its test harness first | each sink passes its failure tests (§14) against an OSS server |
| **P3** | the JavaScript engine (after the spike, §16), the sandbox, the `.d.ts`, `scripts/check`, `ctx.state`; **derived tags** on the same engine; the IDE | the 5 000 samples/s benchmark and the sandbox tests pass |
| **P4** | inbound: MQTT/HTTP **sources** that fill *input tags of derived tags* (never PLC tags); needs its own RFC section on authentication and loops | separate RFC |

P1 is the largest. The order within P2 follows the lead's list; a sink can move earlier when a user needs it.

## 13. Risks

| Risk | Why it matters | Mitigation |
|---|---|---|
| **Regression of existing outputs** | customers' historians parse today's bytes | golden tests from recorded output of the current code before the refactor; presets never run through templates; the SAF file is adopted, not migrated; a feature switch `streams.enabled: false` runs the old code path during P1 |
| **Data exfiltration** | a stream can send any tag anywhere | a stream names a connection, never a host; connections are node-only; HTTP path cannot contain a scheme or host (validated after templating); admin-only, audited, `GET /connections` shows what exists; an imported project cannot create a connection |
| **Secrets in payloads, logs, previews** | | no env access in templates or scripts; connection secrets are never returned by any API; the preview shows payloads, not headers with credentials |
| **Script CPU/memory abuse** | one script stalls the engine | budgets, wall watchdog, memory cap, dedicated thread pool, suspension after repeated failure, per-stream isolation (§9.2); load tests with an infinite loop, a memory bomb and a huge output |
| **JavaScript engine maturity and safety** | an embedded engine is a large attack surface; QuickJS is C (memory-unsafe), Boa is young (conformance, speed) | the spike (§16); engine behind a trait; scripts are admin-only; the heap/stack limits are enforced by the engine **and** counted by us; revisit out-of-process execution if a CVE class appears |
| **Fan-out cost** | 100 000 tags × many streams | one `tag → streams` index; frames built lazily per stream; limits in `node.yaml`; benchmark in §14 |
| **Many SQLite outboxes** | file handles, fsync, disk | `max_streams` (default 64), one WAL per stream, `synchronous=NORMAL`, shared nothing; an in-memory option |
| **Ordering vs retries vs rate limits** | at-least-once with duplicates | documented; idempotency key; per-stream head-of-line blocking is deliberate |
| **Feedback loops** | a stream that selects its own metrics, or inbound that re-enters (P4) | validation warning/error; `origin` marker on inbound-derived tags |
| **Clock** | wall-clock alignment and `ctx.now` | frame time comes from the store timestamps and one monotonic engine clock; `align: wall_clock` uses the node clock (NTP is the user's job; documented) |
| **Metric cardinality** | 14 system tags per stream | capped by `max_streams`; system tags are cheap virtual tags |
| **Licences** | `jaq` MIT, `minijinja` Apache-2.0, Boa MIT/Unlicense, `rquickjs` MIT (+QuickJS MIT), `async-nats` Apache-2.0, `rskafka` MIT/Apache, `tokio-postgres` MIT/Apache | each added to `oss-reuse.md` and passed by `cargo-deny` in its own PR (ADR-0007); no GPL/LGPL; no crate before its phase |
| **UI/IDE coupling** | the IDE depends on the `.d.ts` and the check API | both versioned (`api_version` in the `.d.ts` header; additive changes only within a major) |

## 14. Test plan

Simulators and open-source servers only (ADR-0014, ADR-0018); nothing needs a real PLC, broker or cloud account.

- **Config and conformance:** valid and invalid stream and node documents in `tests/conformance/config/`; the
  `schema_drift` and `openapi_drift` tests extended; every validation rule in §10.2 has an invalid fixture.
- **Select/trigger units:** pattern matching table tests (including `**`, groups, system tags, exclusion);
  deadband, heartbeat, wall-clock alignment, batch windows with a fake clock; resync after `Lagged`.
- **Shape units and fuzz:** template and `jaq` golden cases; escaping (a tag name with `"`, `\`, newline, non-ASCII);
  `cargo fuzz`-style property tests for the template renderer and the preview; size limits.
- **Golden byte-identity (P1 gate):** record the messages of today's MQTT agent, IoT Gateway format and Sparkplug on
  the simulator fixtures (including bad quality, deadband, heartbeat, reconnect and BIRTH/DEATH); the preset path
  must produce the same topics, payload bytes, retain flags, QoS and order. This test is written **before** the
  refactor and must pass on the old code.
- **Delivery (per sink):** the OSS server goes down and up (outage covered, order kept, nothing lost, duplicates
  allowed and counted); kill -9 during drain (restart resumes, no gaps); disk full (drops oldest, counted); a
  poison message (rejected for good → dead letter, stream continues); rate limit; two streams, one dead sink (the
  other is unaffected: its latency does not change).
- **Sinks' servers:** Mosquitto (MQTT, as the existing tests), an in-test HTTP server (success, 5xx, 429, slow, TLS),
  a temp directory (rotation, atomic rename, crash mid-file), NATS server (Apache-2.0), Apache Kafka (Apache-2.0)
  in the nightly job only, PostgreSQL and TimescaleDB community and InfluxDB 2 OSS containers in the nightly job.
  Heavy ones run nightly or on relevant paths (the cheap-CI profile).
- **Scripts (P3):** the ES feature list of §16 as a conformance script; every sandbox rule has a hostile script:
  infinite loop, deep recursion, memory bomb, huge output, `eval`/`Function`, prototype pollution reaching other
  streams, `Date.now` determinism, `Math.random` repeatability, reading the global object against the allow-list,
  attempts to import or fetch; the dependency-graph test of §9.5.
- **Performance:** 5 000 samples/s (50 frames/s × 100 samples) through each shape level on one core, p99 latency and
  CPU %; 100 000 tags, 20 streams, 5 % changing per second (fan-out); 64 outboxes idle and busy; memory per stream
  and per script context. Thresholds in §16.
- **API:** CRUD with `If-Match` (428/412), audit lines (including the script hash), preview does not touch the outbox
  or `ctx.state`, test-publish flagged and audited, secrets never in any answer, 422 positions.
- **Live check (always):** each PR is run against a real engine with the simulator and a real Mosquitto before it is
  reported, with the checklist stored in `docs/plan/` as for the config writes.

## 15. Decisions

Answered 2026-12-01. The owner's instruction was JavaScript, and "do what's best and easier for users" for everything
else; each answer below takes the option that asks least of the user (fewest files and settings to learn, safe by
default) unless the security rules of RFC 0002 say otherwise.

| # | Question | Decision |
|---|---|---|
| Q1 | **Number.** 0006 here because 0003–0005 are taken by reference. | **0006.** |
| Q2 | **Scripts as files** (`config/scripts/*.js`) or inline in `project.json`? | **Files** (an editor, a diff and a linter work on files); the IDE hides the difference. Revision, export and the audit hash extend to the directory in P3. |
| Q3 | **64-bit integers.** | **`bigint` in JavaScript, exact in the JSON of presets; numbers (rounded, with a `precision_loss` warning) in templates and `jq`.** |
| Q4 | **Template engine:** in-house restricted renderer or `minijinja`. | **Decided in P1 by a one-day comparison; the `{{ }}` syntax is the contract.** |
| Q5 | **Test publish** sends real data to a real system. | **Allowed for admins, flagged in the answer and the audit log, switched off by a node setting.** The IDE's default preview does not send anything. |
| Q6 | **Streams name only connections**, never hosts (§6). | **Kept.** A new endpoint is a node-level setting (admin); a project can never send data to an address of its own choosing. |
| Q7 | **Connections edited through the API?** | **By file in P1 and P2; a node-settings API with audit later** (the IDE then edits connections with a form). |
| Q8 | **Kafka client:** `rskafka` or `librdkafka`. | **Decided at the start of the Kafka work with a real broker test, per ADR-0018.** |
| Q9 | **Persisted `ctx.state`** or in memory only. | **In memory by default; `persist: true` opts in** (a restart then keeps the moving average). |
| Q10 | **Out-of-process script host.** | **Not in P3**; revisit if the engine or a CVE warrants it. |
| Engine | **Boa or `rquickjs`.** | **`rquickjs` (QuickJS)**, from the spike of §16: [docs/spikes/js-engine.md](../spikes/js-engine.md), decision D-210. |

## 16. Spike: the JavaScript engine

Before P3, one short spike (2–3 days, a throw-away crate `opentag-js-spike`, results in `docs/spikes/js-engine.md`
and one decision record):

**Candidates:** Boa (pure Rust; ADR-0018 order a), `rquickjs` (QuickJS via FFI; order b). Not candidates: V8
(`deno_core`: too large, build cost), `rhai` (not JavaScript), Duktape (unmaintained).

**Workload W1 (the gate):** a script that maps 100 samples to a renamed, scaled JSON object with a filter and
`JSON.stringify`, called 50 times per second for 60 s (5 000 samples/s), on one core, on Linux x86-64 and Windows.
Also W2: a stateful moving average over 1 000 tags; W3: 10 000 tiny derived-tag expressions per second.

| Measure | Pass |
|---|---|
| W1 CPU | under 25 % of one core |
| call latency p99 | under 5 ms (W1), under 50 µs (W3 per expression) |
| context create | under 5 ms; 64 contexts under 256 MiB |
| memory limit, interrupt, instruction budget | enforced and testable (a hostile script is stopped in under 2× the wall limit) |
| determinism | `Date`/`Math.random` replaceable |
| ES features | one test script with: JSON, Date, Math, `Array` methods (`map filter reduce flatMap find some every sort`), `Object.entries/fromEntries/assign`, `Map`/`Set`, template literals, destructuring, spread, optional chaining, `??`, arrow functions, `let/const`, classes, `BigInt`, typed arrays (`Uint8Array`, `TextEncoder`), `String` methods (`padStart`, `replaceAll`, `localeCompare` without `Intl`), regular expressions, generators. Modules are not needed (only the `export default` of one file, which the host rewrites) |
| build | compiles on Linux x86-64/arm64 and Windows MSVC without a new toolchain beyond a C compiler (for `rquickjs`); binary size delta and build time recorded; `cargo-deny` passes |
| security | unsafe code surface, past CVEs, fuzzing status, release cadence recorded |

**Result (2026-12-01, CI on Linux x86-64, Linux arm64 and Windows MSVC):** Boa 0.22 has a loop budget and a recursion
limit but no wall-time interrupt and no memory cap (a memory bomb, a big array and a catastrophic regex ran 20 s until
killed; a 1 GB string aborted the process), and is 6–10 times slower than QuickJS (W2 over the CPU budget on arm64 and
Windows; W1 p99 7.2 ms on Windows against the 5 ms line). `rquickjs` stopped every hostile script in the process in
under 60 ms, passes W1 at 1.6–2.2 % of a core and W2 at 13–17 %. Both pass 25 of 28 ES probes and miss the same three
(`TextEncoder`, `structuredClone`, `Intl`), so the script API supplies `encode`/`hex`/`base64` helpers. The decision
rule below sends it to `rquickjs`: **`rquickjs` is the engine** (D-210).

**Decision rule:** Boa if it passes W1 and the ES list; otherwise `rquickjs` (with the FFI constraints of ADR-0018
item 4: no network/file functions are bound, the wrapper exposes the minimum). The result is recorded as a decision
and in `oss-reuse.md`.

## 17. What this RFC does not decide

The visual design of the IDE (UI worker); the semantics of alarms and of the aggregate derived functions (their own
specs); inbound streams (P4); redundancy behaviour of streams on a warm-standby pair (the standby does not publish,
RFC 0003: streams follow the active node, outboxes stay per node) — to be written into RFC 0003; roles beyond
`viewer`, `operator`, `admin` (RFC 0005).
