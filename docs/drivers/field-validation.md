# Field validation

Which driver has been checked against which real device. Every driver is tested against simulators and, where one
exists, an independent implementation of its protocol; this page is about the step after that, on real equipment, with
[`opencap-engine field-check`](../commissioning/field-check.md).

**No driver has been validated on field equipment yet.** Every row below starts as "not yet validated" and stays that
way until a field report for it has been reviewed.

| Driver | Device model | Firmware | Engine version | Date | Result | Report |
|---|---|---|---|---|---|---|
| `modbus_tcp` | | | | | not yet validated | |
| `modbus_rtu` | | | | | not yet validated | |
| `ab_logix` | | | | | not yet validated | |
| `ab_pccc` | | | | | not yet validated | |
| `ab_df1` | | | | | not yet validated | |
| `s7` | | | | | not yet validated | |
| `melsec_mc` | | | | | not yet validated | |
| `omron_fins` | | | | | not yet validated | |
| `dnp3` | | | | | not yet validated | |
| `bacnet_ip` | | | | | not yet validated | |
| `snmp` | | | | | not yet validated | |
| `iec104` | | | | | not yet validated | |
| `ads` | | | | | not yet validated | |
| `enip` | | | | | not yet validated | |
| `opcua_client` | | | | | not yet validated | |

The `simulator` driver talks to no device and has no row.

## Open points that need a real device first

Checked against other implementations but not on equipment (D-509, 2026-12-10); the recipes are in
[Array order and date types](../commissioning/field-check.md#array-order-and-date-types):

- `ab_logix`: the element order of a two-dimensional array, that a configured `array: [rows, cols]` matches the controller's
  dimensions, and a `date` tag against the controller's clock.
- `ads`: whether a `DT` is UTC or local time, `DATE` in seconds, `TIME` and `TOD` in milliseconds, and the 64-bit `LDT`,
  `LDATE`, `LTOD` and `LTIME` (no independent implementation was found for the dates among them).

## How a row gets filled

1. Someone with the device runs the [field check](../commissioning/field-check.md) against it, with an expected-values
   file, and opens a **Field report** issue with the Markdown report
   ([how to submit](../commissioning/field-check.md#submit-a-report)).
2. A maintainer reads the report and checks that:
    - it was made by `opencap-engine field-check` of a released version or a named commit, with the redaction on, and
      nothing in the issue names a site, an address or a person;
    - the device is real equipment (not a simulator, not a soft PLC unless the row says so), and its model and firmware
      are given, by the identity step or by the reporter;
    - the expect step ran with values the reporter read somewhere else, and they cover the data types the report
      claims: at least one 16-bit value, one 32-bit value or float, and one boolean where the driver has them;
    - the read step ran enough cycles for its timing to mean something (a few hundred at the site's scan rate);
    - the reporter answered the open points of the driver's row in
      [What to verify on the first real device](../commissioning/field-check.md#what-to-verify-on-the-first-real-device),
      or said which ones the device could not show.
3. The maintainer adds a row to the table in a pull request that links the issue: driver, device model, firmware, the
   engine version of the report, the date of the run, the result, and the link.

## What a row means

- **One row is one device model on one firmware with one engine version.** A driver gets a row per device model, so the
  table grows downwards; the "not yet validated" row of a driver goes when its first real row arrives.
- **Result** is the result of the report: `pass`, `pass with warnings` (the row's report says which), or `fail`. A
  failed check is recorded too, with the issue that tracks the fix: it tells the next person what to expect from that
  device. A row is never edited to look better; a later run with a newer engine is a new row.
- A `pass` says that the steps of the field check passed on that device with the tags and settings of that report. It
  does not say that every address form, data type and setting of the driver works on every device of the family, and it
  says nothing about what the [field check does not cover](../commissioning/field-check.md#what-the-check-does-not-cover).
- The [roadmap](../roadmap.md) and the README do not call a driver validated on field equipment until it has a `pass`
  row here.
