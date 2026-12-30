#!/bin/sh
# Bounded P14 soak test: N cycles of create/write/copy/rename/delete/sync/
# poweroff/reboot on a private image copy. Every cycle boots build/os.img's
# copy, drives the user shell over COM1, appends `cycle-N` to SOAK.LOG
# (persisted across reboots), creates/copies/renames/deletes SOAK.TXT, runs
# `sync`, powers off via ACPI S5, and then checks the host-side `fsck.fat -n`
# is completely clean and `::SOAK.LOG` matches the expected lines.
#
# Usage: scripts/soak.sh [CYCLES]     (default: SOAK_CYCLES or 1)
# Evidence stays under build/soak/cycle-N/; the final image is build/soak/os.img.
# Run inside `nix develop` (OVMF_CODE/OVMF_VARS, QEMU, mtools, dosfstools).
set -eu
cd "$(dirname "$0")/.."

OVMF_CODE=${OVMF_CODE:?OVMF_CODE not set - run inside 'nix develop'}
OVMF_VARS=${OVMF_VARS:?OVMF_VARS not set - run inside 'nix develop'}
CYCLES=${1:-${SOAK_CYCLES:-1}}
case $CYCLES in
    ''|*[!0-9]*|0)
        echo "soak: FAIL - cycles must be a positive integer (got '$CYCLES')" >&2
        exit 2
        ;;
esac
if [ -n "${ACCEL:-}" ]; then
    ACCELARGS="-accel $ACCEL"
else
    ACCELARGS=
fi
if ! command -v fsck.fat > /dev/null 2>&1; then
    echo "soak: FAIL - host fsck.fat not available (dosfstools required)" >&2
    exit 1
fi
if ! command -v mtype > /dev/null 2>&1 || ! command -v mdir > /dev/null 2>&1; then
    echo "soak: FAIL - host mtools not available" >&2
    exit 1
fi
[ -f build/os.img ] || { echo "soak: FAIL - build/os.img is missing (run scripts/build.sh)" >&2; exit 1; }

DIR=build/soak
rm -rf "$DIR"
mkdir -p "$DIR"
IMG=$DIR/os.img
cp build/os.img "$IMG"

fail() {
    echo "soak: FAIL - $*" >&2
    exit 1
}

prompt_count() {
    n=$(grep -c '^\$ ' "$LOG" 2>/dev/null) || n=0
    printf '%s\n' "${n:-0}"
}

run_cycle() {
    i=$1
    C=$DIR/cycle-$i
    mkdir -p "$C"
    LOG=$C/serial.log
    QLOG=$C/qemu.log
    VARS=$C/VARS.fd
    cp "$OVMF_VARS" "$VARS"
    chmod u+w "$VARS"
    rm -f "$LOG" "$C/serial.raw" "$C/serial.in" "$C/serial.out"
    mkfifo "$C/serial.in" "$C/serial.out"
    : > "$LOG"
    exec 6<>"$C/serial.in"
    exec 7<>"$C/serial.out"
    python3 -u scripts/serial_filter.py "$C/serial.out" "$LOG" "$C/serial.raw" &
    reader=$!
    exec 7>&-
    qemu=
    watch=
    cleanup() {
        trap - EXIT INT TERM
        [ -n "${qemu:-}" ] && kill "$qemu" 2>/dev/null || true
        [ -n "${watch:-}" ] && kill "$watch" 2>/dev/null || true
        [ -n "${reader:-}" ] && kill "$reader" 2>/dev/null || true
        exec 6>&- 2>/dev/null || true
        rm -f "$C/serial.in" "$C/serial.out"
    }
    trap 'cleanup; exit 1' INT TERM
    trap cleanup EXIT

    qemu-system-x86_64 \
        -machine q35 -cpu max -smp 1 -m 512M -net none $ACCELARGS \
        -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
        -drive if=pflash,format=raw,file="$VARS" \
        -drive format=raw,file="$IMG" \
        -display none \
        -chardev pipe,id=serial0,path="$C/serial" \
        -serial chardev:serial0 \
        -monitor none >"$QLOG" 2>&1 &
    qemu=$!

    deadline=$(( $(date +%s) + 60 ))
    while [ "$(prompt_count)" -lt 1 ]; do
        if ! kill -0 "$qemu" 2>/dev/null; then
            cat "$LOG" >&2 || true
            cat "$QLOG" >&2 || true
            fail "cycle $i: QEMU exited before the init sh prompt"
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            cat "$LOG" >&2 || true
            fail "cycle $i: timed out waiting for the init sh prompt"
        fi
        sleep 0.05
    done

    prompts=1
    sh_cmd() {
        printf '%s\n' "$1" >&6
        prompts=$((prompts + 1))
        deadline=$(( $(date +%s) + 30 ))
        while [ "$(prompt_count)" -lt "$prompts" ]; do
            if ! kill -0 "$qemu" 2>/dev/null; then
                cat "$LOG" >&2 || true
                fail "cycle $i: QEMU exited during '$1'"
            fi
            if [ "$(date +%s)" -ge "$deadline" ]; then
                cat "$LOG" >&2 || true
                fail "cycle $i: timed out waiting for prompt after '$1'"
            fi
            sleep 0.05
        done
    }

    sh_cmd "wr SOAK.TXT cycle-$i"
    sh_cmd "cp SOAK.TXT SOAK2.TXT"
    sh_cmd "mv SOAK2.TXT SOAK3.TXT"
    sh_cmd "cat SOAK3.TXT"
    sh_cmd "wr -a SOAK.LOG cycle-$i"
    sh_cmd "rm SOAK.TXT"
    sh_cmd "rm SOAK3.TXT"
    sh_cmd "sync"

    rm -f "$C/timedout"
    printf 'poweroff\n' >&6
    ( sleep 20; kill "$qemu" 2>/dev/null || true; : > "$C/timedout" ) &
    watch=$!
    status=0
    if wait "$qemu"; then :; else status=$?; fi
    qemu=
    kill "$watch" 2>/dev/null || true
    wait "$watch" 2>/dev/null || true
    watch=
    tries=0
    while [ "$tries" -lt 100 ] && kill -0 "$reader" 2>/dev/null; do
        sleep 0.02
        tries=$((tries + 1))
    done
    kill "$reader" 2>/dev/null || true
    wait "$reader" 2>/dev/null || true
    reader=
    exec 6>&-

    [ ! -f "$C/timedout" ] || fail "cycle $i: QEMU did not exit within 20s of poweroff"
    [ "$status" -eq 0 ] || fail "cycle $i: QEMU exited with status $status"
    grep -q '^poweroff: shutting down$' "$LOG" || fail "cycle $i: serial lacks 'poweroff: shutting down'"
    grep -q '^\[os\] poweroff:' "$LOG" || fail "cycle $i: serial lacks '[os] poweroff:'"
    if grep -Eq 'EXCEPTION|KERNEL PANIC' "$LOG"; then
        fail "cycle $i: kernel exception or panic during shutdown"
    fi
    grep -q "^cycle-$i\$" "$LOG" || fail "cycle $i: cat SOAK3.TXT did not print cycle-$i"

    if ! fsck.fat -n "$IMG" > "$C/fsck.out" 2>&1; then
        cat "$C/fsck.out" >&2
        fail "cycle $i: host fsck.fat -n is not clean"
    fi
    : > "$C/soak.log.expected"
    j=1
    while [ "$j" -le "$i" ]; do
        printf 'cycle-%s\n' "$j" >> "$C/soak.log.expected"
        j=$((j + 1))
    done
    if ! mtype -i "$IMG" ::SOAK.LOG > "$C/soak.log.got" 2>> "$C/mtools.err" \
        || ! cmp -s "$C/soak.log.expected" "$C/soak.log.got"; then
        fail "cycle $i: host mtype ::SOAK.LOG does not match the expected cycles"
    fi
    if mdir -b -i "$IMG" :: 2>> "$C/mtools.err" | grep -Eqi '^::/SOAK(2|3)?\.TXT$'; then
        fail "cycle $i: soak left a SOAK*.TXT file behind"
    fi
    echo "soak: cycle $i ok (fsck clean)"
}

i=1
while [ "$i" -le "$CYCLES" ]; do
    ( run_cycle "$i" ) || { echo "soak: FAIL - cycle $i failed" >&2; exit 1; }
    i=$((i + 1))
done
echo "soak: artifacts $DIR"
echo "soak: ok ($CYCLES cycle(s), fsck clean)"
