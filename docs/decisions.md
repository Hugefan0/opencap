# Decisions and deviations from PLAN.md

Each entry: what PLAN.md says, what we did, and why.

## Phase 0

### D-001 `Driver.plan()` returns a `Plan`, not `list[Block]`
PLAN §5 has `plan(tags) -> list[Block]`. We return `Plan(blocks, invalid)` so that tags
with an unusable address are reported once as `bad_config` and never sent on the wire
(PLAN §5.1 "Do not retry `bad_config` tags every cycle").

### D-002 Driver modules keep `plan()` pure and import protocol libraries lazily
`opencap check` builds block plans for every device without opening sockets, and works
even when a protocol library (pycomm3, snap7…) is not installed.

### D-003 Development interpreter is Python 3.14
The build machine has Python 3.14 only. `pyproject.toml` still says `>=3.12` and the
code avoids 3.13+ only features. The Docker image (Phase 5) pins 3.12.

### D-004 Real KEPServer export is a git-ignored fixture
`tests/fixtures/project.json` (raw KEPServer export) and
`tests/fixtures/kep2poller_output.json` (output of the old `kep2poller.py`) contain site
IPs and OPC UA / MQTT credentials. They are git-ignored; tests that need them are skipped
when the files are absent.

### D-005 Modbus block size follows the KEPServer device setting (32), not kep2poller's 64
PLAN §5.1: "default 64, cap at the KEPServer device value". All 29 devices have block
sizes of 32, so the real project plans to **268** blocks. kep2poller ignored the device
value and always used 64 (232 blocks); with the same 64 limit opencap plans 231.

### D-006 Modbus planner details (Kepware semantics)
- FC01/02 gap is `max_gap × 16` bits (64 by default), overridable with `max_gap_bits`.
- A tag larger than its per-FC limit (`min(param, 125 regs / 2000 bits)`) goes to
  `Plan.invalid`. It is never sent as an oversized request.
- Strings `4xxxxx.LLLH|L`: length 1–250 bytes, ⌈len/2⌉ registers. Byte order comes only
  from the H/L suffix, the value is cut at the first NUL and decoded as latin-1.
- Bits in registers are taken after `byte_order_big` is applied. With
  `modicon_bit_order`, bit 0 is the MSB.
- NaN, ±Inf and denormal floats are replaced with 0.0 (Kepware "Replace with Zero"),
  following the channel's `CHANNEL_NON_NORMALIZED_FLOATING_POINT_HANDLING`. New param
  `nonnormal_float`.
- Rejected addresses (Kepware rules): a register bool without `.b`, a non-bool on a coil
  or discrete input, a bool array on a register, an array on a `.b` or string address,
  and reference 0 when zero-based addressing is on.
- Tags at the same address are one wire item, decoded once and served to every name.
- Not supported (absent from the project): "Treat Longs as Decimals", BCD/LBCD/Char/Byte types.

### D-007 `DecodeError` lives in `drivers/base.py`
All drivers return `DecodeError(reason)` as a per-tag value from `decode_block()`. The core
maps it to `bad_decode`. One shared frozen dataclass replaces the per-driver copies.

### D-008 pycomm3 behaviour that differs from PLAN §5.1 (Allen-Bradley)
- **Micro800: no Multiple Service Packet.** `LogixDriver.read(*tags)` sends one request per
  tag when the target is a Micro800 (`logix_driver.py`: `if len(parsed_tags) != 1 and not
  self._micro800`). The 66 Micro800 devices cost **6,727 requests per full pass**, up to
  378 on one device (~23 s at 60 ms RTT). Batching would give ~511. **Phase 2 must test
  multi-service on a real Micro800 (pycomm3 override, or libplctag as the plan's fallback)
  before cut-over.**
- `SLCDriver.read(*addrs)` sends one PCCC request per address, so one `PcccBlock` = one
  wire request. PCCC byte count, file and element numbers are 1 byte each: reads are
  capped at 255 data bytes (`request_size` is clamped to 255), elements > 255 and files
  outside 1–255 are invalid.
- pycomm3's `B3/n` bit-number parsing is buggy (always bit 0) and `I:x/b` rejects b > 15.
  We always read whole words and decode bits locally.
- T/C sub-elements cannot be block-read (`{n}` not accepted); each `.ACC`/`.PRE`/bit is its
  own 6-byte read. ST is supported (84 bytes, `{1}`/`{2}` only). RTC/HSC function files and
  A/R/MG/PD files are not, so `RTC:0.HR`/`.MIN` (4 devices) are `bad_config`.
- N and B words come back signed. Masking to uint16 and int→float for `N` tags typed
  float32 (`N66:10`, 9 tags) are done on our side. **Check on site** whether KEPServer
  converts the int or combines two words for those 9 tags.
- Logix packing is greedy by response size against the connection size (4000 B with
  Extended Forward Open, else 500 B). KEPServer's 500 B setting is only applied if the driver
  sets `plc._cfg["connection_size"]` (Phase 2). `read()` does not de-duplicate names; we do
  (229 duplicate Micro800 addresses). Tag lookup is case-sensitive.

### D-009 PCCC-style addresses on a Micro800 device are `bad_config`
One device (Micro800 driver in KEPServer) has 132 PCCC-style addresses (`F28:0`,
`B3:0/14`) that a Micro800 cannot serve. They fail in KEPServer too, so the device is
probably set to the wrong driver. The 13 symbolic names on PCCC devices are `bad_config`
as well.

### D-010 KEPServer importer rules
- **Source** is the raw KEPServer `project.json` (UTF-8 BOM). The old `kep2poller.py`
  output (`kep2poller_output.json`) is used only as a test oracle. Tag names, addresses,
  types, scan rates, IP/port and unit id match it for every device.
- **The 2 OPC UA devices are kept** although their channels ("Test", "Test_OPC1") look like
  test channels. PLAN §1/§5 need them for the `opcua_client` driver. Their credentials are
  never copied; the importer writes env var names `OPENCAP_OPCUA_<CHANNEL>_USER` /
  `_PASSWORD` instead.
- `retries` = KEPServer retry attempts − 1, because Kepware counts the first request (3 → 2).
- Data types: Char → int16 and Byte → uint16, each with a warning. BCD, LBCD and Date tags are
  imported disabled. Default (−1) takes the device's default data type.
- Modbus port comes from the device key (502). The channel port key is not the PLC port.
- Scan mode 2 ("all data at scan rate"): device `scan_ms` = rate, tag rates dropped.
  Scan mode 1 ("no faster than"): `min_scan_ms` = max(default, rate).
- A trailing-space id string such as `"192.0.2.10 "` (one device) is recovered.
  kep2poller dropped this device.
- Kepware's scaled data type has no field in `Scale` and is dropped (20 tags; 4 scale to Word).
- Mitsubishi `plc_type = "Q"` for KEPServer model 5 is a guess. **Confirm on site.** The
  OPC UA security-policy and message-mode code mapping is also unverified.

### D-011 Same-address report
Pairs are counted as n−1 per (device, address), which is how kep2poller reached
**1,248**. Counting all pairs would give 1,533. The report also covers excluded devices,
with a `status` column. Classification heuristic: **suspect** = different data types, a
different last word (`_Y` vs `_B`, START vs STOP), or only an index differs
(LEVEL_1 vs LEVEL_2). **alias** = a copy number (`X` vs `X_1`) or the same last word
(EU_MAX vs LEVEL_1_MAX). It is deliberately conservative: some aliases (e.g.
SEWAGE_LAST_DAY vs SEWAGE_PREVIOUS_DAY_TOTALIZER) come out as suspect.

### D-012 Config layering
Publish settings, lowest priority first: devices.json → `devices_map.yaml` `defaults` →
`overrides.yaml` `publish` → the device's `devices_map.yaml` entry. Default topic:
`opencap/<slug(channel)>/<slug(device)>/data`, lowercase, MQTT-safe (e.g.
`opencap/site_001/8_pump/data`); the `opencap` level is `mqtt.topic_prefix` (D-028). `devices_map.yaml` is never rewritten by an import. New devices are
appended as `stub: true`, or written to `devices_map.stubs.yaml` when appending is not safe.
**Amended by D-041:** the config API and the web UI edit entries of `devices_map.yaml` in
place when an operator changes them, keeping comments and key order (falling back to a
rewrite that keeps the header and is reported); an import through the API still only appends.

## Phase 1

### D-013 Modbus driver I/O (pymodbus 3.16)
- `AsyncModbusTcpClient(host, port, timeout, retries=0, reconnect_delay=0)`: pymodbus's own
  retries, auto-reconnect and auto-disconnect are off. The ChannelWorker owns retries and
  backoff. The unit id keyword is `device_id=`.
- The driver's own `device.timeout_ms` timer decides timeouts. pymodbus's timer is set 1 s
  later so a timeout is never confused with another I/O error. Timeout → socket closed
  (`close_on_timeout`, as KEPServer) → `CommError`.
- pymodbus does not fail a request in flight when the peer closes the socket. The driver
  races the request against the connection-lost signal, so a stopped PLC gives
  `ConnectionLost` at once instead of after the timeout.
- Exception codes 01/02/03 → `BlockConfigError` (tags `bad_config`, block skipped until
  reload); other codes → `CommError`.
- `identity()` uses FC43/14 (objects 0x00–0x06 → vendor, product_code, revision…). A timeout
  there does not close the socket, because many devices silently ignore FC43.
- `Driver.connected` is part of the base interface. Before a retry the worker reconnects
  once, immediately, if the socket was closed by a timeout (KEPServer does the same).

### D-014 Test simulator
`tests/helpers/modbus_sim.py` serves synthetic devices on ephemeral ports with an
independent encoder (word, dword and byte order, bit numbering). Breaking any of those in
the driver makes the round-trip tests fail (mutation-checked). `make_sim_devices(30, 53)`
= 30 devices, 1,590 tags, 276 blocks. Fault switches: `mute`, `exception_code`,
`short_reply`. pymodbus's datastore classes are deprecated, so the simulator uses its own
store.

### D-015 Core polling engine
- **One request on the wire per channel.** Each device has its own task, but every connect,
  read and close takes the channel's first-in-first-out wire lock, so devices take turns
  request by request.
- **Cycle outcome:** *good* = at least one block succeeded; *failed* = nothing succeeded
  and at least one block failed on the wire (CommError after retries, ConnectionLost,
  failed connect, or backoff still pending); *neutral* = every block rejected with
  `BlockConfigError` (health unchanged).
- **States:** `offline` at start and after a failed cycle; `ok` after a good cycle;
  `demoted` after `demote_after` consecutive failed cycles (connection closed). When the
  demotion ends, one probe runs: success resumes, failure demotes again.
- **Safety net** on every driver call: `timeout_ms × 1.25 + 0.1 s`. When it fires it counts
  as a CommError and closes the connection.
- Before a retry, a closed socket is reopened at once inside the same retry budget. Only a
  failed `connect()` starts the 1 s → 60 s backoff, which resets on a successful connect.
- Start jitter is U(0, 5 %) of the rate (one-sided). Overrun: missed slots are dropped,
  and the next cycle is due at `max(ended, started + rate)`.
- Stale marking runs from a per-channel tick (between 0.02 and 1 s), not only after cycles.
  Scaling also applies element-wise to arrays.
- `read_once` works on disabled devices, ignores demotion, makes one connect attempt even
  during backoff, feeds health and calls `on_cycle`.
- **Known limit (same as KEPServer):** a device that accepts TCP but never answers slows
  the other devices on its channel until it is demoted. At real settings
  (~9 blocks × 3 attempts × 2 s) that is about 54 s per cycle, roughly 2.7 min before
  demotion. Each real site is one device per channel, so other sites are not affected.

### D-016 Northbound: outbox-always store-and-forward
PLAN §7.3 says to write to SQLite "if publish fails or the broker is down". We write
**every** message (data and status) to the SQLite outbox first (WAL, `synchronous=NORMAL`).
The link drains it in id order, in windows of 32, and deletes a row only after its PUBACK.
This gives ordering, no loss across broker outages, and survival across a process
restart, at the cost of one small SQLite write per message (~15 msg/s for 144 devices at a
10 s interval). QoS 1 means a message can arrive twice at a reconnect. `max_bytes` caps
topic + payload bytes (not file size), and the oldest rows are dropped first
(`saf_dropped_total`).

### D-017 Payload and publishing details
- Floats are rounded to `float_decimals` **decimal places** (PLAN §7.1 says "significant
  decimals"). `-0.0` becomes `0.0`. A NaN or infinite value makes the tag bad.
- A missing SubDeviceId is sent as JSON `null`; the code never invents one.
- A device with no good read since start publishes **no data**, only status messages.
- In `interval` mode the first data message goes out one interval after start.
- `on_change` sends the full snapshot each time. A quality change means good ↔ not good.
  The deadband is absolute and compared with the last published, rounded value.
- Status messages (retained) are sent at start, on a state change (checked every 1 s) and
  every 60 s. `stop()` publishes `offline` (retained) before a clean disconnect. The
  last-will topic is `opencap/poller/<slug(instance)>/status` (prefix configurable, D-028).
- aiomqtt's `publish(qos=1)` returns only on a real PUBACK (paho fires `on_publish` for
  QoS > 0 only from its PUBACK handler). A lost connection does not wake a waiting publish,
  so the link watches `client.messages` to detect a disconnect and opens a new client per
  connection.
- On Python 3.13+ `ssl.create_default_context` rejects a CA certificate without keyUsage.
  Python 3.12 (Docker image) accepts it. Install `tzdata` in the image; without a tz
  database the payload falls back to a fixed +05:30 offset.

### D-018 Phase 1 outage test: what failed, and why it was the test, not opencap
The broker-outage acceptance check failed intermittently while it was being built. Every
cause found was in the test setup. Established by probes (link-PUBACK, broker-parse,
broker-route and subscriber markers on every message):
1. **The link deletes an outbox row only after a real PUBACK.** paho fires `on_publish` for
   QoS 1 only from its PUBACK handler. When the link was cut 20 times right after its outbox
   emptied, it never deleted a message the broker had not parsed.
2. **amqtt PUBACKs on arrival and routes later, at ~1,600 msg/s.** The link drains an
   18,000-message backlog (a 10-minute outage) in ~4 s; amqtt delivered all 18,000 to the
   subscriber 7 s after that.
3. **amqtt discards acknowledged-but-unrouted messages when the publisher disconnects.**
   16 of 20 cuts lost 5–24 messages while amqtt was still busy, none when it had caught up.
   Mosquitto routes before it PUBACKs, so it does not have this window.
4. **Test mistakes:** comparing after a fixed wait (too early for a backlog), and including
   the newest batch, which is always still in transit because the poller keeps publishing
   every interval. The second caused the recurring "one message missing on the last few
   devices" failures, some of which were first blamed on amqtt's shutdown.
Inferred from amqtt's code but not proven by a probe: a broker *shutdown* can also drop
messages it has PUBACKed but not yet routed. The test broker keeps an in-hand counter
around `_handle_message_delivery` as a safeguard, and records every message it accepts.
**The test now:** cuts the network between poller and broker (D-021) once the broker is
idle; after the backlog drains, freezes the set of messages produced so far; waits until
every one of them is at the broker and at the subscriber, in order; fails with the missing
counts otherwise. Production should use a broker with persistence (e.g. Mosquitto,
`persistence true`). The backlog burst after a long outage should be load-tested against
the real SubDevice JSON broker.

### D-020 Acceptance test timing
The Phase 1 acceptance test polls at production-like timing (1 s scan, 1 s timeout, 2 s
publish interval). At 200 ms scans, 30 devices plus the broker and subscriber in one Python
process went briefly `stale` (no good read within 3 × 200 ms) whenever the machine was busy
(load ≈ 9 on 8 cores). That was correct poller behaviour, but a test artefact.

### D-019 Admin API auth
`/health` and `/metrics` are open for monitoring. Every other route needs
`Authorization: Bearer <token>`, read from the env var named by `api.token_env`. With no
token set, the API refuses to start unless bound to a loopback address. Device ids contain
`/`, so routes use a path parameter and the specific `/values` and `/read-once` routes are
matched first.

### D-021 Acceptance outage is a network cut, not a broker shutdown
PLAN Phase 1 says "stopping the broker for 10 min loses no messages". The acceptance test
cuts the TCP path between the poller and the broker (`tests/helpers/netcut.py`: connections
reset, new ones refused) and keeps the broker running. That is what the real IPsec link does,
and it avoids testing amqtt's shutdown behaviour (D-018). **Still to do on a real broker:** a
broker-restart test against Mosquitto with `persistence true` in staging.

### D-022 Test servers that restart use ports outside the ephemeral range
A server restarted on the same port must not sit in the kernel's ephemeral range
(32768–60999 here). During the 10-minute run a reconnecting client was handed the broker's
port as its own source port and connected to itself (TCP self-connect), so the broker could
not restart ("address already in use"). `stable_port()` picks a free port below the range.

## Phase 2

### D-023 Cycle time per site: a periodic INFO summary
PLAN Phase 2 asks for "cycle time per site logged", and PLAN §9 allows only state changes
at INFO. Each device emits one INFO `device.stats` line every `stats_interval_s` (poller.yaml,
default 300 s; 0 = off): cycles, mean and max cycle ms, overruns, bad cycles, state. The
`poll_cycle_seconds` histogram keeps the full distribution for Prometheus.

### D-024 Own CIP/EtherNet-IP simulator for Allen-Bradley tests
`cpppo` cannot serve pycomm3: it lacks Get Instance Attribute List (0x55), and pycomm3 will
not read without an uploaded tag list. libplctag has no Python 3.14 wheel. So
`tests/helpers/cip_sim.py` implements what pycomm3 1.2.16 sends: RegisterSession,
ListIdentity, identity Get Attributes All, (Large) Forward Open/Close, the program name, the
paged tag-list upload, UDT templates, Read Tag, Read Tag Fragmented and Multiple Service
Packet. Stock pycomm3 works against it unmodified.
- Revisions: Logix 20.11 (a 1756-L61 stops at v20, so symbolic addressing), Micro800 12.11.
  pycomm3 uses instance-id addressing only at revision ≥ 21 and never on a Micro800.
- Connection size 4000 with Large Forward Open, 500 with the standard one.
- A refused Multiple Service Packet gets general status 0x08 with no body. pycomm3's own MSP
  path then raises `DataError`, and `generic_message` reports "Service not supported".
- Unknown names: absent from the uploaded list → pycomm3 says "Tag doesn't exist" without
  sending anything; on the wire an unknown symbol gives 0x04, an unknown instance 0x05.
- Read-only: write and set-attribute services (0x4D/0x4E/0x53, 0x02/0x04/0x10) get 0x08 and
  are counted. Not simulated: multi-dimensional arrays, Logix BOOL arrays, arrays of UDTs,
  nested UDTs, program-scoped tags, I/O module tags, connection limits.

### D-025 ab_logix driver on pycomm3 1.2.16, with Micro800 batching
- **Batching hook:** a small `LogixDriver` subclass routes Micro800 reads through pycomm3's
  own `_read_build_multi_requests` when batching is on. It records each reply's CIP status,
  raises on an unusable Multiple Service Packet reply (bad general status, BufferEmptyError
  on 0x08, wrong reply count), keeps the raw reply, reads exactly one encapsulation message
  per reply (pycomm3's reader loops forever if the PLC closes mid-reply), and refuses every
  write and set service. Tests pin each hook with crafted replies through real pycomm3.
- **Probe on connect:** a batched read of two existing tags. Accepted → batching on; 0x08,
  malformed reply, `DataError` or a failing probe tag → off; no reply → connect fails. After
  2 probes in a row with no usable answer, batching stays off without probing. A batched read
  that later fails as a whole switches batching off at runtime (`auto` only). In simulation
  a 402-tag pass took 11 requests batched vs 402 without; at the acceptance level 9 vs ~420
  requests in 3.5 s. **Untested on real Micro800 firmware**: check `opencap identity`.
- **Tag existence:** the tag list is uploaded once per driver instance and reused on
  reconnects (`init_tags=False`), keyed by controller name, product code, serial and
  revision. Names not in it are `bad_config` and never sent. Tags are always addressed by
  name, never by symbol instance id, so a reused list cannot point at the wrong tag. Name
  lookups fall back to case-insensitive (logged once).
- **Errors:** connect failure, reset, peer close or encapsulation error → `ConnectionLost`;
  reply timeout → socket dropped, `CommError`; unusable batched reply → `CommError`; CIP
  0x04/0x05/0x16/0x26 (or 0xFF with 0x2104/05/07) per tag → `bad_config`; other per-tag CIP
  errors → `bad_comm`; unparseable value → `bad_decode`.
- **Core budgets:** `Driver.connect_timeout_s()` lets a driver ask for a longer connect
  (ab_logix: ≥ 60 s for the first tag-list upload, 5 × timeout after). The read safety net is
  `safety × block.wire_requests()`, so a refusing Micro800's 40-request block is not cut off.
- **Known limits:** a program download that changes a tag's type with the same controller
  identity is not detected until restart or reload; tags added in the PLC stay `bad_config`
  until the driver is recreated; one unparseable UDT template fails pycomm3's whole upload.
- `opencap check` estimates Micro800 cost **without** batching (upper bound). With batching
  accepted the real request count is far lower.

### D-026 PCCC simulator for SLC/MicroLogix tests
`tests/helpers/pccc_sim.py` subclasses the CIP simulator and adds the PCCC object (class
0x67, Execute PCCC 0x4B): typed logical reads with 3 and 2 address fields (FNC 0xA2/0xA1),
diagnostic status (CMD 0x06/FNC 0x03) and the system-file directory in each layout pycomm3
picks by catalog prefix. Stock pycomm3 `SLCDriver` works against it unmodified.
- pycomm3 `open()` is TCP + RegisterSession only; the first request sends a Large Forward
  Open, which SLC/MicroLogix refuse (0x08), then a standard one (connection size 500).
  pycomm3 adds route [1, 0] to a bare `ip:port`.
- A missing file, wrong file type or read past the end gets STS 0x10: pycomm3 reports
  "Illegal Command or Format, Address may not exist or not enough elements in data file".
  STS 0xF0 hides the reason in EXT STS, which pycomm3 drops. PCCC writes get STS 0x60 and
  are counted. The 0x10 mapping follows pycomm3's error table; it is not confirmed on real
  hardware.
- `tables_for(tags)` builds data tables that cover a device's addresses, so the 30 real
  PCCC devices can be simulated with their real tag lists and block plans.
- **Real-project finding:** on one SLC device, one tag is `F54:17`
  while its 36 siblings use `N54` (`N54:17`, …). It cannot read on the PLC and is
  `bad_config`. Check it on site; it is almost certainly a typo in the KEPServer project.

## Phase 3

### D-027 ab_pccc driver on pycomm3 1.2.16 `SLCDriver`
- **Shared CIP plumbing:** the safe socket reader (fails on a peer close instead of looping),
  timeout and comm-error helpers and the write-service guard live in
  `drivers/_cip_common.py`; ab_logix imports them unchanged.
- **Connect:** RegisterSession, ListIdentity, a standard Forward Open (500 B; the Large one
  that SLC/MicroLogix refuse is skipped), then the processor type (diagnostic status), so
  connect errors surface in `connect()`. Budget: max(60 s, 20 × timeout) until the file
  directory is known, then 6 × timeout + 1 s.
- **File directory check (`params.file_check`, default true):** read once per driver
  instance, cached by identity, then every block is checked before sending (missing file,
  wrong type, too short → `BlockConfigError`, nothing sent). pycomm3's
  `get_file_directory()` is not used as is: it prints to stdout and loops forever on an empty
  chunk. The driver uses pycomm3's size and chunk reads with a request budget and its own
  parser. The directory is trusted only if it starts with O0, I1, S2 and the last element of
  the highest N/F/L/B file reads while the next one fails with an address error; otherwise
  the check is skipped and the PLC's own errors decide. **The directory layouts come from
  pycomm3 and are marked untested there: check `opencap identity` (`file_directory`, `files`)
  on a real PLC.**
- **Errors:** STS 0x10, 0x50, and 0xF0 with EXT 01–07/09/0A/11/12/13/17 → `BlockConfigError`;
  other STS/EXT, STS 0x60, and CIP errors → `CommError`; CIP 0x01, encapsulation error, reset
  or peer close → `ConnectionLost`; reply timeout → socket dropped, `CommError`. EXT STS is read
  from the raw reply because pycomm3's `Tag.error` drops it.
- **Read-only:** the subclass sends only PCCC (0x0F, 0xA2), (0x0F, 0xA1) and (0x06, 0x03) and
  refuses everything else, including data-log queue reads (they remove entries).
- A block that runs partly past the end of a file makes all its tags `bad_config`.
- **Simulated acceptance, real-shaped:** the 30 real PCCC devices with their real tag lists
  and block plans: 10,298 tags verified (KEPServer scaling included), 21 `bad_config` at plan
  time (RTC, symbolic), 1 rejected by the directory (`F54:17`), 694 blocks → 691 requests/s at
  a 1 s scan (one request per block).

## Open-source project setup

### D-028 Configurable MQTT topic prefix (`mqtt.topic_prefix`)
Every derived topic used to start with a hard-coded `opencap/`. `poller.yaml`
`mqtt.topic_prefix` (default `"opencap"`, so existing deployments are unchanged) now sets
the first level(s) of the default data topic `<prefix>/<channel>/<device>/data` (applied
by the loader), the device status topic `<prefix>/<channel>/<device>/status`, and the LWT
and online topic `<prefix>/poller/<instance>/status`.
- The prefix is used **verbatim**: it is not slugged, so `Acme/plant-1` stays as typed.
  Channel, device and instance levels are still slugged. A prefix may have several
  levels; it is rejected at load time if it is empty, contains `+`, `#` or NUL, starts with
  `$`, or has an empty level (`/x`, `x/`, `x//y`).
- An explicit `publish.topic` (`devices_map.yaml` or `overrides.yaml`) is used as is; the
  prefix does not apply to it.
- `default_topic()`, `status_topic()`, `lwt_topic()` and `Publisher` take the prefix as an
  optional argument that defaults to `opencap`, so existing callers keep working.
- **Reload:** a changed prefix moves the data and status topics at the next reload (the
  loader and the publisher are rebuilt). The MQTT link, and with it the LWT topic and
  every other `mqtt` setting, is built once at start, so those change only at restart.
  A reload that changes `mqtt` logs `mqtt_settings_changed`. Retained status messages
  under the old prefix stay on the broker until they are cleared.

### D-029 CI runs on Python 3.12 and 3.13
D-003: development was on 3.14 only. CI (`.github/workflows/ci.yml`) now runs
`pytest -m "not acceptance"` on 3.12 and 3.13 for every push and pull request, and
`pytest -m acceptance` on both nightly and on manual dispatch (`OPENCAP_OUTAGE_S` is an
input, default 8 s). Running the suite on 3.12.3 and 3.13 exposed no incompatibility; no
code change was needed. A third job builds the wheel, installs it in a clean virtualenv,
builds the container image, and smoke-tests it (`--help`, `import-kep` of the sample
project, `check`, non-root uid). `pyproject.toml` now needs setuptools ≥ 77, which is what
reads the SPDX `license = "Apache-2.0"` expression and `license-files` (PEP 639).

### D-030 Packaging: container image, systemd, logs
- **Image:** `python:3.12-slim` (D-017: 3.12 accepts a CA without keyUsage), a
  two-stage build (wheels, then a runtime image with no build tools). `tzdata` is
  installed for `payload.timezone`. It runs as the non-root user `opencap` (uid 10001)
  from `/opencap`, so the default `saf.path` `data/saf.sqlite` lands in the
  `/opencap/data` volume; config is a second, read-only volume. Entrypoint `opencap`,
  default command `run --config /opencap/config`. `EXTRAS` (build arg) selects drivers.
  The health check probes `/health`, which is liveness only (it answers while the process
  runs).
- **API in a container:** the default `api.bind: 127.0.0.1` is not reachable through a
  published port. The image does not change the default; the deployment guide says to set
  `api.bind: 0.0.0.0` together with a token, which D-019 enforces.
- **systemd:** `Restart=on-failure`, no start limit, secrets from an optional
  `EnvironmentFile`, `StateDirectory=` as the working directory, a hardened sandbox, and
  SIGHUP as `ExecReload`.
- **Logs:** opencap never writes or rotates log files. JSON lines go to stdout, and
  journald, Docker's log driver or WinSW rotate them (`docs/deployment.md`).

### D-031 Windows: no SIGHUP, selector event loop, WinSW
- `Poller.run_forever()` referenced `signal.SIGHUP`, which does not exist on Windows, so
  `opencap run` failed there with an `AttributeError` before it started. The signal table
  now includes SIGHUP only where it exists. On Windows, reload is `POST /reload`.
- aiomqtt (paho) needs `loop.add_reader`, which the default Windows `ProactorEventLoop`
  lacks. `opencap run` passes `asyncio.run(..., loop_factory=event_loop_factory())`:
  `SelectorEventLoop` on Windows, the default loop elsewhere.
- The service wrapper is WinSW v2 (`deploy/windows/opencap-service.xml`). It runs
  `python.exe -m opencap run` (one process, so WinSW's Ctrl+C on stop reaches opencap;
  asyncio turns it into a cancellation, and `run_forever()` then calls `stop()`; asyncio
  then re-raises `KeyboardInterrupt`, which `opencap run` turns into a clean exit 0). It
  restarts on failure and rolls logs by size. That stop path was checked on Linux with
  `add_signal_handler` disabled, as on Windows: `poller_stopped` and every channel closed.
- **Not tested on real Windows yet.** Both fixes are covered by unit tests on Linux; the
  WinSW setup follows WinSW's documentation. *(Superseded by D-082: CI tests it on Windows.)*

### D-082 Windows CI: what running on windows-latest found (#35)
CI now runs the fast suite (and the acceptance suite nightly) on windows-latest with Python
3.12, plus a WinSW service smoke test (`deploy/windows/service_smoke.py`). D-031's fixes hold:
the shipped `opencap-service.xml` installs, starts, answers `/health` with MQTT connected, and on
`stop` WinSW's Ctrl+C gives `poller_stopped` and exit code 0 in about half a second.
- **Expected:** the tests would run unchanged. **Found:** they ran on asyncio's default Windows
  loop (proactor), where aiomqtt cannot work, so every MQTT test hung to its timeout.
  `tests/conftest.py` now selects the selector loop on Windows, as `opencap run` does. That loop
  cannot start asyncio subprocesses on Windows, so test helpers start child processes with
  `subprocess` in a worker thread (`run_process` in `tests/helpers/engine.py`).
- **Platform differences, not product bugs**, handled in the tests: no POSIX mode bits, SIGKILL
  or SIGHUP; a refused TCP connect is reported only after 1-2 s of SYN retries; a UDP datagram
  to a closed port comes back as `ConnectionResetError`; a socket closed with unread data is
  reset (WebSocket 1006 before 1009); `socket.socketpair()` is a loopback TCP connect; text-mode
  writes turn `\r\n` into `\r\r\n`. Tests that need a POSIX pty skip with a reason.
- **Python 3.12 on Windows:** `time.monotonic` ticks every ~15.6 ms and asyncio may run a timer
  that early. Timing tests allow the clock's resolution. One product fix came out of it: the
  system-tag tick (spec §2.1) fired up to ~22 ms before its UTC second, so `_System._DateTime`
  read `19.978` for second 20 and second 19 was ticked twice; the task now waits out a wake that
  is less than 250 ms early (a clock stepped back is not waited out). Cycle-time metrics are
  quantised to that tick (a fast cycle reads 0 ms): #199 measures durations with `perf_counter`.
- **WinSW 2.12 quirks:** `stop` can return before the service enters "stop pending", and
  `status` prints `Started` for anything but Stopped, so the smoke test polls `status`. Logs are
  named after the executable (`opencap-service.out.log`), not the service id.

## Rust engine

### D-032 Rust engine slice 1: what is identical, how it is proven, and where it differs
RFC 0001 (`docs/rfc/0001-rust-engine.md`) adds `engine/`: Modbus TCP, MQTT with the outbox,
the admin API and `run`/`check`/`read`/`identity`, ported rule by rule from the Python engine.
- **Proven identical:** the Phase 1 acceptance suite passes against the Rust binary with the
  same simulators, broker and assertions (`OPENCAP_ENGINE=rust`, adapter in
  `tests/helpers/engine.py`; also with a 60 s outage: 930 messages produced during the cut,
  0 lost). 229 golden payload cases generated by Python are byte-identical
  (`tests/helpers/payload_golden.py`). `check -v` (every block, warnings) and `read` print the
  same text. An outbox file written by either engine is drained or read by the other.
- **Byte identity needs CPython's float rules:** `round(x, n)` is exact decimal rounding with
  ties to even (Rust's exact `{:.n}` formatting matches it); `json.dumps` writes floats with
  `repr()` (shortest round-trip digits, exponent form below 1e-4 and from 1e16, two-digit
  exponents); strings are escaped as with `ensure_ascii=False` (`\u00XX` in lower case).
  Timestamps are truncated to microseconds, Python's precision.
- **Deliberate differences** (RFC 0001 §2.9): an unknown `driver` name loads and is reported
  as not implemented instead of rejecting `devices.json`; invalid driver `params` are a plan
  error for that device instead of stopping the process; no pydantic lax coercion; YAML 1.2
  (`yes`/`no` are strings: write `true`/`false`); a Modbus peer close on an idle socket is
  seen on the next request (ConnectionLost, reopen, same attempt) instead of before it;
  `read-once` on an unusable device returns 500 with a `detail` body; `/metrics` has no
  `_created` samples; log lines carry the event name in `message` instead of `event`.
- **rumqttc acknowledgements:** `publish()` returns when the request is queued, not on
  PUBACK. The link matches each PUBACK to its outbox row through the order of rumqttc's
  `Outgoing::Publish(pkid)` events, deletes a row only after its PUBACK, and uses a new client
  and event loop per connection. rumqttc reports the same error for an invalid topic and for
  a closed event loop; the link drops a row only if the topic is invalid, otherwise it treats
  the error as a lost connection and keeps the row.
- **Test-only hook:** `OPENCAP_PUBLISH_TAP=<file>` makes the engine append every message
  handed to the MQTT link to that file (JSON lines) before it enters the outbox; the
  conformance adapter uses it where the Python test spied on `link.publish`.

## Serial PLCs: Allen-Bradley DF1, Modbus RTU (M1)

### D-033 Serial transports, and one connection per physical line
- `params.transport` selects how a serial line is reached: `tcp` (raw TCP to a serial-over-TCP gateway or
  virtual COM server, the migrated site's setup), `serial` (a local port; the device path goes in `Device.host`,
  `port` 0, so no new field and the API/`check` still show where the device is), `rfc2217`, or `unmapped`.
  pyserial is the optional extra `serial`; a TCP gateway needs no extra package.
- **Shared lines.** Several devices on one line (stations behind a bridge, unit ids on RS-485, several KEPServer
  devices on one COM port) must share one connection: a serial port opens once (pymodbus opens it exclusively)
  and many gateways accept one TCP client. `_serial.LinkPool` (one per event loop) hands every driver on the same
  endpoint (kind, host, port) the same open link; an error that closes the line closes it for all of them (they
  reconnect on their next request); the last driver to leave closes it. The ChannelWorker's wire lock already
  allows one request per channel; a per-line lock also serialises devices of different channels pointed (by
  mistake) at one line.
- Errors: open failure, peer close, hang-up (EIO on a tty) → `TransportClosed`, a `ConnectionLost`; a read
  timeout is a `TimeoutError` that the drivers turn into `CommError`.
- RFC 2217 goes through pyserial's `rfc2217://` client (polled reads, no file descriptor), tested against
  pyserial's own `PortManager`. pymodbus' serial transport needs a file descriptor, so modbus_rtu offers no RFC 2217.
- Test artefact: a Linux pty refuses parity on every open but the first (EINVAL from tcsetattr); the pty tests
  use 8N1. Real serial ports do not do this.

### D-034 ab_df1: own DF1 full-duplex link layer, PCCC reads from the ab_pccc planner
- No maintained Python DF1 library exists, so the link layer is in `drivers/ab_df1.py` (DF1 manual 1770-6.5.16):
  DLE STX/ETX framing, DLE stuffing (check bytes are not stuffed), BCC and CRC-16/ARC (over data + ETX, low byte
  first), DLE ACK/NAK/ENQ (also embedded in a frame), NAK → resend (`nak_retries` 3), ACK timeout → ENQ
  (`ack_timeout_ms` 1000, `enq_retries` 3), duplicate detection on SRC/CMD/STS/TNS. The whole transaction is
  bounded by `device.timeout_ms`; the ChannelWorker's retries use a new TNS.
- **Reads:** one `ab_pccc` block = one protected typed logical read, CMD 0x0F FNC 0xA2 with exactly the fields
  pycomm3 sends over EtherNet/IP (cross-checked against pycomm3's `parse_tag`); `read_fnc: a1` selects the
  two-field variant. Reply bytes become exactly what pycomm3's `_parse_read_reply` returns (cross-checked on random
  data for every block kind), so `ab_pccc.decode_block` decodes both drivers identically. `plan_pccc()` was pulled
  out of `AbPcccDriver.plan` (behaviour unchanged) so both drivers share it.
- **Reply matching by TNS and CMD | 0x40 only, not by SRC.** On a point-to-point full-duplex link the PLC answers
  from its own configured station number whatever DST said; checking SRC would reject every reply of a PLC whose
  station differs from the KEPServer device id. A different SRC is counted (`source_mismatch`) and logged once.
  Late and duplicate replies are ACKed and dropped (a late reply after a timeout is never taken for a newer request).
- `close_on_timeout` defaults to **false** (Modbus: true): TNS matching makes a late reply harmless, and closing a
  serial port or gateway socket does not help a PLC that does not answer; demotion still closes the line.
- No file-directory check over DF1 (reading system file 0 is ~35 extra requests on a slow line): a block for a
  missing file is rejected by the PLC's STS 0x10 → `BlockConfigError`, as `ab_pccc` does without a directory.
- **Known DF1 gap (spec behaviour):** if a frame is lost entirely after earlier traffic, the PLC answers our ENQ
  with its last response (the ACK of the previous frame); we then wait for a reply that never comes and the
  attempt fails within `timeout_ms`. The worker's retry succeeds. On a fresh line the last response is NAK and the
  frame is resent at once.
- Not supported: half duplex, PLC-5 typed reads (FNC 0x68), DH+/DH-485 routing beyond DST/SRC, unsolicited PLC
  messages (ACKed, dropped), writes (only (0x0F, 0xA2), (0x0F, 0xA1), (0x06, 0x03) can be sent).

### D-035 DF1 check vectors are not the manual's own
The DF1 manual's worked example frames could not be retrieved from this environment (no copy of 1770-6.5.16
reachable). The tests use instead: the CRC-16/ARC catalogue check value (b"123456789" → 0xBB3D, the algorithm the
manual specifies), frames computed with an independent bitwise CRC and checked by hand for the BCC (including a
check byte equal to DLE), random round trips split at every chunk boundary, and the simulator's separate link
implementation. Breaking the CRC scope (no ETX), duplicate detection, TNS matching, ENQ, NAK, retransmission or
word signedness each fails the tests (mutation-checked). **Still to do:** compare one captured frame from the site
(or the manual) byte for byte.

### D-036 modbus_rtu on pymodbus' RTU framer
- `ModbusRtuDriver` subclasses `ModbusTcpDriver`: same params, parser, planner, decoder, error mapping and
  identity (FC43/14). Wire: `AsyncModbusSerialClient(framer=RTU)` for `serial`, `AsyncModbusTcpClient(framer=RTU)`
  for `tcp` (RTU over TCP). Units on one line share the client (D-033).
- pymodbus does not keep the RTU inter-frame silence: the driver waits `inter_frame_ms` (default 3.5 characters at
  `baudrate`, ≥ 1.75 ms) since the last frame on the line before each request.
- RTU has no transaction id, so a reply that arrives after its request timed out could be taken for the next
  request's (pymodbus only checks unit id and function code). `close_on_timeout` stays true by default: closing
  the line throws such late bytes away.
- The RTU simulator is pymodbus' own server with the RTU framer (`ModbusSim(framer="rtu")`, silent for unknown
  unit ids like a serial bus, `add_unit` for multi-drop); `PtyBridge` puts it behind a tty for the serial path.

### D-037 Importer and loader: DF1 devices are imported, unmapped until overrides.yaml maps the COM port
- "Allen-Bradley DF1" devices are no longer excluded ("DF1 serial: Phase 7" is gone): they become `ab_df1` with
  `transport: unmapped`, `host` = the COM port name (`COM112`), `port` 0, the channel's serial settings, the
  device's station and error check. Raw KEPServer serial/DF1 values are kept in `source.kep_serial` / `kep_df1`.
- `overrides.yaml` gets `serial_ports: {COMnnn: "host:port" | "tcp://…" | "rfc2217://…" | "/dev/…"}`. The loader
  maps every unmapped serial device whose `params.com_port` matches (case-insensitive); per-device overrides win.
  A device that stays unmapped is **disabled with a warning** (not polled, not published; `opencap check` shows
  it `(disabled)` with its block plan); a bad mapping or an unsupported transport is a config error.
- `opencap read` now prints the device's last error on stderr when tags are not good (it printed only
  `bad_comm`; this helps every driver).
- **Unverified KEPServer keys (no real DF1 export here):** serial settings are read from
  `servermain.CHANNEL_SERIAL_COMMUNICATIONS_{COM_ID,BAUD_RATE,DATA_BITS,PARITY,STOP_BITS}` (with a suffix match as
  fallback), parity as ASCII codes (78 N, 69 E, 79 O) or names; the error check from any DF1-prefixed key named
  `*ERROR_CHECK*`/`*CHECKSUM*` (strings with CRC/BCC trusted; 0/1 read as BCC/CRC and flagged); absent → CRC,
  flagged. The station id is read as decimal; ids ≥ 8 are flagged because the meaning of
  `servermain.DEVICE_ID_FORMAT` (octal/decimal/hex codes) is not verified. Half duplex in a link-protocol key is
  flagged. **Check all of these against the real export** (`reports/import_summary.json` lists each one).

### D-038 Simulated serial acceptance; real hardware still to do
`tests/integration/test_serial_acceptance.py` (acceptance): 5 DF1 devices on 4 lines (CRC, BCC, two stations on one
line, one line behind a tty mapped as a local serial port) and 4 Modbus RTU devices on 3 lines (mapped through
`serial_ports`, configured by hand, two units on one line), plus one unmapped DF1 device, through the whole poller
and MQTT: correct values, values follow the PLC, NAKs and corrupted replies cost nothing, a gateway power-off
demotes only its devices and they resume, nothing but reads on any line, the unmapped device is never polled.
**Still to do on real hardware:** a MicroLogix/SLC on a real RS-232 port and through the site's router gateways
(map the real COM ports; check error check, station numbers, `request_size` — a PLC that refuses large reads
answers STS 0x10 and the block becomes `bad_config` — and ACK timing over the IPsec link); a Modbus RTU slave on
RS-485 (inter-frame timing, local echo); one byte-for-byte frame capture (D-035); RFC 2217 against a real
COM-port server.

### D-059 Licence gate: allow-list over installed distributions, `OR`/`AND` aware (#6)
`scripts/check_licenses.py` + `licenses/python-allow.toml` check every distribution installed from `.[all,dev]`.
The pip classifier "BSD License" is ambiguous (2- or 3-clause) and is treated as BSD-3-Clause since both are allowed.
`A OR B` passes when either side is allowed (cryptography, paho-mqtt); `A AND B` needs both. Exceptions: `asyncua`
(LGPL-3.0, imported unmodified, ADR-0007). MPL-2.0 is allowed (certifi, unmodified). A root `deny.toml` is the
project-wide Rust floor (adds MPL-2.0 and Unicode-DFS-2016); `engine/deny.toml` stays the engine owner's file.
**Not verified here:** the cargo-deny job has not run locally (no network for installing it); it runs in CI.

### D-060 Config JSON Schema exported from the Pydantic models (#2)
`python -m opencap.config.schema --out schema/` writes `schema/{devices,poller,devices_map,overrides}.schema.json`
(JSON Schema 2020-12, sorted keys, `$id`, top-level `version`; the `$id` base is the repo URL, not a hosted
endpoint). A drift test regenerates and compares. Conformance fixtures in `tests/conformance/config/` are
`{"document", "data"}` envelopes (invalid ones add `expected_error` and `semantic`, true when only Pydantic's
validators, not the schema, can reject it) so the Rust engine can load them without knowing the file naming.
`jsonschema` (MIT) is a dev dependency only. The CLI is not wired into `opencap.__main__` yet (issue scope).

### D-061 Rust engine follow-ups from the #64 review (#66)
- **Unknown `driver` is a config error** in Rust as in Python (`DriverName` literal). `KNOWN_DRIVERS` now lists all eight
  names (adds `modbus_rtu`, `ab_df1`); the message is `<device id>: driver: Input should be 'a', 'b' ... or 'h' (got 'x')`.
  A known driver the Rust build does not implement still loads and is reported "not implemented". This supersedes the
  earlier "driver is an open string" note in `models.rs`.
- **YAML 1.1 booleans** (`yes`/`no`/`on`/`off`, also `y`/`n`) are strings under YAML 1.2 (serde_yaml_ng). Where a bool is
  expected, the error now names the spelling and says to use `true`/`false`. They are not silently accepted: files must mean
  the same thing to both engines, and PyYAML-only spellings are a footgun.
- **`driver_panics_total{device}`** (counter) is incremented each time a device loop restarts after `device.loop_error`.
- **Read-only guard:** the Modbus function-code match is exhaustive; a block with FC outside 1-4 is `BlockConfig`, never
  FC04. `tests/modbus_read_only.rs` scans the driver sources for write APIs and checks planned FCs.
- **Advisories:** `cargo deny check advisories` runs in CI. Vulnerabilities fail; yanked releases warn; "unmaintained"
  notices do not fail (`unmaintained = "none"`). First CI run showed why: `chrono` and `chrono-tz`, both direct dependencies,
  are flagged unmaintained (RUSTSEC-2026-0543/0555, no fix). Follow-up: evaluate `jiff` or `time` for time zones.
- **rusqlite 0.37 -> 0.41** (libsqlite3-sys 0.35 -> 0.39.1, bundled SQLite 3.54): the new advisories check flagged the
  bundled SQLite of 0.35 (CVE-2026-119375, fixed in libsqlite3-sys 0.39). No code changes were needed. It adds two
  wasm-only crates (`rsqlite-vfs`, `sqlite-wasm-rs`) to the lock file; the licence gate covers them in CI.
- **RUSTSEC-2026-0382, -0049, -0098, -0099, -0104 ignored (temporary):** all are `rustls-webpki` 0.102.8, which
  comes only through `rumqttc` 0.25.1 (latest; pins `^0.102.8`). rumqttc uses it only for the `webpki::Error` type;
  verification runs in rustls 0.23 on the patched webpki 0.103.17 in the lock file. Ignored in `engine/deny.toml`,
  each with the reason; remove when rumqttc moves to webpki >= 0.103.16. The lead should confirm these ignores.
- **Not done:** pinning third-party actions in `rust-engine.yml` by commit SHA. The session could not read those
  repositories to resolve tags to SHAs, and a SHA written from memory would be unsafe. Left on the issue as a follow-up.
- **RFC 0001:** direct-dependency table completed with licence links at the lock-file versions (checked against the
  crate sources); OPC DA bridge order made consistent with §8 (R5); "0600 token file" marked planned.
- **Harness:** `rust_binary()` prefers `OPENCAP_ENGINE_BIN` and warns when it falls back to `target/{release,debug}`.

## Configuration API and web UI

### D-039 Configuration API: the 03 §3.6 contract, and where it differs
- **Paths** follow [03 §3.6](architecture/03-deep-dive.md): `/api/v1/channels`, `/channels/{ch}/devices`,
  `/devices/{id}`, `/devices/{id}/tags[/{tag}]`, `/project` (the four files), `/project/import`,
  `/project/validate` (= `opencap check`), `/project/revisions`. Added because the v1 file layout has
  them: `/map[/defaults|/devices/{id}]` (`devices_map.yaml`) and `/overrides/devices/{id}`,
  `/overrides/channels/{ch}` (`overrides.yaml`); `/project/status`, `/project/pending`,
  `/project/schema`, `/whoami`, `/status` (dashboard in one call), `/auth-info` (open: does the API
  need a token?), and `/devices/{id}/status|values|plan|identity`, `POST …/read-once`, `POST /reload`
  under `/api/v1` (the unversioned runtime routes stay for existing clients). `/north` and `/plugins`
  wait for north plugins; the WebSocket feed and the committed OpenAPI document are #31 and #32.
- **Reads return `revision` and `ETag`**, list reads included (`{"channels": […], "revision": …}`).
  **Writes need `If-Match`** with the config revision: 428 without it, 412 when it is stale (409 stays
  for name clashes). The revision is a hash of the four files' bytes, not a counter, so it also
  changes on hand edits.
- **Deviation: a write does not apply itself.** §3.6 reads "persisted, audited, and then applied";
  the task for this PR says `POST /reload` applies, and an engineer editing twenty tags wants one
  restart of the channel, not twenty. Writes change the files; `POST /api/v1/reload` applies, or
  `?apply=true` on any write reloads right after it. `GET /api/v1/project/pending` says what a
  reload would restart (per channel, and poller.yaml settings that need a process restart:
  instance, log_level, mqtt, saf, api).
- `PUT` replaces, `PATCH` is a JSON merge patch (RFC 7386). Device ids are `<channel>/<device>`, so
  new or renamed channel/device names may not contain `/`, and a device may not be named `tags`,
  `values`, `plan`, `identity`, `status` or `read-once` (they would collide with the
  `/devices/{id}/<suffix>` routes).
- **Every change** is validated by its pydantic model (errors keep a location relative to the
  object, for inline UI errors), then the new texts are loaded by the real loader in a staging
  directory, then the affected devices are planned: a driver that rejects the params, or an
  enabled tag whose address/dtype/enabled changed and does not plan, is a 422. Plan-invalid tags the
  change did not touch are warnings, so an imported `bad_config` tag does not block other edits.
  A device whose driver is not implemented is a warning. Empty names, addresses and hosts are refused
  (the models accept empty strings).
- **Renames carry references** (a channel or device rename renames its keys in `devices_map.yaml`
  and `overrides.yaml`, a tag rename its tag override); **deletes cascade** to the map entry and the
  overrides. The audit entry holds everything removed.
- `ConfigStore` (`config/store.py`) is the `ProjectStore` of [ADR-0013](adr/0013-project-file-v2.md)
  over today's v1 layout: when project file v2 lands, the store changes and the API does not.
  Channels, devices and tags are in `devices.json`, which a KEPServerEX re-import replaces; the
  import dry run shows what would be lost, and fixes that must survive belong in `overrides.yaml`.
- `GET /api/v1/devices/{id}/identity` asks the driver over the device's existing connection only
  and never opens one (Micro800s have few CIP connections). Asking can cost a request on the wire
  (Modbus FC43), so the answer is cached for 5 minutes and `?refresh=true` is admin-only: `ChannelWorker.identity()` and
  `Poller.device_plan()/device_identity()` are new, additive. `core/plan_report.py` is the JSON form
  of `opencap check`; `check.py` is unchanged.

### D-040 Named tokens and roles (extends D-019)
- `poller.yaml` `api.tokens: [{name, role, token_env}]`; the secret stays in the env var. A listed
  token whose env var is unset, or two tokens with the same secret, stop the start. The legacy
  `api.token_env` token is the admin named `default` (the name is reserved).
- **viewer** = safe methods (GET/HEAD) only. **admin** = also every unsafe method: config changes,
  import, reload and read-once. Read-once is a PLC *read*, but it puts a full extra cycle on the wire
  on demand (≈23 s of requests on a non-batching Micro800), so it is not a viewer action. This is the
  two-role subset of the viewer/operator/engineer/admin set the security RFC will define (03 §3.7).
- Tokens are read at start; a change needs a restart, like the other `api` settings.
- **Open mode** (no token at all, loopback bind only, D-019) is now **read-only**: everyone is the
  viewer `anonymous`, every unsafe method gets 403, and only requests whose `Host` is `127.0.0.1`,
  `localhost` or `[::1]` are answered. A page using DNS rebinding sends its own host name, so it
  can neither read nor change anything. (Before, open mode allowed `POST /reload`; comparing
  `Origin` with `Host` did not stop rebinding, review of #63.)
- **Authentication happens before the body is read**: a pure ASGI guard (`api/guard.py`) in front of
  the app authenticates every non-open route from its headers, so an unauthenticated caller gets
  401 without a body byte read or parsed. It also caps bodies at 1 MiB (64 MiB for
  `POST /api/v1/project/import`): a larger `Content-Length` gets 413 at once, and a chunked body
  is counted while it is read.
- `api.cors_origins` (default empty) lets the desktop app or another UI origin call the API
  (ADR-0010); the API uses bearer tokens only, never cookies, so there is no CSRF surface.

### D-041 Atomic writes and comments in the hand-owned YAML files
- Each file is written to a temp file in the same directory, fsynced, renamed over the original;
  the previous version is kept as `<file>.bak` (one generation, a hard link to the old inode).
  Permissions are copied. `config/*.bak` and the temp files are git-ignored.
- **A change touching several files** (e.g. a device rename) is committed in two phases: every temp
  file is written and fsynced first, the `.bak` links are made, then the renames. If any step fails,
  the files already renamed get their previous bytes back and nothing changed (503); only if that
  restore also fails is the result a partial write (500, naming the files left new, audited as
  `<action>.partial`). A fault-injection test makes the second rename of a device rename fail.
  `POST /reload` takes the store's lock, so a reload never sees a change in progress; `SIGHUP` does
  not.
- **The audit entry is written inside the lock**, right after the files. If it cannot be written,
  the change is rolled back (503): there are no unaudited changes.
- **Read-only or full storage** gives 503 (507 for a full disk) with the path, never a bare 500.
  `GET /api/v1/project/status` and `/whoami` report `writable` (`access()` plus the read-only mount
  flag), and the UI turns editing off when it is false. `deploy/opencap.service` sets
  `ReadWritePaths=/etc/opencap`; `docs/deployment.md` makes the directory sticky (1775,
  root:opencap) with opencap owning only the config files, so opencap can replace them but not
  `opencap.env`, and explains how to keep the config read-only (and the Docker mount for editing).
  The sticky-bit layout follows POSIX semantics; it was not exercised on a real systemd host.
- **Comments are kept** with ruamel.yaml's round-trip mode: the change is made on the plain data the
  loader reads and synced into the existing document (new keys appended, renamed keys keep their
  place). The result is parsed again with PyYAML (the loader's parser); if it differs from the
  intended data, the file is rewritten from the data instead, keeping the leading comment block, and
  the response lists it under `comments_lost`. Known effects: a renamed key's trailing comment is
  re-aligned; a touched YAML 1.1 bare scalar (`off`, `yes`) is written as `false`/`true`; strings
  PyYAML would misread are quoted. Without ruamel.yaml every YAML change takes the fallback.

### D-042 Import through the API
- `POST /api/v1/project/import` takes the file as the raw JSON body (no multipart parser): a
  KEPServerEX `project.json` (top-level `project`), run through the existing importer, or an opencap
  export (`GET /api/v1/project`). **Dry run is the default**; `?dry_run=false` writes and needs
  `If-Match` (the UI sends the dry run's revision, so the diff seen is the change applied). The body
  must be `application/json`, at most 64 MiB.
- KEPServerEX import = `opencap import-kep` minus the reports: `devices.json` replaced, stub entries
  appended below the existing `devices_map.yaml` text with the CLI's own helpers (never a rewrite),
  or written to `devices_map.stubs.yaml` when appending is not safe; `overrides.yaml` template
  written if missing. The summary and problems are in the response instead of `reports/`. **Deviation:** the API passes
  poller.yaml `defaults` to the importer (as poller.yaml documents); the CLI passes the built-in
  defaults. They differ only when poller.yaml changes `defaults`.
- An export restores files byte-for-byte, also over files that no longer parse. It can replace
  `poller.yaml` (including `api`), so it is admin-only like every import, and its audit entry holds
  a unified diff of each YAML file and a device-level summary for `devices.json`.

### D-043 Audit log
JSON lines at `api.audit_log` (default `data/audit.jsonl`): time, token name, role, `via` (`ui` when
the web UI sent it, else `api`), action, target, new revision, files and field-level changes
(old → new, at most 200 per entry). Logged: every accepted change, import and reload. Not logged:
rejected changes (nothing changed), reads, read-once. Logins are not logged because the UI has no
server-side login (it sends the token with each request). Rotates to `.1` at 16 MiB;
`GET /api/v1/audit` reads both, and `/project/revisions` lists the revisions it recorded.

### D-044 Web UI: a static bundle on the public API, Alpine.js CSP build
- Per [ADR-0010](adr/0010-one-ui-web-and-tauri.md): `src/opencap/api/ui/` (`index.html`, `app.js`,
  `app.css`) is served as static files under `/ui/` and calls only `/api/v1` (a unit test checks
  every call site). No build step. Hash routes (`#/device/<id>`, `#/edit/<id>`, …) so the same files
  work from any origin and inside the Tauri shell; `window.OPENCAP_API_BASE` points it at a remote node.
- **Alpine.js 3.17.5, CSP build** (`@alpinejs/csp`, MIT), vendored as
  `ui/vendor/alpine-csp-3.17.5.min.js` with `alpine-LICENSE.md` (from the alpinejs/alpine repo at
  tag v3.17.5; the npm package ships none) and listed in `NOTICE`; sha256
  `48c170c92032e527cbae71b8ce75cf1f96ca06fa869a6120ef0fe438d8e92c36`. The CSP build evaluates
  expressions without `eval`, so the UI runs under `script-src 'self'; style-src 'self'` with no
  inline script or style. Its expressions cannot use template literals or globals, so formatting
  lives in component methods. htmx was the other candidate; it swaps server-rendered HTML, which
  ADR-0010 rules out.
- **Login:** the token is checked with `GET /api/v1/whoami`, kept in the tab's `sessionStorage`
  (gone when the tab closes; nothing is stored server-side) and sent as `Authorization: Bearer` with
  `X-Opencap-Client: ui`. A 401 sends the UI back to the login page. Writes send `If-Match` with the
  revision of the data on screen; a 412 tells the operator to load the page again.
- Textareas for params, overrides and publish defaults take JSON (the API's format), not YAML.
- Editing controls need the admin role **and** a writable config directory (`whoami` reports
  `config_writable`); otherwise the UI says why editing is off. Open mode is read-only (D-040).
- **Read-only towards PLCs:** the UI offers read-once and identity, never a value write.
- A browser smoke test (`tests/ui/browser_smoke.js`, run by `tests/integration/test_ui_browser.py`,
  marker `acceptance`) drives Chromium through every page at desktop and phone width and fails on any
  script error or CSP violation; it is skipped where Node.js and Playwright are not installed.
- **Amended by #126 (string tables):** every visible string comes from `ui/i18n/<lang>.json`
  (`en.json` only; `languages.json` lists the tables), looked up with `t('key', {name: value})` in
  templates and `tr()` in app.js. The language is the tab's choice (`sessionStorage`
  `opencap.lang`), else the first of `navigator.languages` with a table (exact, then without the
  region), else English; missing keys fall back to English. The CSP build refuses `x-html`, so
  text with markup uses a small `x-rich` directive that builds only `code`, `strong`, `em` and
  same-site `a` elements and fills values into text nodes. The tables are files of the bundle, so
  app.js has a second `fetch` (relative `i18n/`, never the API base). The browser smoke test loads
  a test-only pseudo table (every string in ⟦ ⟧) and fails on visible text outside the markers that
  is not API data; `test_ui.py` checks the static half and that every key exists.

## Rust engine: API parity with #63

### D-062 Named tokens, read-only open mode and auth before the body in `opencap-api` (#82)
- **Config:** `api.tokens`, `api.audit_log` and `api.cors_origins` load in Rust (`ApiToken`, `Role`), with the
  same checks and messages as `ApiCfg` (non-empty `name`/`token_env`, "default" reserved, duplicate names). A
  `poller.yaml` written for the Python engine with named tokens is no longer refused by `deny_unknown_fields`.
  `audit_log` and `cors_origins` are accepted and unused: the Rust engine has no config API and sends no CORS
  headers yet.
- **Roles and open mode as `auth.py`:** `token_env` is the admin "default"; `viewer` may use GET/HEAD only, so
  `POST /reload` and `POST .../read-once` need `admin`. A listed token whose env var is unset, or two tokens with
  the same secret, stop the start with Python's message. With no token the API still starts only on a loopback
  bind (D-019) and is now read-only (the viewer "anonymous") and answers only loopback `Host` names (DNS
  rebinding). 403 and 401 texts are Python's; 401 carries `WWW-Authenticate: Bearer`.
- **Guard:** an axum middleware in front of every route and the fallback, with `guard.py`'s open paths. It
  authenticates from the headers before any body byte is read, then caps the body at 1 MiB: a `Content-Length`
  over the cap, or a chunked body passing it, gets 413 with `Connection: close`. Unknown paths need a token (401
  before 404), as in Python.
- **Refused bodies are drained (lingering close):** before the 413 the guard reads and drops the rest of the
  body, up to 8 MiB or 5 s; a body declared larger than 8 MiB is refused without reading it. Without this the
  server closed the socket with unread request bytes, the kernel sent a reset, and the client saw "connection
  reset" instead of the 413: CI caught it, and over real TCP it happened in 2 of 5 tries at 1 MiB + 1 and in every
  try from 4 MiB. Nothing is kept, and only an authenticated caller gets this far. The ASGI-level Python tests
  cannot show the effect (no socket).
- **Deliberate difference:** Rust reads every request body up front (at most 1 MiB, after auth), so a chunked
  body over the cap gets 413 on any route. Python counts only the bodies a route reads, and its legacy routes
  read none, so there such a body is ignored. Both refuse an oversized `Content-Length`. None of the Rust routes
  takes a body, so buffering costs nothing and keeps the cap in one place.
- **No body without a token (lead's note on #84):** the open paths (`/health`, `/metrics`, `/api/v1/auth-info`,
  the UI paths) and `OPTIONS` skip authentication, so they read no body either: any body there gets 413 at once,
  unread and undrained. An anonymous caller cannot make the server buffer or drain anything; drain only ever runs
  for an authenticated caller. Python ignores such a body instead (no open route reads one).
- **Host names (lead's note on #84):** open mode answers exactly Python's `LOOPBACK_HOSTS` (`127.0.0.1`,
  `localhost`, `::1`); other 127/8 names are refused, as in Python. The start-up bind check still accepts any
  loopback address, as Python's `_is_loopback` does.
- **Dependency:** `http-body-util` 0.1 (MIT) becomes a direct dependency of `opencap-api` to read the body frame by
  frame under the cap and to drain it. It was already in the lock file through axum; `tower-http` was not added.
- **Tests:** `opencap-api` unit tests (roles, open mode, rebinding, 401 before the body, 413 by length and by
  chunks, start-up errors); `tests/integration/test_rust_engine_api.py` runs the open-mode, rebinding, role,
  401-before-body and 413 checks against both engines: Python through ASGI with `tests/helpers/fake_poller.py`,
  Rust as the binary. The reload test now gives the engine a token.

### D-063 Rust config models: the shared fixtures and a cross-language comparison (#39)
- **Hand-written, not generated:** the serde types stay hand-written (`typify` output would need the same
  validators, messages and `IndexMap` ordering added by hand). Drift is caught by data instead:
  `tests/conformance/config/compare.py` runs the Rust dumper (`opencap-core` example `config_dump`) and the
  Python models over every fixture. A valid fixture must give the same document with every default filled in
  (`model_dump(mode="json")` against serde) and, for `devices`, the same resolved channels and warnings from
  `load_config`; an invalid one must be refused by both. A field missing on one side shows as "only in
  Python/Rust" for every model that appears in a valid fixture. A mutation check (one Rust default changed)
  fails it. CI runs it in the `conformance` job.
- **Rust test over the fixtures:** `engine/crates/opencap-core/tests/config_conformance.rs` loads every valid
  fixture and refuses every invalid one with the fixture's `expected_error`. serde words one error
  differently: pydantic's "Extra inputs are not permitted" is serde's "unknown field".
- **Errors name the field:** serde errors now carry the location in pydantic's spelling
  (`channels.0.devices.0.port: invalid type: ...`) through `serde_path_to_error` 0.1 (MIT OR Apache-2.0,
  already in the lock file through axum). Before, a wrong type said only "invalid type".
- **`overrides.yaml` `serial_ports`** (COM port -> gateway, D-037) loads in Rust. It is accepted and
  unused until the serial drivers are ported (#47).
- **New fixtures:** `poller_api_tokens` (valid) and the invalid `poller_api_tokens_duplicate_names`,
  `poller_api_tokens_reserved_name` (semantic: the schema accepts them) and `poller_api_token_bad_role`.

### D-064 OpenAPI contract of the admin + config API (#32)

- **Committed and generated:** `api/openapi.json` comes from `scripts/gen_openapi.py` (FastAPI's `app.openapi()`
  on an app built with no poller, no sockets, `sort_keys` JSON). The running server still has `openapi_url=None`
  (D-019). `tests/unit/test_openapi_contract.py` fails with the regeneration command when the file drifts.
- **Response models** live in `src/opencap/api/schemas.py` and are attached with `response_model=` plus
  `response_model_exclude_unset=True`, so what the handlers return is unchanged. Handlers that return
  `JSONResponse` (to set `ETag`) bypass validation, so the models only describe them; the contract test is what
  checks them. Models allow extra keys (additive v1).
- **Deviation: request bodies are not typed.** Configuration writes validate through `ConfigStore` and answer
  422 with `loc`s relative to the resource, which a pydantic body model would change. The bodies stay free-form
  JSON in the contract and point to `GET /api/v1/project/schema`. Typing them is a follow-up if the Rust engine
  wants generated clients.
- **Amended by #89 (contract 1.2.0): request bodies are described, validation is unchanged.** The handlers still
  take the raw JSON body (`Body()` of type `Any`), so `ConfigStore` validates exactly as before and 422 `loc`s keep
  their shape (`test_validation_errors_are_422_with_locations` asserts no `("body", ...)` prefix). The OpenAPI hook
  in `server.py` replaces FastAPI's untyped `Body` with `schemas.request_body_components()`. The six config models
  (channel, device, tag, map entry, map defaults, device override) go in as `Config*` components, generated the same
  way as `GET /api/v1/project/schema`; a test checks they are identical. Per-route variants:
  - `ConfigChannelCreate`, `ConfigDeviceCreate`: `id`, `channel`, `devices` and `tags` are not required, because the
    server derives them.
  - `ConfigDevicePut`, `ConfigTagPut`: `name` and `channel` default to the current ones.
  - `Config*Patch`: every property, no `required`, `null` allowed. That is JSON merge-patch semantics, a step beyond
    the issue's "the same schema with no `required`".
  - `ConfigChannelPatch`: only `name`/`enabled`.
  - `ConfigChannelOverride`: `{enabled}`.
  - `ConfigProjectImport`: any object (a KEPServerEX project or an opencap export).
  - `POST …/tags`: one tag or a list.

  The contract test validates every body it sends that the server accepts against the documented schema, and
  fails when a documented body is never exercised or a write route has none. The schemas are descriptive: the
  server stays lenient where pydantic coerces (`"502"` for an integer port).
- **Resource payloads** (device, tag, map entry, override) are open objects for the same reason; the envelope
  (`revision`, lists, counts, `WriteResult`) is typed field by field.
- **Versioning:** `/api/v1` was already applied by #63; the unversioned runtime routes stay as aliases and are
  marked `deprecated` (rules in `api/README.md`). `info.version` is `1.0.0`.
- **Licences:** no new dependency; `jsonschema` (MIT) was already a dev dependency and validates the contract.

### D-067 Live values over WebSocket, `GET /api/v1/ws` (#31)

- **Contract:** protocol `opencap.v1`, JSON text frames. OpenAPI 3.1 has no WebSocket operations, so
  `api/openapi.json` documents the upgrade as `GET /api/v1/ws` (101, 400, 401, 403, 503) with an `x-websocket` block
  whose `client_messages` / `server_messages` point to the `Ws*` schemas in `components.schemas`. The contract
  test validates real messages against them. Additive: `info.version` 1.1.0.
- **Messages (as built vs the issue's wording):** one client message, `{"subscribe": {"devices": [...], "tags":
  [{"device", "tag"}]}}`. Each subscribe *replaces* the previous one (no unsubscribe message; an empty subscribe
  stops everything), so a client never has to track server state. Tags are `{device, tag}` objects because channel,
  device and tag names may contain `/`. Server messages carry a `type`: `snapshot` and `changes` both have the
  issue's shape `{device, version, changes: [{tag, value, quality, source_ts}]}`; `subscribed` acks;
  `unavailable` says a device is not polled (it stays subscribed and gets a snapshot when it is polled again);
  `error` answers a message the server could not use, without closing. `version` is the value cache's change
  counter of the device (`Poller.live_version()`): it grows within a connection, so a client can drop a stale batch.
- **Auth in the handshake**, with the REST tokens and roles (subscribing is a read: viewers may). Browsers cannot set
  `Authorization` on a WebSocket, so they offer the subprotocol `opencap.bearer.<base64url(token)>` next to
  `opencap.v1` (the pattern Kubernetes uses); the server selects `opencap.v1` and never echoes the token. Not a query
  parameter: URLs end up in access logs, proxies and browser history. A refusal is an HTTP 400/401/403/503 before the
  upgrade (uvicorn's `websocket.http.response` extension), so no socket is opened.
- **Origin check (security):** CORS does not apply to WebSockets. In open mode (no token, loopback only) any web page
  open in a browser on that machine could connect to `ws://127.0.0.1:<port>` with a correct `Host` and read live
  values. A browser `Origin` must therefore equal the API's own origin (`Host`) or be listed in `api.cors_origins`;
  clients without `Origin` (not browsers) are unaffected. Behind a reverse proxy, keep `Host` or list the public
  origin in `api.cors_origins`.
- **Conflation by polling a change counter, not an `on_cycle` hook:** the worker's housekeeping marks tags stale with
  `ValueCache.expire()` without a cycle callback, so a hook would miss quality changes. A hub task (only while
  connections exist) reads `live_version` of each subscribed device every 50 ms: one dict lookup per device. A
  changed device whose last message left at least 250 ms ago is diffed once against the values last sent; the batch
  is JSON-encoded once and the same string goes to every whole-device subscriber (snapshots are cached per version).
  The first change after a quiet period goes out within 50 ms, then at most one message per device per 250 ms.
  The only runtime change is `Poller.live_version()`.
- **Slow clients:** each connection has a queue bounded by 4 MiB and `16 + 4 x devices` messages. Over the bound the
  queue is dropped and every subscribed device gets a fresh snapshot, built when it is sent (one at a time, so memory
  holds one snapshot). Batches for a device waiting on a snapshot are not queued; a snapshot due to a reload (tag set
  changed) or a device coming back drops that device's older queued batches. At most 256 connections (503), 1 MiB
  per client frame (uvicorn closes with 1009), 100,000 devices and tags per subscribe.
- **permessage-deflate is off** (`live.UVICORN_WS`, used by `runtime._start_api`). It compresses per connection on the
  poll loop: with 50 clients x 5,000 changing tags the event loop stalled 40-150 ms every second; without it the only
  stall was ~90 ms while the 50 clients connected. The price is bandwidth: about 80 bytes per changed tag,
  uncompressed, to each client.
- **Non-finite floats** go out as the strings `"NaN"`, `"Infinity"`, `"-Infinity"` (as the proto3 JSON mapping does):
  JSON has no such numbers and a browser's `JSON.parse` rejects them.
- **New dependency:** `websockets` (BSD-3-Clause) in the `north` extra. uvicorn serves WebSockets only with a WebSocket
  library installed; it was present before only through `amqtt` (dev), so a production install could not have served
  the feed.
- **UI (Quick Client, `#/quick/<device>`):** device tree, tag table (address and type from the config, value,
  quality colour, source time, age, update count), tag filter, at most 1,000 rows rendered. "Read now" calls
  `POST /api/v1/devices/{id}/read-once` (admin until RFC 0005; never a PLC write). If the socket cannot be opened three
  times in a row (an engine without the route, such as the Rust engine today) the screen polls
  `GET /api/v1/devices/{id}/values` every 2 s and says so. CSP stays `connect-src 'self'`, which covers `ws:`/`wss:`
  to the same host in current browsers (CSP3); where it does not, the fallback applies.
- **Load result** (`tests/integration/test_live_load.py`, acceptance): 50 clients in their own process, each
  subscribed to 10 Modbus simulators x 500 tags with every value changing on every 1 s poll: no poll overruns,
  cycles ~100 ms, all clients hold all 5,000 tags, 120 batches per client in 12 s, no resyncs, ~27 MB/s delivered.
- **Rust engine:** not part of this change; it has to serve the same `x-websocket` contract (the dual-engine suite,
  #42, can reuse `tests/unit/test_live_api.py`'s message checks).

### D-069 Engine-agnostic acceptance suites and the Rust port gap (#42)
Builds on #64's harness (`engine_factory`, `OPENCAP_ENGINE_BIN`, names kept). ADR-0014 §3:
an acceptance suite reaches an engine only through its config directory, API, CLI, log and
the wire.
- **Which suites run on Rust is decided by the binary, not a list in the tests.** Suites
  name the PLC drivers they poll (`@pytest.mark.drivers("ab_pccc")`); `opencap-engine drivers`
  prints the schema's `KNOWN_DRIVERS` in three lists: `implemented` (compiled in,
  `opencap_drivers::compiled_in()`), `not_compiled_in` (a driver crate exists but its Cargo
  feature is off, #100) and `not_implemented` (no crate yet). `tests/conftest.py` skips a suite
  as `driver not ported: <names>`, or `driver not compiled in: <names>`, when one is missing.
  Porting a driver turns its suite on with no test change. This subcommand has no Python
  counterpart (Python implements every driver).
- **A suite that does not use `engine_factory` is skipped on Rust as "not engine-agnostic"**,
  so it can never silently test the Python engine in a Rust job. Today that is
  `test_ui_browser.py` (the Python web UI against a fake poller), and the serial, S7/MC and
  OPC UA suites once their drivers are ported: converting them is part of each port.
- **Port gap report:** with `--engine=rust`, the run ends with a "Rust port gap" section and,
  when `$GITHUB_STEP_SUMMARY` is set, a Markdown table of every acceptance suite (drivers,
  passed/failed/skipped, reason). The `acceptance-rust` job installs every driver extra so that
  no suite disappears through a module-level `importorskip` before it can be listed.
- **Phase 2 converted; Phase 3 written.** Phase 2 now reads topics from `engine.loaded`
  instead of the Python registry, runs `identity` through `engine.cli()` (the Python CLI or
  `opencap-engine identity`), and checks `device.stats` through `engine.log_events()` (structlog
  capture in the Python adapter; JSON lines on the binary's stdout, where tracing's `message`
  is structlog's `event`). It needed no `is_python` guard. There was no Phase 3 acceptance
  suite (only driver-level tests), so `test_phase3_acceptance.py` is new: 12 SLC/MicroLogix
  PLCs over three file-directory layouts through the whole engine, file-directory rejection
  checked on the wire (no typed read of the missing file), the directory read once per
  connection, power cycle, `identity`, no write attempt.
- **The Python adapter now serves the API** in every suite (Phase 2 used `serve_api=False`),
  on a free port, as the Rust engine always does.
- **CI:** Phase 1 on the debug binary moved out of the `conformance` job into `acceptance-rust`
  (release build, every suite); the workflow also runs nightly at 02:41 UTC. The Python
  acceptance run stays in `ci.yml` (nightly, Python 3.12 and 3.13).
### D-087 Staged project imports: the KEPServerEX import wizard (#33)

- **Flow:** `POST /api/v1/project/import?stage=true` runs the importer and keeps its output; the answer is the
  report plus `import_id`, `created_at` and `expires_at`. `GET /api/v1/project/import/{id}` returns the report again,
  `POST …/{id}/apply` writes it (`If-Match` is the report's `revision`, 412 when the config changed since; `?apply=true`
  reloads, as on every write, D-039), and `DELETE …/{id}` discards it. The existing dry-run and apply calls of
  `/project/import` are unchanged. Staging, reading, applying and discarding need the admin role (engineer/admin once
  RFC 0005 lands).
- **Deviation: the upload is the raw JSON body, not `multipart/form-data`.** It is the body `/project/import` already
  takes (`curl --data-binary @project.json -H 'Content-Type: application/json'`). Multipart would add
  `python-multipart` and a form parser to carry one JSON file. The guard caps the body at 64 MiB while it streams, and
  a non-JSON `Content-Type` is refused, as before. Bearer-only auth means a cross-site form post cannot authenticate.
- **What is staged is the importer's output, never the export.** The upload is written as a 0600 temporary copy in the
  staging directory, read by `import_kep` (unchanged) and deleted before the answer goes out. `staged.json` holds the
  generated `devices.json` document, the importer summary and notes, and the report. Credentials are replaced by
  env-var names exactly as the CLI importer does (D-010), so none of them is ever at rest. `apply` installs that output
  through the same transaction as a direct import (`ConfigStore.apply_staged` -> `_import_kep`: atomic write, new
  revision, audit `config.import_kep`); a test checks that the files equal a direct import's.
- **Where:** `<config dir>/.import-staging/<32 hex>/` with mode 0700 on both directories and 0600 on the file, never the
  system temp dir; the revision hashes only the four config files, so staging does not change it. A config directory
  the API cannot write answers 503 (an import could not be applied there anyway). Ids are random 128-bit values and
  are checked against `^[0-9a-f]{32}$` before any path is built.
- **Expiry:** removed after apply or discard, or one hour after staging: checked on every staging call, by a timer
  (`loop.call_later`) while the API runs, and at the next call after a restart. A directory without a readable
  `staged.json` (a crash mid-upload) expires by its age.
- **Report additions (additive, contract 1.3.0):** `excluded_devices` (channel, device, KEPServerEX driver, tags,
  reason: from `devices_file.excluded`) and `same_address` (the D-011 report, at most 500 rows) join
  `import_summary` (devices and tags per driver, exclusions by reason).
- **UI:** the Import page is a wizard. Upload, then review: devices per driver, devices not imported with reasons,
  same-address groups (suspects highlighted), the changes to the configuration, importer notes. Then apply or discard.
  New devices' stub `devices_map` entries (`stub: true`) are highlighted, and Apply stays disabled until the user
  ticks that they will confirm those SubDeviceIds. The environment variables to set for credentials that were not
  copied get their own box. Leaving the page does not lose the review: the staged id is kept in the tab's
  `sessionStorage`, and the wizard reopens it (until it expires). Mapping KEPServerEX COM ports to local serial
  ports (plan UI-14, step 3) is not part of #33; it is a follow-up. Every visible string of the wizard is in `src/opencap/api/ui/i18n/en.json` (`import.*`, #235).
- **Privacy test:** `tests/unit/test_import_wizard.py` puts unique markers in every username, password and endpoint
  user-info field of a synthetic export, then searches every response, every structlog event and logging record,
  every file under the test directory while the import is staged and after it is applied, and the system temp dir.
  None of the markers may appear. Mutation check: keeping the raw upload in `staged.json` fails it.

## S7 and MELSEC MC drivers

### D-048 s7 driver on python-snap7 3.5 (pure Python)
- **Library:** python-snap7 3.x is a pure-Python S7comm stack (1.x wrapped the C library and
  has a different API), so the extra is pinned `python-snap7>=3.5,<4`. It installs on any Python
  without a native library.
- **Client subclass** (`s7_client_class()`, pinned by `tests/unit/test_s7_io.py`):
  `_connect` uses the device timeout for the TCP connect, the COTP connection and setup
  communication (snap7 hard-codes 5 s), with no heartbeat thread, no multi-read optimizer and no
  auto-reconnect; `oc_read` sends one read var request and returns the item return code (snap7's
  `read_area` reports it only inside an exception message, and splits big reads on its own).
- **Read-only:** `_send_data` checks every PDU before the socket: only setup communication
  (0xF0), read var (0x04) and SZL reads (USERDATA group 4, subfunction 1) are sent. Every snap7
  API that writes (write var, PLC stop/start, clock set, compress, password, download, delete,
  `db_fill`, ...) is refused before anything is sent (tested one by one against a fake
  connection). The simulator also refuses and counts writes; no test sees one.
- **One block = one read var request** of bytes (transport size BYTE), or of timers/counters
  (TIMER/COUNTER). Multi-variable reads (up to ~20 items per PDU) are not used; they could cut
  requests for devices with many small scattered blocks.
- **Errors:** connect failure, refused, reset, peer close → `ConnectionLost`; reply timeout →
  connection closed, `CommError`; item return codes 0x03 (access not allowed), 0x05 (address out of
  range), 0x06/0x07 (data type), 0x0A (object does not exist) → `BlockConfigError`; 0x01 (hardware
  fault) and other codes → `CommError`, connection kept; header error 0x8104 (function not supported
  in this context; S7-1200/1500 with PUT/GET disabled, **unconfirmed**) → `BlockConfigError`;
  other header errors → `CommError`; a malformed or out-of-sequence reply → connection closed,
  `CommError`.
- **identity():** SZL 0x001C (module type, serial, AS and module name), 0x0011 (order code,
  firmware) and 0x0424 (run/stop), plus the requested and negotiated PDU, rack, slot, connection
  type and byte order. A refused SZL is reported as `<name>_error`; identity never raises.
- `opencap.logsetup` keeps the `snap7` logger at WARNING (it logs every connect at INFO).

### D-049 S7 addresses: Kepware syntax, widths, byte order
Source: Kepware "Siemens TCP/IP Ethernet" help, *Standard S7-300/400/1200/1500 Item Syntax* and
*Legacy* pages, and *Addressing Options*.
- **Forms:** `<area><type><byte>` for I/E, Q/A, M/F (`MD232`, `MW10`, `MB7`, `IREAL8`, `MDI4`),
  bits `<area><byte>.<bit>` / `<area>X<byte>.<bit>` (`M10.3`, `IX1.7`), data blocks
  `DB<n>,<type><byte>` (`DB100,D04`, `DB100,D016` = DWORD at byte 16, `DB1,REAL8`, `DB1,X5.6`,
  `DB1,W2`, `DB1,B3`), Step 7 types after the comma (`DB1,DBD12`, `DB1,DBX5.6`), the Siemens form
  `DB1.DBD12` and Kepware's legacy alternate `DB1DBD12`; timers `T<n>`, counters `C<n>`/`Z<n>`.
  All spellings of the same data are one wire item.
- **Types:** the type letter fixes the width: X bit; B/BYTE, C/CHAR 8 bits; W/WORD, I/INT 16;
  D/DWORD, DI/DINT, REAL 32; LREAL, LINT, LWORD 64; `STRING<byte>.<n>` S7 string (max length,
  actual length, n characters; default n = 254, 210 below PDU 480); `B<byte>.<n>` with dtype string
  = raw NUL-terminated string. The **tag dtype** decides signed/unsigned and integer/float (D with
  float32 = REAL, as Kepware's "Float" data type on a D address). Kepware Byte/Char tags arrive as
  uint16/int16 (importer widening) and read one byte. Bool on B/W/D/LWORD with `.bit` = bit of the
  value; arrays `[n]`/`[r][c]` with element stride = width (`IW0[4]` = IW0, IW2, IW4, IW6).
- **Byte order (`byte_order_big`):** big endian is the S7 default. Kepware's "Little Endian"
  reverses all bytes of a 16- and 32-bit value and leaves bit numbers unchanged; we apply the
  same to 64-bit values (Kepware's 2012 help predates LREAL/LINT), and never to timers, counters,
  strings or single bytes. A bit of a word or dword is taken after the byte order.
- **Timers and counters:** Kepware returns T values in milliseconds, scaled from the S5TIME word
  (time base in bits 12-13: 10 ms, 100 ms, 1 s, 10 s; three BCD digits), dtype DWord/Long →
  uint32/int32; C/Z values BCD-decoded (Kepware: `DB1:KH0 @ BCD = DB1:KC0 @ Word`), dtype
  Word/Short. A word that is not valid BCD is `bad_decode`. **Check on a real CPU** that the
  counter word read with transport size COUNTER is BCD (as libnodave and Kepware assume).
- **Rejected (`bad_config` at plan time):** peripheral I/O `PI/PE/PQ/PA` (python-snap7 has no
  area 0x80), DT/DATE/TIME/TOD/S5TIME/HEXSTRING types (note `DB1,T0` is S7 TIME, not a timer),
  Kepware's legacy `DB1:KH30` forms, bool arrays and string arrays (as Kepware), X bits 8..15
  (Kepware lists 0..15 for X without saying which byte they address; the reason names the byte
  and bit to use), a value ending past byte 65535, DB 0.

### D-050 S7 link type, TSAP, rack and slot
The remote TSAP is `connection type << 8 | rack << 5 | slot`; the local TSAP is 0x0100. Kepware
documents the Link Type options PC (applications, the default), OP and PG, but not their values
in `project.json`; every S7 device in the sample export says 3. **Assumed:** the value is the
TSAP connection-type byte, 1 = PG, 2 = OP, 3 = PC (S7 basic), and null means 3 (Kepware's
default; snap7's own default would be PG). `link_type` also accepts `"PG"`, `"OP"`, `"PC"` for
hand edits. **Confirm on site** with `opencap identity`; a CPU that refuses the connection type
closes the connection during the COTP handshake (seen as `connect failed`), and `link_type: 1`
(PG) is the fallback to try. The simulator checks rack/slot and records the connection type.

### D-051 S7 planner and the negotiated PDU
- PLAN §5.1: merge per (area, DB) when the gap is at most `max_gap` (16 bytes) and the block stays
  within `max_pdu` − 18 bytes (12 header + 2 parameter + 4 item header). Timers and counters
  merge in elements (2 bytes each, gap 8). Items larger than one PDU are `bad_config` at plan time.
- Plans are built once, before any connection (a separate driver instance in the registry), so
  they use `params.max_pdu`, KEPServer's setting (960 in the sample export). The CPU decides the
  PDU at connect: S7-300/400 usually negotiate 240 or 480, S7-1500 960. When it negotiates less,
  `read()` splits a block into ⌈bytes / (PDU − 18)⌉ requests and logs `s7.pdu_negotiated` once at
  INFO with the advice to set `max_pdu` to the negotiated value. Until then `opencap check`
  under-counts requests for that device, and the worker's per-read safety net still counts the
  block as one request (a split block on a CPU that answers each part near the timeout can hit it).
- python-snap7's server always negotiates at most 480; the simulator negotiates up to its
  `max_pdu` and refuses a read whose reply would not fit with header error 0x8500 (what a real
  CPU returns there is **not confirmed**). In simulation: a 900-byte block planned for 960 and
  negotiated at 480 is read as 462 + 438 bytes.

### D-052 S7 simulator
`tests/helpers/s7_sim.py` wraps python-snap7's own `snap7.server.Server`, which the stock snap7
client talks to unmodified (`tests/unit/test_s7_sim.py`). It adds the rack/slot TSAP check
(no connection confirm otherwise), configurable PDU negotiation with oversize refusal, refusal
and counting of every job except setup/read var and every USERDATA except SZL reads, fault
switches (`mute`, `item_errors`, `header_error`, `short_reply`, power off/on on the same port with
connections reset), request counters, and an address codec of its own (not the driver's) for
`set()`/`value()`. Like a CPU, a shorter S7 STRING leaves the old characters after its length
byte. Mutation check: ignoring the byte order, the S5TIME base, BCD, bit numbering, signedness,
the STRING length byte, the split size or the timer/counter offsets each fails the tests.
Not simulated: S7-1200/1500 optimized blocks and PUT/GET protection (their codes are injected),
real SZL contents (snap7's server reports a fixed CPU 315-2 PN/DP), routing, multi-var reads.

### D-053 melsec_mc driver on pymcprotocol 0.3.0 (MC protocol 3E frame, binary)
- **One block = one "batch read in word units"** (command 0401, subcommand 0000; 0002 for
  `plc_type: iQ-R`) through a small `pymcprotocol.Type3E` subclass (`mc_client_class()`), run on
  the channel's single-thread executor. Its hooks are pinned by tests/unit/test_melsec_io.py.
- **Framed replies.** pymcprotocol's `_recv()` is a single `recv(4096)`. A reply split across
  TCP segments (a 960-word reply is 1,931 bytes, more than one 1,460-byte segment) is decoded
  short, and `int.from_bytes(b"")` is 0, so the missing words read as **0 with good quality**.
  Shown with stock pymcprotocol against the simulator (tests/unit/test_mc_sim.py). The subclass
  reads exactly one 3E frame (9-byte header, then the length it announces), and the driver
  checks that the reply carries exactly the words it asked for, else `CommError`.
- **End codes as integers.** Stock `_check_cmdanswer` raises `MCProtocolError` with the code as
  text, and `UnsupportedComandError` with no code at all for 0xC059. The subclass raises
  `McEndCode(code)`.
- **UDP** (`params.protocol: udp`, KEPServer's default for this driver) is added by the subclass:
  a connected UDP socket, one frame per datagram, checked against the header length. pymcprotocol
  itself is TCP only.
- **A timeout closes the socket**, TCP and UDP alike. 3E replies carry no sequence number, so a
  late reply would be taken as the answer to the next request. A new UDP socket gets a new source
  port, so a late datagram is dropped by the kernel. The worker reconnects before the retry (D-013).
- **Binary only.** Kepware's Mitsubishi Ethernet driver is "Binary Format only". pymcprotocol's
  ASCII mode writes the numbers of hex devices (X, Y, B, W, ZR…) as decimal digits, so `W1A` would
  read W26 (hex); pinned in tests/unit/test_mc_sim.py.
- **Read-only:** the subclass refuses, before anything is sent, every command except 0401/0000,
  0401/0002 and 0101/0000 (read CPU model). Batch writes, random writes, remote RUN/STOP/RESET/
  latch clear, lock/unlock, and even unused reads (bit units, random read, loopback) raise
  `McReadOnlyError` with nothing on the wire.
- The 3E monitoring timer is `ceil(timeout_ms / 250)` (≥ 1); the socket timeout is `timeout_ms`.
  `connect()` is the TCP connect only (one round trip; a UDP "connect" cannot fail, a dead PLC
  shows as timeouts). `identity()` sends 0101: `plc_type`, `protocol`, `frame`, `commtype`,
  `cpu_type`, `cpu_code`, or `cpu_type_error` when the PLC refuses it (A series, FX3U and some
  Ethernet modules do not support 0101).

### D-054 MELSEC addresses, value mapping and `plc_type`
- **Syntax = Kepware "Mitsubishi Ethernet" Q Series Address Descriptions** (case-insensitive,
  leading zeros allowed). Bit devices: X, Y, DX, DY, B, SB in **hex**; M, SM, L, F, V, TS, TC, SS,
  SC, CS, CC in decimal. Word devices: D, SD, R, TN, SN, CN in decimal; W, SW and **ZR in hex**
  (Kepware's table: `ZR0000-ZR3FD7FF (Hex)`; GX Works writes ZR in decimal, so a hand-written ZR
  address from a ladder listing must be converted). Ranges are Kepware's Q table; a tag past them
  is `bad_config` at plan time.
- Forms: `D0000002` (1/2/4 words by dtype), `B0000` / `M10` (one point, bool), `M16` as
  uint16/int16/uint32/int32 (16 or 32 points as words; **must start on a 16-point boundary**,
  Kepware's rule), `D100.05` (bit 0–15 of the word; `.16`–`.31` = bit of the 2-word value),
  `D100[4]` / `D100[2][3]` (word devices, not bool, not strings), `DSH100.020` / `DSL100:020`
  (also WSH/WSL, RSH/RSL, ZRSH/ZRSL; 2–128 bytes, even; H = first char in the high byte; cut at
  the first NUL, latin-1). TN/SN/CN are 16-bit only, without bit access.
- **Word order:** `first_word_low: true` (Kepware default, Mitsubishi native) = the lower device
  number holds the low word. Kepware documents Double as "first two registers = low DWord", so
  the same rule applies to every multi-word value: true = little-endian word order throughout,
  false = all words reversed (also for 64-bit values; Kepware only documents the 32-bit case).
  Bytes in a word are always little-endian on the wire (pymcprotocol decodes them).
- Bits of a bit device read as words: the lowest device number is bit 0 (`M0` = b0 of the word
  read at `M0`). NaN/Inf/denormal floats → 0.0 (`nonnormal_float: zero`, Kepware's channel
  default, as D-006).
- Not supported (rejected with a reason): step relays S and index registers Z (no pymcprotocol
  device code), K-digit forms (`K4M0`), Kepware's `CS0000 L` long suffix (use dtype int32),
  bool arrays and string arrays. BCD/LBCD/Date tags are already imported disabled (D-010).
- **`plc_type`** only matters to pymcprotocol in one way: `iQ-R` sends subcommands 0002/0003 with
  a 4-byte device number and a 2-byte device code; `Q`, `L`, `QnA` and `iQ-L` build identical
  frames (QnA-compatible 3E: subcommand 0000, 3-byte number, 1-byte code). Per Mitsubishi's MC
  protocol reference, Q, L and iQ-R CPUs (and FX5 / iQ-F) accept the QnA-compatible frame for
  devices inside the Q ranges, so the importer's `plc_type: Q` guess for KEPServer model 5 is the
  low-risk choice: a wrong "Q" still reads every address the project uses, while a wrong "iQ-R"
  against a Q/L CPU would be refused (0xC059, all blocks `bad_config`). The project's digit widths
  (`D0000002`: 7 digits, `B0000`: 4 hex digits) match Kepware's Q Series table, which supports the
  guess. If model 5 were an A series or FX3U (1E frame only), every read would fail: `opencap
  identity` shows it (0101 refused or no answer). **Confirm on site.**
- KEPServer's `mitsubishi_ethernet.DEVICE_CPU` is 1023 = 0x3FF in the sample, which is exactly
  the 3E "request destination module I/O" for the own CPU (0x3E0–0x3E3 = CPU No. 1–4 in a
  multi-CPU system). The driver takes it as `params.dest_moduleio` (default 0x3FF); the importer
  does not write it yet. The id string's `:Nzzz:XXX` network/PC numbers are also not imported
  (D-010 reports them); set `params.network` / `params.pc` by hand if a site uses them.

### D-055 MELSEC block planner and MC 3E limits
- Per device, items sorted by start word; an item joins the open block when it is on the same
  device, starts at most `max_gap` (default 16) words after the block end, and the span stays
  within `max_words` (default and cap **960 words**, the 3E limit for batch read in word units;
  for bit devices that is 15,360 points). Bit devices are always read in word units with the
  head on a 16-point boundary: 16 points per word on the wire instead of 2 per byte in bit units
  (whose limit is 7,904 points). Random read (192 points per request) is not used: one batch read
  per block keeps one request per block and the reply length checkable.
- Identical items (same device, words, dtype, bit…) are read and decoded once and served to every
  tag name (as D-006). An item larger than `max_words` is `bad_config` at plan time.

### D-056 MELSEC error mapping
- Refused, reset, broken pipe, peer close (also mid-frame), UDP ICMP port unreachable →
  `ConnectionLost` (socket closed). No reply within `timeout_ms` → socket closed, `CommError`.
  A malformed reply (wrong subheader, length mismatch, wrong word count) → socket closed, `CommError`.
- End codes 0xC051–0xC054 (points out of range), 0xC056 (past the maximum address), 0xC059
  (command/subcommand not supported, e.g. wrong `plc_type`), 0xC05B (CPU cannot read the device),
  0xC05C / 0xC060 (request content error), 0x4030 (device does not exist), 0x4031 (device number
  out of range) → `BlockConfigError` (block skipped until reload, connection kept). Every other
  end code → `CommError` (connection kept). Texts are paraphrased from the MELSEC communication
  protocol reference; **which code a real Q CPU returns for which fault is not confirmed on
  hardware.**
- pymcprotocol failing to build a request (device not supported for the `plc_type`, number too
  large for the frame) before anything is sent → `BlockConfigError`.

### D-057 MC 3E simulator for MELSEC tests
`tests/helpers/mc_sim.py` is an asyncio MC 3E server on TCP and UDP (same port number), binary and
ASCII frames, Q and iQ-R device specs. It serves batch read in word and bit units (0401/0000–0003),
random read (0403), read CPU model (0101) and loopback (0619); stock pymcprotocol works against it
unmodified. Device memory uses roughly a Q CPU's default sizes (D 12,288, M 8,192, X/Y/B/W 0x2000…).
- Faults: `mute`, `split_replies` (each TCP reply in two writes, 50 ms apart), `end_codes[device]`,
  `cpu_model_end_code`, `stop()` / `restart()` on the same port (connections dropped, UDP port
  closed). Out of range → 0xC056, more than 960 words / 7,904 bits → 0xC051, unknown device code
  → 0xC05B, word access to a bit device off a 16-point boundary → 0xC05C (strict; the driver
  always aligns). These code choices are ours, not confirmed against a real PLC.
- Read-only: write and remote-control commands get 0xC059 and are counted in `write_attempts`.
- `set()` / `value()` use the simulator's own address parser and a struct-based encoder, never the
  driver's code. Mutating the driver's word order, bit numbering, hex/decimal radix, string byte
  order or int16 masking makes the round-trip tests fail (mutation-checked).

### D-058 S7 and MELSEC simulated acceptance, and what is left for real hardware
`tests/integration/test_s7_melsec_acceptance.py` (`-m acceptance`, ~30 s) runs 11 simulated
PLCs through the whole poller and MQTT: 6 S7 CPUs (big and little endian; KEPServer's PDU 960
negotiated to 480, so an 800-byte block is read as 462 + 338 bytes, and kept at 960, one request;
rack 0 slot 2 with link type PG; a missing DB) and 5 MELSEC PLCs (TCP and UDP, `first_word_low`
on and off, a 960-word block whose replies arrive split across TCP writes, a device past the
PLC's D range). Every value published is checked against the simulators' own encoders; the
missing DB and the out-of-range D block are `bad_config` in `BadTags` and asked for once; values
follow the PLC; powering one S7 and one MELSEC PLC off demotes only that device, and it resumes;
`opencap identity` reports the CPU (SZL, negotiated PDU) and the MELSEC CPU model; every device
logs `device.stats`; no simulator sees a write.

**Still to do on real hardware**
- S7: values match KEPServer on a real site; the link-type enum (D-050); the negotiated PDU and
  `max_pdu` per CPU; counters BCD and timers S5TIME (D-049); what a CPU returns for a missing DB,
  an optimized DB, PUT/GET disabled and an oversize read (D-048, D-051).
- MELSEC: values match KEPServer (in particular `D0000002` float32 with `first_word_low`);
  `opencap identity` confirms model 5 is a Q-family CPU and `plc_type: Q` works (D-054); which end
  codes a real CPU returns for a missing or too-short device (D-056); TCP or UDP and the
  network/PC numbers in use on site.

## Phase 4 / Phase 6: OPC UA (client driver and northbound server)

### D-045 opcua_client driver on asyncua 2.1: subscriptions inside the polling core
PLAN §5.1 says "use subscriptions (monitored items) at the device scan rate, not polling". The
core asks every driver for values once per rate-group period, so the subscription lives
inside the driver and `read()` hands out what the server pushed:
- **connect()** opens a session (security policy and message mode from params; user name and
  password from the environment variables NAMED in params), creates **one subscription per
  device** and **one monitored item per distinct NodeId** (all rate groups; tags at the same
  NodeId share it), then **reads those nodes once**, so the first `read()` (and
  `opencap read`) has values without waiting for the first publish. Publishing interval =
  `publishing_interval_ms`, else the fastest rate group; sampling interval =
  `sampling_interval_ms`, else the tag's own rate; queue size 1, discard oldest; keep-alive
  requested about every 5 s, lifetime count 4 × the keep-alive count. The server's revised
  values are used (`opencap identity` shows them).
- **read(block)** sends nothing: it returns the latest sample of each tag. `source_ts` = the
  server's SourceTimestamp (ServerTimestamp when absent; the worker's clock when both are).
  `OpcUaBlock.wire_requests()` is 0, so `opencap check` shows 0 requests per cycle for OPC UA.
- **Core change (additive): staleness by read time.** A monitored item reports only changes, so
  a constant value keeps an old SourceTimestamp, and the core's "stale after 3 × rate with no
  good read" (measured from `source_ts`) would flag it, also when the server's clock is
  behind. New `Driver.stale_by_read_time` (False by default, True here): the worker records
  when `read()` last returned each tag good and `ValueCache.expire(..., read_at=...)` measures
  the age from that. Polled drivers are unchanged. Values cached before a restarted worker
  (config reload) get one staleness period from when the new driver is created.
- **Consequence for the payload:** `DateTime` is the newest `source_ts` of the device's good
  tags (D-017). For an OPC UA device whose values did not change it can be older than the
  publish time. DataValid and BadTags are not affected. Check with the SubDevice consumer.
- **Session loss → reconnect → resubscribe.** The session is unusable when the TCP connection
  closes, asyncua's keep-alive probe fails (a Read of ServerState every max(1 s, timeout_ms),
  bounded by the same time), the subscription reports a bad status (BadShutdown, BadTimeout),
  or no publish response or keep-alive arrives for 1.5 × the keep-alive period + 2 × timeout.
  Then `connected` is False and `read()` raises `ConnectionLost`; the worker reconnects at
  once, inside the same retry budget (as for Modbus `close_on_timeout`), and a failed connect
  starts its 1 s → 60 s backoff. `connect()` builds a new session and subscribes everything
  again. asyncua's own auto-reconnect is off and its stale-subscription watchdog does not see
  this subscription: recovery belongs to the worker (as D-013 for pymodbus). The driver logs
  `opcua.session_lost` at INFO once per session; asyncua's ERROR traceback for the Publish
  request that fails with the connection is filtered out.
- **Wire lock:** an OPC UA session always has a Publish request outstanding and asyncua probes
  ServerState in the background, outside the channel's wire lock. connect, close and read take
  the lock as usual. Each device has its own session (KEPServer shares one per channel); the
  project has one OPC UA device per channel.
- **StatusCode → quality:** Good* → good. **Uncertain* → stale**: the value may be usable but
  is not confirmed good, so it does not replace the last good value, the tag is listed in
  BadTags, and the OPC UA server passes it on as UncertainLastUsableValue. BadNodeIdUnknown
  → bad_config, as asked; **deviation:** BadNodeIdInvalid, BadAttributeIdInvalid,
  BadNotReadable and BadUserAccessDenied are bad_config too (the node, as configured, cannot be
  read, not a communication fault). Every other Bad → bad_comm. A monitored item the server
  refuses keeps its status until the next reconnect (no periodic retry). Device health is the
  session's: a session that delivers only Bad values is still `ok`.
- **Values** are coerced to the tag's dtype: numbers between int, float and bool (float → int
  rounds; out of range → bad_decode), strings from String, LocalizedText, QualifiedName,
  ByteString or any scalar; arrays element-wise.
- **Addresses:** `ns=<i>;s=|i=|g=|b=`, and `nsu=<uri>;...` resolved through the server's
  NamespaceArray at connect (an unknown URI is bad_config). Parsed without asyncua at plan
  time (D-002); a bad NodeId is `Plan.invalid`.
- **Security:** None, Basic256Sha256, Aes128_Sha256_RsaOaep, Aes256_Sha256_RsaPss (Basic256
  and Basic128Rsa15 if the installed asyncua still has them), Sign or SignAndEncrypt. The client
  certificate and key are paths in params; when both files are missing a self-signed pair is
  generated there (key mode 0600, logged with a hint to trust it on the server). Without
  `server_certificate` the server certificate is taken from GetEndpoints unchecked: pin it
  for production. Params named `password`, `username`... are rejected; errors name the
  environment variable, never a value. The KEPServer security-policy codes are still
  unverified (D-010).
- **Tested against asyncua's own server only** (D-047), including Basic256Sha256 Sign and
  SignAndEncrypt and user name/password. Not yet against the project's two real OPC UA
  servers: run `opencap identity` and `opencap read` on site. asyncua 2.1's server does not
  notify live monitored items when a node is deleted (its callback coroutine is never
  awaited); the driver's handling of that status is tested by setting it on a node.
- **Read-only guard (#74):** right after the asyncua `Client` is built, its `write`,
  `write_attributes`, `call`, `history_update`, `add_nodes`, `delete_nodes`, `add_references`
  and `delete_references` are replaced with raising stubs on both the `UaClient` and its
  `UaSession` (asyncua 2.1 `Node` objects call the session directly). A test shows that
  `Node.write_value` and `call_method` raise, and that the server sees no write.
- **Passwords over None (#74):** a `password_env` with security policy None is refused at
  connect, before any socket is opened, unless `params.allow_insecure_password: true`. The
  importer lists such KEPServer channels in the import summary and does not fail the import.
  asyncua is pinned `>=2.1,<2.2` because the driver touches its internals.

### D-046 Northbound OPC UA server (PLAN Phase 6)
For SCADA/HMI clients that read KEPServer today (`north/opcua_server.py`, `poller.yaml`
`opcua_server`, **off by default**):
- **Address space, KEPServer style:** `Objects/<channel>/<device>/<group>/.../<tag>`, NodeId
  `ns=2;s=<channel>.<device>.<group>.<tag>`, BrowseNames in ns 2. A tag name's dots are its
  tag-group path, as in KEPServer, so an existing client only changes the endpoint URL. The
  namespace (`namespace_uri`, default `urn:opencap`) is registered first and gets index 2;
  set `namespace_uri: KEPServerEX` for clients that address the namespace by URI. Disabled
  devices and tags are not exposed (the publisher's set). **Check one real SCADA tag path on
  site.**
- **Values** are copied from the cache when a device's cache version changes (woken by every
  device cycle, at the latest every `update_ms`), and only for tags whose value or quality
  changed. SourceTimestamp = the cache's `source_ts` at that change; ServerTimestamp = the
  copy time. KEPServer refreshes timestamps on every scan; we do not, to keep the cost
  proportional to changes (tens of thousands of tags at 1 s), which is also what OPC UA
  subscribers see by default (DataChangeTrigger StatusValue). DataType follows the dtype
  (Double for scaled tags); a variable becomes an array (ValueRank 1) at its first list value.
- **Quality → StatusCode:** good → Good; stale → UncertainLastUsableValue (value kept),
  never read → BadWaitingForInitialData; bad_comm → BadCommunicationError; bad_config →
  BadConfigurationError; bad_decode → BadDataEncodingInvalid. A value that does not fit the
  variable's type is BadDataEncodingInvalid.
- **`_System` per device:** `_State`, `_Error`, `_NoError`, `_AutoDemoted`, `_Connected`,
  `_LastGood`, `_ErrorCount`, `_LastError`, `_CycleMs`, `_DeviceId`, `_Driver`, `_Enabled`,
  from `ChannelWorker.device_status()`. `_Error`, `_NoError`, `_AutoDemoted` and `_DeviceId`
  keep KEPServer's names and meaning. All read-only (KEPServer's `_Enabled` is writable).
- **Read-only, three layers:** variables have AccessLevel CurrentRead; the user manager never
  grants the Admin role; a permission ruleset refuses Write, HistoryUpdate, Call, node
  management and server registration for every session (BadUserAccessDenied). Method calls
  are refused too, including standard ones such as ConditionRefresh. RegisterNodes (a read
  optimisation some SCADA clients use) is allowed.
- **Security:** `security_policies` (None, Basic256Sha256 / Aes128_Sha256_RsaOaep /
  Aes256_Sha256_RsaPss with _Sign or _SignAndEncrypt); certificate and key paths, generated
  self-signed when both are missing. Without `trusted_certs_dir` any client certificate is
  accepted (asyncua's default) and access rests on the user login; with it, only certificates
  in that folder (TRUSTED_VALIDATION). `anonymous` (default **off**) and one user name/password from
  the environment variables named by `username_env`/`password_env`. An enabled server with
  anonymous off and no `username_env` is a config error; if the variables are unset at start,
  the server does not start (logged, below). **Policy None on an endpoint that is not loopback
  is a config error** unless `allow_insecure_remote: true` (then it starts with a WARNING).
  These defaults were set in the takeover (#74), from the lead review of #61 and 03 §3.7.
- **Reserved name:** `_System` (any case) cannot be the first segment of a tag name, because it
  is each device's diagnostics folder. Device validation refuses it in both engines.
- **Runtime:** started after the workers and the publisher, stopped first. A start failure,
  at poller start or on reload, is logged as `opcua_server_start_failed`; polling and MQTT
  continue, and `/health` shows `opcua_server: {running: false, error}`. Reload: changed
  `opcua_server` settings restart the server;
  otherwise devices are added, removed or rebuilt (by a fingerprint of name, driver, address and
  tag types), so clients keep their sessions. asyncua builds its standard address space on every
  start (~1 s).

### D-047 OPC UA test simulator
`tests/helpers/opcua_sim.py` is a real asyncua server (no mocked wire) on a `stable_port()`
(it restarts on the same port, D-022), nodes in ns 7 like the real project, values and status
codes that survive a restart, users, anonymous off, security policies with a generated
certificate, and counters for client Read calls (`tag_reads` counts only the sim's own nodes,
so asyncua's ServerState keep-alive probe is not mistaken for polling), Write attempts and
monitored items. The first server of a test process builds asyncua's standard address space
into a shelf in a temp dir (~3 s); later servers load it in milliseconds. `stop()` cancels
asyncua's once-a-second clock task first (private attribute, guarded), which saves 1 s per stop.

### D-065 Worker overlap flake is a test artefact (#78)
- **Conclusion: test artefact, not a D-015 violation.** The `Probe` in `engine/crates/opencap-core/tests/worker.rs`
  counted a request as in flight until a manual `exit()`. `ChannelWorker::stop()` aborts the device tasks one by one,
  so a request future dropped mid-flight (also the safety-net timeout path) never called `exit()`, and a sibling
  device still polling saw 2. The real wire lock is a `tokio::sync::Mutex` guard held across the driver call and is
  released on drop, so a cancelled request cannot leave the channel locked; `src/worker.rs` is unchanged.
- **Fix:** `Probe::enter()` returns a drop guard. `probe_detects_overlap_and_is_drop_safe` is the mutation check:
  two overlapping requests still report `max == 2`, and an abandoned request releases its count.
- **Timing flake:** the panicking-`on_cycle` test waits on the call counter with a 10 s deadline instead of a fixed 300 ms sleep.
- **Verification:** 100 consecutive `cargo test -p opencap-core --test worker` runs with 8 busy loops on 4 cores: 0 failures
  (was ~4/25). Command: start `sh -c 'while :; do :; done'` x8, then loop the test.

### D-066 Tag store and change-event bus as built (#41)
`engine/crates/opencap-core/src/store.rs` replaces the Rust `ValueCache` with ADR-0005's tag store. Every Python cache
rule is kept; `tests/unit/test_cache.py` is ported case by case. Where the store goes beyond what a reader of
ADR-0005 / 03 §3.2 would expect:
- **One writer, enforced.** `register()` returns the device's only valid `DeviceWriter`. Registering the device again
  (reload) makes earlier writers stale: their writes are ignored and publish nothing. Expected: a convention. Why: on
  reload the old channel worker is stopped on a spawned task and could otherwise write once more, possibly with an
  old tag layout, after its successor started.
- **`ChangeBatch.changes` holds what changed, not every tag written.** A tag is in the batch when its value, quality or
  `source_ts` changed; a write that changed nothing (the same bad quality again, a good read with the same value and
  device timestamp) publishes no batch. The version still bumps on every update (Python rule). A new source_ts is a
  change, so every good poll of a timestamp-less protocol is published. `register()` publishes the whole device
  (`full: true`) only when the slot is new or its tags changed; `unregister()` publishes nothing (devices change only
  on reload, which restarts the north plugins).
- **On `Lagged` the receiver jumps to the newest batch.** tokio resumes a lagged receiver at the oldest slot, which the
  next send overwrites, so a subscriber that spends a few milliseconds resynchronising lags again at once. Measured
  (250k updates/s, slow subscriber): 461 resyncs in 3 s and writer p99 32 µs before; 2 resyncs/s and p99 within
  noise of the all-fast case after. The queued batches are older than the snapshots the subscriber takes next, so
  dropping them loses nothing. `north_lagged_total{agent}` counts skipped batches (overwritten plus dropped), not lag
  events; the `north.lagged` warning is logged at most every 10 s per subscriber.
- **`server_ts`** ([ADR-0006](adr/0006-quality-and-timestamps.md)) is set by the store on every accepted write,
  including bad qualities and expiry to stale. It is not in the admin API's JSON or the payload, which stay identical
  to Python's; the OPC UA server (#46) is its first consumer.
- **The MQTT publisher keeps snapshot semantics.** It is now the `mqtt` north plugin (`NorthPlugin`, agent `mqtt`) and
  wakes on its devices' batches instead of `on_cycle`; on `Lagged` every device loop re-reads its snapshot. It still
  compares snapshots with what it last published (Python's deadband rule), so payloads stay byte-identical.
  `WorkerOptions::on_cycle` remains (Python parity, tests); the runtime no longer sets it.
- **Not configurable yet:** the bus capacity is the 4,096 default (a `poller.yaml` key would change the shared
  schema; add it with the first site that needs it). `DemandReader` serves the store only (`allow_demand_reads`
  arrives with #46). The variant type keeps its Rust name, `Value` (03 §3.1 says `Variant`).
- **Benchmarks** use Criterion 0.7 (Apache-2.0 OR MIT) with default features off: 0.8 needs Rust 1.86 and the
  workspace declares 1.85. Numbers: 04 §4.1.

## Omron FINS conformance harness (#13)

### D-068 FINS simulator: sources, KEPServerEX syntax over the issue's examples, and what is not proven
- **Expected (issue #13):** the KEPServerEX syntax for an EM bank is `E0_100`, and a permissively
  licensed Python FINS client validates the simulator over UDP and TCP.
- **Done:** we followed PTC's *Omron FINS Ethernet Driver* manual (v1.083) for the syntax. It writes
  a banked EM word as `E<bank>:<word>` with a **decimal** bank (`E00:00100`, `E12:32767`; CJ2 up
  to `E24:`), and the current bank as `E<word>`. The source is the "Expansion Data Memory" rows:
  CS1 p. 59, CJ1 p. 64 (`E00:00000-E12:32767`), CJ2 p. 68 (`E00:00000-E24:32767`), with the current bank
  `E00000-E32767` on the same pages (re-checked for #166). `E0_100` is Omron's own notation (W342 5-2-2).
  The vectors list `E0_100` and `EM100` as invalid, so an importer cannot accept them silently.
  The same manual sets the rest of the vector set: data types (no 64-bit types and no Double),
  default types (BCD for timers and counters, DWord for IR), `H`/`L`/`D`/`E` strings, the `D`
  BCD suffix, and per-model ranges (CJ2's extra AR words, EM banks and task flags).
- **Independent client:** fins-driver 0.3.1 (MIT), unmodified, validates FINS/UDP only. Its
  `mode="tcp"` writes bare FINS frames on a TCP socket, with no FINS/TCP header or node
  handshake (W421 7-4), so no Ethernet unit would accept it; the simulator refuses it with
  error 1, and a test pins that. FINS/TCP is validated with frames hand-built from W421 in the
  test. The PTC driver is UDP-only, so FINS/TCP in #54 is an opencap extension.
- **Not proven by the simulator (check at commissioning, ADR-0014 §5):** KEPServerEX's word order
  for 32-bit values (its manual does not state it; Omron CPUs keep the low word first, which is
  the simulator's default); the end code a CPU returns for a word read with a non-zero bit field,
  and for more than 999 words; whether a CPU answers a frame addressed to another node (the
  simulator drops it, the driver sees a timeout). The manuals did settle three points that differ
  from first guesses: a count of 0 is a normal completion; a missing EM bank is `1101`; SRES
  bit 7 is the fatal and bit 6 the non-fatal CPU error flag.

### D-070 Modbus RTU in the Rust engine: tokio-modbus RTU over an `opencap-serial` line (#47)
- **Layout.** `engine/drivers/modbus_rtu` (`opencap-driver-modbus-rtu`, feature `driver-modbus-rtu`) is its own
  crate (#67) and reuses `opencap-driver-modbus-tcp` for everything above the wire: params, parser, planner,
  decoder, exception mapping, identity objects (`plan_tags`, `values_from_reply`, `identity_from_objects` were
  pulled out of `ModbusTcpDriver`, behaviour unchanged). A test checks that RTU plans equal TCP plans on random
  tags, so the Modbus conformance vectors (#3, #40) cover both transports. Line handling that DF1 (#53) will
  share lives in `engine/crates/opencap-serial`: `SerialSettings` and `endpoint_for` with Python's checks and
  messages, the shared-line pool, `LocalEcho`, and the TCP / local serial streams.
- **Wire.** tokio-modbus' RTU client (`rtu` feature) over a TCP stream (RTU over TCP) or a `tokio-serial` port.
  Only FC01-04 and FC43/14 are sent: the source scan and a test that a block with FC 5/6/15/16/22/23 is refused
  before it reaches the line guard this (ADR-0008).
- **Error mapping as D-036.** Timeout -> CommError "no reply within N ms", plus "socket closed (close_on_timeout)"
  when the line is closed (default). A frame with a bad CRC is dropped by tokio-modbus' framer (it resynchronises
  byte by byte), so a corrupted reply is silence and ends in that timeout, as with pymodbus. A unit id nobody
  serves is silence too. Exceptions 01/02/03 -> BlockConfigError, others -> CommError, the line stays open.
  Transport error -> ConnectionLost, the line is closed for every unit.
- **Deviation: a reply from another unit id, or with another function code** (tokio-modbus reports a header or
  function-code mismatch; pymodbus waits on and times out) is a CommError at once, and with `close_on_timeout`
  the line is closed: RTU has no transaction id, so the stream is out of step and late bytes must go.
- **Shared lines (D-033).** One connection per (driver, transport, host or device path, port). The pool is per
  process (Python: per event loop); the engine has one tokio runtime. Leases carry the connection's generation:
  after a unit drops the line, the others see "not connected" until they reconnect. The last lease dropped
  closes the line (also when a driver is dropped without `close()`). The line's lock is the per-line I/O lock
  and keeps the inter-frame gap (`inter_frame_ms`, default 3.5 characters, at least 1.75 ms).
- **Local serial ports.** `tokio-serial` 5.5 (MIT) on `serialport` 4.10 (MPL-2.0, used unmodified, ADR-0007; added
  to `engine/deny.toml`), default features off, so no libudev. Ports open exclusively (TIOCEXCL + flock on Unix),
  in a blocking task bounded by `timeout_ms`. `serialport` depends on `unescaper` (MIT OR GPL-3.0-only): taken
  under MIT. Windows: the library itself prefixes `\\.\`, so a configured `\\.\COM12` is opened as `COM12`; on
  Linux a `COMn` name gets an error that says to use the device path or `serial_ports`.
- **Not supported by the Rust serial library, valid in the config:** mark/space parity and 1.5 stop bits (the port
  cannot be opened; the error names the setting). RFC 2217 is not offered for modbus_rtu (as in Python).
- **Tests.** `tests/integration/test_rust_engine_rtu.py`: `check -v` and `read` identical to Python over RTU on TCP
  and over a pty; silent unit, unknown unit id, exceptions 02/06 and a corrupted CRC (a noisy gateway in front of
  the simulator) give the same qualities in both engines; the whole engine (`engine_factory`, acceptance) polls
  two units on one line and one behind a tty, follows value changes, demotes only the powered-off gateway's units
  and resumes them, and sends only reads. `drivers/modbus_rtu/tests/rtu_slave.rs` runs the fault paths, line
  sharing, the gap and identity against an independent RTU slave in `cargo test` (also on Windows).
- **Follow-up (not in this issue's files):** the Rust config loader does not yet apply `overrides.yaml`
  `serial_ports` or disable devices still at `transport: unmapped` (Python loader step 5, D-037). Until it does,
  a Rust engine reports such a device's connect error ("COM4 is not mapped ...") instead of skipping it with a
  warning. Configure Rust-engine RTU devices with `transport: tcp|serial` directly.

### D-071 Simulator driver: time base, determinism and grammar (#12)
- **Expected:** a KEPServerEX-style Simulator whose waveforms start when the device starts, with KEPServerEX's
  own address syntax and writable memory registers.
- **Did:** `simulator` computes every value from the address and the read time, in **whole milliseconds since
  `params.epoch`** (default the Unix epoch), not since connect. Two engines, or two runs, reading at the same
  instant return the same values, which is what a side-by-side shadow run needs (M4), and a reload or
  reconnect does not restart a waveform. `RANDOM` uses SplitMix64 indexed by the period number (random access,
  no state, trivially portable), not Python's Mersenne Twister. Integer tags round half away from zero
  (Rust `f64::round`); `RAMP` uses exact integer arithmetic when low, high and step are integer literals,
  otherwise a 1e-9 epsilon so a float step that divides the span still reaches `high`. `COUNTER` is the only
  stateful function: it counts good reads per driver instance (reset by a reload). The grammar is opencap's
  own (`RAMP(period_ms, low, high[, step])`, ...), not KEPServerEX's (`RAMP(Rate, Lo, Hi, Increment)` with
  register types); the importer keeps excluding KEPServerEX Simulator devices.
- **Why:** determinism across engines and restarts is worth more for demos, UI tests and conformance than
  "starts at low". Read-only (ADR-0008): memory registers `K<n>` return the value in `params.memory` and
  nothing can change them. The formulas are in `docs/driver_params.md` (simulator) and pinned by
  `tests/conformance/simulator/vectors.json` for the Rust port.
- **Fault switches** (`fail_connect`, `fail_every_n_reads`, `latency_ms`, `bad_decode_tags`) act inside the
  driver, so the worker's own retry, timeout and demotion paths run unchanged; latency at or above
  `timeout_ms` fails the read after `timeout_ms`, like a silent device.

### D-072 IoT Gateway JSON format for MQTT agents (#36)
`publish.format: iotgw_json` writes KEPServerEX's IoT Gateway "standard template"
(`{"timestamp","values":[{"id","v","q","t"}]}`, spec `docs/spec/payload-iotgw-json.md`). The field is per device
(`PublishCfg.format`, default `subdevice_json`), so one broker can carry both formats. Where it goes beyond what a
reader of the KEPServerEX manual would expect:
- **Full snapshot, not changed tags only.** KEPServerEX can publish only the tags that changed; opencap keeps the
  SubDevice rule (one full message per device, `on_change` decides *when*), so D-016 and the publisher are untouched.
- **Bad tags are listed** with `q: false` and their last value (or `null`), instead of being left out as in
  `Data`/`BadTags`. `payload.bad_tags_field` and `payload.timezone` do not apply; `t` and `timestamp` are UTC epoch ms.
- **`t`** is `source_ts` (ADR-0006), the message `timestamp` when a tag has none; `timestamp` is the publish time.
- **Not reproduced:** agent-level tag selection, custom templates, batching and payload-size splitting.
- **Rust engine:** add `format` to its `PublishCfg` (schema already updated), dispatch in the MQTT plugin, and run the
  vectors in `tests/conformance/payload/iotgw/` (area `payload/iotgw`).

### D-075 Readiness, about and support information (#123)

- **Ready means "first cycle finished", not "good".** `GET /health/ready` is 200 when the config is loaded, the north
  servers have been started and every enabled, polled device has finished one poll cycle with any outcome, or is
  `demoted`. A device that is down therefore counts as ready once its first cycle failed (`offline`): the SCADA start
  must not wait for a PLC that is switched off. A device that is not polled at all (disabled, bad plan) never
  waits. MQTT connectivity is not part of readiness: the outbox absorbs a missing broker.
- **Sticky.** Once ready the process stays ready until restart, and `initial_scan_ms` in `/health` is the time from
  process start to that moment. A device added by a later reload does not turn a running service unready, so an
  orchestrator never takes a working instance out of rotation because of an edit. The OPC UA server stays `Running`
  throughout (clients may connect before readiness).
- **`waiting` names device ids** (`<channel>/<device>`) on an open route, as the issue asks. Device ids come from the
  config, so the API port stays on the loopback or VPN address (already the rule).
- **`/api/v1/about` is open and carries no site data**; the full support summary is `GET /api/v1/support` (viewer
  role) and `opencap info`, which share one builder. It lists the OS name and architecture, the toolchain and library
  versions, the driver names, the enabled north interfaces and the config revision, and no IP address, host name,
  path, user name or environment variable name. `opencap info` falls back to the build facts when the config cannot
  be loaded. `version` is the package version (`0.1.0`), not `FIRM_VERSION` (`opencap-0.1.0`).
- `info.version` of the OpenAPI contract moved to 1.3.0 (additive).

### D-073 KEPServerEX tag CSV import and export (#10)
`src/opencap/config/kep_csv.py` reads and writes a device's tags as KEPServerEX's tag CSV. Header, in this order:
`Tag Name,Address,Data Type,Respect Data Type,Client Access,Scan Rate,Scaling,Raw Low,Raw High,Scaled Low,Scaled High,
Scaled Data Type,Clamp Low,Clamp High,Eng Units,Description,Negate Value` (written on one line, CRLF, UTF-8 without a
BOM; read tolerates a BOM, any column order and case, extra and missing optional columns). The spelling is from the
public KEPServerEX manual's CSV import/export description; no real export was used. Data type names map with
`kep_import.py`'s tables (Char/Byte widened with a warning, BCD/LBCD/Date imported disabled). Where it differs from what a
reader would expect:
- **`Default` data type** needs the device's default, which a CSV does not carry: `read_kep_csv(..., default_dtype=)` /
  `--default-type`; without one the row fails (kep_import skips such a tag too).
- **`Read/Write` access** is imported as read-only with a warning (ADR-0008); the export always writes `Read Only`.
- **A failing row fails the import.** Every bad row is reported with its physical line number (`KepCsvError.errors`), the
  CLI exits 1 and writes no JSON, so a half-converted tag list is never used by accident.
- **Address check is a warning, not an error:** each tag is planned alone with the driver's default parameters; a
  rejected address warns, because a driver's parameters (e.g. address style) can change what is valid.
- **`Enabled` column (opencap extension).** The CSV has no way to say "disabled", so the export appends an `Enabled`
  column only when some tag is disabled; this makes write-then-read lossless. Drop the column before importing into
  KEPServerEX. Fields that exist only in opencap or only in KEPServerEX (`Respect Data Type`, `Scaled Data Type`, array
  types, tag groups as separate rows) are written with fixed values, ignored, or rejected (arrays) respectively.
- **Scan Rate** empty or 0 means the device's rate (`scan_ms` None), unlike KEPServerEX's own default of 100 ms in an
  export, so a re-export of an imported file keeps the "device rate" meaning.
- **CLI:** `opencap tags export <device-id> out.csv` and `opencap tags import in.csv --driver <name> --out tags.json
  [--default-type <dtype>]`. Wiring the JSON into a project waits for project v2 (ADR-0013).

### D-074 Reserved system-tag names in config validation (#128)
- **Expected:** one rule for every `_` name. Spec 3.2 lists errors for the folder names and a warning (v1) for
  any other name segment starting with `_`.
- **Done:** errors in the Python and Rust models for a channel named `_System`, a device named `_System` or
  `_Statistics`, and a tag whose first dot segment is `_System` or `_Statistics` (all case-insensitive; the
  message names the field and the reserved word). `_Statistics` is allowed as a channel name, as the spec only
  reserves `_System` there. The loader adds one warning per other name with a `_` segment, after all other
  warnings, only for `devices.json` v1. The REST API refuses names that would add such a name (422) and still
  edits a file that already has one; it compares the names before and after, so existing names never block an
  unrelated write. The KEPServerEX importer skips a reserved tag or channel and excludes a reserved device,
  each with a line in the import problems, and keeps other `_` names with a note. Not done: the `_North`
  and `_Redundancy` agent-name errors (poller.yaml agents; separate follow-up).
- **Why:** no I/O name may collide with a system-tag folder (PRJ-13, LOG-07), and a project that already
  has such names must still load, be edited and import.

### D-076 ab_logix in the Rust engine: a native CIP client, read services only (#43)
- **Library choice: none.** Compared on the issue's criteria: *Multiple Service Packet control* (the
  Micro800 probe needs to send one MSP on demand and read the per-member and whole-packet
  status): `rseip` and libplctag decide batching themselves; a native client sends exactly what the
  probe asks. *Tag-list upload and caching by identity*: libplctag keeps its own per-handle tag
  state and rseip has no upload; native code uploads once and keys the list by (product name,
  product code, serial, revision) as Python does (D-025). *Connection size / Large Forward Open*:
  native code sets both. *Read-only guarantee*: the native crate has builders for read services
  only (Read Tag, Read Tag Fragmented, Multiple Service Packet of reads, Get Attribute List, Get
  Instance Attribute List, Get Attributes All) and refuses `WRITE_SERVICES` in the packet builder
  and at the send; with libplctag the write API is in the same binary. *Cross-compiling* (aarch64,
  Windows): pure Rust, no C toolchain. Licence: no new dependency (`rand`, `regex`, `indexmap`,
  `tokio` already in the tree), so `deny.toml` is unchanged; libplctag (MPL-2.0 or LGPL) is not
  linked.
- **Scope of the client:** TCP + RegisterSession, ListIdentity (replaces Get Attributes All on
  the identity object: same fields, one request), Large Forward Open then standard (500 B) on
  refusal, connected messaging (SendUnitData, sequence counts), program name (Logix), the Symbol
  Object instance list (controller scope and every `Program:` scope, External Access from
  revision 18) and the UDT templates behind it (member existence, the Logix STRING layout).
  Names are always addressed symbolically, so a reused tag list can never point at the wrong tag.
- **Behaviour parity with D-008/D-025:** missing tag (also a missing UDT member, External Access
  None) -> `bad_config`, never sent; case-insensitive fallback logged once; probe auto/on/off with
  the same outcomes and the 2-misses give-up; a whole batched read failing on a Micro800 switches
  batching off (auto only); greedy packing by reply size against the negotiated connection size,
  an entry larger than the packet is read alone (fragmented); de-duplication; error mapping;
  connect budget `max(60 s, 20 x timeout)` for the first upload, `5 x timeout + 1 s` after.
  The conformance vectors (`ab_logix/plan`, `ab_logix/decode`) pass, and so does the Phase 2
  acceptance with `--engine=rust` against `tests/helpers/cip_sim.py`.
- **Known differences from the pycomm3 driver:** a whole-structure read is `bad_decode` unless it
  is a Logix STRING (`dtype: string`); address a member. `keyswitch` is not in `identity`.
  Fragmented reads of one element are exercised against the simulator only with small connection
  sizes. Untested on real controllers, like the Python driver (D-025): check `opencap identity`.
- **Side fix found by the parity test:** `py_float_repr` now breaks exact ties to even like
  CPython (a float32 widened to f64, e.g. 819.40802001953125, printed one digit apart).

### D-077 Automatic tag generation: `Driver.browse()` and `opencap browse` for ab_logix (#11)
- **Contract:** `async Driver.browse(*, expand_arrays=False) -> BrowseResult(tags, skipped)` on a connected
  driver, not the `-> list[Tag]` of the issue: the CLI must report what was skipped and why, and a second
  return channel is clearer than a side attribute. The default raises `NotImplementedError("browse not
  supported")`. Read and list services only (ADR-0008); every generated tag must plan cleanly
  (`opencap browse` exits 3 if one does not, a bug).
- **ab_logix** maps the tag list pycomm3 uploaded at connect (D-025), so browse sends **no request of its
  own**: the simulator test checks the request count does not move and that only Get Attributes, Read Tag
  (fragmented), Multiple Service Packet and the tag-list upload were ever served.
- **Mapping:** BOOL, SINT/USINT (widened to int16/uint16, lossless), INT, UINT, DINT, UDINT, LINT, ULINT,
  REAL, LREAL, Logix STRING structures (any length) and Micro800 SHORT_STRING. A UDT becomes one tag per
  atomic member, one level (`PUMP_1.TOTAL`; the dot makes the UDT a tag group); names keep the controller's
  spelling and are sorted without case. The description is the controller type (`REAL`, `SimUdt.TOTAL: REAL`):
  pycomm3 does not upload tag descriptions.
- **Arrays:** the driver reads single elements only (`{n}` block reads are refused and a list cannot be
  coerced to a dtype), so an array is **skipped with a reason** unless `--expand-arrays`, which makes one tag
  per element (`TREND_1[0]`, `M[0,1]`, row-major), at most 4096 per array. Logix BOOL arrays (DWORD-packed)
  are skipped.
- **Skipped with a reason:** program-scoped tags (the issue asks for controller scope; Micro800 cannot read
  them), External Access None, arrays of UDTs, nested UDTs and STRING members (not simulated, D-024),
  bit-string and other non-atomic types (BYTE, WORD, DWORD, LWORD, TIMER, MESSAGE...).
- **Output:** a JSON tag list (`Device.tags` shape) to `--out tags.json` or stdout; `--out tags.csv` uses the
  KEPServerEX CSV writer (#10) when it is in the build, else it fails with that reason. Merging into a device
  is the config API's job (plan DEV-12), not this command's.
- **Rust:** not ported; follow-up issue (trait method, ab_logix mapping on its own CIP client, same skip rules).

### D-079 Config and API events, refusal records, API start and bind failure (#135)

- **Events** (Python engine): `config.write_failed` (ERROR: `who`, `via`, `action`, `files`, `reason` = `read_only` |
  `disk_full` | `partial` | `io`, `status`, and for `partial` the `.bak` files to copy back as `restore`),
  `config.change_rejected` (INFO: `who`, `via`, `action`, `target`, `status`, `count`, first error's `loc` and `msg`),
  `api.request_refused` (WARNING for 401 and 403, INFO otherwise: `method`, `path`, `status`, `who`, `client`, `via`,
  `suppressed`), `api.started` (INFO: `bind`, `port`, `open_mode`, `tokens`) and `api.bind_failed` (ERROR: `bind`,
  `port`, `reason` = `in_use` | `permission_denied` | `address_unavailable` | `bad_address` | `config` | `io`).
- **One event per refusal.** A refused config write (any 4xx of a POST/PUT/PATCH/DELETE through the config API,
  including 412, 422 and 428) is `config.change_rejected` only; `api.request_refused` covers everything else with
  401, 403, 412, 413, 422 or 428 (bad token, role, body size, malformed query). Nothing is written to the audit log
  (D-043). Field values, bodies, query strings and token values are never logged; `who` is the token name or `unknown`.
- **Flood control.** `api.request_refused` is written at most once per second per client address and status; the next
  line carries `suppressed`. This is a local limiter; replace it with the shared flood control of #133 when that lands.
- **Open question 7 (plan 15): the client address is acceptable** in these lines. The API listens on loopback or a VPN
  address, the address is the peer's (behind a reverse proxy it is the proxy's), and it is what an operator needs to
  find a failing client. It is not logged for accepted requests.
- **API start.** The API socket is bound by opencap before uvicorn takes it, so a taken port, a bad address or open
  mode on a non-loopback bind is reported as `api.bind_failed` and `opencap run` exits with status 1 after stopping what
  had started. Python had no start line before; Rust logs `api_started` (`bind`, `port`).
- **Legacy name.** Rust keeps `api_started` for now: existing INFO names are frozen until LOG-R1's rename question is
  decided (#134). Python emits only the dotted `api.started`, so until then the engines differ in this one name.
- **Correlation (LOG-R15).** `config_reloaded` carries `revision`, and `who` and `via` when the reload came from the API;
  `poller_started` carries `version`, `engine`, `instance` and `revision`. Audit entries already carry `revision`.
- **Rust engine** (not in this change, no Rust build was run): `config.change_rejected`/`config.write_failed` come with
  the Rust config API (API-35, #140); until then it needs `api.request_refused` for its 401, 403 and 413 answers with the
  same fields and the one-per-second limit, `api.bind_failed` (reason codes above) with a non-zero exit when the port
  is taken, `revision` on `config_reloaded`, and `engine`, `instance`, `revision` on `poller_started`.
- **Secrets test.** `tests/unit/test_api_events.py` and `tests/integration/test_api_events_runtime.py` run the API with
  known token and broker-password values and fail if any captured event or audit line contains them.
### D-080 melsec_mc in the Rust engine: a native MC 3E binary client, read commands only (#45)
- **Decision:** `engine/drivers/melsec_mc` (`opencap-driver-melsec-mc`, feature `driver-melsec-mc`)
  ports the Python driver (D-053 to D-057) with its own client instead of pymcprotocol (no Rust
  crate exists; the framing is a 15-byte header plus a device spec). The address parser, planner,
  decoder, params validation and error texts are the Python ones; conformance areas
  `melsec_mc/plan`, `decode`, `frame` and `reply` (1,048 vectors generated from Python, request
  bytes taken from pymcprotocol itself) pass in `opencap-conformance`.
- **Whole frames (D-053):** a TCP reply is read as the 9-byte header and then exactly the bytes it
  announces; the reply must carry exactly the words asked for, else `Comm` and the socket is
  dropped. A reply split across segments reads correctly (unit test and the simulator's
  `split_replies`). 3E has no sequence number, so a timeout also drops the socket.
- **Read-only:** `frame.rs` can build only 0401/0000, 0401/0002 (iQ-R) and 0101/0000;
  `check_read_only` runs before every send. Tests assert 0x1401/0x1402/remote run/stop and the
  rest of the write list are refused and never named elsewhere in the sources.
- **Error mapping (D-056):** same end-code classes: `BlockConfig` for 0xC051-0xC054, 0xC056,
  0xC059, 0xC05B, 0xC05C, 0xC060, 0x4030, 0x4031, `Comm` otherwise; the socket stays open.
- **Not ported:** ASCII frames and 4E (as in Python). Message text for OS errors differs from
  Python's exception text. Untested on real PLCs, like the Python driver.
- **Licence:** no new dependency; `deny.toml` unchanged.
### D-081 Driver catalogue, params schemas, collection queries (#129)

- **Schemas live next to each driver** as `Driver.params_schema` (JSON Schema draft 2020-12, built with
  `drivers/_schema.py`), with `transport`, `dtypes`, `address_examples` and `supports_browse`; `supports_identity` is
  true when the driver overrides `identity()`. `GET /api/v1/drivers[/{name}]` serves them (viewer role). The schemas
  state types, ranges and enums; cross-key rules (OPC UA security policy needs a certificate, a Logix path with an odd
  number of segments) stay in the driver and still surface at plan time.
- **Lenient on purpose.** Unknown keys are allowed (drivers ignore them and the importer keeps provenance keys), and a
  `null` value means the default, as in every driver. Booleans must be `true`/`false` and numbers numbers: the 0/1 and
  string spellings some drivers still tolerate in hand-written YAML are not accepted on an API write. A `PATCH` that
  leaves such a value in place therefore gets a 422 until it is corrected.
- **Only API writes are checked** (device create, update, and channel create with devices). Loading files from disk,
  `opencap check` and import are unchanged, so existing configs keep loading. The 422 `loc` of a bad param is now
  `["params", "<key>"]` instead of `["params"]`; the message no longer comes from the driver constructor.
  This tightens request validation inside `/api/v1`, which `api/README.md` calls a v2 matter; the issue asks for it
  and the project is pre-release, so the contract moved to 1.4.0 (additive routes and parameters).
- **Own validator, no new dependency.** `validate_params` implements `type`, `enum`, `minimum`, `maximum`,
  `minLength`, `items` and `required`; tests run every schema through `jsonschema` (a dev dependency) and compare.
- **Collections.** `q` matches `name` and `description` (channels and devices have no description, so only the name);
  `sort` offers a documented field list per collection (channels: name, enabled, devices; devices: id, channel, name,
  driver, host, port, enabled, tags; tags: name, address, dtype, scan_ms, enabled, description). Strings sort naturally
  without case (`A2` before `A10`), numbers numerically; an item without a value goes last in both directions. Without
  `limit` the whole collection is returned and `limit` is `null`; `total` counts after filtering. `/channels/{c}/devices`
  is unchanged.
- **Rust engine** (API-35, #140): serve the same `/drivers` entries (the schemas are data; generate a JSON file per driver
  from the Python classes into the shared fixtures so both engines return identical documents), run the same schema check on
  device writes with `loc` `["params", key]`, and add `q`, `sort`, `order`, `limit`, `offset` to the three list routes with
  the natural-order comparison above (case-folded text split into digit and non-digit runs).

### D-083 Broker restarts against Mosquitto with persistence lose nothing (#8)
Closes what D-021 left open. `tests/integration/test_mosquitto_restart.py` (acceptance) restarts
a real Mosquitto (`persistence true`, `max_queued_messages 0`, clean SIGTERM stop, same port and
data directory; `tests/helpers/mosquitto.py`) three times, 2 s down each, while 10 simulated
Modbus devices publish every second to a persistent QoS 1 subscriber (`clean_session` false).
The first restart is with the subscriber connected. For the second and third the subscriber is
away, so the broker holds messages it has already PUBACKed to opencap (whose outbox has deleted
them) across the restart: the case persistence exists for. The check is D-018's: freeze what was
produced once the outbox drains, then every frozen message must reach the subscriber, in order.
- **Observed** (Mosquitto 2.0.18 binary, 20 runs with the Python engine, 1 with the Rust
  engine): lost 0 every run. The outbox held about 20 messages per outage; the broker held
  60–80 per away restart. Duplicates: 0 to 37 per run, mostly 0 or 7 (one on each of 7 devices):
  QoS 1 redelivery of messages whose PUBACK the broker had not processed before the stop or the
  subscriber's disconnect. They are allowed and counted, never compared away.
- **The test can fail:** with `persistence false` (a negative control) every run lost 16
  messages per device and no `mosquitto.db` was written; the test reports both.
- **Test-client finding:** with aiomqtt as the subscriber, about 1 run in 15 lost one message.
  aiomqtt 2.5.1's `MessagesIterator.__anext__` takes the next message off its queue in a separate
  task; if the iterating task is cancelled (the test pausing the subscriber) or the connection
  drops in the same instant, that message is discarded after paho has PUBACKed it. Reproduced
  deterministically outside the test. The subscriber now uses paho directly and records each
  message in `on_message`, which runs before the PUBACK. The aiomqtt `Collector` in
  `tests/helpers/broker.py` iterated the same way; #220 moved it to paho's `on_message` too.
- **Mosquitto as root** drops to its `mosquitto` user, which cannot write under pytest's 0700
  `tmp_path` ("unable to remove mosquitto.db.new"): the helper adds `user root` when it runs the
  binary as root. The Docker image (`eclipse-mosquitto:2.0.22`, pinned by digest) runs as the
  test's own user (`--user uid:gid`): as root, its entrypoint chowns the bind-mounted data
  directory to uid 1883, and the test could no longer manage its own temp directory (first CI run).
- **CI:** the Linux acceptance jobs (`acceptance-pr`, nightly `acceptance`, the Rust engine's
  acceptance) run it through Docker and set `OPENCAP_REQUIRE_MOSQUITTO`, so a missing broker
  fails the job instead of skipping the test. Windows skips it with a reason (no binary, and the
  runner's Docker runs Windows containers).
- **Not covered: a broker crash.** Mosquitto writes its persistence file on a clean shutdown and
  every `autosave_interval` (default 1800 s). After a SIGKILL or power loss it can lose what it
  accepted since the last save, including messages opencap's outbox has already deleted after
  their PUBACK. A production broker should save more often (`autosave_interval`, or
  `autosave_on_changes`) as far as its disk allows.

### D-084 Naming rules and the payload time zone in the Python engine (#112)
- **Expected:** names that make tag paths ambiguous are caught at load, and a bad `payload.timezone`
  fails before payloads are built; no name is ever altered.
- **Done (Python half):** `name_rule_problems` in `config/models.py` lists, besides the `_` rule of
  D-074, a channel or device name that is empty, has surrounding whitespace, or contains `"`, `.` or
  `/`; a device named like a REST sub-resource (`tags`, `values`, `plan`, `identity`, `status`,
  `read-once`); and a tag whose dot segment is empty, padded or contains `"`. For a v1
  `devices.json` each is a loader warning (so `opencap check` shows it) and an API write that would
  add one gets a 422 with the `loc` of the name; a name already on disk never blocks an unrelated
  write. `payload.timezone` must be a tz-database name (or one of the three fixed-offset fallbacks
  of `north.payload`), else the model is refused naming `payload.timezone`. Names with `%`, `#`,
  `?`, `&` and `+` round-trip through their percent-encoded path (pinned by a test).
- **Rust half:** `name_rule_problems` and `PayloadCfg::validate` in `opencap-core` give the same texts
  and the same warnings (compared by `compare.py` on `valid/devices_bad_names.json`); the zone names
  both engines accept or refuse are in `tests/conformance/timezones/zones.json`.
- **Not done yet:** the v2 error severity (waits for #37), the importer reporting these names, and
  `params.device_timezone` with its DST vectors (DEV-13).
- **Why:** PRJ-13, API-07, LOG-21.

### D-085 s7 in the Rust engine: a native S7comm read subset, read PDUs only (#44)
- **Decision:** `engine/drivers/s7` (`opencap-driver-s7`, feature `driver-s7`) ports the Python driver
  (D-048 to D-052) with its own client instead of python-snap7 (LGPL snap7 cannot be linked statically,
  ADR-0007; no Rust crate with a usable licence). TPKT and COTP connect with rack/slot/link-type TSAPs,
  setup communication (PDU negotiation), read var, SZL read for `identity` (0x001C, 0x0011, 0x0424, with
  follow-up fragments). Address parser, planner, decoder, params validation and error texts are the Python
  ones. Conformance areas `s7/plan`, `decode`, `frame` and `reply` (python-snap7 builds the frame bytes and
  parses the replies) pass in `opencap-conformance`; one request/reply is also checked against the S7comm
  field layout, independently of snap7 (`proto.rs` unit test), as the #60 review asked.
- **Read-only:** `proto.rs` builds only setup communication, read var and the SZL read; `check_read_only`
  runs before every send. Tests refuse write var (0x05), download/upload (0x1A-0x1F), PLC control (0x28),
  stop (0x29) and other USERDATA groups, and scan the sources for them.
- **PDU split counted (D-051 review item):** `S7Block::wire_requests()` reads the PDU the CPU negotiated
  (shared with the driver that planned the block) and counts the split, so the worker's safety net and
  `check` budget the real number of requests. A block planned by another driver instance (the registry
  plans with its own) still counts the planned PDU: the worker's per-call budget is then one request short
  for a block that splits.
- **Multi-item read var:** the builder and parser take several items per request (tested), but the `Driver`
  trait reads one block at a time, so the driver sends one item per request, like Python. Packing scattered
  blocks of one cycle into one request needs a batch-read method on the trait (not part of this change).
- **Error mapping (D-051):** item return codes 0x03, 0x05, 0x06, 0x07, 0x0A and header error 0x8104 are
  `BlockConfig`; other item codes and header errors are `Comm` and keep the connection; a timeout, a
  malformed reply or a PDU reference ahead of the request drops it; a reset or close is `ConnectionLost`.
  A reply with an older PDU reference is skipped (up to 3), like python-snap7.
- **Not ported / differences:** peripheral I/O (PI/PE/PQ/PA) is refused as in Python; USERDATA SZL parsing
  covers the three lists `identity` reads, and a failing SZL read reports `<name>_error` with Rust's text.
  Untested on real CPUs, like the Python driver (D-058).
- **Licence:** no new dependency; `deny.toml` unchanged.

### D-086 The Rust engine as a service: sd_notify by hand, a native Windows service (#57)
- **Linux:** `deploy/opencapd.service` is `opencap.service` with `Type=notify`. The engine sends
  `READY=1` once the config has loaded, the poller has started and the API listens; `RELOADING=1`
  and `READY=1` around a SIGHUP reload; `STOPPING=1` on SIGTERM. It speaks the sd_notify protocol
  itself (one datagram to `$NOTIFY_SOCKET`, path or abstract name, `src/sdnotify.rs`) rather than
  linking libsystemd: no new dependency, and nothing happens outside systemd. Tested against the
  real binary with a socket the test owns (`test_rust_engine_sdnotify.py`), and the unit with
  `systemd-analyze verify`.
- **Windows:** a native service through `windows-service` (MIT OR Apache-2.0), not WinSW:
  `opencap-engine service install|uninstall|run`. Stop and shutdown reach the same stop future
  as SIGTERM, so the shutdown path is the one the acceptance suites exercise. Recovery:
  restart after 5 s, 5 s, 30 s, also on a non-zero exit. `%ProgramData%\opencap` is the working
  directory; logs go to a file there, because a service has no console.
- **Event log:** written with Windows' own `eventcreate.exe`, which registers the source on
  first use (at install) with its message file, in which ids 1–1000 show the text as written;
  uninstall removes the source with `reg delete`. The workspace forbids `unsafe`, so no FFI to
  ReportEventW. Only start, stop and a fatal error are written there; the JSON log has the rest.
- **Not yet:** a reload on Windows (no SIGHUP; stop and start), and the desktop launcher handing
  over to this service (#58 left that to this issue's follow-up).

### D-092 Out-of-process plugin protocol v1 and the Python driver host as built (#49)
`proto/opencap/plugin/v1/driver.proto`, `engine/crates/opencap-plugin`, `src/opencap/plugin_host.py`. Where they go
beyond ADR-0004 §3 / 03 §3.3:
- **Opt-in per device: `plugin: python`** (devices.json or overrides.yaml; `plugins.python` in poller.yaml says how to
  start the host). Expected: the engine picks the host for drivers it lacks. Why: routing stays explicit and
  reviewable, a native port can take over device by device, and the Python engine ignores the key.
- **One host process per channel**, so the host's single executor is the channel executor (D-015), and a crash or
  hang in a PLC library affects one channel only. Cost: one Python process (~40 MB) per such channel.
- **`plan()` stays pure in Rust.** `PluginRegistry::prepare()` asks the host to `Plan` every rate group before the
  engine builds its registry (start, reload, `check`/`read`/`identity`); `PluginDriver::plan()` answers from those
  plans. A device the host cannot plan (bad params, no Python, the host does not start) is a driver-factory error:
  listed, not polled.
- **Added RPCs `Hello` and `Open`**: `Hello` checks the protocol and the served drivers; `Open` creates the device's
  driver instance in the process, and `NOT_OPEN` tells the engine to open it again after a restart. Generations are
  unique across hosts, so a device is never taken as open in a successor process. Connect/Close replies also carry
  `DriverInfo`, since a connect budget can change once connected (PCCC: 60 s before the file directory is cached,
  10 s after).
- **Block payloads are pickles signed with HMAC-SHA256** under the run's token; the host verifies before it
  unpickles and caches verified blocks. Opaque to the engine, and stateless across host restarts. A payload that
  does not verify is `BLOCK_CONFIG` (block disabled until reload), never deserialised.
- **Transport:** Unix socket in a 0700 directory; loopback TCP (Windows, or `transport: tcp`) needs the token, which
  every call carries. Named pipes are not used. The host exits when its stdin closes, so it never outlives the engine.
- **Restart:** a process that exits, or a call that fails in transport, ends its generation; the next start waits
  1 s, 2 s ... 60 s (reset after 60 s alive). Its devices see `ConnectionLost`, go `bad_comm`, and recover by the
  worker's normal reconnect.
- **Not wired yet:** `Browse` has no caller in the Rust trait; `Subscribe` returns `UNSUPPORTED` from the Python host
  (push drivers are served through `Read`, as in the Python engine); `stale_by_read_time` is reported but the Rust
  worker does not use read times (D-045) yet.
- **Overhead target missed:** ~0.6 ms p50 / ~1.1 ms p99 added per read (target < 0.5 ms p99), almost all of it the
  fixed per-call cost of Python grpcio (04 §4.1). Kept for now (small against PLC round trips); #252 tracks the
  target (batched reads per call, a leaner `v2` transport, or the native PCCC port in #48), so #49 stays open.
- **Codegen:** Rust compiles the `.proto` with protox in `build.rs` (no `protoc` on build machines); tonic is pinned
  at 0.14.5 for the workspace's Rust 1.85. Python stubs are committed (grpcio-tools 1.85.4), with a drift test; the
  `plugin` extra needs protobuf >= 7.35.1 and grpcio >= 1.85.4, the stubs' gencode versions.
- **Harness:** `opencap-engine drivers` reports `"plugins": ["python"]`, and `@pytest.mark.drivers(..., plugin="python")`
  lets an engine-agnostic suite run on the Rust engine through the host (Phase 3 does).

### D-088 OPC UA server hardening (#28)
Builds on D-046; the L1 suite (#29, `tests/scada/`) checks it with Eclipse Milo, open62541 and asyncua.
- **Per-server asyncua overrides, no global patch** (`north/opcua_services.py`): a `Server` subclass
  whose binary server hands every connection a processor subclass (it answers BrowseNext; asyncua's
  dispatcher has no branch for it), our `InternalSession` subclass (installed through
  `iserver.create_session`) and our `MonitoredItemService` subclass per subscription. `UaServer.start`
  is asyncua 2.1's with that one change; the `opcua` extra pins `asyncua>=2.1,<2.2` (D-045).
- **Deadband against the last reported value.** asyncua compared each sample with the previous sample,
  so a value ramping by less than the deadband per sample was never reported (found by the L1 suite).
  Now: Part 4 7.22.2 (absolute; percent of the EURange span; arrays element-wise), a status change is
  always reported, a deadband on a non-numeric variable is refused (`BadFilterNotAllowed`; before, it
  raised inside the value copy loop and stalled updates for every client), percent without an
  EURange is `BadDeadbandFilterInvalid`. The decoded filter is duck-typed: asyncua re-creates
  structure classes from the nodeset, so `isinstance(..., ua.DataChangeFilter)` can be false.
- **Writes** are answered per node with `Bad_NotWritable` (`Bad_NodeIdUnknown` for an unknown node)
  instead of a ServiceFault `BadUserAccessDenied`; nothing is written. HistoryUpdate, Call and node
  management stay refused by the permission ruleset.
- **Browse paging:** at most `max_references_per_browse` (default 1000, or fewer if the client asks)
  references per node, the rest through continuation points (16 per session, then
  `BadNoContinuationPoints`), BrowseNext with release. asyncua ignored RequestedMaxReferencesPerNode.
- **Limits:** `max_sessions` (`BadTooManySessions`), `max_subscriptions_per_session`,
  `max_monitored_items` server-wide (`BadTooManyMonitoredItems` per item),
  `min_publishing_interval_ms` (revised up) and `min_sampling_interval_ms` (revised up in the
  result). Sampling is change-driven: values reach the address space when a device cycle ends or
  every `update_ms`, so the sampling interval is reported, not enforced per item; the publishing
  interval bounds the notification rate.
- **Address space:** each device is one AddNodes batch (asyncua's helpers read the parent's type
  definition per folder). `ValueRank`/`ArrayDimensions` come from the address through the driver's own
  pure parser (Modbus, S7, MELSEC: `[n]`, `[r][c]`; brackets mean an element elsewhere, e.g. Logix),
  before the first value; other drivers still switch to ValueRank 1, ArrayDimensions `[0]` at their
  first list value. Scaled tags are `AnalogItemType` with `EURange` (eng_lo..eng_hi, sorted) and
  `EngineeringUnits` (UNECE Rec. 20 code for about 40 common units, UnitId -1 otherwise).
  `Description` is the tag's description (empty, not the name, when there is none).
- **Namespace:** `kepserverex_namespace_index: true` (default) makes start fail if the tag
  namespace would not be ns=2.
- **Security:** `pki_dir` with `own/` (generated server certificate, key 0600), `trusted/`, `issuers/`
  (intermediates for chain building only), `crl/`, `rejected/` (refused client certificates saved as
  `CN [thumbprint].der`), `users/` (X.509 user tokens, exact certificate match). The folders are read
  on every CreateSession, so trusting a client needs no restart. An empty `trusted/` refuses every
  client cleanly (`BadCertificateUntrusted`; the cryptography store cannot be empty). Several users
  through `users: [{username_env, password_env}]`; the single pair still works; a user whose
  variables are unset is skipped with a warning. X.509 user tokens: the session records the token
  type before asyncua calls the user manager, because asyncua passes the channel certificate for
  anonymous tokens too. `advertised_endpoint` binds on `endpoint` and advertises one URL
  (asyncua otherwise echoes the URL each client used); a generated certificate names the advertised
  host, or this computer's name for a wildcard bind.
- **Quality → StatusCode** comes from `core/quality.py` (#30), unchanged here.
- **Not done here:** `maxAge=0` demand reads (`allow_demand_reads`, 03 §3.5) need a rate-limited
  read path into the ChannelWorker; every read is served from the cache (proposed as its own issue).
- **Scale** (`tests/integration/test_opcua_scale.py`, acceptance; this container, 4 vCPU,
  Python 3.12): 100,000 variables in 100 devices build in 9.4 s with garbage collection paused
  (19-22 s with it running) and take 820 MiB (966 MiB process RSS); 20,000 monitored items at 1 s
  are created in 0.8 s. Server CPU, monitored items changing per second: 2,000 → 7 % of a core
  (GC paused) / 19 % (GC on), 5,000 → 34 %, 10,000 → 56 %. At 10,000/s and more the asyncua *client*
  (one Python process) falls behind and its keep-alive times out, so the server's own ceiling was not
  reached with that client. asyncua's deep copy of every DataValue in the monitored-item callback was
  over half of the CPU and is now a shallow copy (the server writes a new DataValue per change).
  A full GC over an address space this size pauses the loop for seconds (hence `no_gc` in the
  test); the Rust server (#50) is the target for larger plants.

### D-089 Project v2, part 1: what moves into `project.json`, and when the layering runs (#37)
- **Split:** #37 ships in two PRs. Part 1 is the v2 layout, the loader, `opencap config migrate` and
  `import-kep --format v2`. Part 2 is the `ProjectStore` protocol, the v2 store (revision counter,
  `.revisions/`) and the v1 compatibility routes.
- **`project.json`** is a `DevicesFile` with `"version": 2` and `revision`. It holds the devices as v1 layering
  leaves them: `overrides.yaml` device, params and tag fields, channel `enabled`, publish settings from devices.json,
  map `defaults`, overrides and map entries, and mapped `serial_ports`. It is written in `devices.json`'s format (one
  tag per line, nulls left out). **Not** baked in: a default topic (it would stop following `mqtt.topic_prefix`) and
  the "unmapped serial line → disabled" rule. Both are finalize steps that the v2 loader applies on every load, as v1
  does. An unmapped line therefore stays `transport: unmapped`, `enabled: true` in the file and is disabled with a
  warning when loaded.
- **`node.yaml`** is `poller.yaml` copied byte for byte, comments included. `NodeConfig` has exactly
  `PollerConfig`'s fields: ADR-0013 puts north agents in the project, but they are MQTT and OPC UA settings in
  `poller.yaml` until ADR-0005's north plug-in model exists. Without `node.yaml` the v2 loader reads `poller.yaml`
  and warns.
- **Naming rules:** a name segment starting with `_` and the other PRJ-13 naming problems are warnings in v1 and
  **errors** in a project v2 (system-tags spec 3.2), so a v1 project that breaks them cannot be migrated until the
  names are fixed (migrate refuses, nothing written). `name` and `title` in `project.json` feed the system tags
  `_ProjectName` (default: the directory name, as in v1) and `_ProjectTitle`.
- **Lost on purpose:** `devices_map.yaml`'s `stub: true` flag has no v2 field. `config migrate` reports the stub
  list once, among the v1 warnings, and the SubDeviceIds go in as given.
- **Safety:** `config migrate` loads the would-be v2 files from a scratch directory first. Every `Device`, channel
  (name, enabled), the excluded list and the node settings must equal the v1 load, or nothing is written. It writes
  `node.yaml`, then `project.json` (atomic). A crash before `project.json` leaves a directory that still loads as v1;
  running migrate again finishes the job. The v1 files are then **moved** to `config/v1-backup/` (or `-2`, `-3`...),
  never deleted, so they stop producing "ignored" warnings.
- **`import-kep --format v2`** runs today's import, with the same stub-append and overrides-template rules, and then
  migrates. Both formats refuse a directory that already has a `project.json`: a re-import into v2 is the three-way
  merge follow-up.
- **Config API on v2, until part 2:** every `ConfigStore` route answers 409, because the v1 files it would edit are
  gone or ignored. `load_disk()` (the reload-pending tracker) loads v2 through the loader, so status, values and
  reload keep working. The revision is then a hash of `project.json` and `node.yaml`.
- **Rust:** its loader reads v1 only. Follow-up #186: load `project.json` + `node.yaml` with the same finalize
  steps, and the shared config fixtures for the `project` and `node` documents.

### D-091 Omron FINS driver, Rust-first (#54)
- **Layout.** `engine/drivers/omron_fins` (`opencap-driver-omron-fins`, feature `driver-omron-fins`, a default). There
  is no Python FINS driver (ADR-0002 §4): `omron_fins` is added to `DriverName` and `KNOWN_DRIVERS`, and the Python
  engine reports it "not implemented yet". Written from docs/protocols/omron-fins.md and accepted against
  `tests/helpers/fins_sim.py`; the address parser passes every `omron_fins/addresses` vector (111).
- **Read-only.** `wire::Command` can only be 0101, 0104 or 0501; every frame is checked again before it is sent, and a
  test feeds every write/control command code of W342 5-1-1 to the guard. The simulator's `write_attempts` stays 0.
- **Planning.** Bits are read as part of their word (word code), so `D100` and `D100.03` are one read; flags (TS, CS,
  TK) are 1-byte elements with the flag code; IR is a 4-byte element. Per area code, items merge when the hole is at most
  `max_gap` (8) elements and the read stays within `min(request_size, 1998)` bytes; timers (below 0x8000) and counters
  (0x8000+) share code 0x89 but never one read. When at least two ranges are single elements, they share a MULTIPLE
  MEMORY AREA READ (0104, up to 167 items): in the integration test, 33 tags cost 5 requests.
- **0104 fallback.** A 0104 refused with 0401/0402 switches the device to 0101 for good (logged once; the block's
  `wire_requests()` then counts one per range). A 0104 refused with any other configuration end code (the simulator
  answers the whole command with the failing item's code, protocol notes §2.2) is re-read range by range in the same
  call, so only the ranges the CPU rejects become `bad_config` (and are not read again); the others keep their values.
- **End codes** as the protocol notes §4 (`code & 0x7F3F`; a relay error word after MRES bit 7 is skipped). A reply
  is matched by SID and command code; any other frame (a late reply, another client) is dropped while waiting, so a
  timeout is a CommError and the socket is kept (no `close_on_timeout`: SIDs make late replies harmless). CPU error
  bits (SRES 7/6) with a normal end code are logged once (`omron_fins.cpu_error`); the data is used.
- **Transports.** UDP binds an ephemeral port by default (`local_port: 9600` for units in static or IP-table mode),
  connects the socket to the unit and needs no handshake: the first read shows whether the CPU answers; DA1 defaults to
  the last octet of the host (KEPServerEX), SA1 to the last octet of the local address. TCP connects and runs the node
  address handshake (node 0 = allocate, or `src_node`); DA1/SA1 are then the nodes the unit reports; FINS/TCP error
  notifications and handshake errors are named (W421 7-4).
- **No BCD dtypes in the config.** KEPServerEX BCD/LBCD become `uint16`/`uint32` with the `D` suffix (Short/Long with
  `D` = signed BCD, MSB as the sign, PTC's `D0D @ Short = -50`). Timer and counter present values decode as BCD when
  `tc_bcd` (default true, the CS/CJ default; the parser refuses `D` on T/C). The parser still accepts the `bcd16`/
  `bcd32` dtype names the vectors use. **Importer:** "Omron FINS Ethernet" devices now map to `omron_fins` (UDP, the
  model family from the KEPServerEX model text, node/request-size properties by key suffix). No FINS export is
  available here, so the property keys are **not verified** and every device is flagged; BCD/LBCD tags are still
  imported disabled, as for every driver (a follow-up can rewrite them to the `D` suffix).
- **Identity** is CPU UNIT DATA READ with data `00`: model and version (plus transport, nodes, model family); a refused
  0501 gives an empty identity and reads go on.
- **Tests.** `tests/integration/test_rust_engine_fins.py` (UDP and TCP): every address form against `sim.value()`, the
  0104 pool, `check -v`, identity, mute, one area refused (only its tags `bad_config`, also inside the 0104), wrong CPU
  mode, replies with another SID, a wrong destination node, split TCP replies, a CPU without 0104; the engine-level case
  (acceptance, Rust only, skipped on the Python engine) power-cycles the simulator and checks demotion and resume.
- **Still to check on hardware:** KEPServerEX's word order for 32-bit values (`first_word_low`), the reply port in
  static/table mode, and whether a real CPU answers a multi-read item error like the simulator.

### D-095 System tags cost what changed, not O(devices²) (#238)
- **Counters:** `opencap.metrics` keeps plain per-device totals beside the Prometheus counters.
  Code counts through `count_request`, `count_failed_read`, `count_overrun`, `count_published`
  and `count_saf_dropped`, never `.inc()` on those metrics (a test scans the source). The system
  tags read the totals. `REGISTRY.get_sample_value` collected the whole registry on every call,
  seven calls per device per step, so a step was O(devices²). That was 77 % of the CPU at 10k
  tags.
- **Not the workers' own counters:** the values stay process-lifetime, like the counters, so
  they survive a reload that builds new workers and stay equal to `/metrics` (a test compares
  them).
- **Steps:** a device event recomputes that device and its channel. It uses fresh entries for
  the notified devices and the cached entries of their siblings. Node and agent tags of the
  `event` class follow at the next tick, within spec §2.1's 1 s bound (spec note under §2.1).
  The tick and config steps still compute every tag. Once every path is registered, a tick
  compares first and splits and writes only what changed. Enabled-tag counts are taken once per
  config object.
- **Values unchanged:** `evaluate()` and the vectors in `tests/conformance/system_tags/` are
  untouched. Tests check that event and tick steps write exactly what `evaluate` gives for the
  whole state.
- **Result** (4-vCPU container, `bench/README.md`): 10k tags at 33–34 % of one core (99 %
  before), 25k keeps up at 89 %, 50k reaches 19.7k tag updates/s against 21.6k without system
  tags.
- **Rust (#56):** it has no system tags yet. When it gets them it should do the same: atomic
  per-device counters, and per-device event updates rather than a node-wide recomputation.

## Sparkplug B (#51)

### D-090 Sparkplug B codec: proto + prost, not srad; what the specification leaves open
Spec: `docs/spec/payload-sparkplug.md`. Code: `engine/north/sparkplug`. Vectors: `tests/conformance/sparkplug/`.
- **srad not used.** `oss-reuse.md` asked #51 to evaluate the `srad` crates first. They are MIT OR Apache-2.0 but
  pre-1.0, with breaking releases from 0.4 to 0.7 in eight months and about 5k downloads in total. `srad-types` also
  ships prost code generated from the EPL-2.0 `sparkplug_b.proto`, comments included, under MIT/Apache without an
  EPL notice. srad is also a framework that owns the MQTT session, which would bypass the outbox (ADR-0011) and the
  NorthPlugin contract. Instead the proto is vendored unmodified (Tahu v1.0.19, `proto/third_party/`, listed in
  `NOTICE`) and compiled at build time by prost-build and protox. protox is a pure-Rust compiler, so no system
  `protoc` is needed and no generated code is committed.
- **Negative Int8/Int16/Int32:** stored as value mod 2^width in `int_value`. The spec gives `uint32` and no rule.
  Tahu Java sign-extends to 32 bits, while Tahu Python adds 2^width. The Java decoder casts (`(short) getIntValue()`),
  so it reads either form; the Rust decoder accepts both.
- **UInt32 in `int_value`,** the spec's field type. Tahu Java writes `long_value`, and its decoder and ours accept both.
- **Scaled tags are Double**, because the value is always a float. Arrays use the spec's packed little-endian bytes.
  BooleanArray puts the first value in the MSB (the spec's example) with zero padding bits.
- **Quality (ADR-0006):** a `Quality` Int32 property (192, 0x18, 0x04, 0x00, 0x44). `bad_config` and `bad_decode`
  are `is_null` even with a last value; `bad_comm` and `stale` keep it. #30's shared module will replace
  `quality.rs`.
- **Names and aliases.** A tag's dots become `/` in the metric name, because dots are the group path, as in
  KEPServerEX. Aliases are unique per edge node and handed out from 1 in birth order: `bdSeq`,
  `Node Control/Rebirth`, then each device's tags in config order. `bdSeq` carries an alias in NBIRTH, because every
  birth metric needs one (tck-id-payloads-alias-birth-requirement); it has none in NDEATH.
- **Properties `engUnit`/`engLow`/`engHigh`**: these are the names Ignition's MQTT Engine maps; *verify* at L2.
- **Commands:** only `Node Control/Rebirth` = true in an NCMD is executed, by name or by its alias. Everything else
  in an NCMD, and every DCMD metric, is rejected with a reason (ADR-0008).
- **STATE:** only the 3.0 JSON form. Plain-text `ONLINE`/`OFFLINE` from Sparkplug 2.x hosts is not supported.
- **Vectors from an independent reference.** No Python engine implements Sparkplug, so the vectors come from a
  second implementation of the spec page: `tests/helpers/sparkplug_ref.py`, on Google's protobuf runtime (Python
  `protobuf`, BSD-3-Clause, `dev` extra, test-only). It loads the schema from `sparkplug_b.desc`, which protox
  compiles without source info so line endings and comments don't matter, and which a Rust test keeps identical to
  the build. prost and Google's runtime produce identical bytes for every case. Two mutations confirm the replay
  test catches regressions: Tahu Java's sign extension for Int16, and LSB-first BooleanArray bits.
- **Licence gate:** `scripts/check_licenses.py` learned the `3-Clause BSD License` spelling of protobuf's metadata.
- **Quality from the shared table.** `quality.rs` follows `tests/conformance/quality/map.json`, and `tests/vectors.rs`
  checks it. A stale tag that was never read has Quality 0x00, not 0x44. The Python reference calls
  `opencap.core.quality.to_sparkplug`.
- **The edge node (spec §8).**
  - It has its own MQTT connection, because Sparkplug needs its own Will (NDEATH with a new bdSeq on every CONNECT)
    and its own subscriptions. The broker settings come from `mqtt`, through the new shared
    `opencap_north::mqtt::client_options`.
  - A STATE `online: false` ends the session (NDEATH, disconnect, a new CONNECT after 2 s), as the spec requires for
    a primary host that lost this server.
  - Data held while the session has no births goes to the node's own outbox as historical DDATA. It is replayed
    after the next births, with new seq numbers. That includes data read before the host was first online, because
    it is history the host has not seen.
  - The outbox rows are deleted once handed to the client, because DDATA is QoS 0 by the spec.
  - The runtime restarts the node when the `sparkplug` or `mqtt` settings or the device set change, so the births
    always list every metric.
- **Known limits.**
  - `StoreAndForward::put` sets the global `saf_queue` gauge, so it now also counts the Sparkplug outbox. Per-agent
    labels belong to #142.
  - The TCK has no headless runner; the tck-ids the integration test covers are listed in spec §8.5.


### D-093 Readiness, about and support information in the Rust engine (#194)
The Rust half of D-075: `/health/ready`, `/health/live`, `GET /api/v1/about` (open), `GET /api/v1/support` (viewer),
`initial_scan_complete` / `initial_scan_ms` in `/health`, and `opencap-engine info [--json]`. Same rules as D-075 (ready =
north side started and every enabled, polled device has finished one poll cycle or is demoted; sticky; latched from the
worker's `on_cycle` hook, as in Python). Where the Rust answers differ on purpose:
- **`about`** is identical to Python's except `engine: "rust"` (dual-engine test); `config_schema_version` is
  `opencap_core::config::SCHEMA_VERSION`, kept equal to Python's `SCHEMA_VERSION` by that test.
- **`support`/`info`**: `toolchain` is `{"rust": <rustc version at build time>}`; `drivers` lists the compiled-in drivers
  with `library: null` ("built in"; there is no separate protocol library to version); `north_interfaces` lists what
  this engine runs (`mqtt`, `api`), so `opcua_server` is absent even when enabled in the config until the Rust OPC UA
  server exists (#46); `os` uses Python's `platform.system()` names (Linux, Windows, Darwin) and `arch` Rust's.
- **`config_revision`** is computed exactly as Python's `ConfigStore.revision()` (`opencap_core::config::config_revision`,
  SHA-256 via `ring`, already in the tree); a unit test pins it to the Python value for the same directory.

### D-096 Serial follow-ups from #62 (#68)
- **Non-blocking serial writes.** `SerialTransport` hands the tty what it takes now. The rest is queued and
  written by the event loop's writer callback when the port becomes writable; it never sleeps on the loop. If the
  queue does not empty within `write_stall_s` (1 s), the line is lost ("output buffer stays full"), as before. The
  non-POSIX path (pyserial without a file descriptor) is unchanged.
- **Late DF1 ACK/NAK.** At the start of each transaction, the link decodes whatever the line delivered since the
  last one and drops stale DLE ACK/NAK symbols (`link_stats.stale_dropped`): they belong to an older frame.
  Late frames and ENQs are **not** dropped. DF1 requires the receiver to ACK every good frame, or the PLC
  retransmits it, so the loop still ACKs a late reply and counts it as unmatched or duplicate. The issue asked to
  clear everything; dropping only the symbols fixes the bug without leaving frames unacknowledged.
- **DF1 ACK timeout.** `ack_timeout_ms` now defaults to **auto**: `timeout_ms / (enq_retries + 1)`, at most
  1000 ms (with `timeout_ms: 1000`, 250 ms). The old fixed 1000 ms used the whole attempt, so a lost frame
  failed with "ENQs 0". An explicit value that leaves no room for the ENQ retries is a load-time warning. It is
  not clamped, so a slow line can keep a long ACK wait on purpose.
- **One setting per line.** Enabled devices that share a port or gateway (same `Endpoint.key`) must agree on the
  driver, `baudrate`, `bytesize`, `parity`, `stopbits` and, for `ab_df1`, `error_check`. A mismatch is a load-time
  config error (`_serial.check_shared_lines`). Before, the second device's connect failed at run time (DF1) or
  silently used the first device's settings (RTU).
- **Multi-drop RTU.** With `close_on_timeout` unset, a timeout on a line that several units share no longer
  closes the line for every unit. pymodbus 3.16 clears its receive buffer before each request, skips a reply
  whose unit id or function code differs from the request's, and waits out a cancelled request's late reply before
  it reuses that unit and function code. A unit alone on its line, or an explicit `close_on_timeout: true`,
  closes as before (D-036).
- **Container.** The default image includes the `serial` extra (pyserial, BSD-3-Clause, already an allowed
  dependency). `docs/deployment.md` shows `--device` and `--group-add` for local ports.
- **Vectors.** Four format-1 areas, `ab_df1/frame`, `receive`, `request` and `values`
  (`scripts/gen_conformance_df1.py`), take the directed cases of `tests/unit/test_df1_frame.py` plus seeded
  mixes. Two mutants (DLE not stuffed, BCC as a plain sum) prove the frame vectors catch encoding bugs. The Rust
  port (#53) consumes them.
- **Rust:** the Rust Modbus RTU driver (#149, D-070) should get the same shared-line check and the
  multi-drop timeout rule. That belongs in its loader and driver, not in this PR.

### D-100 System tags in Rust, part 1: the pure evaluator and the health fields (#56)
- `opencap_core::system_tags` is the Rust *state -> system tags* function of `docs/spec/system-tags.md`,
  split by level (`node_tags`, `north_tags`, `channel_tags`, `device_tags`) so the runtime task can
  recompute one device and its channel on a device event and leave the rest to the once-a-second tick
  (D-095). The state is a typed struct (serde) in the shape of `tests/conformance/system_tags/README.md`;
  `TICK_TAGS` is the `tick` class and a test compares it with the catalogue.
- `DeviceHealth` gains `error_since` (set by the first failed cycle of a run, cleared by a good one);
  `record_failure` now takes the UTC time. `DeviceStatus` gains `consecutive_failures`, `error_since`
  and `last_connect_failed` (set by each real connect attempt; a connect skipped for backoff does not
  count). `_Error` is `consecutive_failures > 0` (spec section 9).
- All `snapshot` and `device_sequence` vectors pass through `crates/opencap-conformance/tests/system_tags.rs`.
  The tag store task, the counters, the payload flag and the API follow in part 2.

### D-101 System tags in Rust, part 2: counters, task, store, API (#56)
- **Counters (D-095).** `opencap_core::metrics::DeviceCounts` holds one device's series of `poll_requests_total`,
  `poll_failed_reads_total` (new) and `poll_overrun_total`, resolved once; each series is itself an atomic, so a
  system-tag recompute reads `get()` on a few atomics and never gathers the registry. The worker holds its
  device's `Arc<DeviceCounts>`. Byte counters (`_RxBytes`, `_TxBytes`) stay absent until a driver counts bytes (#130).
- **Channel in-flight.** The channel's wire lock hands out a guard that counts requests on the wire
  (`_PendingReads`) and the high-water mark (`_MaxPendingReads`).
- **Task.** `systags.rs` is the only writer of the virtual devices (`_System`, `Plant A._Statistics`,
  `Plant A.PLC1._System`, ...: the folder is the device id, the tag the last path segment). A device cycle marks the
  device; marks arriving within 50 ms are computed once and recompute that device's folders and its channel's, nothing
  else. A tick at each UTC second recomputes node, north-agent and channel tags and the devices in error (their
  `_SecondsInError` counts). Static state (names, settings, tag counts, revision) is built once per config load.
  A tag is written only when its value changed; quality is always `good`, `source_ts` the computation time.
- **Placeholders.** A `datetime` with no value is a good tag whose value is null. The Rust engine has no OPC UA
  server (#46), so its `opcua_server` north folder, when configured, reports `_Running` false with the reason.
  The Sparkplug node has no folder yet (its link state is not exposed); the payload flag `include_system_tags`
  follows in the next PR.
- **API.** `GET /api/v1/system/tags[?prefix=]` (viewer) and `GET /devices/{id}/values?include_system=true`.
  `api/openapi.json` is not changed: the contract file belongs to the Python-side issue #127 and the API parity
  work (#140) adds the path there.

### D-103 `publish.include_system_tags` in the Rust engine (#56)
- `PublishCfg.include_system_tags` (default false; devices.json `publish`, and the map and overrides `publish` blocks).
  Off: the payload is byte-identical to before (the golden tests). On: the device's `_System.*` then `_Statistics.*`
  tags follow the I/O tags inside `Data`, in catalogue order (`DEVICE_SYSTEM_ORDER`, compared with the catalogue by a
  test), keyed by their device-relative path; the datetime placeholder is `null`. They never reach `BadTags`,
  `DataValid` or `DateTime`, and the on_change loop wakes only on the device's own tags, so they never cause a publish
  on their own (a heartbeat or interval publish carries the current values).
- The field is left out of a serialized `PublishCfg` while it is false, so the Rust dump of every existing fixture still
  equals Python's (`compare.py` runs in CI). The shared `schema/*.json` files and the config conformance fixtures are
  generated from, and checked against, the frozen Python models, which reject the new key. They are left unchanged until Python is deleted; the Rust model is the
  source of truth for this field.

### D-104 The Rust engine loads a project v2 (#186)
- `load_config` reads a project v2 when `project.json` exists, else the v1 layout, as the Python loader does.
  `ProjectV2` and `NodeConfig` (= `PollerConfig`, read from `node.yaml`, or from `poller.yaml` with a warning) are
  checked by the shared fixtures `valid/project_basic`, `valid/node_basic` and four `invalid/project_*`/`node_*`
  fixtures, which both engines pass (`compare.py` agrees on all 59).
- The v2 path applies only the finalize steps: names starting with `_` and the naming rules are errors; an unmapped
  serial line is disabled with the Python warning; unset topics get the default topic of `node.yaml`'s
  `mqtt.topic_prefix`; SubDeviceId and duplicate warnings have the Python texts (checked against the Python loader on
  the same directory). v1 files beside the project give the "ignored" warnings.
- `config_revision` of a project covers `project.json` and `node.yaml` (as the Python store does), so `/support`,
  the system tag `_ProjectRevision` and the ETag follow edits to those files.
- **Not done here.** The serial *endpoint* check (host, port, transport values of each serial device) is not part of
  the Rust loader in v1 either; it runs when the driver is built. `compare.py` and an acceptance scenario on a migrated
  directory need Python test edits, which ADR-0018 rules out; the loader tests in `tests/project_v2.rs` replace them.

### D-102 Rust simulator driver (#124)
- `engine/drivers/simulator` (`opencap-driver-simulator`, feature `driver-simulator`) follows `docs/driver_params.md`
  ("simulator") and D-071. It runs every vector of `tests/conformance/simulator/vectors.json` (84 valid, 41 invalid;
  invalid addresses must fail with the Python message's reason). The vectors hold doubles to the last digit, so the
  crate's tests parse them with serde_json's `float_roundtrip` (a dev-dependency only; the engine's parsing is unchanged).
- Integer literals stay exact (`i128`) so RAMP uses integer arithmetic exactly when low, high and step are integer
  literals (D-066). `COUNTER` counts good reads per tag; a failed read (`fail_every_n_reads`, latency at or above the
  timeout) does not count. The clock is injectable (`SimulatorDriver::with_clock`); `latency_ms` sleeps with tokio's
  timer, so tests run it on a paused clock.
- The issue's last criterion (`tests/integration/test_simulator_poller.py` switched to the Rust binary) is not done
  here: ADR-0018 forbids touching Python tests. The Rust behaviour is covered by `tests/driver.rs` and the vectors.

### D-120 DF1 serial is native Rust on opencap-serial; libplctag has no DF1 (#53)
Status: accepted (ADR-0018 OSS-first rule, step d). PCCC address parsing, planning and decoding are shared
Rust code, checked by the existing vectors.

- **Evaluated:** libplctag 2.7.2 (C, MPL-2.0 OR LGPL-2+), by reading its source. Its Allen-Bradley protocols
  (`src/libplctag/protocols/ab`: `eip_cip`, `eip_lgx_pccc`, `eip_plc5_pccc`, `eip_slc_pccc` and the DH+ variants) are
  EtherNet/IP only. `grep -ri df1` over the vendored tree finds one comment in the `ab_server` simulator and no
  DF1 link layer (no DLE framing, no BCC/CRC, no ACK/NAK/ENQ). Serial port code exists only in its platform layer,
  used by its Modbus RTU support. No other open-source DF1 library was evaluated: none is known to us with a
  full-duplex link layer and a licence that passes ADR-0007.
- **Decision:** write DF1 natively. It is small (framing, receiver, one transaction loop, about 700 lines) and
  sits on `opencap-serial` (tcp serial gateway and local port, shared lines).
- **Shape:** `drivers/ab_pccc` is the shared PCCC library (address parser, planner, decoder, STS tables), ported
  from `ab_pccc.py` and run against `tests/conformance/ab_pccc` (plan 110 vectors, decode 50). The EtherNet/IP
  PCCC driver (libplctag, task 1b) will reuse it. `drivers/ab_df1` is the DF1 driver, run against the four
  `ab_df1` vector areas (frame, receive, request, values), plus an in-process fake SLC on a TCP socket for the
  driver (every file type, NAK, lost ACK, bad reply check, stale and duplicate replies, silence,
  `close_on_timeout`, a 300-round soak).
- **Read-only (ADR-0008):** `Df1Link::transact` refuses every command except `(0x0F,0xA2)`, `(0x0F,0xA1)` and
  `(0x06,0x03)` before it reaches the wire; a test sends the write functions 0xAA, 0xAB, 0x67 and expects a
  refusal with zero frames sent.
- **Not in this port:** `rfc2217` transport and `local_echo` (Python supports `rfc2217` for DF1; the Rust serial
  crate has no RFC 2217 client), half-duplex, and the load-time shared-line `error_check` check (the driver
  refuses at connect instead, as Python does).

### D-097 Rust is the only engine (ADR-0018)
- The owner's order of 2026-11-27: Rust only, no new Python, OSS drivers first (C/C++ through FFI allowed),
  delete Python when v0.1 is done. Plan: `docs/plan/v0.1-rust.md`.
- ADR-0008 stays: FFI wrappers expose reads only, with a CI check that no write function is bound.

### D-121 SLC/MicroLogix/PLC-5 over EtherNet/IP: libplctag through FFI (#48)
Status: accepted (ADR-0018 order: Rust crate, then C/C++ through FFI, then native). Driver name `ab_pccc`.

- **Rust crates searched** (crates.io, `cargo search` and `cargo info`, 2026-11-27): `ciplink` 0.3.7 (MIT; SLC 500 /
  MicroLogix PCCC and Logix; the only Rust crate found with PCCC data files), `rust-ethernet-ip` 1.2.1 and
  `ethernetip-logix` 0.1.1 (described as Logix tag clients), `rseip` 0.3.1 (generic CIP client), `ethernetip-core`
  (encapsulation primitives). No Rust DF1 crate exists (see D-120).
- **ciplink: rejected on maturity, not benchmarked.** First published October 2026, 122 downloads, one maintainer,
  blocking I/O on std threads, a public write API in the same crate, and a dependency tree with rustls, ring, chacha20
  and serialport that the engine does not otherwise need. It does not meet "widely used and tested". The other
  crates are described as Logix or generic CIP clients; they were not examined for PCCC support.
- **libplctag 2.7.2 chosen** (C, MPL-2.0 OR LGPL-2+, used under MPL-2.0, code unmodified (four comment lines edited, see `engine/vendor/libplctag/VENDORED.md`), linked statically; 15 years of
  field use; covers PCCC for SLC 500, MicroLogix and PLC-5 over EtherNet/IP). Vendored in `engine/vendor/libplctag`
  and compiled by `cargo build` through the `cc` crate (`crates/opencap-plctag-sys/build.rs`): no system package,
  the Windows platform files are selected by target. `omron_device_tag.c` and `handle_system.c` are not built (they
  are not in upstream's CMake source lists). Dependency on a hand-written FFI allow-list instead of bindgen: 17
  declarations, auditable, and no libclang in CI or on Windows.
- **Read-only (ADR-0008).** `opencap-plctag-sys` declares only read functions (no `plc_tag_write`, no
  `plc_tag_set_*` except the debug level). `tests/read_only.rs` fails if the crate declares a function outside the
  allow-list, or if any engine source (`opencap-plctag-sys/src`, `drivers/*/src`) mentions `plc_tag_write`,
  `plc_tag_set_*`, `plc_tag_lock` or `plc_tag_abort`. libplctag's own write code is compiled in but unreachable from
  Rust. The safe wrapper (`safe::Tag`) can only create, read and drop.
- **Tests, against libplctag's own simulator.** `crates/opencap-ab-server` builds `ab_server` (SLC 500 mode) from the
  vendored sources with `cargo build`; `tests/pccc_eip.rs` starts it and reads N (int16, uint16 view), F (float32,
  float64 view), L and B (bits) values, a missing file (`PLCTAG_ERR_REMOTE_ERR` -> BlockConfig), a gateway that
  disappears (comm timeout, never a wrong value), a refused connect, a restart with reconnect, and a 300-round soak.
  The simulator starts zeroed and knows only B3, N7, F8, ST18 and L19; the test seeds it with libplctag write calls
  declared in that test only. Timer, counter, string and I/O files are covered by the shared `ab_pccc` vectors and by
  the DF1 fake PLC, not by this simulator.
- **Linking detail.** The simulator has its own `mem_*`, `mutex_*`, `socket_*` and `thread_*` helpers with the same
  names as libplctag's platform layer; the simulator's are renamed (`absim_` prefix) at compile time so the test
  can link both.
- **Not done:** the `file_check` processor file directory (the parameter is accepted, as in the vectors, and
  ignored: libplctag does not expose the directory; the PLC rejects a missing file itself) and `identity`.

### D-106 Config and API events in the Rust engine (#222, the Rust half of D-079)
- **`api.request_refused`.** The API guard logs each 401, 403 and 413 it answers before a handler runs, with the Python
  fields (`method`, `path`, `status`, `who`, `client`, `via`): WARNING for 401 and 403, INFO for 413; `who` is the token
  name, `anonymous` in open mode, `unknown` without a valid token; `client` is the peer address (`unknown` when the
  transport gives none); `via` is `ui` when the request carries `X-Opencap-Client: ui`, else `api`. At most one line per
  client address and status each second; the next line carries `suppressed`. Never the token, query string or body.
- **`api.bind_failed`.** Every way the API cannot start (token settings, open mode on a non-loopback bind, a port out of
  range, `in_use`, `permission_denied`, `address_unavailable`, `bad_address`, `io`) logs one ERROR line with `bind`, `port`,
  `reason`, `error`, and `run` exits with status 1 before the poller starts. The legacy `api_started` name stays (#134)
  and gains `open_mode` and `tokens`; its `port` is the bound port.
- **Correlation.** `config_reloaded` carries `revision`, and `who` and `via` when `POST /reload` caused it;
  `poller_started` carries `engine`, `instance` and `revision`.
- **Still to come:** `config.write_failed` and `config.change_rejected` come with the Rust config API (#140).
- Tests: `crates/opencap-api/tests/refusal_events.rs` (fields, levels, no secret, the limiter on an injected clock, bind
  reasons), `events.rs` unit tests, and `run_exits_1_when_the_api_cannot_start` in the engine.

### D-105 Device time zone and the last of #112 in the Rust engine (DEV-13)
- Of #112, the naming rules (PRJ-13, with the v2 errors from D-104), the reserved device names and the
  `payload.timezone` check (LOG-21, shared `zones.json`) were already in the Rust models. What was missing is DEV-13:
  `params.device_timezone` is validated when the device is loaded (an IANA name or a fixed offset `+05:30`, `-0800`,
  `+02`, at most 14:00; the error names the key) and `opencap_core::device_time::DeviceZone::local_to_utc` turns a device's
  local time into the UTC `source_ts`. No driver calls it yet (ADR-0006: timestamps stay UTC).
- **DST rule.** A local time in the gap of a spring-forward does not exist: it is read with the offset in force before the
  jump (02:30 in New York on 2026-03-08 is 07:30Z). A time in the overlap of a fall-back happens twice: the first
  occurrence (the DST one) is taken and the helper reports `Fold::Ambiguous`. 30-minute jumps (Lord Howe) follow the same rule.
- The 30 vectors are in `tests/conformance/timezones/device_time/convert.json` (derived by hand, not from the code) and run
  by `opencap-conformance`. Python does not implement `device_timezone` (frozen), so there is no shared invalid fixture:
  the Python models would accept the key as any `params` value. The API 422 rule, the percent-encoding round trip and
  `import-kep` reporting are Python code and are not ported.

### D-110 Rust-only container image and release workflow (#273, v0.1 package 6)
- **Image.** The `Dockerfile` builds `opencap-engine` (`cargo build --release --locked`, all driver features unless
  `--build-arg FEATURES=...` says otherwise) and runs it on `debian:bookworm-slim` with `ca-certificates` (rustls reads the
  system store), as uid 10001, `ENTRYPOINT ["opencap-engine"]`, `CMD ["run", "--config", "/opencap/config"]`, so
  `docker run ... opencap check` still works. The engine has no libudev or OpenSSL dependency. Neither base tag is pinned by
  digest yet (no registry access from the change that wrote it); pinning is a PR of its own with the release dry run as its check.
- **HEALTHCHECK.** `opencap-engine healthcheck` does one HTTP/1.0 GET of `$OPENCAP_HEALTH_URL` (default
  `http://127.0.0.1:8080/health/live`) with 4 s timeouts and exits 0 only for a 200; no curl or Python in the image.
- **Release.** The version is `[workspace.package] version` of `engine/Cargo.toml` and the tag must be `v<version>`; SemVer
  suffixes (`-rc.1`) make a pre-release. The gate is `rust-engine.yml` (now also `workflow_call`), not the Python CI. The wheel,
  the sdist and the PyPI job are gone; new `binaries` jobs attach `opencap-engine-<v>-linux-x86_64.tar.gz` and
  `…-windows-x86_64.zip` (binary, licence, notice, example config) with provenance attestations. The desktop installers and
  the SBOMs are unchanged.
- **Kept for now.** The CI job `wheel and container image` keeps its name and its wheel steps (the Python package is still in
  the tree and branch protection may require the name); only its container steps changed. Both go with the Python deletion
  (v0.1 plan, "Deleting Python"). `import-kep` (the KEPServerEX importer) is Python-only and not in the image.

### D-123 OPC UA server: async-opcua, read-only, KEPServerEX-style address space (#50)
Status: accepted (ADR-0018 order: Rust crate first). Crate `north/opcua` (`opencap-north-opcua`), plugin kind `opcua`.

- **Rust crates searched** (crates.io): `async-opcua` 0.19.0 (MPL-2.0; first published January 2025, 362k downloads, 133k
  in the last 90 days, last release July 2026; the successor of `opcua`/locka99) and the older `opcua` 0.12. async-opcua
  has the server, the client, all seven security policies the config names, user/password, X.509 user tokens, a
  certificate store with trusted/rejected folders and subscriptions. It is usable, so the C library `open62541` was not
  evaluated (ADR-0018 uses C only when no usable Rust crate exists). Dependencies: no licence outside the ADR-0007 allow-list.
- **Benchmark gate** (`north/opcua/tests/bench.rs`, `#[ignore]`d, release build, Linux): 250 devices x 1000 tags =
  250k variables in groups: the server is listening 0.9 s after start; RSS +457 MB, **1.87 KB per variable** (the gate in
  `04-scale-reliability.md` §4.1 is 0.6-2 KB, 150-500 MB: inside it, at the upper end); a change of all 250k tags in the
  store takes 27 ms to write and the address space follows within one `update_ms` tick with +21 MB. Not measured: the CPU of
  250k monitored items sampled at 1 s (needs a subscribing client at that scale), so the "~1 core" line stays open.
- **Address space** as in Python: `Objects/<channel>/<device>/<group>/.../<tag>`, `ns=2;s=<channel>.<device>.<group>.<tag>`
  (the tag namespace is registered first after the server's own, so it is ns=2). A tag name's dots are its group path; a
  name that is both a tag and a group is skipped with a warning. DataType follows the tag dtype (Double when scaled),
  StatusCode follows ADR-0006 (`values::status_code`), SourceTimestamp is the store's `source_ts`. Values are copied from
  the change bus, batched per `update_ms` (default 250), and on `Lagged` resynchronised from snapshots.
- **Read-only (ADR-0008), tested with the async-opcua client:** every variable has `AccessLevel`/`UserAccessLevel` =
  CurrentRead; `Write` returns a bad status and the value is unchanged; `AddNodes`, `DeleteNodes`, `Call` and
  `HistoryUpdate` are refused (and the node survives). No write callback is registered.
- **Security:** policies from `security_policies`, one endpoint each; user tokens from `username_env/password_env/users`
  (variable names, values from the environment; a missing variable fails the start); anonymous only when `anonymous`.
  **Fail closed:** `trust_client_certs(false)`, so a client certificate is accepted only from `trusted/`; a refused one is
  saved in `rejected/` (the operator moves the file to trust it). Tested: untrusted certificate refused, `rejected/`
  filled, trusted certificate with a wrong password refused, with the right password accepted. `rejected/` is capped at
  100 files (oldest removed every 30 s, `pki::prune_rejected`) so an anonymous client cannot fill the disk (#248).
- **Runtime:** `opcua_server.enabled` starts the plugin from `Runtime::start` and restarts it on a reload that changes the
  config or the devices (a restart, not a live address-space edit: clients reconnect).
- **Not in this PR (follow-ups):** X.509 user tokens (`x509_users`, `<pki_dir>/users/`), the `_System` folder per device,
  array tags and `EURange`/`EngineeringUnits` on scaled tags, `advertised_endpoint` host rewriting, the
  `allow_insecure_remote` check, session and monitored-item counters as metrics, `BrowseNext` limit
  (`max_references_per_browse`), and the OPC UA **client** driver (#46).
### D-108 IoT Gateway JSON in the Rust engine (#170, the Rust half of D-072)
- `opencap_north::payload_iotgw::build_iotgw` writes the standard template byte for byte as Python does; the shared
  vectors `tests/conformance/payload/iotgw/` pass in `opencap-conformance` (`payload_iotgw`). The MQTT plugin picks the
  body by `publish.format` per device; topic, schedule, retain flag, the outbox and the status message do not depend
  on it, and `payload.timezone` and `bad_tags_field` do not apply. `PublishCfg.format` was already in the Rust model.
- `publisher::tests::iotgw_format_publishes_the_standard_template` checks the route end to end with a fake sink.

### D-122 Logix: libplctag against the native client; native stays, no same-simulator comparison possible (task 2)
Status: accepted (ADR-0018: an existing native driver is replaced only if the OSS one is clearly better in a test).

- **What was run.** libplctag 2.7.2 (the read-only FFI of D-121) and the native `ab_logix` client, both pointed at
  libplctag's `ab_server` in ControlLogix mode (`--plc=ControlLogix --path=1,0`, two arrays, `DINT[100]` and
  `REAL[100]`, seeded with write calls in the test).
- **The native client cannot talk to `ab_server`.** `AbLogixDriver::connect` failed with `encapsulation status
  0x0001` (invalid command). The native client opens with an EtherNet/IP ListIdentity, then uploads the Symbol Object
  tag list and the UDT templates to resolve tag names and types. `ab_server` implements neither (a search of
  `src/tools/ab_server` finds no ListIdentity command and no Symbol Object service); it exists to serve libplctag,
  which names tags directly. The native driver has no Rust simulator (its `tests/` hold read-only checks of the service builders), and
  its behaviour is checked by the Python CIP simulator (`tests/helpers/cip_sim.py`), which is a library with no
  command-line entry point and may not be extended. So correctness, latency and CPU cannot be compared on one
  simulator without forking `ab_server` or changing the native client, and neither is proportionate.
- **What was measured (libplctag only, release build, Linux, loopback, `ab_server`).** 2 arrays x 20 elements
  (20 DINT and 20 REAL) read per round, 1000 rounds: all 40 values equal the seeded data; 0.20 ms mean and median
  per round (p99 0.29 ms); 0.22 s CPU for the 1000 rounds. These are loopback numbers against a simulator with no
  PLC scan time; they say nothing about a real controller. No native figures exist to compare them with.
- **Decision.** Keep the native `ab_logix` driver. It meets the engine's own acceptance suites, has the tag list
  cache and Multiple Service Packet packing, and is the only one of the two that the Python CIP simulator and the
  shared Logix vectors cover. libplctag is not clearly better in any test that could be run, so it is not swapped
  in. Revisit with a Logix simulator that both clients can use, or a real controller (v0.1 package 7).
- The libplctag FFI stays available for Logix (the allow-list and the `Tag` wrapper are protocol-independent).

### D-109 The web UI and the runtime half of `/api/v1` in the Rust engine (#140, first slice)
- **The UI.** `engine/ui/` is a copy of the Python engine's UI bundle (ADR-0010), compiled into the binary
  (`include_bytes!`, one list in `opencap-api/src/ui.rs`; a test fails when a file in `engine/ui/` is not listed). It is
  served at `/ui/…` with the Python security headers (CSP without inline script, `nosniff`, `DENY`), `/` and `/ui` redirect
  with 307, and it is open like in Python. After Python is deleted `engine/ui/` is the only copy.
- **Runtime routes.** `/api/v1/auth-info` (open), `whoami`, `status`, `project/pending`, `reload`, and for a device
  `…/status`, `…/values`, `POST …/read-once`, next to the legacy paths (same handlers). `whoami` says `config_writable:
  false` with the reason; `pending_reload` compares the revision of the files on disk with the one the running config was
  read from.
- **Not yet.** The rest of the contract answers 501 `…not implemented in the Rust engine yet (#140)`, so a client cannot
  mistake it for a missing resource: the configuration reads (`channels`, `devices`, `tags`, `map`, `overrides`,
  `project…`, `audit`, `drivers`), `plan`, `identity`, the writes and the WebSocket (#164). They follow in their own PRs.

### D-107 One log line format in the Rust engine (#133, LOG-R3, LOG-R6, LOG-R7)
- **Format.** `timestamp` (UTC, microseconds, `Z`), `level` (`debug`, `info`, `warning`, `error`), `event` (was `message`),
  `instance` (`poller.yaml`), then the event's fields; no `target`. This is plan 15's open question 4: the Rust engine
  changes, Python stays as it is, and the `jq` filters in `docs/deployment.md` match both. Event names are unchanged.
- **Reason codes.** `opencap_core::reasons`: the closed lists of LOG-R6 (device communication, config writes, outbox) plus
  `unsupported` (driver not built or not implemented) and `internal` (a bug, not a device fault) in the device list. A
  warning or error that names no `reason` gets the default of its event (a table, then the words of its `error` text,
  else `internal`), so driver crates need no edits; free text written under `reason` moves to `detail`. A device's
  `last_reason` is the code of `last_error`. The class and text -> code mapping, the simulator's faults included
  (`fail_connect` is `refused`; `fail_every_n_reads` and a latency at or above the timeout are `timeout`), is pinned by
  `tests/conformance/reasons/classify.json`. Python has no reason codes and is frozen, so it is not run there.
- **Flood control.** Warnings and errors with the same event, device and reason are written the first time; the next line
  after 60 s carries `suppressed=N` (the repeats since). A burst of 1000 gives one line, then one more a minute later.
  Nothing is written when a burst stops: the count is reported by the next occurrence, as `api.request_refused` does.
  State-change warnings (`mqtt_disconnected`, `device.offline`, `device.demoted`, `device.resumed`, `mqtt_connected`,
  `sparkplug.session_lost`) and everything at `info` or below are never suppressed. `saf_dropped_oldest` lost its own
  once-a-minute limiter: it logs each trim and the processor does the rest (its `dropped` is now per trim).

### D-124 OPC UA client driver: async-opcua, polled Read, read-only (#46)
Status: accepted (ADR-0018 order: Rust crate first). Crate `drivers/opcua_client`, driver `opcua_client`.

- **Library:** `async-opcua` 0.19 (the client half, the same crate as the server in D-123; MPL-2.0, 362k downloads).
  No Rust alternative with the same maturity was found; the C library open62541 was not needed.
- **Polled, not subscribed.** One `Read` request per block of up to `max_items` (default 100) distinct nodes, driven by the
  worker's scan period, so staleness, the store and the publishers behave as for every other driver. The Python driver
  subscribes (monitored items, D-045). Subscriptions are a follow-up: they matter for servers with hundreds of
  rarely-changing nodes, not for the PLC polling this driver is first used for.
- **Addresses:** async-opcua's NodeId grammar (`ns=2;s=Name`, `i=2258`, `ns=4;g=<guid>`); two tags on one node share one
  request item. `nsu=` URIs and base64 `b=` identifiers of the Python parser are not supported yet; such a tag goes to
  `invalid` (bad_config) with the reason.
- **Quality** as D-045: Good -> good; Uncertain -> stale (value dropped); BadNodeIdUnknown, BadNodeIdInvalid,
  BadAttributeIdInvalid, BadNotReadable, BadUserAccessDenied -> bad_config; every other Bad -> bad_comm; a Good value that
  does not fit the dtype -> bad_decode. SourceTimestamp, else ServerTimestamp, is the tag's `source_ts`.
- **Security:** `security_policy` (None, Basic256Sha256, Aes128_Sha256_RsaOaep, Aes256_Sha256_RsaPss) with
  `message_mode`; user name and password only as environment-variable NAMES (`username_env`, `password_env`; plain
  `username`/`password` params are refused); the client's certificate store is `pki_dir` (default: a folder under the
  temporary directory); **fail closed:** a server certificate not in `trusted/` is refused unless `trust_server_certs` is set.
- **Read-only (ADR-0008):** the crate calls `Session::read` only; `tests/read_only.rs` fails if its sources name `write`,
  `call`, `history_update` or a node-management service.
- **Tests** run the driver against our own OPC UA server (`north/opcua`): values and dtype conversion, the status mapping
  (a bad_comm tag, a missing node), user authentication from environment variables with a wrong password refused, a lost
  server (an error, never a stale value) and a returning one, planning (dedupe, chunking, a bad address), parameters.
- **Not done:** subscriptions, arrays, `nsu=`/`b=` NodeIds, client certificate generation for secure policies against
  third-party servers (a secure connection to a real PLC is untested here), `identity`.
### D-127 Advisory RUSTSEC-2023-0071 (rsa, Marvin attack) is ignored for async-opcua, owner decision
Status: accepted by the owner (option (a) of three; confirmed to the drivers session directly on 2026-11-27).

- **Finding:** `cargo deny check advisories` fails on `rsa` 0.9.10, which async-opcua-crypto and async-opcua-client 0.19 require
  as `^0.9`. The advisory is a non-constant-time RSA implementation: information about the private key leaks through timing
  that is observable over the network. No patched release exists; the fix is the `rsa` 0.10 series (pre-release), which
  async-opcua has not adopted.
- **Exposure:** the RSA private key is used only by the OPC UA server (D-123) and client (D-124), both opt-in, for the
  secure-channel handshake and the decryption of user-name tokens under a security policy other than None. A practical
  attack needs a very large number of measured handshakes from a position on the network path; the server limits sessions
  (`max_sessions`) and accepts only clients whose certificate is in `trusted/` (fail closed). Nothing else in the engine uses RSA.
- **Decision:** `engine/deny.toml` ignores RUSTSEC-2023-0071 with the reason and a removal condition (async-opcua on `rsa` >= 0.10),
  like the rumqttc entries. No other part of the gate changes; the `url` advisory (RUSTSEC-2026-0592) was fixed by locking `url` 2.5.9.
- **Alternatives rejected:** shipping the server without the secure policies (an OPC UA server that can only run unencrypted
  is not usable on a plant network) and holding the PRs until upstream moves.
### D-125 Siemens S7: native client stays; snap7 and the Rust S7 crates evaluated, not adopted (task 4)
Status: accepted (ADR-0018 order: Rust crate, then C/C++ FFI, then native; an existing native driver is replaced only if the OSS one clearly wins a test).

- **Rust crates searched** (crates.io API, 2026-11-27): `snap7-client` 0.1.7 (2.2k downloads, first published May 2026), `tokio-s7`
  0.1.7 (1.3k, June 2026), `turbos7` 0.2.1 (128, May 2026), `s7-connector` 0.1.2 (128, April 2026), `s7` 0.1.9 (19k downloads, last
  release 2019). None is widely used or tested; the most downloaded is seven years old and unmaintained.
  `rust-snap7` (9.5k downloads, binds the C++ library with its sources) is MulanPSL-2.0, which is not on the ADR-0007 allow-list
  (it already stands as "Avoid" in `oss-reuse.md`); `snap7-rs` was last released in 2023.
- **snap7 (C++, Davide Nardella):** the sources bundled in `rust-snap7` carry the header "GNU Lesser General Public License,
  version 3 or later". ADR-0018 item 5 allows LGPL only as a dynamically loaded, replaceable library with a documented
  relink path; snap7 would have to be built as a shared library and shipped beside the engine (Linux, Windows and the
  container image), which the vendored-source `cc` build used for libplctag (MPL-2.0, D-121) does not need.
- **Not benchmarked.** A comparison needs snap7 built as a shared library and bound by FFI, plus a simulator both clients can
  use. The simulator in the tree (`tests/helpers/s7_sim.py`) is a Python library with no command-line entry point and may not
  be extended; snap7's own server would mean a second C++ build for tests. The cost is out of proportion to the question:
  the native client is small (`conn.rs` and `proto.rs`, about 800 lines), is the engine's own code, passes the 331 shared S7
  vectors (address, plan, decode, frame, reply), the Rust fake-CPU tests (`drivers/s7/tests`) and the Python simulator suite,
  and is read-only by construction (`check_read_only` refuses every other function before it reaches the socket).
- **Decision:** keep the native S7 driver. Revisit when a Rust S7 crate with real adoption exists, or with a real CPU
  (v0.1 package 7) if the native client misbehaves.

### D-126 Batch reads on the Driver trait; S7 packs multi-item read var (#227)
Status: accepted.

- **Trait:** `Driver::supports_batch()` (default false) and `Driver::read_many(&[&dyn Block]) -> Vec<ReadResult>` (default: one
  `read` per block). Read-only like `read`; no write method exists.
- **Worker:** when the driver supports it, is connected and the cycle has two or more blocks, the cycle makes one `read_many`
  call under the wire lock (safety net: the sum of the blocks' budgets). Blocks that came back good are used; every other
  block goes through the existing single-block path, with its retries, reconnect and error classification, so those rules
  stay in one place. The first cycle after a connect uses the single-block path (it is the one that connects).
- **S7 packing** (`drivers/s7/src/pack.rs`): next-fit in planner order, at most 20 items per request, request `12 + 12 n`
  bytes and reply `14 + sum(4 + data, odd lengths padded)` bytes both within the negotiated PDU. Python has no packing (its
  docstring says "no multi-read optimizer"); python-snap7's `read_multi_vars` exists but the Python driver never used it.
  A failed request (timeout, lost connection, header error) fails the blocks that had an item in it; an item return code
  fails only its own block (BlockConfig for the "wrong address" codes). A mute CPU drops the connection as before.
- **Negotiated PDU:** the S7 drivers of one device (the registry's planner instance and the worker's) now share the negotiated
  PDU through a registry keyed by device id and address, so `wire_requests()` and the read budget follow the PDU the CPU
  granted, not the configured one.
- **Tests:** pack unit tests (limits, padding, order), a fake multi-item CPU (one request of eight items, PDU splitting into
  2 + 2 + 1, a refused DB failing alone, a mute CPU, not connected, shared PDU), and three worker tests with a batching
  fake driver (one `read_many` per cycle, a rejected block, a block failing inside a batch retried alone).
  The conformance vectors are JSON data checked by the Python harness, whose area list may not be extended without Python,
  so the packed-request bytes are pinned by Rust tests instead.
- **Other drivers:** MELSEC MC's batch read (0401) is already one request per block and its random read (0403) is not used
  (read-only rule in the driver), so it keeps the default. BACnet (#203) can implement `read_many` with ReadPropertyMultiple
  when its driver exists.

### D-111 The configuration API's reads in the Rust engine (#140, second slice)
- `opencap_core::config::reader::ConfigReader` builds the resources of `ConfigStore` from the files, with the same shapes:
  `channels`, `channels/{c}`, `devices` (and `?channel=`), `devices/{id}`, `devices/{id}/tags[/{tag}]`, `map`, `map/devices/{id}`,
  `overrides`, `overrides/channels/{c}`, `overrides/devices/{id}`, `project` (the files' texts, `?download=true`),
  `project/status`. The list routes take `q`, `sort`, `order`, `limit`, `offset` (natural sort, 422 with `loc` for a field the
  collection does not offer); every answer carries `revision` and the `ETag`. Devices come out of the models' dump without
  `null` keys, as Python's `model_dump(exclude_none=True)`.
- **v2.** A project v2 is read too, which Python's store still refuses (409): its devices carry their own publish settings, so
  the map and the overrides are empty and `sub_device_id` comes from the device.
- **Writes.** `POST`/`PUT`/`PATCH`/`DELETE` on these paths answer 501 `…not implemented in the Rust engine yet (#140)`;
  `GET /audit` is an empty list and `project/revisions` has no entries until there are writes. `plan`, `identity`, `drivers`,
  `project/validate`, `project/schema` and the WebSocket are still 501 or 404.
- Without a config directory the reads answer 503, as Python's `Unavailable`. The UI loads its Config page against this (checked
  in Chromium: no HTTP error; the only console error is the missing `/api/v1/ws`).

## D-140: the KEPServerEX-style desktop experience is built in `engine/ui`, in five steps (2026-11-28)

**Decision.** The desktop app stays the Tauri shell around the engine's web UI (ADR-0010: one UI). The KEPServerEX Configuration and Quick Client experience is built in `engine/ui` (plain HTML/CSS/JS, vendored Alpine CSP, no framework, no build step), in this order: (a) project tree with a read-only properties panel, (b) Quick Client live values, (c) device and tag editors, (d) diagnostics and event log, (e) desktop launcher polish. `engine/ui/` is the only edited copy of the bundle; the Python engine's `src/opencap/api/ui/` stays as it is.

**Why.** An audit of the Rust engine on the quickstart `config-sim` shows that only the dashboard, the device status and values, Read once and the Quick Client's REST fallback work today; the configuration pages call routes that answer 404 or 501 (#140). Steps (a) and (b) therefore use only routes that exist, and (c) waits for the configuration write routes, which the core worker owns. The routes each step needs and the gaps are in `docs/spec/ui-kepserver-parity.md`; the screens themselves are in `docs/ui/screens.md`.

**Rejected.** A second desktop UI (violates ADR-0010); a JS framework or a bundler (adds a dependency chain and a licence review for no screen that needs it); writing values from the Quick Client (ADR-0008).

## D-141: the project tree is the landing page and reads only routes every engine serves (2026-11-28)

**Decision.** `#/tree` (nav entry "Project", also the default route and the page after login) shows Channels > Devices > Tags, plus the `_System` tags, in a tree pane with a read-only properties panel for the selected node. It is built only on `GET /api/v1/status`, `GET /api/v1/devices/{id}/status` and `/values`, and `GET /api/v1/system/tags` (D-140's audit: the routes the Rust engine serves). A property that needs a route that is not there yet (tag address, data type, scan rate, scaling) is replaced by one line saying it appears when the configuration API lands (#140), never by an error. The selection lives in the hash (`#/tree/ch/<channel>`, `dev/<channel>/<device>`, `tag/<channel>/<device>/<tag>`, `sys/<path>`), so it can be linked and survives a reload; the tree is keyboard-operable (arrow keys, Home/End) and draws at most 500 tag rows per device, the filter narrowing the rest.

**Also.** `engine/ui/` is the only edited copy of the bundle. `engine/crates/opencap-api/tests/ui_strings.rs` ports the Python UI discipline tests to it: no text outside `i18n/en.json`, every key the code uses is in the table and none is left over, no loop variable hides `t` or `rich`, and nothing offers to write to a PLC (ADR-0008).

**Rejected.** A second tree implementation in the desktop launcher (ADR-0010: one UI); expanding every device on load (a 250k-tag project would fetch all values at once: only expanded devices are read, at most 25 per 2 s tick, and the filter loads at most 60).

## D-143: desktop launcher: tray, start at login, start-up behaviour; no new Tauri capability (2026-11-28)

**Decision.** The desktop app gets a tray icon (menu: show, open the engine opened last, start and stop the bundled engine, quit), a "keep running in the tray when the window is closed" switch, start at login (`opencap-desktop --minimized`), and two start-up switches (start the bundled engine, open the engine opened last). All of them are the user's, in the launcher's Preferences, and off on a new install, so nothing about how the app behaves changes until someone turns one on. They are kept in `settings.json` next to `profiles.json` (switches and a profile id, no secret). Start at login is a `.desktop` file in `~/.config/autostart/` on Linux and a per-user `Run` value (via `reg.exe`) on Windows, written by the app itself rather than by a plugin.

**Why no plugin and no capability.** `tauri-plugin-autostart` would add a dependency tree and a permission for what is a file or a registry value; `desktop/README.md`'s security model (launcher window only, `core:default`, engine windows without IPC) stays exactly as it was. The tray is built and handled in Rust. The only new dependencies are the four crates `tauri`'s `image-png` feature pulls in for the tray icon (`image`, `byteorder-lite`, `moxcms`, `pxfm`), all permissive and inside the desktop `deny.toml` allow-list.

**Rules.** Close-to-tray is honoured only while the tray icon exists (a desktop without a status area would otherwise strand the user), and `--minimized` hides the launcher only then. `--minimized` also skips "open the engine opened last". Quit from the tray stops the bundled engine, as closing the app always did.

**Rejected.** Hiding to the tray by default (changes today's behaviour, and the tray may be absent); a system-service install from the launcher (waits for #57); macOS autostart (no macOS bundle yet).

### D-112 Quick Client live feed over WebSocket (#164)

- **Where.** `GET /api/v1/ws`, protocol `opencap.v1`, in `opencap-api/src/live.rs`: the Rust port of `src/opencap/api/live.py`. axum's
  `ws` feature only (tungstenite, sha1 and friends come with it; `tokio-tungstenite` is a dev-dependency for the tests).
- **Auth.** The REST API's tokens and roles, checked before the upgrade. A browser cannot set `Authorization` on a WebSocket, so the
  token may also come as the subprotocol `opencap.bearer.<base64url>` next to `opencap.v1`. The guard lets this one path through and
  the handler authenticates; open mode answers loopback `Host`s only, as for REST. A browser `Origin` must be the API's own host or in
  `api.cors_origins` (403 otherwise); no `Origin` (a script) passes.
- **Messages.** `subscribe` replaces the previous subscription; the server answers `subscribed`, then a `snapshot` per device, then
  `changes` carrying only the tags that moved. A device the engine does not poll gets `unavailable` and stays subscribed: it gets a
  snapshot when it appears. Unusable input gets `error` and the connection stays.
- **Cost.** One hub, one 50 ms tick, one change counter per subscribed device (`EngineView::live_version`, the tag store's version):
  a device is diffed once per 250 ms slot however many clients watch it. A client has a bounded queue; one that falls behind loses it
  and gets fresh snapshots, never a backlog. At most 256 connections (503 beyond). Nothing waits on PLC I/O.

### D-114 The system-tag tick cannot be starved, and one failing part no longer skips the rest (#56)

- **Cause of the flaky `system_tags_follow_a_killed_device` ("timed out waiting for _DevicesOk").** The task's `run` loop re-armed
  the once-a-second tick timer on every pass and, when an event arrived, spent the pass on a 50 ms coalescing window during which that timer was not
  polled. A device that completes a cycle every few milliseconds, or a loaded machine where each window overruns, keeps a wake-up
  permit stored, so the tick never won the `select!`. The node counts (`_DevicesOk`, ...) are written only by the tick, so they stayed stale
  while `_State` and `_Error` (event updates) were right. Reproduced deterministically by `event_traffic_does_not_starve_the_tick` (0 ticks in 4.5 s).
- **Fix.** The tick's deadline now lives across event passes and wins (`biased`), also inside the coalescing window.
- **Hardening.** The tick and the event pass compute each part (node, each north agent, each channel, each device) on its own: a part that errors
  (a bad timestamp, say) is logged as `system_tags_failed` with its `part` and skipped, and no longer keeps the other parts from being written.

## D-144: the project tree and the Quick Client read the configuration routes when the engine serves them (2026-11-28)

**Decision.** With the read routes of #280 on main (`GET /api/v1/devices`, `/channels`, `/devices/{id}`, `/devices/{id}/tags`), the project tree lists what is **configured**, not only what is polled: devices that are disabled or not polled show as such (dimmed, "disabled" or "not polled") instead of being missing, tag counts come from the configuration, disabled tags are dimmed, and **tag groups** are built from dotted tag names (`Motor.Winding.Temp_C` sits in the groups `Motor` and `Motor.Winding`, TAG-14; a filter shows the matching tags flat). The properties panel gains the configuration: channel (enabled, tags, devices enabled, override), device (scan rate, minimum scan, timeout, retries, demotion, publishing, driver parameters) and tag (address, data type, enabled, tag scan rate, scaling, description), and the selected device shows a **read-only tag table** (configuration joined with the live values). The Quick Client's Address and Type columns fill by themselves (it already asked for `…/tags`).

**Fallback kept.** An engine that does not serve these routes behaves as before D-144: the tree is the polled devices, the tag panel says the configuration appears when the configuration API lands. Device configurations are fetched once per revision of the project (the `revision` the list routes return), the lists every 10 s; still no write route is used.

**Not done.** `/devices/{id}/plan` and `/identity` (G3) and the event log (G6) wait for core; the list routes' `q`, `sort`, `limit` and `offset` are not used yet (the tree still loads every device: revisit at the 250k-tag scale with `GET /api/v1/browse`, G5).
## D-145: diagnostics on the project tree come from the system tags (2026-11-28)

**Decision.** Selecting a project, channel or device (or a tag of it) in the project tree shows a **Diagnostics** section under its properties, read with `GET /api/v1/system/tags?prefix=<node>` every 2 s while the node is selected (the routes every engine serves, no new engine work): for a device, successful and failed reads, timeouts, connection errors, scan overruns and seconds in error as cards (red or amber when non-zero), and the request success rate, requests ok, bad configuration, other errors, error count and auto-demotion as rows; for a channel, its aggregate statistics and pending reads; for the project, uptime, total and active tags, clients, devices ok / offline / demoted / disabled, MQTT link, outbox messages, age, drops and size, MQTT published and forward mode, project revision, engine version and redundancy role. The figures are the ones `docs/spec/system-tags.md` defines (DIAG-10, `_Statistics`, `_System`), so they agree with the status API and the metrics by construction.

**Not done.** The event log (G6), plan and identity (G3) and frame capture (DIAG-11) need engine routes that do not exist yet; this section does not replace them.

**Rejected.** A second statistics API for the UI (the system tags are the contract); polling every tag of the project for it (only the selected node's prefix is read).

## D-117: `dtype` and `include_system` on `GET /api/v1/devices/{id}/values` (G10, #127)

**Decision.** The v1 values route adds `dtype` to every entry: the configured tag's dtype, or for system tags the dtype of the `SysValue` variant. `include_system=true` (or `1`) adds the device's `_System.*` and `_Statistics.*` tags, as the legacy route already did. The legacy `/devices/{id}/values` is unchanged. `EngineView::device_dtypes` has a default of `None`, so an engine without it answers as before.

**Why.** The Quick Client reads one device with one call and needs the type to format each value.

**Rejected.** Adding `dtype` to the legacy route (it would change a documented shape for no caller).

## D-118: the audit log, the atomic writer and the `If-Match` check, first slice of the configuration writes (G7, #140)

**Decision.** Three pieces the write routes stand on, with no write route switched on yet (they still answer 501):
- `opencap_core::config::audit::AuditLog`: JSON lines, append-only, fsynced, in the Python engine's shape (`ts`, `who`, `role`, `via`, `action`, `target`, then `revision`, `files`, `changes`, `detail`), rotating to `<name>.1` at 16 MiB, read newest first with `action` (prefix), `who` and `target` filters. The file is `api.audit_log` of `poller.yaml` (default `data/audit.jsonl`, relative to the working directory; empty keeps none). `GET /api/v1/audit` and `GET /api/v1/project/revisions` read it. A change is recorded only after it is on disk and a record that cannot be written fails the change. The same file will hold the PLC write audit (RFC 0002).
- `opencap_core::config::writer::write_files`: every new text goes to a temporary file, each old file is kept as `<name>.bak`, the new one is renamed over it; if a step fails the files already replaced are put back and no temporary file is left.
- `check_if_match`: 428 without `If-Match`, 412 when it is not the current revision (quotes and `W/` accepted, `*` refused).

**Not done (next slices of G7).** The write routes themselves (channels, devices, tags, map, overrides, import), `GET /project/validate`, `POST /devices/test`, and the 403 for a viewer's write beyond what the guard already does (it refuses non-GET without the admin role).

**Rejected.** An audit table in a database (a second store to back up and ship); recording before the write (a refused or failed change must leave no line).

## D-116: `GET /api/v1/events`, the event log in memory (G6, #136)

**Decision.** The log formatter hands every line it writes (after flood control) to a ring of the last 5000 lines (`opencap_core::eventlog`). `GET /api/v1/events` (viewer) reads it newest first. Query: `since` (RFC 3339, normalised to the log's UTC text), `severity` (the lowest level: `debug`, `info`, `warning`, `error`), `source` (an event name or its dotted prefix, or a device id), `limit` (default 100, at most 1000) and `before` (cursor). Each item is the log line's own fields plus `seq`, `severity` (= `level`) and `source` (the event's first dotted part); `next_before` is the cursor for the next page, null on the last. A bad value answers 422. `EngineView::events` has an empty default, so engines without a log ring answer an empty list.

**Why.** The UI bottom pane needs the same events the log shows, with reason codes and the flood control already applied, and no second event model. A ring needs no file access and no new store.

**Not done.** Live tail (a WebSocket or SSE feed); events older than the ring or from before the last restart (read the log file); persistent events. `seq` restarts at 1 with the engine, so a cursor does not survive a restart.

**Rejected.** Parsing the log file on each request (slow, and the file may be absent); a separate event type for the API (two sources of truth).

## D-146: the project page is a KEPServerEX-style Configuration window (2026-11-29)

**Decision.** `#/tree` becomes one full-window, dense, three-pane workspace: a menu bar (File, Edit, View, Tools, Runtime, Help) and a toolbar of icon buttons; a left project tree (Connectivity > Channel > Device > Tag groups, then `_System`, Aliases, Advanced Tags, Event Log); a right table of the selected node (channels, devices, or tags with Tag Name, Address, Data Type, Scan Rate, Scaling, Description, Value and a quality icon); a bottom Event Log table with severity icons; and a status bar (engine, version, device counts, connection, read-only). The splitters are draggable and keyboard-operable (sizes kept per browser), the theme follows the OS with a light/dark switch, rows have context menus and arrow-key navigation, and double-click or Properties opens a read-only dialog (General, Diagnostics) that holds the former properties and diagnostics panels. New Channel/Device/Tag and Delete are present but disabled until the configuration write routes land (G7). The event log reads `GET /api/v1/events` and shows an honest empty state while the engine returns 404/501 (D-144 pattern). Aliases and Advanced Tags are empty-state placeholders.

**Not copied.** No KEPServerEX icon, logo, name or text: icons are CSS glyphs, labels are our own.

### D-113 Device plan and identity routes in the Rust engine (#140, G3)

- `GET /api/v1/devices/{id}/plan` is `opencap.core.plan_report.device_plan_json(…, verbose)` of the running config
  (`opencap_core::registry::device_plan_json`): counts, rate groups, `block_plan`, `invalid`, `est_cycle_ms`, `load` at
  `check.est_rtt_ms`. A device that is not polled answers 404.
- `GET /api/v1/devices/{id}/identity` asks the driver **over the device's open connection**, under the channel's wire lock and
  the safety timeout, and never opens one: not connected answers `{"connected": false, "identity": {}}`. A connected answer is cached for
  300 s (`cached`, `age_s`), as Python's `IDENTITY_TTL_S`; `?refresh=true` asks again and needs the admin role (403 otherwise). A driver
  error or timeout is reported in the body (`error`), not as a failure.

## D-115: opencap will write to PLCs, with an audit record of every write; ADR-0008 amended (2026-11-29)

**Decision.** The owner decided YES: opencap writes values to PLCs, and every write is stored for audit. This overrides ADR-0008's "never write". RFC 0002 is **Accepted**; ADR-0008 is **amended, not removed**: everything in RFC 0002 §14 stays forbidden, and writes are off at every layer by default (RFC 0002 §1 and ideas 1 to 5). The audit store reuses the audit log of the configuration write routes.

**Not built yet.** Nothing writes today. Implementation waits until the design is confirmed and the config write routes (G7) and the audit log exist. The wording "read-only by design" in the README, the user guide, SECURITY.md and ADR-0018 item 4 now says "read-only today". The FFI guard tests and the UI wording test (`ui_strings.rs`) keep refusing write paths until the feature PRs change them on purpose.

**Confirmed by the owner (2026-11-29).** Phase 1 only (option B: REST and UI writes with confirmation and the two-person rule, Modbus TCP and Logix first); 1-year audit retention; 8-hour maximum maintenance window; select-before-operate only for DNP3 and IEC 104.

## D-149: the Event Log panes read GET /api/v1/events (2026-11-29)

**Decision.** The bottom Event Log and the Event Log node of the project tree read `GET /api/v1/events?limit=200` (#294: `items[]` newest first with `timestamp`, `severity`, `source`, `event`, `device`, `reason`, and `old`/`new` on status changes), every 5 s, with a client-side severity filter (all, warnings and errors, errors). An engine without the route (404/501) still shows the empty state of D-144. Not done: `since`, `before` paging, source filter and live tail.
## D-147: the Properties dialog has the tabs of the Configuration window, read-only (2026-11-29)

**Decision.** Double-click or Properties opens a tabbed, read-only dialog per node: channel (General, Write Optimizations, Advanced), device (General, Scan Mode, Timing, Auto-Demotion, Tag Generation, Redundancy), tag (General, Scaling), each with Diagnostics (D-145). Values come from the configuration read routes (D-144); a tab whose data the engine does not serve says so instead of showing an error. Write Optimizations, Tag Generation and Redundancy carry a one-line note until their features exist. No field is editable until the configuration write routes land.

## D-119: channel writes, the first write routes of the configuration API (G7, #140)

**Decision.** `POST /api/v1/channels`, `PATCH /api/v1/channels/{c}` and `DELETE /api/v1/channels/{c}` work (admin token; the guard already refuses a viewer's write). `opencap_core::config::writes::ConfigWriter` runs one change under a lock: `If-Match` (428 without, 412 when stale), the change on `devices.json`, validation by loading the result as the engine would (a probe copy of the directory; 422 with the loader's message), the atomic write with `.bak` (D-118), then the audit line (action `channel.create`, `channel.update`, `channel.delete`; revision, files, changes). If the audit line cannot be written the old file is put back and the answer is 503: an unaudited change is not made. The answer is the Python engine's write result (`ok`, `action`, `target`, `revision`, `files`, `changes`, `truncated`, `warnings`, `data`) with the new `ETag`; a create answers 201. `devices.json` is written as Python writes it: indent 2, one tag per line.

**Not done.** A channel rename and deleting a channel whose devices have entries in `devices_map.yaml` or `overrides.yaml` (both need the comment-preserving YAML edit; they answer 409 saying so); project v2 (409); `?apply=true`; `pending_reload` in the answer (read `GET /api/v1/project/pending`); `changes` is one entry with the whole old and new value, not the per-field diff; device, tag, map, override and import writes (501); `project/validate` and `devices/test`.

**Rejected.** Writing first and auditing later without undo (a crash leaves a change no one can trace); validating only the model (a driver or naming problem would show at the next restart).

## D-148: the Quick Client opens in its own window from the Configuration window (2026-11-29)

**Decision.** The Quick Client stays the page it is (`#/quick/<device>`: item, value, quality, source timestamp, age, update count; live over `/api/v1/ws` or REST polling, read-only). The Configuration window gets a toolbar button and a Tools item that open it, for the selected device, in its own window (`window.open`; a shell that blocks pop-ups opens it in the same window). Menu and toolbar `disabled` flags are always booleans: Alpine keeps the attribute when the value is `undefined`, which left a button disabled after its row was reused.

## D-160: device writes (G7, #140, third slice)

**Decision.** `POST /api/v1/channels/{c}/devices` (201), `PUT /api/v1/devices/{id}` (replace), `PATCH` (RFC 7386 merge patch, `null` removes a key) and `DELETE` work, through the same `ConfigWriter` run as the channel writes (D-119): admin, `If-Match` 428 / 412, validation by loading the result, atomic write with `.bak`, audit lines `device.create`, `device.update`, `device.delete`. The id is derived (`<channel>/<name>`): a body that names another id is a 422, a reserved name (`_System`, `_Statistics`) and an empty host are 422, a device id that exists is 409. `PUT` and `PATCH` keep the channel and the name; changing either moves the id and with it the map and override entries, so it answers 409 for now, as does deleting a device those files name. The tag routes under a device and `/plan`, `/identity` as writes still answer 501.

**Not done.** Device rename or move, deleting with map or override entries (both need the YAML edit), tag writes, `?apply=true`, `pending_reload` in the answer.

**Rejected.** Deleting a device and leaving dangling map or override entries (the next load would warn about them for ever).

## D-150: shell polish: shortcuts, per-node menus, empty states, counts (2026-11-29)

**Decision.** The Configuration window answers F5 (refresh), F2 (Properties) and Del (disabled, with a status-bar note until the write routes land) when focus is not in a text field; context menus list only what fits the node (New Device on a channel, New Tag on a device, Quick Client on a device or tag, Refresh everywhere) with shortcut hints; panes say why they are empty (no devices, no tags, no match for the filter); the status bar adds channel and tag counts; the window height follows the layout (a resize observer), so banners that appear late no longer push the status bar off screen. Theme choice (light, dark, or the OS) is kept in the browser.

## D-161: `GET /api/v1/project/validate` and `POST /api/v1/devices/test` (G7, #140)

**Decision.** `GET /api/v1/project/validate[?site=&verbose=true]` (viewer) answers the `opencap check` numbers as JSON, in the shape of the Python engine's `plan_report`: per channel and device the enabled tags, bad-config tags, rate groups, blocks, wire requests, estimated cycle and load (at `check.est_rtt_ms`), per channel the totals and an overload flag, the driver counts and the config warnings; `verbose` adds each device's block plan and invalid tags. A config that does not load, or an unknown `site`, answers 200 with `{"ok": false, "error", "errors"}`. `POST /api/v1/devices/test` (admin, like every POST) takes a device in the `devices.json` shape, plans it, connects and reads it once in a throw-away worker, at most four times its `timeout_ms` (2 to 30 s), and answers what it saw: `ok`, `stage` (`plan` or `read`), the values with quality, `elapsed_ms`, or the error. An unreachable host is a report with `ok: false`, not an HTTP error; a body that is not a device is a 422. Both go through `EngineView` hooks (`validate`, `test_device`); the test is read-only toward the PLC (ADR-0008), is not written to the audit log (it changes nothing) and logs `device.test_requested` with the caller.

**Why.** The editor's Check button and the device wizard's Test connection need these before anything is written.

**Not done.** A test that picks up the device's override or the project's defaults (the body is taken as it stands); testing a tag address on its own; the driver list route.

**Rejected.** A test that stores the device first (a failed test would leave a half-made device).

## D-162: the read-only guard tests name RFC 0002 and wait for the `writes` feature (D-115)

**Decision.** No behaviour changes and no write is enabled. The guard tests keep failing on any write wording or write call: `ui_strings` (`the_ui_never_offers_a_plc_write`) and the libplctag FFI guard (`opencap-plctag-sys/tests/read_only.rs`) now say in their comments that ADR-0008 was amended by D-115, that writes will exist only behind a separate `writes` cargo feature (RFC 0002 §10), and what they will need then: the UI's write strings move under one `writes.` key prefix and the test skips exactly those keys; the write functions live in one module compiled with the feature, the FFI test skips that module, and a build without the feature must pass both unchanged (§12). New: `opencap-core/tests/no_write_in_driver_trait.rs` fails if the `Driver` trait gains a method that looks like a write, or if a `Writer` trait or a `writes` feature appears in the core before it is built on purpose.

**Why.** RFC 0002 §12 asks for a test that the `Writer` capability does not exist in a build without the feature; the tests should also say why they exist now that the rule behind them changed.

**Not done.** The `writes` feature, the `Writer` trait, any driver write path, the UI write wording: all follow the board's go-ahead for phase 1.

## D-151: New Channel, Delete and enable/disable call the channel write routes, gated (2026-11-29)

**Decision.** With an admin token and a config the engine reports as writable (`whoami.config_writable`), the Configuration window enables New Channel (name, enabled), Delete (confirmation naming the channel and its device count) and Enable/Disable channel (context menu), calling `POST /api/v1/channels`, `DELETE` and `PATCH {enabled}` on `/api/v1/channels` with `If-Match` set to the revision of the last list read (D-119). Otherwise the items stay disabled and their tooltip is the engine's own reason. A 404 or 501 answers "Not available in this engine"; 412/428 say the project changed and refresh; 422 puts the engine's message next to the name field; 403 asks for an administrator token; 409 shows the engine's text (rename and map-referenced deletes are refused there). The change is written and audited but not applied: the status bar says "Reload the project", and the existing pending banner offers the reload. The channel model has no driver or parameters (devices carry them), so the dialog has none; devices come with the device write routes.

## D-163: `whoami` says when the configuration is writable; `/project/pending` says what a reload would change (UI real-engine check)

**Decision.** `GET /api/v1/whoami` answers `config_writable: true` when the API has a config directory, the project is a v1 one and the caller has the admin role; otherwise `false` with `config_writable_reason` (no config directory; a project v2, which the writes refuse; a viewer token, or no token at all, with the way to get write access). `config_status` (`GET /api/v1/project/pending`, `status.config`) now answers like the Python engine's `PendingTracker`: `available`, `revision`, `disk_valid`, `error`, `channels` (`added`, `removed`, `changed`), `poller_changed`, `restart_needed` and `pending_reload`, cached for the pair (disk revision, running revision). `pending_reload` is true only when the content differs (a changed comment or whitespace is not a change) or the files on disk do not load, because a reload would fail and keep the running config.

**Why.** The UI kept New Channel, Delete and Disable off on a stock build because `config_writable` was hard-coded false, and it tolerated the missing `disk_valid`, `channels` and `error`.

**Not done.** `poller_changed` names the top-level fields of `poller.yaml` that differ; it does not say what changed inside them.

## D-152: the pending-reload banner takes a missing `disk_valid` as valid (2026-11-29)

**Decision.** `GET /api/v1/project/pending` on the Rust engine answers `{available, revision, pending_reload}` without `disk_valid`, `channels` or `error`. The shell banner read that as "the config on disk does not load: ." and hid the Reload button. Now only an explicit `disk_valid: false` is an error; without change details the banner says "The project on disk changed since the engine loaded it. Reload to apply it." and offers Reload now (`POST /api/v1/reload`, which the Rust engine serves). Found while checking the channel dialog against a real engine (D-119): create, disable, a stale `If-Match` (412, refreshed), delete and the audit lines (`channel.create/update/delete`, `ops admin · ui`) all behaved as designed. That run used a local build with `whoami.config_writable` forced to true, because the engine still reports false there (`opencap-api/src/lib.rs`); until it reports true the UI keeps the write items off.

## D-153: New, Edit, Delete and Test connection for devices in the Configuration window, gated (2026-11-29)

**Decision.** With an admin token and a config the engine reports writable, the window enables **New Device** (on a channel, or on one of its devices: the new device joins that channel), **Edit device…** (context menu, Edit menu, or the button in the Properties dialog) and **Delete** (button, menu, Del key, with a confirmation naming the device and its tag count). They call the device routes of D-160 with the revision of the last list read as `If-Match`: `POST /api/v1/channels/{c}/devices`, `PATCH /api/v1/devices/{id}`, `DELETE /api/v1/devices/{id}`. The form has name (fixed when editing: a rename answers 409), driver (free text with the built-in drivers as suggestions, since the engine has no `GET /drivers` yet), host, port, enabled, the six timing fields (empty means the model default and is not sent) and the driver parameters as JSON. Edit sends a merge patch (RFC 7386) of the changed fields only; removed `params` keys go as `null`, so a change made elsewhere to another field survives (checked: a concurrent `retries` change was kept after the 412 retry). Errors follow D-151; a 422 puts the engine's message under the field it names, with the loader's probe-file path stripped. **Test connection** posts the unsaved form to `POST /api/v1/devices/test` and shows the result, or "Not available in this engine yet" while the route is absent (it is on core's list).

**Checked against a real engine** (copy of `config-sim`, admin token; `whoami.config_writable` forced true in a local build, as in D-152): create, edit (host, scan rate, params), a 412 from a concurrent change and its retry, an unknown driver (422 under the form), a bad number (client side), delete, and the audit lines `device.create`, `device.update`, `device.delete` as `ops admin · ui`.

**Also.** A `dv` method of the tree view (diagnostic values) was shadowed by the first name of this dialog's state; the state is `devDlg`.

## D-166: the audit log is hash-chained and rotates without loss (RFC 0002 §11, step 1 of the writes build order)

**Decision.** Every audit line carries `seq` (1, 2, ...) and `prev`, the SHA-256 (hex) of the previous line's bytes without the newline; the first line has the all-zero `prev`. A log that started before this change continues the chain: the first chained line's `prev` is the hash of the last old line, and old lines stay valid. `opencap-engine audit-verify [--config DIR | --file PATH]` and `AuditLog::verify` walk every file from the oldest line and report the first break (a changed, removed or inserted line, a `seq` gap, an unchained line after chained ones); exit code 0 or 1. `AuditLog::head` gives `(seq, hash)` of the last line to keep elsewhere, because the chain cannot show that the **last** line was removed or edited.

Rotation at 16 MiB renames the file to `<name>.<UTC time>` (never over an existing file; a suffix is added on a clash) instead of over `<name>.1`, which dropped the older data. A rotated file is deleted only by `AuditLog::prune`, and only when its newest line is older than `retention_days` (default 365, `AuditLog::with_limits`); the current file and a file whose time cannot be read are never deleted. Reads (`GET /api/v1/audit`, `project/revisions`) cover the current file, the rotated ones and a pre-chain `<name>.1`, newest first. The extra `seq` and `prev` fields appear in the API's audit entries; nothing else in the answers changes.

**Not done.** Compressing the rotated files (RFC 0002 §11) needs a compression crate and its licence review; at 16 MiB a file, a year of config audit is small, and the write audit is not built. The `writes.audit_retention_days` key (minimum 365) and calling `prune` at start-up come with the `writes` config in step 3. Syslog forwarding.

**Rejected.** A separate file for the write audit (two logs to rotate, verify and retain; D-118 chose one).

## D-168: the OPC UA client/server tests reserve their port; a server that cannot bind ends the plugin (Windows CI flake)

**Symptom.** `users_come_from_environment_variables_and_a_wrong_password_is_refused` failed on Windows with `ConnectionRefused` (10061) on the good connect, after a "bad password" connect that had passed.

**Root cause.** The test helper took a port from `free_port()` (bind port 0, drop) and let the server bind it later. In between, another test's socket (a client's ephemeral port, or another test's `free_port()`; the ephemeral range is shared on Windows) could take it, so the server's bind failed. Two things hid that: `OpcUaNorth::run` spawned the async-opcua server and ignored its result, so the plugin went on ticking with no listener and only a log line saying why; and the helper's readiness loop gave up after 5 s (100 x 50 ms) without failing. The CI log shows it: the test took 5.85 s, the 5 s being that loop. The "wrong password" assertion only checked for `ConnectionLost`, which a refused connection is too, so the first connect passed for the wrong reason and the good connect then failed.

**Fix.** (1) `OpcUaNorth::run` now ends with `Err("opcua: the server stopped: <reason>")` when the server ends before shutdown, so a port that cannot be bound is reported by the plugin (the engine logs a failed north plugin) instead of being invisible; a test proves it against a held port (it fails without the change: the plugin runs on silently). (2) `OpcUaNorth::with_listener` serves on a listener the caller bound (async-opcua's `run_with`); the tests bind port 0 themselves and keep the listener, so no other socket can have the port and a client that connects at once waits in the queue until the server accepts. The readiness loops are gone. A returning server on the same port (`a_lost_server_...`) binds that port again, retrying only the bind while the OS releases it. (3) The wrong-password test now asserts that the refusal is not `ConnectionRefused`. Run 16 at a time, the test binary passed 16 of 16.

**Not done.** The engine itself still binds the endpoint's port in `run()` (`with_listener` is not used outside tests); a port taken at engine start-up now ends the plugin with its reason.

## D-169: `service install` says why the event log source could not be created, and is safe to repeat (Windows CI)

**Symptom.** The Windows service smoke test (`opencap-engine.exe service install`) failed once with `register the event log source: ERROR: Access is denied.` and passed on other runs of the same job. The message did not say who was asking, what was already registered, or which command had run.

**What is known, and not.** `eventcreate.exe` creates the source `opencap-engine` under Application (#57); it needs an elevated process, and it writes under `HKLM\SYSTEM\CurrentControlSet\Services\EventLog\Application`. The hosted runner's session is elevated and the same step passed on other runs, so a standing lack of rights is unlikely; the two causes this change can tell apart are a session that was not elevated this time, and a source key that is in a state `eventcreate` cannot write (already present, or being deleted by the event log service). This cannot be reproduced off Windows, so the change makes the next failure name its cause instead of guessing: no retry is added.

**Decision.** `eventlog::register` first looks the source key up (`reg query`); if it exists, the "installed" event is best effort (a note on stderr if it fails) and the install goes on, so installing twice, or after a half-finished install, works. If the key is absent and `eventcreate` fails, the error is the command line, its exit code, stderr and stdout, then whether the process is elevated (from the mandatory-label SID in `whoami /groups`: High or System yes, Medium or Low no, with the label's line) and whether the source key exists after all. `unregister` does nothing when the key is not there. Every command failure of this module carries the command line, exit code and both outputs. The text handling is in `svcdiag.rs` and tested on every platform; the Windows glue was compile- and clippy-checked for `x86_64-pc-windows-gnu`. The CI job prints `whoami /groups` and the source key before the smoke test, and the key and `sc query` after a failure.

**Not done.** A change of cause once the diagnostics have shown it (for instance creating the source with `reg add` instead of `eventcreate`, which would need a message file); a real Windows run of this branch happens in CI.

## D-156: CI no longer needs the Python package (python-removal step 2)

**Context.** The owner decided to delete the Python engine and drivers and to stop porting the Python tests (relayed by the lead, 2026-11-30). Main must stay green, so the workflows stop depending on `src/opencap` before anything is deleted.

**Decision.**
- `rust-engine.yml`: the `conformance` job (pytest against the Python reference: golden payloads, CLI parity, outbox, API, Sparkplug, per-driver `test_rust_engine_*`, and the config model compare) and the `acceptance-rust` job (`pytest -m acceptance` with `OPENCAP_ENGINE=rust`, and the Python driver host tests) are removed. What stays: fmt, clippy, `cargo test --locked` (which includes the conformance vectors the Rust crates read), systemd verification, cargo-deny, and the Windows job. The `outage_s` input goes with them. Path filters no longer list `src/**`, `pyproject.toml`.
- The Windows service smoke test (`deploy/windows/engine_service_smoke.py`, which used the Python simulator and broker) becomes `engine/crates/opencap-engine/tests/windows_service.rs`: the same install, SCM-registration, start, `/health`, stop (exit code 0, `poller_stopped`, event log entries), uninstall flow, against a simulator device and no broker. It runs only on Windows with `OPENCAP_SERVICE_SMOKE=1`, which the CI job sets, so a developer's `cargo test` never touches the service manager.
- `ci.yml` keeps only what no other workflow covers: the check that every action is pinned by commit SHA (job `action pins`, was part of `changed paths, action pins`). The Python test, wheel/image, Windows and acceptance jobs are removed.
- `licenses.yml`: the Python licence gate is removed; the Rust and desktop `cargo-deny` jobs stay.
- `bench.yml` (Python load generator and Python engine) and `scada-l1.yml` (a pytest harness built on the Python package and its simulators, plus the asyncua client, which is dropped) are deleted. The Milo and open62541 clients stay in `tests/scada/` for a Rust harness later; the Rust OPC UA server has its own tests and a bench in `engine/north/opcua/tests`.

**Coverage given up on purpose.** The engine-level pytest suites that drove the Rust binary with Python simulators and a Python broker: the broker-outage and store-and-forward acceptance flow, the Mosquitto restart, the serial/S7/MELSEC/FINS/Modbus/AB suites at engine level, the browser smoke test of the UI, the live-load test, and the SCADA L1 matrix. The driver crates keep their own simulator tests, and the conformance vectors are read by Rust tests. The gaps are listed in `docs/plan/python-removal.md`.

**Branch protection.** The required checks that disappear are `tests (Python 3.12/3.13)`, `Windows (Python 3.12)`, `wheel and container image`, `acceptance (PR, Python 3.12)`, `conformance vs the Python reference`, `acceptance suites against the Rust engine (release build)` and `Python licence gate`; `changed paths, action pins` is now `action pins`.

## D-157: `api/openapi.json` and `schema/*.json` are frozen files with Rust drift tests (python-removal step 2)

**Context.** Both were generated by Python (`scripts/gen_openapi.py` from FastAPI, `python -m opencap.config.schema` from the pydantic models), which goes away with `src/opencap` (D-156).

**Decision.** They stay as committed files, edited by hand together with the Rust routes and models, and Rust tests keep them honest instead of a generator:
- `opencap-api/tests/openapi_drift.rs` reads the router's `.route("...")` paths from the crate's own source. A served route missing from the contract fails; a documented path that is neither served nor in the explicit `NOT_YET` list fails; a `NOT_YET` path that becomes served fails (the list can only shrink). A route that only answers 501 counts as not served.
- `opencap-core/tests/schema_drift.rs` loads each valid conformance fixture with the Rust model, writes it out and checks the result against the committed schema (no key the schema lacks, every required key present). It was checked to fail when a schema property is removed.
- The three routes the Rust engine serves and the contract lacked (`GET /api/v1/events`, `GET /api/v1/system/tags`, `POST /api/v1/devices/test`) are added to `api/openapi.json` (version 1.6.0, additive); their response bodies are described loosely.

**Not done.** The contract still documents the routes in `NOT_YET` (drivers, project import and schema, tag by name, the live WebSocket, `map/defaults`); they are the v0.1 blockers listed in `docs/plan/python-removal.md`. The Python drift tests (`test_openapi_contract`, `test_config_schema`) are no longer run by CI and are deleted in step 3; `test_openapi_contract` would fail locally now that the file has the three new routes.

## D-164: tag writes (G7, #140, fourth slice)

**Decision.** `POST /api/v1/devices/{id}/tags` (201; an object or a list), `PUT`, `PATCH` and `DELETE /api/v1/devices/{id}/tags/{tag}` work through the same `ConfigWriter` run (D-119, D-160): admin, `If-Match`, validation by loading the result, `.bak`, audit lines `tag.create`, `tag.update`, `tag.delete` (target `<device>#<tag>`, or `<device> (N tags)` for a list). `name` and `address` must not be empty; duplicate names in one request are 422, a name the device already has is 409. `PUT` keeps the name unless the body gives another, `PATCH` is a merge patch whose `null` removes a key. A rename of a tag that has an override in `overrides.yaml`, and deleting such a tag, answer 409 because the override would have to move or go with it (the YAML edit is not written yet); a change that keeps the name is allowed.

**Not done.** The map and override writes (`PUT/PATCH/DELETE /map/...`, `/overrides/...`), which need the YAML edit with comments kept; `?apply=true`; `pending_reload` in the answer.

## D-165: map and override writes, and the YAML rewrite (G7, #140, fifth slice)

**Decision.** `PUT /api/v1/map/defaults`, `PUT`, `PATCH`, `DELETE /api/v1/map/devices/{id}`, `PUT`, `PATCH`, `DELETE /api/v1/overrides/devices/{id}` and `PUT`, `DELETE /api/v1/overrides/channels/{c}` work through the writer of D-119 (admin, `If-Match`, `.bak`, audit actions `map.defaults`, `map.put`, `map.update`, `map.delete`, `override.put`, `override.update`, `override.delete`, `override.channel`, `override.channel_delete`). A map entry or override must name a device that is in `devices.json` (404 otherwise); `PATCH` is an RFC 7386 merge patch and needs an existing entry (404); a channel override takes only `enabled`, a boolean. The result is checked as a model (`DeviceMap`, `Overrides`) and by loading the whole directory with it.

The files are written by serialising the document (`serde_yaml_ng`), so **comments and layout are not kept**. When the old text had a comment, the answer carries `comments_lost: ["<file>"]` and a warning, the audit line has `detail.comments_lost`, and the old text stays in `<file>.bak`. A change that leaves the document equal writes nothing.

**Not done.** A comment-preserving edit (the Python engine's `yamledit`); the renames that move entries in these files (a channel, device or tag rename), still 409; deleting a channel, device or tag that these files name, still 409.

**Rejected.** Hand-editing the YAML text to keep comments (a second YAML writer to maintain, for a file the API's own writes now own).


## D-159: the Python engine, drivers and Python-only tests are deleted (python-removal step 3a)

**Context.** The owner decided to delete the Python engine and drivers ("i allow", relayed by the lead, 2026-11-30); CI no longer needs the package (D-156) and the contract files are frozen with Rust drift tests (D-157).

**Decision.** Deleted: `src/opencap/` (engine, API, drivers, north, plugin host stubs), `pyproject.toml`, `licenses/` (the Python licence allow-list), `bench/` (Python load generator), `tests/helpers`, `tests/integration`, `tests/unit`, `tests/conftest.py`, the pytest harness and asyncua client of `tests/scada`, the Python reference, loader and generators of `tests/conformance` (`vectors.py`, `reference.py`, `compare.py`, `test_system_tag_vectors.py`, `scripts/gen_conformance*.py`, `scripts/conformance_system_tags/`), `scripts/gen_openapi.py`, `scripts/check_licenses.py`, `plan/build_checklist.py` (the checklist is edited by hand), the Python spike prototypes under `spikes/`, and the Python service files `deploy/opencap.service`, `deploy/windows/service_smoke.py` (WinSW), `engine_service_smoke.py` and `opencap-service.xml`.

Kept: `tests/conformance/**` data and READMEs (frozen data read by the Rust tests), `tests/fixtures/` (the KEPServerEX sample project and tag CSV, for the Rust importer), the Milo and open62541 client sources in `tests/scada/`, `tests/ui/browser_smoke.js`, `scripts/mkdocs_hooks.py` and `docs/requirements.txt` (the docs toolchain, build time only), `proto/third_party/sparkplug_b.proto` (used by the Rust Sparkplug crate), and `proto/opencap/plugin` with the `opencap-plugin` crate until step 3b removes them.

`CONTRIBUTING.md` is rewritten for the Rust engine (setup, CI table, how to add a driver against the `Driver` trait); the pull-request template and `plan/README.md` lose their Python steps; READMEs of `tests/conformance` and `tests/scada` say their Python parts are gone.

**Not done here.** Step 3b removes the `opencap-plugin` crate, `proto/opencap/plugin` and the `plugins`/`plugin` config; the remaining Python mentions in the dev docs (`docs/adr`, `docs/architecture`, `docs/decisions.md` history, `ROADMAP.md`) are history and are not rewritten.



## D-170: the plugin host is removed: the `opencap-plugin` crate, `proto/opencap/plugin`, `plugins` and `plugin:` config (python-removal step 3b)

**Context.** The Python driver host (#49) was the only user of the out-of-process plugin protocol, and the Python engine it hosted drivers from is deleted (D-159).

**Decision.** Removed: the `opencap-plugin` crate (client, supervisor, `PluginDriver`, `PluginRegistry`), `proto/opencap/plugin/v1/driver.proto`, the plugin hooks in `Poller` (`Poller::new` no longer takes a registry) and in the `check`, `read` and `identity` commands, the `plugins` section of `poller.yaml` and the `plugin` field of a device and of a device override (Rust models, `schema/*.json`), the `plugins` key of `opencap-engine drivers`, and the plugin host section of `docs/deployment.md`. `Cargo.lock` drops about 160 lines of dependencies only the plugin crate used.

**Effect on configs.** Both keys are now unknown, and unknown keys are errors (`deny_unknown_fields`): a config that still says `plugins:` or `plugin: python` is refused at load with "unknown field". Fixtures: `valid/devices_plugin_python.json` and `valid/poller_plugins.json` are deleted, `invalid/devices_unknown_plugin.json` and `invalid/poller_plugins_empty_command.json` become `invalid/devices_plugin_field_removed.json` and `invalid/poller_plugins_removed.json` (expecting the unknown-field error), and `plugin: python` is dropped from the valid overrides fixture. The `drivers` output no longer lists plugin hosts.

**Kept.** `proto/third_party/sparkplug_b.proto`, which the Rust Sparkplug crate compiles. If out-of-process drivers are wanted again, the protocol comes back with a design, not from this history.

## D-171: New Tag, Add tags in bulk, Edit tag and Delete tag in the Configuration window (real-engine check of D-164)

**Decision.** With an admin token and a writable config the window enables **New Tag** (on a device, a tag or a group; the name starts with the group of the selected tag), **Add tags in bulk…** (a line per tag, `name, address[, data type]`, comma, semicolon or tab; one POST with a list, so it is all or nothing), **Edit tag…** and **Delete** (button, menu, Del key, confirmation). They call the D-164 routes with the revision of the last read as `If-Match`: `POST /devices/{id}/tags` (an object, or a list for the bulk box), `PATCH` and `DELETE /devices/{id}/tags/{tag}`. The form has name (fixed when editing), address, data type (a list), scan rate, description, enabled and a scaling block (type, raw and scaled low and high, units, clamp, negate) that is sent only when ticked. Edit sends a merge patch of the changed keys; clearing the description, the scan rate or the scaling sends `null`, so they leave the file. Errors follow D-151: a 422 goes under the field it names, a 409 (a name the device has, a tag with an override) and a 412/428 show the engine's text or the stale message, with a refresh. The dialog closes on Escape even after a failed save (the handler is on the window, because the Save button loses focus while busy).

**Checked** with Playwright against a running engine (main build, admin token, copy of the quickstart config): create, the 422 for a reserved name (`_System.X`), the 409 for a duplicate and for a bulk request that contains an existing name (nothing written), edit with scaling on and off, a no-change save, a stale 412 followed by a retry that keeps the other change, bulk create with the local line checks, the group prefill, delete, the audit lines (`tag.create`, `tag.update`, `tag.delete`), and that a reload applies the new tags and they read `good`.

**Finding.** The engine does not parse a tag's address when saving (the simulator accepted `not an address`): the tag shows `bad_config` after the reload and `opencap-engine check` names it. The dialog says so, and the user docs no longer claim that addresses are checked per driver on write. Per-driver address validation at write time is core's to add.

## D-158: Test connection sends a whole device and says what the engine found (real-engine check of `POST /api/v1/devices/test`)

**Context.** The device dialog's Test connection was written before core's route (#306, D-161) existed. Run against the real engine it always failed with "device: missing field `id`": the route reads the body as a whole device (`id`, `tags` have no defaults), and the dialog sent only the form's fields. The route also answers `ok: false` with no `error` for a device that answered but whose tags did not read, which the dialog showed as an empty message.

**Decision.** The dialog sends the form plus `id` (`<channel>/<name>`) and `tags` (the device's own tags when editing, none for a new device). A report with `tags: 0` says the configuration is valid and nothing was read (a new device has no tags to read, so the dialog does not claim the connection works). A report without an `error` is summarised from its tag qualities: "0 of 7 tags could be read (bad_config 7)". Checked with Playwright against a running engine on a copy of the quickstart config: simulator device with its tags works; the same device pointed at a closed Modbus port reports `bad_config 7`; an unknown driver shows the engine's own 422 text; a new device with no tags gets the no-tags message; nothing is stored (the device list is unchanged).

**Open.** Testing a new device needs a tag to be meaningful; the tag dialogs (after core's #311) can offer one.

## D-172: a test fails the build when a conflict marker is committed

**Context.** Merging `main` into long-lived branches left the markers of an unresolved README conflict in the file, and the merge reached `main` (fixed in #336) because no check looked at documentation.

**Decision.** `opencap-core/tests/no_conflict_markers.rs` walks the repository (not `.git`, `target`, `node_modules`) and fails on any text file with a line that starts with seven `<` or seven `>` and a space. It runs in the normal Rust test job, so every PR is checked, documentation included. The detector is itself tested, and the file builds the markers at run time so it does not contain one.

`.gitattributes` also sets `docs/decisions.md merge=union`: the log is append-only, so when two branches both append, git keeps both sides instead of stopping on a conflict (the numbers still have to be distinct; check them after a merge).

**Rejected.** A separate CI step with `git grep`: it would need a second place to maintain, and a Rust test also runs on a developer's machine.
## D-167: the `operator` role and one name per token (RFC 0002, step 2 of the writes build order)

**Decision.** `api.tokens[].role` takes a third value, `operator`, besides `viewer` and `admin`. An operator reads like a viewer and is the role the value-write routes will accept on tags whose grant lists it (RFC 0002 §4; `admin` counts as the RFC's `engineer`). In every build today it can change nothing: a write method answers 403 `token 'x' has role operator: read-only`, `whoami` says `operator` and `config_writable: false` with a reason. A principal is its **token name**, so the start-up check now also refuses two tokens with the same name (`api tokens: two tokens are named 'x'; each needs its own name`), and so a token named `default` next to the legacy `api.token_env` token; before, only equal secrets were refused. This is what lets the two-person rule mean two people: one name cannot approve its own request with a second token. The audit line's `role` and the refusal text use the one `role_name`.

**Not done.** `schema/poller.schema.json` still lists `viewer` and `admin`: it is generated from the Python models and its drift test would fail on a hand edit; it gains `operator` when the Python models are removed. No route yet checks the operator role (no write route exists); a role per tag is part of the grants schema (step 3).

## D-174: the event log source is registered with `reg add`, not by the first `eventcreate` (Windows CI, follows D-169)

**Context.** `windows_service_installs_runs_stops_cleanly_and_uninstalls` failed on Windows with `eventcreate /SO opencap-engine /ID 1 ...: ERROR: Access is denied.` The D-169 diagnostics showed the process elevated (High mandatory label) and the source key present after the failure. So it was not a rights problem: `eventcreate` on an unknown source creates the key and then writes the event in one command, and the failure left the key behind. The old code treated "the key does not exist yet" as the signal to call `eventcreate`, so any failure of the combined step failed `service install`.

**Decision.** `service install` creates the source itself with `reg add` (`EventMessageFile` = `%SystemRoot%\System32\EventCreate.exe`, `TypesSupported` = 7: the values `eventcreate` writes), only when the key is missing, and a failure there is the install error with the full output, the integrity level and the key state. Events are written with Windows PowerShell's `Write-EventLog` (the text through an environment variable): the first CI run showed that `eventcreate` refuses a source it did not register itself ("Source parameter is used to identify custom applications/scripts only"). The "installed" event is best effort: a failure is printed and does not fail the install. `service uninstall` deletes the key (unchanged; a missing key is fine). The smoke test runs `service uninstall` before `service install`, so a key left by an earlier run cannot decide the result, and the existing guard cleans up afterwards. No retry.

**Not shown.** The original failure was never reproduced here (Linux); this removes the step that failed. The Windows smoke test checks that the install, the started and stopped events and the uninstall work with the new registration, and its result on this PR is the evidence.

## D-180: stale Python references removed after the Python deletion (cleanup)

Fixed where a user or a build would trip over them: `config/poller.yaml` loses the `plugins:` block (D-170 makes the key an error); `demo/run_demo.sh` and `demo/README.md` run `opencap-engine` instead of the Python package; `NOTICE` names the vendored Alpine files at `engine/ui/vendor/`; the env-file example makes a token with `openssl`; the loader's "devices.json not found" message no longer tells the user to run an importer the Rust engine does not have; the stale `docs/getting-started`, `docs/how-it-works` and `docs/contributing` pages (README includes, excluded from the site) are deleted, and with them `mkdocs-include-markdown-plugin` goes from `docs/requirements.txt` (the strict build was checked in a clean venv without it); `plan/architecture.md` states the Rust-only rules. History (ADRs, RFCs, decision log entries, the architecture write-up) keeps its Python wording on purpose.

## D-173: tag writes run the device's driver planner before they store anything (UI tag-dialog live test)

**Context.** The UI's tag dialog showed that `POST /devices/{id}/tags` stored `not an address` on a simulator device; the tag was `bad_config` only after a reload.

**Decision.** `POST`, `PUT` and `PATCH` on a tag now plan the changed device with its real driver (`registry::plan_device`, the same code the poller runs) and answer 422, with the driver's own message and `loc: ["tags", "<name>"]`, when a tag they touch is invalid: an address the driver cannot parse, an area it does not know, a dtype the address cannot serve (`string` without a length on Modbus). Nothing is stored and no audit line is written. Tags the request does not touch are not checked, so a device that already has a bad tag can still be edited. The engine offers the check to the API through `EngineView::check_device_tags` (default: no check, as in tests without drivers) and the writer takes it as a closure (`ConfigWriter::with_tag_check`). An unknown `dtype` is refused by the model check, as before.

Seen on a live engine: a Modbus tag `hello` and `999999`, a Modbus `string` with no length, a Logix symbol `4x bad[` and a simulator `not an address` were all 422 and left `devices.json` unchanged; `400001`, `Program:Main.Pump_RPM` and `SINE(...)` were stored.

**Not done.** Reachability is not checked (that is `POST /devices/test`), nor is a tag name against the driver's own rules beyond what `plan` does.
## D-181: CI runs the heavy jobs less often (owner order: cut CI time and cost)

**Decision.** Measured first (the table is in `docs/ci.md`): `release.yml` PR dry runs averaged 44.6 job-minutes (20 of the last 20 runs, triggered by any `engine/Cargo.toml` change), `desktop.yml` 13.0 (triggered by any `engine/**` change), `rust-engine.yml` 9.2 (Windows 5.6 of it). Changes, workflows only, no test skipped or disabled: (1) `desktop.yml` on PRs only for `desktop/**` and its own file; still on every push to main and in the release run; (2) the Windows job of `rust-engine.yml` on PRs only when a new `changes` job finds Windows-specific code, platform crates, a manifest, a build script, `desktop/` or `deploy/windows/` in the diff, or the PR has the label `windows`; always on main and in the release run; (3) the release dry run on PRs builds the Linux binary and the amd64 image only (no repeated engine checks, no desktop, no arm64, no Windows binary, no asset-set check); the full dry run runs nightly (new `schedule`) and on tags, and `rust-engine.yml` loses its own cron because the release run calls it; (4) concurrency with cancel-in-progress on every PR run (added to `desktop.yml` and `licenses.yml`), `CARGO_INCREMENTAL=0` in `desktop.yml`; (5) `Rust licence gate (cargo-deny)` still reports on every PR; (6) docs- and README-only PRs already ran only the docs build, the licence gate and the action pins. `cargo nextest` was not adopted (one 65 s test binary dominates a 1.6 minute step). Estimated saving: 81% of the job-minutes of an engine-source PR, about 70% of one that touches a manifest.

**Risk.** A PR that changes behaviour on Windows only in code the filter does not recognise passes its PR checks and is caught on main (the push run) or in the nightly run; the label `windows` forces the job. The first PRs after this one are the check of the filter.

## D-176: `GET /api/v1/drivers`, `/drivers/{name}` and `/project/schema` (Rust gap 1)

**Decision.** The three routes of the contract are served (viewer). The driver catalogue is the file `engine/crates/opencap-drivers/catalogue.json`, embedded in the crate: per driver the transport, `supports_identity`, `supports_browse`, the JSON Schema of `Device.params`, the dtypes and address examples. It was generated once from the Python driver classes (`catalogue.py`, now deleted), with an `omron_fins` entry written from `docs/drivers/omron-fins/index.md`, and is edited by hand with a driver's params from now on. Tests check that every `KNOWN_DRIVERS` name has exactly one entry and nothing else does. The list and the entry show only drivers compiled into the build (`compiled_in`); the API reaches them through `EngineView::drivers`, so the API crate does not depend on the drivers. `/project/schema` is built from the frozen `schema/project`, `devices_map` and `overrides` files (each schema carries the document's `$defs`, so its `$ref`s resolve), so it cannot drift from what the loader accepts (`schema_drift`).

**Not done.** Python also checked a device's `params` against the driver's schema on a device write (422 under `params`); the Rust device writes still only load the result. That check can use this catalogue and is a separate change.
## D-175: write grants are schema and validation only (RFC 0002 §4, step 3 of the writes build order)

**Decision.** The tag `write` block and the device `writes` block of a project v2, and the node's `writes` section (`node.yaml` / `poller.yaml`), are part of the configuration models, the frozen schemas (`schema/project.schema.json`, `node`, `poller`) and the conformance fixtures (`tests/conformance/config/`). They are validated at load (`opencap-core::config::grants`): roles, interfaces, `min`/`max` for numbers, `max_length` or `allowed` for strings, `allowed` matching the dtype, `max_step` positive, `max_per_minute` 1–600, `two_person` only for interfaces that can confirm, interlocks as `TAG == value` / `!=` joined with `&&` on other tags of the same device, an enabled tag, a driver in `WRITE_DRIVERS` (`modbus_tcp`, `ab_logix`, `simulator`: the steps that add the `Writer` implementations keep this list in step), a scale that can be inverted, and `writes.identity` (an object or `"none"`) when a device enables writes. The node section refuses `audit_retention_days` under 365 and a maintenance window over 8 hours. A **v1 project refuses every grant** (`DevicesFile::validate`), so neither an import nor the v1 config API can create one (§14.2); grants are edited in `project.json` by file, as the design note says.

**No effect on the engine.** There is no write path in this build. Each grant adds one load warning ("this build has no write feature; the write grant is ignored"), plus one when the node does not list its interface. A node with `writes.enabled` and a grant whose interface the node does not list does not load. The `writes` key of a node file is left out when serialized while it is the default, so files and API answers of nodes that never use it do not change.

**Not done.** `WRITE_DRIVERS` is a list of names, not a check against a `Writer` implementation (steps 4–6). The interlock text is parsed only for its shape and tag names; evaluating it is the pipeline's job (step 4). The pinned identity is not compared with anything yet.

## D-190: the write pipeline, the confirmation state machine and the REST routes, behind the `writes` feature (RFC 0002, step 4 of the writes build order)

**Decision.** `opencap-core::writes` (compiled only with the cargo feature `writes`, which is in no `default` and not in the release build) holds the one pipeline every write goes through: `Writer` (a capability separate from `Driver`, reached through `Driver::as_writer`, `cfg`-gated), `WriteFrame` (its only constructor is `pub(crate)`, so a driver can send only a value the pipeline approved), `validate` (RFC 0002 §5: exact type, range refused never clamped, inverse scaling with the raw range, allowed set), `interlock` (`TAG == v && X != w` on good values no older than 2 × their scan), `limits` (sliding minute per tag, device, principal, node; suspension), and `WriteService` (checks in the order of the design note §4, preview and token, two-person approval, kill switch, maintenance windows, audit before and after the wire, read-back). The REST routes are in `opencap-api::writes_api` (also feature-gated), the poller is the `WriteHost` (`opencap-engine::runtime`), and the simulator driver is the only `Writer` yet (it stores the value and gives it back; `params.fail_writes` and `params.no_answer_writes` make it fail for tests). Modbus TCP and Logix writers are steps 5 and 6; `WRITE_DRIVERS` stays as step 3 set it.

**Deviations from the design note, and why.**
- The routes are `POST /api/v1/writes/request` (answers the preview, `202 pending`, or the outcome), `/{id}/confirm`, `/{id}/approve`, `/{id}/cancel`, `GET /api/v1/writes[?state=]`, `GET /api/v1/writes/{id}`, `GET /api/v1/writes/status`, `POST /api/v1/writes/off`, `POST /api/v1/writes/maintenance[/close]`, not the `devices/{id}/tags/{tag}/write` shape of the note's §7: one request id for every confirmation mode keeps the state machine in one place, and the lead asked for routes under `/api/v1/writes`. There is still no route that turns writes on.
- A `write.request` line is written when a preview or a pending request is created, `write.sending` right before the wire (the "pending" line of RFC §10; if it cannot be written nothing is sent), `write.done` with the outcome. Refusals are `write.refused`, expiry and cancel are `write.cancelled`. The approver is a field of the `sending` and `done` lines, not a line of its own.
- The idempotency keys are rebuilt at start-up from the `write.request` lines of the last `idempotency_hours` of the audit file, so a restart does not reopen a replay window. A request time outside ±60 s of the node's (`Date` header) is refused as a replay.
- The current value of the tag must be good and no older than 2 × its scan period for **every** write, not only when `max_step` is set (RFC §14.8: no write while the current value is stale or bad).
- Rate limits are looked at when a request is made and used (counted) just before the wire; a refused request does not use up a limit, but counts towards the client's suspension.
- The shared `AuditLog` instance: the hash chain has one head, so the engine builds one `Arc<AuditLog>` and gives it to the configuration API and the write service (`ApiOptions.audit_log`). Two instances on one file would break the chain.
- `operator` tokens may POST to `/api/v1/writes/*` in a build with the feature (the guard asks `Auth::principal_for` with the path); every other POST stays admin only. Without the feature the guard is byte for byte what it was (a test checks an operator is refused and an admin gets 404).
- A maintenance window is held in memory: a restart closes it (the safe direction). The kill switch is the file `writes.disabled` in the config directory, checked with a `stat` on every request.
- No `opencap writes on|off|status` CLI yet; deleting the file is the way back on, and the audit shows the switch (`write.killswitch`). The CLI and the UI come with step 7.

**Tests.** `opencap-core/tests/writes_pipeline.rs` (22 tests: every layer alone gives its reason and **zero frames**, all 2^6 combinations of six layers give a frame iff all are on, token binding and single use, expiry with an injected clock, two-person incl. same-principal refusal, kill switch in flight, replay surviving a restart, outcomes `unknown`/`failed`/`not_sent` with exactly one frame, read-back mismatch, fail-closed audit, maintenance cap, rate limits and suspension); unit tests of `validate`, `interlock`, `limits`; `opencap-engine/tests/writes_e2e.rs` runs a real `opencap-engine run` on a copy of `quickstart/config-sim` as a project v2 with an admin, two operators and a viewer and drives single and two-person writes, the kill switch across a restart and the off-by-default layers; `no_write_in_driver_trait.rs` now says the `Writer` capability exists only under `src/writes/`; `opencap-api/tests/writes_gate.rs` pins the default build. CI runs clippy and the tests of the changed crates once more with `--features opencap-engine/writes`.

**Not done.** Modbus TCP and Logix writers, the counting-proxy layer matrix on the wire (steps 5 and 6), the UI, `opencap writes` CLI, SIGUSR2, `confirm: two_person` cancel on failover (the pipeline refuses at approval when the node is standby; the engine has no failover hook to call `cancel_all` from yet).

## D-177: `opencap-engine import-kep`: the KEPServerEX JSON importer in Rust (Rust gap 2, first part)

**Decision.** `opencap_core::config::kep_import` is the port of the Python `config/kep_import.py`, and `opencap-engine import-kep project.json [-c config] [--reports reports]` runs it: `devices.json` is overwritten, `devices_map.yaml` only gets stub entries for new device ids (appended, comments kept; an unsafe layout gets a `devices_map.stubs.yaml` for a manual merge), `overrides.yaml` is written only when missing, and `reports/same_address.csv` and `reports/import_summary.json` are written. Same mappings, wording, counts and heuristics as the Python importer; there is no new crate (the `regex` and `unicode-normalization` crates were already core dependencies; the OPC UA endpoint is split by hand).

**How it was checked.** The Python importer and the Rust one were run on `tests/fixtures/project_sample.json` and on about 700 mutated copies of it (device and tag keys, scan modes, DF1 serial settings, OPC UA endpoints and credentials, reserved and duplicate names, nested tag groups): devices.json (nulls removed), the summary with its problem list and the CSV were identical, except where the Python importer crashed on a malformed value (the Rust one carries on with the default). Existing `devices_map.yaml` layouts (comments, flow style, no `devices` key, empty, invalid, no trailing newline) gave the same file after two imports. The Python output for the sample is kept as `tests/conformance/kep_import/project_sample.expected.json`, which the Rust test reproduces.

**Differences.** The tag lines of `devices.json` are written compactly (as the config API writes them); `null` values inside `params` and `source` are left out (a null meant the default). `--format v2` is not offered, and a directory that already has a `project.json` is refused. **An import never creates a write grant** (RFC 0002 §14.2): the models it builds have none, and a test checks it.

**Not done.** The staged import of the web UI (`/project/import…`, which also takes an opencap export), `tags export`/`tags import` (CSV) and the v2 output. They follow as separate changes.
## D-191: the native Modbus TCP writer, the counting proxy and the `writes` object of `whoami` (RFC 0002, step 5 of the writes build order)
## D-194: the native Modbus TCP writer, the counting proxy and the `writes` object of `whoami` (RFC 0002, step 5 of the writes build order)

**Decision.** `drivers/modbus_tcp/src/write.rs` (feature `writes` only) implements `Writer` for `ModbusTcpDriver`: FC05 for a coil, FC06 for an int16/uint16 holding register, FC16 for int32/uint32/float32 (two registers, in the tag's `first_word_low` and `byte_order_big` order, the exact inverse of the reader), FC22 for a bit in a holding register **only** when the device sets `params.write_mask_register`. Two more device params exist for devices that lack the single-write functions: `write_use_fc15` (a coil is written with FC15) and `write_use_fc16` (a 16-bit register with FC16). They are read from `Device.params` by the writer only, so a build without the feature parses what it always parsed. Refused before the socket (and by `Writer::refusal`, which the pipeline asks first, so the answer is `write.bit_in_word`): discrete inputs, input registers, 64-bit types, strings, arrays, and a bit in a word without FC22. The frame is built only from the address of the `WriteFrame` the pipeline approved (parsed again, so a coil or holding register only). The tokio-modbus write calls are the only ones used; `modbus_read_only.rs` now also pins that `write.rs` sits behind the feature and calls none of `ReadWrite`, `Client::call` and the like.

**Outcomes.** A timeout, a lost connection or an unusable reply **after** the request went out is `Unknown` and the connection is dropped; an exception answer is `Rejected` (502 `write.device_rejected`); nothing sent (not connected, a value that does not fit) is `NotSent`. Never retried. An `Unknown` outcome is settled by the immediate read-back: if the tag reads back the requested value the request is `written` with the wire status "unknown, confirmed by the read-back", otherwise it stays `unknown`.

**The counting proxy.** `opencap-testkit` (new, a dev-dependency only) has a Modbus TCP slave and a TCP proxy that parses the client-to-server direction as Modbus frames and counts them by function code. `writes_modbus_e2e.rs` starts a real `opencap-engine run` against the slave through the proxy and measures: with the node switch, the kill switch, the device switch, the tag's grant or the role off alone, and in each of the 32 combinations of those five, `non_read_frames()` is empty unless all are on, and then it is exactly one FC06. A tag with a grant the driver cannot write (a bit in a word, a discrete input) puts nothing on the wire either.

**`whoami`.** `GET /api/v1/whoami` has a `writes` object in every build: `{built, enabled, kill_switch, interfaces, can_write, can_maintain}`. A build without the feature answers `{built: false, enabled: false, ..., can_write: false}`; `can_write` is true for an operator or admin token when writes are built, enabled and not killed; `can_maintain` for an admin. A client shows write controls from it, and still asks the pipeline whether one value may be written (a tag needs its own grant). This adds a key to the default build's answer; no other behaviour of that build changes.

**Also.** `WriteFrame::unchecked_for_tests` exists for the tests of a driver's `Writer` (a test cannot run the pipeline without a device); a guard test fails the build if a `src/` file outside `opencap-core/src/writes/` names it. The interlock report in the preview prints whole numbers without `.0`.

**Not done.** Logix (step 6). Modbus RTU stays read-only (`WRITE_DRIVERS` has not changed). Nothing is validated on a real PLC.
## D-191: the web UI write dialog, writes panel and kill-switch control (RFC 0002 phase 1, UI step)

**Decision.** The UI offers writes only when `GET /api/v1/writes/status` says the engine is built with them and has them
on (404 or `built: false` gives an honest "no write support" state and the old read-only wording). All write wording lives
under the `writes.` key prefix of `en.json`; the `ui_strings` "never offers a PLC write" test skips exactly those keys and
still scans the rest of the bundle. A write is two steps (preview, then the value typed again with the token), two-person
requests wait in a panel where another principal approves, and the kill switch can be pulled from the UI but never undone.
**Browsers cannot set `Date`**, so the write request route accepts `X-Request-Date` (same format, same ±60 s) when `Date`
is absent; the UI sends only that. The UI hides nothing the engine would allow and allows nothing it would refuse: every
refusal is shown with the engine's reason code.

## D-192: a browser client sends the request time in `X-Request-Date` (follows D-190)

**Decision.** `POST /api/v1/writes/request` takes the request's own time (the replay window of ±60 s, RFC 0002 §9) from `Date`, or from `X-Request-Date` when `Date` is absent: `Date` is a forbidden header name for `fetch` and XHR, so a browser drops it, and every write from the web UI would have been refused. Same RFC 9110 format. If both are present they must be the same instant, otherwise the request is refused (`write.bad_request`); neither present or an unparsable value is refused too. The ±60 s check and the `Idempotency-Key` rule are unchanged.

## D-182: RFC 0006 (output streams) is drafted, docs only

**Decision.** `docs/rfc/0006-output-streams.md` proposes output streams (select, trigger, shape, sink, delivery), the three shaping levels (templates, `jaq`, JavaScript), per-stream outboxes and metrics, the existing MQTT, IoT Gateway JSON and Sparkplug outputs as byte-identical presets, derived tags on the same script engine, the config schema, the REST API (including preview and test publish), the phases P1–P4, risks and a test plan, and a spike to choose the JavaScript engine (Boa first by ADR-0018, `rquickjs` otherwise). It is a draft for the lead and the owner; no code, schema or API changes with it. The number is 0006 because RFC 0003, 0004 and 0005 are already referenced as the redundancy, OPC DA bridge and users-and-roles RFCs. The questions that need an answer are in §15 of the RFC.
## D-179: `overrides.yaml` `serial_ports` is applied by the Rust loader (Rust gap 4, #256 part)

**Decision.** The v1 loader maps a serial device (`ab_df1`, `modbus_rtu`) that is still at `transport: unmapped` through `overrides.yaml` `serial_ports[<params.com_port>]` (case-insensitive key): the transport, host and port are set from the value (`host:port` and `tcp://` are raw TCP, `rfc2217://host:port`, `/dev/ttyUSB0`, `COM3` and `serial://…` are serial; `opencap_core::config::serial_ports::parse_port_mapping`). A device with no entry is **disabled with a warning** (it is skipped, as the Python loader did, instead of trying to connect to nothing); an entry no unmapped device uses is a warning; a value that does not parse is a config error naming the key. A device's own override (`host`, `port`, `params.transport`) still wins, because the override is applied first and the device is then no longer `unmapped`.

**How it was checked.** `parse_port_mapping` reproduces 34 vectors taken from the Python parser (`tests/conformance/serial_ports/port_mapping.json`), and the loader reproduces nine cases of the Python loader on a small DF1 + RTU project (`load_cases.json`: no entry, TCP, lower-case key with RFC 2217, local port, garbage, unused entry, device override, other port, disabled device). Live: an engine with `COM7` and `com112` mapped to two local listeners connected to both and put a Modbus RTU request (`01 03 00 00 00 01 84 0a`) and a DF1 frame (`10 02 …`) on the wire.

**Not done (still open in #256).** The load-time shared-line check (devices on one line must agree on settings), the `modbus_rtu` multi-drop `close_on_timeout` default and the DF1 ACK-timeout derivation; and the mapping for a project v2, which keeps transport, host and port in `project.json`.
## D-178: `opencap-engine tags export` and `tags import`: the KEPServerEX tag CSV in Rust (Rust gap 3)

**Decision.** `opencap_core::config::kep_csv` is the port of the Python `config/kep_csv.py` (parse, render, the same column names, type mapping, tolerances and messages) and `opencap-engine tags export <channel>/<device> out.csv` / `tags import in.csv --driver <name> --out tags.json [--default-type <dtype>]` expose it. The address of each row is checked with the driver's own planner (`registry::plan_device`, a warning when it rejects it), as the Python code did with the driver class. Nothing is written when a row fails; every failing row is listed with its physical line number (quoted line breaks count).

**How it was checked.** The Python reader and the Rust one were run on `tests/fixtures/kep_tags_sample.csv` and about 1 000 mutated copies (junk in every column, duplicated and blanked rows, `\r`, `\n` and `\r\n` line ends, unterminated quotes, a BOM, column names with other case and spaces) for five drivers: the tag list, the warnings and the error lines were identical, except where the Python code crashed (`inf` as a scan rate). The written text and the round trip (40 random tag sets with quotes, line breaks, non-ASCII text and unusual floats) are tested, and a live run exported the quickstart device and read the file back to the same names and addresses.

**Differences.** The `Read/Write` warning no longer cites ADR-0008 (it says an import never writes, RFC 0002). A float that is not a whole number is written in Rust's shortest form (`1e20`, not `1e+20`); it reads back as the same number. **A CSV import never creates a write grant**: `Read/Write` rows become read-only, and a test checks that no tag carries a grant. No new crate (the CSV reader is about 90 lines, with the rules of Python's `csv` module).

**Not done.** A REST route for the CSV (the Python engine had none); the web UI's bulk add uses the tag routes.
## D-193: the native Logix writer, and a ControlLogix simulator of our own (RFC 0002, step 6 of the writes build order; follows D-194, the Modbus writer)

**Decision.** `drivers/ab_logix/src/write.rs` (feature `writes` only) implements `Writer` for `AbLogixDriver` with the CIP **Write Tag** service (0x4D): one request by symbolic path on the connection the driver already has, for a scalar BOOL, INT, DINT or REAL tag whose dtype is bool, int16, int32 or float32, and **only when the controller's own tag list says the tag has that atomic type** (a mismatch is `NotSent`: `write.not_sent`, no frame). Strings, structures, arrays and array elements, 64-bit and unsigned types and a bit of an integer (`Tag.5`, a read-modify-write, RFC 0002 §14.7) are refused, by `Writer::refusal` first (the pipeline asks, so the answer is `write.bit_in_word`) and again in `write`. Write Tag Fragmented (0x53) is not built: a scalar always fits one packet. The driver's read-only refusal is untouched: `Conn::send_connected` still refuses every write service, and the writer has its own `Conn::send_write`, which accepts the one service 0x4D and nothing else. The read guard test now also pins that `write.rs` sits behind the feature, names no other write service, and that `conn.rs` still names none. A CIP error status is `Rejected`; no answer, a lost connection or an unusable reply after sending is `Unknown` and the connection is closed. Never retried.

**Why not `ab_server`.** The task named "the AB simulator in engine/" (`opencap-ab-server`, libplctag's `ab_server`). The Logix driver cannot talk to it: `ab_server` has no List Identity (the driver's first request after RegisterSession), no tag-list service (0x55, which the driver uses to learn tag types, and without which it cannot read), no Get Attributes All, and it answers a RegisterSession with a non-zero sender context (the driver's counter) with encapsulation status 1. So the existing PCCC/SLC test of that crate is the only user, and for this driver `opencap-testkit` has `LogixSim`: List Identity, RegisterSession, Forward Open and Close (standard and large), the tag list, Read Tag, Multiple Service Packet and Write Tag on scalar BOOL/INT/DINT/REAL tags, with write faults (reject with a CIP status, store and never answer, store and drop the connection, neither store nor answer). `CountingProxy::start_eip` counts CIP services at the top level and inside a Multiple Service Packet (the Connection Manager's Forward Open and Close are not counted), so "no write frame" is measured on the wire as for Modbus. `opencap-ab-server` is not changed, so the Windows job is not forced on by this step.

**Tests.** `drivers/ab_logix/tests/logix_write.rs` (request bytes, refusals by shape, each scalar type with exactly one 0x4D, type mismatch and unknown tag with no frame, rejection, lost answers) and `opencap-engine/tests/writes_logix_e2e.rs` (a real `opencap-engine run` through the proxy: every layer alone, all 64 combinations of six layers incl. the identity pin: a Write Tag appears iff all are on; outcomes and the audit trail). The Modbus and Logix writers are the only ones; `WRITE_DRIVERS` is unchanged.

**Not done.** Micro800 (the writer does not tell it apart from a Logix and nothing tests it: the simulator is a ControlLogix), the web UI, `opencap writes` CLI, SIGUSR2. Nothing is validated on a real controller.

## D-195: the writes threat-model pass: seven small fixes and the open gaps (RFC 0002, hardening)

**Decision.** [docs/plan/writes-threat-model.md](plan/writes-threat-model.md) lists every way a write could reach a PLC unintentionally, the test that proves each closed, and the gaps that stay open (the one to act on: **no fence between two nodes** until ADR-0012 is built, so writes are enabled on one node per plant). The pass found and fixed: a race on the `Idempotency-Key` (check, then store: now reserved when checked, released only if the request is not accepted); a kill switch that failed open when `writes.disabled` could not be created (now held in memory, the answer says `persistent: false`); `writes.audit_retention_days` ignored by the audit log (now honoured, never below 365); a reload that changes `writes.enabled` invisible in the log (now a `write.node_state` line, also at start-up); a removed last audit line undetectable (`audit_head` in `GET /api/v1/writes/status`); two-person identity compared case-sensitively (now not); and no test that the API cannot create a grant in a v2 project (added), nor that production code never builds one (`no_grants_from_code.rs`) nor that the MQTT publisher never subscribes (`no_mqtt_subscription.rs`).

**Flakes.** The `--features writes` suite was run ten times concurrently three times: clean before the fixes, one failure in ten after them (a start-up race of the test helper for the API port, not a product fault; fixed), clean after that.

## D-196: the serial line rules of #68 in the Rust engine: shared-line check, RTU multi-drop close, DF1 timing warning

**Decision.** The three rules still open in #256 are applied.
1. **Shared-line check at load** (v1 and project v2): the enabled serial devices (`ab_df1`, `modbus_rtu`; channel and device enabled) that reach the same port or gateway must agree on the driver, the line settings (`baudrate bytesize parity stopbits`) and, for `ab_df1`, `error_check`. The error names both devices, the line and the setting (`S/A and S/B share the line tcp 192.0.2.50:4001 but differ in line settings (9600 8N1 vs 19200 8N1); devices on one line must use the same line settings`), the same text as the Python engine. Unmapped or invalid endpoints are skipped (reported elsewhere). The check lives in `opencap-serial` (`line_check`); `opencap-core` cannot see the drivers, so the loader has a registry of driver checks (`loader::register_load_check`) and `opencap_drivers::register_load_checks()` adds the serial check, called first thing in `main` (a load without it, as in the core tests, skips it).
2. **`modbus_rtu` multi-drop:** when `close_on_timeout` is not set in the device, a timeout closes the line only when the device is alone on it; several units on one line keep it, so one silent unit does not reopen the line under the others. An explicit `true` or `false` always wins.
3. **DF1 `timing_warning`** (it existed in `ab_df1` but nothing called it): an explicit `ack_timeout_ms` that leaves no room for the `enq_retries` is a load warning with the suggested value. Unset (auto) is never warned.

**How it was checked.** The three message texts match the Python functions run on the same devices. Unit tests for the line check (agreement, each setting, driver, error_check with spaces and case, host case, serial paths, unmapped, disabled), four loader tests in the engine crate (v1 mismatch, agreeing and separate lines, disabled device and channel, DF1 timing, project v2), and two serial-slave tests for the close rule (multi-drop keeps the line and the line is not reopened; alone it still closes; explicit values win). Live: two units on one mute gateway, 8 s: unset gave 2 connections and 18 requests (both units kept polling), `close_on_timeout: true` gave 11 connections (one reopen per timeout); `opencap-engine check` on two devices with different baud rates exits 1 with the message above.

**Not done.** The Windows-only serial path check and the DF1 `stale_dropped` counter in the UI are not part of this change; the project v2 `serial_ports` mapping is not needed (a v2 project holds the transport itself).

## D-210: JavaScript engine for stream scripts and derived tags is rquickjs (QuickJS), not Boa (RFC 0006, spike)

**Decision.** RFC 0006 level 3 shaping and the derived tags run on **rquickjs 0.15 (QuickJS)**, wrapped in one module behind a small trait (`compile`, `call`, limits), with the hardening prelude (no `eval`, no `Function`, no dynamic-code constructors), a wall-time interrupt, a memory cap, a stack cap and an output cap, on a dedicated thread pool, a fresh context after any limit error. Boa stays the pure-Rust fallback once it can enforce the same limits; the spike workflow is kept until P3 so it can be re-run against new Boa releases.

**Why.** The spike ([docs/spikes/js-engine.md](spikes/js-engine.md), CI on Linux x86-64, Linux arm64 and Windows MSVC, all green) found Boa 0.22 has a loop budget and a recursion limit but no wall-time interrupt and no memory cap: a memory bomb, a big array and a catastrophic regex ran for 20 s until killed, and a 1 GB string aborted the process. QuickJS stopped all of them inside the process in under 60 ms. QuickJS is also 6 to 10 times faster on the realistic workloads (W1 0.33 vs 1.9 ms per call, W2 2.6 vs 16 ms on Linux; Boa misses the W2 budget on arm64 and Windows) and its binary is about 14 MB smaller. Language support is identical on the probes (25 of 28, same three gaps).

**ADR-0018.** The order "Rust crate before FFI" gives way here because the pure-Rust crate cannot meet RFC 0006 section 12 (CPU, wall, memory limits), a security requirement. Licences: rquickjs MIT, QuickJS MIT; 12 crates; needs a C compiler at build time (bundled SQLite already does). The crate goes through the engine's `cargo deny` gate when it is first added (ADR-0007).

**Not done.** No stream code yet (only the first step of RFC 0006 was authorised); the RFC 0006 section 15 answers are recorded in the RFC itself.
## D-200: the script editor for output streams: Monaco in an isolated editor document (IDE spike)

**Accepted** (lead, on the owner's delegation: "do what's best and easier for users", "rich embedded IDE"): Monaco, served as its own document `/ui/editor.html` with its own CSP, in a same-origin iframe; files embedded gzipped and served with `Content-Encoding: gzip`; lazy-loaded when the editor opens. CodeMirror 6 stays the documented fallback. No engine code until the core worker's script API exists. Spike in `engine/ui-spike/ide/`, result and numbers in `docs/plan/ide-spike.md`. Both Monaco and
CodeMirror 6 were run under the engine's exact CSP with the same page. Monaco gives type-aware IntelliSense, signature help,
type diagnostics and format-on-save from the script API's `.d.ts`; CodeMirror 6 is 20 times smaller (0.54 MB against 11.9 MB raw,
0.18 MB against 2.85 MB gzipped) and needs only a style nonce, but all its intelligence is hand-written. Monaco needs
`style-src 'unsafe-inline'` (and no `blob:` workers when started with `getWorker`), so it goes in its own document
(`/ui/editor.html`, own CSP, same-origin iframe) and the main UI's policy stays as it is. Files are embedded gzipped. Licences
to record when the bundle is vendored (and in `NOTICE`, which lists vendored files): Monaco editor (MIT), the TypeScript compiler
inside `ts.worker.js` (Apache-2.0), the codicon font (CC-BY-4.0, attribution required), plus what `ThirdPartyNotices.txt` of the
monaco-editor package lists. Not verified in the spike: Monaco's hover tooltip (my automated probe missed the word); signature
help, type diagnostics, completion, format and the diff editor were. Reversible: the page runs on both editors through one adapter.


## D-211: the script API definition `schema/opencap-script.d.ts` is the source of truth (RFC 0006, P1 step 1)

**Decision.** The TypeScript definition of the stream and derived-tag script API is published first, as `schema/opencap-script.d.ts` (RFC 0006 section 9.3 made exact), so the UI worker can build the editor (IntelliSense, diagnostics) against it before any engine code exists. It declares `Sample`, `Frame`, `Message`, `Ctx` (`now`, `stream`, `tags`, `state`, `log`, `units`, `text`, `emit`), the entry point `export default function shape(frame, ctx)` and `export function derive(inputs, ctx)` for derived tags. The script host later serves the file at `GET /api/v1/scripts/api.d.ts` and enumerates the global object of a context against it (RFC 0006 section 9.5). The UI worker's draft under `engine/ui-spike/ide/` (globals `tags`, `trigger`, `emit`, `skip`) is superseded by this file: the entry point is a function with `(frame, ctx)`, as in the RFC, not ambient globals.

**Additions to the RFC text.** `ctx.text` (`utf8Encode`, `utf8Decode`, `hex`, `base64`, `fromBase64`), because the engine has no `TextEncoder` (spike, D-210); `Sample.value` is an object for an `event` sample; `Message.payload` may be a `Uint8Array`; `derive` for a multi-line derived tag. 64-bit integers are `bigint`.

**Checks.** `tests/script_api_dts.rs` (entry points present, trigger kinds equal to RFC section 4, no member that writes, sets, fetches or times, `state` the only mutable context member, no imports); the file also passes `tsc --strict`.

**Not done.** The script host, `GET /api/v1/scripts/api.d.ts`, the global-object allow-list test (P3); the stream model, config schema and shapers follow as separate PRs.

## D-213: the stream model in the config: `streams` in project v2, `connections` and `streams` in the node file (RFC 0006, P1 step 2)

**Decision.** `config/streams.rs` adds the types and the validation; nothing runs. `project.json` v2 gets `streams[]` (id, name, enabled, `select`, `trigger`, `shape`, `sink`, `delivery`); `node.yaml` / `poller.yaml` get `connections{}` (type `mqtt` only in P1) and `streams` (master switch, `max_streams`, `max_selected_tags`, `outbox_dir`, `script` limits). All structs refuse unknown keys, so a stream cannot carry a password, token or host: it names a connection, the connection names an environment variable (RFC 0006 §6, §10.1). Frozen schemas `project`, `node`, `poller` are extended; conformance fixtures `project_streams`, `node_connections` and 15 invalid ones are added; the drift test covers them.

**Rules at load.** Project-only (`ProjectV2::validate`): slug ids, unique, `_` reserved for presets; select patterns (no empty level, `**` a whole level, known events); trigger floor 50 ms, deadband, batch needs a window or a count, `any_of` of 2 to 8 and not nested; shapes non-empty, script file only `scripts/<name>.js` with no `..`, `preset` refused; MQTT topic without `+`, `#`, `$` first, empty level; delivery ranges. With the node (`finalize_project`): the sink's connection exists and is an `mqtt` one (the message names the known connections), stream count within `max_streams`. One warning per enabled stream says this build does not run streams. Template and `jq` **syntax** is not checked yet (the shapers come with their engines in the next PRs); the file stays valid either way.

**Not done.** The select matcher, trigger logic, template shaper, outbox, MQTT sink, REST CRUD and metrics (next P1 PRs); HTTP, file and other connection and sink types (P2); `derived` (its own spec, #55); the `scripts/` directory in the revision and export (P3).
## D-212: the script editor, step 1: Monaco vendored, its own document and CSP, typed by schema/opencap-script.d.ts (follows D-200)

**Decision.** `engine/ui/editor.html` (+ `editor.js`, `editor.css`) is the editor document, served with its own CSP
(`style-src 'self' 'unsafe-inline'`, `worker-src 'self'`, `frame-ancestors 'self'`, `X-Frame-Options: SAMEORIGIN`); every
other file keeps the strict policy and `DENY`. The pages that edit scripts embed it in a same-origin iframe (made by script,
because the CSP build of Alpine does not evaluate expressions on an `<iframe>` element) and talk to it over `postMessage` with
an origin and source check on both sides. Monaco 0.58.0 (editor core and the JavaScript/TypeScript service only) is built by
`engine/ui-vendor/monaco/build.sh` and committed gzipped under `engine/ui/vendor/monaco-0.58.0/`; the engine serves each file
under its name without `.gz` with `Content-Encoding: gzip`, and `Cache-Control: immutable` (the version is in the path). The
typing is `schema/opencap-script.d.ts` itself, compiled into the binary (`include_bytes!`, served at `editor/opencap-script.d.ts`)
and registered as the module `opencap-script`; a script types its entry point with
`/** @type {typeof import("opencap-script").default} */ export default function shape(frame, ctx) {...}`. The TypeScript lib is
`es2020` only, so `fetch`, `setTimeout`, `document` are errors, as they are in the engine. Workers are same-origin files
(`getWorker`), so no `blob:` source is allowed. Step 1 has highlighting, diagnostics, format on Ctrl+S and a scratch page
`#/script` (not in the navigation, nothing stored); streams, the engine's compile check and its preview come with the stream model.
**Cost:** the five gzipped files add 2.85 MB of embedded data to the binary (`include_bytes!` stores them as they are; computed from the file sizes, not from a release build), plus 0.07 MB of licence text; the first load of the editor document pulls
2.85 MB over the wire once, then caches (`immutable`). Monaco's own interface text (menus, quick pick) is English only. Licences: `NOTICE`.

## D-220: the Streams page (RFC 0006 P1, UI step 2), on the streams API of D-215

**Decision.** `#/streams` lists streams and `#/stream/<id>`, `#/streamnew` edit one; the shape tab *JavaScript* is the Monaco
editor of D-212 in the same iframe. The page uses the core worker's contract: `GET /api/v1/streams` gives `{revision, streams: [StreamSpec], total, supported}` with
the revision as `ETag` (`supported: false` on a v1 project: the page says it needs a project v2); `POST /api/v1/streams` (a
`StreamSpec`), `PUT` and `DELETE /api/v1/streams/{id}` with `If-Match: "<revision>"`, admin only; `412`/`428` mean stale;
`422` carries `{detail: [{loc: ["streams", "<id>", field...], msg}]}`, shown next to the field (`sink.topic`, `trigger.every_ms`,
`shape.source`, ...); `GET /api/v1/connections` gives `{revision, connections: [{name, type, used_by}]}` (no secrets; without it
the connection is a text field). Write permission in the UI is `whoami.streams_writable` (admin, config directory, v2), not
`config_writable` (that flag describes the v1 file writers and stays false for v2); on the Streams pages the amber "configuration
editing is off" banner is hidden when `streams_writable` is true. The form shows what it can edit and keeps what it
cannot (an `any_of` trigger, a preset shape, a script in a file) and saves it unchanged. Tested in Chromium against a real engine with a project v2
(list, create with a script from the Monaco iframe, a server 422 on `select.include`, duplicate id 409, edit of an `any_of` stream
kept, enable, stale 412, delete, the `used_by` of connections, viewer read-only, the banner on and off). Moving between
`#/streamnew` and `#/stream/<id>` reuses one page element, so the form reloads on `hashchange`.


## D-215: the streams API: the one part of a project v2 the API may change (RFC 0006, P1)

**Decision.** `GET`/`POST /api/v1/streams`, `GET`/`PUT`/`DELETE /api/v1/streams/{id}` and `GET /api/v1/connections`, the contract proposed by the UI worker, served by `config/stream_edit.rs` and `config_api.rs`. Writes are admin only and need `If-Match` (428, 412); the new `project.json` is validated by loading the whole directory with it in place, so the node's connections and `max_streams` are checked too (422 with `loc ["streams", id, ...]`, nothing written); the write is atomic with `project.json.bak`; each change is audited (`stream.create|update|delete`, with the old and the new stream) and an unaudited change is put back; the pending-reload banner follows from the revision as for every other write. Reads are open to any token, like other config reads. `PUT` never creates (404). A v1 config answers `supported: false` and a write is 409. `whoami` gets `streams_writable`; `config_writable` stays false for a v2 project.

**The v2 refusal stays for everything else.** Channels, devices and tags of a v2 project still answer 409 (`read_devices`), so no route can add a write grant or an address (RFC 0002 §14.2); a stream carries no host, user or secret (unknown keys are refused), only the name of a node connection. The contract `api/openapi.json` goes to 1.7.0 (additions only: three paths, `StreamSpec` and its parts, `StreamList`, `ConnectionList`, `Whoami.streams_writable`).

**Not done.** `apply=true` (reload right after the write: no write route does it in this engine yet), `ETag`/`If-None-Match` on reads beyond the ETag header, the preview and test-publish routes (RFC 0006 §11), pause/resume, per-stream metrics, `scripts/*.js` in the revision (P3), the `project.json` `revision` counter (not bumped by these writes, as v1 writes do not bump theirs).
## D-214: `opencap-streams`: select, triggers and frames as pure logic, before any I/O (RFC 0006, P1 step 3)

**Decision.** A new crate `engine/north/streams` (`opencap-streams`) starts with the parts of a stream that need no I/O, so they can be tested to the millisecond and reused by the preview API: **`pattern`** (`*`, `**` as any number of levels including none, `?`, `group:`, `device:`, `event:`; case-sensitive), **`catalog`** (the tags a stream can see, built from the config; `Selector::resolve`; the `tag -> streams` index), **`trigger`** (state machines for `on_change` with deadband from the last *delivered* value, `per: tag|stream`, heartbeat, 50 ms floor that holds and coalesces changes; `interval` with wall-clock alignment and offset; `quality_change`; `event`; `batch` with `window`/`first`/`count`; `any_of`; resync after a bus lag), and **`frame`** (the §5.2 frame and its JSON, quality filter). Time is passed in (`now`), never read.

**Choices the RFC left open.** (1) A wildcard never selects system tags (`_System.*`, `_Statistics.*`, channels starting with `_`); they are selected by `system: true` (the system tags of devices that have a selected tag) or by a pattern with a literal `_` level; `device:` and `group:` follow the same rule. (2) Quality seen by streams is three-valued: `stale` with a value is `uncertain`, a tag never read and every `bad_*` is `bad` (ADR-0006). (3) `quality_change` takes the first reading of a tag as a baseline, not a change. (4) A deadband is measured from the last delivered value, so creeping values are not lost; from zero any move passes; strings and bools are never hidden by it. (5) `batch`: `flush: window` is a fixed grid, `first` opens a window at the first change, `count` flushes every `max_samples` (a `window_ms` there is a timeout for a partial batch); `first` needs `window_ms` (load check added).

**Proof it cannot write.** `tests/no_write_path.rs` walks `cargo metadata`: the crate has no (normal) dependency on a driver crate, `opencap-drivers`, `opencap-plctag-sys`, `opencap-serial` or the AB server, and its manifest has no features (RFC 0006 section 9.5). No new external crate.

**Not done.** The engine task that feeds these from the tag store and the event log, the timer, the shapers, the outbox, the MQTT sink, REST and metrics (next steps).

## D-216: level 1 templates: a restricted in-house renderer, not `minijinja` (RFC 0006 §15 Q4, P1)

**Decision.** `opencap-streams::template` is an in-house renderer (compile once with line and column errors; render with a size limit; no I/O, no environment, no helpers, nesting limit 16), plus `units` (the fixed unit table, shared later with `ctx.units.convert`) and `shape` (`Message`, `TemplateShaper`: payload template + topic template, zero or one message per frame). `chrono-tz` (already in the workspace) is the only addition.

**The comparison (a scratch project, not committed).** The contract of the RFC is the syntax `{{#each samples}}…{{/each}}`, `{{#if quality == "good"}}`, `{{value | round 2 | json}}`, `@index/@first/@last`. `minijinja` 2.24 (Apache-2.0, pure Rust) does not parse it (`{{#each…}}` is "syntax error: unexpected character"); it needs `{% for %}` / `{% if %}`, so using it would change the contract or need a translation layer that has to be exact about strings and nesting. Speed is not the difference: a 100-sample JSON payload (a loop, a filter, a conditional comma) renders in **46 µs** in-house (2 000 iterations, release, one core, with the topic template) against **75 µs** with `minijinja`. Error messages: the in-house ones carry the line and column of the filter or hole and say what the filter wanted (`round needs a number, got text`). Safety: both have no I/O by default; the in-house engine has no function a template can define or call beyond its 13 filters, and a test checks that `env`, `process`, `globalThis`, `constructor` and `__proto__` are plain empty names. One dependency fewer to keep licence-reviewed.

**Behaviours the RFC left open.** Holes are escaped for the content type (JSON string contents, CSV quoting, text as is); `json` writes a literal and is never escaped twice. Outside a loop the first sample's fields are in scope (a per-tag frame needs no loop); `device.name` and `tag.name` are the text itself. A missing name is empty; a list or an object in the text is an error (use `| json`). `round` leaves non-floats alone (a frame mixes types); `scale` and `unit` need numbers. A payload that renders to white space is "nothing to send" (zero messages). A topic that renders with `+`, `#`, NUL, a leading `$` or `/`, or an empty level drops the frame (a tag name must not choose a topic). `unit` pairs and `local` zones are checked at compile time.

**Not done.** The compile check at project load (the loader lives in `opencap-core`, which cannot depend on this crate; the engine task and the preview/validate API call `TemplateShaper::new` and report), the `jq` and script shapers, the preset byte-identical goldens, the engine task, outbox and MQTT sink.

## D-218: the streams task: select, trigger and shape wired to the tag store, the event feed and the clock (RFC 0006 P1)

**Decision.** `opencap-streams::engine::StreamsPlugin` is a north plugin (`NorthPlugin`, agent `streams`) that owns every enabled stream's trigger state and runs as one task: it reads the tag store's change bus (`NorthContext`), an optional feed of engine events (`broadcast::Receiver<EventObs>`) and a timer set to the earliest trigger deadline, and hands each shaped message to a `MessageSink`. It reads only; it has no device, no driver and no write path (`tests/no_write_path.rs` still walks the dependency tree: the new dependency on `opencap-north` brings no driver crate). A `Change::Lagged` rebuilds every stream from a snapshot (frames marked `resync`). The clock is injected (`Clock`), so the tests run on tokio's paused time and a 1-second interval takes no time.

**What is counted.** Per stream (`StreamStats`): `frames` (after the quality filter), `messages`, `skipped` (the shape gave nothing), `filtered` (the quality filter removed every sample), `errors` and the last error with its time (logged once, then at most once a minute). A stream that cannot be built (a template error, `jq` or script shapers not in this build, a preset) is listed in `problems()` with its reason, has stats carrying that reason, and does not stop the others. The mapping from a store change to the streams that selected it is the `tag -> streams` index, built once per layout.

**Event lines.** `parse_event_line` turns an engine log line (`{"event": "device_status_changed", ...}`) into an `EventObs` (fields without `timestamp`, `level`, `event`); other lines are ignored. Feeding it from the log formatter is the runtime step.

**Not done (next).** Starting the plugin from the runtime on start and reload (with the node's `streams.enabled` and `max_streams`), the event feed from the log, Prometheus and system tags for the counters, the outbox and the MQTT sink (so a stream sends), pause/resume, test-publish. Until then no build runs a stream: the load warning "does not run streams yet" stays.
## D-221: the live preview on the stream form (RFC 0006 P1, UI step 3)

**Decision.** The form calls `POST /api/v1/streams/_preview` (admin) with `{stream: <the form as a StreamSpec>}` about 0.7 s after
the last change (one call at a time, a late answer is dropped) and shows the always-200 answer: matched tags and paths, the
frame with `frame_source` (live, synthetic, supplied), the messages (topic, content type, bytes, payload, `utf8` or `lossy`, cut-short
flag), whether the shape gave nothing to send (`skipped`, a boolean), warnings and errors by stage (spec, sink, select, frame, shape). No call is made while the form fails its
own checks (the page says to complete it). An error of stage `shape` with `line` and `col` is sent to the editor document as
`markers` and drawn as squiggles under its own owner, which the editor leaves out of its problems list so the page does not
show it twice. An error whose text says the shape is "not available in this build" (jq and script until their engines land) is a
notice. An engine without the route (404 or 405) turns the preview off for the page with one line saying so. A textarea takes a frame of
your own (a JSON object with a `samples` array) and sends it as `frame`; empty means the live values. Tested against the real route
(live, a faulty template with its line and column, no match, a supplied frame, a malformed frame, the jq and script notices).

## D-217: the stream preview: a dry run that uses the real select, frame and shape code (RFC 0006 §11, P1)

**Decision.** `opencap-streams::preview` and `POST /api/v1/streams/_preview` (admin, a POST like every write route; `_preview` cannot clash with a stream id because ids never start with `_`). Body `{"stream": StreamSpec, "frame"?: Frame}`; the answer is always 200 JSON for a readable body: `ok`, `select` (matched count and paths), `frame` and `frame_source` (`live` from the engine's current values, `synthetic` with null values and bad quality when the node does not poll the tags, or `supplied`), `messages` (topic, content type, bytes, payload text), `skipped`, `warnings` and `errors` located by stage (`spec`, `sink`, `select`, `frame`, `shape`) with `line` and `col` for template errors. A faulty draft is a 200 with `ok: false`, not an HTTP error, so the editor shows every problem inline. Nothing is stored, sent or audited; the files on disk are used (what the node runs after a reload), the values are read from the running engine through `EngineView::device_values`.

**Why a 200.** A preview of a stream under edit is expected to be wrong most of the time; each stage still reports what it could (a template error does not hide the selection or the frame). Only a body that is not JSON or has no `stream` object is a 422.

**Limits of this step.** `jq` and script shapers answer "not available in this build yet" (they arrive with their engines), the event trigger previews a synthetic `device_status_changed` event, system tags have null values in a live preview (their values are not in `device_values`), a frame is cut at 200 samples and a payload at 64 KiB in the answer. `api/openapi.json` goes to 1.8.0 (additions only).

**Not done.** Test-publish (RFC 0006 §11: sends to a real broker, admin, audited, off by a node switch: with the MQTT sink), per-stream pause and metrics.

## D-222: the project import routes have their own request body cap (64 MiB, `api.max_import_bytes`)

**Decision.** The API guard caps every request body at 1 MiB (Python `MAX_BODY`). A KEPServerEX JSON export of a plant is larger (the owner's `poller.json` hit "request body larger than 1048576 bytes" in the import wizard), so `POST /api/v1/project/import` and `/api/v1/project/import/…` get `api.max_import_bytes` (node.yaml / poller.yaml, default **64 MiB**, allowed 1 MiB to 1 GiB, a load error outside it). Only an **authenticated admin** reaches the larger cap (the role check runs before a byte is read, so a viewer's POST is a 403 and an anonymous one a 401), and the body is held in memory up to it. Every other route keeps 1 MiB. The 413 names the cap that applied and, for the import routes, the setting that changes it. Content-Length over the cap is refused unread; a chunked body is counted while read; a refused body is drained only up to 8 MiB (so the client gets its 413), larger ones close the connection.

**Tests.** 2 MiB to an import route passes the guard (Content-Length and chunked), over the cap is a 413 with the number in the message, six other routes keep 1 MiB and the old message, a viewer is refused; a node fixture with the setting and one below 1 MiB.

**Not done.** The import routes themselves are still `501` in the Rust engine (`NOT_YET` in the openapi drift test): the staged import (upload, review report, apply with `If-Match`) is not implemented, so a file under the cap now reaches that 501 instead of the 413. The importer exists (`import-kep`, D-177) and the wizard's contract is `ImportReport` in `api/openapi.json`; wiring them is a separate PR.
## D-230: the Streams page explains project v2 on a v1 node; the engine's own error text is shown verbatim (UI)

**Decision.** On a v1 project (`GET /api/v1/streams` answers `supported: false`) the Streams page no longer ends in one line: it says in plain
words what a project v2 is (one `project.json` with channels, devices, tags and streams, next to `node.yaml` for the node's own
settings), what the node uses now (the v1 files, which keep working unchanged), and that converting keeps the old files as backups and
will be offered on that page as "Convert to project v2" when the engine can do it; the New stream button is hidden there. The
convert flow itself (dry-run diff, confirmation, reload, landing on Streams) waits for the core worker's migration route and is its
own change. A write that fails with 501 now shows the engine's `detail` as it is (the generic "not available in this engine" line
only when the engine gave none); 409, 412, 422 and other messages were already shown as the engine wrote them.


## D-223: deleting a device, channel or tag takes its map and override entries with it, in one atomic write

**Decision.** `DELETE /api/v1/devices/{id}`, `/channels/{name}` and `/devices/{id}/tags/{tag}` no longer answer 409 "has entries in devices_map.yaml or overrides.yaml; removing them is not implemented in the Rust engine yet" (the owner hit it deleting `Plant/PLC1`). `ConfigWriter::run_all` edits `devices.json`, `devices_map.yaml` and `overrides.yaml` together: a device loses `devices_map.devices[id]` and `overrides.devices[id]` (its tag overrides go with it); a channel loses its devices' entries and `overrides.channels[name]`; a tag loses `overrides.devices[id].tags[tag]` (the device's own override stays; an empty `tags` is dropped).

**How it stays safe.** One lock and the `If-Match` revision first (428, 412); the three new documents are validated as models (`DevicesFile`, `DeviceMap`, `Overrides`) and then by loading a probe directory with the new texts as the engine would at start-up (the load's warnings are returned); only the files that changed are written, together (`write_files` puts the earlier ones back if a later one fails), each keeping `<name>.bak`; a file that does not exist is never made up; an audit line that cannot be written puts every changed file back from its old text, so an unaudited delete is not made. The answer's `changes` lists the device (`path ""`) and each removed entry (`{path: "devices_map.yaml: devices.<id>", old, new: null}`), and the audit line carries the same list and every file. YAML files are written with `serde_yaml_ng`, so comments are not kept: the answer has `comments_lost` and a warning, the audit `detail.comments_lost` names the file, the old text is in the file's `.bak` (the behaviour of the map and override routes already).

**Not done.** Renaming a device, a channel or a tag (it must rename the same entries; still a 409 "not implemented"), and a tag *rename* that keeps its override.

## D-231: "Convert to project v2" on the Streams page (UI; withdrawn by D-434)

**Decision.** On a v1 node, an admin sees **Convert to project v2** on the Streams page (everyone else is told it needs an admin). It
calls `POST /api/v1/project/migrate` in two steps: with `{dry_run: true}` (no `If-Match`, nothing written) the dialog shows the
summary (channels, devices, tags, excluded), the file list (`create` with its size, `move` with its `.bak` name) and the v1 and v2
warnings; **Convert now** sends `{dry_run: false}` with `If-Match` set to the dry run's `ETag`. On success the page asks the node
to reload (`POST /api/v1/reload`), asks `whoami` again (what may be written changes), says what happened and shows the Streams page,
which now answers `supported: true`. 412 and 428 mean the project changed since the check: the dialog checks again and says so. Any other
refusal (409 already v2, 404 no devices.json, 422 "would change what runs", v1 does not load) shows the engine's message verbatim
and offers no apply. If the reload fails the page says the project is converted and the reload is to be done by hand. The dialog also shows each created file's source (`from`) and the engine's `same_result` line ("the new files load to the same channels, devices and node settings"). Tested
against the real route on a real v1 engine (quickstart config): the plan, apply, the reload, the Streams page with `supported: true`, the files
on disk (`project.json`, `node.yaml`, three `.bak`), a viewer without the button, and a second run refused by the engine
("project.json exists: this is already a project v2"); the stale-revision and refusal paths were tested against a mock.

## D-224: v1 -> project v2 migration: `opencap-engine config migrate` and `POST /api/v1/project/migrate`

**Decision.** A v1 installation had no way to use streams (they live in a project v2; the UI said "needs project v2"). The Python `config migrate` (ADR-0013, deleted with the Python engine) is ported to `opencap-core::config::migrate`: `plan` loads the v1 layout twice (as the engine would, and **layered**: overrides, map and serial port mapping applied, no default topics, unmapped serial devices left as they are, because a v2 does those at load), builds `project.json` (version 2, revision 1, `generated_from/at` of `devices.json`, channels and excluded) and takes `poller.yaml` as `node.yaml` text (comments kept; `{}` when there is none), then loads the two new files from a scratch directory and **refuses (422, nothing written) unless channels, devices (every field) and node settings equal the v1 load**. It also refuses when `project.json` exists (409), when there is no `devices.json` (404), and at apply when `node.yaml` is already there (409). `apply` writes `node.yaml`, then `project.json` last (until it exists the directory still loads as v1), then moves each v1 file to `<name>.bak` (`.bak.2`... never overwriting a backup); a failure undoes the moves and removes the new files.

**Entry points.** CLI: `opencap-engine config migrate [--config DIR] [--apply]`, a dry run by default, exit 1 on a refusal. API: `POST /api/v1/project/migrate` (admin), body `{"dry_run": true|false}` default **true** (no `If-Match`, writes nothing, returns the report: summary counts, the files created and moved, v1 and v2 load warnings); a real run needs `If-Match` (428, 412), is audited as `project.migrate` (an unaudited migration is undone: files moved back, new files removed) and answers with the new revision as ETag; the change shows as a pending reload. `openapi.json` 1.9.0.

**Not done.** Reloading the engine after a CLI migration (the operator restarts or reloads it); migrating back (rename the `.bak` files, written in the CLI's last line and the docs); moving a project v2's overrides (a v2 has none); the UI button (the UI worker's, against this contract).
## D-225: the staged KEP import API (upload, review, apply, discard) in the Rust engine

**Decision.** The four routes of the import wizard (#33), `501` until now, are served from `config::import_stage` with the report shape the Python engine had and the existing web UI already reads: `POST /api/v1/project/import?stage=true` (upload; admin) answers `{kind: "kepserver", import_id, staged, revision, created_at, expires_at, import_summary, devices_json (summary and devices added/removed/changed with field and tag changes), devices_map (stubs_added, status, created, side_file), overrides, files, warnings, problems, excluded_devices, same_address (at most 500 rows), text (unified diffs of the YAML files), pending_reload}`; `GET /…/{id}` the same report; `POST /…/{id}/apply[?apply=true]` writes it (`If-Match` = the report's revision: 428, 412 when the configuration changed since; `apply=true` reloads right after and adds `reload` or `reload_error`); `DELETE /…/{id}`. Without `stage`, `dry_run` (the default) answers the report and keeps nothing, and `dry_run=false` with `If-Match` writes in one call.

**Privacy and safety.** Staging is `config/.import-staging/<id>/` (0700, `staged.json` 0600 on Unix), never the system temp directory; the upload exists only as a 0600 file the importer reads and is removed before the report is returned; what is kept is the importer's output (environment-variable names, never the credentials: a test checks the sample's dummy secrets are absent). Ids are 32 hex characters from the system random source; anything else is a 404 before a path is built. A staged import is removed when applied, discarded or after an hour (swept on every call). Apply is one atomic write of `devices.json`, `devices_map.yaml` (stubs appended below the existing text, comments kept; `devices_map.stubs.yaml` when appending is unsafe) and `overrides.yaml` (the template, only when missing), each with `.bak`; the load of the new files is probed before and the report carries its warnings; an audit line that cannot be written puts every file back (a file the import created is removed); the audit line is `config.import_kep` with who, files, the diff summary and the stubs. **An import never creates a write grant**: `devices.json` tags have no `write` block (checked), and v1 files cannot hold one.

**Scope.** KEPServerEX `project.json` only (a top-level `project` object). The opencap export format (`GET /api/v1/project`) answers 422 with that said; a project v2 is merged since D-412 (it answered 409 before; the three-way merge of ADR-0013 was not built: migrate to v2 after importing). `kep_import::plan_devices_map` is the CLI's `update_devices_map` split into a pure planner and the writer (the differential tests against the Python importer still pass). Body limit: D-222.

**Not done.** The export format, v2 targets, a timer for the sweep (it runs on every import call and on staging reads).

## D-226: the KEP import in the shape of a project v2 (`import-kep --format v2`; step 1 of the v2 import)

**Decision.** `kep_import::v2_from_import` turns an `ImportResult` into a `ProjectV2` (version 2, revision 1, `generated_from/at`, the devices with `publish.sub_device_id` set to the stub id the v1 flow writes into `devices_map.yaml`, `excluded`, no streams); default topics and unmapped serial devices stay for the load, exactly as `config migrate` leaves them. `write_outputs_v2` writes `project.json` (and a `node.yaml` when neither it nor `poller.yaml` exists) plus the review reports into an **empty** directory and refuses a directory with `project.json`, `devices.json`, `devices_map.yaml` or `overrides.yaml` (a v1 config converts with `config migrate`; re-importing into a project is the merge, steps 2 and 3). CLI: `opencap-engine import-kep --format v1|v2`, default v1 (closes the "v2 output for import-kep" gap of D-177).

**Check.** A differential test imports the sample twice: the v1 files followed by the layered v1 load (what `config migrate` would write), and `--format v2`; the devices are equal field for field, the v2 directory loads, has no `streams` and no `write` anywhere (an import can never create a grant), and an operator's `node.yaml` is kept. The built binary was run on the sample (import, `check`, the second import refused).

**Not done.** The 3-way merge into an existing project (step 2) and its staged API (step 3); `stub` is not a field of a v2 device, so the stubs are named in the summary (`outputs.stubs`) and by the API report to come.

## D-240: `Driver::browse()`, `GET|POST /devices/{id}/browse` and `tags:generate` (DEV-12, API-29, TAG-09, UI-09 backend)

**Decision.** The `Driver` trait gets a read-only `browse(&BrowseRequest) -> BrowseResult` with a default that answers `NotImplemented` ("this driver has no browse service"); issue #173. A browse is a list of nodes (`id`, `parent`, `kind` folder or tag, `address`, `dtype`, `has_children`, `note`) below a `parent`, `depth` levels (1 to 8), at most `limit` nodes (default 5000), so a UI can open one folder at a time. It needs a connected driver and sends nothing that changes a device (`tests/read_only.rs` of the OPC UA driver still bans every write service by name).

**Who browses what.** `ab_logix`: the tag list the driver already uploads at connect (Symbol and Template objects, read services), shown as programs, tags, structure members and array elements (`Pump.Setpoint`, `Levels[2]`, `Grid[0,1]`; at most 1000 elements per array); a browse sends no frame at all (the e2e test counts the wire). Tags with External Access None are left out and counted in `notes`; CIP types opencap cannot read come back as tags without a `dtype`. `opcua_client`: the Browse service (hierarchical references, Objects and Variables) on async-opcua, continuation points followed, and one Read of DataType and ValueRank per level to give each variable a dtype (built-in types only; an array variable is listed but not selectable). `s7`, `modbus_tcp`, `modbus_rtu`: no browse service exists in the protocol (S7 symbols live in the TIA Portal project, Modbus has register numbers only), so they answer with that reason. `melsec_mc`, `omron_fins`, `ab_pccc`, `ab_df1`, the simulator: the default. The catalogue's `supports_browse` is true for `ab_logix` and now `opcua_client`. No new dependency: the OPC UA browse uses the async-opcua client the driver already has (open source first, ADR-0007), and the Logix tag list is our own CIP code (D-076).

**Routes.** `GET|POST /api/v1/devices/{id}/browse` (admin for both verbs: it opens a connection), `POST /api/v1/devices/browse` for a device the new-device wizard has not saved (`{"device": {...}}`). A polled device is browsed over its own connection under its channel's wire lock (one request on the wire, D-015), opened if need be (one attempt); a device that is in the files but not polled, or not saved, gets a one-off worker like `devices/test`. A driver without browse is answered **before** any connect (so a refused connection cannot hide the reason): 409 with the driver's text. 404 unknown device, 422 bad numbers or a device that does not load, 502 the device did not answer. The answer is synchronous: API-29 says "starts a job (API-28)", but the job pattern is not built and a Logix browse is a cache read, so there is no job; a slow OPC UA browse is bounded by a 30 to 300 s timeout. Each tag node the device already reads at that address carries `present: true` and `tag`.

**`POST /api/v1/devices/{id}/tags:generate`.** Adds many tags in one audited change from a `template` (TAG-09) or from `tags` a browse proposed, with `on_duplicate` (`fail` default: 409 and nothing written; `skip`; `replace` keeps the tag's place), an optional `group` prefix and `dry_run` (default **true**). The dry run lists every tag as `new`, `replace`, `duplicate` or `invalid` (the driver's `plan()` reason, the tag model's refusal) and returns the revision to send as `If-Match`; the apply (`dry_run=false`, `If-Match` required: 428, 412) writes the valid tags and reports `added`, `replaced`, `skipped`, `invalid` in `data`; an invalid tag never stops the others, as the manual's tool does. Duplicates are by tag **name**; a new name at an address another tag reads is allowed (the browse marks it `present`, so the UI can leave it unticked). A project v2 answers 409 like every tag write. `api/openapi.json` 1.10.0 (additions only).

**The template** (`opencap_core::config::generate`, pure): `name` with `{n}` / `{n:W}`, `start`, `increment`, `address` parts `{text}`, `{range: {from, to, step, base 8|10|16, width}}`, `{sequence: [...]}` that advance together, `dtype`, `scan_ms`, `description`, `group`, `count`, `unit_bits`. `step: "auto"` is the dtype's size in address units (`unit_bits`, default 16: a Modbus register, a MELSEC or FINS word; 8 for S7 bytes); a string has no size, so it is refused. Different lengths, a name without a counter for more than one tag, a repeated name, more than 20000 tags and unknown fields are refused with the reason. Vectors: `tests/conformance/tag_generate/templates.json`.

**Command line.** `opencap-engine browse <device> [--parent --depth --out]` (a tree, or the proposed tags as JSON for `tags:generate`) and `opencap-engine tags generate <device> template.json` (preview; exit 3 when a generated tag is invalid). Applying goes through the API so it is audited.

**Not done.** Browse of the other drivers (a MELSEC or FINS device has no list service; BACnet, DNP3 and ADS arrive with their drivers and implement `browse()`); OPC UA structure variables and array variables as tags; a second generate mode that renames; rate limiting of the browse routes per host; the UI (the next PR). The Logix browse was proven against our simulator, which serves scalar atomic tags only: structures, arrays and programs are covered by the unit tests over a hand-built tag list, **check on a real controller** (UDT member arrays and BOOL members in particular).

## D-241: the browse, auto-generate, generate-many and address-help dialogs (UI-07, UI-09, UI-10; the UI of D-240)

**Decision.** Four modal dialogs on the project tree page, in the look of KEPServerEX's Configuration tool (left tree, right table, modal dialogs, its labels: "Auto-generate", "Generate many tags"): **Browse tags** (a tree of the device's address space with check boxes, a filter, "in project" marks and a review step with editable names and the dry run of `tags:generate`), **Auto-generate tags** (the same dialog, which reads the whole device (depth 8, at most 20000 nodes), ticks every tag the project lacks and goes straight to the review), **Generate many tags** (the TAG-09 template as a form: name pattern with `{n}`, counter, dtype, scan rate, group and an ordered list of address parts: text, number range with base, step or `auto`, and list; Preview, then Add) and **Address help** (the driver's syntax in words, examples that fill the tag dialog, data types, and Check address). Buttons sit in the table header of a device and in the Edit and right-click menus; Browse and Auto-generate are admin only and disabled, with the driver's reason, for a driver that has no browse (S7, Modbus, ...).

**Where the code is.** `engine/ui/browse.js` is a mixin of `treeView` (`window.opencapMixins.browse(ui)` returns state and methods; `app.js` merges it and hands it the few helpers it needs). It is a new file in the bundle (added to the `FILES` table of `ui.rs`); `ui_strings.rs` now reads it too (every key it uses is in `en.json`, none left over, no write wording). Every call is `GET /devices/{id}/browse` or `POST /devices/{id}/tags:generate`; nothing new in the API. Check address is the dry run of `tags:generate` with one draft tag, so it needs no `tags/validate` route (UI-07 named one; not built).

**Names.** A tag's name comes from where it is in the tree: `Pump` > `Speed` is `Pump.Speed`, an array element keeps its index (`Levels[2]`), `Program:` is dropped (`Main.Count`), characters a name cannot hold become `_`. The names are inputs in the review and are checked again after an edit. Duplicates are by name (D-240); a tag already reading that address is marked "in project" and left unticked by Auto-generate.

**What was run.** `tests/ui/browse_dialogs.js` (Playwright, a real Chromium against a live engine): the Logix simulator of the testkit (`examples/logix_browse_sim`, now with programs and arrays), a second engine serving a simulator device over its OPC UA server, and the engine under test with an `ab_logix`, an `opcua_client` and a `modbus_tcp` device. It browses, ticks a program, array elements and a tag, reviews, applies and reads what the engine saved (and the audit line), auto-generates, browses the OPC UA server down to its variables, checks that Modbus cannot browse, generates six registers (valid, then invalid with the driver's reason, then valid), and checks an address; once in English with the screenshots in `docs/ui/screenshots/browse/`, once in a pseudo language that wraps every string of `en.json` (every visible string and attribute of each dialog must come from the table), and fails on any console error or CSP violation.

**Not done.** UI-08 (the tag picker over the project's own tags, for watch lists, derived tags and alarms; `GET /api/v1/browse` of the project) is another feature and is still planned: the browse tree here is the device's address space, and its markup is not yet a reusable component. Keyboard operation of the tree beyond Tab and Space (arrow keys, type-ahead); a "select by pattern" in the browse dialog.
## D-260: derived tags: the spec (names, functions, quality, DAG, virtual devices), KEPServerEX Advanced Tags adopted or deferred (ROADMAP "Derived / expression tags", RFC 0006 §9.4)

**Decision.** `docs/spec/derived-tags.md` is the contract. A derived tag has an `id`, a `path` `Channel/Device/Tag` (the `Channel/Device` is a **virtual device** that must not be a device of the project: one writer per device, ADR-0005), named `inputs`, a `dtype`, and one of three kinds: `expression` (a JavaScript expression; the plain subset of arithmetic, comparison, logic, `?:` and a fixed function list runs in Rust with no JavaScript context, anything else runs in QuickJS, and the user never chooses), `script` (a function body with `ctx.state`) and `totalizer` (rate times elapsed time, reset on a rising edge, held while the rate is bad, in memory only). Functions on both paths: `avg min max sum count abs sign sqrt pow exp ln log10 round floor ceil trunc clamp scale bit bits between`. **Quality:** by default the worst input quality (good < stale < bad_decode < bad_config < bad_comm) and the expression is not evaluated; `quality: "expression"` evaluates anyway with `null` for bad inputs and `good()`/`quality()` to ask. An evaluation error is `bad_decode`; a tag that cannot be built is `bad_config` and the others run. **Timestamp** is the newest input timestamp. **DAG:** a cycle, a depth above 8 or an unknown input is a load error. The derived task is the one writer; clients cannot write; no `write` grant exists for a derived tag.

**Why.** The tag store, MQTT, OPC UA and the REST values routes are all built around `Channel/Device/Tag`, so a virtual device is the one shape that gives every consumer the tag with no change to them; the same shape is what RFC 0006 §9.4 and the system tags use. A plain-expression fast path matters because most derived tags are `a + b` and must cost microseconds (RFC: "a few µs"), and a JavaScript context per tag would cost 200 KiB each. Choosing the path from the expression keeps the user out of a decision they cannot judge. "Any bad input gives a bad output" is the ROADMAP rule and the safe one for a control room; the `expression` mode is the explicit opt-out. Cycles are refused at load because a feedback loop in a polled system is an oscillator, not a feature.

**KEPServerEX Advanced Tags.** Average, Min-Max (across tags), Math, Complex and Derived are adopted as expressions; bit extraction and scaling as functions; the Totalizer as a kind; the Reference Tag is adapted (an expression naming one input, the alias map TAG-16 is its proper home). **Deferred:** time-window aggregates and a persisted totalizer (both need a crash-safe state store; the streams outbox database is the intended home). **Out of scope:** the Link Tag, because it writes to a device (ADR-0008, RFC 0002 §14). The type names are as the owner's brief and the manual describe them; I had no KEPServerEX install or exported Advanced Tags to check property names against, so the importer (a later step) reads what it recognises and keeps the rest in the report.

**Not done here.** Everything: this is the spec. Config, API, engine and UI follow in D-261 to D-264.

## D-261: derived tags in the config: `derived` in project v2, load rules, `GET|POST|PUT|PATCH|DELETE /api/v1/derived[/{id}]` (openapi 1.11.0)

**Decision.** A project v2 may carry `derived`, a list of `DerivedSpec` (`opencap_core::config::derived`, the shape of RFC 0006 §9.4 with the kinds of `docs/spec/derived-tags.md`): `id`, `path`, `dtype`, `unit`, `kind` (`expression`, `script`, `totalizer`), `inputs`, `expression` / `script` / `rate`+`per`+`reset`, `quality` (`propagate`, `expression`), `trigger` (`on_change`, `interval`). Unknown fields are refused (so a derived tag cannot carry a `write` grant: the model has no such field). **Load rules** (`validate_derived` with the project, `check_derived` in `finalize_project`): the id is a slug, the path is `Channel/Device/Tag`, input names are identifiers that are not words of the language, at most 64 inputs and 10 000 tags, the totalizer names its rate, its unit and optionally a reset that are inputs, a trigger period is 50 ms to a day; ids and paths are unique; **every input is a tag of the project or a derived tag; the virtual device is not a device of the project** (one writer, ADR-0005); the naming rules and the `_` rule of a project v2 apply to the virtual channel, device and tag; **a cycle** (`derived tags form a cycle: a -> b -> a`) **or a depth above 8** is a load error. The load cannot know whether an expression parses (that needs the script engine): a syntax error is found when the engine builds the tag (D-262) and by the API check.

**API.** `GET|POST /api/v1/derived`, `GET|PUT|PATCH|DELETE /api/v1/derived/{id}`: the streams rules (admin, `If-Match` 428/412, one audited atomic write of `project.json` with `.bak`, 422 with `loc` `["derived", id, ...]`, 409 on a v1 config). `PATCH` is an RFC 7386 merge patch of the stored tag; `DELETE` is refused with 409 while another derived tag uses it as an input. The write helper of the streams (`run_streams`) became `run_list(key, ...)`, so both lists share one implementation; a change to `streams` behaves as before (the existing tests pass unchanged). `schema/project.schema.json` and `api/openapi.json` (1.11.0, additive) describe it; the schema-drift test and a new set of conformance fixtures (`project_derived.json`, seven invalid ones for the cycle, the depth, the real device, the unknown input, the id, the reserved word, the totalizer) cover it.

**Why.** Reusing the streams write path means the same audit, revision and atomic-write guarantees with no second implementation to keep in step; the cost is that `PATCH` is by merge patch of the stored JSON, which is the same as every other config write. Checking the project-dependent rules in `finalize_project` (with the channels) rather than in `ProjectV2::validate` keeps validate usable on a project that is still being assembled (the import and the migration build one).

**Not done.** Nothing evaluates a derived tag yet (D-262); the routes edit the file and the change is pending until a reload.

## D-262: derived tags in the engine: a plain-expression path, a QuickJS path with the RFC limits, a task that is the one writer of the virtual devices (RFC 0006 §9.4, §9.2; D-210)

**Decision.** `opencap-streams::derived`. **Two paths for an expression, chosen by the engine:** `expr` is a small parser and evaluator for the plain subset (arithmetic, comparison, logic, `?:`, the function list of the spec, numeric inputs only); it returns `None` for anything it does not understand, and the whole expression then goes to the script engine, which is the authority on syntax errors, so a typo cannot give a wrong answer, only a slower path with a message. `js` is QuickJS (`rquickjs` 0.15, `default-features = false`) on **one dedicated OS thread** (named `opencap-script`, never a tokio worker); each script has **its own runtime and context** (heap limit and `ctx.state` per tag), and a limit error builds them again. Limits are the node's `streams.script`: wall time 50 ms through the interrupt handler, a tick budget (ticks are calls of the interrupt handler, every 10 000 VM operations, so at the defaults the wall time is what stops a loop), heap 16 MiB (`set_memory_limit`), a 256 KiB stack, 1 MiB output, 64 KiB `ctx.state`, suspension of a tag after 10 failures in a row for 60 s, at most 1000 script tags. The prelude removes `eval` and `Function` and replaces the `constructor` of functions, async functions and generators with a thrower, makes `Date` and `Math.random` deterministic (the evaluation time; a PRNG seeded from the tag id), defines the spec's functions, and deletes every global not in `ALLOWED_GLOBALS` (a test enumerates the global object against that list). **Same answer on both paths:** `tests/conformance/derived/functions.json` has 76 vectors that run on the plain path and in QuickJS and must agree, errors included.

**The task** (`DerivedTask`) registers one layout per virtual device `Channel/Device` and is its only writer (the store's own one-writer rule makes any other writer stale). It subscribes to the store's change bus, marks the on-change tags that read a changed tag, drains what is already queued so a device batch is **one pass**, evaluates in dependency order (a chain settles in one pass, and its own writes are ignored on the bus), and writes **one batch per device**; a result equal to the last one is not written, so nothing is published for nothing. Interval tags and totalizers run on a timer. Quality is the worst input's, and a bad output keeps the last good value in the store, as a PLC tag does. A totalizer's total survives a reload (the runtime keeps the totals) and not a restart. A reload builds a new task; devices the project no longer has are unregistered.

**Where consumers see it.** The runtime merges the virtual devices (driver `derived`, never polled; `opencap_core::config::derived::virtual_channels`) into the device list of the MQTT publisher, the Sparkplug node and the OPC UA server, so each publishes a derived tag as it publishes a PLC tag, with the default topic and the node's publish settings; their status is `ok` while the task runs. `GET /api/v1/devices/{id}/values`, `/status` and the live feed (so the Quick Client) answer for a virtual device. New routes: `GET /api/v1/derived/_state` and `POST /api/v1/derived/_preview`; the writes check that an expression compiles and that a name exists (a 422 with line and column).

**Why.** QuickJS is the D-210 choice. The plain path exists because a context per tag costs 200 KiB and a call 3 µs through the thread, while `a + b` is 50 ns in Rust (the speed test below). One thread is enough for derived tags (a call is microseconds); the RFC's pool of 2 comes with stream scripts. A runtime per tag, not a context per tag in one runtime, because QuickJS's heap limit belongs to the runtime: a memory bomb in one tag would otherwise starve the others.

**Measured** (debug build, this machine, `cargo test -p opencap-streams --lib derived`): 100 000 plain evaluations of `a > 0 ? (a + b) * 2 : avg(a, b)` in the unit test's 2 s allowance (a measurement in release is below). **Load run** (`tests/load_50_sim.py`, release builds, 50 simulator devices of 20 tags at 200 ms, 20 s after a 5 s warm-up, engine CPU from /proc, this machine): main (b65fde5) 1.65, 1.33, 1.48, 0.69, 1.09 s; this branch with no derived tags 1.61, 1.82, 1.47, 0.85, 0.68 s; this branch with 500 derived tags (each `a * 2 + b` on two tags of a device) 1.48 and 0.96 s; RSS 32 MiB, 33 MiB and 36 MiB. The run-to-run spread (0.7 to 1.8 s) is larger than any difference, so the claim is only that no slowdown is measurable; 500 derived tags add about 4 MiB. A tighter measurement needs a quiet machine and many more runs. **Not done:** the thread pool of 2, persisted totalizers and `ctx.state`, time-window aggregates, system tags as inputs, derived tags as OPC UA structured data, the status of a virtual device other than `ok`, `ctx.log` to the engine log.

## D-263: the Derived Tags branch of the Configuration window: table, tag dialog, expression editor, input picker, live preview, error list (UI)

**Decision.** The placeholder "Advanced Tags" node of the project tree is the **Derived Tags** branch (same node, new label, the id `advanced` kept so links and the tree state still work): it expands to the derived tags with their live quality and value, and selecting it shows a table (path and id, kind and the engine it runs on, the expression, value, quality, last error, Edit and Delete). **New derived tag** and a double click open one dialog: id, path, type, unit, kind (expression, script, totalizer), an input table with a picker (device, tag, name; or another derived tag), the Monaco editor, the trigger and the quality mode, the **live preview** (`POST /api/v1/derived/_preview`, debounced: the engine, the result with its quality, the inputs' readings, the errors by stage) and one **error list** that merges the preview's findings, the editor's own diagnostics and the server's 422 after a save. A syntax error from the engine (`line 2, column 1`) becomes a red squiggle in the editor. The code is a mixin of the tree view in its own file (`ui/derived.js`, merged by `app.js` with the few helpers it owns), so the 3600-line `app.js` grew by ten lines. The editor document takes `mode: "derived"` with the input names: it declares the spec's functions and the inputs as globals and ignores "return outside a function" for a script body. Writes are the admin's (the `streams_writable` flag of `whoami`; a viewer sees the table and the Edit button as View). Saving says "reload to apply", as the streams do. Screenshots: `docs/ui/screenshots/derived-*.png`; the browser test is `tests/ui/derived.js` (a real engine with simulator devices, Chromium, fails on a console error or a CSP violation).

**Why.** KEPServerEX shows Advanced Tags as a branch of the project with a tag dialog; users of the Streams page already know an editor with a preview, so the same machinery (the Monaco document, a preview route that always answers 200 with findings) is reused instead of a second one. A mixin keeps this change out of the way of the other sessions that edit `app.js` and `index.html`.

**Not done.** A separate "Derived Tags" entry in the toolbar and the context menu (the pane button and the double click are the entry points); the picker lists a device's tags (first 2000) and not a searchable tree of the whole project (UI-08 is the project tag picker); keyboard help for the function list; i18n beyond English (the table system is in place, nothing else is translated); a visual check on a narrow screen.

## D-264: KEPServerEX Advanced Tags in the import: reported by name, not converted; what is left of Streams P1 (step 5, honest scope)

**Decision.** The importer names the Advanced Tags plug-in when it meets it (a channel or device whose KEPServerEX driver contains "Advanced Tags") and keeps the entry in the report as excluded, with the reason "recreate each as a derived tag", instead of the generic "unsupported driver"; other unknown drivers are reported as before. **It does not convert the tags.** I could not find the property names of an exported Advanced Tags project (a search of PTC's help gave the CSV import and the type list, not the JSON keys), I have no exported project, and a converter written on guessed key names would silently produce wrong expressions. The conversion needs one real export: the mapping then is small (Average, Min-Max, Math, Complex and Derived become `expression`, Totalizer becomes `totalizer`, the Link Tag is reported as out of scope, D-260).

**What KEPServerEX's own forum says that matters here.** A KEPServerEX Derived Tag evaluates on a trigger that fires when the trigger tag goes from zero to non-zero, and supports nested conditions with the ternary operator. Ours evaluates on any input change (`on_change`) or on a timer; an imported tag that relied on the trigger edge needs its expression rewritten (`rising edge` needs state: a script with `ctx.state`). Recorded so the importer, once it exists, reports it per tag.

**Streams P1 (RFC 0006 §12), not done in this series.** The streams crate has select, triggers, frames, the level-1 template shaper, the preview and the task over a counting sink. Still missing for the P1 gate: the MQTT sink with several connections, the per-stream outbox, the `jq` shaper, the script shaper (the script host of D-262 is the piece it needs; wiring it is small, the frame-to-JS conversion and the output limits are not), the presets with their byte-identical golden tests, the stream metrics and system tags, and the runtime wiring of `StreamsPlugin` (nothing starts it today). These are weeks of work and none is needed by derived tags, so they were left alone rather than half done.

## D-242: the New Channel and New Device wizards (UI-04, UI-05); a new device's tags are planned at create time

**Decision.** `engine/ui/wizard.js` (a mixin of the tree page, like `browse.js`, D-241; added to the `FILES` table and read by `ui_strings.rs`) replaces the single-dialog New Channel and New Device with wizards: pages for the channel (channel wizard only), identification, driver, communications, scan and timing, **Test connection** (optional), tags (optional) and a summary, a page list on the left (current page marked, a page with an engine error marked red), Back keeping everything typed and nothing sent before **Finish**. The device being made is the page's own `devDlg` state, so the driver settings form, the field checks and Test connection (`POST /api/v1/devices/test`) are exactly those of the Edit device dialog; Duplicate and Edit keep that dialog. In opencap the driver belongs to the device (UI-04's decision), so the channel wizard makes the channel with its first device in one `POST /api/v1/channels` with `If-Match`, the device wizard one `POST /api/v1/channels/{c}/devices`; an empty channel is still **New empty channel…** (the old small dialog).

**Tags page.** One tag per line (`name, address[, dtype]`, the format of Add tags in bulk) or **Browse tags** on the device as typed: the browse dialog of D-241 runs against `POST /api/v1/devices/browse` (the unsaved device, one connection, read and list only), and what is ticked comes back as lines, with no review step (the whole device is checked at Finish).

**Errors by field.** The engine's refusal at Finish is mapped to the page that owns the field and that page opens: the 422 `loc` (`["tags", "<name>"]`, `["name"]`, `["devices", "0", field]`), a model message that names its field (`channels.0.devices.0.port: invalid type ...`, `.../devices.json: Plant/B3: driver: Input should be ...`), duplicate tag names, and a 409 "already exists" at Channel or Identification. A field's error goes away when it is typed in. Before Finish each page checks what needs no engine (a name, a host, whole numbers, a port 1 to 65535, positive timing values), and Finish checks every page again.

**Engine change: a new device's tags are planned.** `create_device` and `create_channel` (with devices) now run the driver's `plan()` on the tags they come with, as a tag write does (D-240's `tags:generate` too), and answer 422 `["tags", "<name>"]` with the planner's reason. Before this a device with the tag address `zzz` was stored and went `bad_config` at the next reload. The wizard's Tags page shows that reason.

**Not done, and a gap found.** The summary shows what will be written and the test result, not the `check` estimate (blocks, requests per pass, cycle): `GET /project/validate` reads the files on disk, and a staged check needs a new route. The per-host rate limit of `devices/test` (UI-05) is not built. **The engine accepts values no device can run with**: a port of 70000, `scan_ms` of -5 or 0, `retries` -1, `timeout_ms` 0, `min_scan_ms` above `scan_ms`, a parameter of the wrong type (`zero_based: "maybe"`) and a device named `tags` (a warning only) are all stored by `POST .../devices`; only the wizard's own checks (and the Edit dialog's integer check) stand in front of them. Range validation belongs in the config model and its schema (D-nnn, with conformance fixtures), not in this change.

**What was run.** `tests/ui/wizards.js` (Playwright, a real Chromium, the world of `tests/ui/live_world.js`: a Logix simulator, an OPC UA server, the engine under test): the channel wizard page by page with the per-page checks, Test connection against the simulator, Browse tags on the unsaved device, the summary, Back keeping values, nothing written before Finish, Finish creating the channel with its device and four tags in one audited change; the device wizard meeting a tag the driver refuses (at Tags, nothing stored), then a name that exists (at Identification); in English with screenshots (`docs/ui/screenshots/browse/20-` to `30-`) and in the pseudo language (every visible string from the table), no console error, no CSP violation. `browse_dialogs.js` uses the same `live_world.js`.

## D-243: device writes refuse settings no device can run with

**Decision.** The API's device writes (`POST /channels` with devices, `POST /channels/{c}/devices`, `PUT`/`PATCH /devices/{id}`) now answer 422, one `detail` entry per field, for: a `port` outside 0 to 65535, or 0 for a driver that opens a connection to `host:port` (`modbus_tcp`, `ab_logix`, `ab_pccc`, `s7`, `melsec_mc`, `omron_fins`; the serial drivers, `simulator` and `opcua_client`, whose `endpoint` names the port, may have 0); `scan_ms` or `timeout_ms` below 1; `min_scan_ms`, `retries`, `demote_after` (0 turns demotion off) or `demote_for_ms` below 0; parameters the driver itself refuses when it is built (`params`, with the driver's text; a driver this build lacks is not judged); and, for a new device, a name the REST paths use as a sub-resource. Tag writes (create, update, bulk update, `tags:generate`) refuse a negative tag `scan_ms` (0 stays "the device's rate"). `min_scan_ms` above `scan_ms` is not a fault: it is the floor it says it is. `API_DEVICE_NAMES` gains `browse` and `tags:generate`, the sub-resources D-240 added: a device of that name could not be told apart from them (it was a gap of D-240).

**Writes only, and only what changes.** Nothing here runs at load. A configuration that already holds such a value (hand-edited, or imported from KEPServerEX) starts as before, and an update is judged only on the fields it sets or changes (the port again when the driver changes), so an old value never blocks an unrelated edit, and it can be repaired. Refusing at load would turn an upgrade into a node that does not start; the frozen schemas are unchanged for the same reason.

**Where.** `opencap_core::config::device_limits` (pure) and a `DeviceCheck` hook of `ConfigWriter` that the engine fills with its driver factory (`EngineView::check_device_config`), as the tag check is. The wizard's own checks follow the same bounds and leave "can this driver use port 0" to the engine, whose answer opens the Communications page; the Edit device dialog shows the same answers at its fields. This closes the gap recorded in D-242.

**Not done.** No load warning for a value that is already in a file; no upper bounds on rates, timeouts or retries; the KEPServerEX and CSV imports are not judged by these rules.
## D-280: alarms: the spec, one state machine per condition, in a new crate `opencap-alarms` (ALM, step 1)

**Decision.** `docs/spec/alarms.md` defines the alarm model; the definitions are `opencap-core::config::alarms` and the pure state machine and evaluation are the new crate `engine/north/alarms` (the pattern of `north/streams`: one crate per north feature, tied to no driver; `tests/no_write_path.rs` walks its dependency tree). Nothing is wired into the engine yet.

**Choices the roadmap left open.**
- **Each limit is its own condition** (`<id>:hi`, `<id>:hihi`, ...), so above HIHI both are active and each is acknowledged by itself (ISA-18.2 style separate alarms), rather than one condition with a moving sub-condition (OPC AE).
- **Four states** (`cleared`, `active`, `acknowledged`, `unacked_cleared`) with an occurrence number, so an acknowledgement can name what the operator saw and a re-raised alarm is not acknowledged blind.
- **Three answers per reading** (set, reset, hold): the deadband, bad quality and a rate alarm without enough history are all "hold", which also restarts a pending delay. A lost link therefore never clears and never raises a process alarm.
- **Bad quality** is `hold` by default; `on_bad_quality: raise` adds a condition `bad` of its own instead of raising the process conditions. A tag never read since the start raises nothing.
- **Rate of change** is measured against the newest sample at least `window_ms` old (a scan slower than the window is measured over the scan); when readings stop for two scans (a derived tag is written only when it changes) the value counts as unchanged, so the alarm clears.
- **Severity** is 1 to 1000, the OPC AE scale.

**Open source first.** A crates.io search found no crate that models process-alarm states over a tag store: `alarm` 0.0.5 (a type system after the EE191 standard) and `p7m-alarm` 0.3.0 (the client API of one company's service) are the closest by name, and neither has limits, delays or acknowledgement of this kind. The state machine is about 150 lines of our own. `proptest` (MIT OR Apache-2.0, https://github.com/proptest-rs/proptest/blob/main/LICENSE-APACHE) is a new dev-dependency for the property test, which runs the machine against a second model of the spec's table over random readings, bad periods, waits, acknowledgements and restarts.

## D-281: alarms in project v2, their SQLite file and `/api/v1/alarms` (ALM, step 2)

**Decision.** `project.json` has an optional `alarms` list (left out while empty); `node.yaml` has `alarms: {path, history_max_rows, mqtt}`. State and history are `alarms.sqlite` beside the outbox (rusqlite, already vendored; WAL, `synchronous=FULL`), opened at start by the runtime and handed the definitions at start and on every reload. `/api/v1/alarms` (active list, history, `{key}/ack`, `ack-all`) and `/api/v1/alarms/definitions` CRUD are in `api/openapi.json` 1.12.0 (additions only). Nothing evaluates readings yet (the engine task is the next step).

**Behaviours the spec left to this step.**
- An **acknowledgement** is allowed for `operator` and `admin` tokens: the guard lets an operator POST exactly `/api/v1/alarms/ack-all` and `/api/v1/alarms/{key}/ack`, nothing else (a test lists the refused neighbours). It is audited (`alarm.ack`, `alarm.ack_all`) **before** it is applied; when the audit line cannot be written the answer is 503 and nothing is acknowledged.
- A definition naming a **missing or unfit tag** is a 422 through the API and a load **warning** otherwise: deleting or renaming a tag must not stop the node from starting.
- The **history table is also the outbox of the MQTT events** (`published = 0` until the message is in the link's outbox; unpublished rows are never pruned), so one file and one transaction hold the state, its event and the fact that the event still has to be sent.
- A reload **keeps the monitor** of an unchanged definition (pending delays and the rate history carry over); a changed one starts them again from the persisted state.
- If the alarm file cannot be opened the node runs without alarms and the routes answer 503 with the reason.

**Shared with the derived tags (PR 382).** `ConfigWriter::run_list(key, ...)` and `writer::scratch_dir` are taken byte for byte from that branch so the two merge without a second list editor.

## D-282: the alarm task, its MQTT messages, and alarms in the event log (ALM, step 3)

**Decision.** `opencap-alarms::engine` is a north plugin (agent `alarms`) that feeds the alarm service from the tag store's change bus and a timer, and publishes through the MQTT link (so every message waits in the link's outbox while the broker is away): the retained `<prefix>/<channel>/<device>/alarms/state` and one `.../alarms/event` per history row, both in the SubDevice payload's envelope (`docs/spec/alarms.md` section 9). Sparkplug and the OPC UA server are unchanged; OPC AE stays deferred (IF-05).

**Choices.**
- **The task is restarted with every reload** and **stopped before the channels restart**, so a stopping worker can raise nothing; the service (and with it the monitors of unchanged definitions, their pending delays and rate histories) lives on.
- **Delivery** is at least once and in order: a history row is marked sent only after the message is in the outbox; a refusal is retried at the next change or after 5 s. The state message is sent when the device's list changes, at start and after a reload.
- **The event log.** Found by the end-to-end test: `alarm.activated` is a warning, and the log's flood control (LOG-R7) wrote only the first of them a minute, because the lines carried no `device`. An alarm is a state change: `alarm.activated` is exempt like `device.offline`, has its own reason code `alarm`, and names its device; the alarm's severity is `alarm_severity` (the log's `severity` is the level).

**Tested.** Task tests over a real tag store with a recording sink (delays finished by the timer, bad quality, a refusing outbox, a restarted task). End to end (`opencap-engine/tests/alarms_e2e.rs`): a real `opencap-engine run` on simulator values that cross limits, a rate alarm and an alarm on a derived tag; the API, the event log and the messages in the outbox; an operator's acknowledgement and its audit line; **the process killed** and started again with the same state, occurrence, times and acknowledgement; a definition deleted and reloaded. Not tested: a real MQTT broker (the outbox is read; the link itself has its own tests) and a real PLC.
## D-300: BACnet/IP: no crate to adopt; our own codec crate `opencap-bacnet` (ADR-0016 accepted; ADR-0018 order)

**Decision.** Re-checked the crates of ADR-0016 on 2026-12-03 (crates.io, GitHub, `cargo deny` with `engine/deny.toml` on a scratch project each). **rusty-bacnet** 0.15.0 (MIT, passes): the most complete, but it needs Rust 1.95 where the engine declares 1.85, it is pre-1.0 with a new minor every week or two, and one author wrote almost all of it. **rustbac** 0.4.1 (MIT OR Apache-2.0, passes, MSRV 1.85): no commit since 2026-05-12 and one author, so it is not maintained; its client also carries every write and device-control service. **bacnet-rs** 0.3.2 (passes): MSRV 1.88, "not yet production-ready", segmentation not implemented. bacnet-stack stays out (copyleft terms, no client segmentation; and it would be C in the process). **No C/C++ library is bound and no Rust crate is adopted**: the read subset is ours, as `engine/crates/opencap-bacnet` (no I/O, no dependency; tags, BVLC, NPDU, APDU, Who-Is/I-Am, ReadProperty, ReadPropertyMultiple, SubscribeCOV, COV notifications, segment reassembly) under a driver crate. The engineering-unit numbers and names were taken from rusty-bacnet's `bacnet-types` 0.15.0 (MIT); the property, object-type and enumeration numbers were checked against it.

**Read-only by construction.** `service::Request` has three variants (ReadProperty, ReadPropertyMultiple, SubscribeCOV); there is no encoder for any other confirmed service, and `guard::check_read_only` checks every datagram before it is sent (every other confirmed and unconfirmed service, segmented requests, network messages and the BBMD table writes are refused, by test).

**Why.** An engine-wide MSRV bump for a pre-1.0 single-author crate, or a stalled one, is a worse risk than a codec of this size against two independent peers. Revisit when rusty-bacnet reaches 1.0 with more maintainers.

**Not done.** No `cargo fuzz` target (the repository has none): the parsers are tested with random input and with every vector datagram truncated and bit-flipped. Confirmed COV notifications, BACnet/SC, MS/TP, IPv6 and segmented requests are outside the subset.

## D-301: BACnet test peers are Rust in CI; bacpypes3 gave the golden frames and is not a CI tool (ADR-0016 §5 amended)

**Decision.** ADR-0016 named a bacpypes3 simulator. Since then ADR-0018 forbids new Python simulators and D-159 removed the Python test harness (and the spike's scripts), so: (1) the simulator is Rust, `opencap_testkit::bacnet`; (2) the **second, independent peer in CI is rusty-bacnet's server** (MIT), built in a workspace of its own (`engine/peers/bacnet`) with its own lock file and licence check, so its Rust 1.95 and its dependencies touch neither the engine's MSRV nor its tree; (3) **bacpypes3 0.1.0** (declared MIT, accepted by the lead for test use) was run once on a developer machine, and what its client and device put on the wire is committed as `tests/conformance/bacnet_ip/frames/` (6 requests, 13 replies, one 8-segment reply), so the codec is not only tested against itself. The capture scripts are not committed.

**Why.** A Python peer would bring back a Python toolchain in CI for one protocol. Vectors from bacpypes3 keep its independence without running it.

**Not done.** No real device yet: field validation is the owner's step.

## D-320: DNP3: no library is good enough, so a native codec and master (OSS-first check repeated; ADR-0015 accepted)

**Expected** (ADR-0018 §3): an existing open-source Rust crate if one is usable, else a C/C++ library through FFI, else our own driver with the reason here. **Done:** `engine/crates/opencap-dnp3` (codec, no I/O, no third-party dependency) and `engine/drivers/dnp3` (master). The outstation north plugin of ADR-0015 is a later step.

**Checked again on 2026-12-03** (crates.io metadata and, for the newest, the published sources):
- `opendnp3` / `opendnp3-tokio` 0.1.1 (levyks/opendnp3-rs, MIT OR Apache-2.0), new since the spike: a from-scratch Rust rewrite of the C++ library with master and outstation and a large ported unit-test suite. Not adopted: published 2026-11-27, one release, 17 and 4 downloads, one author, self-described as written by coding agents, no licence file in the published crate, and no field use. ADR-0018 asks for a maintained library with real mileage and ADR-0015 "Revisit when" for Subset Level 2 conformance and an active maintainer team. It also offers controls and time synchronisation and by default writes to clear the restart indication (`ignore_restart_iin: false`). It was read, not run: the rejection is on maturity, not on a measured fault.
- `rusty-dnp3-*` 0.0.1, `industrial-protocols-dnp3` 2.0.0, `tpt-protocol-dnp3` 0.1.0 (a parser only): still too young.
- Step Function I/O `dnp3` 1.8.0: non-commercial; not downloaded, not read, not used in any role.
- C/C++: opendnp3 3.1.2 (Apache-2.0) is archived (2022), has no C ABI, so FFI means writing and maintaining a C++ shim over an end-of-life code base whose API includes every control. It is used as a **test peer** instead (D-321).
- C/C++: opendnp3 3.1.2 (Apache-2.0) is archived (2022), has no C ABI, so FFI means writing and maintaining a C++ shim over an end-of-life code base whose API includes every control. It is used as a **test peer** instead (D-321).

**Written from** the frame layouts of IEEE 1815 as summarised in `docs/spikes/dnp3.md` and our own spike prototype; opendnp3's headers were read to build the test peer. No code was copied.

**Revisit when** a permissive Rust stack meets ADR-0015's condition; `opendnp3-rs` is the one to watch.

## D-321: DNP3 test peers: the testkit outstation and opendnp3 3.1.2 built from source; no Python peer (ADR-0014, ADR-0018)

**Expected** (ADR-0015 §4): yadnp3 and dnp3py installed by the Python `dev` extra, and a Python simulator around dnp3py. ADR-0018 §1 has since ended new Python code, and the `dev` extra is gone.

**Done instead:**
- a simulated outstation in Rust, `opencap-testkit/src/dnp3.rs`, with its own CRC, framing and object encoders (it shares nothing with the codec) and the fault switches;
- **opendnp3 3.1.2**, the reference C++ stack, as an independent peer: `engine/drivers/dnp3/tests/opendnp3_peer/` holds a small outstation (`peer.cpp`) and `build.sh`, which fetches opendnp3 at commit `26b4c01e` and asio 1.16.0, ser4cpp and exe4cpp at the versions opendnp3 pins, checks their SHA-256 and compiles with `g++` (no cmake, no TLS). Apache-2.0, BSD-3-Clause and BSL-1.0; test only, never vendored, linked into or shipped with opencap. CI job "dnp3 against opendnp3". The tests are `#[ignore]`d in a plain `cargo test` and fail, rather than pass, when run without the peer;
- decode vectors captured from that peer (`tests/conformance/dnp3/decode/`), the expected points derived from the values it was given.

**ADR-0018 and Python test peers:** yadnp3 and dnp3py are not used. Driving them needs new Python harness code, which ADR-0018 §1 forbids (existing Python simulators may stay; these never existed).

**Gap:** one real third-party peer, not two. dnp3py (an implementation unrelated to opendnp3) is not covered since the spike prototype; yadnp3 would not have added independence (it is an opendnp3 fork). No conformance procedure run (members only) and no real outstation: see "Check on site" in the driver page.

## D-322: DNP3 is read-only by construction; unsolicited reporting is opt-in; no time synchronisation, restart bit never cleared (ADR-0008; spike §6 Q1, Q2)

**Decision.** `opencap_dnp3::app::Request` is the only way to build an application fragment and has three variants: READ (0x01), CONFIRM (0x00) and ENABLE_UNSOLICITED (0x14). The link layer sends only unconfirmed user data, ACK, LINK_STATUS and NOT_SUPPORTED. WRITE, SELECT, OPERATE, DIRECT_OPERATE, FREEZE, restarts, ASSIGN_CLASS and file functions cannot be expressed. Both peers count anything else; the tests assert zero (opendnp3: on the wire through a decoding relay and by its command and write handlers).
- **Q1** (ENABLE_UNSOLICITED): sent only with `unsolicited: true` (default false), as the task for this driver asks. It changes what the outstation reports by itself, never a process value. DISABLE_UNSOLICITED is never sent. Unsolicited responses that arrive anyway are confirmed, or the outstation would repeat them.
- **Time synchronisation** is not "off by default" but absent: it is a WRITE to the device. IIN1.4 NEED_TIME is logged once.
- **Q2** (IIN1.7 DEVICE_RESTART): never cleared (a WRITE). When the bit comes on, and on every connect, an integrity poll is made; a bit that stays set calls for nothing more.

**Check on a real outstation:** some outstations withhold events until the restart bit is cleared or the time is set.

## D-323: DNP3 quality and time stamps; the engine counts staleness from the read when `source_ts` is a device time

**Quality** follows spike §5.1 (`station::quality_of`), including forced points staying `good`. KEPServerEX marks forced points bad unless "Ignore Remote/Local Force Flag" is set: a difference, listed in the driver page; the flags can be read as tags.

**Time.** Events carry the outstation's time into `source_ts` (ADR-0006); `device_time: auto` (default) takes the arrival time instead while the outstation reports NEED_TIME or times events against an unsynchronised common time (g51v2). A static report that repeats an event's value keeps the event's time.

**Core change.** The worker expired good values by `source_ts` (3 x the rate), so an event time an hour old would flap a freshly read value between `good` and `stale`. `Driver::stale_by_read_time()` (default false) makes the worker keep the time of the last good read per tag and expire by that, which is what ADR-0006 says ("no good read within 3 x rate"). Only `dnp3` turns it on. **Not done:** the `opcua_client` driver stamps values with the server's source timestamp and probably has the same flapping (the Python engine's D-045 rule was not carried over); not changed here, to be checked on its own. Checked and fixed in D-326.

## D-324: DNP3 polling model: one block per rate group, the latest report per point, integrity poll at connect

**Decision.** DNP3 asks for classes, not addresses, so `plan()` makes one block per rate group and a scan is one event poll (classes 1..3, or class 0 when none is selected). The driver keeps the latest report of every point; a connection task reads the socket all the time, so unsolicited responses and link requests are answered between scans. `connect()` includes the integrity poll, so "connected" means the outstation answered and a wrong link address fails at once. A second request in a row without a reply closes the connection, so that an open but dead TCP link is replaced rather than timing out for as long as TCP keeps it; the integrity poll of a connect answers the first scan only when that scan comes within `timeout_ms`. A point no integrity poll reports is `bad_config` until it appears. An event buffer overflow (IIN2.3) is a warning event `dnp3.event_buffer_overflow` on the device and schedules an integrity poll. Defaults follow KEPServerEX: master 3, outstation 4, integrity every 3600 s, port 20000. `browse()` lists the reported points (DEV-12, API-29).

**Limits.** Events of one point between two scans are coalesced: sequence of events needs a push path in the driver contract (#46). Parameters are flat (three `class*_events` booleans) so that the device wizard can draw them. No serial, UDP, TLS or SAv5; one TCP connection per device. `Test connection` of the wizard reads the device's tags, so with no tags yet it connects to nothing (true of every driver).

## D-325: DNP3 KEPServerEX addresses and import: `OBJ.VAR.IDX.SUB` read as is; property names unverified

**Decision.** The driver accepts KEPServerEX "DNP Client" addresses (`30.0.12.Value`, `1.0.9.Flags`) next to `AI:12`, so an import keeps tag addresses; the variation does not choose a request, `.Explicit` reads like `.Value`, and the writing sub-types and group 41 are refused. The importer maps "DNP Client Ethernet" / "DNP Master Ethernet" (and the "DNP3 ..." spellings): destination host and port, client/master and server/slave address, integrity poll interval; serial and UDP devices are excluded with the reason. **Unverified:** the property keys of a real project.json are not published and there is no export to read, so they are matched by their ending on the device and its channel; the report says so per device. `.Timestamp` tags (KEPServerEX type Date) are skipped by the existing data type rule. Source: PTC "DNP Client" and Kepware "DNP Master Ethernet" driver help (address descriptions, communication settings and their defaults), summarised, not quoted.
## D-283: the Alarms & Events page (UI; ALM-12)

**Decision.** A page `#/alarms` with the tabs *Current alarms*, *Event history* and *Alarm definitions*, plus the alarm editor of one tag, in a file of its own (`engine/ui/alarms.js`, a mixin like `derived.js`), so the shared UI files only gain a nav link, a tree node, an **Alarms…** button for a selected tag, one component registration, a section of markup, styles and strings.

**Choices.** The page follows the Alarms & Events plug-in's summary table (time, source, condition, severity, message, state, acknowledgement) rather than a tree of alarm areas, which opencap does not have. It polls the API every 2 s (the live WebSocket carries tag values only). An acknowledgement sends the **occurrence** of the row, so an alarm raised again meanwhile is not acknowledged blind, and *Acknowledge all shown* sends the page's own filter. Editing needs what the streams and derived pages need (admin, project v2); the editor says that a change takes effect at the next reload.

**Tested.** `tests/ui/alarms.js` (Playwright, a real engine on simulator devices): list, acknowledge one and all shown, history filter, definitions, the editor with the engine's refusal at the limit, a new alarm that fires after a reload, delete, opening from the tree, a viewer without buttons, and the pseudo-language check that every visible string comes from the table; no console errors or CSP violations. Not tested: Firefox or Safari, narrow screens, a node with thousands of standing alarms (the list is cut at 500 with a note).

## D-284: the data logger: node destinations, log groups, an outbox per destination, tokio-postgres (DL, step 5)

**Decision.** `engine/north/datalogger` (`opencap-datalogger`, no driver crate, a test walks its tree) with `docs/spec/data-logger.md`. `project.json` has `log_groups`; `node.yaml` has `logger: {outbox_dir, outbox_max_bytes, destinations}`. Destinations (CSV directory, SQLite file, PostgreSQL server) are **node settings**, so a project edited through the API cannot send data to an address or a file of its own choosing (the rule of the streams' `connections`). Credentials are names of environment variables; there is no field for a value.

**The PostgreSQL crate (open source first).** `tokio-postgres` 0.7 (MIT OR Apache-2.0, https://github.com/rust-postgres/rust-postgres/blob/tokio-postgres-v0.7.18/LICENSE-MIT) with `tokio-postgres-rustls` 0.14 (MIT, https://github.com/jbg/tokio-postgres-rustls) and `rustls-native-certs` 0.8 (Apache-2.0 OR ISC OR MIT). Chosen over `sqlx` (MIT OR Apache-2.0): sqlx 0.9 needs Rust 1.94 while the workspace declares 1.85, brings a compile-time-checked layer and its own SQLite binding beside the `rusqlite` we already have, and the logger needs only transactions and parameterised inserts. TLS is rustls with ring, as everywhere else; certificates are always verified.

**Store and forward.** One outbox per destination, the MQTT outbox's SQLite store (D-016) opened without the `saf_*` metrics (`StoreAndForward::open_unmetered`). **Exactly once** instead of at least once: each database keeps the last outbox row per writer in `opencap_logger_state`, updated in the transaction that inserts the rows; CSV keeps it in a state file written after the data is flushed and cuts a file back to it after a crash. The writer's name is random and kept inside the outbox file, so a new outbox is never mistaken for an old one. A firing the database refuses for its content (SQLSTATE 22, 23) goes to `<destination>.rejected.jsonl`; anything else waits.

**Other choices.** Every value is sent to PostgreSQL as text and cast in the statement, so a firing is self-contained JSON in the outbox and carries its table and columns (a configuration change never alters queued rows). A CSV file that the writer does not know is renamed aside, never cut or overwritten. The logger is stopped before the channels restart at a reload, so a stopping worker logs nothing.

**Tested.** Pure tests of rows and triggers; CSV and SQLite sinks (rotation, crash recovery, refusal against unavailable); the running logger with an unusable destination and a restart (161 firings, all, in order, once). Against a real PostgreSQL (CI job `data logger against PostgreSQL`, service container; locally a throwaway cluster): types, a stopped server, TLS with a wrong authority refused, and the **acceptance test**: a real engine logging a simulator counter, the database stopped, the engine killed and restarted during the outage, the database started: no value missing, none twice, order kept. Not tested: a database over a real network, very high row rates, Windows with PostgreSQL.
## D-326: `opcua_client` counts staleness from the read; `source_ts` stays the server's SourceTimestamp

**Defect.** The driver publishes the server's SourceTimestamp (else ServerTimestamp) as `source_ts` (D-124, ADR-0006), and the worker expired good values by that time. A value its server had not changed for longer than 3 x the rate turned `stale` after every poll and `good` again on the next one. Reproduced against our OPC UA server with a value an hour old: 10 flips to `stale` in 2 s at a 200 ms scan rate. The Python engine had the rule that prevents this (D-045); the Rust driver (D-124) did not carry it over.

**Decision.** `OpcUaClientDriver::stale_by_read_time()` returns true (the hook of D-323): "no good read within 3 x rate" counts from the last good read, and the published `source_ts` does not change. A server clock that is behind or ahead no longer affects expiry either. A failed read is still `bad_comm` and an Uncertain status still `stale` (D-045).

**Alternative rejected.** Stamping `source_ts` with the arrival time would hide when the value changed, which ADR-0006 asks the OPC UA client to pass on.

**Other drivers** (read in the code): `dnp3` already turns the hook on; `modbus_tcp`, `modbus_rtu`, `s7`, `melsec_mc`, `omron_fins`, `ab_logix`, `ab_df1`, `ab_pccc_eip` and `simulator` stamp good values with the engine's clock at the read, so they keep the default. The plugin host is gone (D-170).

**Consequence.** SubDevice JSON `DateTime` (the newest `source_ts` among good tags, D-017) can be older than the publish time for an OPC UA device whose values do not change.
## D-302: the `bacnet_ip` driver: addresses, connecting, reading, quality (ADR-0016)

**Decision.** `engine/drivers/bacnet_ip` over `opencap-bacnet`. **Addresses:** KEPServerEX's `AnalogValue.100.PresentValue[ [n]] [COV]` is read unchanged; the short form `AI:1`, `AV:3.PV` is what opencap writes; numbers (`2.100.85`, `300:7.512`) reach proprietary types and properties; no property means the present value; `PRIORITY` and `RELINQUISH` are refused as write modifiers (vectors `bacnet_ip/addresses`). **Connecting** sends a unicast Who-Is and waits at most a second for the I-Am; without one (a device that broadcasts its I-Am to port 47808, or ignores unicast Who-Is) it reads the Device object, with instance 4194303 ("yourself") when none is configured. `discover` sends Who-Is to a broadcast address (or through the BBMD) and takes the address from the I-Am; without a BBMD it binds the device's port, because that I-Am comes back as a broadcast. A router is `network` plus `mac`, or `network` plus `device_instance` (the MAC is learned). `bbmd` registers as a foreign device and renews at half the time-to-live; a refusal is a failed connect. **Reading:** the planner puts the properties of objects into one ReadPropertyMultiple up to `max_per_request` and an estimate of both APDU sizes (a present value with the object's StatusFlags); at run time the same split uses the device's APDU limit. An abort or reject "too long" halves the request, down to one property (`bad_decode` if even that does not fit); a rejected ReadPropertyMultiple switches the device to ReadProperty; an Error for a whole request is resolved property by property. Segmented ComplexACKs are reassembled (window 16, at most 4 MiB), with one negative SegmentACK after a silence. **Quality** (vectors `bacnet_ip/quality`, spike §5): reliability communication-failure `bad_comm`, configuration-error `bad_config`, other reliability or FAULT `bad_decode`, OUT_OF_SERVICE `stale`, alarm and override `good`; Reliability is read only for faulted objects unless `read_reliability`. A property error is `bad_config`, a passing one (device-busy, operational-problem, resources) `bad_comm`; only that tag. `source_ts` is the arrival time. **Sockets:** a device has its own ephemeral port; devices that name one `local_port` share a socket, and replies are matched by source address, network address and invoke id. **Read-only:** every datagram passes the codec's guard; the end-to-end test shows the simulator saw no other service.

**Why.** It follows the spike's prototype and ADR-0016. Falling back from Who-Is to a read means a device configured by IP address works on networks where broadcast does not.

**Not done.** No real device yet (the owner's field check). No device discovery dialog (CH-16). `IN_ALARM` and `OVERRIDDEN` are not carried as attributes of a value (spike §6 Q2). IPv4 only. A device that sends confirmed COV notifications is not answered (opencap asks for unconfirmed ones).

## D-303: BACnet COV runs inside the driver; the engine has no push path for drivers yet

**Decision.** The core's `Driver` trait is polled: there is no subscribe path (RFC 0001 expected one with #46, and the OPC UA client polls too). Rather than change the worker and the store for one driver, `COV` tags are one block per object whose read **subscribes** (SubscribeCOV, unconfirmed, `cov_lifetime`, renewed at half), then serves the **latest notification** without sending anything. Notifications are kept as the newest per object by the receive task, so a burst between two scans loses nothing newer; the tag's time is the notification's arrival. After `cov_poll` seconds without news the object is read once, so a value is never older than that; if that read shows other status flags, or another binary or multistate value, than the last notification, the subscription is taken to be gone (a restarted device) and made again. An analog value that differs proves nothing (a device notifies only beyond the object's COV_Increment), so it is just taken; a lost analog subscription comes back at the next renewal. A device that refuses SubscribeCOV (error, reject or abort) is polled from then on, and `close` cancels subscriptions without waiting. The subscriber process identifier is fixed per device, so a new subscription replaces an old one.

**Staleness.** A quiet subscribed value keeps its notification's time, which the worker's expiry (3 x the rate, counted from `source_ts`) would call stale at once, while every scan reads it good. The driver therefore uses `Driver::stale_by_read_time()`, the hook added for DNP3 device times (D-323), so staleness is counted from the last good read. The other side: a device that dies silently keeps its COV tags good until the next check (`cov_poll`) or renewal fails.

**Why.** The wire benefit of COV (no polling of quiet objects) is there today with a small, contained change; the latency is the scan rate, which is what a poller promises anyway. A core push path is a design of its own (it changes demotion, staleness and counting) and should be shared with OPC UA subscriptions.

**Not done.** Changes are not published sooner than the next scan. A subscribe path in `opencap-core` (BACnet COV and OPC UA monitored items) is a follow-up.

## D-304: BACnet browse and import: object names and units are the tag metadata

**Decision.** `browse()` reads the device's `Object_List` (whole, in segments, or element by element from a device that cannot), shows a folder per object type of the nine analog, binary and multistate types (other objects are counted in a note) and, per object, a tag named by `Object_Name` with address `AI:1`, dtype `float32`, `bool` or `uint32`, and a **description** made of the object's `Description` and, for analog objects, its unit (`Supply air temperature [°C]`). The unit is text in the description: `scale.units` is the only unit field of a tag, and giving every analog tag a scale to carry it would change its value's type. **Importer:** KEPServerEX "BACnet/IP" devices are mapped with `device_instance` from `DEVICE_ID_STRING`, `discover: true` and host `255.255.255.255` (KEPServerEX finds devices with Who-Is, so the export has no address), with a problem line to confirm it. The BACnet-specific property keys are **not verified against a real export**, so port, BBMD and network settings are kept in `source.kep_bacnet` and reported, not guessed (as D-264 did).

**Why.** Operators recognise BACnet points by object name and unit; both are worth keeping at generation time even without a unit field of their own.

**Not done.** A unit field on tags; multistate state names as an enumeration; a check of the importer against a real KEPServerEX export, and of the object type and property spellings against PTC's manual beyond those the spike saw.

## D-285: the logger API: groups, destinations, status, backlog (DL-07)

**Decision.** `/api/v1/logger/` with `status`, `destinations`, `destinations/{name}/backlog` and `groups` (list, create, replace, delete), in `opencap-api::logger_api`; the group edits are `opencap-core::config::logger_edit`, a copy in shape of `alarm_edit` (`ConfigWriter::run_list`: `If-Match`, the whole directory loaded with the new `project.json`, an atomic write with `.bak`, an audit entry). Contract in `api/openapi.json` (`LogGroup` and `LogTrigger` are the definitions of `schema/project.schema.json`); the section is `docs/spec/data-logger.md` section 8.

**Choices.** **Destinations are read only.** They are node settings (D-284) so that a project, which an admin can edit through this API, cannot send data anywhere new; there is therefore no destination write route, and the read shows `host:port/database` or a path, never a user, a password or an environment variable name. The engine stays behind `EngineView` (`logger_status`, `logger_backlog`, returning JSON like `derived_state`), so `opencap-api` does not depend on the logger crate or on a database driver. Status and backlog describe the **running** logger, built at the last reload; the group list describes the **file**; the UI shows both and says when they differ. The backlog is read from the outbox (`peek`, oldest first, in the order the rows will be written) and from the tail of `<destination>.rejected.jsonl`; it carries the group, table, row count and time of each firing, never the values. Deleting a group leaves what it queued in the outbox. Viewer tokens read everything; changes need admin like the other config lists. Audit actions are `logger.group.create`, `.update`, `.delete`.

**Tested.** `opencap-api/tests/logger.rs` over HTTP with a fake engine (roles, `If-Match` 428 and 412, the 422 locations, unknown fields, 409 and 404, audit actions, a v1 config, no secret in a destination, status and backlog limits) and `opencap-engine/tests/logger_api_e2e.rs` against a real `opencap-engine run`: groups created through the API, a reload, a SQLite and a CSV destination that write (the CSV file is read back), a destination that cannot be opened whose firings queue and are listed oldest first, a group deleted by the API; the drift test of `api/openapi.json`. Not tested: the backlog of a PostgreSQL destination over HTTP (the destination code is the same; `logger_pg_e2e` covers its writing).

## D-286: the DataLogger page (DL-08)

**Decision.** `#/logger` in the manner of the KEPServerEX DataLogger plug-in, a node of the project tree and a tab of the top bar, in `engine/ui/datalogger.js` (a mixin registered like `alarms.js`), `index.html` (`#view-logger`), `app.css` (`.dl-*`) and `i18n/en.json` (`logger.*`). Three tabs: **Log groups** (state, destination, table and layout, trigger in words, tags, rows, last row; a filter; New and Edit for an admin of a project v2), **Table mapping** (for one group, the table as the destination gets it: `time`, then for a narrow group `tag`, `value`, `text`, `quality` under their configured names, for a wide group one column per tag with the type taken from the tag's data type; "renamed" marks a column whose name was changed) and **Status** (the destinations of `node.yaml`, connected or not with the last error, waiting rows and bytes, oldest, written, refused, dropped; a **Backlog** panel per destination with the waiting firings oldest first and the recently refused ones). It only uses the API of D-285. The status is polled every 2 s; the list of groups is the file's, the counters are the running logger's, and a group that is in the file but not yet running says "Starts at the next reload". Destinations are shown, never edited (D-284): no secret and no environment variable name appears anywhere.

The editor checks what it can before the request (identifier, table and column names, interval 100 ms to 24 h, heartbeat 1 s to 24 h, a wide group needs exact tag paths) and shows the engine's 422 locations against the field they name; the picker adds a device's tag to the items; a wide group lists its tags with the column each gets by default. Every string is in the table (the pseudo-language pass of `tests/ui/datalogger.js` finds none outside it, byte sizes included).

The banner "Configuration editing is off" is hidden on the pages that edit through the streams-style routes (`streamsWritable`): the alarms and the logger pages are added to the ones that already were, since for them the banner contradicted a page that saves.

**Tested.** `ui_strings` (every key used, none missing, no literal text or placeholder) and `tests/ui/datalogger.js` against a real engine with simulator devices, a SQLite, a CSV and a SQLite destination that cannot be opened: groups logging and waiting, the mapping of a narrow and a wide group (names, types), the status with the reason a destination is down, its backlog, the editor (the page's refusal of an interval, a change, a new wide group with a column name, a reload, the group logging, its deletion), a viewer without New, Save or Delete, English and pseudo language, no console error or CSP violation. Screenshots in `docs/ui/screenshots/logger-*.png`. Not tested: a PostgreSQL destination in the browser (the page shows the same fields for every destination type), the table mapping against a table that already exists in the database (the page shows what the logger creates, not what the database has).

## D-305: browse descriptions reach the generated tags in the web UI

**Decision.** The browse dialog shows a node's `description` and sends it with `tags:generate`; the New Device wizard keeps it for the lines it adds from a browse (kept by address; the lines themselves stay `name, address, type`). This is for every driver; a node without a description is unchanged. `tests/ui/bacnet.js` runs both paths against a live engine and the testkit's BACnet device (`bacnet_sim` example), in English and the pseudo language.

**Why.** BACnet object names and units (D-304) are lost if only name, address and type are generated.

**Not done.** The wizard's **Test connection** on a new device sends no tags (the test page comes before the tags page, for every driver since D-242), so it checks the configuration and reads nothing; browsing the unsaved device is what contacts it.

## D-360: the `snmp` driver: adopt `snmp2` (ADR-0019); the OSS-first check

**Decision.** `engine/drivers/snmp` (`opencap-driver-snmp`) reads SNMP v1, v2c and v3 on the `snmp2` crate 0.5.3 (MIT OR Apache-2.0; `tokio`, `crypto-rust`, `heap_buffers`; no OpenSSL). The order of ADR-0018 was followed: `csnmp` 1.6 (CC0) has no SNMPv3 and was not adopted; no C library was considered because a Rust crate works. `cargo deny check licenses bans sources advisories` passes with the engine's `deny.toml`. Registered like the other drivers: `KNOWN_DRIVERS`, `NEEDS_PORT`, the catalogue, both schemas, `api/openapi.json` (1.15.0), the UI driver list and default port 161, the `driver-snmp` feature (default).

**Why.** Network gear and meters are reached through SNMP, and sites that forbid community strings need v3. One crate covers both.

**Not done.** MIB files; traps and informs (v1 and v2c traps and informs: built in D-500; v3 notifications not); SNMP over TCP or TLS.

## D-361: SNMP addresses: numeric OIDs, a small name table, `next:`; no write forms

**Decision.** An address is an OID as numbers (`1.3.6.1.2.1.1.3.0`, a leading dot allowed), or a name from a built-in table plus an index (`sysUpTime.0`, `ifInOctets.2`), or either behind `next:` / `getnext:` (GETNEXT). `set:`, `write:`, `trap:` and `inform:` are refused with the reason. The text opencap writes reads back as the same address (`snmp/addresses` vectors). The table covers the SNMPv2-MIB system group, IF-MIB (and ifX), IP, TCP, UDP, HOST-RESOURCES and a few UCD-SNMP objects.

**Why.** MIB parsing is a project of its own; the common objects are worth naming. Browse writes numeric addresses, and the browse dialog marks an existing tag only when the address text is the same, so a project written by hand should use numbers where it wants that mark.

## D-362: SNMP tests: the testkit agent and net-snmp `snmpd` as the independent peer

**Decision.** `opencap-testkit` gets an SNMP agent (`SnmpSim`: v1 and v2c, GET, GETNEXT and GETBULK, tooBig, drops and delays, counters of what arrived; a SET is answered notWritable and counted) and an example `snmp_sim` for the UI tests. `tests/snmpd_peer.rs` starts net-snmp's `snmpd` with a temporary configuration and a `pass` script serving an enterprise subtree, and reads it over v1, v2c and v3 (noAuthNoPriv, authNoPriv with SHA and MD5, authPriv with AES and DES), with wrong credentials, a walk compared with `snmpwalk`, and browse. The CI workflow `snmp-peer.yml` installs `snmpd` and `snmp` from apt and sets `OPENCAP_REQUIRE_SNMPD=1`; elsewhere the peer tests print a message and skip. Ten replies captured from `snmpd` are the `snmp/frames` vectors, and the testkit's encoder is checked against one byte for byte.

**Not verified.** AES-192/256 key extension and SHA-2 authentication (the distribution's `snmpd` lacks them), a real device.

## D-363: SNMP values and quality

**Decision.** A number must fit the tag's dtype or the tag is `bad_decode`; INTEGER, Counter32, Gauge32, TimeTicks and Counter64 are numbers; an OCTET STRING in a number dtype is read as a decimal number when it is one; `bool` reads 1 as true and 0 and 2 (TruthValue false) as false; a `string` is printable UTF-8 as it is, other bytes as hex pairs with colons, an IpAddress or OID in dotted text; Opaque float and double (`9f78`, `9f79`) are read as numbers. noSuchObject, noSuchInstance and endOfMibView make that tag `bad_config`. No answer, a v3 authentication failure or a malformed reply is `bad_comm`. `snmp/values` has the vectors.

## D-364: SNMP credentials come from environment variables, never from the project

**Decision.** `community_env`, `username_env`, `auth_password_env` and `priv_password_env` name variables read when the driver connects; the keys `community`, `username`, `password`, `passphrase` and similar are refused at load time with a message that does not repeat the value. No community means `public`. Nothing secret is logged or put in an error, in `identity` or in a debug print. The KEPServerEX importer drops the community, user and passwords of the export and tells the operator which `*_env` parameters to set. A test checks the engine's output and the project file for the community.

**Why.** The owner's rule for this driver (and the way `opcua_client` already handles its user and password).

## D-365: SNMP browse is a walk; the tree is found without reading all of it

**Decision.** Children of a folder are found by walking from `browse_root` (default mib-2) with GETBULK (GETNEXT on v1), and after the first object of a child that has more below it the walk jumps past that subtree (`folder.child.4294967295`), so listing `mib-2` takes a few requests. A scalar's `.0` is folded into the tag; a table's rows are the tags of the column's folder; tag names have no dots (`ifDescr_3`, `enterprises_54321_4`). A listing stops at `max_walk` objects (20000) and says so. The type of a generated tag follows the SNMP type; the description holds the type and any text.

## D-366: SNMP reading: chunks, tooBig, v1 noSuchName, a new socket after a timeout; `identity`

**Decision.** GET goes in chunks of `max_per_request` (10); on tooBig the chunk is halved and the limit kept per device (as the BACnet and FINS drivers do). A v1 `noSuchName` is pinned to the object named by the error index and the rest is asked again. After a timeout or a reply that does not match, the socket is replaced, so a late answer cannot be taken for the next request. `connect()` sends one `sysUpTime.0` GET. `identity` returns `model` (sysDescr), `object_id`, `uptime_s`, `contact`, `name`, `location` and `snmp_version`.

## D-340: the `iec104` driver: a native codec and controlling station; lib60870 only as a CI peer (ADR-0017 accepted); the OSS-first check

**Decision.** `engine/crates/opencap-iec104` (codec, no I/O: APCI, ASDU, CP24/CP56, the closed `Request` type) and `engine/drivers/iec104` (`opencap-driver-iec104`) implement the client subset of IEC 60870-5-104 natively (ADR-0017, ADR-0018 order: the permissive Rust crates of the spike are pre-1.0 and one-author, lib60870-C is GPL-3.0 and ADR-0007 keeps copyleft out of the engine). The driver is a controlling station: STARTDT/STOPDT/TESTFR, general and counter interrogation, spontaneous, periodic and background values, 25 monitor types with and without CP24/CP56 times, k/w and t0 to t3, several common addresses, reconnect, browse. **Owner decision (2026-12-04):** lib60870-C may be a CI test peer, as a separate process built from source and never linked, vendored, copied or shipped; no GPL crate is in `Cargo.toml`, so `cargo deny` stays clean; `NOTICE` and `oss-reuse.md` say so (D-348).

**Why.** A client needs a few frame types; the standard's remaining surface (commands, parameters, files) is where a station gets changed. Owning a small codec that two independent peers check is cheaper than trusting a young dependency.

## D-341: IEC 104 is read-only by construction

**Decision.** `opencap_iec104::request::Request` is `GeneralInterrogation` (C_IC_NA_1, 100), `CounterInterrogation` (C_CI_NA_1, 101; FRZ is always 0, so it never freezes or resets a counter) and `Read` (C_RD_NA_1, 102); `SENDABLE_TYPE_IDS` is `[100, 101, 102]` and there is no constructor for another type. Layers of test: the codec's `tests/read_only.rs` (every request the encoder can make, the enum, the type ids, the source scan with comments and strings blanked), the driver's `tests/read_only.rs` (no command, set-point, clock, reset or parameter type is named; one `write_all(` in `conn.rs`, which frames only what `Request::asdu()` returns; U frames are link control only; an address with a write prefix is refused), and the simulator, the lib60870 peer and the engine test, which count what arrived: an ASDU other than 100 or 101 fails them. The simulator answers any other type with a negative confirmation and counts it.

## D-342: IEC 104 tests: the testkit station, vectors, fault cases, property tests

**Decision.** `opencap-testkit` gets `Iec104Sim` (several common addresses, every monitor type with and without time tags and any quality bits, interrogation, counter interrogation, spontaneous and periodic reports, end of initialisation, fault switches; an encoder of its own, not the codec's) and an `iec104_sim` example for the UI test. `drivers/iec104/tests/sim.rs` covers values, quality, time zones, the k/w window, t1 and t3, bad sequence numbers, an unknown ASDU type, a truncated frame, a refused common address, a missing ACT_TERM, reconnects and browse; `tests/fuzz.rs` (codec and driver) fuzzes the decoders and the address parser with proptest. `tests/conformance/iec104/` holds the vectors in format 1: `frames/lib60870.json` (ASDUs captured from lib60870-C by `capture_frames.py`, expected from what the peer was told to send), `frames/types.json`, `time.json`, `control.json`, `errors.json` (laid out by hand with a Python script that shares no code with opencap), `frames/apci.json` and `addresses/grammar.json`; `tests/conformance.rs` runs them and checks that every one of the 25 monitor types has a vector.

## D-343: IEC 104 addresses: `[CA.]IOA[.TYPE][.ATTRIBUTE]`

**Decision.** `47.1001` is common address 47, object 1001; a bare `1001` uses the device's first common address. An optional type (`SP`, `DP`, `ST`, `BO`, `NA`, `NB`, `NC`, `IT`, or any monitor type name; a time-tagged name means the same measurand) makes a point of another kind `bad_decode`. An attribute reads `VALUE`, `FLAGS` (the quality octet), one quality bit (`IV`, `NT`, `SB`, `BL`, `OV`, a `bool`) or `TIME`. CA is 1 to 65534, IOA 0 to 16777215. `write:`, `set:`, `select:`, `cmd:`, `sync:`, `reset:`, `freeze:` and eleven more prefixes are refused with reason `write`, as the other drivers do. A number longer than ten digits is a syntax error, which is how an overflow is avoided.

**Not verified.** That this is the syntax of KEPServerEX's "IEC 60870-5-104 Client" driver (the PTC site could not be read); the importer keeps tag addresses as they are and says so.

## D-344: IEC 104 values and quality

**Decision.** Quality in priority order: IV is `bad_decode`; NT is `stale`; OV (and an invalid counter, and a float that is not finite) is `bad_decode`; SB and BL are information and stay `good`, readable through `.SB` and `.BL`. A point missing after a complete interrogation is `bad_config`, before one `stale`, one of another type than the address names `bad_decode`. A number must fit the tag's dtype or the tag is `bad_decode`. Normalised values are raw / 32768. A double point is `bool` (on = state 2) or `uint16` (the state).

**Why.** The spike's table (§5.1) mapped five bits to five qualities; SB and BL say how the value was obtained, not that it is wrong, and a SCADA engineer who needs them reads the bit.

## D-345: IEC 104 time stamps

**Decision.** CP56Time2a is converted with the device's `time_zone` (IANA name, default UTC: the standard does not say which zone a station uses); the SU bit resolves the repeated autumn hour. A time with IV, or a field out of range, is replaced by the arrival time and counted (`device_time_rejected`). CP24Time2a has minutes only and takes the hour nearest to now (plus or minus 30 minutes). `use_device_time: false` always uses the arrival time. The engine counts staleness from the read (`stale_by_read_time`), as for DNP3 (D-323).

## D-346: IEC 104 connection: the APCI state machine

**Decision.** `conn.rs` owns the socket: TCP connect within t0, STARTDT act and its confirmation within t1, I frames numbered modulo 32768 with k outstanding at most, an S frame after w received frames or t2, TESTFR after t3 idle, t1 on every unacknowledged frame. A frame out of order, an acknowledgement of a frame never sent, more than k unacknowledged, a STOPDT from the station, a framing error or t1 expiring closes the connection (`ConnectionLost`); the next scan reconnects. Defaults are the standard's (k 12, w 8, t0 30, t1 15, t2 10, t3 20 s); `w <= k` and `t2 < t1` are checked, and fractions of a second down to 0.05 are accepted so the tests stay fast.

## D-347: IEC 104 reading: the latest value per object, interrogation when due

**Decision.** A session task owns the socket and a shared `Station` (the latest value per (CA, IOA)); `read` returns from it without asking the station. A general interrogation (QOI 20) is sent per common address, one at a time, at connect, every `gi_interval_s` (3600; 0: only at connect and after an end of initialisation), and again after M_EI_NA_1. A counter interrogation (RQT 5, FRZ 0) is sent only when a tag reads integrated totals, at connect and every `counter_interval_s` (0: only at connect). A refusal of every common address blocks the device; of one, makes its tags `bad_config`; an interrogation with no answer within `gi_timeout_s` is a communication error; a missing ACT_TERM is accepted after that time with the objects in. `identity` returns counters, so a station's behaviour is visible.

## D-348: IEC 104 test peer: lib60870-C 2.4.1, a separate GPL process, CI only

**Decision.** `engine/drivers/iec104/tests/lib60870_peer/peer.c` is ours and only calls lib60870's API; `build.sh` clones the pinned tag (commit `7a388e3e`) on the CI runner, builds the library and `peer.c` into one throwaway executable, and `.github/workflows/iec104-peer.yml` runs `tests/peer.rs`, which starts it as a separate process on a free port and talks to it over TCP. `OPENCAP_REQUIRE_IEC104_PEER` makes a missing peer fail instead of skipping. The peer serves two common addresses (floats with IV and NT, CP56 and CP24 times, double point, step, normalised, scaled, bitstring, a single point with SB and BL, a counter, one spontaneous float per second), refuses an unknown common address with COT 46, and prints every message it receives; the test requires that the only I frames it received were types 100 and 101 and that it never printed `FORBIDDEN`. It found nothing to fix in the driver, which is what an independent peer is for; it does not cover redundancy groups, TLS, or a real device's habits. The codec was written before the lib60870 headers were opened (only the API names were read from them); the frames in `lib60870.json` are what it sent.

**Licence.** lib60870 is GPL-3.0. It is never linked, vendored or copied into the repository, never shipped, and no GPL crate is in `Cargo.toml`; `NOTICE`, `oss-reuse.md` and ADR-0017 §6 say so.

## D-349: IEC 104 browse and tag generation

**Decision.** Browse lists what the station reported in its general interrogation: a folder per common address (with the object count), an entry per object whose address is `CA.IOA`, whose dtype follows the family (`bool`, `uint16` for a double point, `int16`, `uint32`, `float32`, `int16`, `int32`) and whose description is the type name, the current value and the quality. Browse forces a counter interrogation so counters appear. An object the device has a tag for is marked. Screenshots: `docs/ui/screens.md`, `tests/ui/iec104.js` (English with screenshots, and a pseudo language where every visible string must come from the table).

## D-350: IEC 104 in the KEPServerEX import

**Decision.** A device of the driver "IEC 60870-5-104 Client" (also "IEC 60870-5-104" and "... Master") maps to `iec104` with port 2404 unless the properties name one. The host, the port and the common address are read by property key suffix (`DESTINATION_HOST`, `DESTINATION_PORT`, `COMMON_ADDRESS` and the like); the report says that this is not verified against a real export, asks to check the common address when none is found, and says that tag addresses are kept as they are and one not in the `CA.IOA` form reads `bad_config`. k, w and the timers stay at the standard values.

## D-351: IEC 104: what is not done

**Not done.** The server side (north) for SCADA; redundancy groups (several connections to one station, one started) and TLS (IEC 62351-3); commands, set points, clock synchronisation, reset process, parameter loading and file transfer (forbidden by D-341); types outside the 25 monitor types, M_EI_NA_1 and the three interrogation ASDUs (protection events, packed status, other profiles) are counted and ignored; the wizard has no field for the list of common addresses (it is typed in the JSON box). **Unverified:** everything about a real RTU or relay (its time zone, how it terminates an interrogation, which quality bits it sets, how it numbers objects); the KEPServerEX property and address syntax; behaviour of a station that allows only one client at a time when two opencap instances connect.

## D-380: the `ads` driver: a native codec, `ads` (ads-rs) not adopted (ADR-0020); the OSS-first check

**Decision.** `engine/drivers/ads` (`opencap-driver-ads`) speaks AMS/TCP on port 48898 with a codec of its own. The order of ADR-0018 was followed: the `ads` crate 0.4.4 (MIT/Apache-2.0) passes `cargo deny` but is a blocking client whose API includes `write`, `write_control` and notifications, so the read-only rule would sit on a wrapper; it is a development dependency, used as a test oracle. No C library was considered. Registered like the other drivers: `KNOWN_DRIVERS`, `NEEDS_PORT`, the catalogue, both schemas, `api/openapi.json` (1.16.0), the UI driver list and default port 48898, the `driver-ads` feature (default).

**Why.** Three request types are all a reader needs; the rest of ADS is where a PLC gets changed.

## D-381: ADS is read-only by construction: three requests, three layers of test

**Decision.** `codec::Request` is `ReadDeviceInfo` (1), `Read` (2) and `ReadState` (4); there is no way to build another. Symbols are read by place (index group, offset, size from the symbol table), never by symbol handle (ReadWrite 0xF003) or sum command (ReadWrite 0xF080 to 0xF086). Notifications are not used. `tests/read_only.rs` checks the enum and command ids, 2,000+ encoded frames, the sources (a forbidden name fails; comments, strings and unit tests are blanked first; the scanner has a self-test) and that the one `write_all` is in `conn.rs`. The simulator, the pyads peer and the engine end to end test count every command that arrives. `write:`, `set:`, `notify:`, `sum:` and similar address prefixes are refused with the reason.

## D-382: ADS addresses: symbol, index group and offset, absolute `%M`

**Decision.** Three forms. A **symbol** as TwinCAT writes it: `MAIN.nCounter`, `GVL.Pumps[2].rSpeed`, a leading dot (`.gData`), a bit of an integer (`MAIN.wStatus.3`), matched without case like IEC 61131-3. An **index group and offset**: `0x4020:16`, the group as a number, `0x` hexadecimal or `M`, `I`, `Q` (0x4020, 0xF020, 0xF030), a bit after a dot (`0x4020:16.3`), a string's length after `#` (`0x4020:100#40`). An **absolute address**: `%MB10`, `%MW10`, `%MD10`, `%ML10`, `%MX10.3` and `%I`, `%Q` alike, which are the byte offset in that group. The text opencap writes reads back as the same address (`ads/addresses` vectors).

**Not verified.** That `%I` and `%Q` offsets are the byte offsets the I/O process image uses on every TwinCAT version and I/O mapping; `%M` is documented as group 0x4020.

## D-383: ADS tests: the testkit device, golden AdsLib frames, pyads and ads-rs as independent checks

**Decision.** `opencap-testkit` gets `AdsSim` (device info, state, Read of memory areas, symbol and data type tables, symbol version, router errors, faults, counters; refuses and counts what is not a read) and an `ads_sim` example for the UI tests. `tests/conformance/ads/frames/requests.json` holds request bytes that Beckhoff's AdsLib builds (captured through pyads 3.6.0); the encoder reproduces them. `tests/peer.rs` runs the pyads test server and reads device info, state and variables; `tests/oracle.rs` uses ads-rs as a client and decodes the simulator's symbol and data type uploads with it, and the driver's parsers must agree field by field. `.github/workflows/ads-peer.yml` installs pyads 3.6.0 and sets `OPENCAP_REQUIRE_ADS_PEER=1`.

**Said plainly.** pyads' server answers a Read only at the exact index group and offset of a variable and its symbol upload is a stub; there is **no independent ADS server that serves a symbol table**. The upload formats are checked against ads-rs's decoder only, and the simulator's encoders and the driver's parsers have one author. Nothing has run against a real PLC.

## D-384: ADS values and quality

**Decision.** A number must fit the tag's dtype or the tag is `bad_decode`. Bit types, `SINT`/`USINT`/`BYTE`, `INT`/`UINT`/`WORD`, `DINT`/`UDINT`/`DWORD`, `LINT`/`ULINT`/`LWORD`, `REAL` and `LREAL` follow the symbol's ADS type (`raw_of_base`), a plain index group address follows the tag's dtype. `bool` is not zero; a bit address reads a bit of the integer. `STRING` is read up to the first zero (UTF-8, else Latin-1), `WSTRING` is UTF-16. `ads/values` has the vectors. An ADS error about an address (symbol not found, index group or offset invalid, size invalid) makes that tag `bad_config`; any other error code, a timeout or a lost connection is `bad_comm`; a Read that comes back short is `bad_decode`.

## D-385: ADS symbol table: uploaded once, version-checked, read again after a stale address

**Decision.** Symbol tags are resolved from the table the driver uploads with Reads of 0xF00F (sizes), 0xF00B (symbols) and, when a tag goes into a structure or array, 0xF00E (data types), capped at `max_upload_bytes` (16 MiB). The table is cached; every `symbol_check_s` (30, 0 = never) the driver reads the symbol version (0xF008) and uploads again when it changed, and it does too after an error that says an address is gone (invalid group, offset or size, symbol not found). Tags that name symbols are planned in blocks of 50 and neighbouring places are merged into one Read up to `max_gap` (16 bytes) and `max_read_bytes` (4096); when a merged Read is refused its parts are asked one by one so one bad address does not take the rest.

## D-386: ADS connection: one request at a time, a timeout closes it, router errors explained

**Decision.** One request is outstanding; the answer is matched by invoke id and a frame with another id is skipped. A timeout, a short frame or a frame with a bad header closes the connection (`ConnectionLost`) and the next scan reconnects. `connect()` reads the device info, so a wrong NetId or port shows at once. AMS error 6 (target port not found) says to check `ams_port` and that the runtime runs; 7 (target machine not found) says the PLC has no route for this client's NetId and how to add one (the NetId is `source_net_id`, else the local IPv4 address and `.1.1`). `identity` returns `vendor`, `model` (the device name), `firmware`, `ads_state`, `device_state`, `ams_net_id` and `ams_port`.

## D-387: ADS browse and tag generation

**Decision.** Browse lists the symbol table as a tree: programs and global lists (`MAIN`, `GVL`) are folders, structures and arrays expand (arrays up to `max_array` elements, `[1]`, `[2]` ...), a tag's address is the symbol path (`MAIN.stPump.rSpeed`, `MAIN.aLevels[2]`), its dtype follows the ADS type, its description is the IEC type and the program's comment (`UDINT: counts every scan`). The folder id is the address, so the browse dialog marks a symbol the device has a tag for. Types the driver cannot read as a value (pointers, references, interface pointers, REAL80, a compound type with no members) are listed with a note and no dtype, so the browse dialog shows them but cannot generate a tag from them. `tests/ui/ads.js` runs browse, review, apply, address help and the New Device wizard against a live engine and the testkit device, in English (with screenshots, `docs/ui/screenshots/ads`) and the pseudo language.

## D-388: ADS in the KEPServerEX import

**Decision.** A device of the driver `Beckhoff TwinCAT` (also `Beckhoff TwinCAT ADS` and `Beckhoff TwinCAT Ethernet`) maps to `ads` with port 48898. A `DEVICE_ID_STRING` that is an AMS NetId (`<192.168.1.10.1.1>`) becomes `params.ams_net_id` and its first four numbers the host, with a note to confirm; an IPv4 address becomes the host; a host name is kept with a note that `params.ams_net_id` must be set. Tag addresses are kept as they are. The report says the Beckhoff properties are not read (their keys are not verified against a real export), so `ams_port` stays 851.

## D-389: ADS: what is not done

**Not done.** Notifications (they put state in the PLC and need two commands the read-only rule forbids; ADR-0020 point 6); symbol handles and sum reads (ReadWrite); writes of any kind, WriteControl; ADS over UDP, the AMS router service on a PC (a client talks to the PLC's TCP port directly, the PLC needs a route for this NetId), secure ADS (TLS, PSK); TwinCAT 2 symbol tables are read like 3's but not tested; pointers, references and interface types (listed in browse, not readable), `REAL80`; `LTIME` is read as an unsigned 64-bit number of nanoseconds without a time type; a field check against a real PLC.
## D-390: the engine's Windows service runs as LocalService; `service start|stop|status|prepare` (RT-05, RT-08; #57)

**Decision.** `opencap-engine service install` registers the service as `NT AUTHORITY\LocalService` by default (`--account NetworkService|LocalSystem|DOMAIN\user`, `--password` or `OPENCAP_SERVICE_PASSWORD`); it was LocalSystem. New subcommands: `start` and `stop` (wait for RUNNING and STOPPED, fail with the exit code if the service stops while starting), `status` (prints the state; exit 0 running, 3 not running, 4 not installed) and `prepare` (the ProgramData layout, ACLs and a starter config). `opencap.env` in `%ProgramData%\opencap` is read into the environment before the engine starts (the twin of `EnvironmentFile=`; the service account cannot write it).

**Why.** The owner's requirement is a low-privilege default (RT-05: "the engine never needs Administrator rights"); LocalService needs no password and reaches PLCs and brokers. The state commands make the portable install and the CI tests scriptable without `sc.exe` parsing. ADR-0021.

## D-391: ACLs of `%ProgramData%\opencap` (RT-05)

**Decision.** `service prepare` cuts inheritance on the root and on `config`, `data` and `logs` and grants Administrators and SYSTEM full control and the service account modify on the three subfolders, read and execute only on the root (secrets file). `icacls` with well-known SIDs sets them. Nobody else, including Users, has access. The pure part (`svcplan.rs`) is unit-tested on Linux, the real ACLs by `smoke-msi.ps1`. A `--config` outside ProgramData gets no ACL change, only a note.

**Why.** RT-05 asks for the manual's "remove broad inherited read rights"; the root being read-only for the service keeps the token file out of reach of a compromised engine process, as on Linux.

## D-392: the MSI: WiX 5, native service tables, `service prepare` as its one custom action (#34)

**Decision.** `deploy/windows/opencap-engine.wxs`, built by `build-msi.ps1` with WiX 5.0.2 (extensions UI, Util, Firewall). Per-machine, `Program Files\OpenCap`, service installed and started by the MSI tables with restart-on-failure from the Util extension, event source in the registry, Start menu entry "OpenCap Web UI", firewall feature off by default (`ADDLOCAL=ALL`), a wizard with licence and feature tree (silent installs skip it), `SERVICE_ACCOUNT` / `SERVICE_PASSWORD` properties, `REMOVEDATA=1` on uninstall. Major upgrades stop the old service, replace the file and start the new one; data and config are never touched. Unsigned.

**Why.** ADR-0021 has the alternatives. The custom action runs the engine's own code so the zip and the MSI cannot drift.

## D-393: the Windows installer is built and installed in CI; the release attaches the MSI

**Decision.** `windows-installer.yml` (windows-latest) builds the MSI, a second MSI one patch version higher and the portable zip, then `smoke-msi.ps1` installs, checks, restarts, kills, upgrades, uninstalls, reinstalls, purges and exercises the zip, failing on any error. Pull requests run it when `deploy/windows/`, the service code or the workflow change. `release.yml` calls it on tags and in the nightly dry run, attaches `opencap-engine-<version>-windows-x86_64.msi` and builds the Windows zip with `package-portable.ps1`, so it carries the service scripts and a README; the asset check was extended for the MSI.

**Why.** "Installs" is only true if an installer was run. A real SCM, real ACLs and the real MSI on a clean runner are the nearest thing to the M4 clean-VM acceptance (RFC 0001 section 5) that CI has; plant hardware and a clean Windows 11 VM remain open.

## D-403: Outbox location: refuse what cannot work, warn about what defeats durability

**Decision.** `opencap check`, `GET /api/v1/project/validate` and the engine's start look at every durable agent's outbox file (`opencap-north/src/saf_check.rs`). An **error** (check exits 1, validate says `ok: false`): the path is empty or a directory, the directory cannot be created (a file is in the way), or the service user cannot write in it (a probe file is created and removed; nothing else is created by a check). A **warning**: a network file system in `/proc/self/mounts` (`nfs`, `nfs4`, `cifs`, `smb3`, `smbfs`, `sshfs`, `9p`, `afs`, `ceph`, `glusterfs`, `fuse.*`), a RAM disk (`tmpfs`, `ramfs`), or a UNC path. A server never refuses to start because of a location: the outbox opens degraded instead (D-404).

**Said plainly.** A Windows mapped drive and removable media cannot be told from a local disk without a system call, which the workspace forbids (`unsafe_code = forbid`); they are not reported. The Rust engine is the only engine: there is no second implementation of the warning texts to compare, so they are pinned by unit tests with fake mount tables, not by a shared fixture. `GET /api/v1/project/pending` does not yet name the old path and message count when `saf.path` changes (SAF-03's last requirement). A bug found on the way: the write probe was named by the process id only, so two checks at once (the API's validate and a start) took each other's probe for a fault; it is now unique per call.

## D-404: Outbox that cannot be opened, and the disk reserve

**Decision.** Every durable agent opens its outbox with `open_or_degraded`, which never fails. If the file cannot be opened (at start or later) the agent keeps a bounded memory queue (`saf.memory_max_messages`, default 10,000, oldest dropped and counted in `saf_dropped_memory_total`), logs `saf.open_failed` and tries again every 30 s. When it opens, the memory messages go into the file in order before any new one. A corrupt file is moved aside (`<file>.corrupt-<time>`, with its `-wal` and `-shm`), never deleted (`saf.corrupt`). `/health` says `status: degraded`, `saf_ok: false`, `saf_problem` (`unavailable` or `disk_low`) and `saf_problem_agents`; the node keeps polling and serving the API.

`saf.min_free_bytes` (default 500 MiB, checked at most once a second with `fs4`) and `saf.disk_policy` resolve the open question of SAF-06 against LOG-36: `drop_oldest` (the default: the queue may not grow, a new message pushes out as many bytes of the oldest as it adds) or `refuse` (the new message is not queued and is counted; for sources that would rather lose the newest than any queued row, and the logger turns it into a group error). Both count in `saf_dropped_disk_total` and `dropped_disk`, log `saf.disk_low` (flood-controlled per agent) and show `state: disk_low`.

**Said plainly.** A message queued in memory is lost if the process dies while the file is unusable; that is the price of keeping the node running and is shown (`memory_messages`). The write-ahead log of a file that was opened is not sized into the reserve. Bug found in the existing outbox code: the Sparkplug node drained its outbox only once, right after a birth, so a message that was queued while the session was up (a publish that failed, or one queued while paused) waited for the next reconnect; it now drains on every tick of a born session.

## D-405: Outbox controls: pause, resume, purge

**Decision.** `POST /api/v1/north/{agent}/outbox/pause|resume|purge` (admin only like every non-GET route, audited as `outbox.pause`, `outbox.resume`, `outbox.purge`) and `GET /api/v1/outboxes`, `GET /api/v1/north/{agent}/outbox` (any token). A pause holds back forwarding and the outbox keeps queueing; it is **not** persisted (a restart forwards again), because a pause nobody remembers would hold data for days. A purge needs `If-Match: <messages the caller saw>` (428 without, 422 not a number, 412 with the current count when it changed): under load the count moves, and a purge must not delete what the operator never looked at. The audit record is written **before** the delete and a purge whose audit cannot be written deletes nothing (503). The switch to turn store and forward off (SAF-01) and the forward mode (SAF-08, on hold) are not offered; the north servers stay read-only (ADR-0008).

## D-406: Sizing estimate in `opencap check`

**Decision.** `check.outage_hours` (default 24, 0 to 8760) is the outage the outboxes should ride out. For the MQTT agent and the Sparkplug node: messages per second from the devices' publish settings (an interval device sends `1000 / interval_ms`; an on-change device is sized for its worst case, one message per scan), times a message size of a fixed overhead plus a share per enabled tag (MQTT 200 + 70 per tag, Sparkplug 60 + 30 per metric), times the outage. It warns when the product is more than the agent's size cap (and says how long an outage the cap covers) or more than the disk has free above the reserve, and prints a table; `validate` returns the same as `outboxes` and in `warnings`.

**Said plainly.** The sizes are constants, not a payload built from placeholder values, so they are an estimate within perhaps a factor of two; the running node's own figure (`outage_covered_s` from the last five minutes' rate) is the better one. The data logger is not estimated (how many tags a group selects is only known when the node runs). There are no `tests/conformance/check/` vectors: there is no second engine to compare with, and the unit tests pin the arithmetic.

## D-407: One outbox per durable agent, and their system tags

**Decision.** MQTT keeps `saf.path`; the Sparkplug node uses `sparkplug.outbox`, else `<saf.dir>/sparkplug.sqlite` (`saf.dir` default `data/outbox`); a logger destination uses `<logger.outbox_dir>/<destination>.sqlite`. A node file in which two agents name one file is refused at load (`outbox_layout`), spelled however (`./data/x` and `data/x` are one file). The Sparkplug outbox of earlier versions (`data/sparkplug-outbox.sqlite`) is **moved** to the new place at the first start, with its side files, without losing a message; if both files exist the new one is used, the old one is left alone and `saf.legacy_ignored` says so. The MQTT outbox is **not** moved: an operator's `saf.path` stays valid and a running site is not surprised (ADR-0011 amended). `saf.*` stays restart-only.

Every durable agent has a `_System._North.<agent>` folder (`mqtt`, `sparkplug`, `logger-<destination>`) with the outbox tags of the catalogue, one source for the metrics, the API and the tags; new tags `_OutboxPaused`, `_OutboxDroppedDisk` and `_OutboxMemoryMessages` and the real capacity (`_OutboxCapacityBytes` is what the size cap and the reserve leave) and usable disk. A logger folder has no `_Connected` and `_Published` (the logger has no one peer).

**Said plainly.** The Streams (`opencap-streams`) outbox is not wired in the runtime, so a stream has no outbox file yet; its place is `<saf.dir>/<stream-id>.sqlite` when it is. The REST client has no outbox. The Sparkplug TCK was not run for this change.

## D-395: OPC UA server limits: the keys, the ranges and what the stack does with them

**Decision.** `opcua_server` gets `max_monitored_items_per_subscription` (100000), `max_queue_size` (1 to 100, 100), `max_notifications_per_publish` (1 to 65536, 65536), `max_queued_notifications` (20) and `max_session_timeout_s` (60) beside the existing `max_sessions`, `max_subscriptions_per_session`, `max_monitored_items`, `min_publishing_interval_ms`, `min_sampling_interval_ms` and `max_references_per_browse`; ranges are checked at load (`must be >= 1`, `must be between 1 and N`), in `node.schema.json` and `poller.schema.json`, and by conformance vectors. A client over a limit gets `BadTooManySessions`, `BadTooManySubscriptions` or `BadTooManyMonitoredItems` (per item); a faster publishing or sampling interval, a longer queue or a longer session timeout is revised to the limit, as Part 4 allows.

**Why.** IF-08 asks for the manual's limits as keys with the manual's defaults where they make sense. KEPServerEX's 'minimum session timeout' and 'retransmit queue' have no counterpart: async-opcua has no minimum hook and derives the retransmit queue from the publish requests.

**Not done.** Counting refused sessions and subscriptions (the stack refuses them without a hook; items and logins are counted).

## D-396: OPC UA server: our own node manager instead of the stack's simple one

**Decision.** `engine/north/opcua/src/manager.rs` implements `InMemoryNodeManagerImpl` for the tag namespace. The stack's simple node manager caps monitored items per subscription only and starts a sampler thread for read callbacks this server never registers; ours keeps the set of handles it accepted, refuses an item over `max_monitored_items` with `BadTooManyMonitoredItems`, reports `BadNodeIdUnknown` for a node that does not exist (the stack default made such an item Good and silent), and feeds the live counters (`opcua_monitored_items`, the status). `diagnostics_enabled(true)` gives the session and subscription counters, read once a second.

**Why.** A server-wide cap is the only protection against a client that opens many subscriptions of many items. The stack stays async-opcua 0.19 (MPL-2.0, already a dependency, `cargo deny` clean); no new crate was added except `prometheus` (already in the workspace) for the node's metrics.

## D-397: OPC UA server: request decode limits

**Decision.** The stack decodes a request into at most 1000 array elements and 5 chunks of 64 KiB, so a Read or CreateMonitoredItems of about 600 nodes failed with 'Array length exceeds decoding limit'. The server raises `max_array_length` (100000), `max_message_size` (16 MiB) and the chunk count, and bounds `TranslateBrowsePaths` and Browse by `max_references_per_browse`. `tests/many_items.rs` subscribes 3000 items at a 100 ms sampling rate and reads all of them in one request.

**Why.** KEPServerEX clients send thousands of items in one call; the default would have made the server unusable at the 100k-node scale NFR-1 names.

## D-398: OPC UA server security: policies, the trust list and the default policy

**Decision.** Policy None is offered only when `security_policies` lists it; secure policies need `pki_dir` (or an explicit certificate and key), the server certificate is generated in `own/`, and a client certificate must always be trusted (`trust_required` is not a switch). The stack looks up a trusted certificate by the file name `CN=<name> [<thumbprint>].der` and checks `rejected/` before `trusted/`; `trust.rs` lists, trusts, rejects and deletes by SHA-1 thumbprint and writes files under that name, and `normalize_trusted` renames a certificate copied in by hand within five seconds. `trusted_certs_dir` without `pki_dir` is mirrored into the trust list and is changed there (the API answers 409 for trust and reject). Logins come from environment variables only; a refused login is counted (`opcua_auth_failures_total`) and logged as `opcua_server.login_refused` without a password.

**Default.** `security_policies` stays `[None]` on loopback; validation refuses None on a non-loopback endpoint unless `allow_insecure_remote`. Changing the default would break every loopback setup; the status page warns when None is offered.

**Not done.** `x509_users` is accepted and logged as unsupported at start; Basic128Rsa15 and Basic256 are not offered.

## D-399: OPC UA server settings API and page: only limits are editable

**Decision.** `GET /api/v1/opcua-server` (settings, defaults, revision, live status), `GET .../status`, `PUT .../limits` (an admin, `If-Match`, the 11 limit keys only, probe-validated by loading the result, written with the `.bak` and audit line `opcua_server.limits.update`, applies at the next reload) and `GET/POST/DELETE .../certificates[/{thumbprint}[/trust|reject]]` (an admin, each audited as `opcua_server.certificate.*`). The page `#/opcua` (`opcuaserver.js`, D-399 in `docs/ui/screens.md`) has General (status against the limits, the limits form), Security (read only) and Trusted Clients. Security settings (policies, users, anonymous, paths) stay file-only, as the stream connections and logger destinations do (RFC 0006, D-284): a project edited through the API cannot widen who may connect.

**Why.** The limits protect the node and are safe to change remotely; security is the one thing an attacker who stole an API token would change first.

## D-400: OPC UA server: reading and writing the PKI folder

**Decision.** The listing reads `own/`, `trusted/` and `rejected/` on every request (no cache, so a certificate dropped in by hand shows at once); an unreadable file is listed with its error; moving a certificate copies then deletes (a rename fails across devices); an equal certificate under another file name is replaced, not duplicated. The stack re-reads the folders on every session, so no restart is needed. Windows: file names contain `[`, `]` and `=` and are built with `Path::join`, never by string concatenation with `/`.

**Tested.** Unit tests in `trust.rs` and the end-to-end cases in `tests/security.rs` (a trusted client connects, an untrusted one is refused and appears in `rejected/`, trusting it lets it in without a restart).

## D-401: OPC UA server: writes stay refused

**Decision.** Every variable is `AccessLevel = CurrentRead` for every user and `Write` answers `BadNotWritable` (the address space refuses before any value is touched; our `write` maps the stack's `BadUserAccessDenied` to `BadNotWritable` because the node itself is not writable, Part 4 5.10.4). No setting makes a tag writable from OPC UA: ADR-0008 and RFC 0002 make a tag writable only through the write path (`Tag.write`, `rest` only today), and OPC UA is a later phase of it. `tests/props.rs` writes the value, a property and an attribute as every kind of user.

**Why.** The request asked that writes be permitted only through tag access rules; the access rule that exists says no tag is writable over OPC UA yet, and the tests prove the rule rather than a switch. Alarm and logger write-back are out of scope for the same reason.

## D-402: OPC UA server: tag properties and what is not served

**Decision.** A scaled tag has `EURange` (`Range` from `eng_lo` and `eng_hi`) and `EngineeringUnits` (`EUInformation`, UNECE Recommendation 20 id where `units` is a known unit, the text always) as `PropertyType` variables; the tag's description is the node's `Description`. A percent deadband filter works on a tag with a range and is `BadDeadbandFilterInvalid` on one without, which is the specification's answer. Arrays and structures are not served (the tag types have none), the per-device `_System` nodes are not built, and OPC UA Alarms and Conditions are not built; `docs/northbound/opcua-server/gaps.md` lists them with the reason.

**Why.** Half-built conditions or arrays would mislead a SCADA engineer into trusting what is not there.

## D-408: KEPServerEX import: say what is not imported; a real-shape fixture

**Decision.** `import_summary.json` gets a `not_imported` section, and the console a `not imported:` line, whenever the export holds aliases, Advanced Tags, Custom Alarms or a Data Logger (alias names and count, Advanced Tag groups and opaque blobs, alarm areas and opaque blobs, log groups and items). Nothing is converted from them. `problems` is unchanged (the 29 problems of the real export stay 29), the section is absent when the export has none (the golden of the old sample is untouched). `scripts/sanitize_kep_export.py` turns a real export into a reduced anonymous fixture (words become synthetic words made of letters only, so the same-address heuristics still see "same signal" and "different signal"; hosts become 10.77.x.y; secrets become `CANARY_*` strings); the committed `tests/fixtures/kep_real_shape.json` is its output, pinned by `tests/kep_real_shape.rs` (counts, exclusions, the problem list, a second import changes nothing, no canary in any output).

**Why.** The first real export (141 channels, 22,412 tags) imported without a bug, but its alias, data logger and Advanced Tag containers were dropped without a word, and a SCADA engineer moving over would find out at cut-over. The Advanced Tag and Custom Alarm containers of that export are opaque `*_HASHED_LEGACY_BLOB` byte arrays with no property names, so no converter can be written from it; `docs/import/index.md` says what an export would need to carry.

## D-409: Test peers: start-up is retried, never skipped

**Decision.** The opendnp3 peer test helper and the `opencap-ab-server` test start the process on a probed port; a process that exits or says nothing within 20 s is killed and started again on a new port (up to 8 and 5 times), with its stderr (the simulator's output) in the panic message. `peer.cpp` catches the bind failure of `AddTCPServer`, prints it and exits 3. A test with a script as the peer proves the retry.

**Why.** `free_port()` closes the port it probed, so a parallel test can take it before the peer binds; opendnp3 then throws and the process dies with nothing on stdout (the "empty output instead of `ready`" of `opendnp3_unsolicited_reports_when_asked_for`), and the simulator's 5 s wait for a listener is short on a loaded Windows runner. Not run against the real peer in this environment (no route to the sources it builds from); the retry itself is tested.

## D-410: OPC UA client: the configured client certificate is generated when both files are missing

**Decision.** `certificate` and `private_key` params naming two files that do not exist make the driver generate a self-signed pair there (application URI as the first alternative name, the key mode 0600); one of the two missing is an error that names it, never a new key for an old certificate.

**Why.** `docs/drivers/opcua-client` and `docs/driver_params.md` promised it; the code passed the paths to the stack, which only generates a pair in its own `pki/own/`, so the device failed with "Cannot read cert". Found by the cross-feature run (two engines over a secure policy).

## D-411: A repeatable cross-feature end-to-end run

**Decision.** `tests/e2e/cross_feature.py` runs a real `opencap-engine run` against a real mosquitto: the simulator, a derived tag, limit and rate alarms, the MQTT data, state and event topics, acknowledge over REST; the logger to SQLite and CSV with an unwritable destination, pause, resume and drain; five `kill -9` cycles; a CSV directory and an outbox on a full 2 MB tmpfs; clock jumps (libfaketime, wall clock only); two engines over OPC UA with an untrusted client certificate that an admin then trusts; project export, validation errors and API roles. CI runs it as its own workflow (`e2e-cross-feature.yml`), where a SKIP fails it.

**Why.** The new features were each tested alone. Fault injection and the broker were not.

## D-227: Import into an existing project is a pure three-way merge (ADR-0013 step 2)

**Context.** A re-import of the same KEP export must not overwrite what the owner confirmed in the project (SubDeviceIds, hosts, renamed tags), yet must bring in what changed in the export.

**Decision.** `config::import_merge::merge_import(base, ours, theirs, excluded)` is a pure function over channels: *base* is the previous import, *theirs* the new import, *ours* the current project. Per field: unchanged in the export → ours; unchanged in the project → theirs; both changed differently → a `field` conflict and ours is kept. Devices are keyed by `id`, tags by `name`. Dropped by the export and untouched by you → removed; dropped but edited → `removed_by_import` conflict and kept; removed by you but changed in the export → `removed_by_you` conflict and it stays removed. Without a base (`None`) the project wins everywhere and only new devices are added, with a note. Conflicts are reported, never silently resolved; grants and streams are not part of channels and are never touched.

**Check.** `tests/import_merge.rs` holds the case table (13 cases, including idempotence).

**Not done.** Wired in D-412.

## D-412: Importing into an existing project v2 is the three-way merge, written through the normal project write (ADR-0013 step 2)

**Context.** D-226 writes a project v2 into an empty directory; D-227 is a pure merge that nothing called. Importing a new KEPServerEX export into a project that the owner has since edited must keep those edits and still bring in what KEPServerEX changed.

**Decision.** `config::import_project` runs `import_merge` with base = `config/.import-base.json` (the channels and excluded list of the last import, written by `--format v2` and by every merge; no credentials, 0600, not part of the config revision), ours = `project.json`, theirs = the new import, and writes the result as one new revision: validation, `.bak`, revision +1, `If-Match` (428/412), audit `config.import_kep`, an unaudited change is put back. `project.json` is written first and the base second; a failure of the base write puts the project back, so a crash never leaves a new base with an old project. The CLI (`import-kep --format v2 --into <dir> [--dry-run] [--prefer yours|import]`), the staged API (`POST /project/import`, `?prefer=`) and the UI import page call the same code. Conflict policy: the operator's value wins (`prefer=yours`, default), the export wins with `prefer=import`; either way the conflict is reported with both values. Streams, derived tags, alarms, log groups, `node.yaml` and write grants are never touched, and the merge fails (422, nothing written) if a grant would change or a merged channel cannot be read back (the #375 review: it was silently dropped before). A device or tag that something in the project still names is kept when the export drops it, with the reason. Probable renames (same driver, host, port, params, at least 80 percent of the addresses) are reported only. The excluded list is merged three-way and entries for devices that are in the project are dropped. Without a base the project wins and only new devices are added. `GET /whoami` has `import_writable`; OpenAPI 1.18.0.

**Check.** `tests/import_merge.rs`, `tests/import_merge_props.rs` (idempotent re-import, operator edits survive, additions and removals), `tests/import_project.rs` (the sanitized `kep_real_shape.json` re-imported with a device added, removed, an address changed and a rename; 428/412; audit failure; base write failure), `opencap-engine/tests/import_into_cli.rs` (dry run writes nothing, exit codes, kill during apply), the API test `the_kep_import_merges_into_a_project_v2_through_the_api` (auth on every verb), and `tests/ui/import_merge.js` (English and pseudo-language, screenshots in `docs/ui/screenshots/import/`).

**Not done.** The reference scan for derived tags, alarms, streams and log groups is by path strings; globs are not expanded, so a stream selected by a pattern does not protect a device. A rename is never applied automatically.

## D-413: A driver setting that is a list of numbers or words is a typed field, not only a JSON edit

**Context.** The New Device wizard and the device dialog render a driver's `params_schema` as form rows (booleans and choices as selects, numbers and text as inputs). A list was left to the JSON box, so the IEC 104 `common_addresses` could only be typed as `[47, 48]` inside JSON. Every other parameter of `iec104`, `ads`, `snmp` and `bacnet_ip` (AMS NetId and ports, SNMP version, security level and protocols, BACnet device instance, read method) already had a row.

**Decision.** `pvFields` also renders a property of `type: array` whose items are integers, numbers or strings, as one text input (`kind: list`): values separated by commas, spaces or semicolons, the catalogue default as the placeholder. Integer items are checked against the schema's `minimum`, `maximum` and `integer`; a bad entry shows the same params error as a bad number and writes nothing; an empty field removes the key. It is the same mechanism for both the wizard and the dialog (no per-driver code), and the JSON box stays and stays in step. Objects (none in the catalogue today) still use the JSON box.

**Check.** `tests/ui/iec104.js` types the stations (refusals of `0` and of a word, then `48`, the JSON box shows `[48]`, the created device has `common_addresses: [48]`); `ads.js` (AMS NetId, AMS port, source port), `snmp.js` (version, security level, authentication protocol, repetitions) and `bacnet.js` (read method set and put back to the default, segmentation) type their settings in the wizard and read them back from the saved device; English and pseudo language; screenshots `07-wizard-communications.png` of the four drivers.

**Not done.** No conditional rows (the SNMP v3 fields are shown for v1 and v2c as well, as KEPServerEX shows its tabs); an SNMP `username_env` that names an unset variable makes a browse of an unsaved device fail even for v2c (seen while writing the test, not changed).

## D-414: The import merge expands the patterns of a `select` when it asks what still uses a device

**Context.** D-412 kept a device or tag the export dropped when a derived tag, alarm, stream or log group named its path, but a pattern (`Plant/**`) was skipped, so a stream or log group selected by a pattern did not protect its device. The engine has no stream resolver yet (D-412: no build runs a stream), so the one definition of a pattern is RFC 0006 section 3.

**Decision.** `config::streams::path_pattern_matches` implements it (`*` and `?` inside a level, a `**` level across any number of levels, case-sensitive) and `Protect::from_project` takes the channels of the project, so it can expand `select.include` of streams and log groups against the devices and tags that exist: the `group:` prefix selects the tags `Group.Tag`, `device:` the devices, `event:` nothing; `select.exclude` takes tags (and `group:`/`device:` entries) out; a pattern that selects no tag of a device that has no tags yet still protects the device when it could name something below it. Exact paths work as before. Also fixed: the exact entries of `select.exclude` no longer count as a use, and the keys of `columns` of a wide log group (its tag paths) do count. The kept device or tag is reported as `removed_by_import` with `still used by stream s1` as before.

**Check.** `tests/import_merge.rs` (patterns with `**`, `*`, `?`, excludes, `device:`, `group:`, column keys, a device without tags), `path_patterns_follow_the_rfc` in `streams.rs`, and the property test, which now passes the channels.

**Not done.** When the engine gets its stream resolver, it should share `path_pattern_matches`. An exclude never removes the protection of a device that has no tags.

## D-415: The pseudo-language check follows a marker pair across the text nodes of a rich string

**Context.** D-412 dropped the `<code>` and `<strong>` of `import.intro`, `import.stubs_text_v2` and `import.env_heading`, because `tests/ui/live_world.js` judged each text node alone: with the markers around a string, the text inside an element of an `x-rich` string is a node of its own, in the middle of the pair, and was reported as untranslated.

**Decision.** The strings have their markup again (the `x-rich` renderer of the page already built it; no new key, no split strings). `untranslated` in `live_world.js` keeps the marker depth running from one text node to the next, as `browser_smoke.js` always did.

**Check.** `tests/ui/import_merge.js` asserts the file names and the command of the intro and the file name of the SubDeviceId note are `<code>` elements, in English and in the pseudo language (where the whole page still has no string outside the table).

**Not done.** The `<strong>` of `import.env_heading` shows only when an import carries credentials; the test export has none, so that one is not checked in a browser.

## D-416: The browser tests run in CI; the kill-during-apply test is shown to run on Windows

**Context.** The Playwright tests of `tests/ui` ran only on a developer's machine, so a change of the UI or the engine could break them unseen. The crash-safety test of the import (`killing_an_import_at_any_moment_leaves_a_whole_old_or_new_revision`, D-412) is not `cfg`'d for any platform and the Windows job runs `cargo test`, but nothing would have shown if a platform filter or an `ignore` had silenced it there.

**Decision.** `tests/ui/run_all.sh` is the one list of the browser tests and of the simulator each needs; `.github/workflows/ui-tests.yml` builds the engine and the testkit examples, installs Playwright (`1.63.0`, pinned) with `npx playwright install --with-deps chromium`, and runs it on pull requests and pushes that touch `engine/**` or `tests/ui/**`. Each test starts its own engine on free ports and runs in English (with screenshots) and, where it supports one, in the pseudo language. On a failure the job uploads the logs, the screenshots, a screenshot of each page still open, and a Playwright trace (`UI_TRACE_DIR`; `live_world.js` keeps them). There are no retries: a test that is flaky is a failure. The Windows job runs the kill test by name with `--nocapture` and fails unless it reports `ok` and the kill points it reached.

**Check.** The first CI run found a race in `alarms.js` (the page's refusal was read right after the click; it now waits for it). After that the suite passed three times at once on one 4-core machine and the CI job passed twice. On Windows the kill test ran in the plain `cargo test` and in its own step (kill points reached there: 29 old, 2 project only, 9 new of 40), so the atomic replace by rename and `TerminateProcess` behave as on Linux; no change to the writer was needed. `tests/ui/browser_smoke.js` is not in the list: it was written for the removed Python test harness (a fake poller that changes `FLOW_1`, sets identities and a demoted state) and needs a rewrite for the engine; it stays as it is, unrun.

**Not done.** Firefox and WebKit; Windows or macOS browsers; a PostgreSQL destination for the logger page.

## D-417: A project v2 is edited through the API like the v1 files were, and the API still cannot touch a write grant

**Context.** The owner converted to v2 and the UI said "Configuration editing is off". The channel, device and tag routes refused a project v2 (409) and `whoami` said `config_writable: false`.

**Decision.** `ConfigWriter` works on the devices document of whichever layout the directory has: `devices.json` of a v1 config, the `channels` and `excluded` of `project.json` of a v2 project (its other sections, `streams`, `alarms`, `derived` and `log_groups`, are kept as they are). The rules are the ones the v1 files had: `If-Match` (428/412), the new project loaded as the engine would load it before anything is written (422 names the field), an atomic write that keeps `project.json.bak`, one audit line, and the file put back when the audit line cannot be written. `whoami.config_writable` is true for an admin with a config directory, v1 or v2. `devices_map.yaml` and `overrides.yaml` have no equivalent in a project v2 (their values are fields of the device, `publish.sub_device_id` and the overrides), so the map and override routes answer 409 and say which device route to use. Write grants stay out of the API's reach (RFC 0002 section 14.2): an edit of a v2 project is refused (422) when it adds, changes or drops a `writes` block of a device or a `write` block of a tag; a patch that does not mention them leaves them alone, and deleting a device, tag or channel takes its grants with it.

**Check.** `a_project_v2_is_edited_in_project_json_with_the_other_sections_kept` and `the_api_cannot_add_change_or_drop_a_grant_in_a_project_v2` in `config/writes.rs`; the API tests for `whoami` and for the streams routes now edit channels in a v2 project.

**Not done.** `opencap-engine init` for a fresh v2 project, the quickstart configs as v2, the docs, and an end-to-end test with the real binary (the next steps of the same issue).

## D-418: A fresh configuration is a project v2: `opencap-engine init`, and the quickstart configs are v2

**Context.** The owner's second node started from a v1 quickstart and had to be migrated before the UI could edit it.

**Decision.** `opencap-engine init [--config DIR] [--instance NAME] [--title T]` writes `project.json` (version 2, no channels) and `node.yaml` (the MQTT broker, the store-and-forward path, the API on 127.0.0.1:8080 with the admin token named by `OPENCAP_API_TOKEN`, the audit log) into an empty directory, loads them back before it returns, and refuses a directory that holds any configuration file (v1 or v2). No secret is written. A directory without a configuration says so and names `init`. `quickstart/config-sim`, `config-modbus` and `config-opcua` are project v2 (they were converted with `config migrate`, so they load to the same devices).

**Check.** `config::init` unit test; `tests/v2_edit_e2e.rs` starts a real `opencap-engine run` on an `init` directory, builds a channel, a device and tags over the API, reloads, edits, restarts and deletes, with the simulator's values flowing and the audit chain verified.

**Also.** `demo/config` (shipped as `example-config`, the Windows starter config) is a project v2 too; the deployment, install, run, user-guide and Windows pages describe `project.json` + `node.yaml` and the writable config directory (the web UI and the API write `project.json`). Legacy v1 files stay loadable and `config migrate` stays.

**Not done.** A first `run` on an empty directory does not create the files by itself (it names `init`).
**Not done.** The docs (next step); a first `run` on an empty directory does not create the files by itself (it names `init`).

## D-419: The runtime starts the streams task on start and on every reload; the sink only counts until the outbox arrives (RFC 0006 P1 step 3a)

**Context.** The streams engine existed (D-214 to D-218) but no process started it, so a project with streams only loaded with a warning.

**Decision.** `Poller::restart_streams` builds a `StreamsPlugin` from the project's streams over the active and derived channels and spawns it as a north plugin, at start and after each reload (stopped before the channels change, like the alarms and the logger). Nothing runs while `streams.enabled` is false in `node.yaml` or no stream is enabled; a stream that cannot be built (a `jq` or `script` shape, which this build does not have, or a template error) is listed with its reason and the others run. The engine's events a stream can trigger on (`device_status_changed`) reach it from the log: the log formatter already feeds `eventlog::global()`, which now also broadcasts the lines of those events, and the runtime turns them into `EventObs`. `GET /api/v1/streams/_status` (any token; `_` cannot start a stream id) answers `{running, reason, streams: [{id, state: running|idle|disabled|error, frames, messages, skipped, filtered, errors, selected_tags, reason?, last_error?}]}` for the configuration loaded at the last reload. `LoadedConfig.streams` carries the project's streams. The load warning per enabled stream now says the build "does not deliver streams to a broker yet".

**Check.** `tests/streams_e2e.rs` runs a real engine: a template stream counts messages, a `jq` stream is an error with its reason, a disabled stream is listed, a reload after disabling a stream stops it, and `streams.enabled: false` stops them all. A unit test covers the event feed.

**Not done.** The outbox and the MQTT sink (the stream sends nothing yet), system tags and Prometheus for the counters, test-publish and pause/resume (the next steps of RFC 0006 P1).

## D-420: PLC writes ship in the first release: the `writes` feature is compiled into every build, off by default (amends D-115 and ADR-0008)

**Decision.** Owner decision, given directly to the lead on 2026-12-04: PLC writes must ship in the first release. This lifts the earlier hold "the `writes` feature is not in a release build" (D-190, the test `writes_not_in_release.rs`). `writes` is now a **default feature** of `opencap-engine`, so the release binaries, the container image (`Dockerfile`, `FEATURES=""`) and the desktop installers (`desktop.yml`) contain the write path; a build that must not can still use `--no-default-features`. Nothing else of RFC 0002 changes: writes stay **off by default** and need all of the node switch (`writes.enabled` and a listed interface), the device switch with a pinned identity, a `write` grant on the tag (hand-written in `project.json`: the API, the UI and the importers cannot create or change one, D-417) and a role the grant lists; Modbus TCP and Logix only; every §14 prohibition, the audit chain, the kill switch, the two-person rule and the maintenance window stay.

**The invariant that replaces the old guard.** `writes_not_in_release.rs` is gone. `writes_in_release.rs` pins (1) that `writes` is in the engine's default features and that the release, desktop and Docker builds keep them (and that the release workflow's smoke test greps `opencap-engine info` for `plc writes: built in`), and (2) with the **real binary** and a project that has a device switch and a grant: a default `node.yaml` (no `writes` section) answers `enabled: false` in `whoami`, `/writes/status` and `/about` (`writes_built: true`), every write route refuses (`write.node_disabled`), and the layers are then added one at a time: node switch with no interface (the configuration is refused at start-up), no device switch (`write.device_disabled`), no grant (`write.no_grant`), a grant for admins only (`write.role`), a viewer (403); only with all of them present does an operator get a preview and the confirmation write. CI now also builds and tests the core, API and the two drivers **without** the feature (crates alone) so a build without it keeps working.

**Visible in the product.** `GET /api/v1/about` has `writes_built`; `opencap-engine info` prints `plc writes: built in (off until the node, the device and the tag enable them)`; the release notes list writes as included with their limits (nothing validated on a real PLC, no fence between two nodes: enable writes on one node per plant).
## D-430: the Streams page shows what the streams are doing (UI, on GET /api/v1/streams/_status)

**Decision.** The Streams page reads `GET /api/v1/streams/_status` (any token, so viewers see it too) and shows, per stream, a state
(`running`, `idle` shown as "waiting for data", `disabled`, `error`), the numbers since the last reload (frames, messages
**produced**, skipped, filtered, errors, selected tags) and, for an error, the engine's `reason` and `last_error` verbatim with their
time; when `running` is false a line above the table says so with the engine's `reason`. "Messages produced" is the honest label:
until the delivery PR the sink only counts. The status and the list are read again every 4 s while the page is open and visible
(`poll` skips hidden tabs) and at once when the tab becomes visible again, so a change made elsewhere shows without reloading the
page; an engine without the route shows no status. The numbers describe the configuration loaded at the last reload (as the route says):
a stream saved but not yet reloaded shows as it was. Tested against the real route: a running stream's counters rising, an error
stream with its text, the node line after disabling every stream and reloading, polling (2 calls in 9 s visible, none hidden).


## D-421: PLC writes on a project v2: the whole path is tested with the real binary, and a grant is authored by hand

**Decision.** The v2 write path is proven end to end against the Modbus TCP and the Logix simulators, with a counting proxy
on the wire: request, preview, confirm, two-person approval (the requester cannot approve, a viewer cannot), a
`maintenance_only` tag (refused while no window is open, an operator cannot open one, 8.5 h is refused, 8 h works, closing
shuts it), the kill switch (refuses even an admin, survives a restart, only deleting `writes.disabled` clears it), and an
audit chain that verifies. Everything refused puts no frame on the wire; every write is exactly one frame. Nothing was found
broken. A grant is authored only by hand in `project.json` (and the node's switch and tokens in `node.yaml`), checked with
`opencap-engine check` and loaded with a reload or restart: documented with a worked Modbus holding-register example in
`docs/configuration/writes.md`.

**What the config API does with grants (D-417, now tested on the real binary).** A device read with `GET /api/v1/devices/{id}`
and put back whole with `PUT` keeps its grants; a `PATCH` that does not mention a grant leaves it alone; an edit that adds,
changes or drops a grant is refused with 422 and the file is byte-for-byte unchanged.

**Not covered.** Nothing here ran on a real PLC (the live check is `docs/plan/writes-live-check.md`), and there is no fence
between two nodes (ADR-0012 is not built): enable writes on one node per plant.

## D-422: A stream's messages go through the outbox of its connection to the broker; the link is per connection (RFC 0006 P1 step 3b)

**Context.** The streams task shaped messages and counted them (D-419) but sent nothing.

**Decision.** For every connection of `node.yaml` an enabled stream sends to, the runtime opens one MQTT link (`MqttLink`, credentials by environment variable, TLS as configured) with its **own outbox** `<streams.outbox_dir>/<connection>.sqlite`, agent `streams-<connection>`. The outbox is the same store-and-forward as the other agents' (degraded mode, disk reserve, capacity = the sum of the streams' `delivery.max_bytes`), so `/api/v1/outboxes`, `/api/v1/north/streams-<connection>/outbox[/pause|resume|purge]`, the metrics and the system tags (`_System._North.streams-<connection>`) cover it with no new code. A link of a stream connection belongs to somebody else's broker, so it publishes no `online`/`offline` status and leaves no will on the node's status topic (`LinkOptions.status_topic`). Each message carries the stream's QoS and retain flag (`MqttLink::publish_qos`) and the topic its template rendered. The sink only appends: `delivery.rate_limit` is a token bucket that drops what exceeds it (counted `rate_limited`), `drop: newest` refuses a message when the outbox is full (counted `refused`), the default `drop: oldest` is the outbox's own policy, and `delivery.retry` sets the link's reconnect backoff. A link whose settings did not change survives a reload with what is in its outbox; one that is not wanted any more is stopped and its outbox closed (the file stays). `GET /api/v1/streams/_status` adds `queued`, `rate_limited`, `refused`, `delivery_error`, `connection` per stream and `connections[]` (name, outbox agent, connected, last error).

**Check.** `tests/streams_e2e.rs` runs a real engine against a small MQTT broker of the test (`tests/common/minibroker.rs`, no installed broker needed): messages queue while the broker is away, arrive in order with the stream's topic, QoS and retain flag once it is up, the node's own status topic is not touched, and a paused outbox sends nothing and sends its backlog when resumed.

**Not done.** `delivery.durable: false` is treated as durable (every stream has an outbox); test-publish, a per-stream pause/resume, stream counters as system tags and Prometheus (the next PR); other sinks than MQTT.
## D-432: the first release's streams are templates only: the jq and JavaScript shape tabs are disabled in the editor (UI)

**Decision.** Following the owner's decision that the first release ships streams with templates only, the stream form opens on the
Template tab and the **jq** and **JavaScript** tabs are disabled, with the title "Coming after the first release" and a note under
the tabs ("Templates only for now ... the engine does not run them yet"), so nobody picks one by mistake. A stream that already has a
jq or script shape (from the files or an older build) keeps its own tab enabled, so its text stays visible and editable, with a
warning that it will not send anything until it is switched to a template; the other tab stays disabled. The Monaco editor document
(D-212) is not loaded unless such a stream is opened. The editor, the preview's "not available in this build" notice and the `script` shape in the
schema stay as they are: this is the UI hiding a choice, not removing the code. Tested on a real engine: a new stream (both tabs
disabled, clicks ignored, no editor frame), a template stream, a jq stream (jq tab on, JavaScript off, warning, gone when switched to Template).


## D-424: The project is the only configuration layout: the v1 files, `config migrate` and the map and override routes are gone (owner decision; supersedes D-224 and the v1 notes of D-225, D-226, D-417)

**Context.** The first release has no installed base on the old layout, and two layouts doubled every writer, importer and test.

**Decision.** `project.json` + `node.yaml` is the only configuration. Removed: the loader of `poller.yaml`, `devices.json`, `devices_map.yaml` and `overrides.yaml` (a directory that holds only those files, or nothing, fails to load with one message: the folder is an old pre-release layout, start fresh with `opencap-engine init` or import the export again with `import-kep`, the old files are left untouched; no release ever had the old layout, so none is named); `opencap-engine config migrate` and `POST /api/v1/project/migrate`; the v1 staged import and `import-kep`'s v1 output and `--format` flag (an import writes a project, or merges into one with `--into`); the writer's YAML branches; the routes `GET /api/v1/map`, `/overrides` and every `PUT/PATCH/DELETE` under `/api/v1/map` and `/api/v1/overrides` (a device's SubDeviceId, topic and settings are fields of the device, `PUT/PATCH /api/v1/devices/{id}`); the `serial_ports` mapping (a serial device carries its transport, host and port); the `map_entry`, `override` and `has_override` fields of the channel, device and tag resources and `map_entry`, `map_defaults` and `device_override` of `GET /api/v1/project/schema` (it has `channel`, `device`, `tag` and `publish`). The OpenAPI file is 2.0.0 because fields and routes were removed. `config_revision` covers `project.json` and `node.yaml`. The desktop app writes a project on its first start and leaves an old directory alone. `opencap-engine init` creates a project (D-418).

**Grants and replacements.** A `PUT` of a device or a tag (a replacement) that does not mention `writes` / `write` keeps the existing grant, so an editor that does not know about grants neither loses one nor is refused (422); a body that sets a different grant, or `null`, is still refused (RFC 0002 section 14.2).

**Check.** The workspace tests run on projects only; `tests/import_stage.rs` covers the staged import into a project; the loader test names the old files.

**Not done.** The web UI still calls the removed routes in its device editor and has a Convert button (the UI worker removes them).
## D-433: the outbox page drops out-of-order reads; the outbox browser test no longer races (flaky test, root cause)

**Decision.** `tests/ui/outbox.js` failed now and then ("pause turns into resume": the row said Paused, the Resume button was not yet visible) and,
under load, at a second place ("a purge of the count that was seen goes through"). Causes found: (1) the Data Logger status page reads
`GET /api/v1/outboxes` from two places at once, its poll and the read after a pause, resume or purge; an answer asked for earlier but
delivered later was applied over the newer one, so Running and Pause came back for a moment after Paused and Resume had been shown. The page now
numbers its reads and drops an answer older than one already shown (`dlOutboxes` in `datalogger.js`): a real page fix, not only a test fix. I could not
reproduce this one locally in 24 runs; the explanation fits the symptom and the code but is from reading, not from a captured failure.
(2) The purge check retried only 10 times against a queue that, while paused, grew every 300 ms and is refused as stale whenever a
row arrives between the page's count and the request; on a loaded machine nearly every try was stale (reproduced: 1 failure in 8 parallel
runs). The test's log group now fires every second and the loop allows 60 tries. The test also waits (15 s) for the buttons after it sees the
state text instead of reading them once. After the fix: 16 of 16 parallel runs pass (8 at a time on one machine).


## D-423: A running stream can be paused, resumed and test-published; its counters are in `/metrics` (RFC 0006 P1 step 3c)

**Decision.** `POST /api/v1/streams/{id}/pause|resume` (admin, audited, the audit record written first) stops and restarts what a running stream sends: while paused what it makes is dropped and counted (`paused_dropped`), the state in `/streams/_status` is `paused`, a reload keeps the pause and a restart does not. `POST /api/v1/streams/{id}/test-publish` (admin, audited) shapes one message of the saved definition from the live values, as the preview does, and queues it through the stream's own connection with its topic, QoS and retain flag, also while paused; 409 when the stream is not running, 422 when the dry run makes no message. The counters of every stream are the gauge `stream_count{stream,counter}` of `/metrics`. The OpenAPI file is 1.21.0.

**Check.** `tests/streams_e2e.rs`: an operator token gets 403, a test message reaches the in-test broker, a paused stream sends nothing and keeps the pause over a reload, resume sends again, and the audit chain verifies.

**Not done.** The counters as system tags.

## D-434: the UI drops project v1 (owner decision: v2 only): no Convert flow, no map or override screens, no v1 notices

**Decision.** With the engine reading project v2 only, the UI no longer has: **Convert to project v2** (the button, the dry-run dialog, `POST /api/v1/project/migrate`
calls; D-231 is withdrawn), the Streams "needs a project v2" state, the "needs a project v2" notices of log groups, derived tags and alarms (their
`supported` flags are gone), the channel override select and the override column of the Config page, the "publish defaults" form (`/api/v1/map`), the
device editor's publish-map and override forms and the override badges (`/api/v1/map/...`, `/api/v1/overrides/...`, `map_entry`, `override`, `has_override`).
How a device is published is part of the device: the device editor has a **Publishing** section (SubDeviceId, topic, env, mode) that is the device's
`publish` block. The UI no longer reads or sends a removed route or field, so the engine can drop them (#421). Texts that named `devices.json`,
`devices_map.yaml`, `overrides.yaml` or `poller.yaml` now say `project.json` and `node.yaml`; the import page describes the merge only.
**A bug fixed on the way:** the device editor saved with a PUT of the whole device read back from the API. A PUT replaces the device, and a write
grant read back is not the stored one, so a device with grants could not be saved ("write grants cannot be added or changed through the API"). The
editor now sends a PATCH of what the form edits (`mergeDiff` of `params` and `publish`, null for a removed key); the tags and their grants are not
touched. Left as it is, not part of this change: the inline tag edit of that page still PUTs a tag without its `write` block.
Tests: `import_merge.js` asserts the file name `project.json` in the intro (the v1 names are gone); the Chromium suites for alarms, data logger,
derived tags, OPC UA server and the import merge pass on an engine that still has the old routes; the device, channel and config pages were checked by hand
against a v2 node (no request to a removed route, a device with grants saves, Publishing round-trips, clearing SubDeviceId and topic removes them).


## D-435: A stream's numbers are system tags `_System._Streams.<id>.*` and `stream_*` series of `/metrics` (RFC 0006 §11.1)

**Decision.** Every declared stream has a folder `_System._Streams.<id>` (read-only like all system tags, selectable by other streams) with `_State`, `_Frames`, `_Messages`, `_Published`, `_Dropped`, `_RateLimited`, `_PausedDropped`, `_Skipped`, `_Filtered`, `_ScriptErrors`, `_Rejected`, `_Lag`, `_OutboxCount`, `_OutboxBytes`, `_RatePerS`, `_LastError`, `_LastErrorTime`. The state is `disabled`, `faulted` (the stream could not be built), `idle` (streams off or none enabled), `paused`, `connecting` (its connection's link is down), `backlog` (messages wait in the outbox) or `ok`. `/metrics` has the same numbers as `stream_published`, `stream_dropped`, `stream_skipped`, `stream_script_errors`, `stream_rejected`, `stream_outbox_messages`, `stream_outbox_bytes`, `stream_lag_seconds`, `stream_rate_per_second` (label `stream`) and `stream_state{stream,state}`; `stream_count{stream,counter}` stays.

**Deviations from the RFC.** (1) The series are `stream_*`, not `opencap_stream_*`: no metric of this engine has a prefix, and the RFC's name would be the only one. (2) The outbox of a stream is the outbox of its connection (D-422), so `_OutboxCount`, `_OutboxBytes` and `_Lag` are that outbox's and are shared by the streams of one connection. (3) `_ShapeUsP99` is not provided: the shapers do not time themselves yet; `_Rejected` is 0 until dead letters exist. (4) `_RatePerS` is the rate over the samples of the last minute, taken when the system tags or `/metrics` are refreshed.

**Check.** `tests/streams_e2e.rs::a_streams_numbers_are_system_tags_and_prometheus_series`: with no broker the state is `connecting` or `backlog`, every tag and series exists, and the state is `ok` once the broker has the backlog.


## D-436: `delivery.durable: false` is a bounded memory queue; a message the sink can never send is a dead letter (RFC 0006 §7)

**Decision.** (1) A stream with `delivery.durable: false` no longer uses the outbox: `MqttLink::publish_volatile` puts its messages in a bounded in-memory queue (`delivery.max_bytes`; `drop: oldest` drops the oldest to make room and counts `ring_dropped`, `drop: newest` refuses and counts `refused`) that the link sends ahead of the outbox. They are lost when the process stops or a connection breaks while they are in flight. The size of a connection's outbox is the sum of its *durable* streams' `max_bytes` (at least 1 MiB). The queue is shared by the non-durable streams of one connection and bounded by the cap each message is offered with. (2) A message the link can never send (a topic the client refuses, a packet over the link's limit; `MqttLink::reject_reason`) is not queued: it is a dead letter, counted (`rejected`, `_Rejected`, `stream_rejected`), kept in `<streams.outbox_dir>/dead.sqlite` (the newest `delivery.dead_max` per stream, default 1000, 0 keeps none, up to 100000), and the stream goes on. If the file cannot be opened the letters are kept in memory. `GET /api/v1/streams/_status` has `rejected`, `ring_dropped` and `dead_letters` per stream.

**What this does and does not cover.** The shaper already refuses a topic with `+`, `#`, NUL, a leading `$` or `/`, a trailing `/` or an empty level (the message is counted as a shape error), so over MQTT a dead letter can only be a packet over the link's limit (256 MiB by default); the mechanism is there for the sinks that can say "rejected for good" (HTTP 4xx, P2). Tested with a link with a small packet limit (`streams_sink::tests`), not through a live engine, for that reason.

**Check.** Link unit tests (queue, drop oldest, drop newest, reasons), sink unit tests (dead letters trimmed to `dead_max`, ring counts), an e2e test that a non-durable stream leaves the outbox empty with no broker and delivers when the broker is there, the dead-letter store's own tests, and the conformance fixtures for `dead_max` (valid and out of range). The schemas and `api/openapi.json` have `dead_max`.

**Not done.** The dead letters are not in the API yet (next: `GET`/`DELETE /streams/{id}/dead`); no `stream.dead_letter` Event Log entry beyond the warning line.


## D-437: Stream routes: PATCH, `/metrics`, `/outbox`, `/dead`; `stream.faulted` and `stream.recovered` events (RFC 0006 §11)

**Decision.** `PATCH /api/v1/streams/{id}` is a JSON merge patch (RFC 7386) of the stored stream with its defaults filled in, validated like a replacement (422 with the field path), `If-Match` and audited as `stream.update`; an `id` in the patch must equal the path. `GET /api/v1/streams/{id}/metrics` (any token) is the numbers of the `_System._Streams.<id>` tags as JSON. `GET /api/v1/streams/{id}/outbox[?limit=]` is the outbox of the stream's **connection** (shared by its streams; pause, resume and purge stay `/api/v1/north/streams-<connection>/outbox/...`, so there is no `DELETE` that would empty other streams' messages) with the stream's dead-letter count and newest letters. `GET /api/v1/streams/{id}/dead[?limit=]` lists the dead letters; `DELETE` (admin, audited as `stream.clear_dead`, record first) deletes them. The Event Log gets `stream.faulted` (a stream is `faulted` or `connecting`, with the reason) and `stream.recovered` (it left that state), written when the system-tag task notices a change (once a second), and the existing `stream.dead_letter` and `stream.not_running` lines. `api/openapi.json` is 2.1.0.

**Not done: the idempotency key as an MQTT 5 user property.** The stream links speak MQTT 3.1.1 (`rumqttc` v4 client of the whole node), which has no user properties; moving a link to MQTT 5 changes the packet path, the acknowledgement handling and the broker compatibility of every stream and is a decision of its own. A consumer that needs a key can put one in the payload (`{{stream.id}}` and `{{count}}` are template names). The HTTP sink (P2) will send `Idempotency-Key`. `stream.script_suspended` waits for scripts (P3).

**Check.** `tests/streams_e2e.rs::a_stream_has_a_patch_metrics_outbox_dead_letters_and_events`: PATCH needs `If-Match` (428), refuses a trigger below the floor and a foreign `id` (422), keeps what it does not name, a stale revision is 412; metrics, outbox and dead answer and 404 for an unknown stream; clearing is admin-only and audited; the two events appear when the broker is away and when it is back. The OpenAPI drift tests pass.


## D-438: The Streams page: pause, resume, test message, the dead-letter limit, and what the page says about delivery; a docs page for streams

**Decision.** The Streams list shows, for an admin and a stream the engine runs, **Pause**/**Resume** and **Send a test message** (the routes of D-423), and the Running column says what the sink did: messages queued for the broker, and, when non-zero, how many were dropped (rate limit, full queue, paused, memory queue) and how many are dead letters. The editor has `delivery.dead_max`. Strings that said nothing was delivered ("checked and saved, but not run yet", "in this build nothing is delivered yet") are gone. `docs/configuration/streams.md` is the one page for streams (configuration, delivery, dead letters, controls, metrics, events, limits of the first release, the template language); the streams section of `configuration/index.md` points to it. `tests/ui/streams.js` (in `run_all.sh`) drives a real engine whose broker is away: the counters, pause turning into resume, a paused stream queueing nothing, a test message through a paused stream, the audit lines, the editor's range check and saved limit, a viewer without controls, and the pseudo language.

**A bug found by that test.** A stream whose broker was away, once paused, reported `stream.recovered`: the state label became `paused`, which the event code read as "not faulted". The fault is now judged from the connection and the build (a paused stream whose broker is away is still faulted).

**Check.** `tests/ui/streams.js` passes in English and pseudo; `tests/ui/outbox.js` and `alarms.js` still pass; `streams_e2e` passes.



## D-439: HTTP and file sinks, with one outbox and one drain per connection (RFC 0006 §6, §7)

**Decision.** `SinkSpec` gains `http` (`path` template, `method` POST/PUT/PATCH, fixed `headers`) and `file` (`path` template, `rotate` none/size/hourly/daily, `max_files`, `header`); `ConnectionCfg` gains `http` (`base_url`, `auth` none/bearer_env/basic_env, `timeout_ms`) and `file` (`directory`). The schemas (project, node, poller, OpenAPI) and the conformance fixtures follow. A stream still names a connection, never a host: an HTTP stream adds a path to the connection's `base_url`, a file stream writes under the connection's `directory`, and the rendered path is checked again after the template ran (no scheme, `..`, absolute path or empty part).

**Delivery.** A connection that is not MQTT gets a `StreamOut` (`crates/opencap-engine/src/streams_out.rs`): the SQLite outbox of D-422 (`streams-<connection>`, the same SAF file, API, metrics and system tags as an MQTT connection), written by the stream's sink and drained by one task strictly in order. A message is stored as `[envelope length][envelope JSON][payload]`; a `Sender` takes one message and answers accepted, retry or reject for good. A retry leaves the message at the head of the queue and backs off by `delivery.retry`; a reject becomes a dead letter (D-436) and the stream goes on. `Idempotency-Key` is the shape's own key or `<stream>:<instance>:<outbox row id>`, so a resend after a failure carries the same key. The drain does not start before the first `attach` of the project's streams, so a row left from the last run is never judged against an empty project. A row of a stream the project no longer has is a dead letter.

**Answers of an HTTP service.** `2xx` accepted; `401`, `403`, `408`, `425`, `429`, `5xx`, timeouts and refused connections retry; every other `4xx` and every redirect rejects (redirects are never followed). **Deviation from the RFC:** the RFC rejects all 4xx except 408/425/429; `401` and `403` retry here, because a rotated or mistyped token would otherwise turn the whole backlog into dead letters.

**Client.** `ureq` 3 (blocking, run on a blocking thread, MIT OR Apache-2.0) with `rustls-no-provider` and the roots of the operating system through `rustls-native-certs`. Its `rustls` feature would add `webpki-roots` (CDLA-Permissive-2.0), which `deny.toml` does not allow, and `platform-verifier` adds `webpki-root-certs` (same licence). A private CA that the host trusts works. `batch_max`, `expect` and a per-stream `Idempotency-Key` template are not done.

**File.** Lines are appended and synced to disk before they leave the outbox (after a crash the last batch may be written twice: at least once). A full file is renamed atomically to `<stem>.<stamp>.<ext>` and the oldest rotated files go past `max_files`. A non-durable stream (`durable: false`) is refused for HTTP and file sinks (the memory queue lives in the MQTT link).

**Check.** Sender unit tests against a loopback web server (503, 503, 200 keeps the order and the key; 422 is a dead letter; a refused connection retries; bearer and basic auth come from the environment), file tests (header once, size rotation with `max_files`, daily rotation, path escapes), config tests, `streams_e2e::http_and_file_streams_deliver_through_their_connections`, and `tests/ui/streams.js` (the editor offers the sink's own fields and only the connections of its type).

**Not done.** Kafka, NATS, SQL, InfluxDB (InfluxDB can already be fed through the HTTP sink with a template that writes line protocol), a private CA given by file, `batch_max`.


## D-440: Level 2 shaping: jq programs, run by `jaq` on a worker thread with a wall-time limit (RFC 0006 §5.4)

**Decision.** `shape: {"kind": "jq", "program": "..."}` runs. The frame goes in as JSON, each output is a message (a string raw as `text/plain`, anything else as compact JSON, `null` and `empty` send nothing); the sink's target is still the sink's template. The compile error carries line and column and is reported at load, in the build problems and in the preview. `jaq-core` 3, `jaq-std` 3 and `jaq-json` 2 (MIT), pure Rust. The host removes `env` (the secrets are in the process environment) and the definitions `debug`, `stderr`, `halt` and `halt_error`; `input` and `$ENV` do not exist.

**Limits.** `jaq` has no step budget and cannot be interrupted. Each program therefore runs on its own worker thread, the caller waits `streams.script.wall_ms` (default 50) plus 250 ms for scheduling, and a program that misses three frames in a row is **suspended**: every later frame of the stream is an error until the next reload, so one runaway program cannot stall the other streams (one missed frame is only that frame's error). The worker thread of such a program keeps running until the node restarts, so the node counts them (also when the shaper is dropped by a preview or a reload) and builds no new jq program once four are busy; a worker that finally returns is released from the count. This bounds what a runaway program in the editor can burn; it is written in the docs. Output is limited to `streams.script.output_max_bytes` and 1000 messages per frame. A runtime error is an error of that frame only. RFC 0006 §9.2's `call_budget` (steps) is not implemented for jq.

**Also.** The shaper is now `Shaper::{Template, Jq}` built by `Shaper::build(shape, sink, limits)`, with the node's limits passed to `StreamsPlugin::build` and `PreviewInput`; the editor's jq tab is enabled (D-432 kept the JavaScript tab disabled). The e2e project that used a jq stream as its "cannot be built" example now uses a script stream.

**Check.** `jq::tests` (the RFC example, each output a message, null/empty, the standard library without `env`, compile errors by line, runtime errors per frame, bad target, output limits, a program that never answers), preview tests, `streams_e2e::http_and_file_streams_deliver_through_their_connections` (a jq stream to HTTP) and `tests/ui/streams.js` (the jq tab, its preview and its error line).


## D-441: the node's own outputs are reported as built-in presets, not rebuilt on the stream engine (RFC 0006 §8)

**Decision.** `GET /api/v1/streams/_status` has a `builtin` list: `_default` (the MQTT agent: SubDevice JSON and IoT Gateway JSON per device, status topics) with its preset, connection state, messages published, messages queued for the broker and how many enabled devices use each format, and `_sparkplug` (preset `sparkplug_b`) when `sparkplug.enabled`. The Streams page shows them in a read-only **Built in** table. The agents are not touched: their bytes cannot change, so there was nothing to refactor and no template ever sees them (the RFC's "presets never run through templates").

**Golden tests.** The byte-identity gates the RFC asks for already exist and were recorded from the independent Python reference, not from this code: `opencap-north/tests/payload_golden.rs` (SubDevice JSON and the status payload), the `payload/iotgw` area of `opencap-conformance` (IoT Gateway JSON) and `north/sparkplug/tests/vectors.rs` (Sparkplug B bytes). They run in the workspace tests.

**Not done.** The built-in entries have no `GET /streams/{id}` form, no metrics route, no per-preset system tags and no `copy_of` ("customise"); the `_`-prefixed ids stay reserved. The `default` stream's delivery is still the node's `saf.path`, shown as the `mqtt` agent in the outbox API, not as a stream's.

**Check.** `streams_e2e::streams_run_report_their_numbers_and_follow_a_reload` (`builtin` lists `_default` only) and `tests/ui/streams.js` (the Built in table, its counters, no controls, translated in the pseudo language).


## D-442: the data logger writes to any database with an ODBC driver, through a node destination of `type: odbc`

**Decision.** `logger.destinations.<name>` takes `type: odbc` (spec section 1a): a `dsn` of the node's `odbc.ini`, or a whole
`connection_string_env`, with `user_env` and `password_env` for a DSN, a `dialect` (`auto` asks the driver), timeouts and
`batch_rows`. It is a `Sink` like the others: the outbox, the order, the backoff and the status are unchanged, and the rows and
the position (`opencap_logger_state`) are one commit, so "no loss, no duplicate" holds. A driver without transactions is refused
unless `at_least_once: true`. The code is `sink/odbc.rs` (`odbc-api`, feature `odbc` of `opencap-datalogger`, `logger-odbc` of the
engine, off by default because it links the system's driver manager) and the SQL that differs between databases is pure text in
`sink/odbc_dialect.rs`, tested without a driver.

**Why not the same as KEPServerEX.** The DataLogger keeps the DSN and the login in the project; here the data source is a node
setting and the login an environment variable, as for PostgreSQL, so that no project edit can send data anywhere. A DSN is connected
with `SQLConnect` (name, user and password as separate arguments), not by building a connection string, so no value can add a keyword;
this was also needed in practice: with `DSN=...;UID={x}` the PostgreSQL driver under unixODBC took the braces literally and looked for the role `{x}`.

**Found while testing.** The SQLite ODBC driver reports a constraint violation as `HY000`, not as class 23, so a refused row looked like
an outage and would have blocked the queue; for SQLite the driver's own code is read (18, 19, 20). Other drivers that do the same are
not covered (an Oracle driver, for one): they retry and show the last error.

**Review (#424).** (1) An array insert can be partly applied on a driver that reports success with a status array: the node cannot read
the array (odbc-api does not bind it, no `unsafe` in this workspace), so `batch_rows` defaults to 500 only for PostgreSQL and SQLite,
whose drivers are shown by tests to fail the whole array, and to 1 elsewhere. (2) Without transactions the position is saved after every
firing. (3) An Oracle session is set to `NLS_NUMERIC_CHARACTERS = '.,'`. (4) `text_encoding`: UTF-16 for SQL Server and on Windows, UTF-8
elsewhere; tried on Linux, `psqlodbc` refuses UTF-16 ("could not convert from wide characters to the current locale", it uses the C library's
locale, which a Rust process never sets), so UTF-16 cannot be the one default. (5) `schema.table` is refused for `dialect: sqlite`.

**Not done.** Oracle, SQL Server and MySQL are written to their documented types and statements but were not run (no server in CI):
only SQLite and PostgreSQL (`psqlodbc`) are; the UTF-16 path is run on SQLite only, and the Oracle session setting and the
`at_least_once` path are not run at all (no such driver here). The status array of an array insert is not read. No connection pool; no
start/stop or condition triggers (DL-10).

**Check.** `odbc_dialect::tests` (statements, types, quoting, values, refusal classes, with no driver), `tests/odbc.rs` (SQLite through
the SQLite3 driver: typed rows, once after a retry, a refused row rolled back, a missing table, batch sizes 1, 4, 500 and the default, a refused row in the middle of an array, non-ASCII text in UTF-8 and UTF-16, a long text
with quotes, no variable, no driver, no file), `tests/odbc_pg.rs` (PostgreSQL through `psqlodbc`: DSN with login from the environment,
2500 rows in arrays of 500, NULLs, a time in UTC, `schema.table`, a refused row, a stopped and restarted server, a connection string,
one row a statement, two writers' positions), `opencap-core` config tests and the conformance fixtures `node_logger_odbc*.json`.


## D-450: `opencap-engine field-check`: the first run of a driver against a real device, as fixed steps with a verdict each

**Decision.** A CLI subcommand, `opencap-engine field-check "<channel>/<device>" [--config DIR] [--expect FILE] [--cycles N]
[--interval-ms MS] [--report OUT.md] [--json OUT.json] [--redact-names | --no-redact]` (`engine/crates/opencap-engine/src/fieldcheck.rs`
and `fieldcheck/`; docs/commissioning/field-check.md). Seven steps, always in this order, each `pass`, `warning`, `fail` or `skipped`
with a reason: `config` (the configuration loads, the device is in it, the driver's read plan, `bad_config` tags, the cycle time `check`
estimates), `connect` (timed), `identity`, `read` (N cycles: min, average, p95 and max against the estimate and the fastest scan rate, a
quality tally per tag, tags never good, tags that flapped), `expect` (D-452), `reconnect` (close, connect, read again) and `browse`
(a first-level listing where the driver has a browse service). What fails: a configuration that does not load or has no plan for the
device; a refused connect (every later step is then skipped); a planned tag that was not good in every cycle; an expected value that
does not match or could not be compared; a tag that was good and is not after the reconnect; a browse the device does not answer. What
only warns: tags the driver rejects (`bad_config`), an estimated or measured load above 100 %, a cycle longer than the fastest scan
rate, an identity request that times out, an empty listing. Exit code 0 when no step failed, 1 when one did, 2 when the check could not
run or a report file could not be written (a bad expected-values file, `--cycles` out of range; also what clap returns for a bad option).
`--cycles` defaults to 10 (1 to 100000); cycles are paced at the device's fastest scan rate, at most 1 s apart, unless `--interval-ms`
says otherwise; three cycles in a row without a good tag end the read step.

**Why.** Every driver is proven against simulators only, and "compare one `read` with a value you know" was the whole field procedure.
A fixed sequence makes two people's checks comparable and gives a report a maintainer can review. A flapping tag fails the step because
a tag that is good in 7 cycles of 10 is the finding a first run exists to make; a rejected tag only warns because `check` already
reports it before anything is on the wire and the rest of the device can still be validated. Exit 2 is kept apart from 1 so a script can
tell "the device failed" from "the check did not run".

**Not done.** No API route and no UI page (CLI only, as asked). No check of data that arrives without a read (COV, spontaneous values,
events), of several devices on one channel, or of a link that drops under the connection (D-451). No step writes; none will.

**Check.** `tests/field_check.rs` runs the binary: `a_simulator_device_passes_and_the_json_report_has_its_shape`,
`a_modbus_device_passes_and_only_read_requests_go_on_the_wire` (testkit Modbus slave behind `CountingProxy`),
`an_unreachable_device_fails_at_the_connect_step_and_says_why`, `tags_that_are_never_good_or_flap_fail_the_read_step`,
`a_tag_the_driver_rejects_is_a_warning_and_a_device_without_tags_cannot_pass`,
`a_check_that_cannot_run_exits_2_and_a_configuration_that_does_not_hold_the_device_fails`; `fieldcheck::stats::tests`.


## D-451: the field check is built from the parts `check`, `identity`, `read` and `browse` use, with no change to core; it is read-only

**Decision.** Nothing was added to `opencap-core`: no new public function, no change to `driver.rs`, `worker.rs` or `config/models.rs`,
and no new dependency. The connect and identity steps use one driver from the factory, as `cmd_identity` does (`connect` under the
driver's `connect_timeout` or the worker's safety timeout, `identity`, `close`). The read cycles go through a `ChannelWorker` for the
one device and its `read_once`, as `cmd_read` does, so retries, scaling and quality are the engine's and not a second implementation.
The reconnect step stops that worker (which closes the connection), builds a new one and reads once; the browse probe is the new worker's
`browse` with depth 1 and a limit of 200, and `BrowseError::Unsupported` is a skipped step. The first cycle also opens the worker's
connection, so with more than one cycle it is reported on its own and the statistics are over the cycles after it; the percentile is
nearest-rank. The round trip per wire request is the average cycle divided by the plan's `wire_requests()`, and the "measured load" is
the plan's own `est_load` at that round trip. Values are compared as JSON (`Value::to_json`) and data types by name (`DType::as_str`),
so a new value or data type variant does not break this module. The command sets up no logging: the steps are the output, and a log line
of a driver or a library (async-opcua logs the address it could not reach) would put on the console what the report has redacted.
Read-only: the module names neither the driver's write capability nor the worker's write method.

**Why.** Three other lanes are changing the driver trait, the worker and the config models at the same time; a field check that needed
a hook in any of them would have been a merge problem and a second read path would have been a correctness problem. Timing the connect
on a raw driver costs one extra connect and close, which is also a useful first reconnect.

**Not done.** The worker's own reconnect after a lost connection (backoff, demotion, resume) is not exercised: that needs the link to
drop under it, which a read-only tool cannot cause; the docs name it as a manual step. A driver's connect is timed as the driver
implements it, so a lazy `connect` (a UDP driver) shows its real cost in the first cycle instead. If a later change gives the worker a
timed connect or a per-request timing, the raw-driver step can go.

**Check.** `fieldcheck::tests::the_source_never_names_the_write_path` (the module's sources are searched for the write capability, the
write method, the write frame type and the `writes` module); on the wire, `CountingProxy::non_read_frames()` is empty after a passing
run and after a run with the neighbour probes of D-452 (`tests/field_check.rs`); the same file checks that nothing is logged to the
console.


## D-452: expected values are a CSV file, a number matches at the precision it was written with, and hints come only from what was read

**Decision.** `--expect FILE` is CSV: `tag,expected[,tolerance]`, an optional header, `#` comments, double quotes for a value with a
comma, a UTF-8 byte order mark ignored; a semicolon-separated file, a duplicate tag, an empty value or a tolerance on a text are refused
with the line number before anything runs (exit 2). A tolerance is absolute (`5`) or a share of the expected value (`1%`). Without one,
a number matches within half a unit of the last decimal it was written with (`42.5` is 42.45 to 42.55), and two integers must be equal.
Booleans accept `true`/`false`/`1`/`0`/`on`/`off`; strings must be equal; arrays are written in brackets and compared element by
element. Every good read of the tag is compared, and the report says in how many it matched; the first mismatching value is shown. A tag
of the file that is unknown, disabled, rejected by the driver or never good fails the step. A mismatch prints both values and the hints
that can be computed from the value read: the same bits in each other word and byte order (16, 32, 64 bits), the same bits as another
data type of the same width, a factor of 10, 100 or 1000, a string that differs only in case or outer spaces. Two hints need more than
the value: (a) a float that reads exactly 0 on a driver with `nonnormal_float` (`modbus_tcp`, `modbus_rtu`, `s7`, `melsec_mc`), when
the expected value in another word order is a denormal or not-a-number float, which those drivers report as 0 by default (42.5 with its
words swapped is one); (b) for a mismatching tag of a Modbus driver with a plain 5- or 6-digit address, the references one below and one
above are read once, through the same read path, and the hint appears only if one of them holds the expected value; the step lists the
references it read.

**Why.** CSV is what an operator writes on a laptop next to a panel and what a spreadsheet saves; JSON would add nothing but brackets.
Matching at the written precision is what a display means: an operator who reads `42.5` has not seen `42.50000`. Hints are limited to
what can be computed, because a guessed cause in a report that others read as evidence is worse than none: no bit-level hint for a tag
with a `scale` (its raw bits are gone), no denormal offered as the explanation of an expected 0, nothing when no rule fits. The Modbus
neighbour read was chosen over a guess because "off by one" (`zero_based`) is the commonest Modbus fault and one read settles it.

**Not done.** No JSON form of the file. No BCD hint, no hint across widths (a 16-bit tag that should be 32-bit), no neighbour probe for
other drivers or for addresses with a bit, length or array suffix. No "expected to change" or "expected to stay" check over time.

**Check.** `fieldcheck::expect::tests` (the file and its refusals, numbers as written, precision and tolerance, booleans, strings and
arrays, each hint and `no_hint_is_made_up`, `modbus_neighbours_of_a_plain_address_only`,
`a_float_that_reads_zero_can_be_a_denormal_the_driver_zeroed`); `tests/field_check.rs`
`a_value_that_does_not_match_fails_with_both_values_and_a_hint` (a Modbus slave with a word-swapped float, a zeroed denormal and a value
one register further on).


## D-453: a field-check report is redacted by default; names stay unless `--redact-names`

**Decision.** The console output and both report files are redacted unless `--no-redact` is given. Replaced: the device's `host`
(`[host]`), IPv4 and IPv6 addresses and AMS NetIds in any message (`[ip]`), MAC addresses (`[mac]`), the path of the config directory
(`[config-dir]`); in `params`, the value of every key that holds a credential or names an environment variable (`*_env`, password,
token, community, user, private key), every text under a key that holds an address (endpoint, uri, net id, mac, bbmd, server, gateway),
and any other text that looks like an address, a URL or a path; the value of every environment variable a param names and every text
replaced in `params`, wherever a later message repeats it; in the identity, serial numbers, addresses and the names a site sets (S7
station and module names, a BACnet object name, SNMP name, location and contact). Kept: channel, device and tag names, tag addresses
and data types, numbers and plain words in `params`, vendor, model and firmware, and the values read for the tags of the expected-values
file (the report holds no other value). `--redact-names` also replaces the channel, device and tag names (`channel-1/device-1`,
`tag-0001` in configuration order). Each foreign text is redacted once, where it enters the report, and the Markdown is rendered from
the redacted structure. An OID or a dotted version is not taken for an address (four dotted numbers of at most 255 are; six are only when
the first is 3 or more). The loader's warnings are counted, not quoted, because they can name other devices of the site. The report's
header and its `redaction` block list what was and was not replaced.

**Why.** The repository is public and CONTRIBUTING rule 2 forbids real site data, so a report that is safe only when the reporter
remembers to clean it would not be posted or would leak. Names stay by default because the task said so and because a report without tag
names is hard to act on; CONTRIBUTING already asks for invented names in anything posted, hence the flag for sites whose names give them
away. Redacting once at entry avoids a second pass that would mangle its own placeholders.

**Not done.** A host name inside free text that the device sends is recognised only when it is the device's `host` or an IP address. Tag
addresses are never changed (an OPC UA NodeId or an ADS symbol can carry a name). Under `--redact-names`, names shorter than three
characters or made of digits are not searched for inside messages. The names of the report files are printed as given. The lead may
prefer `--redact-names` as the default: it is one line in `main.rs`.

**Check.** `fieldcheck::redact::tests` (addresses in free text, OIDs and versions kept, params by key and by look, the environment
variable's value, the identity, names and aliases, `no_redact_changes_nothing`); `tests/field_check.rs`
`a_report_is_redacted_unless_no_redact_is_given` (an OPC UA client with a user from the environment on a host name: neither the host,
the endpoint, the variable names, their values nor a log line is in the console output or either file; `--redact-names`; `--no-redact`)
and `an_unreachable_device_fails_at_the_connect_step_and_says_why` (the same reason with and without the address).


## D-454: the field report format, the field validation table and how a row gets filled

**Decision.** One JSON structure (`"report": "opencap-field-check"`, `"format": 1`) holds the engine (version, kind, OS, architecture,
Rust version, drivers built, whether the write path is built, config revision), the device (id, driver, port, rates, timeout, retries,
redacted `params`), the identity, every step (`step`, `verdict`, `summary`, `details`, `data`), the cycle times, the expected-value rows
and every enabled tag (reads, good reads, a count per quality, a state). `--json` writes it; `--report` renders it as Markdown (at most 60
tag rows, the ones with a problem first) to paste into an issue. docs/drivers/field-validation.md is the matrix (driver, device model,
firmware, engine version, date, result, report): all 14 drivers start as "not yet validated", a row is added by a maintainer after
reviewing a **Field report** issue (`.github/ISSUE_TEMPLATE/field-report.md`), a failed check gets a row too, and a row is one device
model on one firmware with one engine version. docs/commissioning/field-check.md has, per driver, what the repository itself says is not
confirmed on real equipment, each with its source (driver page or decision number). The roadmap pages and the README got pointers to the
tool and the table only.

**Why.** A report and its rendering from one structure cannot disagree. The matrix replaces scattered "field check still to do" notes
with one place that can be audited against issues, and recording failures keeps the table honest. The per-driver list cites instead of
asserting: this change adds no protocol fact.

**Not done.** No driver is claimed to be validated; no status in ROADMAP.md, docs/roadmap.md or README.md was changed. The ten ROADMAP
rows that say "field check still to do" or "field check open" were left as they are (one pointer in the page's introduction covers them,
which keeps the rows free for the lanes that own them). No schema file for the report, no upload service, no automatic check of a
submitted report.

**Check.** `fieldcheck::report::tests` (console lines, the Markdown sections, cells with a pipe, a report without a device, the 60-row
cap); the JSON keys and their order in `a_simulator_device_passes_and_the_json_report_has_its_shape`; `mkdocs build --strict` with the
two new pages in the nav.
## D-460: a push path in the core: a driver can deliver values between scans (ADR-0004 amended)

**Decision.** The `Driver` trait gains two methods and `Block` one, each with a default that leaves a polled driver exactly as it was (no queue, no task, no extra call):

- `Block::subscribed()` (false): the driver will have this block's tags delivered by subscription. It is part of the plan, which stays pure, so `opencap-engine check` and `GET /devices/{id}/plan` say which tags are subscribed without a connection. A flag on the block and not a field of `Plan`, because a dozen drivers build `Plan { blocks, invalid }` literally.
- `Driver::subscribe(&SubscribeRequest, PushSink) -> Subscribed`: called by the worker under the channel's wire lock after every successful connect of a device that has subscribed blocks or whose driver says `pushes()`. The request names the subscribed blocks per rate group with the group's rate. The answer names the tags the device refused, each with a reason, and the longest silence of a healthy subscription (`keepalive`). The default refuses every tag.
- `Driver::pushes()` (false): for a driver that receives values without subscribing to particular tags; it gets a sink although its plan has no subscribed block.

There is still no write method and none of the three can send a value to a device (ADR-0008); the trait guard `no_write_in_driver_trait.rs` passes unchanged. `PushSink` (`push`, `push_all`, `alive`, `lost`, `is_open`) only takes values in, never blocks and can be used from any task.

**The path of a value.** Sink, then a bounded queue per device (`push.rs`), then the pump (one task per such device), then the same `finish()` as a polled value (scaling, quality rules, `source_ts`: the device's, else the arrival time), then `DeviceWriter::update`. So system tags, `server_ts`, the change bus, the stale rule and the device status behave as for polled values. Each value of a tag is a store update of its own, in arrival order, so the data logger and the streams see every change. Values of different tags that arrived together share one store write; a second value of the same tag starts a new write. That is deliberate: the bus holds 4,096 batches (D-066), and one batch per value would make a north agent lag and lose changes under exactly the load this path is for.

**Bounded memory.** The queue holds `capacity` values in order: four per tag of the device, at least 1,024, and from 65,536 up at least one per tag (`WorkerOptions.push_queue` overrides, for tests). When it is full, a value waits in an overflow slot of its tag; a later value of that tag replaces it, and the replaced one is the value that is lost and counted (`push_overflow_total{device}`, a `device.push_overflow` warning at most every 10 s). So the store always ends at the newest value of every tag and only intermediate values can be lost, and memory is at most twice the capacity. Rejected: dropping the newest (the store would end at an old value until the next change), blocking the driver (a protocol stack's callback must not block, and it would stall keep-alives), and a read to resynchronise (extra wire traffic, and a trap source cannot be read).

**Staleness.** A subscribed tag is as fresh as its subscription. While the sink showed a sign of life (`alive` or any push) within the driver's `keepalive`, housekeeping counts each tag the live subscription delivers as read now, so an unchanged value is not stale (the rule of D-326, applied to a subscription); a device on the push path counts staleness from the read like `stale_by_read_time` drivers. A tag the device accepted but never reported stays `stale`.

**Link loss and recovery.** Before each cycle of a rate group the worker looks at the subscription: the connection closed (`connected()`), the driver reported it lost (`PushSink::lost`), or it was silent for longer than `keepalive`. Then it drops the connection and connects again at once, which subscribes again; if that fails the group's subscribed tags are `bad_comm` and the cycle counts as failed, like a block that could not be read, and the usual backoff and demotion apply. `lost` wakes the poll loop, so the first attempt does not wait for the next scan; later attempts come at the group's rate. A failed `subscribe` is a failed connect (the connection is closed and retried); `NotImplemented` means "poll everything". The driver must deliver the current value of every accepted tag soon after `subscribe` (an OPC UA server and a BACnet device do); that is what brings the tags back after a reconnect.

**Refused tags** are planned again with `Driver::plan` and polled at their rate as ordinary blocks; the device status lists them with the device's reason and `device.subscribe_refused` is logged once per distinct refusal.

**The wire rule.** "One request on the wire per channel" (D-015) is about what the engine sends. `subscribe` holds the wire lock like `connect` and `read`. Receiving holds nothing, and the pump takes neither the device's state lock nor the wire lock: the store write needs only immutable runner data. A scan therefore never delays a pushed value and a push never delays a scan; neither can starve the other and there is no lock order to get wrong. A cycle takes the queue itself just before it writes, so "pushed during the read, then the read's value" is the order on the bus. Each connection has its own sink: closing a connection first writes what the sink already took and then closes it, so a late notification of an abandoned session can never follow a `bad_comm` or mix with the next session. Demotion closes the connection and with it the subscription; the probe connects and subscribes again. `read_once()` on a device without a poll loop (the CLI's `read`) does not subscribe and reads the subscribed blocks; with a live subscription it reads only the polled blocks. Browse is unchanged.

**Observability.** `/metrics`: `push_updates_total{device}`, `push_overflow_total{device}`, `push_subscribed_tags{device}`, created only for devices on the push path. Device status (`GET /devices/{id}` and `/status`): a `push` object (`live`, `subscribed_tags`, `refused`, `updates`, `overflow`, `queued`, `queue_capacity`), absent for a polled device. `_ActiveTagCount` counts tags delivered by a live subscription as acquired. `check`: `subscribed: N tags delivered by subscription, M polled` under the device, `[1000ms subscribed]` on a block with `-v`, a `subscribed tags:` total; the JSON report has `subscribed_tags` per device and group and `"delivery"` per block. A subscribed block counts no request per scan.

**How the other protocols would use it** (not built here; their crates are not touched):

- *ADS device notifications:* `plan()` marks the symbols to be notified as subscribed blocks; `subscribe` adds one notification per symbol and answers the ones the router refuses as refused; the AMS receive task pushes each sample with the PLC's own time stamp; `lost` when the route or the socket goes. Adding a notification creates state in the PLC; that was a decision for the ADS driver, not for this path. *Built in D-497 (2026-12-10), with the read-only rule widened to exactly two commands in D-498; it is addressed by place, not by symbol.*
- *DNP3 events:* `pushes()` is true and nothing is subscribed, so points stay polled. When a reply (or an unsolicited response) carries several events of one point, the driver pushes each with the outstation's time, in order, instead of keeping only the last; the test `events_a_driver_pushes_during_a_read_come_before_the_value_of_that_read` is this case. *Built in D-495 (2026-12-10) the other way round: `update_mode: subscribe` makes the blocks subscribed (no scan reads them), `pushes()` stays false.*
- *SNMP traps:* *Built in D-500 (2026-12-10) as sketched here, with `traps: true` as the switch (the tags stay polled), the read-only rule widened to the Response of an inform in D-501, and no SNMPv3.* `pushes()` is true; `subscribe` registers the device's address with a UDP trap listener that the driver crate owns (one socket for all devices, separate from the request socket) and the listener pushes the varbinds it can map to tags. No `keepalive`: the tags stay polled, so staleness and link loss still come from the polls and a trap only brings a value sooner.
- *BACnet COV:* built in D-493 on the periodic-work call of D-492 (the answer to D-463).

**Not done.** (1) No call for periodic wire work of a subscription under the wire lock: renewing a BACnet COV lifetime, or confirming a DNP3 unsolicited response on a shared serial line, needs one (OPC UA does not: its Publish requests are the stack's own traffic on the device's own session). *Built in D-492 (2026-12-10).* (2) The plugin protocol has no subscribe call. (3) No system tags for the push counters and nothing in the web UI yet; the API carries the numbers. (4) After the first attempt, a reconnect waits for the group's scan period, as for a polled device.

**Check.** `opencap-core/tests/push.rs` with a fake driver that subscribes and pushes on command (18 tests): order and per-value timestamps with scaling, arrival time when the device gave none, a quiet live subscription that is not stale and a silent one that is made again, link loss and recovery, a subscription reported lost, overflow (counted, newest kept, `/metrics`), a push during a slow scan in both directions, events pushed during a read, refused tags polled, a driver without `subscribe`, a failed `subscribe`, the wire probe at 1 across connect, subscribe and read on a shared channel, `read_once`, stop and reload with a live subscription (no task left, old sink closed), the plan JSON, and a polled device that has none of it. `push.rs` unit tests for the queue. The existing `tests/worker.rs` passes unchanged.

## D-461: `opcua_client` subscribes with `update_mode: subscribe`; polled stays the default

**Decision.** A device param `update_mode` (`poll`, the default, or `subscribe`; KEPServerEX's `exception` is read as `subscribe`) makes every block subscribed (D-460). `subscribe()` creates one subscription for the device, or several of `max_items_per_subscription` items, and one monitored item per node of a rate group (tags on the same node share it):

- **Publishing interval:** `publishing_interval_ms`, else the device's fastest scan rate, at most 5,000 ms: a slow device still hears of a change, and of a dead subscription, within seconds.
- **Sampling interval:** `sampling_interval_ms`, else the tag's effective scan rate (0 and -1 keep their OPC UA meanings). The scan rate is how often the operator asked for the tag; sampling faster is one param away.
- **Queue size:** `queue_size`, else one more than the samples of a publishing interval (2 to 1,000; 10 for sampling interval 0), with **discard oldest**. More than 1 so that the changes between two publishes all arrive, which is the point of the push path; discard oldest so that an overflowing item still ends at the newest value, the same rule as the engine's own queue. KEPServerEX's default queue of 1 would discard exactly those changes.
- **Keep-alive and lifetime:** a keep-alive after about `keepalive_ms` (5,000) of no changes; lifetime count three times the keep-alive count, the smallest OPC UA allows, so a subscription the engine abandoned frees its monitored items quickly (servers cap them). `close()` also closes the session with DeleteSubscriptions, bounded to 2 s. The driver answers `keepalive` = two keep-alive periods as the server revised them plus the device timeout; every publish response, data or keep-alive, is the sign of life.
- **At most 1,000 values per publish response,** and a 16 MiB message limit for a subscribing session: async-opcua decodes an array of at most 1,000 elements and drops a larger response without an error (found with 3,000 items: the subscription looked alive and delivered nothing).
- **Refusals:** a monitored item the server answers with a bad status is refused with that status and polled (D-460). A whole request refused with `BadServiceUnsupported`, `BadNotSupported`, `BadNotImplemented`, `BadTooManySubscriptions`, `BadTooManyMonitoredItems` or `BadUserAccessDenied` refuses its tags the same way; any other failure of a request is a failed connect and is tried again.
- **A dead subscription is noticed** four ways: the session's event loop ends (reported at once through the sink), the server sends a StatusChangeNotification, the keep-alive is overdue, or a data message's sequence number does not follow the previous one (a lost message; keep-alive numbers are not checked because servers differ there). In each case the worker connects again and `subscribe()` runs on the new session; the server's initial notifications bring every value back.

**Why polled stays the default.** Existing projects must behave as before, including those imported from KEPServerEX, which already carry `publishing_interval_ms` and `sampling_interval_ms`; a polled device does not check the subscription params (as before), a subscribing one does. Subscriptions depend on server limits a site has to know (items per subscription, minimum intervals), and this path has not seen a server other than our own yet.

**Why this does not break the wire rule.** A device has its own session; the stack parks Publish requests on it as it already sends session keep-alives in polled mode. The requests the engine decides to send (connect, CreateSubscription, CreateMonitoredItems, Read, Browse) are all made under the worker's wire lock.

**Not done.** The KEPServerEX import does not map the update mode (its default is Exception; mapping it would turn every imported device into a subscribing one). No deadband or other filter. No TransferSubscriptions or Republish: a gap resubscribes. One session per device. No UI for the push status. Tested against our own OPC UA server only, with security policy None; no third-party server and no field check. *Update 2026-12-10: secured sessions against our own server are tested in D-503 and an independent server, open62541, in D-504; still no field check and no commercial server.*

**Check.** `opcua_client/tests/subscriptions.rs` against `opencap-north-opcua` on port 0: a change inside a 60 s scan period with the server's timestamp; five changes between two scans, in order, each with its own time; the defaults on a slow tag; a refused node (`BadNodeIdUnknown`) and a capped server (`BadTooManyMonitoredItems`) polled and reported; a server that caps a subscription, served by two subscriptions; a stopped and restarted server; a quiet subscription that stays good by keep-alives alone for several times its limit, and no task left after stop; 3,000 items; the driver alone with a push queue (keep-alive value, initial values, lost session); the plan and the params. Unit tests in `subscribe.rs` for the intervals, the queue size, the notification handler and the sequence check. `tests/read_only.rs` still passes: no write, call or node-management service is named. `check::report_tests::subscribed_tags_are_told_from_polled_ones_without_a_connection`.

## D-462: found: the OPC UA server holds back a change that arrives inside a monitored item's sampling interval

**Found while testing D-461,** in the server opencap serves (async-opcua-server 0.19, `engine/north/opcua`), not in the client driver. A monitored item with a sampling interval above 0 that is given a second change sooner than that interval after the last reported one keeps it as a "skipped" value for the next sample. The subscription visits an item on a tick only when the item was notified since the last tick (`notified_monitored_items` is drained), so the held value is looked at once, found too early, and not looked at again until the node changes again. A client then sees the last change of a burst late, or not until the next change. Reproduced: scan and sampling 500 ms, a first change arrives in 0.2 s, a second written right after it had not arrived after 20 s. Sampling interval 0 is not affected.

**Decision.** Not fixed here: it is the north server's lane and the code is the stack's. The subscription tests that make several changes ask for sampling interval 0; the others give the server values that last changed an hour ago, so one change is always a new sample. The driver page says to use `sampling_interval_ms: 0` when the server is another opencap.

**To do (north server).** Either tick items that hold a skipped value until it is delivered, or have the north server pass changes to the stack without the sampling hold-back; and a test with a third-party client.

**Fixed in D-490 (2026-12-10).** The mechanism is written down there with the stack's function names; the node manager now hands a held value to its item a second time one interval later. The workarounds named above are gone (the sentence on the driver page, the back-dated initial values in `opcua_client/tests/subscriptions.rs` and `arrays.rs`), apart from the one test whose 60 s scan really means a 60 s sampling interval. The test with a third-party client is still not done.

## D-463: BACnet COV stays inside the driver for now

**Decision.** `bacnet_ip` keeps D-303: a COV block subscribes at its read and serves the latest notification, so a change is published at the next scan. It was not moved to the push path in this change.

**Why.** The brief made it optional after the core path and OPC UA, and the move is not only wiring. A COV subscription has a lifetime that the driver renews with a request, and silent death is found by a periodic read (`cov_poll`); both are wire work between scans that must take the channel's wire lock, and the push path has no call for that yet (D-460, not done 1). The shape it would take: COV blocks answer `subscribed()`, `subscribe()` sends SubscribeCOV per object and refuses the objects whose device refuses it, the receive task pushes each notification with its arrival time, and a new worker call under the wire lock renews and checks.

**Check.** The driver and its tests are unchanged.

**Done in D-493 (2026-12-10).** The call this entry asked for is `Driver::service` (D-492); `bacnet_ip` now delivers COV notifications through the push path as sketched above. The one part of the sketch that changed: the periodic read of a quiet object (`cov_poll`) is wire work of the same call and is not a block of its own, and a tag on a property a notification does not carry is refused and polled instead of being read at every scan.

## D-470: Char, Byte, BCD, LBCD and Date become real tag data types (`int8`, `uint8`, `bcd16`, `bcd32`, `date`)

**Decision.** `DType` gains five scalars, appended after the ten older ones so nothing that exists changes: `int8` and `uint8`
(KEPServerEX Char and Byte), `bcd16` (BCD, 0 to 9999), `bcd32` (LBCD, 0 to 99999999) and `date` (Date). The names follow the ones
there already were: a width suffix, and `bcd16`/`bcd32` are the names the Omron FINS address vectors and TAG-04 already used. The
checklist rows that say `bcd`/`lbcd` mean these two.

*What a value is.* No new `Value` variant. A BCD tag's value is the decoded number (`Value::Int`), exactly as if the PLC had stored it
in binary; a word with a digit above 9 is a decode error (`bad_decode`), never a value, in every driver. A `date` tag's value is
`Value::Str` holding the instant in UTC as ISO 8601 with milliseconds and `Z` (`2026-11-16T10:15:00.000Z`, the form `iso_utc` already
gives every timestamp in the product). The alternatives were a `Value::Time` variant, which touches every `match` on `Value` in the
store, the API, five north crates and the scripting engine for a type most projects have a handful of, and `Value::Int` of epoch
milliseconds, which makes a date indistinguishable from a counter in JSON and in a database. Text that every consumer already carries
was the cheapest correct choice, and the consumers that have a time type of their own convert at their edge:

| consumer | a `date` tag | `int8` / `uint8` | `bcd16` / `bcd32` |
|---|---|---|---|
| API, MQTT JSON payloads, derived tag inputs | the ISO 8601 text | number | number |
| OPC UA server | `DateTime` | `SByte` / `Byte` | `UInt16` / `UInt32` |
| Sparkplug B | `DateTime` (ms since 1970; before 1970 is refused) | `Int8` / `UInt8` | `UInt16` / `UInt32` |
| data logger, wide layout | a timestamp column | integer column | integer column |
| alarms | text: a digital alarm on a text state only | number: any alarm | number: any alarm |
| derived tag output | refused at load | allowed | refused at load |
| writes | refused at load and in `validate` | refused | refused |

A device's local time (S7 `DT`/`DTL`, ADS `DT`) is converted with the device's `params.device_timezone` (DEV-13), UTC when it is not
set. Sparkplug refuses a scaled `date` as it refuses a scaled string; a `scale` on a BCD tag works as on any number.

*Who reads what.* Each driver reads a type where its protocol has a natural form and refuses it in `plan()` with a reason that says
what to use instead; `docs/drivers/index.md` has the table. In short: 8-bit where the device has bytes or says the type of each value
(S7, Logix, ADS, OPC UA, and range-checked in BACnet, SNMP, DNP3, IEC 104); BCD in the word-based protocols (Modbus, S7, Logix, PCCC and
DF1, MELSEC, FINS); date where there is a time type (S7 `DT`/`DTL`/`DATE`, Logix LINT microseconds, ADS `DT`/`LDT` by symbol, an OPC UA
DateTime, the `.TIME` attribute of a DNP3 or IEC 104 point). The simulator has all five. `catalogue.json` lists them per driver, so the
UI's type picker offers only what the device's driver reads.

*The importers.* Char, Byte, BCD, LBCD and Date now map to the real type when the target driver reads it
(`config/dtype_support.rs::driver_reads`). Where it does not, Char and Byte still widen to the 16-bit type and BCD, LBCD and Date are
imported with their real dtype and `enabled: false`; the report keeps a line for both, now naming the driver. The tag CSV writes the five
types back under the KEPServerEX names.

**Why.** A site that moves from KEPServerEX has tags of these types, and until now each became a wrong-width number, a disabled tag or
a report line. FR-2 and TAG-04 list them.

**Not done.** *Update 2026-12-10, see D-509:* the Logix `date` (a LINT of microseconds since 1970 UTC) and the ADS 32-bit date and time types now have independent evidence from other implementations (what it proves and what it does not is in D-509); the 64-bit ADS dates and the behaviour on a real controller are still unchecked. No write encodings (a new type is refused for writes, as the task said). No BCD for OPC UA, ADS, BACnet, SNMP, DNP3 or
IEC 104: those protocols say the type of a value and none of them is BCD. No `date` for Modbus, PCCC, MELSEC or FINS (no time type; a
site that packs a time into registers reads the registers), none for BACnet (Date and Time are separate values without a zone) or SNMP
(DateAndTime's form depends on the agent). S7 `TOD`, `TIME`, `S5TIME` and `LDT` are not dates and stay as they were. Signed BCD stays
the FINS `D` suffix on an integer tag; `bcd16`/`bcd32` are unsigned everywhere. The Logix `date` (LINT microseconds since 1970 UTC, the
wall-clock form) and the ADS `DT` are from the vendors' documentation and were not read from a real controller: check on site. The
OPC UA client refuses BCD with a four-line check in `plan_tags`, the one edit to that crate outside `values.rs`.

**Check.** `opencap-drivers/tests/dtype_matrix.rs` plans a tag of each type with every driver and fails when the planner,
`catalogue.json` and `driver_reads` disagree, or when a refusal has no usable reason. Per driver: `modbus_tcp/tests/modbus_bcd.rs`,
`s7` (`the_dtypes_of_d470`, `the_three_date_types`, `tests/client.rs`), `ab_logix/tests/dtypes.rs` against the simulator,
`ab_pccc/src/decode.rs`, `melsec_mc` (`bcd_words_and_a_digit_that_is_not_one`), `omron_fins/tests/plan_decode.rs`, `ads/tests/sim.rs`,
`bacnet_ip/tests/plan.rs`, `snmp/tests/sim.rs`, `dnp3/tests/outstation.rs`, `iec104/tests/sim.rs`, `opcua_client/src/values.rs`,
`simulator/tests/driver.rs`. Consumers: `north/opcua/src/values.rs`, `north/sparkplug/src/datatype.rs`, `north/datalogger/src/group.rs`,
`config/alarms.rs`, `config/derived.rs`, `config/grants.rs`, `writes/validate.rs`. Importers: `tests/kep_csv.rs`
(`the_types_of_d470_follow_the_target_driver`), `tests/kep_import.rs` and the golden `kep_import/project_sample.expected.json`. Vectors:
`modbus/decode/bcd.json`; the S7 and PCCC `plan/rejected.json` messages. Drift: `schema_drift.rs` and `openapi_drift.rs` now compare
every dtype list in the contract files with `DType::ALL`.

## D-471: an array is part of the tag (`array: [n]` or `[rows, cols]`), and the OPC UA server serves it as one

**Decision.** A tag has an optional field `array`: `[n]` for n elements of its `dtype`, `[rows, cols]` for two dimensions. It is an
explicit field of the tag, not something derived from a driver's plan, because the things that must know the shape run without a
driver: loading and `check`, the API's validation, the UI's dialog, and the north side (the OPC UA server builds its address space
from the project, before any device answers). The address suffix the word-based drivers have always had (`400001[4]`,
`DB1,INT0[2][3]` in Modbus TCP and RTU, S7, MELSEC MC and Omron FINS) keeps working and means exactly the same, so a project written
before the field existed is an array project without an edit. One function, `config::arrays::tag_dims(driver, tag)`, answers "is this
tag an array, and of what shape" from either source; a tag that gives both must give the same shape, and one that differs does not
load. For those five drivers `Driver::plan` appends the field's shape to the address before the driver's own planner sees it, so the
field and the suffix are the same request on the wire and no address parser changed. The value of an array tag is what it was:
`Value::List`, a list of rows for two dimensions, with one quality and one timestamp for the tag.

Which drivers read arrays is said in three places that a test holds together (`opencap-drivers/tests/array_matrix.rs`): the planners,
`arrays` in the driver catalogue (`GET /api/v1/drivers`, what the UI's tag dialog reads) and `driver_reads_arrays` in the core. A tag
with `array` on any other driver is a load error that names the tag and lists the drivers that read arrays; an explicit shape has at
most 10 000 elements.

What each consumer does with an array tag:

| consumer | an array tag |
|---|---|
| API, MQTT JSON payloads, UI | the JSON list, as before; the tag table shows the shape with the data type (`int16[4]`) |
| `check` and `GET /project/validate` | a line per device (`arrays: 2 tags holding 10 values`), `array_tags` in the device's plan JSON |
| OPC UA server | an array variable: `ValueRank` 1 or 2, `ArrayDimensions`, the element type as `DataType`; a scaled array is `Double`; a value that is not the declared shape is `BadDataEncodingInvalid` with the declared shape, never a shorter array |
| Sparkplug B | born with the array datatype of the element type; two dimensions row by row (a Sparkplug array has one) |
| data logger, wide layout | one `text` column holding the JSON list (a column per element would change the table when the length does); narrow rows already carried the JSON |
| scaling | element by element, as before |
| alarms | refused: the alarm is reported as a problem at load ("... is an array [4]: this needs a tag with a single value") and does not run |
| derived tags | an array tag as an input is a load error with the same sentence |
| write grants | refused at load: an array tag is read-only, whether the shape is in the field or in the address |
| simulator | reads arrays from the field; the elements differ by a documented rule, so tests and demos have an array source without a device |

*Element addressing over OPC UA.* A client of KEPServerEX's OPC UA server reads part of an array tag with the `IndexRange` of the Read
or of the monitored item; KEPServerEX has no element NodeIds of its own. The stack (async-opcua 0.19) applies an `IndexRange` on Read
correctly, so that came for free. On monitored items it did not: the stack samples a value with the item's range and the item then
applies the range again, so `1:2` reported the third element alone, and a later index a `BadIndexRangeNoData`. Found by the test for
it. The server now gives a monitored item the whole value, at creation and on every change (`north/opcua/src/manager.rs`,
`set_values`), and the item slices it once.

**Why.** The gaps list said the server could not serve arrays because the tag model had none; the model had them, but only inside five
address parsers, so the server sent `BadDataEncodingInvalid` for every Modbus or S7 array tag. Making the shape a property of the tag
closes that for the existing projects and gives the drivers without an address suffix (Logix, ADS, OPC UA) a place to say it.

**Not done.** *Update 2026-12-10, see D-509:* the order of a two-dimensional array (last index fastest) was checked against `ab_server`'s own addressing and the element path against pycomm3; it is still not read from a real controller (`docs/commissioning/field-check.md` has the recipe). An `IndexRange` with a range per dimension (`0,1:2`) on a two-dimensional array: the stack applies it to the elements in
row order instead of per dimension, and that is left as it is (gaps.md). Structures. The KEPServerEX importers still refuse the array
data types (`Word Array` and the type codes from 20): a tag's shape is in its KEPServerEX address, whose array syntax differs per
driver, and that mapping was not built (built 2026-12-10, D-508). An array tag as a derived tag's input or output. BACnet list values are not array tags (they are for three properties since 2026-12-10, D-506). The
acceptance of IFIX-06 as one end-to-end run that compares the OPC UA array with the MQTT payload's list (each is tested on its own).

**Check.** `config/arrays.rs` (unit tests), `config/models.rs` (`an_array_tag_is_part_of_the_tag_model_and_checked_at_load`),
`config/alarms.rs`, `config/derived.rs` (`an_array_tag_is_not_an_input`), `config/grants.rs` (`an_array_tag_takes_no_write_grant`);
`opencap-drivers/tests/array_matrix.rs`; `drivers/simulator/tests/driver.rs` (`an_array_tag_is_a_list_of_its_shape`);
`north/opcua/src/values.rs`, `address.rs` and `north/opcua/tests/arrays.rs` (ValueRank, ArrayDimensions, DataType, typed values, the
wrong shape, `IndexRange` on a read and on a monitored item); `north/sparkplug/src/node.rs` and `datatype.rs`;
`north/datalogger/src/group.rs` (`an_array_tag_is_one_text_column_holding_the_json_list`); `opencap-engine/src/check.rs`
(`array_tags_are_counted_and_a_bad_shape_fails_the_check`); the fixtures `tests/conformance/config/valid/*_array_tags.json` and
`invalid/devices_array_*.json` with `schema_drift.rs`; `openapi_drift.rs` (`a_tag_of_the_contract_has_the_keys_of_the_model`);
`tests/ui/tag_types_arrays.js` (the dialog, the table, the API's refusal, against a real engine).

## D-472: Allen-Bradley Logix, Beckhoff ADS and the OPC UA client read array tags

**Decision.** Three more drivers read a tag that has `array` (D-471). None of them has an array suffix in its address (a bracket in a
Logix or ADS address is an element, in an OPC UA NodeId it is part of the id), so the shape comes from the field alone, and each driver
reads the array the way its protocol does it in one request:

| driver | an array tag reads | the shape |
|---|---|---|
| Allen-Bradley Logix (`ab_logix`) | one Read Tag of the tag's name with the element count of the shape (CIP has had that count in every Read Tag; the driver always sent 1). The address is where the read starts: `Recipe` with `array: [8]` is elements 0 to 7, `Recipe[4]` with `array: [4]` elements 4 to 7. A value longer than the connection is read in parts with Read Tag Fragmented, as a long string already was. | the tag's own: any count the controller's array holds from the start element. Two dimensions are `rows * cols` elements in the controller's order, the last index fastest. |
| Beckhoff ADS (`ads`) | one Read of the whole array variable, found by its symbol name; the symbol and data type tables say where it is, how many elements it has and what type they are. It is merged with its neighbours in memory like any other variable. | the variable's own shape, exactly: the element count of each dimension (`ARRAY [1..3] OF INT` is `[3]`, `ARRAY [0..1,1..3] OF REAL` is `[2, 3]`). Anything else is `bad_config` for that tag, and the reason names the variable's shape. |
| OPC UA client (`opcua_client`) | the node, as before: the value is an array Variant, or a ByteString for bytes. The polled Read and a monitored item's notification (`update_mode: subscribe`, D-461) go through the same decoder. | the node's own shape, exactly: the length, or the node's ArrayDimensions for two dimensions. Anything else is `bad_decode`. |

Every element is decoded with the rules of a single value of the tag's dtype (the 8-bit, BCD and date types of D-470 included, where the
driver has them), and one element that does not decode fails the tag: an array has one quality.

What is refused, when the tags are planned unless it says otherwise:

- Logix: an array on a bit address; an array of `string`; an array of `bool` (a BOOL array is 32-bit words in the controller: read it
  as a `uint32` array, or address one bit). When the controller answers: an array of structures, and a count past the end of the
  controller's array (`bad_config`, the controller's own status). A name that the uploaded tag list shows is not an array is not asked
  for more than one element at all (`bad_config`, logged once).
- ADS: an array at an index group, an offset or an absolute address (only the symbol table knows an array's elements), on a bit, or of
  `date`. When the table is read: a variable that is not an array, another shape, elements that are structures, an array larger than
  `params.max_read_bytes`.
- OPC UA: an array of more than 1000 elements (the stack, async-opcua 0.19, refuses to decode a longer array and drops the whole
  response that carries it, so the tag is refused before it can cost its neighbours their values); `bcd16` and `bcd32` stay refused
  as for a single value.

Tags of one Logix name share one read, as before, now of the most elements any of them asks for: a single-value tag on the same name
takes the first element, an array tag its first n. If that count is more than the controller's array holds, every tag on the name is
`bad_config`, the shorter ones included.

The three sources of "who reads arrays" moved together (`FIELD_DRIVERS` in `config/arrays.rs`, `arrays` in the driver catalogue, the
planners; `array_matrix.rs` holds them to each other), so `check`, the API, the tag dialog of the UI and the OPC UA server serve these
tags with no further change.

**Why.** These are the protocols in which an array is one natural request and the decode code was already there: CIP Read Tag has an
element count, an ADS array variable is one run of bytes whose element type the data type table gives, and an OPC UA server sends the
array as one value. PCCC, DF1, DNP3, IEC 104, SNMP and BACnet have no such thing as a typed array of one tag, or need a planner of
their own for it, and stay single-value drivers.

**Not done.** *Update 2026-12-10, see D-509:* the two-dimensional order and the date types have independent evidence now, limited as D-509 says; "nothing ran against a real controller" is still true. Nothing here has run against a real controller, PLC or third-party server: Logix arrays are proven against the testkit's
ControlLogix simulator (extended to answer an element count, to answer a long value in parts and Read Tag Fragmented), ADS arrays
against the testkit's ADS device, OPC UA arrays against opencap's own OPC UA server. In particular the element order of a
two-dimensional Logix array read from its first element is taken from the CIP specification and libplctag's behaviour, not from a
controller. Logix: arrays of structures, of strings and of BOOL; a Micro800 has not been looked at separately (it shares the code).
ADS: a part of an array (a tag shorter than the variable), arrays of dates, arrays by index group. OPC UA client: the browse still lists
an array variable as not selectable, because a browse result has no shape to hand to the tag: an array tag is added by hand. PCCC and
DF1 (`N7:0` with a length: done 2026-12-10, D-505), BACnet (D-506); DNP3, IEC 104 and SNMP have none and say why (D-507). The KEPServerEX importers read the array data types since D-508. `engine/drivers/opcua_client/src/lib.rs` and `subscribe.rs` changed by the few lines that carry a tag's shape to the decoder
(the tags of an item are `(name, Reading)` instead of `(name, DType)`); the Read, the subscription and the push path are as D-460 to
D-463 left them.

**Check.** `drivers/ab_logix/tests/arrays.rs` (one read per name with the element count, a start element, two dimensions, BCD and date
elements, a count past the end, a name that is not an array, a long array in parts with an element index above 255, the planner's
refusals; reads only on the wire), `drivers/ab_logix/src/decode.rs` and `conn.rs` (unit tests); `drivers/ads/tests/sim.rs`
(`an_array_tag_reads_the_whole_array_variable`), `drivers/ads/src/value.rs` (`an_array_is_its_elements_in_the_shape_of_the_tag`);
`drivers/opcua_client/src/values.rs` (`an_array_tag_reads_an_array_of_its_shape`) and `drivers/opcua_client/tests/arrays.rs`, which
reads arrays of one and two dimensions, a date and an array of dates from the OPC UA server both by a polled Read and through a
monitored item and requires the same value, quality and source time from both, before and after a change; `array_matrix.rs`;
`tests/ui/tag_types_arrays.js` (the Array field on a Logix device, the saved tag, the API's refusal of a BOOL array). The Python
conformance vectors of the Logix planner and decoder pass unchanged: a read of one element is what it was, and a list given to a tag
whose name was asked for one element is still the decode error of `ab_logix/decode/coerce/int-from-list`.

## D-480: a tag group is the dotted prefix of its tags' names, plus an optional group object (`groups: [{path, description}]`)

**Decision.** The dotted tag name stays the path: `Pump.Motor.Speed` is the tag `Speed` in the group `Pump.Motor`. A device of a
project v2 may also list group objects, `groups: [{"path": "Pump", "description": "Feed pump P-101"}, {"path": "Spare"}]`
(`TagGroup`, unknown fields refused). A group object carries only what a name cannot: that the group exists while it has no tags,
and its description. A group **exists** when a tag name has it as a prefix, when it is listed, or when a listed group lies below
it. `groups` is left out of the file while it is empty. The same key is in `schema/project.schema.json` and
`schema/devices.schema.json` (`$defs.TagGroup`).

**Why.** NodeIds (`ns=2;s=Channel.Device.Group.Tag`), MQTT tag names, alarms, derived tags, log groups and stream selections all
address a tag by its dotted name. A `group` field on the tag, or tags nested inside group objects, would give every one of them a
second way to say the same thing and would need a migration of every project. A project with only dotted names must load, run,
publish and serve the same NodeIds as before, and with this model it is not touched at all: no group object, no `groups` key, the
file is written as it was. What KEPServerEX has and a name cannot hold is small: an empty group and a description.

**Not done.** A group has no `enabled` switch and no scan rate: both would change which tags are polled and how often by
something that is not on the tag, and nothing asked for it; they stay open. *(Update: both were added, see D-511 and D-512.)* No order of groups other than the file order. The
group routes edit a project v2 only (`devices.json` of a v1 project accepts the key because it shares the device model).

**Check.** `config::groups` unit tests; `opencap-core/tests/group_edit.rs` (`groups_are_listed_from_names_and_objects_and_an_empty_one_survives`,
`a_project_without_group_objects_is_written_as_before`); conformance fixtures `valid/project_tag_groups.json`,
`valid/devices_tag_groups.json`; `schema_drift`.

## D-481: what is checked of a group object at load, and why a tag that is a group by name only stays a warning

**Decision.** `Device::validate` (so the loader, `opencap-engine check` and every config write) refuses, for a group object: an
empty path or an empty level; two objects with the same path; a path whose first level is `_System` or `_Statistics`; a path that
is the name of a tag of the device or lies below one. A level that starts with `_`, has leading or trailing whitespace or contains
`"` is a naming-rule problem like a tag name's (an error in a project v2). A tag that is a group only because another tag's name
lies below it (`Pump` next to `Pump.Speed`, no group object involved) is a load **warning** (`is both a tag and a tag group`),
added in `finalize_project`.

**Why.** A name that is a tag and a group is one NodeId asked to be a variable and a folder. With a group object in the file
somebody wrote that down, so it is an error that names the path. The name-only case was accepted by every release so far, and no
existing project may stop loading, so it is reported as a configuration problem without refusing the file.

**Not done.** The name-only clash is not an error, also not behind a switch. No limit on depth or on the number of groups.

**Check.** Conformance fixtures `invalid/project_group_{is_also_a_tag,below_a_tag,empty_segment,duplicate_path,reserved_system,unknown_field}.json`;
`group_edit.rs` `a_hand_written_group_object_is_checked_at_load`; `config::groups` unit tests.

## D-482: group routes, and what a rename, move or delete does to everything that names a tag

**Decision.** `GET`, `POST /api/v1/devices/{id}/groups` and `GET`, `PATCH`, `DELETE /api/v1/devices/{id}/groups/{path}`, in the
style of the other config writes: admin token, `If-Match` (428/412), the whole directory validated with the new file in place, an
atomic write that keeps `project.json.bak`, one audit entry (the change is put back when the entry cannot be written), applied by
`POST /api/v1/reload`. Audit actions `group.create`, `group.update`, `group.rename`, `group.delete`, target `<device id>#<path>`.
`POST` takes `{path}` or `{name, parent}` with an optional `description`. `PATCH` takes `description` (`null` or `""` clears it;
describing a group that came from names makes it an object), `name`, `parent` (`""` is the device level) or `path`. There is no
`PUT`. The route is recognised before the device's own suffixes, so a group named `values` is a group and a device named
`groups` is still a device.

A rename or move renames every tag below the group in the same write and changes nothing else of a tag (its address, data type,
`array` shape, scaling and description stay). Then, for everything that names a tag:

- alarm `tag`, derived tag input, the column of a wide log group, and a `select` entry of a stream or log group that names the
  tag or the group literally (`Ch/Dev/Pump.Speed`, `group:Ch/Dev/Pump`): **rewritten**, and listed in the answer
  (`data.references_updated`);
- a `select` that reaches the tags through a wildcard: not rewritten. The selection of each stream and log group is compared
  before and after over the tags of the group: tags **lost**, or tags picked up that an `exclude` kept out, **refuse** the change;
  tags picked up by an `include` are allowed with a warning that counts them;
- a tag of the group with a write grant: **refused**. So is a grant on another tag of the device whose interlock reads a tag of
  the group;
- the text of a stream's template or script that mentions the old name: a warning, nothing rewritten.

A delete of a group with tags or groups in it is 409 without `?recursive=true`. With it, anything that names the group or one of
its tags (alarm, derived input, log group column, literal `select` entry, interlock) refuses the delete with the list; a wildcard
that merely reached the tags does not. Write grants of the deleted tags go with them and are counted in the answer. A refusal is
409 with `detail` as a list of `{loc, msg, type}` and nothing written.

**Why.** The rule is that a reference either follows or the change is refused with the list, never left dangling silently. The
UI does not offer to rename a single tag, and a tag `PATCH` that changes the name does not look at references, so the import's
rule was the model: `import_merge` keeps a tag that an alarm, derived tag, stream or log group still names. A group rename is the
one operation whose whole point is to rename many tags, so refusing whenever anything names them would make it useless on a real
project. Exact names can be rewritten without guessing, so they are. A wildcard cannot: rewriting `Pum*` is a guess, so the
outcome is compared instead, and a stream that would silently stop publishing a tag, or start publishing one it excluded,
refuses. Write grants: no route of the API adds, changes or drops a grant (RFC 0002 §14.2); a grant on a renamed tag would be a
grant dropped from one name and added to another, and an interlock that followed would be a changed grant. Deleting a tag has
always taken its grant with it, and so does deleting a group.

**Not done.** No `?apply=true` on these routes (the Rust device and tag writes have none either). No `force` to rename past a
refusal. Script and template text is not rewritten, and script files on disk are not scanned. A selection is compared over the
tags of the group only, with the patterns as written. A single tag's rename and delete are as they were: they still do not look
at what names the tag. *(Update: they do now, see D-513; device `PUT`, device delete and channel delete do too since D-515.)*

**Check.** `opencap-core/tests/group_edit.rs` (rename in one audited change, references following, the selection refusals, the
grant and interlock refusals, delete rules, `a_rename_carries_the_array_shape_and_every_dtype_of_a_tag_through`);
`opencap-api/tests/tag_groups.rs` (roles, `If-Match`, audit, route disambiguation, 409 bodies);
`opencap-engine/tests/group_edit_e2e.rs` (a running engine: rename while polled, reload, values under the new names and none
under the old, an empty group across reload and restart, the audit chain); `openapi_drift`.

## D-483: the KEPServerEX importer and the three-way merge keep group objects

**Decision.** The importer makes a group object for every `tag_groups` node of a device, in the order of the export, with its
description when it has one, and also when it has no tags. A group whose path cannot be a group object (an empty name, a first
level `_System` or `_Statistics`, a level starting with `_` or breaking the naming rules, a path that is an imported tag or lies
below one) is not made one and the report says so (`... is not kept as a group object: <why>; its description is not imported`);
its tags are imported as before. The merge (`import_merge`) treats `groups` like `tags`, keyed by `path`: an operator's edit
wins, both sides changed is a conflict at `<device>/groups/<path>` (`field`, `removed_by_import`, `removed_by_you`), a group the
operator added stays. A merged group object whose path is a tag of the merged device gives way to the tag and is reported as a
conflict with the reason. `import_stage` keys lists by `path` too, so a staged import shows group changes by path.

**Why.** An import that dropped empty groups and descriptions would undo at the next re-import what the operator sees in
KEPServerEX. The merge rule is the one every other object of a device has (ADR-0013), so there is nothing new to learn.

**Not done.** A group's other KEPServerEX properties are not read (it has none that opencap uses). The golden
`tests/conformance/kep_import/project_sample.expected.json` gained the `groups` of one device; nothing else in it moved.

**Check.** `tests/kep_import.rs` `tag_groups_are_kept_as_group_objects_with_descriptions_and_when_empty`; the import golden;
`tests/import_merge_groups.rs` (merge by path, conflicts, removals, the clash with a tag, a project without group objects).

## D-484: a device write carries `groups`; the tag CSV does not

**Decision.** `groups` is a field of the device, so `POST`, `PUT` and `PATCH` of a device accept it and validate it. A `PUT` body
without `groups` drops the device's group objects, as a body without a tag drops the tag (`PUT` replaces). A tag whose name is a
group object, or lies below another tag, is refused by the same validation. The KEPServerEX tag CSV (`tags export`, `tags import`
and the CSV items of the UI) has one row per tag and none per group: the group path is in `Tag Name`. Group objects are not in
the file, and an import of tags does not touch them.

**Why.** A special rule for `groups` on a device `PUT` would be one more thing to remember. The CSV is KEPServerEX's format, which
has no group rows either.

**Not done.** No CSV column or second file for group descriptions.

**Check.** `opencap-api/tests/tag_groups.rs` (device `PUT` and `PATCH` with and without `groups`, a tag onto a group object);
`group_edit.rs` `the_tag_csv_keeps_group_paths_in_the_names_and_leaves_group_objects_alone`.

## D-485: OPC UA server: a group object's folder has its description, an empty group is a folder, tag NodeIds do not move

**Decision.** `address::plan_device` adds, after the folders the tag names give, a folder for every group object and for the
levels above it, unless a variable already has that NodeId. `FolderPlan.description` is the object's description, and the server
builds such a folder with it as the node's Description attribute. Variables are planned exactly as before.

**Why.** A client that browses should see what the configuration window shows. The NodeIds of tags are a contract with every
SCADA that stores them, so folders are only added, never renamed, and a variable is never replaced by a folder.

**Not done.** A renamed group gives its tags new NodeIds (the name is the id); nothing forwards the old ids, and the docs say so.
No per-group access rules.

**Check.** `north/opcua/src/address.rs` `group_objects_describe_their_folders_and_add_the_empty_ones`;
`north/opcua/tests/tag_groups.rs`, against a live server with a client: browsing shows the empty groups, the Description
attribute, tag NodeIds as without group objects; and after a rename through the config writer an array tag of the group is an
array variable (ValueRank, ArrayDimensions, value) under the new path, with nothing left under the old one.

## D-486: web UI: groups in the tree from objects and names, and a group's own menu

**Decision.** The project tree builds a device's groups from its group objects and its dotted tag names together; an empty group
shows with `0`, the description is the tooltip. A group row's context menu has New Tag (the tag dialog with `Group.` filled in),
New Tag Group…, Rename or move…, Properties (path, counts, description) and Delete; a device's menu and the Edit menu have New
Tag Group…. One small dialog (`#ws-gdlg`) serves the group actions in the pattern of the channel dialog. Delete of a group with
tags keeps the button off until "Also delete the tags and groups in it" is ticked, then sends `?recursive=true`. A refusal shows
the engine's message and its list. A rename that rewrote references or came with warnings shows them before the dialog closes.
All strings are in `i18n/en.json` under `grp.`.

**Why.** The group routes return what followed and what stood in the way; a status-bar line that vanishes after four seconds is
not enough for "this stream now also selects 12 tags of the group".

**Not done.** A group is not a selectable node with a table of its own (a click still opens and closes it). No drag and drop to
move a group. No group actions from the keyboard (F2, Del), because a group row cannot be selected. The filter box does not match
group names and lists tags flat, so an empty group is not shown while it has text. The UI script runs in English only; the
string-table test covers the strings. *(Update: Properties has the switch and the rate, the tag has Rename and a delete that lists
references, and the script has a pseudo-language pass, see D-511 to D-513.)*

**Check.** `tests/ui/tag_groups.js` (in `run_all.sh`): the tree, create, a tag in a group, a nested group, a refused name,
rename with the list of what followed, description, a refused delete with its list, recursive delete, empty delete, values under
the new names after a reload; `opencap-api/tests/ui_strings.rs`.

## D-490: a change inside a monitored item's sampling interval is given to the item a second time, one interval later

**Found in D-462; fixed here.** *The mechanism* (async-opcua-server 0.19, `src/subscriptions/`). `MonitoredItem::notify_data_value` (`monitored_item.rs`) asks `filter_by_sampling_interval` whether a value may be reported: for a non-zero interval, only if its source timestamp is at least one interval after the source timestamp of the last reported value. If it is not, the item moves the value's source timestamp to `last + interval`, keeps it in `sample_skipped_data_value`, and returns `true` "so that the subscription knows it needs to tick this monitored item later". `Subscription::notify_data_value` (`subscription.rs`) then puts the item in `notified_monitored_items`. The next publish runs `tick_monitored_items`, which *drains* that set and calls `tick_monitored_item`, which calls `maybe_enqueue_skipped_value`. That releases the value only if `last + interval <= now`. A value that came a little after a sample is still early at that tick, so it is put back into `sample_skipped_data_value`, and nothing puts the item back into the set. The next look at the held value is the next `notify_data_value` for that item, that is, the next change of the node. A client sees the last change of a burst late, or never if the node then stays quiet. Sampling interval 0 (`SamplingInterval::Zero`) never parks. A new value that arrives after the interval has run out does release the held one (the older value is reported first and the newer one is parked, one sample late).

**Decision.** The stack has no call that asks an item to look again, and the only way an item looks at its held value is a data notification for that item. So the node manager (`engine/north/opcua/src/manager.rs`) gives it one, with the public notifier API only (`SubscriptionCache::data_notifier`, `notify_for`, `entries`, `data_value_to_item`); nothing of the stack is copied, forked or patched.
- `TagNodes` keeps, for every value item it accepted, its node and revised sampling interval (taken in `create_value_monitored_items`, kept up to date in `modify_monitored_items`, dropped in `delete_monitored_items`). An interval of 0 or "the publishing interval" (-1) parks nothing and is never armed.
- `manager::set_values` gives each item the whole value as before (D-471), and afterwards *arms* every item with an interval above 0 that it handed a value: one second look, due one interval from then (later by how far the value's own source timestamp is ahead of this machine's clock, because the stack counts the interval from that timestamp). A newer change moves the item's look and never adds one: at most one is armed per item, in a `BTreeMap` ordered by due time.
- The server loop (`server.rs`) sleeps until the first look is due, and `manager::resample_held` takes the due looks and hands each item the node's *current* value again. An item that parked a value finds the interval run out and enqueues it (the item is put in the notified set by the same return value as for a change, so the next publish carries it). An item that parked nothing sees a value equal to the last reported one and does nothing. The value is the newest one: the held value was replaced by every later change.

Why one interval after the last handed value is enough: the held value is due at `last_reported_source_ts + interval`, and a reported value's timestamp is not later than the time the node manager handed it over, so the second look is never early. The look is delayed by the value's own lead if its timestamp is ahead of our clock, as it can be with a value pushed from a server with another clock.

*What the client gets.* A client that asks for 500 ms is not given changes faster than that (the stack's filter still decides; a test checks the gap between two reports). The newest value is reported at the next sample, at most one interval late when a burst ends. The queue size and discard policy are the item's (with a queue of one only the newest of several held changes is reported; a test checks it), and a deadband still applies (the held value passed the filter when it was parked; one inside the deadband is never parked). With a stream of changes faster than the interval the stack's way stays: each report is the value held at the sample, up to one change old. The source time of a held value is D-491.

**Cost.** Nothing runs on a quiet server: no timer, no scan of the items. A change of N tags is N notifications as before, plus, for each monitored item of those tags with an interval above 0, one insert into the ordered map and later one more notification of the node's current value (the same work as the first). That is proportional to the changed monitored items, not to all items. Measured (release build, this machine): arming 250,000 items takes 110 ms, moving all of them again 109 ms, taking them all due 75 ms (`manager::tests::arming_cost_for_250k_items`, ignored by default). The 250k-variable benchmark `tests/bench.rs` has no client and so no monitored item; it does not change (store update of 250k tags 35 ms before, 26 ms after, which is noise; RSS +563 MB before, +527 MB after). `many_items.rs` (3000 items at 100 ms, all changed 12 times): 3.19, 3.11, 3.19 s before; 3.20, 3.19, 3.11 s after; 39,000 notifications and the slowest item saw 13 values, both before and after.

**Not done.** No fix in the stack and no `[patch]`: the node manager can do it with the public API. The second look is one interval after the *last handed* value, not at the moment the stack's sample is due, so a held value can be up to one interval later than the stack would have released it (never earlier than it allows). A due item that holds nothing still costs one notification (a lock and a lookup; the stack drops an unchanged value). No test with a third-party client (D-462 asked for one; the repo has no non-Rust OPC UA client in CI, see `docs/northbound/opcua-server/gaps.md`).

**Check.** `north/opcua/tests/sampling.rs` (6 of its 7 tests failed before the change; the sampling-0 one passed): the second of two quick changes arrives within about two intervals; a single change shortly after a sample arrives not before the interval and not much after it; a burst of 30 changes 40 ms apart ends on its last value, with at least 350 ms between two reports of a 500 ms item and values in order; several changes inside one interval with a queue of one report only the newest; an absolute deadband holds (a value inside it is never reported, one beyond it is, even when parked); sampling interval 0 still reports every change; two items of one node with 200 ms and 1500 ms each get the newest value. Unit tests in `manager.rs` for the intervals and the looks (due once, moved not added, ahead of the clock, a gone item). `north/opcua/tests/arrays.rs`, `limits.rs` and `many_items.rs` are unchanged and green. `opcua_client/tests/subscriptions.rs`: a new test with two changes inside a 400 ms interval; the first test samples at 100 ms; the initial values are no longer back-dated (sampling 0 stays in `several_changes_between_two_scans_are_all_seen_in_order` and where it is not the point; the defaults test keeps its quiet-hour values because its 60 s scan is a 60 s sampling interval). `opcua_client/tests/arrays.rs`: initial values no longer back-dated.

## D-491: a held change is reported with the sample time, as the stack does it

**Decision.** The source timestamp of a change that was held by a sampling interval is the end of that interval (the stack's `last + interval`), not the time of the change. opencap does not replace it with the tag's own time.

**Why.** Replacing it would take a copy of the stack's decision of when two values are "one sample apart", which D-490 refuses; and the timestamp is what keeps a client from seeing two reports closer than its interval (the stack's filter compares source timestamps). A client that needs each change with its own time asks for sampling interval 0, where nothing is held and the tag's time is passed through. The `opcua_client` driver stores what the server gives it as the tag's source time, so for a held change the tag's time is that sample's; the driver page says so.

**Not done.** A per-item option to pass the tag's own time through a sampled item.

**Check.** `opcua_client/tests/subscriptions.rs::a_change_arrives_well_inside_one_scan_period_with_the_servers_timestamp` and `opcua_client/tests/arrays.rs` (the change's time is its own or up to one interval later); `several_changes_between_two_scans_are_all_seen_in_order` (sampling 0: every change with its own time).

## D-492: a subscription can have wire work of its own: `Driver::service` under the wire lock (D-463 answered)

**Decision.** Three additions to the push path of D-460, each with a default that costs a driver that does not use it nothing (no task, no timer, no call, no state):

- `Subscribed::service_in: Option<Duration>`: the driver says in its answer to `subscribe` when its subscription next needs the wire. `None` (the default) means never.
- `Driver::service(&mut self) -> Result<Option<Duration>, DriverError>` (default `Ok(None)`): the worker calls it when that time has come, then again after the delay each answer gives (`Some(d)`, at least 10 ms; `None` = nothing more until the next `subscribe`). It is a read-side call like `read`: the trait still has no write method and `tests/no_write_in_driver_trait.rs` passes unchanged. Values it finds go to the sink, and a successful call is the driver's own sign of life (`PushSink::alive`).
- `PushSink::request_service()`: the driver's receive task asks for a call now, for wire work that cannot wait for the time it gave (a confirmation a device is waiting for, a reading that a received value made necessary). It is a flag: any number of requests before the call make one call, a request made during a call makes another, and a request of a closed sink does nothing.

**Where it runs.** In the device's own poll task, so it never overlaps a scan of the same device (the task is one loop), and under the channel's wire lock like `connect`, `subscribe` and `read`, so it never overlaps a request of another device of the channel: the wire probe of `tests/push.rs` stays at 1 across connect, subscribe, scans and service. It does not take the push path's drain lock, so values it pushes are written like any pushed value. The budget is that of `subscribe` (safety time plus one request budget per subscribed block).

**Order with scans.** A due service call goes before a due scan, except right after another service call (`SubState::served_last`): the two alternate. So a driver that is always due cannot starve the scans, and a scan that overruns its period cannot starve a renewal, which matters more (a lifetime that lapses loses the subscription). The driver is asked to do a bounded amount of work per call and to answer `Some(10 ms)` for the rest; `bacnet_ip` sends at most 16 requests a call.

**Failure.** An `Err` from `service` (or no answer within the budget) is a lost subscription: the worker logs `device.subscription_lost`, closes the connection and makes one reconnect attempt at once inside the backoff, exactly as for `PushSink::lost`; if that fails the device's subscribed tags are `bad_comm` and the usual backoff and demotion apply. `Err(NotImplemented)` ends the calls. Nothing is called while the device is demoted, not connected or has no live subscription, and nothing after `stop()` (the poll task ends); the old connection's sink cannot ask for a call on the new connection.

**Why this and not more.** D-463 asked for "a new worker call under the wire lock". A time the driver gives plus a flag the receive task can set covers BACnet (renewals at a known time, a read when a notification demands one), DNP3 (the integrity and event polls between scans, the confirm of an unsolicited response on a shared line: `request_service` from the receive task) and ADS (adding a notification that was dropped) without the core knowing what the work is. A trait method the worker calls on a fixed cadence was rejected: a quiet driver would pay a wake-up for nothing. A second lock for the driver's own timers was rejected: it is exactly the thing D-015 forbids.

**Not done.** No metric or status field for service calls (they are in the debug log as `device.service`). Not offered to a device that has no push path (no subscribed block and no `pushes()`): such a driver polls. No DNP3 or ADS use here (their crates are not touched). The plugin protocol has no service call, as it has no subscribe.

**Check.** `opencap-core/tests/push.rs` (8 tests added to the 18 of D-460, with a fake driver whose `service` can take time, fail or push): the call comes at the time the driver gave and again after the delay it names, never earlier; a driver that gives no time is never called, and one that answers `None` is called once; two devices on one channel with service and scans never put two requests on the wire; a service that is always due and scans of 10 ms both make progress within a factor of two of each other; a failed service reconnects and resubscribes long before a 20 s scan; with the device gone it makes the tags `bad_comm` and they come back; no call while there is no subscription, and none after stop (and no task left); `request_service` makes one call without a time, collapses requests made during a call into one, and a closed sink's request is ignored. `push.rs` unit test `a_service_request_is_taken_once_and_dies_with_its_sink`.

## D-493: BACnet COV is delivered by the push path

**Decision.** A tag with `COV` in its address (the switch that existed; there is no second one, and no parameter was added, renamed or changed) is delivered by subscription. `BacnetBlock::subscribed()` is true for a COV block, so `check` and the plan say so. A device without `COV` tags has no push path and is polled exactly as before (`tests/push.rs::polling_mode_is_unchanged_for_tags_without_cov`).

- **`subscribe`:** installs a listener on the device's socket slot, then sends one SubscribeCOV (unconfirmed notifications, lifetime `cov_lifetime`) per COV object; nothing waits for the first notification. An object the device refuses (an Error PDU, a Reject, an Abort) is refused with the device's words; so is an object with a tag on a property a notification does not carry (anything but the present value and the status flags): both are polled at the scan rate by the worker (D-460), through the unchanged `read` path, which still subscribes and polls as before. `keepalive` is three quarters of `cov_lifetime`; `service_in` is the first time something is due.
- **The receive task:** a notification (unconfirmed or confirmed) is kept as the object's latest notice as before and also handed to the listener, which converts it with the code that converts a read (`tag_values`: dtype, quality from the status flags) and pushes every tag of the object with the arrival time as `source_ts` (ADR-0006: BACnet values carry no time). Nothing in it blocks or touches the wire.
- **`service` (D-492):** one pass over the objects, at most 16 requests: renew a subscription whose time (half the lifetime) has come, or that was found lost; read an object nobody has reported for `cov_poll` seconds (when not 0), or that no notification followed within the settle time (the request timeout, at most 2 s); read an object a notification asked to have read. A read is the same one `read` makes (`check_object`, extracted from `read_subscribed` without a change of logic): flags or a state that differ from the last notification, except an analog present value, mean the device forgot the subscription, which is made again at once; an analog value is kept: a device notifies only beyond the object's COV increment, and the quiet read is how a smaller change arrives (as before). What a read finds is delivered like a notification, and the pass ends with `PushSink::alive` when any request was answered. A renewal or read that gets no answer is an `Err`, so the worker reconnects (D-492).
- **A fault** is delivered at once from the flags alone (`bad_decode`, the rule of `decode::quality` without a reliability), and the notification asks for a read of the object (`request_service`): the read gets the Reliability (`bad_comm` for communication-failure, `bad_config`) and delivers the corrected quality. Between the two, the quality is the less specific bad one.
- **Confirmed notifications:** the hub's receive task answers a ConfirmedCOVNotification of our process from our device with a SimpleACK at once, through `send_checked` and the guard (D-494), from the receive task and not from the device's task: the ACK is a reply and has no turn on the wire, and a device that retries after its APDU timeout must not wait for a scan or a renewal. The subscription still asks for unconfirmed notifications (no new parameter); a device that sends confirmed ones anyway (the simulator can) is served. A segmented confirmed notification, one for another process or from another device, is not answered, as before.
- **Staleness and link loss** are the worker's (D-460): a tag of a live subscription is fresh while the sink shows life (a notification, a renewal, a check read) within `keepalive`, and `stale_by_read_time` stays true. A device that goes silent is found by its next renewal or check read, at most `min(cov_lifetime / 2, cov_poll)` away (`cov_poll` 0 leaves only the renewal), and then the connection is made again; while it cannot be, the tags are `bad_comm`; when it comes back the initial notifications bring the values (tested).

**Behaviour change for existing projects.** A COV value now reaches the store when the notification arrives and no longer at the next scan: more store updates and bus batches on a busy device (one per notification; the bus and the logger see every change), and a scan of a device that has only COV tags is no longer a read of the objects (it sends nothing). A tag on a non-notifiable property is polled at every scan, as it was. `check` shows `subscribed` blocks for these devices. Anything that took "the scan rate is the COV latency" as a rule will see lower latency.

**Not done.** No request for confirmed notifications and no switch for it. No COV increment is sent (SubscribeCOVProperty is not used), so analog changes smaller than the object's own increment arrive with the `cov_poll` read. After a device restart, an analog object is not recognised as forgotten by a read (above) and is subscribed again at the next renewal, up to half `cov_lifetime` later; its values are still read every `cov_poll` seconds meanwhile. The Reliability read of a fault is one request per fault, not batched. Tested against the simulator and rusty-bacnet only; no device has been used (nothing here is field-validated).

**Check.** `bacnet_ip/tests/push.rs` (12 tests, the driver under the channel worker with a 60 s scan, so nothing arrives by a scan): a change is in the store within 500 ms and no read was sent; five changes in a row end at the newest; an unsolicited notification of an unchanged value changes nothing; every confirmed notification is acknowledged (3 of 3) and delivered; a subscription is renewed at half its lifetime (6 SubscribeCOV for 2 objects over 10 s), is still there after the lifetime, a change after it arrives in under 500 ms, and with every answer delayed 30 ms and scans every 100 ms never more than one request waits for its answer (`Counters::max_outstanding`); a refused object is polled and listed with the device's reason while the other is pushed; a tag on Units is polled; a restarted device (subscriptions forgotten) is read after `cov_poll`, subscribed again, and the next change arrives at once; a device that ends subscriptions after 1 s is found the same way; a small analog change arrives with the read and does not resubscribe; a fault is delivered at once and `bad_comm` follows after one reliability read; a muted device goes bad and comes back with its subscription, and the next change arrives at once; the plan marks COV blocks subscribed; a polled device is unchanged. The 18 tests of `tests/sim.rs` and `tests/worker.rs` pass unchanged (the `read` path). The independent peer: `engine/peers/bacnet/tests/rusty_bacnet.rs::cov_notifications_from_rusty_bacnet_reach_the_push_sink_as_they_arrive` (rusty-bacnet's server: the subscription's first notification, a present value, an out-of-service flag, and a service call). The simulator gained confirmed notifications with a count of acknowledgements, `refuse_cov_for`, `lifetime_cap`, `notify`, and the count of requests waiting at once.

## D-494: the BACnet send guard lets the SimpleACK of a ConfirmedCOVNotification through

**Decision.** `opencap_bacnet::guard::check_read_only` (ADR-0008, ADR-0016) refused every SimpleACK. It now passes exactly one: a SimpleACK whose service is ConfirmedCOVNotification (1), and nothing else. `apdu::simple_ack` builds it; the only caller is the hub's receive task of `bacnet_ip`, for a notification of its own subscription (D-493).

**Why.** A confirmed notification is retried by the device until it is acknowledged, and a device may send them whatever the subscriber asked for. Not answering would make a device retry and eventually report a lost subscriber. The ACK is a reply to a report: it names no object, carries no value and no request, and a device can do nothing with it but stop retrying, so it cannot change anything in a device. This is deliberately narrow: the test that listed "a SimpleACK" as refused now checks that a SimpleACK of every other service (the ACK of a write is service 15) and every ComplexACK, Error, Reject and Abort are still refused.

**Not done.** Nothing else was widened; Error and Reject replies to requests the client does not understand are still not sent (such requests are ignored). ADR-0008's list of what the client sends is amended in ADR-0016 only.

**Check.** `opencap-bacnet` `guard::tests::what_a_read_only_client_sends_passes` and `every_other_service_is_refused`; `bacnet_ip/tests/push.rs::confirmed_notifications_are_acknowledged_and_delivered` (the simulator counts the ACKs by invoke id); `sim.counters().other_services` stays 0 in every test.

## D-495: DNP3 events between scans: `update_mode: subscribe`, event polls of their own, every event delivered

**Decision.** The `dnp3` driver is a user of the push path (D-460, D-492). Two device params, both new, both ignored by a polled device (as before):

- `update_mode` (`poll`, the default, or `subscribe`; the name and values are those of `opcua_client`, D-461). With `subscribe`, `DnpBlock::subscribed()` is true, so the plan, `check` and `GET /devices/{id}/plan` say it without a connection. The device's tags are then delivered by `Driver::subscribe` and not read at a scan (the worker reads a subscribed block only while no subscription is established).
- `event_poll_ms` (default 1000; 0, or 50 to 3,600,000): how often the driver reads the event classes (the class 1/2/3 READ it already made at every scan; with no class selected, the static data, as before). It is independent of the scan rate, which no longer matters to a subscribed device's tags. `0` means "unsolicited responses only" and is refused unless `unsolicited` is on and a class is selected (otherwise nothing would ever report an event); the driver then still reads the classes every 30 s (`QUIET_CHECK`) so that an outstation that vanished without closing the connection is found, which is also what keeps the subscription's sign of life. Reused names: `unsolicited` (ENABLE_UNSOLICITED, default still false: it changes the outstation's state, so it stays an explicit choice), `class1_events` to `class3_events` (which classes are polled and enabled), `integrity_interval_s` (the integrity poll, which is the static-data cadence of a subscribed device), `device_time`, `timeout_ms`.

**How.** `Station::apply` now also turns each measurement into a `Change` (the point as that measurement left it) and, when a `Listener` is installed in the station by `subscribe`, hands the changes to it under the same lock, in the order they arrived. The listener makes one `PushUpdate` per tag of that point with `tag_value`, the function a scan uses (`Station::read` now calls it), so quality (flags), conversion to the tag's data type, the `.FLAGS`, flag and `.TIME` attributes, and the source time (the outstation's event time, or the arrival time per `device_time`) are the same as polled. Several events of a point are several updates, each with its own time. The receive task pushes from the response it just read, solicited or unsolicited, fragment by fragment; nothing blocks and nothing waits for the wire. `subscribe` first pushes every tag's current value from the integrity poll the connect made (a point the outstation never reported is `bad_config`, as at a scan), under the station lock, so a response that arrives meanwhile cannot be overwritten by an older initial value. It answers `keepalive` = two event periods plus three request timeouts, and `service_in`.

**`service` (D-492), at most two requests a call, in this order:** the integrity poll when it is due (the interval; a flag set by IIN2.3 or a restart); ENABLE_UNSOLICITED again when the outstation restarted; the event poll when `event_poll_ms` has passed. It answers the time of the next due item. A request that gets no answer is not a lost subscription yet: it is logged (`dnp3.service_request_failed`), tried again after one period (at most 5 s), and the second one in a row ends the connection (the existing `SILENT_LIMIT` of the polled driver), which is an `Err` and so a reconnect by the worker. A connection that closes is reported to the sink at once (`PushSink::lost`), so a long scan rate does not delay it. Every successful request is a sign of life (`PushSink::alive`).

**Event buffer overflow (IIN2.3) and restart.** As before, the station raises `need_integrity` on the rising edge of IIN2.3 and IIN1.7; now it also asks the worker for the wire at once (`request_service`), so the integrity poll follows within milliseconds and not at the next scan. The outstation's start-up message, an unsolicited response without objects, is taken as a restart too: opencap never clears IIN1.7 (that needs a WRITE), so a second restart would otherwise be invisible. It sets `need_integrity` and `need_unsolicited` (the outstation turns unsolicited reporting off when it restarts, so ENABLE_UNSOLICITED is sent again when the device asked for it). Such a response is always taken in; only a response with objects is checked against the last one for a retransmission. Overflows and restarts are counted in the device identity, which also gained `update_mode`, `unsolicited_enabled`, `integrity_pending` (true from the overflow until its integrity poll is done) and `event_polls`.

**Why `update_mode` and not `pushes()`.** D-460 sketched DNP3 as a `pushes()` driver whose points stay polled. That keeps a scan that reads the classes anyway (a second reader of the same events, at the scan rate, competing with the event polls) and counts staleness from the scan. Subscribed blocks give the right model: the event polls are the subscription's own wire work, the scans send nothing, and a tag is fresh while the subscription shows life. `pushes()` stays false.

**Default and behaviour change.** Polling stays the default and a device that does not set `update_mode` behaves exactly as before (the 21 tests of `tests/outstation.rs` pass unchanged, and `the_plan_says_which_devices_subscribe_and_the_params_are_checked` pins the plan). A KEPServerEX import does not set it. A device that opts in sees more store updates and bus batches (one per event), event polls at `event_poll_ms` instead of at its scan rate, and, with a long scan rate, a failed reconnect retried only at that rate (D-460 not done 4, unchanged).

**Not done.** No per-class poll periods (one `event_poll_ms` for the classes). No DISABLE_UNSOLICITED at connect (D-496). No Python or plugin-protocol equivalent. The static data of a subscribed device is as old as the last integrity poll for points without an event class (the same as polled, whose scan only polls events). Not field-validated: tested against the simulator and opendnp3 only. The opendnp3 peer was built for this work with the distribution's asio 1.28.1 in place of the pinned 1.16.0 (the pinned archive could not be downloaded in the sandbox); CI uses the pinned build.

**Check.** `engine/drivers/dnp3/tests/push.rs` (10 tests, the driver under the channel worker with a 60 s scan unless a test says otherwise): a change is in the store within 1.5 s with the outstation's time, and a COMM_LOST event becomes `bad_comm`, with one integrity poll and then class reads only; four events of two points in one response give three updates of the first in order with their times; unsolicited responses arrive with no event poll (`event_poll_ms: 0`), a burst gives five updates in order, every response is confirmed and the outstation drops what it sent; an unsolicited response while a request waits (every answer delayed 300 ms) is in the store in under 250 ms, exactly once, and the request is still answered; a lost CONFIRM and the outstation's retransmission give one update; a restart in place makes the master enable the classes again and make an integrity poll (a static value that changed without an event arrives) and events flow again; an overflow gives one integrity poll, the event that was lost with it arrives as a value, and the identity says so; a muted outstation goes `bad_comm`, comes back with its value and the next event arrives, and a hung-up connection is replaced without waiting for a scan; an outstation that refuses ENABLE_UNSOLICITED is polled; params and plan. Each of them checks the simulator's counters: only READ, CONFIRM and ENABLE_UNSOLICITED were received, no request overlapped another (`overlapping_requests`), request sequence numbers counted up, and every CONFIRM matched a response that waited for one. Against opendnp3 3.1.2 (`opendnp3_peer.rs`, three tests added to four): three updates of one point in order with their g32v7 times, unsolicited events with no READ sent for them and no retransmission, and an overflow of a five-event buffer followed by one integrity poll. The simulator (`opencap-testkit`) gained `auto_unsolicited`, `startup_null_unsolicited`, `unsolicited_retry`, `drop_unsolicited_confirms`, per-connection enabled classes, `restart_in_place`, events held back from solicited responses while in an unsolicited one, answers that no longer block the connection (so an unsolicited response can go out while a request waits), and the counters named above.

## D-496: the DNP3 send guard is not widened; the CONFIRM of an unsolicited response goes out from the receive task

**Decision.** Nothing new is sent. The only things the master can put on the wire are the variants of `opencap_dnp3::app::Request`: READ, CONFIRM (solicited or unsolicited) and ENABLE_UNSOLICITED, which ADR-0015 (amended on acceptance, D-320) already allowed when the device setting `unsolicited` is on. This work sends ENABLE_UNSOLICITED again after a restart and CONFIRMs more often, but no other frame, so there is no guard to widen: the codec has no way to build SELECT, OPERATE, DIRECT_OPERATE, any WRITE (so no clearing of IIN1.7, no time synchronisation, no assign-class), cold or warm restart, freeze or DISABLE_UNSOLICITED. The simulator and the opendnp3 peer count every function code they receive (`forbidden`, and the peer's `controls 0 writes 0`); the new tests assert that only 0x00, 0x01 and 0x14 were seen.

**The CONFIRM is sent by the connection's receive task, not under the wire lock.** The standard asks for it within the outstation's unsolicited confirm timeout (a configured value: 1 s in our peer, commonly 5 to 10 s), after which the outstation sends the response again and counts a failed delivery. On a TCP connection of its own (the only transport this driver has) the wire lock is not what protects the line: it exists so that one channel's devices do not talk at once, and a CONFIRM is a reply to a report, not a request that waits for an answer. Waiting for the lock could take as long as the other devices' slowest request, and a scan or a service call of this very device may hold it for a full `timeout_ms`. So the CONFIRM goes out at once from the receive path, as it did before this work and as the BACnet SimpleACK does (D-494). `PushSink::request_service` is used for what needs a request of ours (an integrity poll after an overflow, ENABLE_UNSOLICITED after a restart), never for the CONFIRM. A serial or other shared line would need the other decision; there is none today.

**Collisions, as the standard says.** An unsolicited response (UNS bit, its own sequence number space) that arrives while a solicited request is outstanding is processed and confirmed on its own sequence number; the pending request keeps waiting for its response, which is matched by its own sequence number and FIR bit as before, and is confirmed in turn when it asks. A response that matches nothing is dropped unconfirmed, so the outstation keeps its events and sends them again (not lost, not applied twice). An unsolicited response the master has already confirmed and sees again (the confirm was lost) is confirmed again and not applied again. Transport segments of two fragments cannot interleave, and the connection task is the only writer, so a CONFIRM and a request never interleave on the wire either.

**Not done.** No DISABLE_UNSOLICITED before the first integrity poll, which the standard's start-up sequence recommends: ADR-0015 forbids it. The cost is that an outstation with unsolicited reporting already on may send a report during the integrity poll of a connect, which is applied and confirmed like any other (the station updates in arrival order). No timeout of our own for an unsolicited response (a master has none).

**Check.** `dnp3/tests/push.rs::an_unsolicited_response_during_a_solicited_request_is_processed_and_the_request_still_answered`, `a_retransmitted_unsolicited_response_is_confirmed_again_and_applied_once`, `unsolicited_responses_reach_the_store_without_an_event_poll_and_are_confirmed`, and the `clean()` check at the end of each test (`forbidden`, `overlapping_requests`, `request_sequence_breaks`, `confirm_mismatches`, the set of function codes); `opendnp3_peer.rs::opendnp3_unsolicited_events_reach_the_sink_without_a_request_of_ours` (no retransmission after 2.5 s: the peer's 1 s confirm timeout was met).

## D-497: ADS device notifications on the push path: `update_mode: subscribe`

**Decision.** The `ads` driver is a user of the push path (D-460, D-492). One new device param family, all ignored by a polled device:

| Param | Default | Range |
|---|---|---|
| `update_mode` | `poll` | `poll` or `subscribe` (the name and values of `opcua_client`, D-461, and `dnp3`, D-495) |
| `notify_cycle_ms` | 100 | 1 to 3,600,000 |
| `notify_max_delay_ms` | 0 | 0 to 3,600,000 |
| `notify_max_bytes` | 4096 | 1 to 65,536 |
| `keepalive_s` | 10 | 0 to 86,400 (0: off) |
| `notify_check_s` | 60 | 0 to 86,400 (0: off) |

With `subscribe` the plan marks every block `subscribed()` (so `check` and the status say it without a connection, and `wire_requests()` is 0), `stale_by_read_time()` is true, and `subscribe` does this, in order: resolve the symbols exactly as a polled read does (`resolve_symbols`, the same table, the same failures); make one entry per distinct place (index group, offset, length), tags that share a place share the notification; send one AddDeviceNotification per entry (command 6, transmission mode 4 "on change", the cycle and delay in 100 ns units); read every notified place once; release the notifications that arrived meanwhile merged with those reads in arrival order; read the ADS state as a baseline. Notifications are by place, never by symbol handle (that would be ReadWrite, D-498).

**The stream.** `conn.rs` now splits the socket. A receive task owns the read half, numbers every frame (`seq`), answers a request by invoke id through a oneshot channel, and hands every DeviceNotification frame (command 8, state flag 4, no reply) to an installed `Receiver` in arrival order, whether or not a request is outstanding. `notify::Listener` decodes each sample with `slice_value`, the function a polled Read now also uses (so a pushed and a polled value are equal for all 20 kinds of tag the tests compare), looks the handle up, and pushes with the notification's own FILETIME as `source_ts`. A frame with several stamps and samples is delivered in order. A sample of an unknown handle and a malformed frame are counted (`notifications_unknown_handle`, the receive stats) and dropped; the link stays up. While a subscription starts the listener only holds raw frames (bounded to 65,536 samples), and `release` sorts the initial reads and the held frames by `seq`, so a change that happened during the initial read is never overwritten by it. Memory is bounded: the hold buffer, then the push queue of D-460, which counts overflow.

**Why the initial Read.** A TwinCAT sends the current value when a notification is added, but nothing in the specification promises it and a router may not. The tests cover both (the simulator can send it or not).

**What is refused and polled.** A tag stays in the scan group, and the device status says why, when its symbol is not found, its place is larger than `notify_max_bytes`, or the PLC refuses the Add (per-place error code; 0x704 for a place that cannot be notified). Codes 0x701 (service not supported), 0x70A, 0x713 (transmission mode not supported) and 0x716 (no more notification handles) stop further Adds, and the rest are refused with that reason, so a PLC with a small limit is asked once, not once per tag. Arrays and strings are notified like any other variable of that size. The refused tags are re-planned and polled by the worker (D-460).

**Lifecycle.** On a clean stop (`close`) and when tags change, every handle is deleted (DeleteDeviceNotification, command 7), best effort, all within one `timeout_ms`; the router frees what is left when the TCP connection closes. After a disconnect, a PLC restart or a router that forgot its handles, `service` returns `Err(ConnectionLost)`, the worker reconnects (D-460 "Not done" 4: a failed reconnect waits for the group's scan period) and the subscription is made again from the start, all handles added again.

**How a lost subscription is found (`service`, D-492), and why this wire work is justified.** Three timers, each a plain request on the wire under the wire lock: every `keepalive_s`, ReadState, which calls `sink.alive()` and returns `Err` if the ADS state differs from the one at subscribe (a PLC that went to Stop and Run again lost its handles); every `symbol_check_s`, the symbol table version (the polled driver already did this), `Err` if it changed (an online change moves places); every `notify_check_s`, the check read: every notified place is read and compared with the last bytes notified for it. A difference with no newer notification is pushed (the value is right) and the place becomes a suspect, `notifications_unreported_changes` counts it; if the place's sample counter has not moved after the settle time (cycle + max delay + timeout + 100 ms) the subscription is declared dead and `service` returns `Err`. A subscription that works is not taken for dead (a test). The `keepalive` the worker is told is 2 x `keepalive_s` + 3 x `timeout_ms` + the settle time, so one lost answer does not make a device stale. Periodic work is limited to those three reads, so `Driver::service` is used only for them.

**Behaviour change for existing projects.** None for a device without `update_mode: subscribe`: it is polled as before, with `wire_requests()` unchanged, and no Add or Delete is sent. One internal difference for every ADS device (D-498 Check): the connection's receive task decodes frames on its own, so a frame that fails to decode is now dropped and the request that waited for it times out (as for a late answer), instead of returning `ConnError::Bad` at once. The effect is the same link loss after `timeout_ms`.

**Not done.** (1) The server-cycle transmission mode (3): it sends values whether or not they changed, which is polling with extra steps. (2) A PLC restart faster than `keepalive_s`, with an unchanged symbol table and unchanged values, is found only by the check read, up to `notify_check_s` later (default 60 s); the values pushed in between are the old ones. (3) The quality of a failed reconnect follows D-460 (retried at the group's scan period). (4) Error codes 0x713 to 0x717 are from Beckhoff's documentation and have not been seen from a PLC. (5) Nothing has run against a real TwinCAT or a real router; the notification stream is checked against opencap's simulator and ads-rs only (D-499). (6) No handle limit is read from the PLC: the driver learns it from the refusal.

**Check.** `engine/drivers/ads/tests/push.rs` (20 tests, the driver under the channel worker with a 60 s scan unless a test says otherwise, every test ending with the simulator's count of command ids: only 1, 2, 4, 6 and 7): a change in the store is in the engine's store within 1.5 s with the PLC's own time and no Read after the subscription; the same value as a polled read for 20 kinds of tag; several stamps and samples in one frame and ten separate frames in order; a notification that arrives while a Read waits for its answer; a refused place that is polled with the reason; a handle limit of 2 with exactly 3 Adds; a PLC without notifications asked once; `notify_max_bytes`; arrays and strings; a clean stop where the Adds equal the Deletes and no notification is left; a disconnect and the re-add; a PLC restart that forgot its handles found by the ADS state; a silent forgotten handle found by the check read; a working subscription not taken for dead; a symbol version change; a silent device going `BadComm` and coming back; a burst of 3,000 stamps into a queue of 8 ending at the newest value with the overflow counted; malformed and unknown-handle frames dropped; no initial notification; the keepalive and the identity; the plan and the params. Unit tests in `notify.rs` (6), `codec.rs` (the bytes of an Add and a Delete, a stream parsed with every length checked, FILETIME) and `params.rs`.

## D-498: the ADS read-only rule allows exactly AddDeviceNotification and DeleteDeviceNotification

**Decision.** ADR-0020 decision 6 ("No notifications"), the "three requests only" of decision 2 and the gate of decision 3 are amended (a dated section at the end of ADR-0020, the text above it left as written). `codec::Request` has five variants: ReadDeviceInfo (1), Read (2), ReadState (4), AddDeviceNotification (6) and DeleteDeviceNotification (7). Write (3), WriteControl (5), ReadWrite (9) and every other command have no variant and cannot be built. The Add is always mode 4 (on change) with 16 zero reserved bytes; the codec has no other mode. A notification is state in the PLC (a handle) but changes no variable and no mode; the rest of the rule, that opencap never writes to a PLC and `Driver` has no write method, is unchanged.

**Why.** D-460 gave the engine a way to deliver changes between scans. For a TwinCAT the only source of such changes is the notification, and a polled value can change and change back inside a scan period. ADR-0020 refused notifications for two reasons: the engine polls by design (no longer true, D-460) and they need two commands the rule forbade (the rule is changed on purpose, for these two only).

**The gate, re-drawn.** (a) A fuzz test builds 2,000 Reads and 2,000 Adds and Deletes with any group, offset and length and checks the command is 1, 2, 4, 6 or 7, an Add has 40 bytes of data with mode 4 and zero reserved bytes, a Delete 4. A second test fails if the source of `command_id` has an arm for 3, 5, 8, 9 or 10, and if anything but `codec.rs` and `conn.rs` calls `encode_request`. (b) The source scan still fails on the names of Write, WriteControl, ReadWrite, a symbol handle, a sum command and their index groups; the names of the two allowed commands and "notification" were taken off the list,. The test that said "no notifications" is replaced by the tests above and by `push.rs`. (c) The simulator counts every command id that arrives (`commands()`, `forbidden()`), and every push test asserts that only 1, 2, 4, 6 and 7 appeared; the pyads peer log is checked the same way; the end-to-end test of the engine still asserts that a polled device sends no notification command.

**Earlier entries that say "no notifications".** D-380 to D-389 (where they mention it) and the text of the ADS driver page said notifications were not used; they were true when written and are not edited. The driver page, ADR-0020's amendment, D-460's list and ADR-0004's amendment now say what is built.

**Not done.** No third command: not symbol handles (ReadWrite), not the sum commands, not mode 3 (server cycle), not `AddDeviceNotification` with a client mode. A future read-only command (for example reading the notification handle limit) would need its own entry.

**Check.** `engine/drivers/ads/tests/read_only.rs` (the guard, the enum test with ids `[1,2,4,6,7]`, the fuzz test, `the_commands_that_can_change_a_plc_cannot_be_built`), `codec.rs::only_these_commands_exist`, `a_notification_request_has_the_documented_bytes`, `vectors.rs` (below).

## D-499: ADS notifications: what was tested against whom

**Decision.** Three kinds of check, named for what each can show.

1. **opencap's simulator** (`opencap-testkit::ads`), the same author as the driver, from Beckhoff's documentation: on-change notifications from `set_memory`, `set_memory_at` and `change_batch` (one frame, several stamps and samples), the initial notification, handle limits (0x716), refusal of the service or of a place, a router that forgets handles, raw and malformed frames, a per-command-id counter. This is where the behaviour is tested (D-497 Check).
2. **ads-rs 0.4.4** (the `ads` crate, independent, dev dependency): `oracle.rs::ads_rs_adds_and_deletes_notifications_and_decodes_the_stream_the_simulator_sends`: its client adds two on-change notifications to the simulator, decodes the simulator's stream frames (handles, FILETIMEs, bytes) including one frame with two stamps, and deletes them (a second Delete of the same handle is an error). This checks the simulator's stream encoder and its parsing of Add and Delete against someone else's decoder. Note found on the way: ads-rs sends the max delay and cycle time with `as_millis`, so a 100 ms cycle goes out as 100 in a field the specification gives in 100 ns units; the test does not assert on the value.
3. **AdsLib and the pyads test server** (pyads 3.6.0, independent): `tests/conformance/ads/capture_frames.py` now also captures AddDeviceNotification (two of them, one with a delay and a cycle) and DeleteDeviceNotification as Beckhoff's AdsLib sends them, and the server's answers; `vectors.rs` requires the driver's encoder to produce the AdsLib bytes exactly and its parser to read the server's answers (handle, deleted). `peer.rs::the_peer_accepts_the_add_and_delete_of_a_subscribing_driver` runs a subscribing driver against the pyads server: three Adds, three Deletes, the initial values from the Reads, and only commands 1, 2, 4, 6 and 7 in the server's log.

**What could not be tested independently, and why.** The pyads test server registers a handle for an Add and delivers a notification only to a callback inside its own process; it never writes a DeviceNotification frame to the socket. So no independent server sends our driver a stream. The driver's decoding of a stream is checked against the simulator and, through ads-rs, the simulator's encoder against an independent decoder: the two together are weaker than one independent server and are not claimed as one. No open-source ADS server was found that does it. Nothing has run against a real PLC or a real AMS router (D-497 Not done 5).

**Peers run for this change.** Locally, on 127.0.0.1 only, the way `.github/workflows/ads-peer.yml` does: pyads 3.6.0 in a virtual environment, `OPENCAP_REQUIRE_ADS_PEER=1`, `cargo test --locked -p opencap-driver-ads --test peer --test oracle --test vectors --test read_only`. The workflow needed no change (it runs these four test files, which now hold the notification cases). The capture script was run once on 127.0.0.1:48898 to make the vectors; the five existing vectors came out byte for byte as they were.

**Not done.** No test of a stream from a server other than the simulator. No second server was written or built for this: it would be our own code again, and a real TwinCAT router was not available.

**Check.** The tests named above; `tests/ui/ads.js` checks that the six params are form fields of the device wizard.

## D-500: SNMP traps and informs on the push path: `traps: true`, tags stay polled, a listener shared by devices

**Decision.** SNMP notifications are delivered by the push path of D-460 as the note there sketched (`pushes()` true, the driver owns the UDP listener), with these choices, made before the code:

- **The switch is a device parameter, `traps` (default false), not `update_mode`.** `update_mode: subscribe` means "the scan does not read these tags" (DNP3, ADS). A trap brings a value earlier and finds nothing about a silent agent, so the tags stay polled: `Block::subscribed()` is false for every block that reads the agent, `pushes()` is `params.traps`, and the worker calls `subscribe` with a request that holds only the special tags. The stale rule stays the scan's (a device on the push path counts staleness from the read, D-460), so a tag is exactly as stale as before; there is no keep-alive (`keepalive: None`): no trap does not mean the agent is dead, the poll remains the liveness check. A device without `traps` is untouched, and **no socket is opened unless at least one device asks for it**.
- **Trap to tag.** A variable binding whose OID equals the OID of a tag of the device (GET addresses; `next:` tags have none) is decoded with `value::decode`, the function a GET reply goes through (`to_tag_value`, which `read` now uses too), and pushed with the **receive time** as `source_ts`. A trap's own time is `sysUpTime`, ticks since the agent started; opencap does not know when that was, so wall time cannot be made from it (and agents' clocks and boot times are not to be trusted). A binding that matches no tag is counted (`varbind_unmatched`), not stored. A v1 trap is translated first (RFC 3584 section 3.1, `trap::v1_to_v2`): `sysUpTime.0`, `snmpTrapOID.0` (`snmpTraps.N+1` for generic trap N of 0 to 5, `enterprise.0.specific` for 6), the bindings, `snmpTrapAddress.0`, `snmpTrapCommunity.0`, `snmpTrapEnterprise.0`.
- **Two special tags**, ordinary read-only tags with documented addresses: `trap.last_oid` (`snmpTrapOID.0` of the last notification, dotted text) and `trap.count` (notifications from the device since opencap started listening for it, kept per device id for the life of the process, 0 pushed at every subscription). They are a block of their own that says `subscribed()` (so they are delivered, and `check` shows them) and is never sent to the agent; polled as a fallback they answer from the listener's state without touching the wire. With `traps` off they are `invalid` in the plan with the reason.
- **One listener per bind address and port, shared by every device** that names the same ones (`trap::register`, a process-wide registry; a device holds a `Lease`). The socket is opened by the first device that subscribes and closed, task awaited, when the last device closes, so the port can be bound again at once. Routing: by the **source IP** of the datagram against the addresses the device's `host` resolves to when it subscribes, then by community; every device with that address and community gets the notification. Not by the v1 `agent-addr` (forgeable, and changed by NAT). A device is on the listener only while it is connected (subscribe follows connect, close leaves): a device that cannot be polled receives nothing.
- **Parameters.** `trap_port` (default **1162**: 162 is a privileged port, the engine runs unprivileged, so the default must work as it is; 162 is documented three ways: a capability, a systemd ambient capability, a redirect or container port mapping; 0 = the system chooses, one listener per such device, used by tests), `trap_bind` (default `auto`: the local address the operating system uses to reach the agent, found by connecting a UDP socket, which sends nothing; not 0.0.0.0, because the narrowest address that receives what the agent sends is enough; an agent that sends to another address of the host needs `trap_bind` set, and the log says where opencap listens), `trap_community_env` (the community of notifications; else `community_env`, else `public`; like every secret, only the variable's name is in the project).
- **The listener is an attack surface, so each datagram is bounded and checked cheapest first, and dropped and counted at the first failure**: longer than 8,192 bytes (the buffer is one byte longer so truncation is seen); source address not on the listener (before any parsing); more than 2,000 datagrams a second with a burst of 500 for the listener (token bucket, after the source check so a flood from strangers cannot starve a known agent); strict BER (definite lengths, lengths add up, nothing left over, at most 128 bindings, the library's decoder under `catch_unwind` as a last resort, its binding count compared with our own walk so that a truncated list is not accepted); SNMPv3 (counted apart); other PDU types, requests, responses and reports included; community. Counted per listener and on `/metrics` as `driver_events_total{driver, event}` (a generic counter added to the core's metrics: drivers had none), logged at warn once a minute per reason and at debug always, never with the packet's content. **Nothing is ever sent for a datagram that fails a check, and a trap is never answered.**
- **SNMPv3 is not done: `traps: true` with `version: 3` is refused when the project is loaded, with the reason.** The driver's v3 is the requesting side of USM inside `snmp2`'s session (it discovers the agent's engine and keeps one user). Receiving needs the other side: for a trap the sender is authoritative, so the receiver must know each agent's engine id and keep its time window, and for an inform the receiver is authoritative, so opencap would need an engine id and a boots/time of its own, answer a discovery with a Report, and build authenticated and encrypted Responses. `snmp2` exposes none of that (`Pdu::parse_v3` and `v3::build` are crate-private; its parser updates the stored engine state before it verifies the signature, and skips the time window for traps), so it would be our own USM code with our own key localisation and HMAC use, tested against `snmpd` and `snmptrap -v3` only. That is a piece of work of its own and wrong to hurry; the other four checks above do not depend on it.
- **Races between a poll and a trap.** A notification that arrives while a poll of the same object is on the wire cannot be ordered against the agent's answer. `read` notes the time it started and, after the answers, replaces the value of every tag a notification gave since then by the notification's value and time: the store never goes from a trap's value back to an older one, and the next scan corrects the case where the poll was the newer. A poll that starts after the notification is newer and stands. What is left: a notification that arrives between `read` returning and the worker's write is written first (the cycle drains the push queue before it writes, D-460) and then overwritten by the poll's value, whose time is the start of the poll; the window is microseconds and is in the core's lane, not narrowed here.

**Why.** `update_mode: poll|subscribe` would have meant polling or trapping, but a manager that only traps never learns that an agent died. Routing by source address is how every trap receiver does it; the community is the only credential v1 and v2c have, and is checked as an authentication, not trusted. Receive time is the only wall time a trap has.

**Not done.** SNMPv3 notifications (above). Nothing for the traps themselves beyond tags: no event log, no forwarding, no tag per trap type, no MIB-based varbind names. No status field in the device status for the listener (the numbers are in `/metrics`, the address in the log). `trap.count` restarts with the process. A notification that arrives while the device is not connected is dropped as `unknown_source`. Not checked against a real device.

**Check.** `drivers/snmp/tests/traps.rs` against the testkit agent and its new notification sender (9 tests, loopback, 127.0.0.2 as a second agent): a v2c trap in the queue within moments with values decoded as a GET would and stamped with the arrival, with an unmatched binding counted; a v1 trap translated (enterprise-specific and generic) onto the same tags; informs acknowledged with the sender's request id and bindings and no more bytes, a retransmission acknowledged again and applied once, a new id applied; wrong community (a trap, an inform, the polling community), five kinds of malformed datagram, an error status in an inform, SNMPv3 and an unknown version, six PDU types that are not notifications (SET included), 200 bindings and 9,000 bytes: each counted, **none answered**, nothing stored, and the listener still working; two devices on one socket told apart by source address (127.0.0.1, 127.0.0.2), an unknown agent dropped, the first leaving without closing the socket and the last closing it so the port can be bound again; a trap racing a delayed poll (the poll gives way, same time stamp) and a later poll that stands; a port in use (refused, polled, retried by `service`, then delivering); a device without `traps` (no push path, special tags invalid, only the special tags subscribed otherwise); the whole path under the channel worker with a 60 s scan (the trap's value in the store while the scan costs no request, the socket closed on stop). Unit tests in `trap.rs` (RFC 3584 translation, rate limit, 5,000 mutated and random datagrams without a panic) and `params.rs`; four conformance vectors captured from net-snmp's `snmptrap` and `snmpinform` (`tests/conformance/snmp/frames/notifications.json`); `snmpd_peer.rs::net_snmp_traps_and_informs_reach_the_tags` sends a v1 trap, a v2c trap and a v2c inform with net-snmp's tools (`snmpinform` exits 0 only when it got the Response) and checks the wrong community gets no acknowledgement.

## D-501: the SNMP read-only rule allows exactly one datagram that is not a read: the Response to an authenticated InformRequest

**Decision.** `tests/read_only.rs` forbade the words `Trap`, `InformRequest` and `MSG_INFORM` in every source file of the driver. It now allows them in **one file, `trap.rs`**, and nowhere else; `.set(`, `build_set`, `SetRequest`, `MSG_SET`, `build_trap` and `build_inform` stay forbidden in every file including that one, and `conn.rs` still may call only `get_many`, `getbulk`, `getnext` and `init`. A new test counts what could put a datagram on a socket (`send_to(`, `.send(`, `send_vectored(`, `try_send`): none outside `trap.rs`, exactly one in it, inside `acknowledge`, which is called from one place and takes the bytes of `response_to_inform`; and `trap.rs` may name only the PDU types 0xa2 (Response), 0xa4, 0xa6 and 0xa7 (what it receives), never 0xa0, 0xa1, 0xa3 (SET), 0xa5 or 0xa8, and the Response type is defined once and used once, in `out[n.pdu_at] = PDU_RESPONSE`. The Response is **the received inform's own bytes with the PDU type byte changed**: same request id, same bindings, error status and index 0 (checked on receipt), no longer than what was received. It is sent only to an inform that passed every check of D-500 (known source, rate, well formed, community), to the address it came from, from the listener's socket. The request socket of `conn.rs` and the driver's `Driver` trait are unchanged (no write method).

**Why.** RFC 3416 section 4.2.7 requires the acknowledgement; without it an agent resends the inform and eventually gives up. It is a reply to a message the agent chose to send us, not a request that could change the agent: it names no object, has no value to set. Building it by changing one byte (rather than encoding a PDU) makes "same request id and bindings" true by construction and rules out an amplified or altered reply. The rule could not be kept as "no InformRequest anywhere" without leaving the notification path unbuilt, so the exception is as narrow as a test can say: one file, one send, one PDU type.

**Not done.** The test is textual, like the one it extends; behaviour is covered by `tests/traps.rs` (six non-notification PDU types, SET among them, are never answered; a Response is sent only to an authenticated inform).

**Check.** `tests/read_only.rs` (the old three plus `the_only_datagram_the_receiver_sends_is_the_response_to_an_inform`); `traps.rs::an_inform_is_acknowledged_each_time_and_applied_once` and `::nothing_that_fails_a_test_is_answered_and_every_drop_is_counted`; `sim.rs::only_gets_leave_the_driver` unchanged (the agent still sees only GET, GETNEXT and GETBULK from the driver).

## D-502: what the SNMP notification work was tested against, and what it was not

**Done.** The testkit's agent gained a sender (`snmp::notify`: v1 trap, v2c trap and inform encoders written from the RFCs, a decoder for what comes back, a UDP socket that can send from 127.0.0.1 or 127.0.0.2) and `SnmpSim::start_on` for a second agent. Independent peer: net-snmp 5.9.4's `snmptrap` and `snmpinform` (package `snmp`, which `.github/workflows/snmp-peer.yml` already installs next to `snmpd`; the job runs `--test snmpd_peer`, which now holds the case, so the workflow needed no change, and it fails instead of skipping when the tools are missing because `OPENCAP_REQUIRE_SNMPD` is set). Run locally the way the workflow does, on 127.0.0.1 only: `apt-get install snmpd snmp`, then `OPENCAP_REQUIRE_SNMPD=1 cargo test --locked -p opencap-driver-snmp --test snmpd_peer`: 7 of 7. The four captured packets are conformance vectors.

**Not done.** SNMPv3 notifications (D-500). No peer sends a **malformed** or hostile datagram (the simulator's sender does, and the parser is run over 5,000 mutated and random buffers); no real agent, no real trap sink configuration (the page says how to point one, from net-snmp's `trap2sink`, which was not run against a live `snmpd` sending its own traps: `snmpd` was used as the polled agent and the tools as the senders). Informs were not tried through NAT or from an address that is not the device's `host`.

**Check.** The tests named in D-500 and D-501.

## D-503: the OPC UA client's subscriptions under security, tested against opencap's own server: what was tested, and three things it found

**Decision.** `engine/drivers/opcua_client/tests/subscriptions_secure.rs` (9 tests, about 14 s) runs `update_mode: subscribe` against `engine/north/opcua` with anonymous access off and one user from environment variables, over `Basic256Sha256`, `Aes128_Sha256_RsaOaep` and `Aes256_Sha256_RsaPss` with SignAndEncrypt (and `Basic256Sha256` with Sign): values arrive by subscription, five changes in order each with its own source time, no overflow. The certificates are made once per run in the temporary directory with the driver's own `keys::ensure_keypair`; none is committed. The same file covers:

- **Trust, both ends.** A server certificate that is not in the client's `trusted/` fails closed: no session, `bad_comm`, a reason that names the certificate and the two folders; once the administrator *moves* it from `rejected/` to `trusted/` the worker's next attempt works, no restart. `trust_server_certs: true` accepts it. A client certificate the server does not trust is refused and listed in the server's `rejected`; `trust::trust` on the server makes the worker's next attempt work.
- **A wrong password** is refused (`BadIdentityTokenRejected` or `BadUserAccessDenied`), counted by the server as an authentication failure, never in the driver's error text, the push path is not live, and correcting the password in the environment lets the next attempt in.
- **Renewal.** A new device param `channel_lifetime_ms` (at least 1000, default the stack's 60 s) sets the requested lifetime of the secure channel's token; the stack renews after three quarters of it. With 2000 ms and a changing value the test waits until a TCP relay in front of the server has seen three further OpenSecureChannel requests (the chunk headers are in clear, so the relay counts them): one connection the whole time, no error, no reconnect, every value once in order.
- **A cut link** (the relay closes both sockets) and **a silent link whose session the server drops** (the relay holds the bytes, the client declares the subscription dead, the server's own session count falls to 0 after the 1 s session timeout, the relay then cuts): a new session and subscription, the value changed meanwhile arrives, nothing is delivered twice (the changes seen across a cut are exactly the new ones; a second cut with no change delivers nothing again).
- **A restarted server** on the same port with the same certificate store: the subscription comes back by itself and the last value is not lost.

**Bugs found, and fixed here.**
1. **A refused session was reported only after the whole device timeout.** `connect()` waited for `session.wait_for_connection()` for `timeout_ms`, although the session's event loop had already ended with the reason (certificate refused, wrong password): every failed attempt took 5 s and the device was demoted slowly. Now the wait races the event loop's end and the refusal is reported at once (found by the wrong-password test: `cycle_ms` 5000 per attempt). A certificate refusal also says where to look (`<pki>/rejected`, `<pki>/trusted`, `trust_server_certs`, the server's own list). The stack keeps a refused certificate in `rejected/` and refuses it for as long as it is there, so the file has to be moved, not copied; the docs now say so.
2. **After a cut connection the subscription stalled for the keep-alive watchdog's time (15 s with the defaults).** The stack tries once to connect again by itself before it gives up, even with `session_retry_limit(0)` (a fresh transport, ActivateSession on the old session); the driver did not see it, `push.live` stayed true and no value arrived until the watchdog (two missed keep-alives plus the timeout) fired. Found by a second cut in `a_cut_link_gives_a_new_session...`: a value written after the cut arrived 15 s late. The driver now runs the session's event loop itself and ends it at the first `ConnectionLost`, so the worker reconnects and subscribes again at once (the test requires the change within 8 s). One new dependency edge, `futures-util`, already in the workspace.
3. **Docs.** The driver page did not list `pki_dir` and `trust_server_certs`; it listed `server_certificate` and `private_key_password_env`, which the driver does not implement (it ignores them): marked "not implemented yet". The OPC UA server page said `advertised_endpoint` is the URL clients are given; the stack builds the endpoints of GetEndpoints from the port it listens on (`ServerInfo::base_endpoint`) and only the discovery URLs use the option, so a port mapping to a different port does not work (found while building the relay: a server told to name another port still named its own). Corrected in the docs; not changed in the server, it is the stack's behaviour.

**Why.** Both ends are async-opcua 0.19. These tests cannot show a shared misreading of the standard (D-504 is for that) but they do exercise everything that is ours: the driver's use of the security settings, the trust flow, the worker's reaction to each loss, and the two bugs above were ours.

**Not done.** The server cannot be told to close a session (no API), so "the server dropped the session" is the relay holding the link until the server's own timeout expired the session. Nothing with a certificate authority, X.509 user tokens, an encrypted private key (`private_key_password_env` is not implemented), or a pinned server certificate (`server_certificate`, same). The relay tests need 127.0.0.2 as a second loopback address (Linux and Windows have it, macOS does not by default). Not a test against a real PLC or a commercial server.

**Check.** `cargo test -p opencap-driver-opcua-client --test subscriptions_secure`; `a_cut_link_gives_a_new_session_and_subscription_with_the_last_value_and_nothing_twice` fails with the old event loop (15 s stall, checked) and passes now; the catalogue schema knows `channel_lifetime_ms`.

## D-504: an independent OPC UA server as a CI peer: open62541 v1.4.22, run as a separate process

**Decision.** The OPC UA client driver's subscriptions are tested against **open62541**, a C stack that shares no code with async-opcua. `tests/scada/open62541-server/peer_server.c` is a small server built with the same pinned, commit-checked open62541 as the L1 client (`build.sh`, v1.4.22, `a9d7e2f2`, OpenSSL encryption, about 20 s cold on four cores). Its address space (namespace `urn:opencap:peer`): one scalar of every type the driver reads, three arrays, a UTF-8 string, a counter the server increments on a timer, a node with `minimumSamplingInterval` 1000 ms, 150 numbered nodes; options for the revised intervals (`--min-publish`, `--min-sample`), the per-subscription item cap and the token lifetime, and for security (`--cert`, `--key`, `--trust`, `--user`). Since opencap writes to no server, values are changed through the server's stdin (`set`, `setd`, `sets`, `seta`: the server writes the value itself, with the source timestamp of that moment). `engine/drivers/opcua_client/tests/open62541_peer.rs` (9 tests, about 8 s) starts it on a free loopback port. The binary is found at `OPENCAP_OPEN62541_SERVER` or the script's build directory; without it the tests print that they are skipped and pass, unless `OPENCAP_REQUIRE_OPCUA_PEER` is set, which `.github/workflows/opcua-peer.yml` does (the other peers' pattern: pinned action SHAs, path filters on the driver, `driver.rs`, `push.rs`, `deny.toml`, the server's sources and the workflow; the library build is cached with `actions/cache` pinned at v5.0.0). On Windows the tests skip (no build of the peer there).

**Licence (ADR-0007).** open62541 is MPL-2.0 (OpenSSL 3: Apache-2.0). It is a test-only separate process, built on the runner from a pinned tag and never linked, vendored or shipped; none of its source is in the repository, only our server program, which includes its headers. Added to `docs/architecture/oss-reuse.md`. asyncua (LGPL) was not needed. The pinned build has encryption (OpenSSL), so there is one secured case here as well.

**What it proves**, with the server's answers, not ours: every scalar type, strings (UTF-8 survives), arrays and a date arrive as initial values and as changes; five changes in order, each with a source timestamp inside the interval of its command; a timer-driven counter delivers without repeats, gaps or reordering; with the server's minimum publishing interval 400 ms and sampling 300 ms the driver goes by the revised values (its dead-subscription time is 2 x 20 x 400 ms + 3 s, and the counter arrives in steps of about three); a node that does not exist is refused as `BadNodeIdUnknown` while the others work; 150 items against a server cap of 100 per subscription: 100 pushed, 50 refused with `BadTooManyMonitoredItems` and polled, and with `max_items_per_subscription: 100` all 150 pushed; a killed and restarted process: the subscription is made again and the new server's value arrives once; keep-alives for 4 s with no change leave the tag good with no error; and a secured session (`Basic256Sha256`, SignAndEncrypt, user name and password, certificates trusted both ways) delivers values, with a wrong password refused as `BadUserAccessDenied` or `BadIdentityTokenRejected`.

**Findings.** The peer found nothing to fix in the driver's subscription handling itself: all nine passed on the first complete run once the harness was right. What it did show: **the private key async-opcua generates (`keys::ensure_keypair`, the stack's `create_certificate_and_key`) is a single line (`-----BEGIN PRIVATE KEY-----MII...-----END PRIVATE KEY-----`) that OpenSSL and so open62541 refuse to read.** A rewrap of the generated key inside `ensure_keypair` was tried and reverted: the stack then failed to read its own key. The test wraps a copy for the peer. A user who wants one key file for opencap and another product must supply their own and test that opencap reads it; this is the stack's behaviour, recorded here, not changed.

**Not done.** No deadband: the driver has no filter (D-461), so there is nothing to test. The Aes policies and Sign-only are tested against opencap's own server (D-503), not against open62541. No queue-overflow case against open62541. No test against a real PLC or a commercial server. The server program is a test fixture; its stdin protocol is not a public interface.

**Check.** `tests/scada/open62541-server/build.sh` then `OPENCAP_REQUIRE_OPCUA_PEER=1 cargo test -p opencap-driver-opcua-client --test open62541_peer`; `OPENCAP_OPEN62541_SERVER=/nonexistent` skips all nine, and with `OPENCAP_REQUIRE_OPCUA_PEER` set it fails all nine.

## D-505: PCCC and DF1 read array tags: one read of consecutive elements, cut to the frame

**Decision.** `ab_pccc` (EtherNet/IP) and `ab_df1` (serial) read a tag with `array`: `[n]` is n consecutive elements of
the data file from the address, `[rows, cols]` the same elements row by row (a PLC file has one dimension; the second is
only how the list is shaped). A PCCC data file is an array of elements by construction, and the protected typed logical
read already returns consecutive elements, so this is natural and needed no new protocol. The two drivers share the planner
and decoder (`opencap-driver-ab-pccc`), so it was done once there:

- *Plan.* An array tag is a block of its own (`PcccItem.array`), never merged with the single-value tags around it, with
  `count` = the elements. `N`, `B` (as words), `S`, `I`, `O` (slot, word), `L`, `F` and `ST` arrays; the dtypes are those
  the scalar address allows (`int16`, `uint16`, `bcd16`, floats from words, `float32` for `F`, `bcd32` for `L`, string
  for `ST`). Refused with a reason when the tags are planned: an array that starts at a bit, a timer or counter (an element
  is three words, not a value: one tag per `T4:n.ACC`), and an array that ends past element 255, the highest element an
  address can name. Bounds against the real length of the file are the PLC's (`STS 0x10` is `bad_config`, as for a single
  value); the driver does not know file lengths (the `file_check` of the EtherNet/IP driver is a switch the planner does
  not read).
- *DF1 read.* `PcccBlock::parts` cuts the block into requests of at most `request_size` bytes (232, clamped to 255 by the
  one-byte size field), `max_elements` elements, and two `ST` elements (84 bytes each), the limits single values already
  obey; the replies are put together and decoded once. A short reply ends the loop: later parts would sit at the wrong
  offsets, and the decoder reports the tag `bad_decode`.
- *EtherNet/IP read.* The libplctag handle's `elem_count` is the block's count, as it always was; libplctag splits what does
  not fit one packet.
- *Decode.* Each element goes through the scalar decode of its dtype; one that fails fails the tag (one quality). A reply
  with fewer elements than the shape is `bad_decode`.
- `FIELD_DRIVERS`, `arrays` in the catalogue and the matrix test moved together (D-472's rule).

**Why.** D-472 left them out because the planners merge by element and a count per tag did not fit; an own block per array
tag does. They are the two drivers of the family that has arrays in the vendor's tools (KEPServerEX `N7:0 [10]`).

**Not done.** Arrays of timers and counters (sub-element arrays: a stride of three words), of bits and of I/O bits;
`B3:0/0 [16]`-style bit arrays. A file length check before sending. Nothing was run against a real SLC, MicroLogix or
PLC-5: the DF1 side against the in-process fake SLC of `ab_df1/tests/driver.rs` (which is also where the 255-byte limit
is exercised), the EtherNet/IP side against libplctag's `ab_server` in SLC 500 mode (which holds only `N7`, `F8`, `B3`,
`L19` and `ST18`, ten elements each). That libplctag splits a read over the packet size for these CPUs is libplctag's
documented behaviour, not something this repository exercised: the array there is 10 elements.

**Check.** `ab_df1/tests/driver.rs` (`an_array_is_read_in_requests_that_fit_the_frame_and_put_together`,
`the_request_size_cuts_an_array_even_when_max_elements_would_not`, `two_dimensions_are_the_elements_row_by_row`,
`an_array_next_to_single_values_in_the_same_file_is_its_own_request`, the past-the-end and BCD cases,
`what_a_data_file_cannot_hold_as_an_array_is_refused_with_the_reason`), `opencap-ab-server/tests/pccc_eip.rs`
(`an_array_tag_is_read_with_its_element_count`), `opencap-drivers/tests/array_matrix.rs`, `catalogue.json`.

## D-506: BACnet/IP reads array tags on three properties; a Null element is never turned into a number

**Decision.** `bacnet_ip` reads `array: [n]` on the address of a BACnet array or list read whole (ReadProperty without
index, inside the usual ReadPropertyMultiple): `PriorityArray` (16 slots), `StateText` and `ObjectList` (dtype `string`).
These are the properties the driver already returned as lists. The tag must give exactly the length the device holds
(`bad_decode` otherwise, naming both numbers) and each element is decoded as the single value of the dtype. One
dimension only. Refused when the tags are planned: an index in the address (one element is a tag of its own), a COV tag,
any other property, `bcd16`/`bcd32`/`date` (as for a single value), `ObjectList` with a non-string dtype, two dimensions.
A tag without `array` on these properties reads as before (a list of any length), so no project changes.

*The Null.* A priority array has a Null in every slot nobody wrote, and the tag model has no missing element: `Value::List`
holds values. No number stands for a Null, so a numeric (or bool) array with a Null in it is `bad_decode` for the whole
tag, and the debug log says `priority 3 is Null (not written): ... read the array as dtype string ... or read the present
value`. As `string` a Null is the text `null`, which is what BACnet calls it and what the driver already gave a single
Null read as text; the written slots are their value as text (`40`). No placeholder number, no quality per element.

*COV.* A subscription notifies the present value and the status flags only (D-493), so an array tag is never subscribed:
its block is a polled one, `subscribed()` is false, and the worker's push status counts only the COV tags. Asking for COV
and an array on one tag is refused.

**Why.** An array property is the one BACnet case where several values are one read of one property, and the decode was
there. A numeric priority array that fails whenever a slot is empty is rarely useful; it is the honest result, and the
string form carries the information a site wants (which priority holds what).

**Not done.** Arrays of properties other than the three (a `WeeklySchedule` is a list of structures, a `LogBuffer` is
not read); two dimensions; a count that follows the device (`array` must say the length). KEPServerEX's BACnet driver
addresses give no length, so the importer refuses array types for BACnet (D-508). Only the testkit's device was used, not
a real controller; its Null encoding is the standard application tag 0.

**Check.** `bacnet_ip/src/decode.rs` (`an_array_tag_has_exactly_the_declared_elements_each_decoded_as_one_value`),
`tests/sim.rs` (`an_array_tag_reads_a_whole_bacnet_array_with_its_declared_length`,
`what_a_bacnet_property_cannot_hold_as_an_array_is_refused_with_the_reason`), `tests/push.rs`
(`an_array_tag_stays_polled_next_to_a_cov_tag`), `array_matrix.rs`.

## D-507: DNP3, IEC 104 and SNMP stay single-value drivers, and the refusal says what to do instead

**Decision.** Read each driver; none has a natural array. The tag model is unchanged for them and the refusal was made
explicit: the load error for `array` on these drivers (and on any single-value driver) now reads `the snmp driver reads
single values only: <advice> (drivers that read arrays: ...)`, with `config::arrays::single_value_advice` giving the
advice per driver:

| driver | why not | what to do |
|---|---|---|
| DNP3 | a point is addressed by its group and index and arrives in a class poll; the protocol has no array of points, and a range read is how the master asks for points the tags name anyway. Octet strings are strings. | one tag per point; no extra request |
| IEC 104 | a point is one information object with its own address, delivered by interrogation or spontaneously | one tag per information object address |
| SNMP | a value is one OID; a table is columns of different types, a row is several OIDs. An OCTET STRING is already a string | one tag per OID (column OID plus row); the planner puts them in one GET |

`array_matrix.rs` now also requires the refusal to carry the advice; the catalogue says `arrays: false` for the three;
`docs/drivers/<driver>/index.md` says why. I found no natural case: DNP3 and IEC 104 read the whole image of the
outstation or station per poll, so one tag per point is no more expensive than an array would be, and SNMP's GETBULK walk
returns rows, which would need a table model of its own.

**Not done.** SNMP table walks as a tag (a column as a list of rows), DNP3 octet string objects as byte arrays,
`GETBULK`. They need a design of their own, not an `array` field.

**Check.** `opencap-drivers/tests/array_matrix.rs`, `opencap-core/src/config/arrays.rs` tests,
`tests/ui/tag_types_arrays.js` (the catalogue says false for the three; the API refuses an array on an SNMP device with the
reason), `tests/conformance/config/invalid/devices_array_on_a_single_value_driver.json`.

## D-508: the KEPServerEX importers read array data types and take the size from the address

**Decision.** The JSON importer (`kep_import.rs`) and the tag CSV (`kep_csv.rs`) map KEPServerEX's array data types to the
element type with `array: [n]` or `[rows, cols]`, through `config/kep_arrays.rs`:

- *Codes and names.* `servermain.TAG_DATA_TYPE` 20 to 34 are String Array ... QWord Array, the scalar code plus 20
  (`ARRAY_TYPES`), and the CSV writes and reads the names (`Word Array`, case and spacing ignored). **Source of the
  numbers:** the repository had no table of array codes (the importer stopped at 14, D-470) and no export containing one.
  The values are from KEPServerEX's documentation of the data type enumeration as I remember it; this session could not
  fetch it, and **it was not checked against a real export**. The import report says so once per device that has
  array tags, and `ARRAY_TYPES` is the one place to correct a number. A wrong code would give a wrong element type, which is
  why the line is there; an unknown code is still "unsupported KEPServer data type".
- *The size is in the address* (not the data type), in a syntax per driver family (`split_array_address`): brackets after
  the address for Modbus, S7, MELSEC, FINS, PCCC and DF1 (`400001 [10]`, `N7:0[2][5]`, `D0 [2,3]`); brackets after a space
  for ControlLogix, ADS and OPC UA (`Tag[0] [2,3]`: the first bracket is an element of the address, the size follows the
  space). The dimensions are cut off the address and put in `array`; two dimensions are `[rows, cols]` in `[r][c]` or
  `[r,c]` form. The CSV writes them back the same way (`Word Array`, `400001 [10]`), so `tags export` and `tags import`
  round-trip.
- *Refusals, per tag, never as a scalar.* The tag is skipped and the report (or the CSV row error) says why: no size in the
  address (with an example for the driver), a size of 0 or not a number, more than two dimensions, more than 10 000
  elements, a driver that reads single values only (SNMP, DNP3, IEC 104: the advice of D-507), and BACnet (a bracket is an
  element index and an array's length is in no address). Only drivers that read arrays (`driver_reads_arrays`, the table the
  catalogue is tested against) get array tags. An element type the driver does not read behaves as a single value does
  (D-470): Char/Byte widen, BCD/LBCD/Date are imported disabled.
- *Unchanged.* A scalar type with a bracket in the address keeps the address as before (the Modbus family reads the
  suffix itself). The same-address report labels an array type `uint16[]`. Merging a second import treats `array` as an
  ordinary tag field (per field, three way).

**Why.** D-471 and D-472 left the importers refusing arrays because the size lives in the address syntax, which differs per
driver. A site that moves from KEPServerEX has array tags, and an array tag skipped with a reason is something it can act
on.

**Not done.** The codes were not verified (above). The address forms are from the driver families' documentation as far as
I know them and from the examples in the brief (`400001 [10]`, `N7:0 [10]`, `Tag[0] [2,3]`, `DB1.DBW0 [5]`), not from an
export; the older comma form (`N7:0, 10`) and a KEPServerEX Logix array written without a space are not read (the latter
reports "no dimension", which is the safe answer). Element types the planner of a driver refuses for an array (a string
array on a Modbus register) are found by `check`, not by the import, which has no planner. Boolean arrays are imported
as asked and left to the driver. Array tags of BACnet need the length by hand.

**Check.** `config/kep_arrays.rs` tests (codes, the syntax of each family, the refusals, the CSV address), `tests/kep_arrays.rs`
(all 15 codes through the JSON importer, each driver family, the refusals and their reasons, the project loads and
`tag_dims` agrees, the CSV both ways, a merge of a second import with a changed size and a conflict), `tests/kep_csv.rs`.

## D-509: independent evidence for the two-dimensional Logix array order, the Logix `date` and the ADS date and time types

**Decision.** D-470 to D-472 rested on the specifications alone. Where another implementation exists it now runs in a test, and
where it does not, this entry says so. Added 2026-12-10, no change to any driver: no disagreement was found.
(1) ADS, `drivers/ads/tests/dates.rs` (npm `ads-client` 2.2.0, MIT, pinned with a lock file in `tests/peer_node/`; pyads 3.6.0, MIT):
ads-client encodes and decodes `DT`, `DATE_AND_TIME` and `DATE` as an unsigned 32-bit count of seconds since 1970-01-01, `TIME` and `TOD`
as an unsigned 32-bit count of milliseconds and `LTIME` as an unsigned 64-bit count of nanoseconds, and returns the first three as
dates and the others as numbers. The test feeds the same bytes to ads-client and to the driver's decoder (0, the leap day 2000-02-29,
2038-01-19, 2^32-1 and others) and requires the same instant, and the same sizes and results for the numbers. pyads gives the
widths, byte order and signedness of the same types (`peer_types.py`), and `peer.rs` reads `DT`, `TOD` and `TIME` variables
that a pyads server holds, encoded by pyads.
(2) Logix element addressing, `ab_logix/tests/peer.rs` with `peer_pycomm3.py` (pycomm3 1.2.14, MIT): the request path the driver
builds for `Grid[1,2]`, `Grid[0,0,0]`, `Grid[255,256]`, `Grid[65535,0]`, `Program:Main.Grid[1,2]` and `Stations[3].Grid[1,2]` is
byte for byte the one pycomm3 builds, one member segment per index. A LINT of microseconds since 1970 UTC is what pycomm3
shows as the controller's wall-clock time (`get_plc_time`): the test decodes the same microsecond values both ways (0, 1, 999, the
leap day, 2038, 2106 and the last microsecond of 9999) and requires the same instant, the driver truncating to milliseconds.
(3) Logix order, `opencap-ab-server/tests/logix_arrays.rs`: libplctag's `ab_server` serves `DINT[3,4]` and `DINT[2,3,4]`, a
libplctag client seeds each element, and the driver reads `Grid`, `Grid[1,2]`, sub-ranges and a three-dimensional element and must
get the seeded values at the places the last-index-fastest rule gives (`cip.c`, `calculate_request_start_and_end_offsets`:
`indexes[0]*dim1 + indexes[1]`). A small relay in the test answers List Identity and the tag-list upload, which `ab_server` does
not implement, and passes the rest through in whole frames. `LogixSim` in the testkit now holds multi-dimensional tags
(`add_grid`) and reads them by the same rule, with a test in `ab_logix/tests/arrays.rs`.
CI: `.github/workflows/ads-peer.yml` (extended) and `.github/workflows/logix-peer.yml` (new; the `ab_server` test runs with the
normal suite), mandatory under `OPENCAP_REQUIRE_ADS_PEER` and `OPENCAP_REQUIRE_LOGIX_PEER`, skipped when the tools are absent
(also on Windows). Licences in `docs/architecture/oss-reuse.md` (pycomm3, ads-client; cpppo evaluated and not used: GPL-3 or
proprietary, and its element resolver takes only the first index of a path, so it cannot serve a multi-dimensional array).

**Why.** The order of a 2-D array and the epoch of a date are mistakes that give plausible numbers and no error. Two readers
written without sight of this code agreeing on the bytes is better than the driver agreeing with a simulator written by the
same hand.

**Not done.** What this does not prove. `ab_server` and the libplctag client are by one author, so test (3) is not independent of
libplctag's reading of the order; it is independent of this code, and only of that. Neither `ab_server` nor pycomm3 is a
Rockwell controller: the order on a real ControlLogix and the epoch of a real wall clock are still unread (see field-check). The
`ab_logix` driver is its own CIP client and does not use libplctag; only `ab_pccc_eip` does. pycomm3 treats a multi-dimensional
array as flat and so says nothing about order; it only proves the path bytes. pycomm3 writes a 32-bit index segment as `0x2B`
and libplctag and this driver as `0x2A`; that case was left out of the comparison and nobody has checked which one a controller
takes (indexes above 65535 are rare). The driver does not compare a configured shape with the dimensions the controller reports:
a `[4,3]` tag on a `[3,4]` array reads the same twelve elements in the same order, relabelled. No independent implementation
exists for the 64-bit `LDT`, `LDATE_AND_TIME`, `LDATE`, `LTOD` (ads-client, pyads and ads-rs have none): those are
nanoseconds since 1970 by the Beckhoff documentation and the tests only check the arithmetic. Not settled either: whether a
real TwinCAT `DT` holds UTC or local time (ads-client treats it as an instant, the driver adds `device_timezone` if set), that
`DATE` is seconds and not days, pyads reading `TOD` as signed (no difference below 86,400,000), and a negative LINT (the driver
accepts it; pycomm3 reads unsigned). Vendor documents that bear on this, cited from memory and **not re-read in this session**:
Rockwell 1756-PM020 (Logix 5000 Controllers Data Access: arrays), 1756-RM003 (GSV/SSV `WallClockTime` as microseconds since 1970
UTC, `LocalDateTime` separate), ODVA CIP Volume 1 (logical segment formats); Beckhoff Infosys (`DT`, `DATE_AND_TIME`, `TIME`,
`TOD`, `LTIME`, `LDT`, `LTOD`). Nothing was run against a real device.

**Check.** `ads/tests/dates.rs`, `ads/tests/peer.rs` (`date_and_time_values_written_by_pyads_are_read_as_pyads_wrote_them`),
`ab_logix/tests/peer.rs`, `ab_logix/tests/arrays.rs`, `opencap-ab-server/tests/logix_arrays.rs`. Mandatory with the two
`OPENCAP_REQUIRE_*_PEER` variables in the peer workflows. On site: `docs/commissioning/field-check.md`, "Array order and date
types".

## D-510: field-check can describe a two-dimensional tag, and ships recipes for the order and the dates

**Decision.** The `--expect` file for `field-check` accepts nested arrays (`[[0,0,0,0],[0,0,99,0],[7,0,0,0]]`; `parse_list` keeps
bracketed groups, an unbalanced bracket is not comparable), so a grid is compared row by row with its shape. Example files under
`docs/commissioning/examples/`: `logix-2d-array-order`, `logix-date`, `ads-date-and-time` (each as `.tags.json` and `.csv`). The
test `opencap-engine/tests/field_check_recipes.rs` runs the real `field-check --expect` with them against the simulators and
requires a pass for the right order and epoch and a fail (exit 1) for a swapped order and a shifted epoch.

**Why.** Only a person at a real controller can settle D-509's open points, and they need a ready command and a verdict that
turns on exactly the point in question (a 99 at row 1 column 2 and a 7 at row 2 column 0, which a swapped order cannot reproduce).

**Not done.** The recipes were run against simulators only, not on a controller. The expected values must be entered in the
controller by the engineer; opencap does not write, and no write path was added.

**Check.** `fieldcheck/expect.rs` tests (`booleans_strings_arrays_and_values_that_cannot_be_compared`), `field_check_recipes.rs`.

## D-511: a tag group has an `enabled` switch, folded into its tags when the project loads

**Decision.** `TagGroup` gets `enabled` (default `true`, written only when `false`). `finalize_project` folds the groups into the
runtime tags (`config/groups.rs`: `fold_device`, `fold_channels`): a tag under a disabled group gets `enabled = false` in the loaded
model, and everything downstream is the code that already handles a tag with its own `enabled: false`: the planner and
`rate_groups`, the subscribe request of a push driver (the tag is not in it), the tag store, OPC UA and MQTT, streams, the logger,
alarms, derived-tag and `check` validation. No second semantics exists. The files on disk are never written from the folded view;
the group objects stay on the device and the tag's own `enabled` is untouched. The project is cloned only when a device has group
objects. The group routes take `enabled` on create and PATCH; reads have `enabled` and `effective_enabled`; `check` prints
`groups: N tag group(s) disabled, M tag(s) not read` and the JSON has `groups_disabled`, `tags_in_disabled_groups` (only when non-zero).
Schema (`project`, `devices`), `api/openapi.json`, the web UI (a checkbox in Properties; the tree dims the group and its tags and says
"disabled" or "disabled by <group>") and the docs carry it.

**Why.** The brief asked that a group's switch behave exactly as if each tag under it were disabled. Folding at load is the only place
that is certain to cover every consumer, including those added later, and it needs no second check in each of them.

**Found while doing it.** (1) A derived tag whose input is in a disabled group is refused ("is not a tag of the project"), at load and
on a write, like an input that is a disabled tag. So the API refuses to disable a group that a derived tag reads, and the test and
the UI show that reason. (2) A write grant on a tag of a disabled group is refused at load for the same reason as on a disabled tag
(`validate_groups`). (3) The KEPServerEX export has no enabled flag on a tag group (only name, description and the auto-generated
mark), so the importer maps nothing and the merge treats `enabled` as any other leaf of the group object. (4) Push-path drivers: the
subscription is built from the folded tags, so a disabled group is not subscribed; `push.rs` and the OPC UA client simulator tests
check that nothing is requested and nothing is in the plan.

**Not done.** No per-group switch in `devices.json` v1 beyond what shares the model. No "enabled by default for new tags in the
group". Real PLC behaviour was not exercised; the tests use the fake driver and simulators.

**Check.** `config::groups` unit tests; `opencap-core/tests/group_effect.rs` (inheritance at every level, a nested override, derived,
alarms, grants); `tests/push.rs` (`a_disabled_group_puts_nothing_on_the_wire_and_nothing_in_a_subscription`); `drivers/opcua_client/tests/subscriptions.rs`
(`a_disabled_group_is_not_subscribed_and_a_group_rate_reaches_the_plan`); `opencap-api/tests/tag_groups.rs`; `check.rs` test;
`schema_drift`, `openapi_drift`, conformance fixtures; `tests/ui/tag_groups.js`.

## D-512: a tag group has a `scan_ms`; a tag takes its own, else the nearest group's, else the device's

**Decision.** `TagGroup.scan_ms` (`Option<i64>`, same name and unit as a tag's, 0 or absent is "not set", negative refused at load and
on a write, skipped in the file when unset). The fold gives a tag whose `scan_ms` is unset the non-zero `scan_ms` of the nearest group
above it. Precedence, as the docs say it: **a tag takes its own scan rate if set, else the nearest group above it that sets one, else the
device's `scan_ms`; the device's `min_scan_ms` still applies.** The result goes through the existing mechanism: `effective_rate_ms`,
scan classes (`rate_groups`) and, for a push driver, the sampling or publishing interval of the subscription (a rate per group of tags).
Reads give `scan_ms` and `effective_scan_ms`; the tag table shows the rate in effect and its source, `check` counts the groups that set
a rate (`groups_with_scan_rate`).

**Why.** Same reason as D-511, and the existing bounds of a tag's rate stay the only ones, so a group cannot ask for what a tag cannot.

**Not done.** The `Tag` read schema does not carry an effective rate; the UI computes it from the device's groups. A group rate has no
"faster than the device" or "slower than" rule beyond `min_scan_ms`. Poll-period tests (`push.rs`, the OPC UA client plan) use generous
tolerances and a fake driver; no field measurement was made.

**Check.** `group_effect.rs`, `push.rs` (`a_group_rate_is_the_rate_of_a_subscription_and_of_a_polled_block`), the OPC UA client test above,
`opencap-api/tests/tag_groups.rs` (`a_group_has_a_switch_and_a_scan_rate_with_the_bounds_of_a_tags`), `tests/ui/tag_groups.js`.

## D-513: a single tag's rename and delete are reference-aware, through the code the group routes use

**Decision.** The scan and the rewrite that `group_edit.rs` had for a group move to `config/references.rs` (`Subject::{Group, Tag, Tags}`,
`follow_rename`, `delete_blockers`, `interlock_readers`, `ConfigWriter::run_project`), and a group change, a single tag `PATCH` that renames,
`DELETE` of one tag and `DELETE` of several (`delete_tags`) all use it. **Rename:** alarm `tag`, derived input, wide log group column and a stream
or log `select` entry that is the tag's path are rewritten in the same audited write and listed (`references_updated`, a new optional
top-level field of the write answer; `data` stays the tag, so a client that ignores it is unaffected, and the audit gets a second
change `{"path":"references"}`). A `select` pattern is not rewritten; a warning says when the new name enters or leaves a match set.
A tag with a write grant, or one an interlock of another grant reads, is refused (409, `detail` list): no route changes a grant.
**Delete:** refused (409, list) while an alarm, derived input, log column, exact `select` entry or interlock names the tag; patterns do
not refuse; the tag's own grant goes with it and the answer says so. There is **no `force`**, as the group delete has none. A tag nobody
refers to behaves as before. UI: **Rename tag…** in a tag's menu reuses the group dialog (`#ws-gdlg`, mode `trename`) and its strings;
the delete dialog lists the 409 `detail` (`#ws-wr-errors`).

**Why.** Deleting a tag that an alarm names leaves the alarm dangling; the import already refuses that (`Protect`), the single-tag routes
were the gap. For a rename a pattern change is a notice, not a refusal, as the brief asked, whereas the group rename refuses when a stream
would lose or gain an excluded tag (D-482): the group rename is the operation that renames many tags at once and has to be conservative.

**Not done.** The rename dialog cannot show what will follow before it is pressed: there is no dry-run route, so the list comes with the
answer (and the note under the field says what can follow and what refuses). No `force`. Script and template text is not rewritten.
`PATCH /tags` (bulk) cannot rename, so it needs no check.

**Check.** `opencap-core/tests/tag_references.rs`, `references.rs` unit tests, `opencap-api/tests/tag_groups.rs`
(`a_tag_rename_takes_what_names_it_along_and_says_what_a_pattern_does`, `a_tag_that_something_names_is_not_deleted_and_the_refusal_lists_it`),
`openapi_drift`, `tests/ui/tag_groups.js` (English and pseudo language).

## D-514: which bulk paths check references, and which still do not

**Findings.** `import_merge` already keeps, and reports as `removed_by_import`, any tag the export dropped that something references
(`Protect`); it needs no new check. CSV tag import and `tags:generate` with `replace` never rename or drop a tag. `PATCH /tags` cannot
rename. These are recorded, not changed.

**Not done.** *(Closed by D-515: refused, no cascade.)* **Device `PUT`, device delete and channel delete could still drop tags without a reference check**: a `PUT` that omits a
tag, or a delete of a device or channel, can leave an alarm, derived input, log column or stream selection pointing at a tag that is
gone. The write itself is not refused with a list. Closing it
means deciding what a device or channel delete does to the alarms, derived tags and streams that name its tags (refuse, as for a tag, or
cascade), which was not asked for here. The lead should decide.

**Check.** None for the open items; the findings above rest on reading `import_merge`, the CSV path and `tags:generate`.

## D-515: a device or channel delete, and a device replacement, refuse to drop a tag something names (D-514 closed)

**Decision.** The lead decided D-514's open question: **refuse, do not cascade, no `force`.** `DELETE /api/v1/devices/{id}`,
`DELETE /api/v1/channels/{channel}` and `PUT` and `PATCH /api/v1/devices/{id}` now run through `ConfigWriter::run_project` (as the
single tag's routes do) and ask `references::drop_check`, which feeds `Subject::Tags` per device into the code D-513 uses
(`named_by`, `interlock_readers`; there is no second scan). A write that would drop a tag that an alarm `tag`, a derived tag input,
a column of a wide log group or an exact (not wildcard, not `group:`, not `device:`) `select` entry of a stream or log group names
is **409** with `detail` as a list of `{loc, msg, type: "reference"}`, the wording and shape of D-513, and nothing written: the
project file and the audit log are unchanged. Per route:

- **Device delete:** every tag of the device is dropped. **Channel delete:** every tag of every device in it, the list in device
  order. **`PUT`:** the tags of the old device that the new body leaves out; tags it keeps are no reason, whatever else changes.
  A `PATCH` is merge-patched first, so one that replaces `tags` with a shorter list is the same case (the web UI's device editor
  patches without `tags`, so it never meets this). A replacement that renames a tag is a drop of the old name.
- **Interlocks.** When the device stays (`PUT`/`PATCH`), the interlock of a write grant on a tag that stays and reads an omitted
  tag refuses too (`type: "write_grant"`), as for a single tag. When the whole device goes, its tags' interlocks go with it and
  are no reason.
- **References from inside the dropped set.** `delete_tags` already treats tags deleted together that read each other (a grant's
  interlock on one reading the other) as no reason, because the reader goes too; the same is done here. What lives *outside*
  the device and names its tags is not "inside": a derived tag (it is a project-level list, its output path is not a tag of the
  device), an alarm or a stream that names two tags of the deleted device refuses for each of them, exactly as `delete_tags` of
  those two tags does (a test checks both give the same list).
- **What goes with the tags.** A tag's own `write` grant and a device's `writes` block go with the device or the omitted tag, and
  the answer's warnings count them (`N write grant(s) went with the deleted tags`, as the tag delete says). A stream's template
  or script that mentions a dropped tag's name is a warning, once per stream, nothing rewritten. `select` patterns, `group:` and
  `device:` entries do not refuse and, as for a tag delete, get no warning when they now match nothing.
- **Does anything change the id the tag paths are built from?** No. A tag path is `Channel/Device/Tag`. `update_device` answers
  409 ("renaming a device or moving it to another channel is not implemented yet") for a changed `name` or `channel` and for a
  body whose `id` differs, in `PUT` and in `PATCH`; `update_channel` answers 409 for a changed `name` and takes only `enabled`
  otherwise. So no device or channel write moves a tag path without deleting it, and nothing needed a rename-with-rewrite. If
  rename is ever offered, it must go through `follow_rename` for every tag (the same refusal for grants), and `drop_check` stays
  as it is. Renaming a device with referenced tags is therefore not offered at all today.
- **Other routes.** `import_merge` (project import and its staged apply) keeps a device's referenced tags and reports them as
  `removed_by_import` (D-514), and needs nothing; CSV tag import and `tags:generate` never drop a tag; `PATCH /tags` cannot rename;
  group delete and tag delete are D-482 and D-513. The remaining writers of `channels` are the create routes (add only) and
  `update_channel` (`enabled` only). There is no project-level replace and no bulk device or channel delete route; the `.bak` file
  and the audit entry hold the old device for a person to put back by hand.

A device or channel that nothing names deletes exactly as before (same answer, same audit entry `device.delete` or
`channel.delete`, same `files`). The successful answer keeps its shape. The only difference an unreferenced delete shows is the
grants warning above, where there are grants.

**Why.** D-514 found that a tag delete refused what a device delete did silently, so a user who wanted to delete a tag that an
alarm names could do it by deleting and re-creating the device. The lead chose refusal for the reason D-482 and D-513 give: a
reference is never left dangling and nothing is deleted on a guess about what the person meant for an alarm or a stream to do
without its tag. A cascade would also delete a thing the person may not have looked at.

**Not done.** No `force`, no `cascade=true`, no dry run (the refusal list is the preview, as for a tag). No rename of a device or
a channel. A literal `group:Ch/Dev/Pump` or `device:Ch/Dev` entry naming a group or device that is deleted is treated as a pattern:
it does not refuse and the answer does not warn that it now selects nothing (a tag delete gives no such warning either; a group
delete does refuse a literal `group:` entry, D-482, because there the group is the thing deleted). The scan is on the project's JSON
and does not read script files on disk. Interlocks are read within the device only, as the model has them.

**Check.** `opencap-core/tests/bulk_references.rs` (10 tests: device delete refused by alarm, derived input, log column, exact
select entry, each kind alone, patterns not counting; channel delete over two devices and two channels; `PUT` omitting a named
tag refused, `PATCH` with a shorter list, a kept tag accepted, a replacement that renames a tag; the interlock of a staying tag
and tags that read each other going together, the grants counted; a derived tag outside the device gives the same list as
`delete_tags`; a shape-text warning once; the id cannot change by any device or channel write; the project file and the audit log
byte-equal after every refusal; unreferenced delete and an audit entry); `opencap-api/tests/tag_groups.rs`
(`a_device_or_channel_that_something_names_is_not_deleted_and_a_put_cannot_drop_a_named_tag`, over HTTP with `If-Match`);
`openapi_drift`; `tests/ui/tag_groups.js` (the device and channel delete dialogs list the refusal in `#ws-wr-errors`, English and
pseudo language, and a device nothing names is deleted).

## D-516: the three narrow changes to what a driver may send stay (lead's decision)

**Decision.** The lead reviewed the three narrow changes to what a driver may put on the wire and **keeps all of them**:

- **BACnet/IP:** the SimpleACK of a ConfirmedCOVNotification, and no other SimpleACK (D-494, ADR-0016);
- **ADS:** AddDeviceNotification (command 6, on-change mode only) and DeleteDeviceNotification (command 7), so that the allowed
  command ids are exactly 1, 2, 4, 6 and 7 (D-497, D-498, ADR-0020 as amended);
- **SNMP:** the Response to an authenticated InformRequest, and no other datagram that is not a read (D-500, D-501, ADR-0019 as
  amended).

**Why.** None of them can change a value in a device. Each is either the set-up of a subscription (a handle in the ADS router, a
COV subscription) or the acknowledgement a protocol requires of a receiver (RFC 3416 section 4.2.7 for an inform; a BACnet device
retries a confirmed notification until it is acknowledged). Each is limited at the driver's own guard (BACnet `check_read_only`,
ADS `codec::Request` with five variants and `command_id`, SNMP `trap.rs` as the only file that may name an inform and send one
datagram of one PDU type), and each has a test that **fails if anything else is sent** (`opencap-bacnet` `guard::tests`,
`drivers/ads/tests/read_only.rs`, `drivers/snmp/tests/read_only.rs`, and the simulators' counters of what arrived).

**What does not change.** opencap does not write to a PLC. The `Driver` trait has no write method and none is added. The `writes`
feature (D-420, RFC 0002) is untouched and is still the only path that can send a write, from the grant the node's file holds.
ADR-0008's rule is unchanged. A fourth exception would be a new decision with its own test change, as D-494, D-498 and D-501 were.

**Not done.** No code was changed by this entry, nor were the drivers' guards or tests. The two ADRs that say "owner to confirm at
merge" are left as they are: that line is about the choice of the `snmp2` crate and the codec, not about these amendments.

**Check.** The tests named above; this entry records the lead's decision on the wording of D-494, D-497, D-498 and D-501 and
ADR-0016, ADR-0019 and ADR-0020, none of which was left marked as pending (checked by reading them).

### D-522 OPC UA server: an independent client in CI (open62541), Milo still open
Status: built from the lead's task; owner to confirm at merge.

- **What:** `north/opcua/tests/open62541_client.rs` starts the server on a loopback port and runs the existing open62541 scenario client
  (`tests/scada/open62541-client/`, v1.4.22, MPL-2.0, a separate process, never linked) through its `browse`, `read`, `subscribe` and
  `write` scenarios: every channel, device, group and tag is browsable; values, the description and the read-only access levels are as
  served; a subscription sees the first value and a later change on both items; a write to a scaled and to a raw tag answers
  `BadNotWritable` and leaves the value alone; an unknown node answers `BadNodeIdUnknown`. `.github/workflows/opcua-clients.yml` builds
  the client on the runner and sets `OPENCAP_REQUIRE_OPCUA_PEER`, so the test fails (not skips) there when the client is missing.
- **Not done:** Eclipse Milo (`tests/scada/milo-client`) is not run: it needs Maven and a Java 17 set-up and a Rust driver for its report,
  and open62541 already covers a stack that shares no code with async-opcua. asyncua stays out (D-156). A secure-channel run
  (Basic256Sha256 with a user) is left to the existing async-opcua client tests.
- **Check:** the test could not be run on the machine that wrote it (no cmake, no network to fetch it): it compiled and skipped. The
  first run is the CI job; read its result before relying on it.

### D-523 OPC UA Alarms and Conditions: not built, what the stack has and what a build needs
Status: finding recorded by the lead's task; nothing built, owner to decide.

- **Finding (async-opcua 0.19, read in the sources):** the generated namespace has the event types (`ConditionType`,
  `AcknowledgeableConditionType`, `AlarmConditionType` and the limit alarm types as `Event` structs) and the server can deliver an event
  to event monitored items on a notifier node (`SubscriptionCache::notify_events`). It has **no** condition instance: no node that holds
  the condition's state, no `ConditionRefresh`/`ConditionRefresh2` (nothing in the server crate mentions them), no `Acknowledge`,
  `Confirm`, `AddComment`, `Enable` or `Disable` method (`NodeManager::call` answers `BadServiceUnsupported` by default; we would write
  every method and its argument checks), no retained-condition list, and no `AuditConditionAcknowledgeEvent`.
- **Why not a slice now:** the cheap slice is events only (an `AlarmConditionType` event on each state change, no instances). A client
  that connects after an alarm went active would see nothing until the next change, because the state it needs comes from
  `ConditionRefresh`, which every A&C client (Ignition, UaExpert, KEPServerEX's own clients) calls on subscribing. Events without a
  refresh show alarms that cannot be recovered after a reconnect, which is worse than none, and the repository has no A&C client to
  test it with (Milo is not run, D-522). Acknowledge would also be a write-like path (ADR-0008, RFC 0002), so it needs a decision of its
  own.
- **What a build needs (the smallest honest one):** (1) a retained-condition table kept by the OPC UA plugin from the `north/alarms`
  state stream (active, acknowledged, severity, message, time, one `ConditionId` per alarm); (2) `ConditionRefresh` and
  `ConditionRefresh2` on the `ConditionType` node that replay the table as `RefreshStartEvent`, the retained events and
  `RefreshEndEvent`; (3) live `AlarmConditionType` events on change to monitors of the Server object and the device node (event
  notifier bits set); (4) tests with an event-monitoring client and a second stack. Read-only: no `Acknowledge`, so
  `AcknowledgedState` is shown and `Acknowledge` answers `BadNotImplemented`. Acknowledge through OPC UA would be RFC 0002 phase 2.
- **Not done:** all of it. `gaps.md` and the ROADMAP row keep the item open, with this entry as the reason.

### D-128 Advisories RUSTSEC-2026-0346 and RUSTSEC-2026-0349 (rustls 0.21 via tiberius) are ignored, owner decision
Status: accepted by the owner (instruction in the PR #431 session, 2026-12-13: ignore for now, merge, record the notes).

- **Finding:** tiberius 0.12.3 (latest) pins rustls 0.21.12. `cargo deny check advisories` reports RUSTSEC-2026-0346 (`Debug` of
  TLS client session values prints secrets) and RUSTSEC-2026-0349 (an unauthenticated ServerHello can downgrade later connections
  to classical key exchange).
- **Exposure:** only the opt-in SQL Server stream sink (`sink.type: sql` on a `sqlserver` connection). The code never formats
  session values; the downgrade affects key-exchange strength for later connections, not authentication.
- **Decision:** both are ignored in `engine/deny.toml` with a removal condition (tiberius on rustls >= 0.23). Review again when
  tiberius releases. Alternatives not taken: dropping the sink for the data logger's ODBC destination; forking tiberius.
- **Related, still open:** the MySQL sink has no TLS (`tls: true` is refused) because mysql_async's `rustls-tls` bundles
  `webpki-roots` (CDLA-Permissive-2.0, not in the licence allow list). Allowing that licence is a separate owner decision.

### D-517 Modbus TCP server (north): a read-only register map, off by default
Status: built by the lead's instruction ("do them all"); owner to confirm at merge.

- **What:** `modbus_server:` in `node.yaml` serves tags as a Modbus TCP slave (`engine/north/modbus`, docs/northbound/modbus-server.md).
  Reads 01 to 04 come from the tag store at the time of the request; every other function code is exception 01.
- **Why a map in `node.yaml`:** the project is portable between sites, a register map is a property of one SCADA integration.
  Entries name tags as `<channel>.<device>.<tag>` like the OPC UA address space, so one name works in both.
- **Read-only (ADR-0008):** the crate has no write path and a test (`tests/no_write_path.rs`) fails if it depends on a driver
  crate, the serial crate, the FFI crate or the `writes` feature. `modbus_server` stays in `WRITE_INTERFACES` of the grants for
  the future; no setting enables a write today.
- **Safe by default:** off; loopback bind unless `allow_remote: true` (Modbus has no authentication); optional `allowed_clients`;
  `max_connections` and `idle_timeout_s` bound the resources; a standby node does not serve (RFC 0003).
- **Choices:** a value that is not good is exception 04 (or zeros by `on_bad_quality: zero`), never a stale number; an
  unmapped address is exception 02 unless `fill_gaps`; a unit id not in `unit_ids` is 0B (gateway target failed); a float is
  rounded for an integer type and a value outside the type's range is not served; a map entry whose tag is gone is skipped and
  logged, so a renamed device does not take the rest off the air.
- **Not done:** a status API and system tags; strings, arrays and bit-of-register; a field check with a commercial client;
  `allowed_clients` accepts addresses, not networks.
- **Check:** `north/modbus` unit and integration tests (an independent `tokio-modbus` client, raw frames, limits, allow-list,
  stop), the config tests and fixtures, and a manual run of the engine with the demo project.

### D-518 OPC UA server: X.509 user tokens
Status: built by the lead's instruction ("do them all"); owner to confirm at merge. Replaces the "accepted and logged as unsupported" line of D-399.

- **What:** with `x509_users: true` every `.der`, `.pem` or `.crt` file in `<pki_dir>/users/` is a user (its file name is the user name);
  the stack's own authenticator compares the thumbprint of the certificate the client signed its login with. The user token policy is
  offered on the endpoints that sign (Sign, SignAndEncrypt) only. The wrapper that counts and logs a refused login already covered it.
- **Not done:** the certificate is not checked against a CA or a validity period beyond what the stack does for the secure channel;
  a user's rights are those of every user (read); users are read when the server starts (a reload restarts the server when its
  config changes, not when a file appears in `users/`).
- **Check:** `north/opcua/tests/security.rs::x509_users_log_in_with_a_certificate_listed_in_users_and_nobody_else_does`.

### D-519 Generic EtherNet/IP driver `enip`: native codec, addresses, planner
Status: built by the lead's instruction (ROADMAP row "EtherNet/IP generic"); owner to confirm at merge. ADR-0022.

- **What:** driver `enip` (`engine/drivers/enip`) reads assembly instances and CIP attributes of non-Logix EtherNet/IP devices
  (drives, I/O blocks) over TCP 44818, read-only. Tags: `asm:<instance>` (class 0x04, attribute 3), `attr:<class>/<instance>/<attribute>`
  (Get_Attribute_Single) or `all:<class>/<instance>` (Get_Attributes_All), then `+<byte offset>`, `.<bit>` (bool) and `:short|:string|:ascii`
  (string). Instance 0 (the class) is allowed for `attr:`, not for `asm:`.
- **Why native, not libplctag:** libplctag's API is tag based (a PLC family and a symbolic or data table name); it cannot ask for an
  arbitrary class, instance and attribute, and its raw tag would leave the codec to us on top of a write-capable C stack. A
  dependency on `ab_logix`'s `cip.rs` would put the Logix write vocabulary in this driver's build, so the framing was read, not
  reused. About 700 lines with unit tests.
- **Planner:** one request per object. Every tag of one assembly or attribute is a slice of one reply, whatever its offset; the
  `asm:100` and `attr:4/100/3` spellings are one object. Different objects are different requests, in class, instance order.
  Refused at planning with a reason: a bit on a non-bool, a text form on a non-string, `bcd16`, `bcd32`, `date` (read the number
  as `uint16` or `uint32`), an array (one tag per element), a tag that reaches past `params.max_reply_bytes` (default 4096),
  an address that is a write.
- **Qualities:** CIP statuses 0x04, 0x05, 0x08, 0x0F, 0x14, 0x16, 0x20, 0x26 are `bad_config`; other statuses `bad_comm`; data shorter than the
  tag, a NaN or an infinity, a string length past the data are `bad_decode`; a status 0x06 (partial transfer) is read as the data it
  carries. No answer within `timeout_ms` closes the connection.
- **Identity** is Get_Attributes_All of class 0x01 instance 1 (vendor id, model, firmware, device type, product code, serial,
  status); no browse (a device describes its objects in an EDS file, not on the wire); no KEPServerEX import (KEPServerEX has no generic
  EtherNet/IP device); no UI beyond the driver list, the default port and the address help.
- **Tests first:** `tests/address.rs` and `tests/plan.rs` were written before the parser and the planner.

### D-520 `enip` is read-only: two CIP services, no connection
Status: built by the lead's instruction; owner to confirm at merge.

- **What:** `codec::Request` has four variants: RegisterSession (0x65), UnregisterSession (0x66) and, inside SendRRData (0x6F),
  Get_Attribute_Single (0x0E) and Get_Attributes_All (0x01). A read has no data after its path. No Set_Attribute, Reset, Start,
  Stop, Apply_Attributes, Multiple Service Packet (it can carry any service), Unconnected_Send, Forward_Open or SendUnitData: **no
  I/O connection is opened**, so the driver cannot start a cyclic exchange or take a connection slot a scanner needs.
- **Gate:** `tests/read_only.rs` encodes 8,000 requests (including the numbers where the path changes size) and checks every
  frame's command and service byte and that nothing follows the path; it scans the sources (comments and strings blanked) for the
  write and connection vocabulary, checks that `write_all` is called once, in `conn.rs`, with an encoded request, and that the
  service constants are the two reads. The simulator counts every command and service that reaches it (`not_reads()`, `services()`) and
  the driver and engine tests assert none but 0x0E and 0x01 arrived. Checked by hand that the tests fail when a service byte or a
  name is changed.
- **Not done:** Multiple Service Packet reads (several objects in one frame); routing through a bridge (Unconnected_Send); CIP Security.

### D-521 `enip` evidence: a simulator and a second encoder, no independent peer
Status: built by the lead's instruction; owner to confirm at merge.

- **What was checked:** the testkit `EnipSim` (its own encapsulation and CIP parser: Identity, assemblies, attributes, refusals, a
  device that does not answer, a closed connection, counters); the conformance vectors `enip/addresses`, `enip/values`,
  `enip/frames` (`tests/conformance/enip/make_vectors.py` builds the request frames with `struct.pack` from the specification's layout, a second
  encoder, and writes the reply frames the decoder must read); an engine end to end test (`check` without a socket, `run`, a change
  showing at the next scan, a refused attribute, `read`, `identity`, counters).
- **What was not:** no open-source EtherNet/IP stack was available offline (no Rust crate in the registry; no OpENer, cpppo or pycomm3
  server on the build machine), so there is **no independent peer**; the vectors are not captured from a device. No real drive or I/O block
  was read. The docs say so, ROADMAP marks the field check open, `docs/drivers/field-validation.md` has a "not yet validated" row.
  The natural next step is a CI workflow with OpENer as the peer, like `ads-peer.yml`.

### D-530 IEC 60870-5-104 server (north): a read-only point map, off by default
Status: built by the lead's instruction ("the IEC 104 server"); owner to confirm at merge. The server ADR-0017 announced; modelled on D-517.

- **What:** `iec104_server:` in `node.yaml` serves tags as an IEC 104 controlled station (`engine/north/iec104`, `docs/northbound/iec104-server.md`).
  STARTDT/STOPDT/TESTFR; general interrogation (station, groups 1 to 16, the global address); counter interrogation (RQT 1 to 5, FRZ 0 only);
  the read command; spontaneous changes (cause 3) of every mapped point with quality bits and a CP56Time2a time tag; optional cyclic
  (cause 1) and background (cause 2) data; k and w windows and t1 to t3 in a pure state machine (`link.rs`, tested with a fake clock).
- **A map in `node.yaml`, as for Modbus:** each entry is tag (`<channel>.<device>.<tag>`) to common address, information object address and ASDU
  type (the eight families; the time-tagged name of a type is the same entry, so `M_ME_NC_1` and `M_ME_TF_1` do not differ: an interrogation answer
  has no time tag, a spontaneous change has CP56Time2a unless `time_tags: false`), with an optional group and, for a measurand, a deadband.
  A tag that is gone is skipped and logged. `Iec104ServerCfg` is in the node and poller schemas with one valid and four invalid fixtures.
- **Read-only (ADR-0008):** the crate depends on no driver crate, the serial or FFI crates or `writes`, and its sources name the tag store's
  reader only. `tests/no_write_path.rs` fails on any of it (checked by hand that it fails when a driver dependency or `DeviceWriter` is added).
  The client driver is a **dev-dependency** (`tests/client.rs` reads the server with it); the guard walks normal dependencies, as the Modbus
  one does, and also requires that no driver is named in `[dependencies]` and that the one dev-dependency is `opencap-driver-iec104`.
  `iec104` stays in `WRITE_INTERFACES` of the grants for the future; no setting enables a write.
- **Safe by default:** off; loopback bind unless `allow_remote: true` (IEC 104 has no authentication); optional `allowed_clients`; `max_connections`;
  a standby node does not serve (RFC 0003); a reload restarts the server only when its config or the devices changed.
- **Choices:** quality from the tag as the spike's table (§5.3; `bad_comm` IV+NT, `stale` NT, never read IV+NT, `bad_config` and `bad_decode` IV);
  a value the type cannot hold is never sent as good (IV, and OV for a measurand out of range); SB and BL are never set; counters are served on a
  counter interrogation only (not in a general one, not spontaneous); the value of a point is read from the store when asked, so an interrogation
  is as current as the poll; a spontaneous change is queued per connection (`event_queue`, oldest dropped and counted), and one still waiting when
  an interrogation, a cyclic scan or a read that carries a newer value of the point is queued is dropped, so a master never sees an old value
  after a new one; after a lag on the change bus every point is compared with the store.
- **Not done:** a status API and system tags (the server logs and counts); TLS (IEC 62351-3) and redundancy groups of edition 2 (each connection is
  independent); M_EI_NA_1 after a start; packed sequences (SQ = 1) in what the server sends; CP24 types; counter freeze and reset; a check with a
  commercial SCADA master (Geo SCADA, VTScada, zenon).

### D-531 IEC 104 server evidence: raw frames, the client driver, and lib60870-C as a master
Status: built by the lead's instruction; owner to confirm at merge. Extends D-348 (the same owner decision, 2026-12-04, ADR-0017 §6).

- **Unit tests** (36 in the north crate, 12 new in the codec, 7 in the config model): the encoder's bytes for the standard layouts and a round trip
  through the codec's parser of every one of the 25 monitor types; the value and quality mapping; every answer of the request handler,
  including that **no command reaches the tag source even to read** (a counting source) and that every one of the 31 control-direction type
  ids is refused with every cause; the link state machine (windows, wrap at 32768, t1 to t3).
- **Raw frames** (`tests/frames.rs`, 20 tests): every octet sent and expected is a literal written from the standard, not produced by the codec or
  the server: data transfer control, a whole station interrogation frame by frame, groups, counters, read, 22 kinds of command and 10 variants
  (deactivation, other cause, test bit, originator, unknown or global station, a monitor type from a master, cause 44), spontaneous data with CP56Time2a
  and each quality, the deadband, packing by type, the k window, t1, t2, t3 and w with short timers, cyclic and background data, the connection limit and
  the allow-list. The store's version and values did not move through the commands.
- **The client driver** (`tests/client.rs`): opencap's own `iec104` driver, which has its own decoder, state machine and station model, reads the
  server: values, qualities as its mapping gives them, a counter, an object and a station the server does not have, spontaneous changes with their source
  time to the millisecond, a quality change and a reconnect.
- **lib60870-C 2.4.1 as a master** (`tests/lib60870_client.rs`): `tests/lib60870_client/client.c` (ours, calls the public API only) is built in CI with the pinned
  checkout (`build.sh`, same commit as D-348) into a throwaway executable and started as a separate process; it interrogates, reads, sends ten kinds of command
  and waits for spontaneous data. The test asserts the master's own decoding: the data with causes 20, 37 and 5, ten negative confirmations (cause 7, P/N), CP56Time2a
  and IV/NT bits, STOPDT confirmed; and the server's counters (ten commands refused). `iec104-peer.yml` builds both executables and fails, instead of
  skipping, when one is missing. NOTICE, `docs/ci.md` and `oss-reuse.md` say so. Nothing of lib60870 is linked, copied or shipped.
- **Engine end to end** (`tests/iec104_server_e2e.rs`): a real `opencap-engine run` with a simulator device: interrogation, three spontaneous changes of a counter with
  rising values and a current time, a refused command, a reload that moves an object (the old connection is closed, the new map is served), a node file that
  binds to the network without `allow_remote` (refused by `check` and by a reload, the old map keeps serving), and a disabled server that does not listen.
- **Not checked:** any commercial master; a soak test; a map of tens of thousands of points; a master that sends interrogations while its window is full for a long time;
  IEC 104 over TLS. A first run against lib60870 found nothing to fix, which says the layouts agree between two stacks, not that a given SCADA product will accept
  every choice (D-532).

### D-532 IEC 104 server: where the standard or the spike left a choice
Status: decided in the build under the lead's instruction ("clock-sync command answered negatively"); owner to confirm at merge.

- **Clock synchronisation (C_CS_NA_1) is answered negatively** (cause 7 with P/N) and never applied: the host clock is not set from a master (read-only, ADR-0008).
  The spike's other proposal (§6 Q1: a positive confirmation carrying opencap's own time) is not taken. Some masters alarm on the negative answer: switch the
  synchronisation off for this station in the master (documented).
- **Every command gets a negative activation confirmation on the common address it was sent to** (mirror of the request, cause 7 and P/N), also to an unknown station, so
  that the master matches it to its request; a deactivation gets cause 9, any other cause 45; a type id the server does not know gets 44. An interrogation or a read of a
  station with no point gets 46, a read of an object that is not mapped 47, a qualifier that is no group 7 with P/N, a freeze or reset in a counter interrogation 7 with P/N.
  The refusal table (31 type ids) is in the server crate (`refuse.rs`), not the codec: the codec's own guard forbids those names in its source.
- **Data transfer:** an I frame before STARTDT, a send number out of step, an acknowledgement of a frame never sent, or a framing error closes the connection (as the 104
  profile and lib60870 do). TESTFR is answered in both states. STOPDT discards what was queued; a new STARTDT does not replay it, the master interrogates.
- **Originator address:** answers carry the request's originator, spontaneous, cyclic and background data 0.
- **Time:** the tag's `source_ts` (a good value) or the time the store noticed the change (any other quality), in `time_zone` with the summer-time bit from that zone; no
  time at all is `now` with IV. The standard does not say which zone a station uses, so the setting is the master's to agree.
- **No M_EI_NA_1** after a start: a master that needs it interrogates anyway; sending it at every STARTDT would make opencap's own driver interrogate twice.

### D-533 The IEC 104 codec crate gets an encode side
Status: built with D-530; owner to confirm at merge.

- `opencap_iec104::encode` (no I/O, no dependencies) writes monitor-direction ASDUs from the codec's own `Object`s (`encode_asdu`, checked against the type's family, time tag,
  step range and the 249-octet limit), M_EI_NA_1, and `mirror`, which answers a master's request with its own octets and one of seven causes (7, 9, 10, 44 to 47). It cannot
  frame a command of its own. `tests/server_encode.rs` checks every type id and cause; the existing `tests/read_only.rs`, which scans every codec source for the names of
  commands, covers `encode.rs` too and stays green. The client still can send only `Request`'s three ASDUs.
- The server's encoder is therefore not independent of the codec's parser (a mistake could cancel out), which is why the raw-frame tests use literal octets and why the master
  of the lib60870 test is another stack.
### D-540 DNP3 outstation (north): a read-only point map, off by default
Status: built by the lead's task (ROADMAP row "DNP3 outstation and IEC 60870-5-104 server (north)", the DNP3 half); owner to confirm at merge. ADR-0015 as amended.

- **What:** `dnp3_server:` in `node.yaml` serves tags to a DNP3 master over TCP (`engine/north/dnp3`, crate `opencap-north-dnp3`,
  docs/northbound/dnp3-outstation.md). A map entry puts a tag (`<channel>.<device>.<tag>`) at a point index of `binary_input` (g1, events
  g2), `analog_input` (g30, g32), `counter` (g20, g22) or `frozen_counter` (g21, static only), with a class (default 1, 2, 3, none), a static
  and an event variation (default by type; a float tag is g30v5 and g32v7, an integer tag g30v1 and g32v3), a `deadband` and a `scale`. Static data is read
  from the tag store when a request arrives, events come from the change bus. Class 0, 1, 2, 3, range and index-list reads, the variation the master asks for if the type has
  it, multi-fragment responses with a CONFIRM for each, IIN1.1 to 1.3 and 2.3, IIN1.7 at the start of every connection.
- **The codec grew, it was not copied:** `opencap-dnp3` gained `request` (any request a master sends: function codes, object blocks, qualifiers,
  the sizes of the objects of controls and writes) and `encode` (response header and IIN, object table written out apart from the one the master side
  decodes with, a fragment builder, the echo of a refused control, the time delay object) and the link replies with DIR clear. `app::Request`, what
  the master can send, is untouched and still has three variants.
- **Same shape as D-517:** config in the shared schema (`schema/node.schema.json`, `poller.schema.json`, validators run by the loader, conformance
  fixtures `poller_dnp3_server*.json`), engine wiring through the north handle (`restart_dnp3`, stopped on a standby node, rebuilt when the config or the
  device set changes). **Safe by default:** off; loopback bind unless `allow_remote: true`; `allowed_clients`; only the listed `master_addresses` are served
  (default `[1]`); `max_connections` and `idle_timeout_s` bound the resources; a map entry whose tag is gone is skipped and logged. No status API or system tags (D-517
  had none): the counters are in the stop log line and in `Dnp3Status` for the code.
- **Choices:** one TCP connection is one master with **its own event buffer** (the spike's first PR said one master and a new connection replacing the old; this lets a primary and a
  backup SCADA each see every event, and `max_connections` bounds the cost); the link address checks drop a frame for another outstation or from a master that is not listed;
  broadcast frames (0xFFFC to 0xFFFF) are dropped without an answer; a tag may feed several points; indices are unique per type.
- **Not done:** see D-544. A status page, a field check with Geo SCADA, VTScada or zenon, an IEC 60870-5-104 server.
- **Check:** D-545.

### D-541 DNP3 outstation: every request that is not a read is refused, function by function
Status: built with D-540; owner to confirm at merge. ADR-0008, ADR-0015 section 2.

- **The rule:** an unsupported function code is IIN2.0 NO_FUNC_CODE_SUPPORT; an object that is not served, or not for that function, IIN2.1 OBJECT_UNKNOWN; a bad qualifier or range IIN2.2 PARAMETER_ERROR. The control
  functions are answered the way a control handler that says no answers: SELECT, OPERATE and DIRECT_OPERATE of g12v1 and g41v1 to v4 get the request's objects echoed back with **status NOT_SUPPORTED (4)** in
  each. The standard says the "no response" functions (DIRECT_OPERATE_NR, IMMED_FREEZE_NR, FREEZE_CLEAR_NR, FREEZE_AT_TIME_NR, AUTHENTICATION_REQUEST_NO_ACK) get no response, so they are refused silently and counted.
  WRITE of g50 (the clock) is IIN2.0 (the host clock is never set, IIN1.4 is never raised); WRITE of any other object IIN2.1; freeze, restart, initialize and application functions, ASSIGN_CLASS,
  RECORD_CURRENT_TIME, ENABLE and DISABLE_UNSOLICITED, the file functions, authentication, and every unassigned code are IIN2.0. DELAY_MEASURE is answered (g52v2, 0 ms): it measures and sets nothing.
- **The one write that works:** WRITE g80v1 index 7 to 0 clears **that connection's own** IIN1.7. A master (opendnp3 does it at once) otherwise sees the restart bit for ever and polls again. Writing it to 1 or any other
  bit is IIN2.2. It touches no tag, no driver and no other connection. This is the spike's rule for the outstation (section 3.2), and the opposite of the master driver's, which never sends it (D-495, ADR-0015 amendment).
- **Nothing reaches the store:** `session.rs` is given a `TagSource` with one method, `get`. The crate has no dependency on a driver, the serial crate, the FFI crate or the `writes` feature (a dev-dependency on the master driver, for the
  integration test, is the only one and `cargo metadata` shows it is not a normal dependency), and `tests/no_write_path.rs` fails if that changes or if a source names `DeviceWriter`, `register`, the driver trait, the push path,
  the grants or the demand reader. A request for every function code over a real socket checks the answer, the silence, the counters, and that the device's version and values in the store did not change (`tests/server.rs`).
- **Logging:** a refusal is counted by function code and logged once per connection and function code (`dnp3_server_request_refused`), so a master that retries does not fill the log.

### D-542 DNP3 outstation: events, class assignment, confirm and overflow
Status: built with D-540; owner to confirm at merge.

- **Events** are made per connection from the change bus (one subscription per connection, taken before the baseline so that no change is missed): a binary input on a change of state or flags; an analog input or counter on a change of
  flags or a move of more than `deadband` since the **last event** (whole numbers compared for an integer event variation). Time is the tag's `source_ts`, else the time it was noticed. A class comes from the map only (ASSIGN_CLASS is refused); class 0 makes no events.
- **Buffer:** at most `event_buffer_size` (default 1000) per class and connection; when a class is full the oldest event of that class is dropped and IIN2.3 is set. The bit stays until a confirm empties the buffer or a class 0 read is answered
  (the response that carries the overflow still has the bit; the master then has the state of every point), and is also set when the change bus skipped changes for a slow connection (`Change::Lagged`; the baseline is taken again).
- **Confirm:** a response with events (and every fragment but the last of a long one) has CON set. Events are *selected* when a response carries them and *removed* when its sequence number is confirmed; a new request, or `confirm_timeout_s`
  (default 10) without the confirm, releases them to be sent again; a confirm of another sequence number is ignored. Class reads in one request are selected together, so events keep the order they happened in.
- **Not done:** persistence of events over a restart (a connection starts with an empty buffer and IIN1.7, so the master does an integrity poll); relative-time events (g2v3) and common time of occurrence objects (events carry g2v2 and g32 and g22 absolute times).

### D-543 DNP3 outstation: quality to flags (spike section 5.3), variations without flags, saturation
Status: built with D-540; owner to confirm at merge. ADR-0006, ADR-0015 section 3.

- **Flags** are the table of `docs/spikes/dnp3.md` section 5.3: `good` ONLINE; `bad_comm` COMM_LOST with ONLINE clear and the last value; `stale` with a value COMM_LOST; `stale` never read RESTART and 0; `bad_config` ONLINE clear and 0; `bad_decode` ONLINE and
  REFERENCE_ERR for an analog input, ONLINE clear for the others. A value that cannot be reported (a string, NaN, a negative count) is 0 with ONLINE clear. The table is lossy in a round trip (an opencap master reads `stale` with a value as `bad_comm`); the spike says so.
- **A variation without a flags octet** (g1v1, g20v5, g20v6, g21v9, g21v10, g30v3, g30v4) cannot say a point is not good, so a point that is not good goes out in the variation of the same type that has flags, even when the point or the master asked for the plain one.
- **A value beyond the variation** (a count above 65535 in g20v2, an analog above the 16 or 32 bits, a float above `f32::MAX` in g30v5) is saturated and flagged with bit 5 (OVER_RANGE of an analog, ROLLOVER of a count: the nearest the standard has), never wrapped or sent as infinity.
- **Variation of a request:** the master's variation is honoured when the type has it (g30v2 of a float tag, g1v1 of the binary inputs); a variation the type does not have is IIN2.1.

### D-544 DNP3 outstation: what is not built (unsolicited responses, time, security)
Status: recorded with D-540; owner to decide.

- **Unsolicited responses are not built and there is no setting for them.** ENABLE_UNSOLICITED and DISABLE_UNSOLICITED are IIN2.0, so a master falls back to polling (opendnp3 logs the failed start-up task and goes on, shown by a test). They would need the
  start-up null response, confirm timers with retries and the per-class enable state per connection; the spike's section 3.2 wants them behind a setting, off by default. Left for a later step; polled event reads cover Geo SCADA, VTScada and zenon in their default
  exception-scan mode, which is unverified (D-545).
- **Time:** no time synchronisation (WRITE g50, RECORD_CURRENT_TIME refused) and NEED_TIME is never set. The node's clock is the time base; event times follow it.
- **Security and transport:** no Secure Authentication, TLS, serial or UDP. Restrict with `allowed_clients`, `master_addresses` and a firewall.
- **Objects:** no binary or analog output status (g10, g40), double-bit inputs (g3, g4), octet strings, device attributes, data sets, files, time-and-interval. A frozen counter is a point whose tag holds the frozen value; FREEZE is refused.
- **API and metrics:** none yet; counters are in the stop log line.

### D-545 DNP3 outstation: evidence, and what was not run
Status: recorded with D-540.

- **Run here, and passed:** the codec tests (`opencap-dnp3`: 27 new ones, with hex worked out from the layouts and a bit-by-bit CRC); the outstation's session tests (37, every request and its answer), its socket tests (14: raw frames with a refusal
  for **every** function code, link addressing and FCB, events from the change bus, two masters, limits), the tests with opencap's master driver as the master (6), `no_write_path` (4), the config tests and conformance fixtures; and **opendnp3 3.1.2 as a master**
  (8 tests, `tests/opendnp3_master.rs`, `#[ignore]` for a plain `cargo test`): integrity, class and range polls, other variations, events with their time and confirm, quality flags, a response in 300 points of fragments, every control (SELECT and OPERATE, DIRECT_OPERATE of a CROB and of an analog output)
  answered NOT_SUPPORTED, freeze, restart, enable and disable unsolicited refused and counted, and opendnp3's own start-up (DISABLE_UNSOLICITED refused, IIN1.7 cleared by its write, integrity poll, ENABLE_UNSOLICITED refused). The peer is `tests/opendnp3_master/master.cpp`,
  built by `build.sh` from the same pinned sources as the driver's outstation peer; the CI job "dnp3 outstation against opendnp3" in `rust-engine.yml` runs it. On the machine that wrote it the build script's archive downloads were refused by the proxy, so the
  pinned commits were cloned by hand into the same layout; the CI job itself has **not** run yet: read its first result.
- **Not run:** a real SCADA master (Geo SCADA, VTScada, zenon), an opendnp3 master with unsolicited reporting on (the outstation does not have it), a second independent master other than opendnp3, a soak or a load test, the engine binary with the outstation enabled
  (the wiring is checked by compilation and clippy, not by a run).
- **Docs:** the quality table, the refusal table and "Check on site" are in docs/northbound/dnp3-outstation.md; docs/drivers/dnp3 and ADR-0015 point to it.
### D-590 RFC 0002 phase 3: other drivers may be written, one per change; the approval came from the owner's chat request, not a board record (2026-12-16)
Status: built on the owner's request to the lead; **the lead should confirm it on the board issue** (RFC 0002 section 15 asks for each
phase's approval to be recorded there).

- **Where it came from.** RFC 0002 section 15 says phase 3 ("other drivers, one per PR, each with its simulator's write support, per-driver
  section 12 tests") needs a fresh owner approval. The owner then asked the lead, in a chat request in this session, for the gaps to be closed,
  and listed "Writes work only for Modbus TCP and Logix" among them. The lead read that as the phase 3 approval and told the worker to build
  it. This is the owner's chat request to the lead. It is **not** a board record, and nobody quoted a board issue.
- **What it covers.** Only the drivers that a later entry names and builds: **Modbus RTU** (D-591) and **Mitsubishi MELSEC MC** (D-592). It does
  not cover the other drivers RFC 0002 names for phase 3 (PCCC, S7, FINS, OPC UA client), which stay read-only until they are built the same
  way and written down in their own entry; it does not cover DNP3, IEC 104, BACnet, SNMP, ADS or the generic EtherNet/IP driver (`enip`),
  which stay read-only and are untouched; and it is not phase 2 (OPC UA server writes) or phase 4.
- **What does not change.** Every RFC 0002 section 14 prohibition. Every gate, in the same order: build, node switch, kill switch, device switch with
  a pinned identity (or `"none"` where the protocol has none), a per-tag grant written by hand in `project.json`, the role, range, step, allowed set,
  type, inverse scaling, no bit inside a word, the interlocks on good and fresh values, the maintenance window, the rate limits, replay,
  confirmation and the two-person rule, the audit line before the wire (fail closed), one frame and no retry, the read-back. The `writes` feature
  stays as D-420 left it: compiled into every build, off by default. ADR-0008 stays amended, not removed.
- **The rule for each new driver (no shortcut).** (1) Its own `Writer` behind the `writes` feature, as one module, with its read-only guard
  turned into an allow-list that the guard tests pin; (2) its name added to `WRITE_DRIVERS` in the same change (so a grant on it loads, and a
  grant on any other driver is still refused); (3) its simulator learns to take writes, with fault switches, and a counting proxy that
  parses its protocol; (4) the per-driver tests of RFC 0002 section 12 below the engine (what is on the wire per tag type, every refusal,
  unanswered and rejected writes) and above it (a real `opencap-engine run`: every layer alone gives zero frames, all combinations of the layers give a
  frame if and only if all are on, the kill switch across a restart, the audit chain, the read-back mismatch); (5) the driver page and
  `docs/configuration/writes.md` say which addresses can be written. One driver per commit.
- **Nothing was validated on a real device.** Every test is against a simulator on loopback (RFC 0002 section 14.1 still holds: no write from CI or
  a cloud session to anything but a simulator). `docs/plan/writes-live-check.md` is still the only on-site procedure and it is for Modbus TCP.
- **To take it back.** Remove the driver's name from `WRITE_DRIVERS`: a grant on it is then refused at load, and no code path can reach its
  writer.

### D-591 Modbus RTU can be written (RFC 0002 phase 3, first driver; follows D-590)
Status: built by the lead's instruction; owner to confirm at merge. Nothing is validated on a real device or on a real serial port.

- **What is built.** `drivers/modbus_rtu/src/write.rs` (feature `writes` only; `modbus_rtu`'s own `writes` feature turns on
  `opencap-driver-modbus-tcp/writes`) implements `Writer` for `ModbusRtuDriver`. The request for a value is planned by the Modbus TCP code
  (`plan_write`, `address_refusal`, `WriteOptions`), so both transports encode and refuse the same way: FC05 (FC15 with
  `write_use_fc15`) for a coil, FC06 (FC16 with `write_use_fc16`) for a 16-bit holding register, FC16 for `int32`, `uint32`, `float32`, FC22 for a bit in
  a register only with `write_mask_register`; discrete inputs, input registers, 64-bit types, strings, arrays, BCD and a bit in a register without FC22
  are refused. `WRITE_DRIVERS` has `modbus_rtu`. Nothing else about the RTU driver changed: its read path, parameters and plans are as before.
- **What a serial line needed that Modbus TCP did not.**
  1. *Broadcast.* Unit id 0 is the broadcast address: every device on the line would carry out the write and none would answer. The shared
     Modbus parameters default `unit_id` to 0, so a device that nobody configured would broadcast. The RTU writer refuses `unit_id` 0 and 248 to 255
     (`Writer::refusal`, so the pipeline answers 422 with the reason before any value check, and again in `write`). The code of that answer is
     `write.bit_in_word`, the one code `WriteHost::address_refusal` has for "the driver cannot write this address"; the text says why.
  2. *One line, many units.* A write takes the same line lock a read takes (`Lease::io`), waits the same inter-frame gap and sets the device's unit id on
     the line's client right before it sends, so a write cannot carry another unit's id; a test interleaves two units on one line and reads the unit ids
     the slave saw.
  3. *No transaction id.* A write that gets no answer, or an unusable one (another unit, another function code), is `Unknown` **and closes the line
     for every unit on it**, whatever `close_on_timeout` says (a late reply could be read as the next request's). An exception answer is `Rejected` and keeps the line.
     Never retried: exactly one frame per request, counted on the wire.
- **Test support.** `opencap-testkit`: `ModbusSlave::start_rtu(units)` (RTU frames on a TCP socket: its own CRC and length-by-function-code framing,
  `rtu.rs`; it answers only the listed units, carries out a broadcast without answering, drops a frame with a bad CRC), `CountingProxy::start_rtu`
  (counts RTU frames by function code), `ModbusSlave::set_identity` (FC43/14, off by default so the Modbus TCP tests are unchanged) and the new
  behaviour `SlaveBehaviour::AcknowledgeWithoutStoring` (answers a write as done and keeps the old value).
- **Tests (RFC 0002 section 12, per driver).** `drivers/modbus_rtu/tests/rtu_write.rs` (12): each tag type with exactly one frame; FC15/16/22; every
  refused tag with zero frames; broadcast and reserved units with zero frames; exception is `Rejected` and the line stays; no answer, no store and a lost
  connection are `Unknown` with one frame; a unit that is not on the line; two units on one line carry their own ids and one unit's silent write closes the line for both; the gap is
  kept before a write; an acknowledged-and-ignored write is `Written` at the driver (the read-back is what finds it); the refusals the pipeline asks for.
  `crates/opencap-engine/tests/writes_rtu_e2e.rs` (7, a real `opencap-engine run`, writes through REST, polled through the RTU counting proxy): each layer alone (node, kill switch, device,
  grant, role, **identity pin** against FC43/14, type, range, **step**, scaled range, bit in a word, discrete input) gives zero frames; unit 0 gives zero frames; an interlock; with every layer on
  exactly FC06, FC16, FC06 (scaled) and FC05 appear, all with the device's unit id, and the audit carries the pinned and observed identity; reject / swallow / discard /
  acknowledge-and-ignore give `failed`, `written` (unknown, confirmed by the read-back), `unknown` and `read_back_mismatch`, one frame each, never retried, and the audit lists them in order; **all 64
  combinations of the six layers put a frame on the wire if and only if all six are on**; two-person approval, the kill switch across a restart, the audit chain.
  The read-only guards of the RTU driver (`rtu_plan_and_read_only.rs`) now skip only `write.rs` and the one accessor, and pin that the module sits behind the feature and calls only the five listed requests.
- **Found while doing it, not changed here.** (1) `tokio-modbus` 0.17 checks the echo of a write (address, value, quantity) only with `debug_assert!`: a
  device that answers a write with a different echo is accepted in a release build, so the driver cannot see a short FC16 acknowledgement and the read-back
  is the only check (and a debug build would panic in the client). This is the same for Modbus TCP, which this change does not touch. (2) Modbus TCP also
  defaults `unit_id` to 0, and a TCP-to-RTU gateway may treat unit 0 as broadcast on its serial side; the TCP writer does not refuse it (changing the existing driver was
  outside this task). Set `unit_id` on a gateway device that has writes on.
- **Not done.** `transport: serial` was never written through (the code path is the same line abstraction, tested over TCP only); a Modbus RTU device behind a real
  gateway; the live check is not extended (`docs/plan/writes-live-check.md` is Modbus TCP).

### D-592 Mitsubishi MELSEC (MC protocol, 3E frame) can be written (RFC 0002 phase 3, second driver; follows D-590)
Status: built by the lead's instruction; owner to confirm at merge. Nothing is validated on a real PLC.

- **Why this driver.** Of the three the lead named (PCCC, S7, MELSEC) it has the simplest well-specified write: the MC 3E batch write (command
  1401) is the layout of the batch read the driver already builds, plus the write data; one request, one reply of an end code and no data; no session,
  no negotiation, no job numbers (S7), no typed-write or file-number rules (PCCC). Its in-repo test PLC is a plain TCP server that could be
  written from the frame layout.
- **What is built.** `drivers/melsec_mc/src/write.rs` (feature `writes` only) implements `Writer` for `MelsecMcDriver`. A word is written
  with 1401 in word units (subcommand 0000, iQ-R 0002): `D`, `W`, `R`, `ZR` with `int16`/`uint16` (one word) and `int32`/`uint32`/`float32` (two words
  in the order of `first_word_low`, the exact inverse of the reader); a bit with 1401 in bit units (0001, iQ-R 0003), one point, one nibble: `M`, `L`,
  `B` with `bool`, a native bit write with no read-modify-write. Refused before the socket (by `Writer::refusal`, so the pipeline answers with the
  reason, and again in `write`): `X`, `Y`, `DX`, `DY`, `SB`, `SM`, `F`, `V`, the timer and counter contacts and coils, `SD`, `SW`, `TN`, `SN`, `CN`; a bit
  inside a word (`D100.5`: the MC protocol has no masked write, RFC 0002 section 14.7); word access to a bit device; 64-bit types, strings, arrays, BCD.
  `melsec_mc` is added to `WRITE_DRIVERS`.
- **The read-only guard became an allow-list with its own door.** `Conn::exchange` (the read door) still passes only `check_read_only` frames, so
  nothing in the read path can send a write. `Conn::exchange_write` (feature `writes`) passes only `write::check_write_frame`: command 1401 with one of four
  subcommands, a length field that matches the frame, and one or two words (or one bit and one nibble) with the right data length. `read_only.rs` pins that the
  module and the door sit behind the feature, that `write.rs` names no other write or control command code, that it uses the write door and never the read door, and that
  the read door kept its guard; `frame.rs`'s `WRITE_COMMANDS` list and its refusals are untouched (its request builder became `pub(crate)` so the write module can use the same header), and the existing guard tests pass unchanged except that they skip `write.rs`.
- **Outcomes.** End code 0 with no data is `Written`; an error end code is `Rejected` (`write.device_rejected`, the end code in the text) and the socket stays; no answer, a
  lost connection, a bad frame or an end code 0 that carries data is `Unknown` and **the socket is closed** (3E replies carry no sequence number: a late reply must never be taken as the next
  answer). Never retried; exactly one command per request, counted on the wire.
- **Known limits, said in the docs.** The MC reference does not say whether a rejected write of two words leaves both words untouched, so a rejected 32-bit write is reported as
  failed and the person is told to look at the value (the pipeline does not read back after a rejection). The identity map of this driver has the PLC's own `cpu_type` and
  `cpu_code` (from read CPU model) and also `plc_type`, `protocol` and `frame`, which are the device's configuration: a pin on those proves nothing, and the docs say to pin `cpu_type`.
  The PLC's own settings (remote password, write in RUN, Ethernet module permissions) can make it answer every write with an end code.
- **Test support.** `opencap-testkit`: `McSim` (a MELSEC PLC for tests: it parses 3E frames itself, answers batch read in word units, batch write in word units and in bit units, read CPU model; checks the data length of every
  request as a PLC does (end code 0xC061); packs bit devices 16 to a word; behaviours reject with an end code, swallow, drop the connection, discard, or acknowledge without storing) and `CountingProxy::start_mc` (parses
  3E requests and records each as a class (read, CPU model, write, other) with its exact command and subcommand).
- **Tests (RFC 0002 section 12, per driver).** `drivers/melsec_mc/tests/mc_write.rs` (14): the request bytes for a word, a bit and iQ-R against the layout of the reference; value encodings in both word orders; every refused tag with zero
  frames; the write door allows 1401 only (reads, every other write and control command, bad subcommands, three points, a wrong length are refused, and the read door refuses the write frames);
  each tag type lands with exactly one command; what is written reads back as the same value (encoder against the reader's decoder, both word orders); iQ-R; a rejection keeps the socket;
  no answer / no store / lost connection are `Unknown` with one frame and the socket closed; an acknowledged-and-ignored write is `Written` at the driver and found by the read-back; the identity is read.
  `crates/opencap-engine/tests/writes_melsec_e2e.rs` (6, a real `opencap-engine run`): each layer alone (node, kill switch, device, grant, role, **identity pin** on `cpu_type`, type, range, **step**, scaled range, bit in a word, input device)
  gives zero commands; an interlock; with every layer on a word, a float32, a uint32, a scaled uint16 and a bit are written with exactly one 1401 each (subcommands 0000 and 0001), a preview sends nothing, and the audit has the
  pinned and observed identity; reject / swallow / discard / acknowledge-and-ignore give `failed`, `written` (confirmed by the read-back), `unknown` and `read_back_mismatch`; **all 64 combinations of the six layers put a 1401 on the wire if and only if all six are on**; two-person
  approval, the kill switch across a restart, the audit chain.
- **Not done.** UDP was not written through (the write door is the same for UDP, `Conn` is shared, and the test PLC is TCP only); the other MC commands (random write, remote control, memory) are not built and stay refused; strings and 64-bit values; nothing was run on a real PLC; the live check is not extended.

## D-570: time-window aggregates are a derived tag kind, `window`, not functions of the expression language (docs/spec/derived-tags.md section 2.5)

**Decision.** A derived tag of `kind: "window"` aggregates **one input** over a time window: `aggregate` (`avg`, `min`, `max`, `sum`, `count`, `rate`), `window_ms` (1 s to 7 days), `window_mode` (`sliding`, the default, or `tumbling`), and `per` for a rate. It is evaluated **on a timer** (default `interval` 1000 ms; `on_change` is refused at load, because a window must age while its input stays still), takes one sample of its input per evaluation, and answers from the **good** samples only. **Sliding:** the window at `now` is `(now - window_ms, now]`, so a sample exactly one window old has left. **Tumbling:** consecutive windows `[start, start + window_ms)` from the first evaluation of the tag (not aligned to the wall clock), the output is the last window that ended and there is none before the first one ends. **Quality:** a sample that is not good is left out and does not spoil the others; a window with no good sample is bad with the quality of the newest sample that was left out (`stale` if none). `rate` is `(newest - oldest) / elapsed` per `per`, so it needs two samples at two times. **Clock:** the window is driven by an injected **monotonic** clock (`DerivedState::mono`, milliseconds from any origin; the engine's is an `Instant`), so a step of the wall clock neither adds nor drops a sample; the output's timestamp is the evaluation time. **Memory is bounded when the project loads:** a sliding window holds one 16-byte sample per evaluation, at most 10 000 per tag and 1 000 000 per node (16 MB), a tumbling window is one accumulator; the ring also has a hard cap that drops the oldest sample and counts it. A reload keeps the samples of a window whose definition did not change (the state outlives the set); a restart begins with an empty window. `quality: "expression"`, an `on_change` trigger, a second input, a text input and a non-numeric `dtype` are refused. API, schema (`schema/project.schema.json`), conformance fixtures (`tests/conformance/config/{valid,invalid}/project_derived*.json`) and the dialog of the Derived Tags branch (a *Time window* kind with aggregate, seconds, mode and the rate unit; the trigger is forced to a timer) know it.

**Why a kind and not `avg_window(tag, 60s)`.** The first design the owner's brief suggests is functions in the expression language. They would put state in an expression: each call site needs its own samples keyed by its place in the text, the plain evaluator (which has no state and runs in microseconds, D-262) and the QuickJS path would both need the same clock and the same ring, the preview and `check` (which evaluate a draft once) would show a window with one sample as if it were an answer, and the 76 vectors that prove both paths agree would need a time axis. A kind has the state in one place, a trigger that says when it is evaluated, a definition that the loader can bound (the memory limits above could not be checked for an expression until it ran), and it composes the same way (`max_5m - min_5m` is an expression over two window tags). The cost is that `avg_window(a, 60) * 2` is two tags, not one. **Why the simple mean:** the samples are taken on a fixed timer, so their mean is the time average to the precision of the interval; a time-weighted mean over irregular samples would need `on_change` evaluation, which a window cannot have.

**Tested.** `window.rs` unit tests (boundaries, each aggregate, bad samples, empty windows, the ring cap, tumbling and a stall), `tests/conformance/derived/window.json` (13 cases, 65 steps worked out by hand, run through the whole `DerivedSet` with the clock injected: quality rules, an empty window, boundaries, dtype rounding, a bool input), a reload that keeps and changes a window, a wall clock that jumps, the task over a real store with a chain on top of a window, 3 config unit tests (the fields of a window, the node's sample budget, the opt-out of persistence), six invalid project fixtures and one invalid node fixture, and the valid project fixture with four window tags and a non-persisting totalizer. A real engine (`derived_e2e`) shows two window tags good with a simulator input, and empty after a restart.

**Not done.** A history of samples that survives a restart (a window refills; `sum` and `count` are low until a whole window has passed); tumbling windows aligned to the wall clock (an hourly average starts when the engine does, not on the hour); a window over several tags (use an expression, then a window on its result); window functions in expressions.

## D-571: totalizers keep their total across restarts: `derived-state.json`, an atomic write on an interval and at a clean stop, one interval of risk

**Decision.** A totalizer persists unless it says `"persist": false`. The totals are one small JSON file, `derived-state.json`, next to the outbox (`saf.path`; the node settings `derived.state_file` and `derived.persist_interval_s`, 1 to 3600, default 10, move them). `opencap-streams::derived::state`: `load_into` reads it once, when the first persisting totalizer is built; `Persister` writes it every interval **only when a persisted total changed** and once more at a clean stop (`Runtime::stop`, so SIGTERM and a service stop; the final write is made after the derived task stopped, so it holds the last evaluation). The write is atomic: a temporary file in the same directory, `fsync`, rename over the old file, `fsync` of the directory, on a blocking thread. **What is kept:** per tag id the total, whether the reset input was high (a reset input that stays high across a restart is not a new rising edge), and a fingerprint (the rate input's path and its unit). The last evaluation time and rate are **not** kept, so the stretch the engine was down is never integrated. When the fingerprint no longer matches (another rate tag, another unit) the total is dropped with a warning; a tag the project no longer has is forgotten, a disabled one keeps its total; `persist: false` drops a total that came from the file. **A file that cannot be read** never stops the engine: not JSON, another format number, no totals object or empty means the file is moved to `derived-state.json.corrupt`, the totals start at 0, and the reason is in the log and in `GET /api/v1/derived/_state` (`persistence.problem`); one entry with a total that is not a finite number is skipped and the others are read. A write that fails is counted in `persistence.last_error` and logged once. **The recorded risk: a crash (power loss, `kill -9`) loses at most one `persist_interval_s` of counting; a clean stop loses nothing.** API: `_state` has a `persistence` block (`api/openapi.json`, additive: the version number was left for the lead to bump).

**Why a JSON file and not the outbox SQLite.** The state is a handful of numbers that must be replaced as a whole and be readable by an operator who has to explain a wrong total; an atomic rename gives the crash safety that is wanted and needs no schema, no migration and no lock; SQLite is what the outbox needs because it is a queue. The cost is that the file is rewritten whole (a few hundred bytes for a project of totalizers). The file is next to the outbox like `alarms.sqlite`, not in the project directory, because the project directory is what the config revision, the sync of a redundant pair and a `git` checkout of the project cover, and a total that changes every 10 s must not change a revision.

**Tested.** Unit tests on the state (`derived::tests`): a total continues in a new instance over the saved file, a crash loses exactly what came after the last write (the test writes at 4, counts to 9, "crashes", restarts at 4), a clean stop writes under a one-hour interval, the interval write happens on its own, 9 vectors of file contents (`tests/conformance/derived/totalizer_state.json`: no file, good, with a byte order mark, cut short, empty, another format, not an object, no totals, one bad entry), a corrupt file is moved aside and the next write reads back, an unwritable file is reported and counting goes on, a leftover temporary file is harmless, a reset input held high across a restart, a changed rate input or unit and a deleted or opted-out tag, a reload with and without persistence. A real engine (`derived_e2e`): SIGTERM and restart continue the total (`persistence.restored` is 1; a `persist: false` total and a window begin again), SIGKILL under a 1 s interval loses no more than 3 s of counting and the restart continues from the file, a corrupt file starts the engine with totals at 0 and the file aside.

**Not done.** A reset by API or UI (the totalizer's `reset` input is the reset, and it is a tag the PLC or another derived tag can drive; an API reset would need an audited admin route through the engine view, which was not cheap enough to add here); presetting a total; counting the increments of a counter instead of integrating a rate; synchronising totals between the two nodes of a redundant pair (the standby has its own file, written while it is active, so after a failover it continues from its own last total, which can be behind); the Windows service stop is not tested with a real service manager (the clean-stop write is the same code path as SIGTERM).

## D-572: `import-kep` reads the Data Logger's log groups and makes disabled opencap log groups; the shape is partly real, the code numbers are not verified

**Decision.** `config::kep_logger` turns `project._datalogger[*].log_groups[*]` into `log_groups` of the project (`docs/configuration/data-logger.md`). **Per group:** `select.include` is the exact paths of the log items that resolve to a tag of an imported device (`Channel.Device.Group.Tag` split against the known devices, the longest `Channel.Device.` prefix wins; an alias is followed; a system tag, an Advanced Tag, a tag of an excluded device and a tag that is not there are listed with the reason); a group with no resolvable item is **not made** and is in `log_groups.skipped`. **Trigger** from the two flags of the first trigger (`LOG_ON_STATIC_INTERVAL`, `LOG_ON_DATA_CHANGE`), **not** from the trigger-type code: interval only is `interval`, change only `on_change`, both is `on_change` with a heartbeat of the interval when it is 1 s or more and an `interval` under that (the report says that a change between two rows is then logged at the next one), none (a condition or time-of-day trigger) gets an `interval` of the group's update rate as a **placeholder** and says so; a second trigger, a monitor item and start/stop conditions are listed as not carried over. **Table** is `LOG_GROUP_TABLE_NAME` (a name opencap does not accept is replaced by one made from the group's name, with a note), the layout is `narrow`: the table format code and the column mapping are **not** carried over because their meaning is unverified and KEPServerEX's wide layout keeps value, quality and timestamp columns per item, which opencap's does not; the value column of each tag is in the report (`column_map`) for a `layout: wide` made by hand. **Destination:** one `kep-dsn-N` per distinct data source name, and `destinations_needed` in the report has the `node.yaml` text (type `odbc`, `dsn` for the user to fill in, the login in `OPENCAP_KEP_DSN_<N>_USER` and `_PASSWORD`, the export's login and query timeouts). **The DSN, its user name and password and the store-and-forward directory are never copied, not even into the report**: the existing test of the real-shape fixture treats them as `CANARY_*` secrets and asserts that no output holds one; the report lists the *names* of the properties it did not read, never their values. **Every imported group is `enabled: false`**, whatever KEPServerEX said (the export's flag is in the report): an import never starts writing to a database, and the destination does not exist yet. The ids are slugs, numbered when two collide; the summary line, `problems` (each starts with `log group "<name>"`), the console and `import_summary.json` (`log_groups`, and `not_imported.data_logger.converted`) say what was done.

**What the shape rests on.** The sanitised real-shape fixture (`tests/fixtures/kep_real_shape.json`, from one real KEPServerEX 6.x export, D-408) holds **one** disabled log group with seven items, one trigger and eight column mappings. Its **keys** are therefore real. The **meaning of the code numbers** (time units, table selection, table format, trigger type) is not known from any source here beyond the values that one group has: unit code 0 is read as milliseconds (its 100, 500 and 1000 with code 0 look like KEPServerEX's defaults, which is an inference, not a documented fact) and codes 1 to 4 as seconds, minutes, hours, days in the order of the dialog, which is **UNVERIFIED**, and every group that relies on one of those says so in `problems`. The seven items of the real group name channels that the sanitiser reduced away, so on the real fixture the group is skipped with its reason; **the positive paths (items resolved, triggers, units, aliases, deadbands, two data sources, id collisions) are tested on a synthetic fixture** (`tests/fixtures/kep_log_groups.json`, built from the keys of the real group), which proves the importer does what it says and not that KEPServerEX writes exactly that. One real export with several log groups would settle the codes; `docs/import/index.md` says how to add it.

**Tested.** `tests/kep_log_groups.rs` (11 tests): the groups made and their triggers, tables, destinations and ids; the report (unresolved items with reasons, what was not carried over, the node text); no canary of the fixture (DSN, user, password, directory) in the project, the base, the reports or the console text; the imported project loads and a group cannot be enabled before its destination exists; the real-shape group is reported and skipped. The golden `tests/conformance/kep_import/real_shape.expected.json` changed (a `log_groups` section and one more line in `problems`), and the assertion of `kep_real_shape.rs` that every problem names a device or channel now also accepts `log group`.

**Not done.** Condition, time-of-day and start/stop triggers (the logger has none, `docs/spec/data-logger.md` section 9); per-item deadbands; KEPServerEX's table formats and column mapping as a layout; carrying the data source name (an operator who needs it reads it from KEPServerEX).

## D-573: a re-import adds log groups and never removes one; a disabled log group may name a destination the node does not have yet

**Decision.** (1) `kep_logger::merge_log_groups` is the three-way rule of the devices, by group `id`, for the log groups of an import into an existing project (`import_project::plan_project_import`): the last import's groups are recorded in `.import-base.json` (`log_groups`, additive: an older base has none and reads as none); a group the project lacks is added (disabled) unless the base had it and you removed it (a note, not added again); a group that both have and you never changed is updated to the export's; changed by both is a conflict `log_groups/<id>` (yours stays, `--prefer import` takes the export's); a group the export dropped stays (a note: an import never removes a log group); a project with no base keeps every group it has and adds the others; and if the merged groups would not validate together (two groups on one table with other columns) none of the export's are merged, with the note. The merge report has `merge.log_groups` (`added`, `updated`, `kept_yours`), the audit entry `log_groups_added` and `log_groups_updated`, the CLI a `log groups (added disabled, never removed)` line, and a staged import carries its groups in `staged.json` (without credentials) to the apply. The sentence "log groups are never touched by an import" in the docs is replaced by this rule; streams, derived tags, alarms, `node.yaml` and write grants still are. (2) **`check_log_groups` no longer requires the destination of a disabled group to exist.** Without that an imported project would not load (the destinations are in `node.yaml`, which an import does not write) and importing would break the node; with it, enabling a group whose destination is not defined is still refused with an error that names the destination (tested on `check_log_groups`; the write routes validate the whole project through the same check). Nothing runs for a disabled group (`north/datalogger` skips it), so no behaviour changes for a project that already loaded.

**Why not remove on a re-import.** For a device an untouched one is removed when the export drops it. A log group writes into a database somebody reads; deleting its definition because an export no longer lists it is a change that should be an act of the operator, not a side effect, and a re-import cannot tell a dropped group from one the exporter failed to read. The cost is that a group deleted in KEPServerEX stays here until it is deleted here.

**Tested.** `tests/kep_log_groups.rs`: the same export again changes nothing and the base holds the groups; an export that adds a group, changes a group the operator did not touch, changes one they did, drops one, and a project where the operator deleted one and added one (added, updated, conflict kept yours, note, nothing removed, the revision, the audit counts, a second run is quiet); `--prefer import`; no base; a staged import applied; groups that cannot be merged. All the existing import tests pass unchanged (`import_merge`, `import_merge_groups`, `import_merge_props`, `import_project`, `import_stage`, `kep_import`, `kep_arrays`, `kep_csv`, `kep_real_shape` with its golden updated as above, and the engine's `import_into_cli`, which kills the process during an apply).
### D-550 Data logger retention reaches CSV and ODBC destinations
Status: built from the lead's task; owner to confirm at merge.

- **What:** `retain_days` now deletes for every destination type (spec section 5a). **CSV:** a finished file `<table>-<UTC start>[-n].csv`
  goes when its **last record** is older than `now - retain_days`. The last record is read once per file (a quote-aware pass over the first
  cell of each line, so a text value with a line break is not taken for a record; the result is cached by path and size) and only for a
  file whose name already says it started before the cutoff. Never deleted: the current file `<table>.csv`, links (`file_type().is_file()`
  is false for them, so nothing outside the configured directory is read or removed), directories, files that do not match the
  finished-file name of a table with a rule, and a file whose last record is not a time. A file with a header and no record is dated by its
  name. A delete that fails is a warning (`logger.prune_failed`), not an outage of the destination. **ODBC:** one `DELETE` per dialect
  (`odbc_dialect::prune_sql`: `ctid`/`rowid` subselect with `LIMIT` for PostgreSQL and SQLite, `LIMIT` for MySQL, `TOP (n)` for SQL
  Server, `ROWNUM <= n` for Oracle, one plain `DELETE` for `generic`), 10 000 rows per statement and each statement its own transaction, the
  cutoff written as the column is written and cast in the statement. A missing table or column is skipped (SQLSTATE `42S02`, `42S22`,
  `42P01`, `42703`, or `HY000` with "no such table/column": the SQLite driver).
- **Why by the last record and not the name or the file's mtime:** the stamp in the name is when the file was *started*, so a file that
  filled slowly would be old by name while its last rows are young; the mtime changes when a file is copied back from a backup, so it is
  neither. The last record is the one thing that says what the file holds. A file is read only after its name says it could be old, and
  anything that cannot be dated is kept: a file kept too long is recoverable, a deleted one is not (the rule the audit log's `prune`
  already follows, D-166).
- **Not done:** compressing or moving old files instead of deleting them; a retention rule on a CSV file written by two groups with
  different `retain_days` (the smallest wins, as for the databases).

### D-551 A retention pass is refused when the wall clock has stepped (the last wall-clock decision of docs/known-gaps.md)
Status: built from the lead's task; owner to confirm at merge.

- **Problem:** the cutoff is `now - retain_days`; a wall clock that jumps forward and stays makes the next pass delete rows that are
  younger than `retain_days` by the true time.
- **Decision:** `sink::prune::PruneGuard` (one per process, so a reload of the configuration does not forget; `PruneGuard::process()`)
  is asked before every pass of every sink. It remembers the wall and the monotonic time of the last allowed pass and refuses a pass when
  `(wall now - wall then) - (mono now - mono then)` is more than `logger.prune_step_limit_s` from zero, either way (default 3600, 60 to
  604800, `node.yaml`). A refused pass deletes nothing, is counted (`PruneStats`), logged (`logger.prune_skipped`, warning) and shown in the
  destination status as `retention {rules, passes, skipped, last_pass, last_skip{time, drift_s}, holding, step_limit_s}` (API
  `LoggerDestinationStatus`). The reference moves only on an allowed pass, so a step that stays is refused at every pass, and the passes
  go on when the clock is back. The first pass of a process has nothing to compare with and is allowed. The clocks are a trait
  (`Clock { wall, mono }`), so tests step the wall clock by days: `north/datalogger/tests/retention.rs` (SQLite, CSV, the running logger and
  its status), `odbc.rs`, `odbc_pg.rs`, `postgres.rs` (a pass refused on a real server), and `clock_audit.rs` (the injected-clock test and
  the source audit that no sink reads the wall clock for a cutoff).
- **Hold of 24 hours (a choice, not obvious):** if refusals were for ever, a node that boots before its clock is set (no RTC: 1970, then
  NTP steps to the real date) would never prune again until restarted, although its clock is now right. So after 24 hours of refusals
  counted from the first, the new clock is taken as the truth (`logger.prune_clock_accepted`). That bounds how long the guard protects
  against a clock that is wrong for good, and bounds the cost of a clock that was corrected. Both are on the status page and in the log.
- **Not done:** no reference exists for the first pass after a restart of the node, so a clock that is wrong when the node starts is
  trusted once. A guard against a wrong clock at boot would need a persistent reference (the newest row of the table, or a file); the rows'
  own times are the clock being doubted. A CSV file still closes after `max_age_s` by the wall clock; a step moves a rotation, it deletes
  nothing.
- **Rejected:** comparing only with the previous *look* (a step that stays would block one pass and the next hourly pass would delete);
  using the file or table's newest row as the reference (a logger that was off for 100 days would never prune).

### D-552 Data logger: condition triggers and a run window (start/stop)
Status: built from the lead's task; owner to confirm at merge.

- **What:** `trigger.kind: condition` with `when` and `mode: rising` (one firing of every tag of the group each time the condition turns
  true) or `while_true` (a firing at once at that edge, then one per `every_ms` while it holds; missed periods are skipped). A group-level
  `run: {start, stop?}` makes the group run only inside a window: `start` alone is a level; with `stop` it opens on the edge of `start`
  and closes when `stop` holds (so a `start` that is still true after a stop does not reopen it). While closed nothing is logged and
  nothing is timed; a window that opens makes an on_change group log what it sees once more, an interval group's first row is one
  period later, a `while_true` group logs at once. Spec sections 4a and 4b.
- **Quality:** a term is true only for a good tag whose value compares; bad or stale or never-read, missing, NaN, and a value of another
  kind than the one it is compared with are false for every operator (so `!=` too). A condition that is false logs nothing and is no
  error. A tag that goes bad and comes back while the comparison holds is therefore a false then a true: an edge, and a `rising` group
  logs it. That follows "bad quality is false" literally; holding the last state through a fault would have made the condition true
  while its tag is unknown.
- **Starting point:** the conditions' state at logger start (and at a reload) is the baseline and is no edge. A tag not read yet is
  false, so after a restart of the node the first reading that makes a condition true is an edge. (An on_change group likewise logs
  its first good value.)
- **Where it lives:** `group.rs` keeps the conditions, the window and the timers (`start`, `changed`, `tick`, `due_at`), so everything
  is tested with the `now_ms` and the readings a test gives (`group::tests`, 9 new tests); `engine.rs` only calls them on bus changes of
  the watched devices (items of an on_change group, tags of conditions) and on the timer. The tag store is read when a change is
  reported, so a pulse shorter than the logger's reaction time can be missed; the engine test waits for each step as a poll would.
- **References:** the tags of conditions and windows are references like the others (D-513 to D-515): a rename of a tag rewrites them
  (`trigger.when.and[0].tag`, `run.start.tag`, ...), a delete is refused while they name it (`references.rs`, `tag_references.rs`). A
  condition on a tag that is not in the configuration makes the group report an error and not run.
- **Wired through:** `schema/project.schema.json` and `api/openapi.json` (`LogCondition`, `LogTerm`, `LogRunWindow`, the `condition`
  trigger, `run`; `retain_days`, missing from the OpenAPI `LogGroup`, added; destination `retention`, group `active` and `condition`),
  conformance vectors (`project_log_groups_conditions` and five invalid ones, `node_logger` with `prune_step_limit_s`), the group status
  and the Data Logger page (a trigger kind, the condition and run-window fields, the list text, the state "Waiting for its start
  condition"; `tests/ui/datalogger.js`).
- **Not done:** conditions of more than two terms, nested ones, tag against tag, a trigger at a time of day, a falling-edge trigger.

### D-553 A condition is a closed form, not the derived-tag expression language
Status: built from the lead's task; owner to confirm at merge.

- **Considered:** reusing the plain-expression path of derived tags (`opencap-streams::derived::expr`, a JavaScript subset). The crate
  is already a dependency of the logger (the `Catalog` and `Selector`), so there is no dependency cycle.
- **Chosen:** `{tag, op, value}` or `{and|or: [term, term]}` in `opencap-core::config::logger` (`Condition`, one `Raw` form for serde so
  a bad condition gets "a condition is {tag, op, value}, or {and: [term, term]}, or {or: ...}" and not "data did not match any variant").
- **Why:** the expression language binds *input names* to tags and is "optimistic" (`compile` returns `None` for what it does not
  understand and the whole expression falls to QuickJS, where a syntax error is only found when the engine is built, `docs/spec/derived-tags.md`
  section 2.1), so a log group could be loaded with a condition that never runs. A closed form is validated when the project loads (exact tag path,
  no pattern, a text or a bool only with `==` and `!=`), is written back as it came (an integer stays an integer), can be renamed
  through by the reference code, is shown and edited as plain fields by the page, and cannot contain a call, a loop or a string
  that the logger would have to evaluate. A user who needs more can make a derived tag and compare it.
- **Cost:** two terms at most and no arithmetic; that is the KEPServerEX DataLogger's own trigger (a comparison on a tag), plus
  `and`/`or`.

### D-554 What the data logger change was tested against, and what it was not
Status: recorded by the lead's task.

- **Run and passed (this change, Linux sandbox):** `cargo test -p opencap-datalogger` (the unit tests of the groups, conditions and
  windows; `tests/retention.rs` with an injected clock for SQLite, CSV, the running logger; `tests/engine.rs` with a real tag store and
  a SQLite destination; `tests/sinks.rs`); with `--features odbc` against **SQLite through the SQLite3 ODBC driver** and **PostgreSQL 16
  through psqlodbc 16** (`tests/odbc.rs`, `tests/odbc_pg.rs`, the latter with `-- --ignored`, including a 25 000-row retention in three
  chunks and a pass refused on a stepped clock); `tests/postgres.rs -- --ignored` against a PostgreSQL 16 server run as the `postgres`
  user (the TLS test is the known skip: `initdb` cannot run as root); `opencap-core` config, schema drift and conformance;
  `opencap-api` logger tests; `opencap-engine` `clock_audit` and `logger_api_e2e` (a real engine, a simulator counter, a condition and a
  window through the API); `tests/ui/datalogger.js` in Chrome.
- **Not run:** the ODBC destination against SQL Server, MySQL, Oracle or a `generic` driver (the retention `DELETE`s for them are text
  produced and compared in `odbc_dialect.rs`); the `logger-postgres` and browser CI jobs on GitHub; the clock guard against a real
  stepped clock (no libfaketime): the clocks are injected.
- **Note for whoever shares a cargo target directory between worktrees:** cargo's metadata hash of a workspace member is relative to
  the workspace root, so two worktrees at different paths with the same features share artifact names, and a build that finds the other
  worktree's newer artifact "fresh" links against *its* `opencap-core` (seen as a compile error about a `DerivedKind::Window` that was not in
  this tree). Touching the sources (`find engine -name '*.rs' -exec touch {} +`) before building forces a rebuild from this tree's code.
### D-560 Kafka sink: `rskafka`, `acks=all`, a request per record, the partition chosen here
Status: built by the lead's instruction; owner to confirm at merge. Resolves RFC 0006 Q8.

- **Client chosen: `rskafka` 0.6** (MIT OR Apache-2.0), `default-features = false, features = ["transport-tls"]`. Pure Rust, async, rustls 0.23 with ring
  (the node's own TLS stack), SASL PLAIN, SCRAM-SHA-256 and SCRAM-SHA-512 (through `rsasl`), and it sends every produce request with `acks=-1`. ADR-0018 asks
  for an open-source Rust crate first and for a real test; it passed the tests of D-564 against Apache Kafka 3.9.2. `cargo deny check licenses bans sources`
  passes with the unchanged `engine/deny.toml` (the new tree: rskafka, rsasl, crc32c, integer-encoding, pbkdf2, time, deranged and a few more, all MIT or
  Apache-2.0; `webpki-roots` is in `Cargo.lock` but is not part of the build, as an inactive optional dependency of `async-nats`).
- **Alternatives, and why not:** `rdkafka` 0.40 (librdkafka through FFI: BSD-2-Clause C code, needs cmake and a C toolchain on every build machine and
  OpenSSL and a SASL library for the login; ADR-0018 b allows it only when no usable Rust crate exists, and `rskafka` was usable. It was **not built here**,
  so nothing is claimed about whether it would build cleanly); `kafka` 0.10 (kafka-rust: only its crates.io metadata was read; it has no SASL). The
  compression features of rskafka (lz4, zstd, snappy: C code and more crates) are off: the sink does not compress.
- **A request per record.** `Sender::send` produces one record and waits for the acknowledgement, so the outbox's order is the partition's order and a failure
  at message *n* leaves everything before it acknowledged and *n* at the head. The SQL sinks batch in a transaction because they can roll a message back;
  Kafka cannot take part of a request back, and the drain cannot dead-letter one record of a failed batch, so batching (`batch_max`, as for HTTP) is not done.
  Measured (D-564): about 1100 records a second sustained. **At least once**: a request whose answer was lost is sent again (rskafka has no
  idempotent producer, no producer id or sequence); every record has the header `idempotency-key` (the outbox's stable key) for a consumer that wants to
  drop a repeat.
- **The partition is chosen by the sink**, because rskafka has no partitioner: `toPositive(murmur2(key)) % partitions`, Java's `Utils.murmur2` (checked
  against the six vectors of Kafka's `UtilsTest`), which is what the Java producer's default partitioner does (librdkafka's default is CRC32, and it offers this one as `murmur2_random`). A keyless record goes to the
  first partition so a stream stays in order (Kafka's own null-key spreading would not keep it). The partition list of a topic is read once and again after
  an error; the sink never creates a topic.
- **The record key** is the stream's `key` template, else the **device path** `Channel/Device` of the frame (the lead's "device or tag path": the device, so that a
  device's tags stay in order with one another, and `{{path}}` for the tag), else a script's own `key`. It is made by the shaper (`Shaper` now wraps the three
  levels and renders the key once per frame, `Message.record_key`), travels in the outbox envelope (`Envelope.record_key`) and is shown in the preview. The test
  message of the API (`POST /streams/{id}/test-publish`) carries it too (`StreamOp::TestPublish` has a `key`).
- **Topic** is a template checked after it is rendered (`a-z A-Z 0-9 . _ -`, at most 249, not `.` or `..`): a tag name cannot name another topic or put a
  `/` into one. The rendered topic is checked again before the send.
- **Check:** `streams_kafka` unit tests (murmur2 vectors, partition choice, record contents, classification of the broker's errors, dead letters for a stream
  that is gone and a bad topic, a missing login variable waits), the shape and preview tests, and `streams_kafka_e2e` (D-564).

### D-561 NATS sink: JetStream publish and acknowledgement only; `Nats-Msg-Id` makes a resend harmless
Status: built by the lead's instruction; owner to confirm at merge.

- **Client: `async-nats` 0.46** (Apache-2.0), `default-features = false, features = ["jetstream", "ring", "server_2_10"]` (no nkeys, kv, object store, service or
  websockets). 0.46 is the newest release whose `rust-version` (1.79) fits the workspace's 1.85; 0.53 needs 1.89. `cargo deny check licenses bans sources` passes
  unchanged.
- **There is no plain (core) publish, not even as an option.** It has no answer: the outbox would delete a message the server may never have seen, which is the
  one thing the outbox exists to prevent. Every message is published to JetStream and waits for the `PublishAck` of the stream that stores it. A subject that no
  stream captures gets "no responders" and **waits** (it is a missing stream, not a bad message), with the reason in the connection's status.
- **Each message is acknowledged before the next is published**, so the stream stores them in the outbox's order (publishing a batch and awaiting the acks
  afterwards would let message *n+1* be stored before a retried *n*). A message carries `Nats-Msg-Id: <stream>:<instance>:<outbox row id>@<frame time>` (the row
  ids never go back inside one outbox file: `AUTOINCREMENT`; the frame's time, to the millisecond, keeps the id unique if the file is deleted and the row
  numbers start over, which would otherwise make the server discard the first messages of the new file as repeats for two minutes), the same at every retry, so the server drops a repeat inside its duplicate window and a message whose acknowledgement was
  lost is not stored twice (`duplicate: true` in the answer counts as delivered). A key a shape chose is sent as `Opencap-Key` and is **not** the message id:
  a script's key is a tag path more often than not, and the server would silently discard every message after the first with it. A message's own `Nats-*`
  headers are not passed on (`Nats-Rollup: all` would purge a subject).
- **Subject** is a template checked after it is rendered (tokens, no wildcard, no space, not under `$`: a tag called `>` or `$JS.API.STREAM.DELETE.X` is a
  shape error) and again before the send. A message larger than the server's `max_payload` is a dead letter (the server would close the connection over it, and
  the message would block the head of the outbox for ever).
- **The connection** reconnects by itself; while it is down the message waits at once instead of holding the drain for a whole timeout. The last thing the server
  complained about (an authorization violation, a permissions violation) is added to the reason of a publish that gets no answer.
- **Durability, said in the docs:** the acknowledgement is the stream's write, not an `fsync` (JetStream syncs every two minutes by default); `sync_interval:
  always` and a replicated stream are the server's side of "a power cut loses nothing".
- **Check:** `streams_nats` unit tests (message id and header rules, classification, bad subjects, missing token variable), shape and preview tests, and
  `streams_nats_e2e` (D-564).

### D-562 What waits and what is a dead letter: unknown topic and refused login WAIT (a correction of the brief)
Status: built by the lead's instruction, with one deliberate difference; owner to confirm at merge.

- **The brief** said to treat unknown-topic and auth errors "as permanent per the existing classification". **The existing classification does not do that**: the
  HTTP sink waits on 401 and 403 ("so a rotated or mistyped token costs time, not data", D-439) and the SQL sinks wait on a missing table and a wrong
  statement; only what the target says about *the message* (a 4xx other than those, SQLSTATE class 22 and 23) is a dead letter. The new sinks follow what the
  code does. A message that is dead-lettered is gone when `dead_max` is passed (the rest are only counted), so a missing topic or a mistyped password that
  turned a backlog into dead letters would lose the data for something the operator can fix in a minute.
- **Waits** (Kafka and NATS): the brokers or the server are away, a timeout, a refused login or certificate, a topic that does not exist
  (`UnknownTopicOrPartition`, or not in the metadata), a missing right (`TopicAuthorizationFailed`, a permissions violation), no leader, too few in-sync replicas,
  a subject no JetStream stream stores, a full or failing stream, any error the sink does not know. **Dead letters:** Kafka `MessageTooLarge`,
  `RecordListTooLarge`, `InvalidRecord`, `CorruptMessage`, `InvalidTopicException`, `UnsupportedForMessageFormat`, `InvalidTimestamp`; NATS a message over the
  server's `max_payload` or JetStream's `STREAM_MESSAGE_EXCEEDS_MAXIMUM` (10054) and `STREAM_HEADER_EXCEEDS_MAXIMUM` (10097); both: a stream that is no longer in
  the project, a topic or subject that fails the check again at send time. The two lists are `refuses_record` and `refuses_message`, one line each, with tests
  that name every error on both sides: moving an error from one to the other is a one-word change.
- **The status says why:** the connection's `last_error` reads `kafka: ...` or `nats: ...` with the broker's own words ("the topic "x" does not exist on ...
  (create it; the sink creates none)", "no JetStream stream stores this subject", "Server error TopicAuthorizationFailed ...", "authorization violation").

### D-563 Kafka and NATS in the configuration: connections hold the addresses and the names of secrets, never a secret
Status: built by the lead's instruction; owner to confirm at merge.

- **Sinks** `{"type": "kafka", "connection", "topic", "key"?}` and `{"type": "nats", "connection", "subject"}`; **connections** `{type: kafka, brokers, tls,
  ca_file, sasl, user_env, password_env, timeout_ms}` and `{type: nats, servers, tls, ca_file, auth, token_env, user_env, password_env, timeout_ms}`. Unknown
  fields are refused, so there is no field a password or a token could be written to; the variable names are checked as names (a secret typed in their place is
  refused). A stream names a connection, never a host. The frozen schemas (`schema/project`, `node`, `poller`), the OpenAPI contract and the conformance
  fixtures follow (`node_connections_brokers`, `project_streams_brokers`, eleven invalid ones); the OpenAPI `SinkSpec` and the connection types of
  `GET /connections` now also list the SQL family, which they had missed.
- **Credentials never cross the network in the clear.** `sasl: plain` needs `tls: true` (SCRAM sends a proof, so it may run on a closed network without TLS);
  NATS `token_env` and `user_env` need `tls: true` or `tls://` addresses. This is stricter than MQTT and HTTP (which send a password or token over `mqtt://` or
  `http://` if asked) and the same kind of refusal as MySQL's: the load tells the operator what to set. TLS is off by default (a broker on a plant network is the
  usual case; SQL's default of on would refuse the common set-up), and verifies against `ca_file` or the system's authorities when on.
- `delivery.durable: false` is refused for both (the memory queue is the MQTT link's); the editor offers the two sink types with their own fields (topic and record
  key; subject), the connections of their type only, and checks a topic or subject that has no `{{ }}` hole before it is sent.
- **Not done:** NATS NKeys, credentials files and client certificates; Kafka client certificates (mTLS), Kerberos and OAUTHBEARER (rskafka has the last); batching;
  a private CA file for HTTP is another story (D-439).

### D-564 Kafka and NATS evidence: real brokers started by the tests; what ran, what did not
Status: built by the lead's instruction; owner to confirm at merge.

- **The brokers were real and were obtained here.** `nats-server` v2.15.4 was first built from its source (`git clone` of the tag through the session's
  git proxy, Go 1.24 with the toolchain download of the module), and the tests were then run again against the **official release binary** of the same
  version (`nats-server-v2.15.4-linux-amd64.tar.gz`, SHA-256 checked against the release's `SHA256SUMS`; that URL answers once the repository has been added
  to the session, the release page and the API do not); Apache Kafka 3.9.2 is the tarball from `archive.apache.org` (SHA-512 checked) on OpenJDK 21, one KRaft node. Both are started, killed and restarted by the tests themselves
  (`tests/common/brokers.rs`) on free loopback ports with their own data directories, or taken from `OPENCAP_TEST_NATS_URL` and
  `OPENCAP_TEST_KAFKA_BROKER` with stop and start commands (the SQL tests' way).
- **Skipping.** With no broker, a test prints `SKIPPED: no nats-server on this machine (...)` and returns; it does not fail and does not pretend to have run.
  `OPENCAP_TEST_REQUIRE_BROKERS=1` turns that into a failure: the CI job sets it. (The SQL e2e tests are `#[ignore]` and panic when run without a server;
  these are in the ordinary `cargo test` and skip, because the brokers are one binary away.)
- **What ran, with real output, against real brokers** (`cargo test -p opencap-engine --test streams_nats_e2e --test streams_kafka_e2e`, all passing):
  NATS: the outage test (server killed, engine killed meanwhile, server back: every value stored once and in order in two lives of the engine, a 400-byte
  message that the JetStream stream's `max_msg_size` refuses is a dead letter with the server's reason, every message has a unique `Nats-Msg-Id`); a
  subject with no stream waits and is delivered in order when the stream is made; the API's test message; TLS with an authority of the test's own and a token
  (a wrong token waits, none is a dead letter or stored, then the backlog is delivered). Kafka: the outage test (broker stopped with SIGTERM, engine killed,
  broker back: every value there in order, 0 repeats in 70 to 99 records over several runs, a 1.5 MB record refused with `MessageTooLarge` is a dead letter,
  every record keyed `Sim/S1` with `content-type` and `idempotency-key`); a topic that does not exist waits and is delivered when it is created; the API's
  test message with its key, and **six keys in a 7-partition topic land in the same partitions as with Kafka's own `kafka-console-producer.sh`**; SASL over TLS
  with SCRAM-SHA-256, SCRAM-SHA-512 and PLAIN against a SASL_SSL listener with the test's own authority, a wrong password waiting ("Sasl handshake failed: API
  error: SaslAuthenticationFailed") and the backlog delivered when it is right. A soak (`-- --ignored soak`): 50 counters at 10 Hz for 30 s, 15,050 messages,
  each tag in order, the outbox drained to nothing, the count of what the stream queued equal to what the broker holds (once each): both sinks; and at 300
  counters (3000 a second offered) Kafka sent about 1100 a second and NATS about 900, the outbox grew to 63,000 and drained after the stream was paused, 90,000
  messages stored once, in order, none lost. (Debug build, the broker and the engine on the same four cores.)
- **Also run:** `cargo test -p opencap-core -p opencap-streams -p opencap-api` (config, schema drift, conformance, OpenAPI drift), the engine's unit tests and
  `streams_e2e`; `cargo clippy --all-targets -- -D warnings` on the four touched crates; `cargo fmt --check`; `cargo deny check licenses bans sources` and
  `advisories` (both ok, `deny.toml` unchanged); the browser test `tests/ui/streams.js` in Chrome against the real engine (the editor offers the two sink types
  with their own fields and connections, refuses a Kafka topic with a slash and a NATS wildcard, saves and reloads both, shows the key in the preview).
- **A finding.** One soak run found the same counter value twice for a tag with two different message ids. The sink cannot make that (it sends a row once,
  with one id): it is the stream's resync after a lag of the tag bus (`Change::Lagged`, RFC 0006 section 4) while the machine was busy starting a JVM. The soak
  tests now separate the two: the same key twice is the sink's (a failure for NATS, a counted repeat for Kafka), a different key is the stream's.
- **NOT run, NOT verified.** (1) The `streams-brokers` job of `.github/workflows/rust-engine.yml` was written, not run: there is no runner here. It starts the
  brokers as processes, as the local runs did (the nats-server release binary and the Kafka tarball, each checked against its published sum, and the runner's
  JVM; its `curl`, `tar` and checksum lines were run here, only the YAML and the runner's environment are untested). (2) Redpanda, Kafka 4.x and Kafka with ACLs or a multi-broker cluster (leader moves, `min.insync.replicas`, `acks=all` with real replicas) were not
  tried; a produce of rskafka against Kafka 4 may fail on removed protocol versions. (3) NATS against a clustered or replicated JetStream stream, NATS with user and
  password (the token path was run; the user path has unit tests of the config and the variables only). (4) TLS for Kafka and NATS with a client certificate. (5) No
  run was longer than the 30 s soaks (ADR-0018 asks for a short soak: that is it). (6) The release build was not measured. (7) Windows: nothing here is
  platform-specific, but the tests start Unix processes (`#![cfg(unix)]`).
### D-580 OPC UA server at 100,000 tags: a measured gate, a shutdown race fixed, one slow service recorded
Status: built from the lead's task (ROADMAP "OPC UA server hardening", 100k-node scale); owner to confirm at merge.

- **What:** `north/opcua/tests/scale.rs` serves 100,000 tags (5 channels, 100 devices, tag groups, one tag in twenty scaled with
  `EURange` and `EngineeringUnits`) and runs the async-opcua client against it: start-up and address-space build time, a Browse of the
  whole tree paged with continuation points (225 Browse and 2 BrowseNext calls), TranslateBrowsePaths on 5,000 paths, one Read of
  10,000 nodes and a Read of every node, a subscription of 5,000 items and one of 100,000 items (40 subscriptions) while the store changes
  every tag every two seconds (notifications a second, the time from the store's update to the client's notification, how long a
  one-node Read waits meanwhile, process CPU), and memory from `/proc/self/status`. One JSON line is printed; bounds are asserted at
  about ten times the measurement (memory three to four times). `ten_thousand_tags` runs with `cargo test` (a debug build, about 7 s);
  the 100k tests are `#[ignore]`d and run one per process, in release (`gaps.md` has the command and the numbers, with the machine
  and the date). No server code was changed to meet them: at 100,000 nodes the server was already inside the bounds the task asked
  for (built in 0.3 to 0.4 s, 1.92 KB a node).
- **Found and fixed:** stopping the plugin could return `opcua: the server stopped on its own` as an error, because the shutdown token also
  ends the server and the loop's `select!` took the "server ended" branch when both were ready (the runtime logged an error at a clean
  stop). The branch now returns `Ok` when the shutdown token is cancelled. `tests/shutdown.rs` stops the plugin 40 times while values
  arrive; it failed in round 12 before the change.
- **Found, not fixed:** TranslateBrowsePathsToNodeIds is linear in the number of children of each folder on the path, per path: in a
  folder of 100,000 tags 200 paths take 12.9 to 13.6 s. The stack has no hook for the service in `InMemoryNodeManagerImpl`; a fix is a
  wrapper `NodeManager` around the tag manager (the pattern D-582 uses for the core one) that finds a child by the NodeId rule this server
  uses, which was not worth its surface for a service SCADA clients rarely use in bulk and that is slow only in a folder of tens of
  thousands of tags. The heavy flat-device test records the number.
- **Not shown:** a client over a network, a secure channel at this size, 250,000 tags, many clients at once. The numbers are of one
  4-vCPU VM, with the client in the same process as the server.
- **Check:** `cargo test --release -p opencap-north-opcua --test scale -- --ignored --nocapture --exact <name>` for each of the three
  heavy tests (three runs each, 2026-12-16, all inside their bounds), `cargo test -p opencap-north-opcua --test scale` (debug),
  `--test shutdown`.

### D-581 OPC UA server: the Eclipse Milo client (Ignition's stack) runs in CI, and was run here
Status: built from the lead's task (L1 of `docs/architecture/scada-compatibility.md`); owner to confirm at merge.

- **What:** `engine/north/opcua/tests/milo_client.rs` starts the server on a loopback port with policies `None` and `Basic256Sha256_SignAndEncrypt`
  (a `pki_dir`, the client's certificate copied into `trusted/` the way an administrator does), anonymous and one user from environment
  variables, and runs the existing Milo scenario client (`tests/scada/milo-client`, Milo `sdk-client` 0.6.16, EPL-2.0, Java 17, Maven; a
  separate process) as one JVM a scenario: `endpoints` (both endpoints, anonymous and user name tokens, the server certificate on the
  secure one), `connect` (anonymous on both, the user on the secure one, a wrong password refused on both; then a second client whose
  certificate is not trusted: refused on the secure endpoint, fine on `None`, its certificate waits in `rejected/`), `browse` two references
  a page (continuation points), `translate` (two paths and a miss: `BadNoMatch`), `read` over the secure channel (value, data type,
  `AccessLevel` and `UserAccessLevel` 1, `EURange`, `EngineeringUnits`, description, `BadNodeIdUnknown`), `subscribe` (both items changed),
  and `write` on both channels (`BadNotWritable`, value unchanged). It prints `milo-report: {...}` and writes the same JSON to
  `OPENCAP_MILO_REPORT`. The client got two options for this: `--anonymous true` and a PEM key (`--key`, PKCS#1 or PKCS#8, read with
  BouncyCastle, which Milo already depends on), because async-opcua writes its key as `private/private.pem`.
  `.github/workflows/opcua-clients.yml` has a `milo` job beside the open62541 one (Java 17 and Maven are on the runner image, so no
  `setup-java` action whose pinned hash could not be looked up here; the Maven repository is cached; `OPENCAP_REQUIRE_OPCUA_PEER` makes
  a missing client fail), and `docs/ci.md` lists it.
- **Run here:** Java 21 (OpenJDK) and Maven 3.9.11, `mvn -B -q -f tests/scada/milo-client/pom.xml package` (Milo 0.6.16 from Maven
  Central), then `OPENCAP_REQUIRE_OPCUA_PEER=1 cargo test --release -p opencap-north-opcua --test milo_client -- --nocapture`: passed in 17.6 s,
  2026-12-16. Milo reported `0x80210000` (`BadIdentityTokenRejected`) for the wrong password on both endpoints and `BadNotWritable` for the writes.
  The GitHub job itself has not run (Java 17 from `JAVA_HOME_17_X64` and the runner's Maven are assumptions from the runner image).
- **Found on the way:** both client tests looked for their binary at `../../tests/scada/...` from the crate (`engine/tests/scada`, which does
  not exist; it is `../../../tests/scada`): CI sets the variable, a local run did not find it. Fixed in both. The open62541 test expected
  50.0 for the scaled tag `Level` where the store holds 500 (a driver scales before the store; the server serves the store's value, as Milo
  shows): corrected to 500.0. That test has still not run against the real open62541 client.
- **Not done:** Milo's `reconnect` and `deadband` scenarios (in the client, no Rust driver yet), Aes128 and Aes256 policies with Milo, a
  user certificate (X.509 token) with Milo, TLS-level checks of what Milo negotiates.
- **Check:** the run above; `tests/milo_client.rs` fails (not skips) with `OPENCAP_REQUIRE_OPCUA_PEER` set and no client.

### D-582 OPC UA Alarms and Conditions: built read-only (the build D-523 asked for), with what the stack could not do worked around
Status: built from the lead's task (ROADMAP "OPC UA server hardening"); owner to confirm at merge. Replaces the "not built" of D-523 and D-402.

- **Decision.** The alarms of the node are served as OPC UA events, read-only. D-523's smallest honest build, as written: (1) a
  retained-condition table (`north/opcua/src/conditions.rs`, `Conditions`), (2) `ConditionRefresh` and `ConditionRefresh2`, (3) live
  `AlarmConditionType` events on change, (4) tests with two client stacks; no `Acknowledge`. The server does not ship events without the
  refresh: the three go together or none (the check D-523 named: a client that connects after an alarm went active must get it).
- **The feed.** `opencap_alarms::Service::subscribe()` is new: a `tokio::sync::broadcast` of every history row the service commits
  (`commit` and the acknowledgement), 1,024 deep, and the only change to the alarms crate (it reads the tag store and has no write path;
  its dependency test passes). The OPC UA plugin takes `with_alarms(service)` (the engine passes it in `restart_opcua`), takes the
  receiver, then fills the table from `Service::standing()` (a receiver first, so nothing falls between). A row becomes an event only if it
  changes what the table holds (so the periodic check and the stream never both say a thing); every 2 s, and on a lagged receiver, the
  table is checked against `standing()` and the differences are events. That is what makes a standby node, whose alarm state is copied in
  with `replace_state` and no rows, show its alarms (RFC 0003 R5), and what recovers from a missed row.
- **Events.** `Retain` = the alarm is active or not yet acknowledged; a cleared and acknowledged, removed or disabled alarm is one more event
  with `Retain` false and leaves the table. The notifier of an event is the device folder of the alarm's tag (the stack also delivers it to
  monitors on the Server object); the folder gets `EventNotifier = SubscribeToEvents` only when alarms are served. `SourceNode` is the tag's
  variable (the NodeId rule `<folder>.<tag>`; a first version kept a table of every tag, which cost 20 MB at 100,000 tags and was dropped, the 100k test showed it). EventIds are 16 bytes (boot time, counter). The event type is a struct of this crate (`ConditionEvent`) that implements the
  stack's `Event` trait: the generated `AlarmConditionType` has no `ConditionId` and answers nothing for a `TwoStateVariable` value.
- **`ConditionRefresh`.** A `Call` is given to the first node manager that owns the method's NodeId, and the core namespace's manager answers
  `BadNotSupported` to a method it does not know, so `WithConditions` wraps the core manager (it builds it with the stack's own builder, and
  delegates the other 29 methods of `NodeManager` unchanged) and is registered first. It answers the five methods below and `ConditionRefresh`
  itself: for each event monitored item of the named subscription (of the calling session only; `BadSubscriptionIdInvalid` otherwise) it
  queues `RefreshStartEvent`, the retained conditions in the scope of the item's node (the Server object: all; a device folder: its own),
  `RefreshEndEvent`, with the public `Subscription::notify_event`, so that only that subscription sees them. **A full event queue drops its
  oldest event without a signal** (read in `monitored_item.rs`), so the replay is given a queue's worth at a time and only into an empty
  queue: the first batch inside the call, the rest by a task that polls every 50 ms and gives up after 60 s. The test refreshes 150
  conditions into a queue of 20 and gets 152 events. Live events have no such pacing: a burst bigger than the client's queue loses events for
  that client, which the stack does not report and the client repairs with a refresh (gaps.md).
- **The ConditionId select clause.** The standard way for a client to ask for the `ConditionId` (the `NodeId` attribute of `ConditionType`,
  an empty browse path) is rejected by the stack's filter validation, which then *drops* the clause, shifting every later field in the
  event; a test shows the shift (12 fields where 13 were asked). `init` registers the three condition types in the type tree with an empty
  path and a made-up property id.
- **Refused.** `Acknowledge`, `Confirm`, `AddComment`, `Enable`, `Disable` are `BadUserAccessDenied` for every user, whatever the object:
  acknowledging changes a record, which is a write path (ADR-0008, RFC 0002 phase 2), not an OPC UA method. Nothing changes.
- **Not done** (gaps.md has the list): condition instances as address-space nodes (the `ConditionId` names none), limit alarm types,
  `ConfirmedState`, branches, shelving and suppression, event history, `HasNotifier` references, the overflow event, a status line for the
  conditions on the settings page.
- **Check.** `tests/conditions.rs` (6 tests, async-opcua client), `tests/milo_client.rs` (Milo over `Basic256Sha256SignAndEncrypt` with a user: the
  refresh delivers the alarm that was active before it connected, 13 fields including the ConditionId, then the acknowledgement and the
  clearing as live events), unit tests in `conditions.rs` (6), `opencap-alarms` `tests/service.rs`. Not run: open62541 (no build here), a real
  Ignition or UaExpert.


### D-610 North socket servers report their own status: one shared handle, counters of answered, refused and refused commands
Status: built from the lead's task (the "status API" that D-517, D-530 and D-540 to D-545 listed as not done); owner to confirm at merge.

- **What.** The Modbus TCP server, the IEC 60870-5-104 server and the DNP3 outstation (all north, read-only, off by default) had no status: an
  operator could not see whether one listens, on which port, who is connected, how many points are mapped, what was answered and refused, or why
  one failed to start. Each now has a status handle made before the server starts and shared through an `Arc` like `OpcUaStatus`
  (`ModbusStatus`, `Iec104Status`, `Dnp3Status`); a server that cannot start is still described, with its error. The part all three share is
  `opencap_north::server_status::ServerStatus` (listening and since, the address the socket is really bound to, the points and the map entries
  that did not resolve, the connection table, the totals, the last error), and each server adds its own counters. The older public fields
  (`bind`, `mapped`, `skipped`, `counters`, `refusals`) stay, so the existing tests are unchanged.
- **Hot path.** Every counter is an atomic (a request costs a few relaxed adds and one Prometheus counter increment); the only lock besides the
  last error is the table of open connections, taken when a connection opens or closes and when the status is read, and never held across an
  await. A connection is registered by `ServerStatus::open`, which returns a guard that removes it when dropped, so a task aborted at a stop or a
  reload leaves nothing behind (the earlier `active` counters were decremented after the loop and would not have been). At most 100 connections
  and 100 unresolved entries are listed (`MAX_LISTED`); the counts are complete (`connections.current`, `points.unresolved`, `truncated`).
- **What a request is counted as.** `requests.answered` is a request answered with data; `requests.refused` is one that was refused;
  `requests.refused_commands` is counted **inside** `refused` (every refused control, command or write is also a refused request, so `answered +
  refused` is every request) and in its own series, so a SCADA that starts sending writes shows at once. Modbus: an exception response is a
  refusal, and a write function code (05, 06, 15, 16, 21, 22, 23) is a command; another unsupported function code is refused but is not a command;
  exceptions are also counted by code. IEC 104: interrogations and reads are answered; a command, set point, clock synchronisation and the like is
  a refused command (cause 7 with P/N); any other negative answer (unknown station, object, cause or type) is refused and is not a command.
  DNP3: READ, CONFIRM, DELAY_MEASURE, the clearing of IIN1.7 and the link-layer frames the outstation answers are answered; every request refused
  with an IIN or a control status is refused, and WRITE, SELECT, OPERATE, DIRECT_OPERATE(_NR), the freezes and the restarts are commands (unsolicited
  reporting, class assignment, file, application and authentication functions are refused but are not commands); refusals are also counted by
  function code. IEC 104 adds the STARTDT state per connection, interrogations, spontaneous ASDUs and objects; DNP3 adds the master's link address
  and the events waiting per connection, and events buffered, confirmed and overflowed (the event buffer now counts what it takes in and what a
  master confirms).
- **Errors.** `last_error` and `last_error_at` hold either why the server did not start (a **start error**: the port is taken, the settings are
  refused; it is cleared when the server listens) or the last thing that went wrong while it ran (a frame that is not the protocol, a link error, a
  response the master does not read, a failed `accept`; it stays until another replaces it). The node's supervisor makes a new server every time it
  restarts a failed one, so the new status inherits the start error of the old until it has listened: the page does not flicker between "failed"
  and "no error".
- **Not done.** No settings can be changed from the page or the API (they stay in `node.yaml`, as the lead asked); no per-point counters; the
  system tags (`_System._North.<server>.*`) are not extended to these servers (the system-tag specification lists `modbus_server` and not
  `iec104_server` or `dnp3_server`, and the conformance vectors would change with it).
- **Check.** `cargo test -p opencap-north --lib server_status` (7), the status tests of each server (`north/modbus/tests/server.rs`, `north/iec104/tests/status.rs`,
  `north/dnp3/tests/server.rs`): listening, points and the reason an entry did not resolve, connections listed and removed, every counter above after
  real traffic with exact byte counts, a connection turned away, a port that is taken, a server that is off.

### D-611 Where the status is read: three routes, one list, `/health`, `/metrics`
Status: built with D-610; owner to confirm at merge.

- `GET /api/v1/modbus-server/status`, `/api/v1/iec104-server/status` and `/api/v1/dnp3-server/status` answer for any authenticated role, as
  `/api/v1/opcua-server/status` does (`EngineView::north_server_status`; the routes are in `opencap-api/src/north_api.rs` and each has its own literal
  path, so the drift test against `api/openapi.json` sees it); a write method finds no route (403 for a viewer and an operator, 405 for an admin).
  `GET /api/v1/north-servers` returns `{items: [...]}` for `opcua`, `modbus`, `iec104` and `dnp3` in that order, each with `name`, `enabled`,
  `running`, `port`, `connections` (OPC UA: sessions), `points` and `last_error`. A server that is off, or one this node has not started (a standby
  node starts none), answers with its settings, `running: false` and zeros, not a 404.
- `/health` gets `north_servers: {opcua, modbus, iec104, dnp3}` with `enabled`, `running` and `connections` (the Health schema in `api/openapi.json` has the
  new property; the `status` of `/health` is unchanged: a server that failed to start already makes it `degraded` through `north_failed`).
- `/metrics`, named like the OPC UA ones: `modbus_server_connections`, `iec104_server_connections`, `dnp3_server_connections`; `<kind>_server_points`,
  `<kind>_server_running`; `<kind>_server_requests_total{result="answered"|"refused"}`, `<kind>_server_refused_commands_total`,
  `<kind>_server_connections_total`, `<kind>_server_connections_refused_total`, `<kind>_server_bytes_total{direction="in"|"out"}`. The series are registered when the
  node starts, so a disabled server shows zeros rather than nothing; a restart of a server makes new counters in the same series, which count on from
  the old ones (they are Prometheus counters), while the status route starts again from zero.
- **Check.** `engine/crates/opencap-api/tests/north.rs` (roles, 404, the list's order, no write), `openapi_drift.rs`, and the engine end-to-end tests that start a real node:
  `modbus_server_e2e.rs` (new), `iec104_server_e2e.rs` and `dnp3_e2e.rs` (extended): status after raw-frame traffic, the summary, `/health`, `/metrics`, and a port that
  is taken (the status says why, and the server runs once the port is free, started by the supervisor).

### D-612 The North servers page: a top-level tab beside OPC UA Server, a card per server, read only
Status: built with D-610; owner to confirm at merge.

- **Where.** A tab of its own, **North servers**, next to **OPC UA Server** in the top navigation and in the tree (`#/north`), because that is where an operator looks for
  the OPC UA server's status; the Config tab is the engine's configuration and the Dashboard is the devices. The OPC UA server keeps its page (it has settings and
  certificates) and shows on the new one as a line with a link. The page is `engine/ui/northservers.js` (a mixin like `opcuaserver.js`), a section of `index.html` and the
  `north.*` strings of `i18n/en.json`; no inline script or style, no string outside the table.
- **What.** A card per server: the state (*Listening*, *Not running*, *Off*, *Failed to start*), the start error in red, the address and port, the points (mapped, not resolved, with a
  table of the entries that did not resolve and why), the connections against the limit, the counters, what the protocol counts by kind (Modbus exceptions by code, DNP3 refusals by function
  code), the connection table (client, since, requests, refused, commands refused, bytes; IEC 104 adds the data-transfer state and the queue, DNP3 the master address and the event buffer) and a
  link to the documentation page. The page says that the servers are read-only and that their settings are in `node.yaml`. It polls the three status routes every 2 seconds.
- **Link.** The documentation link points to the published site (`https://openscada-projects.github.io/opencap/northbound/<page>/`, the `site_url` of `mkdocs.yml`) and opens in a new tab: the
  UI's own `rich` markup allows only links inside the UI, and the documentation is not served by the engine.
- **Check.** `tests/ui/north_servers.js` (added to `tests/ui/run_all.sh`), against a real engine with the three servers enabled on a simulator device: the cards, the ports, the unresolved
  entry, the DNP3 port taken by the test (the card says it failed, in red, with the port and the reason), a raw Modbus read and write, an IEC 104 STARTDT, interrogation and command, a DNP3 link
  frame, read and write of the time, each moving the connection count and the counters, the port freed and the outstation listening with no error, a viewer reading the page, the pseudo language
  (every visible string comes from the table) and no console or CSP error. The Rust discipline test `ui_strings.rs` covers the new file.

### D-613 What the status work was and was not tested against
Status: recorded with D-610.

- **Run here, and passed** (debug builds, one 4-vCPU VM): the unit tests of the shared handle; the status tests of the three servers; the API tests; the engine end-to-end tests above; the browser test
  `tests/ui/north_servers.js` in Chrome (Playwright), English and the pseudo language.
- **Not run:** a commercial SCADA client against the new numbers; a load test of the counters (a few atomics per request were chosen for the hot path, not measured); the browser test in CI
  (`run_all.sh` lists it, the GitHub job has not run it); the page with more than 100 connections (the cap is tested on the handle and the API shape, not in the browser); the page on a standby node (it shows the
  servers as not running there, which is true, and says nothing about the pair).
### D-600 OPC UA TranslateBrowsePathsToNodeIds answered from an index of a big folder's children: 13.8 to 15.7 s becomes 78 to 119 ms for 200 paths into 100,000 tags
Status: built from the lead's task (the one slow service D-580 recorded); owner to confirm at merge. Replaces the "Found, not fixed" of D-580 and bug 10 of `docs/northbound/opcua-server/gaps.md`.

- **What was slow.** The stack's in-memory node manager resolves a path element by walking every forward reference of the node, looking each
  target up and comparing its browse name (`translate_browse_paths` in async-opcua 0.19, `node_manager/memory/mod.rs`): 61.5 ms an element in
  a folder of 100,000 tags, measured in isolation. 200 paths `Line0.PLC0.T<n>` took 13.8 to 15.7 s (four runs, 2026-12-17; 12.9 to 13.6 s on
  2026-12-16). A SCADA that resolves its tag list by path (Ignition, WinCC) does this at connect time.
- **What was built.** `north/opcua/src/translate.rs`: `IndexedTags` wraps the stack's tag node manager (the pattern `WithConditions` uses for the
  core one, D-582) and answers `TranslateBrowsePathsToNodeIds` itself; the other 29 services go to the stack's node manager unchanged.
  `step` is the stack's per-element loop over owned values, with one change: a forward element with a browse name, from a node that has 32 or
  more forward references, is answered from `Children`, the node's references grouped by the hash of the target's browse name. It is built the
  first time a path goes through the node (from the address space at that moment, under the read lock the request holds), kept in a table
  and dropped by `invalidate()`, which `serve` calls after the devices are added and every node management service calls after it runs (the
  stack refuses those for this node manager; if it ever does not, the index follows). A build that raced with an invalidation is used for its
  own request and not kept (a generation counter).
- **Why the answer is the stack's answer** (the requirement: no answer changes). (1) The index is keyed by the hash of the browse name and each
  candidate is **verified against the node** (it exists and its browse name equals the one asked for), so a collision or a stale entry cannot
  answer. (2) It holds every forward reference whatever its type, and the element's `ReferenceTypeId` and `IncludeSubtypes` are tested with the
  stack's own test (`is_subtype_of`, or equality) at lookup time, so a node linked by two types is one target, a type that is not a subtype does
  not match, and a null type admits everything. (3) The references to a node this manager does not hold, in a namespace it does not own (the
  `HasTypeDefinition` of a folder to `FolderType`), are kept apart and returned with the name still to be matched, as the stack does, so
  `Objects/.../G/FolderType` reached by any reference still resolves through the core node manager. (4) A null browse name (the service layer
  refuses it before the node manager is asked), an inverse element and a node with fewer than 32 references run the stack's loop, copied.
  (5) The rest of the stack's function (the unmatched-browse-name handshake with the node manager that owns an external node, the depth
  bookkeeping) is copied line for line. A first design, a `<parent>.<name>` NodeId rule (D-580's suggestion), would have made the answer depend on
  how this server names nodes; the index does not.
- **How it is checked.** `tests/translate.rs`: two servers over the same tags, one with the index and one built `without_path_index()` (the
  stack's own function), asked 49 paths in one call and then one at a time; every status code and every target must be equal, and the
  answers a SCADA relies on are asserted by value. Unit tests in `translate.rs` compare `step` with and without the index for 17 browse names
  x 9 reference types x both `IncludeSubtypes` x both directions from each of the 293 nodes of a plant (179,316 questions), for whole paths, for
  the foreign reference, for a candidate under another name's hash (the table is tampered with), for a node deleted after the index was
  built, and for `invalidate`. Four mutations were tried and each is caught (a reference-type test that always admits, no verification, the
  foreign references dropped, no duplicate rule): the unit tests catch all four, the live test the first and the third. The Milo client (Ignition's stack,
  `tests/milo_client.rs`, D-581) passes against the wrapped manager.
- **Measured** (4-vCPU Xeon 2.30 GHz VM, rustc 1.97.0, release, 2026-12-17; `tests/scale.rs` `one_flat_device_of_a_hundred_thousand_tags`, 200 paths in
  one call): the stack's walk **13.8 to 15.7 s** (`OPENCAP_SCALE_PLAIN_TRANSLATE=1`, four runs); the index **78 to 119 ms** (six runs), the build of the
  folder's index included (72.6 ms in isolation, 695 ns a lookup after it); the index of 100,001 references holds 14.3 MB (143 bytes each); the
  process at "server up" is unchanged (292 MB), because nothing is built until a path goes through the folder. The default test
  (`two_hundred_paths_into_a_flat_device_of_ten_thousand_tags_are_fast`, a debug build) takes 200 paths in about 50 ms (8 ms for the next request) against
  4.5 s for the stack's walk, with a bound of 2 s that a slow runner passes and the walk does not in a debug build; in a release build the walk of 10,000 tags
  takes 0.5 to 0.6 s (three runs) and the index 42 to 48 ms, so the 2 s bound is a debug-build bound (CI runs `cargo test` in debug) and the
  100,000 test, bounded at 1.5 s, is the release one.
- **Not done.** An index of the inverse direction (no node of this address space has thousands of inverse references); an index of the whole
  address space built at start (the folders that are never asked about cost nothing now); a bound on the memory of the table (it is bounded by the
  address space: at most one entry per reference of a folder of 32 or more).
- **Check.** `cargo test -p opencap-north-opcua` (all 17 test binaries, debug, passed 2026-12-17), `cargo test -p opencap-north-opcua --test translate`,
  `cargo test --release -p opencap-north-opcua --test scale -- --ignored --nocapture --exact one_flat_device_of_a_hundred_thousand_tags` (with and
  without `OPENCAP_SCALE_PLAIN_TRANSLATE=1`), `cargo test --release -p opencap-north-opcua --lib index_of_100k -- --ignored --nocapture`,
  `OPENCAP_REQUIRE_OPCUA_PEER=1 cargo test -p opencap-north-opcua --test milo_client`; `cargo clippy -p opencap-north-opcua --all-targets -- -D warnings`.

### D-601 A reset action for the persisted totalizer: `POST /api/v1/derived/{id}/reset-total`, admin, audited first, written to the state file at once
Status: built from the lead's task; owner to confirm at merge. Replaces "Not done: a reset by API or UI; presetting a total" of D-571.

- **What it is.** `POST /api/v1/derived/{id}/reset-total` puts a totalizer's total back to 0, or to the `value` of an optional body (`{"value": n}`, any finite
  number, negative included; no body and `{}` are 0). Admin only (the ordinary rule for a POST), audited as `derived.reset_total` with the previous total and the new one, and
  the record is written **before** anything is changed (the rule of the outbox and stream actions: if the log cannot be written, 503 and nothing happened). The
  answer is `{id, previous, value, persists, saved}`. 404 for an id the running configuration does not have (a tag created on disk and not yet
  reloaded is not there, as for streams), **409** for a tag that is not a totalizer (a permanent property of the tag, so a conflict of the request with
  the resource, not a malformed request), 422 for a body that is not `{}`/`{"value": number}` (an unknown field is refused, so `{"total": 5}` is not a silent reset to
  0) or a `value` that is not a finite number, 500 if the total was reset and the state file could not be written. The UI has **Reset total** on a totalizer's row
  (it asks first, with an optional new total); `openapi.json` documents the route (the drift test passes).
- **No `If-Match`, and not a project edit.** The other `/api/v1/derived` writes change `project.json` and carry the config revision. A total is not in the project: it is
  the node's running state, like a stream's pause or an outbox purge, which take no `If-Match` either. So the route is also exempt from the standby refusal (`is_project_edit`):
  a standby copies the project, not the totals, and each node keeps its own total (D-571), so the operator of a pair resets the node that holds the total he means,
  and both if he means both. This is stated in the docs; synchronising the totals stays "not done".
- **Where it is done.** `opencap-streams::derived::state::reset_total(totals, spec, value)` sets the total in the same `TotalStore` the running tags and the state
  file's writer share, under the fingerprint the tag keeps (an entry that does not exist yet, a restart before the first evaluation, is made; the total of another
  definition is replaced, as the next evaluation would), keeps `last_reset` (a reset input that is high stays a level), and clears the last evaluation time and
  rate, so that **the stretch since the last evaluation is not added to the new total and the tag reads exactly the number set**, then counts on. The runtime
  (`Runtime::derived_reset_total`) looks the spec up in the running configuration, audits, resets, asks the task to evaluate the tag now (`DerivedShared::poke`: a
  `Notify` and a set of ids, so that a totalizer on `on_change`, which would show the reset only at its next input change, shows it at once) and calls the writer's
  `Persister::save` (kept in `DerivedRun::persister`): the same atomic write as the periodic one (temporary file, `fsync`, rename, `fsync` of the directory), made
  before the answer. A total with `persist: false` is reset in memory and `saved` is false.
- **Tested.** 6 unit tests in `derived/tests.rs` (reset to 0 and to a value and negative; a tag that is not a totalizer or a number changes nothing; no state yet and another
  definition's state; a reset input held high; the state file has the reset and the next process continues from it, a non-persisting total is not written; the task shows
  the reset of an `on_change` totalizer at once and counts on), 2 API tests in `opencap-api` (viewer and operator 403, the three empty bodies, a value, a negative value, seven
  refused bodies, 404, 409, 500, 503 when the audit log is a directory, the 5 audit records, and `is_project_edit`), the engine test
  `derived_e2e::a_reset_total_is_audited_written_at_once_and_continued_by_the_next_start` against a real engine (an hour between periodic writes, so only the reset can have written the
  file: it holds exactly 1000.0 before the answer is read, the tag shows and counts on from it, a SIGKILL and a start continue from 1000, a non-persisting total is not in the
  file and begins again, the audit record names `ada` and the chain verifies, no body goes back to 0), and the browser test `tests/ui/derived.js` (Reset is only on the totalizer's row, asks
  first, refuses a preset that is not a number, restarts the total from 0 and from 5000, the state file holds 0 and 5000 at once, the audit log, the API), run with Chrome via Playwright.
- **Not done.** Synchronising a reset (or any total) to the other node of a pair; a reset by schedule (an hourly or daily total that restarts by itself: use the reset input
  with a derived tag, or a tumbling window); a history of resets beyond the audit log; an undo (the previous total is in the audit record and the answer).
- **Check.** `cargo test -p opencap-streams -p opencap-api`, `cargo test -p opencap-engine --test derived_e2e`,
  `PW_CHANNEL=chrome NODE_PATH=/opt/node-tools/node_modules:/usr/local/lib/node_modules_global node tests/ui/derived.js <engine binary> <shots dir>`; clippy on the three crates.

### D-602 TLS for the MySQL and MariaDB stream sink: the operating system's trust store, `ca_file`, `trust_server_certificate`; an empty stand-in for `webpki-roots`
Status: built from the lead's task; owner to confirm at merge. Replaces "MySQL/MariaDB sink has no TLS" in `docs/known-gaps.md` and "no TLS for now" in `docs/architecture/oss-reuse.md`. `deny.toml` is unchanged.

- **The problem.** `mysql_async` 0.36 (and 0.37, the newest) has two TLS features: `native-tls-tls` and `rustls-tls`. The second depends on `webpki-roots`, the
  Mozilla list of authorities as data, published under `CDLA-Permissive-2.0`, which ADR-0007 and `engine/deny.toml` do not accept; the library builds its default
  root store from it. That is why the sink refused `tls: true` (D-561 time). The library has no other way to give its rustls connector a root store than through its `SslOpts`.
- **What was built.** `tls: true` (the default of a `mysql` connection) now works, with `ca_file` (a PEM file of one or more authorities, or one DER certificate) and
  `trust_server_certificate`, with the semantics and names of the SQL Server sink: with `ca_file` the server is verified against **only** that file (a private
  authority replaces the system's, as for PostgreSQL and SQL Server); without it against the **operating system's trust store** read with `rustls-native-certs`
  (already a dependency, used by the HTTP, Kafka and PostgreSQL connections; certificates rustls cannot parse are left out); the server's **name is checked against
  `host`**; `trust_server_certificate: true` encrypts and verifies nothing (a test server); the two are refused together and each is refused with `tls: false`, at load, with
  the SQL Server's messages; `tls: false` still gives plain TCP, on purpose. A server that does not offer TLS makes a `tls: true` connection fail, never fall back.
  The library is told never to use its own list (`with_disable_built_in_roots(true)`) and is handed the roots as DER (`tls_options` in `streams_mysql.rs`, a pure function:
  the store is a parameter, so the unit tests do not depend on the machine). One library behaviour found and worked around: it builds its certificate verifier before it
  looks at `accept_invalid_certs`, and the verifier refuses an empty root store (`NoRootAnchors`), so `trust_server_certificate` failed with every handshake until the
  connector was given one placeholder authority that signs nothing (`streams_mysql_placeholder_root.der`, EC P-256, its key was not kept).
- **How the licence gate is met without an exception.** `webpki-roots` is replaced, by `[patch.crates-io]` in `engine/Cargo.toml`, with a workspace crate of that name that is an
  **empty list** of trust anchors (`engine/vendor/webpki-roots-empty`, version 0.26.99, Apache-2.0, `README.md` says what it is and that it must stay empty). Both
  registry crates (`webpki-roots` 0.26.11 and its 1.0.12 core, CDLA-Permissive-2.0) leave `Cargo.lock`, so the Mozilla list is neither in the dependency graph nor in
  the binary, and a dependency that used `TLS_SERVER_ROOTS` for real would trust no server (fail closed). `cargo deny check licenses bans sources` and `cargo deny check
  advisories` pass with `deny.toml` as it was (run 2026-12-17). New crates in the tree from the feature: `rustls-pemfile` and the connector's `tokio-rustls`/`rustls`
  that were already there; nothing else.
- **Alternatives, and why not.** (1) `native-tls-tls`: no licence problem, and the platform's own store, but on Linux it is OpenSSL, which the engine does not link today
  (a runtime dependency of the binary and of the Docker image's `debian:bookworm-slim`, and an `arm64` cross build in `Dockerfile` that would need OpenSSL for arm64 or
  a vendored build); not tried here, and the rest of the node is rustls with ring. (2) A `[[licenses.exceptions]]` for `webpki-roots` (as `desktop/deny.toml` has): refused by the
  task, and the data would be in the binary unused. (3) Patching `mysql_async` itself: a fork of the whole library to carry. (4) A TLS-terminating proxy in the process: the
  upgrade is inside the MySQL handshake. The cost of the choice: a stand-in crate under another crate's name, documented in four places, to be removed when the library
  has a rustls feature without `webpki-roots` (the 0.37 line still has none).
- **Tested.** A **real MariaDB 10.11.14** (installed from Ubuntu 24.04 with `apt-get`, run as an unprivileged process by `tests/scada/mariadb-tls-server.sh`, with a throwaway authority, a
  server certificate that names only `localhost`, and a user the server accepts only over TLS), against a real `opencap-engine run`:
  `streams_mysql_e2e::tls_is_verified_against_a_ca_file_or_the_system_and_trusted_only_on_request`, 8 cases, 27.9 s: the default (TLS, system roots) refuses the private authority
  (`invalid peer certificate: UnknownIssuer` in the connection's status, nothing written); another authority's `ca_file` is refused; the right `ca_file` writes every row, in order, once;
  the right authority with `127.0.0.1` (a name the certificate does not have) is refused; `trust_server_certificate` writes; a missing `ca_file` is named in the status; `tls: false` is
  refused by the server ("Access denied": it is what makes the rows above an encrypted channel). The existing outage, kill and refused-row test
  (`a_stream_writes_every_message_once_...`, `tls: false`) was run against the same server with the script's `stop` and `start` and passed (12 s). Unit tests: 5 in `streams_mysql.rs`
  (the connection options for each setting, a PEM bundle and a DER file, an empty store, a missing, empty, garbled or key-only `ca_file`), config unit tests, 3 invalid and 1 valid
  conformance fixtures (`node_connections_sql.json` also drives the schema drift test; `schema/node.schema.json` and `poller.schema.json` list `trust_server_certificate`).
- **CI.** `.github/workflows/rust-engine.yml`, job `streams-sql-servers`: the existing MariaDB step now runs only the outage test, and a new step installs `mariadb-server`, denies the
  package its own start (`policy-rc.d`), starts the TLS server with the same script on port 3307 and runs the TLS test. A service container cannot be given certificates, so it is
  a second server. **Not run on GitHub**: the script and the test were run here, the step's YAML and the runner's packages, `PATH` and AppArmor are assumptions (the `apparmor_parser -R` line
  is a guess at what a runner needs). The TLS test skips (passes with a message) when `OPENCAP_TEST_MYSQL_TLS_CA` is not set.
- **Not verified.** MySQL 8 or MariaDB 11 (the CI container of the other MariaDB step is `mariadb:11`; only 10.11.14 was run), a server that requires a client certificate
  (`REQUIRE X509`; the library supports a client identity, the sink does not offer it), Windows or macOS (the store is the system's through `rustls-native-certs`, as for the other
  sinks), a TLS 1.2-only server, a certificate chain with an intermediate, an expired certificate, the OS store of a machine with a corporate authority, and a UI field (the
  connections are in `node.yaml` only; the editor lists them and has no TLS field for any of the SQL sinks).
- **Check.** `tests/scada/mariadb-tls-server.sh start <dir> 3307`, `. <dir>/env`, `cargo test -p opencap-engine --test streams_mysql_e2e tls -- --ignored --nocapture`;
  `cargo test -p opencap-core -p opencap-engine --bin opencap-engine streams_mysql`; `cargo deny check licenses bans sources`, `cargo deny check advisories` in `engine/`.
### D-620 MQTT outbox drain: a sliding window instead of stop-and-wait, so one late PUBACK no longer holds the whole window
Status: built from the lead's design (an architect's measurement, 2026-12-16); owner to confirm at merge.

- **The problem (measured by the architect).** The drain sent a window of 32 messages (QoS 1), then waited for every PUBACK before the next
  window. Against Mosquitto at its defaults (`set_tcp_nodelay` false) the last PUBACKs of a window wait in the broker's Nagle buffer for the
  client's delayed ACK, about 40 ms, so 32 messages took about 44 ms: about 720 messages/s, at 0.4 cores. The same engine reached 8,094
  msg/s once the stall was removed on the broker side; bare rumqttc with a sliding window of 32 did 35,000 msg/s against the same broker;
  SQLite was not the limit (a peek and delete of a window about 220,000 msg/s, an insert 27 us).
- **What.** (1) `TCP_NODELAY` on the client connection (`NetworkOptions::set_tcp_nodelay`; rumqttc 0.25.1 leaves it off), and a note in
  `docs/northbound/index.md` that `set_tcp_nodelay true` in `mosquitto.conf` removes the stall for any client (Mosquitto 2.0.18 accepts it).
  (2) A **sliding window** (`Pipe` in `opencap-north/src/mqtt.rs`): up to `mqtt.max_inflight` messages handed to rumqttc and not yet
  acknowledged; every acknowledgement frees a slot, which is refilled at once from the outbox (`StoreAndForward::peek_after(cursor, n)`:
  `WHERE id > ? ORDER BY id LIMIT ?`, with the same `paused` and `held` rules as `peek_drain` and the same filter on the degraded memory
  queue); volatile messages (non-durable streams) take the slots still free after the rows, as before.
- **Order and deletion.** The window is a deque in send order. `Outgoing::Publish(pkid)` is assigned to the first slot that has no packet id
  (QoS 0 slots are done at that event; a message refused locally, too large or a topic the client refuses, takes a slot that is done on
  arrival and has no event); `PubAck(pkid)` or `PubComp(pkid)` marks that slot. Only the **contiguous acknowledged run at the front** leaves
  the window, and its ids are deleted in ONE `ack()` call per wake-up (the event channel is drained with `try_recv` first, so a burst is one
  transaction). An acknowledgement that overtakes another waits: the outbox stays a contiguous run of rows, "delete only after the PUBACK, in
  order" holds. The window counts acknowledged slots that have not left yet, so it never exceeds `max_inflight` and rumqttc's packet ids
  (1 to `max_inflight`, in turn) never meet a message still in flight (no collision). A refill happens after the deletion, so the rows in
  the window plus the rows being deleted never exceed `max_inflight`.
- **Checked in the rumqttc 0.25.1 source** (the design relies on it, as the old code did): `EventLoop::select` returns buffered events first
  and handles one request per call; `MqttState::outgoing_publish` pushes exactly one `Event::Outgoing(Publish(pkid))` per written publish and
  `poll` returns it after the flush, so the n-th event belongs to the n-th request written, and `Sent(pkid)` always precedes the `PubAck` of
  the same id; a packet id is reused only after its acknowledgement was returned. `Outgoing::AwaitAck` (a collision) cannot occur with the
  window held to `max_inflight`.
- **Failure.** The session fails ("Operation timed out") when the OLDEST message in flight has waited longer than `ack_timeout_s` (30 s). On a
  disconnect or an error the acknowledged prefix is deleted first, the whole window is dropped (clean session), and the next session starts
  from the oldest row that was not deleted, so at-least-once holds and **up to `max_inflight` messages the broker already holds can arrive a
  second time**: those in flight, and those acknowledged behind a gap. Ids removed from the outbox while in flight (purge, a trim by the size
  cap) are ignored by `ack()` as before; a purge does not move the cursor back (ids never go back). A stop is noticed with a full window
  too (it waits on the stop signal as well), gives what is in flight up to two seconds, publishes `offline` and ends; the old drain noticed
  it only between windows.
- **The memory queue.** The drain's place is "the id of the last row handed over", which is a memory id (>= 2^60) when messages were sent from
  the degraded memory queue. At recovery those messages get file ids in the same order; `peek_after` translates a memory-id place through the
  map of the last recovery (the file id of the last such message at or before it; none: from the start, so nothing that moved is skipped).
  Without it a drain would have waited for the next session. A file that is replaced (corrupt, moved aside) restarts its ids at 1, so a place
  from the old file would skip rows until the next session: this is as unchanged as the old drain's hazard with a window in flight (it
  could ack a new row by an old id) and is not handled here.
- **Check.** `cargo test -p opencap-north`: the library's 56 unit tests (`Pipe` 9, `peek_after` 5 among them) and 16 against the fake broker
  (D-622); the engine `mqtt_outbox_e2e` (D-622).

### D-621 `mqtt.max_inflight`, the stream MQTT connections, and the three metrics
Status: built from the lead's design; owner to confirm at merge.

- **Setting.** `mqtt.max_inflight`, an integer from 1 to 1024, default 64 (`MqttCfg`, serde default, `MqttCfg::validate()`: "max_inflight 0
  must be between 1 and 1024"). It replaces `LinkOptions.window` (32): it is passed to rumqttc's `set_inflight` and sets the request channel's
  size (`max_inflight + 8`, so handing a message over never waits). Throughput is at most `max_inflight` / round trip time (64 over a 50 ms
  link: about 1,280 msg/s). 64 is below **AWS IoT Core's limit of 100 unacknowledged QoS 1 messages per connection**; a broker that allows
  fewer needs a smaller value. `schema/node.schema.json` and `schema/poller.schema.json` (hand-edited, sorted keys, `minimum` 1, `maximum`
  1024), `tests/conformance/config` (`poller_full.json` sets 100; `poller_mqtt_max_inflight_zero.json` and `_too_large.json` are refused),
  `docs/configuration/index.md`, `docs/northbound/index.md` ("How fast it drains"), `config/poller.yaml`. `schema_drift`, `config_conformance`
  and the model's own test pass. The schemas forbid unknown keys, so a reader of `node.yaml` built from the schema of before this change (the Python reference
  engine is not in this tree and was not checked) would refuse a file that sets `max_inflight`.
- **Stream MQTT connections** (RFC 0006) use the same `MqttLink`, so they get the sliding window with the default of 64. They do not have
  the key: their connection type (`ConnectionCfg::Mqtt`) is not `MqttCfg`, and a new field there touches the editor, the connection schema and
  every fixture for a value that needs no tuning on a LAN broker. If a stream connection to a far broker needs one, it is a field on that
  connection type, and `LinkMetrics`/`max_inflight()` already take the value from the config the link is built with.
- **Metrics** (`/metrics`, next to `mqtt_published_total`; labelled `agent`, the outbox's name: `mqtt`, `streams-<connection>`):
  `mqtt_inflight` (gauge: messages handed to the client and not acknowledged), `mqtt_ack_seconds` (histogram, 0.5 ms to 30 s: from handing a
  message over to its PUBACK, so the round trip plus any wait), `mqtt_resent_total` (counter: outbox rows in the window when a session ended;
  the next session sends them again, so it bounds the messages the broker may get twice). Listed in `docs/api/index.md` and
  `docs/northbound/index.md`. `opencap-north` now depends on `prometheus` (already in the workspace).

### D-622 Tests for the window: a fake MQTT broker, and a real Mosquitto at its defaults; what they found
Status: built from the lead's design; owner to confirm at merge.

- **A fake broker for tests** (`opencap-testkit/src/mqtt.rs`, `FakeBroker`; its own MQTT 3.1.1 parser and framing, nothing shared with
  rumqttc): answers CONNECT, PINGREQ and QoS 0 and 1 publishes and records every message in order (`Received`: index, connection, topic,
  payload, QoS, retain, DUP, packet id). The test decides the PUBACKs: immediately, delayed (each by the same time), or **withheld**, and then
  sent one by one in any order (`ack(&[3, 1, 2])`, `ack_all`, `unacked`); the connection can be cut now (`cut`, nothing more is written) or
  after the k-th message (`cut_after`: the acknowledgements due before it are written, it and what follows are not); `refuse(true)` closes
  every new connection at once (a broker that is down).
- **`opencap-north/tests/mqtt_inflight.rs`, 16 tests through the real `MqttLink`:** the window caps at `max_inflight` and one acknowledgement
  frees exactly one slot (and `mqtt_inflight` and `mqtt_ack_seconds` say so); a partial acknowledgement deletes exactly the acknowledged
  prefix; acknowledgements out of order do not delete past a gap, and the next ones delete the run up to the next gap; a cut with messages in
  flight keeps the rows, the next session resends from the oldest row not deleted (including a row acknowledged behind a gap), and
  `mqtt_resent_total` counts the window; a pause lets what is in flight finish and sends nothing more while a slot is free, and a resume
  continues; a purge and a trim in the middle of a window neither panic nor lose what comes later (the trimmed rows are not sent, the rest
  once and in order); the oldest message that waits longer than `ack_timeout_s` ends the session although the younger ones were acknowledged,
  and acknowledgements in time never do; the rate stays at or under `max_inflight` / round trip and not far under it (16 over 25 ms: at most
  640/s); volatile messages fill the slots after the rows; a QoS 0 row needs no acknowledgement but is deleted only behind the rows before
  it; a message the client refuses (a wildcard topic, over the packet limit) is deleted in its turn and blocks nothing; `online` goes first and
  `offline` last, and a stop with a full window ends by itself in under five seconds and keeps the rows; a broker outage in the middle gives
  every row in order with at most `max_inflight` repeats. Stable over 8 runs with 4 cores and 3 runs pinned to one core (`taskset -c 0`).
- **`opencap-engine/tests/mqtt_outbox_e2e.rs`, a real `opencap-engine run` and a real Mosquitto 2.0.18 with Nagle on** (the private-copy-of-the-
  binary start of `redundancy_mqtt_e2e`; `#[ignore]` like it, skips with a message when there is no `mosquitto`): 20,000 rows `e2e/seq` are
  put in the outbox before the engine starts (a node with no device, so nothing else is in it), and a subscriber that is not the engine says
  what arrived. ORDER and THROUGHPUT: the first arrivals strictly increase and are complete, none twice, the outbox ends empty, and the drain
  runs at 3,000 messages/s or more. OUTAGE: Mosquitto is stopped in the middle (SIGTERM) and started again: every number arrives, the first
  arrivals stay in order, and at most `max_inflight` rows arrive again. KILL: the engine is killed with SIGKILL three times in the middle:
  the same, at most `max_inflight` per kill, the outbox empty at the end. `.github/workflows/rust-engine.yml` runs it next to the broker-as-
  witness step.
- **Why the broker is stopped with SIGTERM.** A Mosquitto killed with SIGKILL loses what it had acknowledged and not yet handed to the
  subscriber, whatever the engine does (its contract ends at the PUBACK), so "every sequence number arrives" cannot be checked exactly
  that way. With SIGTERM, `persistence true` and a persistent subscriber session (QoS 1) the queue is written and comes back. The broker's
  queue limit is raised (`max_queued_messages 1000000`) for the same reason; nothing else is changed from the defaults. The engine sees the
  same thing in both cases: the connection closes while messages are in flight.
- **Found by the tests (and fixed).** (1) `a stop with messages in flight`: the drain waited on the new-message signal only while a slot was
  free, so a stop was not noticed with a full window until the 30 s timeout; it now waits on the stop signal as well. (2) One OUTAGE run in
  the first five lost 763 consecutive rows, with the engine's outbox empty: **the broker lost them**: Mosquitto started as root drops to its
  own user, which could not write to the test's persistence directory ("Error: Permission denied" in its log), so its queue was not saved at
  SIGTERM. The directory is now world-writable; 33 OUTAGE runs since (25 of them in a loop) lost nothing. (3) `redundancy_mqtt_e2e` (not changed)
  failed in 3 of the 8 runs made here: its own `Command::spawn` of the private copy of mosquitto got "Text file busy" (two tests copy and
  start in parallel threads), the first failure's message was not read; it passed in the others. The new test retries that start and runs one
  test at a time inside its file.
- **Not asserted:** that the old drain fails the 3,000 messages/s check on the same test: the old engine was not run against it (the key
  `max_inflight` is refused by it); the architect's 720/s and `docs/stress-test.md`'s 722/s are the evidence for the old rate.

### D-623 Measured, not verified, and what is left (the MQTT drain)
Status: measurements of 2026-12-17 on the 4 vCPU Xeon machine of `docs/stress-test.md`; owner to confirm at merge.

- **Stress ladder** (`tests/stress/stress.py <engine> --kind sim --tags-per-device 100 --warm 10 --sample 20 --keep-going`, the release
  build, Mosquitto 2.0.18 on the same machine, other builds running at the same time: load average 4 to 6 on 4 cores). **100,000 tags**
  (1,000 devices): 997 MQTT msg/s, outbox growth 0, no step broke; before (2026-12-16): 722 msg/s and 5,536 growth in 20 s, "MQTT behind".
  200,000 (2,000 devices): 1,986 msg/s, growth 0. 300,000 (3,000): 2,979 msg/s, growth 0, 1.05 cores, 3.35 GB. 400,000 (4,000): published
  4,100 msg/s while the backlog fell by 2,600, but polling had fallen behind (3,425 of 4,000 cycles/s, 63,762 overruns). 500,000 (5,000):
  polling 1,987 of 5,000 cycles/s and the outbox grew by 23,477 in 20 s at 3,845 msg/s published. `docs/stress-test.md` has the tables, the
  summary row ("at least 4,100 messages per second, before about 720") and "What to do with this". Which of the engine, Mosquitto and the
  shared machine limits the drain above 4,100 msg/s was not investigated.
- **The e2e drain** (debug engine, 100-byte rows, loopback, Mosquitto with Nagle on, 20,000 rows): 21,000 to 62,000 messages/s over 15 runs,
  against the 3,000 the test demands. Repeats: three kills 108 to 192 (of at most 192), an outage 0 to 46 (of at most 64).
- **NOT verified.** The `.github/workflows/rust-engine.yml` step was not run (no runner here); its Mosquitto is the runner's, and a runner
  that runs the job as root would hit the same persistence permission the test now avoids. Brokers other than Mosquitto 2.0.18 and the fake
  one (EMQX, HiveMQ, AWS IoT Core, Azure IoT Hub, a broker that acknowledges out of order); a broker at the end of a real WAN (the round trip
  time was simulated with delayed acknowledgements of 25 and 30 ms); TLS and QoS 2 through the window (the code treats PUBCOMP as the
  acknowledgement, as before; no test sends QoS 2); `max_inflight` above 64 against a real broker; the release engine against the e2e
  test; Windows (the e2e is `#![cfg(unix)]`, the fake-broker tests are not). The old engine was not run again: the "before" numbers are
  those of D-620.
- **Left.** (1) The **Sparkplug drain** (`north/sparkplug/src/node.rs`, `drain`: batches of 100, one `publish` per message, the batch deleted
  after the last) was not changed and not measured; it does not use `MqttLink`, and neither `TCP_NODELAY` nor a window applies to it. The
  Sparkplug session numbers messages (`seq`), so a pipelined version needs its own design. (2) A stream connection has no `max_inflight` of
  its own (D-621). (3) The outbox ids restart when a corrupt file is replaced; a drain place from the old file is then wrong until the next
  session (D-620). (4) The Python reference engine, if it still reads `node.yaml`, does not know `mqtt.max_inflight`.
### D-630 Memory per tag: 11.9 KB to about 2.2 KB; where it went (a heap profile) and the guard that keeps it there
Status: built from the lead's measured design (the memory row of `docs/stress-test.md`); owner to confirm at merge. D-631 to D-633 are the steps.

- **Measured before.** `tests/stress/stress.py --kind sim --tags-per-device 1000 --steps 100000` on this commit's parent
  (`b53e247`, release): 1,160 MB, **11.9 KB of RSS per tag**, the same for 100 or 1,000 devices and with MQTT off. That is live heap, not
  a leak. A `valgrind --tool=massif` run of the same binary at 10,000 tags (10 devices of 1,000, `--time-unit=B`) gave 90.9 MB of
  useful heap in steady state (peak 98.0 MB): 44.5 MB (49 %) were the five north-agent fingerprints (`json!({.. "devices": devices})`
  in `restart_sparkplug`, `restart_opcua`, `restart_modbus`, `restart_iec104`, `restart_dnp3`: each a `serde_json::Value` tree of every
  tag, 8.9 MB each, kept **even while the agent is off**), about 25 MB copies of the `Tag` struct (360 bytes each) in six places (the
  loaded project, `Registry.channels`, `DevicePlan.device`, `Runner.device`, the clones the publisher and the alarms were handed), 7.9 MB
  `Runner.tags` (a `HashMap<String, Tag>`), 2.1 MB `channel_cfg` strings, 4.5 MB the simulator driver's plan, 1.3 MB the tag store.
- **What was done, one commit each, release binary measured after each** (RSS KB per tag; the run-to-run spread of one binary is about
  0.1 to 0.2, and 0.4 for D; each figure is every run that was made):

  | Step | What | KB per tag |
  |---|---|---|
  | before | `b53e247` | 11.92, 11.88, 11.88 |
  | A (D-630) | fingerprints share one cached device set | 5.93, 5.88, 5.89 |
  | B (D-631) | `Runner` finds tags by store index | 4.97, 4.93, 4.93 |
  | C (D-631) | one `Arc<Device>` for registry, plan, runner | 4.14, 4.10, 4.10 |
  | D (D-631) | publisher, alarms, OPC UA keep the poller's `Arc` | 3.72, 3.28, 3.68 |
  | E (D-632) | `Tag.scale` and `Tag.write` boxed | 2.23, 2.41, 2.37, 2.38 |
  | F (D-633) | `channel_cfg` is a SHA-256 digest | 2.28, 2.28, 2.24, 2.07 |

  After (`4f7e2fa`'s binary): massif at 10,000 tags **13.3 MB** of steady heap (peak 16.4 MB) against 90.9 (98.0), so 1.33 KB of live heap
  a tag. RSS at 1,000, 10,000 and 100,000 tags is 32, 52 and 222 MB: **a fixed 33 MB and about 1.9 KB per tag** (the rest of the gap to
  the heap is what glibc keeps from the start-up peak). A Modbus TCP ladder step (100 devices of 500 float32 tags, 50,000 tags, the
  script's own slave) went from 12.62 and 12.63 to 3.20 and 3.22 KB per tag, no tag served bad.
- **A, the fingerprints (the big one).** `Poller::publish_devices()` is now cached: it compares the set it would hand out, device by
  device on borrowed data (no clone), with the one it handed out last and returns the same `Arc<Vec<Device>>` when they are equal; a
  changed set is cloned once. A fingerprint is `Fingerprint { settings: Value, devices: Arc<Vec<Device>> }`, equal when the settings
  are and the `Arc`s are the same allocation or `Device == Device`. **A hash of the serialized devices was not used**, although a
  prototype of it measured the same: a hash of bytes restarts an agent when only the key order of a `params` map changed, and the
  `Value` equality it replaces does not (`serde_json` is built with `preserve_order`, so the maps keep their order but compare without
  it). The behaviour is the old one: an agent restarts exactly when its settings or the device set changed. An agent that is off
  holds the shared `Arc`, no copy. `NorthHandle::task_id()` (new) lets a test tell a restarted agent from a kept one.
- **The guard.** `stress.py --max-kb-per-tag N` marks a step broken when its RSS per tag is above N (off by default; the script now exits
  1 when a step broke). `tests/stress/memory_guard.sh <engine> [limit]` is the quick form: 50,000 simulator tags, about 30 s, limit 4.5
  KB (2.4 to 2.6 measured, 12.2 before). It needs a release build and mosquitto, so **CI was left alone**; the command is for whoever
  changes `Tag`, `Device` or the agents. A unit test also fails if a `Tag` grows past 144 bytes (D-632).
- **Tests.** `runtime::tests` (three, over a poller with Sparkplug, OPC UA, Modbus, IEC 104 and DNP3 all on): a reload that changes
  nothing starts no agent again (task ids equal) and a `params` map in another key order is no change; every fingerprint, the cache and
  the publisher/OPC UA server hold one allocation (`Arc::ptr_eq`, strong count); a tag description or a param value restarts all
  five, exactly as before; an agent that is off holds the shared set and starts nothing. Making `Fingerprint::eq` ignore the devices
  fails the second one.
- **Not done, and where the rest is** (massif at 10,000 tags, 13.5 MB): the simulator driver's plan 4.5 MB (a `HashMap<String,
  (SimAddress, DType)>` and a `Vec<Num>`: the simulator only, a stress tool, 450 bytes a tag; a real driver's plan was not profiled
  separately); three copies of the tags, 4.1 MB (the loaded project, the shared `Arc<Device>` of registry, plan and runner, the published
  set: one more could go if a channel held `Vec<Arc<Device>>`, which changes the config model's public type); the tag store 1.5 MB. Memory
  held after start-up and not live (the load builds a `Value` tree of the whole project, `activate` clones the channels twice) was
  tried: borrowing the channels in `apply_channels` and in the start-up count changed nothing measurable (2.28 against 2.27) and was
  dropped. `malloc_trim` or `MALLOC_ARENA_MAX` after start was not tried. A reload plans every device again and the runners of an
  unchanged channel keep the old plan, so two equal copies of a device exist until the next reload (as before this change).
- **Check.** `cargo test -p opencap-core -p opencap-engine -p opencap-north -p opencap-alarms -p opencap-north-opcua
  -p opencap-driver-opcua-client -p opencap-api -p opencap-datalogger -p opencap-north-sparkplug -p opencap-streams
  -p opencap-driver-modbus-tcp -p opencap-driver-simulator -p opencap-driver-ab-logix -p opencap-driver-bacnet-ip -p opencap-driver-enip
  -p opencap-driver-ab-pccc -p opencap-driver-ab-df1 -p opencap-driver-ads -p opencap-drivers`: 1,652 passed, 0 failed, 21 ignored (the
  ignored ones were ignored before); `cargo clippy ... --all-targets -- -D warnings` on core, engine, north, alarms, north-opcua, api,
  datalogger, modbus-tcp; `cargo check --all-targets` on every crate that builds a `Tag`; the browser tests `project_view wizards
  tag_groups import_merge opcua_server alarms derived datalogger streams tag_types_arrays outbox redundancy browse_dialogs` (Chrome;
  `north_servers` is not in this tree's `run_all.sh`). 2026-12-17, one 4-vCPU VM; the numbers are of that machine.

### D-631 One allocation of a device: the registry, the plan, the runner and the north agents share it
Status: step B, C and D of D-630; owner to confirm at merge.

- **B.** `Runner` kept a `HashMap<String, Tag>` (a clone of every enabled tag, 790 bytes a tag) and a `HashMap<String, f64>` of stale
  limits. It keeps `enabled: Vec<u32>`, the position in `device.tags` of each store index (the enabled tags in config order, a repeated
  name keeping its first place as the store's layout does), and finds a tag by `writer.index_of(name)`, the store's own name index. The
  stale limits are worked out when the device registers. A test puts disabled tags in front of a scaled tag, a tag that fails its
  scaling and a tag with a ten-minute scan rate, and checks each still gets its own scale and its own stale limit.
- **C.** `DevicePlan.device` is an `Arc<Device>`. `plan_device(&Device, ..)` is as it was (one copy into a new `Arc`);
  `plan_device_shared(Arc<Device>, ..)` keeps the allocation it is given. `Registry::build` takes any iterator of `&Channel`, copies each
  device once into the `Arc` of its plan, and `Registry.channels`, which nothing read, is gone. `ChannelWorker::new` gives the runner
  the plan's `Arc` when `*plan.device == *device` (compared, not assumed: a stale plan is not trusted); a unit test checks both cases.
  `DevicePlan.device` changed type: its users in `registry.rs`, `check.rs` and `runtime.rs` needed one line each; the drivers do not
  read it.
- **D.** `Publisher::new`, `OpcUaNorth::new` take `impl Into<Arc<Vec<Device>>>` (a `Vec` still works), `opencap_alarms::Publish.devices`
  is an `Arc<Vec<Device>>`. The publisher keeps the `Arc` when every device is enabled and filters a copy otherwise. The Modbus, IEC 104,
  DNP3 and Sparkplug builders already took `&[Device]` and keep nothing.
- **Risk.** The runner no longer has its own `Tag` map, so `finish()` (every value of every cycle) finds the scale through the store's
  layout instead: the same one hash lookup, plus an index. CPU in the 100,000-tag run was 0.25 cores before and 0.18 to 0.23 after (one run each, a noisy figure).

### D-632 `Tag.scale` and `Tag.write` are boxed: a `Tag` is 136 bytes, not 360
Status: step E of D-630; owner to confirm at merge.

- A node holds three copies of every tag (D-630) and most tags have no scaling and no write grant, yet the two options sat inline
  (`Option<Scale>` 64 bytes, `Option<TagWrite>` 176: 360 bytes in all, 136 boxed). `scale: Option<Box<Scale>>` and `write: Option<Box<TagWrite>>`:
  serde is transparent for `Box`, so the project files, the API and the schema are the same (a unit test round-trips both and checks the
  JSON). About 30 construction sites, nearly all tests, changed to `Box::new`; the drivers that read `tag.scale.as_ref()` compile
  unchanged. `WriteFrame.scale` stays an `Option<Scale>` (copied out with `as_deref().cloned()`), so the drivers' write path is untouched.
- **`array` was left a `Vec`.** Boxing it as well would save 16 more bytes a tag (about 50 a tag over three copies, 1.5 %) and change a
  dozen more places that build `Tag { array: Some(vec![..]) }`; not worth it. A test fails if a `Tag` grows past 144 bytes, so the next
  field has to be thought about.
- Measured: 3.72 (3.28 to 3.72) to 2.23 to 2.41 KB per tag, more than the three copies explain, because the smaller allocations also
  fragment less.

### D-633 `channel_cfg` is a digest; what a reload still compares
Status: step F of D-630; owner to confirm at merge.

- `RtState.channel_cfg` held the JSON text of every channel (about 200 bytes a tag) so that a reload could leave a worker alone when its
  channel's text was the same. It now holds the SHA-256 of that text, computed while the channel is serialized (`serde_json::to_writer`
  into the hasher: no `String` of megabytes). Equality is exactly the old equality of strings, up to a 2^-256 accident: the same text
  has the same digest, so a reload that changes nothing keeps every worker; **any change of the text restarts the worker, including the
  key order of a `params` map** (the north agents of D-630 do not restart on that, the workers did and still do: the text is what a
  worker is compared by). A unit test checks the digest against `Sha256::digest(serde_json::to_string(channel))` and that a changed
  description, scan rate or `enabled` is another digest; the runtime tests read `unchanged` and `restarted` in the reload's answer.
- Measured: 2.41 to 2.28 KB per tag (the run to run spread is as large as the step: 2.07 to 2.28 over six runs).
### D-593 Owner answers of 2026-12-17: no modems, no KEPServerEX Configuration API shim, no OPC AE; dynamic tags yes

The owner answered the four questions the issue triage of 2026-12-17 put on the board, in chat to the lead:

- **#109, dial-up and radio modems: no.** No site reaches PLCs over a modem. COM-01 to COM-03 and SYS-12 are out of scope
  (COM-04 already was). The importer still reports a modem channel instead of importing it silently (#108).
- **#118, dynamic tags: yes.** TAG-13 is adopted, off by default, in the Rust OPC UA server (`engine/north/opcua`): a
  device setting turns it on, a per-device limit caps it, the tags are runtime-only and read-only and never written to
  the project (plan 06, TAG-13).
- **#141, KEPServerEX Configuration API compatibility layer: no.** No site scripts against `/config/v1`. API-34 is out
  of scope; `/api/v1` is the only configuration API.
- **#145, OPC AE server: no.** Alarms reach SCADA clients through OPC UA Alarms & Conditions (D-582) and MQTT. IF-05 is
  out of scope; RFC 0004 (OPC DA bridge) gets no AE part.

Recorded in `plan/checklist.md`, the plan feature files 02, 06, 07, 08 and 10, and `docs/architecture/01-requirements.md`.
#109, #141 and #145 are closed as not planned; #118 stays open and is ready to build.

### D-594 Tag store: versions never go backwards, a repeated NaN is not a change, a reload unregisters removed devices (#163)

- **Versions:** `TagStore` keeps the last version of every unregistered device (`retired_versions`) and a later `register`
  continues from it, so a consumer that tracks versions never sees one go backwards. This replaces the "unregister forgets the
  version" behaviour the store had copied from Python.
- **NaN:** change detection in `Txn::good` uses a store-local `same_value` in which a NaN equals a NaN (also inside lists).
  `Value`'s `PartialEq` keeps the IEEE meaning for every other caller. A sensor that keeps reporting NaN no longer makes a change
  event every cycle.
- **Reload:** `apply_channels` unregisters the store slots of devices a reload removed (a removed channel, or a removed device of a
  kept channel). Before, only derived devices and system tags were unregistered, so removed driver devices stayed in the store.
- **Test timing:** the per-write bound in the `store_bus` slow-subscriber test is 10 s instead of 500 ms; the proof that writes
  never wait for a slow subscriber is the subscriber's lag count, which stays.

### D-595 Modbus RTU: the input is drained before each request frame, so a late FC43 reply is not read as the next answer (#167)

- A timed-out FC43 (`identity`) still does not close the line, because many devices ignore FC43. Instead the RTU stream is
  wrapped in `opencap_serial::FlushBeforeWrite` (under `LocalEcho`, so echo handling is unchanged): before the first byte of a
  request frame it drops whatever input is already waiting. It drains once per frame and is re-armed by the flush at the end of
  the frame (tokio-modbus sends through a framed sink that flushes after each request), so a drain can never fall between two
  parts of one frame and discard their echo. After a timed-out FC43 the line also waits 200 ms (`LATE_REPLY_WINDOW`) so a slow
  reply arrives before the next request and is dropped.
- Why: tokio-modbus clears only its own buffer, so a late FC43 reply still in the socket became the response to the next read
  (a function-code mismatch or an off-by-one).
- The wrapper is a byte-stream adapter, so it lives in the transport crate `opencap-serial`; the `modbus_rtu` source scan for
  write-API names is unchanged.
- Tests: the RTU slave answers FC43 400 ms after a 300 ms timeout and the following reads return their own values (the test
  fails without the drain); unit tests for the drain and for bytes arriving between two parts of one frame.
- ADR-0007 now records `unescaper` (via `serialport`, MIT OR GPL-3.0-only) as used under MIT.

### D-596 DNP3 parsers: a seeded random and mutation test of every entry point (#442)

- `engine/crates/opencap-dnp3/tests/garbage.rs` feeds random buffers, mutated valid requests and responses (bit flips,
  overwrites, inserts, deletes, truncation at every byte) and mutated link frames to the link decoder, the transport reassembler,
  the request header and block parsers and the response parser. It asserts no panic and that every output is bounded by the size
  of its input; a good frame behind noise must still be found. A hand-rolled xorshift generator, no new dependency; under 1 s.
- It found no panic. A cargo-fuzz target stays optional.

### D-597 ab_logix: a whole non-STRING structure is refused when the tag list is known (#192)

- **Decision:** a read of a whole non-STRING UDT, or an array of UDTs, is refused as `bad_config` when the name is resolved
  against the tag list at connect (`refuse_whole_structure` in `engine/drivers/ab_logix/src/tags.rs`); no request is sent for it.
  The message names the tag and says to address a member. STRING structures still decode, the other tags keep polling, writes are
  unaffected, and the read-time refusal in `conn.rs` stays as a second guard.
- **Not done:** decoding whole UDTs (2026-12-17 triage). The pycomm3 parity wording of the issue no longer applies (ADR-0018).
- **Tested:** on the tag list only (`a_whole_non_string_structure_is_refused_naming_the_tag`); the simulator has no UDTs.

### D-598 ab_logix: `identity` carries the keyswitch position (#193)

- **Decision:** `identity` now has `keyswitch` (`RUN`, `PROGRAM`, `REMOTE` or `UNKNOWN`), decoded from bits 12-13 of the CIP
  Identity status word (`Identity::keyswitch` in `cip.rs`). This replaces the note of D-076 that `keyswitch` is not in `identity`.
- **Source:** the table of Rockwell KB 28917 as transcribed in pycomm3 1.2.16 (`cip/status_info.py`, MIT); not checked on a real
  controller. REMOTE is not split into remote run and remote program. Micro800 omits the field (its status bits differ).
- **Tested:** fixed status words in unit tests; the testkit's identity status is now `0x1060` and reads RUN through the simulator.

### D-599 PCCC: `file_check` has no effect, and an explicit `true` warns (#440)

- The processor file-directory check is not implemented anywhere in the Rust engine. On EtherNet/IP (`ab_pccc`, libplctag) it
  would need a raw PCCC read of system file 0, which the read-only binding does not offer (D-121); over DF1 it was never done.
  The PLC rejects a block for a missing or short file itself, which reads as `bad_config`.
- We chose to say so rather than add an FFI surface: an explicit `file_check` that resolves to true now gives a load warning
  (`opencap_driver_ab_pccc_eip::file_check_warning`, registered by `opencap-drivers` as `pccc_param_check`, shown by
  `opencap check`). A warning, not an error, so existing projects keep loading; unset and false are silent.
- The `ab_pccc`, `ab_df1` and driver-parameter docs, the driver catalogue and the ROADMAP row said the check rejected such blocks;
  they now say it has no effect. Revisit only if a read-only raw-PCCC path is added.

### D-640 The Sparkplug outbox drain deleted rows before they were written (measured), and what replaces it
Status: Sparkplug replay (D-640 to D-649); owner to confirm at merge.

- **Finding (measured, release engine, a Mosquitto at its defaults).** `drain` in `engine/north/sparkplug/src/node.rs` handed up to 100 rows to
  rumqttc's request channel (`client.publish(..).await` returns when a row is queued, not written) and deleted them (`ack`) at once. After a
  25 s broker outage 62,000 historical rows were handed over and deleted in under 0.5 s (above 100,000 messages/s). A default Mosquitto
  (`max_queued_messages 1000`) then dropped 53 % (33,000 rows) after the engine had deleted them; with `max_queued_messages 0` all arrived,
  no `seq` gap, births before data. Rows queued in a session that was lost were deleted too (up to about 356).
- **Also found.** The drain runs inside the `select!` loop, so STATE, NCMD and `Lost` wait for it. The pump (`mpsc(256)`) blocked when more than
  256 incoming publishes arrived during a drain, which stops `el.poll` and so the request channel: a possible deadlock. `TCP_NODELAY` was not
  set on this connection.
- **Why not a PUBACK window.** DDATA stays QoS 0 (payload-sparkplug.md §1, §8.3); there are no acknowledgements to wait for.
- **Decision.** An incremental, rate-limited replay on the shared `Pipe` (D-641) that deletes a row only after rumqttc reported it written
  (`Outgoing::Publish`), as the contiguous written prefix. What a QoS 0 write cannot tell (the broker read it or not) stays lost; it is far fewer
  rows than before (the window, 256, at most, instead of the whole outbox).
- `TCP_NODELAY` is set on the Sparkplug connection through `opencap_north::mqtt::set_nodelay`, the helper the main link now uses too.

### D-641 The replay: the outbox is handed over incrementally and deleted as it is written
Status: Sparkplug replay (D-640 to D-649); owner to confirm at merge.

- `Pipe`, `Slot` and `LinkEvent` of the MQTT link (D-620) moved unchanged, with their nine tests, to `opencap_north::pipe`; both drains use them.
  A QoS 0 slot is done at rumqttc's `Outgoing::Publish`. The Sparkplug pump forwards those events (an unbounded channel, so the event loop never
  waits for the node) and every publish of the session (births, DDATA, DDEATH; not the QoS 1 NDEATH) takes a slot with id -1, because the n-th
  event belongs to the n-th message handed over.
- The replay runs inside the node's `select!` loop, never as a loop of awaits: each wake-up (an event, the 10 ms replay clock while there is
  something to replay, the one-second tick) hands over at most the free room of the window (256, the request channel), no more than the rate
  allows (D-642), with `peek_after(cursor, n)`; then it deletes the contiguous written prefix with one `ack` per wake-up.
- Rows are handed over only when `born` is set and after the births were queued (rumqttc writes in hand-over order). The `seq` is taken at
  hand-over from the one session counter that DBIRTH, live DDATA and DDEATH use, so wire order equals seq order. At a rebirth during a replay the
  slots already handed over keep their old seq and are written before the new NBIRTH; the replay continues after the new DBIRTHs.
- On a lost session the queued written events are processed first and the written prefix deleted; unwritten slots are dropped and stay in the
  outbox; the next session has a new bdSeq, NBIRTH, DBIRTHs and replays from the first undeleted row with new seq values. Rows written to the
  socket and never read by the broker are lost (inherent to QoS 0), at most one window instead of the outbox. NDEATH stays the Will plus a
  graceful QoS 1 publish; a stop or a STATE offline leaves the unwritten rows in the outbox. A pause, purge or trim during a replay: `ack`
  ignores unknown ids and `peek_after` obeys the pause.
- The pump no longer waits for the node: incoming publishes go through `try_send` into a 4,096 slot channel (more are dropped with a warning
  `sparkplug.incoming_dropped`), and a publish that finds no room in the request channel for 10 s ends the session. This removes the deadlock
  of D-640.
- **Behaviour change to review:** live DDATA can now interleave with history on the wire (`is_historical` tells them apart). Before, the
  history went strictly first.
- Metrics: `mqtt_inflight{agent="sparkplug"}` (rows handed over and not yet written), `mqtt_resent_total{agent="sparkplug"}` (rows unwritten
  when a session ended: sent again by the next); `mqtt_ack_seconds` is not used (no acknowledgement at QoS 0);
  `sparkplug_messages_total{type="historical"}` stays.

### D-642 `sparkplug.replay_rate`: messages per second, default 1000 (a guess)
Status: Sparkplug replay (D-640 to D-649); owner to confirm at merge.

- `sparkplug.replay_rate`, integer 0 to 100,000, messages per second handed over by the replay (D-641); 0 is unlimited; **default 1000, which is
  a guess**: the right value is whatever the primary host and its broker can consume. A token bucket with a burst of a tenth of a second
  (at least one message) and a ceiling of the window (256) per wake-up. Checked in `SparkplugCfg::validate`, in `schema/node.schema.json` and
  `schema/poller.schema.json`, and by conformance fixtures (the key set, zero valid; below 0 and above 100,000 refused).
- There is **no** `sparkplug.max_inflight`: at QoS 0 nothing is acknowledged, so there is nothing to bound; the hand-over window is an internal
  constant of 256, the size of rumqttc's request channel.

### D-643 Measured: the Sparkplug replay after a 25 s broker outage, before and after
Status: Sparkplug replay (D-640 to D-649); owner to confirm at merge.

- **Setup.** Release engine, 200 simulator devices x 10 tags, scan 100 ms, `sparkplug: {enabled: true}`, a Mosquitto 2.0.18 at its defaults
  (`max_queued_messages` 1000), the broker killed for 25 s and started again. The subscriber is `mosquitto_sub` piped into a Python
  process that decodes every message (a host that does some work per message; with a subscriber that only writes to a file the old engine
  lost nothing, the loss depends on the host's speed). About 62,000 history rows queued each time. Local, one machine, 4 cores; a script
  outside the repository; numbers rounded.
- **Before (origin/main):** 23 %, 28 % and 31 % of the history rows never arrived (14,000 to 19,000 rows), after the engine had deleted them in
  6 s; one `seq` gap.
- **After, default `replay_rate` (1000):** no row lost in two runs (62,033 and 62,038 history messages received for about 61,930 queued: the
  queue figure is the last sample before the births), no `seq` gap, the replay took 68 s.
- **After, 5,000 a second:** no loss, 18 s. **After, unlimited (0):** 12.6 % lost in the one run (the broker drops what the host cannot
  take): half of the old loss, because only the rows the connection has not written yet are held back by TCP, but it is not zero.
- **Not measured:** other brokers (HiveMQ, EMQX, a cloud broker), a real Sparkplug host (Ignition), TLS, a WAN link, a slower host. Whether
  1000 a second is right for any of them is unknown, which is why it is a setting.
### D-650 Dynamic tags (TAG-13, #118): a typed `dynamic_tags` field on the device, not a driver param

Status: built; owner to confirm at merge. Follows D-593 (the owner said yes, off by default).

- **What.** An OPC UA client that reads or monitors `ns=2;s=Channel.Device.<address>[@type]`, a NodeId that is not in the address
  space, of a device that has the feature on, gets a value: the server asks the driver's planner (pure, no I/O) whether it reads the
  address, makes a read-only variable that nothing browses to, and the device's channel polls it in blocks of its own at the
  device's scan rate. The tags are memory only: never in `project.json`, never in `/values`, gone after a restart.
- **A typed field, not a param.** Plan 06 said "device param `dynamic_tags` / `dynamic_tags_max`". It is
  `dynamic_tags: {enabled: false, max: 100 (1..10000), idle_s: 60 (5..3600)}` on the device, like `writes`: a driver param is the
  driver's own, this is the engine's; the range checks, the schema (`$defs/DynamicTags` of `schema/project.schema.json`, v2 only,
  refused in a v1 `devices.json`), the API and the dialog can all say what it is. `deny_unknown_fields`; left out of the file
  while a device has no block, so an existing project is byte for byte what it was. The node switch is
  `opcua_server.dynamic_tags_anonymous` (default `false`, left out of the file while false; in `node.yaml` only, like `anonymous`,
  and not editable through the API, D-399): without it an anonymous session gets `BadUserAccessDenied`.
- **Where.** The engine's registry (`opencap-core/src/dynamic.rs`: the grammar, the per-device cap, the planner as validator, the
  60 s negative cache of 256 keys, the idle sweep) and the worker (`worker.rs`: one more schedule slot at `max(scan_ms,
  min_scan_ms)`, one more list of blocks, one more store slot `_System/dynamic:<device id>`, woken by the registry, behind
  `Runner::dynamic`, which is `None` for a device without the feature: that path is the code it was, and a test compares the wire
  and the store of the two). The OPC UA side (`engine/north/opcua/src/dynamic.rs`, called from the `IndexedTags` wrapper of D-600).
- **Engine rules kept.** One request on the wire per channel, demotion, the fence of a pair (a fenced node connects to nothing),
  backoff, health: a dynamic read is a read of the device like any other for them, and not one for its cycle statistics or its
  readiness. A dynamic tag is never scaled, and goes stale after three periods like any tag. `DeviceSchedule::set_due` makes a
  tag a client just asked for due now instead of at the end of the period. A device with the feature on and no configured tags is
  polled (it is ready at once).
- **Refused.** The feature on a device whose driver is not one a project can name (a derived tag's virtual device) needs no code:
  the driver list refuses it. `dynamic-tags` joins `API_DEVICE_NAMES` (a device of that name could not be told from the route).

### D-651 Dynamic tags: the NodeId, the answers, the lifetime; where the build differs from the design

Status: built with D-650.

- **The NodeId.** `Channel.Device.` is matched against the published devices that have the feature on (project v2 forbids `.` and `/`
  in channel and device names; the longest prefix wins if one ever does). The rest is 1 to 256 characters without a control
  character; if its first `.`-segment starts with `_` it is never an address (`_System`, `_Statistics`). The text after the last `@`
  is a type only if it is an opencap dtype or a KEPServerEX name in any case (`Boolean` Char `Byte` `Short` `Word` `Long` `DWord`
  `LLong` `QWord` `Float` `Double` `String` `BCD` `LBCD` `Date`); otherwise it belongs to the address (an `opcua_client` address can
  contain `@`). The address goes to the planner unchanged and an array is the driver's own suffix. The key in the store is
  `<address>@<dtype>`: two spellings are two nodes and one engine tag.
- **Default types.** Only Modbus (`modbus_tcp`, `modbus_rtu`: `0xxxxx` and `1xxxxx` bool, `3xxxxx` and `4xxxxx` uint16, `.b` bool,
  `.nnnH` string) and the simulator (float64) say a type by their address. S7, Logix, PCCC, ADS, OPC UA, BACnet, SNMP, DNP3, IEC 104 and
  EtherNet/IP need `@type`: `DB1.DBD0` is a float or a double word, `N7:0` an integer or a bit, and a wrong guess reads wrong
  numbers. (Not read: MELSEC and FINS, where `D100` and `M100` do imply a width; left for a later change that reads those address
  modules.)
- **Answers.** Off, unknown or disabled device, unparseable or reserved: `BadNodeIdUnknown` (as today). The planner refuses the
  address, or there is no default type: `BadNodeIdInvalid`. The cap: `BadResourceUnavailable`. Anonymous and not allowed:
  `BadUserAccessDenied`, also for a tag that exists. A Write: `BadNotWritable` for an existing tag and for an address of a device with
  the feature on that is not there yet: a write never makes a tag. A browse path never finds one.
- **The first Read** polls the store every 20 ms for the first value and returns at the deadline min(5 s, `timeout_ms` x (`retries` +
  1) + 1 s) with `BadWaitingForInitialData`; a closed gate (the device demoted, or this node not holding its lease) does not wait. A
  monitored item starts at `BadWaitingForInitialData` and gets the value on the server's next flush; a first value that arrived
  before its node existed is delivered by the one-second sweep. A client whose request timeout is below the wait times out; the
  next Read finds the tag.
- **Lifetime.** A tag is released when it has no monitored item and has not been read for `idle_s` (a sweep every second; a closed
  session releases its items); the registry is emptied when the OPC UA server starts and when it stops; a channel restart
  keeps the wanted set and plans it again; removing a device, or switching the feature off, drops its tags and its store slot.
- **Where the build differs from the design.** (1) No `pending` map: resolving a NodeId is the planner (microseconds, no I/O)
  under the node set's own lock, so concurrent creators of one NodeId cannot make two tags and nothing is awaited; the 20-session
  test shows one tag. (2) `acquire` is called once per NodeId of a request, not once per device per request (same reason).
  (3) The wanted set lives in the registry and the idle clock too (`DynamicTags::sweep`), not in the OPC UA server's node set: the API
  shows `last_used` and `items` from it. (4) The list of nodes a Write refuses is not made by creating them: `BadNotWritable` is
  answered for an address that parses, so a write cannot allocate a tag. (5) A derived device needs no check of its own (D-650).
  (6) `GET /dynamic-tags` returns `enabled`, `max`, `idle_s`, `count` and `items`.

### D-652 Dynamic tags: what is not verified about KEPServerEX

Status: recorded with D-650. Nothing below was run against a KEPServerEX; the design follows its manual (p. 103 to 104) and this
project's own choices, and the docs say so.

- The exact `@type` names KEPServerEX accepts and its case rules (the table of D-651 is the manual's data type names plus ours).
- That it uses the driver's default type when the suffix is missing, and which driver has one.
- That its **OPC UA** interface (not only DDE and OPC DA) serves dynamic tags.
- That it has no per-device cap and whether it has a per-user permission switch (ours: `max` and `dynamic_tags_anonymous`).
- What its first read answers while the value is not there yet (ours: a wait of up to 5 s, then `BadWaitingForInitialData`).
- When it removes a tag (ours: `idle_s` after the last use, no item) and that a configured tag wins over a dynamic one (ours does).
- That a SCADA that browses KEPServerEX will not see the tags (ours does not list them).

### D-653 Dynamic tags: how it was tested, what was not, the risks

Status: recorded with D-650.

- **Run:** `opencap-core` unit tests of the grammar, the registry and `set_due`, and `tests/worker.rs` with a counting fake driver
  (a tag added while the device runs is read within one cycle and lands only in its slot; the configured path is unchanged with the
  feature off, on without a registry, and on with nobody asking; a rejected block is `bad_config`; removal stops reads; a fenced
  node sends nothing and a demoted device is probed; a channel restart restores the set; never scaled, stale after three periods;
  a device with only dynamic tags is polled and ready); `engine/north/opcua/tests/dynamic.rs` (the async-opcua client: off by default,
  Read, spellings of the type, configured wins, reserved names, not browsable, no browse path, subscription, cap, invalid, write,
  anonymous and a user, idle drop and re-creation, 20 sessions one tag, arrays, the wait and the closed gate, the registry emptied at
  stop), Milo and open62541 (`milo_client.rs`, `open62541_client.rs`: read, subscribe, write refused, a device with the feature off
  unknown, `BadNodeIdInvalid` seen by Milo); `opencap-engine/tests/dynamic_tags_e2e.rs` (an engine, a Modbus slave behind a
  counting proxy, the simulator, an OPC UA session: the value is the register; the cap; `/dynamic-tags` lists and `/values` does not;
  a write request is `write.unknown_tag` and no write frame reaches the slave; zero requests reach a device with the feature off;
  `project.json` has the same SHA-256 after use and after a reload; the idle tags go); `tests/ui/dynamic_tags.js` (the dialog,
  English and pseudo language).
- **Not tested:** an engine pair (a standby node creates tags and sends nothing: covered by the fence test of the worker, not with
  two engines), a real PLC, Ignition or WinCC, drivers other than Modbus TCP and the simulator on the wire (the planner of each is
  the one `plan()` calls; `opcua_client` and BACnet, whose configured tags are subscribed, have their dynamic tags polled, which the
  driver trait allows, untried), thousands of dynamic tags (the cap is at most 10,000 a device; the sweep and the node set are linear
  in them).
- **Risks.** A bad address merged into a block rejects the whole block (the other dynamic tags in it become `bad_config` until the
  set changes); on Logix a mistyped path is a valid symbolic read until the device rejects it; the Read wait can exceed a short
  client timeout. All are bounded by `max` and end as `bad_config` or as the client's next Read.

### D-654 DNP3 outstation: unsolicited responses, behind a setting; time sync stays refused

**Decision.** `dnp3_server.unsolicited` (default `false`) lets a master enable unsolicited reporting per class (ENABLE_UNSOLICITED of
g60v2 to v4, all objects). With it, each connection sends the events of the enabled classes in an UNSOLICITED_RESPONSE (0x82; FIR,
FIN, CON, UNS; its own sequence number), one in flight at a time, released by the master's CONFIRM with UNS set and the same sequence
number. A missing confirm returns the events to the buffer after `confirm_timeout_s`, and they are offered again after one more
`confirm_timeout_s`. A solicited response waiting for its confirm holds unsolicited reporting back; the events of an unsolicited response
in flight are not given to a poll. Without the setting nothing changes: ENABLE_UNSOLICITED is still IIN2.0 (so the opendnp3 start-up test
and the documented behaviour stay as they were). The status has an `unsolicited` object (`enabled`, `sent`, `confirmed`, `timeouts`).

**Why a setting.** The outstation used to say "no unsolicited, and no setting for it"; a master configured against that (it polls
after the IIN2.0) must not start receiving data it did not expect after an upgrade. A master has to enable each class itself, so the
setting adds nothing for one that does not ask, but off is the safe default for a protocol with no authentication.

**Time sync is refused on purpose.** The outstation has no clock to set and never changes the host's (ADR-0008, D-544); IIN1.4 stays
clear, so a master that follows the IIN does not try. DELAY_MEASURE is answered (0 ms), so one that measures the line first still
works. A WRITE of g50 and RECORD_CURRENT_TIME stay IIN2.0.

**Not done: the null unsolicited response after a restart.** IEEE 1815 has an outstation that sends unsolicited by default send a null
response first and wait for its confirm. This one starts with every class disabled until a master enables it, as opendnp3's master
does on its own, so there is nothing to announce. A master that insists on the null response will not get one (most can be told
not to wait).

**Tested.** `tests/session.rs` (enable, send, confirm, sequence numbers, a confirm of another number, a missed confirm and the retry
time as a deadline, disable, a poll and an unsolicited response not sharing events, refusals of a class 0 or ranged or other-object
enable, the setting off); `tests/master.rs` (opencap's own master driver enables it, receives the response and confirms it with UNS
over a real socket; the counters and the status). **Not tested: opendnp3 or a commercial master.** The opendnp3 peer could not be
built where this was written (the sources are not reachable from there), so the CI job "dnp3 outstation against opendnp3" still runs the
default-off start-up only. An unsolicited test for it is the next step.
