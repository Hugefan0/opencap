# `Device.params` contract per driver

The same keys, types and ranges are served by the API as JSON Schema: `GET /api/v1/drivers/{name}` (`params_schema`, from
the `catalogue.json` of the driver's crate), together with the dtypes and address examples. This page adds the KEPServer
source of each key and the meaning. Each driver has a page of its own with examples and limits: [Drivers](drivers/index.md).

The KEPServerEX import writes these keys; hand edits go in the device's `params` in `project.json` (or in the web UI). The
drivers read them by the same rules: a missing key and `null` mean the default below, a bool may also be written as 1 or 0, the
case of a name such as `"tcp"` does not matter where the driver has a fixed list of names (`melsec_mc` and `nonnormal_float` want
them exactly), and an unknown key is ignored.

KEPServer keys are shown without the driver prefix where obvious.

## Local address and host names

`host` may be an IP address or a name. A name is looked up **at every connect and reconnect**, and the engine keeps no
resolved address in between, so a device that moves under a DNS or hosts-file name is followed
([how long the operating system keeps a name](deployment.md#host-names-and-a-local-address)). The log line `device.connected`
has the address that was reached in `address` (not for `ab_pccc` behind a name without an IPv4 address, and not for serial
ports, SNMP and the simulator).

| key | type | default | meaning |
|---|---|---|---|
| `bind_address` | str \| null | null | the local address the device's connections leave from: an IPv4 or IPv6 address of this computer, written as numbers. Empty or null: the operating system chooses |

`modbus_tcp`, `modbus_rtu` and `ab_df1` (`transport: tcp`), `dnp3` (`tcp`, `udp`), `iec104` (all connections of a redundancy
group), `ab_logix`, `enip`, `s7`, `melsec_mc`, `omron_fins`, `ads`, `bacnet_ip` and `opcua_client` take it. No adapter names and
no zone index (`fe80::1%3`).

- A value that is not an address, or a name of an adapter, is a configuration error. So is a value on a driver that cannot use
  it: `ab_pccc` (libplctag opens its own socket), `snmp` (its library does) and a serial port.
- The family must fit: an IPv4 `bind_address` reaches only IPv4 addresses. Of a name, only the addresses of that family are tried.
- When this computer does not have the address, the device is not connected and nothing goes over another address:
  `channel.bind_failed` is logged once, the device status shows why, the other devices go on, and it is tried again with the usual
  backoff. `opentag-engine check` reports it as an error.
- It sets the source address. Which network adapter carries the packets is still decided by the routing table of the computer.
- `bacnet_ip` is IPv4 only, and `bind_address` cannot be combined with `discover` unless a `bbmd` is set (a socket bound to one
  address does not hear the broadcast answers).

## modbus_tcp
| key | type | default | KEPServer source |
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

Three more keys are read only when a tag of the device is written ([Writes](configuration/writes.md), off by default); the
API does not list them:

| key | type | default | meaning |
|---|---|---|---|
| `write_mask_register` | bool | false | the device supports FC22, so a bit in a holding register can be written; without it such a write is refused |
| `write_use_fc15` | bool | false | write a coil with FC15, for devices that lack FC05 |
| `write_use_fc16` | bool | false | write a 16-bit register with FC16, for devices that lack FC06 |

## ab_logix  (Micro800 and ControlLogix/CompactLogix, symbolic tags)
| key | type | default | KEPServer source |
|---|---|---|---|
| `micro800` | bool | false | true when the KEPServer driver is "Allen-Bradley Micro800 Ethernet" |
| `path` | str \| null | null | CIP route after the IP in `DEVICE_ID_STRING`, e.g. `"1,0"` from `<ip>,1,0` |
| `slot` | int \| null | null | last element of `path` (backplane slot), e.g. 0 |
| `max_batch` | int | 40 | — (tags per read call) |
| `batching` | "auto" \| "on" \| "off" | "auto" | — (Micro800 Multiple Service Packet: auto = probe on connect) |
| `connection_size` | int \| null | null | `controllogix_ethernet.DEVICE_CONNECTION_SIZE_BYTES` (wire estimate; also the Forward Open size: above 511 B a Large Forward Open is tried first) |

## ab_pccc  (SLC / MicroLogix / PLC-5 data-table addresses over EtherNet/IP, through libplctag)
| key | type | default | KEPServer source |
|---|---|---|---|
| `path` | str \| null | null | CIP route after the IP, if any |
| `max_elements` | int | 100 | — (elements per file-block read) |
| `max_gap` | int | 4 | — (unused elements allowed between merged tags) |
| `request_size` | int | 232 | `controllogix_ethernet.DEVICE_REQUEST_SIZE` (max data bytes per read; clamped to 255, the PCCC 1-byte limit) |
| `file_check` | bool | true | — (accepted but **has no effect**: the processor file directory is not read on EtherNet/IP, and not over DF1 either; a block for a missing or short file is rejected by the PLC itself and the tags report `bad_config`. An explicit `true` gives a warning at load and in `opentag-engine check`) |

## s7
| key | type | default | KEPServer source |
|---|---|---|---|
| `rack` | int | 0 | `siemens_tcpip_ethernet.DEVICE_S7_COMMUNICATIONS_CPU_RACK` (0..7) |
| `slot` | int | 1 | `siemens_tcpip_ethernet.DEVICE_S7_COMMUNICATIONS_CPU_SLOT` (0..31) |
| `max_pdu` | int | 480 | `siemens_tcpip_ethernet.DEVICE_S7_COMMUNICATIONS_MAX_PDU` (240..960; PDU requested at connect and used to plan blocks of at most `max_pdu` − 18 bytes; a smaller negotiated PDU splits reads, D-051) |
| `link_type` | int \| str \| null | null | `siemens_tcpip_ethernet.DEVICE_S7_COMMUNICATIONS_300_400_1200_1500_LINK_TYPE` (TSAP connection type: 1 = PG, 2 = OP, 3 = PC; also `"PG"`/`"OP"`/`"PC"`; null = 3, Kepware's default "PC"; enum values assumed, D-050) |
| `byte_order_big` | bool | true | `siemens_tcpip_ethernet.DEVICE_ADDRESSING_BYTE_ORDER` (false = Kepware "Little Endian": the bytes of every 16/32/64-bit value reversed; not applied to timers, counters, strings) |
| `max_gap` | int | 16 | — (unused bytes allowed between merged tags; timers/counters: `max_gap` / 2 elements) |
| `nonnormal_float` | "zero" \| "unmodified" | "zero" | — (NaN/Inf/denormal REAL/LREAL; Kepware's channel default "Replace with Zero"; the importer writes it for modbus_tcp only) |

## melsec_mc
| key | type | default | KEPServer source |
|---|---|---|---|
| `plc_type` | "Q" \| "L" \| "QnA" \| "iQ-L" \| "iQ-R" | "Q" | `mitsubishi_ethernet.DEVICE_CPU` / `DEVICE_MODEL` (importer writes "Q", a guess; only "iQ-R" changes the frames, D-054) |
| `protocol` | "tcp" \| "udp" | "tcp" | `mitsubishi_ethernet.DEVICE_IP_PROTOCOL` (0 = UDP, 1 = TCP) |
| `first_word_low` | bool | true | `mitsubishi_ethernet.DEVICE_FIRST_WORD_LOW` (word order of every 32/64-bit value) |
| `frame` | "3E" | "3E" | — (MC protocol 3E frame, binary; nothing else is supported) |
| `max_words` | int | 960 | — (words per batch read, 1..960, the MC 3E limit) |
| `max_gap` | int | 16 | — (unused words allowed between merged tags) |
| `nonnormal_float` | "zero" \| "unmodified" | "zero" | — (channel `CHANNEL_NON_NORMALIZED_FLOATING_POINT_HANDLING`; not written by the importer for this driver) |
| `network` | int | 0 | `DEVICE_ID_STRING` `:Nzzz` network number (not imported) |
| `pc` | int | 255 | `DEVICE_ID_STRING` `:XXX` PC number (not imported; 255 = the connected station) |
| `dest_moduleio` | int | 1023 (0x3FF) | `mitsubishi_ethernet.DEVICE_CPU` (0x3FF = own CPU, 0x3E0..0x3E3 = CPU No. 1..4; not imported yet) |
| `dest_modulesta` | int | 0 | — (3E request destination module station) |

## omron_fins  (Omron CS1/CJ1/CJ2 over FINS/UDP or FINS/TCP; read-only)
Addresses are KEPServerEX "Omron FINS Ethernet" syntax (docs/protocols/omron-fins.md §5): `D100`, `CIO10.05`,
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

dtypes: `bool` (bits and flags), `int16`/`uint16`, `int32`/`uint32`/`float32` (two words), 64-bit types (four words),
`string`. KEPServerEX BCD and LBCD are `uint16`/`uint32` with the `D` suffix (Short/Long with `D` = signed BCD).

## dnp3  (DNP3 / IEEE 1815 master over TCP, serial lines and UDP; read-only)
Addresses `<type>:<index>[.<attribute>]` (`AI:12`, `BI:3`, `CNT:0`, `AI:4.FLAGS`) or KEPServerEX `OBJ.VAR.IDX.SUB`
(`30.0.12.Value`). Port normally 20000. See docs/drivers/dnp3/index.md.

| key | type | default | meaning |
|---|---|---|---|
| `master_address` | int 0-65519 | 3 | data link address of OpenTag (KEPServerEX "DNP Client Address") |
| `outstation_address` | int 0-65519 | 4 | data link address of the outstation (KEPServerEX "DNP Server Address") |
| `integrity_interval_s` | int | 3600 | seconds between integrity polls; 0: only at connect, restart and overflow |
| `class1_events`, `class2_events`, `class3_events` | bool | true | classes of the event poll; all false: every scan reads class 0 |
| `unsolicited` | bool | false | send ENABLE_UNSOLICITED for the selected classes |
| `update_mode` | `poll` \| `subscribe` | `poll` | `subscribe`: every event reaches its tags as reported, with its own time (push path, D-495) |
| `event_poll_ms` | int 0 or 50-3600000 | 1000 | `subscribe`: ms between event polls; 0 needs `unsolicited` |
| `analog_variation` | int 0-6 | 0 | also read g30 in this variation (5 float, 6 double); 0: the outstation's default |
| `device_time` | `auto` \| `always` \| `never` | `auto` | time stamp of events: the outstation's or the arrival time |
| `transport` | `tcp` \| `serial` \| `udp` \| `unmapped` | `tcp` | `serial`: `host` is the device path (`/dev/ttyUSB0`, `COM3`), `port` 0, with the [serial keys](#serial-lines-transport-modbus_rtu-ab_df1-dnp3) below; `udp`: datagrams to `host:port` |
| `link_confirm` | bool | false | send user data with link-layer confirmation, and again when it is not acknowledged (any transport; meant for a serial line that loses frames) |
| `local_port` | int 0-65535 | 0 | `udp`: the local port the outstation answers to; 0: any free one. Devices may share a port |

dtypes: `bool`, the integer and float types; `string` only for `.TIME`.

## bacnet_ip  (BACnet/IP client, read-only)
Addresses are `AI:1`, `AV:3.PV`, or KEPServerEX's `AnalogValue.100.PresentValue [COV]`
([driver page](drivers/bacnet-ip/index.md)). `host`/`port` are the device (47808).

| key | type | default | meaning |
|---|---|---|---|
| `device_instance` | int 0-4194302 | the device at `host` | instance of the Device object; checked against what answers |
| `max_apdu` | int 50-1476 | 1476 | largest APDU accepted and planned for, bytes; the device's own limit is learned when connecting |
| `segmentation` | bool | true | accept segmented replies |
| `max_per_request` | int 1-200 | 20 | properties per ReadPropertyMultiple |
| `read_method` | `auto` \| `multiple` \| `single` | `auto` | `auto`: ReadPropertyMultiple, ReadProperty for a device without it |
| `read_reliability` | bool | false | read Reliability with every present value, not only when FAULT is set |
| `network` | int 1-65534 | none | network number of a device behind a router (`host` is the router) |
| `mac` | hex text | learned with Who-Is | the device's address on that network, e.g. `0B` |
| `discover` | bool | false | find the device with Who-Is: `host` is a broadcast address (not used with `bbmd`); needs `device_instance` |
| `bbmd` | `host` or `host:port` | none | register with this BBMD as a foreign device |
| `bbmd_ttl` | int 10-65535 | 600 | foreign device time-to-live, s; renewed at half |
| `local_port` | int | 0 (any; `port` for a broadcast `discover`) | local UDP port; devices that name the same port share one socket |
| `cov_lifetime` | int 10-86400 | 300 | SubscribeCOV lifetime of `COV` tags, s; renewed at half |
| `cov_poll` | int 0-86400 | 60 | read a COV object anyway after this long without news, s; 0 = never |

dtypes: `bool` (binary objects), `int16`/`uint16`, `int32`/`uint32`, `int64`/`uint64`, `float32`/`float64`,
`string`. KEPServerEX import: `DEVICE_ID_STRING` is the device instance; mapped with `discover: true` and
host `255.255.255.255`, to be confirmed.

## snmp  (SNMP v1, v2c, v3 manager, read-only)
Addresses are an OID, as numbers or a common name and index: `1.3.6.1.2.1.1.3.0`, `sysUpTime.0`, `ifInOctets.2`;
`next:` reads the object after it ([driver page](drivers/snmp/index.md)). `host`/`port` are the agent (161).
Secrets are never in the project: `*_env` params name environment variables, and `community`, `username`,
`password` and similar keys are refused.

| key | type | default | meaning |
|---|---|---|---|
| `version` | `1` \| `2c` \| `3` | `2c` | SNMP version |
| `community_env` | text | none (community `public`) | environment variable holding the community (v1, v2c) |
| `username_env`, `auth_password_env`, `priv_password_env` | text | none | environment variables holding the v3 user and passphrases |
| `security_level` | `noAuthNoPriv` \| `authNoPriv` \| `authPriv` | `authPriv` | v3 only |
| `auth_protocol` | `md5` \| `sha` \| `sha224` \| `sha256` \| `sha384` \| `sha512` | `sha` | v3 authentication |
| `priv_protocol` | `des` \| `aes` \| `aes192` \| `aes256` | `aes` | v3 privacy (`aes` is AES-128) |
| `key_extension` | `reeder` \| `blumenthal` | `reeder` | key lengthening for AES-192/256 |
| `context` | text | empty | v3 context name |
| `max_per_request` | int 1-60 | 10 | objects per GET (halved on tooBig) |
| `use_bulk` | bool | true | walk with GETBULK (v2c, v3) |
| `bulk_repetitions` | int 1-100 | 10 | max-repetitions of a GETBULK |
| `max_walk` | int 100-1000000 | 20000 | objects read at most per browse listing |
| `browse_root` | OID | `1.3.6.1.2.1` | where Browse tags starts |
| `traps` | bool | false | receive v1/v2c traps and informs from the agent on the push path; the tags stay polled (D-500). Not with version 3 |
| `trap_port` | int 0-65535 | 1162 | UDP port of the listener (162 needs a privilege, see the driver page); 0 = the system chooses |
| `trap_bind` | IP \| `auto` | `auto` | address the listener binds: `auto` is the local address used to reach the agent |
| `trap_community_env` | text | none | environment variable holding the community of the agent's notifications (else `community_env`, else `public`) |

Two special addresses read the notification listener (only with `traps`): `trap.last_oid` (`string`) and `trap.count` (integer).
dtypes: the integer and float types, `bool` (1 true, 0 and 2 false), `string`. KEPServerEX import: host and
port; the community and v3 credentials are not imported (set the `*_env` params).

## ads  (Beckhoff ADS / TwinCAT, read-only)
Addresses are a symbol (`MAIN.nCounter`, `GVL.Pumps[2].rSpeed`, `MAIN.wStatus.3`), an index group and offset (`0x4020:100`,
`M:100.3`) or an absolute `%MW10` ([driver page](drivers/ads/index.md)). `host`/`port` are the PLC's TCP address (48898).
There is no secret: the PLC needs a route for this client's AMS NetId.

| key | type | default | meaning |
|---|---|---|---|
| `ams_net_id` | text | host's IPv4 address and `.1.1` | the PLC's AMS NetId, six numbers |
| `ams_port` | int 1-65535 | 851 | the PLC runtime's AMS port (852 second runtime, 801 TwinCAT 2) |
| `source_net_id` | text | local IPv4 address and `.1.1` | this client's AMS NetId, as the PLC's route table has it |
| `source_port` | int 1-65535 | 32905 | this client's AMS port |
| `max_read_bytes` | int 16-65536 | 4096 | the most bytes one Read asks for |
| `max_gap` | int 0-1024 | 16 | variables of one index group this close share a Read |
| `symbol_check_s` | int 0-86400 | 30 | seconds between checks of the symbol table version (0: never) |
| `max_upload_bytes` | int 65536-268435456 | 16 MiB | the most bytes of symbol or data type table read |
| `max_array` | int 1-100000 | 1000 | the most elements of an array a browse lists |
| `update_mode` | `poll` \| `subscribe` | `poll` | `subscribe`: device notifications on change (push path, D-497) |
| `notify_cycle_ms` | int 1-3600000 | 100 | subscribe: shortest time between two notifications of a variable |
| `notify_max_delay_ms` | int 0-3600000 | 0 | subscribe: longest time the PLC may hold a change back (0: at once) |
| `notify_max_bytes` | int 1-65536 | 4096 | subscribe: most bytes one notification covers; a larger tag stays polled |
| `keepalive_s` | int 0-86400 | 10 | subscribe: seconds between checks that the PLC answers and has not restarted (0: never) |
| `notify_check_s` | int 0-86400 | 60 | subscribe: seconds between reads comparing notified values with the last notification (0: never) |

dtypes: the integer and float types, `bool`, `string`. KEPServerEX import: driver `Beckhoff TwinCAT`, the identifier as an
AMS NetId or IP address, port 48898; the other properties are not read.

## iec104  (IEC 60870-5-104 controlling station over TCP; read-only)
Addresses `[<CA>.]<IOA>[.<TYPE>][.<ATTRIBUTE>]` (`47.1001`, `47.1001.M_ME_NC_1`, `1001.SP`, `47.1001.NT`, `47.1001.TIME`;
[driver page](drivers/iec104/index.md)). `host`/`port` are the station's TCP address (2404). There is no secret in the
settings, only the paths of the TLS files. Only interrogations are sent (general, counter with FRZ 0, read): never a command, set point, clock sync or reset.

| key | type | default | meaning |
|---|---|---|---|
| `common_addresses` | list of int 1-65534 | `[1]` | the stations interrogated (the common addresses the tags name are added) |
| `originator_address` | int 0-255 | 0 | originator address sent in every request |
| `k` | int 1-32767 | 12 | most I frames sent and not yet acknowledged |
| `w` | int 1-`k` | 8 | received I frames after which an S frame is sent |
| `t0_s` | seconds | 30 | establishing the TCP connection |
| `t1_s` | seconds | 15 | an I frame, STARTDT or TESTFR must be acknowledged within this time or the connection is closed |
| `t2_s` | seconds | 10 | received I frames are acknowledged after this long (smaller than `t1_s`) |
| `t3_s` | seconds | 20 | idle time before a TESTFR |
| `gi_interval_s` | int 0-2592000 | 3600 | seconds between general interrogations (0: at connect and after an end of initialisation) |
| `counter_interval_s` | int 0-2592000 | 0 | seconds between counter interrogations (0: at connect); only when a tag reads integrated totals |
| `gi_timeout_s` | seconds | 30 | an interrogation must be confirmed and terminated within this time |
| `time_zone` | IANA name | `UTC` | the zone of the station's CP24/CP56 time tags |
| `use_device_time` | bool | true | the station's time tags become `source_ts` (false: arrival time) |
| `standby_connections` | list of str | `[]` | more connections to the **same station**, `host` or `host:port` each (IPv6 as `[2001:db8::7]:2404`), at most 7: a [redundancy group](drivers/iec104/index.md#redundancy-group) |
| `standby_retry_s` | seconds | 10 | how long after it failed a connection that is not in use is opened again |
| `tls` | bool | false | speak [TLS](drivers/iec104/index.md#tls) with a certificate on both sides (IEC 62351-3; the usual port is 19998) |
| `tls_server_name` | str \| null | null | the name or address in the station's certificate; null: the host of the connection |
| `ca_file` | str \| null | null | path of the certificates of the authorities that sign the station's certificate; needed with `tls` |
| `certificate`, `private_key` | str \| null | null | paths of OpenTag's certificate (with its chain) and key; needed with `tls` |

`ca_file`, `certificate` and `private_key` are chosen on the computer of the engine only (`opentag-engine config import`, D-772): the
API and the web UI refuse a path that the project does not have yet.

Quality: IV, OV, an invalid counter or a non-finite float is `bad_decode`; NT is `stale`; SB and BL stay `good`. dtypes:
`bool`, the integer and float types, `string` (for `.TIME`). KEPServerEX import: driver "IEC 60870-5-104 Client",
tag addresses are converted ([table](drivers/iec104/index.md#importing-from-kepserverex)). The property keys come from public clients of KEPServerEX's Configuration API, not from a real export (D-777).
Each starts with `iec_60870_5_104_master.`:

| KEPServerEX property | becomes |
|---|---|
| `CHANNEL_DESTINATION_HOST`, `CHANNEL_DESTINATION_PORT` | `host`, `port` |
| `CHANNEL_CONNECT_TIMEOUT` | `t0_s` |
| `CHANNEL_T1_SEC`, `CHANNEL_T2_SEC`, `CHANNEL_T3_SEC` | `t1_s`, `t2_s`, `t3_s` |
| `CHANNEL_K`, `CHANNEL_W` | `k`, `w` |
| `CHANNEL_ORIGINATOR_ADDRESS` | `originator_address` |
| `CHANNEL_COT_SIZE` | nothing; 1 is reported, because OpenTag speaks the standard's two octets |
| `CHANNEL_RX_BUFFER_SIZE`, `CHANNEL_INCREMENTAL_TIMEOUT`, `CHANNEL_FIRST_CHAR_WAIT` | nothing: the engine has no such setting |
| `DEVICE_COMMON_ADDRESS` | `common_addresses` (0 is no station: reported) |
| `DEVICE_PERIODIC_GI_INTERVAL`, `DEVICE_PERIODIC_CI_INTERVAL` | `gi_interval_s`, `counter_interval_s` (minutes become seconds) |
| `DEVICE_GI_INITIALIZATION`, `DEVICE_CI_INITIALIZATION` | nothing; 0 (none) is reported, because OpenTag always asks once after it connects |
| `DEVICE_TIME_SYNC_INITIALIZATION`, `DEVICE_TEST_PROCEDURE`, `DEVICE_TEST_PROCEDURE_PERIOD` | nothing: OpenTag never sends them; reported when they are on |
| `DEVICE_POLLED_READS` | nothing: values come with interrogations and as the station sends them |
| `DEVICE_REQUEST_TIMEOUT`, `DEVICE_ATTEMPT_COUNT`, `DEVICE_INTERROGATION_REQUEST_TIMEOUT`, `DEVICE_INTERROGATION_ATTEMPT_COUNT` | nothing: set `gi_timeout_s` if an interrogation takes longer than 30 s |
| `DEVICE_PLAYBACK_EVENTS`, `DEVICE_PLAYBACK_BUFFER_SIZE`, `DEVICE_PLAYBACK_RATE` | nothing: OpenTag keeps the newest value |

The time zone of the station is not read: the report asks to set `time_zone`.

## enip  (generic EtherNet/IP, CIP explicit messaging; read-only)
Addresses `asm:<instance>`, `attr:<class>/<instance>/<attribute>` or `all:<class>/<instance>`, with `+<byte offset>`, `.<bit>` and
`:short`, `:string` or `:ascii` for a string (`asm:100+2`, `asm:100+12.3`, `attr:0x01/1/7`; [driver page](drivers/enip/index.md)).
`host`/`port` are the device's TCP address (44818). There is no secret. Only Get_Attribute_Single and Get_Attributes_All are sent.

| key | type | default | meaning |
|---|---|---|---|
| `max_reply_bytes` | int 16-65000 | 4096 | the most data bytes one reply may hold: a tag reaching past it is refused at planning, a longer frame is not read |

dtypes: `bool`, `int8`, `uint8`, the 16, 32 and 64 bit integers, `float32`, `float64`, `string`. `bcd16`, `bcd32` and
`date` are refused with what to use instead. No KEPServerEX import: KEPServerEX has no generic EtherNet/IP device.

## opcua_client
| key | type | default | KEPServer source |
|---|---|---|---|
| `endpoint` | str | `opc.tcp://<host>:<port>` | `opcuaclient.CHANNEL_UA_SERVER_ENDPOINT_URL` (channel level) |
| `security_policy` | str | "None" | `opcuaclient.CHANNEL_UA_SERVER_SECURITY_POLICY` |
| `message_mode` | str | "None" | `opcuaclient.CHANNEL_UA_SERVER_MESSAGE_MODE` |
| `username_env` | str \| null | null | set only when the channel has a username: name of the env var holding it |
| `password_env` | str \| null | null | set only when the channel has a password: name of the env var holding it |
| `update_mode` | str | "poll" | — (`poll`: the Read service at the scan rate; `subscribe`: monitored items, values arrive between scans, D-461; KEPServerEX's name `exception` is accepted for `subscribe`; not set by the import) |
| `publishing_interval_ms` | int \| null | null | `opcuaclient.DEVICE_SUBSCRIPTION_PUBLISHING_INTERVAL_MILLISECONDS` (subscribe mode; null = the device's fastest rate group, at most 5000) |
| `sampling_interval_ms` | int \| null | null | `opcuaclient.DEVICE_MONITORED_ITEMS_SAMPLE_INTERVAL_MILLISECONDS` (subscribe mode; null = each tag's rate, 0 = as fast as the server samples, -1 = the publishing interval) |
| `queue_size` | int \| null | null | — (subscribe mode; monitored item queue, oldest discarded; null = the samples of one publishing interval and one more) |
| `keepalive_ms` | int | 5000 | — (subscribe mode; a subscription without changes sends a keep-alive about this often) |
| `max_items_per_subscription` | int \| null | null | — (subscribe mode; null = one subscription for the device) |
| `certificate` | str \| null | null | — (client certificate path, DER or PEM; needed by a security policy other than None) |
| `private_key` | str \| null | null | — (its key; a self-signed pair is generated at both paths when both files are missing) |
| `private_key_password_env` | str \| null | null | — (**not implemented yet**: the driver ignores it, so an encrypted private key is not read) |
| `server_certificate` | str \| null | null | — (**not implemented yet**: the driver ignores it and takes the server's certificate from GetEndpoints; trust it with `pki_dir/trusted`) |
| `pki_dir` | str \| null | null | — (the client's certificate store: `trusted/`, `rejected/`; null = `opentag/opcua-client-pki` in the user's state directory, which must belong to the user running the engine, D-658) |
| `trust_server_certs` | bool | false | — (accept a server certificate that is not in `trusted/`; off = fail closed) |
| `allow_insecure_password` | bool | false | — (send the user name and password over security policy None, where everybody on the network can read them; off = the device does not connect and its last error says why, D-737) |
| `application_uri` | str | "urn:opentag:client" | — (must match the client certificate's URI) |
| `max_items` | int | 100 | — (monitored items per CreateMonitoredItems, nodes per Read, tags per block) |
| `session_timeout_ms` | int | 60000 | — (requested session timeout; a dropped session is cleaned up on the server after it) |
| `channel_lifetime_ms` | int \| null | null | — (requested lifetime of the secure channel's security token, at least 1000; renewed after three quarters of it; null = 60000) |

Credentials are **never** copied from the KEPServer export into any generated file.

opcua_client addresses are NodeIds: `ns=7;s=LTI002_PV`, `i=2258`, `ns=4;g=<guid>`. The forms
`b=<base64>` and `nsu=<namespace uri>` are refused. Params named `username`, `password` (or
`user`, `passwd`, `private_key_password`) are rejected: put secrets in environment variables
and name them in the `*_env` params. Security policy names: `None`, `Basic256Sha256`,
`Aes128_Sha256_RsaOaep`, `Aes256_Sha256_RsaPss` (case and underscores do not matter); message
mode `None`, `Sign` or `SignAndEncrypt`. See docs/decisions.md D-045.

## Serial lines: `transport`  (modbus_rtu, ab_df1, dnp3)
A serial device is reached through `params.transport` (`engine/crates/opentag-serial`; [guide](drivers/serial/index.md)):

| `transport` | reached at | notes |
|---|---|---|
| `tcp` (default) | `host:port` | raw TCP to a serial-over-TCP gateway / virtual COM server (TCP server mode): the socket carries the serial bytes, the gateway owns baud and parity |
| `serial` | `host` = device path (`/dev/ttyUSB0`, `COM3`), `port` 0 | local port, opened exclusively with `baudrate`/`bytesize`/`parity`/`stopbits`. Mark or space parity and 1.5 stop bits cannot be opened: the connect error says so |
| `udp` | `host:port` | `dnp3` only: datagrams to the outstation |
| `rfc2217` | `host:port` | Telnet COM-port-control server (RFC 2217). **Not supported**: the device never connects and its last error says so |
| `unmapped` | — | what `opentag-engine import-kep` writes for a KEPServer COM port: the device is **skipped with a warning** until it has a transport, host and port |

Common serial params: `baudrate` (19200), `bytesize` (8), `parity` (`N`/`E`/`O`/`M`/`S`, or none/even/odd), `stopbits`
(1, 1.5, 2), `com_port` (the KEPServer COM port, e.g. `COM112`: it is named in the warning for an unmapped device and in
the system tags; no port is opened by it).

**A KEPServer COM port.** On the KEPServer PC the DF1 PLCs sit behind virtual COM ports that the virtual-COM software
maps to router serial-over-TCP gateways: look up each COM port's gateway address and TCP port there (or in the router),
then set them on the device in `project.json` or the web UI: `host`/`port` of the gateway and `params: {transport: tcp}`
(or `transport: serial` with the local device path as `host`).
Devices on one line (stations / unit ids) share one connection. A device whose transport the driver does
not support stays offline, and its last error says so. Check with `opentag-engine check --site SITE` (the warning is gone)
and `opentag-engine read "SITE/PLC"` (on failure it prints why).

## modbus_rtu  (Modbus RTU on a serial line, or RTU frames over TCP)
Every `modbus_tcp` key above applies unchanged (`unit_id`, `zero_based`, word/byte order, `max_holding`, ...): same
parser, planner and decoder. Plus the serial keys above and:

| key | type | default | meaning |
|---|---|---|---|
| `transport` | `tcp` \| `serial` \| `unmapped` | `tcp` | `tcp` = RTU frames on a TCP socket (gateway in transparent mode); RFC 2217 is not supported |
| `inter_frame_ms` | number \| null | null | silence kept between frames on the line; null = 3.5 characters at `baudrate` (≥ 1.75 ms) |
| `local_echo` | bool | false | drop the echo of our own request (2-wire RS-485 adapters that echo) |
| `close_on_timeout` | bool \| null | null | close the line after a timeout: RTU has no transaction id, so a late reply could otherwise be read as the next one's. Unset: true when the device is alone on its line, false on a multi-drop line (one silent unit must not reopen the line under the others, #68); when it is on, a reply from another unit or function code closes the line too. An explicit true or false always wins |

Devices on one line (same `transport`, host and port, or the same local port) must agree on `baudrate`, `bytesize`,
`parity`, `stopbits` and driver (`ab_df1`: also `error_check`); a mismatch between enabled devices is a config error
at load time (#68).

The importer does not create modbus_rtu devices; configure them by hand.

Two more load-time checks for serial lines (D-196): an explicit DF1 `ack_timeout_ms` that leaves no room for the ENQ retries is a
warning, and the error for two devices of one line that disagree names both devices and the setting.

## ab_df1  (Allen-Bradley DF1 full duplex: SLC 500 / MicroLogix data tables over a serial line)
Addresses, block planning and decoding are `ab_pccc`'s, so `max_elements` (100), `max_gap` (4) and `request_size`
(232, ≤ 255) mean the same. Plus the serial keys above and:

| key | type | default | KEPServer source |
|---|---|---|---|
| `station` | int 0–254 | 1 | `servermain.DEVICE_ID_STRING` (read as decimal; see D-037) — the DST station |
| `src_station` | int 0–254 | 0 | — (our station number on the link) |
| `error_check` | `crc` \| `bcc` | `crc` | the DF1 driver's error-checking property (any `*df1.*ERROR_CHECK*`/`CHECKSUM` key; default CRC, flagged) |
| `transport`, `com_port` | | `unmapped`, `COM<n>` | `servermain.CHANNEL_SERIAL_COMMUNICATIONS_COM_ID` |
| `baudrate`, `bytesize`, `parity`, `stopbits` | | 19200 8N1 | `servermain.CHANNEL_SERIAL_COMMUNICATIONS_BAUD_RATE` / `_DATA_BITS` / `_PARITY` (ASCII code: 78 N, 69 E, 79 O) / `_STOP_BITS` |
| `ack_timeout_ms` | int \| null | null (auto) | — (wait for DLE ACK/NAK after a frame; then DLE ENQ. Auto = `timeout_ms` / (`enq_retries` + 1), at most 1000, so every ENQ retry fits in one attempt; an explicit value that leaves no room for them is a load-time warning, #68) |
| `nak_retries` | int | 3 | — (frame re-sent after a NAK) |
| `enq_retries` | int | 3 | — (ENQs after an ACK timeout) |
| `read_fnc` | `a2` \| `a1` | `a2` | — (protected typed logical read with 3 / 2 address fields) |
| `duplicate_detect` | bool | true | — (drop a frame whose SRC/CMD/STS/TNS repeat the previous one) |
| `close_on_timeout` | bool | false | — (replies are matched by TNS, so a late reply is harmless; demotion still closes the line) |

The whole transaction (frame, NAK/ENQ recoveries, reply) must fit in `device.timeout_ms`.

**Supported:** DF1 full duplex (point to point, or several stations behind a bridge on one line), BCC and CRC,
DLE stuffing, ACK/NAK/ENQ with retries, embedded response symbols, duplicate detection, typed reads of N, F, L, B
(incl. `B3/n` bit numbers), I/O (`I:x.y`, `I:x/b`), S, ST, T/C sub-elements, the processor catalog number
(`opentag-engine identity`). **Not supported:** half-duplex master/slave (the importer flags it), PLC-5 typed reads with
system addresses, DH+/DH-485 routing beyond DST/SRC, the processor file-directory check (`file_check` is not done by
`ab_pccc` either; a missing file is rejected by the PLC's STS 0x10 instead), unsolicited messages from the PLC (ACKed and
dropped), and writes.

## simulator  (computed values for demos, the UI, desktop tests and benchmarks; no network)
No socket is opened and no protocol library is used; `host` and `port` are required by the device model but
ignored (write `"host": "sim", "port": 0`). Values are computed from the address and the clock, so a run is
deterministic for a given clock, `epoch` and seed. Memory registers return their configured value. The importer does not
map KEPServerEX's Simulator driver (its address syntax differs), so a test-bench project sets `"driver": "simulator"` and
simulator addresses in `project.json`. The formulas below are pinned by the vectors in `tests/conformance/simulator/`
(ADR-0014). Decision D-071.

The simulator is also the test double of the write path ([Writes](configuration/writes.md)): a write to a tag that may be
written sets the value in memory, the next read gives it back, and nothing is sent anywhere. Two params exist for such
tests only: `fail_writes` (every write is rejected) and `no_answer_writes` (every write is sent and never answered).

| key | type | default | meaning |
|---|---|---|---|
| `epoch` | int \| str \| null | null | time zero of every waveform: ms since 1970-01-01T00:00:00Z, or ISO 8601 with a zone (`"2026-01-01T00:00:00Z"`); null = the Unix epoch |
| `memory` | map | {} | initial value of memory registers, `{"K0": 12.5, "K1": "text", "K2": true}`; a register not listed is 0 (`""` for a string tag, false for bool) |
| `fail_connect` | bool | false | `connect()` fails every time (`ConnectionLost`): the device shows `bad_comm` and backs off |
| `fail_every_n_reads` | int ≥ 0 | 0 | every n-th `read()` call fails with a communication error (0 = never); the worker retries `device.retries` times, so `1` gives `bad_comm` on every cycle |
| `latency_ms` | int ≥ 0 | 0 | each read takes this long; at or above `device.timeout_ms` the read waits `timeout_ms` and fails with a communication error |
| `bad_decode_tags` | list of tag names | [] | these tags always come back `bad_decode` |

`bad_config` comes from an address the parser rejects, `stale` from a device whose reads stop (e.g. `fail_connect`
after values were read), so a demo project can show every quality.

### Address grammar
Function names and `K` are case-insensitive; spaces around arguments are ignored. Numbers are decimal (`-7`,
`0.25`, `1e3`); an argument written without `.` or exponent is an *integer literal*. Optional arguments in brackets.

| address | dtypes | value |
|---|---|---|
| `RAMP(period_ms, low, high[, step])` | numeric, bool | `steps = (high − low) div │step│ + 1` when low, high and step are all integer literals, else `floor((high − low) / │step│ + 1e-9) + 1`; `k = n mod steps`; value `low + step·k` (step > 0) or `high + step·k` (step < 0). step defaults to 1, must not be 0 |
| `SINE(period_ms, low, high[, phase_deg])` | numeric, bool | `(low+high)/2 + (high−low)/2 · sin(2π · ((e mod period_ms) / period_ms) + phase_deg · π/180)`, clamped to [low, high]; phase defaults to 0 |
| `RANDOM(period_ms, low, high[, seed])` | numeric, bool | `z = splitmix64(seed, n mod 2^64)`, `u = (z >> 11) / 2^53` ∈ [0, 1); integer and bool tags: `low + min(floor(u · (high − low + 1)), high − low)` (both ends reachable); float tags: `low + u · (high − low)`. seed 0..2^64−1, default 0 |
| `SQUARE(period_ms, low, high)` | numeric, bool | `high` while `(e mod period_ms) · 2 < period_ms`, else `low` |
| `CONST(value)` | any | a number, `true`/`false`, or a `"double-quoted string"` (escapes `\"` and `\\` only); must fit the tag's dtype |
| `K<n>` | any | memory register n (0..65535): `params.memory["K<n>"]`, else 0 / `""` / false |
| `TIME` | string | the read time in UTC, `YYYY-MM-DDTHH:MM:SS.mmmZ` |
| `COUNTER` | numeric | 1, 2, 3, … one per good read of the tag by this driver instance (a config reload restarts it); integer tags wrap two's-complement style (int16 32767 → −32768) |

Where `e` = (read time − `epoch`) in whole milliseconds (may be negative), `n = floor(e / period_ms)`, `div` and
`floor` round toward −∞ and `mod` is never negative. `period_ms` is a whole number 1..31 622 400 000 (366 days).
`splitmix64(seed, n)` is the n-th output (n = 0, 1, …) of Vigna's SplitMix64:
`z = seed + (n+1)·0x9E3779B97F4A7C15; z = (z ^ z>>30)·0xBF58476D1CE4E5B9; z = (z ^ z>>27)·0x94D049BB133111EB;
return z ^ z>>31`, all mod 2^64 (seed 1234567 gives 6457827717110365317, 3203168211198807973, …).

Conversion to the tag's dtype: integer tags round half away from zero (Rust `f64::round`); `low`, `high` and `step`
must be whole numbers within the dtype's range. float32 tags are rounded to the nearest float32. bool tags take
`round(value) != 0`, and waveform `low`/`high` must be 0 or 1. Strings only from `CONST`, `K<n>` and `TIME`.
Rejected addresses (unknown function, wrong argument count, `low > high`, a value that does not fit) become
`bad_config` with the reason, as in every driver.
