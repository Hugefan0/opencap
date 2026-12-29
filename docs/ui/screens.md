# Web UI and desktop app: screens and interactions

The reference for what OpenTag's web UI shows and does on each KEPServerEX-parity screen (#26,
ADR-0010). The desktop app (`desktop/`) opens the same bundle from each engine, so everything here
applies to it as well. Only the remote-node switcher (screen 13) lives in the desktop launcher.

Use this file to keep UI issues small: an issue names a screen and the rows it builds, and the
section says what "done" looks like. Feature IDs (`UI-16`, `DEV-06`, …) refer to the KEPServerEX
parity plan in [`plan/features/`](../../plan/features/). Issue numbers say where the work is
tracked. Wireframes are ASCII, at desktop width, and show content and order rather than final
styling.

**Status of this document:** a specification. Screens marked *Done* describe what is on `main`;
the others are the target for the issues named.

## Contents

- [0. Rules every screen follows](#0-rules-every-screen-follows)
- [Screen index](#screen-index)
- Screens:
  [1 Project tree](#1-project-tree) ·
  [2 Channel editor and new-channel wizard](#2-channel-editor-and-new-channel-wizard) ·
  [3 Device editor and new-device wizard](#3-device-editor-and-new-device-wizard) ·
  [4 Tag table](#4-tag-table) ·
  [5 Quick Client](#5-quick-client) ·
  [6 Device diagnostics](#6-device-diagnostics) ·
  [7 North agents](#7-north-agents) ·
  [8 Event log](#8-event-log) ·
  [9 Import wizard](#9-import-wizard) ·
  [10 Users and signing in](#10-users-and-signing-in) ·
  [11 Certificates](#11-certificates) ·
  [12 Node and redundancy status](#12-node-and-redundancy-status) ·
  [13 Remote-node switcher (desktop)](#13-remote-node-switcher-desktop) ·
  [14 Settings and revisions](#14-settings-and-revisions)
- [Accessibility and theming](#accessibility-and-theming)
- [Missing API endpoints](#missing-api-endpoints)

## 0. Rules every screen follows

### Architecture
- The UI is the static bundle under `/ui/`: plain HTML, CSS and JS with the vendored Alpine.js CSP
  build, and no build step (ADR-0010, D-044). It runs under `script-src 'self'`, with no inline
  script and no eval.
- It talks only to the public API: REST under `/api/v1` plus the live-values WebSocket `/api/v1/ws`
  (D-067). `tests/unit/test_ui.py` checks every call site. A screen needing data the API lacks gets
  an endpoint in the contract first ([missing endpoints](#missing-api-endpoints)), never a private
  route.
- Hash routes (`#/<screen>/<arg>`), so the same files work from any origin and inside the desktop
  window. An argument that is a device id keeps its `/` (`#/edit/SITE%20MODBUS/Device1`).
- Who is signed in has a session (RFC 0005). It stays in the tab's `sessionStorage` as
  `opentag.session` and goes into the header `X-OpenTag-Session`, and into the subprotocol of the
  WebSocket. The desktop app writes it there for the engine's own origin. There are no cookies.
- **No visible text is written into the markup or the code.** Every string comes from the table of
  the user's language, `src/opentag/api/ui/i18n/<lang>.json` (English is `en.json`; #235):
  `t('key')` and `rich('key')` in `index.html`, `tr('key', {vars})` in `app.js`. `tests/unit/test_ui.py`
  fails on text outside the table, on a key the code uses that the table lacks, and on a key nothing
  uses. A new screen adds its keys under its own prefix (`quick.*`, `import.*`, `events.*`).

### Read-only toward PLCs (ADR-0008)
No screen has a control that writes a value to a PLC: no value input in the Quick Client, no "set
value", and no writable system tags (UI-17, TAG-06, SYS-09 are out of scope). The footer says so
on every page. The only actions that reach a PLC are reads: **Read now**/**Read once**, identity,
a device test (UI-05) and device discovery (CH-16). They are rate-limited and role-gated.

### Roles
A user account has one of three roles (RFC 0005). The engine checks each request; the page leaves out
what would be refused.

| Capability | viewer | operator | admin |
|---|:-:|:-:|:-:|
| See status, configuration, values, Quick Client, diagnostics, events, audit | ✓ | ✓ | ✓ |
| Change one's own password, sign out | ✓ | ✓ | ✓ |
| Acknowledge alarms, ask for a PLC write where a tag allows it (RFC 0002) | | ✓ | ✓ |
| Edit the configuration, import, reload, test a device, discover devices, read once | | | ✓ |
| Purge an outbox, change forward mode, manage user accounts and certificates | | | ✓ |

A control the role may not use is hidden or off, and its tooltip says why ("Your role is viewer: only an
admin can change this.").

### Writes and conflicts
- Every configuration write sends `If-Match: <revision>` from the last read (03 §3.6). On 412 the
  form keeps the user's input and says "Someone changed the configuration since you loaded it.
  Load it again, then redo your change." On 428 (a bug in the UI) the same message appears.
- 422 answers list `{loc, msg}`. The message appears next to the field named by the first `loc`
  element, and the rest above the form (PRJ-05).
- A write changes the files only. The **pending-reload banner** names what a reload would start,
  restart or stop, and offers **Reload now** (admin). A screen may offer "save and reload" with
  `?apply=true` instead (D-039).
- When the config directory is read-only, every edit control is off and a banner names the path
  (`config_writable_reason`, RT-05).

### Shared states
- **Loading:** a muted "loading…" line where the content goes, after 300 ms (no spinner flash).
- **Empty:** a sentence that says what to do next, with a link ("No channels yet: add one or import
  a KEPServerEX project").
- **401 `session_ended`:** the page stays as it is, and a dialog over it asks for the password
  ([screen 10](#10-users-and-signing-in)). No other 401 does this. **403:** the reason from the answer, inline.
  **404:** "not found or no longer there" with a link up one level. **503:** the reason (no config
  directory, or the config directory is read-only).
- **Not polled:** a device that is configured but not polled (channel disabled, not reloaded, not
  selected with `--site`) says so in every screen that shows runtime data.
- **Polling cadence:** REST polling runs only while the tab is visible: dashboard 5 s, device page
  2 s, pending banner 30 s. Live values come from the WebSocket.

### Long lists
A list of more than 100 rows has only the rows in view in the page (`engine/ui/longlist.js`, D-795, `tests/ui/long_lists.js`): the project tree, the tables
of channels, devices, tags and system tags, the dashboard, the Quick Client, the pages of a channel and a device, the device editor, the check page and the tag picker. It
looks and works like a short one: the scrollbar, Home, End and the arrows, a selection, a link to one row, and what a screen reader says all count every row. A new page that shows a row for each device or
tag uses `x-long` and works on its own list, never on the rows in the page. The search of the browser (Ctrl+F) finds only the rows that are drawn; the filter of the list finds all.

### The shell

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ opentag  Project  Dashboard  Quick Client  Config  Import  Audit  Users    alice · admin ▾      │
├──────────────────────────────────────────────────────────────────────────────┤
│ [info]  There are no user accounts yet: ...  Make the first account   (open mode)│
│ [warn]  Changes not applied yet: SITE MODBUS changes.          [Reload now]   │
│ [ok]    Reloaded: restarted SITE MODBUS                                   [×] │
├──────────────────────────────────────────────────────────────────────────────┤
│                               screen content                                 │
├──────────────────────────────────────────────────────────────────────────────┤
│ read-only towards PLCs, except for tags with rules on the page Writes · licences          │
└──────────────────────────────────────────────────────────────────────────────┘
```

*Users* is there for an admin only. The other pages with a tab of their own are left out here. At phone width the navigation
wraps and tables become stacked cards.

## Screen index

| # | Screen | Route | Status | Work | Plan |
|---|---|---|---|---|---|
| — | Dashboard, Check, Audit | `#/dashboard`, `#/check`, `#/audit` | Done | #63 | PRJ-14, ADM-21 |
| 1 | Project tree | `#/tree` (also the landing page), `#/config` (`#/channel/<c>`) | Read-only tree and properties panel on `#/tree` (D-141, D-144, screenshots in `docs/ui/screenshots/`): channels, devices, tag groups from dotted names, configured tags with address, type and scan settings, a read-only tag table; the editors wait for the write routes | #103, #117 | UI-03, CH-01, TAG-14/15 |
| 2 | Channel editor, new-channel wizard | `#/channel/<c>`, `#/new/channel` | Editor partial; wizard not started | #103, #104, #105, #129 | UI-04, CH-01/02/05/14 |
| 3 | Device editor, new-device wizard | `#/edit/<id>`, `#/new/device/<c>` | Editor done (params as JSON); wizard not started | #129, #105, #113 | UI-05, DEV-01…18 |
| 4 | Tag table | `#/edit/<id>` (tags section) | Inline edit done; bulk, CSV, generator not started | #10, #117, #139, #115 | UI-06/07/10/12, TAG-*, SYS-01/02 |
| 5 | Quick Client | `#/quick/<id>` | Done (#151) | #164 | UI-15/16, ADM-05 |
| 6 | Device diagnostics | `#/device/<id>`, and the Diagnostics section of `#/tree` (D-145) | Partial: status, communication statistics and health from the system tags on the tree (project, channel, device); plan and identity wait for the engine routes | #138, #130, #133 | DIAG-01/10/11/12 |
| 7 | North agents | `#/north`, `#/north/<kind>/<name>` | Not started (dashboard cards only) | #132, #143, #137 | SAF-*, ADM-06, DIAG-05/06 |
| 8 | Event log | `#/events` | Not started | #136 | DIAG-03/04, LOG-R10/R11 |
| 9 | Import wizard | `#/import` | Done (#33) | #108, #37 | UI-14, PRJ-07 |
| 10 | Users and signing in | `#/users`; the login, the first login and the dialogs have no address of their own | Done (RFC 0005) | #21 | ADM-13…16, ADM-18, API-26 |
| 11 | Certificates | `#/admin/certificates` | Not started | (to file) | ADM-22, ADM-06 |
| 12 | Node and redundancy status | `#/node` | Not started (dashboard instance card) | #123, #20 | ADM-09, RT-07/12 |
| 13 | Remote-node switcher | desktop launcher | Done (#87) | #58 | UI-02, RT-12 |
| 14 | Settings and revisions | `#/admin/settings`, `#/admin/revisions` | Not started | #132, #37 | API-20, RT-06, PRJ-12 |

---

## 1. Project tree

**Purpose.** KEPServerEX's left pane: the whole project as a tree (channels → devices → tag groups →
tags), with counts, so the user always knows where they are and can jump anywhere in two clicks
(UI-03).

**Plan.** UI-03, CH-01, DEV-01, DEV-05, CH-03 (#103), TAG-14 (groups from dotted names, done),
TAG-15/API-24 (group objects, #117), PRJ-13 (naming rules, #112), SYS-03 (`_System` branch, #22),
RT-12 (pending indicator).

**Data shown.**
- Channels: name, enabled, driver summary (#103), device count, tag count (#103).
- Devices: name, driver, state dot (ok, offline, demoted, not polled), tag count.
- Groups: the dotted prefix of tag names (`LTI002.Pv` → group `LTI002`) and the device's group objects (an empty group
  shows too; TAG-15, D-480), with tag count and the description as the tooltip.
- Tags: name, dtype, enabled. Clicking a tag opens the tag table filtered to it.
- Totals at the top: channels, devices, tags, devices excluded by the last import.

**Actions.** Expand or collapse; filter by name (matches open their parents); add a channel
(wizard, screen 2); add a device to the selected channel (wizard, screen 3); rename or delete a
channel, device or group (#117), with a confirmation that names what goes with it (devices, map
entries, overrides); open the Quick Client on a device or group. Context actions are buttons on
the selected row, not a right-click menu (keyboard and touch).

**API.**
- ✓ `GET /api/v1/channels`, `GET /api/v1/channels/{c}/devices`, `GET /api/v1/devices/{id}/tags`,
  `GET /api/v1/status` (states), `GET /api/v1/project/status` (counts).
- ✓ `POST/PATCH/DELETE` on channels and devices.
- ✓ `GET /api/v1/browse?path=&include_system=` (one level at a time, for 250k-tag projects; UI-08, D-775). The [tag picker](#tag-picker)
  uses it. The project tree itself loads the device's tags when the device is opened, the values of the rows in view (D-797) and the
  system tags a page at a time (D-796).
- ✓ Group routes `GET/POST /devices/{id}/groups`, `GET/PATCH/DELETE …/groups/{path}` (API-24, D-482); the tree's group
  menu uses them (New Tag, New Tag Group, Rename or move, Properties with the group's Enabled switch and scan rate, Delete; D-486,
  D-511, D-512). A tag's menu has Rename tag…, and a tag delete lists what refuses it (D-513); a device or channel delete lists what refuses it the same way (D-515).
  A channel and a device have Rename channel… and Rename or move device…, with a preview of what follows (D-765).
- ✗ `tags` and `tags_enabled` on channels, `description` and `drivers` on channels (#103).

**Roles.** viewer (browse); admin (add, rename, delete).

**Empty and error states.** No channels: "No channels yet: add one or import a KEPServerEX
project." A device with no tags: "No tags: add tags, import a CSV or browse the device." Config
invalid on disk: the tree shows the last valid state with an error banner ("devices.json does not
load: …; a reload would keep the running config").

```text
┌ Project ─────────────────────────┐┌ SITE MODBUS / Device1 ─────────────────────────┐
│ [Filter…                       ] ││ modbus_tcp · 192.0.2.10:502 · 9 tags · ● ok   │
│ 9 channels · 10 devices · 37 tags││ [Edit] [Quick Client] [Diagnostics] [Delete]  │
│ ▾ SITE MODBUS          1 dev  9 t││                                               │
│   ▾ ● Device1 modbus_tcp     9 t ││ (the selected node's editor or summary)       │
│       ▸ PUMP_1           4 t     ││                                               │
│         FLOW_1   float32         ││                                               │
│ ▸ SITE PCCC            1 dev  5 t││                                               │
│ ▸ SITE LOGIX  (override: off)    ││                                               │
│ [+ Channel] [+ Device]           ││                                               │
└──────────────────────────────────┘└───────────────────────────────────────────────┘
```

At phone width the tree is a full-width list above the content, collapsed to channels.

## 2. Channel editor and new-channel wizard

**Purpose.** Edit a channel's own settings, and create a channel together with its first device.
In OpenTag the driver belongs to the device, so the wizard always creates the first device too
(UI-04; the plan's open question, answered here: an empty channel can still be made from the tree
(**New empty channel…**), but the wizard is the guided path).

**Plan.** CH-01, CH-02 (description, driver summary, #103), CH-05 (inter-device delay, #105), CH-14
(communication serialization, #104), CH-08 (shared serial line, #68), CH-09 (flow control and RTS,
#107), CH-16 (device discovery, #110), RT-12 (defaults, reset, unsaved-edit warning). CH-15 (write
optimizations) is out of scope.

**Data and fields.** Name, enabled, description
(#103), `inter_device_delay_ms` 0–60000 (#105), `serialization_group` and `transactions_per_turn`
1–99 (#104). Devices of the channel with driver, host and state. A "shared line" note when two
channels use the same serial port (#68).

**Wizard steps** (done, D-242; nothing is written before Finish; Back keeps the entered values). The pages are listed
on the left, the current one marked and a page with an engine error marked red:
1. **Channel**: the channel's name (the naming rules inline, PRJ-13) and enabled.
2. **Identification**: the first device's name and enabled.
3. **Driver** from the driver catalogue (`GET /api/v1/drivers`): name, protocol, and whether it can list its tags.
4. **Communications**: host, port and the driver's own settings as a form generated from its params schema, with the
   JSON behind "All settings as JSON".
5. **Scan and timing**: scan rate, minimum scan rate, timeout, retries, demotion, each showing its default.
6. **Test connection** (optional): `POST /api/v1/devices/test` with the device as typed; the answer says whether the
   device was reached, how many tags read and why not.
7. **Tags** (optional): one tag per line, or **Browse tags** on the device as typed (`POST /api/v1/devices/browse`)
   for the drivers that can list their tags; what is ticked comes back as lines.
8. **Summary** and **Finish**: the channel, device, driver, address, settings, timing, tag count and the test result.
   Finish sends one `POST /api/v1/channels` with the device and `If-Match`. A refusal of the engine is shown at the page
   that owns the field (a tag the driver cannot read at Tags with the driver's reason, a name that exists at
   Identification or Channel), and that page opens.

![New Channel: the communications page](screenshots/browse/23-wizard-communications.png)
![New Channel: the test page](screenshots/browse/25-wizard-test.png)
![New Channel: the tags page, after browsing the device](screenshots/browse/27-wizard-tags.png)
![New Channel: the summary](screenshots/browse/28-wizard-summary.png)

**Actions (editor).** Save (PATCH name and enabled); delete with a
confirmation that lists its devices and tags; **Discover devices…** (CH-16, below);
**Diagnostics** opens the channel's frame capture (screen 6).

**API.**
- ✓ `GET/PATCH/DELETE /api/v1/channels/{c}`,
  `POST /api/v1/channels` (with `devices`), `GET /api/v1/project/validate`.
- ✓ `GET /api/v1/drivers`, `GET /api/v1/drivers/{name}` (API-16, #129).
- ✗ `description`, `inter_device_delay_ms`, serialization fields in the channel model (#103,
  #104, #105).
- ✗ `POST /api/v1/project/validate` on a draft change, so the summary step can show the plan (blocks, cycle estimate) of
  an unsaved channel. Today `GET /project/validate` checks only the files on disk, so the summary shows what will be
  written and the test result, not the estimate.
- ✓ `POST/GET/DELETE /api/v1/channels/{c}/discover` (CH-16, D-755).

**Discover devices** (CH-16, D-755; `discover.js`). **Discover devices…** in the menu of a channel and in the Edit menu, for an admin of an engine
with a driver that can look for devices; off, with the reason, where the project cannot be changed.

```text
Discover devices: Line 1                                                                              ×
OpenTag asks each address of the range who it is. It changes nothing there and adds nothing by itself.
Driver [ab_logix v]   Addresses [192.168.1.0/24          ]  (Search) (Cancel)
Asked 143 of 254 addresses. The two rounds take up to 2 min 38 s. Found: 3.
 [x] Address       Device                         Driver    Name
 [x] 192.168.1.12  1769-L33ER/A LOGIX5333 (32.11) ab_logix  [1769-L33ER_12 ]
 [x] 192.168.1.20  1756-EN2T/D (11.2)             ab_logix  [1756-EN2T_20  ] Set the slot of the controller if it is not 0.
 [ ] 192.168.1.31  PowerFlex 525 (5.1)            enip      [PowerFlex_31  ] In the project as Line 1/Fan.
                                                                         (Close)  (Add 2 device(s))
```

- The dialog shows the last search of the channel, whoever started it. It asks once a second how far a running one is, and no more when that has
  ended or the dialog is closed. Closing it ends nothing: only **Cancel** does, also when the channel has been deleted meanwhile.
- The keyboard goes to the range when it is empty. When the range of the last search stands there it goes to the dialog, so that Enter held too
  long on the menu entry does not start that search again.
- The list fills while the search runs. A row stays as the person left it: its tick, its name, the keyboard and the place of the list. The top of
  the dialog stays where it is, so **Cancel** and the rows do not move away from the mouse while devices are found.
- A device that the project does not have is ticked. Who takes away the tick in the head gets no more ticks with what is found later. One whose
  driver this build does not have cannot be ticked.
- **Add** sends one `POST /api/v1/channels/{c}/devices` for each ticked row, each over the revision that the one before led to. Meanwhile the list
  cannot be changed and no search can start. The first refusal stops and stands at its row. What was added stays in the list as added.
- A range that is none is refused at its field. Another search that runs, a node that is not the active one of its pair and a missing audit log are
  told in the words of the engine. When the engine does not answer, the list stays and the dialog tries again; after a restart
  of the engine it says that the search is no longer known.

**Roles.** viewer (see); admin (edit, wizard, discover).

**Empty and error states.** Unknown channel: 404 with a link to the tree. A driver without a params
schema: the parameters step falls back to a JSON editor with the documented keys
(`docs/driver_params.md`) listed beside it.

```text
New channel                                   1 Name · 2 Driver · 3 Connection · [4 Parameters] · 5 Summary
┌──────────────────────────────────────────────────────────────────────────────┐
│ Driver: s7  (Siemens S7comm, read-only)                                      │
│  rack            [0     ]  0-7                                               │
│  slot            [2     ]  0-31   (S7-300: 2; S7-1200/1500: 1)               │
│  pdu_size        [480   ]                                                    │
│  nonnormal_float (•) zero  ( ) unmodified                                    │
│                                         [Back]  [Next: summary]  [Cancel]    │
└──────────────────────────────────────────────────────────────────────────────┘
```

## 3. Device editor and new-device wizard

**Purpose.** Every device property, including the driver parameters as a form and how the device is published
(its `publish` block). The wizard adds a device to an existing channel, with an optional
read-only **Test** step (UI-05).

**Plan.** DEV-01, DEV-02 (description, #103), DEV-03 (data collection), DEV-04 (simulated mode, #12),
DEV-06 (scan rates), DEV-07/08 (client-driven and demand scan modes, #111), DEV-10 (auto-demotion),
DEV-15 (timeout and attempts), DEV-16/17 (connect timeout and inter-request delay, #105), DEV-11
(transport), CH-04 (non-normalized floats), CH-06 (bind address, #106), DEV-18 (alternate host
paths, #113), DEV-13 (device time zone, #112), TAG-13 (dynamic tags, #118, the Edit device dialog), DEV-12/API-29 (browse
the device for tags, #11), API-16 (driver catalogue, #129), PRJ-05 (validation). DEV-14 (clock
sync) is out of scope.

**Sections.**
1. **Identity:** name, channel, driver,
   description, enabled. KEPServerEX provenance (`source`) shown read-only.
2. **Connection:** host (and alternate hosts, #113), port, transport fields, bind address (#106).
3. **Driver parameters:** the generated form (as in the wizard). The JSON stays available behind
   "Edit as JSON".
4. **Timing:** `scan_ms`, `min_scan_ms`, `timeout_ms`, `retries` (shown as "attempts = retries +
   1"), `connect_timeout_ms`, inter-request delay, `demote_after`, `demote_for_ms`. Each shows its
   default and a **reset to default** link.
5. **Scan mode** (#111, in the Timing tab): all tags at their own rates, demand only, or as the OPC UA clients ask.
6. **Publishing:** `sub_device_id`, `topic`, `env`, `mode` (the device's `publish` block).
7. **Tags:** the tag table (screen 4).

**Wizard steps** (done, D-242). Identification → driver → communications → scan and timing → **Test
connection** (optional) → tags (optional, with Browse tags) → summary: the pages of screen 2 without the channel page,
for the channel selected in the tree (New Device in Plant). Test calls `POST /api/v1/devices/test` with the unsaved
device: one connection, one read of its tags. The summary carries the pending-reload note ("the device is polled after
Reload"). Not built: the per-host rate limit of the test and the plan estimate in the summary.

**API.**
- ✓ `GET/PUT/PATCH/DELETE /api/v1/devices/{id}`, `POST /api/v1/channels/{c}/devices`,
  request bodies are typed in the contract (#89).
- ✓ Driver catalogue `GET /api/v1/drivers[/{name}]` (#129).
- ✓ `POST /api/v1/devices/test` (UI-05), `GET|POST /api/v1/devices/{id}/browse` and `POST /api/v1/devices/browse` (API-29,
  D-240).
- ✗ The new device fields above (#103, #105, #106, #111, #112, #113, #118).

**Roles.** viewer (see); admin (edit, wizard, test, browse).

**Empty and error states.** A driver not implemented in the running engine (the Rust engine during
the port): the driver list marks it "not in this engine", and the device page says the device is
not polled for that reason (LOG-01, #49). A device whose plan fails: the plan error at the top with
the bad tags listed (`bad_config`).

```text
SITE MODBUS / Device1                                    [Save] [Delete] [Quick Client]
 Identity    name [Device1     ]  channel [SITE MODBUS ▾]  driver modbus_tcp   [x] enabled
 Connection  host [192.0.2.10  ]  port [502 ]  transport (•) tcp ( ) serial ( ) rfc2217
 Parameters  unit_id [1 ]  zero_based [x]  first_word_low [x]  max_holding [32 ]   Edit as JSON
 Timing      scan_ms [1000] default 1000 · timeout_ms [1000] · attempts 3 (retries [2])
 Publishing  sub_device_id [OL_SITE_MODBUS ]  topic [ ]  env [ ]  mode (•) interval ( ) on change
 Tags (9)    … screen 4 …
```

## 4. Tag table

**Purpose.** View and edit a device's tags in bulk: inline edits, multi-row changes, CSV import and
export compatible with KEPServerEX, a pattern generator, address help and a scaling form (UI-06,
UI-07, UI-10, UI-12).

**Plan.** TAG-01/02/03/07/08/10/12 (done), TAG-04 and TAG-11 (8-bit, BCD, date, scaled data type,
#115), TAG-05 (access is always "Read only"; no access column to edit), TAG-09 (multiple tag
generation, done), SYS-01/02 (CSV export and import, #10), API-17/18 (filter, sort, page, #129),
API-21 (a POSTed list is all-or-nothing), UI-07 (address help, done). TAG-06 (read/write) is out of
scope.

**Data shown.** Name, group, address, dtype, scan rate (and the effective rate), enabled, scaling
summary, description, `bad_config` marker with the planner's reason. All tags are in one table with a
filter, however many there are ([long lists](#long-lists)).

**Actions.**
- **Inline edit** a row (done): Save and Cancel per row; field errors under the cell.
- **Select rows** (checkboxes, Shift-click ranges) → **Bulk edit**: set scan rate, enabled, dtype or
  group for all selected rows in one change, or delete them (one confirmation, one audit entry).
- **Add a tag** (done), with **address help** beside the address field: the driver's syntax forms
  and examples, and a debounced "check address" that plans the draft tag without saving (#139).
- **Array** (D-471): the tag dialog has an Array field (`4`, or `2 x 3` for rows and columns; empty is a single
  value) when the device's driver reads arrays; the tag table shows the shape with the data type (`int16[4]`) and
  the value as a list. Test `tests/ui/tag_types_arrays.js`, which also checks the type picker for the types of D-470.
- **Scaling form** (UI-12): type (none, linear, square root), raw and engineering ranges, clamps,
  negate, units, scaled dtype (#115), and a preview of three raw values computed with the engine's
  arithmetic. An empty form removes `scale`.
- **CSV export** (SYS-01, #10): the KEPServerEX column layout, `,` or `;`, optionally one group.
- **CSV import** (SYS-02, #10): upload → dry run listing added, changed and failed rows (row, column,
  value, reason) → apply (one change, `If-Match`).
- **Generate many tags** (TAG-09, UI-10; done, D-241): a dialog with a name pattern and counter, address parts
  (static text, numeric range with base, step or `auto`, text list), dtype, scan rate and group; **Preview** lists
  every tag as new, replacing, already there or invalid with the driver's reason; **Add n tags** adds only the valid
  ones in one audited change. The pane header has the button; so have the Edit menu and the right-click menu.
- **Browse tags** (UI-09, DEV-12; done, D-241): a modal with the device's own address space as a tree (an
  Allen-Bradley controller's programs, tags, structure members and array elements; an OPC UA server's folders and
  variables), opened one folder at a time, with check boxes (ticking a folder takes everything below it), a filter,
  and a mark on tags the project already has. **Add selected tags** shows the names (editable) and the dry-run result,
  then adds them. **Auto-generate tags** does the same for the whole device in one step: it reads everything, proposes
  the tags the project lacks and waits for **Add**. Both only read the device (ADR-0008).
- **Address help** (UI-07; done, D-241): per driver, the address syntax in words, examples that fill the tag
  dialog's address when clicked, the data types the driver offers, and **Check address**, which asks the driver's
  own planner (`tags/validate`) without saving anything. The tag dialog itself has the examples under the address and says
  a moment after the last key whether the driver can read what is there (D-775).

**API.**
- ✓ `GET/POST /api/v1/devices/{id}/tags` (POST takes a list), `GET/PUT/PATCH/DELETE …/tags/{tag}`.
- ✗ Bulk edit and delete: `PATCH /api/v1/devices/{id}/tags` with `{names: [...], patch: {...}}`
  and `DELETE /api/v1/devices/{id}/tags?names=…`, each one audited change: unfiled.
- ✓ `q`, `sort`, `order`, `limit`, `offset` on the tag list (API-17/18, #129).
- ✓ `GET|POST /api/v1/devices/{id}/browse`, `POST /api/v1/devices/browse` (an unsaved device), `POST …/tags:generate`
  (dry run by default; D-240). The address help uses the drivers catalogue (`address_help`, `dtypes`).
- ✓ `GET /api/v1/drivers/{driver}/address-help`, `POST /api/v1/devices/{id}/tags/validate` (D-775).
- ✗ `GET …/tags?format=csv`, `POST …/tags:import?dry_run=` (#10).

![Browse tags: a controller's tree with a program and two array elements ticked](screenshots/browse/03-browse-tree-selected.png)
![Browse tags: the review step with the names and the dry run](screenshots/browse/04-browse-review.png)
![Auto-generate tags: every tag the project lacks](screenshots/browse/05-auto-generate-review.png)
![Browse tags of an OPC UA server](screenshots/browse/07-browse-opcua-tree.png)
![Generate many tags: the preview](screenshots/browse/10-generate-preview.png)
![Generate many tags: an address the driver cannot read is marked invalid](screenshots/browse/11-generate-invalid.png)
![Address help with a valid address checked](screenshots/browse/12-address-help-ok.png)

**Roles.** viewer (see, export); admin (edit, import, generate).

**Empty and error states.** No tags: three buttons (Add a tag, Import CSV, Generate). A CSV with no
valid rows: the dry run lists every failure and Apply stays disabled. Filter with no match: "No tag
matches 'x'."

```text
Tags (2,431)   [Filter…        ] [+ Add] [Import CSV] [Export CSV] [Generate…]   page 1/25 ‹ ›
 [ ] Name ▲            Group    Address    Type     Scan    En  Scaling          Description
 [x] PUMP_1_CURRENT_R  PUMP_1   400133     float32  1000    ✓   linear 0-4095→0-10 A
 [x] PUMP_1_HOURS      PUMP_1   400080     uint32   5000    ✓
 [ ] LEVEL_1                    400063     uint16   1000    ✓                    bad_config: …
 2 selected: [Set scan rate…] [Enable] [Disable] [Move to group…] [Delete]
```

### Tag picker

UI-08, D-775 (`engine/ui/picker.js`, `tests/ui/picker.js`). One dialog for every page that names tags: streams (tags to send and exceptions), derived tags
(inputs), alarms (the tag), the Data Logger (items) and the Quick Client (**Find a tag…**).

- A tree, one level and 200 entries at a time, and a search over paths and descriptions on all levels.
- Where several entries are wanted: click, Ctrl+click, Shift+click, or the arrow keys, Shift and the space bar. A channel, device or tag group is an entry too.
  A stream and a log group get it as a pattern (`Line 1/**`, `group:Line 1/PLC/Pumps`); derived tags and a log group with a column for each tag get the
  tags below it, and a branch with too many is refused with their number.
- **Include system tags** is offered where a system tag can be used: today the Quick Client, which opens it in the project tree.
- The browser fetches the script when the dialog is opened for the first time.

## 5. Quick Client

**Status.** Done (#31 via #151, D-067). Follow-ups in #164 (subscription cap, unknown-device
errors, Rust port).

**Purpose.** Watch a device's tags live, with quality and timestamps, and demand-read them
(UI-15, UI-16, ADM-05). No write control (UI-17).

**Plan.** UI-16, ADM-05, API-33 (read-once), DEV-08 (demand-only devices stay `stale` between
reads), SYS-04/05/07/08/11 (system tags, #22, #127).

**Data shown.** A device tree (channels → devices with state dots, filter) and the selected
device's tags: name, address and dtype (from the config), value (muted when the quality is not
good: it is the last good value), quality badge (text and colour), source time, age (ticks every
second, highlighted after 60 s), update count. Changed rows flash briefly. A mode badge says
"live", "connecting…" or "polling every 2 s" (fallback when the engine has no `/api/v1/ws`).

**Actions.** Pick a device; filter tags by name or address; **Read now** (operator, admin today):
one full read through `POST …/read-once`, serialized with polling. Planned (UI-16): watch lists of
tags from several devices, picked with the tag picker (#139), saved per browser and exported as
JSON; pause and resume; an update-rate cap and deadband per list (applied in the browser, never
faster than the scan); the server time next to the source time; for a bad quality, the device's
last error and the ADR-0006 status code north protocols report; `_System` tags (#127).

**API.**
- ✓ `GET /api/v1/ws` (subscribe, snapshot, conflated changes, `unavailable`, `error`; auth in the
  handshake), `GET /api/v1/status`, `GET /api/v1/devices/{id}/tags`,
  `GET /api/v1/devices/{id}/values` (fallback), `POST /api/v1/devices/{id}/read-once`.
- ✗ `server_ts` in WebSocket changes (UI-16): unfiled.
- ✗ Subscription cap and error frames for unknown devices; `/api/v1/ws` in the Rust engine (#164).
- ✗ System tags in the feed (`include_system`, #127).

**Roles.** viewer (watch); admin (read now).

**Empty and error states.** No device chosen: "Choose a device on the left." Device not polled: a
banner with the reason; it reappears with a snapshot when polled again. No enabled tags: "This
device has no enabled tags." Socket closed: "connecting…" with backoff; after three failures without ever connecting,
REST polling.

```text
Quick Client                                                                     [live]
┌ Devices ─────────────┐┌ SITE MODBUS/Device1           [Filter tags…   ] [Read now] ┐
│ [Filter devices…   ] ││ 10 tags · 9 good · 1 bad_comm                               │
│ SITE MODBUS          ││ Tag          Address Type    Value  Quality   Source time   Age Upd │
│  ● Device1           ││ FLOW_1       400045  float32 104    good      10:43:04.750  0 s  12 │
│ SITE M800            ││ FLOW_2               float32 3.2    bad_comm  09:00:00.000  1 h   0 │
│  ● 8 PUMP            ││ LEVEL_1      400063  uint16  1      good      …            24 h   0 │
└──────────────────────┘└─────────────────────────────────────────────────────────────┘
```

## 6. Device diagnostics

**Purpose.** Why a device is slow, failing or demoted: state, timings, counters, the last errors,
the block plan, identity, `opentag-engine check`'s estimate, and a capture of the frames on the wire
(DIAG-01, DIAG-10, DIAG-11/12).

**Plan.** DIAG-01 and DIAG-10 (done), DIAG-11/12 (frame capture and the Diagnostics panel, #138),
LOG-37 (one capture at a time: a second one gets 409), CH-08 (`shared_line`, #68), DEV-18 (active
path, #113), LOG-R6 (`last_reason`, #133), SYS-08/11 (`_Error`, `_SecondsInError`, byte counters,
#22, #130), PRJ-14 (check view, done), DIAG-13 (refused writes: a counter only).

**Data shown.**
- **Status cards:** state (ok, offline, demoted, not polled), connected, last good, error count,
  cycle time, overruns, active host path (#113).
- **Last error** with its reason code (#133) and, for an unsupported driver, the fix text (#49).
- **Counters:** requests by result (ok, timeout, conn_error, bad_config, error), overruns, bytes
  sent and received (#130), each with "since view reset" (the baseline is kept in the browser,
  DIAG-10).
- **Block plan:** blocks per rate group, requests per pass, estimated cycle, load, `bad_config`
  tags with reasons (done).
- **Identity** over the existing connection, cached five minutes; "ask again" (operator).
- **Frame capture** (#138): start (operator) with duration ≤ 30 min and a buffer size; a live view
  with time, direction, hex and ASCII; find, copy, download, autoscroll, clear; "capturing, 12 min
  left". The capture keeps running across a reload. A frame shows what went over the wire for a
  read; there is no write to show.

**API.**
- ✓ `GET /api/v1/devices/{id}/status|plan|identity`, `GET /api/v1/project/validate`, `/metrics`
  (counters, via the API's own fields once added).
- ✗ Counters per device in `GET /devices/{id}/status` (requests by result, bytes, overruns since
  start), so the UI does not parse Prometheus text: unfiled.
- ✗ `POST/GET/DELETE /api/v1/diagnostics/channels/{c}/capture` (DIAG-11, #138).
- ✗ `last_reason` (#133), `shared_line` (#68), active path (#113).

**Roles.** viewer (see); admin (identity refresh, capture start and stop).

**Empty and error states.** Not polled: the reason, and a link to the pending-reload banner if
that is the cause. No identity: "The device does not report an identity." Capture busy: "Another
capture is running on SITE MODBUS (started by alice, 8 min left)."

```text
SITE MODBUS/Device1 · diagnostics                         [Quick Client] [Edit config]
 State ● ok  connected   Last good 2 s ago   Errors 0   Cycle 42 ms   Overruns 0
 Requests  ok 12,840 · timeout 3 · conn_error 1        (since view reset 10:12)  [Reset view]
 Plan      3 blocks, 4 requests per pass, ~48 ms per pass, load 5 %       ▸ blocks
 Identity  vendor Example Vendor · revision 1.2                              [Ask again]
 Capture   [Start 10 min ▾]   — or —   ● capturing, 7 min left [Stop] [Download]
   10:43:04.701 → 00 01 00 00 00 06 01 03 00 2C 00 0A          read holding 44-53
   10:43:04.742 ← 00 01 00 00 00 17 01 03 14 …                  20 bytes
```

## 7. North agents

**Purpose.** Where the data goes: MQTT agents with their outboxes, the OPC UA server and, later,
other north plug-ins. Status, backlog and how long an outage the outbox covers, with the few admin
controls KEPServerEX offers (SAF-16).

**Plan.** SAF-13 (queue and dropped count, done), SAF-14 (bytes, oldest age, capacity, disk free,
"outage covered", #143), SAF-03/04/06 (outbox health and path warnings, #142), SAF-08 and SAF-16
(forward mode and purge, #143), SAF-19 (one outbox per agent, #51), API-25 (agent resources,
#132), ADM-06 (OPC UA server page), DIAG-05/06 (OPC UA trace, #137), SYS-05 (client counts and
names, #22), LOG-34 (MQTT link state, done), RT-11 (listeners).

**Data shown.**
- **Agent list:** kind (MQTT, OPC UA server, …), name, state (connected, reconnecting, disabled),
  endpoint (broker host, or listening address and port with TLS), messages per minute.
- **MQTT agent:** link state and since when, broker, client id, topic prefix, payload format;
  outbox: messages, bytes, oldest message age, capacity used, disk free, outage covered at the
  current rate, dropped total, forward mode (ordered or live-first).
- **OPC UA server:** endpoint URLs, security policies and modes, anonymous on/off, user-token
  types, limits, sessions and subscriptions (client names), the trust list (link to screen 11).
- **Trace** (#137): start and stop a protocol trace for one server, then view it.

**Actions.** Purge an outbox (admin; `If-Match` is the backlog count shown, so a growing backlog
is never purged blind; audited); change the forward mode (admin, audited); start a trace
(operator). Agent settings themselves are configuration (`poller.yaml` today; agent resources in
#132), and most of them need a restart, which the form says.

**API.**
- ✓ `GET /health` (`mqtt_connected`, `saf_queue`, `opcua_server`), `/metrics`.
- ✗ `GET /api/v1/north`, `GET /api/v1/north/{kind}/{name}` with status (API-25, #132).
- ✗ Outbox fields and `POST /north/{agent}/outbox/purge`, `PUT /north/{agent}/forward-mode`
  (SAF-14/16, #143).
- ✗ OPC UA server status (sessions, subscriptions, client names, endpoints) (ADM-06, SYS-05):
  part of #132, or a separate issue.
- ✗ `POST /api/v1/diagnostics/north/{server}/trace` (DIAG-05, #137).

**Roles.** viewer (see); admin (trace, purge, forward mode).

**Empty and error states.** No agents: "Nothing is published: add an MQTT broker in poller.yaml or
enable the OPC UA server." Outbox unavailable (#142): a red card with the reason and the path.

```text
North                                                                                    
 Agent              Kind        State                 Endpoint                 Outbox
 plant-broker       MQTT        ● connected 3 h       broker.example:8883 TLS  0 msgs
 opc-ua             OPC UA srv  ● 2 sessions          opc.tcp://0.0.0.0:4840   —
plant-broker · outbox: 1,204 msgs · 18 MB · oldest 6 min · 2 % of 1 GB · covers ~41 h
 forward mode (•) ordered ( ) live first                  [Purge 1,204 messages…]
```

## 8. Event log

**Purpose.** The operator's history of what happened: devices going offline and back, demotions,
config reloads, refused requests, certificate warnings, north link changes. KEPServerEX's event log
pane (DIAG-03/04).

**Plan.** ADM-11 and DIAG-03 (settings; clear is admin-only and leaves a `security` entry, #136),
DIAG-04 and LOG-R11 (the page, #136), LOG-R10 and API-12 (the API, #136), LOG-R5 (message, cause,
fix, #134), LOG-R7 (`suppressed=N`, #133), LOG-38 (`event_log_ok` banner, #56), API-14 (refused
requests, #135), LOG-24 (auth events, #21). The Audit page (ADM-21, done) stays separate: it lists
configuration changes, while the event log lists runtime events.

**Data shown.** Rows: local time (UTC on hover), severity (text and icon, not colour alone), source
(device, channel, agent, api, system), device link, message, and `suppressed=N` when flood control
merged repeats. A row opens a detail panel: cause, fix, the event key, raw JSON, a link to the
device's diagnostics.

**Actions.** Filter by severity (at least), source, device and text; time range; live or paused
(live appends new rows at the top and keeps the scroll position when the user has scrolled);
export the filtered rows as JSONL or CSV; clear (admin, confirmation, leaves a `security` event).

**API.**
- ✗ `GET /api/v1/events` with filters and a cursor, and live events (#136). The three plan files
  use different parameter names (DIAG-04 `level`/`limit`, LOG-R10 `min_level`/`cursor`, API-12
  `severity`/`offset`/`sort`). #136 must settle one set; this UI assumes `min_level`, `source`,
  `device`, `q`, `since`, `until`, `cursor`, `limit`, matching the audit list's style.
- ✗ Live events: either a second message kind on `/api/v1/ws` (`{"subscribe": {"events": {...}}}`)
  or polling with the cursor. Proposal: the WebSocket, so the page and the Quick Client share one
  connection.
- ✗ `DELETE /api/v1/events` (clear, admin) (#136).

**Roles.** viewer (see, export); admin (clear).

**Empty and error states.** No events in range: "No events from 10:00 to 11:00 at warning or
above." Event store failing (#56): a banner from `event_log_ok`.

```text
Events   severity [warning+ ▾]  source [all ▾]  device [        ]  text [      ]  (•) live ( ) paused  [Export ▾]
 10:43:12  ⚠ warning  device   SITE PCCC/7 PUMP   demoted after 3 failed cycles (timeout)      ▸
 10:41:57  ✖ error    device   SITE PCCC/7 PUMP   connection refused by 192.0.2.40:44818       ▸ suppressed=4
 10:40:00  ℹ info     system   config reloaded: restarted SITE MODBUS (by alice)                ▸
```

## 9. Import wizard

**Status.** Done (#33, D-087); merge into an existing project (D-412).

**Merge review.** On an existing project the report adds `#import-merge`: cards (added, changed, removed, kept, conflicts, excluded), the conflict table (what, where, yours, the export, result), probable renames, errors, and a `prefer` choice; Apply stays disabled while the review has errors or nothing changes. File > Import KEPServerEX project... opens the page. Screenshots: `docs/ui/screenshots/import/` (`01-file-menu`, `02-upload`, `03-merge-review`, `04-applied`, `05-nothing-to-do`), test `tests/ui/import_merge.js`.

**Purpose.** Start or update a project from a KEPServerEX `project.json`, or restore an OpenTag
export: upload, review what will change, apply or discard (UI-14, PRJ-07).

**Plan.** UI-14, PRJ-07, API-30, PRJ-09 (credentials become env-var names), CH-12 and TAG-16
(encapsulation settings and alias reports, #108), PRJ-13 (name violations, #112), CH-06 (adapter
names, #106), PRJ-02 (three-way re-import, #37). PRJ-08 (encrypted `.opf`/`.sopf`) is out of
scope: the page tells the user to save the project as JSON in KEPServerEX first.

**Steps.**
1. **Upload** the file (raw JSON, at most 64 MiB). The server runs the importer into
   `<config>/.import-staging/` and deletes the upload; nothing is written to the configuration.
2. **Review:** what the export contains and what is imported; devices per driver; devices not
   imported, each with its reason; same-address groups (D-011), suspects highlighted; the changes
   to the configuration (channels, devices and tags added, removed, changed); the environment
   variables to set for credentials that were not copied; importer notes; files to be written.
   New devices' stub publish entries are highlighted, and **Apply** waits until the user confirms
   them. The staged import survives leaving the page (until it expires after one hour).
3. **Applied:** what was written, and whether the reload ran. Or **Discard** from step 2.

Planned additions: map KEPServerEX COM ports to local serial ports or gateways before applying
(UI-14 step 3, follow-up); a three-way re-import that keeps edits made in OpenTag (PRJ-02, #37).

**API.** ✓ `POST /api/v1/project/import?stage=true`, `GET /api/v1/project/import/{id}`,
`POST /api/v1/project/import/{id}/apply` (`If-Match`, `?apply=true`),
`DELETE /api/v1/project/import/{id}`; the older dry-run and apply calls of `/project/import`.
✗ COM-port mapping during an import: unfiled.

**Roles.** admin.

**Empty and error states.** Not JSON, or not a known format: the reason with the expected formats.
Expired staging: "This staged import expired: upload the file again." Config changed since the
upload (412): "Discard it and upload the file again." Read-only config directory: 503 with the
path.

```text
Import a project              1 Upload · [2 Review] · 3 Applied
 Review: project.json (KEPServerEX project) · staged until 18:57
 In the export 15 devices · Imported 10 devices · Not imported 5 devices · Same address 3 / 2
 Devices per driver   ab_logix 2 · modbus_tcp 1 · s7 3 · …
 Not imported         SIMULATOR/Device1  Simulator driver: no real device · …
 Changes              devices +1 −0 ~1 · tags +5 −1 ~1 · files devices.json, devices_map.yaml
 ┌ 1 new device gets a stub publish entry ───────────────────────────────────┐
 │ SITE PCCC/7 PUMP     [ ] I will confirm these SubDeviceIds              │
 └───────────────────────────────────────────────────────────────────────────┘
 [Apply import] [x] Reload now   [Discard]
```

## 10. Users and signing in

**Status.** Done (RFC 0005). Code: `engine/ui/signin.js` (login, first login, signing in again),
`account.js` (the menu at the name, one's own password), `users.js` (the page Users). Tests:
`tests/ui/signing_in.js`, `tests/ui/users.js`, and the areas *First start*, *Signing in* and *Users* of
the checklist.

**Purpose.** Who is here, and who may do what.

### Signing in

- **Login page.** User name, password, *Show the password*. It is a real form with `autocomplete`, so the
  browser's password manager works. It is shown in the place of the page that was asked for, whose address
  stays and which opens afterwards. What it says comes from `GET /api/v1/auth-info`:

  | The engine | The page |
  |---|---|
  | has accounts | the form. A wrong password is an error at the fields. After too many the button waits and the seconds count down |
  | made its accounts of API tokens | also one sentence: the token is the password now |
  | cannot read its accounts | which file it is and why, without a form |
  | has no account, and this is another computer | what to do on the computer of the engine |
  | does not answer | that. This one and the two above go on by themselves when it is over |

- **First login** (`auth-info` says `first_login: here`): name, password twice, the MQTT broker. The page is
  signed in afterwards. Where reads are open without an account, *Skip for now* shows the UI read-only with a
  banner that leads back.
- **A password that somebody else chose:** the dialog *Choose your own password* over an empty page. There is
  no way around it but signing out.
- **The menu at the name** in the header: what the role may do, *Change password…*, *Sign out* (which tells
  the engine and loads the page anew). It is a menu for the keyboard too: arrows, Home, End, Escape. The
  desktop app's own engine (`desktop`) and a node without accounts show a name without a menu.

### When a session ends

A request that gets 401 with the reason `session_ended`, or a live feed that closes with 4401, opens the
dialog *Sign in again* over the page and over any dialog that is open. Nothing behind it gets a click or a key.

- **The same account** goes on: the form is as it was, the keyboard is back where it was, and the requests that
  were refused or came meanwhile are sent again with the new session.
- **Somebody else** gets a new page. Nothing that was fetched or typed for the first account is left.
- Another session that the desktop app puts into the tab ends the dialog by itself.

![Signing in again over a form that is half filled](../assets/ui/users-session-ended.png)

### The page Users

**Data shown.** For each account: name, role, enabled or disabled, whether it has to choose a password, the
last sign-in (the newest `session.login` of the audit log, which records one an hour for the same account and
address). Below the table what each role may do, in a sentence.

**Actions.** Add, change the role, set a password, disable, enable, delete, each with a dialog that says what
happens. A change is in force at once and needs no reload.

**What is not offered:** one's own account; the only enabled admin, except for its password; everything when
`writable` is false. The page says why, in a note in the row or a notice above the table (`command_line`, a file
that cannot be written). What the engine refuses all the same (a name that is taken meanwhile, for example) is
shown in the dialog, which stays. On a node of a pair a notice says that the other node has accounts of its own.

**API.** `GET /api/v1/auth-info`, `/setup`, `/login`, `/logout`, `/whoami`, `/account/password`, `/users`.

**Roles.** The page is for an admin; everybody else is told so. Somebody who is no admin any more sees neither the
accounts nor the dialog that was open, and the page forgets both. The rest is for everybody.

![The page Users](../assets/ui/users-list.png)
![Adding a user](screenshots/users-add.png)

## 11. Certificates

**Purpose.** The certificates OpenTag presents and the ones it trusts: the OPC UA server's
application certificate and trust list first, later the API's TLS certificate and the MQTT client
certificate (ADM-22).

**Plan.** ADM-22 (not started; no issue), ADM-06 (the OPC UA page's trust list), LOG-30 (expiring
in 30 days, expired, rejected client: events), ADM-20/API-03 (API TLS, #21), ADM-10 (OPC DA, #18).

**Data shown.** Per feature (OPC UA server, OPC UA client driver, API TLS, MQTT): own certificate
(subject, issuer, validity with "expires in N days", thumbprint, key size; **never the private
key**), trusted certificates, rejected certificates (clients that tried to connect), issuers and
CRLs. A badge when a change needs a restart of that feature.

**Actions.** Export a certificate as PEM; reissue the self-signed certificate (confirmation, says
clients must trust the new one); import a certificate and key (PEM or DER); trust a rejected
certificate (moves it to trusted); remove a trusted one; `force` to trust an expired one, with a
warning.

**API.**
- ✗ `GET /api/v1/certificates`, `GET /api/v1/certificates/{feature}`,
  `POST …/{feature}/reissue`, `PUT …/{feature}/own` (import), `POST …/{feature}/trusted`
  (trust; from rejected by thumbprint), `DELETE …/{feature}/trusted/{thumbprint}`: unfiled
  (ADM-22). Changes are audited; private keys never leave the server.

**Roles.** viewer (see); admin (change).

**Empty and error states.** OPC UA server disabled: "The OPC UA server is off (poller.yaml
opcua_server.enabled)." No rejected certificates: "No client was rejected." Expiring soon: a
warning card at the top and on the dashboard.

```text
Admin › Certificates › OPC UA server                                    restart needed: no
 Own        CN=opentag · expires 2027-11-01 (341 days) · SHA-1 3F:2A:…   [Export PEM] [Reissue…] [Import…]
 Trusted    CN=scada-client-01 · expires 2028-01-12                      [Remove]
 Rejected   CN=unknown-client · first seen 10:12 · 192.0.2.77            [Trust] [Delete]
```

## 12. Node and redundancy status

**Purpose.** What this node is and how it is doing: version, engine (Python or Rust), uptime,
process and host resources, run mode, and, once redundancy exists, its role in the pair (ADM-09,
RT-07, RT-12).

**Plan.** ADM-09 (process info, not started), RT-07 (engine kind in `/health`, done), RT-12 (header
facts, partial), RT-08 (read-only service mode, done), RT-10 (worker threads, #144), ADM-03/API-09
(About and support information, #123), ADM-02 (reload, done; `?all=true` proposed), LOG-01 (driver
inventory, #49). Server-pair redundancy is RFC 0003 (#20, M5); DEV-18 (alternate host paths) is
per device (screen 3).

**Data shown.**
- **About** (#123): product, version, engine kind, build, licences link, config directory,
  instance name, OS, Python or Rust version, the drivers compiled in. A "copy support info" button
  puts a redacted text block on the clipboard (no tokens, no hosts unless asked).
- **Process:** pid, uptime, CPU and memory use, worker threads (#144), open connections, API
  listeners (address, port, TLS).
- **Readiness** (#123): `/health/ready` and `/health/live` results with the failing checks.
- **Redundancy** (#20): role (active, standby), peer address and state, last sync of the project,
  witness. Shown only when configured.

**Actions.** Copy support info; reload (admin); after #20: switch over (admin, confirmation).

**API.**
- ✓ `GET /health`, `GET /api/v1/status`.
- ✓ `GET /api/v1/about` (open), `GET /api/v1/support`, `/health/ready`, `/health/live` (#123).
- ✗ Process figures (uptime, CPU, memory, threads, listeners) in `/api/v1/about` or
  `/api/v1/status`: part of #123 or #144; unfiled as such.
- ✗ Redundancy status and switch-over (#20, after RFC 0003).

**Roles.** viewer (see); admin (reload, switch over).

**Empty and error states.** Redundancy not configured: the section is hidden. A node that is
standby: a banner on every page ("This node is standby: configuration changes are made on the
active node").

## 13. Remote-node switcher (desktop)

**Status.** Done (#87); installers with a sidecar engine are #58.

**Purpose.** KEPServerEX's "connect to a remote runtime": the desktop launcher keeps connection
profiles for local and remote engines, shows each one's health, and opens the engine's own UI in a
native window (UI-02, RT-12).

**Plan.** UI-02, RT-12/ADM-01 (profiles, last opened, passwords in the keychain, health and sign-in check),
RT-07 (all access through `/api/v1`), RT-09 (sidecar, #58), API-09 (identify a node before signing
in, #123), API-35 (Rust engines have only the admin routes, #140), ADM-20 (TLS for remote
access: not planned, D-744).

**Data shown.** Profiles: name, address, user name, health (version, instance, devices ok/offline/demoted,
MQTT link), who is signed in or why nobody is (no password, refused, no accounts there), and whether a
password is in the keychain.

**Actions.** Add, edit, delete a profile; store or forget a password (OS keychain); open the engine's
UI; reopen the last one on start. Each engine window is its own origin and cannot navigate away;
the bundle inside is the engine's own, so every engine version shows its own UI.

**API.** ✓ `/health`, `/api/v1/whoami` (or `/channels` on an engine without the config API), from
Rust in the launcher. ✓ `GET /api/v1/about` is open (#123), so a profile can show what it points
to before anybody signs in (the launcher does not use it yet).

**Roles.** None in the launcher; the engine decides by the account of the profile.

**Empty and error states.** No profiles: one prefilled for `http://127.0.0.1:8080`. Unreachable:
"No answer from 192.0.2.5:8080 (connection refused)." Password refused: "The engine refused the
user name or the password."

```text
opentag desktop
 ● Local          http://127.0.0.1:8080     1.2.0 · 10 ok / 0 offline                    [Open]
 ● Plant A        http://192.0.2.5:8080     1.2.0 · 31 ok / 1 offline · signed in as ada [Open]
 ○ Plant B        http://192.0.2.9:8080     no answer (connection refused)                [Edit]
 [+ Add a node]
```

## 14. Settings and revisions

**Purpose.** Node settings that are not part of the project, the configuration's revision history
with restore, and the backup and validation actions (API-20, RT-06, PRJ-12).

**Plan.** API-20 (node settings with `restart_needed`; the `api` section is refused over the API,
#132), PRJ-02/PRJ-03 (project file and node settings, #37), RT-06/PRJ-12 (revisions list,
restore, clear; retention is `revisions.keep` default 10 in RT-06 but `config.keep_revisions`
default 50 in PRJ-12, which #37 must settle), PRJ-11 (export, done), RT-05 (read-only config,
done), PRJ-05/06 (validate, pending, apply: done), ADM-11 (event-log settings, #136), ADM-20
(`api.tls.*`, #21), ADM-19 (bind, port, CORS), SAF-02/06 (`saf.path`, limits, #142), ADM-07
(language, #126).

**Data shown.** Sections of `poller.yaml` as forms (instance, logging, MQTT, store-and-forward,
OPC UA server, check estimates, defaults), each field with its default and a "needs restart"
marker. Revisions: revision id, time, who, action, files (from the audit log), with a diff against
the current revision.

**Actions.** Save settings (admin; `restart_needed` lists what waits for a restart); restore a
revision (admin, `If-Match`, then the pending-reload banner); export the whole configuration
(done); run `check` (done, screen "Check").

**API.**
- ✓ `GET /api/v1/project`, `GET /api/v1/project/revisions`, `GET /api/v1/project/validate`,
  `GET /api/v1/project/pending`.
- ✗ `GET/PATCH /api/v1/node` (API-20, #132).
- ✗ `POST /api/v1/project/revisions/{rev}/restore` and revision contents (PRJ-12, #37). Until
  then, a revision can only be restored from its `.bak` files or an export.

**Roles.** viewer (see); admin (settings, restore).

**Empty and error states.** No revisions written through the API: "No revisions yet: changes made
here or by import appear in this list." A setting the API may not change (`api.*`): shown
read-only with "edit poller.yaml and restart".

---

## Accessibility and theming

**Keyboard.**
- Every action is a `<button>` or a link; nothing depends on hover or right-click. Tab order
  follows the visual order; focus is always visible (2 px accent outline).
- Forms submit with Enter; dialogs and confirmations close with Escape and return focus to the
  control that opened them.
- The project tree and the Quick Client device tree follow the WAI-ARIA tree pattern: arrow keys
  move and expand, Home/End jump, typing a letter moves to the next match.
- Wizards: steps are an ordered list with `aria-current="step"`; Back and Next are buttons, and the
  step that failed validation receives focus.
- A "skip to content" link precedes the navigation; `header`, `nav`, `main` and `footer`
  landmarks; one `h1` per screen.

**Screen readers.**
- Tables use `<th scope>`; status and quality badges carry text, never colour or an icon alone.
- Flash messages and errors are `role="status"` or `role="alert"`. Live tables (Quick Client,
  events) are **not** live regions, because they would talk constantly. The Quick Client announces
  only its connection state, and the event log announces new error-level events when the user
  turns that on.

**Colour and theme.**
- Colours are CSS custom properties in `app.css`, with a dark set under
  `prefers-color-scheme: dark`. Planned: a manual light, dark or system switch in the header,
  remembered per browser (`localStorage`), which sets `data-theme` on the root element.
- Text contrast meets WCAG 2.1 AA (4.5:1, 3:1 for large text and UI components) in both themes. The
  quality colours (good, bad_comm, bad_config, bad_decode, stale) and the state colours are always
  paired with their word.
- `prefers-reduced-motion`: no row flash or transitions; changed Quick Client rows get a static
  marker instead.

**Layout.** Works from 360 px to wide screens: a 16 px gutter, no horizontal page scroll, wide
tables scroll inside their container or become stacked cards (`table.responsive`), secondary
columns hide on phones (as the Quick Client does). Touch targets are at least 32 px high.

**Language.** Every visible string comes from a table per language (`i18n/<lang>.json`, #126 via
#235), with the browser's language chosen by default; dates and numbers use the browser's locale,
and times show UTC on hover.

**Desktop app.** The same bundle and rules. The launcher follows the same colour tokens, keyboard
rules and contrast.

## Missing API endpoints

What the screens above need and the contract (`api/openapi.json`) does not have yet. "Filed" means
an open issue covers it; the unfiled rows are for the lead to file (#26 asks for this list).

| Endpoint or field | Screen | Plan | Filed |
|---|---|---|---|
| `GET /api/v1/drivers`, `GET /api/v1/drivers/{name}` | 2, 3 | API-16 | done (#129) |
| `q`, `sort`, `order`, `limit`, `offset` on channel, device and tag lists | 1, 4 | API-17/18 | done (#129) |
| `description`, `drivers`, `tags`, `tags_enabled` on channels; `description` on devices | 1, 2, 3 | CH-02/03, DEV-02 | #103 |
| Channel and device timing fields (inter-device delay, connect timeout, inter-request delay) | 2, 3 | CH-05, DEV-16/17 | #105 |
| Serialization fields on channels | 2 | CH-14 | #104 |
| `GET /api/v1/browse?path=&include_system=` | 4, 5 | UI-08 | done (#139) |
| `GET /api/v1/drivers/{driver}/address-help`, `POST /api/v1/devices/{id}/tags/validate` | 4 | UI-07 | done (#139) |
| Group routes `GET /devices/{id}/groups`, `PATCH/DELETE …/groups/{path}`; `POST …/tags:generate` | 1, 4 | API-24, TAG-09 | #117 |
| `GET …/tags?format=csv`, `POST …/tags:import?dry_run=` | 4 | SYS-01/02 | #10 |
| `POST /api/v1/devices/{id}/browse` | 3 | API-29 | #11 |
| `POST/GET/DELETE /api/v1/channels/{c}/discover` | 2 | CH-16 | done (D-755) |
| `GET /api/v1/system/tags`, `include_system` on values and the feed | 1, 5 | SYS-* | #127, #22 |
| Subscription cap, error frames for unknown devices; `/api/v1/ws` in Rust | 5 | UI-16 | #164 |
| `POST/GET/DELETE /api/v1/diagnostics/channels/{c}/capture` | 6 | DIAG-11 | #138 |
| `last_reason` on device status | 6 | LOG-R6 | #133 |
| Byte counters per device | 6 | SYS-11 | #130 |
| `GET /api/v1/north`, `GET /api/v1/north/{kind}/{name}`; `GET/PATCH /api/v1/node`; async jobs | 7, 14 | API-25, API-20, API-28 | #132 |
| Outbox bytes, age, capacity; `POST /north/{agent}/outbox/purge`, `PUT /north/{agent}/forward-mode` | 7 | SAF-14/16 | #143 |
| `POST /api/v1/diagnostics/north/{server}/trace` | 7 | DIAG-05 | #137 |
| `GET /api/v1/events` (filters, cursor), `DELETE /api/v1/events`, live events | 8 | API-12, LOG-R10 | #136 |
| `GET /api/v1/about`, `/health/ready`, `/health/live` | 12, 13 | API-09 | done (#123) |
| `POST /api/v1/project/revisions/{rev}/restore`, revision contents | 14 | PRJ-12 | #37 |
| Redundancy status and switch-over | 12 | RFC 0003 | #20 |
| **`POST /api/v1/devices/test`**: connect once, read identity or one block, close; rate-limited per host | 3 | UI-05 | unfiled |
| **`POST /api/v1/project/validate`** on a draft change (plan and cycle estimate before saving) | 2, 3 | UI-04/05 | unfiled |
| **`PATCH /api/v1/devices/{id}/tags`** (bulk patch by names) and **`DELETE …/tags?names=`**, one audited change each | 4 | UI-06, TAG-* | unfiled |
| **Counters on `GET /devices/{id}/status`**: requests by result, overruns, since start | 6 | DIAG-10 | unfiled |
| **OPC UA server status**: endpoints, policies, sessions, subscriptions, client names | 7 | ADM-06, SYS-05 | unfiled (or part of #132) |
| **`server_ts`** in WebSocket changes, and a last-error hint for bad qualities | 5 | UI-16 | unfiled |
| **Certificates**: `GET /api/v1/certificates[/{feature}]`, reissue, import, trust, remove | 11 | ADM-22 | unfiled |
| **Process figures** (uptime, CPU, memory, threads, listeners) in about or status | 12 | ADM-09, RT-10 | unfiled (or part of #123/#144) |
| **COM-port mapping** during a staged import (KEPServerEX COM ports → local port or gateway) | 9 | UI-14 | unfiled |

## Derived Tags (D-263)

The **Derived Tags** branch of the project tree and its dialog (`docs/spec/derived-tags.md`). Screenshots from `tests/ui/derived.js`:
[tree and table](screenshots/derived-tree.png), [the tag dialog with the live preview](screenshots/derived-dialog.png),
[an error in the editor and the error list](screenshots/derived-error.png), [the table after a save and a reload](screenshots/derived-table.png).

## The DNP3 driver in the wizard (D-324)

No new screen: the New Device wizard and the browse dialog serve `dnp3` as they are. Screenshots from
`tests/ui/dnp3_wizard.js`: [the driver page](screenshots/dnp3/01-dnp3-wizard-driver.png),
[communications and link addresses](screenshots/dnp3/02-dnp3-wizard-communications.png),
[browsing an unsaved outstation](screenshots/dnp3/03-dnp3-wizard-browse.png),
[the test page of a device without tags](screenshots/dnp3/04-dnp3-wizard-test.png),
[a wrong outstation address](screenshots/dnp3/05-dnp3-wizard-browse-wrong-address.png),
[the summary](screenshots/dnp3/06-dnp3-wizard-summary.png), [the polled tags](screenshots/dnp3/07-dnp3-device-tags.png).

## The IEC 104 driver in the project tree and the wizard (D-349)

No new screen: the project tree, the browse dialog, the address help and the New Device wizard serve `iec104` as they are.
Screenshots from `tests/ui/iec104.js`: [values in the tree](screenshots/iec104/01-device-values.png),
[browsing the station: a folder per common address, an object with its type, value and quality](screenshots/iec104/02-browse-objects.png),
[objects ticked](screenshots/iec104/03-browse-selected.png), [the review before adding](screenshots/iec104/04-browse-review.png),
[the address help](screenshots/iec104/05-address-help.png), [the driver page of the wizard](screenshots/iec104/06-wizard-driver.png),
[communications and the driver's settings](screenshots/iec104/07-wizard-communications.png),
[browsing an unsaved station](screenshots/iec104/08-wizard-browse.png), [the tag list](screenshots/iec104/09-wizard-tags.png).
A list setting such as `common_addresses` is typed in the wizard's JSON box.

## Alarms & Events (D-283)

**`#/alarms`**, in the manner of the KEPServerEX Alarms & Events plug-in (`docs/spec/alarms.md`); also a node of the project
tree, and an **Alarms…** button for a selected tag. Three tabs:

- **Current alarms** (`#/alarms`): counts by state; a source and severity filter; the summary table (active since,
  source, condition, severity, message, value, state, acknowledged by and when) with an **Acknowledge** button per row and
  **Acknowledge all shown** (operator or admin; an optional comment goes with it). It refreshes every 2 s.
- **Event history** (`#/alarms/history`): every change, newest first, filtered by source and event, paged.
- **Alarm definitions** (`#/alarms/definitions`) and the **alarm editor of one tag** (`#/alarms/tag/<channel>/<device>/<tag>`):
  the tag's alarms as chips, a new one for the same tag, the four limits with their severities and messages, digital and
  rate of change, deadband, delays and bad quality. Saving needs an admin; the change takes effect at
  the next reload.

Screenshots from `tests/ui/alarms.js`: [current alarms](screenshots/alarms-current.png),
[after acknowledging](screenshots/alarms-acknowledged.png), [event history](screenshots/alarms-history.png),
[definitions](screenshots/alarms-definitions.png), [the editor](screenshots/alarms-editor.png),
[a new alarm](screenshots/alarms-new.png), [opened from the tree](screenshots/alarms-from-tree.png).

## Data Logger (D-286)

**`#/logger`**, in the manner of the KEPServerEX DataLogger plug-in (`docs/spec/data-logger.md`); also a node of the project
tree. Three tabs:

- **Log groups** (`#/logger`): each group with its state (logging, waiting for the destination, starts at the next reload,
  disabled or an error), destination, table and layout, trigger, tags, rows and last row; a filter. **New log group** and
  **Edit…** need an admin; the change takes effect at the next reload.
- **Table mapping** (`#/logger/mapping`): the table of one group as its destination gets it, with the type and the tag each
  column is filled from.
- **Status** (`#/logger/status`): the destinations of `node.yaml` (read-only), whether each is connected, with the last
  error, the waiting rows and bytes, rows written, refused and dropped, and a **Backlog** panel listing the waiting firings
  oldest first and the recently refused ones.

The **log group editor** picks tags from a device, sets the trigger (interval; on change with deadband and heartbeat; or a
condition on tags that logs when it turns true, or at once and then each period while it holds), optionally a run window (log only
while a start condition holds, or from a start until a stop condition), the destination, table and layout, and names the columns.
A condition is one comparison (`tag`, `==`, `!=`, `<`, `<=`, `>`, `>=`, a value) or two joined by `and` or `or`; a group outside
its window shows "Waiting for its start condition".

Screenshots from `tests/ui/datalogger.js`: [log groups](screenshots/logger-groups.png),
[the editor](screenshots/logger-editor.png), [a new wide group](screenshots/logger-new.png),
[table mapping](screenshots/logger-mapping.png), [status and backlog](screenshots/logger-status.png).

### Store and forward (Data Logger, Status tab)

Below the destinations, one row per durable agent (`mqtt`, `sparkplug`, `logger-<destination>`): the state (running, paused, disk low, degraded with the reason and the number of messages held in memory), messages, backlog in bytes, age of the oldest message, capacity left, free disk and the reserve, and drops. An admin has **Pause** / **Resume** and **Purge** (which asks, and sends the count it saw; a queue that has grown since is not deleted unseen). Others see the table and no buttons. Screenshots from `tests/ui/outbox.js`: [degraded](screenshots/outbox/outbox-degraded.png), [paused](screenshots/outbox/outbox-paused.png), [purge asks first](screenshots/outbox/outbox-purge.png), [running again](screenshots/outbox/outbox-running.png).


## Trends (D-750)

**`#/trends`**: how up to eight tags went over the last minutes, hours or weeks, and what they do now. A tab of the top bar and a
node of the project tree. Every role may use it; it reads `GET /api/v1/history/tags` and `GET /api/v1/history`
(`docs/spec/history-api.md`) and the live feed, and writes nothing.

- **The address is the trend.** `#/trends?tag=<path>&log=<group>&range=1h&view=one`, or `from=` and `to=` (ISO times) instead of
  `range`; `tag` is repeated, and `log` belongs to the tag before it. A bookmark or another window opens the same.
- **Tags:** the search asks the engine, tags with a history first, the others marked *not recorded*. **Trend** in the table of a
  device page, above the tag table of the project tree and in the menu of a tag opens the page with that tag.
- **Range:** 5 min to 30 d up to now, or **From–to** in the time of the computer. **Earlier** and **Later** go on by the length of the
  range, dragging over a chart zooms, **Zoom out** goes back to where the zoom that led to this range began, or shows more time.
- **Strips:** a plot for each tag, one below the other over one time axis and with one crosshair. **In one chart** puts the numbers of
  one unit into one plot; another unit gets a plot of its own, so there are never two scales in one. A bool is a line in steps, in a
  strip of its own. Texts and arrays are not drawn, and the page says so.
- **Rows or buckets:** a short range shows the rows as they were written. When there would be more than the width can show, the line is
  the average of a bucket and the band behind it goes from the lowest to the highest value, so a peak that is shorter than a bucket
  stays visible. Of a bool, and of a group that writes on change, the line is the last value of each bucket, in steps, and what held
  when a bucket began is in its band. A range that takes long to read is drawn piece by piece.
- **What is not known** is not drawn as a line. A stretch whose quality was not good is hatched and has its quality as text, one whose
  value was not a finite number says so; a bucket that was good only in part has a mark at the foot. A stretch without rows is a gap when
  the group writes by time; when it writes on change the last value holds, and is dashed when the group does not write while its run
  window is closed (without a heartbeat) or leaves out rows that are not good: whether it held is not in the database. The line of a
  tag that is switched off (or its group, device or channel, or the log group) ends with its last row, and a note says so. In a chart
  with several tags the marks are bars at the foot in the colour of the tag. The line below the name of a tag says how its group
  writes; a note says when the range begins before what the group keeps.
- **Live:** while the range ends now the axis moves along, new rows are asked for every 5 s (buckets less often), and live values fill
  the time until they are in the database. **Pause** holds the charts. A **From–to** range that ends after now fills as the
  time goes on. The badge beside the title says whether the live feed is there, in the words of the Quick Client; while nothing is
  heard from the engine every line ends with what is known. A tag that no group writes has a line from the moment it was
  added. A hidden window draws nothing.
- **Reading values:** the pointer or the arrow keys (Shift: farther; Home, End, `+`, `-`, Escape) move the crosshair; one tooltip has the
  values of all tags, and a screen reader is told them. Each chart has a text with its range, lowest and highest value and its gaps.
  **Values as a table** has the same values, with what held when the range began, and **Save as CSV** writes them with ISO times. The
  other times are those of the computer; across a change of the clocks each end of the range has its zone, and so has every time.
- **Loading and errors:** a chart says that it is loading, and only when everything is read that a stretch has no values; until then it
  draws what it has, and nothing can be saved. When a read fails the error stands above the chart, what was read stays, and the page
  tries again every ten seconds.
- **Nothing there:** no log group writes to SQLite (what is needed; an admin gets the way to the Data Logger), no tag chosen, no values
  in this range, or no new value in this range while the one from before it was not found among the many rows of other tags.

The colours `--trend-1` to `--trend-8` in `tokens.css` are in an order in which neighbours can be told apart with a colour vision
deficiency, for the light and the dark panel. A tag keeps its colour while it is on the page.

Screenshots from `tests/ui/trends.js`: [30 days in strips](screenshots/trends-30d.png),
[in one chart](screenshots/trends-one-chart.png), [the crosshair](screenshots/trends-tooltip.png),
[a stretch of bad quality](screenshots/trends-gap.png), [live, with a tag that is not recorded](screenshots/trends-live.png),
[dark](screenshots/trends-dark.png), [on a phone](screenshots/trends-phone.png),
[without a log group](screenshots/trends-no-groups.png).

## Connections of the streams (D-748)

**`#/streams/connections`**, the second tab of the Streams page. It is where a person sets up the places the streams send to
without knowing `node.yaml`.

- **The list:** name, kind in plain words, where it goes, the streams that use it (links), and the state: *Connected*, *Not connected* with
  the last error, *Nothing sent yet*, *Starts at the next reload*, *Runs with the old settings until the next reload*, *Its streams are
  disabled*, *Not in use*, *No stream runs on this node*, or *State not known* while the status cannot be read. A filter from the eleventh on; 100 are drawn. **New connection**, **Edit** and **Delete** need an admin; the list is
  the same for every role.
- **Nothing there yet:** the tab says what a connection is for and has the button; the Streams tab has a line with a link to it.
- **The form** (a dialog): the kind first, as eight buttons, then the fields of that kind with good defaults; the rarely used ones behind
  *More settings*, which is open when one of them is not the usual one. Hints stand where people go wrong. The port of a broker
  follows the box for TLS as long as it is the usual one.
- **Secrets:** a field that says *is set*, and is kept when it stays empty. A user name that the engine keeps as a secret works the same.
- **Errors** stand at their field, and the first of them gets the keyboard, also behind *More settings*. When somebody else changed
  something else meanwhile, the page saves over what there is now. When they changed this connection, their values come into the form, except where
  something else was typed; the page names the fields and asks to save once more.
- **Test connection** answers beside the button with the time it took; the answer goes as soon as the form changes.
- **Delete** asks first. A connection in use is not deleted: the page names its streams.
- **In the form of a stream** the same dialog opens over the page, with the kinds that fit the sink (three for a database, otherwise straight to the
  form), so nothing typed is lost; the new connection is chosen in the stream.
- **Keyboard and phone:** the dialog opens at its first field and keeps the place through a test and a refused save; Escape closes it and goes
  back to the button that opened it, and so does a question before a delete; at 390 px the list is a card for each
  connection and the form has one column with its buttons in sight.

Screenshots from `tests/ui/connections.js`: [the list](screenshots/connections-list.png), [the kinds](screenshots/connections-kinds.png),
[a database](screenshots/connections-form-postgres.png), [a token asked for again](screenshots/connections-token-again.png),
[in use](screenshots/connections-in-use.png), [on a phone](screenshots/connections-phone-form.png).

## OPC UA Server (D-399)

**`#/opcua`**, in the manner of the KEPServerEX Project Properties "OPC UA" group; a tab of the top bar and a node of the project
tree. Three tabs:

- **General** (`#/opcua`): whether the server runs (or why it does not), its endpoint, the client sessions, subscriptions and
  monitored items now against their limits, and the counters of what was refused (items over the limit, logins, requests,
  security rejections). Below, the **limits** as a form (max sessions, subscriptions per session, monitored items for the server
  and per subscription, minimum publishing and sampling interval, queue size, notifications per publish, queued notifications,
  session timeout, references per browse), each with its range and its default. **Save** writes `node.yaml` (an admin, with
  `If-Match`); the limits apply at the next reload, and the counters keep showing the running server's limits until then.
- **Security** (`#/opcua/security`): the policies, whether policy None is offered (with a warning), anonymous users, the number of
  user accounts (never their names or passwords), X.509 user tokens, whether clients must be trusted, and the certificate
  folder. Read only: security is a node setting (D-399).
- **Trusted Clients** (`#/opcua/clients`): the server's own certificate, the rejected client certificates and the trusted ones,
  with **Trust**, **Reject** and **Delete** for an admin (each is audited). When the node keeps its trusted certificates in
  `trusted_certs_dir` the lists are shown and the buttons are not.

Screenshots from `tests/ui/opcua_server.js`: [general](screenshots/opcua-general.png), [security](screenshots/opcua-security.png),
[trusted clients](screenshots/opcua-clients.png), [after trusting a client](screenshots/opcua-trusted.png).
