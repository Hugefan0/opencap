# CI: what runs when, and what it costs

Owner order (2026-12-01): cut CI time and cost. **No test is skipped or disabled**; the heavy jobs run when a change can
affect them, and every night in full. Numbers come from the GitHub API (`actions/runs`, `actions/runs/{id}/jobs`), the last
20 completed runs per workflow on 2026-12-01, job durations in minutes (job minutes are what is billed; Windows runners cost
more per minute than Linux).

## Where the minutes went (before this change)

| Workflow | Runs looked at | Average per run, job-minutes | Longest jobs (average minutes) |
|---|---|---|---|
| `release.yml` (PR dry runs; 20 of 20 runs) | 20 | **44.6** (wall 27.7) | desktop MSI 8.4, engine checks on Windows 7.1, desktop deb/AppImage 6.3, Windows binary 6.1, image arm64 5.9, image amd64 5.4, engine checks (Linux) 3.7, Linux binary 3.5; two Python jobs (conformance 2.5, acceptance 3.8) that no longer exist |
| `desktop.yml` | 20 | **13.0** (wall 7.5) | Windows MSI 7.3, deb/AppImage 5.9 |
| `rust-engine.yml` | 20 | **9.2** (wall 5.8) | Windows 5.6, Linux fmt/clippy/test/deny 3.4 |
| `licenses.yml` | 20 | 0.8 | Rust gate 0.5, desktop gate 0.3 |
| `docs.yml` | 20 | 0.4 | build 0.3 |
| `ci.yml` | 20 | 0.1 | action pins |

Why: `release.yml` ran on every PR that touched `engine/Cargo.toml` (every new crate or dependency) and repeated the engine
checks, both platforms of everything and both image architectures; `desktop.yml` ran on every PR that touched `engine/**`
because it bundles the engine; the Windows job of `rust-engine.yml` ran on every PR.

Inside the jobs (steps averaging over 20 s, last 6 green PR runs): Windows `cargo build` 1.9 and `cargo test` 2.3; Linux
`cargo test` 1.6, `cargo build` 0.7; desktop: building the engine to bundle 3.3 (Windows) and 1.7 (Linux), bundling 1.6
and 2.2. **The slowest tests** (report only, none changed): `opencap-north-opcua` `tests/server.rs` takes about 65 s for 5
tests, the whole Linux test step is 1.6 min and that binary is most of it; `opencap-ab-server` `tests/pccc_eip.rs` takes
12 s; everything else is under 5 s per binary.

## What runs now

| Workflow | Pull request | Push to `main` | Nightly / tag |
|---|---|---|---|
| `rust-engine.yml` fmt, clippy, test, deny (Linux) | when `engine/**`, `proto/**`, `tests/conformance/**`, `tests/fixtures/**`, `config/**` or the workflow change | same paths | in the release run |
| `rust-engine.yml` dnp3 against opendnp3 (builds opendnp3 3.1.2 from pinned sources, D-321) | as the Linux job | same paths | in the release run |
| `rust-engine.yml` dnp3 outstation against opendnp3 (the same pinned sources, opendnp3 as the master, D-545) | as the Linux job | same paths | in the release run |
| `rust-engine.yml` Windows build, test, service smoke test | only if the PR touches Windows-specific code (a `cfg(windows)` file, `winsvc`, `svcdiag`, `windows_*`), the serial, libplctag or ab-server crates, a build script, `engine/Cargo.toml` or `Cargo.lock`, `desktop/`, `deploy/windows/`, or has the label `windows` | always | in the release run |
| `windows-installer.yml` (build the MSI and zip, install, upgrade, uninstall on windows-latest) | only if the PR touches `deploy/windows/`, `winsvc.rs`, `svcplan.rs`, `svcdiag.rs` or the workflow | on those paths | in the release run (the MSI is attached to the release) |
| `desktop.yml` (deb, AppImage, MSI) | only when `desktop/**` or the workflow change | when `desktop/**` or `engine/**` change | in the release run |
| `release.yml` dry run | only when `release.yml`, `Dockerfile`, `.dockerignore` or `engine/Cargo.toml` change, and then **only** the Linux binary and the amd64 image (no engine-check repeat, no desktop, no arm64, no Windows binary) | not run | **every night** (`schedule`, 03:17 UTC) and on every tag: the full set (engine checks on both platforms, both binaries, both image architectures, all installers) |
| `licenses.yml` | always (required check: `Rust licence gate (cargo-deny)`; a path-filtered required check would block merges) | always | nightly (advisories) |
| `docs.yml` | when `docs/**`, `mkdocs.yml`, `README.md`, `CONTRIBUTING.md` change | same | |
| `ci.yml` action pins | always (seconds) | always | |
| `snmp-peer.yml` the SNMP driver against net-snmp `snmpd` (D-362) | only when the SNMP driver, the testkit agent, `driver.rs`, `deny.toml` or the workflow change | same paths | |
| `ads-peer.yml` the ADS driver against the pyads test server and ads-rs (D-383), and the date and time types against pyads' constants and the ads-client library (D-509) | only when the ADS driver, the testkit device, `driver.rs`, `deny.toml`, the ADS vectors or the workflow change | same paths | |
| `logix-peer.yml` the Logix driver against pycomm3: the request path of an element-addressed read of a 2-D array tag and the `date` reading of a LINT (D-509) | only when the Logix driver, the testkit controller, `driver.rs`, `deny.toml` or the workflow change | same paths | |
| `iec104-peer.yml` the IEC 104 driver against a lib60870-C station, and the IEC 104 server (north) against a lib60870-C master, both built on the runner (GPL-3.0, separate processes, test only; D-348, D-531) | only when the IEC 104 driver, server or codec, the server's config model, the testkit station, `driver.rs`, `deny.toml`, the IEC 104 vectors or the workflow change | same paths | |
| `opcua-peer.yml` the OPC UA client driver's subscriptions against open62541 (MPL-2.0, built on the runner, separate process; D-504) | only when the OPC UA client driver, `driver.rs`, `push.rs`, `deny.toml`, the peer server's sources or the workflow change | same paths | |
| `opcua-clients.yml` opencap's OPC UA server against two independent client stacks: open62541's client (MPL-2.0, built with cmake on the runner; D-522) and Eclipse Milo's, the stack of Ignition (EPL-2.0, Java 17 and Maven from the runner image, Milo 0.6.16 from Maven Central; D-581); both separate processes, never shipped | only when `engine/north/opcua`, the config module, `deny.toml`, the two client sources or the workflow change | same paths | the Milo job uploads its JSON report |
| `ui-tests.yml` the web UI in Chromium (Playwright): every `tests/ui/*.js` against a real engine and the testkit simulators, English and the pseudo language, by `tests/ui/run_all.sh`; logs, screenshots and a trace are uploaded when it fails (D-416) | when `engine/**`, `tests/ui/**` or the workflow change | same paths | |
| `bacnet-peer.yml` the BACnet driver against rusty-bacnet (D-301) | only when the BACnet crates, `driver.rs`, `deny.toml` or the workflow change | same paths | |

`cancel-in-progress` is on for every pull-request run of every workflow (concurrency groups in each file). `rust-engine.yml`
no longer has its own schedule: the nightly release run calls it. A PR that gets a Windows job it did not need can be fixed
by nothing; a PR that needs one the filter missed gets the label `windows` (the workflow reruns on `labeled`).

Unchanged on purpose: `Swatinem/rust-cache` in every job, `CARGO_INCREMENTAL=0` everywhere, `--locked`. `cargo nextest` was
not adopted: the Linux test step is 1.6 min and one 65 s binary dominates it, so parallel binaries would save well under a
minute and add an install step.

## Estimated saving per typical PR (job-minutes, from the table above)

| PR | Before | After | Saved |
|---|---|---|---|
| engine source only (api, drivers, core, ui; no manifest) | 23.1 (Linux 3.4, Windows 5.6, desktop 13.2, licences and pins 0.9) | 4.3 | 18.8 (81%); wall time 7.5 to 3.4 min |
| touches Windows code or the serial crate | 23.1 | 9.9 | 13.2 |
| touches `engine/Cargo.toml` (new crate or dependency) | about 71 (the above plus a 48-minute release dry run) | about 21 (Linux 3.4, Windows 5.6, licences and pins 0.9, release PR dry run about 11) | about 50 |
| `desktop/` only | 14.1 | 14.1 | 0 (that is its job) |
| docs or README only | 1.3 | 1.3 | 0 (already docs build, licence gate and pins) |

The nightly run costs about 70 job-minutes (release dry run with engine checks, all platforms, desktop) and replaces the
"everything on every PR" coverage; what main and the nightly run verify, no PR can silently break for more than a day.
