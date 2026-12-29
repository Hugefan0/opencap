# Security policy

OpenTag connects to industrial control systems. Please treat security problems with that
in mind.

## Reporting a vulnerability

**Do not open a public issue for a vulnerability.** Report it privately through GitHub:
open the repository's **Security** tab and choose **Report a vulnerability** (a private
security advisory). Include:

- the OpenTag version or commit, and how it was deployed (Docker, systemd, Windows service);
- what an attacker can do, and the preconditions (network position, an account, config);
- steps to reproduce, using simulators and documentation addresses (`192.0.2.x`), never a
  real plant.

If the **Report a vulnerability** button is missing, open an issue that says only that you
have a security report and asks for a private contact. Put no details in it.

We aim to acknowledge a report within 5 working days, and to agree a fix and a disclosure
date with you. Fixes land on the default branch; only the latest version is supported.

## Never post real site data

Not in issues, pull requests, discussions or logs, not even in a "private" repository fork:

- real PLC, gateway, broker or VPN **IP addresses and hostnames**;
- **KEPServerEX project exports**, your OpenTag `project.json` and `node.yaml`, the reports of an
  import, and the audit log. They contain addresses, plant structure, and (the export)
  sometimes credentials;
- **credentials**: MQTT passwords, the passwords and `users.json` of the user accounts, sessions, OPC UA users and certificates;
- site, customer or plant names, and screenshots that show them.

`opentag-engine info` and `GET /api/v1/support` print a summary without any of this; attach
that instead. Redact everything else before you share: replace addresses with `192.0.2.x` and names with invented ones
(`Plant A/PLC1`). If you posted something by mistake, delete it, rotate any credential it
contained, and tell the maintainers so the history can be cleaned.

## Security model

- **PLC writes are off by default ([RFC 0002](docs/rfc/0002-write-safety.md)).** The write path is compiled into every
  release, and a value goes out only when the node, the device (its identity pinned), a grant on the tag and
  the caller's role all allow it, after the checks, the confirmation and the audit line of one pipeline
  ([PLC writes](docs/configuration/writes.md)). Only Modbus TCP, Modbus RTU, Logix, MELSEC MC and Siemens S7 have a writer; every
  other driver refuses to send anything but reads. The OPC UA, Modbus TCP, IEC 104 and DNP3 servers refuse writes and
  commands, and Sparkplug executes no command but a rebirth. Only an admin can make a grant over the API, each one on a
  route of its own with an audit line (`writes.manage_grants: file` turns that off); an import never makes one. A build
  without the cargo feature `writes` has no write path at all. Any other way to make OpenTag write to a PLC is a
  vulnerability: report it. What was looked at, and which test holds each point: the [threat
  model](docs/plan/writes-threat-model.md).
- **Looking for devices** ([how, and what the network sees](docs/configuration/discovery.md)). `opentag-engine discover` sends one question of 24
  bytes, EtherNet/IP List Identity over UDP 44818, to each address of a range that a person names: private networks only, at most 256
  addresses in a run, one question each 300 ms. It opens no connection, sends no broadcast into the networks of its own computer and changes
  nothing in a device. Whoever can start programs on that computer can run it, and it leaves no entry in the audit log. The engine does the
  same search for the web UI and the API, one at a time and for an administrator only, who alone can also read what was found. Its start is written to the audit
  log before the first question goes out, and without that entry nothing is sent.
- **Secrets stay out of files.** Config files hold only the *names* of environment
  variables (`mqtt.password_env`, OPC UA `username_env` / `password_env`).
  Two files beside them are private (mode 0600; on Windows the permissions of the folder protect them): `users.json` has the user accounts,
  each password as an argon2id hash, and `opentag.ui.env` the broker password that the first login in the web UI was given.
  The KEPServerEX importer never copies credentials from a project.
- **User accounts** ([how they work](docs/configuration/users.md), [design](docs/rfc/0005-user-accounts.md)). Open to everybody: `/health`,
  `/health/live`, `/health/ready` and `/metrics` for monitoring, and what the login page needs (the files of the web UI,
  `/api/v1/about`, `/api/v1/auth-info`, `/api/v1/login`, `/api/v1/setup`). Every other route needs an account of the role `viewer`,
  `operator` or `admin`; only an admin changes the configuration and the accounts, or, with `api.manage_users: command_line`, only somebody
  on the computer changes accounts. Wrong passwords have to wait. The audit log has every sign-in and every change of an account.
  - **Without an account** nothing can be changed. An API on this computer only answers requests to a loopback host name; one on the network answers
    `/health` and `/metrics`. The first account can be made on the computer of the engine only, so make it before you put a proxy in
    front: a proxy on the same computer that adds no `X-Forwarded-For` looks like a browser there.
  - **No HTTPS, by decision** ([D-744](docs/decisions.md)). Passwords and sessions cross the network in the clear. Bind the API to localhost, a
    plant network or a VPN interface, never to the internet, or put it behind a TLS reverse proxy.
  - **Not covered:** whoever has the user of the service, or root, has the accounts too. Behind a proxy all people share the limits on wrong
    passwords.
- **MQTT.** Use TLS (`mqtt.tls: true`) and broker authentication on any network you do not
  fully control. `isSecure` in the payload reflects `mqtt.tls`.
- **Least privilege.** The container image runs as a non-root user. The systemd unit runs
  as a dedicated user with a hardened sandbox, the Windows service as LocalService. None needs
  inbound access except the admin API port, the ports of the SCADA servers you switch on and, for a redundant pair, the
  redundancy port (4850, UDP and TCP, from the peer only) and UDP 4851 on the witness host. The standby copies the project over that port
  signed but readable, unless [`redundancy.tls`](docs/configuration/redundancy.md#copy-the-project-over-tls) is on.
- **Network placement.** Run OpenTag on the OT side of the firewall or VPN. PLC protocols
  (Modbus, EtherNet/IP, S7) have no authentication, and neither have the Modbus TCP, IEC 104 and
  DNP3 servers OpenTag can run: limit their clients with `allowed_clients` and the firewall. OpenTag should
  be the only system that reaches the PLCs, and only the broker connection should leave the OT network.
