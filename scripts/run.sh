#!/bin/sh
# Interactive run: windowed QEMU with the OVMF firmware from the dev shell.
set -eu
cd "$(dirname "$0")/.."

# CPUs of the guest (the kernel starts every one the MADT lists).
SMP=${SMP:-4}

# NIC of the guest: NET=1 (default) = virtio-net behind QEMU user-mode
# networking (guest 10.0.2.15, host reachable as 10.0.2.2; the guest's UDP
# port 7 is forwarded to host 127.0.0.1:${NET_PORT:-7777}, so `udpecho` in the
# guest and `nc -u 127.0.0.1 7777` on the host talk to each other). NET=0 = no
# NIC.
NET=${NET:-1}
# TCP port forwarded to the guest's port 7 (for `tcpt listen 7`).
TCP_PORT=${TCP_PORT:-7778}
# Empty = QEMU default (TCG on macOS); ACCEL=kvm for a Linux host with KVM.
ACCEL=${ACCEL:-}
if [ -n "$ACCEL" ]; then
    ACCELARGS="-accel $ACCEL"
else
    ACCELARGS=
fi
QEMU_EXTRA=${QEMU_EXTRA:-}
if [ "$NET" = 1 ]; then
    NETARGS="-netdev user,id=n0,hostfwd=udp:127.0.0.1:${NET_PORT:-7777}-:7,hostfwd=tcp:127.0.0.1:${TCP_PORT}-:7 -device virtio-net-pci,netdev=n0,disable-legacy=on"
else
    NETARGS="-nic none"
fi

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
    -machine q35 -cpu max -smp "$SMP" -m 512M $NETARGS $ACCELARGS $QEMU_EXTRA \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file=build/VARS.fd \
    -drive format=raw,file=build/os.img \
    -serial stdio
