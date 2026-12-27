#!/usr/bin/env bash
# One-command opentag demo: two simulated devices -> the real poller -> a local MQTT broker.
#
#   demo/run_demo.sh            # needs: opentag-engine on PATH (a release archive, or cargo build) and mosquitto
#
# Starts a throwaway Mosquitto on 127.0.0.1:1883 if nothing listens there, runs `opentag-engine run` on
# a copy of demo/config in demo/data (no PLC needed: the `simulator` driver computes values), and prints what to watch.
# Ctrl+C stops everything it started. Read-only by design: nothing here writes to any device.
set -euo pipefail
cd "$(dirname "$0")"

command -v opentag-engine >/dev/null || { echo "opentag-engine not on PATH: unpack a release archive, or run 'cargo build --release --manifest-path engine/Cargo.toml -p opentag-engine' and add engine/target/release to PATH" >&2; exit 1; }
started=()
cleanup() { for pid in "${started[@]:-}"; do [ -n "$pid" ] && kill "$pid" 2>/dev/null || true; done; }
trap cleanup EXIT INT TERM

if ! (exec 3<>/dev/tcp/127.0.0.1/1883) 2>/dev/null; then
  command -v mosquitto >/dev/null || { echo "no broker on 127.0.0.1:1883 and mosquitto is not installed (apt install mosquitto)" >&2; exit 1; }
  conf="$(mktemp)"; printf 'listener 1883 127.0.0.1\nallow_anonymous true\n' > "$conf"
  mosquitto -c "$conf" >/dev/null 2>&1 & started+=("$!")
  sleep 1
  echo "started a local MQTT broker on 127.0.0.1:1883"
fi

# the engine makes the account `admin` with this password, unless demo/data/config/users.json has one from an earlier run
export OPENTAG_ADMIN_PASSWORD="${OPENTAG_ADMIN_PASSWORD:-demo-password}"
again=""
[ -e data/config/users.json ] && again="
(demo/data/config is there from an earlier run: its project and passwords are in force. Delete it to begin again.)"
mkdir -p data
# the engine moves the two files into its database, so it gets a copy
[ -e data/config ] || cp -r config data/config
cat <<MSG

opentag demo is starting. In other terminals:
  mosquitto_sub -h 127.0.0.1 -t 'opentag/#' -v                 # every message, one SubDevice JSON per device
  curl -s localhost:8080/health                                # status, MQTT link, queue depth
  curl -s -u 'admin:$OPENTAG_ADMIN_PASSWORD' localhost:8080/api/v1/devices
  open http://127.0.0.1:8080/ui/                               # the web UI
Sign in with the user name admin and the password $OPENTAG_ADMIN_PASSWORD$again
Try it: stop the broker for a minute (pkill mosquitto), watch saf_queue climb in /health, restart it,
and see the whole backlog arrive in order. Ctrl+C here to stop.

MSG
opentag-engine run --config data/config
