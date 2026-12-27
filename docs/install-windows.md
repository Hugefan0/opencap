# Install on Windows

![The web UI after login](assets/guide/03-project-tree.png)
*The web UI is the same on Windows. The service starts the engine; open <http://127.0.0.1:8080/ui/> after installing. (Screenshots of the MSI itself are not included: it is built and tested on Windows in CI.)*


The engine runs on Windows (x64) as a service named `opentag-engine`: it starts with the machine, needs no
logged-on user, restarts after a failure and stops cleanly when Windows stops it. CI installs it on the current
`windows-latest` runner; no other Windows version has been tested, and the oldest supported one is still to be
confirmed by the owner (plan RT-03). The installer is **not code signed yet**, so SmartScreen may warn: check
the download against `SHA256SUMS` first.

## Installer (MSI)

Download `opentag-engine-X.Y.Z-windows-x86_64.msi` from the release page and run it, or install silently
from an elevated prompt:

```bat
msiexec /i opentag-engine-X.Y.Z-windows-x86_64.msi /qn /l*v install.log
```

The wizard offers one optional feature, **Windows Firewall rules**, which is off by default (the API listens on
`127.0.0.1` until you change `api.bind`). Silently, `ADDLOCAL=ALL` turns it on.

| Property | Meaning |
|---|---|
| `ADDLOCAL=ALL` | also add inbound firewall rules for TCP 8080 (API and web UI) and 4840 (OPC UA server), from the local subnet |
| `SERVICE_ACCOUNT=DOMAIN\user` `SERVICE_PASSWORD=...` | run the service as another account (default `NT AUTHORITY\LocalService`; a managed service account needs no password) |
| `INSTALLFOLDER=D:\OpenTag` | the program folder (default `C:\Program Files\OpenTag`) |
| `REMOVEDATA=1` (uninstall only) | also delete `C:\ProgramData\opentag` |

What the installer does:

- copies `opentag-engine.exe` to `C:\Program Files\OpenTag`;
- registers the service: **automatic start**, **restart 5 s after each of the first three failures**, runs as
  `NT AUTHORITY\LocalService`, and starts it (a configuration that does not load makes the install fail);
- creates `C:\ProgramData\opentag` with `config`, `data` and `logs`, and a starter project (an empty one with the
  API on `127.0.0.1:8080`) if there is none;
- registers the Event Log source `opentag-engine` (Application log);
- adds **Start menu > OpenTag > OpenTag Web UI**, which opens `http://127.0.0.1:8080/`.

Open the web UI on that computer. The first time it asks for a user name and a password for you, the first admin, and for the MQTT broker.
Then add a channel and devices, or copy a project (for example from `example-config` in the zip)
into `C:\ProgramData\opentag\config`. Config changes apply on `POST /reload` or after a service restart.

**User accounts** can be made and changed in the web UI, or in a command prompt opened as administrator, which also helps with a forgotten
password:

```bat
cd "C:\Program Files\OpenTag"
opentag-engine.exe user add anna --role admin --config C:\ProgramData\opentag\config
opentag-engine.exe user password anna --config C:\ProgramData\opentag\config
```

To open the web UI from other computers, make the first account, set `api.bind` to `0.0.0.0` on the page **Settings** of the web UI, restart the
service and allow TCP 8080 in the firewall (`ADDLOCAL=ALL` above does that). There is no HTTPS:
[On the network](configuration/users.md#on-the-network).

**Upgrade:** run the newer MSI over the old one (silently or not). It stops the service, replaces the program and
starts it again; `config`, `data` (the store-and-forward outbox) and `logs` are never touched. A newer version
cannot be replaced by an older one: uninstall first.

**From release 1.0.1**, which was called opencap, that is not enough: the new service starts with an empty project in `C:\ProgramData\opentag`,
and yours stays in `C:\ProgramData\opencap`. Copy it over as in [From opencap on Windows](install.md#from-opencap-on-windows).

**Uninstall:** Settings > Apps, or `msiexec /x opentag-engine-X.Y.Z-windows-x86_64.msi /qn`. The service,
the program, the Start menu entry, the firewall rules and the event source go; **`C:\ProgramData\opentag` stays**
(your project, outbox and logs) unless you add `REMOVEDATA=1`.

## Portable zip

`opentag-engine-X.Y.Z-windows-x86_64.zip` holds `opentag-engine.exe`, the licence, `example-config\`, a README and
two scripts. Extract it to a permanent folder (the service keeps using that copy), then from an elevated prompt:

```bat
install-service.cmd                  rem register (LocalService, automatic start) and start
install-service.cmd --account NetworkService
uninstall-service.cmd                rem stop and remove; C:\ProgramData\opentag stays
```

Without a service: `opentag-engine.exe run --config example-config` in a terminal (Ctrl+C stops it).

## Where things are

| What | Where |
|---|---|
| Program | `C:\Program Files\OpenTag\opentag-engine.exe` |
| Project and settings (`opentag.db`), and the user accounts (`users.json`) | `C:\ProgramData\opentag\config` |
| Outbox, alarm store | `C:\ProgramData\opentag\data` |
| Log (JSON lines; at 10 MB it becomes `opentag-engine.log.1`) | `C:\ProgramData\opentag\logs\opentag-engine.log` |
| Secrets (`KEY=VALUE` lines) | `C:\ProgramData\opentag\opentag.env` |
| Windows events | Event Viewer > Windows Logs > Application, source `opentag-engine` |

**Permissions (RT-05).** `C:\ProgramData\opentag` and its three folders do not inherit from ProgramData:
only Administrators, SYSTEM and the service account have access, ordinary users none. The service account may
change `config`, `data` and `logs` (the web UI changes the configuration) but can only
read the root, where `opentag.env` lives. Create that file as an administrator for secrets such as
`OPENTAG_MQTT_PASSWORD=...`; it is read when the service starts. `users.json` has no permissions of its own: whoever may
read the folder can read it, so keep a configuration folder elsewhere closed in the same way. Back up
`config` (and `data`, with the service stopped).

## Running the service

```bat
opentag-engine.exe service status        rem RUNNING; exit code 0 running, 3 not running, 4 not installed
opentag-engine.exe service stop
opentag-engine.exe service start
```

`Start-Service opentag-engine`, `sc.exe` and `services.msc` work as well; **Recovery** there shows the restart
actions. Windows has no SIGHUP: reload with `POST /reload` or restart the service.

To change the account later: `sc.exe config opentag-engine obj= "DOMAIN\user" password= "..."`, and give that
account the same access as LocalService on the ProgramData folders (`icacls`), or reinstall with
`SERVICE_ACCOUNT`. A config folder outside `C:\ProgramData\opentag` must be readable by the service account. Where that account cannot
write, set `api.users_file` to a file it can write, or nobody can change the user accounts.

## What CI checks

Every change to the installer runs `windows-installer.yml` on a clean `windows-latest` runner: build the MSI and
the zip; silent install; the service exists, is automatic, runs as LocalService and answers `/health`; the
recovery actions, the Start menu entry, the event source and the ACLs; stop and start; killing the process
(the service comes back); an upgrade over the install (data kept, firewall rules added); uninstall (data kept);
reinstall and uninstall with `REMOVEDATA=1`; the zip's scripts. That is a real service control manager on a real
Windows machine, but not a plant: it has not been tried on a clean Windows 11 VM by hand, on a domain-joined
machine or with a managed service account, and the installer is unsigned. Please report what you find.
Design: [ADR-0021](adr/0021-windows-service-and-msi.md).
