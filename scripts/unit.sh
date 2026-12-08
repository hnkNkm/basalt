#!/bin/sh
# Host-runnable unit tests for pure logic (kcore). No QEMU, no build-std:
# the host triple comes from rustc so this works on any dev machine.
set -eu
cd "$(dirname "$0")/.."

HOST=$(rustc -vV | sed -n 's/^host: //p')
[ -n "$HOST" ] || { echo "unit: cannot determine host triple" >&2; exit 1; }

# The workspace config asks for build-std for the bare-metal targets. For the
# host test build that would build a second core/alloc and clash with std's,
# so override the unstable setting with an empty list.
RUSTC_BOOTSTRAP=1 cargo -Zbuild-std= test -p kcore --target "$HOST" "$@"
