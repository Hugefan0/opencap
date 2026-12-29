# Release notes

Releases are published on [GitHub](https://github.com/openscada-projects/OpenTag/releases) with the Linux and Windows
archives and packages, the desktop installers, the container image and `SHA256SUMS`. Versions follow [SemVer](https://semver.org/):
an incompatible change to the config files, the MQTT payload or the admin API needs a new major version.
Pre-releases (`1.1.0-rc.1`) are marked as such and are not `:latest`.

## Unreleased

- **SCADA can write setpoints over OPC UA**, off by default. A tag is writable for OPC UA clients when the node (`writes.interfaces`), the device and the rules of the tag say so, and only for a user
  with a `write_role`, over a signed and encrypted connection, with a trusted certificate. Range, largest step, interlocks, rate limits, the kill switch and the audit log hold as they do for the
  API, but **nobody confirms**: the value goes to the PLC at once ([how, and what each answer means](configuration/writes.md#7-writing-over-opc-ua)). Tested with three client stacks against simulated PLCs, not yet
  with a SCADA product or a real PLC. Nothing changes for a node that does not switch it on.
- **OPC UA server:** a request with a timeout under 5 minutes now ends after the time that the client gave it. Before, it went on for 5 minutes.
- **Less memory on large projects:** in our load test with 200,000 tags the engine takes 1.5 GB at most, where 3.2.0 took 4.6 to 5.0 GB, and it gives memory back after the load
  ([numbers](stress-test.md)). A small project takes about as much as before. The engine now has its own memory allocator, so `MALLOC_ARENA_MAX` and the other settings of glibc's allocator hardly change anything any more.
- **The page of a device with many tags** reads only the values in view, no longer all of them every 2 seconds. The status of a device (`GET /api/v1/devices/{id}/status`) has the
  number of its tags by quality (`qualities`).

## 3.2.0

3.1.0 was tagged but not published, so this release brings what is under [3.1.0](#310) as well. The configuration files, the MQTT payload and the API stay compatible.

**Check this before you update** (and [the list of 3.1.0](#310), if you come from 3.0.0)

- **OPC UA client:** `private_key_password_env` and `server_certificate` were ignored until now and take effect. A device that has a wrong value there no longer connects, and
  its error says why. A pinned certificate together with the security policy None is refused.
- **More threads:** the engine now has separate threads for polling, for the rest of its work and for the API: 4, 4 and 2 on a computer with four CPUs. `runtime.worker_threads` sets
  the first two, each, and the API has half of it.
- **On a computer that is too small** the web UI gets slower and MQTT messages wait in the outbox, while the polling goes on. An outbox at its size limit drops the oldest messages. Watch
  `north_backlog_messages` as well as `poll_overrun_total` ([how](deployment.md#priority-and-cpu-pinning)).
- **Memory:** under the heaviest load of our test (200,000 tags, 64 API clients, 100 live feeds, four browsers) the engine took 4.3 to 4.7 GB at most, and 3.1.0 took 3.3 to 3.8 GB; without clients it is about 0.1 GB more.

**What is new**

- **Polling holds under load:** heavy use of the web UI or the API no longer takes threads from the polling of the devices. On Linux the threads of the API also have a lower priority.
  In our load test with 200,000 tags on four CPUs no scan was late any more, where 3.1.0 had about 60,000 late scans in a minute, and MQTT kept up ([numbers](stress-test.md)).
- **The web UI stays fast on large projects:** every list goes to its end with thousands of devices or tags, and the system tags of a node with 2,000 devices open. The search of
  the browser (Ctrl+F) finds only the rows in view of a long list; the filter above the list finds all of them.
- **Changes in large projects:** adding or changing a tag reads one device and what names it, not the whole project, also when alarms, streams or log groups name many devices.
- **Large answers in parts:** `/api/v1/project` and `/metrics` are sent as they are written. `GET /api/v1/system/tags` can be read a page at a time (`q`, `limit`,
  `offset`, `at`), and `GET /api/v1/devices/{id}/values` takes `tag` ([API](api/index.md)).
- **Streams over HTTP and NATS** take a private certificate authority, and a client certificate for a server that asks for one
  ([how](configuration/streams.md#certificates-of-a-connection)). The files are read when a connection is made, so a renewed certificate needs no restart.
- **OPC UA client:** a private key with a password, and a server that is pinned to one certificate ([how](drivers/opcua-client/index.md)).
- **Redundant pair:** the standby can copy the project and the alarm state over mutual TLS, and each node accepts only the certificate made out to the other one
  ([how](configuration/redundancy.md)). It is off by default. Heartbeats and the calls to the witness stay signed and are not encrypted.
- **Copy the built-in MQTT output into a stream** and change it: **Customise…** on the page Streams, or `copy_of` in the API. It says first what the copy does differently, and
  the copy starts disabled ([how](configuration/streams.md)). Sparkplug B cannot be copied.
- **Publish data** (`publish.enabled`) of a device: switched off, the built-in MQTT output sends no values of the device and goes on with its status message.
- **One message per device** from a stream (`per: device`); scripts have `ctx.time.local`, templates have `topic_level`.
- **A warning** when a stream and the built-in MQTT output send to the same topics of the same broker.
- **Pending changes:** a change of the redundancy settings is shown as one that needs a restart, as it always did.

## 3.1.0

Tagged but not published; everything here is in 3.2.0. New features and fixes since 3.0.0. The configuration files, the MQTT payload and the API stay compatible.

**Check this before you update**

- **System tags in streams and log groups** are really sent now. If the switch *Include system tags* is on, expect some thirty more tags per device.
- **Local times** in parts of Canada, in Morocco and in Cuba follow the new time zone rules.
- **A log filter** on `instance` in `bacnet_ip.identity` has to use `device_instance`.

**What is new**

- **A local address per device** (`params.bind_address`) for computers with several networks, and `device.connected` says which address was
  reached ([how](driver_params.md#local-address-and-host-names)). Host names are looked up at every connect. `ab_pccc` and `snmp` cannot bind.
  The KEPServerEX import lists a channel's network adapter instead of dropping it silently.
- **Descriptions of channels and devices,** shown and edited in the web UI, in the API and in `_System._Description`; the import takes them over from KEPServerEX.
  A channel also tells which drivers its devices use and how many tags it has.
- **Scaled data type** (`scale.dtype`): a scaled value can be a whole number (round half to even; out of range is `bad_decode`) or
  `float32`, and the KEPServerEX import and the tag CSV keep it ([configuration](configuration/index.md)). A project imported again
  takes over a scaled type it did not have before.
- **Serial devices behind a terminal server** (KEPServerEX's Ethernet encapsulation) import as `transport: tcp`. UDP, modem and unknown media are named in the report,
  and aliases are listed with the path they point to ([how settings map](import/index.md#how-kepserverex-settings-map)).
- **Browse without waiting:** with `Prefer: respond-async` the browse of a device is a job to ask after ([how](api/index.md#long-actions-jobs)).
  A change of the node's settings over the API says which of them need a restart (`restart_needed`).
- **Threads and CPUs:** the setting `runtime.worker_threads` and the gauge `engine_worker_threads`; how to set priority and CPU pinning is in
  [Deployment](deployment.md#priority-and-cpu-pinning). Going back to an older version with the setting in place needs it removed first.
- **Rename a channel or a device,** and move a device to another channel. Alarms, derived tags, streams, log groups, server maps and the access of users follow, and a preview
  says what other programs will see ([how](configuration/index.md#renaming-a-channel-or-a-device-and-moving-a-device-to-another-channel)). Until now that took deleting and making it again.
- **Pauses between requests:** a channel can stay idle before it asks another device, and a device can have a pause between its requests, for radios and gateways that
  need one. A connect attempt can have a limit of its own ([Timing on the wire](configuration/timing.md)).
- **More than one address for a device** (`hosts`): when it cannot be reached over one, OpenTag goes on over the next ([Other addresses of a device](configuration/paths.md)).
- **Channels that share a radio or a slow line** (`serialization_group`) send one request at a time and take turns ([Channels that share a medium](configuration/shared-medium.md)).
- **DNP3 over serial lines and UDP** ([how](drivers/dnp3/index.md#serial-line-and-udp)). Several outstations can share a line, and link-layer confirmation can be switched on.
  The import from KEPServerEX no longer leaves such devices out. The DNP3 outstation can answer over UDP, too.
- **IEC 60870-5-104 with redundancy groups and TLS,** for the [driver](drivers/iec104/index.md#redundancy-group) and the [server](northbound/iec104-server.md#redundancy-groups).
  Standby connections stay open and take over without `bad_comm`. TLS wants a certificate from both sides; its files are chosen on the computer of the engine.
- **What a line of the event log means:** a new page lists all of them with the cause and what to do ([Event log messages](commissioning/event-log.md)).
- **Protocol trace of the OPC UA server:** an admin records for a few minutes what clients ask and what they are told, in the new **Trace** tab of the event log
  ([how, and what it cannot show](northbound/opcua-server/index.md#protocol-trace)).
- **Scan mode of a device:** `demand` reads nothing until somebody asks, `client` reads as often as the fastest OPC UA client wants
  ([how](configuration/index.md#scan-mode)). The import takes both over from KEPServerEX: most devices come in as `client`, and their tags keep their scan rates.
- **An OPC UA client that vanishes** no longer leaves its monitored items counted and its dynamic tags read until a restart.
- **Time windows of derived tags** can begin on the hour, at midnight or on Monday in a time zone of your choice, also over daylight saving, and can keep their samples across a
  restart ([how](spec/derived-tags.md#25-time-windows)). Both are off until you set them.
- **Pick tags from a tree:** streams, derived tags, alarms, log groups and the Quick Client share one dialog with a search, several tags at once and whole devices or groups
  ([how](web-ui.md)). The tag dialog says while you type whether the driver can read the address. Programs have both through the
  [API](api/index.md): `GET /browse` and `POST …/tags/validate`.
- **A clock that is set back** no longer holds up derived tags that are evaluated on a timer until it has caught up.
- **`opentag-engine check` advises:** which devices to give a channel of their own when a channel is overloaded, and which endpoints several channels poll, with the connections that takes.
  The Check page of the web UI shows it too, and how long an outage the outboxes cover ([how](configuration/index.md#what-check-advises)).
- **In the log at `debug`,** the lines of the drivers have other names: `modbus_tcp.connect` for `modbus connect`. The names at `info` and above are as before.
- **The log line `bacnet_ip.identity`** has the number of the BACnet device as `device_instance`. It was `instance`, which hid the name of the node on that line: change a filter that uses it.
- **Tag lists as CSV:** `R/W` and `RO`, the words of a real KEPServerEX file, are understood, and an export has them, too. Until now `R/W` was called unknown.
- **Import of BACnet/IP from KEPServerEX:** a device ID with a network (`1.100`) is taken. Until now such a device was left out.
- **Import of IEC 60870-5-104 from KEPServerEX:** k, w, the timers, the originator address and the interrogation periods come over, and the tag
  addresses become OpenTag's ([settings](driver_params.md), [addresses](drivers/iec104/index.md#importing-from-kepserverex)). Commands and set points are imported disabled.
- **Refused SNMP notifications:** each reason has its line in the log once a minute. Until now one reason could hide the others.
- **System tags in streams and log groups:** the switch *Include system tags* and patterns such as `Plant A/*/_System._Error` had no effect; now their values are sent and logged
  ([how](configuration/streams.md#system-tags)). A stream or a log group that has the switch on already begins to send some thirty more tags per device after the update.
- **Redundant pair:** a node that was frozen while it waited for the witness no longer takes a lease that has run out for a new one, which could let both nodes poll
  for a moment. A standby keeps the epoch it has seen over a restart.
- **Time zones are up to date** (IANA 2026f; until now 2025b). Local times change in western and central Canada, which no longer goes to winter time (`America/Vancouver`, `America/Edmonton`,
  `America/Winnipeg`), in Morocco (`Africa/Casablanca`), and in `America/Havana` for this winter. If a node there writes local time, look at what reads it. In the IEC 104 server the summer-time bit for `Europe/Dublin` and
  `Africa/Casablanca` is now set in summer; it was set in winter.
- **Desktop app:** built with Tauri 2.13. To build it yourself you need Rust 1.92 or newer.

## 3.0.0

The release after 2.0.1. It is a new major version because the configuration files are not what the engine works on any more.

**Check this before you update**

- **The configuration moves into a database.** The first start moves `project.json` and `node.yaml` into `opentag.db` and keeps them as `*.imported`. After that, editing
  the files does nothing: use the web UI, the API, or `opentag-engine config` ([Where it is kept](configuration/index.md#where-it-is-kept)).
- **PLC writes:** taking a grant or `writes.enabled` out of an old file does **not** stop anything any more. Use *Make read-only*, `opentag-engine config set writes.enabled false`,
  or the [kill switch](configuration/writes.md#4-the-kill-switch).
- **Every admin can switch PLC writes on** in the web UI and over the API. Until now that took somebody at the computer, so look at who is an admin.
- **Scripts that write the files** (Ansible, a copy job): write them elsewhere and run `opentag-engine config import project.json node.yaml`, then reload.
- **To go back to 2.x:** stop the engine, run `opentag-engine config export --out DIR` with the new version, and give the old version those two files. 2.x knows only the roles `viewer`,
  `operator` and `admin`, so give every account one of these and delete the others first; it does not know access by station either.
- A configuration folder mounted read-only is read as files, as before.

**What is new**

- **Settings:** the settings of the node have a page of their own. Until now most could only be changed in `node.yaml`.
- **History:** who changed what in the configuration, and going back to any of the last 500 versions.
- **Roles:** make roles of your own out of twelve permissions and give them to accounts, on the new page **Roles**, over the API or with `opentag-engine role`
  ([Roles](configuration/users.md#roles)). `viewer`, `operator` and `admin` stay as they are.
- **Access by station:** an admin gives a user **Read**, **Write** and **Edit** for each station (channel), on the page **Users**, over the API or with
  `opentag-engine user access`. Other stations are not shown to them ([Access by station](configuration/users.md#access-by-station)). Accounts that are there keep what they have.
- **Switching PLC writes on in the web UI,** with the password typed once more: for an admin, and for whoever an admin gives the permission to ([how](configuration/writes.md#2-the-layers-all-off-by-default)).
- **Large projects** are faster to change: adding a tag to 200,000 takes 0.04 s instead of 1.5 s.
- The API has `/node/settings`, `/config/versions`, `/roles` and `/writes/on`, and `x-permission` for every operation. An account can have `stations`, and `x-station` says what is open to it. The contract is 3.3.0.
- **PLC writes** for [Siemens S7](configuration/writes.md#siemens-s7) too. They are off by default and tested against a simulated PLC only.
- An admin makes tags writable on the new page **Writes**, with a name for each value
  ([Making a tag writable](configuration/writes.md#making-a-tag-writable)). Until now that was only possible in `project.json`; set
  `writes.manage_grants` to `file` to keep it to the command line.
- [Several values](configuration/writes.md#several-values-at-once) can be written with one confirmation, on the page Writes and over the API
  (`POST /api/v1/writes/batch`).
- `opentag-engine discover` asks a range of addresses who is there and lists the EtherNet/IP devices that answer
  ([Finding devices](configuration/discovery.md)). Show the page to the people who own the network before the first search.
- The web UI has the same search for an administrator: **Discover devices…** in the menu of a channel lists who answers and adds the devices
  that you tick ([In the web UI](configuration/discovery.md#in-the-web-ui)).
- The API has the same search for an administrator, with an entry in the audit log: `POST`, `GET` and `DELETE` on
  `/api/v1/channels/{channel}/discover` ([Looking for devices](api/index.md#looking-for-devices)). The contract was 3.1.0 with it.
- A PLC that stops answering is under *Warnings and errors* in the event log: `device.disconnected`, `device.demoted` and `device.offline` are warnings now.
- `opentag-engine read` says why a value is not good, and `check` ends quietly when its output is cut off (`check | head`). The log lines of `read`, `browse` and
  `identity` go to the error output.
- The OPC UA client logs no certificate errors any more when a connection has no security, and the alarm editor goes to the first error after a save that was refused.
- The New Channel and New Device wizards list the drivers also when you come back to the Project page from another page. The list was empty
  until the page was loaded again.

## 2.0.1

The release after 1.0.1. The tags `v1.1.0` of 17 December 2026 and `v2.0.0` of 24 December 2026 were never published, because the checks of
their release runs failed; their changes are in here.

**Check this before you update: the new name.** opencap is OpenTag now, and nothing is taken over by itself.

- **Program, service, folders, variables, container:** all have new names, and the new version does not look into the old folders. It
  starts with an empty project until you copy yours. [Upgrading from opencap](install.md#upgrading-from-opencap) has the steps for Linux,
  Windows, the container and an engine that you start by hand.
- **Keep the order of these steps.** On Linux copy and rename your files before the first start. On Windows the installer starts the
  service by itself, so stop it and delete its empty project before you copy. A new version that has started without your files has
  made accounts of its own, and your old token may then get none.
- **The names inside your files:** `node.yaml` and `project.json` name the variables with your passwords and tokens. The steps rename them
  there as well as in `opentag.env`. Otherwise the engine sends nothing to a broker that wants a password, and no token becomes an account.
- **Desktop app:** the installer for Windows and the deb take the place of the old app; an old AppImage you delete yourself. The new app
  begins with an empty project and an empty list of engines. To go on with yours, copy your files while both apps are closed and before the
  new one starts its engine for the first time:
  [Coming from release 1.0.1](https://github.com/openscada-projects/OpenTag/blob/main/desktop/README.md#coming-from-release-101). The passwords of other engines you
  type again.
- **What other systems see:** the MQTT topics begin with `opentag/`, the Sparkplug group is `opentag`, and the OPC UA server has the path `/opentag` and
  the URIs `urn:opentag:server` and `urn:opentag`, unless `node.yaml` says otherwise. To keep the old names, set `mqtt.topic_prefix`,
  `sparkplug.group_id` and `endpoint`, `server_name`, `application_uri` and `namespace_uri` of `opcua_server` to them. A `node.yaml`
  without `instance` is `opentag-1` now, and so are its status topic, its MQTT client id and its Sparkplug edge node; `instance: opencap-1`
  keeps them. Write each name below the section that is in the file already: of a second `mqtt:` the engine takes the last one only. `FirmVersion` in the payload and `version` in `/health` begin with `opentag-`; that cannot be set.
- **OPC UA certificates** made by 1.0.1 have the old names in them, `urn:opencap:server` and `urn:opencap:client`. Keep these names with
  `application_uri` (in `opcua_server`, and in the `params` of an OPC UA client device), or delete the certificates and their keys, so that new
  ones are made, and trust those on the other side.
- **Data logger to PostgreSQL, SQLite or ODBC:** rename the table `opencap_logger_state` to `opentag_logger_state` in the database, or rows
  that the logger still holds can be written twice. The commands are in the same steps.

**Check this before you update: what works differently**

- **Everybody who uses the API or the web UI:** people sign in with a [user name and a password](configuration/users.md). API tokens are gone. Yours
  go on working as passwords, but scripts that send `Authorization: Bearer` have to be changed:
  [From API tokens to user accounts](#from-api-tokens-to-user-accounts).
- **OPC UA client, password:** a device with a user name and password and `security_policy` None no longer
  connects, because the password would travel unencrypted. Set a security policy, or `allow_insecure_password: true` to go on as before.
- **OPC UA client without `pki_dir`:** its own certificate and the list of the servers it trusts were in the folder for temporary files. They are in
  the state folder of the engine's user now, which starts empty ([where it is](drivers/opcua-client/index.md)). So trust the servers again, and
  trust the new certificate of the client on each server.
- **MQTT user without a password:** when `mqtt.username`, or the user of an MQTT connection of the streams, is set and the password is not, no
  values are sent any more (Sparkplug B goes on), and the log says `mqtt_credentials_missing`. 1.0.1 sent them with an empty password. Set one,
  any text if the broker does not check it, or take the user name out.
- **OPC UA server with `x509_users: true`:** 1.0.1 took the setting and did nothing with it. Now whoever has a certificate in
  `<pki_dir>/users/` can log in with it.
- **Totalizers** go on from their last total after a restart, where they began at 0. Set `"persist": false` to have it as before
  ([Derived tags](user-guide.md#derived-tags)).
- **Refused now:** a device with the name `dynamic-tags`, for which the project does not load, and Omron FINS tags on an index register
  (`IR0`) with a 64-bit type or the suffix `D`; use `uint32`.
- **`/health`** says `degraded` also while an output, such as the data logger or the OPC UA server, has failed. 1.0.1 said it for a problem
  with an outbox only, so look at what your monitoring does with it.
- **Programs that use the API,** besides signing in: `GET /api/v1/project` says `opentag-config` and `opentag` where it said `opencap-config` and
  `opencap`. When a channel, a device or a tag is refused, `loc` is `["channels"]`, not `["channels", ""]`.
- **A systemd unit of your own:** the one we ship has `WatchdogSec=60` and `LimitNOFILE=65536` now. Add both to yours.

**New: outputs and servers**

- **Servers for SCADA and HMI:** besides OPC UA there are a [Modbus TCP server](northbound/modbus-server.md), an
  [IEC 60870-5-104 server](northbound/iec104-server.md) and a [DNP3 outstation](northbound/dnp3-outstation.md). They are read-only and off by
  default, and the page [North servers](web-ui.md#north-servers) shows them. `opentag-engine modbus-map generate` writes the register map.
- **OPC UA server:** [alarms and conditions](northbound/opcua-server/index.md#alarms-and-conditions-read-only), and
  [dynamic tags](northbound/opcua-server/index.md#dynamic-tags), which a client reads by address without a tag in the project (off by default).
- **Output streams, more targets:** [PostgreSQL, MySQL and MariaDB, SQL Server, Kafka and NATS](configuration/streams.md#sinks),
  beside MQTT, HTTP and files.
- **Output streams, your own rows without a template or SQL:** in the
  [Fields tab](configuration/streams.md#step-by-step-readings-into-a-database-table) you choose the fields of a message, with type, unit and
  decimals, and a row for each reading or one of all tags. For a database, give the name of the table; with a key column each row is stored
  once. The preview shows the row before you save.
- **Output streams, your own program:** a stream can shape its messages in [JavaScript](configuration/streams.md#shapes).
- **Output streams, connections in the web UI:** an admin makes, changes, tries and deletes the brokers, web services, databases and folders that the
  streams send to under [Streams > Connections](web-ui.md#connections), or over the API. Their passwords are kept outside of `node.yaml`
  and are never shown. A file connection made there writes only below the folders of `streams.file_dirs` in `node.yaml`
  (`data/exports` when it is not set); those written by hand go on as they are.
- **Data logger:** it deletes [old rows](configuration/data-logger.md#keeping-the-database-small-retain_days) (`retain_days`), logs
  [when a condition is met](configuration/data-logger.md#triggers-when-a-group-logs), and the values in a SQLite database can be read over the API
  ([`GET /api/v1/history`](configuration/data-logger.md#reading-the-values-back-get-apiv1history)).
- **Redundancy (beta):** two nodes of one project as a pair, one polls and the other takes over: [Redundancy](configuration/redundancy.md).
  Read its [known limits](configuration/redundancy.md#known-limits) first: a restart of the witness or the broker can move the duty to the
  other node, while the witness is away or hangs polling can stop, and when two things fail in the same seconds both nodes can poll, and accept
  PLC writes if they are switched on, for up to `takeover_ms` (6 seconds). Put the witness, or the broker that is the witness, on a third
  machine. Each node has its own kill switch for writes.

**New: drivers, tags and import**

- **Driver `enip`:** reads EtherNet/IP devices that are no Logix controllers, such as drives and meters. It has
  [not been tried on a real device](drivers/enip/index.md).
- **PLC writes** for [Modbus RTU](configuration/writes.md#modbus-rtu) and [MELSEC](configuration/writes.md#melsec-mitsubishi-mc-3e-frame) too. They are
  off by default as before and only tested against simulators.
- **Derived tags:** an average, minimum, maximum, sum, count or rate over a time window, and **Reset total** for a totalizer
  ([Derived tags](user-guide.md#derived-tags)).
- **KEPServerEX import:** the [log groups](import/index.md#data-logger-log-groups) of the data logger come along, disabled.

**New: web UI, desktop app and installation**

- **First-login setup page:** a fresh node asks for the first account and the MQTT broker in the browser.
- **A node whose API listens on the network starts without an account too,** and reads its PLCs. It answers `/health` and `/metrics` until there is
  one. A token whose variable is not set stops it no more.
- **Trends:** the new tab [Trends](web-ui.md#trends) draws up to eight tags from the last minutes to 30 days, from a SQLite database of
  the data logger, and goes on with the live values. It marks what is not known and saves the values as CSV.
- **Field check** of a device [in the web UI](commissioning/field-check.md#from-the-web-ui), beside the command.
- **Desktop app for Windows and Linux, built anew:** the engine of the computer runs as long as the app does and is started again after a crash.
  In the tray the app gives the memory of its windows back.
- **Linux packages:** the engine as [deb and rpm](install.md#linux-deb-and-rpm) for x86-64, with the service.
- **Documentation:** a [Features](features.md) page, [recipes for SCADA products](scada/index.md) and a [Build from source](build.md) page.

**Faster and harder to stop**

- **MQTT after an outage:** the outbox is sent with up to 64 messages on their way at once (`mqtt.max_inflight`). As many can arrive twice when the
  connection breaks. AWS IoT Core allows 100 ([How fast it drains](northbound/index.md#how-fast-it-drains)).
- **Memory:** about 2 KB a tag, where it was 11 to 12 KB ([Stress test](stress-test.md)).
- **An output that fails** is started again after 5 to 60 seconds. Before, it stayed away until a reload.
- **API:** at most 512 connections at a time, and one that sends no request within 60 seconds is closed, so clients cannot keep the engine
  from its PLCs.
- **Outbox on the disk at once:** `saf.sync: full` in `node.yaml` keeps the last messages through a power failure too. It is slower and
  not the default.
- **Log file of the Windows service:** at 10 MB a new one begins, and one old file is kept.

**Fixes**

- **Sparkplug B:** values held during an outage of the broker could be lost when it came back. They are sent at 1000 messages a second now
  (`sparkplug.replay_rate`) and deleted only when they are written to the connection. New values can come between them; the held ones are marked
  `is_historical`, as before.
- **Reload:** when the client left during a reload, outputs such as the data logger could stay stopped until the next one.
- **Modbus RTU:** a late answer to the identity request was taken for the answer to the next read.
- **Omron FINS:** an array of index registers read one register only.
- **OPC UA server:** finding 200 tags by their path in a folder of 100,000 took more than 13 seconds and takes about a tenth of one.
- **A tag that stays NaN** is not a change at every scan any more.
- **PLC writes:** a write that waited behind a slow read or a browse went to the PLC although the kill switch had been pulled in the
  meantime, or an interlock no longer held. [Everything is checked once more](configuration/writes.md#the-last-look) now, directly before
  the value is sent. On a channel that is too slow for its scan times more writes are refused, with `write.stale`. The kill switch also
  cancels a request that is still being checked, which could be confirmed before when the switch was off again.
- **PLC writes and a reload:** right after a reload that had moved a tag or a device, a write could go out on an interlock that was read at the
  old place, and a preview could show another address than the one that was written. After a reload that starts a channel again, its
  writes are refused until [its tags have been read](configuration/writes.md#the-last-look), and such a preview cannot be confirmed. A
  write with `confirm: none` that waited for its device went out also when a reload had given the tag `single` or `two_person` meanwhile, so
  nobody had confirmed or approved it. It is refused with `write.state` now. The Modbus exceptions 05 and 0B are `unknown` now, not a
  refusal, because the PLC can have the value. A device with `enabled: false` is not written any more, also after somebody has read it once.
- **A project that was saved while the engine started** was not shown as a change that waits for a reload.
- **A `node.yaml` that is there but cannot be read,** because it is a link into a folder that the engine may not open for example, is an error now.
  The engine ran with the default settings and said nothing.
- **The kill switch of a node whose configuration folder is read-only** (the usual container) holds only until the next restart, as in 1.0.1. The
  web UI says so now, and [the page on PLC writes](configuration/writes.md#4-the-kill-switch) says what to do.
- **Audit log:** a full disk or a power failure could leave half an entry, and `audit-verify` then called the log broken.
- **System tags:** `_ProjectName` and `_ProjectTitle` show the name and the title in `project.json`, where they showed the name of the folder and
  nothing. `_Running` and `_Clients` of the OPC UA server did not follow the server.
- **API:** a tag with a name such as `status`, `values` or `plan` can be read alone, and a method that a path of a device does not take is 405, not
  501.
- **Web UI:** a second save right after the first one was refused as somebody else's change. The Project tab, the wizard and the saving of alarms
  had faults too.

### From API tokens to user accounts

**What the update does.** At its first start the new version makes an account of every API token it finds: the name and the role stay, and the
password is the token. The token of 1.0.1 in `OPENCAP_API_TOKEN`, now `OPENTAG_API_TOKEN` (`api.token_env`), becomes the account **`admin`**. The
engine's log says which account came from which token. The engine finds a token only under the name that `node.yaml` gives, so rename the
variables in both places. A token that `node.yaml` names (`api.tokens`, `api.token_env`) and whose variable is not set at that start
gets its account at the first start at which it is; until then the log and `opentag-engine check` name it. When `node.yaml` names none and
you only have the variable `OPENTAG_API_TOKEN`, start the new version with it the first time: later the engine does not look at it any more.

**What you do then,** in most installations: nothing, but sign in with the user name `admin` and the old token as the password. Choose a
password of your own when it suits you.

| Your installation | What to do |
|---|---|
| Linux or Windows service with its token in the environment file | nothing more, once your files are [copied and renamed](install.md#upgrading-from-opencap) |
| Container or service whose configuration folder is read-only for the engine | nothing at once, when your files are copied and renamed: the accounts are made of the tokens at each start, so keep the tokens. To change accounts, set [`api.users_file`](configuration/users.md#containers) to a file the engine can write, such as `/opentag/data/users.json` in the container or `/var/lib/opentag/users.json` on Linux |
| No token at all | the web UI on the computer of the engine offers to make the [first account](configuration/users.md#the-first-account). From then on scripts on that computer need an account too |
| Only viewers and operators among the tokens | make an admin: `opentag-engine user add <name> --role admin` ([on which folder](configuration/users.md#managing-accounts)) |
| Desktop app | nothing for its own engine, which needs no login. For the engines on other computers type the password again: the old token, for the user `admin`. One that is still 1.0.1 opens at its own login page and asks for the token |

**Scripts** send the name and the password where they sent the token:

| Before | Now |
|---|---|
| `curl -H "Authorization: Bearer $OPENCAP_API_TOKEN" ...` | `curl -u "admin:$OPENTAG_API_TOKEN" ...` |
| `curl -H "Authorization: Bearer $OPENCAP_TOKEN_GRAFANA" ...`, a token with the name `grafana` in `api.tokens` | `curl -u "grafana:$OPENTAG_TOKEN_GRAFANA" ...` |
| WebSocket `/api/v1/ws` with the subprotocols `opencap.v1` and `opencap.bearer.<token>` | `POST /api/v1/login`, then the subprotocols `opentag.v1` and `opentag.session.<session>`; or HTTP Basic, where the program can set headers |

The new version answers a `Bearer` with 401 and `"reason": "tokens_are_gone"`. A program has to send the name and the password with the first
request, because the 401 does not ask for them, and it should not repeat a wrong password: after five it has to wait. A change of a password ends
a script that uses the old one, so give each script [an account of its own](configuration/users.md#scripts).

**Names.** A character that a user name cannot have becomes `-`, a name that is reserved gets `user-` in front, and one that is taken gets a number:
a token called `admin` in `api.tokens` becomes `admin-2` when there is a token in `OPENTAG_API_TOKEN` too. The log names the old and the new one.

**When you are sure of the update,** take the tokens away: they are the passwords of accounts in the clear. `opentag-engine check` and the
engine's log say what is left. That is `api.token_env` and `api.tokens` in `node.yaml`, and the variables where the engine gets them from,
`/etc/opentag/opentag.env` or `C:\ProgramData\opentag\opentag.env`. An engine that keeps its accounts in memory still needs the tokens, and
says so.

**If you ran a build from between the releases:** a token that the web UI stored at the first login is in the engine's own `opentag.ui.env` beside
`node.yaml`: give its account `admin` a new password, and the engine takes the line out. On a redundant pair each node makes its accounts of
its own tokens, and while one node is still the older build, a script needs the token there and the account here.

### Going back to an older version

The older version is 1.0.1, which has the name opencap, its own folders and variables, and the tokens only. The upgrade copies the old folders and
leaves them as they were, so keep `/etc/opencap`, `/var/lib/opencap` and the old program, or `C:\ProgramData\opencap`, until you are sure. To go back:

1. **Stop the new service and start the old one:** `sudo systemctl disable --now opentagd`, then `sudo systemctl enable --now opencapd`. On Windows
   uninstall OpenTag first and then run the MSI of 1.0.1, because an older MSI does not replace a newer one.
2. **See that a token is there:** `OPENCAP_API_TOKEN` in the environment of the service, or what `api.tokens` names. Without one, and with
   `api.bind` on the network, the older version does not start. Set a token, or `api.bind: 127.0.0.1`.
3. **Rename the table of the data logger back** to `opencap_logger_state`, if you renamed it.

What you changed in the meantime is not in the old folders. If you take `node.yaml` or `project.json` back, change the names to the old ones and
take out every setting that is new, such as `api.users_file`, `api.manage_users`, `streams.file_dirs`, `mqtt.max_inflight` or `dynamic_tags`: the
older version does not know them and does not start with them. `opencap-engine check` names them one after the other. Messages that were waiting when you
copied the outbox can arrive twice, and those that wait in the new one are not sent by the older version.

The old tokens are valid again there, also those whose account was deleted or got another password. `users.json` stays where it is, and when you
update again its accounts are in force as you left them. If you would rather have them made of the tokens anew, delete `users.json` before
the new version starts.

## 1.0.1

The first release with downloadable files. `v1.0.0` was tagged while the engine and the desktop app still said 0.1.0,
so its release run stopped at the version check and nothing was attached. The engine, the payload's `FirmVersion` and
the desktop installers now all say 1.0.1.

**New since the `v1.0.0` tag**

- Subscriptions (push) for five drivers: OPC UA client subscriptions, BACnet COV, DNP3 events between scans, ADS device
  notifications and SNMP v1/v2c traps and informs. No driver can write a value through these.
- Data types `bcd16`, `bcd32`, `date`, `int8`, `uint8` and one- and two-dimensional arrays, also in the KEPServerEX importer.
- Tag groups with an `enabled` switch and their own scan rate. Renaming a tag takes its references along; deleting a tag,
  device or channel that something still names is now refused.
- `opentag-engine field-check`: a read-only first check of a driver against a real device, with Markdown and JSON reports.

## 0.1.0

The first release of the Rust engine.

**Included**

- Drivers: Modbus TCP and RTU, Allen-Bradley Logix, PCCC and DF1, Siemens S7, Mitsubishi MC, Omron FINS, OPC UA client
  (polled reads) and a simulator.
- MQTT publishing (QoS 1) through a local outbox, with retained status topics and a last-will message; Sparkplug B and the
  IoT Gateway JSON format as options.
- OPC UA server for SCADA clients (off by default, read-only).
- Admin API, health endpoints and Prometheus metrics; web UI with a Configuration window, Quick Client, diagnostics and
  event log; add, edit and delete channels and devices with an audit log.
- `check`, `read`, `identity`, `info` and `drivers` commands; reload with SIGHUP or `POST /api/v1/reload`.
- Linux and Windows builds (the Windows build can run as a service), a container image and a desktop app.

**Known limits**

- Some drivers (S7, MELSEC, FINS, OPC UA) have not yet been checked against real equipment.
- PLC writes (Modbus TCP and Logix only, REST and the web UI) are compiled in and **off by default**: a node must set `writes.enabled`,
  a device must set `writes.enabled` with its identity (a pin, or `"none"` where the protocol has none), and each writable tag needs its own `write` grant in `project.json`
  ([PLC writes](configuration/writes.md)). Everything is audited, writes can be stopped with a kill switch, and a second person can
  be required. They have only been tested against simulators: nothing is validated on a real PLC until you run the live check
  ([docs/plan/writes-live-check.md](plan/writes-live-check.md)). There is no fence between two nodes: enable writes on **one** node per plant.
- Tags, the device map and overrides are edited in the config files, not in the web UI.
- KEPServerEX project import is not available.
- The `serial_ports` COM-port mapping is not applied; set serial `transport` on each device.
- The OPC UA client has no subscriptions, and secure policies are untested against real PLCs.
