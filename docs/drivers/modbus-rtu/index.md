# Modbus RTU

![Modbus RTU settings in the New Device wizard](../../assets/drivers/modbus-rtu.png)
*The Modbus RTU settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*


Every `modbus_tcp` key above applies unchanged (`unit_id`, `zero_based`, word/byte order, `max_holding`, ...): same
parser, planner and decoder. Plus the serial keys above and:

| key | type | default | meaning |
|---|---|---|---|
| `transport` | `tcp` \| `serial` \| `unmapped` | `tcp` | `tcp` = RTU frames on a TCP socket (gateway in transparent mode); RFC 2217 is not supported |
| `inter_frame_ms` | number \| null | null | silence kept between frames on the line; null = 3.5 characters at `baudrate` (≥ 1.75 ms) |
| `local_echo` | bool | false | drop the echo of our own request (2-wire RS-485 adapters that echo) |
| `close_on_timeout` | bool \| null | null | close the line after a timeout: RTU has no transaction id, so a late reply could otherwise be read as the next one's. Unset: true when the device is alone on its line, false on a multi-drop line (one silent unit must not reopen the line under the others; pymodbus skips replies from another unit or function code). An explicit true or false always wins |
| `bind_address` | str \| null | null | local IP address to connect from (`transport: tcp`) ([more](../../driver_params.md#local-address-and-host-names)) |

Devices on one line (same `transport`, host and port, or the same local port) must agree on `baudrate`, `bytesize`,
`parity`, `stopbits` and driver (`ab_df1`: also `error_check`); a mismatch between enabled devices is a config error
at load time.

**Limits.** The serial library cannot open a
port with mark/space parity or 1.5 stop bits (the connect error says so).

The data types are those of [Modbus TCP](../modbus-tcp/index.md), `bcd16` and `bcd32` included; `int8`, `uint8` and `date`
are refused when the tags are planned.

## Writes

Modbus RTU can be written, off by default and only where every layer of [PLC writes](../../configuration/writes.md) is on
(the node, the device with its identity pin or `"none"`, a `write` grant on the tag, a role the grant lists). The writable
addresses are those of [Modbus TCP](../modbus-tcp/index.md): coils `0xxxxx` (FC05), holding registers `4xxxxx` of 16 bits
(FC06) or 32 bits (`int32`, `uint32`, `float32`, FC16), and a bit in a register `4xxxxx.b` only with `write_mask_register`
(FC22). Discrete inputs, input registers, 64-bit types, strings, arrays and BCD are read-only. Two more things matter on a
line: **`unit_id` must be 1 to 247** (unit 0 is the broadcast address and is never written), and a write that gets no answer
closes the line. Nothing was validated on a real device. See [Modbus RTU in PLC writes](../../configuration/writes.md#modbus-rtu).
