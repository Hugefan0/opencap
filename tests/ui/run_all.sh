#!/usr/bin/env bash
# Runs every browser test of tests/ui against a real engine (D-416): the one place that lists them and says which simulator each needs.
#
#   tests/ui/run_all.sh <bin-dir> <out-dir>      # <bin-dir>: cargo's target/<profile> with opentag-engine and examples/*_sim
#
# Each test starts its own engine (and simulator) on free ports, runs once in English and once in the pseudo language where it
# supports one, and fails on any assertion, console error or Content-Security-Policy violation. <out-dir>/<test>.log is its output,
# <out-dir>/shots/<test>/ its screenshots, and on a failure <out-dir>/traces/ has a trace and a screenshot of each open page.
# checklist.js runs the checks of checklist.yaml and leaves its report.md beside its pictures (D-736).
# Needs Node.js, `playwright` and `yaml` (NODE_PATH); PW_CHANNEL=chrome uses an installed Chrome. ONLY="snmp ads" runs just those.
set -u
bin="$(cd "${1:?usage: run_all.sh <bin-dir> <out-dir>}" && pwd)"
out="$(mkdir -p "${2:?usage: run_all.sh <bin-dir> <out-dir>}" && cd "$2" && pwd)"
here="$(cd "$(dirname "$0")" && pwd)"
engine="$bin/opentag-engine"
[ -x "$engine" ] || { echo "no $engine" >&2; exit 2; }
export UI_TRACE_DIR="$out/traces"

# name:simulator ("-" when the test needs only the engine)
tests="browse_dialogs:logix_browse_sim wizards:logix_browse_sim bacnet:bacnet_sim snmp:snmp_sim ads:ads_sim iec104:iec104_sim dnp3_wizard:dnp3_outstation_sim alarms:- datalogger:- trend_math:- trends:- trends_truth:- trends_use:- derived:- signing_in:- users:- roles:- stations:- node_config:- import_merge:- opcua_server:- north_servers:- trace:- outbox:- streams:- connections:- tag_types_arrays:- tag_groups:- move:- line:- check:- picker:- long_lists:- project_view:- redundancy:- dynamic_tags:- field_check:- discover:enip_sim publish_settings:- desktop_window:- launcher:- stop_writes:- writes:- checklist:modbus_slave"
# a test that nobody lists would never run. Not tests: a measurement, and what the tests share
for file in "$here"/*.js; do
  name="$(basename "$file" .js)"
  case " $tests explore_large: live_world: trend_page: accounts: accounts_world: stored: pick: " in *" $name:"*) ;; *) echo "$name.js is not in the list of $0" >&2; exit 2 ;; esac
done
failed=""; ran=0
for entry in $tests; do
  name="${entry%%:*}"; sim="${entry##*:}"
  if [ -n "${ONLY:-}" ] && ! grep -qw "$name" <<< "$ONLY"; then continue; fi
  mkdir -p "$out/shots/$name"
  if [ "$sim" = "-" ]; then args=("$engine" "$out/shots/$name"); else
    [ -x "$bin/examples/$sim" ] || { echo "no $bin/examples/$sim" >&2; exit 2; }
    args=("$engine" "$bin/examples/$sim" "$out/shots/$name"); fi
  ran=$((ran + 1))
  start=$(date +%s)
  if timeout 900 node "$here/$name.js" "${args[@]}" > "$out/$name.log" 2>&1; then
    echo "PASS $name ($(( $(date +%s) - start )) s, $(grep -c '^ok ' "$out/$name.log") checks)"
  else
    echo "FAIL $name ($(( $(date +%s) - start )) s)"; tail -n 25 "$out/$name.log" | sed 's/^/    /'
    failed="$failed $name"
  fi
done
[ "$ran" -gt 0 ] || { echo "no test ran" >&2; exit 2; }
if [ -n "$failed" ]; then echo "FAILED:$failed"; exit 1; fi
echo "all $ran browser tests passed"
