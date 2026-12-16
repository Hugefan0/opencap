# Contributing to opencap

Thanks for helping build an open replacement for KEPServerEX. Bug reports, simulators,
drivers and documentation are all welcome.

opencap is built by several engineer sessions working in parallel and coordinated only
through GitHub (issues, labels, PR reviews, files on `main`), with a technical lead who
reviews and merges. Before your first PR, read this file, [`docs/architecture/`](docs/architecture/)
and [`docs/adr/`](docs/adr/).

These rules come before everything else:

1. **opencap does not write to a PLC, except as RFC 0002 designs it.** The `Driver` trait has no write method and
   none may be added. Drivers refuse write services even if the library offers them. The one write path is the
   `writes` feature (RFC 0002, owner decision D-420: compiled into every build, **off by default**), for the drivers in
   `WRITE_DRIVERS` only (Modbus TCP, Modbus RTU, MELSEC MC and Logix; a driver is added one at a time, D-590, with its simulator and its own
   tests), through the one pipeline; every §14 prohibition of the RFC stays. A new write path needs its own RFC and the owner's approval
   ([ADR-0008](docs/adr/0008-read-only-by-default.md)).
2. **No real site data, ever.** This is a public repository. Never commit or paste real
   PLC IP addresses, site or customer names, KEPServerEX project exports, or credentials,
   and never put secrets in issues, PR descriptions or comments.
   Use the documentation ranges `192.0.2.x`, `198.51.100.x` and `203.0.113.x`, and invented
   names (`Plant A/PLC1`).
   Real exports belong in the git-ignored `.private/` folder.
3. **Nothing connects to real plant equipment** from CI or a cloud session. Protocols are
   proven against simulators and conformance vectors
   ([ADR-0014](docs/adr/0014-conformance-by-simulators-and-vectors.md)).
4. **Licences follow [ADR-0007](docs/adr/0007-oss-licence-policy.md).** A PR that adds a
   dependency names its licence and links its `LICENSE` file at the pinned version.
5. **Every deviation is written down.** When the code differs from what a reader would
   expect (a library quirk, a KEPServerEX semantic, a trade-off), add an entry to
   [docs/decisions.md](docs/decisions.md): what was expected, what we did, and why.
   Architecture decisions go into an ADR instead ([ADR-0001](docs/adr/0001-record-architecture-decisions.md)).
6. **No force-push to `main`. Engineers never merge their own PRs.**

## Development setup

The engine, the drivers and the API are Rust, in `engine/`; the web UI is plain JavaScript in `engine/ui/`; the
desktop app is in `desktop/`. The docs site is built with mkdocs (Python, build-time only).

```bash
git clone https://github.com/openscada-projects/opencap && cd opencap/engine
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked                       # must stay green
cargo run -p opencap-engine -- run --config ../demo/config      # two simulated devices
```

Pull requests run [CI](.github/workflows/rust-engine.yml): format, clippy, tests, `cargo-deny`, and the Windows build and
service smoke test. Keep a pull request to one topic, and say in its description what you tested and how.

Test conventions:

- **Tests first** for every parser and planner (addresses, block merging, decoding): they are pure functions and cheap
  to test exhaustively.
- **Free ports only.** Bind port 0. Several test runs may share a machine.
- **No sleeps as synchronization.** Wait for a condition with a timeout.
- **The web UI** is checked by `engine/crates/opencap-api/tests/ui_strings.rs` (every string comes from the string
  table, no PLC-write wording) and by running it against a real engine, for example with Playwright.
- **Frozen contract files:** `api/openapi.json` and `schema/*.json` are edited by hand with the code; the drift tests in
  `opencap-api/tests/openapi_drift.rs` and `opencap-core/tests/schema_drift.rs` fail when they disagree.

## Engineering protocol

### The board

- The issue **"opencap program board"** ([#1](https://github.com/openscada-projects/opencap/issues/1))
  and its mirror [`docs/BOARD.md`](docs/BOARD.md) show status, who works on what, the next
  priorities, and decisions waiting for the owner.
- Labels:
  - status: `ready` (can start now), `in-progress` (claimed), `blocked` (waiting on a listed
    dependency), `needs-review` (PR open, waiting for the lead)
  - area: `driver`, `north`, `core`, `engine-rust`, `ui`, `desktop`, `scada`, `docs`, `infra`
  - priority: `P1` (next), `P2` (soon), `P3` (later)
- Every issue states its goal, acceptance criteria, test plan, the files it may touch,
  what not to touch, and its dependencies. If one of these is missing, ask on the issue
  before you start.

### Picking work

1. When your current PR is open and reviewed (or merged), pick the **highest-priority
   `ready` issue in your area**: `P1` before `P2` before `P3`, then the lowest issue number.
   If your area has none, take any `ready` issue.
2. **Claim it:** comment `claimed by <session name>` on the issue, remove `ready`, add
   `in-progress`. Hold one claim at a time, plus at most one PR in review.
3. A `blocked` issue becomes `ready` once every dependency it lists has merged. If that is
   clearly the case, you may flip it yourself; say so in your claim comment.
4. If the issue turns out to be bigger than one PR, say so on the issue and propose a split.
   The lead files the follow-ups.
5. If you stop working on a claimed issue, comment why, remove `in-progress` and re-add `ready`.

### Branches

- Work on a branch, never on `main`. If your session is bound to a single working branch,
  use it and keep **one open PR per branch**. After that PR merges, restart the branch from
  the latest `main`. You may prepare your next issue locally while your PR is in review;
  push it only after the previous PR has merged.
- Rebase on `main` before you open the PR, and again whenever the lead asks. Resolve
  conflicts yourself. In the shared files below, keep both sides.
- Keep PRs small: one issue, ideally under ~800 changed lines excluding tests, fixtures and
  generated files. Split otherwise.

### Opening a PR

- Title: `<area>: <what> (#<issue>)`. The body starts with `Closes #<issue>` and follows the
  PR template: what changed, how it was tested, the licence of any new dependency, and
  anything the reviewer must look at.
- Add the `needs-review` label to the PR and to the issue.
- CI must be green. Run `cargo fmt`, `clippy` and `cargo test` locally.
- Which checks run when. A push to a branch other than `main` runs nothing by itself; its pull request runs the checks,
  so nothing runs twice.

  | Workflow | Pull request | Push to `main` | Nightly / manual |
  |---|---|---|---|
  | Rust engine: fmt, clippy, test, deny, Windows build, Windows service smoke test | when it touches `engine/`, `proto/`, `tests/conformance/`, `config/` | same paths | nightly, manual |
  | CI: action pins | always | always | |
  | Licences: Rust and desktop gates | always | always | nightly |
  | desktop: build and bundle | when it touches `desktop/` | same paths | manual dispatch |
  | docs: `mkdocs build --strict` | when it touches `docs/`, `mkdocs.yml` | same paths | manual dispatch |

- Tests must exercise behaviour, not just lines: a driver against its simulator, a planner
  against vectors, a fault path by switching on the simulator's fault.
- Prefer waiting on a condition with a generous deadline over a fixed sleep.
- Contract changes go into `docs/architecture/` or an ADR in the same PR.

### Review and merge

- The lead reviews every open `needs-review` PR on each pass over the board. The review
  checks correctness against the architecture and the issue, that the tests really exercise
  behaviour, licence compliance and the privacy rules.
- Review comments are concrete. Answer each one: fix it, or explain why not. Then push and
  comment `ready for re-review`.
- The lead squash-merges when CI is green and the review passes, in the order that causes
  the fewest conflicts, with the message `<area>: <what> (#PR)`. Engineers never merge.
- After a merge, the lead updates the board and flips the issues that waited on it to `ready`.
- When a PR has only mechanical conflicts (decision-log numbers, README hunks), the lead may
  resolve them with a merge commit on the PR branch. History is never rewritten.
- **Stalled PRs.** If a PR's author has not answered a review after two board passes, the lead
  files a `finish PR #N` issue (P1) listing the remaining review items. Whoever claims it:
  1. branches from the PR head, keeping the original commits;
  2. merges `main` and makes the fixes;
  3. opens a new PR that says "Supersedes #N".

  The lead closes the old PR when the new one merges. A returning author keeps the work by
  commenting on both.
- **Decision-log numbers:** take the next free `D-NNN` (shown on the board) when you open the
  PR. If two open PRs collide, the lead renumbers the later one at merge time.

### Decisions only the owner makes

Licence, naming, write support for real plants, paid services, and shipping copyleft
plugins. Raise them on the board issue under "Decisions for the owner", then carry on with
everything else.

## How to add a driver

Drivers are Rust crates in `engine/drivers/<name>`, each behind a Cargo feature (`driver-<name>`)
([ADR-0004](docs/adr/0004-driver-contract-and-plugin-model.md)). A driver turns tag addresses into wire requests and
replies into values. Everything else (scheduling, retries, backoff, demotion, scaling, quality, publishing) belongs to
the core and stays out of the driver.

A new driver is accepted when it has:
- a simulator or test server that an independent client talks to unmodified, in the crate's `tests/`;
- conformance vectors for `plan()` and decoding in `tests/conformance/<driver>/`, read by a Rust test;
- read-only guards, with a test that write services are refused or can never be built;
- a page in the user docs (`docs/drivers/<name>/index.md`) with its parameters, address syntax and limits.

### 1. The `Driver` trait (`engine/crates/opencap-core/src/driver.rs`)

```rust
impl Driver for MyDriver {
    fn name(&self) -> &'static str { "my_proto" }
    fn plan(&self, tags: &[&Tag]) -> Plan { ... }              // PURE: no I/O
    async fn connect(&mut self) -> Result<(), DriverError> { ... }   // one attempt
    async fn read(&mut self, block: &dyn Block) -> ReadResult { ... }
    async fn close(&mut self) { ... }                          // idempotent
    async fn identity(&mut self) -> Map<String, Json> { ... }  // vendor/model/firmware, or empty
}
```

- **`plan()` is pure.** It parses every address and merges tags into blocks within the protocol's limits. A tag it cannot
  read goes to `Plan.invalid` with a reason: it becomes `bad_config` and is never sent. `opencap-engine check` runs
  `plan()` without opening a socket.
- **`read()` makes exactly one attempt** within `device.timeout_ms` and returns a value for every tag of the block: `good`
  with the raw value (the core applies scaling), or `bad_decode` for a per-tag decoding failure. No retries in the driver.
- **Errors tell the worker what to do:** `DriverError` separates a transient error (the worker retries up to
  `device.retries`, then `bad_comm`), a lost connection (close, reconnect with backoff) and a block the device permanently
  rejects (its tags become `bad_config` until reload).

### 2. Register it

- Add the crate to the workspace (`engine/Cargo.toml`), a feature to `opencap-drivers` and `opencap-engine`, and one entry
  to `DRIVERS` in `engine/crates/opencap-drivers/src/lib.rs`.
- Add the name to `KNOWN_DRIVERS` in `engine/crates/opencap-core/src/config/models.rs`, to the `driver` enum of
  `schema/devices.schema.json` if it lists one, and update the drift tests' expectations if they fail.
- Document the driver's `params` in `docs/drivers/<name>/index.md` and add it to `mkdocs.yml` and `docs/drivers/index.md`.

### 3. A test server the real client works against

Protocol tests run against a server in the crate's `tests/`. The rule that makes these tests worth having: **the driver
talks to the server over a real socket, with no fake transport.** Encode values independently of the driver's decoder (byte,
word and bit order), so a decoding bug cannot cancel itself out. Serve on an ephemeral port and provide fault switches (no
answer, protocol error codes, short replies, peer close). **Refuse and count write requests**; tests assert the count stays
zero. Record anything the server does not cover in `docs/decisions.md`.

### 4. Tests

Address and plan tests are written **first**, against the parser and planner, including the protocol limits (maximum request
size, gaps, alignment) and every rejected form. Then decoding and error mapping with crafted replies, then the driver
against the test server: a round trip for every data type, timeout to `bad_comm`, peer close to reconnect, rejected block
to `bad_config`, no writes sent.

### 5. Document

Add the driver to the table in the [README](README.md), update [ROADMAP.md](ROADMAP.md), and add `docs/decisions.md`
entries for library quirks and anything you could not verify without real hardware. Mark the latter clearly ("check on a
real PLC").

## Shared files (hotspots)

Several PRs run in parallel. Keep edits to these files minimal and additive (append, don't reorder), expect trivial
conflicts, and keep every entry when you resolve them:

| File | Typical change |
|---|---|
| `engine/crates/opencap-drivers/src/lib.rs` | one entry in `DRIVERS` |
| `engine/crates/opencap-core/src/config/models.rs` | `KNOWN_DRIVERS`, new optional fields |
| `engine/crates/opencap-engine/src/main.rs` | one new subcommand |
| `engine/crates/opencap-api/src/lib.rs`, `config_api.rs` | one route (and its entry in `api/openapi.json`) |
| `docs/decisions.md` | new `D-NNN` entries at the end; if two PRs take the same number, the one merged second renumbers |
| `engine/Cargo.toml` | one workspace member |

## Reporting bugs

Open an issue with the opencap version (`opencap-engine --version`), the OS, the driver, and a log excerpt
(`log_level: DEBUG` if relevant). **Redact first:** replace real IP addresses with
`192.0.2.x`, and real channel, device and tag names with invented ones. Never attach a
KEPServerEX project export. Security problems go through [SECURITY.md](SECURITY.md), not
public issues.

By contributing you agree that your contribution is licensed under the
[Apache License 2.0](LICENSE).
