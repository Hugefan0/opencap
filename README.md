# OpenTag

**OpenTag** is an open-source industrial connectivity server. It polls PLCs over their native protocols, publishes one JSON
message per device to an MQTT broker, and can serve the same values to SCADA clients over OPC UA. A local outbox keeps
messages while the broker is unreachable, so an outage loses no data. It is one program with a built-in web UI, and it is
designed as an open alternative to KEPServerEX.

> **Formerly opencap.** Every name changed with the project: the binary is `opentag-engine`, the service `opentagd`, the
> paths `/etc/opentag` and `/var/lib/opentag`, the settings `OPENTAG_*`. Upgrading an opencap installation: see
> [Upgrading from opencap](https://openscada-projects.github.io/OpenTag/install/#upgrading-from-opencap).

**Documentation: <https://openscada-projects.github.io/OpenTag/>** · [Features](https://openscada-projects.github.io/OpenTag/features/) · [Build from source](https://openscada-projects.github.io/OpenTag/build/)

> **Status: early release (3.2.0).** Try it on a test bench first. No driver has been validated on field equipment yet; see the
> table below.

## Features

- **One program, no runtime:** a single `opentag-engine` binary for Linux and Windows, a container image and a desktop app.
- **Many protocols:** Modbus, Allen-Bradley, Siemens S7, Mitsubishi, Omron FINS, DNP3, BACnet/IP, SNMP, IEC 60870-5-104, Beckhoff ADS and OPC UA (table below).
- **MQTT with store-and-forward:** QoS 1 through a local SQLite outbox; messages are deleted only after the broker acknowledges
  them. Retained status topics and a last-will message. Sparkplug B and an IoT Gateway JSON format as options. Each
  outbox has a disk reserve, degraded mode, a size estimate in `opentag-engine check`, and pause, resume and purge for an admin.
- **OPC UA server** for SCADA and HMI clients, with KEPServerEX-style NodeIds (off by default, read-only unless you let clients write single tags), session, subscription and item limits, a trusted-clients list and an OPC UA Server settings page.
- **Modbus TCP server, IEC 60870-5-104 server and DNP3 outstation** for SCADA masters (off by default, read-only: every command or control is refused), with [connection recipes per SCADA product](docs/scada/index.md) (written from vendor documentation, not yet run against the products).
- **Checked before it runs:** `opentag-engine check` validates the configuration and prints each device's read plan and
  estimated cycle time before anything goes on the wire.
- **Web UI and API:** a Configuration window (project tree, properties, live values, Quick Client, diagnostics, event log), with
  add, edit and delete of channels, devices and tags, an audit log, health endpoints and Prometheus metrics.
- **Output streams:** several streams to MQTT brokers, web services (HTTP), Kafka, NATS JetStream and rotating files, each selecting tags, choosing its trigger, shaping the message with a table of fields, a template or a jq program and delivering through a store-and-forward outbox, with pause, test message, dead letters, system tags and metrics and a PostgreSQL / MySQL / MariaDB / SQL Server SQL sink (name a table, or write the statement); shapes can also be sandboxed JavaScript.
- **Alarms, derived tags and a data logger:** limit, digital and rate-of-change alarms; tags computed from other tags; logging to CSV, SQLite or PostgreSQL.
- **PLC writes, off by default:** Modbus TCP, Modbus RTU, MELSEC MC, Siemens S7 and Logix tags can be written through REST and the web UI, only where the node, the device and the tag are all switched on; an admin makes a tag writable in the web UI; every write is range-checked, optionally confirmed by a second person, and audited ([PLC writes](docs/configuration/writes.md)).

## Drivers

| `driver` | Protocol | Devices | Status |
|---|---|---|---|
| `modbus_tcp` | Modbus TCP | any Modbus TCP server or gateway | tested against simulators |
| `modbus_rtu` | Modbus RTU, serial or over TCP | RTU devices, serial gateways | tested against simulators |
| `ab_logix` | EtherNet/IP, CIP symbolic tags | ControlLogix, CompactLogix, Micro800 | tested against simulators |
| `ab_pccc` | EtherNet/IP, PCCC | SLC 500, MicroLogix, PLC-5 | tested against simulators |
| `ab_df1` | DF1 full duplex, serial | SLC 500, MicroLogix | tested against simulators |
| `s7` | S7comm (ISO-on-TCP) | S7-300, 400, 1200, 1500 | simulator only, **field-untested** |
| `melsec_mc` | MC protocol, 3E frame | MELSEC Q, L, iQ-R | simulator only, **field-untested** |
| `omron_fins` | FINS over UDP or TCP | CS1, CJ1, CJ2 | simulator only, **field-untested** |
| `dnp3` | DNP3 master over TCP, serial lines and UDP, read-only | RTUs, IEDs, relays, meters | simulator and opendnp3 only, **field-untested** |
| `bacnet_ip` | BACnet/IP (reads, COV) | building controllers, gateways, routers | simulator and a second BACnet stack only, **field-untested** |
| `snmp` | SNMP v1, v2c, v3 (GET, GETNEXT, walk; read-only) | switches, UPSs, meters, any SNMP agent | simulator and net-snmp `snmpd` only, **field-untested** |
| `iec104` | IEC 60870-5-104 controlling station over TCP (interrogation, spontaneous values, quality and time tags; read-only) | RTUs, substation gateways, protection relays | simulator and lib60870-C only, **field-untested**; redundancy groups and TLS |
| `enip` | generic EtherNet/IP: assembly instances and CIP attributes (Get_Attribute_Single, Get_Attributes_All; read-only) | drives, I/O blocks, meters, any non-Logix EtherNet/IP device | simulator only, **field-untested**; no independent EtherNet/IP peer was available |
| `ads` | Beckhoff ADS / TwinCAT (reads by symbol or index group; read-only) | TwinCAT 2 and 3 PLCs, CX controllers | simulator, pyads test server and ads-rs only, **field-untested**; symbol upload not checked against an independent server |
| `opcua_client` | OPC UA, polled reads or subscriptions | any OPC UA server | simulator and open62541 (reads, subscriptions, secured sessions) only, **field-untested** |
| `simulator` | none (computed values) | demos and testing | built in |

Parameters and address syntax for each driver are in the [driver pages](https://openscada-projects.github.io/OpenTag/drivers/).

## Screenshots

<table>
<tr>
<td width="50%"><a href="docs/assets/guide/27-device-tag-table.png"><img src="docs/assets/guide/27-device-tag-table.png" alt="Project window: channels, devices and tags with live values"></a><br><sub><b>Project window</b>: channels, devices and tags with live values.</sub></td>
<td width="50%"><a href="docs/assets/guide/16-quick-client.png"><img src="docs/assets/guide/16-quick-client.png" alt="Quick Client"></a><br><sub><b>Quick Client</b>: live values and quality, read-only.</sub></td>
</tr>
<tr>
<td width="50%"><a href="docs/assets/guide/09-wizard-communications.png"><img src="docs/assets/guide/09-wizard-communications.png" alt="New Channel wizard"></a><br><sub><b>Wizard</b>: add a channel and device; each driver shows its own settings.</sub></td>
<td width="50%"><a href="docs/assets/guide/31-dark-theme.png"><img src="docs/assets/guide/31-dark-theme.png" alt="Dark theme"></a><br><sub><b>Dark theme</b>, and a phone-width layout.</sub></td>
</tr>
</table>

The [user guide](https://openscada-projects.github.io/OpenTag/user-guide/) shows every step with screenshots, from install to the first device.

## Install and quick start

Download the Linux archive from the [releases page](https://github.com/openscada-projects/OpenTag/releases) (a Windows MSI that installs the service, a Windows zip,
desktop installers and the container image `ghcr.io/openscada-projects/opentag` are there too), and install an MQTT broker
(for a test: `sudo apt install mosquitto mosquitto-clients`).

```bash
tar xzf opentag-engine-*-linux-x86_64.tar.gz && cd opentag-engine-*-linux-x86_64
./opentag-engine check --config example-config -v        # validate; prints the read plan
./opentag-engine run --config example-config
```

No PLC is needed: the example config uses two simulated devices. In another terminal:

```bash
mosquitto_sub -h 127.0.0.1 -t '#' -v        # the data
curl localhost:8080/health/ready            # 200 once every device has finished a cycle
```

Open <http://127.0.0.1:8080/ui/> on the same computer. The first time it asks for a user name and a password for you, the first admin.

<img src="docs/assets/guide/t-check.png" width="640" alt="opentag-engine check output">

<img src="docs/assets/guide/t-mqtt.png" width="640" alt="A data message on MQTT">
 To connect a real PLC, copy `quickstart/config-modbus` (or run `opentag-engine init`), edit its `project.json` before the first start or use the web UI,
and try it with `./opentag-engine read "<channel>/<device>" --config <dir>` before `run`. The
[user guide](https://openscada-projects.github.io/OpenTag/user-guide/) walks through it; running as a service (systemd,
Windows service, Docker) is in [Install and run](https://openscada-projects.github.io/OpenTag/install/).

## Build from source

The engine is Rust (edition 2021, Rust 1.85 or newer) in `engine/`. Every dependency, including libplctag, is vendored or
fetched by Cargo, so a plain `cargo build` is enough once a Rust toolchain and a C compiler are installed. The result is one
binary, `opentag-engine`, with the web UI built in.

### Ubuntu (or Debian)

```bash
sudo apt update
sudo apt install -y build-essential pkg-config git curl      # C compiler for the bundled SQLite and libplctag
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh   # installs rustup and the stable Rust toolchain
source "$HOME/.cargo/env"
```

```bash
git clone https://github.com/openscada-projects/OpenTag && cd OpenTag/engine
cargo build --release --locked
./target/release/opentag-engine drivers                              # the drivers this build has
cp -r ../demo/config my-demo                                         # the engine keeps the project in a database there
./target/release/opentag-engine run --config my-demo        # two simulated devices
```

#### Open the UI, make the first account and connect MQTT (Ubuntu)

**1. Make the first account.** In a browser on the same machine open <http://127.0.0.1:8080/ui/>. The first time it asks for a user name
and a password for you, the first admin, and for the MQTT broker, and signs you in. Until there is an account the UI changes nothing and
answers on `localhost` only. Without a browser on the machine, in another terminal:

```bash
./target/release/opentag-engine user add anna --role admin --config my-demo      # asks for a password
```

**2. More people.** An admin makes accounts for others in the UI, or with the same command: a `viewer` reads, an `operator` also acknowledges
alarms, an `admin` changes the configuration. To open the UI from another computer, make the first account, set *Web UI and API, bind* to `0.0.0.0` on
the page **Settings**, start the engine again and browse to `http://<server-ip>:8080/ui/`. There is no HTTPS, so keep it to a network you trust. A forgotten
password, scripts, containers: [User accounts](https://openscada-projects.github.io/OpenTag/configuration/users/).

**3. Connect to an MQTT broker.** The broker's address is a setting of this machine, so it is among the settings of
the node. The first sign-in asks for it; afterwards you change it on the page **Settings**, as a form or as this text. The UI shows
whether the broker is reachable: the **MQTT
link** on the Dashboard turns to *connected*. For a local test broker (`sudo apt install -y mosquitto mosquitto-clients`):

```yaml
mqtt:
  host: 127.0.0.1          # your broker's address
  port: 1883
  client_id: opentag-demo
  username: opentag        # only if the broker needs a login
```

Put the broker password in the environment variable `OPENTAG_MQTT_PASSWORD`, never in the settings, then restart the engine. Check the
data with `mosquitto_sub -h 127.0.0.1 -t '#' -v`. In the UI, **Streams** can send selected tags to further MQTT brokers
(and to HTTP, files and databases); set up where they go under **Streams > Connections**
([Output streams](https://openscada-projects.github.io/OpenTag/configuration/streams/)).

#### Start without the demo, with permanent secrets (Ubuntu)

The demo config has two simulated devices. To start with your own project, let the engine write an empty one, and keep the
secrets in a file so you don't export them in every terminal. The engine does not read a `.env` file by itself on Linux: you
load the file into its environment (below), or systemd does it for the service.

**1. Create an empty project** (add channels and devices later in the UI, **Project** tab; `init` refuses a folder that
already has a configuration). Set the broker as in step 3 above.

```bash
./target/release/opentag-engine init --config ~/opentag-config --instance plant-1
```

**2. Write the secrets once**, in a file outside the repository that only you can read:

```bash
install -m 0600 ../deploy/opentag.env.example ~/opentag-config/opentag.env      # a template with the names the engine knows
nano ~/opentag-config/opentag.env                                                # set OPENTAG_MQTT_PASSWORD=...
```

The file holds one `KEY=value` per line, no `export`, no quotes, and is never committed (the settings store only the
*names* of these variables). The user accounts are not in it: they are in `~/opentag-config/users.json`, the passwords as hashes.

**3. Run with the file loaded** (`set -a` exports every variable the file defines):

```bash
set -a; . ~/opentag-config/opentag.env; set +a
./target/release/opentag-engine run --config ~/opentag-config
```

**4. For a service that starts on boot** (systemd), install the binary, copy the config to `/etc/opentag` and the secrets to
`/etc/opentag/opentag.env`; the unit `deploy/opentagd.service` reads that file with `EnvironmentFile=`:

```bash
sudo install -m 0755 target/release/opentag-engine /usr/local/bin/opentag-engine
sudo useradd --system --home /var/lib/opentag --shell /usr/sbin/nologin opentag
sudo install -d -m 1775 -o root -g opentag /etc/opentag          # sticky: the UI may replace its config files, never opentag.env
sudo install -m 0600 -o opentag -g opentag ~/opentag-config/opentag.db /etc/opentag/      # with the engine stopped
sudo install -m 0640 -o root -g opentag ~/opentag-config/opentag.env /etc/opentag/opentag.env
sudo /usr/local/bin/opentag-engine user add anna --role admin --config /etc/opentag     # the first account of the service
sudo cp ../deploy/opentagd.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now opentagd
journalctl -u opentagd -f -o cat                    # logs; after editing opentag.env use: sudo systemctl restart opentagd
```

More in [Install and run](https://openscada-projects.github.io/OpenTag/install/).

### Windows 10 or 11 (x64)

1. Install the **Visual Studio Build Tools** (<https://visualstudio.microsoft.com/downloads/>, "Build Tools for Visual Studio")
   with the workload **Desktop development with C++** (the MSVC compiler and a Windows SDK).
2. Install Rust with [rustup](https://rustup.rs/) (`rustup-init.exe`, default options, the `x86_64-pc-windows-msvc` host), and
   install [Git for Windows](https://git-scm.com/download/win).
3. Open a new **PowerShell** window (so that `cargo` is on the `PATH`) and run:

```powershell
git clone https://github.com/openscada-projects/OpenTag
cd OpenTag\engine
cargo build --release --locked
.\target\release\opentag-engine.exe drivers
.\target\release\opentag-engine.exe run --config ..\demo\config
```

### Both systems

- The binary is `engine/target/release/opentag-engine` (`opentag-engine.exe` on Windows). Open <http://127.0.0.1:8080/ui/> once
  it runs and make the first account there; see [Install and quick start](#install-and-quick-start) for `check` and MQTT.
- A first build takes several minutes. Run the tests with `cargo test --locked` (see [CONTRIBUTING.md](CONTRIBUTING.md)).
- A smaller engine with fewer drivers: `cargo build --release --locked --no-default-features --features driver-modbus-tcp`.
- The desktop app in `desktop/` (Tauri) is built separately and needs more packages; on Ubuntu:
  `sudo apt install libwebkit2gtk-4.1-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev libdbus-1-dev file`.
  See [desktop/README.md](desktop/README.md).
- A container image is built with `docker build -t opentag .` from the repository root.

## Guides

From the team behind [OpenEMST](https://openemst.com/open-source/):

- [OpenTag as a KEPServerEX alternative](https://openemst.com/kepserverex-alternative/): what it does and what it doesn't
- [Migrating a KEPServerEX project to MQTT](https://openemst.com/blogs/migrate-kepserverex-to-mqtt/)
- [Modbus to MQTT: publish meter and PLC data](https://openemst.com/blogs/modbus-to-mqtt/)

## Roadmap

16 drivers are built (15 protocols and the simulator, table above); none has been validated on field equipment yet.
Planned, in no fixed order (the full page, with every driver and feature, is the
[roadmap](https://openscada-projects.github.io/OpenTag/roadmap/); the engineering version is [ROADMAP.md](ROADMAP.md)):

- **Drivers:** field checks of the built drivers first (with `opentag-engine field-check`, [how](docs/commissioning/field-check.md)); an OPC DA client on Windows.
- **Servers for SCADA:** an OPC DA bridge on Windows (designed in [RFC 0004](docs/rfc/0004-opc-da-bridge.md), not built); a run of the connection recipes against each real SCADA product.
- **Data features:** more KEPServerEX import coverage (Advanced Tags, alarms, IoT Gateway agents).
- **Operations:** code signing; arm64 deb and rpm packages; mutual TLS between redundant nodes (redundancy itself is built, in beta).
- **Writes:** a live check on a real PLC, writes for more drivers and a fence between two nodes. Writes are built and off by default.

## Contributing, security, license

- [CONTRIBUTING.md](CONTRIBUTING.md) explains how to build and contribute, the
  [coding guidelines](docs/architecture/coding-guidelines.md) how the code is put together and where a new thing goes.
- [SECURITY.md](SECURITY.md) explains how to report a vulnerability privately.
- OpenTag is licensed under the [Apache License 2.0](LICENSE). Copyright the OpenTag contributors.
