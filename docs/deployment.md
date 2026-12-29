# Deploying OpenTag

OpenTag is one long-running process: `opentag-engine run`. It needs:

- **a config directory**: the database `opentag.db` with the project (channels, devices, tags, streams) and the settings of the node, and
  the scripts of the streams in `scripts/`. `opentag-engine init --config <dir>` makes the database in an empty directory. It is changed in the
  web UI, over the API and with `opentag-engine config`, never by hand
  ([where the configuration is kept](configuration/index.md#where-it-is-kept)). The directory must be **writable** by the
  service user if you want editing (below).
- **a writable working directory** for what the engine must keep: the store-and-forward outbox of MQTT (`saf.path`,
  default `data/saf.sqlite`), the outboxes of the other north agents (`saf.dir`, default `data/outbox`), the alarm file, the
  buffer of the data logger and the audit log (`api.audit_log`, default `data/audit.jsonl`). The defaults are relative to the
  working directory. Keep it on persistent storage: the outboxes hold every message that is not acknowledged yet.
- **secrets in environment variables**: the settings only name the variables
  (`mqtt.password_env`). The template is
  [`deploy/opentag.env.example`](../deploy/opentag.env.example). The first-login page of the web UI writes the
  broker password to `opentag.ui.env` in the config directory (mode 0600), and the logins of [connections made in the web UI or
  over the API](configuration/streams.md#connections-over-the-api) are kept there too. The engine reads the file at the start and at
  each reload; a variable that is already set wins.
  **MQTT without its password:** if `mqtt.username` is set but the variable `mqtt.password_env` names is empty or unset,
  the broker would refuse every connection, so OpenTag **queues nothing for MQTT** (the outbox stays empty instead of
  filling up) and logs `mqtt_credentials_missing` once at start. Set the variable and restart. A broker with no
  `mqtt.username` (anonymous) is not affected.
- **a first account** for the web UI and the API: made in the web UI on the same computer, with `opentag-engine user add`, or from
  `OPENTAG_ADMIN_PASSWORD` in a container. The accounts are in `users.json` in the config directory, or where `api.users_file` says.
  Polling and publishing do not wait for one. Everything about them: [User accounts](configuration/users.md);
- **network access** to the PLCs, the MQTT broker and, if you use it, the admin API port.

Pick one of the ways below: a container, a systemd service on Linux (package or by hand), or a Windows service. Each
restarts OpenTag when it fails, keeps the JSON logs, and stops it cleanly. On a clean stop OpenTag publishes `offline`
on its LWT topic and closes PLC connections. The user's side of the same subject (downloads, first start) is
[Install and run](install.md). Run one engine per config directory and API port.

## Docker

The [`Dockerfile`](../Dockerfile) builds the engine and copies the one binary into `debian:bookworm-slim`. It runs as
the non-root user `opentag` (uid 10001) from `/opentag`. The entrypoint is `opentag-engine`, and
the default command is `run --config /opentag/config`. Releases publish the image as
`ghcr.io/openscada-projects/opentag` ([release.md](release.md)); to build it yourself:

```bash
docker build -t opentag .                                   # every driver
docker build --build-arg FEATURES="--no-default-features --features driver-modbus-tcp" -t opentag .   # one driver, no PLC writes
docker build --build-arg ODBC=1 --build-arg FEATURES="--features logger-odbc" -t opentag .   # with the data logger's ODBC destination
```

Volumes:

| Path in the container | Content | Mount |
|---|---|---|
| `/opentag/config` | config files | read-only bind mount (`:ro`); read-write and owned by uid 10001 if you edit the config in the web UI or the config API |
| `/opentag/data` | the outboxes, the alarm file, the data logger's buffer, the audit log, and the user accounts with `api.users_file` as below | named volume or a directory owned by uid 10001 |

```bash
docker run -d --name opentag --restart unless-stopped \
  -v "$PWD/config:/opentag/config:ro" \
  -v opentag-data:/opentag/data \
  --env-file /etc/opentag/opentag.env \
  -p 127.0.0.1:8080:8080 \
  opentag
```

- **Admin API inside a container:** `api.bind: 127.0.0.1` (the default) is reachable only
  from inside the container. To publish the port, set `api.bind: 0.0.0.0` in `node.yaml`, and give the engine its first
  admin with `OPENTAG_ADMIN_PASSWORD=<10 characters or more>` in the env file: until there is an account, the API answers
  `/health` and `/metrics` only. Publish the port only on the host's loopback or VPN address, as above.
- **User accounts:** `api.users_file: /opentag/data/users.json` in `node.yaml` keeps them on the data volume. With a read-only
  config mount and without this line the admin works, but nobody can add an account or change a password
  ([Containers](configuration/users.md#containers)). `docker exec -it opentag opentag-engine user add anna --role admin` makes one.
- **Editing the config in the web UI or the config API** needs a writable config mount owned
  by the container user: `sudo chown -R 10001:10001 config` and `-v "$PWD/config:/opentag/config"`
  (no `:ro`). With `:ro` the UI shows editing as off and config writes answer 503 with the path.
  The audit log of config changes goes to `data/audit.jsonl`, in the data volume.
- **PLC writes:** the [kill switch](configuration/writes.md#4-the-kill-switch) is the file `writes.disabled` in the config folder. With `:ro` the
  engine cannot create it, and a stop made over the API or in the web UI ends when the container is started again. Create the file on
  the host for a stop that stays.
- **Importing a KEPServerEX project in the web UI** needs the writable config mount too. It stages the importer's output in
  `<config dir>/.import-staging/` (0700) for up to an hour; the export itself is deleted as soon as it is read and
  credentials are never kept (D-087). If you keep the config directory in git, ignore that folder.
- **Quick Client (live values)** uses the WebSocket `/api/v1/ws` on the same port. A reverse proxy in front must
  pass the WebSocket upgrade (`Upgrade` and `Connection` headers) and keep the `Host` header, or list the public
  origin in `api.cors_origins`: browsers may open the feed only from the API's own origin (D-067). Make the first account before the
  proxy is there; what else to know about one: [On the network](configuration/users.md#on-the-network).
- **Local serial ports** (`modbus_rtu` and `ab_df1` with `transport: serial`): the engine opens them itself,
  nothing extra to install. Pass the device into the container and give the container user access to it.
  The user is uid 10001, not in the host's `dialout` group, so add the group's id:
  `docker run ... --device /dev/ttyUSB0:/dev/ttyUSB0 --group-add "$(getent group dialout | cut -d: -f3)"`.
  Use a stable name (`/dev/serial/by-id/...`) on the host side; `host` of the device in `project.json` is the path inside
  the container. Serial-over-TCP gateways (`transport: tcp`) need no device.
- **Health check:** the image runs `opentag-engine healthcheck`, which probes
  `http://127.0.0.1:8080/health/live`. If you change `api.port`, set `OPENTAG_HEALTH_URL`.
- **Other commands** run the same way:
  `docker run --rm -v "$PWD/config:/opentag/config:ro" opentag check`. `import-kep` and
  `init` write files, so they need a writable mount.
- **Reload** without a restart: `docker kill --signal HUP opentag`.
- **Stop:** `docker stop` sends SIGTERM. OpenTag usually stops within a few seconds. Open API requests, each north agent and
  the link to the broker get up to 5 s to finish, so give it more than Docker's default grace period of 10 s:
  `docker run --stop-timeout 30` (the systemd unit allows 30 s too).

## Rust engine (opentag-engine) as a service

### Linux: package

The `.deb` and the `.rpm` of a release install the binary, the unit `opentagd.service`, the service user `opentag`, a first
config in `/etc/opentag` and the secrets file, and do not start the service. Set the broker and its password, make the first account, then
`sudo systemctl enable --now opentagd` ([Install and run](install.md#linux-deb-and-rpm)). They are built by
[`deploy/linux/build-packages.sh`](../deploy/linux/build-packages.sh) from the same unit file as below.

### Linux: systemd by hand

[`deploy/opentagd.service`](../deploy/opentagd.service) expects:

| Path | Content |
|---|---|
| `/usr/local/bin/opentag-engine` | the binary (the package has it in `/usr/bin`) |
| `/etc/opentag/` | config files |
| `/etc/opentag/opentag.env` | secrets (mode 0640, group `opentag`) |
| `/etc/opentag/users.json` | the user accounts (mode 0600, user `opentag`); the engine or `opentag-engine user` makes it |
| `/var/lib/opentag/` | working directory; the outboxes and the audit log are in its `data/` (`StateDirectory=`) |

```bash
sudo install -m 0755 opentag-engine /usr/local/bin/opentag-engine
sudo useradd --system --home-dir /var/lib/opentag --shell /usr/sbin/nologin opentag
# sticky directory: opentag may replace its config files, never root's opentag.env
sudo install -d -m 1775 -o root -g opentag /etc/opentag
sudo /usr/local/bin/opentag-engine init --config /etc/opentag       # or copy your own project.json and node.yaml, or opentag.db
sudo chown opentag:opentag /etc/opentag/opentag.db
sudo install -m 0640 -o root -g opentag deploy/opentag.env.example /etc/opentag/opentag.env
sudoedit /etc/opentag/opentag.env
sudo /usr/local/bin/opentag-engine user add anna --role admin --config /etc/opentag     # the first account; asks for a password
sudo cp deploy/opentagd.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now opentagd
journalctl -u opentagd -f -o cat
```

- `Type=notify`: the engine tells systemd it is ready only once the config has loaded, the poller has started and
  the API listens, so `systemctl start opentagd` waits for that and fails when the config does not load.
- `systemctl reload opentagd` sends SIGHUP, which re-reads the config and restarts only the channels that changed
  (`POST /api/v1/reload` does the same). It is reported to systemd as reloading and ready again.
- **Outbox durability** (`saf.sync` in `node.yaml`): `normal` (the default) keeps every message queued before a crash of
  the engine, but a loss of power or a crash of the operating system can lose the last few messages that were queued (the
  file itself stays sound). `full` writes each batch to disk before it is acknowledged: nothing queued is lost on a power
  cut, at the cost of a flush per batch. The data logger and the alarm store always use `full`.
- `WatchdogSec=60`: the engine sends `WATCHDOG=1` every 30 s, but only while its runtime schedules work and the poller
  answers within 10 s. A deadlock or a hung runtime stops the pings and systemd restarts the unit; `Restart=on-failure`
  alone cannot notice a process that is alive but stuck. Remove the line to turn it off.
- A north agent (alarms, data logger, streams, MQTT publisher, Sparkplug, OPC UA server) whose task ends because of a
  panic or an error is started again by the engine, after 5 s, then 10, 20, 40 and at most 60 s while it keeps failing.
  Meanwhile `/health` says `status: degraded` and lists it in `north_failed`; `north_restarts` counts the restarts and the
  log has `north.plugin_failed` and `north.plugin_restarted`. Polling and the API are not affected.
- `Restart=on-failure` with `RestartSec=5` and no start limit. A clean stop
  (`systemctl stop`) is not restarted.
- `LimitNOFILE=65536`: one open file for each connection to a PLC, a server or a client of the API (D-728).
- The unit is hardened (`ProtectSystem=strict`, no capabilities, `PrivateDevices=yes`). The
  serial drivers need the port: the comment at the end of the unit shows what to change.
- **Config editing (web UI, config API):** the unit sets `ReadWritePaths=/etc/opentag`, and the
  commands above make the directory sticky (`1775`, `root:opentag`) with the database owned
  by `opentag`. OpenTag can then change its configuration,
  but cannot replace or delete `opentag.env`, which stays root's. The audit log goes to
  `/var/lib/opentag/data/audit.jsonl`. For a read-only configuration, remove `ReadWritePaths=`
  from the unit and keep `/etc/opentag` and its files root-owned (`0755`/`0644`): the UI then
  shows editing as off, and config writes answer 503 with the path. Put the user accounts where the engine can write them:
  `api.users_file: /var/lib/opentag/users.json`.
  The kill switch of the [PLC writes](configuration/writes.md) then holds only until the next restart, because its file
  (`writes.disabled`) belongs in the config directory too.
- A redundant pair with a witness host runs [`deploy/opentag-witness.service`](../deploy/opentag-witness.service) on a third
  machine: [Redundancy](configuration/redundancy.md).

CI checks both units with `systemd-analyze verify` and installs, upgrades and removes the packages
([ci.md](ci.md)). The notification protocol has unit tests (`engine/crates/opentag-engine/src/sdnotify.rs`); no test starts
the engine under systemd and watches the ready, reload and stop notifications.

### Windows: a native service

An MSI and a portable zip install the service `opentag-engine` (automatic start, restart on failure,
LocalService, config under `%ProgramData%\opentag` with restrictive ACLs); `opentag-engine.exe service install` does it
without an installer. Install, upgrade, account, permissions, logs and recovery: [Install on Windows](install-windows.md);
design: [ADR-0021](adr/0021-windows-service-and-msi.md). CI installs, upgrades and removes it on windows-latest
(`.github/workflows/windows-installer.yml`) and runs the service smoke test
(`engine/crates/opentag-engine/tests/windows_service.rs`). It has not been tried on plant hardware yet.

## Priority and CPU pinning

OpenTag does not raise its priority or choose the CPUs it runs on, and has no setting for it: that is the job of
whatever starts it. (It only lets its own API give way to its own polling, see [Threads](#threads).) Leave both alone unless you have measured a problem. **A raised priority can starve the other
software of the host**: the database, the SCADA, remote access, at worst the tools you would need to stop the engine.
Lowering the priority or fencing the engine into some CPUs is the safer direction.

**systemd** (a drop-in, `sudo systemctl edit opentagd`, then `sudo systemctl restart opentagd`):

```ini
[Service]
# -20 (first) to 19 (last); 0 is normal. Below 0 is a raised priority.
Nice=5
# only these CPUs
CPUAffinity=2 3
# at most two CPUs' worth of time, on whichever CPUs
CPUQuota=200%
```

**Docker:**

```bash
docker run --cpuset-cpus 2,3 ...   # only these CPUs
docker run --cpus 2 ...            # at most two CPUs' worth of time
```

**Windows, [the native service](install-windows.md)** (`opentag-engine`): Windows keeps neither a priority nor an
affinity in the settings of a service. Set them on the running process, in an elevated PowerShell, and again after every
start of the service (a scheduled task can do that):

```powershell
$p = Get-Process opentag-engine
$p.PriorityClass = "BelowNormal"
$p.ProcessorAffinity = 0x0C        # a bit for each CPU: 2 and 3
```

### Threads

The engine has three groups of threads that do not wait for each other:

| Group (`runtime`) | Does | Threads |
|---|---|---|
| `polls` | polls the devices | one for each CPU the process may use |
| `engine` | MQTT, the OPC UA server and the other servers, streams, alarms, the logger, reloads and the changes made through the API | as many |
| `api` | the web UI, everything the API is asked to read, live values | half as many, at least one |

So a slow request, or a hundred of them, does not hold up a poll. When all CPUs are busy, on Linux the `api` threads also
stand 5 steps of "nice" below the rest of the process, whatever `Nice=` the process has: polling and MQTT go first, and the UI gets
slower. This needs no privileges. On Windows and macOS all threads have the same priority.

A computer that is too small shows it in another way now: scans stay on time and MQTT falls behind, so watch
`north_backlog_messages` and `north_backlog_age_seconds` next to `poll_overrun_total`.

The engine finds the number of CPUs when it starts: on Linux from the affinity (`CPUAffinity=`, `--cpuset-cpus`, `taskset`) and the CPU quota of the cgroup (`CPUQuota=`,
`--cpus`; rounded down, at least one). On Windows it is the number of CPUs of the computer, an affinity is not looked
at: set the number yourself when you pin it.

To choose it, set `runtime.worker_threads` in the node's settings (the page Settings, or
`opentag-engine config set runtime.worker_threads 2`) and restart. Without the setting, the environment variable
`TOKIO_WORKER_THREADS` is used if it is there. The number is for `polls` and for `engine`; `api` has half of it. The gauges
`engine_worker_threads` (the threads that poll) and `engine_runtime_threads` (each group) of `/metrics` say what is in use.
To keep the engine from using more than so many CPUs, use the quota or the affinity above and not this setting.

## Waiting for readiness

`GET /health/live` answers 200 while the process serves requests. `GET /health/ready` answers 200 once
the config is loaded, the north servers are started and every enabled device has finished one poll
cycle (a device that failed its first cycle is `offline` and counts, a demoted one too); until then it
answers 503 with `{"ready": false, "waiting": ["<channel>/<device>", ...]}`. Both are open (nobody has to sign in).
Readiness is sticky: once reached it stays until a restart. `/health` also shows `initial_scan_complete`
and `initial_scan_ms`. The OPC UA server is `Running` from the start, so clients may connect earlier.

A SCADA start script (Linux):

```bash
until curl -fsS http://127.0.0.1:8080/health/ready >/dev/null; do sleep 2; done
```

On Windows (PowerShell), with a limit of two minutes:

```powershell
$deadline = (Get-Date).AddMinutes(2)
while ((Get-Date) -lt $deadline) {
  try { Invoke-WebRequest -UseBasicParsing http://127.0.0.1:8080/health/ready | Out-Null; break }
  catch { Start-Sleep -Seconds 2 }
}
```

A systemd unit that must start after OpenTag has its first values:

```ini
[Service]
ExecStartPre=/usr/bin/curl -fsS --retry 60 --retry-delay 2 --retry-connrefused http://127.0.0.1:8080/health/ready
```

A container health check uses `/health/live` (the image does); a readiness probe in an
orchestrator uses `/health/ready`.

`opentag-engine info` prints a support summary (versions, platform, drivers, north interfaces, config revision)
that is safe to paste into an issue: no addresses, host names or secrets. The same data is at
`GET /api/v1/support` (any account); `GET /api/v1/about` (open) has only the product and version.

## Logs and log rotation

OpenTag writes **one JSON object per line to stdout**: `timestamp` (ISO-8601 UTC), `level`
(`debug`, `info`, `warning`, `error`), `event` and `instance`, plus fields. The keys and the spelling are fixed (D-107), so
the filters below keep working. Every `warning` and `error` carries `reason`, a stable
code (`timeout`, `refused`, `reset`, `address_rejected`, ...), next to the free-text `error`; `GET /api/v1/devices/{id}`
shows `last_reason` next to `last_error`. A warning that repeats for the same event, device and reason is written
once; the next line after a minute carries `suppressed` (how many repeats it stands for). State changes
(`device.demoted`, `mqtt_disconnected`, ...) are never suppressed. A device that stops answering is a `warning` (`device.disconnected`,
`device.offline`, `device.demoted`). `read`, `browse` and `identity` write their log lines to stderr, so that stdout is their result. A part of the engine that crashes is a line too
(`panic`, with the place in the code): please report it. The Windows service writes a log file of its own, and so does
`opentag-engine run --log-file FILE`; elsewhere the platform keeps the lines and rotates them:

| Platform | Where logs go | Rotation |
|---|---|---|
| systemd | journald | `SystemMaxUse=` / `MaxRetentionSec=` in `/etc/systemd/journald.conf` |
| Docker | the container's log driver | default `json-file`: set `--log-opt max-size=10m --log-opt max-file=5`, or the same `log-opts` in `/etc/docker/daemon.json`; or use `--log-driver journald` |
| Windows service | `C:\ProgramData\opentag\logs\opentag-engine.log`, and the Application event log | at 10 MB the file becomes `opentag-engine.log.1`, the one before it goes |

```bash
journalctl -u opentagd -f -o cat                       # follow, JSON only
journalctl -u opentagd -o cat | jq 'select(.level == "warning")'
docker logs -f opentag | jq -c 'select(.event == "device.demoted")'
```

The INFO level logs only state changes, plus one `device.stats` line per device every
`stats_interval_s` (default 300 s). Set `log_level` to `DEBUG` only while
investigating: it logs every request.

## Host names and a local address

A device's `host` may be a name. The engine asks the operating system for it at every connect and reconnect and keeps no
answer of its own. How fast a device that moved is found depends on two things:

- **When the engine reconnects.** A TCP connection to the old address ends by an error or a timeout first. A UDP device keeps the
  address it was opened with until its connection is dropped, which happens on an error or when the device is demoted
  (`demote_after`; with `demote_after: 0` or scan mode `demand`, a silent UDP device is not looked up again until a reload).
- **How long the operating system keeps the name.** It caches a DNS answer for the time-to-live the DNS server gave it, so the
  clean way is a short TTL on the records of the devices. Entries of the hosts file are not affected by a TTL.

**Linux with systemd-resolved** (`resolvectl status` shows whether it answers): `resolvectl flush-caches` empties the cache once.
To keep no cache, put `Cache=no` under `[Resolve]` in `/etc/systemd/resolved.conf.d/no-cache.conf` and restart
`systemd-resolved`; this affects every program on the computer. `StaleRetentionSec=` (0 by default) keeps answers beyond their
TTL when the DNS server cannot be reached: leave it at 0 if that must not happen.

**Windows:** the DNS Client service keeps answers for their TTL. `ipconfig /flushdns` empties the cache once. The registry
value `MaxCacheTtl` (DWORD, seconds) under `HKLM\SYSTEM\CurrentControlSet\Services\Dnscache\Parameters` caps how long it keeps
one; restart the computer after changing it, and check the value against Microsoft's documentation for your Windows version.

**A computer with more than one network adapter** can give each device the local address to connect from, `params.bind_address`
([parameter](driver_params.md#local-address-and-host-names)). It names an address, not an adapter: give the adapter a fixed
address. The routing table still decides which adapter carries the packets, so add a route where the two would differ. The
KEPServerEX import does not copy the channel's network adapter; it lists it in `import_summary.json`.

## Commissioning a Siemens S7 or Mitsubishi PLC

The S7 and MC drivers are tested against simulators only (D-058). On the first real PLC of
each kind, before the cut-over:

1. `opentag-engine identity "<channel>/<S7 device>"`: CPU module and order code (SZL), firmware,
   run/stop, and the PDU the CPU negotiated (`pdu_negotiated`). If it is below
   `pdu_requested`, set `params.max_pdu` to it on the device so blocks are planned to
   fit (D-051). A connect that fails during the ISO handshake may mean the link type: try
   `params.link_type: 1` (PG), D-050.
2. `opentag-engine identity "<channel>/<MELSEC device>"`: CPU model from "read CPU model". It confirms
   that the `plc_type: Q` the KEPServerEX importer sets works with this PLC (D-054). Check `protocol`
   (TCP/UDP) too.
3. `opentag-engine read "<channel>/<device>"`: compare with the KEPServerEX Quick Client, especially
   S7 timers and counters (milliseconds, BCD) and MELSEC 32-bit values (`first_word_low`).

`opentag-engine field-check` does the first look at any device in one run and writes a report without addresses:
[Field check](commissioning/field-check.md).

## Upgrades and backups

- **Upgrade:** install the new package or MSI (both restart a running service and keep config, secrets and outboxes), pull the
  new image, or stop the engine and replace the binary. `opentag-engine check --config <dir>` with the new version shows
  whether it takes your configuration. Messages queued in an outbox are kept and sent after the restart.
  **From release 1.0.1**, which was called opencap, the new version starts with an empty project in new folders. Copy your configuration
  and data over once: [Upgrading from opencap](install.md#upgrading-from-opencap).
  **From a version with API tokens:** they become user accounts by themselves, and scripts need another `curl` call. What each kind of
  installation has to do, and how to go back: [From API tokens to user accounts](releases.md#from-api-tokens-to-user-accounts).
- **Back up** the configuration, at any time, with `opentag-engine config export --out <dir>`: it writes `project.json` (your devices, tags and
  every edit you made in the web UI) and `node.yaml` (the settings of the node). `opentag-engine config import project.json node.yaml` takes them in
  again, here or on another computer. `opentag.db` itself, which also has the older versions, is copied while the engine is stopped. `users.json` has the
  accounts and roles of the node (names and hashes of passwords: keep the copy where only you can read it).
  `GET /api/v1/project?download=true` returns the project over the API. A KEPServerEX re-import is a
  three-way merge into the project: your edits win.
- **To undo a change,** open the page **History** or use `opentag-engine config history` and `config restore`.
- **Do not copy `saf.sqlite` or the other files in `data/` while OpenTag runs** (SQLite WAL). Stop it first, or simply let
  the outbox drain.
