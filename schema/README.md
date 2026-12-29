# Configuration JSON Schema

The schemas of the configuration files (ADR-0003). They are edited by hand, together with the Rust models in
`engine/crates/opentag-core/src/config/` (D-157). `engine/crates/opentag-core/tests/schema_drift.rs` holds the two
together: it loads every valid conformance fixture with the models, writes it out again and fails when the result has a
key the schema does not list, or lacks a required one. It also compares every list of dtypes and drivers in the schemas
with the code. What no fixture uses is not checked, so a new field comes with a fixture that has it.

| File | Model | Document |
|---|---|---|
| `project.schema.json` | `ProjectV2` | `config/project.json` (the project) |
| `node.schema.json` | `PollerConfig` | `config/node.yaml` (this node) |
| `devices.schema.json` | `DevicesFile` | the `channels` and `excluded` part of a project: what the KEPServerEX importer makes, and what a change to the devices of a project is checked with. No file of a configuration has it as a whole |
| `poller.schema.json` | `PollerConfig` | the same as `node.schema.json` under its older name, kept for the fixtures with `document: poller`. Change the two together |

JSON Schema 2020-12; each file has `$id` and a top-level `version` (the version of the contract, raised when a change to the
configuration does not only add to it, together with a migration). Unknown keys are refused (`additionalProperties: false`),
as the models do (`deny_unknown_fields`).

The `params` of a device are a free object here. Their schema is the driver's own: `params_schema` in
`engine/drivers/<name>/catalogue.json`, which the API serves with `GET /api/v1/drivers/{name}`. The settings are
described on the page of the driver in [`docs/drivers`](../docs/drivers/index.md).

## Rules JSON Schema cannot express

The engine applies these when it loads a configuration. The fixtures named here are in `tests/conformance/config/invalid/`.

- **Device ids are unique across all channels** (`DevicesFile`): `devices_duplicate_device_id_across_channels.json`.
- **Tag names are unique within a device** (`Device`): `devices_duplicate_tag_names.json`.
- **Tag group objects** (`Device.groups`): paths are unique within a device, have no empty level, do not start
  with `_System` or `_Statistics`, and are neither the name of a tag of the device nor below one:
  `project_group_duplicate_path.json`, `project_group_empty_segment.json`, `project_group_reserved_system.json`,
  `project_group_is_also_a_tag.json`, `project_group_below_a_tag.json`.
- **Effective scan rate**: `effective_rate_ms(tag) = max(tag.scan_ms or device.scan_ms, device.min_scan_ms)`; tags with
  `enabled: false` are not polled. The valid fixtures `devices_scaled_tags.json` and `devices_publish_modes.json` have
  such tags. This is the rate of `scan_mode: periodic`; what `demand` and `client` make of it is in the
  [configuration guide](../docs/configuration/index.md#scan-mode), and `demand` together with `dynamic_tags.enabled` is refused.
- **`mqtt.topic_prefix`** is not blank, has no `+`, `#` or NUL, does not start with `$`, and has no empty level:
  `poller_topic_prefix_empty.json`, `poller_topic_prefix_wildcard.json`.
- **Secrets are environment variables only**: a configuration carries the *name* of the variable
  (`mqtt.password_env`), never the secret. The user accounts are in a file of their own (`users.json`, RFC 0005), which has no schema here.

These are the general ones. Streams, derived tags, alarms, log groups, write grants and the servers have more, each with its
fixtures (`project_stream_*`, `project_derived_*`, `project_write_*`, `poller_opcua_server_*`, ...).

## Conformance fixtures

`tests/conformance/config/valid/*.json` and `invalid/*.json`, run by
`engine/crates/opentag-core/tests/config_conformance.rs`. Each file is
`{"document": "devices|poller|node|project", "data": {...}}`. An invalid one adds:

- `expected_error`: a text the message of the engine must contain. The test translates one of them: `Extra inputs are not
  permitted` stands for `unknown field`.
- `semantic`: `true` when the JSON Schema accepts the document and only the rules of the engine refuse it. It is a note for
  people; no test reads it.

All data is synthetic, with addresses from RFC 5737 (`192.0.2.x`).

## Events

`events.json` is the catalogue of the event log: every event the engine logs at `info`, `warning` or `error`, with its cause and
what to do (#134, D-770). The page `docs/commissioning/event-log.md` is made from it.
`engine/crates/opentag-core/tests/event_catalogue.rs` reads the lines from the sources and fails for an event without an entry (it
prints one to begin with), an entry that nothing logs, other levels or fields than the source has, and a `warning` or `error`
without a `fix`.

**To add an event:** write the line and a test that expects it, add the entry beside those of its source, then in `engine/`:

```bash
OPENTAG_BLESS=1 cargo test --locked -p opentag-core --test event_catalogue
```

| Key | What |
|---|---|
| `name` | as it is in the source, a `{...}` in it included; a field `event = "..."` goes before the message |
| `levels`, `source`, `since` | `source` is one of `sources`; `since` is the version that brings the event |
| `required`, `optional` | the fields, each with `string`, `integer`, `number` or `boolean`. Not listed: `reason` with a code, which every `warning` and `error` has. Other words given as `reason` there arrive as `detail` |
| `message`, `cause`, `fix` | for whoever runs the plant: short, plain, with the name of the setting, page or command. `{field}` stands for a field. A `fix` may be empty for `info` only |
| `legacy` | the name is older than the rule below. Such names stay, because people filter by them |
| `site`, `kinds` | for a name that only the running program knows: the message in the source; what `{kind}` can be |

**Names.** `<source>.<what>`, in lower case with `_` between words: `device.offline`. The name never changes afterwards and has no
values in it: those are fields.

**Levels.** `error`: a function is down and somebody has to act. `warning`: the service goes on, but something should be put right.
`info`: a change of state, a start or a stop, something a person did; not once for each request or poll. `debug`: everything for
finding a fault; it is not in the event log and not in the catalogue. What touches security (a refused sign-in, a changed account,
the kill switch) is a line at `info` or `warning` **and** an entry in the audit log.

## Script API

| File | What | Served at |
|---|---|---|
| `opentag-script.d.ts` | the TypeScript definition of the script API of streams and derived tags (RFC 0006 section 9.3, D-211): the completion and the checks in the script editor of the web UI, and what a script may rely on | `/ui/editor/opentag-script.d.ts`, compiled into the engine |

`engine/crates/opentag-core/tests/script_api_dts.rs` checks that the file declares the entry points and the trigger
kinds of RFC 0006 section 4, imports nothing, and has no member that could change a tag. No test compares it with what
the script host (`engine/north/streams/src/derived/js.rs`) offers, so change the two together.
