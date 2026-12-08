#!/bin/sh
# Debug run: the same image/firmware/SMP/NET setup as run.sh, with QEMU
# paused (-S) on a gdbstub at 127.0.0.1:1234 (-s).
set -eu
cd "$(dirname "$0")/.."

if [ ! -f build/kernel.debug.elf ]; then
    scripts/build.sh
fi

cat >&2 <<'TEXT'
debug: QEMU is paused; gdbstub 127.0.0.1:1234, sidecar build/kernel.debug.elf
In another terminal (inside `nix develop`):
  /usr/bin/lldb --batch \
    -o "target create build/kernel.debug.elf" \
    -o "gdb-remote 127.0.0.1:1234" \
    -o "breakpoint set -n kernel_main" \
    -o "continue"
  # interactive: lldb build/kernel.debug.elf, then `gdb-remote 127.0.0.1:1234`,
  # `breakpoint set -n kernel_main`, `continue`; `bt` shows the boot stack.
TEXT

QEMU_EXTRA="${QEMU_EXTRA:-} -s -S"
export QEMU_EXTRA
exec scripts/run.sh
