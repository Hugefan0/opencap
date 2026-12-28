# Mitsubishi MELSEC MC

![Mitsubishi MC settings in the New Device wizard](../../assets/drivers/melsec-mc.png)
*The Mitsubishi MC settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*


| key | type | default | Notes (KEPServerEX source) |
|---|---|---|---|
| `plc_type` | "Q" \| "L" \| "QnA" \| "iQ-L" \| "iQ-R" | "Q" | `mitsubishi_ethernet.DEVICE_CPU` / `DEVICE_MODEL` (only "iQ-R" changes the frames) |
| `protocol` | "tcp" \| "udp" | "tcp" | `mitsubishi_ethernet.DEVICE_IP_PROTOCOL` (0 = UDP, 1 = TCP) |
| `first_word_low` | bool | true | `mitsubishi_ethernet.DEVICE_FIRST_WORD_LOW` (word order of every 32/64-bit value) |
| `frame` | "3E" | "3E" | — (MC protocol 3E frame, binary; nothing else is supported) |
| `max_words` | int | 960 | — (words per batch read, 1..960, the MC 3E limit) |
| `max_gap` | int | 16 | — (unused words allowed between merged tags) |
| `nonnormal_float` | "zero" \| "unmodified" | "zero" | — (channel `CHANNEL_NON_NORMALIZED_FLOATING_POINT_HANDLING`) |
| `network` | int | 0 | `DEVICE_ID_STRING` `:Nzzz` network number (not imported) |
| `pc` | int | 255 | `DEVICE_ID_STRING` `:XXX` PC number (not imported; 255 = the connected station) |
| `dest_moduleio` | int | 1023 (0x3FF) | `mitsubishi_ethernet.DEVICE_CPU` (0x3FF = own CPU, 0x3E0..0x3E3 = CPU No. 1..4; not imported yet) |
| `dest_modulesta` | int | 0 | — (3E request destination module station) |
| `bind_address` | str \| null | null | local IP address to connect from ([more](../../driver_params.md#local-address-and-host-names)) |

BCD (D-470): `bcd16` reads one word and `bcd32` two (low word first) as binary-coded decimal; a digit above 9 is
`bad_decode`. `int8`, `uint8` and `date` are refused when the tags are planned: a MELSEC word is 16 bits and the MC
protocol has no date type.

## Writes

A MELSEC PLC can be written over MC, off by default and only where every layer of [PLC writes](../../configuration/writes.md) is on
(the node, the device with its identity pin or `"none"`, a `write` grant on the tag, a role the grant lists). One request is sent per
write, the MC 3E **batch write** (command 1401): in word units (subcommand 0000, iQ-R 0002) for a word, in bit units (0001, iQ-R 0003)
for a single bit. Never retried.

| Address | Written as |
|---|---|
| `D100`, `W1F`, `R5`, `ZR100` with `int16` or `uint16` | one word |
| the same with `int32`, `uint32` or `float32` | two words, in the order of `first_word_low` |
| `M10`, `L5`, `B1F` with `bool` | one bit (a native bit write: nothing else in the word changes) |

Never written: `X`, `Y`, `DX`, `DY`, `SB`, `SM`, `F`, `V`, the contacts and coils of timers and counters (`TS TC SS SC CS CC`),
the registers `SD`, `SW`, `TN`, `SN`, `CN`; a bit inside a word (`D100.5`: the MC protocol has no masked write, so it would be a
read-modify-write); word access to a bit device (`M16` as `uint16`); 64-bit types, strings, arrays and BCD.

Pin the identity on `cpu_type` (and `cpu_code`) from `opentag-engine identity`: they come from the PLC (read CPU model). `plc_type`,
`protocol` and `frame` in the same answer are only what the device is configured with, so pinning them proves nothing. A write is
answered by an end code: `0` is done, any other is a rejection (`write.device_rejected`, the end code in the text); the MC reference
does not say whether a rejected write of **two** words leaves both untouched, so look at the value after one. No answer after sending
is **unknown** (the socket is closed; the read-back decides). Check that the PLC allows writes from the Ethernet module (the
remote-password and "write in RUN" settings can make it answer with an end code). Nothing was validated on a real PLC.

