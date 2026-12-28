# Import from KEPServerEX

OpenTag is built to take over from KEPServerEX, keeping the same device ids (`<channel>/<device>`), address syntax and
OPC UA NodeIds (`ns=2;s=<channel>.<device>.<tag>`), so a SCADA client changes only its endpoint URL.

## Status

`opentag-engine import-kep project.json [-c config] [--reports reports]` reads a KEPServerEX JSON export (Save as
JSON from the KEPServerEX Configuration) into an **empty** config directory and writes:

| File | Behaviour |
|---|---|
| `project.json` in the database of `config` | the project: the devices and tags, each device with a generated SubDeviceId (`stub`, `SUB_<SITE>_<DEVICE>`) in `publish.sub_device_id`; confirm each with the backend and edit it |
| `node.yaml` in the same | starting settings of the node, only when there are none |
| `config/.import-base.json` | the import's result, the *base* of the next import (below) |
| `reports/same_address.csv` | tags that read the same address, suspect groups first, for review |
| `reports/import_summary.json` | counts, what was excluded and why, and every problem found |

It refuses a directory that already holds a project; `--into` merges a new export into one (below).

Mapped drivers: Modbus TCP/IP Ethernet, Allen-Bradley ControlLogix (symbolic and data-table) and Micro800, Siemens
TCP/IP Ethernet, Mitsubishi Ethernet, OPC UA Client, Allen-Bradley DF1 (serial: behind a terminal server it imports as `tcp`, else skipped until you give the device
the transport, host and port that reach its COM port) and Omron FINS Ethernet, and the drivers listed in the
[driver pages](../drivers/index.md). Simulator, MQTT Client and U-CON devices, devices with
data collection off and devices without a usable host are listed as excluded. **An import never creates a write
grant** ([RFC 0002](../rfc/0002-write-safety.md)): tags that were Read/Write in KEPServerEX stay read-only.
Credentials in the export (OPC UA user and password) are not copied; the device gets the names of the environment
variables to set. Streams and write grants are not part of an import.

### Importing again into an existing project (`--into`, the three-way merge)

```
opentag-engine import-kep new-export.json --into config --dry-run   # the report, nothing written
opentag-engine import-kep new-export.json --into config             # apply: one new revision
```

The new export (*theirs*) is merged with the project as it is now (*ours*) and with the result of the last import (*base*,
`config/.import-base.json`). The merge is `config::import_merge` (D-227), wired to the normal project write by
`config::import_project` (D-412): the same validation, a new version and revision, the `If-Match` check and the audit
entry `config.import_kep` as any other config write. The CLI, the API and the UI call the same code.

**Per field:** the same on both sides, or unchanged in the export: ours stays. Unchanged in the project: the export's
value is taken. Changed on both and different: a **conflict**, and by default **yours wins** (`--prefer import`, or
`?prefer=import` on the API, lets the export win and says so in the report). A first import into a project without a base
keeps the devices already in the project as they are and only adds the new ones.

**Log groups** of the export are added (disabled) and never removed or overwritten over your edits ([below](#data-logger-log-groups)).

**Never touched:** streams, derived tags, alarms, `node.yaml`, and write grants (an import never creates, changes
or drops a `write` or a `writes`, RFC 0002 section 14.2; the merge refuses to report success if one would change).
A device or tag that the export dropped but that a derived tag, alarm, stream or log group still names is **kept**, with a
conflict "removed by import" and the reason. Devices you added yourself are kept (they were never in the base).

**Tag group objects** (`groups` of a device) are merged like the tags, by their `path`: a group or a description you edited
stays, one the export changed and you did not is taken, both changed is a conflict at `<device>/groups/<path>` (yours
wins by default). A group you added stays; one the export dropped goes unless you changed it. A group object whose path
is a tag of the merged device gives way to the tag and is reported as a conflict. A KEPServerEX tag group has no enabled
flag and no scan rate in the export, so the importer sets neither `enabled` nor `scan_ms` on a group; one you set stays (the
merge treats them like the description). The merge never drops a tag that an alarm, derived tag, stream or log group names,
so the reference check of a single tag's delete is already what an import does.

**Reported:** added, changed and removed devices and tags, what was kept because you changed it, the conflicts with both
values and the result, devices the export dropped, the excluded list (entries for devices that are in the project are
dropped from it), and **probable renames** (same driver, host, port and parameters and at least 80 percent of the tag
addresses in common). A rename is reported, never applied on its own: the old device is removed only if nobody touched it,
the new one arrives as an addition. A channel that cannot be read back is an error and nothing is written (422).

**Exit codes of `--dry-run`:** 0 nothing to resolve, 2 there are conflicts, 1 an error or refusal.

**Where the base lives.** `config/.import-base.json` next to `project.json`: the channels and the excluded list exactly as
the last import produced them, with `imported_at` and the source file name. It holds no credentials (an import never
copies them) and no secrets; it is written after the project, with 0600 on Unix, through a temporary file and a rename.
It is not part of the config revision (editing nothing in the project changes it), and an export of the project does not
include it. If it is missing or unreadable the next import is a first import (see above) and says so.
A crash between the two writes leaves the new project with the old base, which the next import treats as a changed
export; the reverse never happens (tested by killing the process during an apply).

**API.** The staged routes below: upload (`stage=true`) returns the merge report, apply writes it.
`prefer=yours|import` is a query parameter of the upload; an apply is refused with 412 when the project or the base
changed since the review. `GET /api/v1/whoami` has `import_writable` (an admin on a node with a config directory), which
the UI uses. In the UI the import page shows added, changed, removed, kept, conflicts and excluded as cards, the
conflict table and the probable renames before Apply; File > Import KEPServerEX project... opens it.


## In the web UI (the staged import)

![Import page](../assets/features/import-upload.png)
*Upload the export.*

![Import review](../assets/features/import-review.png)
*Review what would change before anything is written.*

![Import applied](../assets/features/import-applied.png)


The import page uploads the export, shows a review and writes it only when you apply it (an admin):

```
POST   /api/v1/project/import?stage=true&filename=plant.json   upload; the report has an import_id and expires_at
GET    /api/v1/project/import/{import_id}                      the report again
POST   /api/v1/project/import/{import_id}/apply[?apply=true]   write it (If-Match = the report's revision); apply=true reloads
DELETE /api/v1/project/import/{import_id}                      discard it
```

The review is the same report as the command's (counts, drivers, excluded devices, same-address groups, the log groups) plus what would change in the project (devices and tags added, changed, removed or kept, log groups added or updated, the conflicts and the probable renames). A staged import lives in `config/.import-staging/` (private to the service user) for an hour; the uploaded file is deleted as soon as it was read, and no credential is kept. Applying is one save that makes a version, and an audit line (`config.import_kep`); a changed configuration since the upload is a 412. An OpenTag export (`GET /api/v1/project`) is not accepted (422). The size limit of these routes is `api.max_import_bytes` (64 MiB by default).

## How KEPServerEX settings map

| KEPServerEX | OpenTag |
|---|---|
| Channel | channel (`project.json`); one request on the wire at a time per channel |
| Device | device, id `<channel>/<device>` |
| Channel and device description | `description` of the channel and the device |
| Tag group path | dot-joined tag name (`Group.Sub.TAG`) |
| Tag group (its description, and a group with no tags) | a group object of the device, `groups: [{path, description}]` ([tag groups](../configuration/index.md#tag-groups)); a group whose name cannot be kept (an empty name, a level starting with `_`, a name that is also a tag) is listed in the report and is not made a group object (its tags are imported as before) |
| Tag address / data type | `address` / `dtype` (native address syntax kept) |
| Array data type (`Word Array`, `Float Array`, ...) and the size in its address | `dtype` of the element and `array: [n]` or `[rows, cols]`; the size is cut off the address ([array tags](#array-tags)) |
| Tag scan rate | `scan_ms` per tag; tags with the same rate are read together |
| Scan mode "Request data no faster than" | device `min_scan_ms` |
| Scan mode "Request all data at scan rate" | device `scan_ms`, tag rates not set |
| Scan mode "Respect client-specified scan rate" (KEPServerEX's default) | device `scan_mode: client`; the tags **keep their scan rates**, and a tag with a rate is read at it. To let a tag follow its OPC UA clients, clear its scan rate ([scan mode](../configuration/index.md#scan-mode)) |
| Scan mode "Do not scan, demand poll only" | device `scan_mode: demand`: nothing is read until somebody asks (said in the report) |
| Scan mode "Respect tag-specified scan rate" | `scan_ms` per tag, `scan_mode: periodic` |
| Request timeout | `timeout_ms` |
| Connect timeout (s) | `connect_timeout_ms`, unless it is 3 s, which every device of an export has ([timing](../configuration/timing.md)); reported |
| Inter-request delay (ms) | `inter_request_delay_ms` |
| Virtual network, transactions per cycle | [`serialization_group`](../configuration/shared-medium.md) `Network <number>` and `transactions_per_turn`; reported. The mode of the networks is not imported: set `serialization_mode` in the node settings |
| Media-level redundancy (alternate addresses) | not imported: no export we have seen has it. Add them as the device's [`hosts`](../configuration/paths.md) by hand |
| Inter-device delay | not imported: no export we have seen names the property. Set the channel's `inter_device_delay_ms` by hand |
| Retry attempts | `retries` = attempts − 1 (KEPServerEX counts the first request) |
| Auto-demotion | `demote_after` (failed cycles), `demote_for_ms` |
| Tag scaling (linear, square root, clamps, negate) | `scale` |
| Scaled data type | `scale.dtype`; Double, the default, is left out. A type that is not a number is reported and Double used. The tag CSV carries it too |
| Driver-specific device properties | `params` ([drivers](../drivers/index.md)) |
| Physical medium **COM port** (DF1) | `params.transport: unmapped` with the COM port and the line settings: the device is skipped until you say how to reach the port |
| Physical medium **Ethernet encapsulation**, TCP/IP (DF1) | `params.transport: tcp`, `host` and `port` of the terminal server; the device's address wins over the channel's. A port the export does not have is 2101, KEPServerEX's default (said in the report) |
| Physical medium **Ethernet encapsulation** over UDP | reported; the device stays skipped until you set a TCP transport |
| Physical medium **Modem** | reported; the device is written with `enabled: false`, the line settings kept. opentag dials no modem |
| No physical medium, or a code that is not known | reported; the device stays skipped |
| IoT Gateway MQTT agent | `node.yaml` `mqtt` and each device's `publish`; payloads: [MQTT and payload](../northbound/index.md) |
| OPC UA server | [OPC UA server](../northbound/opcua-server/index.md) |

Not carried over (this is the list of what is **not imported**): array tags of BACnet/IP, SNMP, DNP3 and IEC 104 and any
array without a size in its address (reported per tag, above); aliases, Advanced Tags, Custom Alarms, IoT Gateway REST agents and the user manager. The Data Logger's log groups are imported ([below](#data-logger-log-groups)); what of them is not carried over is in their own report. The report no longer drops them silently: when the export holds any, `import_summary.json` has a `not_imported` section (alias names and count, Advanced Tag groups, Custom Alarm areas, Data Logger log groups and items) and the console prints a `not imported:` line. Alias names are listed, and in `not_imported.aliases.entries` each with the path it points to, so the SCADA's NodeIds that go through them can be re-created by hand (an alias is a second NodeId for a tag; OpenTag serves the tag under its own `<channel>.<device>.<tag>` id).

The medium and the terminal server properties are read as public clients of the KEPServerEX Configuration API name them; **no real export of an
encapsulated channel was seen**, so check host and port after the first import. The report names the devices of each kind in `serial_media`, in the dry run of the web UI too.

### Array tags

KEPServerEX has a data type for an array of each scalar type (JSON `servermain.TAG_DATA_TYPE` 20 to 34: String Array
20, Boolean Array 21, Char Array 22, Byte Array 23, Short Array 24, Word Array 25, Long Array 26, DWord Array 27, Float
Array 28, Double Array 29, BCD Array 30, LBCD Array 31, Date Array 32, LLong Array 33, QWord Array 34; the CSV writes the
names) and gives the size in the **address**, in the driver's own syntax. The importer cuts the size off and sets the
tag's `array` (D-508):

| target driver | the size in the KEPServerEX address | example |
|---|---|---|
| Modbus TCP and RTU, S7, MELSEC, Omron FINS, PCCC, DF1 | brackets after the address, a space or not: `[n]`, `[rows][cols]` or `[rows,cols]` | `400001 [10]`, `N7:0 [2][5]`, `DB1.DBW0 [5]` |
| ControlLogix (symbolic), Beckhoff ADS, OPC UA Client | brackets **after a space**; a bracket without one is an element of the address | `Recipe [8]`, `Tag[0] [2,3]` (from element 0), `MAIN.aValues [10]` |
| BACnet/IP | none: a bracket is an element index, and the length of an array is in no address | refused |
| SNMP, DNP3, IEC 104 | none: these drivers read single values | refused (one tag per OID, point or information object) |

A tag that cannot be an array is **skipped and listed in the report with the reason**, never imported as a scalar: no
dimension in the address, a dimension of 0 or that is not a number, more than two dimensions, more than 10 000 elements,
a driver that reads single values only. An element type the driver does not read behaves as for a single value (Char and
Byte widen, BCD, LBCD and Date are imported disabled). When a device has array tags the report says so once, because the
codes 20 to 34 are the scalar code plus 20 as KEPServerEX's documentation lists them and **were not checked against a
real export** (the project has none with an array tag): check the element types of the first import. What the planner of
a driver refuses for a given element type (a string array on a Modbus register, say) is reported by `check`, not by the
import.

### Data Logger log groups

**Shape: partly verified, mostly not.** The keys of a log group (`datalogger.LOG_GROUP_*`, `LOG_ITEM_*`, `TRIGGER_*`,
`TABLE_ALIAS_*`) were read from **one** real KEPServerEX 6.x export: the sanitised copy `tests/fixtures/kep_real_shape.json`
holds one disabled log group with seven items, one trigger and eight column mappings. The **meaning of the code numbers**
(time units, table selection, table format, trigger type) is **UNVERIFIED** beyond the values that one group has: the importer
reads unit code 0 as milliseconds (the group's 100, 500 and 1000 with code 0 look like KEPServerEX's defaults: an inference) and says so, loudly,
for every other code it relies on (1 to 4 as seconds, minutes, hours, days, in the order of the dialog). It does not use the
trigger-type code at all; it reads the two flags `LOG_ON_STATIC_INTERVAL` and `LOG_ON_DATA_CHANGE`. The test fixture with
several groups (`tests/fixtures/kep_log_groups.json`) is **synthetic**: built from those keys, with the variations a project
can have, so it proves the importer does what it says, not that KEPServerEX writes it like that. One real export with more
log groups would settle the code numbers; pass it through `scripts/sanitize_kep_export.py` and add it as a fixture.

What an import makes, per log group (`opentag_core::config::kep_logger`):

| KEPServerEX | OpenTag |
|---|---|
| the group (its name) | a log group `id` (the name as a slug, numbered when two collide), `name`, description |
| `LOG_GROUP_ENABLED` | **`enabled: false` always** (the export's flag is in the report): an import never starts writing to a database |
| log items `Channel.Device.Group.Tag` | `select.include` with the exact tag paths `Channel/Device/Group.Tag`; an alias is followed to the tag it points to |
| an item that is a system tag, an Advanced Tag, a tag of a device that was not imported or a tag that is not there | listed with the reason; a group with no item left is **not made** (it is in `log_groups.skipped`) |
| trigger: interval only | `{"kind": "interval", "every_ms"}` (100 ms to a day) |
| trigger: data change only | `{"kind": "on_change"}` |
| trigger: interval and data change | `on_change` with that `heartbeat_ms` (1 s or more); under 1 s an `interval` of that length, and the report says that a change between two rows is logged at the next one |
| a second trigger, a monitor item, start and stop conditions, a time-of-day trigger | **not carried over**, listed; a group with no usable trigger gets an `interval` of its update rate as a **placeholder**, and the report says so |
| `LOG_GROUP_TABLE_NAME` | `table` (a name OpenTag does not accept, such as one with a space, is replaced by one made from the group's name, with a note) |
| the data source name (`LOG_GROUP_DSN`) | a destination `kep-dsn-1`, `kep-dsn-2`, ... one per distinct data source name (groups that shared one share the destination). **The name itself is not copied** (it can name a server), nor are the DSN user name, its password or the store-and-forward directory: not into the project, the base file or any report. |
| table format and the column mapping (`TABLE_ALIAS_*`) | **not carried over**: OpenTag writes its own layout (`narrow`: time, tag, value, text, quality). The value column of each tag is listed in the report (`column_map`) for a `layout: wide` and `columns` made by hand |
| deadband of an item, batch id item, numeric ids as text, local-time timestamps, row buffer, store and forward, alias-table regeneration flags | **not carried over**, listed (store and forward is always on here: [outbox](../configuration/data-logger.md#3-when-something-is-wrong)); the properties that are not read are named in `other_properties_not_read`, never their values |

**Before a group can run:** the node needs a destination of that name. The report's `destinations_needed` has the `node.yaml`
text to start from (type `odbc`, `dsn` for you to fill in, the login in environment variables named `OPENTAG_KEP_DSN_<n>_USER`
and `_PASSWORD`). A group that is enabled without its destination is refused when the project loads; a **disabled** group may
name a destination the node does not have yet, which is how an import can load at all.

**Importing again.** Log groups are **added, never removed** by an import (a re-import has no way to know that a dropped log
group is not wanted). The three-way rule is the one of the devices, by group `id`: the project's group and the last import's
are compared with the new export's: a group you do not have is added (disabled), unless the last import already made it and you
removed it (then it stays removed, with a note); a group you never changed is updated to the export's; one that both you and the
export changed is a **conflict** (`log_groups/<id>`) and **yours stays** (`--prefer import` takes the export's); one that is not in
the export any more stays. The last import's groups are kept in `.import-base.json` (without them, a first import into an
existing project keeps every group you have and adds the others). If the merged groups would not load together (two groups that
share a table with other columns), none of the export's groups are merged and the note says why. The console and the API report
`log groups (added disabled, never removed): +n ~n, n kept as they are`.

### Advanced Tags and Custom Alarms in a real export

A real export (KEPServerEX 6.x, Save as JSON) holds the Advanced Tags plug-in as `_advancedtags` and the Alarms & Events plug-in as `_customalarms`. Each is a container with its default group (`AutoResetGroup`, `Area1`) and `common.ALLTYPES_HASHED_LEGACY_BLOB` byte arrays: an **opaque, hashed legacy blob**, not property lists. An export with a project that really uses derived (Advanced) tags or alarms does not expose their expressions, tag references, limits or deadbands as JSON properties either, so **no converter can be built from it**: the importer counts the containers and the blobs and leaves it at that. What a converter would need, and what to do until then:

* from the export, per Advanced Tag: name, group, type (Average, Derived, Min/Max, Reset, Summary, Timer ...), the referenced input tags and, for derived tags, the expression text; per alarm: name, area, the monitored tag, type (level, deviation, rate of change, digital), limit values, deadband, delay, severity and message text. Whether another KEPServerEX version or another export route exposes those as readable properties is unverified (only one export was available); a file that does would be passed through `scripts/sanitize_kep_export.py` and added as a second fixture.
* until then: list the Advanced Tags and alarms from the KEPServerEX configuration screens and re-create them as [derived tags](../spec/derived-tags.md) and [alarms](../northbound/index.md). Anything that was a value the SCADA read stays reachable through the device tags it came from.

### Test fixture from a real export

`scripts/sanitize_kep_export.py SOURCE.json OUT.json` makes a reduced, anonymised copy of a real export (names, hosts, secrets, hashes, DSN and paths replaced, structure kept, a few hundred KB). The committed `tests/fixtures/kep_real_shape.json` is such a copy; `engine/crates/opentag-core/tests/kep_real_shape.rs` pins its counts, exclusions, problem list and idempotent re-import, and checks that no `CANARY_*` secret of the fixture reaches any output. The source export itself is never committed.

What the importer reported for the full 141-channel, 157-device, 22,412-tag export it was checked against: 22,200 tags in 153 devices included; 4 devices excluded with their reason (MQTT client, simulator, data collection off) and one channel without devices; 29 problems, all expected (serial DF1 devices waiting for a `serial_ports` mapping and their unverified error-check and station-id notes, OPC UA credentials not copied, test channels kept, one trailing-space host, one Mitsubishi model note, two "request all data at scan rate" devices); 21,488 tags that ask for 10 or 100 ms (the KEPServerEX tag default is 100 ms) while the devices say "no faster than 1000 ms", so they are polled at 1000 ms as in KEPServerEX; 1,075 same-address groups of which 281 are suspect and look like copy-paste address errors in the source project (for example a pair of "start" and "stop" tags on one coil) and 794 are aliases.

## Moving over safely

1. Build the configuration, then run `opentag-engine check -v`: it shows each device's read plan and flags tags with an
   unusable address (`bad_config`) before anything goes on the wire.
2. `opentag-engine read "<channel>/<device>"` and compare every value with the KEPServerEX Quick Client.
3. Run side by side: point OpenTag at a test broker and slow the device (`min_scan_ms: 30000` in `project.json`) so the two
   servers do not compete for the PLC's connections. For PLCs with few free connections (Micro800), skip this and cut over directly.
4. Cut over channel by channel: disable the channel in KEPServerEX, remove the slow-down override, reload.
5. Watch `/metrics` (`poll_requests_total{result="conn_error"}` should stay flat), the device status topics and the Event Log.

## Tag lists as CSV

KEPServerEX keeps a device's tags as a CSV file (Tag Management, Export CSV / Import CSV). OpenTag reads and writes
the same file, so a tag list can be edited in a spreadsheet and moved both ways:

```
opentag-engine tags export "Plant A/PLC1" plc1.csv [-c config]
opentag-engine tags import plc1.csv --driver modbus_tcp --out tags.json [--default-type int16]
```

`export` writes the device's tags with the words KEPServerEX uses (`RO`, an empty `Scaling`; UTF-8, CRLF, no BOM; an `Enabled` column only when a tag is disabled; delete it
before importing the file into KEPServerEX). `import` converts a CSV to a JSON tag list for `project.json`: nothing is
written when a row fails, every failing row is listed with its line number, and each tag's address is checked with the
driver's planner (a bad address is a warning). `R/W` tags are imported as read-only: an import never creates a
[write grant](../rfc/0002-write-safety.md). Char, Byte, BCD, LBCD and Date become `int8`, `uint8`, `bcd16`, `bcd32` and `date` when the
device's driver reads the type (D-470; the table is on the [drivers page](../drivers/index.md)); where it does not, Char and
Byte become `int16`/`uint16` and BCD, LBCD and Date are imported disabled, with a warning either way. `Default` needs
`--default-type`. Array types are read as in the JSON import (below).

