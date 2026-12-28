#!/usr/bin/env bash
# Build the lib60870-C test master (test client only: separate process, never shipped, linked into or vendored in opentag).
#
#   build.sh <work dir>        -> <work dir>/iec104-client
#
# lib60870-C 2.4.1 is GPL-3.0 (https://github.com/mz-automation/lib60870/blob/v2.4.1/COPYING). It is cloned and built here,
# on the CI runner, and linked into this one executable; the executable is thrown away with the runner. Needs git, curl, make and
# gcc. The same pinned commit as the driver's test station (engine/drivers/iec104/tests/lib60870_peer/build.sh), and the
# same checkout when both are built in one work dir.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
work="${1:?usage: build.sh <work dir>}"
mkdir -p "$work"
work="$(cd "$work" && pwd)"

LIB60870_COMMIT=7a388e3e133999e1ca77ba7521d55d074b7cd2bc # v2.4.1
MBEDTLS=3.6.6
MBEDTLS_SHA256=8fb65fae8dcae5840f793c0a334860a411f884cc537ea290ce1c52bb64ca007a

if [ ! -d "$work/lib60870" ]; then
    git -c advice.detachedHead=false clone -q --depth 1 --branch v2.4.1 https://github.com/mz-automation/lib60870.git "$work/lib60870"
fi
test "$(git -C "$work/lib60870" rev-parse HEAD)" = "$LIB60870_COMMIT"
lib="$work/lib60870/lib60870-C"
# TLS comes from Mbed TLS (Apache-2.0 or GPL-2.0-or-later), which the makefile of lib60870 finds in `dependencies`
if [ ! -d "$lib/dependencies/mbedtls-$MBEDTLS" ]; then
    curl -sSfL --retry 3 -o "$work/mbedtls.tar.bz2" \
        "https://github.com/Mbed-TLS/mbedtls/releases/download/mbedtls-$MBEDTLS/mbedtls-$MBEDTLS.tar.bz2"
    echo "$MBEDTLS_SHA256  $work/mbedtls.tar.bz2" | sha256sum -c --quiet
    tar -xjf "$work/mbedtls.tar.bz2" -C "$lib/dependencies"
    rm -rf "$lib/build" # built without it
fi
if [ ! -f "$lib/build/liblib60870.a" ]; then
    make -C "$lib" -j"$(nproc)" >"$work/make.log" 2>&1 || { tail -50 "$work/make.log"; exit 1; }
fi
a="$lib/build/liblib60870.a"
inc=(-I"$lib/src/inc/api" -I"$lib/src/hal/inc" -I"$lib/src/tls")
gcc -O1 -Wall "${inc[@]}" "$here/client.c" "$a" -lpthread -o "$work/iec104-client"
echo "built $work/iec104-client"
