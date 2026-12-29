# OpenTag program board

Status, assignments and priorities for OpenTag. This file and issue #1 carry the same text.

**Last updated:** 2026-12-29, read from `main` after PR #471. 3.1.0 was tagged but not published (its release run stopped at a download that was away); 3.2.0 takes its place and waits for its tag. Released: `v3.0.0` (2026-12-28).
The item-by-item status is in [ROADMAP.md](../ROADMAP.md); its last section, "What is left", is the work list.

## Decisions in force
- **Rust is the only engine** (ADR-0018). The Python engine is deleted; no new Python.
- **Drivers: open source first.** An open-source Rust crate, then a C/C++ library through FFI, then our own code, with the reason recorded in `docs/decisions.md`.
- **Writes to PLCs (RFC 0002).** Phase 1 (Modbus TCP and Logix, REST and UI, off by default, two-person rule available, audited) is built. Phase 3 started on the owner's chat request of 2026-12-16 (D-590): Modbus RTU (D-591) and MELSEC MC (D-592), later Siemens S7 (D-758), added, one driver per change; every other driver stays read-only. Every RFC 0002 section 14 prohibition stays. A board record of the phase 3 approval is still to be made. **Phase 2** (writes of OPC UA clients) was approved by the owner in the chat on 2026-12-29 and is built (D-820 to D-822), off by default; it has not been tried with a SCADA product.
- **The configuration is in a database** (`opentag.db`, D-760), with a history to go back to. `project.json` and `node.yaml` are an import and export format.
- **Accounts, not tokens** (RFC 0005): roles of twelve permissions, or access by station (D-764). No HTTPS in the engine, by decision (D-744).
- **Release:** `v1.0.0`, `v1.0.1`, `v2.0.1` and `v3.0.0` are tagged and published (archives, MSIs, desktop installers, amd64 and arm64 image on GHCR). PyPI is dropped. No field validation has been done yet; the release notes and the docs say so.

## Built on `main`
- **Drivers (16):** Modbus TCP and RTU, Allen-Bradley Logix, PCCC and DF1, Siemens S7, Mitsubishi MC, Omron FINS, OPC UA client (polled and subscriptions), DNP3, BACnet/IP, SNMP, IEC 60870-5-104, Beckhoff ADS, EtherNet/IP generic, and the simulator. All simulator-tested; peer-tested where an independent implementation exists.
- **North side:** MQTT with store-and-forward, Sparkplug B, IoT Gateway JSON, output streams (MQTT, HTTP, file, SQL, Kafka, NATS; fields, templates, jq, JavaScript), OPC UA server (hardened, 100k tags, read-only Alarms & Conditions), Modbus TCP server, IEC 104 server, DNP3 outstation.
- **Core features:** derived tags (with window aggregates and a persisted totalizer), alarms, data logger (CSV, SQLite, PostgreSQL, ODBC), redundancy (beta), PLC writes (five drivers, off by default), system tags, KEPServerEX import (CLI and UI, three-way merge, log groups).
- **Running a node:** user accounts, roles and access by station, node settings over the API and in the web UI, configuration history, reading the log back and trends, dynamic tags.
- ***New:*** another name for a channel or a device, and a device to another channel (D-765); delays, a connect timeout, other addresses for a device and channels that take turns (D-766 to D-768);
  scan modes on demand and by the client (D-769); a catalogue of the events, checked in CI (D-770); IEC 104 redundancy groups and TLS, DNP3 over serial and UDP (D-772, D-773); derived windows
  over a restart and on the clock (D-774); one tag picker (D-775); advice in `check` (D-776); more of the KEPServerEX import (D-777, D-779, D-780); descriptions (D-778); a local source address
  (D-781); CPUs and priority (D-782); a protocol trace of the OPC UA server (D-783); jobs for long actions (D-784).
- **New in 3.2.0:** writes of OPC UA clients (D-820 to D-822); a third of the memory on large projects (D-817 to D-819); threads of its own for the polling and quick changes of large projects (D-789 to D-793); long lists in the web UI (D-795 to D-797); certificates for HTTP and NATS streams and for the
  OPC UA client (D-800 to D-803); mutual TLS for the copy between redundant nodes (D-807 to D-811); the built-in MQTT output copied into a stream (D-812 to D-816).
- **Packaging:** Linux archive, deb and rpm (amd64), Windows service and MSI, desktop apps (MSI, deb, AppImage), container image, docs site.

## Next (engineering)
In this order, unless the first real PLC says otherwise.

1. The first field check on a real PLC, and what it turns up.
2. arm64 deb and rpm packages.
3. Output streams: inbound sources; NATS credentials files and NKeys when the library allows it (D-801).
4. What is left of large projects under load ([stress test](stress-test.md)).
5. OPC DA client and bridge on Windows (the bridge waits on the owner, below).

## Waiting on the owner
- Phoenix Contact PLC: the port probe (`nc -zv PLC_IP 502`, `4840`, `44818`, `uname -m`) and then the first `opentag-engine field-check` run.
- The live write check on a real PLC (`docs/plan/writes-live-check.md`).
- SCADA L2 runs against real products (`docs/scada/l2-checklist.md`).
- RFC 0004 §9 answers for the OPC DA bridge.
- Code signing; a package repository for deb/rpm; the three questions on #16.
- Approval of each further write phase or driver, recorded on the board.

## Housekeeping
- **Issue triage, 2026-12-17:** every open issue was checked against `main` and got a decision comment. 37 closed (33 done, 4 not planned: #49, #107, #191, #252), 32 kept open with their remaining scope rewritten for Rust only, and 6 follow-ups filed (#438 to #443).
- **Owner answers, 2026-12-17 (D-593):** no to modems (#109), the KEPServerEX Configuration API shim (#141) and OPC AE (#145), all closed as not planned; yes to dynamic tags (#118, off by default, ready to build). Two issues are open on 2026-12-29: this board and #169.
- **Needs outside material:** #169, the IoT Gateway bad-tag fields (labelled `help wanted`; the owner: later).
- [plan/checklist.md](../plan/checklist.md) is out of date with the work since November.
- Decision-log numbers: check the highest number in `docs/decisions.md` on `main` before adding one (D-816 at this update).

## Risks
- No run against a real PLC or a real SCADA client yet. Everything is simulator- or peer-tested.
- Every PR touches `docs/decisions.md` and `ROADMAP.md`, so parallel branches conflict there.
