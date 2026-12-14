# 0022. Generic EtherNet/IP: a native read-only CIP codec, not libplctag and not a crate

- Status: Accepted
- Date: 2026-12-14
- Deciders: technical lead (owner to confirm at merge)
- Follows: ADR-0018 (Rust-only engine, open source first), ADR-0008 (read-only drivers), ADR-0020 (the same pattern for ADS)

## Context
The roadmap row "EtherNet/IP generic (CIP explicit / assembly) driver" asks for reads of assembly instances and generic CIP
attributes from non-Logix devices (drives, I/O blocks), read-only. The engine already speaks EtherNet/IP in three drivers:
`ab_logix` (a native CIP codec for Logix symbolic tags, `engine/drivers/ab_logix/src/cip.rs`), `ab_pccc` and
`ab_pccc_eip` (PCCC, through libplctag, vendored, over FFI).

## Decision
1. **libplctag cannot carry this.** Its API is tag based: a tag string names a PLC family (`protocol=ab_eip`, `plc=...`) and
   a symbolic or data table name, and libplctag builds the CIP request itself (Read Tag 0x4C, PCCC in CIP 0x4B, ...). It
   has no way to ask for an arbitrary class, instance and attribute with Get_Attribute_Single. Its `raw` tag type sends
   a caller-built CIP message, which would work, but then the caller owns the codec anyway and the library would carry a
   write-capable C stack for an unneeded convenience, behind an FFI wrapper that has to be proven read-only. The existing
   `opencap-plctag-sys` crate is for the PCCC drivers and is not used here.
2. **A native codec in its own crate** (`engine/drivers/enip`), not a crate dependency and not a dependency on
   `opencap-driver-ab-logix`. No Rust EtherNet/IP crate that passes the project's checks was found offline (`ciplink` was
   rejected on maturity in D-121 and is PCCC). The `ab_logix` codec was read for the framing and not reused: it carries the
   Logix services (Read Tag, Write Tag, Forward_Open, Multiple Service Packet, the writes) and a driver crate depending on it
   would put that vocabulary in this driver's build. What is needed here is small: the encapsulation header, three
   commands, two CIP services, the logical path segments and the reply parser (about 700 lines with tests).
3. **Unconnected explicit messaging only.** RegisterSession, then each read as SendRRData with a null address item and an
   unconnected data item. No Forward_Open: the driver opens no connection object in the device, so it cannot start a cyclic
   exchange or hold a connection slot that a scanner needs. This costs one TCP round trip per object and read per scan, which
   is what polling does anyway.
4. **A read-only gate in three layers** (as ADR-0020): (a) `codec::Request` has four variants and no other can be built
   (RegisterSession, UnregisterSession, Get_Attribute_Single, Get_Attributes_All); the service constants are the two reads;
   a read has no data after its path. (b) `tests/read_only.rs` encodes thousands of paths and checks every frame is encap
   command 0x65, 0x66 or 0x6F and, in a SendRRData, service 0x0E or 0x01 with nothing after the path; it scans the sources for
   Set_Attribute, Forward_Open, Multiple Service, Unconnected_Send, SendUnitData and others, checks that `write_all` is called
   once, in `conn.rs`, with an encoded request. (c) The simulator counts every encapsulation command and CIP service that
   reaches it and the driver, engine and e2e tests fail when anything but 0x0E and 0x01 arrives. The address parser refuses
   `write:`, `set:`, `svc:`, `reset:` and similar prefixes by name.
5. **No secrets.** EtherNet/IP explicit messaging has no authentication in the base protocol (CIP Security is a separate,
   optional profile and is not implemented). The project holds only host and port.
6. **One request per object.** The reply holds the whole object, so tags of one assembly or attribute are slices of one reply.
   The Multiple Service Packet would pack several reads in one frame, but it is a service that can carry any service, and
   the gate would then have to inspect nested messages; not done.
7. **Addresses.** `asm:<instance>`, `attr:<class>/<instance>/<attribute>`, `all:<class>/<instance>`, with `+offset`,
   `.bit` and a string form; documented in `docs/drivers/enip/index.md`.

## What is independent, and what is not
- **Not independent:** the simulator (`opencap-testkit` `EnipSim`) has its own parser, written by the same author as the
  driver from ODVA's public description. The golden frames (`tests/conformance/enip/frames`) are built by
  `make_vectors.py` with `struct.pack`, a second encoder written from the same description. They hold the driver to the
  specification's layout but are not captured from a device or another stack.
- **No open-source peer.** No EtherNet/IP server or client library was available to this project offline (checked: no Rust
  crate in the vendored registry; no Python `cpppo`, `pycomm3` server or `OpENer` binary on the build machine). The
  roadmap's CIP simulator is the testkit device. A CI workflow against OpENer (an open-source EtherNet/IP adapter) or `cpppo`
  is the natural next independent check and is listed in the roadmap row as open.
- **Nothing has run against a real device.** The field check is open (`docs/drivers/field-validation.md`).

## Consequences
- No new runtime dependency. A feature `driver-enip` (default on).
- If a reviewed async EtherNet/IP crate with a read-only surface appears, `conn.rs` and `codec.rs` are the files to replace.

## Alternatives considered
- libplctag raw tags: above.
- Reusing `ab_logix::cip`: above.
- Connected messaging with Forward_Open to read assemblies as an implicit I/O exchange: changes the device's state (a
  connection that counts against its limit) and is a different product (a scanner), not a polling read.
