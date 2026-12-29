# Web UI guide

The engine serves a web UI at **`http://<engine>:8080/ui/`** (default `http://127.0.0.1:8080/ui/`). It needs no
installation and works at phone width. The [desktop app](#desktop-app) opens the same UI in a native window.

![The Configuration window](assets/ui/ws-root.png)

## Signing in

People sign in with a user name and a password. A `viewer` looks at everything, an `operator` also acknowledges alarms and asks for
[PLC writes](configuration/writes.md), and an `admin` changes the configuration and the accounts. [User accounts](configuration/users.md)
has the rules, the command line and what to do on a network.

![The login page](assets/guide/01-login.png)

- The page that you asked for opens after signing in, so a bookmark or a link to a device works.
- After several wrong passwords for a name the page says how many seconds to wait.
- An admin who makes an account or sets a password chooses it for one sign-in: the page then asks for your own password before it shows
  anything else.
- You are signed in in this tab of the browser. Another tab, or this one after you closed it, asks again.

**Your name, at the top right,** opens a menu: what your role may do, **Change password…** and **Sign out**. With a new password you have
to sign in again wherever else you are signed in.

**When the session ends** (the engine was started again, somebody changed your account, or 12 hours without a request), a dialog over the
page asks for the password. Type it, and you go on where you were: a form that is half filled stays as it is, and what you had just sent
is sent again. **Sign in as somebody else** loads the page anew, and what was not saved is lost.

![The dialog over a form that is half filled](assets/ui/users-session-ended.png)

### First login: the first account and the MQTT broker

When the engine has **no account** and a config folder it can write, opening `http://127.0.0.1:8080/ui/` on the same machine shows
**First-time setup** instead of the project:

1. Choose a user name and a password (at least 10 characters). This account is an admin.
2. Check the MQTT broker: host, port, TLS, user name, password and topic prefix.
3. Press **Save and sign in**. You are signed in at once.

The account goes into `users.json` in the configuration folder, as a name and a hash. The broker password is written to **`opentag.ui.env`** in
the same folder (mode 0600), never to the settings, which get only the broker's host, port, user name and the *name* of the password
variable. The engine reads `opentag.ui.env` when it starts and at each reload; a variable that already has a value (your own `opentag.env`, the service
environment) wins over it, and the file you manage yourself is never rewritten. The broker link is built when the engine starts, so
**restart the engine** after changing the broker; the page tells you when that is needed.

**Skip for now** shows everything on this computer and lets nobody change anything. A blue line at the top leads back to the setup. An
engine that listens on the network has no such view: there the first account comes first.

On another computer the page says that there is no account yet, and what to do on the computer of the engine. It goes on by itself when
the account is there.

### Users

An admin has the page **Users** in the navigation: every account of this node with its access, whether it is enabled, and its last sign-in
(from the audit log). **Add user…**, **Access…**, **Password…**, **Disable…**, **Enable…** and **Delete…** each open a dialog that says what
happens. A change is in force at once, without a reload, and signs that person out.

**Access** is a table with a row for each station (a channel) and the boxes **Read**, **Write** and **Edit**, or a role for the whole node
([Access by station](configuration/users.md#access-by-station)). Somebody with access by station sees only their stations, and no page about the node.

![The page Users](assets/ui/users-list.png)

What the engine would refuse has no button: your own account (another admin has to change it), the only admin that is enabled, and
everything when the accounts are changed on the command line only or their file cannot be written. The page says why. In a
[redundant pair](configuration/redundancy.md) each node has its own accounts, and the page reminds you to make the change on both.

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
- **Large projects:** every list goes to its end, with thousands of devices or tags too. Home and End, Ctrl+A and Shift+click count the rows that
  are out of view as well. To find one, use the filter above the list: the search of the browser (Ctrl+F) sees only the rows around the ones in view.
- **Properties:** double-click a row, press **Enter** or **F2**. Channel, device and tag properties are shown in tabs.
- **Bottom, the Event Log** with a severity filter, and a **status bar** with engine, version, device and tag counts and
  the connection state.
- **Menus and toolbar:** File, Edit, View, Tools, Runtime, Help. **F5** refreshes. View switches between the light and dark
  theme (remembered in the browser). Right-click a row for the actions that fit it.

![Device properties](assets/ui/props-device.png)

## Add, edit and delete channels, devices and tags

An admin can create, change and delete channels, devices and tags.

1. Select **Connectivity** and choose **New Channel** (toolbar, File or right-click). Fill in the name and save.
2. Select the channel and choose **New Device**: name, driver (a list of the drivers this engine has), host, port, scan and
   timeout settings. Picking a driver fills in its usual port and shows that driver's own settings (byte order, unit id, rack
   and slot, ...) as a form with the defaults and a hint for each; **All settings as JSON** holds the same values for anything
   the form does not cover. **Test connection** connects with the unsaved device and reads its tags once; nothing is stored. Without tags it only opens the connection. Over UDP or a serial line that does not show that a device is there: add a tag. The result tells how many tags could be read and why the others could not (for example `bad_comm`).
3. Select a device and choose **New Tag**: name, address (in the syntax of the device's driver), data type, scan rate,
   description and, if you want, scaling. A tag under a group (`Pump.Motor.Speed`) starts with its group in the name.
   **Add tags in bulk** takes one tag per line: `name, address[, data type]`.
   The dialogs list example addresses for the device's driver (click one to use it) and offer only the data types that
   driver reads. **Import tags from CSV…** (Edit menu or right-click on a device) reads a tag export from KEPServerEX or
   OpenTag (columns `Tag Name`, `Address`, `Data Type`; KEPServerEX type names such as `Word` and `Float` are converted)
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

Right-click a group (as an admin):

- **New Tag** opens the tag dialog with the group's name filled in (`Pump.Motor.`).
- **New Tag Group…** makes a group in it; the same item on a device (or in the Edit menu) makes one directly under the device.
  Give a name, the parent group (empty for the device level) and, if you want, a description.
- **Rename or move…** changes the name or the parent. All tags of the group get their new names in one change. Alarms,
  derived tags, log group columns and selections that name them follow; the dialog then lists what followed and any
  warning. When something cannot follow (a tag with a write grant, a selection that would stop matching), nothing is
  changed and the dialog lists what stands in the way.
- **Properties** shows the group's path and counts and edits its description, its **Enabled** switch and its scan rate
  (read-only for everybody but an admin). A group that is not enabled stops the tags in and below it from being read, exactly as
  if each had its own Enabled off: the tree dims the group and its tags and says "disabled" (or "disabled by" the group
  above), and the tag table dims them. A scan rate on a group is the rate of the tags in and below it that have none of their
  own; the group row shows it, and the tag table's scan column shows the **rate in effect** with the group it comes from (the
  tooltip says whether it is the tag's own, a group's or the device's). The engine refuses to switch off a group that a
  derived tag reads, and says which.
- **Delete** asks first. A group with tags or groups in it is deleted only after you tick **Also delete the tags and groups in
  it**; a group that an alarm, a derived tag, a log group or a selection names is not deleted, and the dialog lists them.

**Channel properties…** (right-click a channel) has the settings of the channel: whether it is enabled, its description, the pause between two devices
([Timing on the wire](configuration/timing.md)), and the group it [shares its medium](configuration/shared-medium.md) with. **Edit device** has the [other addresses](configuration/paths.md) of a device, one `host:port` for each line.

**Rename channel…** and **Rename or move device…** (right-click one) first show what would change: what follows the new name, and what other
programs will see. Then the same button does it ([details](configuration/index.md#renaming-a-channel-or-a-device-and-moving-a-device-to-another-channel)).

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
opens with the engine's reason. In OpenTag the driver belongs to the device, so the New Channel wizard also creates the channel's
first device; a channel without a device is still made with **New empty channel…**. A new device is polled after **Reload**.

**Devices on the network.** You do not know the address of an EtherNet/IP device (an Allen-Bradley controller, a drive)? **Discover
devices…** (right-click on a channel, or the Edit menu) asks each address of a range who it is and lists those that answer: type the range, press
**Search**, look through the names and press **Add**. The devices are added without tags and polled after **Reload**. Nothing is changed in
a device, and the search goes on when you close the window. Read [Finding devices](configuration/discovery.md) before the first search, and show
the page to the people who own the network.

**Tags from the PLC.** On a device with tags to add, **Browse tags…** (the table header, the Edit menu or right-click) opens the
device's own tag list as a tree: an Allen-Bradley controller's programs, tags, structure members and array elements, or an OPC UA
server's folders and variables. Tick what you want (a folder takes everything below it), press **Add selected tags**, check the
names and the result and press **Add**. **Auto-generate tags…** reads the whole device and proposes every tag the project lacks.
**Generate many tags…** builds tags from a pattern (`Reg{n}`, addresses 400001 to 400100) for devices with no tag list, such as
Modbus and S7; **Preview** marks the addresses the driver cannot read. **Address help…** (also in the tag dialog) explains the
driver's address syntax and checks one address; the tag dialog also says while you type whether the driver can read the address. Browsing only reads and lists; nothing is written to the PLC, and nothing is saved
until you press **Add**. A reload starts polling the new tags.

**Picking tags of the project.** Alarms, derived tags, streams, log groups and the Quick Client have a button **Pick tags…**, **Pick a tag…** or **Find a tag…**. It
shows channels, devices, groups and tags as a tree, with a search over all of them. Ctrl-click picks one more, Shift-click all up to that row. A channel, device or
group you pick stands for all tags below it.

**Several tags at once.** In a device's tag table, Ctrl-click (Cmd on a Mac) adds or removes a row, Shift-click takes a range,
Shift+Up/Down extends it and Ctrl+A takes all rows; Esc lets go. **Delete**, **Enable selected tags** and **Disable selected
tags** then act on every picked tag in one change (one revision, one audit entry), and either all of them are changed or none.

**Editing in the table.** Double-click the Address, Data Type, Scan Rate or Description of a tag to edit it where it stands:
Enter saves, Esc cancels. A data type, scan rate or description entered while several tags are picked is applied to all of
them; an address only to the tag you edited. Double-click any other cell to open the properties.

![New channel](assets/ui/real-new-channel.png)

![Edit tag](assets/ui/tag-edit.png)

Every change is validated the way the engine will load it (each error is shown next to its field), saved whole or not at all,
and recorded in the audit log. The page **History** has the version before. The engine does not parse a tag's address
when saving: a wrong address shows as `bad_config` and `opentag-engine check` lists it.

!!! note
    A change is saved but not applied until you **reload** (Runtime menu, `POST /api/v1/reload`, or SIGHUP);
    only the channels that changed restart. The UI shows a banner while a reload is pending. If someone else changed the
    configuration since you opened it, the save is refused (`412`): the window refreshes, then apply your change again. If
    the config directory is read-only, the UI turns editing off.

How a device is published (SubDeviceId, topic, env, mode) is part of the device: the device editor has a **Publishing** section.

## Changing a value in a PLC

Only when writes are on for the node ([how](configuration/writes.md#2-the-layers-all-off-by-default)) (and the engine was built with the `writes` feature, as every release is). Otherwise
**Change value…** is not in the menu, **Tools, Writes…** says "Writes: off", and nothing here can change a value.

- **Where:** right-click a tag, **Change value…**. It is offered only for tags with a write grant that allows your role and
  the `rest` interface, on a device with writes enabled; otherwise it is greyed out with the reason as tooltip.
- **Steps:** type the value (range and largest step come from the grant) and **Review**. The engine returns a preview: the
  device identity it checked, the current value and its age, the value that will be sent, the confirmation mode and the
  time left. Type the value again and **Confirm**. The result shows the PLC's answer and the read-back, and links to the
  audit log. A preview nobody confirmed is cancelled when you close the window.
- **Two-person tags:** the request waits as *Waiting for approval*. A second operator or admin approves it in **Tools,
  Writes…**; you cannot approve your own request, but you can cancel it.
- **Writes panel:** state of the write path, counters, open maintenance windows, requests waiting and recent results, and
  **Stop all writes** (kill switch). An admin, or whoever has the permission `writes.switch`, turns them on again on the page **Writes**, with their password. When the engine cannot
  write its configuration folder, the stop ends with the next restart, and the window says so
  ([the kill switch](configuration/writes.md#4-the-kill-switch)).
- **Roles:** operators and admins request, confirm, approve and cancel; viewers see the state only.
- The browser cannot set the `Date` header the write API checks, so the UI sends the same value as `X-Request-Date`.

## Streams

![Streams tab](assets/guide/17-streams.png)

**Streams** in the top bar lists the output streams of the project (RFC 0006) and opens one form per stream: general (id,
name, enabled), select (tag patterns, exceptions, quality, system tags), trigger (on change, interval, quality change,
device event, batch), shape (**Fields**, **Template**, **jq** or **JavaScript**),
sink (the sink type, **MQTT**, **HTTP**, **File**, **Database**, **Apache Kafka** or **NATS JetStream**, one of the [connections](#connections) of that type, and that sink's fields: topic, QoS and retain; or method, path and headers; or a table and its key column, or an SQL statement and its parameters (Database); or path, rotation and header line; or topic and record key (Kafka); or subject (NATS)) and delivery (outbox, retry, rate limit). Admins (when the node reports `streams_writable`) create, edit,
enable, disable and delete; everyone else sees the list and the forms read-only. The page uses the stream routes of the
engine with `If-Match`, so a change made by someone else since the page loaded is refused and the page says so. A trigger
of kind `any_of`, a preset shape or a script kept in a file is shown but not editable here: it is saved unchanged.
**Fields** is a table of the message: one line per field with its name, what goes in (the value, the time, the quality, the tag's
names, a fixed text), its type, a unit conversion and the decimals; the arrows change the order. *One row for* chooses between a
message for each tag reading and one of all tags together, where each line names its tag and **Add a field for each selected
tag** fills the table from the patterns under Select. For a database the fields are the columns: choose *a table name* and OpenTag
writes the INSERT, or *your own SQL statement*. [Step by step](configuration/streams.md#step-by-step-readings-into-a-database-table).

![The Fields tab of the stream editor](assets/guide/34-stream-fields.png)

Below the form a **live preview** asks the engine what the stream would do with the current form (a second after you stop typing): how many tags match and which, the frame (and whether it was made from the live values, made up or supplied), the messages the shape produces (topic, content type, size, payload), for a database the SQL statement and the rows it would be given, under the names of their columns, warnings, and errors by stage. You can paste a frame of your own (a JSON object with a `samples` array) to shape instead of the live values. An error in the script with a line and column is also underlined in the editor. A jq program that does not compile is reported with its line and column, and a parameter of an SQL statement that the message does not have is an error too. The preview does not ask the database whether the table and its columns exist.

![The row of a database stream in the preview](assets/guide/35-stream-row.png)

The **Running** column shows what each stream is doing (running, waiting for data, **paused**, disabled, or an error with the engine's reason) and its numbers since the last reload: frames, messages made, messages **queued for the broker**, skipped, filtered and errors, and, when there is something to say, how many were dropped (rate limit, full queue or paused) and how many are dead letters. A line above the table says when no stream runs on the node. The page refreshes every few seconds while it is open.

Admins also see, for a running stream, **Pause** (it becomes **Resume**) and **Send a test message**. A paused stream drops what it makes and counts it; a test message goes through the stream's own connection, topic, QoS and retain flag even while paused. Both are audited. The delivery section of the editor has the outbox size, what to drop when it is full, the retry times, the rate limit, **Keep messages across restarts** (MQTT sinks only; off keeps them in memory only) and **Dead letters kept**. More in [Output streams](configuration/streams.md).

The **Built in** table lists the outputs a node has without a stream. **Customise…** (for who may change the project) makes a copy that is an ordinary stream: the dialog shows what the copy does not do as the original does and
what cannot be copied before anything is made, then opens the new stream, disabled, for editing. [How to change over](configuration/streams.md#a-copy-that-you-can-change).

### Connections

![The Connections tab](assets/guide/36-connections.png)

The tab **Connections** (`#/streams/connections`) has the places the streams send to: a broker, a web service, a database or a folder, each
with its address and its login. The list says for each one what kind it is, where it goes, which streams use it, and whether it is connected
now, with its last error. A connection that no enabled stream uses is not opened, so it says *Not in use* or *Its streams are disabled*.

- **New connection** asks for the kind first, then only for the fields of that kind; the ones that are rarely needed are behind **More
  settings**. An error of the engine stands at its field.
- **Test connection** tries what is in the form without saving it and says beside the button what happened and how long it took.
- **Passwords and tokens** are never shown. A field says *is set*, and is kept when you leave it empty. When the address changes or the
  protection gets weaker, the engine asks for the password again, and the message is at that field.
- **Certificates and credentials files** are files on the computer this node runs on, and the form takes their paths. A web service with `https://` and NATS with TLS
  can have an authority of your own and a certificate for this node; **Test connection** says when one of the files does not fit.
- **Delete** asks first. While a stream uses the connection the page names the stream and does not delete.
- In the form of a stream, **New connection…** beside the choice (or **Set up a connection**, when there is none of the kind) opens the same
  form over the stream. What you typed stays, and the new connection is chosen.
- A change waits for a reload like every other: the bar at the top says so and has **Reload now**. Until then the list says that the
  connection runs with the old settings.
- **Roles:** only admins change connections. Operators and viewers see the list, the addresses too, and no password or token. So do not put a
  key into an address (URL).

![The form of a new connection](assets/guide/37-connection-form.png)

More, and the same in `node.yaml`: [Output streams](configuration/streams.md#connections-in-the-web-ui).

## Script editor (preview)

`#/script` (not in the navigation yet) opens the script editor that output streams will use: Monaco, with the script API's
typing (`schema/opentag-script.d.ts`) checked as you type, so a wrong `ctx` method, an unknown `frame` field or a call to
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

## Trends

![Trends of three tags over 30 days](assets/features/trends.png)
*Three tags over 30 days: the line is the average, the band behind it reaches the short peak, and what is not known is marked.*

The **Trends** tab shows how up to eight tags went over the last minutes, hours or weeks, and what they do now. Any role can use it.

1. Type a part of a tag's name and choose it. Or choose **Trend** for a tag in the project tree or on a device's page.
2. Choose a range: the last 5 minutes to 30 days, or **From–to** with date and time (the time of your computer). **Earlier** and
   **Later** step through the time. Drag over a chart to zoom in; **Zoom out** goes back.
3. Move the pointer over a chart to read the values of all tags at that time. The arrow keys do the same.

- **Strips** gives each tag its own chart over one time axis. **In one chart** puts tags with the same unit over one scale.
- **Long ranges** show averages. The band behind the line goes from the lowest to the highest value, so a short peak is not lost.
  Of a log group that writes on change they show the last value of each stretch: an average of rows that stand for a second and rows
  that stand for a day would be false.
- **Gaps are shown as gaps.** Hatched: the quality was not good, for example `bad_comm`, or the value was not a number. Grey: no
  values, because the engine or the log group did not run. For a log group that writes on change the last value holds until the next
  one, also while the engine was stopped: give the group a heartbeat if you need to see that.
- **Dashed** is a last value of which the database does not say whether it held: the log group writes only good values, or only in its
  run window.
- **Live:** while the range ends now, new values come in and the axis moves along. **Pause** holds it.
- **Values as a table** lists the values, and **Save as CSV** saves those of the chosen range: the rows, or the averages (on change
  the last values) with their lowest and highest value when the range is long. The value of a tag that is written on change and that
  held when the range began is among them, with the time it was written. For an average the file says in `count` of how many rows it
  is, and in `not_good` how many rows had a quality that is not good; `quality` is that of the last of them.
- The address of the page holds the tags and the range. Bookmark it, or open it in a second window.

**Trends of the past need a log group** that writes the narrow table (the default) to a **SQLite** destination; see
[Data logger](configuration/data-logger.md#reading-the-values-back-get-apiv1history). Values that go only to PostgreSQL, ODBC or CSV are
not read back. A tag that no such group writes can be watched too: its line begins when you add it and is gone when you leave the page.
Text tags and arrays cannot be drawn.

## Diagnostics

Select a device to see its state (`ok`, `offline`, `demoted`), last good time, errors, cycle time, read plan and identity
(vendor and model if the PLC reports them). **Read once** performs one read now. The `_System` and `_Statistics` tags
carry the same numbers ([system tags](system-tags.md)).

![Device diagnostics](assets/ui/diag-device.png)

## Event Log

![Event log](assets/guide/33-event-log.png)


The Event Log pane lists the engine's recent events, newest first: device connect and state changes, MQTT, reloads and
errors. Filter by severity. The same list is available from `GET /api/v1/events`.

An admin has a second tab there, **Trace**: for a few minutes it records what OPC UA clients ask the node
([protocol trace](northbound/opcua-server/index.md#protocol-trace)).

## North servers

The **North servers** tab shows the servers that SCADA clients connect to, one card each: the
[Modbus TCP server](northbound/modbus-server.md), the [IEC 60870-5-104 server](northbound/iec104-server.md) and the
[DNP3 outstation](northbound/dnp3-outstation.md). The [OPC UA server](northbound/opcua-server/index.md) has its own tab and shows
here as a line.

- **State:** *Listening*, *Not running*, *Off* (not enabled in the settings), or *Failed to start*. A server that failed shows the
  reason in red (the port is taken, the settings are refused); the node tries again while it runs, and the error goes when the
  server listens.
- **Facts:** the address and port it listens on and since when, the points (mapped, and the map entries that did not resolve,
  listed with the reason), the connections against the limit, and the addresses the protocol uses.
- **Connections:** each connected client with its address, since when, requests, refused requests, refused commands and bytes;
  for IEC 104 whether data transfer is on, for DNP3 the master's link address and the events waiting for it. At most 100 are
  listed; the count is always complete.
- **Counters:** requests answered and refused, **commands refused** (every control, command and write a client sends is refused:
  these servers are read-only), connections accepted and turned away, bytes, and what the protocol counts (Modbus exceptions by
  code, IEC 104 interrogations and spontaneous ASDUs, who has the data of an IEC 104 redundancy group, DNP3 events buffered, confirmed and lost, refusals by function code).

The page is read-only for every role. The settings of these servers are on the page **Settings** and apply at the next reload; each card links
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
- **Settings** (permission `node.settings`): every setting of the node as a form, with its default and what it may be, or as text. Settings that change
  only on the computer of the engine are shown with the reason.
- **History** (`project.edit` or `node.settings`): the versions of the configuration, what each changed, by whom, a download of it as files, and *Go back to this
  version…* ([more](configuration/index.md#where-it-is-kept)).
- **Audit:** who changed what and when (the audit log, `api.audit_log`).
- **Users** and **Roles** (`users.manage`): who may sign in, and what they may do ([Roles](configuration/users.md#roles)).

Languages: the UI follows the browser's language and falls back to English.

## Desktop app

![The desktop app](assets/features/desktop-app.png)


The desktop app (Linux AppImage and deb, Windows MSI) brings an engine for **this computer** and keeps a list of engines on
other computers. It opens each one's UI in its own window and says how each is: unreachable, without an account, refused, or how many
of its devices answer. Each entry has a user name, and its password is in the keychain of the system, never in a file: the window opens
signed in. The engine of this computer has no login: the app is its admin, so its windows have no password to change and no signing out.

- The engine of this computer runs as long as the app does. *Open* starts it if it has to. For a plant that has to be polled day
  and night, [install the engine as a service](install.md) and add it to the list.
- Preferences, all off by default: start at login, keep running in the tray when the last window is closed, start the engine with
  the app, and open the engine you opened last.
- Starting the app a second time shows the one that runs.
- An engine that does not answer is not opened: the list says why.

![Dark theme](assets/ui/ws-dark.png)
