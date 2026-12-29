# 0008. Read-only toward PLCs until a write-safety RFC is approved

- Status: Accepted, **amended 2026-11-29** (D-115): the owner decided that OpenTag will write to PLCs,
  with every write stored for audit, and only as RFC 0002 designs it. Until that feature ships,
  nothing writes. Everything in RFC 0002 §14 stays forbidden. **Amended again 2026-12-04** (D-420): the owner decided that the
  write path ships in the first release. It is compiled into every build and off by default (node switch, device switch, a grant
  on each tag and a role the grant lists); Modbus TCP and Logix only; every §14 prohibition stays. **Amended again 2026-12-16** (D-590): RFC 0002
  phase 3 is approved on the owner's chat request (not a board record): further drivers get the same write path one at a time, each with its
  simulator and its own tests (Modbus RTU, D-591; MELSEC MC, D-592); every other driver stays read-only; every §14 prohibition stays.
  **Amended again 2026-12-26** (D-757): on the owner's request an admin makes a tag writable in the web UI; the switch of the node stays in its file.
  Siemens S7 followed on the owner's request (D-758), as phase 3 says. **Amended again 2026-12-29** (D-820): RFC 0002 phase 2 is approved by the owner: a client of the
  OPC UA server writes a tag that is granted to it, off by default; every other north server stays read-only, and every §14 prohibition stays.
- Date: 2026-11-17
- Deciders: owner (hard rule), technical lead

## Context
OpenTag polls production plants. A write path is the only way OpenTag could move an
actuator. KEPServerEX supports writes (OPC client writes, link tags, IoT Gateway writes);
some users will expect it.

## Decision
- No driver implements writes; drivers guard against write services (done for Modbus, AB
  Logix, PCCC: write services are refused before they reach the wire, with tests).
- North servers expose tags with read-only access levels (OPC UA `AccessLevel =
  CurrentRead`; Modbus server answers write function codes with exception 01; DNP3
  outstation rejects control operations; Sparkplug DCMD/NCMD only for `Node Control/Rebirth`).
- Link tags and any "write-back" feature are out of scope.
- Changing OpenTag's own state (config, alarm acknowledgement) is not a PLC write and is
  allowed through the authenticated API with audit.
- Writes may be designed only through `docs/rfc/0002-write-safety.md` (board issue). The RFC
  must cover: off by default per node, per tag and per user; audit log; rate limits; value
  range checks; interlocks; simulation-only testing; failure behaviour. It takes effect only
  when merged **and** approved by the owner on the board issue.

## Consequences
Sites that write setpoints through KEPServerEX keep that path outside OpenTag for now.

## Alternatives considered
Writes behind a config flag (too easy to enable by accident on a live plant).

## Revisit when
The owner approves the write-safety RFC.
