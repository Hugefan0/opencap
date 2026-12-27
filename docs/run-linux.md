# Running the Rust engine on Linux

A one-page guide for trying `opentag-engine` on a Linux x86_64 machine, for example against a real PLC.
The engine reads PLCs. PLC writes are built in but **off by default** ([PLC writes](configuration/writes.md)).
To keep it running, install it [as a service](#as-a-service).

## Get the binary

Take `opentag-engine-X.Y.Z-linux-x86_64.tar.gz` from the [releases](https://github.com/openscada-projects/OpenTag/releases): the
binary, `LICENSE`, `NOTICE` and `example-config/` (two simulated devices). `SHA256SUMS` is next to it.

For a build that is not released, start the **Release** workflow by hand (Actions → Release → Run workflow, *dry run* on). The run
publishes nothing and attaches the same archive as the artifact `engine-linux-x86_64`; its summary lists the SHA-256 sums.
There is no aarch64 binary: use the container image (it is built for arm64 too), or build on the machine
(`cargo build --release --manifest-path engine/Cargo.toml -p opentag-engine`).

```bash
sha256sum opentag-engine-*-linux-x86_64.tar.gz      # compare with SHA256SUMS, or with the run's summary
tar xzf opentag-engine-*-linux-x86_64.tar.gz && cd opentag-engine-*-linux-x86_64
./opentag-engine --version
./opentag-engine drivers          # JSON: which drivers this build implements
```

You also need an MQTT broker. For a quick test: `sudo apt install mosquitto mosquitto-clients` (listens on 1883).

## Step 0: no PLC needed

```bash
./opentag-engine check --config example-config -v        # validate; prints the block plan and cycle time
./opentag-engine run   --config example-config           # poll, publish to MQTT, serve the API and web UI
mosquitto_sub -h 127.0.0.1 -t '#' -v                     # in another terminal: the data
curl localhost:8080/health/ready                         # 200 once every device has finished a cycle
```

Stop with Ctrl-C (clean stop: `offline` on the status topic, PLC connections closed). `SIGHUP` reloads the config.
The web UI is at `http://127.0.0.1:8080/ui/`. The first time it asks for a user name and a password for you, the first admin.

## The config directory

A project: `project.json` (channels, devices, tags and the publish names) and `node.yaml` (MQTT, API, payload;
every key optional). Start with `./opentag-engine init --config mycfg` (an empty project) or copy `example-config`,
then add devices in the web UI. The first start moves files that are there into the database `opentag.db`, and from then on the configuration is
changed in the web UI or with `opentag-engine config`
([where it is kept](configuration/index.md#where-it-is-kept)). The directory must be
writable for the user that runs the engine. Device ids are `<channel>/<device>`.

## Your PLC over Modbus TCP

Before the first start, in `mycfg/project.json`, put a device like this in a channel's `devices` (with its `sub_device_id` in `publish`),
or create it in the web UI:

```json
{"id": "Plant/PLC1", "channel": "Plant", "name": "PLC1", "driver": "modbus_tcp",
 "host": "192.0.2.20", "port": 502, "params": {},
 "scan_ms": 1000, "min_scan_ms": 500, "timeout_ms": 3000, "retries": 2,
 "demote_after": 3, "demote_for_ms": 30000, "enabled": true,
 "publish": {"sub_device_id": "PLANT_PLC_1", "mode": "interval", "interval_ms": 2000, "heartbeat_ms": 300000,
             "env": "test", "format": "subdevice_json"},
 "tags": [{"name": "Reg1", "address": "400001", "dtype": "uint16"},
          {"name": "Reg2", "address": "400002", "dtype": "int16"}]}
```

Address `400001` is holding register 1; `dtype` is `uint16`, `int16`, `uint32`, `float32` and so on.

```bash
./opentag-engine check --config mycfg -v                 # the read plan
./opentag-engine read "Plant/PLC1" --config mycfg        # one read, values on stdout, no MQTT
./opentag-engine run --config mycfg                      # poll and publish
```

## Your PLC over OPC UA

Same, with `"driver": "opcua_client"`, `"port": 4840`,
`"params": {"security_policy": "None", "message_mode": "None"}` and OPC UA node ids as tag addresses
(`ns=2;s=Name` or `i=1234`). The tag `{"name": "ServerState", "address": "i=2259", "dtype": "int32"}` is the
server's own state and exists on any OPC UA server. The client polls by default; `"update_mode": "subscribe"` uses
subscriptions instead; policy `None` is the tested path, secure policies against a real PLC are untested.

## MQTT broker

```yaml
# node.yaml
mqtt:
  host: 192.0.2.10      # the broker
  port: 1883              # 8883 with tls: true
  username: opentag
  password_env: OPENTAG_MQTT_PASSWORD
```

The password comes from the environment (`export OPENTAG_MQTT_PASSWORD=...`), never from the file. Data goes to
`<topic_prefix>/<channel>/<device>/data` (default prefix `opentag`).

## Outage test (store-and-forward)

With `run` active: stop the broker (`sudo systemctl stop mosquitto`), wait 30 seconds, start it again. The data
from the gap arrives afterwards. The outbox is `data/saf.sqlite`, relative to the working directory.

## User accounts

The API listens on `127.0.0.1:8080` by default (`api.bind`, `api.port`). Until there is an account it can be read there and changes
nothing, and on another address it answers `/health` and `/metrics` only. Without a browser on the machine:

```bash
./opentag-engine user add anna --role admin --config mycfg       # asks for a password
curl -u anna localhost:8080/api/v1/channels
```

More: [User accounts](configuration/users.md).

## As a service

The `.deb` and the `.rpm` of a release install the engine as the systemd service `opentagd`, with its user, a first config in
`/etc/opentag` and the secrets in `/etc/opentag/opentag.env`:

```bash
sudo apt install ./opentag-engine-*-linux-amd64.deb      # or: sudo dnf install ./opentag-engine-*.x86_64.rpm
sudoedit /etc/opentag/opentag.env                        # OPENTAG_MQTT_PASSWORD
sudo opentag-engine user add anna --role admin --config /etc/opentag     # the first account; asks for a password
sudo systemctl enable --now opentagd
journalctl -u opentagd -f -o cat                         # JSON lines
sudo systemctl reload opentagd                           # re-read the config, restart only what changed
```

From the archive or your own build, put the binary in `/usr/local/bin` and use the unit
[`deploy/opentagd.service`](../deploy/opentagd.service): the steps, the hardening and the file permissions are in
[Deploying OpenTag](deployment.md#rust-engine-opentag-engine-as-a-service).

## When something fails

Send the terminal output of `check`, `read` and the first 30 lines of `run`, plus
`curl -u anna localhost:8080/api/v1/support` or `./opentag-engine info --config mycfg` (safe to paste: they hide addresses).
