# Allen-Bradley PCCC (SLC 500, MicroLogix, PLC-5)

![Allen-Bradley PCCC settings in the New Device wizard](../../assets/drivers/ab-pccc.png)
*The Allen-Bradley PCCC settings in the web UI: **New Channel** or **New Device**, Communications page. Each setting shows its default and a hint.*


| key | type | default | Notes (KEPServerEX source) |
|---|---|---|---|
| `path` | str \| null | null | CIP route after the IP, if any |
| `max_elements` | int | 100 | — (elements per file-block read) |
| `max_gap` | int | 4 | — (unused elements allowed between merged tags) |
| `request_size` | int | 232 | `controllogix_ethernet.DEVICE_REQUEST_SIZE` (max data bytes per read; clamped to 255, the PCCC 1-byte limit) |
| `file_check` | bool | true | — (accepted but **has no effect**: the processor file directory is not read on EtherNet/IP, and not over DF1 either; a block for a missing or short file is rejected by the PLC itself and the tags report `bad_config`. An explicit `true` gives a warning at load / `opentag check`) |

`bind_address` cannot be used with this driver (libplctag opens its own socket): a value is a configuration error
([local address](../../driver_params.md#local-address-and-host-names)).

BCD (D-470): `bcd16` reads a word of an N, B or other 16-bit file and `bcd32` a long of an L file as binary-coded
decimal; a digit above 9 is `bad_decode`. `int8`, `uint8` and `date` are refused when the tags are planned: a data file
has no 8-bit element and no date.

## Array tags (D-505)

A data file is an array of elements, so `{"address": "N7:0", "dtype": "int16", "array": [10]}` is the ten words `N7:0`
to `N7:9`, and `"array": [2, 5]` the same ten as two rows of five (row by row, the PLC has no second dimension of its
own). Each element is decoded as a single value of the tag's `dtype` would be (an `N` word as `int16`, `uint16`,
`bcd16` or a float; an `F` element as `float32`; an `L` element as `int32`; an `ST` element as a string). An array tag
is a read of its own, never merged with the single-value tags around it. The driver asks libplctag for that many
elements (`elem_count`) and libplctag splits what does not fit one packet. One element that does not decode (a digit
above 9 in a `bcd16`) fails the tag. Refused when the tags are planned: an array that starts at a bit, a timer or a
counter (an element is three words: use one tag per `T4:n.ACC`), and an array that would end past element 255. A
short file is the PLC's answer (`bad_config`). Checked against libplctag's `ab_server` (SLC 500 mode); not against a
real processor.
