#!/bin/sh
# Host-runnable unit tests for pure logic (kcore and tls). No QEMU, no
# build-std for the host: the host triple comes from rustc so this works on
# any dev machine.
set -eu
cd "$(dirname "$0")/.."

HOST=$(rustc -vV | sed -n 's/^host: //p')
[ -n "$HOST" ] || { echo "unit: cannot determine host triple" >&2; exit 1; }

# The workspace config asks for build-std for the bare-metal targets. For the
# host test build that would build a second core/alloc and clash with std's,
# so override the unstable setting with an empty list.
total=0
run_pkg() {
    pkg=$1
    shift
    log=$(mktemp "${TMPDIR:-/tmp}/basalt-unit.XXXXXX") || exit 1
    status=0
    RUSTC_BOOTSTRAP=1 cargo -Zbuild-std= test -p "$pkg" --target "$HOST" "$@" >"$log" 2>&1 || status=$?
    cat "$log"
    n=$(awk '/^test result: ok\. [0-9]+ passed;/ { sum += $4 } END { print sum + 0 }' "$log")
    rm -f "$log"
    if [ "$status" -ne 0 ]; then
        exit "$status"
    fi
    if [ -n "$n" ]; then
        total=$((total + n))
    fi
}
run_pkg kcore "$@"
run_pkg tls "$@"
echo "unit: $total tests passed (kcore + tls)"
