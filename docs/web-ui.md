# Web UI guide

The engine serves a web UI at **`http://<engine>:8080/ui/`** (default `http://127.0.0.1:8080/ui/`). It needs no
installation and works at phone width. The [desktop app](#desktop-app) opens the same UI in a native window.

![The Configuration window](assets/ui/ws-root.png)

## Tokens and roles

Name your tokens in `node.yaml`; each secret lives in an environment variable:

```yaml
api:
  tokens:
    - {name: alice, role: admin, token_env: OPENCAP_TOKEN_ALICE}      # may change the configuration
    - {name: grafana, role: viewer, token_env: OPENCAP_TOKEN_GRAFANA} # read-only
  audit_log: data/audit.jsonl
```

`viewer` can read everything. `admin` can also change the configuration, reload and run a one-off read. The single
variable `OPENCAP_API_TOKEN` (`api.token_env`) is an admin token named `default`. Log in to the UI with a token; it is kept
in that browser tab only and sent as a bearer token. With no token configured, the UI answers only on localhost and
is read-only. Bind the API to localhost or a VPN address only.

### First login: set the token and the MQTT broker in the UI

When the engine starts with **no token at all** and has a config folder it can write, opening
`http://127.0.0.1:8080/ui/` on the same machine shows **First-time setup** instead of the project:

1. Choose the admin token (at least 12 characters, no spaces) or press **Generate a random token** and copy it.
2. Check the MQTT broker: host, port, TLS, user name, password and topic prefix.
3. Press **Save and log in**. You are logged in as the admin `default` at once.

The token and the broker password are written to **`opencap.ui.env`** next to `node.yaml` (mode 0600), never to
`node.yaml`, which gets only the broker's host, port, user name and the *name* of the password variable. The engine reads
`opencap.ui.env` when it starts; a variable that is already set (your own `opencap.env`, the service environment) wins over
it, and the file you manage yourself is never rewritten. The broker link is built when the engine starts, so **restart the
engine** after changing the broker; the page tells you when that is needed. **Skip for now** keeps the UI read-only.

The setup is open only while no token exists and only to requests for `localhost` that carry the UI's own header, so
nobody else can claim the token of a node that already has one (409). To change the token later, edit `opencap.ui.env`
(or set the environment variable) and restart.

## The Project (Configuration) window

![Project window with a device's tag table](assets/guide/27-device-tag-table.png)
*Select a device in the tree to see its tags with live values.*

![Tag properties](assets/guide/28-tag-properties.png)
*Double-click a tag, or press Enter or F2, for its properties.*


- **Left, the project tree:** Connectivity (channels, devices, and tags in their [tag groups](#tag-groups)), `_System`
  ([system tags](system-tags.md)), Aliases, Advanced Tags and Event Log. Arrow keys move; Right and Left expand and
  collapse. The filter box searches channels, devices and tags.
- **Right, a table for the selected node:** channels, devices, or the tags of a device (name, address, data type, scan rate,
  scaling, description, value, with a quality icon).
- **Properties:** double-click a row, press **Enter** or **F2**. Channel, device and tag properties are shown in tabs.
- **Bottom, the Event Log** with a severity filter, and a **status bar** with engine, version, device and tag counts and
  the connection state.
- **Menus and toolbar:** File, Edit, View, Tools, Runtime, Help. **F5** refreshes. View switches between the light and dark
  theme (remembered in the browser). Right-click a row for the actions that fit it.

![Device properties](assets/ui/props-device.png)

## Add, edit and delete channels, devices and tags

With an admin token you can create, change and delete channels, devices and tags.

1. Select **Connectivity** and choose **New Channel** (toolbar, File or right-click). Fill in the name and save.
2. Select the channel and choose **New Device**: name, driver (a list of the drivers this engine has), host, port, scan and
   timeout settings. Picking a driver fills in its usual port and shows that driver's own settings (byte order, unit id, rack
   and slot, ...) as a form with the defaults and a hint for each; **All settings as JSON** holds the same values for anything
   the form does not cover. **Test connection** connects with the unsaved device and reads its tags once; nothing is stored. A new device has no tags yet, so for it the button only checks the configuration and says nothing was read: add a tag, then edit the device and test again. The result tells how many tags could be read and why the others could not (for example `bad_comm`).
3. Select a device and choose **New Tag**: name, address (in the syntax of the device's driver), data type, scan rate,
   description and, if you want, scaling. A tag under a group (`Pump.Motor.Speed`) starts with its group in the name.
   **Add tags in bulk** takes one tag per line: `name, address[, data type]`.
   The dialogs list example addresses for the device's driver (click one to use it) and offer only the data types that
   driver reads. **Import tags from CSV…** (Edit menu or right-click on a device) reads a tag export from KEPServerEX or
   opencap (columns `Tag Name`, `Address`, `Data Type`; KEPServerEX type names such as `Word` and `Float` are converted)
   into the bulk list for you to check before **Create**; **Export tags to CSV** saves the selected device's tags.
4. Edit with **Edit device** or **Edit tag**; delete with **Delete** or the Del key. A tag's name cannot be changed. A tag, device or channel that an alarm, a derived tag, a stream or a log group still names is not deleted: the dialog lists what names it, and you change or delete that first.
5. **Duplicate Device…** (Edit menu or right-click on a device) opens the New Device dialog filled in from the selected
   device, with all its tags, for the same channel or another one: change the name and host and press **Create**. The
   publishing settings are copied too, so give the copy its own SubDeviceId in the device editor (**Publishing**) before two devices publish under one id.

### Tag groups

The tree shows the tags of a device in groups: `Pump.Motor.Speed` is the tag `Speed` in the group `Motor` of the group `Pump`.
A group comes from the dotted names of its tags or from a group object of the project (see
[Tag groups](configuration/index.md#tag-groups)), so a group with no tags shows too, with `0` next to it. The number next to a
group counts the tags in it and below it; its description is the tooltip. While the filter box has text the tags are listed
flat, by their full names.

Right-click a group (admin token):

- **New Tag** opens the tag dialog with the group's name filled in (`Pump.Motor.`).
- **New Tag Group…** makes a group in it; the same item on a device (or in the Edit menu) makes one directly under the device.
  Give a name, the parent group (empty for the device level) and, if you want, a description.
- **Rename or move…** changes the name or the parent. All tags of the group get their new names in one change. Alarms,
  derived tags, log group columns and selections that name them follow; the dialog then lists what followed and any
  warning. When something cannot follow (a tag with a write grant, a selection that would stop matching), nothing is
  changed and the dialog lists what stands in the way.
- **Properties** shows the group's path and counts and edits its description, its **Enabled** switch and its scan rate
  (read-only without an admin token). A group that is not enabled stops the tags in and below it from being read, exactly as
  if each had its own Enabled off: the tree dims the group and its tags and says "disabled" (or "disabled by" the group
  above), and the tag table dims them. A scan rate on a group is the rate of the tags in and below it that have none of their
  own; the group row shows it, and the tag table's scan column shows the **rate in effect** with the group it comes from (the
  tooltip says whether it is the tag's own, a group's or the device's). The engine refuses to switch off a group that a
  derived tag reads, and says which.
- **Delete** asks first. A group with tags or groups in it is deleted only after you tick **Also delete the tags and groups in
  it**; a group that an alarm, a derived tag, a log group or a selection names is not deleted, and the dialog lists them.

**Rename tag…** (right-click a tag) renames one tag. What names it (alarms, derived tags, log group columns, exact stream
and log selections) follows in the same change and the dialog lists it; a selection pattern is not rewritten and a warning
says when the new name enters or leaves one. A tag with a write grant, or one that an interlock reads, is not renamed: the
dialog lists why. **Delete** of a tag (or of the tags you ticked) is refused, with the list, while an alarm, a derived tag, a
log group or a stream names it. The dialogs cannot show what will follow before you press the button: the engine has no dry
run for them, so the list appears with the answer.

As with every edit here, the engine keeps polling the old names until **Reload**. An OPC UA client or a SCADA that addresses
the tags by name must be given the new names: nothing forwards the old ones.

**Wizards.** **New Channel…** and **New Device…** (the toolbar, the File and Edit menus, right-click) are wizards in the style of
KEPServerEX: pages for the channel, the device's name, its driver, communications (address, port and the driver's settings), scan
and timing, an optional **Test connection**, optional tags (typed, or **Browse tags** on the device as typed) and a summary. **Back**
keeps what you typed and **Nothing is saved before Finish**. If the engine refuses something at Finish, the page that owns the field
opens with the engine's reason. In opencap the driver belongs to the device, so the New Channel wizard also creates the channel's
first device; a channel without a device is still made with **New empty channel…**. A new device is polled after **Reload**.

**Tags from the PLC.** On a device with tags to add, **Browse tags…** (the table header, the Edit menu or right-click) opens the
device's own tag list as a tree: an Allen-Bradley controller's programs, tags, structure members and array elements, or an OPC UA
server's folders and variables. Tick what you want (a folder takes everything below it), press **Add selected tags**, check the
names and the result and press **Add**. **Auto-generate tags…** reads the whole device and proposes every tag the project lacks.
**Generate many tags…** builds tags from a pattern (`Reg{n}`, addresses 400001 to 400100) for devices with no tag list, such as
Modbus and S7; **Preview** marks the addresses the driver cannot read. **Address help…** (also in the tag dialog) explains the
driver's address syntax and checks one address. Browsing only reads and lists; nothing is written to the PLC, and nothing is saved
until you press **Add**. A reload starts polling the new tags.

**Several tags at once.** In a device's tag table, Ctrl-click (Cmd on a Mac) adds or removes a row, Shift-click takes a range,
Shift+Up/Down extends it and Ctrl+A takes all rows; Esc lets go. **Delete**, **Enable selected tags** and **Disable selected
tags** then act on every picked tag in one change (one revision, one audit entry), and either all of them are changed or none.

**Editing in the table.** Double-click the Address, Data Type, Scan Rate or Description of a tag to edit it where it stands:
Enter saves, Esc cancels. A data type, scan rate or description entered while several tags are picked is applied to all of
them; an address only to the tag you edited. Double-click any other cell to open the properties.

![New channel](assets/ui/real-new-channel.png)

![Edit tag](assets/ui/tag-edit.png)

Every change is validated the way the engine will load it (each error is shown next to its field), written atomically,
and recorded in the audit log. The previous file is kept as `project.json.bak`. The engine does not parse a tag's address
when saving: a wrong address shows as `bad_config` and `opencap-engine check` lists it.

!!! note
    A change is written to the files but not applied until you **reload** (Runtime menu, `POST /api/v1/reload`, or SIGHUP);
    only the channels that changed restart. The UI shows a banner while a reload is pending. If someone else changed the
    configuration since you opened it, the save is refused (`412`): the window refreshes, then apply your change again. If
    the config directory is read-only, the UI turns editing off.

How a device is published (SubDeviceId, topic, env, mode) is part of the device: the device editor has a **Publishing** section.

## Changing a value in a PLC

Only when the engine was built with the `writes` feature **and** `writes.enabled` is on in `node.yaml`. Otherwise the UI
says so (Tools, Writes…: "this build of the engine has no write support") and nothing here can change a value.

- **Where:** right-click a tag, **Change value…**. It is offered only for tags with a write grant that allows your role and
  the `rest` interface, on a device with writes enabled; otherwise it is greyed out with the reason as tooltip.
- **Steps:** type the value (range and largest step come from the grant) and **Review**. The engine returns a preview: the
  device identity it checked, the current value and its age, the value that will be sent, the confirmation mode and the
  time left. Type the value again and **Confirm**. The result shows the PLC's answer and the read-back, and links to the
  audit log. A preview nobody confirmed is cancelled when you close the window.
- **Two-person tags:** the request waits as *Waiting for approval*. A second operator or admin approves it in **Tools,
  Writes…**; you cannot approve your own request, but you can cancel it.
- **Writes panel:** state of the write path, counters, open maintenance windows, requests waiting and recent results, and
  **Stop all writes** (kill switch). The UI cannot turn writes on again: the node's operator does that on the node.
- **Roles:** operators and admins request, confirm, approve and cancel; viewers see the state only.
- The browser cannot set the `Date` header the write API checks, so the UI sends the same value as `X-Request-Date`.

## Streams

![Streams tab](assets/guide/17-streams.png)


**Streams** in the top bar lists the output streams of the project (RFC 0006) and opens one form per stream: general (id,
name, enabled), select (tag patterns, exceptions, quality, system tags), trigger (on change, interval, quality change,
device event, batch), shape (**Template** or **jq**; the **JavaScript** tab is shown but disabled, "coming after the first release", because the engine does not run it yet; a stream that already has one keeps its tab so you can see and change it),
sink (the sink type, **MQTT**, **HTTP**, **File**, **Database**, **Apache Kafka** or **NATS JetStream**, a connection of `node.yaml` of that type, and that sink's fields: topic, QoS and retain; or method, path and headers; or path, rotation and header line; or topic and record key (Kafka); or subject (NATS)) and delivery (outbox, retry, rate limit). Admins (when the node reports `streams_writable`) create, edit,
enable, disable and delete; everyone else sees the list and the forms read-only. The page uses the stream routes of the
engine with `If-Match`, so a change made by someone else since the page loaded is refused and the page says so. A trigger
of kind `any_of`, a preset shape or a script kept in a file is shown but not editable here: it is saved unchanged.
Below the form a **live preview** asks the engine what the stream would do with the current form (a second after you stop typing): how many tags match and which, the frame (and whether it was made from the live values, made up or supplied), the messages the shape produces (topic, content type, size, payload), warnings, and errors by stage. You can paste a frame of your own (a JSON object with a `samples` array) to shape instead of the live values. An error in the script with a line and column is also underlined in the editor. A jq program that does not compile is reported with its line and column; a shape the engine cannot run yet (JavaScript, for now) is shown as a notice, not an error.

The **Running** column shows what each stream is doing (running, waiting for data, **paused**, disabled, or an error with the engine's reason) and its numbers since the last reload: frames, messages made, messages **queued for the broker**, skipped, filtered and errors, and, when there is something to say, how many were dropped (rate limit, full queue or paused) and how many are dead letters. A line above the table says when no stream runs on the node. The page refreshes every few seconds while it is open.

Admins also see, for a running stream, **Pause** (it becomes **Resume**) and **Send a test message**. A paused stream drops what it makes and counts it; a test message goes through the stream's own connection, topic, QoS and retain flag even while paused. Both are audited. The delivery section of the editor has the outbox size, what to drop when it is full, the retry times, the rate limit, **Keep messages across restarts** (MQTT sinks only; off keeps them in memory only) and **Dead letters kept**. More in [Output streams](configuration/streams.md).

## Script editor (preview)

`#/script` (not in the navigation yet) opens the script editor that output streams will use: Monaco, with the script API's
typing (`schema/opencap-script.d.ts`) checked as you type, so a wrong `ctx` method, an unknown `frame` field or a call to
`fetch` is underlined and listed under the editor. **Ctrl+S** or **Format** formats the script. It is a scratch editor: nothing
is stored until streams exist. The editor is its own document with its own, slightly wider, content security policy (inline
styles only); the rest of the UI keeps the strict policy. Monaco's own menus are English only.

## Quick Client

![Quick Client with a device selected](assets/guide/16-quick-client.png)
*Live values as they are polled. Nothing here writes to a PLC.*


**Tools > Quick Client** (or the Quick Client tab) shows live values of the tags you pick, with quality and timestamp,
updated every second or two. Type an address such as `Water Plant.Tank1.Level_pct` to add one. It reads from the
engine's cache; it does not add load to the PLC.

![Quick Client](assets/ui/quick-window.png)

## Diagnostics

Select a device to see its state (`ok`, `offline`, `demoted`), last good time, errors, cycle time, read plan and identity
(vendor and model if the PLC reports them). **Read once** performs one read now. The `_System` and `_Statistics` tags
carry the same numbers ([system tags](system-tags.md)).

![Device diagnostics](assets/ui/diag-device.png)

## Event Log

![Event log](assets/guide/33-event-log.png)


The Event Log pane lists the engine's recent events, newest first: device connect and state changes, MQTT, reloads and
errors. Filter by severity. The same list is available from `GET /api/v1/events`.

## North servers

The **North servers** tab shows the servers that SCADA clients connect to, one card each: the
[Modbus TCP server](northbound/modbus-server.md), the [IEC 60870-5-104 server](northbound/iec104-server.md) and the
[DNP3 outstation](northbound/dnp3-outstation.md). The [OPC UA server](northbound/opcua-server/index.md) has its own tab and shows
here as a line.

- **State:** *Listening*, *Not running*, *Off* (not enabled in `node.yaml`), or *Failed to start*. A server that failed shows the
  reason in red (the port is taken, the settings are refused); the node tries again while it runs, and the error goes when the
  server listens.
- **Facts:** the address and port it listens on and since when, the points (mapped, and the map entries that did not resolve,
  listed with the reason), the connections against the limit, and the addresses the protocol uses.
- **Connections:** each connected client with its address, since when, requests, refused requests, refused commands and bytes;
  for IEC 104 whether data transfer is on, for DNP3 the master's link address and the events waiting for it. At most 100 are
  listed; the count is always complete.
- **Counters:** requests answered and refused, **commands refused** (every control, command and write a client sends is refused:
  these servers are read-only), connections accepted and turned away, bytes, and what the protocol counts (Modbus exceptions by
  code, IEC 104 interrogations and spontaneous ASDUs, DNP3 events buffered, confirmed and lost, refusals by function code).

The page is read-only for every role. The settings of these servers are in `node.yaml` and apply at the next reload; each card links
to the documentation page of its server. The page reads `GET /api/v1/modbus-server/status`, `/api/v1/iec104-server/status` and
`/api/v1/dnp3-server/status`, and the same numbers are in `/health` and `/metrics`.

## Other tabs

![Dashboard](assets/guide/24-dashboard.png)
*Dashboard: every device with its state, last good read and error count.*

![Config tab](assets/guide/21-config.png)
*Config: the configuration as the engine sees it, and whether a reload is pending.*

![Audit tab](assets/guide/23-audit.png)
*Audit: who changed what and when.*


- **Dashboard:** every channel and device with state, last good, errors and cycle time, the MQTT link and the outbox size.
- **Config:** the configuration as the engine sees it, validation results and the pending-reload status.
- **Audit:** who changed what and when (the audit log, `api.audit_log`).

Languages: the UI follows the browser's language and falls back to English.

## Desktop app

![The desktop app](assets/features/desktop-app.png)


The desktop app (Linux AppImage and deb, Windows MSI) keeps **connection profiles** (a name and an engine address) and
opens each engine's UI in its own window. It shows each engine's health and says plainly when the engine is
unreachable, needs a token or refused it. Tokens are stored in the system keychain, never in a file. Preferences, all off
by default: a tray icon, keep running in the tray when the window is closed, and start at login.

![Dark theme](assets/ui/ws-dark.png)
