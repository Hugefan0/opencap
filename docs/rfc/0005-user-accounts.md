# RFC 0005: user accounts

- Status: **Accepted** (2026-12-23). The owner asked for user accounts in place of the API tokens, and decided that the API gets no
  HTTPS: OpenTag runs on the plant's own computers and network.
- Date: 2026-12-23
- Issue: #21
- Builds on: [RFC 0002](0002-write-safety.md) (who may ask for a PLC write), [RFC 0003](0003-redundancy.md) (each node of a pair has
  its own `node.yaml`), [ADR-0010](../adr/0010-one-ui-web-and-tauri.md) (the web UI and the desktop app).

## Summary

A person signs in with a **user name and a password**. API tokens are gone: nobody makes one, puts one into an environment
variable or pastes one into the login page. An admin manages the accounts in the web UI or on the command line. The three roles stay
what they are: `viewer` reads, `operator` also acknowledges alarms and asks for PLC writes, `admin` does everything.

A node that has tokens goes on working after the update: each token becomes an account of the same name and role whose password is the
old token (section 7).

## 1. Accounts

An account has a **name**, a **role**, a **password** (kept as a hash only), whether it is **enabled**, whether it has to choose a
new password, and whether its password was a token.

- **Name:** 1 to 64 characters out of `A-Z a-z 0-9 . _ - @`, the first a letter or a digit. Two names that differ in case only are the
  same account, because the two-person rule of RFC 0002 compares names that way. Everything after the sign-in uses the name as it is
  stored, not as it was typed. A name is never changed: the audit log tells who did something by it. `anonymous`, `default`,
  `desktop`, `engine`, `setup`, `system` and `unknown` are reserved.
- **Password:** 10 to 256 characters, any but control characters, not the user name and not the password the account has now. It is
  stored as an argon2id hash (19 MiB, 2 passes, 1 lane) with a salt of its own, in the PHC text format, so that the cost can be raised
  later. These rules hold when a password is set, not at the sign-in.
- **A password somebody else chose:** when an admin sets the password of another account, that account has to choose its own at the next
  sign-in, unless the admin says otherwise (an account that a script uses). Until then it can only ask `whoami`, change its password
  and sign out. Everything else, the live feed included, is refused. After the change the same session goes on.
- **There is always an enabled admin.** The first account is one: while there is no enabled admin, the API and the command line make and
  change accounts only so that there is one. The last one cannot be deleted, disabled or given another role, and in the API nobody does
  any of the three to their own account.

### The file

`users.json` beside `node.yaml`, readable by the engine's user only (on Windows by whom the folder lets in), replaced as a whole.
`api.users_file` puts it elsewhere, for a node whose configuration is read-only: a whole path, or one relative to the configuration
folder, so that the command line finds it from anywhere. It is a file of the node: never part of the project, an export or a bundle,
and a redundant pair does not copy it. Each node of a pair has its own accounts, as each had its own tokens, and a standby can change
its own. Where the node is in a pair, the web UI and the command line say so at each change.

**Two writers.** Every change, by the engine and by the command line, takes a lock on `users.json.lock` (it waits up to 5 s), reads the
file again, changes it, writes it and lets go. A password is asked for and hashed before that. The lock file has the owner of
`users.json`, and one that exists is opened without asking to create it (Linux refuses that to root in a sticky folder).

**The engine looks at the file once a second.** Whatever changed there is in force then: the sessions, live feeds, remembered Basic
logins and waiting writes of an account that is different or gone end. So do those of one that looks the same again, because it was
disabled and enabled, or given another role and back, between two looks: the file also says what the command line did (section 5), and
the account that such an entry names has been changed. An entry counts once, however long it stays in the file.

**A file that cannot be read** or understood is never taken for "no accounts": nobody gets in, the log and `auth-info` say why, and the
first login is not offered. The rest of the engine runs.

**A file that cannot be written** leaves the accounts of section 7 and of `OPENTAG_ADMIN_PASSWORD` in memory. They work, they are made
again at each start, and a change is refused with the full path that could not be written. The engine tries again once a second, so a
disk that was full at the start needs no restart.

## 2. Signing in

| Who | How |
|---|---|
| The web UI, and scripts that ask often | `POST /api/v1/login` with name and password gives a **session**. It goes with each request in the header `X-OpenTag-Session`. |
| Scripts, `curl -u name:password` | HTTP Basic on each request. |
| The live WebSocket from a browser | The subprotocol `opentag.session.<session>` beside `opentag.v1`, since a page cannot set headers there. |

With a session, `Authorization` is not looked at: a proxy with a login of its own passes that on. The open routes never look at either.

**Why no cookie.** A browser sends the cookies of a host to every port of it. On a plant computer other web servers run beside
OpenTag, and each would get the session; a page of theirs also counts as the same site, so `SameSite` does not keep it from making
requests. A header is sent by our own page only. The web UI keeps the session in the `sessionStorage` of the tab, as it kept the
token, and closing the tab forgets it.

**Sessions** are 256 random bits in hexadecimal, kept in memory by their SHA-256. One ends at sign-out, after 12 hours without a
request, after 30 days, and when the engine restarts. An account has at most 50; the oldest ends then. All sessions of an account end
when its password, its role or its state is changed or it is deleted, except the one that changed its own password.

**The live feed** belongs to its session, or to the account when it was opened with Basic, and ends within 2 s when that ends, also
while a frame is being sent. It keeps its session alive. A feed that was opened while there were no accounts ends when the first one is
made. The close code 4401 tells the page to ask for the password.

**A request belongs to its account until its end.** Who asks is known from the headers, before the body is read, and is looked up again
when the body has arrived; a change of the accounts looks once more under the lock. If the session, the account or its role is not what
it was, the answer is 401. A body has to arrive within 60 s (an import: 10 min), that of a login or first login within 10 s and with at
most 16 KiB.

**Basic** costs a hash, so a pair that was right is remembered for 5 minutes (by a keyed hash, in memory) as long as the account does
not change. The engine never sends `WWW-Authenticate: Basic`: a browser that is not asked does not keep such a login. A request with
Basic that changes something and has an `Origin` other than the `Host` it was sent to or one of `api.cors_origins` is refused, for a
browser that a proxy has asked. A session needs no such rule, since another site cannot send its header.

**Guessing.** The answer is the same for a wrong password, an unknown name and a disabled account, and takes as long. A try counts from
the moment it begins, so that many at once do not get past the limit, and is taken back when the password was right. Logins of one name
from one address wait for each other, 50 at the most, so that right ones that come together do not count as wrong ones.

- After 5 wrong tries for a name from one address, that address waits before the next one for this name: 1 s, doubling to 60 s.
- After 30 wrong tries in a minute from one address, it waits for every name that has not signed in from there since the engine started.
- The answer is 429 with `Retry-After`. A count is forgotten 15 minutes after the last try; at most 10,000 are kept.
- A session, a remembered Basic pair, a session that has ended, a `Bearer` header and a request answered with 429 are no wrong tries.
- An address is the peer of the connection, an IPv4 address in IPv6 form taken as IPv4, and a /64 for IPv6.

So nobody can lock an operator out from another computer. Behind a proxy all people have one address and share the limits; that is a
known limit, and the documentation says so. Passwords are hashed away from the threads that poll, on at most half of the cores and at
most two at a time, also when the client has gone meanwhile.

## 3. No accounts yet

| The API listens on | What it does without an account |
|---|---|
| this computer only (the default) | Reads are open, changes are not, as before. The web UI offers to make the first account. |
| the network | Only the open routes answer (`/health`, `/metrics`, the page, `auth-info`, `about`), and the first login **from this computer**. The engine runs. |

The second row is new: such an engine refused to start. A node whose accounts are missing must go on reading its PLCs.

**The first account** is made in one of three ways:

1. In the web UI on the same computer: name, password, and the broker as before. The page is signed in afterwards.
2. `opentag-engine user add <name> --role admin` on the computer.
3. `OPENTAG_ADMIN_PASSWORD` in the environment of the engine, for a container. It is used at the start whenever there is no enabled
   admin: the account `admin` is made, or gets the role and this password and is enabled.

"From this computer" means that the peer of the connection and the `Host` header are this computer and that no proxy says it passed the
request on (`Forwarded`, `X-Forwarded-For`). A proxy or a port forward on the same computer that says nothing cannot be recognised. So
the documentation says: make the first account before you put a proxy in front.

## 4. The API

| Route | Who | |
|---|---|---|
| `GET /api/v1/auth-info` | everybody | `{open, accounts, first_login, problem, tokens_are_passwords}`: `first_login` is `here`, `elsewhere` (only on the computer itself) or `no` |
| `GET`, `POST /api/v1/setup` | everybody on this computer, while there is no account | the first login: `{name, password, mqtt}`, answered like a login |
| `POST /api/v1/login` | everybody | `{name, password}` → `{session, name, role, change_password}` |
| `POST /api/v1/logout` | signed in | ends the session |
| `PUT /api/v1/account/password` | signed in | `{current, new}`; the other sessions of the account end |
| `GET /api/v1/users` | admin | the accounts, without anything of their passwords; whether and why not they can be changed |
| `POST /api/v1/users` | admin | `{name, role, password, change_password}` → 201 |
| `PATCH /api/v1/users/{name}` | admin | `{role, enabled, password, change_password}`, any of them |
| `DELETE /api/v1/users/{name}` | admin | |

These routes have no `If-Match`: the last change wins, under the lock. `{name}` is compared without regard to case, and an unknown one is
a 404 that names it. `GET /api/v1/whoami` gains `change_password`.

A refusal has a `reason` beside its `detail`, so that a program does not have to read English:

| Status | `reason` |
|---|---|
| 401 | `sign_in` (nothing was sent), `session_ended`, `wrong_password` (a login or Basic), `tokens_are_gone` (`Bearer`) |
| 403 | `change_password`, `role`, `origin`, `no_accounts`, `command_line` |
| 409 | `last_admin`, `own_account`, `name_taken`, `first_admin` |
| 422 | `wrong_current`, and the usual list with `loc` for a name or password that breaks the rules |
| 429 | `try_later` |
| 503 | `accounts_unreadable`, `accounts_read_only`, `not_recorded` |

This breaks the rule that nothing is removed inside `/api/v1`. It is the owner's decision, and the reason the contract becomes 3.0.0.

## 5. Audit

`user.create`, `user.change` (which fields), `user.delete`, `user.password` and `session.login` are in the audit log with who did it
and never with a password. A change over the API that cannot be recorded is not made. A sign-in is not stopped by it, since the
person may be needed to repair the disk, and it is recorded once an hour for the same account and address, so that a script cannot fill
the disk. Only an admin sees `user.*` and `session.*` in `GET /api/v1/audit`.

**The command line does not write to the audit log.** Its hash chain has one head, which the running engine holds, and its path counts
from the engine's working directory. The command leaves in `users.json` what it did (time, user of the operating system, account,
fields). The engine writes that to the audit log with `via: cli` when it sees the file, at its start too, and takes it out of the file.

Wrong tries go to the engine's log, at most one line a second: they come from people who are not signed in, who must not be able to
fill the audit log. The line has the address, and the name only when there is such an account: people type passwords into that field.

## 6. PLC writes

The name of the account is the principal of RFC 0002, for the tag grants, the rate limits, the confirmation and the two-person rule.
An account that has to choose its password cannot ask for a write or approve one.

**A write needs its people until it is sent.** When an account is deleted or disabled or gets another role or a password from somebody
else, its waiting requests are cancelled and that is audited. Right before a write is sent, requester and approver are looked up again:
both must be enabled, have the role they had, and be the same person: an account that somebody else changed or made anew in the meantime
is not the one that asked, whatever it looks like by then, also when the command line made and undid the change between two looks at the
file.

**Who makes accounts.** An admin can make two operators and be both, and so get past the two-person rule, or past a grant that leaves
admins out. With tokens that took access to the environment of the service. The audit log shows the accounts being made. Whoever needs
more sets **`api.manage_users: command_line`** in `node.yaml` (the default is `api`): then the API changes no account but the caller's
own password, and accounts are made by whoever can log on to the node.

## 7. From tokens to accounts

At its start the engine makes an account of every token that `api.tokens` and `api.token_env` name, once, at the first start at which
the variable of the token is set. `users.json` keeps by name what became of each token, so that an account that was deleted does not come
back, and one that is not in there waits:

```json
"tokens": { "default": "admin", "line 1": "line-1", "ops": null }
```

- **A token that comes into `node.yaml` later** becomes an account in the same way: an old configuration copied into a new
  installation, for example.
- **`null` is a token that gets no account,** because somebody made or deleted an account of the name it would have had, or the engine made
  that one of `OPENTAG_ADMIN_PASSWORD` at a start without the variable of the token. No account appears by surprise that a person has
  decided about.
- **Without `api.token_env` in `node.yaml`** the variable of the default token, `OPENTAG_API_TOKEN`, is looked at by the first start of all,
  the one that finds no `tokens` in the file. Who never named a token does not get an admin because the variable is set one day.
- The command line never writes `tokens` into a file without it, so an account made before the first start of the new version does not
  cancel the conversion of the other tokens.

What the accounts are like:

- The name and the role stay; the password is the token, however short. The token of `api.token_env`, which was called `default`,
  becomes `admin`.
- Every token gets an account, and nobody loses access. A character that a name cannot have becomes `-`. A name that is reserved then or
  begins with another character gets `user-` in front, and one that another token has already (whatever the case) gets `-2`, `-3`
  behind. So does a token called `admin` that is no admin, when `OPENTAG_ADMIN_PASSWORD` makes the account `admin` at the same start.
  The log names the old and the new one.
- A token in `node.yaml` that has no account is a warning at each start and in `check`, whether its variable is not set or somebody's
  account stood in the way, until it has one or is out of `node.yaml`. A variable that was not set stopped the engine before.
- The login page says that the old token is the password now, until every such account has a new one. When a password that came from
  `opentag.ui.env`, the engine's own file, is replaced or its account deleted, the engine takes the line out of that file.
- No admin among the tokens: the log says how to make one.

`api.token_env` and `api.tokens` stay valid in `node.yaml` for this and do nothing else. Once `users.json` is on the disk, `check` and
the log ask to remove them, and name the variables whose secrets are still set, but not those of a token without an account. For one
that is in `opentag.ui.env`, where the web UI put it, they say that a new password takes it out. While the accounts are only in memory
they say instead that the tokens are still needed, and that `api.users_file` ends that. `init` does not write `token_env` any more.

**Going back** to an older version: it knows the tokens only. Keep them until you are sure of the update. On a node without them set
`OPENTAG_API_TOKEN` or `api.bind: 127.0.0.1`, and take what is new out of `node.yaml` (`api.users_file`, `api.manage_users`, and
`streams.file_dirs` of D-746), before you start the older version; it does not start otherwise. The old tokens are valid again there,
also those of accounts that were deleted. Deleting `users.json` has the same effect in the new version, as long as their variables are set.

## 8. The command line

`opentag-engine user list | add | password | role | enable | disable | remove`, with `--config`. A password is asked for without
showing it, or read from the input with `--password-stdin`; it is never an argument, which other people on the computer could see.
This is also how a forgotten password is replaced.

`add` and `password` make the account choose its own password at the next sign-in; `--keep-password` does not (for a script). The first
account of a node never has to.

**Root.** When root runs the command, `users.json`, its temporary file and its lock file get the owner and group of the old
`users.json`; without one those of the folder; when the folder is root's, those of `node.yaml`. It is set on the open file, before the
rename. When that is root too, the command says which user has to be able to read the file.

## 9. The desktop app

- **The engine it brings along** has no login. The app gives it a secret at the start in `OPENTAG_APP_SECRET`, and the engine takes it
  as a session of the admin `desktop` that does not expire. It is new at each start of the app and never on the disk. With `--child` the
  engine counts as one that has accounts: no open reads, no first login, no conversion of tokens, no `OPENTAG_ADMIN_PASSWORD`. `desktop`
  cannot sign out and has no password to change (409 `own_account`), and the page offers neither.
- **Saved engines** have a user name, and their password is in the keychain. It belongs to the address it was saved for, as the token did.
  - The app keeps one session for each engine in memory, for the check every 10 s and for all windows, and signs in again only after
    401 `session_ended`. A password that was refused is not tried again until it is changed.
  - A window stays when the address and the user are the same, whatever the session. The session is put into a page only when the tab has
    not had that one yet, so that it does not come back after it ended.
  - An entry with a token from before keeps it as the password of `admin`, which it is once that engine is updated. An engine that has no
    accounts yet (`auth-info` without `accounts`) opens at its own login page, and the launcher says that it is older than the app.

## 10. The web UI

- **When a session ends the page stays as it is** and asks for the password in a dialog over it. The same account goes on where it was,
  with its half-filled form; another one starts the page anew. An engine restarts in the course of normal work.
- A page for the accounts (admin), one's own password and signing out for everybody, and the change that an account has to make.

## 11. Not now

- **HTTPS.** The owner's decision. The password crosses the network in the clear, as the token did, so the documentation keeps saying:
  a plant network, not the internet, and a proxy where that is not enough.
- **Users from Active Directory or OAuth**, rights per device, and accounts for the OPC UA server (which has its own list).
- **Sessions that outlive a restart.** They would have to be on the disk.
- **Proxies whose `X-Forwarded-For` is believed.**

## 12. Roles

Added for release 3.0 on the request of the owner (D-761). Three fixed roles were not enough: who edits a project need not manage accounts, and who
operates a plant need not edit.

- **A role is a name and a set of permissions.** There are twelve: `read`, `alarms.ack`, `plc.write`, `plc.approve`, `plc.maintain`, `project.edit`,
  `writes.grant`, `devices.probe`, `node.operate`, `node.settings`, `users.manage` and `writes.switch`. The program defines them; a node cannot add one.
- **`viewer`, `operator` and `admin` are built in** and do not change. `admin` has every permission.
- **The contract says what each operation needs** (`x-permission`: any one of the list). The guard reads the permission from the path before the
  route runs, and a test compares the two for every operation and every role.
- **Nobody gives what they lack.** Making, changing, assigning or deleting a role, and changing an account, takes every permission that is
  in the role before and after. On the command line this does not hold.
- **Another set of permissions signs out** the accounts of the role and cancels their waiting writes, as another role does (section 6).
- **They are kept in `users.json`,** with the accounts and not with the project, so going back to an older configuration never brings a permission back.
- **A PLC write needs both:** `plc.write` and the name of the role in the grant of the tag. A role that is made later is in no grant.
- Permissions for some channels only: section 13.

## 13. Access by station

Added for release 3.0 on the request of the owner (D-764): an admin makes users and gives them read, write and edit, station by station. There are no limits by
IP address.

- **A station is a channel.** `*` is all of them, also later ones. An account has a role, or `stations`: `{"North": ["read", "write"]}`.
- **Three rights,** each a fixed set of the permissions of section 12. Read: `read`. Write: `read`, `alarms.ack`, `plc.write`, `plc.approve`. Edit: `read`,
  `project.edit`, `devices.probe`, and the reload.
- **What holds for `*` holds for the node.** Everything else is refused for the node.
- **Refused unless listed.** The contract marks what is open at a station (`x-station`). The guard has the same list, and refuses such an account everything that is not in
  it, so a new route is closed until its handler looks at the station. Tests go through the contract both ways.
- **Another station does not exist** for the account: 404 and not 403, no name of it in an answer, no live value. What is seen and not allowed is a 403.
- **PLC writes:** the account counts as `operator` in the grant of a tag, and the pipeline looks at the station itself, again just before the write is sent.
- **Nobody gives what they lack:** giving a right takes its permissions for the whole node.
- **Other access signs out** and cancels waiting writes, as another role does.
- `users.json` gets version 3 as soon as one account has stations; an older OpenTag refuses such a file.
