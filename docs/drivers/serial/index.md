# Serial lines

![Modbus RTU settings in the web UI](../../assets/drivers/modbus-rtu.png)
*The serial settings of `modbus_rtu` in the New Device wizard.*


A serial device (`modbus_rtu`, `ab_df1`, `dnp3`) is reached through `params.transport`:

| `transport` | reached at | notes |
|---|---|---|
| `tcp` (default) | `host:port` | raw TCP to a serial-over-TCP gateway / virtual COM server (TCP server mode): the socket carries the serial bytes, the gateway owns baud and parity |
| `serial` | `host` = device path (`/dev/ttyUSB0`, `COM3`), `port` 0 | local serial port, opened exclusively with `baudrate`/`bytesize`/`parity`/`stopbits` |

Common serial params: `baudrate` (19200), `bytesize` (8), `parity` (`N`/`E`/`O`/`M`/`S`, or none/even/odd), `stopbits`
(1, 1.5, 2).

`dnp3` has a third one, `udp` ([DNP3](../dnp3/index.md#serial-line-and-udp)).

## Choosing the transport

Set `transport` and the line settings in the device's `params` (in `project.json`, or in the web UI):

```json
{"id": "Plant/PLC1", "driver": "modbus_rtu", "host": "192.0.2.50", "port": 4001,
 "params": {"transport": "tcp", "unit_id": 1, "baudrate": 19200, "parity": "E"}}
```

- A **serial-to-TCP gateway** (transparent / raw TCP server mode): `transport: tcp`, `host` and `port` of the gateway.
- A **local serial port**: `transport: serial`, `host` the device path (`/dev/ttyUSB0` or `COM3`), `port` 0. The user
  running OpenTag needs access to the port (on Linux, the `dialout` group).
- An **RFC 2217** server (Telnet COM port control) is not supported: set the gateway to raw TCP.

Several devices on one line (same `transport`, host and port, or the same local port) share one connection and must
agree on `baudrate`, `bytesize`, `parity`, `stopbits` and driver; a mismatch is a configuration error at load time.
A device that came from KEPServerEX names a COM port (`com_port`) and starts at `transport: unmapped`: it is **disabled with
a warning** until you give it the transport, host and port that reach the line. On the KEPServer PC the DF1 PLCs sit behind
virtual COM ports that the virtual-COM software maps to router serial-over-TCP gateways: look up each COM port's gateway
address and TCP port there (or in the router), then set them on the device (`transport: tcp`, `host`, `port`; or
`transport: serial` and the local device path).

Check with `opentag-engine check --config DIR` and `opentag-engine read "Plant/PLC1" --config DIR`; on failure `read`
prints why.
