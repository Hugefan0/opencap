#!/usr/bin/env bash
# Memory per tag regression guard (D-630): 50,000 simulator tags in 50 devices with MQTT on, about 30 s. Exits 1 when the engine
# needs more than LIMIT KB of RSS per tag.
#
#   tests/stress/memory_guard.sh <opencap-engine> [LIMIT]      # LIMIT defaults to 4.5
#
# Use a release build (`cargo build --release -p opencap-engine`) and mosquitto on the PATH. At this size the figure includes the
# engine's own 30 MB or so, so it is higher than the slope per tag (D-630: 2.1 to 2.6 KB per tag here, 12.2 before D-630; the
# slope at 100,000 tags is about 1.9). A debug build uses more: do not hold one to this limit.
set -eu
engine="${1:?usage: memory_guard.sh <opencap-engine> [kb-per-tag-limit]}"
limit="${2:-4.5}"
exec python3 "$(dirname "$0")/stress.py" "$engine" --kind sim --tags-per-device 1000 --steps 50000 --warm 5 --sample 5 \
  --max-kb-per-tag "$limit"
