# opencap

**opencap** is an open-source industrial connectivity server. It polls PLCs over their native protocols, publishes one JSON
message per device to an MQTT broker, and can serve the same values to SCADA clients over OPC UA. A local outbox keeps
messages while the broker is unreachable, so an outage loses no data. It is one program with a built-in web UI, and it is
designed as an open alternative to KEPServerEX.

**Documentation: <https://openscada-projects.github.io/opencap/>** · [Features](https://openscada-projects.github.io/opencap/features/) · [Build from source](https://openscada-projects.github.io/opencap/build/)

> **Status: early release (1.0.1).** Try it on a test bench first. No driver has been validated on field equipment yet; see the
> table below.

## Features

- **One program, no runtime:** a single `opencap-engine` binary for Linux and Windows, a container image and a desktop app.
- **Many protocols:** Modbus, Allen-Bradley, Siemens S7, Mitsubishi, Omron FINS, DNP3, BACnet/IP, SNMP, IEC 60870-5-104, Beckhoff ADS and OPC UA (table below).
- **MQTT with store-and-forward:** QoS 1 through a local SQLite outbox; messages are deleted only after the broker acknowledges
  them. Retained status topics and a last-will message. Sparkplug B and an IoT Gateway JSON format as options. Each
  outbox has a disk reserve, degraded mode, a size estimate in `opencap check`, and pause, resume and purge for an admin.
- **OPC UA server** for SCADA and HMI clients, with KEPServerEX-style NodeIds (off by default, read-only), session, subscription and item limits, a trusted-clients list and an OPC UA Server settings page.
- **Modbus TCP server, IEC 60870-5-104 server and DNP3 outstation** for SCADA masters (off by default, read-only: every command or control is refused), with [connection recipes per SCADA product](docs/scada/index.md) (written from vendor documentation, not yet run against the products).
- **Checked before it runs:** `opencap-engine check` validates the configuration and prints each device's read plan and
  estimated cycle time before anything goes on the wire.
- **Web UI and API:** a Configuration window (project tree, properties, live values, Quick Client, diagnostics, event log), with
  add, edit and delete of channels, devices and tags, an audit log, health endpoints and Prometheus metrics.
- **Output streams:** several streams to MQTT brokers, web services (HTTP), Kafka, NATS JetStream and rotating files, each selecting tags, choosing its trigger, shaping the message with a template or a jq program and delivering through a store-and-forward outbox, with pause, test message, dead letters, system tags and metrics and a PostgreSQL / MySQL / MariaDB / SQL Server SQL sink (a statement per message); shapes can be templates, jq or sandboxed JavaScript.
- **Alarms, derived tags and a data logger:** limit, digital and rate-of-change alarms; tags computed from other tags; logging to CSV, SQLite or PostgreSQL.
- **PLC writes, off by default:** Modbus TCP, Modbus RTU, MELSEC MC and Logix tags can be written through REST and the web UI, only where the node, the device and the tag are all switched on; every write is range-checked, optionally confirmed by a second person, and audited ([PLC writes](docs/configuration/writes.md)).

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
| `dnp3` | DNP3 master over TCP, read-only | RTUs, IEDs, relays, meters | simulator and opendnp3 only, **field-untested** |
| `bacnet_ip` | BACnet/IP (reads, COV) | building controllers, gateways, routers | simulator and a second BACnet stack only, **field-untested** |
| `snmp` | SNMP v1, v2c, v3 (GET, GETNEXT, walk; read-only) | switches, UPSs, meters, any SNMP agent | simulator and net-snmp `snmpd` only, **field-untested** |
| `iec104` | IEC 60870-5-104 controlling station over TCP (interrogation, spontaneous values, quality and time tags; read-only) | RTUs, substation gateways, protection relays | simulator and lib60870-C only, **field-untested**; no redundancy groups or TLS |
| `enip` | generic EtherNet/IP: assembly instances and CIP attributes (Get_Attribute_Single, Get_Attributes_All; read-only) | drives, I/O blocks, meters, any non-Logix EtherNet/IP device | simulator only, **field-untested**; no independent EtherNet/IP peer was available |
| `ads` | Beckhoff ADS / TwinCAT (reads by symbol or index group; read-only) | TwinCAT 2 and 3 PLCs, CX controllers | simulator, pyads test server and ads-rs only, **field-untested**; symbol upload not checked against an independent server |
| `opcua_client` | OPC UA, polled reads or subscriptions | any OPC UA server | simulator only, **field-untested**; subscriptions tested against opencap's own server only, secure policies untested |
| `simulator` | none (computed values) | demos and testing | built in |

Parameters and address syntax for each driver are in the [driver pages](https://openscada-projects.github.io/opencap/drivers/).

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

The [user guide](https://openscada-projects.github.io/opencap/user-guide/) shows every step with screenshots, from install to the first device.

## Install and quick start

Download the Linux archive from the [releases page](https://github.com/openscada-projects/opencap/releases) (a Windows MSI that installs the service, a Windows zip,
desktop installers and the container image `ghcr.io/openscada-projects/opencap` are there too), and install an MQTT broker
(for a test: `sudo apt install mosquitto mosquitto-clients`).

```bash
tar xzf opencap-engine-*-linux-x86_64.tar.gz && cd opencap-engine-*-linux-x86_64
./opencap-engine check --config example-config -v        # validate; prints the read plan
OPENCAP_API_TOKEN=<secret> ./opencap-engine run --config example-config
```

No PLC is needed: the example config uses two simulated devices. In another terminal:

```bash
mosquitto_sub -h 127.0.0.1 -t '#' -v        # the data
curl localhost:8080/health/ready            # 200 once every device has finished a cycle
```

Open <http://127.0.0.1:8080/ui/> and log in with the token.

<img src="docs/assets/guide/t-check.png" width="640" alt="opencap-engine check output">

<img src="docs/assets/guide/t-mqtt.png" width="640" alt="A data message on MQTT">
 To connect a real PLC, copy `quickstart/config-modbus` (or run `opencap-engine init`), edit `project.json` or use the web UI,
and try it with `./opencap-engine read "<channel>/<device>" --config <dir>` before `run`. The
[user guide](https://openscada-projects.github.io/opencap/user-guide/) walks through it; running as a service (systemd,
Windows service, Docker) is in [Install and run](https://openscada-projects.github.io/opencap/install/).

## Build from source

The engine is Rust (edition 2021, Rust 1.85 or newer) in `engine/`. Every dependency, including libplctag, is vendored or
fetched by Cargo, so a plain `cargo build` is enough once a Rust toolchain and a C compiler are installed. The result is one
binary, `opencap-engine`, with the web UI built in.

### Ubuntu (or Debian)

```bash
sudo apt update
sudo apt install -y build-essential pkg-config git curl      # C compiler for the bundled SQLite and libplctag
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh   # installs rustup and the stable Rust toolchain
source "$HOME/.cargo/env"
```

```bash
git clone https://github.com/openscada-projects/opencap && cd opencap/engine
cargo build --release --locked
./target/release/opencap-engine drivers                              # the drivers this build has
./target/release/opencap-engine run --config ../demo/config          # two simulated devices
```

#### Set the token, open the UI and connect MQTT (Ubuntu)

**1. Set the API token.** The token is the admin password of the web UI and the API. The quickest way: start the engine
without a token, open <http://127.0.0.1:8080/ui/> and the **First-time setup** page sets the token and the MQTT broker for you
(they are kept in `opencap.ui.env` next to `node.yaml`; [details](https://openscada-projects.github.io/opencap/web-ui/#first-login-set-the-token-and-the-mqtt-broker-in-the-ui)).
Or choose a secret yourself and give it to the engine
in the environment variable `OPENCAP_API_TOKEN` when you start it (stop the engine from the step above with Ctrl+C first):

```bash
export OPENCAP_API_TOKEN="$(openssl rand -hex 24)"      # or any secret you choose
echo "$OPENCAP_API_TOKEN"                                # copy it, you paste it into the login page
./target/release/opencap-engine run --config ../demo/config
```

Without a token the UI is read-only and answers only on `localhost`. The token is never written to a config file. For several
users, named admin and viewer tokens go under `api.tokens` in `node.yaml`
([Web UI guide](https://openscada-projects.github.io/opencap/web-ui/#tokens-and-roles)).

**2. Open the UI.** In a browser on the same machine open <http://127.0.0.1:8080/ui/>, paste the token on the login page and
choose **Log in**. The token stays in that browser tab only. To open the UI from another computer, set `api.bind: 0.0.0.0` in
`node.yaml` (the engine then insists on a token) and browse to `http://<server-ip>:8080/ui/`.

**3. Connect to an MQTT broker.** The broker's address is a setting of this machine, so it is set in `node.yaml` (in the
config folder, `../demo/config/node.yaml` here), not in the web UI. The UI shows whether the broker is reachable: the **MQTT
link** on the Dashboard turns to *connected*. For a local test broker (`sudo apt install -y mosquitto mosquitto-clients`):

```yaml
mqtt:
  host: 127.0.0.1          # your broker's address
  port: 1883
  client_id: opencap-demo
  username: opencap        # only if the broker needs a login
```

Put the broker password in the environment variable `OPENCAP_MQTT_PASSWORD`, never in the file, then restart the engine (or
choose **Reload** in the UI, or `curl -X POST -H "Authorization: Bearer $OPENCAP_API_TOKEN" localhost:8080/reload`). Check the
data with `mosquitto_sub -h 127.0.0.1 -t '#' -v`. In the UI, **Output streams** can send selected tags to further MQTT brokers
(and to HTTP and files) once those connections are defined in `node.yaml`
([Output streams](https://openscada-projects.github.io/opencap/configuration/streams/)).

#### Start without the demo, with permanent secrets (Ubuntu)

The demo config has two simulated devices. To start with your own project, let the engine write an empty one, and keep the
secrets in a file so you don't export them in every terminal. The engine does not read a `.env` file by itself on Linux: you
load the file into its environment (below), or systemd does it for the service.

**1. Create an empty project** (add channels and devices later in the UI, **Project** tab; `init` refuses a folder that
already has a configuration). Edit the `mqtt:` block of the new `node.yaml` as in step 3 above.

```bash
./target/release/opencap-engine init --config ~/opencap-config --instance plant-1
```

**2. Write the secrets once**, in a file outside the repository that only you can read:

```bash
install -m 0600 ../deploy/opencap.env.example ~/opencap-config/opencap.env      # a template with the names the engine knows
echo "OPENCAP_API_TOKEN=$(openssl rand -hex 24)" >> ~/opencap-config/opencap.env
nano ~/opencap-config/opencap.env                                                # set OPENCAP_MQTT_PASSWORD=...; delete the empty OPENCAP_API_TOKEN= line
```

The file holds one `KEY=value` per line, no `export`, no quotes, and is never committed (`node.yaml` stores only the
*names* of these variables). Keep your token from this file: `grep OPENCAP_API_TOKEN ~/opencap-config/opencap.env`.

**3. Run with the file loaded** (`set -a` exports every variable the file defines):

```bash
set -a; . ~/opencap-config/opencap.env; set +a
./target/release/opencap-engine run --config ~/opencap-config
```

**4. For a service that starts on boot** (systemd), install the binary, copy the config to `/etc/opencap` and the secrets to
`/etc/opencap/opencap.env`; the unit `deploy/opencapd.service` reads that file with `EnvironmentFile=`:

```bash
sudo install -m 0755 target/release/opencap-engine /usr/local/bin/opencap-engine
sudo useradd --system --home /var/lib/opencap --shell /usr/sbin/nologin opencap
sudo install -d -m 1775 -o root -g opencap /etc/opencap          # sticky: the UI may replace its config files, never opencap.env
sudo install -m 0640 -o opencap -g opencap ~/opencap-config/node.yaml ~/opencap-config/project.json /etc/opencap/
sudo install -m 0640 -o root -g opencap ~/opencap-config/opencap.env /etc/opencap/opencap.env
sudo cp ../deploy/opencapd.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now opencapd
journalctl -u opencapd -f -o cat                    # logs; after editing opencap.env use: sudo systemctl restart opencapd
```

More in [Install and run](https://openscada-projects.github.io/opencap/install/).

### Windows 10 or 11 (x64)

1. Install the **Visual Studio Build Tools** (<https://visualstudio.microsoft.com/downloads/>, "Build Tools for Visual Studio")
   with the workload **Desktop development with C++** (the MSVC compiler and a Windows SDK).
2. Install Rust with [rustup](https://rustup.rs/) (`rustup-init.exe`, default options, the `x86_64-pc-windows-msvc` host), and
   install [Git for Windows](https://git-scm.com/download/win).
3. Open a new **PowerShell** window (so that `cargo` is on the `PATH`) and run:

```powershell
git clone https://github.com/openscada-projects/opencap
cd opencap\engine
cargo build --release --locked
.\target\release\opencap-engine.exe drivers
.\target\release\opencap-engine.exe run --config ..\demo\config
```

### Both systems

- The binary is `engine/target/release/opencap-engine` (`opencap-engine.exe` on Windows). Open <http://127.0.0.1:8080/ui/> once
  it runs; see [Install and quick start](#install-and-quick-start) for the token, `check` and MQTT.
- A first build takes several minutes. Run the tests with `cargo test --locked` (see [CONTRIBUTING.md](CONTRIBUTING.md)).
- A smaller engine with fewer drivers: `cargo build --release --locked --no-default-features --features driver-modbus-tcp`.
- The desktop app in `desktop/` (Tauri) is built separately and needs more packages; on Ubuntu:
  `sudo apt install libwebkit2gtk-4.1-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev libdbus-1-dev file`.
  See [desktop/README.md](desktop/README.md).
- A container image is built with `docker build -t opencap .` from the repository root.

## Guides

From the team behind [OpenEMST](https://openemst.com/open-source/):

- [opencap as a KEPServerEX alternative](https://openemst.com/kepserverex-alternative/): what it does and what it doesn't
- [Migrating a KEPServerEX project to MQTT](https://openemst.com/blogs/migrate-kepserverex-to-mqtt/)
- [Modbus to MQTT: publish meter and PLC data](https://openemst.com/blogs/modbus-to-mqtt/)

## Roadmap

16 drivers are built (15 protocols and the simulator, table above); none has been validated on field equipment yet.
Planned, in no fixed order (the full page, with every driver and feature, is the
[roadmap](https://openscada-projects.github.io/opencap/roadmap/); the engineering version is [ROADMAP.md](ROADMAP.md)):

- **Drivers:** field checks of the built drivers first (with `opencap-engine field-check`, [how](docs/commissioning/field-check.md)); an OPC DA client on Windows.
- **Configuration:** edit the device map and overrides in the web UI.
- **Servers for SCADA:** an OPC DA bridge on Windows (designed in [RFC 0004](docs/rfc/0004-opc-da-bridge.md), not built); a run of the connection recipes against each real SCADA product.
- **Data features:** more KEPServerEX import coverage (Advanced Tags, alarms, IoT Gateway agents); a reset action for totalizers.
- **Operations:** code signing; arm64 deb and rpm packages; mutual TLS between redundant nodes (redundancy itself is built, in beta).
- **Writes:** a live check on a real PLC, writes for more drivers and a fence between two nodes. Writes are built and off by default.

## Contributing, security, license

- [CONTRIBUTING.md](CONTRIBUTING.md) explains how to build and contribute.
- [SECURITY.md](SECURITY.md) explains how to report a vulnerability privately.
- opencap is licensed under the [Apache License 2.0](LICENSE). Copyright the opencap contributors.
