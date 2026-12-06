#!/bin/sh
# Interactive run: windowed QEMU with the OVMF firmware from the dev shell.
set -eu
cd "$(dirname "$0")/.."

# CPUs of the guest (the kernel starts every one the MADT lists).
SMP=${SMP:-4}

OVMF_CODE=${OVMF_CODE:?OVMF_CODE not set - run inside 'nix develop'}
OVMF_VARS=${OVMF_VARS:?OVMF_VARS not set - run inside 'nix develop'}

if [ ! -f build/os.img ]; then
    scripts/build.sh
fi

# Writable copy of the firmware NVRAM vars (once).
if [ ! -f build/VARS.fd ]; then
    cp "$OVMF_VARS" build/VARS.fd
    chmod u+w build/VARS.fd
fi

exec qemu-system-x86_64 \
    -machine q35 -cpu max -smp "$SMP" -m 512M -nic none \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file=build/VARS.fd \
    -drive format=raw,file=build/os.img \
    -serial stdio
