# OpenTag program board

Status, assignments and priorities for OpenTag. This file and issue #1 carry the same text.

**Last updated:** 2026-12-17, read from `main` after PR #436. Released: `v1.0.1` (2026-12-11). Every CI job on `main`
is green. The item-by-item status is in [ROADMAP.md](../ROADMAP.md); its last section, "What is left", is the work list.

## Decisions in force
- **Rust is the only engine** (ADR-0018). The Python engine is deleted; no new Python.
- **Drivers: open source first.** An open-source Rust crate, then a C/C++ library through FFI, then our own code, with the reason recorded in `docs/decisions.md`.
- **Writes to PLCs (RFC 0002).** Phase 1 (Modbus TCP and Logix, REST and UI, off by default, two-person rule available, audited) is built. Phase 3 started on the owner's chat request of 2026-12-16 (D-590): Modbus RTU (D-591) and MELSEC MC (D-592), later Siemens S7 (D-758), added, one driver per change; every other driver stays read-only. Every RFC 0002 section 14 prohibition stays. A board record of the phase 3 approval is still to be made.
- **Release:** `v1.0.0` and `v1.0.1` are tagged and published (archives, MSIs, desktop installers, amd64 and arm64 image on GHCR). PyPI is dropped. No field validation has been done yet; the release notes and the docs say so.

## Built on `main`
- **Drivers (16):** Modbus TCP and RTU, Allen-Bradley Logix, PCCC and DF1, Siemens S7, Mitsubishi MC, Omron FINS, OPC UA client (polled and subscriptions), DNP3, BACnet/IP, SNMP, IEC 60870-5-104, Beckhoff ADS, EtherNet/IP generic, and the simulator. All simulator-tested; peer-tested where an independent implementation exists.
- **North side:** MQTT with store-and-forward, Sparkplug B, IoT Gateway JSON, output streams (MQTT, HTTP, file, SQL, Kafka, NATS; fields, templates, jq, JavaScript), OPC UA server (hardened, 100k tags, read-only Alarms & Conditions), Modbus TCP server, IEC 104 server, DNP3 outstation.
- **Core features:** derived tags (with window aggregates and a persisted totalizer), alarms, data logger (CSV, SQLite, PostgreSQL, ODBC), redundancy (beta), PLC writes (four drivers), system tags, KEPServerEX import (CLI and UI, three-way merge, log groups).
- **Packaging:** Linux archive, deb and rpm (amd64), Windows service and MSI, desktop apps (MSI, deb, AppImage), container image, docs site.

## In flight
- PR #434 (open62541 client `--user`): has merge conflicts; the open62541 job passes on `main` since the anonymous-login fix in #436, so it is likely superseded. Verify and close.
- PR #435 (Dependabot, `actions/cache`): to review.

## Next (engineering)
1. OPC UA `TranslateBrowsePaths` into a 100,000-tag folder (13 s for 200 paths, D-580): #438.
2. Device map and overrides editable in the web UI.
3. KEPServerEX import of Advanced Tags, alarms and IoT Gateway agents.
4. Totalizer reset in the API and UI; a browser test of the derived-tag fields: #439.
5. Output streams: creating the table; copy a built-in preset into a stream; inbound sources.
6. arm64 deb/rpm; mutual TLS on the redundancy peer link; MySQL sink TLS.
7. Dynamic tags in the OPC UA server, off by default (#118, D-593).
8. OPC DA client and bridge on Windows (the bridge waits on the owner, below).

## Waiting on the owner
- Phoenix Contact PLC: the port probe (`nc -zv PLC_IP 502`, `4840`, `44818`, `uname -m`) and then the first `opentag-engine field-check` run.
- The live write check on a real PLC (`docs/plan/writes-live-check.md`).
- SCADA L2 runs against real products (`docs/scada/l2-checklist.md`).
- RFC 0004 §9 answers for the OPC DA bridge.
- Code signing; a package repository for deb/rpm; the three questions on #16.
- Approval of each further write phase or driver, recorded on the board.

## Housekeeping
- **Issue triage, 2026-12-17:** every open issue was checked against `main` and got a decision comment. 37 closed (33 done, 4 not planned: #49, #107, #191, #252), 32 kept open with their remaining scope rewritten for Rust only, and 6 follow-ups filed (#438 to #443).
- **Owner answers, 2026-12-17 (D-593):** no to modems (#109), the KEPServerEX Configuration API shim (#141) and OPC AE (#145), all closed as not planned; yes to dynamic tags (#118, off by default, ready to build). 36 issues are open, this board included.
- **Need outside material:** #168 a real KEPServerEX tag CSV export, #169 the IoT Gateway bad-tag fields (labelled `help wanted`). Still blocked upstream: #102 (Tauri and gtk-rs 0.18).
- [plan/checklist.md](../plan/checklist.md) is out of date with the work since November.
- Decision-log numbers: check the highest number in `docs/decisions.md` on `main` before adding one (D-593 at this update).

## Risks
- No run against a real PLC or a real SCADA client yet. Everything is simulator- or peer-tested.
- Every PR touches `docs/decisions.md` and `ROADMAP.md`, so parallel branches conflict there.
