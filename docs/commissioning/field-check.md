# Field check: the first run against a real device

Every opencap driver is tested against simulators. `opencap-engine field-check` is the tool for the step after that: the
first time a driver talks to a real PLC, RTU or server. It runs a fixed sequence of steps against one device, gives each
step a verdict, compares what it read with values you know, and writes a report you can keep with the commissioning
notes or [send to the project](#submit-a-report).

**It only reads.** The check uses the same read path as `opencap-engine read` and the same list service as
`opencap-engine browse`: what goes on the wire is what the running engine sends when it polls the device. It never uses
the engine's write path, whatever the build and whatever `writes.enabled` says. It holds one connection at a time.

## Before you start

1. Add the device to the configuration, with the driver's `params` from its [driver page](../drivers/index.md).
2. Give it a handful of tags **whose value you can see somewhere else**: on the PLC's display, in the vendor's
   programming software, on a panel meter. Cover what the site uses: a 16-bit integer, a 32-bit integer or a float (they
   show a wrong word order), a boolean, a string if you read strings. A value that stays put for a minute is easier to
   compare than one that moves.
3. Run `opencap-engine check --config DIR -v`. It finds configuration errors before anything touches the network.
4. Stop anything else that holds the device's only connection (some PLCs allow one or very few).

## Run it

```bash
opencap-engine field-check "Plant A/PLC1" --config DIR \
    --expect expected.csv --cycles 100 \
    --report plc1-field-check.md --json plc1-field-check.json
```

| Option | Meaning |
|---|---|
| `"<channel>/<device>"` | the device to check, as `opencap-engine read` takes it |
| `-c`, `--config DIR` | the config directory (default `config`) |
| `--expect FILE` | the [expected values](#the-expected-values-file); without it the comparison step is skipped |
| `--cycles N` | read cycles to run and time, 1 to 100000 (default 10) |
| `--interval-ms MS` | time from the start of one cycle to the start of the next; default the device's fastest scan rate, at most 1000 |
| `--report OUT.md` | write the report as Markdown |
| `--json OUT.json` | write the report as JSON |
| `--redact-names` | also replace the channel, device and tag names in the output |
| `--no-redact` | leave addresses, serial numbers and credential-like settings in the output; see [What is redacted](#what-is-redacted) |

Ten cycles answer "does it work". For a report that says something about timing and about tags that come and go, run a
few hundred cycles at the scan rate the site will use.

The command prints each step as it finishes:

```text
opencap field check: Plant A/PLC1 (modbus_tcp); opencap 1.0.1 on Linux x86_64
redaction: on: host names, addresses, serial numbers and credentials are replaced; channel, device and tag names are kept (--redact-names replaces them)

pass     config     5 tags in 3 blocks, 3 wire requests per pass; check estimates 180 ms per pass at 60 ms per request (load 18%)
pass     connect    connected in 4.1 ms
skipped  identity   the driver reported no identity (the protocol has none, or the device did not answer the request)
pass     read       100 cycles: 5 of 5 tags good in every cycle; cycle min 9.8 / avg 11.2 / p95 14.1 / max 21.5 ms (check estimated 180 ms; scan 1000 ms)
                    - the first cycle took 15.3 ms and also opened the connection; the statistics are over the 99 cycles after it
                    - measured 3.7 ms per wire request (3 per pass); `check` assumes 60 ms (`check.est_rtt_ms` in node.yaml); load at the configured rates 1% (check estimated 18%)
FAIL     expect     3 of 4 expected values match
                    - COUNT (400010, uint16): expected 1234, read 7; matched in 0 of 100 good reads
                    -   hint: the reference one above (400011) reads 1234, which is the expected value: the address is off by one; check `zero_based` in the device's params
                    - to look for an address that is off by one, the references next to the mismatching Modbus tags were read once: 400009, 400011
pass     reconnect  closed the connection, connected and read again in 12.9 ms: 5 of 5 tags good
skipped  browse     modbus_tcp: this driver has no browse service

result: FAIL (failed: expect)
```

### From the web UI

The same check runs from the browser, so the person at the plant does not need a shell. Select a device in the project
tree and choose **Tools, Field check...** (or the **Field check...** button above the tag table, or the device's context
menu). It needs the admin role.

1. Set the read cycles (1 to 100; ten answers "does it work").
2. Type or load the expected values, in the format of [the expected-values file](#the-expected-values-file) (a header row
   is optional). Leave it empty to skip the comparison step.
3. Choose **Run check**. The page waits for the check and shows one row per step with its verdict and the details the
   command line prints.
4. Download the report as Markdown or JSON, or copy the Markdown, to keep with the commissioning notes or
   [send to the project](#submit-a-report).

It runs the same code as the command and has the same guarantees: it only reads, it never uses the write path, and
addresses, serial numbers and credentials are replaced in the report (tick the box to replace the channel, device and tag
names too). Two differences: the web request allows at most 100 cycles, and the check opens **its own connection** while
the engine may be polling the device. A PLC that allows one or very few connections can refuse it; stop other clients or
disable the channel first. The API is `POST /api/v1/devices/{id}/field-check` with `{"cycles", "expect", "redact_names"}`,
and it answers `{"failed", "report", "markdown", "log"}`.

### Exit code

| Code | Meaning |
|---|---|
| 0 | no step failed (warnings and skipped steps do not change it) |
| 1 | at least one step failed |
| 2 | the check could not run, or a report file could not be written: an expected-values file that cannot be read or has a bad row, `--cycles` out of range, an unknown option |

## The steps

The steps always run in this order. A step that cannot run is `skipped`, with the reason.

| Step | What it does | Fails when | Warns when |
|---|---|---|---|
| `config` | loads the configuration, finds the device, asks the driver for its read plan (blocks, wire requests) and for the cycle time `check` estimates | the configuration does not load, the device is not in it, the driver has no plan for it | the driver rejects a tag (`bad_config`, each one listed with the reason), no tag is left to read, or the estimated load is above 100 % |
| `connect` | opens the connection once and times it | the device refuses or does not answer; the reason the driver gives is printed, and every later step is skipped | |
| `identity` | asks for vendor, model and firmware, on the same connection, then closes it | | the request does not finish in time. Skipped when the driver reports nothing (the protocol has no such request, or the device did not answer it) |
| `read` | runs `--cycles` read cycles through the engine's read path (retries, scaling and quality as in production), times each one and counts each tag's quality | a tag was never good, a tag was good in some cycles and not in others ("flapping"), or nothing could be read | the measured load at the configured rates is above 100 %, or a cycle took longer than the fastest scan rate |
| `expect` | compares every good read of the tags in `--expect` with the expected value | a value does not match, a tag of the file was not read or is not a tag of the device | Skipped without `--expect` |
| `reconnect` | closes the connection, opens a new one and reads once more | a tag that was good before is not good now, a value that matched no longer matches, or the device cannot be read again | Skipped when the read step had no good read |
| `browse` | on drivers with a browse service, lists the first level of the device's address space (at most 200 nodes) | the device does not answer the listing | the listing is empty. Skipped when the driver has no browse service |

Three cycles in a row without one good tag end the read step early: the device is gone, and waiting out 100 timeouts
tells nothing more.

**Cycle times.** The first cycle also opens the connection, so it is reported on its own and the minimum, average, 95th
percentile and maximum are over the cycles after it (with `--cycles 1` there is only that one). The report sets them
beside what `check` estimated and beside the device's fastest scan rate. `check` assumes `check.est_rtt_ms` (60 ms by
default) per request; the report gives the round trip it measured, so you can put the real number in `node.yaml`.

**Qualities.** Per tag the report counts `good`, `bad_comm`, `bad_decode`, `bad_config` and `stale` reads and gives the
tag one state: `good` (good in every cycle), `never_good`, `flapping`, `bad_config` (the driver rejected the address or
type before anything went on the wire) or `not_read`. The [troubleshooting table](index.md#common-problems) says what
each quality usually means.

## The expected-values file

A CSV file with one row per tag you know the value of:

```text
# read from the panel on 2026-12-10, pump stopped
tag,expected,tolerance
LEVEL,1200,5
FLOW,42.5
PRESSURE,6.25,1%
RUN,true
RECIPE,Pump A
SETPOINTS,"[10, 20, 30]"
SERIAL_LO,0x1F
```

- Columns: the tag's name as in the configuration, the expected value, an optional tolerance. The header row is
  optional. Empty lines and lines that start with `#` are skipped. Put a value that contains a comma in double quotes. A
  file saved by a spreadsheet as "CSV UTF-8" works; a file with semicolons as separators is refused with a message.
- **Numbers** are written as you read them: `42`, `-7`, `42.50`, `1.5e3`, `0x1F`.
- **Tolerance**: a number (`5` means within 5 of the expected value) or a percentage of the expected value (`1%`).
- **Without a tolerance a number matches at the precision you wrote it with**: `42.5` matches anything from 42.45 to
  42.55, `42.50` from 42.495 to 42.505, `42` from 41.5 to 42.5. That is what a display showing that many digits means.
  When both the expected value and the value read are whole numbers they must be equal.
- **Booleans**: `true` or `false` (`1`, `0`, `on`, `off` also work). **Strings** must be equal, character for
  character. **Arrays**: the elements in brackets, each compared like a single value. A two-dimensional tag is written as rows
  inside brackets, `[[0,0,0,0],[0,0,99,0],[7,0,0,0]]`; the rows and columns must match too.
- A tag with a `scale` is compared after scaling: write the engineering value.
- Every good read of the tag is compared, not only the last one, so a value that moves while the check runs needs a
  tolerance that covers the movement. The report says in how many reads it matched (`matched 100 of 100`).
- A tag in the file that the device does not have, that is disabled, that the driver rejected or that was never good is
  a failure of the step: you expected a value and none could be compared.

### Hints

When a value does not match, the step prints both values and, where it can work one out from the value it read, a hint:

| Hint | How it is found |
|---|---|
| the value with its words or bytes in another order is the expected one | the bits of the value read are put in each other 16-bit word and byte order |
| the same bits as another data type give the expected value (for example `int16` against `uint16`, `float32` against `int32`) | the bits of the value read are decoded as each type of the same width |
| the value is 10, 100 or 1000 times too large or too small | the value read is scaled by those factors |
| a float reads 0 where a round value is expected, and the expected value in another word order is a denormal float | `modbus_tcp`, `modbus_rtu`, `s7` and `melsec_mc` report denormal and not-a-number floats as 0 unless `nonnormal_float` is `unmodified`; 42.5 with its two words swapped is such a float |
| a string differs only in case or in leading and trailing spaces | the two texts are compared again without them |
| a Modbus address is off by one | **read from the device**: for each mismatching Modbus tag with a plain address the references one below and one above are read once, and the hint appears when one of them holds the expected value. The step lists the references it read. |

A hint is a place to look, not a diagnosis: two registers can hold the same number by chance. No hint is printed when
none of these fits, and none of the bit-level hints for a tag with a `scale` (its raw bits are not known after scaling).

## The report

`--report` writes Markdown, made to be read and to be pasted into an issue. `--json` writes the same content for
programs. Both are written from one structure, so they agree. The Markdown lists at most 60 tags, the ones with a problem
first; the JSON has every tag.

The report holds:

- the engine version, the engine kind, the operating system and CPU architecture, the Rust version it was built with,
  the drivers in the build, whether the build contains the write path (the field check never uses it) and the
  configuration's revision;
- the device: id, driver, port, scan rates, timeout, retries and `params`;
- the identity the device reported;
- every step with its verdict, its one-line result, its details and its numbers;
- the cycle times;
- the expected values: tag, address, type, expected value, tolerance, the value read, the result, and the hints;
- every enabled tag: name, address, type, reads, good reads, the count of each other quality, and its state.

**Values**: the report holds the values read for the tags in the expected-values file, and no other value. The other
tags appear with their quality counts only.

The JSON has these top-level keys; `format` is raised when one changes its meaning:

```text
report, format (1), generated_at, result (pass | warning | fail), failed_steps, redaction, engine, device, identity,
options, steps [{step, verdict, summary, details, data}], timing, expected [...], tags [...]
```

## What is redacted

A report is useful to others only if it can be posted, and the repository is public. So the output, on the console and
in both files, is redacted unless you say otherwise.

**Replaced:**

| What | Becomes |
|---|---|
| the device's `host`, in the device block and wherever a driver's message repeats it | `[host]` |
| IPv4 and IPv6 addresses and AMS NetIds in any message, identity field or note | `[ip]` |
| MAC addresses | `[mac]` |
| in `params`: every key that holds a credential or names an environment variable (`*_env`, `password`, `token`, `community`, `user`, `private_key` ...), whatever its value | `[redacted]` |
| in `params`: every text under a key that holds an address (`endpoint`, `*_uri`, `ams_net_id`, `mac`, `bbmd` ...), and any other text that looks like an address, a URL or a path | `[redacted]` |
| the value of every environment variable a param names, and every text replaced in `params`, wherever a later message repeats it | `[redacted]` |
| in the identity: serial numbers, addresses, and the names a site gives a device (an S7 station name, a BACnet object name, an SNMP name, location and contact) | `[redacted]` |
| the path of the config directory | `[config-dir]` |

opencap takes secrets from environment variables, and the report is built to hold none of their values; replacing the
variable's value wherever it appears is the guard against a driver's or a device's error text that repeats it.

**Not replaced:**

- **channel, device and tag names.** They are what makes a report readable, and CONTRIBUTING asks you to replace real
  names before you post anything. If your names say whose plant this is, run with `--redact-names`: the device becomes
  `channel-1/device-1` and the tags `tag-0001`, `tag-0002` ... in the order of the configuration;
- tag addresses and data types;
- the port, unit, rack and slot numbers and every other number, boolean or plain word in `params` (`"plc_type": "Q"`,
  `"security_policy": "Basic256Sha256"`): they are what a field check is about;
- vendor, model, firmware and the other identity fields that describe the make, not the one device;
- the values read for the tags of the expected-values file.

**What the redaction cannot know.** Read the report once before you post it.

- A host name inside free text that the device itself sends (an SNMP system description, a text a server puts in an
  error) is replaced only when it is the device's `host` or looks like an IP address.
- A tag address can carry a name: an OPC UA NodeId such as `ns=2;s=Line3.Boiler.Pressure`, an ADS symbol, a Logix tag.
  Addresses are never changed, with or without `--redact-names`.
- With `--redact-names`, names shorter than three characters or made of digits only are replaced where the report prints
  a name, but are not searched for inside a driver's message.
- When the configuration does not load, the loader's error is printed with addresses replaced and names as they are:
  no name is known at that point.
- The names of the report files are printed on the console as you gave them.

`--no-redact` turns all of this off, for a report that stays inside your organisation. The report's first lines then say
so. Do not post such a report.

## What the check does not cover

- **A cable pull or a power cycle.** The reconnect step closes the connection itself. How the device and the engine
  behave when the link drops under them needs a hand on the cable while `opencap-engine run` is polling; the device's
  diagnostics page and the Event Log show the demotion and the recovery.
- **Long runs.** A few hundred cycles do not find a connection the device drops after an hour.
- **Data that arrives without a read**: BACnet COV, IEC 104 spontaneous values, DNP3 events. The check reads; it does not
  wait for a change.
- **Several devices on one channel**, a serial line shared by several stations, a gateway under load.
- **Writes.** The field check has no write step and never will.

## What to verify on the first real device

The steps above are the same for every driver. This list is what the project itself has written down as **not confirmed
on real equipment**, per driver, with the place that says so (driver pages, and decision numbers of
`docs/decisions.md` in the repository). Put tags in the configuration that exercise these points, and say in your report
what you found. Nothing here is a statement about how a device behaves: it is the list of open questions.

| Driver | Open on real equipment | Source |
|---|---|---|
| `s7` | rack and slot; the link type (the values 1 = PG, 2 = OP, 3 = PC are an assumption; a CPU that refuses the connection type closes the connection during the handshake, and `link_type: 1` is the fallback to try); that the CPU allows PUT/GET access and what it answers when it does not; optimized-access data blocks; the PDU size the CPU negotiates against `max_pdu` (the identity step reports it); counters (BCD) and timers (S5TIME); what a CPU returns for a missing data block and for a read that is too large | [commissioning](index.md#commissioning-a-new-plc), D-048, D-049, D-050, D-051, D-058 |
| `melsec_mc` | that `plc_type: Q` is right for the CPU (the importer's value for a Q model is a guess; the identity step reports the CPU model); 32-bit values and floats with `first_word_low`; TCP or UDP and the network and PC numbers in use; which end code a real CPU returns for a device that does not exist or is too short | D-010, D-054, D-056, D-058 |
| `omron_fins` | the word order of 32-bit values (`first_word_low`); the reply port in static/table mode; whether a real CPU answers an error in one item of a multi-read as the simulator does | D-091 |
| `modbus_tcp` | the repository names no open protocol question. The two settings that differ from device to device are `zero_based` and the word order of 32-bit values; the hints of the expect step look for both | [troubleshooting](index.md#common-problems) |
| `modbus_rtu` | a slave on a real RS-485 line: inter-frame timing and local echo; RFC 2217 against a real COM-port server | D-038, [roadmap](../roadmap.md) |
| `ab_df1` | a MicroLogix or SLC on a real RS-232 port and through the site's serial gateways: the error check (BCC or CRC), station numbers, `request_size` (a PLC that refuses a large read makes the block `bad_config`), ACK timing over the link to the gateways | D-038 |
| `ab_logix` | the element order of a two-dimensional array (the driver reads the last index as the fastest; `ab_server` and the path bytes of pycomm3 agree, a controller has not been asked); whether the configured `array: [rows, cols]` matches the dimensions in the controller (the driver does not compare them); a `date` tag against the controller's own clock (LINT microseconds since 1970 UTC, `WallClockTime`, not local time); element indexes above 65535 (pycomm3 and libplctag differ on the segment). Recipes: [Array order and date types](#array-order-and-date-types) | D-470, D-472, D-509, D-510 |
| `ab_pccc` | the repository names no open protocol question for the Rust driver; it is tested against simulators only, like every driver | [roadmap](../roadmap.md) |
| `opcua_client` | simulator only: the secure policies are untested; the importer's mapping of KEPServerEX security-policy and message-mode codes is unverified | [roadmap](../roadmap.md), D-010 |
| `dnp3` | the link addresses and the port; that every wanted point is in the integrity poll and has an event class; the static and event variations; the outstation's clock and time base; the event buffer size against the scan rate; whether the outstation insists on the restart bit being cleared or on time synchronisation before it reports; the importer's property names | [DNP3: Check on site](../drivers/dnp3/index.md#check-on-site), D-322, D-325 |
| `iec104` | nothing has run against a real RTU or relay: the device's time zone, how it ends an interrogation, the quality bits it sets and the object addresses it exposes; the KEPServerEX address syntax has not been checked against a real export | [IEC 60870-5-104](../drivers/iec104/index.md), D-350, D-351 |
| `bacnet_ip` | not yet checked against a real controller | [BACnet/IP](../drivers/bacnet-ip/index.md), D-302 |
| `snmp` | not yet checked against a real device; AES-192 and AES-256 key extension and SHA-2 authentication are not verified against an independent agent | [SNMP](../drivers/snmp/index.md), D-362 |
| `ads` | nothing has run against a real PLC: the symbol and data type upload (browse, and reads by symbol name) against a real symbol table; enumerations; the importer's keys, so check `ams_port` after an import; date types: whether `DT` holds UTC or local time on the PLC, that `DATE` is seconds (not days), `TIME` and `TOD` in milliseconds, and the 64-bit `LDT`, `LDATE`, `LTOD` and `LTIME` in nanoseconds (no independent implementation was found for the first three; see [Array order and date types](#array-order-and-date-types)) | [Beckhoff ADS](../drivers/ads/index.md), D-383, D-388, D-389, D-470, D-509 |

## Array order and date types

Two things were checked against other implementations and the simulators only (D-509), and a real device has to settle them.
Example files are in `docs/commissioning/examples/`; opencap does not write to the device, so the values are entered at
the controller's own programming tool first.

**Two-dimensional array order (`ab_logix`).** Create `OpencapGrid` as `DINT[3,4]` (3 rows, 4 columns), all zero, then set
`OpencapGrid[1,2]` to 99 and `OpencapGrid[2,0]` to 7 (first index = row). Use `logix-2d-array-order.tags.json` (or `.csv`) with
your device's address and an expected file that says `GRID,"[[0,0,0,0],[0,0,99,0],[7,0,0,0]]"`, `ELEMENT_1_2,99`, and
`FROM_ROW_1,"[[0,0,99,0],[7,0,0,0]]"`. A pass means the controller stores the last index fastest as the driver assumes, and that a
sub-range starts where its address says. A fail on `GRID` with 99 and 7 elsewhere means the order is not what the driver
assumes: report it, do not work around it.

**Logix `date`.** Set `OpencapStamp` (LINT) to `1794824100123456` and expect `2026-11-16T10:15:00.123Z`
(`logix-date.tags.json`). To compare with the controller's clock instead, read `WallClockTime` with GSV into a LINT and
expect the UTC time its programming tool shows, not the local time. A shift by whole hours means a zone is being applied
somewhere; a shift of 30 years means the epoch is wrong.

**ADS dates (`ads`).** `ads-date-and-time.tags.json` reads `MAIN.tFixed` (DT 2026-11-16 10:15:00), `MAIN.tLate` (DT 2040-01-01),
`MAIN.ltFixed` (LDT), `MAIN.tmFixed` (TIME T#1m30s, expect 90000) and `MAIN.todFixed` (TOD 23:59:59.999, expect 86399999).
Compare against what TwinCAT shows. If `tFixed` is off by the PLC's offset from UTC, the PLC holds local time: set
`params.device_timezone` and report it. A `DATE` variable is expected in seconds, not days.

## Submit a report

A report from a real device is the most useful contribution the project can get right now: see the
[field validation table](../drivers/field-validation.md), where every driver still reads "not yet validated".

1. Run the check with `--expect`, a few hundred cycles and `--report`. Keep the redaction on.
2. Read the Markdown file once. Replace anything that still names your site (see
   [What the redaction cannot know](#what-is-redacted)), or run again with `--redact-names`.
3. Open an issue with the **Field report** template
   ([new issue](https://github.com/openscada-projects/opencap/issues/new?template=field-report.md)) and paste the
   Markdown report into it. Add what the report cannot know: the device's model and firmware if the identity step did
   not report them, how the device is connected (directly, through a gateway, over a serial converter), and what you
   found for the driver's row in the table above.
4. A report of a **failed** check is as welcome as a passing one. It is how a driver gets fixed.

Never post a report made with `--no-redact`, a packet capture, a configuration file or a KEPServerEX export in a public
issue.
