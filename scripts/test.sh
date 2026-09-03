#!/bin/sh
# Headless end-to-end test: boot in QEMU (no display), type "echo hello"
# through the monitor's sendkey, then verify the serial log.
set -eu
cd "$(dirname "$0")/.."

OVMF_CODE=${OVMF_CODE:?OVMF_CODE not set - run inside 'nix develop'}
OVMF_VARS=${OVMF_VARS:?OVMF_VARS not set - run inside 'nix develop'}
scripts/build.sh
if [ ! -f build/VARS.fd ]; then
    cp "$OVMF_VARS" build/VARS.fd
    chmod u+w build/VARS.fd
fi
# Type "echo hello" key by key into the emulated PS/2 keyboard, then quit.
# The sleeps give the (TCG-emulated) kernel time to consume each key.
(
    # Wait for OVMF boot + kernel start before typing (TCG is slow).
    sleep 25
    for key in e c h o spc h e l l o ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 8
    for key in c l e a r ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 3
    for key in u p t i m e ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 3
    for key in l s ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 4
    for key in c a t spc d e m o dot t x t ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 4
    for key in d a t e ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 3
    for key in r u n spc h e l l o dot e l f ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 6
    for key in u p t i m e ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 3
    # Leak check: meminfo -> run -> meminfo -> run -> meminfo. The free frame
    # count must return to the same value after every run/exit cycle.
    for key in m e m i n f o ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 3
    for key in r u n spc h e l l o dot e l f ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 6
    for key in m e m i n f o ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 3
    for key in r u n spc h e l l o dot e l f ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 6
    for key in m e m i n f o ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 3
    # Ring-3 crash: null-pointer page fault must kill only the process and
    # leave the shell alive (next command must work).
    for key in r u n spc c r a s h dot e l f ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 5
    for key in e c h o spc a l i v e ret; do
        printf 'sendkey %s\n' "$key"
        sleep 0.3
    done
    sleep 3
    printf 'quit\n'
    sleep 2
) | timeout 240 qemu-system-x86_64 \
    -machine q35 -cpu max -m 512M -nic none \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file=build/VARS.fd \
    -drive format=raw,file=build/os.img \
    -display none \
    -serial file:serial.log \
    -monitor stdio || true

status=0

if ! grep -q "\[os\] kernel" serial.log; then
    echo "test: FAIL - kernel banner missing from serial.log"
    status=1
fi

if ! grep -q "ready. Type" serial.log; then
    echo "test: FAIL - kernel banner missing from serial.log"
    status=1
fi
if ! grep -q "^> clear$" serial.log; then
    echo "test: FAIL - 'clear' keystrokes were not echoed at the prompt"
    status=1
fi

if ! grep -q "KERNEL.ELF" serial.log; then
    echo "test: FAIL - ls did not show KERNEL.ELF (8.3 name) in serial.log"
    status=1
fi

if ! grep -q "hello from the ESP" serial.log; then
    echo "test: FAIL - cat demo.txt output missing from serial.log"
    status=1
fi

if ! grep -Eq "^date: 20" serial.log; then
    echo "test: FAIL - no 'date: 20xx-...' line in serial.log"
    status=1
fi

if grep -q "EXCEPTION" serial.log; then
    echo "test: FAIL - kernel took an exception (see serial.log)"
    status=1
fi

if ! grep -q "hello from user mode" serial.log; then
    echo "test: FAIL - no user-mode sys_write output in serial.log"
    status=1
fi

if ! awk '/hello from user mode/{c=NR} /^up /{if (c && NR > c) ok=1} END{exit ok?0:1}' serial.log; then
    echo "test: FAIL - shell did not survive the user-mode run (no 'up' after it)"
    status=1
fi

if ! grep -q "^up " serial.log; then
    echo "test: FAIL - no 'up <secs>' line: uptime produced no output"
    status=1
fi

if ! awk '/^> clear$/{c=NR} /^up /{if (c && NR > c) ok=1} END{exit ok?0:1}' serial.log; then
    echo "test: FAIL - no uptime output after the clear line"
    status=1
fi


if ! awk '/^frames:.* free [0-9]+,/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); if (n==0) first=v; else if (v != first) bad=1; n++} END{exit (n>=3 && !bad)?0:1}' serial.log; then
    echo "test: FAIL - free frame count did not return after run/exit (frame leak)"
    status=1
fi

if ! grep -q "process: fault" serial.log; then
    echo "test: FAIL - ring-3 crash did not log 'process: fault'"
    status=1
fi

if ! awk '/process: fault/{c=NR} /^alive$/{if (c && NR > c) ok=1} END{exit ok?0:1}' serial.log; then
    echo "test: FAIL - shell did not survive the ring-3 fault (no 'alive' after it)"
    status=1
fi

if [ "$status" -ne 0 ]; then
    echo "---- serial.log ----"
    cat serial.log
    exit 1
fi

echo "test: OK (boot + echo + clear + uptime + leak + crash recovery verified)"
