# Siemens S7

![Siemens S7 settings in the New Device wizard](../../assets/drivers/s7.png)
*The Siemens S7 settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*


| key | type | default | Notes (KEPServerEX source) |
|---|---|---|---|
| `rack` | int | 0 | `siemens_tcpip_ethernet.DEVICE_S7_COMMUNICATIONS_CPU_RACK` (0..7) |
| `slot` | int | 1 | `siemens_tcpip_ethernet.DEVICE_S7_COMMUNICATIONS_CPU_SLOT` (0..31) |
| `max_pdu` | int | 480 | `siemens_tcpip_ethernet.DEVICE_S7_COMMUNICATIONS_MAX_PDU` (240..960; PDU requested at connect and used to plan blocks of at most `max_pdu` − 18 bytes; a smaller negotiated PDU splits reads, D-051) |
| `link_type` | int \| str \| null | null | `siemens_tcpip_ethernet.DEVICE_S7_COMMUNICATIONS_300_400_1200_1500_LINK_TYPE` (TSAP connection type: 1 = PG, 2 = OP, 3 = PC; also `"PG"`/`"OP"`/`"PC"`; null = 3, Kepware's default "PC"; enum values assumed, D-050) |
| `byte_order_big` | bool | true | `siemens_tcpip_ethernet.DEVICE_ADDRESSING_BYTE_ORDER` (false = Kepware "Little Endian": the bytes of every 16/32/64-bit value reversed; not applied to timers, counters, strings) |
| `max_gap` | int | 16 | — (unused bytes allowed between merged tags; timers/counters: `max_gap` / 2 elements) |
| `nonnormal_float` | "zero" \| "unmodified" | "zero" | — (NaN/Inf/denormal REAL/LREAL; Kepware's channel default "Replace with Zero") |
| `bind_address` | str \| null | null | local IP address to connect from ([more](../../driver_params.md#local-address-and-host-names)) |

**No browse.** S7 has no service that lists tags: symbol names exist only in the TIA Portal project, so the browse route
answers 409 with that reason. Add tags by hand (`DB1,REAL8`, `M10.3`, `I0.0`, `QW4`) or generate many from a template
(`tags:generate`, `step: "auto"` with `unit_bits: 8`).

**Writes.** Bits, bytes, words, double words and REAL in `DB` and `M` can be written, off by default and only where every layer of
[PLC writes](../../configuration/writes.md#siemens-s7) is on. Everything else is read-only (D-758).

8-bit, BCD and date types (D-470):

| dtype | S7 address | read as |
|---|---|---|
| `int8`, `uint8` | `B`, `BYTE`, `C`, `CHAR` (`DB1,B0`, `MB10`) | one byte, signed or unsigned (KEPServerEX Char and Byte) |
| `bcd16` | `W`, `WORD` | four BCD digits, 0 to 9999 |
| `bcd32` | `D`, `DWORD` | eight BCD digits, 0 to 99999999 |
| `date` | `DT` (DATE_AND_TIME, 8 bytes BCD), `DTL` (12 bytes), `DATE` (days since 1990-01-01) | an instant in UTC |

A digit above 9 is `bad_decode`. `DT` and `DTL` hold the PLC's local time: set `params.device_timezone` (an IANA name or
a fixed offset) and the value is converted to UTC; without it the PLC's clock is taken as UTC. A `date` tag is published
as ISO 8601 text (`2026-11-16T10:15:00.000Z`) and is a DateTime in the OPC UA server and in Sparkplug.
