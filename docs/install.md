# Install and run

OpenTag is one program, `opentag-engine`. It needs:

- **a config directory** with the database `opentag.db` ([Configuration](configuration/index.md));
  `opentag-engine init --config <dir>` writes a new one;
- **a writable working directory** for the store-and-forward outbox. `saf.path` defaults to
  `data/saf.sqlite`, relative to the working directory. Keep it on persistent storage: it holds every
  message the broker has not acknowledged yet;
- **secrets in environment variables**: the config files only name the variables
  (`mqtt.password_env`). A template is `deploy/opentag.env.example` in the
  repository;
- **a first account** for the web UI, a user name with a password: you make it in the browser on the same computer, or with
  `opentag-engine user add` ([User accounts](configuration/users.md)). Polling and publishing do not wait for it;
- **network access** to your PLCs, the MQTT broker and, if you use it, the API port.

Pick one way to run it. All of them restart it on failure, keep the JSON logs on the platform's log
system and stop it cleanly (`offline` is published on the status topic and PLC connections are closed).

## Download

Each release lists these files:

| File | For |
|---|---|
| `opentag-engine-X.Y.Z-linux-x86_64.tar.gz` | Linux x86_64 |
| `opentag-engine-X.Y.Z-linux-amd64.deb`, `opentag-engine-X.Y.Z-1.x86_64.rpm` | Debian, Ubuntu, Fedora, RHEL and relatives: installs the service, [Linux packages](#linux-deb-and-rpm) |
| `opentag-engine-X.Y.Z-windows-x86_64.msi` | Windows x86_64: installs the service, [Install on Windows](install-windows.md) |
| `opentag-engine-X.Y.Z-windows-x86_64.zip` | Windows x86_64, portable (service scripts included) |
| `opentag-desktop` installers (`.msi`, `.deb`, `.AppImage`) | the desktop app, see below |
| `ghcr.io/openscada-projects/opentag:X.Y.Z` | container image |
| `SHA256SUMS`, SBOMs | verification and inventory |

Check the download against `SHA256SUMS` before you run it.

## Linux: deb and rpm

```bash
sudo apt install ./opentag-engine-*-linux-amd64.deb          # Debian, Ubuntu
sudo dnf install ./opentag-engine-*.x86_64.rpm               # Fedora, RHEL, Rocky, Alma
```

The package installs `/usr/bin/opentag-engine`, the systemd service `opentagd`
(`/usr/lib/systemd/system/opentagd.service`), the `opentag` service user, a first config in
`/etc/opentag/` (written by `opentag-engine init`, only when none is there), a secrets file
`/etc/opentag/opentag.env` (mode 0640, from the template) and the working directory
`/var/lib/opentag` with the outbox. An example project is in `/usr/share/opentag/example-config`.
The service is **not started** by the install. Set the broker, make the first account, then start it:

```bash
sudo opentag-engine config set mqtt.host 192.0.2.5 --config /etc/opentag   # your broker; the same for mqtt.port, mqtt.username
sudoedit /etc/opentag/opentag.env                            # OPENTAG_MQTT_PASSWORD, if the broker wants one
sudo opentag-engine user add anna --role admin --config /etc/opentag       # asks for a password
sudo systemctl enable --now opentagd
journalctl -u opentagd -f -o cat
```

Open <http://127.0.0.1:8080/ui/> and sign in. (With a browser on that computer you can leave out `user add` and the broker: the web UI asks
for both the first time.) To open it from other computers: [On the network](configuration/users.md#on-the-network).

An upgrade keeps your config, accounts and secrets and restarts a running service (from release 1.0.1 it does not:
[Upgrading from opencap](#upgrading-from-opencap)). `apt remove` /
`dnf remove` keep `/etc/opentag`, `/var/lib/opentag` (the outbox holds messages the broker has not
acknowledged) and the user; `apt purge` deletes them. CI installs, upgrades, removes and purges both
packages on every change to `deploy/linux/` ([linux-packages.yml](https://github.com/openscada-projects/OpenTag/blob/main/.github/workflows/linux-packages.yml));
amd64 only so far, and neither package is signed.

## Linux: tarball

```bash
tar xzf opentag-engine-*-linux-x86_64.tar.gz && cd opentag-engine-*-linux-x86_64
./opentag-engine --version
./opentag-engine drivers                         # which drivers this build has
./opentag-engine check --config example-config -v
./opentag-engine run --config example-config
```

The archive holds the binary, `LICENSE`, `NOTICE` and `example-config/` (two simulated devices).
You also need an MQTT broker; for a test, `sudo apt install mosquitto mosquitto-clients`.
Open <http://127.0.0.1:8080/ui/> on the same computer for the web UI. The first time it asks for a user name and a password for you, the first
admin. Stop with Ctrl-C.

![Output of opentag-engine drivers](assets/guide/t-drivers.png)
*`drivers` lists what this build can talk to.*

![Output of opentag-engine check](assets/guide/t-check.png)
*`check` before `run`: the read plan and cycle-time estimate.*

![Health endpoint](assets/guide/t-health.png)
*Once `run` is up, `/health/ready` answers 200.*

![Login page](assets/guide/01-login.png)
*The web UI asks for a user name and a password.*

Until there is an account, the web UI and the API answer on this computer only and change nothing. On a computer without a browser:
`./opentag-engine user add anna --role admin --config example-config`. More people, scripts, a forgotten password:
[User accounts](configuration/users.md).

### As a systemd service

```bash
sudo install -m 0755 opentag-engine /usr/local/bin/opentag-engine
sudo useradd --system --home /var/lib/opentag --shell /usr/sbin/nologin opentag
sudo install -d -m 0750 -o opentag -g opentag /var/lib/opentag
# sticky: the engine may replace its config files, never opentag.env, which stays root's
sudo install -d -m 1775 -o root -g opentag /etc/opentag
sudo install -m 0664 -o opentag -g opentag example-config/project.json example-config/node.yaml /etc/opentag/
sudo install -m 0640 -o root -g opentag /dev/null /etc/opentag/opentag.env
echo 'OPENTAG_MQTT_PASSWORD=<the password of the broker>' | sudo tee /etc/opentag/opentag.env >/dev/null     # if it wants one
sudo /usr/local/bin/opentag-engine user add anna --role admin --config /etc/opentag     # the first account; asks for a password
sudo cp deploy/opentagd.service /etc/systemd/system/      # from the repository, or write the unit below
sudo systemctl daemon-reload && sudo systemctl enable --now opentagd
journalctl -u opentagd -f -o cat
```

The unit uses `Type=notify`: `systemctl start` waits until the config has loaded and the API
listens, and fails if the config does not load. `systemctl reload opentagd` sends SIGHUP, which
re-reads the config and restarts only the channels that changed. The essential lines:

```ini
[Service]
Type=notify
User=opentag
EnvironmentFile=-/etc/opentag/opentag.env
WorkingDirectory=/var/lib/opentag
ExecStart=/usr/local/bin/opentag-engine run --config /etc/opentag
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure
RestartSec=5
TimeoutStopSec=30
```

## Windows

Run the MSI (`msiexec /i opentag-engine-X.Y.Z-windows-x86_64.msi /qn`): it installs the service
`opentag-engine` (automatic start, restart on failure, LocalService), creates `C:\ProgramData\opentag` with
restricted permissions and a Start menu entry for the web UI. The zip does the same with
`install-service.cmd`. Upgrades keep the config and the outbox (from release 1.0.1 you
[copy them over](#from-opencap-on-windows)); an uninstall keeps `C:\ProgramData\opentag`
unless you pass `REMOVEDATA=1`. Everything, including accounts, ACLs, logs, the firewall option and
`opentag-engine.exe service start|stop|status`: [Install on Windows](install-windows.md).

## Docker

After the container is up, the web UI is at `http://<host>:8080/ui/`:

![The web UI after login](assets/guide/03-project-tree.png)


```bash
docker run -d --name opentag --restart unless-stopped \
  -v "$PWD/config:/opentag/config:ro" \
  -v opentag-data:/opentag/data \
  --env-file /etc/opentag/opentag.env \
  -p 127.0.0.1:8080:8080 \
  ghcr.io/openscada-projects/opentag:X.Y.Z
```

The image runs as the non-root user `opentag` (uid 10001). Its entrypoint is `opentag-engine` and
the default command is `run --config /opentag/config`.

| Path in the container | Content |
|---|---|
| `/opentag/config` | the config files. Mount read-only (`:ro`), or read-write and owned by uid 10001 if you edit the configuration in the web UI |
| `/opentag/data` | the outbox `saf.sqlite`, the audit log and the user accounts; a named volume or a directory owned by uid 10001 |

- **PLC writes in a container.** With the config folder mounted read-only, the [kill switch](configuration/writes.md#4-the-kill-switch) holds
  only until the container is started again. For a stop that stays, create the file `writes.disabled` in that folder on the host, or mount
  the folder read-write on a node that writes to PLCs.

- **API and first account.** `api.bind: 127.0.0.1` is reachable only from inside the container, and no browser is in there to make the
  first account. So put this into the `node.yaml` of the mounted folder:

  ```yaml
  api:
    bind: 0.0.0.0
    users_file: /opentag/data/users.json      # on the data volume, since the config is mounted read-only
  ```

  and `OPENTAG_ADMIN_PASSWORD=<10 characters or more>` into the env file. Then sign in as `admin` with that password
  ([Containers](configuration/users.md#containers)). Publish the port on the host's loopback or a VPN address only.
- **Editing in the web UI** needs a writable config mount: `sudo chown -R 10001:10001 config` and
  no `:ro`. The first start then moves the two files into the database `opentag.db`
  ([where the configuration is kept](configuration/index.md#where-it-is-kept)). With `:ro` the engine reads the files, and the UI turns editing off and configuration writes answer 503.
- **Live values** use a WebSocket on the API port. A reverse proxy must pass the upgrade headers and
  keep the `Host` header, or list the public origin in `api.cors_origins` ([On the network](configuration/users.md#on-the-network)).
- **Serial ports.** Pass the device and its group:
  `--device /dev/ttyUSB0:/dev/ttyUSB0 --group-add "$(getent group dialout | cut -d: -f3)"`. Serial-over-TCP gateways need no device.
- **Health check.** The image runs `opentag-engine healthcheck`, which probes `/health/live`. If you
  change `api.port`, set `OPENTAG_HEALTH_URL`.
- **Other commands:** `docker run --rm -v "$PWD/config:/opentag/config:ro" <image> check`.
- **Reload:** `docker kill --signal HUP opentag`. **Stop:** `docker stop` (SIGTERM; the engine stops
  within about ten seconds).

## Desktop app

The desktop app (Linux `.AppImage` and `.deb`, Windows `.msi`) brings an engine that runs as long as the app does, keeps a
list of engines on other computers, says how each of them is and opens its web UI in a window. The engine it brings along needs no
sign-in. The passwords for the others are in the keychain of the
system, never in a file. The `.deb` can be installed beside the engine's own package. See
[the web UI guide](web-ui.md#desktop-app).

## Upgrade, back up, uninstall

- **Upgrade:** stop the engine, replace the binary (or pull the new image), start it. Run
  `check` against your config first. The [release notes](releases.md) say what to look at; from a version with API tokens see
  [From API tokens to user accounts](releases.md#from-api-tokens-to-user-accounts), also for the way back. Release 1.0.1 was called
  opencap, and from there you copy your files over: [Upgrading from opencap](#upgrading-from-opencap).
- **Back up:** the config directory (with `users.json`, the user accounts) and the outbox (`data/`). `GET /api/v1/project?download=true`
  returns the project alone.
- **Uninstall:** stop the engine and delete the binary. The config and outbox stay where you put them.

## Upgrading from opencap

OpenTag was called opencap up to release 1.0.1, and every name changed with the project. Installing the new version is therefore only half of
this upgrade: **it starts with an empty project of its own and does not look into the folders of opencap.** You copy your configuration and
your data over once, as below. The format of the files is the same. Later upgrades keep both by themselves.

| What | opencap 1.0.1 | OpenTag |
|---|---|---|
| Linux program | `/usr/local/bin/opencap-engine`, from the archive (there was no package) | `/usr/bin/opentag-engine` from the package, `/usr/local/bin/opentag-engine` from the archive |
| Linux service and user | `opencapd`, `opencap` | `opentagd`, `opentag` |
| Linux config and working directory | `/etc/opencap`, `/var/lib/opencap` | `/etc/opentag`, `/var/lib/opentag` |
| Windows service and data | `opencap-engine`, `C:\ProgramData\opencap` | `opentag-engine`, `C:\ProgramData\opentag` |
| Container image and paths | `ghcr.io/openscada-projects/opencap`, `/opencap/config`, `/opencap/data` | `ghcr.io/openscada-projects/opentag`, `/opentag/config`, `/opentag/data` |
| Environment file | `opencap.env` | `opentag.env` |
| Environment variables | `OPENCAP_*` (for example `OPENCAP_MQTT_PASSWORD`) | `OPENTAG_*` (`OPENTAG_MQTT_PASSWORD`) |

`node.yaml` and `project.json` name the variables that hold the passwords and tokens, so the new names belong in these two files as well as in
the environment file. The commands below change all three. A tag or an address with `OPENCAP_` in its name stays as it is.

### Names that other systems see

These defaults changed too. If the receivers of your data are not to notice the upgrade, put the old values into the copied `node.yaml`
**before the new version starts with it**: only those that you use and that are not in the file already.

**Write each one below the section that is there, and do not paste the block as it is.** When `mqtt:` is in the file twice, the engine takes
only the second one. The address of your broker is gone then, and neither the engine nor `check` says so.

```yaml
instance: opencap-1                 # MQTT client ID, part of the status topic, Sparkplug edge node
mqtt:
  topic_prefix: opencap
sparkplug:
  group_id: opencap
opcua_server:
  endpoint: opc.tcp://127.0.0.1:4840/opencap
  server_name: opencap
  application_uri: urn:opencap:server
  namespace_uri: urn:opencap        # a client that stores NodeIds with this URI has to browse again when it changes
```

- **OPC UA certificates** that 1.0.1 made name the old application URI. As long as you keep them, keep `application_uri` of the server
  above, and give a device with a client certificate `"application_uri": "urn:opencap:client"` in its `params`.
- **Data logger:** in a SQLite, PostgreSQL or ODBC database the logger keeps its position in a table of its own. It was
  `opencap_logger_state` and is `opentag_logger_state` now. Rename it before the first start (with SQLite in the copied file), or rows that are
  in the database already can be written once more: `ALTER TABLE opencap_logger_state RENAME TO opentag_logger_state`, in SQL Server
  `EXEC sp_rename 'opencap_logger_state', 'opentag_logger_state'`.
- **`FirmVersion`** in the payload, `version` in `/health` and the system tag `_Version` begin with `opentag-` in place of `opencap-`. There is
  no setting for it.

### From opencap on Linux

Stop opencap and install the package of the new version. The package does not start its service. Do not start it yourself yet, and make
no account.

```bash
sudo systemctl disable --now opencapd
sudo apt install ./opentag-engine-*-linux-amd64.deb       # Fedora, RHEL: sudo dnf install ./opentag-engine-*.x86_64.rpm
```

(With the archive in place of the package: only the lines of [As a systemd service](#as-a-systemd-service) that install the program, the
user and the unit, then `sudo systemctl daemon-reload`. The program is `/usr/local/bin/opentag-engine` then, also in the command below.)

Put your files in the place of the empty project that the package wrote, with the new names and owners:

```bash
test -d /etc/opencap && sudo rm -rf /etc/opentag /var/lib/opentag     # the empty project of the new version
sudo cp -r /etc/opencap/. /etc/opentag
sudo cp -r /var/lib/opencap/. /var/lib/opentag            # the outbox, the alarms, the audit log
sudo mv /etc/opentag/opencap.env /etc/opentag/opentag.env
sudo sed -i 's/^OPENCAP_/OPENTAG_/' /etc/opentag/opentag.env
sudo sed -i -e '/_env/s/OPENCAP_/OPENTAG_/g' \
  -e 's#/etc/opencap#/etc/opentag#g; s#/var/lib/opencap#/var/lib/opentag#g' /etc/opentag/node.yaml /etc/opentag/project.json
sudo chown -R opentag:opentag /etc/opentag /var/lib/opentag
sudo chown root:opentag /etc/opentag /etc/opentag/opentag.env     # opentag.env stays root's
sudo chmod 1775 /etc/opentag                              # the engine may replace its config files, never opentag.env
sudo chmod 640 /etc/opentag/opentag.env
sudo chmod 750 /var/lib/opentag
```

If you never had an `opencap.env`, the commands that name it or `opentag.env` report a missing file, which does no harm.

Now is the time for the [old names](#names-that-other-systems-see): `sudoedit -u opentag /etc/opentag/node.yaml`. If you changed the unit
`opencapd`, for a serial port for example, make the same change with `sudo systemctl edit opentagd`. If you put the user `opencap` into a
group such as `dialout`, or gave it folders outside of these two, do that for the user `opentag` too. Then:

```bash
sudo opentag-engine check --config /etc/opentag           # if it says that API tokens are still needed: the first start uses them
sudo systemctl enable --now opentagd
journalctl -u opentagd -f -o cat
```

Sign in to the web UI as `admin`. The password is your old API token
([From API tokens to user accounts](releases.md#from-api-tokens-to-user-accounts)). If opencap had none, the web UI on that computer asks for the
[first account](configuration/users.md#the-first-account). The messages that waited in the outbox are sent now.

The old installation is still complete, so `sudo systemctl disable --now opentagd` and `sudo systemctl enable --now opencapd` go back to it.
It sends the messages of its own outbox once more, and a table that you renamed in a database server needs its old name again. When you are
sure of the new installation, delete the old one:

```bash
sudo rm -rf /usr/local/bin/opencap-engine /etc/systemd/system/opencapd.service /etc/systemd/system/opencapd.service.d
sudo systemctl daemon-reload
sudo rm -rf /etc/opencap /var/lib/opencap
sudo userdel opencap
```

### From opencap on Windows

1. **Only if you installed 1.0.1 from the zip:** run its `uninstall-service.cmd` as administrator, in the folder of the old zip.
2. **Install the new version:** the MSI, or the zip with its `install-service.cmd`. The new MSI removes the program and the service of the old
   MSI by itself and leaves `C:\ProgramData\opencap` alone. With the new zip, uninstall the old MSI first (Settings > Apps). Both start the
   new service `opentag-engine` with an empty project in `C:\ProgramData\opentag`. If the old service ran as another account than
   LocalService, name that account again: `SERVICE_ACCOUNT` and `SERVICE_PASSWORD` for the MSI, `--account` and `--password` for the script.
3. **Put your files in the place of the empty project,** in a PowerShell window opened as administrator:

```powershell
$old = "$env:ProgramData\opencap"
$new = "$env:ProgramData\opentag"
Stop-Service opentag-engine
if (Test-Path "$old\config") {
  Remove-Item "$new\config\*", "$new\data\*" -Recurse -Force    # the empty project of the new version
}
Copy-Item "$old\config\*" "$new\config" -Recurse
Copy-Item "$old\data\*" "$new\data" -Recurse                    # the outbox, the alarms, the audit log
if (Test-Path "$old\opencap.env") {
  $text = [IO.File]::ReadAllText("$old\opencap.env") -creplace '(?m)^(\s*(?:export )?)OPENCAP_', '$1OPENTAG_'
  [IO.File]::WriteAllText("$new\opentag.env", $text)
}
foreach ($file in (Get-Item "$new\config\node.yaml", "$new\config\project.json").FullName) {
  $text = [IO.File]::ReadAllText($file) -creplace '(_env"?\s*:\s*["'']?)OPENCAP_', '$1OPENTAG_'
  $text = $text -replace '(ProgramData[\\/]+)opencap', '$1opentag'
  [IO.File]::WriteAllText($file, $text)
}
```

Do not leave out `Remove-Item`: the first start of the new service wrote a list of accounts (`users.json`), and with that one left in the
folder your old API token becomes no account. Now is the time for the [old names](#names-that-other-systems-see) in
`C:\ProgramData\opentag\config\node.yaml`. Then:

```powershell
Start-Service opentag-engine
Get-Content "$env:ProgramData\opentag\logs\opentag-engine.log" -Tail 20
```

Sign in to the web UI as `admin`. The password is your old API token
([From API tokens to user accounts](releases.md#from-api-tokens-to-user-accounts)). If opencap had none, the web UI on that computer asks for the
[first account](configuration/users.md#the-first-account).

To go back, uninstall the new version and install 1.0.1 again: it finds its files in `C:\ProgramData\opencap`. When you are sure of the new
version, delete that folder: the old passwords and tokens are in it.

### From opencap in a container

Stop the old container and make a changed copy of the configuration and of the environment file:

```bash
docker stop opencap
sudo cp -a config config-opentag
sudo mkdir -p /etc/opentag
sudo cp -p /etc/opencap/opencap.env /etc/opentag/opentag.env     # who could read the old file can read this one
sudo sed -i 's/^OPENCAP_/OPENTAG_/' /etc/opentag/opentag.env
sudo sed -i -e '/_env/s/OPENCAP_/OPENTAG_/g' -e 's#/opencap/config#/opentag/config#g; s#/opencap/data#/opentag/data#g' \
  config-opentag/node.yaml config-opentag/project.json
```

Now is the time for the [old names](#names-that-other-systems-see) in `config-opentag/node.yaml`. With a config folder that is mounted
read-only, put `users_file: /opentag/data/users.json` under `api:` there as well, or the accounts cannot be kept, and the kill switch of the
PLC writes [does not outlast a restart](configuration/writes.md#4-the-kill-switch). Then start the new image
with the old data volume. The user in it has the same id (10001) as before, so the owners are right:

```bash
docker run -d --name opentag --restart unless-stopped \
  -v "$PWD/config-opentag:/opentag/config:ro" \
  -v opencap-data:/opentag/data \
  --env-file /etc/opentag/opentag.env \
  -p 127.0.0.1:8080:8080 \
  ghcr.io/openscada-projects/opentag:X.Y.Z
```

Sign in to the web UI as `admin`. The password is your old API token. With Compose, change the same names in its file and keep the volume.

The old container and its `config` are as they were, so `docker stop opentag` and `docker start opencap` go back. When you are sure of the new
one, delete the old one with `docker rm opencap`, its `config` and `/etc/opencap/opencap.env`.

### From opencap without a service

If you start the program by hand, your folders stay where they are. Stop the old program, make a copy of the folder that you start it in (the
outbox is there, in `data`), and change the names in your configuration, here `mycfg`:

```bash
sed -i '/_env/s/OPENCAP_/OPENTAG_/g' mycfg/node.yaml mycfg/project.json
```

Put in the [old names](#names-that-other-systems-see) if you need them. Then start the new program in the same folder, with the new names of
the variables:

```bash
OPENTAG_API_TOKEN=<your old API token> /path/to/opentag-engine run --config mycfg
```

Sign in to the web UI as `admin`. The password is your old API token.

### The desktop app of opencap

The folders of the desktop app have a new name too, and the new app does not look into the old ones: it begins with an empty project and an
empty list of engines. What to copy before you start its engine, on Linux and on Windows, is in
[Coming from release 1.0.1](https://github.com/openscada-projects/OpenTag/blob/main/desktop/README.md#coming-from-release-101).
