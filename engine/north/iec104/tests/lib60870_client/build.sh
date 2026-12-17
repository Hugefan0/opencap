#!/usr/bin/env bash
# Build the lib60870-C test master (test client only: separate process, never shipped, linked into or vendored in opencap).
#
#   build.sh <work dir>        -> <work dir>/iec104-client
#
# lib60870-C 2.4.1 is GPL-3.0 (https://github.com/mz-automation/lib60870/blob/v2.4.1/COPYING). It is cloned and built here,
# on the CI runner, and linked into this one executable; the executable is thrown away with the runner. Needs git, make and
# gcc. The same pinned commit as the driver's test station (engine/drivers/iec104/tests/lib60870_peer/build.sh), and the
# same checkout when both are built in one work dir.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
work="${1:?usage: build.sh <work dir>}"
mkdir -p "$work"
work="$(cd "$work" && pwd)"

LIB60870_COMMIT=7a388e3e133999e1ca77ba7521d55d074b7cd2bc # v2.4.1

if [ ! -d "$work/lib60870" ]; then
    git -c advice.detachedHead=false clone -q --depth 1 --branch v2.4.1 https://github.com/mz-automation/lib60870.git "$work/lib60870"
fi
test "$(git -C "$work/lib60870" rev-parse HEAD)" = "$LIB60870_COMMIT"
lib="$work/lib60870/lib60870-C"
if [ ! -f "$lib/build/liblib60870.a" ]; then
    make -C "$lib" -j"$(nproc)" >"$work/make.log" 2>&1 || { tail -50 "$work/make.log"; exit 1; }
fi
a="$lib/build/liblib60870.a"
inc=(-I"$lib/src/inc/api" -I"$lib/src/hal/inc" -I"$lib/src/tls")
gcc -O1 -Wall "${inc[@]}" "$here/client.c" "$a" -lpthread -o "$work/iec104-client"
echo "built $work/iec104-client"
