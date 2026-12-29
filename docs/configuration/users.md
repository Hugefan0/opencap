# User accounts

People and scripts sign in to the web UI and the API with a **user name and a password**. An admin makes the accounts, in the web UI or
on the command line. (API tokens are gone. A node that had some goes on working after the update:
[From API tokens to user accounts](../releases.md#from-api-tokens-to-user-accounts).)

| Role | May |
|---|---|
| `viewer` | read everything but the accounts and the devices that a [search](../api/index.md#looking-for-devices) found: the project, live values, alarms, diagnostics |
| `operator` | also acknowledge alarms and ask for [PLC writes](writes.md), where these are switched on |
| `admin` | everything: change the project and the settings, reload, look for devices, [switch PLC writes on](writes.md#2-the-layers-all-off-by-default), and manage the accounts and roles |

Or give an account access to [some stations only](#access-by-station): **Read**, **Write** and **Edit**, ticked for each. When neither fits, make
[roles of your own](#roles).

`/health`, `/health/live`, `/health/ready` and `/metrics` need no account, for monitoring.

## The first account

A new node has no account. Until it has one, the web UI and the API show everything to a browser on the same computer and change
nothing. An API that listens on the network (`api.bind`) answers `/health` and `/metrics` there and nothing else. The engine reads its
PLCs and publishes all the same.

Make the first account in one of these ways. It is an admin.

- **In the web UI, on the computer of the engine:** open <http://127.0.0.1:8080/ui/>, choose a name and a password, and set the MQTT
  broker if you like. You are signed in afterwards.
- **On the command line** of that computer, which also works before the first start:

  ```bash
  sudo opentag-engine user add anna --role admin --config /etc/opentag
  ```

- **For a container,** with the variable `OPENTAG_ADMIN_PASSWORD`: [Containers](#containers).

!!! warning "Before you put a proxy in front"
    Make the first account first. The engine offers it only to the computer it runs on, and a proxy or a port forward on that computer
    can look like a browser there.

## Managing accounts

**In the web UI** an admin adds, changes, disables and deletes accounts on the page **Users**. Everybody changes their own password in the
menu that opens on their name at the top.

**On the command line,** whether the engine runs or not. A running engine takes a change over within a second. `--config` is the
configuration folder of the engine:

| How OpenTag is installed | Command |
|---|---|
| Linux package, or by hand as a service | `sudo opentag-engine user list --config /etc/opentag` |
| Windows service, in a command prompt opened as administrator | `"C:\Program Files\OpenTag\opentag-engine.exe" user list --config C:\ProgramData\opentag\config` |
| Container | `docker exec -it opentag opentag-engine user list` |
| Unpacked archive | `./opentag-engine user list --config example-config` |

```bash
opentag-engine user add bert --role operator      # asks for a password; without --role the account is a viewer
opentag-engine user password bert                 # another password, also when the old one was forgotten
opentag-engine user role bert viewer
opentag-engine user access bert --read North --write "Water Plant"    # some stations only
opentag-engine user disable bert                  # keeps the account, and nobody can sign in with it
opentag-engine user enable bert
opentag-engine user remove bert
```

(Each of them takes the `--config` of the table.) The command never takes a password as an argument, where other people on the computer
could see it. It asks for it, or reads it from its input with `--password-stdin`.

What holds in both places:

- **Names** have 1 to 64 characters out of `A-Z a-z 0-9 . _ - @` and begin with a letter or a digit. `Anna` and `anna` are the same
  account. A name cannot be changed, because the audit log tells who did something by it. `anonymous`, `default`, `desktop`, `engine`,
  `setup`, `system` and `unknown` are taken.
- **Passwords** have 10 to 256 characters. The user name is no password, and a new one has to be different from the old one.
- **A password that somebody else chose** is good for one sign-in: the person has to choose their own before anything else works.
  For an account that a script uses, say so: `--keep-password`, or the same choice in the web UI.
- **One admin has to be left.** The last one that is enabled cannot be deleted, disabled or given another role, and in the web UI nobody
  does that to their own account.
- **A change ends what the account has open:** its sessions, its live values, and its PLC writes that still wait for somebody. To disable
  an account and enable it again does that too. Whoever changes their own password goes on where they are.

## Access by station

A **station** is a channel of the project, with its devices and tags. An admin opens **Add user…** or **Access…** on the page **Users**, chooses
**by station**, and ticks for each station what the person may do there. The row **All stations** holds for every one, also for those that are added later.

| Tick | At this station the person |
|---|---|
| **Read** | sees the devices, tags, values, alarms, history and events |
| **Write** | also acknowledges alarms, and asks for and approves [PLC writes](writes.md) to the tags whose rules name the role `operator` |
| **Edit** | also changes, adds and deletes devices and tags, tests and browses devices, and reloads |

Who writes or edits at a station reads there too. Write does not include Edit, nor Edit Write.

On the command line, each option as often as you like, with `"*"` for all stations:

```bash
opentag-engine user add bert --read North --write "Water Plant"
opentag-engine user access bert --edit North       # all that the account has from now on
opentag-engine user role bert viewer               # a role for the whole node again
```

Over the API, `stations` stands in the place of `role`: `{"stations": {"North": ["read"], "Water Plant": ["write"]}}`.

- **Other stations are not there** for such an account: they are in no list, and a request for one is answered like one for a station that does not
  exist. This holds for the web UI, the API and the live values.
- **What belongs to the whole node stays with a role:** new and deleted channels, streams, the data logger, derived tags, the definitions of alarms,
  the servers, the import, the audit log, the settings and the accounts. The rules that make a tag writable are an admin's too.
- **A station with another name** keeps its people: the access goes with the channel, and whoever is signed in signs in again. A device that is moved to another channel
  belongs to that station from then on, and moving one takes Edit at both.
- **A reload takes in everything that is saved,** also what somebody else has changed at another station. The answer names only the person's own stations.
- **Make read-only** (the kill switch) can be pulled by whoever has Write somewhere. It stops the writes of the whole node.
- **Edit is a position of trust.** The engine connects to whatever address a device has, also that of a PLC at another station, and a tag that is writable stays so
  when its address changes. So give Edit and Write together only to somebody who may write to any PLC that the engine reaches.
- **Access goes by the name of the channel.** When a channel is deleted, the page says *not in the project now*, and a new channel of that name is
  open to the same people.
- `/metrics` and `/health` need no account and show the names and states of all devices. Close them in a proxy or the firewall if that matters.

## Roles

A role is a name and a list of permissions. They hold in the web UI and the API alike: the server asks for them at every request, and the web UI
only leaves out what somebody may not do. Everybody with an account may read.

| Permission | Allows |
|---|---|
| `read` | see the project, live values, alarms and diagnostics (every role has it) |
| `alarms.ack` | acknowledge alarms |
| `plc.write` | ask for [PLC writes](writes.md) and confirm them, for the tags whose rules name the role |
| `plc.approve` | approve the writes of somebody else, for the tags whose rules name the role |
| `plc.maintain` | open and close maintenance windows, and cancel the waiting writes of others |
| `project.edit` | change channels, devices, tags, streams, alarms and log groups, and import a project |
| `writes.grant` | decide which tags can be written, how far and by which roles |
| `devices.probe` | connect to a device to test, browse or check it, and look for devices |
| `node.operate` | reload, pause and empty outboxes, reset totals, hand over to the other node of a pair |
| `node.settings` | see and change the settings of the node, its connections, certificates and servers |
| `users.manage` | manage accounts and roles |
| `writes.switch` | switch PLC writes on for the whole node, with the password typed once more |

**In the web UI:** the page **Roles**. Give the role a name, tick what it may do, and choose it for an account on the page **Users**. `viewer`,
`operator` and `admin` cannot be changed.

**On the command line** of the computer:

```bash
opentag-engine role list
opentag-engine role add tag-editor --may project.edit,devices.probe
opentag-engine role set tag-editor --may project.edit
opentag-engine user role bert tag-editor
```

**Over the API:** `GET` and `POST /api/v1/roles`, `PUT` and `DELETE /api/v1/roles/{name}`, for whoever has `users.manage`.

- **Nobody gives what they do not have.** Somebody can make, change or hand out only roles whose permissions they have themselves. On the command
  line of the computer there is no such limit.
- **A changed role signs its accounts out,** so nobody goes on with what they no longer may do.
- **For a write both have to agree:** the role needs `plc.write`, and the rules of the tag must name the role.
- **The kill switch** can be pulled by whoever has any of the permissions for writes or for the node.
- The permissions of a role hold for the whole node. For some stations only, give [access by station](#access-by-station) in the place of a role.

### Forgotten passwords

An admin gives the account a new password in the web UI. When the only admin has forgotten theirs, use the command line on the computer
of the engine:

```bash
sudo opentag-engine user password anna --config /etc/opentag
```

Nobody can see the old password: only a hash of it is kept (argon2id).

## Scripts

Make an account for each script, with the smallest role that does and with a password that stays:

```bash
sudo opentag-engine user add grafana --role viewer --keep-password --config /etc/opentag
```

A script sends the name and the password with each request (HTTP Basic):

```bash
curl -u grafana http://127.0.0.1:8080/api/v1/channels        # asks for the password
```

For a script, put the password into a file that only its user can read (`chmod 600`), and not into the command. `~/.opentag-login`:

```text
user = "grafana:the password of the account"
```

```bash
curl -K ~/.opentag-login http://127.0.0.1:8080/api/v1/channels
```

A program that cannot send Basic, or asks many times a second, signs in once and sends the session it gets. With
`{"name": "grafana", "password": "the password of the account"}` in the file `login.json`:

```bash
S=$(curl -s -H 'Content-Type: application/json' -d @login.json http://127.0.0.1:8080/api/v1/login | jq -r .session)
curl -H "X-OpenTag-Session: $S" http://127.0.0.1:8080/api/v1/channels
curl -X POST -H "X-OpenTag-Session: $S" http://127.0.0.1:8080/api/v1/logout
```

A session ends at the sign-out, after 12 hours without a request, after 30 days, when the engine starts again, and when the account is
changed. The answer is then a 401 with `"reason": "session_ended"`: sign in again.

**Wrong passwords** have to wait. After five for the same name from one address the answer is 429 with `Retry-After`, for one second and
then for longer, up to a minute; after 30 in a minute from one address, for every name that has not signed in from there yet. A quarter
of an hour later all is forgotten. Nobody can lock an account from another computer this way.

## On the network

The API listens on `127.0.0.1` until you change `api.bind` in `node.yaml`. Make the first account, then:

```yaml
api:
  bind: 0.0.0.0        # or the address of one network card
```

**The API has no HTTPS,** by decision (D-744): OpenTag runs on the plant's own computers and network. The password crosses that network in the
clear, so:

- open the API to a plant network or a VPN, never to the internet;
- use a password here that is used nowhere else;
- put a reverse proxy with a certificate in front where that is not enough.

**Behind a reverse proxy:**

- Make the first account before the proxy is there ([above](#the-first-account)).
- Everybody has the address of the proxy for the engine, so all share the limits on wrong passwords: somebody who tries many can make the
  others wait. The engine does not believe `X-Forwarded-For`. Limit the tries in the proxy if that matters.
- The proxy has to pass the upgrade to a WebSocket and to keep the `Host` header. Where it cannot keep it, list the address that people
  open in `api.cors_origins`.
- A proxy may ask for a login of its own. The web UI works behind it: with a session the engine does not look at `Authorization`.

## Containers

In a container no browser is on the computer of the engine, and `api.bind` has to be `0.0.0.0`. So give the engine the password of its
first admin in the variable `OPENTAG_ADMIN_PASSWORD`, for example in the file of `--env-file`:

```text
OPENTAG_ADMIN_PASSWORD=a password of ten characters or more
```

At the start the engine makes the account `admin` with it, whenever no enabled admin is there.

**Keep the accounts on a volume.** With the configuration mounted read-only (`:ro`) the engine cannot write its accounts beside it. That
admin works, but only in memory: it is made again at each start, and nobody can add accounts or change a password. Name a file on the data
volume in `node.yaml`, as a whole path:

```yaml
api:
  bind: 0.0.0.0
  users_file: /opentag/data/users.json
```

Once an admin is in that file the variable does nothing more: another value in it is not the new password. A forgotten one is replaced
with `docker exec -it opentag opentag-engine user password admin`.

## Who may change accounts

An admin can make accounts, and so also two operators for the [two-person rule](writes.md) of PLC writes. The audit log shows it. Where that
is not enough, let only people who can log on to the computer change accounts:

```yaml
api:
  manage_users: command_line       # the default is api: an admin, in the web UI and the API
```

Then the web UI and the API change no account but the caller's own password, and do not offer the first account. Both settings of this
page take effect at the next start of the engine.

## The file

The accounts are in `users.json` beside `node.yaml`, readable by the user of the engine only. On Windows whoever may read the folder can
read the file: `C:\ProgramData\opentag` is closed to ordinary users, a folder you made elsewhere may not be.

- `api.users_file` puts it elsewhere: a whole path, or one relative to the configuration folder. Move a `users.json` that is there already
  to the new place yourself: the engine starts without accounts otherwise.
- It belongs to this node. It is not in the project, its download or an import. Back it up with the configuration folder, and treat
  the copy as a secret.
- **Each node of a [redundant pair](redundancy.md) has its own accounts.** Make a change on both. The standby can change its own.
- When root runs `opentag-engine user`, the file goes to the user who has `node.yaml` or the folder, so that the service can read it. The
  command says so when it cannot tell who that is.
- Do not edit it by hand while the engine runs. A file the engine cannot read or understand is never taken for "no accounts": nobody
  gets in, the log and the web UI say why, and the PLCs are read all the same. Put a backup back, or delete it and make the first
  account again.

## What is recorded

The audit log has every change of an account, who made it and which fields, and every sign-in (once an hour for the same account and
address). Changes from the command line are there with `via: cli` as soon as the engine has seen them. Only an admin sees these lines in the
web UI. A password is in no log.

Wrong passwords are in the log of the engine (`api.sign_in_refused`) with the address they came from, and with the name when there is such
an account.

## When it does not work

| What you see | What to do |
|---|---|
| 401 `wrong_password` | the name or the password is wrong, or the account is disabled: the answer does not say which. [Forgotten passwords](#forgotten-passwords) |
| 401 `session_ended` | sign in again: the engine started anew, or the account was changed |
| 401 `tokens_are_gone` | the script sends `Authorization: Bearer`: [what to change](../releases.md#from-api-tokens-to-user-accounts) |
| 403 `change_password` | the account has to choose its own password first: in the web UI, or give a script's account `--keep-password` |
| 403 `role` | the account may not do this |
| 403 `no_accounts` | there is no account yet: [the first account](#the-first-account) |
| 403 `origin` | the request came from a page of another address: list that address in `api.cors_origins` |
| 429 `try_later` | too many wrong passwords from this address: wait as long as `Retry-After` says |
| 503 `accounts_unreadable` | the engine cannot read `users.json`; the text says why |
| 503 `accounts_read_only` | the engine cannot write `users.json`; the text names the path. In a container: [`api.users_file`](#containers) |
| `user: ... belongs to root` | give the file to the user of the engine with the `chown` the command shows |
