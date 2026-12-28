# Omron FINS

![Omron FINS settings in the New Device wizard](../../assets/drivers/omron-fins.png)
*The Omron FINS settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*


Addresses use KEPServerEX's "Omron FINS Ethernet" syntax : `D100`, `CIO10.05`,
`W3`, `H5`, `A100`, `E00:00100` (EM bank, decimal), `E00200` (current bank), `T5`/`C7` (present value), `TS5`/`CS7`
(completion flag), `TK1`, `IR2`, `DR3`, `D0D` (BCD), `D200.10H`/`L`/`D`/`E` (strings), `D300[4]`, `D310[2][3]`.

| key | type | default | meaning |
|---|---|---|---|
| `model` | `CS1` \| `CJ1` \| `CJ2` | `CJ1` | address ranges (CJ2: EM banks 13-24, A960-1471, A10000-11535, TK0-127); C-mode and CV-mode CPUs are refused |
| `transport` | `udp` \| `tcp` | `udp` | FINS/TCP runs the node address handshake; KEPServerEX itself only does UDP |
| `dest_node` | int 1-254 | last octet of `host` | DA1, the CPU's Ethernet unit node (TCP: the node the unit reports wins) |
| `dest_network`, `dest_unit` | int | 0, 0 | DNA, DA2 (0 = CPU unit) |
| `src_node` | int 1-254 | UDP: last octet of the local address; TCP: allocated by the unit | SA1; must be a node the unit can answer, unique per line |
| `src_network`, `src_unit` | int | 0, 0 | SNA, SA2 |
| `gateway_count` | int 0-7 | 2 | GCT (7 for 8-level networks) |
| `request_size` | 32, 64, 128, 256, 512, 1024, 1984 | 512 | KEPServerEX Request Size, bytes per read (at most 999 words) |
| `max_gap` | int | 8 | unused elements a read may span to merge two tags |
| `first_word_low` | bool | true | 32/64-bit values: low word at the lower address (Omron native); confirm against KEPServerEX at commissioning |
| `tc_bcd` | bool | true | timer/counter present values are BCD (CS/CJ default); false for CPUs set to binary timers |
| `multi_read` | bool | true | read single-element ranges (scattered words, flags, IR, DR) with one MULTIPLE MEMORY AREA READ (0104) |
| `local_port` | int | 0 | UDP: local port to bind; 9600 for units in static or IP-table mode that reply to the FINS port |
| `bind_address` | str \| null | null | local IP address to connect from ([more](../../driver_params.md#local-address-and-host-names)) |

dtypes: `bool` (bits and flags), `int16`/`uint16`, `int32`/`uint32`/`float32` (two words), 64-bit types (four words),
`string`. An index register (`IR3`, `IR3[4]`) is one 32-bit element and takes `int32`, `uint32` and `float32` only.
KEPServerEX BCD and LBCD are `uint16`/`uint32` with the `D` suffix (Short/Long with `D` = signed BCD).

`bcd16` and `bcd32` (KEPServerEX BCD and LBCD) are tag data types of their own since D-470: a word address reads as
four BCD digits, two words as eight, and the `D` suffix stays for a BCD value in an integer tag. They are refused on a
bit, a flag, a string and on the binary index registers. `int8`, `uint8` and `date` are refused when the tags are
planned.
