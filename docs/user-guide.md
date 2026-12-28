# How to use OpenTag

This page takes you from an unpacked download to live PLC data on an MQTT broker. It is written for a first-time user.

## 1. What OpenTag is

OpenTag is an open-source industrial data collector. It polls PLCs (programmable logic controllers) over their industrial protocols, publishes the values as JSON to an MQTT broker, and keeps them in a local SQLite outbox while the broker is unreachable, so nothing is lost in a short outage. OpenTag reads from PLCs. It can write to some of them too, which is off until you switch it on for the node, the device and the tag ([PLC writes](configuration/writes.md)).

**Status: early release.** This is version 3.0.0. Try it on a test bench first: no driver, no PLC write and no secured OPC UA session has been checked against real equipment yet, only against simulators and other test programs.

## 2. Quick start with no PLC (simulator)

The whole walk-through below takes about five minutes. Each step shows what you should see.

The simulator produces computed values, so you can check the whole chain before you touch a PLC.

**You need:** a Linux x86_64 machine and an MQTT broker. On Debian or Ubuntu, install mosquitto on the same machine:

```bash
sudo apt install mosquitto mosquitto-clients
```

Mosquitto listens on port 1883, which is the broker address in the quickstart `node.yaml` files.

**Unpack the release.** Download `opentag-engine-X.Y.Z-linux-x86_64.tar.gz` from the release page ([install options](install.md)):

```bash
tar xzf opentag-engine-*-linux-x86_64.tar.gz
cd opentag-engine-*-linux-x86_64
```

The folder holds the `opentag-engine` binary and ready-made config folders such as `config-sim`, `config-modbus` and `config-opcua` (or `example-config`). Run every command below from inside this folder, because the output path `data/saf.sqlite` is relative to the current directory.

**Check the build:**

```bash
./opentag-engine check --config config-sim -v
```

This prints the read plan and a cycle-time estimate for each device.

![Output of opentag-engine check](assets/guide/t-check.png)
*`check` validates the config and prints each device's read plan before anything goes on the wire.*

**Run it:**

```bash
./opentag-engine run --config config-sim
```

`./opentag-engine drivers` lists the drivers in your build; every driver of this release should be there:

![Output of opentag-engine drivers](assets/guide/t-drivers.png)

**In a second terminal, watch the data and check the health endpoint:**

```bash
mosquitto_sub -h 127.0.0.1 -t '#' -v
curl localhost:8080/health/ready
```

You should see messages on topics such as `opentag/water_plant/tank1/data` (the topic layout is explained in [section 4](#4-what-gets-published-to-mqtt)). `/health/ready` returns 200 once every polled device has finished one cycle, and 503 with the devices still waiting until then.

![MQTT message and health check](assets/guide/t-mqtt.png)
*One data message per device, as SubDevice JSON.*

![Health endpoint answering 200](assets/guide/t-health.png)

**Open the web UI** at <http://localhost:8080/ui/> on the same computer. The first time it asks for a user name and a password for you, the first admin, and for the MQTT broker, and signs you in. (No browser there? `./opentag-engine user add anna --role admin --config config-sim` does it too.) Give others an account of their own later, with Read, Write or Edit for the stations they need: [User accounts](configuration/users.md). The [web UI guide](web-ui.md) walks through the screens.

The web UI is laid out like an industrial configuration tool: a project tree on the left, a table for the selected node on the right, an event log at the bottom. [Web UI guide](web-ui.md) has the details and screenshots.

![Login page](assets/guide/01-login.png)
*Sign in with your user name and password. You are signed in in that browser tab only.*

![The Project window](assets/guide/03-project-tree.png)
*The Project window after login: channels and devices on the left, the selected node on the right, the event log below.*

![Live values of a device](assets/guide/05-device-live-values.png)
*Select a device to see its state, live values with quality, its identity and its read plan.*

![Quick Client](assets/guide/16-quick-client.png)
*The Quick Client shows live values as they are polled. It never writes to a PLC.*

Stop `run` with Ctrl-C. It shuts down cleanly.

## 3. Connect your first real PLC

### Choose the driver

Each device in `project.json` has a `driver` name, and each tag has an `address` in the syntax of that driver.

| Protocol | `driver` value | Example address | Notes |
|---|---|---|---|
| Modbus TCP | `modbus_tcp` | `400001` (holding register) | Any Modbus TCP server or gateway. Data types: uint16, int16, uint32, float32 and others. |
| Modbus RTU | `modbus_rtu` | `400001` | Serial line, or RTU frames over a serial-to-TCP gateway. Needs `transport` and serial settings. |
| Allen-Bradley ControlLogix, CompactLogix, Micro800 | `ab_logix` | a symbolic tag name from your PLC project | EtherNet/IP. |
| Allen-Bradley SLC 500, MicroLogix (EtherNet/IP) | `ab_pccc` | `N7:0`, `T4:0.ACC` | PCCC data-table addresses. |
| Allen-Bradley SLC 500, MicroLogix (serial) | `ab_df1` | `N7:0` | DF1 full duplex over a serial line or gateway. |
| Siemens S7-300, 400, 1200, 1500 | `s7` | `MW10` | Rack and slot are set in `params`. |
| Mitsubishi MELSEC Q, L, iQ-R | `melsec_mc` | `D100` | MC protocol 3E frame, TCP or UDP. |
| Omron CS1, CJ1, CJ2 | `omron_fins` | `D100` | FINS over UDP or TCP. |
| BACnet/IP | `bacnet_ip` | `AI:1`, `AV:3.PV` | Building controllers. Browse lists the device's objects. |
| SNMP agent | `snmp` | `sysUpTime.0`, `1.3.6.1.2.1.2.2.1.10.2` | Read-only SNMP v1, v2c, v3; community and passwords come from environment variables. Browse walks the agent. |
| Beckhoff TwinCAT | `ads` | `MAIN.nCounter`, `0x4020:100`, `%MW50` | Read-only ADS over TCP 48898; the PLC needs a route for OpenTag's AMS NetId. Browse lists the PLC's symbols. |
| EtherNet/IP device (drive, I/O block) | `enip` | `asm:100+2`, `attr:0x01/1/7`, `asm:100+12.3` | Read-only CIP explicit messaging over TCP 44818: assembly data and attributes by byte offset and bit. Not for Logix (use `ab_logix`). |
| RTUs, substations (IEC 104) | `iec104` | `47.1001`, `47.1001.M_ME_NC_1`, `47.1003.SP` | Read-only controlling station over TCP 2404: the common address and the object address; browse lists what the station reports. Never sends a command. |
| OPC UA server | `opcua_client` | `ns=2;s=Name` or `i=2259` | Polled reads of NodeIds. Security policy `None` is the tested path. |
| Simulator | `simulator` | `SINE(60000, 20, 95)` | No network. Used for the quick start. |

Run `./opentag-engine drivers` to list the drivers this build implements. The per-driver parameters and address syntax are on the [driver pages](drivers/index.md).

You do not know the address of an EtherNet/IP device? **Discover devices…** in the menu of a channel asks a range of addresses who is there, and so does
`./opentag-engine discover` without a running engine: [Finding devices](configuration/discovery.md).
Show that page to the people who own the network first.

### Config folder layout

A new config folder holds a project as two files.

```text
config-modbus/
  project.json   the project: channels, devices and the tags to read (and, later, streams, alarms, loggers)
  node.yaml      what differs per node: MQTT broker, outbox, admin API
```

`project.json` holds everything that describes your plant, including the SubDeviceId of each device (`publish.sub_device_id`). `node.yaml` holds what belongs to this machine and never contains a secret: it names the environment variables that do (`mqtt.password_env`). The engine adds `users.json`, with the user accounts of this machine.

**The first `run` moves both files into a database,** `opentag.db`, and keeps them as `project.json.imported` and `node.yaml.imported`. From then on you change the configuration in the web UI, or with `opentag-engine config`; the page **History** shows who changed what and goes back to an older version. [Where the configuration is kept](configuration/index.md#where-it-is-kept) has the details.

To start from nothing, let the engine make an empty configuration:

```bash
./opentag-engine init --config my-plc --instance plant-1
./opentag-engine run --config my-plc
```

The project has no devices yet; open the web UI (`http://127.0.0.1:8080/ui/`), make your account and add them in the **Project** tab, as described below. `init` refuses a folder that already holds a configuration.

### A minimal Modbus TCP example

Copy the quickstart Modbus folder, so the original stays intact, and edit the copy:

```bash
cp -r config-modbus my-plc
```

`my-plc/project.json` is the file you change before the first start (or start, and do the same in the web UI). Replace `PLC_IP_HERE` with your PLC's IP address, set the tags to the registers you want, and give the device your own `sub_device_id`, the name that appears in the MQTT payload. This is the content of the quickstart file:

```json
{
 "version": 2,
 "revision": 1,
 "title": "",
 "channels": [
  {
   "name": "Plant",
   "enabled": true,
   "devices": [
    {
     "id": "Plant/PLC1",
     "channel": "Plant",
     "name": "PLC1",
     "driver": "modbus_tcp",
     "host": "PLC_IP_HERE",
     "port": 502,
     "params": {},
     "scan_ms": 1000,
     "min_scan_ms": 500,
     "timeout_ms": 3000,
     "retries": 2,
     "demote_after": 3,
     "demote_for_ms": 30000,
     "enabled": true,
     "publish": {
      "sub_device_id": "PHOENIX_PLC_1",
      "env": "test",
      "mode": "interval",
      "interval_ms": 2000,
      "heartbeat_ms": 300000,
      "deadband": 0.0,
      "format": "subdevice_json"
     },
     "tags": [
      {
       "name": "Reg1",
       "address": "400001",
       "dtype": "uint16",
       "enabled": true
      },
      {
       "name": "Reg2",
       "address": "400002",
       "dtype": "int16",
       "enabled": true
      }
     ],
     "source": {}
    }
   ]
  }
 ],
 "excluded": []
}
```

`my-plc/node.yaml` points at the local broker and the outbox. Leave it as it is for a first test:

```yaml
instance: opentag-quickstart
log_level: INFO
mqtt:
  host: 127.0.0.1
  port: 1883
  client_id: opentag-quickstart
saf:
  path: data/saf.sqlite
api:
  bind: 127.0.0.1
  port: 8080
```

**Register numbering.** The quickstart describes `400001` as holding register 1. The `zero_based` parameter of `modbus_tcp` (default `true`, see the [Modbus TCP page](drivers/modbus-tcp/index.md)) decides how these numbers map to the registers your device uses. Compare one read with a value you know from the PLC before you trust the numbers.

### Add your device in the web UI

You can also create the channel and device in the browser instead of editing `project.json`. In the **Project** tab choose **New Channel** (the **+** in the toolbar). You have to be signed in as an admin. The wizard has eight pages.

![New Channel wizard, channel page](assets/guide/06-wizard-channel.png)
*1. Name the channel (a group of devices that share a connection).*

![New Channel wizard, identification page](assets/guide/07-wizard-device.png)
*2. Name the first device.*

![New Channel wizard, driver page](assets/guide/08-wizard-driver.png)
*3. Pick the driver. Picking one fills in its usual port.*

![New Channel wizard, communications page](assets/guide/09-wizard-communications.png)
*4. Host, port and the driver's own settings, each with its default and a hint.*

![New Channel wizard, timing page](assets/guide/10-wizard-timing.png)
*5. Scan rate, timeout and retries.*

![New Channel wizard, test page](assets/guide/11-wizard-test.png)
*6. **Test connection** connects with the unsaved device and reads its tags once. Nothing is stored.*

![New Channel wizard, tags page](assets/guide/12-wizard-tags.png)
*7. One tag per line: `name, address[, data type]`. Drivers that can list their tags have a **Browse** button.*

![New Channel wizard, summary page](assets/guide/13-wizard-summary.png)
*8. Check the summary and press **Finish**. The channel, device and tags are written as one audited change.*

A device created in the UI starts polling after the next reload (**Runtime**, or `POST /api/v1/reload`); the engine says so in a banner.

![The new device in the project tree](assets/guide/14-new-device-tree.png)

![The new device with live values](assets/guide/15-new-device-values.png)
*After the reload the new device polls and shows live values.*

### Check, read, run

Run these from the unpacked folder:

```bash
./opentag-engine check --config my-plc -v                      # read plan, no values
./opentag-engine read "Plant/PLC1" --config my-plc             # one read, printed, no MQTT
./opentag-engine run  --config my-plc                          # poll and publish
```

In another terminal, `mosquitto_sub -h 127.0.0.1 -t '#' -v` shows the data as it is published. Device ids are `<channel>/<device>`, so `Plant/PLC1` is the device named `PLC1` in the channel `Plant`.

If your broker needs a login, set `mqtt.username` on the page **Settings** and put the password in the environment variable `OPENTAG_MQTT_PASSWORD`. Secrets are never written into the configuration.

### OPC UA and serial examples

- **OPC UA:** copy `config-opcua` in the same way. Set `PLC_IP_HERE` and the port (4840 is common), and use real NodeIds as tag addresses. The sample tag `i=2259` is the server's own State node and works on any OPC UA server, so it is a good first test.
- **Serial PLCs** (`modbus_rtu`, `ab_df1`) need `transport` and serial settings in `params`. Read the [driver pages](drivers/index.md) for your protocol before you start, and see the limits in section 9.

## 4. What gets published to MQTT

OpenTag publishes on these topics. `opentag` is the default topic prefix (`mqtt.topic_prefix`). Channel, device and instance names are lowercased, and any character outside `a-z 0-9 . _ -` becomes `_`, so `Plant A` becomes `plant_a`.

| Topic | Retained | Content |
|---|---|---|
| `opentag/<channel>/<device>/data` (or the device's own topic) | no | The values, as SubDevice JSON |
| `opentag/<channel>/<device>/status` | yes | `state` (`ok`, `offline` or `demoted`), `last_good` time, `errors` count |
| `opentag/poller/<instance>/status` | yes | `online` after each connect, `offline` on a clean stop and as the last-will message |

A data message carries only tags with good quality in `Data`. If a tag is not good, `DataValid` is false and the tag is listed in `BadTags`. `DateTime` is the time of the newest good read. A device with no good read since start publishes only status messages. Delivery is QoS 1, so after a reconnect a message can arrive twice.

For the complete topic and quality rules, see the [payload spec](northbound/payload-iotgw-json.md).

### Derived tags

![Derived Tags in the project tree](assets/features/derived-tree.png)


A derived tag is computed from other tags: a sum, an average, a bit of a status word, a scaled value, a totalizer. In the
Configuration window it is the **Derived Tags** branch of the project tree; **New derived tag** opens a dialog with the
inputs (**Pick tags…** shows the project as a tree; each input gets a name you can change), an editor for the expression, and a live preview that shows the
result on the real input values and which engine runs it. A derived tag lives on a virtual device (for example
`Derived/Calc`) and is published like any other tag, to MQTT, to the OPC UA server and to the API. It is read-only and never
reaches a PLC. If an input is bad the derived tag is bad. The full rules are in the [spec](spec/derived-tags.md); saving
changes the project file and the change applies at the next reload.

Two kinds of derived tag keep state over time:

- **Time window** (kind *Time window*): the average, minimum, maximum, sum, count or rate of change of **one** tag over the
  last N seconds (a *sliding* window) or over consecutive N-second windows (a *tumbling* one, which gives the last window
  that ended, for example an hourly average). Consecutive windows can begin at round times of the clock in a time zone: every
  hour on the hour, a day at midnight, a week on Monday. Samples that are not good are left out, and a window with no good sample is
  bad. A restart begins with an empty window, so a 60-second average is only the average of what there is for the first
  minute. Tick *Keep the samples across restarts* for a long window: it goes on with the samples it had, and the time the
  engine was off is a gap without samples ([what that means for each result](spec/derived-tags.md#25-time-windows)). A sliding window holds at most 10 000 samples (the window divided by the interval); for a day use a tumbling
  window or a longer interval.
- **Totalizer**: the integral of a rate tag (a flow in m3/h becomes a volume in m3). The total **survives a restart**: it
  is written to `derived-state.json` (next to the outbox) every 10 seconds and when the engine stops cleanly. After a
  crash it continues from the last write, so **at most 10 seconds of counting are lost** (`derived.persist_interval_s` in
  `node.yaml`); the time the engine was not running is never counted. Untick *Keep the total across restarts* for a
  total that starts at 0 each time. If the state file cannot be read it is moved
  aside to `derived-state.json.corrupt` and the totals start at 0; the Derived state page of the API says so.
  **To reset a total**, click **Reset total** on its row in the Derived Tags table (administrators only): it asks first and
  takes an optional new total (empty means 0; type a number to make the total read what a swapped meter reads). The total is
  written to the state file at once, so a crash right after does not bring the old total back, and the audit log records who
  did it with the total before and after. The same action is `POST /api/v1/derived/{id}/reset-total` (`{}` or
  `{"value": 250.5}`). It changes only this node's running state, not the project, so it needs no reload; on a pair of nodes
  reset both, because each keeps its own total. A reset input (a tag the PLC or another derived tag drives) still resets
  the total on its rising edge.

## 5. Test store-and-forward (broker outage)

This test shows that data survives a broker outage. Run it with a device that is publishing.

1. Start `run` with your config, and keep `mosquitto_sub -h 127.0.0.1 -t '#' -v` running.
2. Stop the broker: `sudo systemctl stop mosquitto`. Wait 30 seconds. While the broker is down, OpenTag keeps the messages in its outbox, `data/saf.sqlite`.
3. Start the broker again: `sudo systemctl start mosquitto`.
4. The messages from the gap arrive at the subscriber after the reconnect. Duplicates are possible with QoS 1.

To see the queue while the broker is down, open the **Data Logger** page, **Status** tab: the **Store and forward** table shows the messages waiting, their size and the age of the oldest.

![Store and forward table](assets/features/outbox-running.png)
*The Store and forward table of the Data Logger page.*

 An admin can pause, resume or purge an outbox there. If the outbox cannot be written (a bad directory, a full disk), OpenTag keeps running, `/health` says `degraded`, and the table says why; see [Northbound: store-and-forward](northbound/index.md#store-and-forward). `./opentag-engine check` warns when the outbox is too small for a 24 hour outage.

## 6. See how the values went

Open the **Trends** page (`http://127.0.0.1:8080/ui/#/trends`), type a part of a tag's name and choose the tag. Its line begins at once.
For the last hours, days or weeks a log group has to write the tag to a SQLite destination: add one on the **Data Logger** page
([how](configuration/data-logger.md)). After that the page shows any range that the group keeps. More: [Trends](web-ui.md#trends).

## 7. Troubleshooting

Start with these commands, and run them from the folder that holds your config:

```bash
./opentag-engine check --config my-plc -v        # config errors, driver not compiled in, read plan
./opentag-engine read "Plant/PLC1" --config my-plc   # does one read work, and what does it return?
./opentag-engine identity "Plant/PLC1" --config my-plc   # vendor and model, if the PLC reports them
./opentag-engine info                            # support summary
curl localhost:8080/health/ready                 # 503 lists the devices still waiting
curl localhost:8080/health/live                  # the process is up
```

The engine writes logs as JSON lines on stdout.

**When you ask for help,** send:

- the terminal output of `check -v`, of `read`, and the first 30 lines of `run`;
- the output of `./opentag-engine info --config <folder>`. It hides addresses, so it is safe to paste.

Read the output before you post it anywhere public.

## 8. Where to go next

- Every driver and what its status is: [Roadmap](roadmap.md) and [Drivers](drivers/index.md).
- Day-to-day use of the browser UI: [Web UI guide](web-ui.md).
- Your own data stream, to a database table, a file, a web service or another broker, with the fields you choose: **Streams** in the browser UI. Set up the place it goes to under **Connections**, then make the stream: [step by step](configuration/streams.md#step-by-step-readings-into-a-database-table).
- Alarms, the data logger and the OPC UA server for SCADA: [Alarms](configuration/alarms.md), [Data logger](configuration/data-logger.md), [OPC UA server](northbound/opcua-server/index.md).

## 9. Limits of this version

- **Early release (3.0.0).** No driver has been validated on field equipment yet, so check yours on a bench first; the [roadmap](roadmap.md) lists what each one was tested against.
- **PLC writes are built in and off.** Modbus TCP, Modbus RTU, MELSEC MC, Siemens S7 and Logix tags can be written once the node, the device and the tag are switched on for it, and every write is recorded in an audit log. They were tested against simulators only: [PLC writes](configuration/writes.md).
- **OPC UA client:** polled reads by default; subscriptions with `update_mode: subscribe`, tested against OpenTag's own server (policy `None`, and `Basic256Sha256` and the Aes policies with a user name) and against open62541, an independent server. Nothing is tested against a real PLC or a commercial server; secured sessions to your PLC are yours to try first on a test device.
- **OPC UA server** (for SCADA clients) is off by default and read-only; see [OPC UA server](northbound/opcua-server/index.md).
- **Serial lines:** give `modbus_rtu` and `ab_df1` devices `transport: tcp` (a serial-over-TCP gateway) or `transport: serial` (a local port) in their `params`. See [Serial lines](drivers/serial/index.md).
- **Web UI:** you can add, edit and delete channels, devices and tags. A device's publish settings are part of the device. The project file is described in [Configuration](configuration/index.md).
- **KEPServerEX import** is available (`opentag-engine import-kep` and the **Import** tab) for the drivers listed on the [import page](import/index.md); it never creates a write grant and never copies credentials.
- **Open endpoints:** nobody has to sign in for `/health`, `/health/ready`, `/health/live`, `/metrics` and `/api/v1/about`. Until there is a [user account](configuration/users.md), the rest of the API is read-only and answers only requests from localhost.
- **No HTTPS.** The web UI and the API speak plain HTTP: keep them on the computer itself, a plant network or a VPN, or put a reverse proxy in front.
