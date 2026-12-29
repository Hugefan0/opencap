<!-- Made from schema/events.json. Do not edit: change the catalogue and run, in engine/,
     OPENTAG_BLESS=1 cargo test --locked -p opentag-core --test event_catalogue -->
# Event log messages

What each line of the event log means, why it is written and what to do. The page **Event Log** of the web UI shows the lines;
the engine also writes them to its log, one JSON object for each line. Search this page for the text in `event`.

**The levels**

| Level | Means |
|---|---|
| `error` | Something does not work and needs you. |
| `warning` | The engine goes on, but something should be put right. |
| `info` | Something has changed, or somebody has done something. |

Lines of the level `debug` are for looking for a fault and are not here. Neither are the few lines that libraries write in their own
words, nor what a Windows service writes to the event log of Windows.

**On every line** are `timestamp`, `level` and `event`, and `instance`, the name of the node. A `warning` or an `error` also has
`reason`, a code from the list below, and `suppressed` when the same line was left out so many times before. The other fields are
given with each event; in the texts, `a name like this` in the first sentence is the field of that name.

**Where things are changed.** A setting such as `saf.max_bytes` belongs to the node: change it on the page **Settings** or with
`opentag-engine config set KEY VALUE`. A setting of a device (`host`, `timeout_ms`, a parameter of its driver) is under **Edit device**
on the page **Project**. To reload is **Runtime > Reload project**.

## Reasons

| `reason` | Means |
|---|---|
| `timeout` | No answer in time. |
| `refused` | The other side refused the connection or the login. |
| `reset` | The connection was ended by the other side or the network. |
| `unreachable` | There is no way to that address: no network, no route. |
| `name_resolution` | The name of the host is not known. |
| `port_missing` | The serial port does not exist on this computer. |
| `port_busy` | Another program has the port. |
| `line_settings` | The settings of the serial line do not fit (baud rate, parity, stop bits). |
| `protocol_error` | The other side answered something that cannot be used. |
| `address_rejected` | The address or the data type of a tag is refused. |
| `unsupported` | This build or this driver cannot do it. |
| `internal` | A fault in the program, or a cause that no other code fits. |
| `alarm` | An alarm of the plant, no fault of the engine. |
| `invalid` | A setting or a request is not valid. |
| `read_only` | It cannot be written. |
| `disk_full` | No space is left, or too little. |
| `partial` | Only a part was written. |
| `io` | A file or the disk cannot be read or written. |
| `corrupt` | A file is damaged. |

The codes of refused writes (`write.…`) are in the audit log and on the page [Writes](../configuration/writes.md).

## The engine as a whole: start, stop, reload

### `reload_failed`

`error`, since 1.0.0. The project could not be loaded; the engine goes on with the old one: `error`

**Why:** The saved project or the settings of the node have a fault.

**What to do:** Correct what `error` names (`opentag-engine check --config DIR -v` lists everything), then reload. The page History can go back to an older version.

Fields: `error` (string).

### `mqtt_settings_changed`

`warning`, since 1.0.0. Changed MQTT settings wait for a restart.

**Why:** A reload found other settings under `mqtt`. The new `mqtt.topic_prefix` counts at once; the connection itself is made at the start only.

**What to do:** Restart the engine.

Fields: `detail` (string).

### `panic`

`error`, since 1.0.0. A part of the engine failed unexpectedly at `at`: `error`

**Why:** A fault in the program. Most parts are started again by themselves.

**What to do:** Report it with this line and the lines before it. Restart the engine if something does not come back.

Fields: `error` (string), `at` (string).

### `sd_notify failed`

`warning`, since 1.0.0. systemd could not be told `state`: `error`

**Why:** The socket in the variable `NOTIFY_SOCKET` does not take messages. The engine itself works, but systemd can take it for hung and restart it.

**What to do:** Run the engine with the unit file from `deploy/`, which has `Type=notify`; look at `systemctl status` of the service.

Fields: `error` (string), `state` (string).

### `poller_started`

`info`, since 1.0.0. The engine `version` runs with `devices` devices in `channels` channels.

**Why:** The engine has started, or on a standby is ready to take over.

Fields: `version` (string), `engine` (string), `instance` (string), `revision` (string), `channels` (integer), `devices` (integer).

### `poller_stopping`

`info`, since 1.0.0. The engine is stopping (`signal`).

**Why:** Somebody or the system asked the engine to stop.

Fields: `signal` (string).

### `poller_stopped`

`info`, since 1.0.0. The engine has stopped polling and closed its connections.

**Why:** The last step of an ordered stop.

### `config_reloaded`

`info`, since 1.0.0. The project was loaded again: `started` channels started, `restarted` restarted, `stopped` stopped, `unchanged` unchanged.

**Why:** Somebody asked for a reload, or the project of the active node was copied. `who` and `via` are there when it came over the API or the web UI.

Fields: `started` (integer), `restarted` (integer), `stopped` (integer), `unchanged` (integer), `revision` (string); sometimes `who` (string), `via` (string).

### `config_reloaded_standby`

`info`, since 2.0.1. The project was loaded again; this node is a standby and polls nothing.

**Why:** A reload on the standby of a pair.

## The watchdog of systemd

### `watchdog.no_answer`

`error`, since 2.0.1. The engine did not answer its own check within 10 s.

**Why:** The engine hangs or the computer is overloaded. systemd restarts the service when this goes on.

**What to do:** Look at the load and the disk of the computer. If it comes again without load, report it with the lines before it.

### `watchdog_started`

`info`, since 2.0.1. systemd is told every `interval_s` s that the engine is alive.

**Why:** The unit file has `WatchdogSec`.

Fields: `interval_s` (number).

## The configuration database

### `config.not_moved_in`

`warning`, since 3.0.0. The configuration stays in its files and cannot be changed here: `error`

**Why:** The configuration folder cannot be written, for example a volume mounted read-only.

**What to do:** Nothing to do if that is on purpose. Otherwise let the user of the service write the configuration folder (`--config`) and restart.

Fields: `error` (string), `detail` (string).

### `config.file_not_set_aside`

`warning`, since 3.0.0. `file` is in the database now but could not be renamed: `error`

**Why:** The file is open in another program, or the folder does not allow it.

**What to do:** Rename or delete the file by hand. Nothing reads it any more.

Fields: `file` (string), `error` (string).

### `config.change_not_recorded`

`warning`, since 3.0.0. Version `version` of the configuration is not in the audit log yet: `error`

**Why:** A change made on the command line could not be written to the file of `api.audit_log`. It is tried again every second.

**What to do:** Free disk space, or let the user of the service write the file of `api.audit_log` and its folder.

Fields: `error` (string), `version` (integer).

### `config.change_not_marked`

`warning`, since 3.0.0. The database could not note that version `version` is in the audit log: `error`

**Why:** `opentag.db` could not be written. The audit log can get the same entry twice.

**What to do:** Free disk space, or let the user of the service write `opentag.db` in the configuration folder.

Fields: `error` (string), `version` (integer).

### `config.moved_in`

`info`, since 3.0.0. The configuration files were moved into `database`.

**Why:** The first start of this version with a `project.json` or `node.yaml`. The files are kept as `*.imported` and not read any more.

Fields: `files` (string), `database` (string).

## The audit log

### `audit.unfinished_line_removed`

`warning`, since 2.0.1. An unfinished last line was removed from the audit log `file`.

**Why:** The computer or the engine stopped while the line was written. What was in it is in `rest`.

**What to do:** Nothing to repair. Check the rest of the log with `opentag-engine audit-verify`, and find out why the computer stopped.

Fields: `file` (string), `rest` (string).

## The HTTP API and the web UI

### `api.bind_failed`

`error`, since 1.0.0. The API cannot listen on `bind`:`port`, so the engine does not start: `error`

**Why:** Another program has the port, the address is not one of this computer, or the user may not open the port.

**What to do:** Set `api.port` or `api.bind` with `opentag-engine config set`, or stop the program that has the port.

Fields: `bind` (string), `port` (integer), `detail` (string), `error` (string).

### `api.accept_failed`

`warning`, since 2.0.1. The API could not accept a connection: `error`

**Why:** Usually the process has no file descriptors left. It goes on after a second.

**What to do:** Raise the limit of open files of the service (`LimitNOFILE` in the systemd unit) and look for a client that opens many connections.

Fields: `error` (string).

### `api.request_refused`

`info` or `warning`, since 1.0.0. `method` `path` was refused with `status` for `who` at `client`.

**Why:** Status 401: not signed in, or a wrong password. 403: the account may not do it. Others: the request itself was refused. At most one line a second for a client and status; `suppressed` counts the rest.

**What to do:** 401: correct the user name and password that the program uses. 403: give the account a role or a station on the page Users. If you do not know the address in `client`, find out who it is.

Fields: `method` (string), `path` (string), `status` (integer), `who` (string), `client` (string), `via` (string); sometimes `suppressed` (integer).

### `api.sign_in_refused`

`warning`, since 2.0.1. A sign-in as `who` from `client` was refused.

**Why:** A wrong name or password. `who` is `unknown` when there is no account of that name. `suppressed` counts further attempts since the last line.

**What to do:** Set a new password on the page Users or with `opentag-engine user`. If nobody of yours tried, find the computer in `client` and close the API to it.

Fields: `who` (string), `client` (string), `via` (string); sometimes `suppressed` (integer).

### `api.sign_in_not_recorded`

`warning`, since 2.0.1. `who` signed in, but the audit log could not take it: `error`

**Why:** The file of `api.audit_log` cannot be written.

**What to do:** Free disk space, or let the user of the service write the file of `api.audit_log` and its folder.

Fields: `who` (string), `error` (string).

### `api.no_accounts`

`warning`, since 2.0.1. There is no user account, so over the network the API answers `/health` and `/metrics` only.

**Why:** `api.bind` is open to the network and nobody has made an account yet.

**What to do:** On the computer of the engine run `opentag-engine user add <name> --role admin --config DIR`, or open the web UI there. `detail` has the exact command.

Fields: `bind` (string), `detail` (string).

### `api_started`

`info`, since 1.0.0. The API and the web UI answer on `bind`:`port`.

**Why:** The engine has started.

Fields: `bind` (string), `port` (integer), `open_mode` (boolean), `accounts` (integer), `health` (string).

### `api.account_changed_outside`

`info`, since 2.0.1. The account `account` was changed on the command line.

**Why:** Somebody used `opentag-engine user` or `opentag-engine role`. Its sessions have ended.

**What to do:** If it was none of you, look at who can sign in to the computer.

Fields: `account` (string).

### `live_client_resync`

`info`, since 1.0.0. A web client of `who` was too slow and gets fresh values of `devices` devices.

**Why:** The browser or its network does not take the live values as fast as they come.

**What to do:** If it comes often, open fewer devices at once in that browser.

Fields: `who` (string), `devices` (integer).

### `setup_first_login`

`info`, since 2.0.1. The first account, `who`, was made in the web UI.

**Why:** Somebody finished the first-time setup.

**What to do:** When `restart` is true, restart the engine to connect to the MQTT broker that was entered.

Fields: `who` (string), `mqtt` (boolean), `restart` (boolean).

## User accounts and API tokens

### `accounts`

`info` or `warning`, since 2.0.1. `detail`

**Why:** Something about the accounts when they were read or changed. `detail` says what in plain words; it never has a password in it.

**What to do:** Do what `detail` says. The accounts are on the page Users and under `opentag-engine user`.

Fields: `detail` (string).

### `accounts.start_failed`

`error`, since 2.0.1. The accounts could not be prepared at the start: `error`

**Why:** A fault in the program while it read the accounts, the tokens or `OPENTAG_ADMIN_PASSWORD`.

**What to do:** Restart the engine. If nobody can sign in then, make an account with `opentag-engine user add`, and report the line.

Fields: `error` (string).

### `accounts.refresh_failed`

`error`, since 2.0.1. Changes made on the command line could not be taken over: `error`

**Why:** A fault in the program while it looked for changes of the accounts and the configuration. It tries again after a second.

**What to do:** Restart the engine if a change with `opentag-engine user` has no effect, and report the line.

Fields: `error` (string).

## A channel and its polling task

### `channel.bind_failed`

`error`, since 3.1.0. `device` is not polled: it cannot use the local address `address`: `error`

**Why:** `params.bind_address` of the device is not an address of this computer (the network adapter is away, or the address changed), or it is not of the family of the device's address. Nothing is sent over another address. It is tried again with the usual backoff, and this line is written once for each time the address goes away.

**What to do:** Give the computer that address again, or set `bind_address` to one it has, or remove it so that the operating system chooses. `opentag-engine check` shows the same.

Fields: `channel` (string), `device` (string), `address` (string), `error` (string).

### `channel.on_cycle_error`

`warning`, since 1.0.0. What follows a poll of `device` failed.

**Why:** A fault in the program, in the part that is told after each cycle. Polling goes on.

**What to do:** Report it with this line and the lines before it.

Fields: `channel` (string), `device` (string).

### `channel.started`

`info`, since 1.0.0. Channel `channel` polls `devices` devices, and `on_demand` are read on demand.

**Why:** The engine started, or a reload changed the channel.

Fields: `channel` (string), `devices` (integer), `on_demand` (integer).

### `channel.closed`

`info`, since 1.0.0. Channel `channel` has stopped and closed its connections.

**Why:** The engine stops, or a reload changed or removed the channel.

Fields: `channel` (string).

## A device: its connection, its polls, its tags

### `device.disconnected`

`warning`, since 1.0.0. `device` does not answer any more: `error`

**Why:** The device is off or restarting, the network is interrupted, or the device has no free connection.

**What to do:** Check the power and the network of the device, then `host`, `port` and `timeout_ms` on the page Project. `opentag-engine read "<channel>/<device>" --config DIR` tries it by hand.

Fields: `channel` (string), `device` (string), `error` (string).

### `device.path_switched`

`warning`, since 3.1.0. `device` is reached over `to` from now on, not over `from`: `error`

**Why:** The device could not be connected over the first address, or it was demoted there. It has other addresses in `hosts`, which are taken in turn.

**What to do:** Check the network path to the address in `from`: a cable, a switch, or the network module of the PLC. OpenTag stays on the new address until that one fails too.

Fields: `channel` (string), `device` (string), `from` (string), `to` (string), `error` (string).

### `device.offline`

`warning`, since 1.0.0. `device` is offline: `error`

**Why:** No block of the device could be read in a cycle. It is still tried at every scan.

**What to do:** See `error` and `reason`: check the power, network, `host` and `port` of the device. After `demote_after` failed cycles it is asked less often.

Fields: `channel` (string), `device` (string), `error` (string).

### `device.demoted`

`warning`, since 1.0.0. `device` failed `after_failed_cycles` cycles in a row and is now asked every `for_ms` ms only: `error`

**Why:** The device does not answer. It is asked less often so that it does not slow down others on the channel.

**What to do:** Repair the cause in `error`; the device comes back by itself. How soon a device is demoted is `demote_after` and `demote_for_ms`.

Fields: `channel` (string), `device` (string), `after_failed_cycles` (integer), `for_ms` (integer), `error` (string).

### `device.block_rejected`

`warning`, since 1.0.0. `device` refuses `block`: `error`

**Why:** The device does not have an address of this block or does not allow it. The block is not asked for again until a reload; its tags are `bad_config`.

**What to do:** Correct the addresses or data types of these tags on the page Project and reload. `opentag-engine check --config DIR -v` explains each one.

Fields: `channel` (string), `device` (string), `block` (string), `error` (string).

### `device.idle`

`warning`, since 1.0.0. `device` is not polled any more: no readable tags are left.

**Why:** The device refused every block, so there is nothing to ask for.

**What to do:** Correct the addresses or data types of these tags on the page Project and reload. `opentag-engine check --config DIR -v` explains each one.

Fields: `channel` (string), `device` (string), `detail` (string).

### `device.unsupported`

`warning`, since 1.0.0. `device` cannot be polled: `error`

**Why:** This build has no such driver, or the driver cannot do what the device is set to.

**What to do:** `opentag-engine drivers` lists the drivers of this build. Choose another driver or correct the driver settings of the device, then reload.

Fields: `channel` (string), `device` (string), `error` (string).

### `device.loop_error`

`error`, since 1.0.0. Polling `device` failed inside the engine: `error`

**Why:** A fault in the program or in the driver. The device is polled again after a pause.

**What to do:** Report it with this line and the lines before it. The driver and the tag types of the device help to find it.

Fields: `channel` (string), `device` (string), `error` (string).

### `device.push_overflow`

`warning`, since 1.0.1. `dropped` values that `device` reported were lost.

**Why:** The device reports values faster than the engine takes them, and the queue of `capacity` is full. The newest value of each tag comes with the next poll or report.

**What to do:** Let the device report less often (sampling or publishing interval, deadband), or subscribe to fewer tags.

Fields: `channel` (string), `device` (string), `dropped` (integer), `total` (integer), `capacity` (integer).

### `device.push_error`

`error`, since 1.0.1. Values that `device` reported could not be processed.

**Why:** A fault in the program.

**What to do:** Report it with this line and the lines before it.

Fields: `channel` (string), `device` (string).

### `device.subscribe_refused; polling these tags`

`warning`, since 1.0.1. `device` does not report `count` tags by itself; they are polled.

**Why:** The device refused the subscription of these tags. `tags` has the first 20 with the reason.

**What to do:** The values still come, by polling. To get rid of the line, correct the addresses in `tags`, or set `update_mode` of the device to `poll`.

Fields: `channel` (string), `device` (string), `count` (integer), `tags` (string).

### `device.connected`

`info`, since 1.0.0. `device` is connected.

**Why:** The first connection, or the first one after an interruption.

Fields: `channel` (string), `device` (string), `host` (string), `port` (integer), `ms` (number); sometimes `address` (string).

### `device.resumed`

`info`, since 1.0.0. `device` answers again and is polled as usual.

**Why:** A demoted device answered.

Fields: `channel` (string), `device` (string).

### `device.ok`

`info`, since 1.0.0. `device` was read without a fault.

**Why:** The first good cycle, or the first one after a fault.

Fields: `channel` (string), `device` (string).

### `device.invalid_tags`

`info`, since 1.0.0. `count` tags of `device` cannot be read by its driver.

**Why:** The address or the data type of these tags is not valid for the driver. They stay `bad_config`; `tags` has the first 20.

**What to do:** Correct the addresses or data types of these tags on the page Project and reload. `opentag-engine check --config DIR -v` explains each one.

Fields: `channel` (string), `device` (string), `count` (integer), `tags` (string).

### `device.not_polled`

`info`, since 1.0.0. `device` is not polled: `reason`

**Why:** The channel or the device is disabled, its settings are not valid, or none of its tags can be read.

**What to do:** If it should run, enable it or correct what `reason` names on the page Project, then reload.

Fields: `channel` (string), `device` (string), `reason` (string).

### `device.stats`

`info`, since 1.0.0. `device`: `cycles` cycles in `period_s` s, `bad_cycles` bad, `overruns` too slow, on average `mean_cycle_ms` ms.

**Why:** The summary written every `stats_interval_s`.

**What to do:** With many `overruns` the device is slower than its scan rate: raise `scan_ms`, or read fewer tags.

Fields: `channel` (string), `device` (string), `state` (string), `period_s` (number), `cycles` (integer), `mean_cycle_ms` (number), `max_cycle_ms` (number), `overruns` (integer), `bad_cycles` (integer).

### `device.subscribed`

`info`, since 1.0.1. `device` reports `subscribed` tags by itself; `refused` are polled.

**Why:** The driver has subscribed to the values, at the start or after a new connection.

Fields: `channel` (string), `device` (string), `subscribed` (integer), `refused` (integer), `ms` (number).

### `device.subscription_lost`

`info`, since 1.0.1. `device` no longer reports its values; it is connected again: `reason`

**Why:** The connection ended, or the device gave the subscription up.

**What to do:** If it comes often, check the network, and the keep-alive and session settings of the driver.

Fields: `channel` (string), `device` (string), `reason` (string).

### `device.test_requested`

`info`, since 1.0.0. `who` tested the connection of a device that is not saved yet.

**Why:** Somebody used **Test connection** or `POST /api/v1/devices/test`.

Fields: `who` (string).

### `device.browse_requested`

`info`, since 1.0.0. `who` listed the tags of `device`.

**Why:** Somebody used **Browse tags** or the browse route of the API.

Fields: `who` (string), `device` (string), `parent` (string), `depth` (integer).

### `device.field_check_requested`

`info`, since 2.0.1. `who` started a field check of `device` with `cycles` cycles.

**Why:** Somebody used **Field check** or its route of the API.

Fields: `who` (string), `device` (string), `cycles` (integer).

### `device_status_changed`

`info`, since 1.0.0. `device` went from `old` to `new`.

**Why:** The state that is published on MQTT for the device has changed.

Fields: `device` (string), `old` (string), `new` (string).

## The search for devices

### `discovery.failed`

`error`, since 3.0.0. The search on `channel` failed: `error`

**Why:** The computer could not send into that network, for example because it has no route or a firewall refuses it.

**What to do:** Check that this computer has an address in the network of the range and that its firewall lets the search out.

Fields: `channel` (string), `error` (string), `reason` (string).

### `discovery.started`

`info`, since 3.0.0. `who` looks for `driver` devices in `range` (`addresses` addresses).

**Why:** Somebody used **Discover devices** or its route of the API.

Fields: `who` (string), `channel` (string), `driver` (string), `range` (string), `addresses` (integer).

### `discovery.limit_reached`

`info`, since 3.0.0. The range `range` is larger than a search may be: `limit` addresses are asked.

**Why:** The search has a limit so that it stays short.

**What to do:** Search the rest of the range in a second search.

Fields: `channel` (string), `range` (string), `limit` (integer).

### `discovery.completed`

`info`, since 3.0.0. The search on `channel` asked `asked` addresses and found `found` devices.

**Why:** The search came to its end.

Fields: `channel` (string), `asked` (integer), `found` (integer), `elapsed_ms` (integer).

### `discovery.cancelled`

`info`, since 3.0.0. The search on `channel` was stopped after `asked` addresses.

**Why:** Somebody stopped it, the engine stops, or the node became a standby. `by` says which.

Fields: `channel` (string), `asked` (integer), `found` (integer); sometimes `by` (string).

## The test of a connection for streams

### `connection.test_failed`

`warning`, since 2.0.1. The test of a connection of the type `kind` broke off.

**Why:** A fault in the program, not in the connection. The line `panic` before it has the details.

**What to do:** Report it with the `panic` line.

Fields: `kind` (string).

### `connection.test_requested`

`info`, since 2.0.1. `who` tested a connection of the type `kind`.

**Why:** Somebody used the test on the page Connections.

Fields: `who` (string), `kind` (string).

## What all northbound agents have in common

### `north.lagged`

`warning`, since 1.0.0. The agent `agent` missed `skipped` changes and takes the present values again.

**Why:** More changes came than the agent could take, usually because the computer is busy or its disk is slow. The latest value of each tag is not lost; values in between are.

**What to do:** Look at the processor and the disk of the computer. Raise `scan_ms` of fast devices or publish fewer tags when it goes on.

Fields: `agent` (string), `skipped` (integer), `total` (integer).

### `north.plugin_failed`

`error`, since 1.0.0. The agent `agent` stopped with an error: `error`

**Why:** What `error` says: often a port that another program has, or a setting that cannot be used. The engine starts it again after a pause.

**What to do:** Correct what `error` names on the page Settings, then reload. For `internal error`, report the line.

Fields: `kind` (string), `agent` (string), `error` (string).

### `north.plugin_restarted`

`warning`, since 2.0.1. The agent `agent` was started again (attempt `attempt`).

**Why:** It had stopped with an error; the line `north.plugin_failed` before it says why.

**What to do:** Repair the cause in `north.plugin_failed`. If no such line follows, the restart was enough.

Fields: `agent` (string), `attempt` (integer).

### `north.plugin_stop_timeout`

`warning`, since 1.0.0. The agent `agent` did not stop in time and was ended.

**Why:** It was waiting for something slow, such as a client or a server that does not answer. It happens at a stop or a reload.

**What to do:** Nothing, if it comes once. If it comes at every reload, report it with the name of the agent.

Fields: `kind` (string), `agent` (string).

## The MQTT connection and what is published there

### `mqtt_disconnected`

`warning`, since 1.0.0. The connection to the MQTT broker `host`:`port` was lost: `error`

**Why:** The broker stopped, the network was interrupted, or another client uses the same client id. Messages wait in the outbox.

**What to do:** Check the broker and the network. If it comes every few seconds, give each engine its own `mqtt.client_id`.

Fields: `host` (string), `port` (integer), `error` (string), `queued` (integer).

### `mqtt_connect_failed`

`warning`, since 1.0.0. The MQTT broker `host`:`port` cannot be reached: `error`

**Why:** The broker is not running, the address is wrong, a firewall is between, or the broker refuses the login. Further attempts are in the log at DEBUG only; messages wait in the outbox.

**What to do:** Check `mqtt.host`, `mqtt.port`, `mqtt.tls`, `mqtt.username` and the variable named in `mqtt.password_env`.

Fields: `host` (string), `port` (integer), `error` (string), `retry_in_s` (number), `attempt` (integer), `queued` (integer).

### `mqtt_credentials_missing: a user name is set but its password is not; nothing is queued for MQTT until it is (set the variable and restart)`

`warning`, since 2.0.1. The MQTT user `username` has no password, so nothing is sent to MQTT.

**Why:** The variable that `mqtt.password_env` names is empty or not set, or `mqtt.password_env` is missing.

**What to do:** Set the variable for the service (for example in `opentag.env`), or clear `mqtt.username` if the broker wants no login. Then restart.

Fields: `host` (string), `port` (integer), `username` (string), `password_env` (string).

### `mqtt_message_rejected`

`error`, since 1.0.0. A message to `topic` can never be sent and was deleted: `error`

**Why:** It is larger than an MQTT packet may be, or its topic is not valid.

**What to do:** For a message that is too large, split the device or publish fewer of its tags. For the topic, correct `publish.topic` of the device or `mqtt.topic_prefix`.

Fields: `id` (integer), `topic` (string), `error` (string).

### `publish_failed`

`warning`, since 1.0.0. The values of `device` could not be queued for MQTT: `error`

**Why:** The message could not be built, its topic is not valid, or the outbox did not take it.

**What to do:** Correct `publish.topic` of the device if `error` is about the topic; for the outbox, see the `saf.*` lines near it.

Fields: `device` (string), `error` (string).

### `status_publish_failed`

`warning`, since 1.0.0. The status of `device` could not be queued for MQTT: `error`

**Why:** The topic is not valid, or the outbox did not take the message.

**What to do:** Correct `mqtt.topic_prefix` or `publish.topic` if `error` is about the topic; for the outbox, see the `saf.*` lines near it.

Fields: `device` (string), `error` (string).

### `publisher_loop_ended`

`error`, since 1.0.0. The task that publishes a device to MQTT ended: `error`

**Why:** A fault in the program. The device is not published until the engine or the publisher starts again.

**What to do:** Reload the project. If the device is still not published, restart the engine, and report the line.

Fields: `agent` (string), `error` (string).

### `mqtt_connected`

`info`, since 1.0.0. Connected to the MQTT broker `host`:`port`; `queued` messages are waiting.

**Why:** The first connection, or the first one after an interruption. What waits is sent now.

Fields: `host` (string), `port` (integer), `client_id` (string), `tls` (boolean), `queued` (integer).

## The outbox (store and forward)

### `saf.legacy_ignored`

`warning`, since 1.0.0. The old Sparkplug outbox `old` is not used; `new` is.

**Why:** Both files exist. What is still queued in the old one is not sent.

**What to do:** Delete the old file, or set `sparkplug.outbox` to it once if its messages must still be sent.

Fields: `old` (string), `new` (string).

### `saf.adopt_failed`

`warning`, since 1.0.0. The Sparkplug outbox could not be moved from `old` to `new`: `error`

**Why:** The new folder cannot be written, or the old file is open. A new outbox is begun.

**What to do:** Stop the engine and move the file by hand, or set `sparkplug.outbox` to the old path.

Fields: `old` (string), `new` (string), `error` (string).

### `saf.location_invalid`

`error`, since 1.0.0. The outbox of `agent` cannot be at `path`: `detail`

**Why:** The path is a folder, its folder cannot be made, or the user of the service may not write there.

**What to do:** Set another path (`saf.path`, `saf.dir`, `sparkplug.outbox`, `logger.outbox_dir` or `streams.outbox_dir`), or let the user of the service write the folder.

Fields: `agent` (string), `path` (string), `detail` (string).

### `saf.location_warning`

`warning`, since 1.0.0. The outbox of `agent` is in a poor place: `detail`

**Why:** The path is on a network share, or in memory.

**What to do:** Put the outbox on a local disk: `saf.path`, `saf.dir`, `sparkplug.outbox`, `logger.outbox_dir` or `streams.outbox_dir`.

Fields: `agent` (string), `path` (string), `detail` (string).

### `saf.open_failed`

`error`, since 1.0.0. The outbox of `agent` cannot be opened: `detail`

**Why:** The disk is full or cannot be written, or the file is locked. Up to `memory_max` messages are kept in memory; it is tried again.

**What to do:** Free disk space, or let the user of the service write the folder of `path`. A restart before that loses what is in memory.

Fields: `agent` (string), `path` (string), `detail` (string), `memory_max` (integer).

### `saf.write_failed`

`error`, since 1.0.0. The outbox of `agent` cannot be written: `detail`

**Why:** The disk is full, went away or is read-only. Up to `memory_max` messages are kept in memory; it is tried again.

**What to do:** Free disk space, or let the user of the service write the folder of `path`. A restart before that loses what is in memory.

Fields: `agent` (string), `path` (string), `detail` (string), `memory_max` (integer).

### `saf.memory_full`

`warning`, since 1.0.0. The outbox of `agent` cannot be used and memory is full: `dropped` messages were lost so far.

**Why:** The outbox file has failed for so long that `saf.memory_max_messages` was reached. The oldest message is dropped for each new one.

**What to do:** Repair the outbox first: the line `saf.write_failed` or `saf.open_failed` before it says what is wrong.

Fields: `agent` (string), `memory_max` (integer), `dropped` (integer).

### `saf.disk_low`

`warning`, since 1.0.0. The disk of the outbox of `agent` has `free_bytes` bytes left; at least `min_free_bytes` are to stay free.

**Why:** The disk is nearly full. When messages are queued, `dropped` counts those lost: the oldest with `saf.disk_policy: drop_oldest`, the new ones with `refuse`.

**What to do:** Free disk space, or move the outbox to a larger disk. `saf.min_free_bytes` sets how much is kept free.

Fields: `agent` (string), `free_bytes` (integer), `min_free_bytes` (integer); sometimes `path` (string), `policy` (string), `dropped` (integer), `queued` (integer).

### `saf_dropped_oldest`

`warning`, since 1.0.0. The outbox is full: the `dropped` oldest messages were deleted.

**Why:** More was queued than fits, usually because the broker or the server was away for a long time.

**What to do:** Bring the connection back. To bridge a longer outage raise the limit: `saf.max_bytes`, `sparkplug.outbox_max_bytes`, `logger.outbox_max_bytes`, or `delivery.max_bytes` of the stream.

Fields: `dropped` (integer), `max_bytes` (integer), `up_to_id` (integer), `queued` (integer).

### `saf_not_wal`

`warning`, since 1.0.0. The outbox `path` uses the journal mode `journal_mode` and not WAL.

**Why:** The file system does not support WAL, as on many network shares. The outbox works but is slower.

**What to do:** Put the outbox on a local disk (`saf.path` or `saf.dir`).

Fields: `path` (string), `journal_mode` (string).

### `saf.corrupt`

`error`, since 1.0.0. The outbox `path` was damaged; it was moved to `moved_to` and a new one begun.

**Why:** The disk failed, or the computer lost power at a bad moment. What was queued in it is not sent.

**What to do:** Check the disk. The old file is kept in `moved_to` in case somebody can read it; delete it when it is not needed.

Fields: `path` (string), `moved_to` (string), `detail` (string).

### `saf_reopened`

`info`, since 1.0.0. The outbox of `agent` has `messages` messages from before.

**Why:** They were not sent when the engine stopped. They are sent now.

Fields: `agent` (string), `path` (string), `messages` (integer), `bytes` (integer).

### `saf.adopted`

`info`, since 1.0.0. The Sparkplug outbox was moved from `from` to `to`.

**Why:** An earlier version kept it in another place.

Fields: `from` (string), `to` (string).

### `saf.recovered`

`info`, since 1.0.0. The outbox of `agent` works again; `flushed` messages from memory are in it.

**Why:** The file could be opened again after `down_s` s.

Fields: `agent` (string), `path` (string), `flushed` (integer), `queued` (integer), `down_s` (number).

### `saf.disk_ok`

`info`, since 1.0.0. The disk of the outbox of `agent` has enough space again.

**Why:** Space was freed.

Fields: `agent` (string); sometimes `free_bytes` (integer).

### `saf.paused`

`info`, since 1.0.0. The outbox of `agent` was paused; `queued` messages wait.

**Why:** Somebody paused it in the web UI or over the API. New messages are still queued.

**What to do:** Resume it on the same page; a restart does it too.

Fields: `agent` (string), `queued` (integer).

### `saf.resumed`

`info`, since 1.0.0. The outbox of `agent` sends again; `queued` messages wait.

**Why:** Somebody resumed it.

Fields: `agent` (string), `queued` (integer).

### `saf.purged`

`info`, since 1.0.0. All `purged` waiting messages of the outbox of `agent` were deleted.

**Why:** Somebody emptied it in the web UI or over the API. The audit log says who.

Fields: `agent` (string), `purged` (integer).

## The lock on the outbox

### `outbox.shared`

`warning`, since 2.0.1. Another engine uses the outbox `path`.

**Why:** Two engines run on this computer with the same `saf.path`. Both would send its messages.

**What to do:** Stop one of them, or give each its own `saf.path`.

Fields: `path` (string), `detail` (string).

### `outbox.not_locked`

`warning`, since 2.0.1. The lock file `path` could not be made: `error`

**Why:** The folder cannot be written. A second engine on the same outbox would not be noticed.

**What to do:** Let the user of the service write the folder of `saf.path`.

Fields: `path` (string), `error` (string).

## Sparkplug B

### `sparkplug_start_failed`

`error`, since 1.0.0. Sparkplug B was not started: `error`

**Why:** A setting under `sparkplug` or `mqtt` cannot be used, for example an id with a character that is not allowed.

**What to do:** Correct what `error` names on the page Settings, then reload.

Fields: `error` (string).

### `sparkplug.connect_failed`

`warning`, since 1.0.0. Sparkplug B cannot connect to the broker: `error`

**Why:** The broker is not reachable or refuses the login. It is tried again after `retry_s` s.

**What to do:** Check `mqtt.host`, `mqtt.port`, `mqtt.tls`, `mqtt.username` and the variable named in `mqtt.password_env`.

Fields: `agent` (string), `error` (string), `retry_s` (number).

### `sparkplug.session_lost`

`warning`, since 1.0.0. The Sparkplug B session was lost: `error`

**Why:** The broker or the network was interrupted, or another client uses the same client id.

**What to do:** Check the broker and the network. Give each engine its own `sparkplug.client_id` and `sparkplug.edge_node_id`.

Fields: `agent` (string), `error` (string).

### `sparkplug.birth_failed`

`warning`, since 1.0.0. The Sparkplug B births could not be sent: `error`

**Why:** The connection ended while they were sent, or the broker did not take them.

**What to do:** Usually nothing: a new session sends them again. If it stays, check the limit of the broker for the size of a message.

Fields: `agent` (string), `error` (string).

### `sparkplug.state_invalid`

`warning`, since 1.0.0. The state message on `topic` cannot be read.

**Why:** The primary host sends a STATE that is not the JSON of Sparkplug 3.0.

**What to do:** Set the host to Sparkplug 3.0, or clear `sparkplug.primary_host_id` to send without waiting for it.

Fields: `agent` (string), `topic` (string).

### `sparkplug.command_rejected`

`warning`, since 1.0.0. A host tried to set `metric` over Sparkplug B; it was refused.

**Why:** OpenTag takes no writes over Sparkplug B. The one command it accepts is Rebirth with the value true.

**What to do:** Remove the write from the host. Values are written on the page Writes, if that is switched on.

Fields: `agent` (string), `topic` (string), `metric` (string), `detail` (string).

### `sparkplug.command_invalid`

`warning`, since 1.0.0. A command on `topic` cannot be read: `error`

**Why:** Something that is not Sparkplug B publishes on the topic of commands.

**What to do:** Find the client that publishes there and correct it, or let the broker allow it for the SCADA host only.

Fields: `agent` (string), `topic` (string), `error` (string).

### `sparkplug.incoming_dropped`

`warning`, since 2.0.1. `dropped` messages from the broker were dropped.

**Why:** Commands and state messages came faster than they were handled.

**What to do:** Find the client that publishes so much on the command topics of this node, and stop it.

Fields: `dropped` (integer).

### `sparkplug.session_started`

`info`, since 1.0.0. Sparkplug B is connected to the broker (session `bd_seq`).

**Why:** The first connection, or a new one after an interruption.

Fields: `agent` (string), `bd_seq` (integer), `client_id` (string).

### `sparkplug.born`

`info`, since 1.0.0. The births of the node and `devices` devices were sent.

**Why:** A new session, a rebirth that a host asked for, or the primary host came online.

Fields: `agent` (string), `bd_seq` (integer), `devices` (integer).

### `sparkplug.rebirth`

`info`, since 1.0.0. A host asked for new births.

**Why:** A SCADA host sent Rebirth, usually because it had just started or missed a message.

Fields: `agent` (string).

### `sparkplug.host_offline`

`info`, since 1.0.0. The primary host `host` is offline; values are kept until it is back.

**Why:** The host named in `sparkplug.primary_host_id` said that it is offline.

**What to do:** If it should be online, look at that host and at the spelling of `sparkplug.primary_host_id`.

Fields: `agent` (string), `host` (string).

## The OPC UA server

### `opcua_server_start_failed`

`error`, since 1.0.0. The OPC UA server `endpoint` was not started: `error`

**Why:** A setting under `opcua_server`, a certificate or a user is not usable.

**What to do:** Correct what `error` names on the page Settings, then reload. The page OPC UA Server shows it too.

Fields: `endpoint` (string), `error` (string).

### `opcua_server.tag_skipped`

`warning`, since 1.0.0. The tag `tag` of `device` is not on the OPC UA server: `error`

**Why:** Its name is used twice, for example as a tag and as a tag group.

**What to do:** Rename the tag or the group on the page Project, then reload.

Fields: `device` (string), `tag` (string), `error` (string).

### `opcua_server.login_refused`

`warning`, since 1.0.0. An OPC UA client could not sign in (`identity`, `user`).

**Why:** A wrong user name or password, a certificate that no user has, or an anonymous client while `opcua_server.anonymous` is off.

**What to do:** Correct the login of the client, or the users of the server (`opcua_server.users`, `username_env`, `password_env`, `x509_users`). If nobody of yours tried, close the port to that computer.

Fields: `identity` (string), `user` (string), `endpoint` (string).

### `opcua_server.rejected_certificates_pruned`

`warning`, since 1.0.0. `removed` old refused certificates were deleted; `keep` are kept.

**Why:** Many clients with unknown certificates tried to connect, or one that makes a new certificate each time.

**What to do:** Trust the clients that belong here on the page OPC UA Server. Find and stop the one that goes on trying.

Fields: `removed` (integer), `keep` (integer).

### `opcua_server.write_abandoned`

`warning`, since 3.2.0. The client of `user` did not wait for the answer to a write: of `asked` values `begun` were begun, and the rest was not sent.

**Why:** The time that the client gives a request was over, or its connection broke, while a PLC took its time.

**What to do:** See the audit log for what became of each value that was begun. Give the client a longer request timeout, or let it write fewer values at once.

Fields: `user` (string), `begun` (integer), `asked` (integer).

### `opcua_server.write_failed`

`error`, since 3.2.0. A write of an OPC UA client ended with an error in opentag: `error`

**Why:** A defect of opentag.

**What to do:** See the audit log for whether the value was sent, and report the event.

Fields: `error` (string).

### `opcua_server.x509_user_unreadable`

`warning`, since 2.0.1. The user certificate `file` cannot be read; its user cannot sign in.

**Why:** The file is not a certificate, or the user of the service may not read it.

**What to do:** Put a valid certificate (DER) in its place or delete the file, then reload.

Fields: `file` (string).

### `opcua_server.dynamic_tag_refused`

`warning`, since 2.0.1. A client asked for `address` of `device` as a dynamic tag and was refused.

**Why:** `reason` or `detail` says why: `anonymous` (the client did not sign in), `invalid` (the driver cannot read the address), `cap` (too many already), `off` (the device allows none).

**What to do:** anonymous: let the client sign in, or switch `opcua_server.dynamic_tags_anonymous` on. invalid: correct the address in the client. cap: raise `dynamic_tags.max` of the device. off: tick **Dynamic tags (OPC UA)** in Edit device.

Fields: `device` (string), `address` (string), `user` (string), `session` (integer); sometimes `detail` (string).

### `opcua_server.dynamic_tag_cap_reached`

`warning`, since 2.0.1. `device` has its `max` dynamic tags; more are refused.

**Why:** Clients ask for more addresses than `dynamic_tags.max` allows.

**What to do:** Raise `dynamic_tags.max` of the device, or make the addresses tags of the project.

Fields: `device` (string), `max` (integer).

### `opcua_server.alarm_rows_lagged`

`warning`, since 2.0.1. `missed` alarm changes were not sent to OPC UA clients one by one.

**Why:** Many alarms changed at once. The clients get the present state of all alarms instead.

**What to do:** Nothing, if it is rare. If it is not, look for alarms that come and go all the time and give them a `deadband` or `on_delay_ms`.

Fields: `missed` (integer).

### `opcua_server.condition_refresh_abandoned`

`warning`, since 2.0.1. A client asked for all alarms and did not take them within a minute.

**Why:** The client is too slow, or its connection has ended.

**What to do:** Let the client ask again (ConditionRefresh), and look at its network and at the queue size of its event subscription.

Fields: `subscription` (integer).

### `opcua: address space`

`info`, since 1.0.0. The OPC UA server `endpoint` has made its nodes (namespace `namespace`).

**Why:** The server started, or a reload changed what it serves.

Fields: `namespace` (integer), `endpoint` (string).

### `opcua_server.service_level`

`info`, since 2.0.1. The OPC UA server now shows the service level `service_level`.

**Why:** The role of this node in its pair has changed: 200 active, 100 standby, 0 isolated.

Fields: `service_level` (integer).

### `opcua_server.trusted_certs_dir`

`info`, since 1.0.0. The trusted certificates of `dir` were taken over; `changed` changed.

**Why:** The OPC UA server started with `opcua_server.trusted_certs_dir`.

Fields: `dir` (string), `changed` (integer).

### `opcua_server.trusted_certs_dir_synced`

`info`, since 1.0.0. `changed` trusted certificates were added or removed.

**Why:** The files in `opcua_server.trusted_certs_dir` have changed.

Fields: `changed` (integer).

### `opcua_server.trusted_certificates_renamed`

`info`, since 1.0.0. `renamed` trusted certificates got the file name the server looks for.

**Why:** Somebody copied certificates into the folder `trusted`.

Fields: `renamed` (integer).

### `opcua_server.x509_users`

`info`, since 2.0.1. `users` certificates can sign in as users.

**Why:** The OPC UA server started with `opcua_server.x509_users`.

Fields: `users` (integer).

### `opcua_server.dynamic_tag_added`

`info`, since 2.0.1. The dynamic tag `address` of `device` was made for the client `user`.

**Why:** An OPC UA client asked for an address that is no tag of the project, and `dynamic_tags` of the device allows it.

Fields: `device` (string), `address` (string), `dtype` (string), `user` (string), `session` (integer).

### `opcua_server.dynamic_tag_removed`

`info`, since 2.0.1. The dynamic tag `key` of `device` was removed.

**Why:** No client has used it for `dynamic_tags.idle_s`.

Fields: `device` (string), `key` (string), `reason` (string).

## What the Modbus TCP, IEC 104 and DNP3 servers have in common

### `<kind>_server_start_failed`

`error`, since 2.0.1. `<kind>` is `dnp3`, `iec104`, `modbus`. The `kind` server cannot start on `bind`: `error`

**Why:** A setting of the server cannot be used, most often its map or its address.

**What to do:** Correct what `error` names under `<kind>_server` on the page Settings, then reload. The page North servers shows it too.

Fields: `bind` (string), `error` (string).

### `<kind>_server_accept_failed`

`error`, since 2.0.1. `<kind>` is `dnp3`, `iec104`, `modbus`. The `kind` server could not accept a connection: `error`

**Why:** Usually the process has no file descriptors left. It goes on after a moment.

**What to do:** Raise the limit of open files of the service (`LimitNOFILE` in the systemd unit) and look for a client that opens many connections.

Fields: `error` (string).

### `<kind>_server_too_many_connections`

`warning`, since 2.0.1. `<kind>` is `dnp3`, `iec104`, `modbus`. The `kind` server turned `peer` away: `max` clients are connected.

**Why:** The limit `max_connections` is reached, often by a client that connects again without closing.

**What to do:** Close unused clients, or raise `<kind>_server.max_connections`.

Fields: `peer` (string), `max` (integer).

### `<kind>_server_tag_not_in_project`

`warning`, since 2.0.1. `<kind>` is `dnp3`, `iec104`, `modbus`. The map of the `kind` server names the tag `tag`, which is not in the project.

**Why:** The tag, its device or its channel was renamed, deleted or disabled.

**What to do:** Correct the entry in `<kind>_server.map`, or enable the device, then reload.

Fields: `tag` (string).

## The Modbus TCP server

### `modbus_server_started`

`info`, since 2.0.1. The Modbus TCP server listens on `bind` with `mapped` points.

**Why:** The engine started, or a reload changed the server or the devices.

**What to do:** When `skipped` is not 0, some tags of the map are not in the project: see the page North servers.

Fields: `bind` (string), `mapped` (integer), `skipped` (integer).

### `modbus_server_stopped`

`info`, since 2.0.1. The Modbus TCP server has stopped after `requests` requests.

**Why:** The engine stops, or a reload changed the server.

Fields: `connections` (integer), `requests` (integer), `exceptions` (integer).

## The IEC 60870-5-104 server

### `iec104_server.tls_refused`

`warning`, since 3.1.0. The IEC 104 server refused a TLS connection of `peer`: `error`

**Why:** The client showed no certificate or one that `iec104_server.tls.ca_file` did not sign, speaks no TLS, or does not trust the certificate of the server.

**What to do:** Compare the certificates and authorities of both sides, and their clocks. If you do not know the address in `peer`, find out who it is.

Fields: `peer` (string), `error` (string).

### `iec104_server_connection_lagged`

`warning`, since 2.0.1. Changes for the IEC 104 client `peer` were lost.

**Why:** The client or its network takes them more slowly than they come.

**What to do:** Look at the network to the client. A general interrogation brings all values again.

Fields: `peer` (string), `batches` (integer).

### `iec104_server_link_error`

`warning`, since 2.0.1. The connection to the IEC 104 client `peer` was ended: `error`

**Why:** The client broke a rule of the protocol, did not answer in time, or does not take what is sent.

**What to do:** Set the same `k`, `w` and `t1_s` to `t3_s` in the client and under `iec104_server`, and check the network.

Fields: `peer` (string), `error` (string).

### `iec104_server_command_refused`

`warning`, since 2.0.1. The IEC 104 client `peer` sent the command `name` for station `ca`; it was refused.

**Why:** The server is read-only. It carries out no command, set point or clock synchronisation.

**What to do:** Switch commands and clock synchronisation off for this station in the client. If you do not know the address in `peer`, find out who it is.

Fields: `peer` (string), `type_id` (integer), `name` (string), `ca` (integer), `cause` (integer).

### `iec104_server_unknown_type`

`warning`, since 2.0.1. The IEC 104 client `peer` asked for the type `type_id`, which the server does not know.

**Why:** The client uses a part of the protocol that OpenTag does not have.

**What to do:** Switch this request off in the client.

Fields: `peer` (string), `type_id` (integer), `ca` (integer).

### `iec104_server_events_dropped`

`warning`, since 2.0.1. `dropped` events for the IEC 104 client `peer` were lost.

**Why:** The client takes events more slowly than values change, or data transfer is not started, and the queue is full.

**What to do:** Raise `iec104_server.event_queue`, or let the values change less often with a deadband.

Fields: `peer` (string), `dropped` (integer).

### `iec104_server_started`

`info`, since 2.0.1. The IEC 104 server listens on `bind` with `mapped` points.

**Why:** The engine started, or a reload changed the server or the devices.

**What to do:** When `skipped` is not 0, some tags of the map are not in the project: see the page North servers.

Fields: `bind` (string), `mapped` (integer), `skipped` (integer), `stations` (integer).

### `iec104_server_stopped`

`info`, since 2.0.1. The IEC 104 server has stopped after `connections` connections.

**Why:** The engine stops, or a reload changed the server.

Fields: `connections` (integer), `interrogations` (integer), `commands_refused` (integer), `spontaneous` (integer), `events_dropped` (integer).

### `iec104_server_disconnected`

`info`, since 2.0.1. The IEC 104 client `peer` is gone: `reason`

**Why:** The client closed the connection, or the server ended it for the reason given.

Fields: `peer` (string), `reason` (string).

### `iec104_server_data_transfer`

`info`, since 2.0.1. The IEC 104 client `peer` switched data transfer on or off.

**Why:** The client sent STARTDT (`started` is true) or STOPDT, or another connection of its redundancy group was started.

Fields: `peer` (string), `started` (boolean).

### `iec104_server.switchover`

`info`, since 3.1.0. The clients of the redundancy group `group` now take the data over `peer` instead of `previous`.

**Why:** The control centre started data transfer on another of its connections, by hand or because the one before failed.

Fields: `group` (string), `peer` (string), `previous` (string).

## The DNP3 outstation

### `dnp3_server_request_refused`

`warning`, since 2.0.1. The DNP3 master `peer` asked for `function`; it was refused.

**Why:** The outstation is read-only: it carries out no control, write or restart.

**What to do:** Switch the function off for this outstation in the master. If you do not know the address in `peer`, find out who it is.

Fields: `peer` (string), `function` (string), `code` (integer), `read_only` (boolean).

### `dnp3_server_started`

`info`, since 2.0.1. The DNP3 outstation `outstation` listens on `bind` with `mapped` points.

**Why:** The engine started, or a reload changed the server or the devices.

**What to do:** When `skipped` is not 0, some tags of the map are not in the project: see the page North servers.

Fields: `bind` (string), `mapped` (integer), `skipped` (integer), `outstation` (integer).

### `dnp3_server_stopped`

`info`, since 2.0.1. The DNP3 outstation has stopped after `requests` requests.

**Why:** The engine stops, or a reload changed the server.

Fields: `connections` (integer), `requests` (integer), `refused_requests` (integer), `events_dropped` (integer).

## Alarms

### `alarm.activated`

`warning`, since 1.0.0. The alarm `alarm` is active on `tag`.

**Why:** The value of the tag met the condition of the alarm. This is a message of the plant and no fault of the engine.

**What to do:** Look at the tag and the limits of the alarm on the page Alarms & Events, do what the plant needs, then acknowledge it.

Fields: `alarm` (string), `device` (string), `tag` (string), `state` (string), `alarm_severity` (integer), `occurrence` (integer); sometimes `who` (string).

### `alarm.store_failed`

`error`, since 1.0.0. This node has no alarms: `error`

**Why:** The alarm file cannot be opened: the disk is full, or the user of the service may not write there.

**What to do:** Set `alarms.path` to a file that can be written, or let the user of the service write the folder, then restart.

Fields: `error` (string).

### `alarm.persist_failed`

`error`, since 1.0.0. `changes` alarm changes could not be saved: `error`

**Why:** The disk of the alarm file is full or cannot be written. The changes are held in memory; they are not in the history and are not published.

**What to do:** Free disk space, or let the user of the service write the file of `alarms.path` (next to `saf.path` when it is not set).

Fields: `error` (string), `changes` (integer).

### `alarm.publish_failed`

`warning` or `error`, since 1.0.0. Alarms could not be handed to MQTT: `error`

**Why:** The alarm file cannot be read or written, or the outbox did not take the message. It is tried again.

**What to do:** Look at the `saf.*` lines near it, and at the free space of the disk of `saf.path` and `alarms.path`.

Fields: `error` (string); sometimes `alarm` (string), `device` (string).

### `alarm.cleared`

`info`, since 1.0.0. The alarm `alarm` on `tag` has cleared.

**Why:** The condition of the alarm no longer holds.

Fields: `alarm` (string), `device` (string), `tag` (string), `state` (string), `alarm_severity` (integer), `occurrence` (integer); sometimes `who` (string).

### `alarm.acknowledged`

`info`, since 1.0.0. The alarm `alarm` was acknowledged.

**Why:** Somebody acknowledged it; `who` says who.

Fields: `alarm` (string), `device` (string), `tag` (string), `state` (string), `alarm_severity` (integer), `occurrence` (integer); sometimes `who` (string).

### `alarm.acknowledged_all`

`info`, since 1.0.0. `who` acknowledged `count` alarms at once.

**Why:** Somebody acknowledged several alarms with one click or one request.

Fields: `count` (integer), `who` (string).

### `alarm.removed`

`info`, since 1.0.0. The alarm `alarm` no longer exists.

**Why:** It was deleted from the project while it was active or not acknowledged.

Fields: `alarm` (string), `device` (string), `tag` (string), `state` (string), `alarm_severity` (integer), `occurrence` (integer); sometimes `who` (string).

### `alarm.disabled`

`info`, since 1.0.0. The alarm `alarm` was disabled.

**Why:** It was switched off in the project while it was active or not acknowledged.

Fields: `alarm` (string), `device` (string), `tag` (string), `state` (string), `alarm_severity` (integer), `occurrence` (integer); sometimes `who` (string).

### `alarm.store_opened`

`info`, since 1.0.0. The alarm file `path` is open; `standing` alarms stand.

**Why:** The engine started.

Fields: `path` (string), `standing` (integer).

## The data logger

### `logger.disconnected`

`warning`, since 1.0.0. The data logger cannot write to `destination`: `error`

**Why:** The database or folder is not reachable, refuses the login, or lacks the table. Records wait in the outbox.

**What to do:** Correct the destination under `logger.destinations` (`opentag-engine config set`), or the database itself, by what `error` says.

Fields: `destination` (string), `error` (string).

### `logger.config_failed`

`error`, since 1.0.0. The log group `group` does not run: `error`

**Why:** A setting of the group cannot be used, for example a destination that this node does not have.

**What to do:** Correct the group on the page Data Logger, or add the destination under `logger.destinations`, then reload.

Fields: `group` (string), `error` (string).

### `logger.outbox_failed`

`error`, since 1.0.0. The outbox of the destination `destination` failed: `error`

**Why:** Its file cannot be read or written, usually because the disk is full. Records can be lost while this lasts.

**What to do:** Free disk space, or let the user of the service write the folder of `logger.outbox_dir`.

Fields: `destination` (string), `error` (string); sometimes `group` (string).

### `logger.rows_rejected`

`warning`, since 1.0.0. `destination` refused a record for good: `error`

**Why:** The database does not accept the values: a wrong column type, a text that is too long, a missing column. The record is in `file` and the next ones go on.

**What to do:** Correct the table or the columns of the log group. The refused records stay in the file, to be put in by hand if they are needed.

Fields: `destination` (string), `error` (string), `file` (string).

### `logger.reject_file_failed`

`error`, since 1.0.0. A record that `destination` refused could not be kept: `error`

**Why:** The file `<destination>.rejected.jsonl` in the outbox folder cannot be written. That record is lost.

**What to do:** Free disk space, or let the user of the service write the folder of `logger.outbox_dir`.

Fields: `destination` (string), `error` (string).

### `logger.prune_failed`

`warning`, since 2.0.1. The old CSV file `file` could not be checked or deleted: `error`

**Why:** The file is open in another program, or the user of the service may not delete it. It is tried again in an hour.

**What to do:** Close the program that has the file, or let the user of the service delete in that folder.

Fields: `file` (string), `error` (string).

### `logger.prune_unreadable`

`warning`, since 2.0.1. `file` is kept, although `retain_days` may be over.

**Why:** The last row of the file has no time that can be read, so nobody can say how old it is.

**What to do:** Look into the file. Delete it by hand if it is not needed.

Fields: `file` (string).

### `logger.prune_skipped`

`warning`, since 2.0.1. No old records were deleted: the clock of the computer is off by `drift_s` s.

**Why:** The clock jumped by more than `logger.prune_step_limit_s` (`limit_s` s). With a wrong clock, records that are still needed could be deleted.

**What to do:** Set the clock right and keep it right (NTP). If the new time is the right one, restart the engine, or wait: after a day it is accepted.

Fields: `drift_s` (integer), `held_s` (integer), `limit_s` (integer).

### `logger.prune_clock_accepted`

`warning`, since 2.0.1. The clock was off by `drift_s` s for `hold_s` s and is taken as right now; old records are deleted again.

**Why:** The clock jumped and stayed at the new time.

**What to do:** Check that the clock of the computer is right. If it is not, correct it at once: records are deleted by it.

Fields: `drift_s` (integer), `hold_s` (integer).

### `logger.connected`

`info`, since 1.0.0. The data logger writes to `destination`; `queued` records were waiting.

**Why:** The first write, or the first one after an interruption.

Fields: `destination` (string), `queued` (integer).

### `logger.rotated`

`info`, since 1.0.0. The CSV file `file` is finished; a new one is begun.

**Why:** The time or the size at which the destination starts a new file was reached.

Fields: `file` (string).

### `logger.pruned`

`info`, since 2.0.1. Old records of `table` were deleted (older than `days` days).

**Why:** The log group has `retain_days`. `rows` counts database rows, `files` CSV files.

Fields: `table` (string), `days` (integer); sometimes `files` (integer), `rows` (integer).

## Derived tags

### `derived.build_failed`

`warning`, since 1.0.0. The derived tag `derived` does not run: `error`

**Why:** Its expression, script or inputs have a fault, or an input is no tag of the project.

**What to do:** Correct it on the page Project under Derived Tags, then reload.

Fields: `derived` (string), `error` (string).

### `derived.eval_failed`

`warning`, since 1.0.0. The derived tag `derived` could not be computed: `error`

**Why:** The expression or script failed with the present values, for example a division by zero or an input without a value.

**What to do:** Correct the expression or script, or see why an input has no good value.

Fields: `derived` (string), `error` (string).

### `derived.total_dropped`

`warning`, since 2.0.1. The total of `derived` starts at 0 again.

**Why:** The rate input or its unit was changed, so the old total counted something else.

**What to do:** If the old total should go on, set it with a reset of the total to that value.

Fields: `derived` (string), `was` (string), `now` (string).

### `derived.state_unreadable`

`error`, since 2.0.1. The totals in `file` cannot be read and start at 0: `error`

**Why:** The user of the service may not read the file, or the disk failed.

**What to do:** Stop the engine before it saves new totals, let the user of the service read the file of `derived.state_file`, and start it again.

Fields: `file` (string), `error` (string).

### `derived.state_partly_unreadable`

`warning`, since 2.0.1. Some totals in `file` cannot be read and start at 0: `problem`

**Why:** The file was changed by hand or by another version.

**What to do:** Put a good copy from a backup in its place while the engine is stopped, or set the totals by hand with a reset of each.

Fields: `file` (string), `problem` (string).

### `derived.state_corrupt`

`error`, since 2.0.1. The file of the totals `file` is damaged; all totals start at 0: `detail`

**Why:** The disk failed, or the file was changed by hand. When `moved` is true it was kept as `<file>.corrupt`.

**What to do:** Put a good copy from a backup in its place while the engine is stopped, or set the totals by hand with a reset of each.

Fields: `file` (string), `detail` (string), `moved` (boolean).

### `derived.state_write_failed`

`error`, since 2.0.1. The totals cannot be saved to `file`: `error`

**Why:** The disk is full or cannot be written. The totals go on in memory; a restart would lose what was added.

**What to do:** Free disk space, or let the user of the service write the folder of `derived.state_file`.

Fields: `file` (string), `error` (string).

### `derived.windows_unusable`

`warning`, since 3.1.0. Time windows start empty: `problem`

**Why:** The file is damaged or may not be read, or the clock of the computer is behind the time in it.

**What to do:** The windows fill again by themselves. If the clock was wrong, set up time synchronisation that is done before the service starts; otherwise look at the disk and the rights of the file.

Fields: `file` (string), `problem` (string).

### `derived.windows_write_failed`

`error`, since 3.1.0. The samples of the time windows cannot be saved to `file`: `error`

**Why:** The disk is full or cannot be written. The windows go on in memory; after a restart they would start empty.

**What to do:** Free disk space, or let the user of the service write the folder of `derived.state_file`.

Fields: `file` (string), `error` (string).

### `derived.total_reset`

`info`, since 2.0.1. The total of `derived` was set from `previous` to `value`.

**Why:** Somebody reset it. The audit log says who.

Fields: `derived` (string), `previous` (number), `value` (number), `saved` (boolean).

### `derived.state_restored`

`info`, since 2.0.1. `restored` totals were read from `file`.

**Why:** The engine started.

Fields: `file` (string), `restored` (integer).

### `derived.windows_restored`

`info`, since 3.1.0. `restored` time windows go on with the samples in `file`; no samples were taken for `off_s` s.

**Why:** The engine started, and the project has windows that are kept across a restart.

Fields: `file` (string), `restored` (integer), `off_s` (integer).

## Output streams

### `stream.not_running`

`warning`, since 1.0.0. The stream `stream` does not run: `error`

**Why:** A setting, template or script of the stream has a fault, or its connection does not exist on this node.

**What to do:** Correct the stream on the page Streams, or add the connection on the page Connections, then reload.

Fields: `stream` (string), `error` (string).

### `stream.faulted`

`warning`, since 1.0.0. The stream `stream` has a fault (`state`): `detail`

**Why:** It cannot run, or its connection is down. Messages of a durable stream wait in the outbox.

**What to do:** See `detail` and the page Streams: correct the stream or its connection.

Fields: `stream` (string), `state` (string), `detail` (string).

### `stream.connection_down`

`warning`, since 1.0.0. The connection `connection` does not work: `error`

**Why:** The other side is not reachable, refuses the login, or answers that it cannot take messages. They wait in the outbox.

**What to do:** Correct the connection on the page Connections and use its test, or repair the other side.

Fields: `connection` (string), `error` (string).

### `stream.dead_letter`

`warning`, since 1.0.0. A message of the stream `stream` can never be delivered and was set aside: `detail`

**Why:** The other side refused this message for good, it is too large, or its topic is not valid. The stream goes on.

**What to do:** Read the dead letters with `GET /api/v1/streams/<id>/dead` and correct the shape, topic or table of the stream. `DELETE` on the same address empties the list.

Fields: `stream` (string), `detail` (string); sometimes `target` (string), `topic` (string).

### `stream.dead_letter_not_kept`

`warning`, since 1.0.0. A dead letter of the stream `stream` could not be kept: `error`

**Why:** `dead.sqlite` in the folder of `streams.outbox_dir` cannot be written. The message is lost.

**What to do:** Free disk space, or let the user of the service write the folder of `streams.outbox_dir`.

Fields: `stream` (string), `error` (string).

### `stream.dead_letters_in_memory`

`warning`, since 1.0.0. Dead letters are kept in memory only: `error`

**Why:** The file `path` cannot be opened. A restart loses the dead letters.

**What to do:** Let the user of the service write the folder of `streams.outbox_dir`, then restart.

Fields: `path` (string), `error` (string).

### `stream.message_refused`

`warning`, since 1.0.0. The outbox did not take a message of the stream `stream`: `error`

**Why:** The outbox is full (`delivery.max_bytes`) or its disk is. The message is lost.

**What to do:** Bring the connection of the stream back, raise `delivery.max_bytes`, or free disk space.

Fields: `stream` (string), `error` (string).

### `stream.outbox_failed`

`warning`, since 1.0.0. Sent messages could not be removed from the outbox of `connection`: `error`

**Why:** The outbox file cannot be written. The messages are sent again later, so the other side can get them twice.

**What to do:** Free disk space, or let the user of the service write the folder of `streams.outbox_dir`.

Fields: `connection` (string), `error` (string).

### `stream.outbox_row_unreadable`

`warning`, since 1.0.0. A message in the outbox of `connection` cannot be read and was deleted.

**Why:** It was written by another version or is damaged.

**What to do:** Nothing for a single line. If there are many, check the disk of `streams.outbox_dir`.

Fields: `connection` (string), `id` (integer).

### `stream.no_system_roots`

`warning`, since 1.0.0. The certificates of the operating system cannot be read: `errors`

**Why:** The computer has no list of trusted certificate authorities, as in a very small container. HTTPS connections fail.

**What to do:** Install the package `ca-certificates`, or name a `ca_file` in the connection.

Fields: `errors` (string).

### `stream.field_tag_unknown`

`warning`, since 2.0.1. The stream `stream` names the tag `tag`, which it does not have.

**Why:** The tag was renamed or deleted, or the selection of the stream leaves it out. Its fields are empty in every row.

**What to do:** Correct the field or the selection of the stream on the page Streams, then reload.

Fields: `stream` (string), `tag` (string).

### `stream.field_misfit`

`warning`, since 2.0.1. A value does not fit its field in the stream `stream`: `error`

**Why:** The type of the field is not that of the value, for example a text in a number field.

**What to do:** Change the type of the field in the shape of the stream, or choose another tag.

Fields: `stream` (string), `error` (string).

### `stream.shape_failed`

`warning`, since 1.0.0. A message of the stream `stream` could not be made: `error`

**Why:** The template, jq program or script failed with the present values. The message is left out.

**What to do:** Correct the shape on the page Streams; its preview shows the result.

Fields: `stream` (string), `error` (string).

### `stream.script_log`

`info` or `warning` or `error`, since 2.0.1. The script of the stream `stream` says: `script`

**Why:** The script called `log`. The level is the one that the script chose.

**What to do:** Ask whoever wrote the script; the text is theirs.

Fields: `stream` (string), `script` (string).

### `stream.state_unreadable`

`error`, since 2.0.1. The state of the script of `stream` cannot be read and starts empty: `error`

**Why:** The user of the service may not read `file`, or the disk failed.

**What to do:** Let the user of the service read and write the file, then restart.

Fields: `stream` (string), `file` (string), `error` (string).

### `stream.state_corrupt`

`error`, since 2.0.1. The state of the script of `stream` is damaged and starts empty: `detail`

**Why:** The disk failed, or `file` was changed by hand. When `moved` is true it was kept as `<file>.corrupt`.

**What to do:** Nothing, if the script can start afresh. Otherwise stop the engine and put a good copy in its place.

Fields: `stream` (string), `file` (string), `detail` (string), `moved` (boolean).

### `stream.state_too_large`

`warning`, since 2.0.1. The state of the script of `stream` is too large to be saved (`bytes` bytes).

**Why:** The script collects more than it may keep. A restart loses the state.

**What to do:** Change the script so that it deletes what it no longer needs from its state.

Fields: `stream` (string), `bytes` (integer).

### `stream.state_write_failed`

`warning`, since 2.0.1. The state of the script of `stream` cannot be saved: `error`

**Why:** The disk is full, or `file` cannot be written.

**What to do:** Free disk space, or let the user of the service write the folder of the file.

Fields: `stream` (string), `file` (string), `error` (string).

### `stream.recovered`

`info`, since 1.0.0. The stream `stream` works again.

**Why:** The fault of the line `stream.faulted` is gone.

Fields: `stream` (string), `state` (string).

### `stream.connection_up`

`info`, since 1.0.0. The connection `connection` works.

**Why:** The first message was accepted, or the first one after an interruption.

Fields: `connection` (string).

### `stream.state_restored`

`info`, since 2.0.1. The state of the script of `stream` was read from `file`.

**Why:** The engine started, or the project was loaded again.

Fields: `stream` (string), `file` (string), `bytes` (integer).

### `stream.state_removed`

`info`, since 2.0.1. The saved state of the script of `stream` was deleted.

**Why:** The stream was deleted or no longer keeps its state.

Fields: `stream` (string).

## The system tags

### `system_tags_failed`

`warning`, since 1.0.0. Some system tags could not be computed: `error`

**Why:** A fault in the program. The other system tags go on; `part` or `device` says which are missing.

**What to do:** Report it with this line and the lines before it.

Fields: `error` (string); sometimes `part` (string), `device` (string).

## A redundant pair of nodes

### `pair.no_witness: a cut between the nodes can leave both of them polling until it heals`

`warning`, since 2.0.1. The pair `pair` runs without a witness.

**Why:** `redundancy.witness.kind` is `none` and `i_accept_split_brain` is on. When the nodes do not hear each other, both poll.

**What to do:** Run `opentag-engine witness` on a third computer and set `redundancy.witness` to `host` on both nodes.

Fields: `pair` (string).

### `pair.bad_mac`

`warning`, since 2.0.1. A heartbeat from `from` has a wrong signature and was dropped.

**Why:** The two nodes have different secrets, or something else sends to this port.

**What to do:** Give both nodes and the witness the same secret (the variable named in `redundancy.secret_env`). If the address in `from` is none of them, let the firewall allow only the pair.

Fields: `from` (string).

### `pair.version_mismatch`

`warning`, since 2.0.1. The other node speaks the version `version` of the pair protocol, which this one does not.

**Why:** The two nodes run different versions of OpenTag.

**What to do:** Install the same version of OpenTag on both nodes.

Fields: `version` (integer).

### `pair.send_failed`

`warning`, since 2.0.1. No heartbeat could be sent to `peer`: `error`

**Why:** The network is down, or the name of the other node is not known.

**What to do:** Check the network of this computer and `redundancy.peer`.

Fields: `peer` (string), `error` (string).

### `pair.receive_failed`

`warning`, since 2.0.1. No heartbeat could be received: `error`

**Why:** The network of this computer failed for a moment, or, on Windows, the other node is not running.

**What to do:** Check that the other node runs and that the network is up.

Fields: `error` (string).

### `pair.witness_unreachable`

`warning`, since 2.0.1. The witness does not answer: `why`

**Why:** The witness is not running, or the network to it is cut. While both nodes hear each other, the active one goes on.

**What to do:** Start `opentag-engine witness` (or the broker, with `kind: mqtt`) and check `redundancy.witness`. Without it no node can take over safely.

Fields: `why` (string).

### `pair.accept_failed`

`warning`, since 2.0.1. The other node could not connect to copy the project: `error`

**Why:** Usually the process has no file descriptors left. It goes on after a moment.

**What to do:** Raise the limit of open files of the service (`LimitNOFILE` in the systemd unit).

Fields: `error` (string).

### `pair.tls_files_unusable`

`warning`, since 3.2.0. The certificate files of the pair cannot be used, so nothing is copied: `error`

**Why:** A file of `redundancy.tls` is missing, cannot be read, is not what the setting says, or its key is open to every user of the computer. The heartbeats and a takeover go on.

**What to do:** Correct the file that `error` names. The files are read again for each connection, so no restart is needed.

Fields: `error` (string).

### `pair.tls_mismatch`

`warning`, since 3.2.0. Only one node of the pair copies over TLS, so nothing is copied. The other node is `peer`.

**Why:** `redundancy.tls.enabled` is on at one node and off at the other. `here` says whether it is on at this one. The heartbeats and a takeover go on, with the last project that was copied.

**What to do:** Turn `redundancy.tls` on at both nodes, or off at both, and restart the engine whose settings were changed.

Fields: `peer` (string), `here` (boolean).

### `pair.tls_refused`

`warning`, since 3.2.0. A connection from `from` was refused, because its TLS handshake failed: `error`

**Why:** The other node showed no certificate, one of another authority, for another name or that ran out, or it does not speak TLS. Or something else connected to this port.

**What to do:** If `from` is the other node, correct its certificate, `redundancy.tls.ca_file` or `redundancy.tls.peer_name`. If not, let the firewall allow only the pair.

Fields: `from` (string), `error` (string).

### `pair.link_failed`

`warning`, since 3.2.0. This node could not connect to the active one to copy from it: `error`

**Why:** One of the two nodes does not accept the certificate of the other, or the port is closed for TCP. The standby tries it at its start, every hour and, after a failure, every 30 seconds.

**What to do:** Correct what `error` names: the files of `redundancy.tls`, or `redundancy.tls.peer_name`. The log of the active node has the reason as `pair.tls_refused` when it was that one that refused.

Fields: `error` (string).

### `pair.project_request_refused`

`warning`, since 2.0.1. A request for the project from `from` was not answered: `error`

**Why:** The secret is different, this node is not the active one any more, or the connection broke off.

**What to do:** Give both nodes and the witness the same secret (the variable named in `redundancy.secret_env`). If the address in `from` is none of them, let the firewall allow only the pair.

Fields: `from` (string), `error` (string).

### `pair.project_sync_failed`

`warning`, since 2.0.1. The project of the active node could not be copied: `error`

**Why:** The active node does not answer, or its project does not load here, for example because a connection that it names is missing on this node.

**What to do:** Correct what `error` names: give both nodes the same `connections` and `logger.destinations`, and open the port of `redundancy.peer` for TCP too.

Fields: `error` (string).

### `pair.alarm_sync_failed`

`warning`, since 2.0.1. The alarms of the active node could not be copied: `error`

**Why:** The active node does not answer, or it has no alarms because its alarm file failed. After a takeover, alarms could be raised again.

**What to do:** Open the port of `redundancy.peer` for TCP too, and look for `alarm.store_failed` in the log of the active node.

Fields: `error` (string).

### `pair.epoch_not_saved`

`warning`, since 2.0.1. The epoch could not be saved to `path`: `error`

**Why:** The disk is full or cannot be written. After a restart the node may begin with an old number.

**What to do:** Free disk space, or let the user of the service write the folder of the file.

Fields: `path` (string), `error` (string).

### `pair.started`

`info`, since 2.0.1. This node belongs to the pair `pair`, with the other node at `peer`.

**Why:** The engine started with `redundancy.enabled`.

Fields: `pair` (string), `priority` (string), `listen` (string), `peer` (string), `witness` (string).

### `pair.takeover`

`info`, since 2.0.1. This node is the active one now (epoch `epoch`).

**Why:** It got the lease: at the start, after a switchover, or because the other node is gone. `reason` says which.

Fields: `role` (string), `epoch` (integer), `reason` (string).

### `pair.standby`

`info`, since 2.0.1. This node is a standby (epoch `epoch`).

**Why:** The other node is active, or this node has just started.

Fields: `role` (string), `epoch` (integer), `reason` (string).

### `pair.switchover`

`info`, since 2.0.1. This node handed its duty to the other one (epoch `epoch`).

**Why:** Somebody asked for a switchover, or the node gives the duty back to the primary (`redundancy.give_back`).

Fields: `role` (string), `epoch` (integer), `reason` (string).

### `pair.demoted`

`info`, since 2.0.1. This node lost its duty and is a standby now (epoch `epoch`).

**Why:** The other node took over at a higher epoch, or the lease was lost: `reason`.

**What to do:** If nobody meant it, look at the network between the nodes and to the witness.

Fields: `role` (string), `epoch` (integer), `reason` (string).

### `pair.isolated`

`info`, since 2.0.1. This node cannot renew its lease and has stopped polling (epoch `epoch`).

**Why:** It does not reach the witness, so the other node may be active.

**What to do:** Bring the connection to the witness back: `redundancy.witness`, the network, and the program on that computer.

Fields: `role` (string), `epoch` (integer), `reason` (string).

### `node_active`

`info`, since 2.0.1. This node polls the devices and publishes now.

**Why:** It became the active node of its pair.

### `node_standby`

`info`, since 2.0.1. This node has stopped polling and waits.

**Why:** It became a standby.

### `pair.switchover_asked`

`info`, since 2.0.1. `who` asked this node to hand over to the other one.

**Why:** Somebody used **Switch over** or its route of the API.

Fields: `who` (string).

### `pair.switchover_requested`

`info`, since 2.0.1. The switchover that `who` asked for begins.

**Why:** The other node is ready, so this one gives up the lease.

Fields: `who` (string).

### `pair.project_served`

`info`, since 2.0.1. `to` copied the project (`files` files).

**Why:** The standby has another revision of the project than this node.

Fields: `to` (string), `revision` (string), `files` (integer).

### `pair.project_synced`

`info`, since 2.0.1. The project of the active node was copied and loaded.

**Why:** It was changed on the active node.

## The witness of a pair (`opentag-engine witness`)

### `witness.bad_mac`

`warning`, since 2.0.1. A request from `from` was dropped: `error`

**Why:** The secret of that node is another one, or something else sends to this port.

**What to do:** Give both nodes and the witness the same secret (the variable named in `redundancy.secret_env`). If the address in `from` is none of them, let the firewall allow only the pair.

Fields: `from` (string), `error` (string).

### `witness.other_pair`

`warning`, since 2.0.1. A request from `from` is for the pair `pair`, which is not the one of this witness.

**Why:** The names of the pair differ, or the node runs a version with another protocol.

**What to do:** Give `redundancy.pair` and `--pair` of the witness the same name, and use the same version of OpenTag. Each pair needs a witness of its own.

Fields: `from` (string), `pair` (string).

### `witness.receive_failed`

`warning`, since 2.0.1. The witness could not receive: `error`

**Why:** The network failed for a moment, or, on Windows, a node has stopped.

**What to do:** Nothing, if a node was stopped. Otherwise check the network of this computer.

Fields: `error` (string).

### `witness.epoch_not_saved`

`warning`, since 2.0.1. The witness could not save the epoch and gave no lease: `error`

**Why:** The folder of `--state-dir` cannot be written or its disk is full. No node can take over.

**What to do:** Free disk space, or let the user of the witness write the folder of `--state-dir`.

Fields: `error` (string).

### `witness.started`

`info`, since 2.0.1. The witness of the pair `pair` listens on `listen`.

**Why:** `opentag-engine witness` has started.

Fields: `listen` (string), `pair` (string), `epoch` (integer).

### `witness.lease_changed`

`info`, since 2.0.1. `holder` is the active node now (epoch `epoch`).

**Why:** A node took the lease, or gave it to the other one.

Fields: `holder` (string), `epoch` (integer).

## Writes to a PLC

### `write.audit_failed`

`error`, since 1.0.0. A line of the audit log for writes could not be written: `error`

**Why:** The file of `api.audit_log` cannot be written. New writes are refused until it can.

**What to do:** Free disk space, or let the user of the service write the file of `api.audit_log` and its folder.

Fields: `error` (string); sometimes `action` (string), `request` (string).

### `write.client_suspended`

`warning`, since 1.0.0. `who` may not write until `until`.

**Why:** Too many of its writes were refused in a row (`writes.limits.refusals_before_suspension`).

**What to do:** See in the audit log what was refused and correct that program or person. The suspension ends by itself after `writes.limits.suspension_minutes`.

Fields: `who` (string), `until` (string); sometimes `via` (string).

### `write.read_back_mismatch`

`warning`, since 1.0.0. `device` took the write to `tag`, but reads back another value.

**Why:** The PLC program overwrites the tag, limits it, or has not taken it over yet.

**What to do:** Look at the value in the PLC and at its program. If the PLC changes the value on purpose, set `read_back` of the grant to false.

Fields: `device` (string), `tag` (string).

### `write.killswitch`

`error`, since 1.0.0. `who` pulled the kill switch: nothing is written to a PLC any more.

**Why:** Somebody stopped all writes. `cancelled` waiting requests were cancelled; `detail` has the reason that was given.

**What to do:** Find out why it was pulled. To allow writes again, switch them on at the page Writes, or delete `writes.disabled` in the configuration folder.

Fields: `who` (string), `detail` (string), `cancelled` (integer).

### `write.killswitch_failed`

`error`, since 1.0.0. The file of the kill switch could not be made: `error`

**Why:** The configuration folder cannot be written. Writes are off, but only until the engine restarts.

**What to do:** Make the file `writes.disabled` in the configuration folder by hand now.

Fields: `error` (string).

### `write.killswitch_off`

`warning`, since 3.0.0. `who` took the kill switch away: writes are possible again.

**Why:** Somebody ended the stop.

**What to do:** If it was not meant to happen, press **Stop all writes** on the page Writes.

Fields: `who` (string).

## Whether this node can write to PLCs

### `writes.enabled but api.audit_log is empty: every write is refused until the node keeps an audit log`

`error`, since 1.0.0. Writes are switched on, but every one is refused.

**Why:** `api.audit_log` is empty, and nothing is written to a PLC without a record of it.

**What to do:** Set `api.audit_log` with `opentag-engine config set` (the default is `data/audit.jsonl`) and restart, or switch `writes.enabled` off.

### `writes.built`

`info`, since 1.0.0. This node cannot write to a PLC: `writes.enabled` is off.

**Why:** The normal state of a new node.

Fields: `detail` (string).

### `writes.enabled`

`info`, since 1.0.0. This node can write to PLCs, where a tag grants it.

**Why:** `writes.enabled` is on. `kill_switch` says whether the kill switch is pulled.

Fields: `interfaces` (string), `kill_switch` (string), `audit` (boolean), `detail` (string).

## Driver Allen-Bradley DF1

### `ab_df1.block_rejected`

`warning`, since 1.0.0. `device` refuses `block`: `detail`

**Why:** The PLC has no such file or element, or not of this type. The tags of the block are `bad_config`.

**What to do:** Correct the addresses or data types of these tags on the page Project and reload. `opentag-engine check --config DIR -v` explains each one.

Fields: `device` (string), `block` (string), `detail` (string), `quality` (string).

### `df1 reply from another station`

`info`, since 1.0.0. Station `answered` answered a request to station `addressed`.

**Why:** The PLC has another station number than its device, as on a point-to-point line. The values are used.

**What to do:** Set `station` of the device to the number that answers.

Fields: `addressed` (integer), `answered` (integer).

## Driver Allen-Bradley Logix

### `ab_logix.kind_mismatch: the controller's own kind is followed; check params.micro800`

`warning`, since 1.0.0. `device` is a `product_name`, which does not fit its setting `micro800`.

**Why:** `micro800` is `configured_micro800` and the controller says `detected_micro800`. The engine follows the controller.

**What to do:** Set `micro800` of the device to `detected_micro800`.

Fields: `device` (string), `product_name` (string), `configured_micro800` (boolean), `detected_micro800` (boolean).

### `ab_logix.batching_demoted`

`warning`, since 1.0.0. `device` is read one tag at a time from now on: `detail`

**Why:** A read of several tags at once failed, so the Micro800 is not asked that way again.

**What to do:** If the device is too slow now, raise its `scan_ms`. `batching: off` saves the trial.

Fields: `device` (string), `detail` (string).

### `ab_logix.batching_probe_given_up`

`warning`, since 1.0.0. `device` is read one tag at a time: `detail`

**Why:** The controller did not answer the trial of a request for several tags, several times in a row.

**What to do:** Set `batching` of the device to `off`, so that it is not tried again after a restart.

Fields: `device` (string), `detail` (string).

### `ab_logix.batching_probe_no_answer: connect fails; the next connect probes again`

`warning`, since 1.0.0. `device` did not answer the trial of a request for several tags: `error`

**Why:** The controller does not know such requests, or the connection broke off. The next connection tries it again.

**What to do:** If it comes at every connection, set `batching` of the device to `off`.

Fields: `device` (string), `error` (string).

### `ab_logix.tags_missing`

`warning`, since 1.0.0. `count` tags of `device` do not exist in the controller.

**Why:** The tag was renamed or deleted in the PLC program, or the name is spelled wrong. `tags` and `reasons` say more.

**What to do:** Correct the addresses on the page Project; **Browse tags** lists what the controller has. Then reload.

Fields: `device` (string), `count` (integer), `names` (string), `tags` (string), `reasons` (string), `quality` (string).

### `ab_logix.not_an_array`

`warning`, since 1.0.1. `name` of `device` is read as an array but is none: `detail`

**Why:** The tag has `array`, and the controller has a single value there.

**What to do:** Remove `array` from the tag on the page Project or correct its address, then reload.

Fields: `device` (string), `name` (string), `detail` (string), `quality` (string).

### `ab_logix.tag_list`

`info`, since 1.0.0. The tag list of `device` was read: `count` tags.

**Why:** The first connection, or the program of the controller has changed.

Fields: `device` (string), `source` (string), `count` (integer), `data_types` (integer), `ms` (integer).

### `ab_logix.identity_changed: re-uploading the tag list`

`info`, since 1.0.0. `device` is another controller than before, or has other firmware.

**Why:** The name, serial number or revision differs from the last connection.

**What to do:** If nobody replaced or updated the controller, check `host` and `path` of the device.

Fields: `device` (string), `before` (string), `after` (string).

### `ab_logix.batching`

`info`, since 1.0.0. Reading several tags with one request from `device`: `batching` (`reason`).

**Why:** Decided when connecting, by the setting `batching` and by a trial.

Fields: `device` (string), `micro800` (boolean), `batching` (boolean), `reason` (string).

### `ab_logix.tags_recased: address spelling differs from the controller's; read with the controller's`

`info`, since 1.0.0. `count` addresses of `device` differ from the controller in upper and lower case.

**Why:** The tags are read all the same.

**What to do:** To get rid of the line, spell them as in the controller.

Fields: `device` (string), `count` (integer), `names` (string).

## Driver Beckhoff ADS

### `ads.notification_missing`

`warning`, since 1.0.1. `device` did not report a change of `place`; the connection is made again.

**Why:** The value changed and no notification came: the TwinCAT router has dropped the subscription.

**What to do:** Nothing, if it comes once. If it comes often, check the AMS route on the PLC, or set `update_mode` of the device to `poll`.

Fields: `device` (string), `place` (string).

### `ads.symbols`

`info`, since 1.0.0. The symbol table of `device` was read: `symbols` symbols.

**Why:** The first use of a symbol name, or the PLC program has changed.

Fields: `device` (string), `symbols` (integer).

### `ads.types`

`info`, since 1.0.0. The data types of `device` were read: `types` types.

**Why:** Somebody browses the tags, or a tag needs them.

Fields: `device` (string), `types` (integer).

### `ads.symbols_changed; the symbol table is read again`

`info`, since 1.0.0. The symbols of `device` have changed.

**Why:** The PLC program was changed online or downloaded again.

Fields: `device` (string).

### `ads: a Read found the symbol table out of date; it is read again`

`info`, since 1.0.0. A read from `device` found that its symbols have changed.

**Why:** The PLC program was changed online or downloaded again.

Fields: `device` (string).

### `ads.identity`

`info`, since 1.0.0. The identity of `device` was read.

**Why:** Somebody asked for the identity of the device, on its page, with `opentag-engine identity` or in a field check.

Fields: `device` (string).

### `ads.notifications`

`info`, since 1.0.1. `device` reports `notifications` values by itself; `refused` tags are polled.

**Why:** The driver has subscribed to the values, at the start or after a new connection.

Fields: `device` (string), `notifications` (integer), `refused` (integer).

## Driver BACnet/IP

### `bacnet_ip.cov_refused; polling`

`warning`, since 1.0.0. `device` does not report `object` by itself; it is polled: `error`

**Why:** The device does not support COV for this object, or has no free subscription.

**What to do:** Nothing needs doing: the value comes by polling. To get rid of the line, remove `COV` from the address.

Fields: `device` (string), `object` (string), `error` (string).

### `bacnet_ip: the acknowledgement of a notification was refused`

`warning`, since 1.0.1. The engine did not send an acknowledgement: `error`

**Why:** A fault in the program: its own guard against writes stopped the message.

**What to do:** Report it with this line and the lines before it.

Fields: `error` (string).

### `bacnet_ip.registration_renewal_failed`

`warning`, since 1.0.0. The registration at the BBMD `bbmd` could not be renewed: `error`

**Why:** The network of this computer is down. Without it broadcasts of the other network do not arrive. It is tried again.

**What to do:** Check the network to the address in `bbmd` of the device.

Fields: `bbmd` (string), `error` (string).

### `bacnet_ip.identity`

`info`, since 1.0.0. The identity of `device` was read (instance `device_instance`).

**Why:** Somebody asked for the identity of the device, on its page, with `opentag-engine identity` or in a field check.

Fields: `device` (string), `device_instance` (integer).

### `bacnet_ip.no_read_property_multiple; reading one property at a time`

`info`, since 1.0.0. `device` answers only one property for each request.

**Why:** The device does not have the service ReadPropertyMultiple. Reading takes longer.

**What to do:** If it is too slow, raise `scan_ms`. `read_method` of the device can skip the first attempt.

Fields: `device` (string).

### `bacnet_ip.cov_missed; subscribing again`

`info`, since 1.0.0. `device` did not report a change of `object`; it is asked again.

**Why:** The device has lost the subscription, usually by a restart.

Fields: `device` (string), `object` (string).

## Driver DNP3

### `dnp3.event_buffer_overflow`

`warning`, since 1.0.0. The outstation `device` lost events.

**Why:** More values changed than its event buffer holds. All values are read once now; changes in between are gone.

**What to do:** Lower `event_poll_ms`, make the event buffer of the outstation larger, or let it report fewer changes.

Fields: `device` (string), `error` (string).

### `dnp3.unexpected_address`

`warning`, since 1.0.0. `device` answers with other addresses: from `source` to `destination`.

**Why:** The addresses of the master and the outstation do not match those of the device, so its answers are dropped.

**What to do:** Set `outstation_address` to `source` and `master_address` to `destination`, if this is the right outstation.

Fields: `device` (string), `source` (integer), `destination` (integer), `error` (string).

### `dnp3.undecodable_report`

`warning`, since 1.0.0. A report of `device` cannot be read: `error`

**Why:** The outstation sent something that is damaged or that this driver does not know. It is written once for each connection.

**What to do:** Set `unsolicited` of the device to false so that it is polled, and report the line with the type of the outstation.

Fields: `device` (string), `error` (string).

### `dnp3.variation_refused`

`warning`, since 1.0.0. `device` does not know the variation `variation` of its analog inputs.

**Why:** The outstation does not have the format that `analog_variation` asks for. Its own format is used.

**What to do:** Set `analog_variation` of the device to 0.

Fields: `device` (string), `variation` (integer), `error` (string).

### `dnp3.unsolicited_refused`

`warning`, since 1.0.0. `device` does not report events by itself; it is polled: `error`

**Why:** The outstation does not allow unsolicited reports, or did not answer the request.

**What to do:** Allow unsolicited reports to this master at the outstation, or set `unsolicited` of the device to false.

Fields: `device` (string), `error` (string).

### `dnp3.service_request_failed`

`warning`, since 1.0.1. A request to `device` got no usable answer: `error`

**Why:** The outstation or the network was busy for a moment. The connection stays and the request is repeated.

**What to do:** If it comes often, raise `timeout_ms` or `event_poll_ms` of the device and check the network.

Fields: `device` (string), `detail` (string), `error` (string).

### `dnp3.device_restart`

`info`, since 1.0.0. The outstation `device` has restarted.

**Why:** It says so itself. All values are read again.

Fields: `device` (string).

### `dnp3.outstation_startup: unsolicited reporting is asked for again`

`info`, since 1.0.1. The outstation `device` has started; it is asked again to report by itself.

**Why:** It sent its start-up message.

Fields: `device` (string).

### `dnp3.need_time: the outstation's clock is not set; opentag does not set it`

`info`, since 2.0.1. The clock of the outstation `device` is not set.

**Why:** It asks its master for the time. OpenTag only reads and does not set it.

**What to do:** Set the clock at the outstation or by another master. Until then switch `device_time` of the device off, so that values get the time of the engine.

Fields: `device` (string).

### `dnp3.unsolicited_enabled`

`info`, since 1.0.0. `device` reports events by itself.

**Why:** `unsolicited` is on and the outstation agreed.

Fields: `device` (string).

## Driver EtherNet/IP (generic)

### `enip.identity`

`info`, since 2.0.1. The identity of `device` was read.

**Why:** Somebody asked for the identity of the device, on its page, with `opentag-engine identity` or in a field check.

Fields: `device` (string).

## Driver IEC 60870-5-104

### `iec104.interrogation_refused`

`warning`, since 1.0.0. `device` refused the interrogation of the common address `common_address`: `error`

**Why:** The station does not have this common address, or does not allow this interrogation. Its tags stay without a value.

**What to do:** Correct `common_addresses` of the device and the common address in its tags.

Fields: `device` (string), `detail` (string), `common_address` (integer), `cause` (integer), `error` (string).

### `iec104.no_termination: no ACT_TERM within the time allowed; the values received are used`

`warning`, since 1.0.0. `device` did not say that its interrogation was over.

**Why:** The station leaves this message out, or needs longer than `gi_timeout_s`. The values that came are used.

**What to do:** If values are missing, raise `gi_timeout_s` of the device.

Fields: `device` (string).

### `iec104.interrogation_unanswered`

`warning`, since 3.1.0. `device` did not answer the interrogation after another connection took over: `error`

**Why:** The station confirmed the connection and then left the interrogation without an answer. The values it sends by itself are read, and the next scan asks again.

**What to do:** If it goes on, look whether the station is overloaded, or raise `gi_timeout_s` of the device.

Fields: `device` (string), `error` (string).

### `iec104.standby_lost`

`warning`, since 3.1.0. `device` has no standby at `connection`: `error`

**Why:** A connection of the redundancy group could not be opened, or ended. The data comes over another one, and this one is tried again every `standby_retry_s`.

**What to do:** Look at the network to this address and at the station's port. Until it is back, one more fault can cut the station off.

Fields: `device` (string), `connection` (string), `error` (string).

### `iec104.switchover`

`warning`, since 3.1.0. `device` is now read over `to` instead of `from`: `error`

**Why:** The connection with the data ended or did not answer within `t1_s`, so the next one of the redundancy group took over and the station was interrogated.

**What to do:** Look at the network to the address in `from`. The values go on meanwhile.

Fields: `device` (string), `from` (string), `to` (string), `switchovers` (integer), `error` (string).

### `iec104.undecodable_asdu: {notice:?}`

`warning`, since 1.0.0. A message of `device` cannot be read: `error`

**Why:** The station sent something that is damaged or does not follow the standard. It is written once for each connection.

**What to do:** Report the line with the type of the station. The other messages are read.

Fields: `device` (string), `error` (string).

### `iec104.unknown_type`

`warning`, since 1.0.0. `device` sends messages of the type `type_id`, which are ignored.

**Why:** The driver does not read this type.

**What to do:** Switch the type off at the station, or send its points as a type that the driver reads (see the page of the driver).

Fields: `device` (string), `type_id` (integer), `error` (string).

### `iec104.connected`

`info`, since 1.0.0. `device` is connected and has `objects` objects.

**Why:** The station answered the interrogation after connecting.

Fields: `device` (string), `objects` (integer).

### `iec104.end_of_initialisation`

`info`, since 1.0.0. The station `device` has restarted.

**Why:** It says so itself. It is interrogated again.

Fields: `device` (string), `cause` (integer).

### `iec104.standby_ready`

`info`, since 3.1.0. `device` has a standby at `connection`.

**Why:** A connection of the redundancy group is open and answers test frames. It takes over when the one with the data fails.

Fields: `device` (string), `connection` (string).

## Driver Mitsubishi MC

### `melsec.block_rejected`

`warning`, since 1.0.0. `device` refuses `block`: `detail`

**Why:** The PLC does not have these devices, or the address is beyond its range. The `count` tags of the block are `bad_config`.

**What to do:** Correct the addresses or data types of these tags on the page Project and reload. `opentag-engine check --config DIR -v` explains each one.

Fields: `device` (string), `block` (string), `tags` (string), `count` (integer), `detail` (string), `quality` (string).

## Driver Omron FINS

### `omron_fins.block_rejected`

`warning`, since 1.0.0. `device` refuses `block`.

**Why:** The PLC does not have this memory area, or the address is beyond its end. The tags are `bad_config`.

**What to do:** Correct the addresses or data types of these tags on the page Project and reload. `opentag-engine check --config DIR -v` explains each one.

Fields: `device` (string), `block` (string), `quality` (string); sometimes `detail` (string).

### `omron_fins.cpu_error`

`warning`, since 1.0.0. The PLC `device` reports a `kind` error of its own.

**Why:** The CPU of the PLC has an error, such as a low battery or a missing unit. Values are still read.

**What to do:** Look at the error log of the PLC with its programming software.

Fields: `device` (string), `kind` (string).

### `omron_fins.identity`

`info`, since 1.0.0. The identity of `device` was read (`model`).

**Why:** Somebody asked for the identity of the device, on its page, with `opentag-engine identity` or in a field check.

Fields: `device` (string), `model` (string).

### `omron_fins.multi_read_unsupported; reading with 0101`

`info`, since 1.0.0. `device` cannot read scattered addresses in one request: `reason`

**Why:** The PLC does not know this command. Reading takes more requests.

**What to do:** Set `multi_read` of the device to false to skip the attempt.

Fields: `device` (string), `reason` (string).

## Driver OPC UA client

### `opcua_client.private_key_not_encrypted`

`warning`, since 3.2.0. The private key of `device` has no password, although a variable for one is named.

**Why:** `private_key_password_env` is set and the file in `private_key` has the key as it is: whoever can read the file has the key.

**What to do:** Encrypt the key (`openssl pkcs8 -topk8 -v2 aes-256-cbc -in OLD.pem -out NEW.pem`), or remove `private_key_password_env`.

Fields: `device` (string).

### `opcua_client subscribed`

`info`, since 1.0.1. `device` reports `items` values in `subscriptions` subscriptions; `refused_tags` tags are polled.

**Why:** The driver has subscribed to the values, at the start or after a new connection.

Fields: `device` (string), `subscriptions` (integer), `items` (integer), `refused_tags` (integer), `publishing_ms` (integer), `keepalive_count` (integer).

## Driver Siemens S7

### `s7.block_rejected`

`warning`, since 1.0.0. `device` refuses `block`: `detail`

**Why:** The data block does not exist, is shorter than the address, has optimized access, or PUT/GET is not allowed. The `count` tags are `bad_config`.

**What to do:** In TIA Portal switch off **Optimized block access** of the data block and allow **PUT/GET communication** in the CPU, or correct the addresses on the page Project. Then reload.

Fields: `device` (string), `block` (string), `tags` (string), `count` (integer), `detail` (string), `quality` (string).

### `s7.pdu_negotiated: blocks above {} bytes are read in several requests; set params.max_pdu={pdu} to plan blocks that fit`

`info`, since 1.0.0. `device` takes messages of `negotiated` bytes and not of `requested`.

**Why:** The CPU has a smaller limit than `max_pdu`. Large blocks need several requests.

**What to do:** Set `max_pdu` of the device to `negotiated`.

Fields: `device` (string), `requested` (integer), `negotiated` (integer).

## Driver SNMP

### `snmp.trap_listener_failed; the device is polled only, trying again in {} s`

`warning`, since 1.0.1. The engine cannot listen for the notifications of `device`: `detail`

**Why:** Another program has the port, or the user of the service may not open it (below 1024 on Linux).

**What to do:** Set `trap_port` or `trap_bind` of the device to something free, or stop the other program. Port 162 needs a right: see the page of the driver.

Fields: `device` (string), `detail` (string).

### `unknown_source`

`warning`, since 1.0.1. A notification from `source` was dropped: no device has this address.

**Why:** Something sends traps that is no device of the project, or a device sends from another of its addresses. Written the first time and then once a minute; `total` counts them all.

**What to do:** Set `host` of the device to `source`, or take the engine out of the trap destinations there.

Fields: `source` (string), `total` (integer).

### `bad_community`

`warning`, since 1.0.1. A notification from `source` was dropped: its community is wrong.

**Why:** The community that the device sends is not the one set here. Written the first time and then once a minute; `total` counts them all.

**What to do:** Give the variable named in `trap_community_env` (or `community_env`) of the device the community that it sends, then restart.

Fields: `source` (string), `total` (integer).

### `malformed`

`warning`, since 1.0.1. A notification from `source` was dropped: it cannot be read.

**Why:** The message is damaged or is no SNMP. Written the first time and then once a minute; `total` counts them all.

**What to do:** Check what the device sends to this port. If it is a proper trap, report the line.

Fields: `source` (string), `total` (integer).

### `version3_not_supported`

`warning`, since 1.0.1. A notification from `source` was dropped: it is SNMP version 3.

**Why:** OpenTag receives notifications of the versions 1 and 2c only. Written the first time and then once a minute; `total` counts them all.

**What to do:** Let the device send its traps as version 2c.

Fields: `source` (string), `total` (integer).

### `unsupported_version`

`warning`, since 1.0.1. A notification from `source` was dropped: its SNMP version is not known.

**Why:** The message has another version number than 1, 2c or 3. Written the first time and then once a minute; `total` counts them all.

**What to do:** Let the device send its traps as version 2c.

Fields: `source` (string), `total` (integer).

### `not_a_notification`

`warning`, since 1.0.1. A message from `source` was dropped: it is no notification.

**Why:** Something sends requests or answers to the port for notifications. Written the first time and then once a minute; `total` counts them all.

**What to do:** Correct the address or port in the program that sends them.

Fields: `source` (string), `total` (integer).

### `too_many_varbinds`

`warning`, since 1.0.1. A notification from `source` was dropped: it has too many values.

**Why:** The device puts more values into one notification than the engine takes. Written the first time and then once a minute; `total` counts them all.

**What to do:** Let the device send fewer values in one trap; the others can be polled.

Fields: `source` (string), `total` (integer).

### `oversize`

`warning`, since 1.0.1. A notification from `source` was dropped: it is too large.

**Why:** The message is longer than the engine takes. Written the first time and then once a minute; `total` counts them all.

**What to do:** Let the device send fewer values in one trap; the others can be polled.

Fields: `source` (string), `total` (integer).

### `rate_limited`

`warning`, since 1.0.1. Notifications were dropped because too many came at once, the last from `source`.

**Why:** A device sends a flood of notifications. Written the first time and then once a minute; `total` counts them all.

**What to do:** Find the device that sends so many and repair the cause, or switch those traps off there.

Fields: `source` (string), `total` (integer).

### `snmp.identity`

`info`, since 1.0.0. The identity of `device` was read.

**Why:** Somebody asked for the identity of the device, on its page, with `opentag-engine identity` or in a field check.

Fields: `device` (string).

### `snmp.too_big; asking for fewer objects per request`

`info`, since 1.0.0. `device` cannot answer so much at once; `per_request` objects are asked for now.

**Why:** The answer did not fit into one message of the agent.

**What to do:** Set `max_per_request` of the device to `per_request`.

Fields: `device` (string), `per_request` (integer).

### `snmp.notifications`

`info`, since 1.0.1. `device` may send notifications to `listen`.

**Why:** `traps` is on for the device.

**What to do:** If none arrive, enter this address and port as the trap destination in the device.

Fields: `device` (string), `listen` (string).

### `snmp.trap_listener opened`

`info`, since 1.0.1. The engine listens for SNMP notifications on `address`.

**Why:** The first device with `traps` on this port was connected.

Fields: `address` (string).
