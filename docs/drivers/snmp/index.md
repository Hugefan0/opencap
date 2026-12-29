# SNMP

![SNMP settings in the New Device wizard](../../assets/drivers/snmp.png)
*The SNMP settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*

![SNMP live values](../../assets/drivers/snmp-values.png)
*The SNMP device with live values in the web UI.*

![Browsing a SNMP device](../../assets/drivers/snmp-browse.png)
*Browse tags: tick what you want and OpenTag writes the tag list for you.*


Driver `snmp`: a read-only SNMP manager for network devices and anything else that has an SNMP agent
(switches, UPSs, power meters, PDUs, chillers, gateways, servers). It reads single values with GET, can
read the object after one with GETNEXT, and lists an agent's tree by walking it so tags can be generated
from what the agent has. SNMP versions 1, 2c and 3 are supported.

!!! warning "Field-untested"
    The driver is tested against OpenTag's own simulator and against net-snmp's `snmpd`, an independent
    agent (v1, v2c and v3). It has not yet been checked against a real device. Compare one `read` with a
    value you know before relying on the numbers.

OpenTag never writes an SNMP object: it sends GET, GETNEXT and GETBULK and nothing else. `SET` is not
available (a test fails if the driver's source names it). Traps and informs can be received, if you ask for it
(see [Traps and informs](#traps-and-informs)); the one thing OpenTag sends for them is the acknowledgement of an
inform, which the protocol requires.

## A device

```json
{
  "id": "NET/SW1", "channel": "NET", "name": "SW1", "driver": "snmp",
  "host": "192.0.2.20", "port": 161,
  "params": {"version": "2c", "community_env": "SW1_COMMUNITY"},
  "scan_ms": 5000,
  "tags": [
    {"name": "Uptime", "address": "sysUpTime.0", "dtype": "uint32"},
    {"name": "Name", "address": "1.3.6.1.2.1.1.5.0", "dtype": "string"},
    {"name": "Port2In", "address": "ifInOctets.2", "dtype": "uint32"}
  ]
}
```

`host` and `port` are the agent's address (UDP 161 is the standard port).

## Credentials: environment variables only

The project file never holds a community string or a password. `params` names the **environment
variables** that hold them, and the engine reads them when it connects:

| Version | Parameters | Holds |
|---|---|---|
| 1, 2c | `community_env` | the community string. Left out: the community `public` |
| 3 | `username_env`, `auth_password_env`, `priv_password_env` | the user name and the two passphrases |

A project that carries a plain `community`, `username`, `password` or similar key is refused when it is
loaded, and the message does not repeat the value. In a service or container, set the variables in the
unit file or the secret mechanism of the platform (see [Deployment](../../deployment.md)). When a
variable named in the project is not set, the device does not connect and says which variable is missing.

## Addresses

An object identifier (OID), as numbers or by a common name plus an index:

| Form | Example |
|---|---|
| numbers, a leading dot is allowed | `1.3.6.1.2.1.1.3.0`, `.1.3.6.1.2.1.1.3.0` |
| a name and the index | `sysUpTime.0`, `ifInOctets.2`, `hrStorageUsed.1` |
| `next:` or `getnext:` and either form | `next:ifDescr` reads the first object after `ifDescr` |

The names are a small built-in table (SNMPv2-MIB system group, IF-MIB, IP, TCP, UDP, HOST-RESOURCES and a few
UCD-SNMP objects); there are no MIB files to load. Any other object is written as numbers. Write numbers
when you want **Browse tags** to mark the addresses a device already has: it compares the address text.

`set:`, `write:`, `trap:` and `inform:` prefixes are refused when the address is checked, with the reason.
Two addresses belong to the notification listener and are not OIDs: `trap.last_oid` and `trap.count` (see below).

## Data types

| Value on the wire | Usual dtype |
|---|---|
| INTEGER, Counter32, Gauge32, TimeTicks, Counter64 | an integer dtype that holds the number (`uint32` for Counter32 and Gauge32; a value that does not fit is `bad_decode`); `float64` is exact up to 2^53 |
| OCTET STRING | `string` (printable UTF-8 as it is, other bytes as hex pairs `0a:1b:2c`); text that is a decimal number can be read as a number |
| IpAddress, OBJECT IDENTIFIER | `string`, in dotted form |
| TruthValue (INTEGER 1 or 2) | `bool`: 1 is true, 0 and 2 are false |
| Opaque float and double | `float32`, `float64` |

TimeTicks are hundredths of a second. Counters wrap; OpenTag reads the value and does not compute rates
(use a derived tag).

A noSuchObject, noSuchInstance or endOfMibView answer makes that tag alone `bad_config`; no answer at all
makes the device's tags `bad_comm`. v3 authentication failures are `bad_comm` too, with the reason in the
device's last error (never with a secret).

`int8` and `uint8` are integer dtypes like the others (a value outside the range is `bad_decode`). `bcd16`, `bcd32` and
`date` are refused when the tags are planned (D-470): SNMP numbers are binary, and a DateAndTime is an octet string
whose form depends on the agent, which reads as `string`.

## Parameters

| key | type | default | meaning |
|---|---|---|---|
| `version` | `1` \| `2c` \| `3` | `2c` | SNMP version |
| `community_env` | text | none (community `public`) | name of the environment variable that holds the community (v1, v2c) |
| `username_env` | text | none | name of the variable that holds the v3 user name |
| `auth_password_env` | text | none | name of the variable that holds the v3 authentication passphrase |
| `priv_password_env` | text | none | name of the variable that holds the v3 privacy passphrase |
| `security_level` | `noAuthNoPriv` \| `authNoPriv` \| `authPriv` | `authPriv` | v3 only |
| `auth_protocol` | `md5` \| `sha` \| `sha224` \| `sha256` \| `sha384` \| `sha512` | `sha` | v3 authentication |
| `priv_protocol` | `des` \| `aes` \| `aes192` \| `aes256` | `aes` | v3 privacy (`aes` is AES-128) |
| `key_extension` | `reeder` \| `blumenthal` | `reeder` | how a short key is lengthened for AES-192 and AES-256 |
| `context` | text | empty | v3 context name |
| `max_per_request` | int 1-60 | 10 | objects per GET; halved by the driver when the agent answers tooBig, and remembered for the device |
| `use_bulk` | bool | true | walk with GETBULK (v2c, v3); v1 always uses GETNEXT |
| `bulk_repetitions` | int 1-100 | 10 | max-repetitions of a GETBULK |
| `max_walk` | int 100-1000000 | 20000 | objects read at most per browse listing |
| `browse_root` | OID | `1.3.6.1.2.1` (mib-2) | where **Browse tags** starts |
| `traps` | bool | false | receive traps and informs from this agent (v1 and v2c only) |
| `trap_port` | int 0-65535 | 1162 | UDP port of the listener; 0 = a port the system chooses (tests) |
| `trap_bind` | IP address or `auto` | `auto` | address the listener binds |
| `trap_community_env` | text | none (`community_env`, else `public`) | variable that holds the community the agent's notifications carry |

`bind_address` cannot be used with this driver (its SNMP library opens its own socket): a value is a configuration error
([local address](../../driver_params.md#local-address-and-host-names)).

`timeout_ms` and `retries` of the device apply to every request. After a timeout the driver opens a new
socket (a late answer to the old request is not mistaken for the next one).

## How it reads

- Polled tags are read with GET, `max_per_request` objects at a time. An agent that answers tooBig gets a
  smaller request. With SNMPv1 an object the agent does not have (`noSuchName`) makes only that tag
  `bad_config`; the rest is asked again.
- A `next:` tag is read with GETNEXT and takes the value of the object that follows its address.
- `opentag-engine check` shows the requests without touching the network. On connecting the driver
  reads `sysUpTime.0`, so a wrong community or a wrong v3 user shows at once.
- `opentag-engine identity` (and **Test connection**) reads the system group: `model` (sysDescr),
  `object_id` (sysObjectID), `uptime_s`, `contact`, `name`, `location` and `snmp_version`.

## Traps and informs

With `"traps": true` OpenTag also **listens** for the notifications an agent sends on its own: SNMPv1 traps, SNMPv2c
traps and informs. The tags stay polled as before; a notification only brings a value **earlier** than the next scan.
Without `traps` nothing changes and no socket is opened.

```json
"params": {"version": "2c", "community_env": "SW1_COMMUNITY", "traps": true, "trap_community_env": "SW1_TRAP_COMMUNITY"}
```

**What goes where.** A variable binding of a notification whose OID is the OID of one of the device's tags goes to that
tag at once, decoded exactly as a GET reply would be (the same type conversion and the same quality, so a value that does
not fit the tag's type is `bad_decode`). Its time stamp is the time OpenTag **received** the notification: a trap carries
`sysUpTime`, the agent's own clock in ticks since it started, which says nothing about the time of day, and no other time.
A binding that no tag reads is counted and dropped. A v1 trap is first translated to the v2 form (RFC 3584): its
`snmpTrapOID.0` is `snmpTraps.N` for the six generic traps and `enterprise.0.specific` for an enterprise-specific one, so a
tag with address `1.3.6.1.6.3.1.1.4.1.0` (type `string`) shows what the last notification was.

**Two special tags** need no OID: address `trap.last_oid` (type `string`, `snmpTrapOID.0` of the last notification from the
device) and `trap.count` (an integer type, the notifications received from this device since OpenTag started listening for it;
it restarts at 0 when OpenTag does). They are read-only like every tag, are delivered by the listener and never read from the
agent, and are refused with a message when `traps` is off.

**Informs** are acknowledged with a Response PDU, as RFC 3416 requires, once the notification has passed every check below.
That is a protocol reply and not a request: it has the sender's own request id and bindings, is no longer than the inform, and
goes to the address the inform came from. An inform sent again because the first acknowledgement was lost is acknowledged
again and applied once (same request id and content within 60 s). A trap is never answered.

**The listener.** One UDP socket per address and port, shared by every device that names the same ones, opened by the first
device that asks and closed when the last one stops. It is not opened while the device is not connected: a device that
cannot be polled does not receive notifications either. Notifications are routed by the **source address** of the datagram
(the `host` of the device, resolved when it connects), then by the community. If two devices have the same address, each one
whose community matches gets the notification.

- **Port.** The default is **1162**, not the registered 162, because 162 is a privileged port on Unix and the engine does not
  run as root. To use 162, either give the engine the capability (`setcap cap_net_bind_service=+ep` on the binary, or
  `AmbientCapabilities=CAP_NET_BIND_SERVICE` in its systemd unit) and set `trap_port` to 162, or leave 1162 and redirect
  162 to it (`nft add rule inet nat prerouting udp dport 162 redirect to :1162`), or in a container publish `162:1162/udp`.
  Then point the agent's trap sink at the OpenTag host and that port: for net-snmp `trap2sink HOST:1162 COMMUNITY` (or
  `informsink`) in `snmpd.conf`, on a switch the "SNMP trap host" with the UDP port, always with the community named by
  `trap_community_env`.
- **Address.** `trap_bind` is by default the local address the operating system uses to reach the agent (not every
  interface). If the agent sends to another address of the host, set `trap_bind` to it, or to `0.0.0.0` for every
  interface. The address is in the log (`snmp.notifications`).
- **Firewall.** Allow UDP to the port from the agents' addresses only; OpenTag checks the source address too, but a
  source address can be forged, and the community is sent in clear text.
- **Community.** The notification's community must equal `trap_community_env`'s variable, else `community_env`'s, else
  `public`. A different community, or none that matches the source address, is dropped.
- **Checks, in order.** Longer than 8,192 bytes; from an address no device of the listener has (dropped before anything is
  parsed); more than 2,000 datagrams a second (burst 500); not a well formed SNMPv1 or v2c trap or inform (strict BER, at
  most 128 bindings, an inform's error fields 0); SNMPv3 (not supported); a community that does not match. Every drop is
  counted, once a minute at most in the log (`snmp.notification_dropped`), and on `/metrics` as
  `driver_events_total{driver="snmp",event=...}` with the events `trap_accepted`, `inform_acknowledged`, `inform_repeated`,
  `varbind_unmatched`, `unknown_source`, `bad_community`, `malformed`, `version3_not_supported`, `unsupported_version`,
  `not_a_notification`, `too_many_varbinds`, `oversize`, `rate_limited`, `sink_closed`. Nothing is sent for a datagram that
  fails a check.
- **If the port cannot be opened** (in use, no privilege) the polls go on, the special tags are refused, a warning says why
  and the listener is tried again every 30 s.

**Liveness is the poll's.** A notification is not a keep-alive: no notification does not mean the agent is down, so the
subscription has no keep-alive and a silent agent is found by the scan, as before. A polled tag keeps the stale rule of the
scan. If a notification arrives while a poll of the same object is on the wire, the notification's value stands for that
tag (the poll cannot tell which came first), and the next scan corrects it; otherwise a poll that starts after the
notification is the newer value and replaces it.

**Not supported:** SNMPv3 notifications (`traps` with `version` 3 is refused when the project is loaded, with the reason:
receiving them needs the receiving side of the user-based security model, with the engine ids of informs, which this driver
does not have), SNMP over TCP or TLS, forwarding or storing the notifications themselves, and a tag per notification type.
Checked against OpenTag's simulator and against net-snmp's own `snmptrap` and `snmpinform`; not against a field device.

## Browsing and generating tags

**Browse tags** (and **Auto-generate tags**) in the web UI, or `opentag-engine browse NET/SW1`, walk the
agent from `browse_root`. A folder is an arc of the OID with objects below it (`system`, `interfaces`,
`ifEntry`, a vendor's number), a tag is an object. A scalar's instance `.0` is folded into the tag
(`sysDescr`, not `sysDescr` then `0`); the rows of a table are the tags of the column's folder
(`ifDescr_1`, `ifDescr_2`). Tag names have no dots (`enterprises_54321_4`), the address is the numeric OID,
the type follows what the agent reports (Counter32 is `uint32`, an OCTET STRING `string`) and the description holds
the SNMP type and, for text, the text.

The children of a folder are found without reading everything below them, so listing `mib-2` costs a few
requests, not one per row of the routing table. At most `max_walk` objects are read per listing, and the
answer says when that left something out.

## Importing from KEPServerEX

A KEPServerEX SNMP device is imported with its IP address, port and (when found) version. Its community
string, v3 user and passwords are **not** carried into the project: the report tells you to set the
`*_env` parameters. Tag addresses are kept as they are.

## Limits

No SET, no SNMPv3 traps or informs, no MIB parsing (the name table is small and fixed), no SNMP over TCP or TLS,
no IPv6 scoped addresses. Not verified: AES-192 and AES-256 key extension and SHA-2 authentication against
an independent agent (the tests use net-snmp's `snmpd`, which in common builds lacks them).

## Array tags: none (D-507)

An SNMP value is one OID. A table is columns of different types, a row of which is several OIDs, not an array
of one type; a column is a set of OIDs that differ in their last number. Make one tag per OID (a cell is the column OID
plus the row index); the planner puts them in the same GET (`max_per_request`), so it costs no extra request. An OCTET
STRING is already a string.
A tag with `array` on this driver is refused when the project loads, with this advice in the message.
