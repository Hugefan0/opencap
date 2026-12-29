# Configuration

![The Config tab of the web UI](../assets/guide/21-config.png)
*The **Config** tab shows the configuration as the engine sees it, and whether a reload is pending.*

![The Project window](../assets/guide/03-project-tree.png)
*Most of this configuration can also be changed in the Project window.*


OpenTag has one config directory (`--config DIR`, default `./config`). `opentag-engine init --config DIR` makes an empty configuration;
`opentag-engine check --config DIR -v` validates it and prints the read plan. It is two documents, and the rest of this documentation calls
them by these names:

| Document | Holds |
|---|---|
| `node.yaml` | this node: MQTT broker, outbox, API, payload format, OPC UA server, stream connections |
| `project.json` | the project: channels, devices and tags (each device with its publish settings), streams, derived tags, alarms, log groups |

Device ids are `<channel>/<device>`. Per-driver `params` and address syntax are on the
[driver pages](../drivers/index.md).

Unknown keys are errors. `SIGHUP` or `POST /reload` reads the configuration again and restarts only the channels
whose config changed.

## Where it is kept

Both documents are in one database, **`opentag.db`** in the config directory. It is not edited by hand: every change goes through the
web UI, the API or the command line, is checked the way the engine will load it, is saved whole or not at all, and makes a **version** with the
name of whoever made it. The directory must be writable by the user that runs the engine.

| You want to | In the web UI | On the computer of the engine |
|---|---|---|
| change the project | **Project** and the pages of streams, alarms, … | `opentag-engine config import project.json` |
| change the settings of the node | **Settings**, as a form or as text | `opentag-engine config set mqtt.port 8883`, `config unset`, `config get`, `config import node.yaml` |
| see who changed what, and go back | **History** | `opentag-engine config history`, `config restore 41` |
| have it as files: a backup, Git, another node | **History**, *Show*, `project.json` or `node.yaml` | `opentag-engine config export --out DIR` |

Add `--config DIR` to each command, and `sudo` where the directory belongs to a service. They also work when the engine does not start or the
web UI does not open. A running engine takes the change over when it is reloaded.

- **From version 2:** the first start moves the `project.json` and `node.yaml` of the directory into the database and keeps them as
  `project.json.imported` and `node.yaml.imported`. A file with one of these names that appears later is **not read**; the engine warns and
  names the command that takes it in.
- **Some settings change on the computer of the engine only,** because a page that could change them would reach beyond the project: where the accounts and
  the audit log are, the names of variables with secrets, files and folders, the destinations of the data logger, and the address of a
  broker whose password is set. The page Settings shows them with the reason.
- **Going back** makes a new version, so it can be undone the same way. When the older version allowed other PLC writes than
  now, you are asked which are to hold; nothing comes back unnoticed. The last 500 versions are kept.
- **What it protects against, and what not.** The file belongs to the user of the engine and nobody else can open it. When something
  other than OpenTag has changed what is in it, the engine refuses to load it and says so; `opentag-engine config repair` goes back to the
  newest version that is whole. An administrator of the computer can get around both, as around everything else on it.
- **Not in the database:** the scripts in `scripts/`, the [accounts and roles](users.md), the secrets, and the audit log. So going back to an
  older version never brings back an account or a permission.
- **A directory that cannot be written** (a container with `:ro`) with the two files and no database is read as files, and nothing can be changed there.

`opentag.db` can be copied while no engine runs; `config export` works at any time.

A directory with the files of the old layout (`poller.yaml`, `devices.json`, `devices_map.yaml`, `overrides.yaml`)
is not read: the engine says so and names `opentag-engine init`. Import your KEPServerEX export again
([import](../import/index.md)) or recreate the devices in the web UI.

## `node.yaml`: this node

Every key is optional and has a default. The keys below are the whole list.

| Key | Default | Meaning |
|---|---|---|
| `instance` | `opentag-1` | name of this server; used in the LWT topic and as the MQTT client id |
| `log_level` | `INFO` | `DEBUG` logs every request |
| `serialization_mode` | `load_balanced` | who has the next turn among [channels that share a medium](shared-medium.md): `load_balanced` or `priority` |
| `stats_interval_s` | `300` | one `device.stats` INFO line per device (cycle times); `0` = off |
| `mqtt.host` / `port` | `localhost` / `1883` | broker (8883 with TLS) |
| `mqtt.tls` / `ca_file` | `false` / `null` | TLS on, and an optional CA bundle; sets `isSecure` in the payload |
| `mqtt.username` / `password_env` | `null` / `OPENTAG_MQTT_PASSWORD` | user, and the **name** of the env var with the password |
| `mqtt.client_id` | `null` | `null` = `instance` |
| `mqtt.qos` / `keepalive_s` | `1` / `30` | |
| `mqtt.max_inflight` | `64` | QoS 1 messages the outbox drain keeps sent and unacknowledged at once, 1 to 1024. The drain's rate is at most `max_inflight` / round trip time (64 over a 50 ms link: about 1,280 messages a second). A broker or cloud service may allow fewer: AWS IoT Core allows 100 unacknowledged QoS 1 messages per connection ([how it drains](../northbound/index.md#how-fast-it-drains)) |
| `mqtt.topic_prefix` | `opentag` | first level(s) of every derived topic, e.g. `acme/plant-1` ([topics](../northbound/index.md)) |
| `runtime.worker_threads` | one for each CPU the process may use | threads that poll, 1 to 1024; the rest of the engine has as many, the API half. Read at the start: a change needs a restart ([priority and CPUs](../deployment.md#priority-and-cpu-pinning)) |
| `saf.path` | `data/saf.sqlite` | outbox file, relative to the working directory. A running engine locks `<saf.path>.lock`; a second one on the same outbox logs `outbox.shared`, because the two would send its messages twice |
| `saf.max_bytes` | 2 GiB | cap on queued topic + payload bytes; the oldest messages are dropped first |
| `sparkplug.replay_rate` | `1000` | messages per second the Sparkplug node hands the held history to the broker after the births, 0 to 100,000; `0` is unlimited. The default is a guess: use what your primary host can consume (a broker drops QoS 0 messages it cannot queue; [Sparkplug replay](../spec/payload-sparkplug.md#84-holding-data-while-the-host-is-offline-adr-0011)) |
| `saf.dir` | `data/outbox` | directory of the outboxes that have no path of their own (Sparkplug: `<dir>/sparkplug.sqlite`) |
| `saf.min_free_bytes` | 500 MiB | free disk to keep; below it an outbox stops growing |
| `saf.disk_policy` | `drop_oldest` | below the reserve: `drop_oldest` or `refuse` |
| `saf.memory_max_messages` | 10000 | messages held in memory while the outbox file cannot be used |
| `check.outage_hours` | 24 | outage the outboxes are sized for in `opentag-engine check` |
| `api.bind` / `port` | `127.0.0.1` / `8080` | the API and the web UI; on the network they answer once there is a [user account](users.md). There is no HTTPS: a plant network or a VPN, never the internet |
| `api.users_file` | `null` | the file of the [accounts](users.md#the-file), for a configuration folder that cannot be written: a whole path, or one relative to the **configuration folder** (not to the working directory, as `api.audit_log` is). `null` = `users.json` in the configuration folder |
| `api.manage_users` | `api` | who may change the accounts: `api` = an admin over the API and in the web UI too, `command_line` = only somebody with `opentag-engine user` on this computer. Everybody may change their own password either way |
| `api.token_env` | `OPENTAG_API_TOKEN` | from a version with API tokens: read once, to make the account `admin` of the token in this env var ([upgrade](../releases.md#from-api-tokens-to-user-accounts)). Leave it out of a new file |
| `api.tokens` | `[]` | likewise: read once, to make an account of each of these API tokens `{name, role: viewer\|operator\|admin, token_env}` |
| `api.audit_log` | `data/audit.jsonl` | audit log of config changes (JSON lines, hash-chained: each line has `seq` and `prev`; it rotates to `<file>.<UTC time>` at 16 MiB and rotated files are kept; `opentag-engine audit-verify` checks the chain) |
| `api.cors_origins` | `[]` | other web origins allowed to call the API (desktop app) |
| `api.max_import_bytes` | `67108864` (64 MiB) | largest request body of the project import routes (`POST /api/v1/project/import…`); every other route keeps 1 MiB. 1 MiB to 1 GiB. A KEPServerEX export of a plant is several MiB |
| `payload.float_decimals` | `4` | floats rounded to this many decimal places |
| `payload.bad_tags_field` | `true` | add `BadTags` for tags without good quality |
| `payload.timezone` | `Asia/Kolkata` | zone of the payload's `DateTime`; set your own (any IANA name, e.g. `UTC`) |
| `defaults.*` | see template | defaults for device fields a device does not set (`scan_ms`, `min_scan_ms`, `timeout_ms`, `retries`, `demote_after`, `demote_for_ms`) |
| `check.est_rtt_ms` | `60` | assumed round trip per request in `opentag-engine check` estimates |
| `derived.state_file` | `derived-state.json` next to `saf.path` | where totalizers keep their totals across restarts ([spec](../spec/derived-tags.md)) |
| `derived.persist_interval_s` | `10` | how often the totals are written (1 to 3600); a crash loses at most this much counting, a clean stop loses none |
| `derived.window_persist_interval_s` | `60` | how often the samples of time windows with `persist` are written (10 to 3600), to `derived-state.windows.json` beside the state file |
| `opcua_server.users[].write_role`, `.x509_write_roles` | none | the role a user of the OPC UA server writes to PLCs with ([writing over OPC UA](writes.md#7-writing-over-opc-ua)); without one they read. `x509_write_roles` is `{<name of the certificate file>: <role>}` for `x509_users`. Needs a `..._SignAndEncrypt` policy; set in the file, not over the API |
| `opcua_server.dynamic_tags_anonymous` | `false` | may an anonymous OPC UA session make or read a dynamic tag (a device's `dynamic_tags`, [OPC UA server](../northbound/opcua-server/index.md#dynamic-tags))? Off: `BadUserAccessDenied`; a user name or certificate session is served. Left out of the file while `false` |
| `writes.*` | off | the node's write switches ([write grants](#write-grants)). The `writes` feature is compiled into every build and is off until the node, the device and the tag all say so; [how to write](writes.md). `enabled` (default `false`), `interfaces` (`rest`, `opcua_server`; the others of the list are not built), `manage_grants` (`api`: an admin sets the grants in the web UI, or `file`: only on the command line), `audit_retention_days` (at least 365), `maintenance_max_hours` (1 to 8), `limits.*`, `confirm_ttl_s`, `two_person_ttl_s`, `idempotency_hours` |

| `connections.<name>` | none | where the output streams send, by a name (a slug); can be changed [over the API](streams.md#connections-over-the-api) too |
| `streams.*` | on | the limits of the [output streams](streams.md#configuration): `enabled`, `max_streams`, `outbox_dir`, … |
| `streams.file_dirs` | `["data/exports"]` | the folders a file connection may write to that is made over the API; relative paths start at the working directory; `[]` allows none |

The outbox settings are explained in [Northbound: store-and-forward](../northbound/index.md#store-and-forward).

Changes to `mqtt` connection settings and the LWT topic take effect at restart. A changed
`mqtt.topic_prefix` moves the data and status topics at the next reload.

## `project.json`: channels, devices, tags

The channels, devices and tags, and what each device publishes under. Edit it in the [web UI](../web-ui.md), import it, or write it as a file and [take it in](#where-it-is-kept).

```json
{
  "version": 2,
  "revision": 1,
  "title": "Plant A",
  "channels": [
    {
      "name": "Plant A",
      "enabled": true,
      "devices": [
        {
          "id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1",
          "driver": "modbus_tcp", "host": "192.0.2.10", "port": 502,
          "params": {"unit_id": 1, "zero_based": true},
          "scan_ms": 1000, "min_scan_ms": 1000, "timeout_ms": 3000, "retries": 2,
          "demote_after": 3, "demote_for_ms": 30000, "enabled": true,
          "publish": {"sub_device_id": "PLANT_A_PLC1", "env": "prod", "mode": "interval", "interval_ms": 10000},
          "tags": [
            {"name": "FLOW_1", "address": "400001", "dtype": "float32"},
            {"name": "PUMP_1_RUN", "address": "000010", "dtype": "bool", "scan_ms": 5000},
            {"name": "LEVEL_1", "address": "300005", "dtype": "uint16",
             "scale": {"raw_lo": 0, "raw_hi": 4095, "eng_lo": 0, "eng_hi": 10, "units": "m"}}
          ]
        }
      ]
    }
  ]
}
```

A tag polls at `max(tag.scan_ms or device.scan_ms, device.min_scan_ms)`. A tag with no
good read for 3 × that rate becomes `stale`. Pauses between requests and a limit for a connect: [Timing on the wire](timing.md).
A device that is reached over more than one address: [Other addresses of a device](paths.md).
Several channels over one radio or slow line: [Channels that share a medium](shared-medium.md).

`scale` turns the raw value into engineering units. The result is a `float64` unless **`scale.dtype`** names another number type (the
KEPServerEX "Scaled data type"): then it is that type everywhere, in payloads, OPC UA, Sparkplug and the data logger. A whole-number
type rounds half to even (2.5 is 2, 3.5 is 4); a value the type cannot hold is `bad_decode`, never cut off. A write to such a tag of a
whole-number type takes whole numbers only and is confirmed only by the same number read back. Changing it changes the column type the
data logger wants for the tag, as changing `dtype` does.

A channel, a device, a tag and a tag group can each have a `description`, a note for people. The web UI shows and edits those of
channels and devices, the API carries them, and OPC UA clients read them in `_System._Description`. A channel has no driver of
its own: the API and the UI list the drivers of its devices, and count its tags.

### Scan mode

`scan_mode` of a device says who decides when it is read. It is left out of the file while it is `periodic`.

| `scan_mode` | What is read |
|---|---|
| `periodic` (default) | every tag at its rate, all the time |
| `demand` | **nothing by itself**. A value comes from `POST /api/v1/devices/{id}/read-once` (**Read once** in the web UI), which reads every tag of the device |
| `client` | a tag **without a rate of its own** (no `scan_ms` on the tag or on a group above it) as often as the fastest OPC UA client asks, never faster than `min_scan_ms`, and at the device's `scan_ms` while no client watches it. A tag with a rate keeps it |

**`demand`.** The device is not connected until the first read. Its status has `scan_mode: demand`; until it is asked for the first
time its state is `offline` with no `last_error` (the web UI shows "on demand"). It never holds up `/health/ready`, is never demoted, and
`opentag-engine check` counts no load for it. A value is `stale` after 3 × its rate, as on any device, so set `scan_ms` to how long a
reading should count as fresh. Everything that waits for new values sees only what a read-once brings: alarms, the
data logger, streams, MQTT and derived tags. A write to such a device is refused unless its tags were read just before (the same
rule as for every device). Dynamic tags are read all the time, so `dynamic_tags.enabled` is refused together with `demand`.

**`client`.** The rate of an item is its sampling interval (that of the subscription when the client leaves it to it; an item that is
disabled does not count). Some things to know:

- Tags that are read in one request share its rate, which is the fastest one of them needs.
- A new, faster rate is taken within about a second, a slower one after five seconds, so a client that comes and goes does not make the rate jump.
- **A client can also slow a tag down.** When the only client asks for a value every 10 s, the tag is read every 10 s although
  `scan_ms` says 1000, and an alarm, a log group, a stream or MQTT gets it no more often either. A write whose interlock or last value
  is older than twice the configured rate is refused. Give such a tag a `scan_ms` of its own; `check` and the engine's start warn about alarms and
  writable tags on such a device.
- Without the [OPC UA server](../northbound/opcua-server/index.md), and on a push driver for the tags that the device reports by itself,
  `client` is the same as `periodic`.
- `check` prints how much load the clients can cause at most.

**Publish settings** (`publish`, per device): `sub_device_id` (the name on the wire), `topic` (default
`<mqtt.topic_prefix>/<channel>/<device>/data`), `env` (default `prod`), `mode` (`interval` or `on_change`),
`interval_ms` (10000), `heartbeat_ms` (300000; `on_change` only), `deadband` (absolute, `on_change` only), `format`.
A device without a `sub_device_id` loads with a warning.

In the web UI these are the **Publishing** section of the Edit device dialog (project tree, F2 or the context menu): SubDeviceId, topic, env, mode, interval, heartbeat and deadband (the last two only in on-change mode), message format (SubDevice JSON or IoT Gateway JSON) and the system tags. An empty field takes the default and removes the key from `project.json`. The page refuses an interval or heartbeat below 50 ms (the publisher never goes faster) and a value that is not a number. A project v2 does not read `devices_map.yaml` or `overrides.yaml`: what they held lives in `project.json`.

A serial device (`ab_df1`, `modbus_rtu`) needs the `transport`, `host` and `port` that reach its line (a serial
gateway or a local port) in its `params`/device settings; one still at `transport: unmapped` is disabled with a warning.

### Tag groups

A tag's group is in its name: `Pump.Motor.Speed` is the tag `Speed` in the group `Pump.Motor`, and that dotted name is what
the OPC UA NodeId (`ns=2;s=Channel.Device.Pump.Motor.Speed`), the MQTT payload and every reference use. A project that only
has dotted names needs nothing more. A device can also list **group objects**, for what a name cannot say: that a group
exists while it has no tags, and its description.

```json
"tags": [{"name": "Pump.Motor.Speed", "address": "400001", "dtype": "float32"}],
"groups": [
  {"path": "Pump", "description": "Feed pump P-101", "scan_ms": 500},
  {"path": "Spare", "enabled": false}
]
```

A group exists when a tag name has it as a prefix, when it is listed in `groups`, or when a listed group lies below it.
`groups` is left out of the file while it is empty, so a project without group objects is written as before. A group object
has `path`, `description`, `enabled` and `scan_ms`; the last two are left out of the file while they are at their defaults
(`true`, none), so a group written before they existed reads exactly as it did.

**A group's `enabled`.** Default `true`. A group with `"enabled": false` stops every tag in it and in the groups below it from
being read, **exactly as if each of those tags had `"enabled": false`**: no request on the wire, no subscription of a push
driver, no value in the tag store, nothing published, no OPC UA node with a value, no alarm or stream on it, and a derived tag
that reads one of them is refused like one that reads a disabled tag. A tag is read only if the tag, its device, its channel and
every group above it are enabled. The tag's own `enabled` is not changed (a group switched off and on again leaves each tag as
it was), and a tag cannot be switched on inside a disabled group. A [write grant](#write-grants) on a tag of a
disabled group is refused at load, as one on a disabled tag is.

**A group's `scan_ms`.** Same name and unit as a tag's, whole milliseconds, 0 or absent is "not set", negative is refused.
A tag is read at its own `scan_ms` if it has one; else at the `scan_ms` of the **nearest group above it that sets one**; else at
the device's `scan_ms`. The device's `min_scan_ms` still applies to the result, as it does to a tag's own rate. The tags that
end up with the same rate are read together, as before, and a push driver takes the rate as the sampling or publishing interval
of its subscription. The web UI's tag table shows the rate in effect and which group it comes from; `opentag-engine check`
counts the groups that set a rate and the groups that are switched off, and the tags that are not read because of them
(JSON: `groups_with_scan_rate`, `groups_disabled`, `tags_in_disabled_groups`). Nothing is written to the file from this: the
fold is made in memory when the project loads.

Checked when the project is loaded and by `opentag-engine check` (an error; the project does not load):

- a `path` that is empty or has an empty level (`Pump..Motor`), or a level that breaks the naming rules of tags (it starts
  with `_`, has leading or trailing spaces, or contains `"`);
- two group objects with the same `path`;
- a `path` that starts with `_System` or `_Statistics`;
- a `path` that is also the name of a tag of the device, or lies below one (`Pump.Speed.Raw` next to the tag `Pump.Speed`).

A tag that is a group only through another tag's name (`Pump` next to `Pump.Speed`, no group object) loaded before group
objects existed and still loads, with a warning: one name cannot be a variable and a folder at the same time, so rename one.

**Editing groups** (the [web UI](../web-ui.md#tag-groups) or the [API](../api/index.md)): create, describe, rename or move, delete.
Renaming or moving a group renames every tag below it in one change with one audit entry. A single tag is renamed and
deleted the same way ([below](#renaming-and-deleting-one-tag)). What names those tags
follows in the same change, or the change is refused (409) with the list of what stands in the way and nothing is written:

| Refers to a tag by name | Rename or move of the group | Delete of the group |
|---|---|---|
| alarm `tag`, derived tag input, column of a wide log group | rewritten | refused |
| tag of a field in a stream's `fields` shape (a row of all tags) | rewritten | refused |
| stream or log group `select` entry that names the tag or the group (`Channel/Device/Pump.Speed`, `group:Channel/Device/Pump`) | rewritten | refused |
| `select` entry that reaches the tags through a wildcard | not rewritten. Refused when the stream or log group would lose tags of the group, or pick up ones it excluded; allowed with a warning when it would pick up more | not refused: the wildcard just matches fewer tags |
| a [write grant](#write-grants) on a tag of the group | refused: change the grant first | the grant goes with its tag, as when a tag or device is deleted (the answer counts them) |
| an interlock of another tag's write grant that reads a tag of the group | refused | refused |
| text of a stream's template or script that mentions the tag | not rewritten; a warning names the stream | not checked |
| device publish settings | name no tag; nothing to do | nothing to do |

Deleting a group that has tags or groups in it needs `?recursive=true` (409 without it); the tags are deleted with it.
`PUT /api/v1/devices/{id}` replaces the device, so a body without `groups` drops its group objects, as a body without a
tag drops the tag. Clients that address tags by name (OPC UA NodeIds, MQTT tag names, a SCADA's item list) see the new
names after the reload; nothing forwards the old ones.

#### Renaming and deleting one tag

`PATCH /api/v1/devices/{id}/tags/{name}` with a new `name`, and `DELETE` of one tag or of several (`DELETE .../tags` with a list),
look at what names the tag, by the same code as the group routes. A tag that nothing names is renamed and deleted as before.

| Refers to the tag by name | Rename | Delete |
|---|---|---|
| alarm `tag`, derived tag input, column of a wide log group | rewritten; the answer lists it (`references_updated`) | refused |
| stream or log group `select` entry that is the tag's path | rewritten | refused |
| `select` entry that reaches the tag through a wildcard | not rewritten; a warning says that the stream no longer selects the tag, or now also selects it | not refused |
| a write grant on the tag, or an interlock of another grant that reads it | refused | the grant goes with its tag (the answer says so); an interlock reading it refuses |

A refusal is 409 with `detail` as a list of `{loc, msg, type}` and nothing written. There is no `force`. Unlike a group
rename, a single tag's rename does not refuse when a wildcard would stop matching it: the warning is the notice.

#### Deleting a device or a channel, and replacing a device

The same rule holds for the routes that drop many tags at once (D-515). `DELETE /api/v1/devices/{id}` is refused (409,
`detail` lists each reference, nothing written) while an alarm `tag`, a derived tag input, a column of a wide log group or an
exact `select` entry of a stream or log group names a tag of the device. `DELETE /api/v1/channels/{channel}` is refused for
the tags of every device in it. `PUT` of a device (and a `PATCH` whose `tags` list replaces the tags) is refused when the new
body leaves out a tag that something names, or that an interlock of a tag which stays reads; the tags the body keeps are no
reason. There is no cascade and no `force`: change or delete the alarm, derived tag, stream or log group first, then the device.
A `select` pattern (`Plant A/PLC1/*`, `group:`, `device:`) that merely reaches the tags does not refuse. The write grants of
the deleted tags, and a device's own `writes`, go with them and the answer counts them. A device or channel that nothing names
is deleted as before. Tags of the deleted device that read each other (an interlock) go together and are not a
reason, as when several tags are deleted in one request.

#### Renaming a channel or a device, and moving a device to another channel

**Rename channel…** and **Rename or move device…** are in the menu of the project tree. The dialog first shows what would change, and only then offers to do it.
Over the API it is `PATCH /api/v1/channels/{channel}` with another `name`, and `PATCH` or `PUT /api/v1/devices/{id}` with another `name` or `channel`;
`?dry_run=true` answers what would happen and changes nothing.

Every path below the name changes, so everything that names one follows in the same change, or nothing changes at all.

| Follows by itself | Does not follow |
|---|---|
| alarms, derived tags, streams and log groups; an entry of a `select` up to the name, with the pattern after it | a **write grant**: a device that can be written to is refused. Make its tags read-only, rename it, and make them writable again |
| the virtual devices of derived tags in the channel | a `select` whose pattern would no longer reach a tag, or no longer keep one out: refused with the list. Change the `select` first |
| the maps of the Modbus, IEC 104 and DNP3 servers, and `sparkplug.devices`, in the settings of the node | the text of a template, a jq program or a script: a warning says which one has the old name in it |
| the [access of users to the station](users.md#access-by-station) | other programs: OPC UA clients (the NodeIds change), subscribers of MQTT topics made of the names, a Sparkplug host |

Know this before you rename something that has run for a while:

- What is **logged already** stays under the old name. New rows and points have the new one.
- The **total of a totalizer** whose rate is a tag below the name starts again at 0. The preview names them: note the totals, and set them after the reload.
- An alarm that is active ends under the old path, and starts again under the new one.
- The next **import of a KEPServerEX export** still has the old name, so its review shows the device as a new one and as one that is gone.
- The new name is in force after the reload, like every change.
- **Going back** to a version from before the rename, on the page History, brings the old name back but not the access of users, which is not part of a version. Give it to them again.

### What a device write refuses

The API (and so the web UI) does not store settings no device can run with: a port outside 0 to 65535, or port 0 for a
driver that connects to `host:port` (Modbus TCP, Logix, PCCC over EtherNet/IP, S7, MELSEC, FINS); `scan_ms` or
`timeout_ms` below 1; `min_scan_ms`, `retries`, `demote_after` (0 turns demotion off) or `demote_for_ms` below 0; a negative
tag `scan_ms`; `params` the driver refuses; and a new device named like a REST path (`tags`, `values`, `plan`, `identity`,
`status`, `read-once`, `browse`, `tags:generate`). Only what a write sets or changes is judged. A file edited by hand is not
checked against these bounds at load, and an old value does not block an unrelated change (D-243).

## Write grants

PLC writes are designed in [RFC 0002](../rfc/0002-write-safety.md) and described in [PLC writes](writes.md). **The write
path is compiled into every build and is off by default (D-420):** nothing writes until the node (`writes.enabled` in
`node.yaml`), the device (`writes.enabled`) and the tag (its `write` block) all say so, for an account whose role the grant
lists. A build made with `--no-default-features` has no write path: it loads a project with grants, warns once per grant
("this build has no write feature; the write grant is ignored") and behaves exactly as without them.

Grants live in `project.json` only, are never created by an import or by the API, and there is no
wildcard form: a tag is writable only through its own `write` block, on a device whose `writes.enabled` is
true.

```json
{"id": "Plant A/PLC1", "driver": "modbus_tcp", "writes": {"enabled": true, "identity": {"vendor": "ACME", "serial": "1234"}},
 "tags": [{"name": "SPEED_SP", "address": "400120", "dtype": "float32",
           "write": {"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 85, "max_step": 10,
                     "confirm": "single", "interlocks": ["REMOTE == true"]}}]}
```

| Key | Rule |
|---|---|
| `dynamic_tags.enabled`, `.max`, `.idle_s` | dynamic tags ([OPC UA server](../northbound/opcua-server/index.md#dynamic-tags)): off by default; `max` 1 to 10000 (default 100) tags at a time; `idle_s` 5 to 3600 (default 60) seconds a tag no client holds is kept. Project v2 only; left out of the file while the device has no block |
| `writes.enabled`, `writes.identity` | the device switch (default off); with it on, `identity` is the pinned identity object, or `"none"` for a protocol that has none |
| `write.roles` | at least one of `operator`, `admin` |
| `write.interfaces` | at least one of `rest`, `opcua_server`, `modbus_server`, `dnp3`, `iec104`, `sparkplug`; must be listed in the node's `writes.interfaces` once the node enables writes |
| `write.min`, `write.max` | required for numbers, inclusive, engineering units; an unscaled integer must fit its dtype (a value outside `scale.dtype` is refused when it is written) |
| `write.max_step`, `write.allowed`, `write.max_length` | step limit per write; allowed values of the tag's type; a string needs `max_length` or `allowed` |
| `write.labels` | names of values, `[{"value": 0, "label": "Off"}, …]`: what people see and pick instead of the value. At most 200, of up to 64 characters, each value and each name once; a value must be one that the grant allows. A name allows nothing by itself: that is `allowed` |
| `write.max_per_minute` | 1 to 600, default 6 |
| `write.confirm` | `none`, `single` (default) or `two_person`; `two_person` only for `rest` (the other interfaces cannot hold a write for confirmation) |
| `write.interlocks` | `TAG == value` or `TAG != value`, joined with `&&`, on other tags of the same device |
| `write.maintenance_only`, `write.read_back` | default `false`, `true` |

A grant is set in the web UI ([making a tag writable](writes.md#making-a-tag-writable)) or in a file that is taken in on the command line. It is refused at load on a disabled tag, on a driver without write support (it is there for `modbus_tcp`,
`modbus_rtu`, `ab_logix`, `melsec_mc` and `simulator`), and on a tag whose scale cannot be inverted (square-root, empty range).

## Output streams

A project can list **output streams** (RFC 0006): each one selects tags, says when to send, shapes the data (a table of fields, a template, jq or JavaScript) and sends it to a connection named in `node.yaml` (`connections`): an MQTT broker, a web service, a file, a database, Kafka or NATS, keeping the messages while it is away. To write readings into a database table without SQL, follow the [step by step](streams.md#step-by-step-readings-into-a-database-table). Configuration, delivery, dead letters, controls, metrics and the template language are on the [Output streams](streams.md) page.

### Deleting through the API

`DELETE` of a device, a channel or a tag removes it from the project in one save: the version before is in the
[history](#where-it-is-kept), the answer's `changes` lists what was removed and the audit line names it. A change the loader
would refuse, or one whose audit line cannot be written, changes nothing. To give one another
name, [rename it](#renaming-a-channel-or-a-device-and-moving-a-device-to-another-channel).

## What `check` advises

`opentag-engine check --config DIR` estimates how busy each channel is: the requests of a scan times `check.est_rtt_ms`. Its devices are read one after the other, so over 100 % the cycles
overrun. The lines with `HINT:` say what to do about it, and the page **Check** of the web UI (**Tools**, **Check project**) shows the same:

| Hint | What to do |
|---|---|
| *move A/Large to a channel of its own, which leaves 70%* | Make a channel for each device that is named; channels are read at the same time. The devices of one serial line are named together, because they share it |
| *over 100% alone* | Another channel does not help this device: raise its `scan_ms`, read fewer tags, or put addresses next to each other |
| *2 channels poll 192.0.2.10:502 … up to 2 connection(s)* | Nothing, if it is meant. Each device opens a connection of its own, and many PLCs and gateways take only a few |
| *a Micro800 takes 16* | A limit that the maker names. For other devices look it up in the manual |
| *on one line, so the channels wait for each other* | A second channel does not make a serial line faster |

These are estimates: set `check.est_rtt_ms` to what you measure. How long an outage the outboxes cover is in the table *store and forward* ([how it is estimated](../northbound/index.md)).

## Secrets and environment variables

Secrets are never stored in config files. `node.yaml` and `project.json` hold only the
**names** of the environment variables that contain them. What is typed into the web UI or sent over the API is kept in
`opentag.ui.env` next to `node.yaml` (mode 0600); a variable that the environment sets to something wins over it. The engine reads that
file at the start and at each reload. A changed password of the MQTT broker (`mqtt.password_env`) needs a restart.

| Variable | Used for |
|---|---|
| `OPENTAG_MQTT_PASSWORD` | broker password (the name is `mqtt.password_env`) |
| `OPENTAG_ADMIN_PASSWORD` | the password of the account `admin`, which the engine makes at its start when there is no enabled admin: for [containers](users.md#containers) |
| `OPENTAG_API_TOKEN` and the names in `api.tokens[].token_env` | the API tokens of an older version, read once to make [user accounts](../releases.md#from-api-tokens-to-user-accounts) of them |
| the names in a connection's `user_env`, `password_env` and `token_env` | logins of the [output streams](streams.md#configuration) |
| `OPENTAG_CONN_<NAME>_<FIELD>`, `…_2`, `…_3` | the same for a connection made over the API: only in `opentag.ui.env`, do not set it yourself; an edit of the connections takes out what none of them names |
| the names in an OPC UA device's `params.username_env` / `password_env` | OPC UA client credentials |
| `OPENTAG_HEALTH_URL` | Docker health check URL (default `http://127.0.0.1:8080/health/live`) |
