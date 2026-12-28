# Modbus TCP

![Modbus TCP settings in the New Device wizard](../../assets/drivers/modbus-tcp.png)
*The Modbus TCP settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*


| key | type | default | Notes (KEPServerEX source) |
|---|---|---|---|
| `unit_id` | int | 0 | `servermain.DEVICE_ID_STRING` `<ip>.N` → N |
| `zero_based` | bool | true | `modbus_ethernet.DEVICE_ZERO_BASED_ADDRESSING` |
| `zero_based_bit` | bool | true | `modbus_ethernet.DEVICE_ZERO_BASED_BIT_ADDRESSING` |
| `modicon_bit_order` | bool | false | `modbus_ethernet.DEVICE_MODICON_BIT_ORDER` |
| `byte_order_big` | bool | true | `modbus_ethernet.DEVICE_MODBUS_BYTE_ORDER` (true = standard big-endian bytes in a register) |
| `first_word_low` | bool | true | `modbus_ethernet.DEVICE_FIRST_WORD_LOW` |
| `first_dword_low` | bool | true | `modbus_ethernet.DEVICE_FIRST_DWORD_LOW` |
| `max_coils` | int | 64 | `modbus_ethernet.DEVICE_OUTPUT_COILS` (bits per FC01 request) |
| `max_discrete` | int | 64 | `modbus_ethernet.DEVICE_INPUT_COILS` (bits per FC02 request) |
| `max_input` | int | 64 | `modbus_ethernet.DEVICE_INTERNAL_REGISTERS` (registers per FC04 request) |
| `max_holding` | int | 64 | `modbus_ethernet.DEVICE_HOLDING_REGISTERS` (registers per FC03 request) |
| `max_gap` | int | 4 | — (unused registers allowed between merged tags) |
| `max_gap_bits` | int \| null | null | — (FC01/02 gap in bits; null = `max_gap` × 16) |
| `nonnormal_float` | "zero" \| "unmodified" | "zero" | channel `servermain.CHANNEL_NON_NORMALIZED_FLOATING_POINT_HANDLING` (0 = zero, 1 = unmodified) |
| `close_on_timeout` | bool | true | `modbus_ethernet.DEVICE_ETHERNET_CLOSE_TCP_SOCKET_ON_TIMEOUT` |
| `bind_address` | str \| null | null | local IP address to connect from ([more](../../driver_params.md#local-address-and-host-names)) |

**No browse.** Modbus has register numbers only, no names or types to list, so the browse route answers 409 with that reason.
Generate many tags from a range with `tags:generate` (`{"range": {"from": 40001, "to": 40100}}`; `step: "auto"` advances by the
dtype's size in registers).

8-bit, BCD and date types (D-470): `bcd16` reads one register and `bcd32` two (the same word order as a 32-bit integer)
as binary-coded decimal, 0 to 9999 and 0 to 99999999; they also work as arrays (`400001[4]`). A register that holds a
digit above 9 is `bad_decode`, never a number. `int8`, `uint8` and `date` are refused when the tags are planned
(`bad_config`): a register is 16 bits and Modbus has no date type.
