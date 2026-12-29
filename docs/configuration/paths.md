# Other addresses of a device

A PLC with two network modules, or behind two routers, can be reached over more than one address. `host` and `port` are the
first; `hosts` lists up to eight others:

```json
{"id": "Line 1/PLC1", "channel": "Line 1", "name": "PLC1", "driver": "modbus_tcp", "host": "192.0.2.10", "port": 502,
 "hosts": [{"host": "192.0.2.11", "port": 502}], "tags": []}
```

**One at a time.** OpenTag has never more than one connection to the device. It goes to the next address, and after the last to
the first again, when

- a connect over the address in use fails, or
- the device connects but does not answer, until it is demoted (`demote_after` failed cycles).

With demotion off (`demote_after: 0`) only a failed connect changes the address. A device with
[`scan_mode: demand`](index.md) is never demoted: a read of it that fails goes to the next address, until each was tried once.

Each address gets one attempt at once. When all of them have failed, the usual pauses between attempts and the demotion
(`demote_for_ms`) apply. OpenTag stays on the address that works, and does **not** go back when the first one is there again; a
reload that changes something in the channel, and a restart, begin with the first.

A shorter [`connect_timeout_ms`](timing.md) makes the change faster when an address does not answer at all.

**Which drivers.** Those that connect to `host:port`. Not the serial drivers (`modbus_rtu`, `ab_df1`), `dnp3` over a serial
line, `opcua_client` and `simulator`: the configuration is refused. Several connections to **one** IEC 60870-5-104 station are a
[redundancy group](../drivers/iec104/index.md#redundancy-group) instead; a device has `standby_connections` or `hosts`, not both.
Over UDP (`dnp3`, `snmp`, `bacnet_ip`, …) nothing connects, so there only the demotion after unanswered reads changes the address.

**Where to see it.** `active_path` and `path_switches` in `GET /api/v1/devices/{id}` and the status routes, the system tag
`<Channel>.<Device>._System._ActivePath`, the metric `device_path_switches_total{device}`, and the line
[`device.path_switched`](../commissioning/event-log.md) in the event log. `opentag-engine check` lists the addresses. `opentag-engine
read`, `field-check` and **Test connection** begin with the first address.

## Writes to a PLC

Two addresses can lead to two PLCs. So that a [write](writes.md) never goes to another one than the one you pinned:

- After every connect of a device with `hosts`, the identity counts as not checked. A write goes out only after the device has
  reported its pinned identity over that very connection; if it does not, the write is refused (`write.identity`).
- A device whose pinned identity is `"none"` is written over its first address only.
- Values read over the other address before do not count for the largest step, the interlocks and the read-back.

Two PLCs of a redundant pair have different serial numbers. To write to either, pin what both have in common, for example
vendor and product code, and only if a write to either of them is right.
