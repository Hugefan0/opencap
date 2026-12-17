#!/usr/bin/env bash
# Build the opendnp3 test MASTER (test peer only, never shipped or linked into opencap).
#
#   build.sh <work dir>        -> <work dir>/dnp3-master
#
# It uses the same pinned opendnp3 3.1.2 (Apache-2.0) sources and libraries as the outstation peer of the driver's tests:
# drivers/dnp3/tests/opendnp3_peer/build.sh fetches, checks and compiles them into <work dir>/libopendnp3.a (and builds
# its own peer, which this job does not use). When libopendnp3.a is already there that step is skipped.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
work="${1:?usage: build.sh <work dir>}"
mkdir -p "$work"
work="$(cd "$work" && pwd)"

ASIO=asio-asio-1-16-0
SER4CPP=3c449734dc530a8f465eb0982de29165cc4e23d5
EXE4CPP=fb878a4de598ba9d6e4338afebf83f96e03af1b8

if [ ! -f "$work/libopendnp3.a" ]; then
    "$here/../../../../drivers/dnp3/tests/opendnp3_peer/build.sh" "$work"
fi

lib="$work/opendnp3/cpp/lib"
flags=(-std=c++14 -O1 -pthread -DASIO_STANDALONE "-I$lib/include" "-I$lib/src" "-I$work/deps/$ASIO/asio/include"
    "-I$work/deps/ser4cpp-$SER4CPP/src" "-I$work/deps/exe4cpp-$EXE4CPP/src")
g++ "${flags[@]}" "$here/master.cpp" "$work/libopendnp3.a" -o "$work/dnp3-master"
echo "built $work/dnp3-master"
