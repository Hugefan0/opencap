# Allen-Bradley DF1

![Allen-Bradley DF1 settings in the New Device wizard](../../assets/drivers/ab-df1.png)
*The Allen-Bradley DF1 settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*


Addresses, block planning and decoding are `ab_pccc`'s, so `max_elements` (100), `max_gap` (4) and `request_size`
(232, ≤ 255) mean the same. Plus the serial keys above and:

| key | type | default | Notes (KEPServerEX source) |
|---|---|---|---|
| `station` | int 0–254 | 1 | `servermain.DEVICE_ID_STRING` (read as decimal) — the DST station |
| `src_station` | int 0–254 | 0 | — (our station number on the link) |
| `error_check` | `crc` \| `bcc` | `crc` | the DF1 driver's error-checking property (any `*df1.*ERROR_CHECK*`/`CHECKSUM` key; default CRC, flagged) |
| `transport`, `com_port` | | `unmapped`, `COM<n>` | `servermain.CHANNEL_SERIAL_COMMUNICATIONS_COM_ID` |
| `baudrate`, `bytesize`, `parity`, `stopbits` | | 19200 8N1 | `servermain.CHANNEL_SERIAL_COMMUNICATIONS_BAUD_RATE` / `_DATA_BITS` / `_PARITY` (ASCII code: 78 N, 69 E, 79 O) / `_STOP_BITS` |
| `ack_timeout_ms` | int \| null | null (auto) | — (wait for DLE ACK/NAK after a frame; then DLE ENQ. Auto = `timeout_ms` / (`enq_retries` + 1), at most 1000, so every ENQ retry fits in one attempt; an explicit value that leaves no room for them is a load-time warning) |
| `nak_retries` | int | 3 | — (frame re-sent after a NAK) |
| `enq_retries` | int | 3 | — (ENQs after an ACK timeout) |
| `read_fnc` | `a2` \| `a1` | `a2` | — (protected typed logical read with 3 / 2 address fields) |
| `duplicate_detect` | bool | true | — (drop a frame whose SRC/CMD/STS/TNS repeat the previous one) |
| `close_on_timeout` | bool | false | — (replies are matched by TNS, so a late reply is harmless; demotion still closes the line) |
| `bind_address` | str \| null | null | local IP address to connect from (`transport: tcp`) ([more](../../driver_params.md#local-address-and-host-names)) |

The whole transaction (frame, NAK/ENQ recoveries, reply) must fit in `device.timeout_ms`.

**Supported:** DF1 full duplex (point to point, or several stations behind a bridge on one line), BCC and CRC,
DLE stuffing, ACK/NAK/ENQ with retries, embedded response symbols, duplicate detection, typed reads of N, F, L, B
(incl. `B3/n` bit numbers), I/O (`I:x.y`, `I:x/b`), S, ST, T/C sub-elements, the processor catalog number
(`opentag-engine identity`). **Not supported:** half-duplex master/slave, PLC-5 typed reads with
system addresses, DH+/DH-485 routing beyond DST/SRC, the processor file-directory check (`file_check` is not done by `ab_pccc` either; a missing file is
rejected by the PLC's STS 0x10 instead), unsolicited messages from the PLC (ACKed and dropped), and any write.

The data types are those of [PCCC](../ab-pccc/index.md): `bcd16` and `bcd32` are read, `int8`, `uint8` and `date` are
refused when the tags are planned.

## Array tags (D-505)

The same as the [PCCC driver](../ab-pccc/index.md): `"array": [n]` or `[rows, cols]` on a data-table address, elements
decoded as single values. DF1 sends one protected typed logical read per at most `request_size` bytes (232) and
`max_elements` elements (two for `ST`, 84 bytes each) and puts the replies together, so 80 floats are two requests and
five strings three. A reply that is shorter than asked ends the tag as `bad_decode` (the parts after it would sit at
the wrong offsets). Checked against the in-process fake SLC of the driver's test, not a real processor.
