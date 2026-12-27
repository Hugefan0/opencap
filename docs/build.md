# Build from source

You do not need to build OpenTag to use it: every release has a Linux archive, a Windows MSI and zip, desktop
installers and a container image ([Install and run](install.md)). Build from source to change the code, to leave
drivers out, or to run on a platform without a release file.

The engine is Rust (edition 2021, Rust **1.85** or newer) in `engine/`. Every dependency, including libplctag, is
vendored or fetched by Cargo, so a plain `cargo build` is enough once a Rust toolchain and a C compiler are installed.
The result is one binary, `opentag-engine`, with the web UI built in. A first build takes several minutes.

## Ubuntu or Debian

```bash
sudo apt update
sudo apt install -y build-essential pkg-config git curl      # C compiler for the bundled SQLite and libplctag
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

git clone https://github.com/openscada-projects/OpenTag && cd OpenTag/engine
cargo build --release --locked
./target/release/opentag-engine drivers                          # the drivers this build has
cp -r ../demo/config my-demo                                         # the engine keeps the project in a database there
./target/release/opentag-engine run --config my-demo        # two simulated devices
```

Open <http://127.0.0.1:8080/ui/> on the same computer. The first time it asks for a user name and a password for you, the first admin, and for
the MQTT broker ([User accounts](configuration/users.md)).

## Windows 10 or 11 (x64)

1. Install the **Visual Studio Build Tools** ("Build Tools for Visual Studio") with the workload **Desktop development
   with C++**.
2. Install Rust with [rustup](https://rustup.rs/) (default options, host `x86_64-pc-windows-msvc`) and
   [Git for Windows](https://git-scm.com/download/win).
3. In a new PowerShell window:

```powershell
git clone https://github.com/openscada-projects/OpenTag
cd OpenTag\engine
cargo build --release --locked
.\target\release\opentag-engine.exe drivers
.\target\release\opentag-engine.exe run --config ..\demo\config
```

## Choose what goes in the build

Every driver is a Cargo feature, and all of them are on by default, together with `writes` (PLC writes, off at run
time until configured, see [PLC writes](configuration/writes.md)).

| Build | Command |
|---|---|
| Everything (default) | `cargo build --release --locked` |
| One driver only | `cargo build --release --locked --no-default-features --features driver-modbus-tcp` |
| Without the write path | `cargo build --release --locked --no-default-features --features driver-modbus-tcp,driver-simulator` (leave `writes` out) |
| With the data logger's ODBC destination | `cargo build --release --locked --features logger-odbc` (needs the unixODBC headers; the host needs the ODBC library and drivers) |

Feature names are `driver-<name>` with dashes: `driver-modbus-tcp`, `driver-modbus-rtu`, `driver-ab-logix`, `driver-ab-pccc`,
`driver-ab-df1`, `driver-s7`, `driver-melsec-mc`, `driver-omron-fins`, `driver-dnp3`, `driver-bacnet-ip`, `driver-snmp`,
`driver-iec104`, `driver-ads`, `driver-enip`, `driver-opcua-client` and `driver-simulator`. `opentag-engine drivers` and
`opentag-engine info` show what a build contains.

## Container image

```bash
docker build -t opentag .      # from the repository root
docker run -d --name opentag --restart unless-stopped \
  -v "$PWD/config:/opentag/config:ro" -v opentag-data:/opentag/data \
  --env-file opentag.env -p 127.0.0.1:8080:8080 opentag
```

A smaller image: `--build-arg FEATURES="--no-default-features --features driver-modbus-tcp"`. More in
[Install and run](install.md).

## Desktop app

The desktop app in `desktop/` (Tauri 2) is built separately and needs more packages. On Ubuntu:

```bash
sudo apt install libwebkit2gtk-4.1-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev libdbus-1-dev file
```

See [desktop/README.md](https://github.com/openscada-projects/OpenTag/blob/main/desktop/README.md).

## Test

```bash
cd engine
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Pull requests run the same checks in CI, plus the Windows build, the service smoke test, the protocol peers and the UI
tests. [CONTRIBUTING.md](https://github.com/openscada-projects/OpenTag/blob/main/CONTRIBUTING.md) has the conventions.

## Build this documentation

```bash
python -m venv .docs-venv && .docs-venv/bin/pip install -r docs/requirements.txt
.docs-venv/bin/mkdocs serve          # or: mkdocs build --strict, which is what CI runs
```
