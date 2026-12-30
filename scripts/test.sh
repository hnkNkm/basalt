#!/bin/sh
# Headless end-to-end test: boot in QEMU (no display), send commands over COM1,
# then assert on the serial log. PS/2 sendkey is used only for the keyboard-path
# proofs (Ctrl-C, line cancel, blocked stdin, Backspace).
#
# Determinism rules:
# - serial.log is deleted before boot, so a stale log can never pass.
# - Boot and every command are bounded polls, not fixed sleeps.
# - QEMU/timeout failures are surfaced, never swallowed.
set -eu
cd "$(dirname "$0")/.."

# CPUs of the guest: `SMP=1 scripts/test.sh` proves the one-CPU path.
SMP=${SMP:-4}

# NIC of the guest: NET=1 (default) attaches a virtio-net device behind QEMU's
# user-mode network. Every shard gets its own free host ports; the `net`
# shard uses them, the others only prove the NIC still attaches.
NET=${NET:-1}
# Empty = QEMU default (TCG); ACCEL=kvm is an opt-in Linux test.
ACCEL=${ACCEL:-}
if [ -n "$ACCEL" ]; then
    ACCELARGS="-accel $ACCEL"
else
    ACCELARGS=
fi
OVMF_CODE=${OVMF_CODE:?OVMF_CODE not set - run inside 'nix develop'}
OVMF_VARS=${OVMF_VARS:?OVMF_VARS not set - run inside 'nix develop'}
SHARD_TIMEOUT=${SHARD_TIMEOUT:-240}
JOBS=${JOBS:-0}
parent_pids=

# run_poweroff_test: fresh image/VARS copy, boot to the init sh prompt, type
# `poweroff` (which spawns poweroff.elf -> SYS_POWEROFF 61: sync + ACPI S5),
# require QEMU to exit on its own within 20 s with status 0, and check the
# serial log for the kernel's `[os] poweroff:` diagnostic and no crash.
# Runs in a subshell with its own cleanup trap so FIFOs/QEMU never leak.
run_poweroff_test() (
    set -eu
    D=build/shutdown
    rm -rf "$D"
    mkdir -p "$D"
    cp build/os.img "$D/os.img"
    cp "$OVMF_VARS" "$D/VARS.fd"
    chmod u+w "$D/VARS.fd"
    LOG=$D/serial.log
    QLOG=$D/qemu.log
    if [ "$NET" = 1 ]; then
        PO_NET="-netdev user,id=n0 -device virtio-net-pci,netdev=n0,disable-legacy=on"
    else
        PO_NET="-nic none"
    fi
    rm -f "$D/serial.in" "$D/serial.out" "$LOG" "$QLOG"
    mkfifo "$D/serial.in" "$D/serial.out"
    exec 6<>"$D/serial.in"
    exec 7<>"$D/serial.out"
    # Close our copies of the FIFO fds in the reader child, otherwise it
    # keeps the write end open and never sees EOF when QEMU exits.
    cat "$D/serial.out" > "$LOG" 6>&- 7>&- &
    po_reader=$!
    exec 7>&-
    po_qemu=
    po_watch=
    po_cleanup() {
        trap - EXIT INT TERM
        [ -n "${po_qemu:-}" ] && kill "$po_qemu" 2>/dev/null || true
        [ -n "${po_reader:-}" ] && kill "$po_reader" 2>/dev/null || true
        [ -n "${po_watch:-}" ] && kill "$po_watch" 2>/dev/null || true
        exec 6>&- 2>/dev/null || true
        exec 7>&- 2>/dev/null || true
        rm -f "$D/serial.in" "$D/serial.out"
    }
    trap 'po_cleanup; exit 1' INT TERM
    trap po_cleanup EXIT
    qemu-system-x86_64 \
        -machine q35 -cpu max -smp "$SMP" -m 512M $PO_NET $ACCELARGS \
        -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
        -drive if=pflash,format=raw,file="$D/VARS.fd" \
        -drive format=raw,file="$D/os.img" \
        -display none \
        -chardev pipe,id=serial0,path="$D/serial" \
        -serial chardev:serial0 \
        -monitor none >"$QLOG" 2>&1 &
    po_qemu=$!
    po_deadline=$(( $(date +%s) + 60 ))
    while ! grep -q '^\$ ' "$LOG" 2>/dev/null; do
        if ! kill -0 "$po_qemu" 2>/dev/null; then
            echo "test: FAIL - poweroff: QEMU exited before the init sh prompt" >&2
            cat "$LOG" >&2 || true
            echo "---- $QLOG ----" >&2
            cat "$QLOG" >&2 || true
            exit 1
        fi
        if [ "$(date +%s)" -ge "$po_deadline" ]; then
            echo "test: FAIL - poweroff: timed out waiting for the init sh prompt" >&2
            cat "$LOG" >&2 || true
            exit 1
        fi
        sleep 0.05
    done
    printf 'poweroff\n' >&6
    rm -f "$D/timedout"
    ( sleep 20; kill "$po_qemu" 2>/dev/null || true; : > "$D/timedout" ) &
    po_watch=$!
    po_status=0
    if wait "$po_qemu"; then :; else po_status=$?; fi
    po_qemu=
    kill "$po_watch" 2>/dev/null || true
    wait "$po_watch" 2>/dev/null || true
    po_watch=
    # QEMU closed serial.out; the reader hits EOF promptly. Bound the wait and
    # kill it if QEMU never opened the FIFO (failure before/at startup).
    po_tries=0
    while [ "$po_tries" -lt 100 ] && kill -0 "$po_reader" 2>/dev/null; do
        sleep 0.02
        po_tries=$((po_tries + 1))
    done
    kill "$po_reader" 2>/dev/null || true
    wait "$po_reader" 2>/dev/null || true
    po_reader=
    po_fail=0
    if [ -f "$D/timedout" ]; then
        echo "test: FAIL - poweroff: QEMU did not exit within 20s of 'poweroff'" >&2
        po_fail=1
    elif [ "$po_status" -ne 0 ]; then
        echo "test: FAIL - poweroff: QEMU exited with status $po_status" >&2
        po_fail=1
    fi
    if ! grep -q '^poweroff: shutting down$' "$LOG"; then
        echo "test: FAIL - poweroff: serial lacks 'poweroff: shutting down'" >&2
        po_fail=1
    fi
    if ! grep -q '^\[os\] poweroff:' "$LOG"; then
        echo "test: FAIL - poweroff: serial lacks '[os] poweroff:'" >&2
        po_fail=1
    fi
    if grep -Eq 'EXCEPTION|KERNEL PANIC' "$LOG"; then
        echo "test: FAIL - poweroff: kernel exception or panic during shutdown" >&2
        po_fail=1
    fi
    if [ "$po_fail" -ne 0 ]; then
        echo "---- build/shutdown/serial.log ----" >&2
        cat "$LOG" >&2 || true
        echo "---- build/shutdown/qemu.log ----" >&2
        cat "$QLOG" >&2 || true
        exit 1
    fi
    echo "test: poweroff OK"
)

# ---------------------------------------------------------------------------
# Shard runner: each shard is this same script in P5_SHARD mode, with its own
# image copy, VARS, FIFOs, serial log and QEMU. The parent builds once,
# prepares the per-shard media, runs `boot` alone (its sleep-3000/uptime check
# is the only host-clock coupled assertion), then runs the rest with at most
# JOBS at a time (0 = all at once).
# ---------------------------------------------------------------------------
if [ -z "${P5_SHARD:-}" ]; then
    SHARD_LIST=${SHARDS:-}
    if [ $# -gt 0 ]; then
        SHARD_LIST="$*"
    fi
    if [ -z "$SHARD_LIST" ]; then
        SHARD_LIST="boot kern sh fs net"
    fi
    shard_count=0
    for s in $SHARD_LIST; do
        case $s in
            boot|kern|sh|fs|net) ;;
            *) echo "test: FAIL - unknown shard '$s' (boot kern sh fs net)" >&2; exit 1 ;;
        esac
        shard_count=$((shard_count + 1))
    done
    if [ "$shard_count" -eq 0 ]; then
        echo "test: FAIL - no shards selected" >&2
        exit 1
    fi
    if [ "$JOBS" -lt 0 ] 2>/dev/null; then
        echo "test: FAIL - JOBS must be >= 0" >&2
        exit 1
    fi

    run_t0=$(date +%s)
    scripts/unit.sh || { echo "test: FAIL - host unit tests failed" >&2; exit 1; }
    unit_seconds=$(( $(date +%s) - run_t0 ))
    build_t0=$(date +%s)
    scripts/build.sh
    build_seconds=$(( $(date +%s) - build_t0 ))
    python3 scripts/manifest_check.py --self-test || exit 1
    python3 scripts/manifest_check.py build/os.img image/manifest || {
        echo "test: FAIL - base image does not match image/manifest" >&2
        exit 1
    }
    # Host -> guest exchange: overwrite the manifest's HOSTIN.TXT with a
    # fixture the guest must read. This is after the manifest check because
    # this one file is a test-injected host file.
    mcopy -o -i build/os.img scripts/t/hostin2.txt ::HOSTIN.TXT
    : > serial.log
    if [ "$NET" = 1 ]; then
        python3 scripts/udp_host.py ports $((5 * shard_count)) > build/shard-ports.txt
        python3 scripts/tcp_host.py ports $((6 * shard_count)) > build/shard-tcp-ports.txt
    fi
    i=0
    for s in $SHARD_LIST; do
        D=build/shard-$s
        mkdir -p "$D"
        cp build/os.img "$D/os.img"
        cp "$OVMF_VARS" "$D/VARS.fd"
        chmod u+w "$D/VARS.fd"
        i=$((i + 1))
        if [ "$NET" = 1 ]; then
            p1=$(cut -d' ' -f $((5 * i - 4)) build/shard-ports.txt)
            p2=$(cut -d' ' -f $((5 * i - 3)) build/shard-ports.txt)
            p3=$(cut -d' ' -f $((5 * i - 2)) build/shard-ports.txt)
            p4=$(cut -d' ' -f $((5 * i - 1)) build/shard-ports.txt)
            p5=$(cut -d' ' -f $((5 * i)) build/shard-ports.txt)
            printf '%s %s %s %s %s\n' "$p1" "$p2" "$p3" "$p4" "$p5" > "$D/ports"
            t1=$(cut -d' ' -f $((6 * i - 5)) build/shard-tcp-ports.txt)
            t2=$(cut -d' ' -f $((6 * i - 4)) build/shard-tcp-ports.txt)
            t3=$(cut -d' ' -f $((6 * i - 3)) build/shard-tcp-ports.txt)
            t4=$(cut -d' ' -f $((6 * i - 2)) build/shard-tcp-ports.txt)
            t5=$(cut -d' ' -f $((6 * i - 1)) build/shard-tcp-ports.txt)
            t6=$(cut -d' ' -f $((6 * i)) build/shard-tcp-ports.txt)
            printf '%s %s %s %s %s %s\n' "$t1" "$t2" "$t3" "$t4" "$t5" "$t6" > "$D/tcp-ports"
        fi
        rm -f "$D/status" "$D/seconds" "$D/pass"
    done

    run_shard() {
        s=$1
        t0=$(date +%s)
        if env SMP="$SMP" NET="$NET" ACCEL="$ACCEL" OVMF_CODE="$OVMF_CODE" OVMF_VARS="$OVMF_VARS" \
            SHARD_TIMEOUT="$SHARD_TIMEOUT" P5_SHARD="$s" P5_SKIP_BUILD=1 \
            "$0" > "build/shard-$s/driver.log" 2>&1; then
            st=0
        else
            st=$?
        fi
        t1=$(date +%s)
        printf '%s\n' "$st" > "build/shard-$s/status"
        printf '%s\n' "$((t1 - t0))" > "build/shard-$s/seconds"
        return 0
    }

    # boot first and alone: its sleep 3000/uptime check is the only one
    # coupled to the host clock. Everything else runs in parallel (JOBS).
    remaining=
    for s in $SHARD_LIST; do
        if [ "$s" = boot ]; then
            run_shard "$s"
        else
            remaining="$remaining $s"
        fi
    done
    # Remaining shards in batches of JOBS (0 = all at once).
    if [ "$JOBS" -eq 0 ]; then
        batches=$shard_count
    else
        batches=$JOBS
    fi
    n=0
    for s in $remaining; do
        run_shard "$s" &
        parent_pids="$parent_pids $!"
        n=$((n + 1))
        if [ "$n" -ge "$batches" ]; then
            wait || true
            n=0
        fi
    done
    wait || true

    printf 'test: unit %ss; build %ss; shards:' "$unit_seconds" "$build_seconds" >&2
    for s in $SHARD_LIST; do
        printf ' %s=%ss' "$s" "$(cat "build/shard-$s/seconds" 2>/dev/null || echo '?')" >&2
    done
    printf '\n' >&2

    failed=0
    for s in $SHARD_LIST; do
        D=build/shard-$s
        st=$(cat "$D/status" 2>/dev/null || echo 1)
        if [ "$st" -eq 0 ] && [ ! -f "$D/pass" ]; then
            st=1
        fi
        frames=$(grep '^frames:' "$D/serial.log" 2>/dev/null | sed -n 's/.* free \([0-9]*\),.*/\1/p' | sort -u | tr '\n' ' ')
        if [ "$st" -eq 0 ]; then
            echo "test: shard $s OK ($(cat "$D/seconds")s; frames: ${frames:-none})"
        else
            failed=1
            echo "test: FAIL - shard $s failed after $(cat "$D/seconds" 2>/dev/null || echo '?')s" >&2
            echo "---- shard $s driver ----" >&2
            cat "$D/driver.log" 2>/dev/null || true
            echo "---- shard $s serial.log ----" >&2
            cat "$D/serial.log" 2>/dev/null || true
            echo "---- shard $s qemu.log ----" >&2
            cat "$D/qemu.log" 2>/dev/null || true
        fi
        {
            echo "===== shard $s ($(cat "$D/seconds" 2>/dev/null || echo '?')s; status $st) ====="
            cat "$D/serial.log" 2>/dev/null || true
        } >> serial.log
    done
    trap - EXIT INT TERM
    if [ "$failed" -ne 0 ]; then
        exit 1
    fi
    # Deterministic save crash injection: kill QEMU at four editor save
    # markers on private image copies, fsck the raw image, reboot and run the
    # editor's recovery, then require old-or-new and a clean post-recovery
    # fsck. This is one host-side test, not a shard.
    crash_t0=$(date +%s)
    if ! python3 scripts/p9_crash.py build/os.img > build/p9-crash.log 2>&1; then
        echo "test: FAIL - deterministic crash injection failed" >&2
        cat build/p9-crash.log >&2
        exit 1
    fi
    crash_seconds=$(( $(date +%s) - crash_t0 ))
    # ACPI S5 shutdown on a private image copy, after every shard passed and
    # after the crash injection (never inside a shard: the boot shard ends in
    # `crash panic` and a powered-off QEMU cannot report further results).
    po_t0=$(date +%s)
    if ! run_poweroff_test; then
        echo "test: FAIL - ACPI S5 poweroff test failed" >&2
        exit 1
    fi
    po_seconds=$(( $(date +%s) - po_t0 ))
    # Deterministic disk-full test on a private near-full image copy: df vs
    # BPB/FAT, failed cp/wr leave old data intact and remove temp files, host
    # fsck.fat -n clean after ACPI poweroff.
    df_t0=$(date +%s)
    if ! python3 scripts/diskfull.py build/os.img > build/diskfull.log 2>&1; then
        echo "test: FAIL - disk-full test failed" >&2
        cat build/diskfull.log >&2
        exit 1
    fi
    df_seconds=$(( $(date +%s) - df_t0 ))
    echo "test: diskfull OK ($(cat build/diskfull.log | tail -1))"
    # Small MBR-partitioned FAT32 image: UEFI boot, FAT32 mount, wr/cat/stat/
    # ls -l/du/mkdir/rmdir/LFN/touch mtime, poweroff and host fsck.fat -n.
    f32_t0=$(date +%s)
    if ! python3 scripts/fat32.py > build/fat32.log 2>&1; then
        echo "test: FAIL - FAT32/MBR test failed" >&2
        cat build/fat32.log >&2
        exit 1
    fi
    f32_seconds=$(( $(date +%s) - f32_t0 ))
    echo "test: fat32 OK ($(cat build/fat32.log | tail -1))"
    # GPT + ESP partitioned FAT32 image: protective MBR + primary/backup GPT,
    # OVMF boot from the ESP, FAT32 mount/write/read/fsck and GPT intact.
    gpt_t0=$(date +%s)
    if ! python3 scripts/gpt.py > build/gpt.log 2>&1; then
        echo "test: FAIL - GPT/ESP test failed" >&2
        cat build/gpt.log >&2
        exit 1
    fi
    gpt_seconds=$(( $(date +%s) - gpt_t0 ))
    echo "test: gpt OK ($(cat build/gpt.log | tail -1))"
    # P14 power-cut injection on private image copies: SIGKILL QEMU at
    # deterministic write-path markers (AtomicFile via cp/tar, mv rename,
    # wr direct write, netd /NET.CFG atomic update), record the raw fsck,
    # reboot and require the target file old-or-new plus a structurally clean
    # fsck.
    p14_t0=$(date +%s)
    if ! python3 scripts/p14_crash.py build/os.img > build/p14-crash.log 2>&1; then
        echo "test: FAIL - P14 power-cut injection failed" >&2
        cat build/p14-crash.log >&2
        exit 1
    fi
    p14_seconds=$(( $(date +%s) - p14_t0 ))
    echo "p14_crash OK ($(cat build/p14-crash.log | tail -1))"
    # Bounded soak: one create/write/copy/rename/delete/sync/poweroff/reboot
    # cycle with a clean host fsck after every cycle (scripts/soak.sh takes
    # CYCLES or SOAK_CYCLES for a longer manual run).
    soak_t0=$(date +%s)
    if ! scripts/soak.sh 1 > build/soak.log 2>&1; then
        echo "test: FAIL - soak test failed" >&2
        cat build/soak.log >&2
        exit 1
    fi
    soak_seconds=$(( $(date +%s) - soak_t0 ))
    echo "soak OK ($(cat build/soak.log | tail -1))"
    printf 'test: total %ss (crash %ss, poweroff %ss, diskfull %ss, fat32 %ss, gpt %ss, p14_crash %ss, soak %ss)\n' "$(( $(date +%s) - run_t0 ))" "$crash_seconds" "$po_seconds" "$df_seconds" "$f32_seconds" "$gpt_seconds" "$p14_seconds" "$soak_seconds"
    echo "test: OK (shards: $SHARD_LIST; boot + kernel shell/runs/leaks + user sh core/Ctrl-C/signals/jobs/SMP + FAT write/read/cwd/exec/big files with host-side mtools verification + save crash injection + ACPI S5 poweroff + disk-full atomic failure + FAT32/MBR boot/write/fsck + GPT/ESP boot/write/fsck + P14 power-cut injection + soak + networking: virtio-net, ARP/IPv4/UDP, sockets, host echo and receive)"
    exit 0
fi

# ---------------------------------------------------------------------------
# Child: one shard. The parent has already built and populated build/shard-$S.
# ---------------------------------------------------------------------------
SHARD=${P5_SHARD}
D=build/shard-$SHARD
LOG=$D/serial.log
QEMU_LOG=$D/qemu.log
MONITOR=$D/monitor.fifo
SERIAL_IN=$D/serial.in
SERIAL_OUT=$D/serial.out
SERIAL_RAW=$D/serial.raw
ESC_SHOW=$(printf '\033[?25h')
IMG=$D/os.img
VARS=$D/VARS.fd
BOOT_TIMEOUT=120   # seconds to reach the kernel banner + shell prompt
PROMPT_TIMEOUT=30  # seconds for one command to return to the prompt
SPIN_TIMEOUT=120  # seconds for the two-process round-robin run under TCG
KEY_DELAY=0.1      # seconds between emulated PS/2 key presses
POLL=0.02          # seconds between log polls
TOTAL_TIMEOUT=$SHARD_TIMEOUT

if [ "${P5_SKIP_BUILD:-0}" != 1 ]; then
    scripts/unit.sh
    scripts/build.sh
    mkdir -p "$D"
    cp build/os.img "$IMG"
    cp "$OVMF_VARS" "$VARS"
    chmod u+w "$VARS"
fi
[ -f "$IMG" ] || { echo "test: FAIL - shard $SHARD image missing (run through scripts/test.sh)" >&2; exit 1; }
if [ "$NET" = 1 ]; then
    set -- $(cat "$D/ports")
    NET_P1=$1
    NET_P2=$2
    NET_P3=$3
    NET_P4=$4
    NET_P5=$5
    set -- $(cat "$D/tcp-ports")
    NET_TCP_ECHO=$1
    NET_TCP_HTTP=$2
    NET_TCP_CLOSED=$3
    NET_TCP_FWD=$4
    NET_HTTP=$5
    NET_HTTPS=$6
    NETARGS="-netdev user,id=n0,hostfwd=udp:127.0.0.1:$NET_P1-:7,hostfwd=tcp:127.0.0.1:$NET_TCP_FWD-:7 -device virtio-net-pci,netdev=n0,disable-legacy=on"
else
    NET_P3=
    NET_P4=
    NET_P5=
    NET_TCP_ECHO=
    NET_TCP_HTTP=
    NET_TCP_CLOSED=
    NET_TCP_FWD=
    NET_HTTP=
    NET_HTTPS=
    NETARGS="-nic none"
fi

rm -f "$LOG" "$SERIAL_RAW" "$QEMU_LOG" "$MONITOR" "$SERIAL_IN" "$SERIAL_OUT"
mkfifo "$MONITOR" "$SERIAL_IN" "$SERIAL_OUT"
qemu_pid=
serial_pid=
listener=
host_dns_pid=
host_http_pid=
host_https_pid=
cleanup_shard() {
    trap - EXIT INT TERM
    [ -n "$qemu_pid" ] && kill "$qemu_pid" 2>/dev/null || true
    [ -n "$serial_pid" ] && kill "$serial_pid" 2>/dev/null || true
    [ -n "$listener" ] && kill "$listener" 2>/dev/null || true
    [ -n "$host_dns_pid" ] && kill "$host_dns_pid" 2>/dev/null || true
    [ -n "$host_http_pid" ] && kill "$host_http_pid" 2>/dev/null || true
    [ -n "$host_https_pid" ] && kill "$host_https_pid" 2>/dev/null || true
    exec 3>&- 2>/dev/null || true
    exec 4>&- 2>/dev/null || true
    exec 5>&- 2>/dev/null || true
    rm -f "$MONITOR" "$SERIAL_IN" "$SERIAL_OUT"
}
trap 'cleanup_shard; exit 1' INT TERM
trap 'cleanup_shard' EXIT

# Open the monitor FIFO read-write: the open never blocks (QEMU may have
# already died), and QEMU sees EOF only when fd 3 is closed.
exec 3<>"$MONITOR"
# Serial RX/TX: QEMU opens both FIFOs O_RDWR itself, so this never blocks.
# The reader is started BEFORE QEMU so the guest can never fill the FIFO and
# stall on a serial write; it appends every byte as it arrives. Open the read
# side ourselves first, so `cat` can never block in open() if QEMU fails to
# start; close it after cat is running so EOF still works when QEMU exits.
exec 4<>"$SERIAL_IN"
exec 5<>"$SERIAL_OUT"
: > "$LOG"
# serial.log is the filtered view used by line-anchored assertions;
# serial.raw is the authoritative raw serial. The only bytes dropped from the
# filtered view are ESC[?25h cursor-show sequences (the shell's restore_tty
# and full-screen app renders). The byte filter keeps `$ ` prompts at column 0
# without line buffering; one process owns the FIFO and both logs, so cleanup
# kills it directly (no orphaned `cat` holding the write end).
python3 -u scripts/serial_filter.py "$SERIAL_OUT" "$LOG" "$SERIAL_RAW" &
serial_pid=$!
exec 5>&-

timeout "$TOTAL_TIMEOUT" qemu-system-x86_64 \
    -machine q35 -cpu max -smp "$SMP" -m 512M $NETARGS $ACCELARGS \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$VARS" \
    -drive format=raw,file="$IMG" \
    -display none \
    -chardev pipe,id=serial0,path="$D/serial" \
    -serial chardev:serial0 \
    -monitor stdio <"$MONITOR" >"$QEMU_LOG" 2>&1 &
qemu_pid=$!

qemu_alive() {
    kill -0 "$qemu_pid" 2>/dev/null
}

# now_ms: host wall clock in milliseconds (GNU date %N; whole seconds where
# %N is unsupported and date prints a literal N).
now_ms() {
    n=$(date +%s%N 2>/dev/null) || n=
    case $n in
        ''|*N*) echo $(( $(date +%s) * 1000 )) ;;
        *) echo $(( n / 1000000 )) ;;
    esac
}

# log_count PATTERN: number of lines in $LOG matching PATTERN.
log_count() {
    n=$(grep -c "$1" "$LOG" 2>/dev/null) || n=0
    printf '%s\n' "${n:-0}"
}

# Number of literal occurrences (not lines): pager/editor renders place all
# status text on one long serial line.
log_occ() {
    n=$(grep -F -o -- "$1" "$LOG" 2>/dev/null | wc -l | tr -d ' ') || n=0
    printf '%s\n' "${n:-0}"
}

# wait_log_occ PATTERN WANT LABEL TIMEOUT: bounded poll for literal occurrences.
wait_log_occ() {
    pattern=$1
    want=$2
    label=$3
    limit=$4
    deadline=$(( $(date +%s) + limit ))
    while [ "$(log_occ "$pattern")" -lt "$want" ]; do
        if ! qemu_alive; then
            echo "test: FAIL - QEMU exited while waiting for $label" >&2
            return 1
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            echo "test: FAIL - timed out after ${limit}s waiting for $label" >&2
            return 1
        fi
        sleep "$POLL"
    done
}

# Number of shell prompts emitted so far. The prompt is a partial line while
# the shell waits for input, which grep still counts.
prompt_count() {
    log_count '^> '
}

# wait_log_count PATTERN WANT LABEL TIMEOUT: bounded poll until PATTERN has
# matched at least WANT lines.
wait_log_count() {
    pattern=$1
    want=$2
    label=$3
    limit=$4
    deadline=$(( $(date +%s) + limit ))
    while [ "$(log_count "$pattern")" -lt "$want" ]; do
        if ! qemu_alive; then
            echo "test: FAIL - QEMU exited while waiting for $label" >&2
            return 1
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            echo "test: FAIL - timed out after ${limit}s waiting for $label" >&2
            return 1
        fi
        sleep "$POLL"
    done
}

# wait_for_log PATTERN LABEL TIMEOUT: bounded poll for the first PATTERN.
wait_for_log() {
    wait_log_count "$1" 1 "$2" "$3"
}

# Monitor key name for one ASCII character (US layout, unshifted keys).
key_for() {
    case $1 in
        ' ') printf 'spc\n' ;;
        '.') printf 'dot\n' ;;
        '/') printf 'slash\n' ;;
        '-') printf 'minus\n' ;;
        '_') printf 'shift-minus\n' ;;
        '|') printf 'shift-backslash\n' ;;
        '>') printf 'shift-dot\n' ;;
        '<') printf 'shift-comma\n' ;;
        '&') printf 'shift-7\n' ;;
        'G') printf 'shift-g\n' ;;
        *) printf '%s\n' "$1" ;;
    esac
}

# type_serial LINE: write one complete line to COM1. Command helpers wait for
# the previous prompt before sending, so at most one line is ever in the ring.
type_serial() {
    printf '%s\n' "$1" >&4
}

# send_text TEXT: type TEXT through the emulated PS/2 keyboard without Enter.
# Used only for the assertions that must prove the PS/2 path still works.
send_text() {
    rest=$1
    while [ -n "$rest" ]; do
        ch=$(printf '%.1s' "$rest")
        rest=${rest#?}
        printf 'sendkey %s\n' "$(key_for "$ch")" >&3
        sleep "$KEY_DELAY"
    done
}

# send_esc: ESC through the PS/2 keyboard (a data byte for a raw tty).
send_esc() {
    printf 'sendkey esc\n' >&3
    sleep "$KEY_DELAY"
}
# send_key NAME: one named QEMU monitor key (up/down/left/right/home/end/
# pgup/pgdn/delete/insert) through the PS/2 keyboard.
send_key() {
    printf 'sendkey %s\n' "$1" >&3
    sleep "$KEY_DELAY"
}
# send_ctrl_space: PS/2 Ctrl+Space (global kana/IME toggle; emits no input).
send_ctrl_space() {
    printf 'sendkey ctrl-spc\n' >&3
    sleep "$KEY_DELAY"
}
# send_f2: PS/2 F2 (alternate kana/IME toggle; emits no input).
send_f2() {
    printf 'sendkey f2\n' >&3
    sleep "$KEY_DELAY"
}
# send_ctrl_shift_space: PS/2 Ctrl+Shift+Space (alternate kana/IME toggle).
send_ctrl_shift_space() {
    printf 'sendkey ctrl-shift-spc\n' >&3
    sleep "$KEY_DELAY"
}

# Type a command over COM1, then press Enter (part of the line).
send_keys() {
    type_serial "$1"
}

# send_ctrl_c: Ctrl-C through the monitor (the keyboard driver sees Ctrl down,
# C down, C up, Ctrl up).
send_ctrl_c() {
    printf 'sendkey ctrl-c\n' >&3
    sleep "$KEY_DELAY"
}

# send_serial_ctrl_c: ETX over COM1 (the serial receive path must take the
# same on_interrupt_key route).
send_serial_ctrl_c() {
    printf '\003' >&4
}

# send_ctrl_z: Ctrl-Z through the monitor (SIGTSTP to the console foreground
# process group; the keyboard driver sees Ctrl down, Z down, Z up, Ctrl up).
send_ctrl_z() {
    printf 'sendkey ctrl-z\n' >&3
    sleep "$KEY_DELAY"
}

# wait_prompt WANT LABEL [TIMEOUT]: bounded wait until at least WANT prompts.
wait_prompt() {
    want=$1
    label=$2
    limit=${3:-$PROMPT_TIMEOUT}
    deadline=$(( $(date +%s) + limit ))
    while [ "$(prompt_count)" -lt "$want" ]; do
        if ! qemu_alive; then
            echo "test: FAIL - QEMU exited while waiting for prompt after '$label'" >&2
            return 1
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            echo "test: FAIL - timed out after ${limit}s waiting for prompt after '$label'" >&2
            return 1
        fi
        sleep "$POLL"
    done
}

# run_cmd CMD [TIMEOUT]: type CMD and wait until the next prompt appears.
run_cmd() {
    before=$(prompt_count)
    send_keys "$1"
    wait_prompt $((before + 1)) "$1" "${2:-$PROMPT_TIMEOUT}"
}

# crash_trigger CMD PATTERN: the last command of a shard. It halts the CPU, so
# wait for the explicit fault/panic line and at least two backtrace frames
# instead of a prompt.
crash_trigger() {
    send_keys "$1"
    wait_for_log "$2" "$1" "$PROMPT_TIMEOUT" || return 1
    wait_for_log '^  bt #1 ' "$1 backtrace" "$PROMPT_TIMEOUT"
}

# run_interactive CMD READY_PATTERN INPUT [READY_TIMEOUT]: type CMD, wait until
# READY_PATTERN has matched one more line (the program started and is blocked
# on stdin, or some other process finished), type INPUT + Enter, then wait for
# the next prompt. READY_TIMEOUT defaults to PROMPT_TIMEOUT.
run_interactive() {
    before=$(prompt_count)
    ready_before=$(log_count "$2")
    send_keys "$1"
    wait_log_count "$2" $((ready_before + 1)) "'$1' to start" "${4:-$PROMPT_TIMEOUT}" || return 1
    send_keys "$3"
    wait_prompt $((before + 1)) "$1"
}

# run_gui_session LABEL: run comp.elf in the kernel shell, verify the P11
# markers, run an external command from focused term1, click term2 through
# the PS/2 mouse and run a shell builtin there, then exit term2 so the
# compositor stops term1 and returns to the kernel prompt.
run_gui_session() {
    gui_label=$1
    gui_prompt_before=$(prompt_count)
    gui_gfx_before=$(log_count '^gfx: up$')
    gui_fb_before=$(log_count '^fb: 1280x800 4096000 bytes$')
    gui_surf_before=$(log_count '^surface 640x400 ×2$')
    gui_focus1_before=$(log_count '^focus term1$')
    gui_focus2_before=$(log_count '^focus term2$')
    gui_ready_before=$(log_count '^term: ready$')
    gui_greet_before=$(log_count "^sh: type 'help'")
    gui_hello_before=$(log_count '^hello from user mode$')
    gui_term2_before=$(log_count '^term2-ok$')
    gui_damage_before=$(log_count '^damage [0-9][0-9]*$')
    gui_fps_before=$(log_count '^gfx: fps [0-9][0-9]*$')
    send_keys "run comp.elf"
    wait_log_count '^gfx: up$' $((gui_gfx_before + 1)) "GUI $gui_label gfx up" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^fb: 1280x800 4096000 bytes$' $((gui_fb_before + 1)) "GUI $gui_label fb line" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^surface 640x400 ×2$' $((gui_surf_before + 1)) "GUI $gui_label surfaces" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^focus term1$' $((gui_focus1_before + 1)) "GUI $gui_label initial focus" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^term: ready$' $((gui_ready_before + 2)) "GUI $gui_label both terminals ready" "$PROMPT_TIMEOUT" || return 1
    wait_log_count "^sh: type 'help'" $((gui_greet_before + 2)) "GUI $gui_label both shells" "$PROMPT_TIMEOUT" || return 1
    # Focused term1: run the external `hello` command (spawn NEW_FG uses the
    # pty controlling terminal).
    send_text "hello"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    wait_log_count '^hello from user mode$' $((gui_hello_before + 1)) "GUI $gui_label hello output" "$PROMPT_TIMEOUT" || return 1
    # GUI arrow keys: compositor forwards the three INPUT_KEY bytes of Left
    # to the focused pty, and the pty canonical editor inserts `x` before b.
    gui_axb_before=$(log_count '^axb$')
    send_text "echo ab"
    printf 'sendkey left\n' >&3
    sleep "$KEY_DELAY"
    send_text "x"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    wait_log_count '^axb$' $((gui_axb_before + 1)) "GUI $gui_label arrow edit output" "$PROMPT_TIMEOUT" || return 1
    # Japanese UTF-8 output through the pty: `cat jp.txt` renders in the
    # surface and is mirrored line-by-line to serial; term stays responsive
    # for the term2 click/exit below.
    gui_jp1_before=$(log_count '^日本語テスト$')
    gui_jp2_before=$(log_count '^こんにちは$')
    send_text "cat jp.txt"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    wait_log_count '^日本語テスト$' $((gui_jp1_before + 1)) "GUI $gui_label Japanese line 1" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^こんにちは$' $((gui_jp2_before + 1)) "GUI $gui_label Japanese line 2" "$PROMPT_TIMEOUT" || return 1
    # GUI kana input through the global PS/2 IME: a script turns kana mode
    # on, runs ttyt canon on the pty slave, and turns it off again. The IME
    # emits UTF-8 bytes as INPUT_KEY events, compositor forwards them to the
    # focused pty, and term mirrors the resulting line.
    gui_kana_ready_before=$(log_count '^ttyt: canon ready$')
    gui_kana_line_before=$(log_count '^ttyt: canon line にほんご$')
    gui_kana_jp_before=$(log_count '^ttyt: canon line 日本語$')
    gui_kana_off_before=$(log_count '^kana: off$')
    gui_kana_done_before=$(log_count '^sh: script tests/kanagui\.sh done$')
    send_text "sh tests/kanagui.sh"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    wait_log_count '^ttyt: canon ready$' $((gui_kana_ready_before + 1)) "GUI $gui_label kana ready 1" "$PROMPT_TIMEOUT" || return 1
    send_text "nihongo"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    wait_log_count '^ttyt: canon line にほんご$' $((gui_kana_line_before + 1)) "GUI $gui_label kana line" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^ttyt: canon ready$' $((gui_kana_ready_before + 2)) "GUI $gui_label kana ready 2" "$PROMPT_TIMEOUT" || return 1
    send_text "nihongo"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    wait_log_count '^ttyt: canon line 日本語$' $((gui_kana_jp_before + 1)) "GUI $gui_label kana converted line" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^kana: off$' $((gui_kana_off_before + 1)) "GUI $gui_label kana off" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^sh: script tests/kanagui\.sh done$' $((gui_kana_done_before + 1)) "GUI $gui_label kana script done" "$PROMPT_TIMEOUT" || return 1
    # Click term2: the compositor cursor starts at (0, 0); six small PS/2
    # relative moves reach (720, 96), inside the term2 tile (640..1279).
    gui_moves=0
    while [ "$gui_moves" -lt 6 ]; do
        printf 'mouse_move 120 16\n' >&3
        sleep 0.05
        gui_moves=$((gui_moves + 1))
    done
    printf 'mouse_button 1\n' >&3
    wait_log_count '^focus term2$' $((gui_focus2_before + 1)) "GUI $gui_label click-to-focus term2" "$PROMPT_TIMEOUT" || return 1
    printf 'mouse_button 0\n' >&3
    # Focused term2: shell builtin through the pty.
    send_text "echo term2-ok"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    wait_log_count '^term2-ok$' $((gui_term2_before + 1)) "GUI $gui_label term2 output" "$PROMPT_TIMEOUT" || return 1
    # GUI Ctrl-C: the keyboard driver mirrors ETX into INPUT_KEY (the
    # console termios is raw while comp.elf owns it), the compositor
    # forwards the byte to the focused pty master, and the pty ISIG
    # discipline posts SIGINT to the foreground group. The focused term2
    # shell reports the busy job with status 130, mirrored to serial.
    gui_busy_before=$(log_count '^busy: start$')
    gui_int_before=$(log_count '^sh: busy: exited with status 130$')
    send_text "busy"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    wait_log_count '^busy: start$' $((gui_busy_before + 1)) "GUI $gui_label busy start" "$PROMPT_TIMEOUT" || return 1
    send_ctrl_c
    wait_log_count '^sh: busy: exited with status 130$' $((gui_int_before + 1)) "GUI $gui_label Ctrl-C reaches the pty" "$SPIN_TIMEOUT" || return 1
    # Exit the focused shell; compositor shuts down the other terminal and
    # returns to the kernel prompt.
    send_text "exit"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    wait_prompt $((gui_prompt_before + 1)) "run comp.elf ($gui_label)" "$SPIN_TIMEOUT" || return 1
    wait_log_count '^damage [0-9][0-9]*$' $((gui_damage_before + 1)) "GUI $gui_label damage marker" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^gfx: fps [0-9][0-9]*$' $((gui_fps_before + 1)) "GUI $gui_label fps marker" "$PROMPT_TIMEOUT" || return 1
}

# run_inputtest: run inputtest.elf in the kernel shell after injecting a
# 20/10 PS/2 relative move and left-button press through QEMU's monitor. The
# event ring keeps events that arrive before the process starts, so no
# timing sleep is needed; the program polls non-blocking until it has them.
run_inputtest() {
    before=$(prompt_count)
    wait_before=$(log_count '^input: wait$')
    ok_before=$(log_count '^input: ok$')
    printf 'mouse_move 20 10\n' >&3
    printf 'mouse_button 1\n' >&3
    send_keys "run inputtest.elf"
    wait_log_count '^input: wait$' $((wait_before + 1)) "inputtest to block for a second event" "$PROMPT_TIMEOUT" || return 1
    printf 'mouse_move 7 4\n' >&3
    wait_log_count '^input: ok$' $((ok_before + 1)) "inputtest to pass" "$PROMPT_TIMEOUT" || return 1
    wait_prompt $((before + 1)) "run inputtest.elf" || return 1
    printf 'mouse_button 0\n' >&3
}

# --- User-space shell (sh.elf) helpers -------------------------------------
# Inside sh the kernel's `^> ` prompt is gone; sh prints `$ ` instead. Every
# prompt line starts with `$ ` (the typed command follows on the same line),
# except the prompt after `clear`: its line starts with ESC[2J. The serial
# capture strips ESC[?25h, so that sequence can never prefix a prompt.
sh_prompt_count() {
    # A clear builtin emits ESC[2J and the next prompt follows on the same
    # serial line (the console homes the cursor without inserting a newline).
    # Count that prompt too, but do not treat arbitrary control output as one.
    n=$(log_count '^\$ ')
    m=$(log_count "$(printf '^\033\\[2J.*\\$ ')")
    printf '%s\n' "$((n + m))"
}

# wait_sh_prompt WANT LABEL [TIMEOUT]: bounded wait until at least WANT sh
# prompts have been printed.
wait_sh_prompt() {
    want=$1
    label=$2
    limit=${3:-$PROMPT_TIMEOUT}
    deadline=$(( $(date +%s) + limit ))
    while [ "$(sh_prompt_count)" -lt "$want" ]; do
        if ! qemu_alive; then
            echo "test: FAIL - QEMU exited while waiting for sh prompt after '$label'" >&2
            return 1
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            echo "test: FAIL - timed out after ${limit}s waiting for sh prompt after '$label'" >&2
            return 1
        fi
        sleep "$POLL"
    done
}

# sh_start: type `run sh.elf` at the kernel prompt, wait for sh's first `$ `.
sh_start() {
    before=$(sh_prompt_count)
    send_keys "run sh.elf"
    wait_sh_prompt $((before + 1)) "run sh.elf"
}

# sh_cmd LINE [TIMEOUT]: type LINE at the sh prompt, wait for the next `$ `.
sh_cmd() {
    before=$(sh_prompt_count)
    send_keys "$1"
    wait_sh_prompt $((before + 1)) "$1" "${2:-$PROMPT_TIMEOUT}"
}

# sh_cmd_input LINE INPUT [TIMEOUT]: like sh_cmd for a program that reads
# stdin. sh is blocked in `wait` (it consumed only up to LINE's newline), so
# INPUT + Enter is read by the child even if it is typed before the child
# reached its `read`.
sh_cmd_input() {
    before=$(sh_prompt_count)
    send_keys "$1"
    send_keys "$2"
    wait_sh_prompt $((before + 1)) "$1" "${3:-$PROMPT_TIMEOUT}"
}

# sh_cmd_orphan LINE PATTERN [TIMEOUT]: like sh_cmd for a program that leaves
# an orphan behind (spawnt -> sleep.elf), then wait until PATTERN has matched
# one more line (the orphan's `sleep: ok`). Without this the orphan's output
# lands in the middle of the next command line being typed.
sh_cmd_orphan() {
    before_orphan=$(log_count "$2")
    sh_cmd "$1" "${3:-$PROMPT_TIMEOUT}" || return 1
    wait_log_count "$2" $((before_orphan + 1)) "orphan output '$2' after '$1'" "$PROMPT_TIMEOUT"
}

# send_keys_ps2 TEXT: type TEXT and Enter through the emulated PS/2 keyboard.
send_keys_ps2() {
    send_text "$1"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
}

# sh_cmd_input_ps2 LINE INPUT: the PS/2 variant of sh_cmd_input, used where
# the PS/2 path itself is under test (a blocked stdin reader). Both lines are
# typed back to back, exactly like the serial helper: sh has not returned to
# the prompt while the child runs, and the child reads the queued input.
sh_cmd_input_ps2() {
    before=$(sh_prompt_count)
    send_keys_ps2 "$1"
    send_keys_ps2 "$2"
    wait_sh_prompt $((before + 1)) "'$1' input (PS/2)"
}

# sh_edit FILE: type `edit FILE` and wait until the editor has entered raw
# mode and drawn its first frame. The caller types keys (send_text/send_esc
# for PS/2 Esc, serial lines for `:wq`/`:q!`) and then calls sh_edit_finish.
SH_EDIT_PROMPT=0
SH_EDIT_QUIT=0
sh_edit() {
    SH_EDIT_PROMPT=$(sh_prompt_count)
    SH_EDIT_QUIT=$(log_count '^edit: quit$')
    ready_before=$(log_count '^edit: ready ')
    send_keys "edit $1"
    wait_log_count '^edit: ready ' $((ready_before + 1)) "edit $1 ready" "$PROMPT_TIMEOUT" || return 1
}

# sh_edit_finish LABEL [TIMEOUT]: wait for `edit: quit` and the next sh prompt.
sh_edit_finish() {
    wait_log_count '^edit: quit$' $((SH_EDIT_QUIT + 1)) "edit to quit ($1)" "${2:-$PROMPT_TIMEOUT}" || return 1
    wait_sh_prompt $((SH_EDIT_PROMPT + 1)) "edit quit ($1)" "${2:-$PROMPT_TIMEOUT}" || return 1
}

# sh_edit_arrows: ANSI cursor keys in normal and insert modes on a /tmp file
# (warm-up + measured). Normal Right/End/Home/Delete/Down/End/Up/PgDn/PgUp,
# insert Delete/Left/x/End/Home/Right/Delete/y/Down/Up/End, then :wq saves
# exactly "xy\ndef\n" (7 bytes).
sh_edit_arrows() {
    sh_cmd "wr /tmp/eda.txt abc" || return 1
    sh_cmd "wr -a /tmp/eda.txt def" || return 1
    saved_before=$(log_count '^edit: saved 7$')
    sh_edit /tmp/eda.txt || return 1
    send_key right
    send_key end
    send_key home
    send_key delete
    send_key down
    send_key end
    send_key up
    send_key pgdn
    send_key pgup
    send_text "i"
    send_key delete
    send_key left
    send_text "x"
    send_key end
    send_key home
    send_key right
    send_key delete
    send_text "y"
    send_key down
    send_key up
    send_key end
    send_esc
    send_keys ":wq"
    wait_log_count '^edit: saved 7$' $((saved_before + 1)) "edit arrows save marker" "$PROMPT_TIMEOUT" || return 1
    sh_edit_finish "/tmp/eda.txt arrows" || return 1
    sh_cmd "cat /tmp/eda.txt" || return 1
    sh_cmd "rm /tmp/eda.txt" || return 1
}

# sh_edit_bounds: 512 KiB buffer and 4096-byte line boundaries (warm-up +
# measured). HALF.TXT is exactly 512 KiB and opens; HALF1.TXT (512 KiB + 1)
# prints too large; L4095 accepts one inserted byte to become a 4096-byte
# line; L4096 rejects the 4097th byte and saves unchanged.
sh_edit_bounds() {
    half_before=$(log_occ 'HALF.TXT 1/128 524288B normal')
    sh_edit HALF.TXT || return 1
    wait_log_occ 'HALF.TXT 1/128 524288B normal' $((half_before + 1)) "edit HALF.TXT 512 KiB status" "$PROMPT_TIMEOUT" || return 1
    send_keys ":q!"
    sh_edit_finish "HALF.TXT 512 KiB" || return 1

    too_before=$(log_count '^edit: HALF1\.TXT: too large$')
    ex_before=$(log_count '^sh: edit: exited with status 1$')
    sh_cmd "edit HALF1.TXT" || return 1
    wait_log_count '^edit: HALF1\.TXT: too large$' $((too_before + 1)) "edit HALF1.TXT too large" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^sh: edit: exited with status 1$' $((ex_before + 1)) "edit HALF1.TXT exit status" "$PROMPT_TIMEOUT" || return 1

    sh_cmd "cp L4095.TXT /tmp/l4095.txt" || return 1
    saved_before=$(log_count '^edit: saved 4097$')
    sh_edit /tmp/l4095.txt || return 1
    send_text "ix"
    send_esc
    send_keys ":wq"
    wait_log_count '^edit: saved 4097$' $((saved_before + 1)) "edit L4095->4096 save" "$PROMPT_TIMEOUT" || return 1
    sh_edit_finish "/tmp/l4095.txt boundary" || return 1
    sh_cmd "ls /tmp/l4095.txt" || return 1
    sh_cmd "rm /tmp/l4095.txt" || return 1

    sh_cmd "cp L4096.TXT /tmp/l4096.txt" || return 1
    saved_before=$(log_count '^edit: saved 4097$')
    sh_edit /tmp/l4096.txt || return 1
    send_text "ix"
    send_esc
    send_keys ":wq"
    wait_log_count '^edit: saved 4097$' $((saved_before + 1)) "edit L4096 unchanged save" "$PROMPT_TIMEOUT" || return 1
    sh_edit_finish "/tmp/l4096.txt boundary" || return 1
    cmp_before=$(log_count '^sh: cmp: exited with status')
    sh_cmd "cmp /tmp/l4096.txt L4096.TXT" || return 1
    if [ "$(log_count '^sh: cmp: exited with status')" -ne "$cmp_before" ]; then
        echo "test: FAIL - edit accepted an insertion past the 4096-byte line limit" >&2
        return 1
    fi
    sh_cmd "rm /tmp/l4096.txt" || return 1
}

# sh_edit_japanese: UTF-8 editing on a /tmp copy of jp.txt (warm-up and
# measured). Exercises Japanese search, h/l across wide scalars, x and
# Backspace deleting whole scalars, Enter split, UTF-8 insertion, save
# through TMP/rename and a byte-exact cmp against an expected copy.
sh_edit_japanese() {
    sh_cmd "cp jp.txt /tmp/jpe.txt" || return 1
    row1=$(printf '\033[1;1H日本語テスト')
    row1_before=$(log_occ "$row1")
    saved_before=$(log_count '^edit: saved 42$')
    sh_edit /tmp/jpe.txt || return 1
    wait_log_occ "$row1" $((row1_before + 1)) "edit initial Japanese row" "$PROMPT_TIMEOUT" || return 1
    search_before=$(log_occ '/tmp/jpe.txt 2/2 35B normal')
    type_serial "/こんにちは"
    wait_log_occ '/tmp/jpe.txt 2/2 35B normal' $((search_before + 1)) "edit Japanese search -> line 2" "$PROMPT_TIMEOUT" || return 1
    line1_before=$(log_occ '/tmp/jpe.txt 1/2 35B normal')
    type_serial ":1"
    wait_log_occ '/tmp/jpe.txt 1/2 35B normal' $((line1_before + 1)) "edit :1 back to line 1" "$PROMPT_TIMEOUT" || return 1
    type_serial "llhlx"
    printf 'i' >&4
    printf '\343\201\202\343\201\204\343\201\206\010\n\343\201\210\033' >&4
    send_keys ":wq"
    wait_log_count '^edit: saved 42$' $((saved_before + 1)) "edit Japanese save marker" "$PROMPT_TIMEOUT" || return 1
    sh_edit_finish "/tmp/jpe.txt save" || return 1
    sh_cmd "cat /tmp/jpe.txt" || return 1
    sh_cmd "echo 日本あい > /tmp/jpe.exp" || return 1
    sh_cmd "echo えテスト >> /tmp/jpe.exp" || return 1
    sh_cmd "echo こんにちは >> /tmp/jpe.exp" || return 1
    cmp_fail_before=$(log_count '^sh: cmp: exited with status')
    sh_cmd "cmp /tmp/jpe.txt /tmp/jpe.exp" || return 1
    if [ "$(log_count '^sh: cmp: exited with status')" -ne "$cmp_fail_before" ]; then
        return 1
    fi
    sh_cmd "rm /tmp/jpe.txt" || return 1
    sh_cmd "rm /tmp/jpe.exp" || return 1
}

# sh_edit_kanji: raw-mode editor IME on a new /tmp file (warm-up+measured).
# kana on -> nihongo Tab converts to 日本語; Enter commits without newline;
# space is literal; kanji Tab cycles to 感じ; kanji Tab + Backspace cancels
# back to かんじ; :wq saves exact bytes (cmp). Then kana off -> Tab inserts a
# literal tab (cmp against base64 "CQo=").
sh_edit_kanji() {
    sh_cmd "kana on" || return 1
    row1=$(printf '\033[1;1H日本語')
    row1_before=$(log_occ "$row1")
    saved_before=$(log_count '^edit: saved 27$')
    sh_edit /tmp/ime.txt || return 1
    printf 'i' >&4
    send_text "nihongo"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    wait_log_occ "$row1" $((row1_before + 1)) "edit kana conversion row" "$PROMPT_TIMEOUT" || return 1
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey spc\n' >&3
    sleep "$KEY_DELAY"
    send_text "kanji"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey spc\n' >&3
    sleep "$KEY_DELAY"
    send_text "kanji"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey backspace\n' >&3
    sleep "$KEY_DELAY"
    send_esc
    send_keys ":wq"
    wait_log_count '^edit: saved 27$' $((saved_before + 1)) "edit kanji save marker" "$PROMPT_TIMEOUT" || return 1
    sh_edit_finish "/tmp/ime.txt save" || return 1
    sh_cmd "kana off" || return 1
    sh_cmd "cat /tmp/ime.txt" || return 1
    sh_cmd "echo '日本語 感じ かんじ' > /tmp/ime.exp" || return 1
    cmp_fail_before=$(log_count '^sh: cmp: exited with status')
    sh_cmd "cmp /tmp/ime.txt /tmp/ime.exp" || return 1
    if [ "$(log_count '^sh: cmp: exited with status')" -ne "$cmp_fail_before" ]; then
        return 1
    fi
    sh_cmd "rm /tmp/ime.txt" || return 1
    sh_cmd "rm /tmp/ime.exp" || return 1

    # kana off: Tab remains a literal tab (no conversion).
    saved_tab_before=$(log_count '^edit: saved 2$')
    sh_edit /tmp/tab.txt || return 1
    printf 'i' >&4
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    send_esc
    send_keys ":wq"
    wait_log_count '^edit: saved 2$' $((saved_tab_before + 1)) "edit tab save marker" "$PROMPT_TIMEOUT" || return 1
    sh_edit_finish "/tmp/tab.txt save" || return 1
    sh_cmd "echo CQo= > /tmp/tab.b64" || return 1
    sh_cmd "base64 -d /tmp/tab.b64 > /tmp/tab.exp" || return 1
    cmp_fail_before=$(log_count '^sh: cmp: exited with status')
    sh_cmd "cmp /tmp/tab.txt /tmp/tab.exp" || return 1
    if [ "$(log_count '^sh: cmp: exited with status')" -ne "$cmp_fail_before" ]; then
        return 1
    fi
    sh_cmd "rm /tmp/tab.txt" || return 1
    sh_cmd "rm /tmp/tab.b64" || return 1
    sh_cmd "rm /tmp/tab.exp" || return 1
}

# sh_pager FILE: run `pager FILE`, wait for the ready marker. The caller sends
# keys with send_text (PS/2) and then calls sh_pager_finish.
SH_PAGER_PROMPT=0
SH_PAGER_OK=0
sh_pager() {
    SH_PAGER_PROMPT=$(sh_prompt_count)
    SH_PAGER_OK=$(log_count '^pager: ok$')
    ready_before=$(log_count '^pager: ready ')
    send_keys "pager $1"
    wait_log_count '^pager: ready ' $((ready_before + 1)) "pager $1 ready" "$PROMPT_TIMEOUT" || return 1
}

# sh_pager_finish LABEL [TIMEOUT]: wait for `pager: ok` and the next prompt.
sh_pager_finish() {
    wait_log_count '^pager: ok$' $((SH_PAGER_OK + 1)) "pager to finish ($1)" "${2:-$PROMPT_TIMEOUT}" || return 1
    wait_sh_prompt $((SH_PAGER_PROMPT + 1)) "pager quit ($1)" "${2:-$PROMPT_TIMEOUT}" || return 1
}

# sh_pager_bounds: 512 KiB boundary (warm-up + measured). HALF.TXT is exactly
# 512 KiB, shows all 128 lines with no truncated marker, and G reaches the
# last page (80/128 = 128 - 49 + 1). HALF1.TXT (512 KiB + 1) shows the
# truncated marker and status.
sh_pager_bounds() {
    base=$(log_occ 'HALF.TXT 1/128')
    sh_pager HALF.TXT || return 1
    wait_log_occ 'HALF.TXT 1/128' $((base + 1)) "pager HALF.TXT initial status" "$PROMPT_TIMEOUT" || return 1
    gbase=$(log_occ 'HALF.TXT 80/128')
    send_text "G"
    wait_log_occ 'HALF.TXT 80/128' $((gbase + 1)) "pager HALF.TXT G -> 80/128" "$PROMPT_TIMEOUT" || return 1
    send_text "g"
    wait_log_occ 'HALF.TXT 1/128' $((base + 2)) "pager HALF.TXT g -> 1/128" "$PROMPT_TIMEOUT" || return 1
    printf 'q' >&4
    sh_pager_finish "HALF.TXT" || return 1
    tbase=$(log_occ 'pager: truncated 524288/524289')
    sbase=$(log_occ 'HALF1.TXT 1/128 truncated')
    sh_pager HALF1.TXT || return 1
    wait_log_occ 'pager: truncated 524288/524289' $((tbase + 1)) "pager HALF1.TXT truncated marker" "$PROMPT_TIMEOUT" || return 1
    wait_log_occ 'HALF1.TXT 1/128 truncated' $((sbase + 1)) "pager HALF1.TXT truncated status" "$PROMPT_TIMEOUT" || return 1
    printf 'q' >&4
    sh_pager_finish "HALF1.TXT" || return 1
}

# sh_pager_jp: pager jp.txt renders both Japanese lines and quits cleanly.
sh_pager_jp() {
    row1=$(printf '\033[1;1H日本語テスト\033[K')
    row2=$(printf '\033[2;1Hこんにちは\033[K')
    b1=$(log_occ "$row1")
    b2=$(log_occ "$row2")
    sh_pager jp.txt || return 1
    wait_log_occ "$row1" $((b1 + 1)) "pager jp.txt row1" "$PROMPT_TIMEOUT" || return 1
    wait_log_occ "$row2" $((b2 + 1)) "pager jp.txt row2" "$PROMPT_TIMEOUT" || return 1
    printf 'q' >&4
    sh_pager_finish "jp.txt" || return 1
}

# sh_pager_jp_lines: pager jplines.txt (60 lines, first line 200 visual
# columns) checks UTF-8 rendering, visual-column horizontal scroll (wide
# glyph clipped/skipped cleanly at both edges), Japanese search + n + not
# found + G status movement. Run in warm-up + measured.
sh_pager_jp_lines() {
    row_orig=$(printf '\033[1;1Hあいうえお')
    row_scroll=$(printf '\033[1;1H いうえお')
    b_orig=$(log_occ "$row_orig")
    b_scroll=$(log_occ "$row_scroll")
    b_status=$(log_occ 'jplines.txt 1/60')
    sh_pager jplines.txt || return 1
    wait_log_occ 'jplines.txt 1/60' $((b_status + 1)) "pager jplines initial status" "$PROMPT_TIMEOUT" || return 1
    wait_log_occ "$row_orig" $((b_orig + 1)) "pager jplines initial row" "$PROMPT_TIMEOUT" || return 1
    printf 'l' >&4
    wait_log_occ "$row_scroll" $((b_scroll + 1)) "pager jplines scroll right" "$PROMPT_TIMEOUT" || return 1
    printf 'h' >&4
    wait_log_occ "$row_orig" $((b_orig + 2)) "pager jplines scroll back left" "$PROMPT_TIMEOUT" || return 1
    # ANSI Right/Left arrows: same visual-column horizontal scroll.
    send_key right
    wait_log_occ "$row_scroll" $((b_scroll + 2)) "pager jplines arrow right scroll" "$PROMPT_TIMEOUT" || return 1
    send_key left
    wait_log_occ "$row_orig" $((b_orig + 3)) "pager jplines arrow left scroll" "$PROMPT_TIMEOUT" || return 1
    b2=$(log_occ 'jplines.txt 2/60')
    type_serial "/こんにちは"
    wait_log_occ 'jplines.txt 2/60' $((b2 + 1)) "pager jplines Japanese search -> 2/60" "$PROMPT_TIMEOUT" || return 1
    b4=$(log_occ 'jplines.txt 4/60')
    printf 'n' >&4
    wait_log_occ 'jplines.txt 4/60' $((b4 + 1)) "pager jplines n -> 4/60" "$PROMPT_TIMEOUT" || return 1
    bn=$(log_occ 'jplines.txt 4/60 not found')
    printf 'n' >&4
    wait_log_occ 'jplines.txt 4/60 not found' $((bn + 1)) "pager jplines failed n" "$PROMPT_TIMEOUT" || return 1
    bg=$(log_occ 'jplines.txt 12/60')
    printf 'G' >&4
    wait_log_occ 'jplines.txt 12/60' $((bg + 1)) "pager jplines G -> 12/60" "$PROMPT_TIMEOUT" || return 1
    printf 'q' >&4
    sh_pager_finish "jplines.txt" || return 1
}

# sh_pager_jp_stdin: stdin mode with Japanese content (`pager - < jp.txt`).
sh_pager_jp_stdin() {
    row1=$(printf '\033[1;1H日本語テスト\033[K')
    row2=$(printf '\033[2;1Hこんにちは\033[K')
    b1=$(log_occ "$row1")
    b2=$(log_occ "$row2")
    bst=$(log_occ '- 1/2')
    sh_pager "- < jp.txt" || return 1
    wait_log_occ '- 1/2' $((bst + 1)) "pager stdin jp status" "$PROMPT_TIMEOUT" || return 1
    wait_log_occ "$row1" $((b1 + 1)) "pager stdin jp row1" "$PROMPT_TIMEOUT" || return 1
    wait_log_occ "$row2" $((b2 + 1)) "pager stdin jp row2" "$PROMPT_TIMEOUT" || return 1
    printf 'q' >&4
    sh_pager_finish "stdin jp.txt" || return 1
}

# wait_prompt_after_last_done LABEL [TIMEOUT]: the script child prints a `$ `
# for the line that hit EOF just before its done marker; the parent's `$ ` is
# the first prompt after the marker.
wait_prompt_after_last_done() {
    label=$1
    limit=${2:-$SPIN_TIMEOUT}
    deadline=$(( $(date +%s) + limit ))
    while :; do
        n=$(grep -n '^sh: script .* done$' "$LOG" 2>/dev/null | tail -1 | cut -d: -f1)
        if [ -n "$n" ] && awk -v n="$n" 'NR > n && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
            return 0
        fi
        if ! qemu_alive; then
            echo "test: FAIL - QEMU exited while waiting for the prompt after script $label" >&2
            return 1
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            echo "test: FAIL - timed out after ${limit}s waiting for the prompt after script $label" >&2
            return 1
        fi
        sleep "$POLL"
    done
}

# sh_script_start FILE: type `sh FILE` at the parent sh prompt. The caller
# may inject console input while the script runs, then call sh_script_finish.
SH_SCRIPT_DONE0=0
sh_script_start() {
    SH_SCRIPT_DONE0=$(log_count '^sh: script .* done$')
    type_serial "sh $1"
}

# sh_script_finish FILE [TIMEOUT]: wait for the done marker and the parent
# prompt. The child's own prompts are ignored.
sh_script_finish() {
    want=$((SH_SCRIPT_DONE0 + 1))
    wait_log_count '^sh: script .* done$' "$want" "script $1 to finish" "${2:-$SPIN_TIMEOUT}" || return 1
    wait_prompt_after_last_done "$1" "${2:-$SPIN_TIMEOUT}"
}

# sh_script FILE [TIMEOUT]: run a complete guest script and wait for the
# parent sh prompt.
sh_script() {
    sh_script_start "$1"
    sh_script_finish "$1" "${2:-$SPIN_TIMEOUT}"
}

# sh_stdin_script_check: the script reader is on an fd >= 3, so `echo.elf`
# inside a script must read the console. The host waits for the command line,
# types a line, and checks that the script continues afterwards.
sh_stdin_script_check() {
    sh_script_start tests/stdin.sh
    wait_log_count '^stdin-probe$' 1 "the stdin probe script to start" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^\$ echo\.elf$' 1 "echo.elf inside the stdin probe script" "$PROMPT_TIMEOUT" || return 1
    type_serial "zz"
    wait_log_count '^zz$' 1 "echo.elf to echo the console line" "$PROMPT_TIMEOUT" || return 1
    sh_script_finish tests/stdin.sh
}

# sh_ps2_echo_session: typing, echo and Backspace through the PS/2 keyboard.
# `ecx` + Backspace + `ho ps2ok` must execute `echo ps2ok`.
sh_ps2_echo_session() {
    before=$(sh_prompt_count)
    send_text "ecx"
    printf 'sendkey backspace\n' >&3
    sleep "$KEY_DELAY"
    send_text "ho ps2ok"
    printf 'sendkey ret\n' >&3
    wait_sh_prompt $((before + 1)) "PS/2 echo/backspace"
}

# sh_line_edit_session: kernel canonical line editing and per-tty history on
# the interactive shell prompt (measured sh shard). A serial prefix is
# completed with PS/2 arrows/Home/End/Delete, then Up/Down recall history and
# restore the draft.
sh_line_edit_session() {
    sh_cmd "echo hist-first" || return 1
    sh_cmd "echo hist-second" || return 1
    # `echo axyd` -> Home End, Left Left, Delete -> `echo axd`, Left, insert b,
    # Delete -> `echo abd`, Right Left, insert c -> `echo abcd`.
    axyd_b=$(log_occ 'echo axyd')
    abcd_b=$(log_count '^abcd$')
    before=$(sh_prompt_count)
    printf 'echo axyd' >&4
    wait_log_occ 'echo axyd' $((axyd_b + 1)) "partial serial line echo" "$PROMPT_TIMEOUT" || return 1
    send_key home
    send_key end
    send_key left
    send_key left
    send_key delete
    send_key left
    send_text "b"
    send_key delete
    send_key right
    send_key left
    send_text "c"
    send_key ret
    wait_sh_prompt $((before + 1)) "cursor-edited echo abcd" || return 1
    wait_log_count '^abcd$' $((abcd_b + 1)) "cursor-edited output" "$PROMPT_TIMEOUT" || return 1

    # Partial line as draft: Up recalls `echo abcd`, Down restores `echo draft`,
    # then append `-ok` and execute.
    draft_b=$(log_occ 'echo draft')
    draftok_b=$(log_occ 'echo draft-ok')
    printf 'echo draft' >&4
    wait_log_occ 'echo draft' $((draft_b + 1)) "partial draft echo" "$PROMPT_TIMEOUT" || return 1
    send_key up
    send_key down
    wait_log_occ 'echo draft' $((draft_b + 2)) "draft restored by Down" "$PROMPT_TIMEOUT" || return 1
    printf -- '-ok' >&4
    wait_log_occ 'echo draft-ok' $((draftok_b + 1)) "draft completed" "$PROMPT_TIMEOUT" || return 1
    before=$(sh_prompt_count)
    out_b=$(log_count '^draft-ok$')
    send_key ret
    wait_sh_prompt $((before + 1)) "draft-ok command" || return 1
    wait_log_count '^draft-ok$' $((out_b + 1)) "draft-ok output" "$PROMPT_TIMEOUT" || return 1

    # History ring: newest is draft-ok, then abcd, hist-second, hist-first.
    # Up x4 lands on hist-first (older entries may be behind it in the ring),
    # Down x2 lands on `echo abcd`, Enter runs it.
    abcd_out_b=$(log_count '^abcd$')
    before=$(sh_prompt_count)
    send_key up
    send_key up
    send_key up
    send_key up
    send_key down
    send_key down
    send_key ret
    wait_sh_prompt $((before + 1)) "history recall execute" || return 1
    wait_log_count '^abcd$' $((abcd_out_b + 1)) "history recall output" "$PROMPT_TIMEOUT" || return 1
}

# sh_canon_arrows: PS/2 arrows in ttyt canon (measured sh shard). Kana IME
# text edited mid-line with Left, and a kana candidate surviving ignored CSI
# keys before cycling and committing.
sh_canon_arrows() {
    sh_cmd "kana on" || return 1
    sh_tty_canon_start || return 1
    send_text "kanji"
    send_key left
    send_text "x"
    send_key ret
    sh_tty_canon_finish "canon arrow midline" || return 1
    sh_tty_canon_start || return 1
    send_text "kanji"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    send_key right
    send_key left
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    send_key ret
    send_key ret
    sh_tty_canon_finish "canon arrow keeps candidate" || return 1
    sh_cmd "kana off" || return 1
}

# sh_script_exit_session: script EOF exits with the last command status
# (0 when none), explicit exit N wins without a done marker, and success
# scripts print no exited-status line.
sh_script_exit_session() {
    sh_cmd "wr /tmp/sfalse.sh false" || return 1
    sh_cmd "wr /tmp/sexit.sh exit 7" || return 1
    sh_cmd "wr /tmp/scomment.sh '# comment'" || return 1
    sh_cmd "wr /tmp/strue.sh true" || return 1
    done_b=$(log_count '^sh: script /tmp/sfalse\.sh done$')
    ex1_b=$(log_count '^sh: sh: exited with status 1$')
    sh_script /tmp/sfalse.sh || return 1
    wait_log_count '^sh: script /tmp/sfalse\.sh done$' $((done_b + 1)) "false script done" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^sh: sh: exited with status 1$' $((ex1_b + 1)) "false script status 1" "$PROMPT_TIMEOUT" || return 1
    sh_cmd 'echo w1-script-false-$?' || return 1

    before=$(sh_prompt_count)
    ex7_b=$(log_count '^sh: sh: exited with status 7$')
    done_b=$(log_count '^sh: script /tmp/sexit\.sh done$')
    send_keys "sh /tmp/sexit.sh"
    wait_log_count '^sh: sh: exited with status 7$' $((ex7_b + 1)) "explicit exit 7" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((before + 1)) "sh /tmp/sexit.sh" || return 1
    if [ "$(log_count '^sh: script /tmp/sexit\.sh done$')" -ne "$done_b" ]; then
        echo "test: FAIL - explicit exit in a script printed a done marker" >&2
        return 1
    fi
    sh_cmd 'echo w1-script-exit-$?' || return 1

    for name in scomment strue; do
        before=$(sh_prompt_count)
        done_b=$(log_count "^sh: script /tmp/${name}\\.sh done$")
        ex_b=$(log_count '^sh: sh: exited with status ')
        send_keys "sh /tmp/${name}.sh"
        wait_log_count "^sh: script /tmp/${name}\\.sh done$" $((done_b + 1)) "$name script done" "$PROMPT_TIMEOUT" || return 1
        wait_sh_prompt $((before + 1)) "sh /tmp/${name}.sh" || return 1
        if [ "$(log_count '^sh: sh: exited with status ')" -ne "$ex_b" ]; then
            echo "test: FAIL - $name script exited non-zero" >&2
            return 1
        fi
    done
    sh_cmd 'echo w1-script-empty-$?' || return 1
    sh_cmd 'echo w1-script-true-$?' || return 1
    sh_cmd "rm /tmp/sfalse.sh /tmp/sexit.sh /tmp/scomment.sh /tmp/strue.sh" || return 1
}

# sh_case_interactive: measured fs session interactive continuation for
# `case` (>> prompt), plus interactive source/eval.
sh_case_interactive() {
    before=$(sh_prompt_count)
    cont_b=$(log_count '^>> ')
    out_b=$(log_count '^interactive-case$')
    send_keys "case zq in"
    send_keys "z*) echo interactive-case ;;"
    send_keys "esac"
    wait_sh_prompt $((before + 1)) "interactive case continuation" || return 1
    wait_log_count '^interactive-case$' $((out_b + 1)) "interactive case output" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^>> ' $((cont_b + 1)) "interactive case >> prompt" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "wr /tmp/s5b_i.sh 'echo interactive-source'" || return 1
    src_b=$(log_count '^interactive-source$')
    sh_cmd "source /tmp/s5b_i.sh" || return 1
    wait_log_count '^interactive-source$' $((src_b + 1)) "interactive source output" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "rm /tmp/s5b_i.sh" || return 1
    ev_b=$(log_count '^interactive-eval$')
    sh_cmd "eval echo interactive-eval" || return 1
    wait_log_count '^interactive-eval$' $((ev_b + 1)) "interactive eval output" "$PROMPT_TIMEOUT" || return 1
}

# sh_tty_termios PREFIX SUFFIX: run `ttyt termios`, wait until it has enabled
# canonical mode and is blocked in read, then type PREFIX + Backspace +
# SUFFIX + Enter. The kernel must echo live; wait for the program's line and
# `ttyt: termios ok`, then for sh's next prompt.
sh_tty_termios() {
    before=$(sh_prompt_count)
    ready_before=$(log_count '^ttyt: termios ready$')
    ok_before=$(log_count '^ttyt: termios ok$')
    send_keys "ttyt termios"
    wait_log_count '^ttyt: termios ready$' $((ready_before + 1)) "ttyt termios to become ready" "$PROMPT_TIMEOUT" || return 1
    send_text "$1"
    printf 'sendkey backspace\n' >&3
    sleep "$KEY_DELAY"
    send_text "$2"
    printf 'sendkey ret\n' >&3
    wait_log_count '^ttyt: termios ok$' $((ok_before + 1)) "ttyt termios to finish" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((before + 1)) "ttyt termios" || return 1
}

# sh_tty_canon PREFIX SUFFIX: the cooked default already has the kernel line
# editor. Type PREFIX + Backspace + SUFFIX + Enter; the kernel must echo it
# live, the program must report line <PREFIX><SUFFIX>, then sh prompts again.
sh_tty_canon() {
    before=$(sh_prompt_count)
    ready_before=$(log_count '^ttyt: canon ready$')
    ok_before=$(log_count '^ttyt: canon ok$')
    send_keys "ttyt canon"
    wait_log_count '^ttyt: canon ready$' $((ready_before + 1)) "ttyt canon to become ready" "$PROMPT_TIMEOUT" || return 1
    send_text "$1"
    printf 'sendkey backspace\n' >&3
    sleep "$KEY_DELAY"
    send_text "$2"
    printf 'sendkey ret\n' >&3
    wait_log_count '^ttyt: canon ok$' $((ok_before + 1)) "ttyt canon to finish" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((before + 1)) "ttyt canon" || return 1
}

# sh_tty_canon_utf8: canonical UTF-8 erase through the serial path: type
# `a` + あ + 漢, Backspace (wide: deletes 漢 and echoes the 4-byte clean
# sequence), then `b` + Enter. The kernel must return `aあb` and echo the
# erased line without half-glyph residue.
sh_tty_canon_utf8() {
    before=$(sh_prompt_count)
    ready_before=$(log_count '^ttyt: canon ready$')
    ok_before=$(log_count '^ttyt: canon ok$')
    send_keys "ttyt canon"
    wait_log_count '^ttyt: canon ready$' $((ready_before + 1)) "ttyt canon (utf8) ready" "$PROMPT_TIMEOUT" || return 1
    printf 'a\343\201\202\346\274\242\010b\n' >&4
    wait_log_count '^ttyt: canon ok$' $((ok_before + 1)) "ttyt canon (utf8) finish" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((before + 1)) "ttyt canon (utf8)" || return 1
}

# sh_tty_raw: raw mode receives `z`, `<`, ESC and serial Ctrl-C as data (the
# last two are not signals); ECHO=1 makes the fd layer echo them. The program
# prints each byte and `ttyt: raw ok`, then sh prompts again.
sh_tty_raw() {
    before=$(sh_prompt_count)
    ready_before=$(log_count '^ttyt: raw ready$')
    ok_before=$(log_count '^ttyt: raw ok$')
    send_keys "ttyt raw"
    wait_log_count '^ttyt: raw ready$' $((ready_before + 1)) "ttyt raw to become ready" "$PROMPT_TIMEOUT" || return 1
    send_text "z<"
    send_esc
    send_serial_ctrl_c
    wait_log_count '^ttyt: raw ok$' $((ok_before + 1)) "ttyt raw to finish" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((before + 1)) "ttyt raw" || return 1
}

# sh_tty_ctty: a new session has no /dev/tty until TIOCSCTTY, then loses it
# after TIOCNOTTY. No input is typed.
sh_tty_ctty() {
    before=$(sh_prompt_count)
    ready_before=$(log_count '^ttyt: ctty ready$')
    ok_before=$(log_count '^ttyt: ctty ok$')
    send_keys "ttyt ctty"
    wait_log_count '^ttyt: ctty ready$' $((ready_before + 1)) "ttyt ctty to become ready" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^ttyt: ctty ok$' $((ok_before + 1)) "ttyt ctty to finish" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((before + 1)) "ttyt ctty" || return 1
}

# sh_tty_hup: the session leader exits and SIGHUP reaches the foreground
# grandchild's handler; the parent reports ok.
sh_tty_hup() {
    before=$(sh_prompt_count)
    ready_before=$(log_count '^ttyt: hup ready$')
    caught_before=$(log_count '^ttyt: hup caught$')
    ok_before=$(log_count '^ttyt: hup ok$')
    send_keys "ttyt hup"
    wait_log_count '^ttyt: hup ready$' $((ready_before + 1)) "ttyt hup to become ready" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^ttyt: hup caught$' $((caught_before + 1)) "the grandchild to catch SIGHUP" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^ttyt: hup ok$' $((ok_before + 1)) "ttyt hup to finish" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((before + 1)) "ttyt hup" || return 1
}

# sh_tty_rawbytes: `VMIN=4` blocks until four PS/2 bytes arrive, then prints
# `ttyt: rawbytes wxyz` and returns to sh.
sh_tty_rawbytes() {
    before=$(sh_prompt_count)
    ready_before=$(log_count '^ttyt: rawbytes ready$')
    bytes_before=$(log_count '^ttyt: rawbytes wxyz$')
    ok_before=$(log_count '^ttyt: rawbytes ok$')
    send_keys "ttyt rawbytes"
    wait_log_count '^ttyt: rawbytes ready$' $((ready_before + 1)) "ttyt rawbytes to become ready" "$PROMPT_TIMEOUT" || return 1
    send_text "wxyz"
    wait_log_count '^ttyt: rawbytes wxyz$' $((bytes_before + 1)) "ttyt rawbytes to read four bytes" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^ttyt: rawbytes ok$' $((ok_before + 1)) "ttyt rawbytes to finish" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((before + 1)) "ttyt rawbytes" || return 1
}

# sh_tty_canon_start / sh_tty_canon_finish: start `ttyt canon` (a canonical
# line reader with ECHO on) and wait for its ready marker, then wait for its
# ok marker and the next sh prompt after the caller feeds a line.
sh_tty_canon_start() {
    CANON_BEFORE=$(sh_prompt_count)
    CANON_OK_BEFORE=$(log_count '^ttyt: canon ok$')
    ready_before=$(log_count '^ttyt: canon ready$')
    send_keys "ttyt canon"
    wait_log_count '^ttyt: canon ready$' $((ready_before + 1)) "ttyt canon ready" "$PROMPT_TIMEOUT" || return 1
}
sh_tty_canon_finish() {
    wait_log_count '^ttyt: canon ok$' $((CANON_OK_BEFORE + 1)) "ttyt canon ok ($1)" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((CANON_BEFORE + 1)) "ttyt canon ($1)" || return 1
}

# sh_japanese_session: deterministic UTF-8 display/input and kana IME
# coverage. Serial UTF-8 echo/cat/redirection (a /tmp file created and
# removed), the `kana` builtin (status/on/off/usage/pipeline/non-tty), PS/2
# romaji->hiragana lines (combinations, っ, ん, ー, wide Backspace, pending
# prefix Backspace, standalone n + Enter), and ASCII typing after kana off.
# The PS/2 lines are read by `ttyt canon` so ECHO is on and both the echoed
# bytes and the returned line are deterministic serial-log markers. Run in
# both the warm-up and measured sh sessions so ELF/tmpfs/heap state is warm;
# every temporary file is removed.
sh_japanese_session() {
    sh_cmd "kana" || return 1
    sh_cmd "kana bogus" || return 1
    sh_cmd "kana | cat" || return 1
    sh_cmd "echo 日本語テスト" || return 1
    sh_cmd "echo こんにちは" || return 1
    sh_cmd "cat jp.txt" || return 1
    sh_cmd "ls jp.txt" || return 1
    sh_cmd "echo こんにちは > /tmp/jp2.txt" || return 1
    sh_cmd "cat /tmp/jp2.txt" || return 1
    sh_cmd "rm /tmp/jp2.txt" || return 1
    sh_cmd "wr /tmp/knotty.sh kana" || return 1
    # Child script transcript lines start with `$ ` too, so wait for its
    # markers and the parent prompt explicitly instead of prompt counting.
    ntty_before=$(log_count '^sh: kana: not a tty$')
    done_before=$(log_count '^sh: script /tmp/knotty\.sh done$')
    send_keys "sh /tmp/knotty.sh < demo.txt"
    wait_log_count '^sh: kana: not a tty$' $((ntty_before + 1)) "kana non-tty error" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^sh: script /tmp/knotty\.sh done$' $((done_before + 1)) "knotty script done" "$PROMPT_TIMEOUT" || return 1
    wait_prompt_after_last_done "knotty.sh" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "rm /tmp/knotty.sh" || return 1
    # Kana IME on: compose PS/2 romaji lines (each read by ttyt canon).
    sh_cmd "kana on" || return 1
    sh_tty_canon_start || return 1
    send_text "nihongo kanji gakkou shain nn ko-hi"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana romaji line" || return 1
    # かんじ + Backspace deletes じ (wide) + き -> かんき.
    sh_tty_canon_start || return 1
    send_text "kanji"
    printf 'sendkey backspace\n' >&3
    sleep "$KEY_DELAY"
    send_text "ki"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana wide-erase line" || return 1
    # Pending prefix Backspace cancels `k` (no 0x08), then `a` -> あ.
    sh_tty_canon_start || return 1
    send_text "k"
    printf 'sendkey backspace\n' >&3
    sleep "$KEY_DELAY"
    send_text "a"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana pending-erase line" || return 1
    # Standalone n at end of line commits ん on Enter.
    sh_tty_canon_start || return 1
    send_text "hon"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana standalone n line" || return 1
    # Tab kanji conversion in canonical mode (all read by ttyt canon).
    # nihongo + Tab -> 日本語; Enter commits (no submit); x + Enter submits 日本語x.
    sh_tty_canon_start || return 1
    send_text "nihongo"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    send_text "x"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana convert commit" || return 1
    # かんじ Tab Tab -> 感じ (cycle); commit + submit.
    sh_tty_canon_start || return 1
    send_text "kanji"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana convert cycle" || return 1
    # かんじ Tab (漢字) Backspace cancels back to かんじ; Enter submits.
    sh_tty_canon_start || return 1
    send_text "kanji"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey backspace\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana convert backspace cancel" || return 1
    # かんじ Tab (漢字) Esc cancels back to かんじ; Enter submits.
    sh_tty_canon_start || return 1
    send_text "kanji"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    send_esc
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana convert esc cancel" || return 1
    # Longest match with leftover kana: あにほんご -> あ日本語;
    # きょうは -> 今日は.
    sh_tty_canon_start || return 1
    send_text "anihongo"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana convert suffix leftover" || return 1
    sh_tty_canon_start || return 1
    send_text "kyouha"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana convert prefix leftover" || return 1
    # Literal space commits the active candidate and stays a space; two
    # words: 漢字 日本語.
    sh_tty_canon_start || return 1
    send_text "kanji"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey spc\n' >&3
    sleep "$KEY_DELAY"
    send_text "nihongo"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "kana convert literal space" || return 1
    # Actual shell execution after commit + second Enter: echo nihongo Tab.
    before=$(sh_prompt_count)
    kanji_out_before=$(log_count '^日本語$')
    printf 'echo ' >&4
    send_text "nihongo"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    wait_sh_prompt $((before + 1)) "kana converted echo" || return 1
    wait_log_count '^日本語$' $((kanji_out_before + 1)) "kana converted echo output" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "kana off" || return 1
    sh_cmd "kana" || return 1
    sh_cmd "echo ascii-after-kana-off" || return 1
    # Japanese shell vars/loops, UTF-8 filenames on tmpfs + FAT root, and
    # text-tool smoke (cleans up all temporary files/directories).
    sh_script tests/jptools.sh || return 1

    # PS/2 Ctrl+Space toggles the global kana mode silently (no byte/event).
    # Mode is off here. Partial serial line + toggle-on + rest of line: output
    # is exactly `a b` (no stray space/char), and the mode is now on.
    before=$(sh_prompt_count)
    printf 'echo a' >&4
    send_ctrl_space
    printf ' b\n' >&4
    wait_sh_prompt $((before + 1)) "Ctrl+Space partial line" || return 1
    # Serial queries bypass the IME: occurrence 1 is on, 2..5 are off.
    sh_cmd "kana status" || return 1

    # Toggle off at the prompt, then verify PS/2 ascii stays ASCII (ttyt
    # canon) and serial status reports off.
    send_ctrl_space
    sh_tty_canon_start || return 1
    send_text "abc"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "ctrl-space kana off ascii" || return 1
    sh_cmd "kana status" || return 1

    # Actual IME through Ctrl+Space: ttyt canon starts with kana off, then
    # Ctrl+Space enables it; nihongo Enter -> にほんご.
    sh_tty_canon_start || return 1
    send_ctrl_space
    send_text "nihongo"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "ctrl-space kana on" || return 1
    send_ctrl_space
    sh_cmd "kana status" || return 1

    # Ctrl+Space + Tab conversion: nihongo Tab Enter Enter -> 日本語.
    sh_tty_canon_start || return 1
    send_ctrl_space
    send_text "nihongo"
    printf 'sendkey tab\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "ctrl-space tab convert" || return 1
    send_ctrl_space
    sh_cmd "kana status" || return 1

    # Toggle clears a pending romaji prefix: k (pending), Ctrl+Space off, a
    # (ASCII), Ctrl+Space on, a (must be あ, not か from a stale k) -> aあ.
    sh_tty_canon_start || return 1
    send_ctrl_space
    send_text "k"
    send_ctrl_space
    send_text "a"
    send_ctrl_space
    send_text "a"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "ctrl-space clears pending" || return 1
    send_ctrl_space
    sh_cmd "kana status" || return 1

    # F2 is an alternate silent PS/2 kana toggle (hosts usually do not
    # reserve it): partial serial line + F2 + rest -> exact `a b`, no stray
    # byte/event.
    before=$(sh_prompt_count)
    printf 'echo a' >&4
    send_f2
    printf ' b\n' >&4
    wait_sh_prompt $((before + 1)) "F2 partial line" || return 1
    sh_cmd "kana status" || return 1
    # F2 on: PS/2 gakkou -> がっこう.
    sh_tty_canon_start || return 1
    send_text "gakkou"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "f2 kana on" || return 1
    # F2 off: PS/2 ascii stays ascii and status reports off.
    send_f2
    sh_tty_canon_start || return 1
    send_text "xyz"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "f2 kana off ascii" || return 1
    sh_cmd "kana status" || return 1
    # F2 clears a pending romaji prefix: s (pending), F2 off, x (ASCII),
    # F2 on, a -> あ => xあ.
    sh_tty_canon_start || return 1
    send_f2
    send_text "s"
    send_f2
    send_text "x"
    send_f2
    send_text "a"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "f2 clears pending" || return 1
    send_f2

    # Ctrl+Shift+Space also toggles silently (hosts may reserve Ctrl+Space).
    before=$(sh_prompt_count)
    printf 'echo a' >&4
    send_ctrl_shift_space
    printf ' b\n' >&4
    wait_sh_prompt $((before + 1)) "Ctrl+Shift+Space partial line" || return 1
    sh_cmd "kana status" || return 1
    # On: PS/2 shain -> しゃいん.
    sh_tty_canon_start || return 1
    send_text "shain"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "ctrl-shift-space kana on" || return 1
    # Off: Shift release must not stick; PS/2 qwe stays lowercase and status
    # reports off.
    send_ctrl_shift_space
    sh_tty_canon_start || return 1
    send_text "qwe"
    printf 'sendkey ret\n' >&3
    sleep "$KEY_DELAY"
    sh_tty_canon_finish "ctrl-shift-space kana off ascii" || return 1
    sh_cmd "kana status" || return 1

    # Serial romaji IME: Ctrl+Space in the host terminal / QEMU stdio sends
    # NUL on COM1. One NUL toggles the serial IME on silently; serial
    # lowercase romaji then converts like PS/2 (spaces, nn, -, pending n
    # flushed by space/Enter, digits, uppercase and UTF-8 pass through).
    sh_tty_canon_start || return 1
    printf '\000' >&4
    printf 'nihongo kanji gakkou shain nn ko-hi hon 123 ABC 日本語\n' >&4
    sh_tty_canon_finish "serial IME romaji line" || return 1
    # Pending prefix Backspace over serial cancels `k` without an erase
    # byte; a normal DEL then deletes ASCII x; i -> い.
    printf '\000' >&4
    sh_tty_canon_start || return 1
    printf '\000' >&4
    printf 'k\177x\177i\n' >&4
    sh_tty_canon_finish "serial IME pending backspace" || return 1
    # NUL again toggles the serial IME off: serial ASCII is unchanged and the
    # PS/2 kana mode was never touched by the serial toggles.
    printf '\000' >&4
    sh_cmd "echo serial-ime-off" || return 1
    sh_cmd "kana status" || return 1
    # While the serial IME is on, `kana off` typed via PS/2 turns both off
    # (documented): the following serial ASCII command is not converted.
    printf '\000' >&4
    before=$(sh_prompt_count)
    send_text "kana off"
    printf 'sendkey ret\n' >&3
    wait_sh_prompt $((before + 1)) "kana off clears serial IME" || return 1
    sh_cmd "echo serial-off-by-kana" || return 1
}

# sh_exit: type `exit` (status 0), wait for the kernel prompt.
sh_exit() {
    before=$(prompt_count)
    send_keys "exit"
    wait_prompt $((before + 1)) "exit (sh)"
}

# sh_interrupt LINE [PATTERN]: type LINE (a command that never ends by
# itself), wait until PATTERN has matched one more line (its "I am running"
# marker) or, without PATTERN, 1 s so a sleeper is certainly blocked, send
# Ctrl-C, then wait for sh's next `$ `.
sh_interrupt() {
    before=$(sh_prompt_count)
    marker_before=0
    if [ -n "${2:-}" ]; then
        marker_before=$(log_count "$2")
    fi
    send_keys "$1"
    if [ -n "${2:-}" ]; then
        wait_log_count "$2" $((marker_before + 1)) "'$1' to start" "$PROMPT_TIMEOUT" || return 1
    else
        sleep 1
    fi
    send_ctrl_c
    wait_sh_prompt $((before + 1)) "$1 + Ctrl-C"
}

# sh_ctrl_c_session: Ctrl-C and kill coverage inside sh (used by the warm-up
# and the measured session, so the measured one allocates nothing new).
sh_ctrl_c_session() {
    # A failed exec must restore the shell's ignored terminal dispositions:
    # otherwise the `ech` + Ctrl-C check below would kill the shell instead of
    # cancelling the line. kernel.elf exists but is not a user ELF.
    sh_cmd "exec kernel.elf" || return 1
    wait_log_count '^sh: exec: kernel\.elf: not found$' 1 "a failing exec" "$PROMPT_TIMEOUT" || return 1
    # A CPU hog that makes no syscalls, and a sleeper blocked in the kernel.
    sh_interrupt "busy" '^busy: start$' || return 1
    sh_interrupt "sleep 100000" || return 1
    # Ctrl-C at the prompt discards the partial line: `ech` + ^C must not
    # combine with the next command.
    before=$(sh_prompt_count)
    echo_before=$(log_count '^\$ ech$')
    send_text "ech"
    wait_log_count '^\$ ech$' $((echo_before + 1)) "the partial line 'ech'" "$PROMPT_TIMEOUT" || return 1
    send_ctrl_c
    wait_sh_prompt $((before + 1)) "ech + Ctrl-C" || return 1
    sh_cmd "echo ok" || return 1
}

# sh_write_warmup: run the measured write script once and clean up after it,
# so every ELF/path/directory snapshot and the big pipe have grown the kernel
# heap before the measured session's baseline.
sh_write_warmup() {
    sh_script tests/write.sh || return 1
    sh_script tests/wcln.sh || return 1
}

# sh_write_session: the measured write session. Ends with NOTE.TXT (two
# lines), K2.ELF (a copy of the 130+ KB kernel image: more than 128 sectors)
# and no COPY.TXT / SUB / LEAK.TXT; the host-side checks after QEMU exits
# verify exactly that state on the disk image.
sh_write_session() {
    sh_script tests/write.sh
}

# sh_tools_warmup: load the new file tools and exercise head/tail/sort/cp -r/
# mv/rm -r once on /tmp scratch, then clean it all up for the measured run.
sh_tools_warmup() {
    sh_script tests/toolw.sh
    sh_script tests/tools5b.sh || return 1
    sh_script tests/sh5b.sh || return 1
    sh_script tests/sh6.sh || return 1
    sh_script tests/sh6b.sh || return 1
    sh_script tests/sh6c.sh || return 1
    sh_script tests/sh6d.sh || return 1
    sh_script tests/tools6.sh || return 1
    sh_script tests/tools7.sh || return 1
    sh_script tests/awk.sh || return 1
}

# sh_tools_session: the measured tools session. It leaves only CPR (the
# recursive copy host-side mtools verifies and then removes from the image);
# every /tmp scratch tree and the FAT source are cleaned up by the script.
sh_tools_session() {
    sh_script tests/tools.sh || return 1
    sh_script tests/tools5b.sh || return 1
    sh_script tests/sh5b.sh || return 1
    sh_script tests/sh6.sh || return 1
    sh_script tests/sh6b.sh || return 1
    sh_script tests/sh6c.sh || return 1
    sh_script tests/sh6d.sh || return 1
    sh_script tests/tools6.sh || return 1
    sh_script tests/tools7.sh || return 1
    sh_script tests/awk.sh || return 1
}

# sh_edit_warmup: load edit.elf and exercise raw-mode entry, insert, save and
# quit on tmpfs scratch files, then remove them. The measured run then starts
# with the ELF snapshot and the allocator warm; the scratch files never reach
# the FAT image.
sh_edit_warmup() {
    sh_cmd "rm /tmp/neww" || return 1
    sh_cmd "wr /tmp/edw base" || return 1
    sh_edit /tmp/edw || return 1
    send_text "iwarm"
    send_keys ""
    send_esc
    send_keys ":w"
    wait_log_count '^edit: saved 10$' 1 "the :w saved marker" "$PROMPT_TIMEOUT" || return 1
    send_keys ":wq"
    sh_edit_finish "/tmp/edw" || return 1
    sh_cmd "rm /tmp/edw" || return 1
    sh_edit /tmp/neww || return 1
    send_text "iwarm"
    send_esc
    send_keys ":wq"
    sh_edit_finish "/tmp/neww" || return 1
    sh_cmd "rm /tmp/neww" || return 1

    # Warm the FAT temp+rename/editor heap allocations too, in the ROOT
    # directory (the measured editor saves there; a small temp directory would
    # not warm the large root directory snapshots).
    sh_cmd "wr EDITW.TXT base" || return 1
    sh_edit EDITW.TXT || return 1
    send_text "izz"
    send_esc
    send_keys ":wq"
    sh_edit_finish "EDITW.TXT" || return 1
    sh_cmd "rm EDITW.TXT" || return 1
    # UTF-8 editing coverage (warm-up): same session as measured.
    sh_edit_japanese || return 1
    sh_edit_kanji || return 1
    sh_edit_arrows || return 1
    sh_edit_bounds || return 1
}

# sh_edit_session: the measured full-screen editor session on FAT files.
# ed.txt starts as "base\n"; `ihello` + Enter yields "hello\nbase\n" (11
# bytes). new.txt is created with "abc" (3-byte buffer, 4 bytes with the final
# newline). The third run modifies ed.txt in memory, proves `:q` refuses, then
# `:q!` leaves the file untouched.
sh_edit_session() {
    # The measured save counts must not depend on a leftover from an earlier
    # run. `rm` prints an error for a missing file but sh_cmd still returns to
    # the prompt, so this does not fail the script.
    sh_cmd "rm new.txt" || return 1
    sh_cmd "wr ed.txt base" || return 1
    sh_edit ed.txt || return 1
    send_text "ihello"
    send_keys ""
    send_esc
    send_keys ":wq"
    sh_edit_finish "ed.txt save" || return 1
    sh_cmd "cat ed.txt" || return 1

    sh_edit new.txt || return 1
    send_text "iabc"
    send_esc
    send_keys ":wq"
    sh_edit_finish "new.txt save" || return 1
    sh_cmd "cat new.txt" || return 1

    sh_edit ed.txt || return 1
    send_text "x"
    send_keys ":q"
    wait_log_count 'edit: unsaved changes' 1 "the :q refusal" "$PROMPT_TIMEOUT" || return 1
    send_keys ":q!"
    sh_edit_finish "ed.txt q!" || return 1
    sh_cmd "cat ed.txt" || return 1

    # A non-tty stdin and an existing directory are refused before raw mode;
    # neither may silently become an empty buffer.
    sh_cmd "edit ed.txt < demo.txt" || return 1
    sh_cmd "edit efi" || return 1

    # New editor features (measured): `/` + `n` search and not-found, one-level
    # undo of `x`, and `yy`/`p`/`:N`/`dd`. Scratch files live in /tmp and are
    # removed again, so the FAT image and free frames are unaffected.
    sh_cmd "wr /tmp/eds.txt one" || return 1
    sh_cmd "wr -a /tmp/eds.txt two" || return 1
    sh_cmd "wr -a /tmp/eds.txt three" || return 1
    sh_cmd "wr -a /tmp/eds.txt four" || return 1
    sh_edit /tmp/eds.txt || return 1
    type_serial "/o"
    type_serial "n"
    type_serial "n"
    type_serial "n"
    send_keys ":q!"
    sh_edit_finish "/tmp/eds.txt q!" || return 1
    sh_cmd "cat /tmp/eds.txt" || return 1
    sh_cmd "rm /tmp/eds.txt" || return 1

    sh_cmd "wr /tmp/edu.txt alpha" || return 1
    sh_cmd "wr -a /tmp/edu.txt beta" || return 1
    sh_cmd "wr -a /tmp/edu.txt gamma" || return 1
    sh_edit /tmp/edu.txt || return 1
    type_serial "x"
    type_serial "u"
    send_keys ":wq"
    sh_edit_finish "/tmp/edu.txt save" || return 1
    sh_cmd "cat /tmp/edu.txt" || return 1
    sh_cmd "rm /tmp/edu.txt" || return 1

    sh_cmd "wr /tmp/edb.txt one" || return 1
    sh_cmd "wr -a /tmp/edb.txt two" || return 1
    sh_cmd "wr -a /tmp/edb.txt three" || return 1
    sh_edit /tmp/edb.txt || return 1
    type_serial "yy"
    type_serial "p"
    type_serial ":3"
    type_serial "dd"
    send_keys ":wq"
    sh_edit_finish "/tmp/edb.txt save" || return 1
    sh_cmd "cat /tmp/edb.txt" || return 1
    sh_cmd "rm /tmp/edb.txt" || return 1

    # Japanese UTF-8 editing on a /tmp copy (measured).
    sh_edit_japanese || return 1
    sh_edit_kanji || return 1
    sh_edit_arrows || return 1
    sh_edit_bounds || return 1
}

# sh_hello_cursor: a plain child (`hello`) must make the shell's restore_tty
# append ESC[?25h to the authoritative raw serial. serial.log is filtered and
# cannot be used for this count.
sh_hello_cursor() {
    # Do not name these `before`/`after`: sh_cmd also uses `before` (its
    # prompt count) and would clobber the raw-serial baseline.
    raw_before=$(grep -F -o "$ESC_SHOW" "$SERIAL_RAW" 2>/dev/null | wc -l | tr -d ' ')
    sh_cmd "hello" || return 1
    raw_after=$(grep -F -o "$ESC_SHOW" "$SERIAL_RAW" 2>/dev/null | wc -l | tr -d ' ')
    if [ "$raw_after" -le "$raw_before" ]; then
        echo "test: FAIL - the shell did not emit ESC[?25h after a plain child (raw $raw_before -> $raw_after)" >&2
        return 1
    fi
}

# sh_pager_warmup: load pager.elf and exercise the demo page and the truncated
# 3 MiB file before the measured session (the ELF snapshot and buffer pages
# are warm for frame equality).
sh_pager_warmup() {
    sh_pager demo.txt || return 1
    send_text "fbjkgq"
    sh_pager_finish "demo.txt warmup" || return 1
    sh_pager big.bin || return 1
    send_text "q"
    sh_pager_finish "big.bin warmup" || return 1
    # Japanese UTF-8 rendering/search/horizontal-scroll/stdin (warm-up).
    sh_pager_jp || return 1
    sh_pager_jp_lines || return 1
    sh_pager_jp_stdin || return 1
    sh_pager_bounds || return 1
}

# sh_pager_session: the measured pager runs plus the missing-file/directory
# error paths. The pager is read-only, so the FAT image is unchanged.
sh_pager_session() {
    sh_pager demo.txt || return 1
    send_text "fbjkgq"
    sh_pager_finish "demo.txt" || return 1

    # The 3 MiB file is capped at 512 KiB, which contains 2176 lines; page/
    # line moves change the status text (49 text rows). Rendering has no
    # newline per key, so count literal occurrences rather than log lines. The
    # warm-up's initial 1/2176 is the baseline.
    base1=$(log_occ 'big.bin 1/2176')
    sh_pager big.bin || return 1
    wait_log_occ 'big.bin 1/2176' $((base1 + 1)) "big.bin initial status" "$PROMPT_TIMEOUT" || return 1
    send_text "f"
    wait_log_occ 'big.bin 50/2176' 1 "big.bin f -> 50/2176" "$PROMPT_TIMEOUT" || return 1
    send_text " "
    wait_log_occ 'big.bin 99/2176' 1 "big.bin space -> 99/2176" "$PROMPT_TIMEOUT" || return 1
    send_text "b"
    wait_log_occ 'big.bin 50/2176' 2 "big.bin b -> 50/2176 (second)" "$PROMPT_TIMEOUT" || return 1
    send_text "G"
    wait_log_occ 'big.bin 2128/2176' 1 "big.bin G -> 2128/2176" "$PROMPT_TIMEOUT" || return 1
    send_text "g"
    wait_log_occ 'big.bin 1/2176' $((base1 + 2)) "big.bin g -> 1/2176 (second)" "$PROMPT_TIMEOUT" || return 1
    send_text "q"
    sh_pager_finish "big.bin" || return 1

    # `/` search and `n` repeat on the 300-line file (scrolling is observable
    # only when the top line can move; a 3-line page clamps top to 0).
    base2=$(log_occ 'tests/lines.txt 2/300')
    base3=$(log_occ 'tests/lines.txt 3/300')
    sh_pager tests/lines.txt || return 1
    # Keep all keys on one input path (COM1): mixing serial and PS/2 keys can
    # reorder bytes inside the pager's search line.
    type_serial "/line"
    type_serial "n"
    wait_log_occ 'tests/lines.txt 2/300' $((base2 + 1)) "pager / + n -> 2/300" "$PROMPT_TIMEOUT" || return 1
    type_serial "n"
    wait_log_occ 'tests/lines.txt 3/300' $((base3 + 1)) "pager n -> 3/300" "$PROMPT_TIMEOUT" || return 1
    type_serial "/zzz"
    wait_log_occ 'tests/lines.txt 3/300 not found' 1 "pager failed search -> not found" "$PROMPT_TIMEOUT" || return 1
    # ANSI arrows/Home/End/PgUp/PgDn/Delete through the PS/2 path. End moves
    # to the last page (300 - 49 + 1 = 252), Home/Up/Down/PgDn/PgUp move the
    # top line, Delete is ignored, and a lone Esc quits.
    end_b=$(log_occ 'tests/lines.txt 252/300')
    send_key end
    wait_log_occ 'tests/lines.txt 252/300' $((end_b + 1)) "pager End -> 252/300" "$PROMPT_TIMEOUT" || return 1
    home_b=$(log_occ 'tests/lines.txt 1/300')
    send_key home
    wait_log_occ 'tests/lines.txt 1/300' $((home_b + 1)) "pager Home -> 1/300" "$PROMPT_TIMEOUT" || return 1
    down_b=$(log_occ 'tests/lines.txt 2/300')
    send_key down
    wait_log_occ 'tests/lines.txt 2/300' $((down_b + 1)) "pager Down -> 2/300" "$PROMPT_TIMEOUT" || return 1
    up_b=$(log_occ 'tests/lines.txt 1/300')
    send_key up
    wait_log_occ 'tests/lines.txt 1/300' $((up_b + 1)) "pager Up -> 1/300" "$PROMPT_TIMEOUT" || return 1
    pgdn_b=$(log_occ 'tests/lines.txt 50/300')
    send_key pgdn
    wait_log_occ 'tests/lines.txt 50/300' $((pgdn_b + 1)) "pager PgDn -> 50/300" "$PROMPT_TIMEOUT" || return 1
    pgup_b=$(log_occ 'tests/lines.txt 1/300')
    send_key pgup
    wait_log_occ 'tests/lines.txt 1/300' $((pgup_b + 1)) "pager PgUp -> 1/300" "$PROMPT_TIMEOUT" || return 1
    send_key delete
    down_b=$(log_occ 'tests/lines.txt 2/300')
    send_key down
    wait_log_occ 'tests/lines.txt 2/300' $((down_b + 1)) "pager Down after Delete -> 2/300" "$PROMPT_TIMEOUT" || return 1
    send_key esc
    sh_pager_finish "lines.txt arrows" || return 1

    # stdin mode (`-`): content from fd 0, keys from /dev/tty, same search.
    base_m1=$(log_occ '- 1/300')
    sh_pager "- < tests/lines.txt" || return 1
    wait_log_occ '- 1/300' $((base_m1 + 1)) "pager stdin status" "$PROMPT_TIMEOUT" || return 1
    base_m50=$(log_occ '- 50/300')
    type_serial "/line 50"
    wait_log_occ '- 50/300' $((base_m50 + 1)) "pager stdin search -> 50/300" "$PROMPT_TIMEOUT" || return 1
    printf 'q' >&4
    sh_pager_finish "stdin lines.txt" || return 1

    # stdin mode truncates a 3 MiB stream at 512 KiB and still counts the size.
    sh_pager "- < big.bin" || return 1
    send_text "q"
    sh_pager_finish "stdin big.bin" || return 1

    # Japanese UTF-8 rendering/search/horizontal-scroll/stdin (measured).
    sh_pager_jp || return 1
    sh_pager_jp_lines || return 1
    sh_pager_jp_stdin || return 1

    sh_cmd "pager nosuch" || return 1
    sh_cmd "pager efi" || return 1
    sh_cmd "pager demo.txt < demo.txt" || return 1
    sh_hello_cursor || return 1
    sh_pager_bounds || return 1
}

# sh_vfs_session: `vfst` (devfs/tmpfs/procfs/exec from /tmp) and the short
# mount transcript; run in both the warm-up and the measured fs session.
sh_vfs_session() {
    sh_script tests/vfs.sh
}

# sh_cwd_session [cleanup]: current directory, relative paths and `exec` from
# the user shell. `d1` and `d1/f.txt` are created; with `cleanup` (the
# warm-up) a guest script removes them again, without it (the measured
# session) they stay for the host-side checks.
sh_cwd_session() {
    sh_script tests/cwd.sh || return 1
    if [ "${1:-}" = cleanup ]; then
        sh_script tests/dcln.sh || return 1
    else
        sh_cmd "clear" || return 1
        sh_cmd "help" || return 1
    fi
}

# sh_sig_session: `sigt` (handlers, masks, kill, sigreturn validation, ...)
# and `sigt int` (a handler for SIGINT survives Ctrl-C: it prints
# `sigt: caught SIGINT` and exits normally).
sh_sig_session() {
    sh_cmd "sigt" "$SPIN_TIMEOUT" || return 1
    sh_interrupt "sigt int" '^sigt: waiting$' || return 1
}

wait_host_tcp_ready() {
    tcp_host_file=$1
    tries=0
    while ! grep -q '^host: tcp listening$' "$tcp_host_file" 2>/dev/null; do
        tries=$((tries + 1))
        if [ "$tries" -gt 100 ]; then
            echo "test: FAIL - host TCP listener did not start: $(cat "$tcp_host_file" 2>/dev/null)" >&2
            return 1
        fi
        sleep "$POLL"
    done
}

# wait_host_line FILE PATTERN LABEL: bounded wait for a host helper's ready
# marker in its captured output.
wait_host_line() {
    host_file=$1
    host_pat=$2
    host_label=$3
    tries=0
    while ! grep -q "$host_pat" "$host_file" 2>/dev/null; do
        tries=$((tries + 1))
        if [ "$tries" -gt 100 ]; then
            echo "test: FAIL - host $host_label did not start: $(cat "$host_file" 2>/dev/null)" >&2
            return 1
        fi
        sleep "$POLL"
    done
}

# sh_dmesg_session: run dmesg to a tmpfs file (so its boot-log copy is not
# written to serial.log and counted as duplicate boot/ready/fault lines), then
# check the file contains the expected kernel/init diagnostics and clean up.
sh_dmesg_session() {
    sh_cmd "dmesg > /tmp/dmesg.out" || return 1
    sh_cmd "grep -F '[os] kernel' /tmp/dmesg.out > /dev/null" || return 1
    sh_cmd 'echo dmesg-kernel-$?' || return 1
    sh_cmd "grep -F '[os] init: starting sh.elf' /tmp/dmesg.out > /dev/null" || return 1
    sh_cmd 'echo dmesg-init-$?' || return 1
    sh_cmd "rm /tmp/dmesg.out" || return 1
}

# sh_net_session: `nett` (UDP sockets, loopback delivery; needs no NIC) and
# `netd wait_any` (socket readiness/timeout). With a NIC: `netd dhcp` performs
# a real DHCP exchange and configures the kernel; a host fake DNS responder
# answers `netd dns` (NET_DHCP_OK/NET_DNS_OK); `udpecho 7 3 &` serves three
# datagrams the host sends to the forwarded port (NET_ECHO_OK); a host listener
# receives what `udpsend` sends to 10.0.2.2 (NET_RECV_OK). P13 TCP then runs
# `tcpt checks` (stream limit/refused), an outbound host echo/HTTP exchange and
# a host-to-guest listener echo via QEMU hostfwd to port 7. P13.1 curl then
# runs against a host fake DNS responder (fake.test -> 10.0.2.2) and
# scripts/http_host.py (23 requests per session, including redirects, the
# 32 KiB /big body, chunked, HEAD, 404, and PUT/POST /upload). It also checks
# the persistent FAT /NET.CFG, `netd load`, and /NET.CFG DNS fallback. Host
# side is scripts/udp_host.py, scripts/tcp_host.py and scripts/http_host.py.
sh_net_session() {
    sh_cmd "nett" "$SPIN_TIMEOUT" || return 1
    sh_cmd "netd wait_any" "$SPIN_TIMEOUT" || return 1
    sh_cmd "netd mac" || return 1
    # Local loopback works with no NIC (NET=0) and with a NIC: TCP to
    # 127.0.0.1 and our own IP, plus ICMP echo to both local destinations.
    sh_cmd "tcpt loopback 7001" "$SPIN_TIMEOUT" || return 1
    NET_TCP_LOOPBACK_OK=1
    sh_cmd "ping -c 2 -W 500 127.0.0.1" || return 1
    sh_cmd "ping -c 2 -W 500 10.0.2.15" || return 1
    NET_PING_LOOPBACK_OK=1
    if [ "$NET" != 1 ]; then
        return 0
    fi
    sh_cmd "netd dhcp" "$SPIN_TIMEOUT" || return 1
    NET_DHCP_OK=1
    sh_cmd "ping -c 2 -W 1000 10.0.2.2" "$SPIN_TIMEOUT" || return 1
    rm -f build/dns.out
    python3 scripts/udp_host.py dns "$NET_P3" example.test 10.0.2.99 60 >build/dns.out 2>&1 &
    listener=$!
    tries=0
    while ! grep -q '^host: dns listening$' build/dns.out 2>/dev/null; do
        tries=$((tries + 1))
        if [ "$tries" -gt 100 ]; then
            echo "test: FAIL - host DNS responder did not start" >&2
            return 1
        fi
        sleep "$POLL"
    done
    sh_cmd "netd dns 10.0.2.2 $NET_P3 example.test" "$SPIN_TIMEOUT" || return 1
    if ! wait "$listener"; then
        echo "test: FAIL - host DNS responder: $(cat build/dns.out)" >&2
        return 1
    fi
    listener=
    NET_DNS_OK=1
    listen_before=$(log_count 'udpecho: listening on 7$')
    served_before=$(log_count 'udpecho: 1400 bytes from')
    sh_cmd "udpecho 7 3 &" || return 1
    wait_log_count 'udpecho: listening on 7$' $((listen_before + 1)) "udpecho to listen" "$PROMPT_TIMEOUT" || return 1
    if ! python3 scripts/udp_host.py echo "$NET_P1" 3 >build/udp_echo.out 2>&1; then
        echo "test: FAIL - host udp echo: $(cat build/udp_echo.out)" >&2
        return 1
    fi
    NET_ECHO_OK=1
    wait_log_count 'udpecho: 1400 bytes from' $((served_before + 1)) "the third echoed datagram" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "echo echoed" || return 1
    rm -f build/udp_recv.out
    python3 scripts/udp_host.py listen "$NET_P2" hello-basalt 60 >build/udp_recv.out 2>&1 &
    listener=$!
    tries=0
    while ! grep -q '^host: listening$' build/udp_recv.out 2>/dev/null; do
        tries=$((tries + 1))
        if [ "$tries" -gt 100 ]; then
            echo "test: FAIL - host udp listener did not start" >&2
            return 1
        fi
        sleep "$POLL"
    done
    sh_cmd "udpsend 10.0.2.2 $NET_P2 hello-basalt" || return 1
    if ! wait "$listener"; then
        echo "test: FAIL - host udp recv: $(cat build/udp_recv.out)" >&2
        return 1
    fi
    listener=
    NET_RECV_OK=1
    # P13 TCP (the interface is configured and the NIC is up).
    sh_cmd "tcpt checks $NET_TCP_CLOSED" "$SPIN_TIMEOUT" || return 1
    NET_TCP_CHECKS_OK=1
    rm -f build/tcp_echo.out
    python3 scripts/tcp_host.py echo "$NET_TCP_ECHO" 30 >build/tcp_echo.out 2>&1 &
    listener=$!
    wait_host_tcp_ready build/tcp_echo.out || return 1
    sh_cmd "tcpt outbound 10.0.2.2 $NET_TCP_ECHO" "$SPIN_TIMEOUT" || return 1
    if ! wait "$listener"; then
        echo "test: FAIL - host tcp echo: $(cat build/tcp_echo.out)" >&2
        return 1
    fi
    listener=
    if ! grep -q '^host: tcp ok$' build/tcp_echo.out; then
        echo "test: FAIL - host tcp echo did not print ok" >&2
        return 1
    fi
    NET_TCP_ECHO_OK=1
    rm -f build/tcp_http.out
    python3 scripts/tcp_host.py http "$NET_TCP_HTTP" 30 >build/tcp_http.out 2>&1 &
    listener=$!
    wait_host_tcp_ready build/tcp_http.out || return 1
    sh_cmd "tcpt http 10.0.2.2 $NET_TCP_HTTP" "$SPIN_TIMEOUT" || return 1
    if ! wait "$listener"; then
        echo "test: FAIL - host tcp http: $(cat build/tcp_http.out)" >&2
        return 1
    fi
    listener=
    if ! grep -q '^host: tcp ok$' build/tcp_http.out; then
        echo "test: FAIL - host tcp http did not print ok" >&2
        return 1
    fi
    NET_TCP_HTTP_OK=1
    # Closing with pending TX data while the peer sends FIN first must still
    # complete the close (CLOSING sends our FIN after the data ACK) and free
    # every slot. The host sends FIN before reading/ACKing the guest's byte.
    rm -f build/tcp_close.out
    python3 scripts/tcp_host.py close-race "$NET_TCP_HTTP" 12 30 >build/tcp_close.out 2>&1 &
    listener=$!
    wait_host_tcp_ready build/tcp_close.out || return 1
    sh_cmd "tcpt closeburst 10.0.2.2 $NET_TCP_HTTP 12" "$SPIN_TIMEOUT" || return 1
    if ! wait "$listener"; then
        echo "test: FAIL - host tcp close-race: $(cat build/tcp_close.out)" >&2
        return 1
    fi
    listener=
    if ! grep -q '^host: tcp ok$' build/tcp_close.out || grep -q '^host: FAIL' build/tcp_close.out; then
        echo "test: FAIL - host tcp close-race did not print ok" >&2
        return 1
    fi
    NET_TCP_CLOSE_OK=1
    listen_before=$(log_count 'tcp: listen$')
    # A background job's first output can share the line with the shell's
    # unterminated `$ ` prompt (as `tcp: listen$` already allows).
    accept_before=$(log_count 'tcp: accept$')
    echo_before=$(log_count '^tcp: echo$')
    eof_before=$(log_count '^tcp: eof$')
    close_before=$(log_count '^tcp: close$')
    done_before=$(log_count '^\[[0-9][0-9]*\] done (status 0)$')
    sh_cmd "tcpt listen 7 &" || return 1
    wait_log_count 'tcp: listen$' $((listen_before + 1)) "tcpt listen" "$PROMPT_TIMEOUT" || return 1
    if ! python3 scripts/tcp_host.py connect-echo "$NET_TCP_FWD" hello-guest 8 >build/tcp_connect.out 2>&1; then
        echo "test: FAIL - host tcp connect-echo: $(cat build/tcp_connect.out)" >&2
        return 1
    fi
    wait_log_count 'tcp: accept$' $((accept_before + 1)) "tcpt accept" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^tcp: echo$' $((echo_before + 1)) "tcpt echo" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^tcp: eof$' $((eof_before + 1)) "tcpt eof" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^tcp: close$' $((close_before + 1)) "tcpt close" "$PROMPT_TIMEOUT" || return 1
    if ! grep -q '^host: tcp ok$' build/tcp_connect.out; then
        echo "test: FAIL - host tcp connect-echo did not print ok" >&2
        return 1
    fi
    NET_TCP_CONNECT_OK=1
    sh_cmd "echo tcp-listen-done" || return 1
    wait_log_count '^\[[0-9][0-9]*\] done (status 0)$' $((done_before + 1)) "tcpt listen job done" "$PROMPT_TIMEOUT" || return 1
    # P13.1/P13.3 curl HTTP/1.1 + HTTPS (TLS 1.3) client: a host fake DNS
    # responder answers fake.test with 10.0.2.2 (3 HTTP queries + 1 HTTPS SNI
    # query), http_host.py serves 23 HTTP requests and https_host.py serves
    # 12 HTTPS requests (including the HTTP -> HTTPS redirect).
    rm -f build/http.out build/https.out build/curl_dns.out build/https_*.out
    python3 scripts/udp_host.py dns "$NET_P3" fake.test 10.0.2.2 60 10.0.2.2 4 >build/curl_dns.out 2>&1 &
    host_dns_pid=$!
    wait_host_line build/curl_dns.out '^host: dns listening$' "curl DNS responder" || return 1
    python3 scripts/http_host.py serve "$NET_HTTP" 23 90 10.0.2.2 "$D/http_upload.bin" "$NET_HTTPS" >build/http.out 2>&1 &
    host_http_pid=$!
    wait_host_line build/http.out '^host: http listening$' "HTTP server" || return 1
    python3 scripts/https_host.py serve "$NET_HTTPS" 12 90 10.0.2.2 "$D/https_upload.bin" scripts/t/tls/rsa_leaf.pem scripts/t/tls/rsa_leaf.key tls13 0 >build/https.out 2>&1 &
    host_https_pid=$!
    wait_host_line build/https.out '^host: https listening$' "HTTPS server" || return 1
    sh_cmd "cat /tmp/net.cfg" || return 1
    sh_cmd "cat /NET.CFG" || return 1
    sh_cmd "netd load" || return 1
    sh_cmd "curl http://10.0.2.2:$NET_HTTP/hello" || return 1
    sh_cmd "curl -i http://10.0.2.2:$NET_HTTP/hello" || return 1
    sh_cmd "curl -I http://10.0.2.2:$NET_HTTP/hello" || return 1
    sh_cmd "curl -o /tmp/h.bin http://10.0.2.2:$NET_HTTP/big" 60 || return 1
    sh_cmd "wc /tmp/h.bin" || return 1
    sh_cmd "rm /tmp/h.bin" || return 1
    sh_cmd "curl http://10.0.2.2:$NET_HTTP/chunked" || return 1
    sh_cmd "curl -L http://10.0.2.2:$NET_HTTP/redirect" || return 1
    sh_cmd "curl -L http://10.0.2.2:$NET_HTTP/redir-abs" || return 1
    sh_cmd "curl -L http://10.0.2.2:$NET_HTTP/redir-loop" || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM -L http://10.0.2.2:$NET_HTTP/redir-https" || return 1
    sh_cmd "curl -s --cacert /NP.PEM https://10.0.2.2:$NET_HTTPS/hello" || return 1
    sh_cmd "curl -n 10.0.2.2:$NET_P3 http://fake.test:$NET_HTTP/hello" || return 1
    sh_cmd "wr /tmp/net.cfg dns 10.0.2.2 $NET_P3" || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM https://fake.test:$NET_HTTPS/hello" || return 1
    sh_cmd "curl http://fake.test:$NET_HTTP/hello" || return 1
    # Persistent /NET.CFG DNS fallback: write the full config with the host
    # fake DNS, delete /tmp/net.cfg, and resolve fake.test through /NET.CFG.
    sh_cmd "wr /NET.CFG ip 10.0.2.15" || return 1
    sh_cmd "wr -a /NET.CFG gw 10.0.2.2" || return 1
    sh_cmd "wr -a /NET.CFG mask 255.255.255.0" || return 1
    sh_cmd "wr -a /NET.CFG dns 10.0.2.2 $NET_P3" || return 1
    sh_cmd "rm /tmp/net.cfg" || return 1
    sh_cmd "curl http://fake.test:$NET_HTTP/hello" || return 1
    # HTTP upload transfer: PUT file (13 bytes) and POST data (10 bytes).
    sh_cmd "wr /tmp/up.txt hello-upload" || return 1
    sh_cmd "curl -T /tmp/up.txt http://10.0.2.2:$NET_HTTP/upload" || return 1
    sh_cmd "curl -d hello-post http://10.0.2.2:$NET_HTTP/upload" || return 1
    sh_cmd "rm /tmp/up.txt" || return 1
    # HTTPS (TLS 1.3) success paths: headers/HEAD, streaming 32 KiB body,
    # chunked, redirects, and PUT/POST uploads all through TLS records.
    sh_cmd "curl --cacert /TLS_CA.PEM -i https://10.0.2.2:$NET_HTTPS/hello" || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM -I https://10.0.2.2:$NET_HTTPS/hello" || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM -o /tmp/hs.bin https://10.0.2.2:$NET_HTTPS/big" 60 || return 1
    sh_cmd "wc /tmp/hs.bin" || return 1
    sh_cmd "rm /tmp/hs.bin" || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/chunked" || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM -L https://10.0.2.2:$NET_HTTPS/redirect" || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM -L https://10.0.2.2:$NET_HTTPS/redir-abs" || return 1
    sh_cmd "wr /tmp/up.txt hello-upload" || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM -T /tmp/up.txt https://10.0.2.2:$NET_HTTPS/upload" || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM -d hello-post https://10.0.2.2:$NET_HTTPS/upload" || return 1
    sh_cmd "rm /tmp/up.txt" || return 1
    # Invalid /NET.CFG must fail without reconfiguring; then restore the
    # persistent DHCP-equivalent config for the next session.
    sh_cmd "wr /NET.CFG ip 10.0.2.15 gw 10.0.2.2" || return 1
    sh_cmd "netd load" || return 1
    sh_cmd "wr /NET.CFG ip 10.0.2.15" || return 1
    sh_cmd "wr -a /NET.CFG gw 10.0.2.2" || return 1
    sh_cmd "wr -a /NET.CFG mask 255.255.255.0" || return 1
    sh_cmd "wr -a /NET.CFG dns 10.0.2.3" || return 1
    sh_cmd "curl -o /tmp/nf.txt http://10.0.2.2:$NET_HTTP/notfound" || return 1
    sh_cmd "cat /tmp/nf.txt" || return 1
    sh_cmd "rm /tmp/nf.txt" || return 1
    # curl -o is atomic: temp + close/sync/rename/sync, old target preserved
    # and the temp removed on connect failure.
    sh_cmd "wr /tmp/curlf.txt old" || return 1
    sh_cmd "curl -o /tmp/curlf.txt http://10.0.2.2:$NET_HTTP/hello" || return 1
    sh_cmd "cat /tmp/curlf.txt" || return 1
    sh_cmd "ls /tmp/curlf.txt.tmp" || return 1
    sh_cmd "curl -o /tmp/curlf.txt http://10.0.2.2:$NET_TCP_CLOSED/" || return 1
    sh_cmd "cat /tmp/curlf.txt" || return 1
    sh_cmd "ls /tmp/curlf.txt.tmp" || return 1
    sh_cmd "rm /tmp/curlf.txt" || return 1
    sh_cmd "curl http://10.0.2.2:$NET_TCP_CLOSED/" || return 1
    sh_cmd "curl ftp://example.test/" || return 1
    sh_cmd "curl" || return 1
    if ! wait "$host_dns_pid"; then
        echo "test: FAIL - host curl DNS responder: $(cat build/curl_dns.out 2>/dev/null)" >&2
        return 1
    fi
    host_dns_pid=
    if ! wait "$host_http_pid"; then
        echo "test: FAIL - host HTTP server: $(cat build/http.out 2>/dev/null)" >&2
        return 1
    fi
    host_http_pid=
    if ! wait "$host_https_pid"; then
        echo "test: FAIL - host HTTPS server: $(cat build/https.out 2>/dev/null)" >&2
        return 1
    fi
    host_https_pid=
    if grep -q '^host: FAIL' build/http.out build/https.out build/curl_dns.out 2>/dev/null; then
        echo "test: FAIL - host curl DNS/HTTP/HTTPS helper reported FAIL" >&2
        return 1
    fi
    if ! grep -q '^host: http ok$' build/http.out \
        || ! grep -q '^host: https ok$' build/https.out \
        || ! grep -q '^host: dns ok$' build/curl_dns.out; then
        echo "test: FAIL - host curl DNS/HTTP/HTTPS helper did not print ok" >&2
        return 1
    fi
    # HTTPS verification failure paths: each server expects one TLS handshake
    # error from the client's alert and then exits cleanly.
    https_fail_server() {
        hf_mode=$1
        hf_out=$2
        hf_cert=$3
        hf_key=$4
        rm -f "$hf_out"
        python3 scripts/https_host.py serve "$NET_HTTPS" 0 30 10.0.2.2 "$D/https_upload.bin" \
            "scripts/t/tls/$hf_cert" "scripts/t/tls/$hf_key" "$hf_mode" 1 >"$hf_out" 2>&1 &
        host_https_pid=$!
        wait_host_line "$hf_out" '^host: https listening$' "HTTPS failure server" || return 1
    }
    https_fail_wait() {
        hf_out=$1
        if ! wait "$host_https_pid"; then
            echo "test: FAIL - host HTTPS failure server: $(cat "$hf_out" 2>/dev/null)" >&2
            return 1
        fi
        host_https_pid=
        if ! grep -q '^host: https ok$' "$hf_out" || grep -q '^host: FAIL' "$hf_out"; then
            echo "test: FAIL - host HTTPS failure server did not finish cleanly" >&2
            return 1
        fi
    }
    https_fail_server tls13 build/https_self.out self_leaf.pem self_leaf.key || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/hello" || return 1
    https_fail_wait build/https_self.out || return 1
    sh_cmd "echo https-self-done" || return 1
    https_fail_server tls13 build/https_wrong.out wrong_leaf.pem wrong_leaf.key || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/hello" || return 1
    https_fail_wait build/https_wrong.out || return 1
    sh_cmd "echo https-wrong-done" || return 1
    https_fail_server tls13 build/https_expired.out expired_leaf.pem expired_leaf.key || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/hello" || return 1
    https_fail_wait build/https_expired.out || return 1
    sh_cmd "echo https-expired-done" || return 1
    https_fail_server tls12 build/https_tls12.out rsa_leaf.pem rsa_leaf.key || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/hello" || return 1
    https_fail_wait build/https_tls12.out || return 1
    sh_cmd "echo https-tls12-done" || return 1
    # ECDSA P-256 leaf (RSA-signed chain, ECDSA CertificateVerify).
    rm -f build/https_ec.out
    python3 scripts/https_host.py serve "$NET_HTTPS" 1 30 10.0.2.2 "$D/https_upload.bin" \
        scripts/t/tls/ec_leaf.pem scripts/t/tls/ec_leaf.key tls13 0 >build/https_ec.out 2>&1 &
    host_https_pid=$!
    wait_host_line build/https_ec.out '^host: https listening$' "HTTPS ECDSA server" || return 1
    sh_cmd "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/hello" || return 1
    if ! wait "$host_https_pid"; then
        echo "test: FAIL - host HTTPS ECDSA server: $(cat build/https_ec.out 2>/dev/null)" >&2
        return 1
    fi
    host_https_pid=
    if ! grep -q '^host: https ok$' build/https_ec.out || grep -q '^host: FAIL' build/https_ec.out; then
        echo "test: FAIL - host HTTPS ECDSA server did not finish cleanly" >&2
        return 1
    fi
    # P-384 CA + leaf chain with ECDSA P-384/SHA-384 CertificateVerify.
    rm -f build/https_p384.out
    python3 scripts/https_host.py serve "$NET_HTTPS" 1 60 10.0.2.2 "$D/https_upload.bin" \
        scripts/t/tls/p384_leaf.pem scripts/t/tls/p384_leaf.key tls13 0 >build/https_p384.out 2>&1 &
    host_https_pid=$!
    wait_host_line build/https_p384.out '^host: https listening$' "HTTPS P384 server" || return 1
    sh_cmd "curl --cacert /TLSP384.PEM https://10.0.2.2:$NET_HTTPS/hello" || return 1
    if ! wait "$host_https_pid"; then
        echo "test: FAIL - host HTTPS P384 server: $(cat build/https_p384.out 2>/dev/null)" >&2
        return 1
    fi
    host_https_pid=
    if ! grep -q '^host: https ok$' build/https_p384.out || grep -q '^host: FAIL' build/https_p384.out; then
        echo "test: FAIL - host HTTPS P384 server did not finish cleanly" >&2
        return 1
    fi
    NET_CURL_OK=1
    # NTP: literal IPv4 and hostname (DNS via /tmp/net.cfg). The host
    # responder serves two requests with the fixed epoch 2030-01-01 UTC.
    rm -f build/ntp.out build/ntp_dns.out
    python3 scripts/udp_host.py dns "$NET_P3" fake.test 10.0.2.2 60 10.0.2.2 1 >build/ntp_dns.out 2>&1 &
    host_ntp_dns_pid=$!
    wait_host_line build/ntp_dns.out '^host: dns listening$' "NTP DNS responder" || return 1
    python3 scripts/udp_host.py ntp "$NET_P4" 60 1893456000 2 >build/ntp.out 2>&1 &
    host_ntp_pid=$!
    wait_host_line build/ntp.out '^host: ntp listening$' "NTP responder" || return 1
    sh_cmd "ntp 10.0.2.2:$NET_P4" "$SPIN_TIMEOUT" || return 1
    sh_cmd "date" || return 1
    sh_cmd "wr /tmp/net.cfg dns 10.0.2.2 $NET_P3" || return 1
    sh_cmd "ntp fake.test:$NET_P4" "$SPIN_TIMEOUT" || return 1
    sh_cmd "rm /tmp/net.cfg" || return 1
    if ! wait "$host_ntp_pid"; then
        echo "test: FAIL - host NTP responder: $(cat build/ntp.out 2>/dev/null)" >&2
        return 1
    fi
    host_ntp_pid=
    if ! wait "$host_ntp_dns_pid"; then
        echo "test: FAIL - host NTP DNS responder: $(cat build/ntp_dns.out 2>/dev/null)" >&2
        return 1
    fi
    host_ntp_dns_pid=
    if grep -q '^host: FAIL' build/ntp.out build/ntp_dns.out 2>/dev/null; then
        echo "test: FAIL - host NTP helper reported FAIL" >&2
        return 1
    fi
    if ! grep -q '^host: ntp ok$' build/ntp.out || ! grep -q '^host: dns ok$' build/ntp_dns.out; then
        echo "test: FAIL - host NTP helper did not print ok" >&2
        return 1
    fi
    NET_NTP_OK=1
    # Remote timeout path: TEST-NET address via the gateway; bounded by -W.
    sh_cmd "ping -c 1 -W 200 192.0.2.1" || return 1
    NET_PING_TIMEOUT_OK=1
    sh_wave2_net_session || return 1
}

# sh_wave2_net_session: MAC ABI (`netd mac`), atomic /NET.CFG temp cleanup,
# `netd daemon` discovery + clean SIGINT shutdown, DHCP renewal against a host
# fake server (short T1 loaded from /NET.CFG, real MAC chaddr/option 61,
# renewed lease written back to /NET.CFG + /tmp/net.cfg), and the supervisor
# restarting a failing service / supervising netd daemon with clean SIGINT
# shutdown. NET=1 only.
sh_wave2_net_session() {
    sh_cmd "cat /NET.TMP" || return 1
    # Daemon discovery via slirp with no saved config.
    sh_cmd "rm /NET.CFG" || return 1
    w2_prompt=$(sh_prompt_count)
    w2_start=$(log_count '^netd: daemon start$')
    w2_lease=$(log_count '^netd: lease 10\.0\.2\.15 t1 [0-9][0-9]* t2 [0-9][0-9]*$')
    w2_exit=$(log_count '^netd: daemon exit$')
    send_keys "netd daemon"
    wait_log_count '^netd: daemon start$' $((w2_start + 1)) "netd daemon start" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^netd: lease 10\.0\.2\.15 t1 [0-9][0-9]* t2 [0-9][0-9]*$' $((w2_lease + 1)) "netd daemon lease" 15 || return 1
    send_serial_ctrl_c
    wait_log_count '^netd: daemon exit$' $((w2_exit + 1)) "netd daemon exit" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((w2_prompt + 1)) "netd daemon" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "cat /NET.TMP" || return 1
    # Renewal: short T1 from /NET.CFG, host fake DHCP server answers the
    # unicast REQUEST (ciaddr set) with a new lease/t1/t2.
    sh_cmd "wr /NET.CFG ip 10.0.2.15" || return 1
    sh_cmd "wr -a /NET.CFG gw 10.0.2.2" || return 1
    sh_cmd "wr -a /NET.CFG mask 255.255.255.0" || return 1
    sh_cmd "wr -a /NET.CFG dns 10.0.2.3" || return 1
    sh_cmd "wr -a /NET.CFG lease 60" || return 1
    sh_cmd "wr -a /NET.CFG t1 2" || return 1
    sh_cmd "wr -a /NET.CFG t2 30" || return 1
    rm -f build/dhcp_renew.out
    python3 scripts/udp_host.py dhcp "$NET_P5" 60 52:54:00:12:34:56 60 10 20 >build/dhcp_renew.out 2>&1 &
    listener=$!
    wait_host_line build/dhcp_renew.out '^host: dhcp listening$' "fake DHCP server" || return 1
    w2_prompt=$(sh_prompt_count)
    w2_start=$(log_count '^netd: daemon start$')
    w2_load=$(log_count '^netd: daemon load 10\.0\.2\.15$')
    w2_renew=$(log_count '^netd: renew 10\.0\.2\.15 t1 10 t2 20$')
    w2_exit=$(log_count '^netd: daemon exit$')
    send_keys "netd daemon 10.0.2.2 $NET_P5"
    wait_log_count '^netd: daemon start$' $((w2_start + 1)) "renew daemon start" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^netd: daemon load 10\.0\.2\.15$' $((w2_load + 1)) "renew daemon load" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^netd: renew 10\.0\.2\.15 t1 10 t2 20$' $((w2_renew + 1)) "netd renewal" 15 || return 1
    if ! wait "$listener"; then
        echo "test: FAIL - host fake DHCP (renew): $(cat build/dhcp_renew.out)" >&2
        return 1
    fi
    listener=
    if ! grep -q '^host: dhcp ok$' build/dhcp_renew.out \
        || ! grep -q '^host: dhcp request chaddr 52:54:00:12:34:56$' build/dhcp_renew.out \
        || grep -q '^host: FAIL' build/dhcp_renew.out; then
        echo "test: FAIL - host fake DHCP (renew) output: $(cat build/dhcp_renew.out)" >&2
        return 1
    fi
    send_serial_ctrl_c
    wait_log_count '^netd: daemon exit$' $((w2_exit + 1)) "renew daemon exit" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((w2_prompt + 1)) "netd daemon renew" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "cat /NET.CFG" || return 1
    sh_cmd "cat /tmp/net.cfg" || return 1
    sh_cmd "cat /NET.TMP" || return 1
    # Atomic failure path: /NET.TMP as a directory makes the temp write fail;
    # the old /NET.CFG must stay byte-identical and dhcp warns.
    sh_cmd "cp /NET.CFG /tmp/cfg.keep" || return 1
    sh_cmd "mkdir /NET.TMP" || return 1
    sh_cmd "netd dhcp" "$SPIN_TIMEOUT" || return 1
    sh_cmd "rmdir /NET.TMP" || return 1
    sh_cmd 'cmp /NET.CFG /tmp/cfg.keep; echo cfg-$?' || return 1
    sh_cmd "rm /tmp/cfg.keep" || return 1
    # NAK: short T1 again, the fake server replies NAK to the renewal
    # REQUEST; the daemon logs netd: nak and restarts discovery via slirp.
    sh_cmd "wr /NET.CFG ip 10.0.2.15" || return 1
    sh_cmd "wr -a /NET.CFG gw 10.0.2.2" || return 1
    sh_cmd "wr -a /NET.CFG mask 255.255.255.0" || return 1
    sh_cmd "wr -a /NET.CFG dns 10.0.2.3" || return 1
    sh_cmd "wr -a /NET.CFG lease 60" || return 1
    sh_cmd "wr -a /NET.CFG t1 2" || return 1
    sh_cmd "wr -a /NET.CFG t2 30" || return 1
    rm -f build/dhcp_nak.out
    python3 scripts/udp_host.py dhcp "$NET_P5" 60 52:54:00:12:34:56 60 10 20 1 nak >build/dhcp_nak.out 2>&1 &
    listener=$!
    wait_host_line build/dhcp_nak.out '^host: dhcp listening$' "fake DHCP NAK server" || return 1
    w2_prompt=$(sh_prompt_count)
    w2_start=$(log_count '^netd: daemon start$')
    w2_load=$(log_count '^netd: daemon load 10\.0\.2\.15$')
    w2_nak=$(log_count '^netd: nak$')
    w2_lease=$(log_count '^netd: lease 10\.0\.2\.15 t1 [0-9][0-9]* t2 [0-9][0-9]*$')
    w2_exit=$(log_count '^netd: daemon exit$')
    send_keys "netd daemon 10.0.2.2 $NET_P5"
    wait_log_count '^netd: daemon start$' $((w2_start + 1)) "NAK daemon start" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^netd: daemon load 10\.0\.2\.15$' $((w2_load + 1)) "NAK daemon load" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^netd: nak$' $((w2_nak + 1)) "netd NAK" 15 || return 1
    wait_log_count '^netd: lease 10\.0\.2\.15 t1 [0-9][0-9]* t2 [0-9][0-9]*$' $((w2_lease + 1)) "lease after NAK" 15 || return 1
    if ! wait "$listener"; then
        echo "test: FAIL - host fake DHCP (NAK): $(cat build/dhcp_nak.out)" >&2
        return 1
    fi
    listener=
    if ! grep -q '^host: dhcp ok$' build/dhcp_nak.out \
        || ! grep -q '^host: dhcp request chaddr 52:54:00:12:34:56$' build/dhcp_nak.out \
        || grep -q '^host: FAIL' build/dhcp_nak.out; then
        echo "test: FAIL - host fake DHCP (NAK) output: $(cat build/dhcp_nak.out)" >&2
        return 1
    fi
    send_serial_ctrl_c
    wait_log_count '^netd: daemon exit$' $((w2_exit + 1)) "NAK daemon exit" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((w2_prompt + 1)) "netd daemon NAK" "$PROMPT_TIMEOUT" || return 1
    # Supervisor restarts a failing service with bounded backoff.
    sh_cmd "wr /SERVICES.TXT BAD=/base64.elf nosuch" || return 1
    w2_prompt=$(sh_prompt_count)
    w2_sstart=$(log_count '^supervisor: start BAD$')
    w2_srestart=$(log_count '^supervisor: restart BAD (status 1)$')
    w2_sexit=$(log_count '^supervisor: exit$')
    send_keys "supervisor"
    wait_log_count '^supervisor: start BAD$' $((w2_sstart + 1)) "supervisor start BAD" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^supervisor: restart BAD (status 1)$' $((w2_srestart + 1)) "supervisor restart BAD" 15 || return 1
    send_serial_ctrl_c
    wait_log_count '^supervisor: exit$' $((w2_sexit + 1)) "supervisor exit" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((w2_prompt + 1)) "supervisor restart" "$PROMPT_TIMEOUT" || return 1
    # Supervisor limit: 9 valid entries -> the first 8 start, the 9th is
    # ignored with one warning; Ctrl-C shuts all 8 children down.
    sh_cmd "wr /SERVICES.TXT S1=/sleep.elf 10000" || return 1
    w2_i=2
    while [ "$w2_i" -le 9 ]; do
        sh_cmd "wr -a /SERVICES.TXT S$w2_i=/sleep.elf 10000" || return 1
        w2_i=$((w2_i + 1))
    done
    w2_prompt=$(sh_prompt_count)
    w2_over=$(log_count '^supervisor: too many services (max 8)$')
    w2_s1=$(log_count '^supervisor: start S1$')
    w2_s8=$(log_count '^supervisor: start S8$')
    w2_sexit=$(log_count '^supervisor: exit$')
    send_keys "supervisor"
    wait_log_count '^supervisor: too many services (max 8)$' $((w2_over + 1)) "supervisor overflow warning" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^supervisor: start S1$' $((w2_s1 + 1)) "supervisor start S1" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^supervisor: start S8$' $((w2_s8 + 1)) "supervisor start S8" "$PROMPT_TIMEOUT" || return 1
    send_serial_ctrl_c
    wait_log_count '^supervisor: exit$' $((w2_sexit + 1)) "supervisor overflow exit" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((w2_prompt + 1)) "supervisor overflow" "$PROMPT_TIMEOUT" || return 1
    # Supervisor starts netd daemon and shuts it down cleanly on SIGINT.
    sh_cmd "wr /SERVICES.TXT NETD=/netd.elf daemon" || return 1
    sh_cmd "rm /NET.CFG" || return 1
    sh_cmd "rm /tmp/net.cfg" || return 1
    w2_prompt=$(sh_prompt_count)
    w2_ss=$(log_count '^supervisor: start NETD$')
    w2_ds=$(log_count '^netd: daemon start$')
    w2_dl=$(log_count '^netd: lease 10\.0\.2\.15 t1 [0-9][0-9]* t2 [0-9][0-9]*$')
    w2_de=$(log_count '^netd: daemon exit$')
    w2_se=$(log_count '^supervisor: exit$')
    send_keys "supervisor"
    wait_log_count '^supervisor: start NETD$' $((w2_ss + 1)) "supervisor start NETD" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^netd: daemon start$' $((w2_ds + 1)) "supervised netd start" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^netd: lease 10\.0\.2\.15 t1 [0-9][0-9]* t2 [0-9][0-9]*$' $((w2_dl + 1)) "supervised netd lease" 15 || return 1
    send_serial_ctrl_c
    wait_log_count '^supervisor: exit$' $((w2_se + 1)) "supervisor exit after netd" "$PROMPT_TIMEOUT" || return 1
    wait_log_count '^netd: daemon exit$' $((w2_de + 1)) "supervised netd exit" "$PROMPT_TIMEOUT" || return 1
    wait_sh_prompt $((w2_prompt + 1)) "supervisor netd" "$PROMPT_TIMEOUT" || return 1
    # Restore the legacy 4-line config and default service file.
    sh_cmd "wr /SERVICES.TXT NETD=/netd.elf daemon" || return 1
    sh_cmd "wr /NET.CFG ip 10.0.2.15" || return 1
    sh_cmd "wr -a /NET.CFG gw 10.0.2.2" || return 1
    sh_cmd "wr -a /NET.CFG mask 255.255.255.0" || return 1
    sh_cmd "wr -a /NET.CFG dns 10.0.2.3" || return 1
    sh_cmd "rm /tmp/net.cfg" || return 1
}

# sh_jobslots_session: fill the shell job table as far as MAX_PROCS=16 allows
# (the shell plus 15 live stages). The table itself is 16 entries; job numbers
# are the lowest free slots, so with an empty table they are 1..15. `fg` is a
# builtin, so it can wait for the highest job without needing a free process
# slot; the others finish while it waits and the next prompt reaps them.
sh_jobslots_session() {
    i=0
    while [ "$i" -lt 15 ]; do
        sh_cmd "sleep 4000 &" || return 1
        i=$((i + 1))
    done
    sh_cmd "jobs" || return 1
    sh_cmd "fg" "$SPIN_TIMEOUT" || return 1
}

# sh_jobs_session: background jobs. `sleep 4000 &` must not block the shell
# (jobs and echo run at once; the job's own output and its `[N] done` line
# come later), `busy &` is ended with `kill -15 <pid>` (status 143), `fg`
# waits for a sleeping job (its duration lands in FG_MS).
sh_jobs_session() {
    ok_before=$(log_count 'sleep: ok$')
    sh_cmd "sleep 4000 & echo bglist" || return 1
    sh_cmd "jobs" || return 1
    sh_cmd "echo still" || return 1
    wait_log_count 'sleep: ok$' $((ok_before + 1)) "the background sleep to finish" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "echo later" || return 1
    busy_before=$(log_count 'busy: start$')
    sh_cmd "busy &" || return 1
    wait_log_count 'busy: start$' $((busy_before + 1)) "the background busy to start" "$PROMPT_TIMEOUT" || return 1
    bg_pid=$(grep '^\[[0-9]*\] [0-9]*$' "$LOG" | tail -1 | awk '{print $2}')
    sh_cmd "kill -15 $bg_pid" || return 1
    sh_cmd "sleep 50" || return 1
    sh_cmd "sleep 3000 &" || return 1
    fg_start=$(now_ms)
    sh_cmd "fg" "$SPIN_TIMEOUT" || return 1
    FG_MS=$(( $(now_ms) - fg_start ))
}

# sh_jobctl_session: process groups and the console tty. `jobt` proves the
# syscalls; a background tcsetpgrp stops on SIGTTOU and `fg` continues the
# restarted call; a background console reader stops on SIGTTIN instead of
# stealing the line the foreground reader gets; Ctrl-Z stops `busy`, `bg`
# resumes it in the background and `fg` + Ctrl-C ends it with 130; a stopped
# child orphaned by its parent's exit is killed (A3; the prompt and the frame
# checks prove nothing is left stopped).
sh_jobctl_session() {
    sh_cmd "jobt" || return 1

    # A background tcsetpgrp: SIGTTOU stops the job; fg continues it. The job
    # stops 500 ms after it starts, while `sleep 1500` is already waiting, so
    # the foreground `wait` consumes the stop event: the shell must keep the
    # notice unprinted and emit it at the next prompt (reap_jobs).
    tty_before=$(log_count 'jobt: tty ready$')
    stop_before=$(log_count '\] stopped jobt$')
    send_keys "jobt ttylate &"
    wait_log_count 'jobt: tty ready$' $((tty_before + 1)) "background jobt ttylate to start" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "sleep 1500" "$SPIN_TIMEOUT" || return 1
    wait_log_count '\] stopped jobt$' $((stop_before + 1)) "jobt ttylate to stop on SIGTTOU during sleep" "$SPIN_TIMEOUT" || return 1
    sh_cmd "jobs" || return 1
    wait_log_count '^\[[0-9]*\] [0-9]* stopped jobt$' 1 "jobs to list the stopped tty job" "$PROMPT_TIMEOUT" || return 1
    ok_before=$(log_count 'jobt: tty ok$')
    fg_before=$(log_count '^fg: jobt$')
    sh_cmd "fg" || return 1
    wait_log_count '^fg: jobt$' $((fg_before + 1)) "fg to announce the tty job" "$PROMPT_TIMEOUT" || return 1
    wait_log_count 'jobt: tty ok$' $((ok_before + 1)) "fg to continue the restarted tcsetpgrp" "$PROMPT_TIMEOUT" || return 1

    # A background console reader stops on SIGTTIN; the foreground reader
    # gets the line, and fg resumes the restarted read.
    rdy_before=$(log_count 'jobt: reader ready$')
    stop_before=$(log_count '\] stopped jobt$')
    send_keys "jobt reader &"
    wait_log_count 'jobt: reader ready$' $((rdy_before + 1)) "background jobt reader to start" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "echo ttyr" || return 1
    wait_log_count '\] stopped jobt$' $((stop_before + 1)) "background jobt reader to stop on SIGTTIN" "$SPIN_TIMEOUT" || return 1
    sh_cmd "jobs" || return 1
    line_before=$(log_count 'jobt: line fg-line$')
    sh_cmd_input "jobt reader" "fg-line" || return 1
    wait_log_count 'jobt: line fg-line$' $((line_before + 1)) "the foreground reader's line" "$PROMPT_TIMEOUT" || return 1
    line_before=$(log_count 'jobt: line back-line$')
    fg_before=$(log_count '^fg: jobt$')
    before=$(sh_prompt_count)
    send_keys "fg"
    wait_log_count '^fg: jobt$' $((fg_before + 1)) "fg to announce the reader" "$PROMPT_TIMEOUT" || return 1
    send_keys "back-line"
    wait_sh_prompt $((before + 1)) "fg of the stopped background reader" "$SPIN_TIMEOUT" || return 1
    wait_log_count 'jobt: line back-line$' $((line_before + 1)) "the continued reader's line" "$PROMPT_TIMEOUT" || return 1

    # Ctrl-Z stops the foreground CPU hog; jobs/bg/fg + Ctrl-C finish it.
    busy_before=$(log_count '^busy: start$')
    stop_before=$(log_count '\] stopped busy$')
    send_keys "busy ctrlz"
    wait_log_count '^busy: start$' $((busy_before + 1)) "busy to start" "$PROMPT_TIMEOUT" || return 1
    send_ctrl_z
    wait_log_count '\] stopped busy$' $((stop_before + 1)) "Ctrl-Z to stop busy" "$SPIN_TIMEOUT" || return 1
    sh_cmd "jobs" || return 1
    wait_log_count '^\[[0-9]*\] [0-9]* stopped busy$' 1 "jobs to list the stopped busy" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "bg" || return 1
    sh_cmd "jobs" || return 1
    wait_log_count '^\[[0-9]*\] [0-9]* running busy$' 1 "bg to resume busy in the background" "$PROMPT_TIMEOUT" || return 1
    exit_before=$(log_count '^sh: busy: exited with status 130$')
    fg_before=$(log_count '^fg: busy$')
    before=$(sh_prompt_count)
    send_keys "fg"
    wait_log_count '^fg: busy$' $((fg_before + 1)) "fg to hand the tty to busy" "$PROMPT_TIMEOUT" || return 1
    send_ctrl_c
    wait_sh_prompt $((before + 1)) "fg busy + Ctrl-C" "$SPIN_TIMEOUT" || return 1
    wait_log_count '^sh: busy: exited with status 130$' $((exit_before + 1)) "fg'd busy to die of Ctrl-C" "$PROMPT_TIMEOUT" || return 1

    # A stopped background job that dies without fg/bg must still be reported
    # done and freed (the stop flag must not pin the job slot).
    stop_before=$(log_count '\] stopped jobt$')
    done_before=$(log_count '^\[[0-9]*\] done (status 137)$')
    launch_before=$(log_count '^\[[0-9]*\] [0-9]*$')
    send_keys "jobt tty &"
    wait_log_count '^\[[0-9]*\] [0-9]*$' $((launch_before + 1)) "the background tty job to start" "$PROMPT_TIMEOUT" || return 1
    stopped_pid=$(grep '^\[[0-9]*\] [0-9]*$' "$LOG" | tail -1 | awk '{print $2}')
    # The shell is at the prompt; only a foreground command returns it to
    # reap_jobs, which prints the stop notice.
    sh_cmd "sleep 300" || return 1
    wait_log_count '\] stopped jobt$' $((stop_before + 1)) "the background tty job to stop" "$SPIN_TIMEOUT" || return 1
    sh_cmd "kill -9 $stopped_pid" || return 1
    # SIGKILL only makes a stopped slot runnable; it terminates on its own
    # stack, so give it a scheduler turn and return to a prompt that reaps.
    sh_cmd "sleep 300" || return 1
    wait_log_count '^\[[0-9]*\] done (status 137)$' $((done_before + 1)) "the killed stopped job to be reported done" "$PROMPT_TIMEOUT" || return 1
    sh_cmd "jobs" || return 1

    # A stopped child orphaned by its parent's exit must not keep the batch
    # alive (A3): jobt exits without killing it; the kernel does.
    sh_cmd "jobt orphan" || return 1
    wait_log_count '^jobt: orphan stopped$' 1 "jobt orphan to report the stopped child" "$PROMPT_TIMEOUT" || return 1

}

# sh_tty_session: `/dev/tty` read side. `cat /dev/tty` is foreground, so its
# new console handle reads one typed line through the same gate as fd 0; the
# line appears on stdout, then serial Ctrl-C kills cat with status 130.
sh_tty_session() {
    before=$(sh_prompt_count)
    line_before=$(log_count '^ttyline$')
    exit_before=$(log_count '^sh: cat: exited with status 130$')
    send_keys "cat /dev/tty"
    type_serial "ttyline"
    wait_log_count '^ttyline$' $((line_before + 1)) "cat /dev/tty to echo the typed line" "$PROMPT_TIMEOUT" || return 1
    send_serial_ctrl_c
    wait_sh_prompt $((before + 1)) "cat /dev/tty + Ctrl-C" "$SPIN_TIMEOUT" || return 1
    wait_log_count '^sh: cat: exited with status 130$' $((exit_before + 1)) "cat /dev/tty to die of Ctrl-C" "$PROMPT_TIMEOUT"
}

# sh_big_warmup: the >1 MiB paths once in the warm-up session (copy, append,
# read through a pipe, delete), on a scratch copy so BIG.BIN stays pristine.
sh_big_warmup() {
    sh_script tests/bigw.sh
}

# sh_big_session: the measured >1 MiB session. BIG.BIN is 3145728 bytes (build.sh);
# BIG2.BIN stays as an exact copy and BIG.BIN gets "tail\n" appended, both for
# the host-side checks.
sh_big_session() {
    sh_script tests/big.sh
}

# sh_exec_hello: `exec hello` replaces sh with hello.elf (same pid, same
# stdin/stdout). hello prints its line and exits; sh is gone, so no `$ `
# returns and the batch ends: the kernel prompt is the next thing. Ends the
# measured session (instead of `exit`).
sh_exec_hello() {
    before=$(prompt_count)
    send_keys "exec hello"
    wait_prompt $((before + 1)) "exec hello (sh)"
}

# kernel_line_cancel: PS/2 `ech` + Ctrl-C must discard the partial kernel
# line and leave the shell usable. Run by every shard (proves IRQ1).
kernel_line_cancel() {
    before=$(prompt_count)
    echo_before=$(log_count '^> ech$')
    send_text "ech"
    wait_log_count '^> ech$' $((echo_before + 1)) "the partial kernel line 'ech'" "$PROMPT_TIMEOUT" || return 1
    send_ctrl_c
    wait_prompt $((before + 1)) "ech + Ctrl-C (kernel)" || return 1
    run_cmd "echo cancelled" || return 1
}

# kernel_serial_ctrlc: Ctrl-C delivered as ETX on COM1 must take the same
# on_interrupt_key path as the PS/2 key and kill the foreground `run`.
kernel_serial_ctrlc() {
    before=$(prompt_count)
    busy_before=$(log_count '^busy: start$')
    send_keys "run busy.elf"
    wait_log_count '^busy: start$' $((busy_before + 1)) "run busy.elf to start" "$PROMPT_TIMEOUT" || return 1
    send_serial_ctrl_c
    wait_prompt $((before + 1)) "run busy.elf + serial Ctrl-C" || return 1
}

drive_shard() {
    # Boot order: kernel banner -> init line -> sh greeting -> sh's first `$ `
    # (the auto-started user shell) -> a short session -> `exit` -> the
    # kernel's ready banner and first `> `; only then is the kernel shell's
    # keyboard use safe.
    wait_for_log "^\[os\] kernel 0\.1\.0 up" "the kernel banner" "$BOOT_TIMEOUT" || return 1
    wait_for_log "^\[os\] init: starting sh\.elf$" "the init line" "$BOOT_TIMEOUT" || return 1
    wait_for_log "^sh: type 'help'" "the sh greeting" "$BOOT_TIMEOUT" || return 1
    wait_sh_prompt 1 "boot (auto-started sh)" "$BOOT_TIMEOUT" || return 1
    sh_cmd "echo booted" || return 1
    if [ "$SHARD" = fs ]; then
        # Heap bound for big files: the kernel heap never shrinks and logs one
        # `[os] heap: grow` line per 4 KiB page, so the lines added while a
        # 3 MiB file is copied (read + write path) and removed are the growth.
        HEAP_G0=$(log_count 'heap: grow ')
        sh_cmd "cp big.bin heapchk.bin" "$SPIN_TIMEOUT" || return 1
        sh_cmd "rm heapchk.bin" || return 1
        HEAP_G1=$(log_count 'heap: grow ')
    fi
    send_keys "exit"
    wait_for_log "ready. Type" "the shell ready banner" "$BOOT_TIMEOUT" || return 1
    wait_for_log "^> " "the initial shell prompt" "$BOOT_TIMEOUT" || return 1

    run_cmd "echo hello" || return 1
    run_cmd "clear" || return 1
    run_cmd "uptime" || return 1
    run_cmd "ls" || return 1
    run_cmd "cat demo.txt" || return 1
    run_cmd "cat jp.txt" || return 1
    run_cmd "date" || return 1

    # Built-ins and negative paths.
    run_cmd "help" || return 1
    run_cmd "version" || return 1
    run_cmd "ls efi/boot" || return 1
    run_cmd "cat no-such-file" || return 1
    run_cmd "run no-such-file" || return 1
    run_cmd "bogus" || return 1
    run_cmd "cat /demo.txt" || return 1
    run_cmd "cat long-file-name.txt" || return 1
    # Streaming read: `cat` of the 3 MiB BIG.BIN is not cut at 1 MiB (binary:
    # the hex preview shows the true size).
    run_cmd "cat big.bin" || return 1
    if [ "$SHARD" = fs ]; then
        # Mounts appear in the kernel's root listing after the FAT entries,
        # including a run of slashes that needs normalizing.
        run_cmd "ls /" || return 1
        run_cmd "ls //" || return 1
        # Warm up the vfst ELF snapshot and its /proc/tmpfs paths before the
        # measured run below; the measured pair of meminfos must match.
        run_cmd "run vfst.elf" || return 1
    fi

    # Timer calibration against real time: guest uptime across a 3 s kernel
    # `sleep` must advance like the host clock. This is the only host-clock
    # coupled check, so only the exclusive boot shard runs it.
    if [ "$SHARD" = boot ]; then
        run_cmd "uptime" || return 1
        TIME_H1=$(now_ms)
        run_cmd "sleep 3000" || return 1
        run_cmd "uptime" || return 1
        TIME_H2=$(now_ms)
    fi
    # Prove both input producers: a PS/2 line cancel and a serial Ctrl-C.
    kernel_line_cancel || return 1
    kernel_serial_ctrlc || return 1
    run_cmd "irqs" || return 1

    run_cmd "run hello.elf" || return 1
    run_cmd "uptime" || return 1

    # User-pointer hardening probe: sys_write must reject kernel text, the
    # physmap window and an unmapped user address.
    run_cmd "run probe.elf" || return 1

    # Teardown flush on the boot stack: `run wrnc.elf` writes WRNC.TXT and
    # exits without close; the batch-end cleanup must flush it. Run before the
    # baseline so the first ELF snapshot is warm.
    run_cmd "run wrnc.elf" || return 1
    run_cmd "cat wrnc.txt" || return 1

    if [ "$SHARD" = kern ]; then
        # One-time heap warm-up: the first run of each larger ELF grows the
        # kernel heap (a retained frame, not a teardown leak). Warm up before
        # the first meminfo so the counts below isolate run/exit teardown.
        run_interactive "run echo.elf" "run: loaded .echo\.elf." "warmup" || return 1
        run_cmd "run heap.elf" || return 1
        # External SDK example (independent Cargo project): warm its ELF
        # snapshot before the baseline meminfo.
        run_cmd "run HELLO_SDK.ELF" || return 1
        run_cmd "run fdtest.elf" || return 1
        # panic.elf is warmed up here for the same reason (new ELF snapshot).
        run_cmd "run panic.elf" || return 1
        # mmapt.elf: new ELF snapshot (same reason).
        run_cmd "run mmapt.elf" "$SPIN_TIMEOUT" || return 1
        run_cmd "run forkt.elf" "$SPIN_TIMEOUT" || return 1
        # The first two-process run grows the heap for both ELF snapshots; do
        # it before the baseline meminfo.
        run_cmd "run spin_a.elf spin_b.elf" "$SPIN_TIMEOUT" || return 1
        # Warm up the new ELFs and the blocking paths (echo blocked on stdin
        # while spin_b runs; sleep alone idles the CPU; sleep next to busy).
        run_interactive "run echo.elf spin_b.elf" "^spin B done$" "ok2" "$SPIN_TIMEOUT" || return 1
        run_cmd "run sleep.elf" || return 1
        run_cmd "run sleep.elf spin_a.elf" "$SPIN_TIMEOUT" || return 1
        # Warm up spawn/wait (loads args.elf, panic.elf and sleep.elf from
        # inside a process; the orphaned sleep child outlives spawnt).
        run_cmd "run spawnt.elf" "$SPIN_TIMEOUT" || return 1
        # Process-group/tty/stop syscalls (new ELF snapshot) and the
        # self-stopping batch (deadlock breaker).
        run_cmd "run jobt.elf" "$SPIN_TIMEOUT" || return 1
        run_cmd "run ttyt.elf" "$SPIN_TIMEOUT" || return 1
        run_cmd "run winsz.elf" || return 1
        run_cmd "run fbtest.elf" || return 1
        run_inputtest || return 1
        run_cmd "run selfstop.elf" "$SPIN_TIMEOUT" || return 1
        # P10 wait_any/shm/pty/socket-type ELFs: warm their snapshots before
        # the baseline meminfo.
        run_cmd "run sockt.elf" || return 1
        run_cmd "run waitt.elf" "$SPIN_TIMEOUT" || return 1
        run_cmd "run pollt.elf" "$SPIN_TIMEOUT" || return 1
        run_cmd "run shmt.elf" "$SPIN_TIMEOUT" || return 1
        run_cmd "run ptyt.elf" "$SPIN_TIMEOUT" || return 1
        # P11 process limit and GUI: warm ELF snapshots before the baseline
        # meminfo.
        run_cmd "run proct.elf" "$SPIN_TIMEOUT" || return 1
        # P15 threads: warm the threadt ELF snapshot and thread/futex/TLS
        # paths (including spawned exec/exit_group helpers) before the
        # baseline meminfo.
        run_cmd "run threadt.elf" "$SPIN_TIMEOUT" || return 1
        # P15-A stack canary: warm the canaryt ELF snapshot before the
        # baseline meminfo (the measured run must return every frame).
        run_cmd "run canaryt.elf" || return 1
        run_gui_session warmup || return 1
    fi

    if [ "$SHARD" = sh ] || [ "$SHARD" = fs ] || [ "$SHARD" = net ]; then
        # Warm-up user-shell session. It runs the measured scripts (so every
        # ELF/path/directory snapshot and the large paths are warm) and ends
        # with `exit 3` so the kernel's status line covers the batch exit.
        sh_start || return 1
        case $SHARD in
            sh)
                sh_script tests/kill.sh || return 1
                sh_script tests/core.sh || return 1
                sh_cmd_input "echo.elf" "zz" || return 1
                sh_script tests/ext.sh || return 1
                sh_script tests/lang.sh || return 1
                sh_script tests/wave1.sh || return 1
                sh_script_exit_session || return 1
                sh_script tests/badif.sh || return 1
                sh_script tests/baddone.sh || return 1
                sh_script tests/badfunc.sh || return 1
                sh_dmesg_session || return 1
                sh_ctrl_c_session || return 1
                sh_interrupt "busy | wc" || return 1
                sh_sig_session || return 1
                sh_jobs_session || return 1
                sh_jobctl_session || return 1
                sh_cmd "ttyt session" || return 1
                sh_cmd "winsz" || return 1
                sh_tty_termios wx y || return 1
                sh_tty_canon wx y || return 1
                sh_tty_canon_utf8 || return 1
                sh_tty_raw || return 1
                sh_cmd "ttyt rawtime" || return 1
                sh_tty_rawbytes || return 1
                sh_tty_ctty || return 1
                sh_tty_hup || return 1
                sh_japanese_session || return 1
                sh_stdin_script_check || return 1
                sh_cmd_orphan "spawnt" 'sleep: ok$' "$SPIN_TIMEOUT" || return 1
                ;;
            fs)
                sh_vfs_session || return 1
                sh_write_warmup || return 1
                sh_tools_warmup || return 1
                sh_edit_warmup || return 1
                sh_pager_warmup || return 1
                sh_interrupt "busy | wc" || return 1
                sh_cwd_session cleanup || return 1
                sh_big_warmup || return 1
                sh_cmd "sync" || return 1
                ;;
            net)
                sh_net_session || return 1
                ;;
        esac
        if [ "$SHARD" = sh ]; then
            # Leave a stopped job behind: sh must SIGKILL it and say so
            # before exiting 3 (A3; the kernel also kills a stopped group
            # orphaned by an exit).
            busy_before=$(log_count '^busy: start$')
            stop_before=$(log_count '\] stopped busy$')
            send_keys "busy"
            wait_log_count '^busy: start$' $((busy_before + 1)) "busy to start before exit 3" "$PROMPT_TIMEOUT" || return 1
            send_ctrl_z
            wait_log_count '\] stopped busy$' $((stop_before + 1)) "Ctrl-Z before exit 3" "$SPIN_TIMEOUT" || return 1
        fi
        before=$(prompt_count)
        send_keys "exit 3"
        wait_prompt $((before + 1)) "exit 3 (sh)" || return 1
    fi

    run_cmd "meminfo" || return 1

    if [ "$SHARD" = kern ]; then
        # Interactive stdin: `run echo.elf` blocks in the kernel until a line
        # is typed; the program echoes the line and exits.
        run_interactive "run echo.elf" "run: loaded .echo\.elf." "hello" || return 1
    run_cmd "meminfo" || return 1

    # Demand paging (brk + first-touch faults): free frames must return after
    # the process exits.
    run_cmd "run heap.elf" || return 1
    run_cmd "meminfo" || return 1

    # FAT fd table: open/read/lseek/close plus the error paths.
    run_cmd "run fdtest.elf" || return 1
    run_cmd "meminfo" || return 1

    # External SDK example (independent Cargo project): argc/argv, getppid
    # and getrandom; every frame must come back (warmed up above).
    run_cmd "run HELLO_SDK.ELF" || return 1
    run_cmd "meminfo" || return 1

    # Framebuffer info + USER mapping write (ELF warmed up above).
    run_cmd "run fbtest.elf" || return 1
    run_cmd "meminfo" || return 1

    # Input event ring + PS/2 mouse injection (ELF warmed up above).
    run_inputtest || return 1
    run_cmd "meminfo" || return 1

    # Round-robin scheduler: two ring-3 processes run until both exit. The
    # measured run must also return every user frame and kernel stack.
    run_cmd "run spin_a.elf spin_b.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1

    # Leak check: meminfo -> run -> meminfo -> run -> meminfo. The free
    # frame count must return to the same value after every run/exit cycle.
    run_cmd "meminfo" || return 1
    run_cmd "run hello.elf" || return 1
    run_cmd "meminfo" || return 1
    run_cmd "run hello.elf" || return 1
    run_cmd "meminfo" || return 1

    # Panic -> exit(101): the program must not hang `run`, and every frame
    # must come back (meminfo before/after a warmed-up run).
    run_cmd "run panic.elf" || return 1
    run_cmd "meminfo" || return 1

    # Anonymous mmap through the kernel shell: every mmap page (touched, and
    # whatever the process left mapped at exit) must be freed with the address
    # space, so the free-frame count around the warmed-up run is unchanged.
    run_cmd "run mmapt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1

    # fork + copy-on-write: shared frames are refcounted, so after parent and
    # all its children (up to the slot limit) are gone, every frame must be
    # back (a leaked or double-freed refcount shows up as a different count).
    run_cmd "run forkt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1

    # Process groups, tty foreground, stop/continue: every forked/spawned
    # helper and the (A3-killed) orphan must return their frames.
    run_cmd "run jobt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1
    # Session ledger: the measured run sits between the meminfo after jobt and
    # the one below (the warm-up above grew the ttyt ELF snapshot).
    run_cmd "run ttyt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1
    # A batch whose only process SIGSTOPs itself: nobody can continue it, so
    # the scheduler SIGKILLs it (A1) and `run` reports 137.
    run_cmd "run selfstop.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1

    # Blocking stdin must not starve other processes: echo blocks on read(0)
    # while spin_b runs to completion; only then is the line typed. Frames
    # must come back after each warmed-up run (meminfo before/after).
    run_interactive "run echo.elf spin_b.elf" "^spin B done$" "ok2" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1

    # sleep alone: the kernel idles (sti; hlt) until the timer wakes it.
    run_cmd "run sleep.elf" || return 1
    run_cmd "meminfo" || return 1

    # sleep beside a busy process: both finish before the prompt returns.
    run_cmd "run sleep.elf spin_a.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1

    # spawn/wait/argv/orphan: every frame (children's AS and kernel stacks,
    # the orphan's too) must come back.
    run_cmd "run spawnt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1

    # P10 wait_any, shared memory, PTY and socket-type checks (warmed up
    # above); each measured run sits between two meminfo snapshots and must
    # return every frame (mappings, pty buffers, child stacks).
    run_cmd "run sockt.elf" || return 1
    run_cmd "meminfo" || return 1
    run_cmd "run waitt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1
    run_cmd "run pollt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1
    run_cmd "run shmt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1
    run_cmd "run ptyt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1
    # P11 process limit and GUI: each measured run is bracketed by meminfo;
    # the two 1 MiB shm surfaces and every GUI child must be reclaimed.
    run_cmd "run proct.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1
    # P15 threads: clone/futex/TLS/signals/exec/exit_group/wait; the measured
    # run sits between equal meminfo free counts (all thread stacks, kernel
    # stacks and shared-process resources must come back).
    run_cmd "run threadt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "meminfo" || return 1
    # P15-A stack canary: normal stack-buffer function returns; a 1-byte
    # stack smash hits __stack_chk_fail (stderr message + status 101).
    run_cmd "run canaryt.elf" || return 1
    run_cmd "meminfo" || return 1
    run_gui_session measured || return 1
    run_cmd "meminfo" || return 1
    fi

    if [ "$SHARD" = sh ]; then
        # User-space shell core: builtins, external programs, argv/status,
        # stdin, mmap/fork/cpuhard, Ctrl-C, signals, jobs and smpt. The bulk
        # is a guest script; host-driven parts inject Ctrl-C or console stdin.
        sh_start || return 1
        sh_jobslots_session || return 1
        sh_script tests/kill.sh || return 1
        sh_script tests/core.sh || return 1
        sh_cmd_input_ps2 "echo.elf" "zz" || return 1
        sh_script tests/ext.sh || return 1
        sh_script tests/lang.sh || return 1
        sh_script tests/wave1.sh || return 1
        sh_script_exit_session || return 1
        sh_script tests/badif.sh || return 1
        sh_script tests/baddone.sh || return 1
        sh_script tests/badfunc.sh || return 1
        sh_dmesg_session || return 1
        # Interactive comments and break/continue outside loops.
        sh_cmd "echo interactive-comment # ignored" || return 1
        sh_cmd "break" || return 1
        sh_cmd 'echo interactive-after-break-$?' || return 1
        sh_cmd "continue" || return 1
        sh_cmd 'echo interactive-after-continue-$?' || return 1
        sh_cmd "return" || return 1
        sh_cmd 'echo interactive-after-return-$?' || return 1
        # Interactive multi-line compound: continuation prompt `>> ` (not
        # the kernel shell's `> `, which the log assertions use as a boundary).
        interactive_before=$(sh_prompt_count)
        send_keys "if true; then"
        send_keys "echo interactive-multi"
        send_keys "fi"
        wait_sh_prompt $((interactive_before + 1)) "interactive multi-line if" || return 1
        sh_ctrl_c_session || return 1
        sh_interrupt "busy | wc" || return 1
        sh_ps2_echo_session || return 1
        sh_tty_termios ab c || return 1
        sh_tty_canon ab c || return 1
        sh_tty_canon_utf8 || return 1
        sh_tty_raw || return 1
        sh_cmd "ttyt rawtime" || return 1
        sh_tty_rawbytes || return 1
        sh_tty_ctty || return 1
        sh_tty_hup || return 1
        sh_japanese_session || return 1
        sh_sig_session || return 1
        sh_jobs_session || return 1
        sh_jobctl_session || return 1
        sh_cmd "ttyt session" || return 1
        sh_cmd "winsz" || return 1
        sh_tty_session || return 1
        sh_canon_arrows || return 1
        sh_line_edit_session || return 1
        # Dead-slot reaping proof. 16 slots - 1 (sh) = 15 usable. spawnt itself
        # needs 1 and, at its peak, one live child (args, panic, then the
        # sleep orphan) = 2 free slots. Every run leaves one orphaned sleep
        # that ends up Dead; run n starts with n-1 leaked slots, so run 15 is
        # the first that fails unless Dead slots are reaped.
        i=0
        while [ "$i" -lt 15 ]; do
            sh_cmd_orphan "spawnt" 'sleep: ok$' "$SPIN_TIMEOUT" || return 1
            i=$((i + 1))
        done
        sh_exec_hello || return 1
        run_cmd "meminfo" || return 1
    elif [ "$SHARD" = fs ]; then
        # vfst through the kernel shell, bracketed by meminfo: every tmpfs
        # page, procfs snapshot and the ELF copy must be gone afterwards.
        run_cmd "meminfo" || return 1
        run_cmd "run vfst.elf" || return 1
        run_cmd "meminfo" || return 1
        # FAT write/unlink/mkdir/rmdir, long names, pipes/redirection,
        # current directory, exec and the >1 MiB paths. Everything the
        # host-side mtools/fsck checks expect is produced here.
        sh_start || return 1
        sh_vfs_session || return 1
        sh_write_session || return 1
        sh_edit_session || return 1
        sh_pager_session || return 1
        sh_interrupt "busy | wc" || return 1
        sh_cwd_session || return 1
        sh_tools_session || return 1
        sh_case_interactive || return 1
        sh_cmd "cat HOSTIN.TXT" || return 1
        sh_cmd "wr HOSTOUT.TXT from os" || return 1
        sh_cmd "date -s 946684800" || return 1
        sh_cmd "date" || return 1
        sh_big_session || return 1
        sh_cmd "sync" || return 1
        sh_exec_hello || return 1
        run_cmd "meminfo" || return 1
        # Second `irqs`: AHCI MSI completion count after the FAT-heavy sh
        # session (the first counter line is from the common baseline).
        run_cmd "irqs" || return 1
    elif [ "$SHARD" = net ]; then
        sh_start || return 1
        sh_net_session || return 1
        sh_exit
        run_cmd "meminfo" || return 1
    fi

    if [ "$SHARD" = kern ]; then
        # Kernel-shell Ctrl-C: `ech` was cancelled in the common section; here
        # the PS/2 key must interrupt a foreground `run busy.elf`.
        before=$(prompt_count)
        busy_before=$(log_count '^busy: start$')
        send_keys "run busy.elf"
        wait_log_count '^busy: start$' $((busy_before + 1)) "run busy.elf to start" "$PROMPT_TIMEOUT" || return 1
        send_ctrl_c
        wait_prompt $((before + 1)) "run busy.elf + Ctrl-C" || return 1
        run_cmd "meminfo" || return 1

        # Ring-3 crash: null-pointer page fault must kill only the process
        # and leave the shell alive (next command must work).
        run_cmd "run crash.elf" || return 1
        run_cmd "echo alive" || return 1
    fi

    # Every non-kern shard still needs at least three frames lines: the
    # baseline, the post-session meminfo above, and this warmed-up pair.
    if [ "$SHARD" != kern ]; then
        run_cmd "run hello.elf" || return 1
        run_cmd "meminfo" || return 1
    fi
    if [ "$SHARD" = boot ]; then
        run_cmd "run hello.elf" || return 1
        run_cmd "meminfo" || return 1
    fi

    # Deliberate end-of-shard diagnostics. The machine halts, so these are
    # the last commands; check_common allows exactly these after their marker.
    if [ "$SHARD" = boot ]; then
        crash_trigger "crash panic" "KERNEL PANIC" || return 1
    elif [ "$SHARD" = kern ]; then
        crash_trigger "crash fault" "^EXCEPTION 14 " || return 1
    fi

    printf 'quit\n' >&3
}

controller_status=0
if drive_shard; then :; else controller_status=1; fi
if [ "$controller_status" -ne 0 ]; then
    # Do not leave a stuck QEMU behind; the monitor is still responsive.
    printf 'quit\n' >&3 2>/dev/null || true
fi
exec 3>&-
exec 4>&-

qemu_status=0
if wait "$qemu_pid"; then :; else qemu_status=$?; fi
# QEMU closed the write end of serial.out: give the reader a bounded drain
# (2 s) and kill it if a failed QEMU never opened the FIFO.
if [ -n "$serial_pid" ]; then
    tries=0
    while [ "$tries" -lt 100 ] && kill -0 "$serial_pid" 2>/dev/null; do
        sleep 0.02
        tries=$((tries + 1))
    done
    kill "$serial_pid" 2>/dev/null || true
    wait "$serial_pid" 2>/dev/null || true
    serial_pid=
fi

if [ "$qemu_status" -eq 124 ]; then
    echo "test: FAIL - QEMU did not finish within ${TOTAL_TIMEOUT}s (timeout)"
    echo "---- $QEMU_LOG ----"
    cat "$QEMU_LOG" 2>/dev/null || true
    echo "---- $LOG ----"
    cat "$LOG" 2>/dev/null || true
    exit 1
fi

if [ ! -s "$LOG" ]; then
    echo "test: FAIL - $LOG is missing or empty after QEMU exited"
    echo "---- $QEMU_LOG ----"
    cat "$QEMU_LOG" 2>/dev/null || true
    exit 1
fi

if [ "$qemu_status" -ne 0 ]; then
    echo "test: FAIL - QEMU exited with status $qemu_status"
    echo "---- $QEMU_LOG ----"
    cat "$QEMU_LOG" 2>/dev/null || true
    echo "---- $LOG ----"
    cat "$LOG"
    exit 1
fi

if [ "$controller_status" -ne 0 ]; then
    echo "---- $LOG ----"
    cat "$LOG"
    exit 1
fi

sh_expect() {
    occ=$1
    cmd=$2
    shift 2
    if ! SH_PATS=$(printf '%s\n' "$@") SH_CMD=$cmd SH_OCC=$occ SH_NP=$# awk '
        BEGIN { np = ENVIRON["SH_NP"] + 0; occ = ENVIRON["SH_OCC"] + 0; cmd = "$ " ENVIRON["SH_CMD"]; split(ENVIRON["SH_PATS"], P, "\n") }
        /^> run sh\.elf$/ { runs++; ins = (runs == 2); next }
        /^> / { ins = 0 }
        ins && $0 == cmd { if (++seen == occ) { st = 1; idx = 0 } else if (st == 1) { st = 0 } ; next }
        ins && st == 1 {
            if (idx < np) { if ($0 ~ P[idx + 1]) idx++; else st = 0 }
            else { if ($0 ~ /^sh: script .* done$/) next; if ($0 ~ /^\$ /) ok = 1; st = 0 }
        }
        END { exit ok ? 0 : 1 }' "$LOG"; then
        echo "test: FAIL - sh: occurrence $occ of '$cmd' did not print the expected lines ($*) followed by a prompt"
        status=1
    fi
}

# sh_block CMD MODE PATTERN...: inspect the measured sh session's block for
# `$ CMD` (the lines after the echoed command up to the next `$ ` prompt).
# MODE "each" requires every pattern somewhere in the block, "none" requires
# no pattern in the block, "order" requires the patterns in order with other
# lines allowed between them.
sh_block() {
    block_cmd=$1
    block_mode=$2
    shift 2
    if ! SH_PATS=$(printf '%s\n' "$@") SH_CMD=$block_cmd SH_MODE=$block_mode SH_NP=$# awk '
        BEGIN { np = ENVIRON["SH_NP"] + 0; cmd = "$ " ENVIRON["SH_CMD"]; mode = ENVIRON["SH_MODE"]; split(ENVIRON["SH_PATS"], P, "\n") }
        /^> run sh\.elf$/ { runs++; ins = (runs == 2); inb = 0; next }
        /^> / { ins = 0; inb = 0 }
        ins && !inb && $0 == cmd { inb = 1; next }
        ins && inb {
            if ($0 ~ /^\$ /) { inb = 0; done = 1; next }
            lines[++n] = $0
        }
        END {
            if (!done) exit 1
            if (mode == "each") {
                for (i = 1; i <= np; i++) {
                    f = 0
                    for (j = 1; j <= n; j++) if (lines[j] ~ P[i]) f = 1
                    if (!f) exit 1
                }
            } else if (mode == "none") {
                for (i = 1; i <= np; i++)
                    for (j = 1; j <= n; j++) if (lines[j] ~ P[i]) exit 1
            } else if (mode == "order") {
                k = 1
                for (j = 1; j <= n; j++) if (k <= np && lines[j] ~ P[k]) k++
                if (k <= np) exit 1
            }
            exit 0
        }' "$LOG"; then
        echo "test: FAIL - sh: block for '$block_cmd' failed ($block_mode: $*)"
        status=1
    fi
}

status=0

# Global invariants every shard must satisfy (A2). The feature checks below
# may add to these, never weaken them.
check_common() {
    if ! grep -q "\[os\] kernel" "$LOG"; then
        echo "test: FAIL - kernel banner missing from $LOG"
        status=1
    fi
    if ! awk '/^> crash (panic|fault)$/ { allow=1; next } /EXCEPTION|KERNEL PANIC/ { if (!allow) bad=1 } END { exit bad ? 1 : 0 }' "$LOG"; then
        echo "test: FAIL - kernel took an exception or panic (see $LOG)"
        status=1
    fi
    faults=$(grep -c '^process: fault' "$LOG" || true)
    case $SHARD in
        boot|fs|net) want_faults=0 ;;
        sh) want_faults=6 ;;   # cpuhard umip + mmapt hole/ro in warm and measured
        kern) want_faults=1 ;; # crash.elf
    esac
    if [ "${faults:-0}" -ne "$want_faults" ]; then
        echo "test: FAIL - $faults 'process: fault' line(s), expected $want_faults for shard $SHARD"
        status=1
    fi
    if [ "$(log_count 'ready\. Type')" -ne 1 ]; then
        echo "test: FAIL - the kernel ready banner was not printed exactly once"
        status=1
    fi
    if ! awk '/^\[os\] kernel 0\.1\.0 up/{st=1; next} st==1 && /^\[os\] init: starting sh\.elf$/{st=2; next} st==2 && /^sh: type .help. for commands/{st=3; next} st==3 && /^\$ /{st=4} st==4 && /^\$ echo booted$/{st=5; next} st==5 && /^booted$/{st=6; next} st==6 && /^\$ exit$/{st=7; next} st==7 && /ready\. Type/{st=8; next} st==8 && /^> /{st=9} END{exit (st==9)?0:1}' "$LOG"; then
        echo "test: FAIL - boot order was not banner -> init -> sh greeting -> '\$ ' -> echo booted -> exit -> kernel ready -> '> '"
        status=1
    fi
    if [ "$SMP" -gt 1 ]; then
        if ! grep -q "^\[os\] smp: $SMP cpus online$" "$LOG"; then
            echo "test: FAIL - boot log lacks '[os] smp: $SMP cpus online'"
            status=1
        fi
        if grep -q "^\[os\] smp: .*did not start\|^\[os\] smp: .*skipped" "$LOG"; then
            echo "test: FAIL - an application processor did not start"
            status=1
        fi
    else
        if grep -q "^\[os\] smp:" "$LOG"; then
            echo "test: FAIL - SMP=1 must not print an smp: boot line"
            status=1
        fi
    fi
    if ! grep -q '^\[os\] cpu: smep on, smap on, umip on$' "$LOG"; then
        echo "test: FAIL - boot log lacks '[os] cpu: smep on, smap on, umip on'"
        status=1
    fi
    if ! grep -Eq '^\[os\] acpi: madt lapic 0x[0-9a-f]+, [1-9][0-9]* ioapic' "$LOG"; then
        echo "test: FAIL - boot log lacks the '[os] acpi: madt lapic ... ioapic' line"
        status=1
    fi
    if ! grep -Eq '^\[os\] ioapic: id [0-9]+ at 0x[0-9a-f]+, gsi [0-9]+\.\.[0-9]+, all entries masked$' "$LOG"; then
        echo "test: FAIL - boot log lacks the '[os] ioapic: ... all entries masked' line"
        status=1
    fi
    if ! grep -Eq '^\[os\] apic: lapic id [0-9]+, timer 100 Hz \([0-9]+ counts/tick\)$' "$LOG"; then
        echo "test: FAIL - boot log lacks '[os] apic: lapic id N, timer 100 Hz (C counts/tick)'"
        status=1
    fi
    if ! sed -n 's/^\[os\] apic: lapic id [0-9]*, timer 100 Hz (\([0-9]*\) counts\/tick)$/\1/p' "$LOG" | awk '{c=$1+0} END{exit (c >= 400000 && c <= 900000)?0:1}'; then
        echo "test: FAIL - LAPIC timer calibration is outside the sane band (400000..900000 counts/tick)"
        status=1
    fi
    if ! grep -Eq '^\[os\] ioapic: irq1 -> gsi [0-9]+ \(pin [0-9]+ of ioapic id [0-9]+\) vector 33, fixed, physical dest [0-9]+,' "$LOG"; then
        echo "test: FAIL - boot log lacks the IOAPIC keyboard route (irq1 -> vector 33)"
        status=1
    fi
    if ! grep -Eq '^\[os\] serial: rx irq4 -> vector 36$' "$LOG"; then
        echo "test: FAIL - boot log lacks the COM1 receive route ('[os] serial: rx irq4 -> vector 36')"
        status=1
    fi
    if ! grep -Eq '^\[os\] ioapic: irq12 -> gsi [0-9]+ \(pin [0-9]+ of ioapic id [0-9]+\) vector 44, fixed, physical dest [0-9]+$' "$LOG"; then
        echo "test: FAIL - boot log lacks the IOAPIC PS/2 mouse route (irq12 -> vector 44)"
        status=1
    fi
    if ! grep -q '^\[os\] input: ps/2 mouse irq12$' "$LOG"; then
        echo "test: FAIL - boot log lacks '[os] input: ps/2 mouse irq12'"
        status=1
    fi
    if ! grep -q '^\[os\] irq: apic mode, pic masked' "$LOG" || grep -q 'pic/pit fallback' "$LOG"; then
        echo "test: FAIL - the kernel did not switch to the APIC interrupt path (or fell back to the PIC/PIT)"
        status=1
    fi
    if grep -q 'unexpected vector' "$LOG"; then
        echo "test: FAIL - an interrupt arrived on a vector with no handler"
        status=1
    fi
    if ! grep -q '^\[os\] ahci: msi vector 0x40$' "$LOG"; then
        echo "test: FAIL - boot log lacks '[os] ahci: msi vector 0x40'"
        status=1
    fi
    if grep -q 'ahci: msi not arriving' "$LOG"; then
        echo "test: FAIL - the AHCI MSI stopped arriving (fell back to polling)"
        status=1
    fi
    if grep -q "flush at teardown failed\|^\[os\] ahci: cmd" "$LOG"; then
        echo "test: FAIL - an AHCI command or a teardown flush failed (see $LOG)"
        status=1
    fi
    if [ "$NET" = 1 ]; then
        if ! grep -q '^\[os\] net: virtio-net [0-9a-f:]* ip 10\.0\.2\.15$' "$LOG"; then
            echo "test: FAIL - boot log lacks '[os] net: virtio-net <mac> ip 10.0.2.15'"
            status=1
        fi
    else
        if grep -q '^\[os\] net:' "$LOG"; then
            echo "test: FAIL - NET=0 must not print a net: boot line"
            status=1
        fi
    fi
    if ! awk '/^frames:.* free [0-9]+,/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); if (n==0) first=v; else if (v != first) bad=1; n++} END{exit (n>=3 && !bad)?0:1}' "$LOG"; then
        echo "test: FAIL - free frame count did not return after run/exit (frame leak)"
        status=1
    fi
    if ! awk '/^frames:.* used [0-9]+/{match($0, /used [0-9]+/); u=substr($0, RSTART+5, RLENGTH-5); if (u > 2048) bad=1; n++} END{exit (n>=3 && !bad)?0:1}' "$LOG"; then
        echo "test: FAIL - used frames exceeded the 8 MiB CUI budget (2048 frames, fb excluded; meminfo checkpoints, not peak RSS)"
        status=1
    fi
    # fb gate: the serial `fb: WxH N bytes` line (comp.elf reports the GOP
    # framebuffer) must exist in the kern shard and never exceed 4 MiB
    # (4,194,304 bytes, separate from the frames budget).
    if [ "$SHARD" = kern ] && ! grep -q '^fb: 1280x800 4096000 bytes$' "$LOG"; then
        echo "test: FAIL - kern shard lacks the 'fb: 1280x800 4096000 bytes' marker"
        status=1
    fi
    # P14 gfx: fps diagnostic: one line per normal GUI session (warm-up and
    # measured). Only presence/format is checked; the value varies under TCG.
    if [ "$SHARD" = kern ] && [ "$(log_count '^gfx: fps [0-9][0-9]*$')" -lt 2 ]; then
        echo "test: FAIL - kern shard lacks 'gfx: fps <N>' in both warm-up and measured GUI sessions"
        status=1
    fi
    if ! awk '/^fb: [0-9]+x[0-9]+ [0-9]+ bytes$/ { match($0, / [0-9]+ bytes$/); v = substr($0, RSTART + 1, RLENGTH - 7) + 0; if (v > 4194304) bad = 1; n++ } END { exit bad ? 1 : 0 }' "$LOG"; then
        echo "test: FAIL - fb bytes exceeded the 4 MiB budget (4194304 bytes, fb separate)"
        status=1
    fi
    return 0
}
check_common

if ! grep -q "\[os\] kernel" "$LOG"; then
    echo "test: FAIL - kernel banner missing from $LOG"
    status=1
fi

if ! grep -q "ready. Type" "$LOG"; then
    echo "test: FAIL - shell ready banner missing from $LOG"
    status=1
fi

if ! grep -q "^> clear$" "$LOG"; then
    echo "test: FAIL - 'clear' keystrokes were not echoed at the prompt"
    status=1
fi

if ! grep -q "KERNEL.ELF" "$LOG"; then
    echo "test: FAIL - ls did not show KERNEL.ELF (8.3 name) in $LOG"
    status=1
fi

if ! grep -q "hello from the ESP" "$LOG"; then
    echo "test: FAIL - cat demo.txt output missing from $LOG"
    status=1
fi
if ! awk '/^> cat jp\.txt$/{st=1; next} st==1 && /^日本語テスト$/{st=2; next} st==2 && /^こんにちは$/{st=3; next} st==3 && /^> /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - kernel shell 'cat jp.txt' did not print the UTF-8 lines in order"
    status=1
fi

if ! grep -Eq "^date: 20" "$LOG"; then
    echo "test: FAIL - no 'date: 20xx-...' line in $LOG"
    status=1
fi

if ! awk '/^> help$/{c=NR} /^commands:/{if (c && NR > c) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - help did not print the command list"
    status=1
fi

if ! awk '/^> version$/{c=NR} /^os 0\.1\.0/{if (c && NR > c) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - version did not print 'os 0.1.0'"
    status=1
fi

if ! awk '/^> ls efi\/boot$/{c=NR} /BOOTX64\.EFI/{if (c && NR > c) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - ls EFI/BOOT did not show BOOTX64.EFI"
    status=1
fi

if ! awk '/^> cat no-such-file$/{c=NR} /^cat: no such file/{if (c && NR > c) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - cat of a missing file did not report 'cat: no such file'"
    status=1
fi

if ! awk '/^> run no-such-file$/{c=NR} /^run: no such file/{if (c && NR > c) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - run of a missing file did not report 'run: no such file'"
    status=1
fi

if ! awk '/^> bogus$/{c=NR} /^unknown command: .bogus./{if (c && NR > c) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - unknown command was not rejected with 'unknown command'"
    status=1
fi

if ! awk '/^> cat \/demo.txt$/{c=NR} /hello from the ESP/{if (c && NR > c) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - cat with a leading slash did not read demo.txt"
    status=1
fi

if ! awk '/^> crash (panic|fault)$/ { allow=1; next } /EXCEPTION|KERNEL PANIC/ { if (!allow) bad=1 } END { exit bad ? 1 : 0 }' "$LOG"; then
    echo "test: FAIL - kernel took an exception or panic (see $LOG)"
    status=1
fi

if ! grep -q "hello from user mode" "$LOG"; then
    echo "test: FAIL - no user-mode sys_write output in $LOG"
    status=1
fi

if ! awk '/hello from user mode/{c=NR} /^up /{if (c && NR > c) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - shell did not survive the user-mode run (no 'up' after it)"
    status=1
fi

if ! awk '/^> run probe\.elf$/{cmd=NR} /^run: loaded .probe\.elf./{if (cmd && NR > cmd) loaded=NR} /^probe: no leak$/{if (loaded && NR > loaded) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - probe.elf did not print 'probe: no leak' after run: loaded"
    status=1
fi

if grep -q "probe: LEAK" "$LOG"; then
    echo "test: FAIL - probe.elf leaked supervisor bytes (probe: LEAK)"
    status=1
fi
if grep -q '^probe: netcfg FAIL$' "$LOG"; then
    echo "test: FAIL - probe.elf net_config ABI validation failed"
    status=1
fi
if grep -q '^probe: netmac FAIL$' "$LOG"; then
    echo "test: FAIL - probe.elf SYS_NET_MAC pointer/ABI validation failed"
    status=1
fi
if grep -q '^probe: tcp FAIL$' "$LOG"; then
    echo "test: FAIL - probe.elf TCP socket ABI validation failed"
    status=1
fi
if grep -q '^probe: meta FAIL$' "$LOG"; then
    echo "test: FAIL - probe.elf metadata ABI (statx/fstatx/utime/fs_info) validation failed"
    status=1
fi
if grep -q '^probe: abi FAIL$' "$LOG"; then
    echo "test: FAIL - probe.elf ABI extension (73-78) pointer/fd validation failed"
    status=1
fi

if [ "$SHARD" = kern ]; then
if ! awk '/^> run HELLO_SDK\.ELF$/{cmd=NR; loaded=0; argc=0; argv=0; ppid=0; rnd=0; done=0} /^run: loaded .HELLO_SDK\.ELF./{if (cmd) loaded=NR} /^hello-sdk: argc=1$/{if (loaded && NR > loaded) argc=NR} /^hello-sdk: argv\[0\]=HELLO_SDK\.ELF$/{if (argc && NR > argc) argv=NR} /^hello-sdk: pid=[0-9]+ ppid=0$/{if (argv && NR > argv) ppid=NR} /^hello-sdk: getrandom ok$/{if (ppid && NR > ppid) rnd=NR} /^hello-sdk: done$/{if (rnd && NR > rnd) done=NR} /^> /{if (done && NR > done) ok++} END{exit ok>=2?0:1}' "$LOG"; then
    echo "test: FAIL - hello-sdk.elf did not print argc/argv/pid/ppid/getrandom/done markers in both runs"
    status=1
fi

if ! awk '/^> run echo\.elf$/{cmd=NR; loaded=0} /^run: loaded .echo\.elf./{if (cmd) loaded=NR} /^hello$/{if (loaded && NR > loaded) echoed=NR} /^> /{if (echoed && NR > echoed) prompt=1} END{exit (cmd && loaded && echoed && prompt)?0:1}' "$LOG"; then
    echo "test: FAIL - echo.elf did not print 'hello' and return to the prompt in order"
    status=1
fi

# The measured `run echo.elf` must print exactly one hello between its
# `run: loaded` line and the next prompt (ECHO is cleared for this program).
if ! awk '/^> run echo\.elf$/{runs++; cmd=(runs==2); loaded=0; hellos=0; done=0} /^run: loaded .echo\.elf./{if (cmd) loaded=NR} /^hello$/{if (cmd && loaded && NR > loaded) hellos++} /^> /{if (cmd && loaded && hellos==1) done=1} END{exit done?0:1}' "$LOG"; then
    echo "test: FAIL - measured run echo.elf did not print exactly one hello"
    status=1
fi

if ! awk '/^> run echo\.elf$/{cmd=NR; loaded=0} /^run: loaded .echo\.elf./{if (cmd) loaded=NR} /^hello$/{if (loaded && NR > loaded) echoed=NR} /^> /{if (echoed && NR > echoed) done=NR} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); if (!done) before=v; else if (!after) after=v} END{exit (done && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed around the interactive echo.elf run"
    status=1
fi

if ! awk '/^> run heap\.elf$/{cmd=NR; loaded=0} /^run: loaded .heap\.elf./{if (cmd) loaded=NR} /^heap: ok$/{if (loaded && NR > loaded) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - heap.elf did not print 'heap: ok' after run: loaded"
    status=1
fi

if ! awk '/^> run heap\.elf$/{cmd=NR; loaded=0; runs++} /^run: loaded .heap\.elf./{if (cmd) loaded=NR} /^heap: ok$/{if (loaded && runs>=2) done_ok=NR} /^> /{if (done_ok && NR > done_ok) done=NR} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); if (!done) before=v; else if (!after) after=v} END{exit (done && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed around the measured heap.elf run"
    status=1
fi

if ! awk '/^> run fdtest\.elf$/{cmd=NR; loaded=0} /^run: loaded .fdtest\.elf./{if (cmd) loaded=NR} /^fdtest: ok$/{if (loaded && NR > loaded) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - fdtest.elf did not print 'fdtest: ok' after run: loaded"
    status=1
fi

if ! awk '/^> run fdtest\.elf$/{cmd=NR; loaded=0; runs++} /^run: loaded .fdtest\.elf./{if (cmd) loaded=NR} /^fdtest: ok$/{if (loaded && runs>=2) done_ok=NR} /^> /{if (done_ok && NR > done_ok) done=NR} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); if (!done) before=v; else if (!after) after=v} END{exit (done && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed around the measured fdtest.elf run"
    status=1
fi

# winsz: TIOCGWINSZ reports the 160x50 cell grid, then the VT subset draws a
# box (its escape bytes stay in the serial log) and prints the ready line.
if ! awk '/^> run winsz\.elf$/{cmd=NR; loaded=0; size=0; ok=0} /^run: loaded .winsz\.elf./{if (cmd) loaded=NR} /^winsz: 160x50$/{if (loaded && NR > loaded) size=NR} /^winsz: vt ok$/{if (size && NR > size) ok=NR} /^> /{if (ok && NR > ok) done=1} END{exit done?0:1}' "$LOG"; then
    echo "test: FAIL - winsz.elf did not report 160x50, draw its box and print 'winsz: vt ok' in order"
    status=1
fi

if grep -q "winsz: FAIL" "$LOG"; then
    echo "test: FAIL - winsz reported a failing check"
    status=1
fi

# fbtest: SYS_FB_INFO reports the real GOP mode (the same 1280x800 console as
# winsz) and ring 3 can write through the USER framebuffer mapping.
if ! awk '/^> run fbtest\.elf$/{cmd=NR; loaded=0; size=0} /^run: loaded .fbtest\.elf./{if (cmd) loaded=NR} /^fb: 1280x800$/{if (loaded && NR > loaded) size=NR} /^fb: map ok$/{if (size && NR > size) okn++} END{exit okn>=2?0:1}' "$LOG"; then
    echo "test: FAIL - fbtest.elf did not report 1280x800 and 'fb: map ok' twice in order"
    status=1
fi

if grep -q '^fb: FAIL' "$LOG"; then
    echo "test: FAIL - fbtest reported a failing check"
    status=1
fi

# inputtest: the QEMU monitor injects a 20/10 mouse move and left button;
# IRQ12 must decode them (AUX bit, y-down convention) into SYS_INPUT events.
# The second phase blocks in SYS_INPUT (flags 0) until another move arrives.
if ! awk '/^> run inputtest\.elf$/{cmd=NR; loaded=0; st=0} /^run: loaded .inputtest\.elf./{if (cmd) loaded=NR} /^input: mouse 20 10 1$/{if (loaded && NR > loaded) st=1} /^input: wait$/{if (st==1) st=2} /^input: blocking 7 4$/{if (st==2) st=3} /^input: ok$/{if (st==3) {okn++; st=0}} END{exit okn>=2?0:1}' "$LOG"; then
    echo "test: FAIL - inputtest.elf did not report mouse -> wait -> blocking 7 4 -> ok twice in order"
    status=1
fi

if grep -q '^input: FAIL' "$LOG"; then
    echo "test: FAIL - inputtest reported a failing check"
    status=1
fi

if ! awk '/^> run spin_a\.elf spin_b\.elf$/{cmd=NR; loaded=0; done_a=0; done_b=0; prompt=0} /^run: loaded .spin_a\.elf./{if (cmd) loaded++} /^run: loaded .spin_b\.elf./{if (cmd) loaded++} /^spin A done$/{if (loaded>=2) done_a=1} /^spin B done$/{if (loaded>=2) done_b=1} /^> /{if (cmd && done_a && done_b) prompt=1} END{exit (cmd && loaded>=2 && done_a && done_b && prompt)?0:1}' "$LOG"; then
    echo "test: FAIL - spin_a/spin_b did not both load, finish and return to the prompt in order"
    status=1
fi

if ! awk '/^> run spin_a\.elf spin_b\.elf$/{inrun=1; seq=""; next} inrun && /^A$/{seq=seq "A"; next} inrun && /^B$/{seq=seq "B"} END{exit (index(seq,"AB") && index(seq,"BA"))?0:1}' "$LOG"; then
    echo "test: FAIL - spin markers did not interleave (no A->B and B->A transition)"
    status=1
fi

if ! awk '/^> run spin_a\.elf spin_b\.elf$/{runs++; loaded=0; done_a=0; done_b=0; done=0} /^run: loaded .spin_a\.elf./{if (runs) loaded++} /^run: loaded .spin_b\.elf./{if (runs) loaded++} /^spin A done$/{if (loaded>=2) done_a=1} /^spin B done$/{if (loaded>=2) done_b=1} /^> /{if (runs>=2 && done_a && done_b) done=NR} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); if (!done) before=v; else if (!after) after=v} END{exit (done && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed around the measured spin multi-run"
    status=1
fi

if ! grep -q "^up " "$LOG"; then
    echo "test: FAIL - no 'up <secs>' line: uptime produced no output"
    status=1
fi

if ! awk '/^> clear$/{c=NR} /^up /{if (c && NR > c) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - no uptime output after the clear line"
    status=1
fi

if ! awk '/^frames:.* free [0-9]+,/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); if (n==0) first=v; else if (v != first) bad=1; n++} END{exit (n>=3 && !bad)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count did not return after run/exit (frame leak)"
    status=1
fi

if ! grep -q "process: fault" "$LOG"; then
    echo "test: FAIL - ring-3 crash did not log 'process: fault'"
    status=1
fi

if ! awk '/process: fault/{c=NR} /^alive$/{if (c && NR > c) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - shell did not survive the ring-3 fault (no 'alive' after it)"
    status=1
fi

if ! awk '/^> run panic\.elf$/{cmd=NR; loaded=0; msg=0; st=0} /^run: loaded .panic\.elf./{if (cmd) loaded=1} /^panic$/{if (loaded) msg=NR} /^run: .panic\.elf. exited with status 101$/{if (msg && NR > msg) st=NR} /^> /{if (st && NR > st) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - panic.elf did not print 'panic', report 'exited with status 101' and return to the prompt in order"
    status=1
fi

if ! awk '/^> /{inrun = ($0 ~ /^> run (hello|fdtest)\.elf$/); if (inrun) seen++} inrun && /exited with status/{bad=1} END{exit (seen>=2 && !bad)?0:1}' "$LOG"; then
    echo "test: FAIL - a clean exit (hello.elf/fdtest.elf) printed 'exited with status' or was not run"
    status=1
fi

if ! awk '/^> run crash\.elf$/{c=1} c && /^run: .crash\.elf. exited with status 142$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - crash.elf did not report 'exited with status 142' (128 + page fault)"
    status=1
fi

# Starvation fix: spin_b must finish while echo is still blocked on stdin
# (the line is typed only after `spin B done`), then echo prints it. Checked
# for every `run echo.elf spin_b.elf` (warm-up and measured).
if ! awk '/^> run echo\.elf spin_b\.elf$/{cmd=NR; doneb=0; echoed=0; runs++; next} cmd && /^spin B done$/{doneb=NR} /^ok2$/{if (cmd) { if (doneb) echoed=NR; else bad=1 }} /^> /{if (cmd && echoed && NR > echoed) {ok++; cmd=0}} END{exit (runs>=2 && ok==runs && !bad)?0:1}' "$LOG"; then
    echo "test: FAIL - echo.elf blocked on stdin starved spin_b.elf (or never echoed 'ok2' after 'spin B done')"
    status=1
fi

if ! awk '/^> run sleep\.elf$/{cmd=NR; seen=0; runs++; next} cmd && /^sleep: ok$/{seen=NR} /^> /{if (cmd && seen && NR > seen) {ok++; cmd=0}} END{exit (runs>=2 && ok==runs)?0:1}' "$LOG"; then
    echo "test: FAIL - sleep.elf did not print 'sleep: ok' before the prompt returned"
    status=1
fi

if ! awk '/^> run sleep\.elf spin_a\.elf$/{cmd=NR; s=0; a=0; runs++; next} cmd && /^sleep: ok$/{s=NR} cmd && /^spin A done$/{a=NR} /^> /{if (cmd && s && a) {ok++}; cmd=0} END{exit (runs>=2 && ok==runs)?0:1}' "$LOG"; then
    echo "test: FAIL - sleep.elf + spin_a.elf did not both finish before the prompt returned"
    status=1
fi

# spawn/wait: args.elf sees argc=3 and its argv, and spawnt reports the SAME
# pid as the child it reaped with status 7; the orphaned sleep.elf child
# finishes before the prompt returns. Checked for the warm-up and measured run.
if ! awk '/^> run spawnt\.elf$/{cmd=NR; st=0; n=0; runs++; next} cmd && /^args: pid=[0-9]+ argc=3$/{split($0,a,/[= ]/); n=a[3]; st=1; next} cmd && st==1 && /^args\.elf$/{st=2; next} cmd && st==2 && /^foo$/{st=3; next} cmd && st==3 && /^bar$/{st=4; next} cmd && st==4 && /^spawntest: child pid=[0-9]+ status=7$/{split($0,b,/[= ]/); if (b[4]==n) st=5; next} cmd && st==5 && /^spawntest: ok$/{st=6; next} cmd && st==6 && /^sleep: ok$/{st=7; next} /^> /{if (cmd && st==7) ok++; cmd=0} END{exit (runs>=2 && ok==runs)?0:1}' "$LOG"; then
    echo "test: FAIL - spawntest did not show args (argc=3, args.elf/foo/bar), matching child pid with status 7, 'spawntest: ok' and the orphan's 'sleep: ok' in order"
    status=1
fi

if grep -q "spawntest: FAIL" "$LOG"; then
    echo "test: FAIL - spawntest reported a failing check"
    status=1
fi

fi
# Boot order: banner -> init line -> sh greeting -> `$ ` -> the auto-started
# session's `echo booted` -> `exit` -> the kernel's ready banner -> `> `.
if ! awk '/^\[os\] kernel 0\.1\.0 up/{st=1; next} st==1 && /^\[os\] init: starting sh\.elf$/{st=2; next} st==2 && /^sh: type .help. for commands/{st=3; next} st==3 && /^\$ /{st=4} st==4 && /^\$ echo booted$/{st=5; next} st==5 && /^booted$/{st=6; next} st==6 && /^\$ exit$/{st=7; next} st==7 && /ready\. Type/{st=8; next} st==8 && /^> /{st=9} END{exit (st==9)?0:1}' "$LOG"; then
    echo "test: FAIL - boot order was not banner -> init -> sh greeting -> '\$ ' -> echo booted -> exit -> kernel ready -> '> '"
    status=1
fi

# The auto-started sh must not report an exit status (plain `exit`), and the
# kernel `ready` banner is printed exactly once, after it.
if ! awk '/^\[os\] init: starting sh\.elf$/{ini=NR} /^run: .sh\.elf. exited with status/{if (ini && !seen_ready) bad=1} /ready\. Type/{seen_ready=1; n++} END{exit (!bad && n==1)?0:1}' "$LOG"; then
    echo "test: FAIL - the auto-started sh exited with a non-zero status, or the kernel ready banner was not printed exactly once"
    status=1
fi

# --- User-space shell. Session 1 is the warm-up, session 2 the measured one;
# every awk below is scoped to the measured session (`ins`: between the second
# `> run sh.elf` and the next kernel prompt). sh's output lines start at a line
# start because sh echoes its own Enter.
SHS='/^> run sh\.elf$/{runs++; ins=(runs==2); next} /^> /{ins=0}'

# Guest scripts: the child sh's transcript is `$ line` like the interactive
# one, and the done marker appears at EOF. `tests/write.sh` runs in both the
# warm-up and the measured session, so one marker exists per session.
if [ "$SHARD" = fs ]; then
if ! grep -q '^sh: script tests/write.sh done$' "$LOG"; then
    echo "test: FAIL - sh: the guest write script did not print its done marker"
    status=1
fi

fi
if [ "$SHARD" = sh ]; then
# The script file is on fd >= 3, so a stdin reader inside a script must read
# the console: the host types `zz` at `$ echo.elf` and the next script line
# must still run. If the script's fd leaked into fd 0, echo.elf would consume
# the rest of the script instead.
if ! awk '/^\$ echo stdin-probe$/{st=1; next}
          st==1 && /^stdin-probe$/{st=2; next}
          st==2 && /^\$ echo\.elf$/{st=3; next}
          st==3 && /^zz$/{st=4; next}
          st==4 && /^\$ echo after-stdin$/{st=5; next}
          st==5 && /^after-stdin$/{st=6; next}
          st==6 && /^sh: script tests\/stdin\.sh done$/{ok=1}
          END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: a stdin reader in a script did not read the console (script content leaked into fd 0?)"
    status=1
fi

# PS/2 echo and Backspace: `ecx` + Backspace + `ho ps2ok` must execute
# `echo ps2ok`; the raw transcript contains the erase sequence, and the
# command's output proves the line is exactly right.
if ! grep -Fq "$(printf 'ecx\b \bho ps2ok')" "$LOG"; then
    echo "test: FAIL - sh: PS/2 Backspace did not erase the typed 'X' in the echoed line"
    status=1
fi
if ! awk "$SHS"' ins && /^ps2ok$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: PS/2 typing/Backspace did not execute 'echo ps2ok'"
    status=1
fi

fi
if [ "$SHARD" = sh ]; then
if ! awk "$SHS"' ins && /^\$ echo hi$/{c=NR} ins && c && NR>c && /^hi$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'echo hi' did not print 'hi'"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ pid$/{c=NR} ins && c && NR==c+1 && /^[0-9]+$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'pid' did not print a number"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ help$/{c=NR} ins && c && NR>c && /^builtins:/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'help' did not list the builtins"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ hello$/{c=NR} ins && c && NR>c && /^hello from user mode$/{h=NR} ins && h && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'hello' did not run hello.elf and return to the prompt"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ args x y$/{st=1; next} ins && st==1 && /^args: pid=[0-9]+ argc=3$/{st=2; next} ins && st==2 && /^args$/{st=3; next} ins && st==3 && /^x$/{st=4; next} ins && st==4 && /^y$/{st=5; next} ins && st==5 && /^sh: args: exited with status 7$/{st=6; next} ins && st==6 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'args x y' did not show argc=3, args/x/y, 'exited with status 7' and a prompt in order"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ nosuch$/{c=NR} ins && c && NR>c && /^sh: nosuch: not found$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'nosuch' was not reported as 'not found'"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ panic$/{st=1; next} ins && st==1 && /^panic$/{st=2; next} ins && st==2 && /^sh: panic: exited with status 101$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'panic' did not print 'panic' then 'exited with status 101' and a prompt"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ echo\.elf$/{st=1; next} ins && st==1 && /^zz$/{st=2; next} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: echo.elf did not echo the typed 'zz' (child must own stdin) and return to the prompt"
    status=1
fi

# ls/cat as external programs. Each block is scoped from the command line to
# the next prompt.
if ! awk "$SHS"' ins && /^\$ ls$/{c=1; next} ins && c && /^\$ /{c=0} c && /^KERNEL\.ELF +[0-9]+$/{k=1} c && /^DEMO\.TXT +73$/{d=1} c && /^EFI +<DIR>$/{e=1} END{exit (k && d && e)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ls' did not list KERNEL.ELF, 'DEMO.TXT 73' and 'EFI <DIR>'"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ ls efi\/boot$/{c=1; next} ins && c && /^\$ /{c=0} c && /^BOOTX64\.EFI +[0-9]+$/{ok=1} c && /^(\.|\.\.) /{bad=1} END{exit (ok && !bad)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ls efi/boot' did not list BOOTX64.EFI (or listed . / ..)"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ ls demo\.txt$/{c=1; n=0; next} ins && c && /^\$ /{c=0} c{n++} c && /^DEMO\.TXT +73$/{ok=1} END{exit (ok && n==1)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ls demo.txt' did not print exactly the single 'DEMO.TXT 73' entry"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ ls nosuch$/{st=1; next} ins && st==1 && /^ls: nosuch: not found$/{st=2; next} ins && st==2 && /^sh: ls: exited with status 1$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ls nosuch' did not print 'ls: nosuch: not found' then 'exited with status 1'"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ cat demo\.txt$/{st=1; next} ins && st==1 && /^hello from the ESP/{st=2} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'cat demo.txt' did not print 'hello from the ESP' and return to the prompt"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ cat nosuch$/{st=1; next} ins && st==1 && /^cat: nosuch: not found$/{st=2; next} ins && st==2 && /^sh: cat: exited with status 1$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'cat nosuch' did not print 'cat: nosuch: not found' then 'exited with status 1'"
    status=1
fi

# User heap allocator: all numbered checks pass; an impossible allocation
# (`malloct oom`) panics through the default alloc-error path, status 101.
if ! awk "$SHS"' ins && /^\$ malloct$/{st=1; next} ins && st==1 && /^malloc: ok$/{st=2; next} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'malloct' did not print 'malloc: ok' and return to the prompt"
    status=1
fi

if grep -q "malloc: FAIL" "$LOG"; then
    echo "test: FAIL - malloct reported a failing check"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ malloct oom$/{st=1; next} ins && st==1 && /^panic$/{st=2; next} ins && st==2 && /^sh: malloct: exited with status 101$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'malloct oom' did not panic with 'exited with status 101' (alloc-error path)"
    status=1
fi

# Time syscalls: `date` has the kernel built-in's format with a plausible
# year; `uptime` before/after `sleep 50` must strictly increase (compared
# numerically). The user `date` is not compared with the kernel built-in's
# date part: a run that straddles UTC midnight would flake.
if ! awk "$SHS"' ins && /^\$ date$/{c=NR} ins && c && NR==c+1 && /^date: 20[0-9][0-9]-[01][0-9]-[0-3][0-9] [0-2][0-9]:[0-5][0-9]:[0-5][0-9]$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'date' did not print 'date: YYYY-MM-DD HH:MM:SS'"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ uptime$/{n++; c=NR; next} ins && c && NR==c+1 && /^up [0-9]+\.[0-9][0-9] s$/{v[n]=$2+0; got[n]=1} ins && n==1 && /^sleep: ok$/{s=1} END{exit (got[1] && got[2] && s && v[2] > v[1])?0:1}' "$LOG"; then
    echo "test: FAIL - sh: the second 'uptime' (after 'sleep 50') was not strictly greater than the first"
    status=1
fi

# yield: the parent (P) and child (C) alternate without a timer tick, 20
# markers each, then `yield: ok`.
if ! awk "$SHS"' ins && /^\$ yieldt$/{y=1; seq=""; next} ins && y && /^[PC]$/{seq=seq $0} ins && y && /^yield: ok$/{ok=1; y=0} END{exit (ok && index(seq,"PC") && index(seq,"CP") && length(seq)==40)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'yieldt' did not alternate P/C (20 each) and print 'yield: ok'"
    status=1
fi

if grep -q "yield: FAIL" "$LOG"; then
    echo "test: FAIL - yieldt reported a failing check"
    status=1
fi

# --- Japanese UTF-8 display/input and kana IME (warm-up + measured sh) ---
sh_expect 1 "kana" '^kana: off$'
sh_expect 3 "kana" '^kana: off$'
sh_expect 1 "kana bogus" '^sh: kana: usage: kana'
sh_expect 1 "kana | cat" '^sh: kana: builtin cannot be used in a pipeline$'
sh_expect 1 "echo 日本語テスト" '^日本語テスト$'
sh_expect 1 "echo こんにちは" '^こんにちは$'
sh_expect 1 "cat jp.txt" '^日本語テスト$' '^こんにちは$'
sh_expect 1 "ls jp.txt" '^JP\.TXT +35$'
sh_expect 1 "cat /tmp/jp2.txt" '^こんにちは$'
sh_expect 1 "sh /tmp/knotty.sh < demo.txt" '^\$ kana$' '^sh: kana: not a tty$' '^sh: script /tmp/knotty\.sh done$' '^sh: sh: exited with status 1$'
sh_expect 1 "kana on" '^kana: on$'
sh_expect 1 "kana off" '^kana: off$'
sh_expect 2 "kana off" '^kana: off$'
sh_expect 1 "echo ascii-after-kana-off" '^ascii-after-kana-off$'
sh_expect 1 "echo serial-ime-off" '^serial-ime-off$'
sh_expect 1 "echo serial-off-by-kana" '^serial-off-by-kana$'

# Shell vars/loops, UTF-8 filenames (tmpfs + FAT LFN), and text tools from
# tests/jptools.sh (warm-up + measured; the script cleans everything up).
sh_expect 1 'echo "var $x"' '^var 日本語$'
sh_expect 1 "mkdir /tmp/日本語"
sh_expect 1 "ls /tmp/日本語" '^あ\.txt +16$' '^ファイル\.txt +19$'
sh_expect 1 "cat /tmp/日本語/ファイル.txt" '^日本語テスト$'
sh_expect 1 "cp /tmp/日本語/あ.txt /tmp/日本語/コピー.txt"
sh_expect 1 "mv /tmp/日本語/コピー.txt /tmp/日本語/移動.txt" '^mv: copy.unlink ok$'
sh_expect 1 "cat /tmp/日本語/移動.txt" '^こんにちは$'
sh_expect 1 "grep こんにちは /tmp/日本語/あ.txt" '^こんにちは$'
sh_expect 1 "head -n 1 /tmp/日本語/ファイル.txt" '^日本語テスト$'
sh_expect 1 "tail -n 1 /tmp/日本語/あ.txt" '^こんにちは$'
sh_expect 1 "sort jp.txt" '^こんにちは$' '^日本語テスト$'
sh_expect 1 "uniq jp.txt" '^日本語テスト$' '^こんにちは$'
sh_expect 1 "wc /tmp/日本語/あ.txt" '^1 1 16 /tmp/日本語/あ\.txt$'
sh_expect 1 "find /tmp/日本語 -name '?.txt'" '^/tmp/日本語/あ\.txt$'
sh_expect 1 'ls /tmp/日本語/?.txt' '^あ\.txt +16$'
sh_expect 1 "mkdir 日本語"
sh_expect 1 "ls 日本語" '^ファイル\.txt +16$'
sh_expect 1 "cat 日本語/ファイル.txt" '^こんにちは$'
sh_expect 1 "mv 日本語/コピー.txt 日本語/移動.txt" '^mv: copy.unlink ok$'
sh_expect 1 "cat 日本語/移動.txt" '^こんにちは$'
if ! awk "$SHS"' ins && /^for あ$/{a=1} ins && /^for い$/{i=1} ins && /^for う$/{u=1} END{exit (a&&i&&u)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: Japanese for-loop outputs were missing from the measured session"
    status=1
fi
if [ "$(grep -c '^jptools: done$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: jptools script did not run to completion in warm-up and measured sessions"
    status=1
fi

# Kana-composed PS/2 lines (measured session): ttyt canon echoes the typed
# UTF-8 line and prints the returned bytes.
if ! awk "$SHS"' ins && /^にほんご かんじ がっこう しゃいん ん こーひ$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: PS/2 kana IME did not echo 'にほんご かんじ がっこう しゃいん ん こーひ'"
    status=1
fi
if ! awk "$SHS"' ins && /^ttyt: canon line にほんご かんじ がっこう しゃいん ん こーひ$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: PS/2 kana IME did not return the composed UTF-8 line"
    status=1
fi
# Wide-char Backspace: かんじ + BS (wide erase echo) + き -> かんき.
kana_erase_echo=$(printf 'かんじ\b\b \bき')
if [ "$(grep -F -c -- "$kana_erase_echo" "$LOG" 2>/dev/null || true)" -lt 2 ]; then
    echo "test: FAIL - sh: PS/2 kana wide Backspace did not echo the 2-column erase sequence"
    status=1
fi
if ! awk "$SHS"' ins && /^ttyt: canon line かんき$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: PS/2 kana wide Backspace did not remove the whole じ scalar"
    status=1
fi
# Pending prefix Backspace (k + BS cancels pending; a -> あ).
if ! awk "$SHS"' ins && /^ttyt: canon line あ$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: PS/2 kana pending-prefix Backspace did not cancel 'k' (expected line 'あ')"
    status=1
fi
# Standalone n at end of line commits ん on Enter.
if ! awk "$SHS"' ins && /^ttyt: canon line ほん$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: PS/2 kana standalone n + Enter did not return 'ほん'"
    status=1
fi
# PS/2 Ctrl+Space toggle (warm-up + measured sh). `kana status` is queried
# over serial (serial bypasses the IME); occurrence 1 is on, 2..5 are off.
sh_expect 1 "kana status" '^kana: on$'
sh_expect 2 "kana status" '^kana: off$'
sh_expect 3 "kana status" '^kana: off$'
sh_expect 4 "kana status" '^kana: off$'
sh_expect 5 "kana status" '^kana: off$'
sh_expect 6 "kana status" '^kana: on$'
sh_expect 7 "kana status" '^kana: off$'
sh_expect 8 "kana status" '^kana: on$'
sh_expect 9 "kana status" '^kana: off$'
sh_expect 10 "kana status" '^kana: off$'
sh_expect 1 "echo a b" '^a b$'
sh_expect 2 "echo a b" '^a b$'
sh_expect 3 "echo a b" '^a b$'
for ctrl_line in 'にほんご' 'abc' '日本語' 'aあ' 'がっこう' 'xyz' 'xあ' 'しゃいん' 'qwe'; do
    if ! awk -v line="$ctrl_line" "$SHS"' ins && $0 == "ttyt: canon line " line {ok=1} END{exit ok?0:1}' "$LOG"; then
        echo "test: FAIL - sh: Ctrl+Space/PS/2 IME test did not return 'ttyt: canon line $ctrl_line'"
        status=1
    fi
done
if [ "$(grep -c '^ttyt: canon line にほんご かんじ がっこう しゃいん ん こーひ ほん 123 ABC 日本語$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: serial IME did not return the romaji line in warm-up and measured sessions"
    status=1
fi
if [ "$(grep -c '^ttyt: canon line い$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: serial IME pending Backspace did not return 'い' in warm-up and measured sessions"
    status=1
fi

# commit on Enter (line continues with x), candidate cycling, Backspace/Esc
# cancel restore, longest-match leftovers, literal space, shell execution.
for utf8_line in '日本語x' '感じ' 'あ日本語' '今日は' '漢字 日本語'; do
    if ! awk -v line="$utf8_line" "$SHS"' ins && $0 == "ttyt: canon line " line {ok=1} END{exit ok?0:1}' "$LOG"; then
        echo "test: FAIL - sh: canonical kana conversion did not return 'ttyt: canon line $utf8_line'"
        status=1
    fi
done
if [ "$(grep -c '^ttyt: canon line かんじ$' "$LOG")" -ne 4 ]; then
    echo "test: FAIL - sh: Backspace/ESC conversion cancel did not return 'かんじ' in both warm-up and measured sessions"
    status=1
fi
if [ "$(grep -c '^日本語$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: converted 'echo 日本語' output was missing from warm-up/measured sessions"
    status=1
fi
# Canonical UTF-8 erase via serial (warm-up + measured): echo contains the
# clean wide erase bytes and ttyt returns aあb.
utf8_erase_echo=$(printf 'aあ漢\b\b \bb')
if [ "$(grep -F -c -- "$utf8_erase_echo" "$LOG" 2>/dev/null || true)" -lt 2 ]; then
    echo "test: FAIL - sh: canonical UTF-8 erase did not echo the 2-column erase sequence"
    status=1
fi
if ! awk "$SHS"' ins && /^ttyt: canon line aあb$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: canonical UTF-8 erase did not return the expected line 'aあb'"
    status=1
fi

# Wave 1 shell UX: stderr redirection (2>/2>>, attached/spaced, external,
# builtin, per-stage pipeline), forked builtin/function pipeline stages, and
# child-only side effects (run via tests/wave1.sh in warm-up + measured).
if [ "$(grep -c '^w1: ok$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: wave1 script did not finish in warm-up and measured sessions"
    status=1
fi
sh_expect 1 "base64 nosuch 2> /tmp/w1.err" '^sh: base64: exited with status 1$'
sh_expect 1 'echo w1-stderr-status-$?' '^w1-stderr-status-1$'
sh_expect 1 "cat /tmp/w1.err" '^base64: nosuch: not found$'
sh_expect 1 "base64 nosuch 2>>/tmp/w1.err" '^sh: base64: exited with status 1$'
sh_expect 2 "cat /tmp/w1.err" '^base64: nosuch: not found$' '^base64: nosuch: not found$'
sh_expect 1 "base64 nosuch 2>/tmp/w1.err2 > /tmp/w1.out" '^sh: base64: exited with status 1$'
sh_expect 1 "cat /tmp/w1.out"
sh_expect 1 "cat /tmp/w1.err2" '^base64: nosuch: not found$'
sh_expect 1 "echo w1-builtin-stderr 2> /tmp/w1.err3" '^w1-builtin-stderr$'
sh_expect 1 "wc /tmp/w1.err3" '^0 0 0 /tmp/w1\.err3$'
sh_expect 1 "echo hello | grep hello" '^hello$'
sh_expect 1 "echo hello | wc" '^1 1 6$'
sh_expect 1 "echo a b c | wc" '^1 3 6$'
sh_expect 1 "echo hello | grep hello | wc" '^1 1 6$'
sh_expect 1 "cat /tmp/w1.f | wc" '^1 1 6$'
sh_expect 1 "echo hi | grep missing" '^sh: grep: exited with status 1$'
sh_expect 1 'echo w1-pipe-fail-$?' '^w1-pipe-fail-1$'
sh_expect 1 "f1 | grep w1-func-pipe" '^w1-func-pipe$'
sh_expect 1 "echo w1-func-cat | f2" '^w1-func-cat$'
sh_expect 1 "f3 2> /tmp/w1.fe" '^sh: base64: exited with status 1$'
sh_expect 1 "cat /tmp/w1.fe" '^base64: nosuch: not found$'
sh_expect 1 'echo w1-var-$W1V' '^w1-var-$'
sh_expect 1 "cat /tmp/w1.pwd" '^/tmp/w1cd$'
sh_expect 1 "base64 nosuch 2> /tmp/w1.pe | wc" '^0 0 0$'
sh_expect 1 "cat /tmp/w1.pe" '^base64: nosuch: not found$'
sh_expect 1 "echo hello | base64 nosuch 2> /tmp/w1.pe2" '^sh: base64: exited with status 1$'
sh_expect 1 "cat /tmp/w1.pe2" '^base64: nosuch: not found$'

# Script EOF exit status (warm-up + measured): false -> 1 with done marker,
# explicit exit 7 wins without done marker, comment-only/true exit 0 silently.
sh_expect 1 'echo w1-script-false-$?' '^w1-script-false-1$'
sh_expect 1 'echo w1-script-exit-$?' '^w1-script-exit-7$'
sh_expect 1 'echo w1-script-empty-$?' '^w1-script-empty-0$'
sh_expect 1 'echo w1-script-true-$?' '^w1-script-true-0$'
if [ "$(grep -c '^sh: script /tmp/sexit\.sh done$' "$LOG")" -ne 0 ]; then
    echo "test: FAIL - sh: explicit exit 7 script printed a done marker"
    status=1
fi
if [ "$(grep -c '^sh: sh: exited with status 7$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: explicit exit 7 script did not report status 7 in warm-up and measured"
    status=1
fi

# Kernel canonical editing + history on the shell prompt and ttyt canon
# (measured sh session): PS/2 arrows/Home/End/Delete edit serial prefixes,
# Up/Down recall history and restore the draft; kana IME cursor insertion and
# candidate preservation.
sh_expect 1 "echo hist-first" '^hist-first$'
sh_expect 1 "echo hist-second" '^hist-second$'
if [ "$(grep -c '^draft-ok$' "$LOG")" -ne 1 ]; then
    echo "test: FAIL - sh: Up/Down draft restore did not run 'echo draft-ok'"
    status=1
fi
if [ "$(grep -c '^abcd$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: cursor-edited and history-recalled 'echo abcd' did not both run"
    status=1
fi
if ! awk "$SHS"' ins && /^ttyt: canon line かんxじ$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: canonical kana line edited with a Left arrow did not return 'かんxじ'"
    status=1
fi
if [ "$(grep -c '^ttyt: canon line 感じ$' "$LOG")" -lt 3 ]; then
    echo "test: FAIL - sh: kana candidate did not survive CSI keys and cycle to '感じ'"
    status=1
fi

fi
# Interrupt controllers: ACPI MADT -> local APIC timer (calibrated) + IOAPIC
# keyboard route, PIC masked; never the PIC/PIT fallback under QEMU q35.
if ! grep -Eq '^\[os\] acpi: madt lapic 0x[0-9a-f]+, [1-9][0-9]* ioapic' "$LOG"; then
    echo "test: FAIL - boot log lacks the '[os] acpi: madt lapic ... ioapic' line"
    status=1
fi

if ! grep -Eq '^\[os\] ioapic: id [0-9]+ at 0x[0-9a-f]+, gsi [0-9]+\.\.[0-9]+, all entries masked$' "$LOG"; then
    echo "test: FAIL - boot log lacks the '[os] ioapic: ... all entries masked' line"
    status=1
fi

if ! grep -Eq '^\[os\] apic: lapic id [0-9]+, timer 100 Hz \([0-9]+ counts/tick\)$' "$LOG"; then
    echo "test: FAIL - boot log lacks '[os] apic: lapic id N, timer 100 Hz (C counts/tick)'"
    status=1
fi

# QEMU's APIC timer runs at 1 GHz / 16 = 62.5 MHz, i.e. ~625000 counts per
# 10 ms tick; the PIT-based calibration may be off by a few percent under TCG,
# so only a wide sanity band is asserted.
if ! sed -n 's/^\[os\] apic: lapic id [0-9]*, timer 100 Hz (\([0-9]*\) counts\/tick)$/\1/p' "$LOG" | awk '{c=$1+0} END{exit (c >= 400000 && c <= 900000)?0:1}'; then
    echo "test: FAIL - LAPIC timer calibration is outside the sane band (400000..900000 counts/tick)"
    status=1
fi

if ! grep -Eq '^\[os\] ioapic: irq1 -> gsi [0-9]+ \(pin [0-9]+ of ioapic id [0-9]+\) vector 33, fixed, physical dest [0-9]+,' "$LOG"; then
    echo "test: FAIL - boot log lacks the IOAPIC keyboard route (irq1 -> vector 33)"
    status=1
fi

if ! grep -Eq '^\[os\] serial: rx irq4 -> vector 36$' "$LOG"; then
    echo "test: FAIL - boot log lacks the COM1 receive route ('[os] serial: rx irq4 -> vector 36')"
    status=1
fi

if ! grep -q '^\[os\] irq: apic mode, pic masked' "$LOG" || grep -q 'pic/pit fallback' "$LOG"; then
    echo "test: FAIL - the kernel did not switch to the APIC interrupt path (or fell back to the PIC/PIT)"
    status=1
fi

if grep -q 'unexpected vector' "$LOG"; then
    echo "test: FAIL - an interrupt arrived on a vector with no handler"
    status=1
fi

# `irqs` (kernel shell): timer, keyboard and serial interrupts were really
# delivered through the APIC path, and nothing landed on an unhandled vector.
if ! awk '/^> irqs$/{c=NR} c && NR > c && /^irqs: timer [0-9]+, keyboard [0-9]+, serial [0-9]+, ahci [0-9]+, spurious [0-9]+, unknown [0-9]+$/{if ($3+0 > 0 && $5+0 > 0 && $13+0 == 0) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - 'irqs' did not show timer > 0, keyboard > 0 and unknown 0"
    status=1
fi
if ! awk '/^> irqs$/{c=NR} c && NR > c && /^irqs: timer [0-9]+, keyboard [0-9]+, serial [0-9]+, ahci [0-9]+, spurious [0-9]+, unknown [0-9]+$/{if ($7+0 > 0) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - 'irqs' did not show serial > 0 (COM1 RX interrupts)"
    status=1
fi

# AHCI over MSI: the boot line, and completion interrupts really arrive. In
# QEMU a command completes asynchronously, so (nearly) every command gets an
# MSI. The sh session before the second `irqs` runs thousands of commands (a
# measured run shows ~30000): `cat kernel.elf | wc` and `cp kernel.elf k2.elf`
# alone are 2+2 DMA commands of up to 128 KiB plus the FAT/directory traffic,
# and every create/write/mkdir/rm adds FAT, directory and FLUSH commands. A
# bound of 1000 leaves a 30x margin but fails if most commands were polled.
if ! grep -q '^\[os\] ahci: msi vector 0x40$' "$LOG"; then
    echo "test: FAIL - boot log lacks '[os] ahci: msi vector 0x40'"
    status=1
fi

if grep -q 'ahci: msi not arriving' "$LOG"; then
    echo "test: FAIL - the AHCI MSI stopped arriving (fell back to polling)"
    status=1
fi

if [ "$SHARD" = fs ]; then
if ! awk '/^> irqs$/{n++; next} n==2 && /^irqs: timer [0-9]+, keyboard [0-9]+, serial [0-9]+, ahci [0-9]+, spurious/{if ($9+0 > 1000) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - 'irqs' after the FAT write session did not show ahci > 1000"
    status=1
fi

fi
# Timer rate against the host clock: guest uptime across `uptime; sleep 3000;
# uptime` (typed keys included) must track the host's wall-clock delta between
# the same two prompts within 15% + 0.5 s. A mis-calibrated LAPIC timer
# (e.g. 2x fast) fails; the slack covers 0.1 s prompt polling at both ends and
# TCG scheduling jitter.
if [ "$SHARD" = boot ]; then
if ! awk -v h1="$TIME_H1" -v h2="$TIME_H2" '/^> sleep 3000$/{armed=1; next} /^up [0-9]+\.[0-9][0-9] s$/{if (!armed) prev=$2+0; else if (!t2) t2=$2+0} END{dt=t2-prev; dh=(h2-h1)/1000; exit (armed && t2 && dt >= 3.0 && dt >= dh*0.85-0.5 && dt <= dh*1.15+0.5)?0:1}' "$LOG"; then
    echo "test: FAIL - guest uptime across 'sleep 3000' ($TIME_H1 -> $TIME_H2 host ms) does not track the host clock (timer rate)"
    status=1
fi

fi
if [ "$SHARD" = sh ]; then
# Anonymous mmap (measured sh session): the full check, a touch inside an
# unmapped hole (not-present fault outside every area: err=0x6) and a write to
# a read-only page (protection fault: err=0x7), both killed with status 142.
if ! awk "$SHS"' ins && /^\$ mmapt$/{st=1; next} ins && st==1 && /^mmapt: write from an mmap page$/{st=2; next} ins && st==2 && /^mmap: ok$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'mmapt' did not print the mmap-page write and 'mmap: ok' and return to the prompt"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ mmapt hole$/{st=1; next} ins && st==1 && /^mmapt: touching the hole$/{st=2; next} ins && st==2 && /^process: fault 14 \(page-fault\) err=0x6 cr2=0x[0-9a-f]+/{st=3; next} ins && st==3 && /^sh: mmapt: exited with status 142$/{st=4; next} ins && st==4 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'mmapt hole' did not fault (err=0x6) and exit with status 142"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ mmapt ro$/{st=1; next} ins && st==1 && /^mmapt: writing a read-only page$/{st=2; next} ins && st==2 && /^process: fault 14 \(page-fault\) err=0x7 cr2=0x[0-9a-f]+/{st=3; next} ins && st==3 && /^sh: mmapt: exited with status 142$/{st=4; next} ins && st==4 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'mmapt ro' did not fault (err=0x7) and exit with status 142"
    status=1
fi

if grep -q "mmap: FAIL\|probe: mmap FAIL\|probe: path FAIL\|probe: abi FAIL" "$LOG"; then
    echo "test: FAIL - mmapt or probe reported a failing mmap check"
    status=1
fi

fi
if [ "$SHARD" = kern ]; then
# The measured kernel-shell `run mmapt.elf` (second one): it prints `mmap: ok`
# and the free-frame count after it equals the one before it.
if ! awk '/^> run mmapt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^mmap: ok$/{if (runs==2) done=1} END{exit (done && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed around the measured run mmapt.elf (mmap pages leaked?)"
    status=1
fi

fi
if [ "$SHARD" = sh ]; then
# fork + copy-on-write (measured sh session): the whole forkt check, and the
# kernel-shell run of forkt.elf between two meminfos frees every frame.
if ! awk "$SHS"' ins && /^\$ forkt$/{st=1; next} ins && st==1 && /^fork: ok$/{st=2; next} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'forkt' did not print 'fork: ok' and return to the prompt"
    status=1
fi

if grep -q "fork: FAIL" "$LOG"; then
    echo "test: FAIL - forkt reported a failing check"
    status=1
fi

fi
if [ "$SHARD" = kern ]; then
if ! awk '/^> run forkt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^fork: ok$/{if (runs==2) done=1} END{exit (done && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed around the measured run forkt.elf (shared frame leaked or double-freed?)"
    status=1
fi

if ! awk '/^> run jobt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^jobt: ok$/{if (runs==2) done=1} END{exit (done && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed around the measured run jobt.elf (stopped/orphaned children leaked frames?)"
    status=1
fi

# ttyt session: loaded -> one line per check -> `ttyt: session ok` -> prompt,
# and the measured run (the second) sits between two frames lines.
if ! awk '/^> run ttyt\.elf$/{runs++; cmd=NR; loaded=0; ok=0; next} /^run: loaded .ttyt\.elf./{if (cmd) loaded=NR} /^ttyt: session ok$/{if (runs==2 && loaded && NR > loaded) ok=1} /^> /{if (runs==2 && ok) done=1} END{exit done?0:1}' "$LOG"; then
    echo "test: FAIL - kernel 'run ttyt.elf' (session mode) did not print 'ttyt: session ok' after 'run: loaded'"
    status=1
fi

if grep -q "ttyt: session FAIL" "$LOG"; then
    echo "test: FAIL - ttyt session reported a failing check"
    status=1
fi

# The measured pair must be exactly jobt -> meminfo/frames -> ttyt ->
# meminfo/frames; another command or a frames line elsewhere does not count.
if ! awk '
    function free_at(s) { match(s, /free [0-9]+/); return substr(s, RSTART+5, RLENGTH-5) }
    /^> / {
        if ($0 == "> run jobt.elf" && state == 0) state = 1;
        else if ($0 == "> meminfo" && state == 1) state = 2;
        else if ($0 == "> run ttyt.elf" && state == 3) state = 4;
        else if ($0 == "> meminfo" && state == 4) state = 5;
        else state = 0;
        next;
    }
    /^frames:/ {
        v = free_at($0);
        if (state == 2) { before = v; state = 3 }
        else if (state == 5) { after = v; state = 6; done = 1 }
        next;
    }
    END { exit (done && before != "" && after != "" && before == after) ? 0 : 1 }
' "$LOG"; then
    echo "test: FAIL - free frame count changed in the exact jobt->meminfo->ttyt->meminfo sequence"
    status=1
fi

if ! awk '/^> run selfstop\.elf$/{st=1; next} st==1 && /^selfstop: stopping$/{st=2; next} st==2 && /^run: .selfstop\.elf. exited with status 137$/{st=3; next} st==3 && /^> /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - a run batch stopped by its only process did not get SIGKILLed (status 137)"
    status=1
fi

# P10 programs through the kernel shell: each warm-up (run 1) and measured
# (run 2) prints its success marker; the measured run sits between meminfo
# frame counts that must match.
if ! awk '/^> run sockt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^sock: stream ok$/{en=1} /^sock: ok$/{okn++; if (runs==2) done=1} END{exit (done && okn==2 && en && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - sockt.elf did not print 'sock: stream ok' and 'sock: ok' on both runs or leaked frames around the measured run"
    status=1
fi
if ! awk '/^> run waitt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^wait_any: timeout$/{t=1} /^wait_any: ok$/{okn++; if (runs==2) done=1} END{exit (done && okn==2 && t && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - waitt.elf did not print 'wait_any: timeout' and 'wait_any: ok' on both runs or leaked frames around the measured run"
    status=1
fi
if ! awk '/^> run shmt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^shm: ok$/{okn++; if (runs==2) done=1} END{exit (done && okn==2 && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - shmt.elf did not print 'shm: ok' on both runs or leaked frames around the measured run"
    status=1
fi
if ! awk '/^> run pollt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^poll: ok$/{okn++; if (runs==2) done=1} END{exit (done && okn==2 && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - pollt.elf did not print 'poll: ok' on both runs or leaked frames around the measured run"
    status=1
fi
if grep -q '^poll: FAIL' "$LOG"; then
    echo "test: FAIL - pollt reported a failing check"
    status=1
fi
if ! awk '/^> run ptyt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^pty: ok$/{okn++; if (runs==2) done=1} END{exit (done && okn==2 && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - ptyt.elf did not print 'pty: ok' on both runs or leaked frames around the measured run"
    status=1
fi
# P11 process limit and GUI markers on both runs; measured proct/GUI runs sit
# between equal meminfo free counts.
if ! awk '/^> run proct\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^procs: 16$/{okn++; if (runs==2) done=1} END{exit (done && okn==2 && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - proct.elf did not print 'procs: 16' on both runs or leaked frames around the measured run"
    status=1
fi
# P15 threads: threadt prints 'threadt: ok' on both runs; the exec helpers
# print 'threadt: execed' in both runs; the measured run sits between equal
# meminfo free counts.
if ! awk '/^> run threadt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^threadt: ok$/{okn++; if (runs==2) done=1} /^threadt: execed$/{execed++} END{exit (done && okn==2 && execed>=2 && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - threadt.elf did not print 'threadt: ok' on both runs, 'threadt: execed' from the exec helpers, or leaked frames around the measured run"
    status=1
fi
if grep -q '^threadt: FAIL' "$LOG"; then
    echo "test: FAIL - threadt reported a failing check"
    status=1
fi
# P15-A stack canary: canaryt prints 'canary: normal ok' before smashing the
# saved canary, then __stack_chk_fail prints 'stack smashing detected' and
# exits 101; 'canary: FAIL' must never appear, and the measured run sits
# between equal meminfo free counts.
if ! awk '/^> run canaryt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^canary: normal ok$/{normal++} /^stack smashing detected$/{smash++} /^canary: FAIL/{fail=1} /^run: .canaryt\.elf. exited with status 101$/{st++; if (runs==2) done=1} END{exit (runs>=2 && normal>=2 && smash>=2 && st>=2 && !fail && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - canaryt.elf did not print 'canary: normal ok', 'stack smashing detected' and exit 101 on both runs, or leaked frames around the measured run"
    status=1
fi
if grep -q '^canary: FAIL' "$LOG"; then
    echo "test: FAIL - canaryt reported a failing check (stack canary did not fire or false positive)"
    status=1
fi
if ! awk '/^> run comp\.elf$/{runs++; in_comp=1; if (runs==2) before=last; next} /^> /{in_comp=0} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^gfx: up$/{gfx++} /^fb: 1280x800 4096000 bytes$/{fb++} /^surface 640x400 ×2$/{surf++} /^term: ready$/{ready++} /^focus term1$/{f1++} /^focus term2$/{f2++} /^hello from user mode$/ && in_comp {hello++} /^日本語テスト$/ && in_comp {jp1++} /^こんにちは$/ && in_comp {jp2++} /^ttyt: canon line にほんご$/ && in_comp {jk++} /^ttyt: canon line 日本語$/ && in_comp {jk2++} /^term2-ok$/{t2++} /^sh: busy: exited with status 130$/ && in_comp {cc++} /^damage [0-9]+$/{dmg++; if (runs==2) done=1} END{exit (done && gfx==2 && fb==2 && surf==2 && ready==4 && f1==2 && f2==2 && hello==2 && jp1==2 && jp2==2 && jk==2 && jk2==2 && t2==2 && cc==2 && dmg==2 && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - comp.elf GUI markers/counts (including Japanese mirror/kana input and the GUI Ctrl-C status 130) did not match on both runs or leaked frames around the measured run"
    status=1
fi

fi
if [ "$SHARD" = sh ]; then
# CPU hardening: the boot line (QEMU `-cpu max` provides all three), then the
# measured session's `cpuhard` (AC set across a syscall) and `cpuhard umip`
# (sgdt in ring 3: #GP, vector 13, killed with status 128 + 13).
if ! grep -q '^\[os\] cpu: smep on, smap on, umip on$' "$LOG"; then
    echo "test: FAIL - boot log lacks '[os] cpu: smep on, smap on, umip on'"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ cpuhard$/{st=1; next} ins && st==1 && /^cpuhard: ac ok$/{st=2; next} ins && st==2{ok=/^\$ /; st=3} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'cpuhard' did not print 'cpuhard: ac ok' and return to the prompt without an exit-status line"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ cpuhard umip$/{st=1; next} ins && st==1 && /^process: fault 13 \(general-protection\)/{st=2; next} ins && st==2 && /^sh: cpuhard: exited with status 141$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'cpuhard umip' did not fault with vector 13 and 'exited with status 141'"
    status=1
fi

if grep -q "cpuhard: .*FAIL" "$LOG"; then
    echo "test: FAIL - cpuhard reported a failing check"
    status=1
fi

fi
if [ "$SHARD" = sh ]; then
# Dead-slot reaping: fifteen spawnt runs in one sh session (see the
# arithmetic at the loop in drive_shell), all ok. The only other legitimate
# "not found" lines in the session are the write session's `ls sub` after
# `rmdir sub` and `ls my-long-note.txt` after `rm my-long-note.txt`.
if ! awk "$SHS"' ins && /^spawntest: ok$/{n++} ins && /spawntest: FAIL/{bad=1} ins && /not found/ && !/nosuch/ && !/^ls: sub: not found$/ && !/^ls: my-long-note\.txt: not found$/ && !/^sh: exec: kernel\.elf: not found$/{bad=1} END{exit (n==15 && !bad)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: fifteen spawnt runs in one session did not all print 'spawntest: ok' (Dead slots not reaped?) or a program other than 'nosuch' was 'not found'"
    status=1
fi

# exit returns to the kernel prompt, with status 0 (no `run:` status line);
# the warm-up session's `exit 3` is reported by the kernel.
if ! awk '/^> run sh\.elf$/{runs++; ins=(runs==2); next} /^> /{if (ins) back=1; ins=0} ins && /^run: .sh\.elf. exited with status/{bad=1} END{exit (runs==2 && back && !bad)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'exit' did not return to the kernel prompt with status 0"
    status=1
fi

if ! awk '/^> run sh\.elf$/{runs++; ins=(runs==1); next} ins && /^run: .sh\.elf. exited with status 3$/{ok=1} /^> /{ins=0} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'exit 3' did not end the warm-up session with 'run: 'sh.elf' exited with status 3'"
    status=1
fi

if ! awk '/^> run sh\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs>=2 && after=="") after=v} /^ttyt: rawtime ok$/{if (runs==2) rawtime=1} /^ttyt: rawbytes wxyz$/{if (runs==2) rawbytes=1} /^ttyt: ctty ok$/{if (runs==2) ctty=1} /^ttyt: hup ok$/{if (runs==2) hup=1} END{exit (before!="" && after!="" && before==after && rawtime && rawbytes && ctty && hup)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed (or raw timing was skipped) around the measured sh.elf session"
    status=1
fi

# --- Ctrl-C and kill (measured session, then the kernel shell). Exit statuses:
# 130 = Ctrl-C (128 + SIGINT), 137 = kill (128 + SIGKILL).
if ! awk "$SHS"' ins && /^\$ busy$/{st=1; next} ins && st==1 && /^busy: start$/{st=2; next} ins && st==2 && /^sh: busy: exited with status 130$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: Ctrl-C did not end 'busy' (busy: start -> 'exited with status 130' -> prompt)"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ sleep 100000$/{st=1; next} ins && st==1 && /^sh: sleep: exited with status 130$/{st=2; next} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: Ctrl-C did not end the blocked 'sleep 100000' with status 130"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ ech\^C$/{st=1; next} ins && st==1 && /^\$ echo ok$/{st=2; next} ins && st==2 && /^ok$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: Ctrl-C at the prompt did not print '^C', discard the line and keep sh usable (echo ok)"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ killt$/{st=1; next} ins && st==1 && /^killt: ok$/{st=2; next} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: killt did not print 'killt: ok' and return to the prompt"
    status=1
fi

if grep -q "killt: FAIL" "$LOG"; then
    echo "test: FAIL - killt reported a failing check"
    status=1
fi

# jobt: the process-group/tty/stop syscalls from a ring-3 program (the same
# run also happens in the kernel shell, measured between meminfos).
if ! awk "$SHS"' ins && /^\$ jobt$/{st=1; next} ins && st==1 && /^jobt: ok$/{st=2; next} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'jobt' did not print 'jobt: ok' and return to the prompt"
    status=1
fi

if grep -q "jobt: FAIL" "$LOG"; then
    echo "test: FAIL - jobt reported a failing check"
    status=1
fi

# ttyt session from the user shell: the session ledger (setsid/getsid).
if ! awk "$SHS"' ins && /^\$ ttyt session$/{st=1; next} ins && st==1 && /^ttyt: session ok$/{st=2; next} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ttyt session' did not print 'ttyt: session ok' and return to the prompt"
    status=1
fi

if grep -q "ttyt: session FAIL" "$LOG"; then
    echo "test: FAIL - ttyt session reported a failing check"
    status=1
fi

# winsz through the user shell: 160x50, the VT demo, then the next prompt.
if ! awk "$SHS"' ins && /^\$ winsz$/{st=1; next} ins && st==1 && /^winsz: 160x50$/{st=2; next} ins && st==2 && /^winsz: vt ok$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'winsz' did not report 160x50, print 'winsz: vt ok' and return to the prompt"
    status=1
fi

if grep -q "winsz: FAIL" "$LOG"; then
    echo "test: FAIL - winsz reported a failing check"
    status=1
fi

# ttyt termios: live kernel echo of `ab` + Backspace + `c` in the measured
# section must appear once, read must return `ac\n`, and the program must
# report ok. Canon has the same sequence below, so scope both by section.
termios_echoes=$(awk "$SHS"' ins && /^\$ ttyt termios$/{st=1; next} ins && st==1 && /^ttyt: termios ok$/{st=0; next} ins && st==1 {print}' "$LOG" | grep -F -c "$(printf 'ab\b \bc')" || true)
if [ "$termios_echoes" -ne 1 ]; then
    echo "test: FAIL - sh: ttyt termios did not echo 'ab' + erase + 'c' exactly once"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ ttyt termios$/{st=1; next} ins && st==1 && /^ttyt: termios ready$/{st=2; next} ins && st==2 && /^ttyt: termios line ac$/{st=3; next} ins && st==3 && /^ttyt: termios ok$/{st=4; next} ins && st==4 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ttyt termios' did not report line ac and ok in order"
    status=1
fi

if grep -q "ttyt: termios FAIL" "$LOG"; then
    echo "test: FAIL - ttyt termios reported a failing check"
    status=1
fi

# ttyt canon: the cooked default itself echoes `ab` + Backspace + `c` once
# in the measured run (the warm-up uses `wx` + Backspace + `y`).
canon_echoes=$(awk "$SHS"' ins && /^\$ ttyt canon$/{st=1; next} ins && st==1 && /^ttyt: canon ok$/{st=0; next} ins && st==1 {print}' "$LOG" | grep -F -c "$(printf 'ab\b \bc')" || true)
if [ "$canon_echoes" -ne 1 ]; then
    echo "test: FAIL - sh: ttyt canon did not echo 'ab' + erase + 'c' exactly once"
    status=1
fi

if ! awk "$SHS"' ins && !ok && st==4 && /^\$ /{ok=1; next} ins && !ok && st==0 && /^\$ ttyt canon$/{st=1; next} ins && !ok && st==1 && /^ttyt: canon ready$/{st=2; next} ins && !ok && st==2 && /^ttyt: canon line ac$/{st=3; next} ins && !ok && st==3 && /^ttyt: canon ok$/{st=4; next} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ttyt canon' did not report line ac and ok in order"
    status=1
fi

if grep -q "ttyt: canon FAIL" "$LOG"; then
    echo "test: FAIL - ttyt canon reported a failing check"
    status=1
fi

# ttyt raw: ISIG=0 must deliver Ctrl-C as 0x03, not kill the process; ESC is
# data too. ECHO=1 makes the fd layer echo `z<` before the program's lines.
# Scope every raw assertion to the measured run so the warm-up cannot satisfy it.
raw_section=$(awk "$SHS"' ins && /^\$ ttyt raw$/{st=1; next} ins && st==1 && /^ttyt: raw ok$/{st=0; next} ins && st==1 {print}' "$LOG")
if [ "$(printf '%s\n' "$raw_section" | grep -F -c 'z<' || true)" -ne 1 ]; then
    echo "test: FAIL - sh: ttyt raw did not echo the typed 'z<' through ECHO exactly once"
    status=1
fi
for v in 122 60 27 3; do
    if ! printf '%s\n' "$raw_section" | grep -Fq "ttyt: raw byte $v"; then
        echo "test: FAIL - sh: ttyt raw did not read byte $v as data"
        status=1
    fi
done
if grep -q "ttyt: raw FAIL" "$LOG"; then
    echo "test: FAIL - ttyt raw reported a failing check"
    status=1
fi

# ttyt rawtime: VMIN=0/VTIME=2 with no input returns 0 after the timeout.
if ! awk "$SHS"' ins && /^\$ ttyt rawtime$/{st=1; next} ins && st==1 && /^ttyt: rawtime ready$/{st=2; next} ins && st==2 && /^ttyt: timeout$/{st=3; next} ins && st==3 && /^ttyt: rawtime ok$/{st=4; next} ins && st==4 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ttyt rawtime' did not time out with 0 and return to the prompt"
    status=1
fi
if grep -q "ttyt: rawtime FAIL" "$LOG"; then
    echo "test: FAIL - ttyt rawtime reported a failing check"
    status=1
fi

# ttyt rawbytes: VMIN=4 returns exactly after four PS/2 bytes and prints them.
if ! awk "$SHS"' ins && /^\$ ttyt rawbytes$/{st=1; next} ins && st==1 && /^ttyt: rawbytes ready$/{st=2; next} ins && st==2 && /^ttyt: rawbytes wxyz$/{st=3; next} ins && st==3 && /^ttyt: rawbytes ok$/{st=4; next} ins && st==4 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ttyt rawbytes' did not return after four bytes and finish"
    status=1
fi
if grep -q "ttyt: rawbytes FAIL" "$LOG"; then
    echo "test: FAIL - ttyt rawbytes reported a failing check"
    status=1
fi

# ttyt ctty: /dev/tty is gated on the controlling terminal.
if ! awk "$SHS"' ins && /^\$ ttyt ctty$/{st=1; next} ins && st==1 && /^ttyt: ctty ready$/{st=2; next} ins && st==2 && /^ttyt: ctty ok$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ttyt ctty' did not attach/detach /dev/tty and finish"
    status=1
fi
if grep -q "ttyt: ctty FAIL" "$LOG"; then
    echo "test: FAIL - ttyt ctty reported a failing check"
    status=1
fi

# ttyt hup: the session leader's exit hangs up the foreground grandchild.
if ! awk "$SHS"' ins && /^\$ ttyt hup$/{st=1; next} ins && st==1 && /^ttyt: hup ready$/{st=2; next} ins && st==2 && /^ttyt: hup caught$/{st=3; next} ins && st==3 && /^ttyt: hup ok$/{st=4; next} ins && st==4 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ttyt hup' did not deliver SIGHUP and finish"
    status=1
fi
if grep -q "ttyt: hup FAIL" "$LOG"; then
    echo "test: FAIL - ttyt hup reported a failing check"
    status=1
fi

# A background tcsetpgrp stops on SIGTTOU (jobs shows it stopped); fg
# continues the job, whose restarted tcsetpgrp now succeeds.
if ! awk "$SHS"' ins && /^\$ jobt ttylate &$/{st=1; next} ins && st==1 && /jobt: tty ready$/{st=2; next} ins && st==2 && /\] stopped jobt$/{st=3; next} ins && st==3 && /^\[[0-9]*\] [0-9]* stopped jobt$/{st=4; next} ins && st==4 && /^\$ fg$/{st=5; next} ins && st==5 && /^fg: jobt$/{st=6; next} ins && st==6 && /jobt: tty ok$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: a background tcsetpgrp did not stop on SIGTTOU (notice printed after a foreground wait) and succeed after fg"
    status=1
fi

# A background console reader stops on SIGTTIN, so the foreground reader gets
# its line; fg resumes the restarted read and it gets the next line.
if ! awk "$SHS"' ins && /^\$ jobt reader &$/{st=1; next} ins && st==1 && /jobt: reader ready$/{st=2; next} ins && st==2 && /\] stopped jobt$/{st=3; next} ins && st==3 && /^\[[0-9]*\] [0-9]* stopped jobt$/{st=4; next} ins && st==4 && /^\$ jobt reader$/{st=5; next} ins && st==5 && /jobt: line fg-line$/{st=6; next} ins && st==6 && /^\$ fg$/{st=7; next} ins && st==7 && /^fg: jobt$/{st=8; next} ins && st==8 && /jobt: line back-line$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: a background reader stole (or lost) console input (SIGTTIN/fg restart)"
    status=1
fi

# Ctrl-Z stops the foreground CPU hog, jobs shows stopped, bg resumes it in
# the background, fg brings it back and Ctrl-C ends it with 130.

# A stopped background job killed without fg/bg is reported done (137) and
# the following `jobs` (the last one in the measured session) is empty.
if ! awk '/^\[[0-9]+\] done \(status 137\)$/{seen=1; next} seen && /^\$ jobs$/{ins=1; bad=0; next} ins && /^\$ /{lastbad=bad; ins=0; seen=0} ins && /^\[[0-9]+\] [0-9]+ (running|stopped) /{bad=1} END{exit (ins==0 && lastbad==0 && seen==0)?0:1}' "$LOG"; then
    echo "test: FAIL - a killed stopped job was not reaped, or jobs still listed it"
    status=1
fi
if ! awk "$SHS"' ins && /^\$ busy ctrlz$/{st=1; next} ins && st==1 && /^busy: start$/{st=2; next} ins && st==2 && /\] stopped busy$/{st=3; next} ins && st==3 && /^\[[0-9]*\] [0-9]* stopped busy$/{st=4; next} ins && st==4 && /^\$ bg$/{st=5; next} ins && st==5 && /^\[[0-9]*\] [0-9]* running busy$/{st=6; next} ins && st==6 && /^\$ fg$/{st=7; next} ins && st==7 && /^fg: busy$/{st=8; next} ins && st==8 && /^sh: busy: exited with status 130$/{st=9; next} ins && st==9 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: Ctrl-Z/bg/fg + Ctrl-C did not stop, resume and finish busy with 130"
    status=1
fi

# A stopped child orphaned by its parent's exit is killed by the kernel; the
# session and the frame checks prove nothing stays stopped.
if ! awk "$SHS"' ins && /^\$ jobt orphan$/{st=1; next} ins && st==1 && /^jobt: orphan stopped$/{st=2; next} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'jobt orphan' did not report its stopped child and return to the prompt"
    status=1
fi

# A failed exec (kernel.elf is not a user ELF) must restore the shell's
# ignored terminal dispositions: the following `ech` + Ctrl-C still cancels
# the line instead of killing sh.
if ! awk "$SHS"' ins && /^\$ exec kernel\.elf$/{st=1; next} ins && st==1 && /^sh: exec: kernel\.elf: not found$/{st=2; next} ins && st==2 && /^\$ ech\^C$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: a failed exec did not leave the shell able to ignore Ctrl-C (ech^C missing)"
    status=1
fi

# exit with a stopped job: sh SIGKILLs it (one visible line per job) and the
# warm-up session still ends with status 3.
if ! awk '/^> run sh\.elf$/{runs++; ins=(runs==1); next} /^> /{ins=0} ins && /^sh: killing stopped job \[[0-9]+\]$/{k=NR} ins && /^run: .sh\.elf. exited with status 3$/{s=NR} END{exit (k && s && k<s)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: exiting with a stopped job did not print 'sh: killing stopped job [N]' before status 3"
    status=1
fi

if ! awk "$SHS"' ins && /^\$ kill 9999$/{st=1; next} ins && st==1 && /^kill: 9999: no such process$/{st=2; next} ins && st==2 && /^sh: kill: exited with status 1$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'kill 9999' did not print 'kill: 9999: no such process' then 'exited with status 1'"
    status=1
fi

fi
if ! awk '/^> ech\^C$/{st=1; next} st==1 && /^> echo cancelled$/{st=2; next} st==2 && /^cancelled$/{st=3; next} st==3 && /^> /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - kernel shell: Ctrl-C did not print '^C' and cancel the typed line"
    status=1
fi

if [ "$SHARD" = kern ]; then
if ! awk '/^> run busy\.elf$/{st=1; next} st==1 && /^run: loaded .busy\.elf./{st=2; next} st==2 && /^busy: start$/{st=3; next} st==3 && /^run: .busy\.elf. exited with status 130$/{st=4; next} st==4 && /^> /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - kernel shell: Ctrl-C did not end 'run busy.elf' with 'exited with status 130' and a prompt"
    status=1
fi

fi
if [ "$SHARD" = fs ]; then
# --- VFS: devfs/tmpfs/procfs, the mount listing and exec from /tmp.
# Kernel runs of vfst: the warm-up and the measured one bracketed by meminfos.
if ! awk '/^> run vfst\.elf$/{ins=1; ok=0; next} /^> /{if (ins && ok) good++; ins=0} ins && /^vfst: ok$/{ok=1} END{exit (good>=2)?0:1}' "$LOG"; then
    echo "test: FAIL - kernel 'run vfst.elf' did not print 'vfst: ok' in both runs"
    status=1
fi
if grep -q "vfst: FAIL" "$LOG"; then
    echo "test: FAIL - vfst reported a failing check"
    status=1
fi
# The measured kernel run sits between two meminfos; its frames must return.
if ! awk '
    function free_at(s) { match(s, /free [0-9]+/); return substr(s, RSTART+5, RLENGTH-5) }
    /^frames:/ {
        v = free_at($0)
        if (state == 1) { before = v; have_pre = 1 }
        else if (state == 3) { after = v; have_post = 1 }
        next
    }
    /^> / {
        cmd = $0
        if (state == 1) {
            if (cmd == "> run vfst.elf" && have_pre) state = 2
            else state = 0
        } else if (state == 2) {
            if (cmd == "> meminfo") { state = 3; have_post = 0 } else state = 0
        } else if (state == 3) {
            if (have_post && before != "" && after != "" && before == after) pairs++
            else bad = 1
            state = 0
        }
        if (state == 0 && cmd == "> meminfo") { state = 1; have_pre = 0; before = "" }
        next
    }
    END {
        if (state == 3) {
            if (have_post && before != "" && after != "" && before == after) pairs++
            else bad = 1
        }
        exit (pairs >= 1 && !bad) ? 0 : 1
    }' "$LOG"; then
    echo "test: FAIL - free frames changed around the measured kernel 'run vfst.elf'"
    status=1
fi
# /dev/tty writes (vfst writes one line per run) reach the console.
if [ "$(grep -c '^vfst: tty$' "$LOG")" -lt 4 ]; then
    echo "test: FAIL - /dev/tty writes from vfst did not reach the console"
    status=1
fi
# ls / (kernel and user) shows the mounts after the FAT entries; ls // (a
# run of slashes) must normalize to the same directory.
if ! awk '/^> ls \/$/{ins=1; d=p=t=0; next} /^> /{ins=0} ins && /^KERNEL\.ELF/{seen=1} ins && /^dev +<DIR>$/{if (!seen) bad=1; d=1} ins && /^proc +<DIR>$/{if (!(d&&seen)) bad=1; p=1} ins && /^tmp +<DIR>$/{if (!(d&&p&&seen)) bad=1; t=1} END{exit (d&&p&&t&&!bad)?0:1}' "$LOG"; then
    echo "test: FAIL - kernel 'ls /' did not list dev/proc/tmp <DIR> after the FAT entries"
    status=1
fi
if ! awk '/^> ls \/\/$/{ins=1; d=p=t=0; next} /^> /{ins=0} ins && /^dev +<DIR>$/{d=1} ins && /^proc +<DIR>$/{p=1} ins && /^tmp +<DIR>$/{t=1} END{exit (d&&p&&t)?0:1}' "$LOG"; then
    echo "test: FAIL - kernel 'ls //' did not list the mounts"
    status=1
fi
# The sh listings and vfst print other lines too; check each command block.
if ! awk '/^\$ vfst$/{ins=1; ok=0; next} /^\$ /{if (ins&&ok) good++; ins=0} ins && /^vfst: ok$/{ok=1} END{exit (good>=2)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'vfst' did not print 'vfst: ok' in both sessions"
    status=1
fi
if ! awk '/^\$ ls \/$/{ins=1; d=p=t=0; seen=0; next} /^\$ /{ins=0} ins && /^KERNEL\.ELF/{seen=1} ins && /^dev +<DIR>$/{if (!seen) bad=1; d=1} ins && /^proc +<DIR>$/{if (!(d&&seen)) bad=1; p=1} ins && /^tmp +<DIR>$/{if (!(d&&p&&seen)) bad=1; t=1} END{exit (d&&p&&t&&!bad)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ls /' did not list dev/proc/tmp <DIR> after the FAT entries"
    status=1
fi
if ! awk '/^\$ ls \/\/$/{ins=1; d=p=t=0; next} /^\$ /{ins=0} ins && /^dev +<DIR>$/{d=1} ins && /^proc +<DIR>$/{p=1} ins && /^tmp +<DIR>$/{t=1} END{exit (d&&p&&t)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ls //' did not list the mounts"
    status=1
fi
sh_expect 1 "ls /dev" '^null +0$' '^zero +0$' '^tty +0$'
sh_expect 1 "cat /proc/uptime" '^up [0-9]+\.[0-9][0-9] s$'
sh_expect 1 "wr /tmp/a.txt hi"
sh_expect 1 "cat /tmp/a.txt" '^hi$'
sh_expect 1 "ls /tmp" '^a\.txt +3$'
sh_expect 1 "rm /tmp/a.txt"
sh_expect 1 "cd /tmp"
sh_expect 1 "wr rel.txt hi"
sh_expect 1 "cat rel.txt" '^hi$'
sh_expect 1 "rm rel.txt"
sh_expect 1 "cd /dev"
sh_expect 1 "cat null"
sh_expect 1 "cd /proc"
sh_expect 1 "cat uptime" '^up [0-9]+\.[0-9][0-9] s$'
sh_expect 1 "cd /TMP" '^sh: cd: /TMP: not found$'
sh_expect 2 "cat uptime" '^up [0-9]+\.[0-9][0-9] s$'
sh_expect 1 "cd /"

sh_expect 1 "edit ed.txt < demo.txt" '^edit: ed\.txt: not a tty$' '^sh: edit: exited with status 1$'
sh_expect 1 "edit efi" '^edit: efi: cannot open$' '^sh: edit: exited with status 1$'

# --- Full-screen editor (measured fs sh session). `ed.txt` starts as "base\n";
# `ihello` + Enter inserts a line and saves "hello\nbase\n" (11 bytes).
# `new.txt` is created with "abc" (4 bytes with the final newline). The third
# run modifies ed.txt in memory, `:q` refuses, and `:q!` leaves the file
# unchanged. The warm-up run uses distinct /tmp files, so the saved byte
# counts are unambiguous.
if ! awk "$SHS"' ins && /^\$ cat ed\.txt$/{st=1; next} ins && st==1 && /^hello$/{h=1; next} ins && st==1 && h && /^base$/{st=2; next} ins && st==2 && /^\$ /{ok++; st=0} END{exit (ok>=2)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'cat ed.txt' did not show the editor's 'hello' + 'base' after both runs"
    status=1
fi
if ! awk "$SHS"' ins && /^\$ cat new\.txt$/{st=1; next} ins && st==1 && /^abc$/{st=2; next} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'cat new.txt' did not show 'abc' after the editor created it"
    status=1
fi
if ! grep -q '^edit: ready 160x50$' "$LOG"; then
    echo "test: FAIL - the editor did not print 'edit: ready 160x50'"
    status=1
fi
if [ "$(grep -c '^edit: saved 11$' "$LOG")" -ne 1 ]; then
    echo "test: FAIL - the editor did not report exactly one 'edit: saved 11' for ed.txt"
    status=1
fi
if [ "$(grep -c '^edit: saved 4$' "$LOG")" -ne 1 ]; then
    echo "test: FAIL - the editor did not report exactly one 'edit: saved 4' for new.txt"
    status=1
fi

# `:w` keeps the editor screen (no extra DECTCEM hide/clear) but still shows
# its serial marker and the visible `saved N` message line.
if [ "$(grep -c '^edit: saved 10$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - ':w' did not add its own 'edit: saved 10' serial marker"
    status=1
fi
if [ "$(grep -c '^edit: saved 17$' "$LOG")" -ne 1 ]; then
    echo "test: FAIL - the editor did not report exactly one 'edit: saved 17' for undo"
    status=1
fi
if [ "$(grep -c '^edit: saved 14$' "$LOG")" -ne 1 ]; then
    echo "test: FAIL - the editor did not report exactly one 'edit: saved 14' for yy/p/dd"
    status=1
fi
sh_expect 1 "cat /tmp/eds.txt" '^one$' '^two$' '^three$' '^four$'
sh_expect 1 "cat /tmp/edu.txt" '^alpha$' '^beta$' '^gamma$'
sh_expect 1 "cat /tmp/edb.txt" '^one$' '^one$' '^three$'
if ! grep -q 'eds\.txt 2/4 19B' "$LOG"; then
    echo "test: FAIL - editor search `/o` + `n` did not move the cursor to line 2 (eds.txt 2/4)"
    status=1
fi
if ! grep -q 'eds\.txt 4/4 19B' "$LOG"; then
    echo "test: FAIL - editor search repeat `n` did not move the cursor to line 4 (eds.txt 4/4)"
    status=1
fi
if ! grep -Fq ';1Hnot found' "$LOG"; then
    echo "test: FAIL - editor failed search did not show 'not found' on the command row"
    status=1
fi
if ! grep -Fq ';1Hsaved 10' "$LOG"; then
    echo "test: FAIL - ':w' did not show 'saved 10' on the message line"
    status=1
fi
if [ "$(grep -c '^edit: saved 42$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - the Japanese editor session did not report 'edit: saved 42' in warm-up and measured"
    status=1
fi
sh_expect 1 "cat /tmp/jpe.txt" '^日本あい$' '^えテスト$' '^こんにちは$'
sh_expect 1 "cmp /tmp/jpe.txt /tmp/jpe.exp"
if [ "$(grep -c '^edit: saved 27$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - the kanji editor session did not report 'edit: saved 27' in warm-up and measured"
    status=1
fi
if [ "$(grep -c '^edit: saved 2$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - the kana-off Tab editor session did not report 'edit: saved 2' in warm-up and measured"
    status=1
fi
if [ "$(grep -c '^edit: saved 7$' "$LOG")" -ne 3 ]; then
    echo "test: FAIL - the editor arrow-key session did not report 'edit: saved 7' (with EDITW.TXT warm-up) three times"
    status=1
fi
if [ "$(grep -c '^edit: saved 4097$' "$LOG")" -ne 4 ]; then
    echo "test: FAIL - the editor 4096-byte line boundary sessions did not report 'edit: saved 4097' four times"
    status=1
fi
if [ "$(grep -c '^edit: HALF1\.TXT: too large$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - the editor did not reject 512 KiB + 1 with 'too large' in warm-up and measured"
    status=1
fi
sh_expect 1 "cat /tmp/ime.txt" '^日本語 感じ かんじ$'
sh_expect 1 "cmp /tmp/ime.txt /tmp/ime.exp"
sh_expect 1 "cmp /tmp/tab.txt /tmp/tab.exp"
sh_expect 1 "cat /tmp/eda.txt" '^xy$' '^def$'
sh_expect 1 "ls /tmp/l4095.txt" '^l4095\.txt +4097$'
sh_expect 1 "edit HALF1.TXT" '^edit: HALF1\.TXT: too large$' '^sh: edit: exited with status 1$'
if ! grep -q 'edit: unsaved changes' "$LOG"; then
    echo "test: FAIL - ':q' with unsaved changes did not report 'edit: unsaved changes'"
    status=1
fi
if grep -q 'edit: FAIL' "$LOG"; then
    echo "test: FAIL - the editor reported a failing check"
    status=1
fi
if grep -q '^save: ' "$LOG"; then
    echo "test: FAIL - test-only save markers leaked into a normal editor session"
    status=1
fi

# The status shows the real two-line file (a trailing newline is not an extra
# empty line), and the editor clears the screen once per session, not per key.
if ! grep -q 'ed\.txt 2/2 11B' "$LOG"; then
    echo "test: FAIL - the editor status did not show ed.txt as a 2-line, 11-byte file"
    status=1
fi
if grep -q 'ed\.txt [0-9]*/3 11B' "$LOG"; then
    echo "test: FAIL - the editor counted a phantom line after the trailing newline"
    status=1
fi
# Each editor session must clear exactly once (ESC[2J) and hide the cursor
# once, between `edit: ready` and `edit: quit`. Scope per session so the pager
# and boot firmware cannot change the count.
esc_2j=$(printf '\033[2J')
esc_hide=$(printf '\033[?25l')
if ! ESC_2J="$esc_2j" ESC_HIDE="$esc_hide" awk '
    function count_lit(s, lit,   n, i) {
        n = 0
        while ((i = index(s, lit)) > 0) {
            n++
            s = substr(s, i + length(lit))
        }
        return n
    }
    BEGIN { two_j = ENVIRON["ESC_2J"]; hide = ENVIRON["ESC_HIDE"]; sessions = 0 }
    /^edit: ready / {
        if (ins) bad = 1
        ins = 1
        n2j = 0
        nhide = 0
        sessions++
        next
    }
    ins { n2j += count_lit($0, two_j); nhide += count_lit($0, hide) }
    /^edit: quit$/ {
        if (!ins) bad = 1
        else if (n2j != 1 || nhide != 1) bad = 1
        ins = 0
        next
    }
    END { if (ins || sessions != 23) bad = 1; exit bad ? 1 : 0 }
' "$LOG"; then
    echo "test: FAIL - editor sessions are not exactly 23 ready/quit windows with one ESC[2J and one DECTCEM hide each"
    status=1
fi

# The :w marker can scroll the screen; the editor must force an in-place
# repaint of text rows beyond row 1 plus the status and command rows before
# the next quit. Require row 1, row 2, status (99) and command (100) CUPs.
esc_r1=$(printf '\033[1;1H')
esc_r2=$(printf '\033[2;1H')
esc_r49=$(printf '\033[49;1H')
esc_r50=$(printf '\033[50;1H')
if ! ESC_R1="$esc_r1" ESC_R2="$esc_r2" ESC_R49="$esc_r49" ESC_R50="$esc_r50" awk '
    /^edit: saved 10$/ {
        if (!saved) { saved = 1; r1 = 0; r2 = 0; r49 = 0; r50 = 0 }
        next
    }
    saved {
        if (index($0, ENVIRON["ESC_R1"])) r1 = 1
        if (index($0, ENVIRON["ESC_R2"])) r2 = 1
        if (index($0, ENVIRON["ESC_R49"])) r49 = 1
        if (index($0, ENVIRON["ESC_R50"])) r50 = 1
    }
    saved && /^edit: quit$/ {
        if (r1 && r2 && r49 && r50) ok = 1
        saved = 0
        next
    }
    END { exit ok ? 0 : 1 }
' "$LOG"; then
    echo "test: FAIL - ':w' did not repaint rows 1/2 plus status/command (ESC[1/2/49/50;1H) before quit"
    status=1
fi

# --- Read-only pager (warm-up + measured fs sessions). The demo page is
# driven through f/b/j/k/g/q; big.bin is capped at 512 KiB (2176 shown lines).
sh_expect 1 "pager nosuch" '^pager: nosuch: not found$' '^sh: pager: exited with status 1$'
sh_expect 1 "pager efi" '^pager: efi: is a directory$' '^sh: pager: exited with status 1$'
sh_expect 1 "pager demo.txt < demo.txt" '^pager: demo\.txt: not a tty$' '^sh: pager: exited with status 1$'
if [ "$(grep -c '^pager: ready 160x50$' "$LOG")" -ne 17 ]; then
    echo "test: FAIL - pager did not print one ready marker for each of the 17 sessions"
    status=1
fi
if [ "$(grep -c '^pager: ok$' "$LOG")" -ne 17 ]; then
    echo "test: FAIL - pager did not finish cleanly in all 17 sessions"
    status=1
fi
if [ "$(grep -c '^pager: truncated 524288/3145728$' "$LOG")" -ne 3 ]; then
    echo "test: FAIL - pager did not report the big.bin truncation exactly three times"
    status=1
fi
if [ "$(grep -c '^pager: truncated 524288/524289$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - pager did not report the 512 KiB + 1 truncation in warm-up and measured"
    status=1
fi
if ! grep -q 'big\.bin [0-9]*/[0-9]* truncated' "$LOG"; then
    echo "test: FAIL - the pager status line did not say 'truncated' for big.bin"
    status=1
fi
if ! grep -q -- '- 1/2176 truncated' "$LOG"; then
    echo "test: FAIL - the pager stdin status line did not show '- 1/2176 truncated' for big.bin"
    status=1
fi
if grep -q 'HALF\.TXT [0-9]*/[0-9]* truncated' "$LOG"; then
    echo "test: FAIL - pager marked the exact 512 KiB HALF.TXT as truncated"
    status=1
fi
# Japanese pager coverage (warm-up + measured): rendered UTF-8 rows, visual
# horizontal scroll with wide glyphs clipped cleanly, Japanese search/n/status
# sequence, stdin Japanese rows.
jp_scroll_lit=$(printf '\033[1;1H いうえお')
if [ "$(log_occ "$jp_scroll_lit")" -ne 4 ]; then
    echo "test: FAIL - pager horizontal scroll (h/l and arrows) did not produce the expected clean UTF-8 row in both runs"
    status=1
fi
for p in 'jplines.txt 2/60' 'jplines.txt 4/60 not found' 'jplines.txt 12/60' '- 1/2'; do
    if [ "$(log_occ "$p")" -lt 2 ]; then
        echo "test: FAIL - pager Japanese status '$p' did not appear in warm-up and measured runs"
        status=1
    fi
done
if ! grep -Fq '日本語テスト' "$LOG" || ! grep -Fq 'こんにちは' "$LOG"; then
    echo "test: FAIL - pager did not render Japanese fixture lines"
    status=1
fi
if grep -q 'pager: FAIL' "$LOG"; then
    echo "test: FAIL - pager reported a failing check"
    status=1
fi
# Exactly 17 ready->ok pager windows, each with one ESC[2J and one DECTCEM
# hide; no unclosed window and no ok without a ready.
if ! ESC_2J="$esc_2j" ESC_HIDE="$esc_hide" awk '
    function count_lit(s, lit,   n, i) {
        n = 0
        while ((i = index(s, lit)) > 0) {
            n++
            s = substr(s, i + length(lit))
        }
        return n
    }
    BEGIN { two_j = ENVIRON["ESC_2J"]; hide = ENVIRON["ESC_HIDE"]; sessions = 0 }
    /^pager: ready / {
        if (ins) bad = 1
        ins = 1
        n2j = 0
        nhide = 0
        sessions++
        next
    }
    ins { n2j += count_lit($0, two_j); nhide += count_lit($0, hide) }
    /^pager: ok$/ {
        if (!ins) bad = 1
        else if (n2j != 1 || nhide != 1) bad = 1
        ins = 0
        next
    }
    END { if (ins || sessions != 17) bad = 1; exit bad ? 1 : 0 }
' "$LOG"; then
    echo "test: FAIL - pager sessions are not exactly 17 ready/ok windows with one ESC[2J and one DECTCEM hide each"
    status=1
fi

# --- Write path (measured sh session): sh_expect OCC CMD PATTERN...: the OCC-th
# prompt line `$ CMD` of the measured session is followed by exactly one line per
# PATTERN (anchored regexes), then the next prompt line. Patterns travel through
# the environment so awk does not mangle their backslashes.

sh_expect 1 "wr note.txt hello disk"
sh_expect 1 "cat note.txt" '^hello disk$'
sh_expect 1 "wr -a note.txt more"
sh_expect 2 "cat note.txt" '^hello disk$' '^more$'
sh_expect 1 "ls note.txt" '^NOTE\.TXT +16$'
sh_expect 1 "cp note.txt copy.txt"
sh_expect 1 "cat copy.txt" '^hello disk$' '^more$'
sh_expect 1 "mkdir sub"
sh_expect 1 "wr sub/a.txt x"
sh_expect 1 "ls sub" '^A\.TXT +2$'
sh_expect 1 "rmdir sub" '^rmdir: sub: directory not empty$' '^sh: rmdir: exited with status 1$'
sh_expect 1 "rm sub/a.txt"
sh_expect 2 "rmdir sub"
sh_expect 2 "ls sub" '^ls: sub: not found$' '^sh: ls: exited with status 1$'
sh_expect 1 "rm copy.txt"
sh_expect 1 "rm nosuch" '^rm: nosuch: not found$' '^sh: rm: exited with status 1$'
sh_expect 1 "wrnc leak.txt gone"
sh_expect 1 "cat leak.txt" '^gone$'
sh_expect 1 "rm leak.txt"
sh_expect 1 "cp kernel.elf k2.elf"

# Long file names (VFAT) in the measured session.
if ! awk "$SHS"' ins && /^\$ ls$/{c=1; next} ins && c && /^\$ /{c=0} c && /^long-file-name\.txt +73$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ls' did not list the long name 'long-file-name.txt' with size 73"
    status=1
fi
if ! awk "$SHS"' ins && /^\$ cat long-file-name\.txt$/{st=1; next} ins && st==1 && /^hello from the ESP/{st=2} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'cat long-file-name.txt' did not print 'hello from the ESP'"
    status=1
fi
if ! awk '/^> cat long-file-name\.txt$/{st=1; next} st==1 && /^hello from the ESP/{st=2} st==2 && /^> /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - kernel shell: 'cat long-file-name.txt' did not print 'hello from the ESP'"
    status=1
fi
sh_expect 1 "wr my-long-note.txt hi"
sh_expect 1 "cat my-long-note.txt" '^hi$'
sh_expect 1 "ls my-long-note.txt" '^my-long-note\.txt +3$'
sh_expect 1 "mkdir long-dir-name"
sh_expect 1 "wr long-dir-name/inner-file.txt y"
sh_expect 1 "ls long-dir-name" '^inner-file\.txt +2$'
sh_expect 1 "rm my-long-note.txt"
sh_expect 2 "ls my-long-note.txt" '^ls: my-long-note\.txt: not found$' '^sh: ls: exited with status 1$'
sh_expect 1 "wr kept-long-name.txt kept"
sh_expect 1 "ls kept-long-name.txt" '^kept-long-name\.txt +5$'

# Redirection and pipelines (measured session).
sh_expect 1 "echo hello pipe > p.txt"
sh_expect 1 "cat p.txt" '^hello pipe$'
sh_expect 1 "echo more >> p.txt"
sh_expect 2 "cat p.txt" '^hello pipe$' '^more$'
sh_expect 1 "cat p.txt | wc" '^2 3 16$'
sh_expect 1 "cat demo.txt | grep line" '^This is line three\.$'
sh_expect 1 "wc < demo.txt" '^3 14 73$'
sh_expect 1 "cat demo.txt | grep ll | wc" '^2 10 53$'
sh_expect 1 "pipet" '^pipet: ok$'
if grep -q "pipet: FAIL" "$LOG"; then
    echo "test: FAIL - pipet reported a failing check (fds not closed at process exit?)"
    status=1
fi
sh_expect 1 "busy | wc" '^sh: wc: exited with status 130$'
sh_expect 1 "nosuch | wc" '^sh: nosuch: not found$'
sh_expect 1 "echo after pipes" '^after pipes$'

# Current directory, relative paths, PATH-style lookup and `exec` (measured
# session). `pwd` shows the path as typed to `cd` (`/d1`, not re-cased from
# the on-disk `D1`). The second `ls` and `hello` are the ones run from /d1.
sh_expect 1 "pwd" '^/$'
sh_expect 1 "mkdir d1"
sh_expect 1 "cd d1"
sh_expect 2 "pwd" '^/d1$'
sh_expect 1 "wr f.txt hi"
sh_expect 1 "cat f.txt" '^hi$'
sh_expect 2 "ls" '^F\.TXT +3$'
sh_expect 1 "hello" '^hello from user mode$'
sh_expect 1 "cd .."
sh_expect 3 "pwd" '^/$'
sh_expect 1 "cat d1/f.txt" '^hi$'
sh_expect 1 "cd nosuch" '^sh: cd: nosuch: not found$'
sh_expect 1 "cd home" '^sh: cd: home: not found$'
sh_expect 4 "pwd" '^/$'
esc_2j=$(printf '\033[2J')
if ! ESC_2J="$esc_2j" awk '
    BEGIN { want = ENVIRON["ESC_2J"] }
    /^\$ clear$/ { st = 1; next }
    st && index($0, want) { n++; st = 0 }
    st && /^\$ / { st = 0 }
    END { exit n == 1 ? 0 : 1 }' "$LOG"; then
    echo "test: FAIL - sh: clear did not emit exactly one ESC[2J for its command"
    status=1
fi
if ! grep -q '^builtins: .*clear' "$LOG"; then
    echo "test: FAIL - sh: help does not list clear"
    status=1
fi
sh_expect 1 "exect" '^args: pid=[0-9]+ argc=3$' '^args\.elf$' '^p$' '^q$' '^exec: ok$'
# Close-on-exec across exec and spawn: the warm-up pass (run 1) and the
# measured pass (`sh_expect` scopes to run 2) must both print the ok line.
if ! awk '/^> run sh\.elf$/{runs++; ins=(runs==1); next} /^> /{ins=0} ins && /^\$ exect cloexec$/{st=1; next} ins && st==1 && /^exec: cloexec ok$/{st=2; next} ins && st==2 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: the warm-up 'exect cloexec' did not print 'exec: cloexec ok'"
    status=1
fi
sh_expect 1 "exect cloexec" '^exec: cloexec ok$'
if grep -q "exec: FAIL" "$LOG"; then
    echo "test: FAIL - exect reported a failing check"
    status=1
fi
# `exec hello` is the last command of the measured session: it replaces sh
# (hello prints its line, exits, and the kernel prompt returns with no sh
# prompt in between). The command line may lack its `$ ` prefix: the last
# spawnt orphan prints `sleep: ok` right after the prompt.
if ! awk '/^> run sh\.elf$/{runs++; ins=(runs==2); next} ins && /^(\$ )?exec hello$/{st=1; next} ins && st==1 && /^hello from user mode$/{st=2; next} ins && st==2 && /^\$ /{bad=1} /^> /{if (ins && st==2) ok=1; ins=0} END{exit (ok && !bad)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'exec hello' did not replace the shell (hello output, then the kernel prompt with no sh prompt)"
    status=1
fi

fi
# SMP: the boot marker follows SMP (none with one CPU), no AP is skipped, and
# `smpt` saw at least min(2, SMP) distinct CPUs in the measured session.
if [ "$SMP" -gt 1 ]; then
    if ! grep -q "^\[os\] smp: $SMP cpus online$" "$LOG"; then
        echo "test: FAIL - boot log lacks '[os] smp: $SMP cpus online'"
        status=1
    fi
    if grep -q "^\[os\] smp: .*did not start\|^\[os\] smp: .*skipped" "$LOG"; then
        echo "test: FAIL - an application processor did not start"
        status=1
    fi
else
    if grep -q "^\[os\] smp:" "$LOG"; then
        echo "test: FAIL - SMP=1 must not print an smp: boot line"
        status=1
    fi
fi
if [ "$SHARD" = sh ]; then
sh_expect 1 "smpt" "^smp: cpus seen [0-9]+ of $SMP\$" '^smp: ok$'
if grep -q "smp: FAIL" "$LOG"; then
    echo "test: FAIL - smpt reported a failing check"
    status=1
fi

# P10 userland programs (measured sh session; tests/ext.sh also runs them in
# the warm-up session so their ELF snapshots are warm).
sh_expect 1 "waitt" '^wait_any: timeout$' '^wait_any: ok$'
sh_expect 1 "shmt" '^shm: ok$'
sh_expect 1 "ptyt" '^pty: ok$'
sh_expect 1 "sockt" '^sock: stream ok$' '^sock: ok$'

fi
if grep -q "wait_any: FAIL\|shm: FAIL\|pty: FAIL\|sock: FAIL" "$LOG"; then
    echo "test: FAIL - a P10 userland test reported a failing check"
    status=1
fi
if grep -q '^gfx: FAIL\|^term: FAIL\|^procs: FAIL' "$LOG"; then
    echo "test: FAIL - a P11 GUI or process-limit test reported a failing check"
    status=1
fi
if [ "$SHARD" = net ]; then
# Networking. The boot marker exists only when QEMU gave the guest a NIC
# (NET=1); with `-nic none` there is no `net:` line at all and the kernel boots
# as before. `nett` (local sockets) runs in both modes; with a NIC the guest's
# udpecho served the three host datagrams (sender = the slirp gateway
# 10.0.2.2) and the host listener got udpsend's datagram.
if [ "$NET" = 1 ]; then
    if ! grep -q '^\[os\] net: virtio-net [0-9a-f:]* ip 10\.0\.2\.15$' "$LOG"; then
        echo "test: FAIL - boot log lacks '[os] net: virtio-net <mac> ip 10.0.2.15'"
        status=1
    fi
else
    if grep -q '^\[os\] net:' "$LOG"; then
        echo "test: FAIL - NET=0 must not print a net: boot line"
        status=1
    fi
    sh_expect 1 "netd mac" '^netd: mac none$'
    if [ "$(log_count '^netd: mac none$')" -lt 2 ]; then
        echo "test: FAIL - NET=0 netd mac did not report 'none' in both sessions"
        status=1
    fi
fi
if grep -q "net: FAIL\|tcp: FAIL\|udpecho: .*failed\|udpsend: .*failed\|netd: .*FAIL" "$LOG"; then
    echo "test: FAIL - a network program reported a failure"
    status=1
fi
sh_expect 1 "nett" '^net: ok$'
sh_expect 1 "netd wait_any" '^wait_any: sock timeout$' '^wait_any: sock$'
sh_expect 1 "tcpt loopback 7001" '^tcp: echo$' '^tcp: eof$' '^tcp: close$' '^tcp: echo$' '^tcp: eof$' '^tcp: close$' '^tcp: refused$' '^tcp: loopback$'
sh_expect 1 "ping -c 2 -W 500 127.0.0.1" '^ping: 127\.0\.0\.1 rtt 0 ms$' '^ping: 127\.0\.0\.1 rtt 0 ms$' '^ping: sent 2 received 2$'
sh_expect 1 "ping -c 2 -W 500 10.0.2.15" '^ping: 10\.0\.2\.15 rtt 0 ms$' '^ping: 10\.0\.2\.15 rtt 0 ms$' '^ping: sent 2 received 2$'
if [ "${NET_TCP_LOOPBACK_OK:-0}" != 1 ] || [ "${NET_PING_LOOPBACK_OK:-0}" != 1 ] \
    || [ "$(log_count '^tcp: loopback$')" -lt 2 ] \
    || [ "$(log_count '^ping: 127\.0\.0\.1 rtt 0 ms$')" -lt 4 ] \
    || [ "$(log_count '^ping: 10\.0\.2\.15 rtt 0 ms$')" -lt 4 ] \
    || [ "$(log_count '^ping: sent 2 received 2$')" -lt 4 ]; then
    echo "test: FAIL - loopback TCP/ICMP markers missing from a warm-up or measured net session"
    status=1
fi
if [ "$NET" = 1 ]; then
    sh_expect 1 "netd mac" '^netd: mac 52:54:00:12:34:56$'
    if [ "$(log_count '^netd: mac 52:54:00:12:34:56$')" -lt 10 ]; then
        echo "test: FAIL - netd mac markers missing from a warm-up or measured net session"
        status=1
    fi
    sh_expect 1 "netd dhcp" '^netd: dhcp 10\.0\.2\.15$' '^netd: dhcp dns 10\.0\.2\.3$' '^netd: dhcp ok$'
    sh_expect 1 "netd dns 10.0.2.2 $NET_P3 example.test" '^dns: ok 10\.0\.2\.99$'
    if [ "${NET_DHCP_OK:-0}" != 1 ] || [ "${NET_DNS_OK:-0}" != 1 ] || ! grep -q '^host: dns ok$' build/dns.out; then
        echo "test: FAIL - host: netd DHCP/DNS did not complete on both host and guest"
        status=1
    fi
    if [ "$(log_count '^netd: dhcp ok$')" -lt 2 ] || [ "$(log_count '^dns: ok 10\.0\.2\.99$')" -lt 2 ] || [ "$(log_count '^wait_any: sock$')" -lt 2 ] || [ "$(log_count '^udp: echo$')" -lt 2 ]; then
        echo "test: FAIL - P12 markers missing from a warm-up or measured net session"
        status=1
    fi
    if ! awk "$SHS"' ins && /^\$ udpecho 7 3 &$/{st=1; next} ins && st>=1 && /udpecho: listening on 7$/{l=1} ins && st>=1 && /udpecho: 14 bytes from 10\.0\.2\.2:[0-9]+$/{a=1} ins && st>=1 && /udpecho: 200 bytes from 10\.0\.2\.2:[0-9]+$/{b=1} ins && st>=1 && /udpecho: 1400 bytes from 10\.0\.2\.2:[0-9]+$/{c=1} ins && l && a && b && c && /^\[[0-9]+\] done \(status 0\)$/{ok=1} END{exit ok?0:1}' "$LOG"; then
        echo "test: FAIL - sh: 'udpecho 7 3 &' did not serve the 14/200/1400-byte datagrams from 10.0.2.2 and finish with '[N] done (status 0)'"
        status=1
    fi
    sh_expect 1 "udpsend 10.0.2.2 $NET_P2 hello-basalt" "^udpsend: 12 bytes to 10\\.0\\.2\\.2:$NET_P2\$"
    if [ "${NET_ECHO_OK:-0}" != 1 ] || ! grep -q '^host: udp echo ok$' build/udp_echo.out; then
        echo "test: FAIL - host: the guest did not echo the datagrams byte for byte"
        status=1
    fi
    if [ "${NET_RECV_OK:-0}" != 1 ] || ! grep -q '^host: udp recv ok$' build/udp_recv.out; then
        echo "test: FAIL - host: the listener did not receive the guest's datagram"
        status=1
    fi
    sh_expect 1 "tcpt checks $NET_TCP_CLOSED" '^tcp: limit$' '^tcp: refused$'
    sh_expect 1 "tcpt outbound 10.0.2.2 $NET_TCP_ECHO" '^tcp: connect$' '^tcp: echo$' '^tcp: eof$' '^tcp: close$'
    sh_expect 1 "tcpt http 10.0.2.2 $NET_TCP_HTTP" '^tcp: connect$' '^tcp: http$' '^tcp: close$'
    sh_expect 1 "tcpt closeburst 10.0.2.2 $NET_TCP_HTTP 12" '^tcp: closeburst$'
    if [ "${NET_TCP_CHECKS_OK:-0}" != 1 ] || [ "${NET_TCP_ECHO_OK:-0}" != 1 ] \
        || [ "${NET_TCP_HTTP_OK:-0}" != 1 ] || [ "${NET_TCP_CONNECT_OK:-0}" != 1 ] \
        || [ "${NET_TCP_CLOSE_OK:-0}" != 1 ] \
        || ! grep -q '^host: tcp ok$' build/tcp_echo.out \
        || ! grep -q '^host: tcp ok$' build/tcp_http.out \
        || ! grep -q '^host: tcp ok$' build/tcp_close.out \
        || ! grep -q '^host: tcp ok$' build/tcp_connect.out; then
        echo "test: FAIL - host: TCP echo/http/close-race/connect-echo tests did not all complete"
        status=1
    fi
    if [ "$(log_count '^tcp: limit$')" -lt 2 ] \
        || [ "$(log_count '^tcp: refused$')" -lt 2 ] \
        || [ "$(log_count '^tcp: connect$')" -lt 4 ] \
        || [ "$(log_count '^tcp: echo$')" -lt 4 ] \
        || [ "$(log_count '^tcp: eof$')" -lt 4 ] \
        || [ "$(log_count '^tcp: close$')" -lt 6 ] \
        || [ "$(log_count 'tcp: listen$')" -lt 2 ] \
        || [ "$(log_count 'tcp: accept$')" -lt 2 ] \
        || [ "$(log_count '^tcp: http$')" -lt 2 ] \
        || [ "$(log_count '^tcp: closeburst$')" -lt 2 ]; then
        echo "test: FAIL - P13 TCP markers missing from a warm-up or measured net session"
        status=1
    fi
    # P13.1 curl: netd dhcp writes /tmp/net.cfg and persistent /NET.CFG
    # (ip/gw/mask/dns); netd load reads /NET.CFG; HTTP/upload and DNS
    # precedence (-n > /tmp/net.cfg > /NET.CFG > default).
    sh_expect 1 "cat /tmp/net.cfg" '^ip 10\.0\.2\.15$' '^gw 10\.0\.2\.2$' '^mask 255\.255\.255\.0$' '^dns 10\.0\.2\.3$' '^lease [0-9]+$' '^t1 [0-9]+$' '^t2 [0-9]+$'
    sh_expect 1 "cat /NET.CFG" '^ip 10\.0\.2\.15$' '^gw 10\.0\.2\.2$' '^mask 255\.255\.255\.0$' '^dns 10\.0\.2\.3$' '^lease [0-9]+$' '^t1 [0-9]+$' '^t2 [0-9]+$'
    sh_expect 1 "netd load" '^netd: load 10\.0\.2\.15$' '^netd: load dns 10\.0\.2\.3$' '^netd: load ok$'
    sh_expect 2 "netd load" '^netd: load: invalid ip$' '^sh: netd: exited with status 1$'
    sh_expect 1 "curl http://10.0.2.2:$NET_HTTP/hello" '^hello-http$'
    sh_block "curl -i http://10.0.2.2:$NET_HTTP/hello" order '^HTTP/1\.1 200 OK[[:space:]]*$' '^X-Test: basalt[[:space:]]*$' '^hello-http$'
    sh_block "curl -I http://10.0.2.2:$NET_HTTP/hello" each '^HTTP/1\.1 200 OK[[:space:]]*$' '^X-Test: basalt[[:space:]]*$'
    sh_block "curl -I http://10.0.2.2:$NET_HTTP/hello" none '^hello-http'
    sh_block "curl -o /tmp/h.bin http://10.0.2.2:$NET_HTTP/big" none '^sh: curl:' '^curl:'
    sh_expect 1 "wc /tmp/h.bin" '^512 512 32768 /tmp/h\.bin$'
    sh_expect 1 "curl http://10.0.2.2:$NET_HTTP/chunked" '^chunk-one$' '^chunk-two$'
    sh_expect 1 "curl -L http://10.0.2.2:$NET_HTTP/redirect" '^hello-http$'
    sh_expect 1 "curl -L http://10.0.2.2:$NET_HTTP/redir-abs" '^hello-http$'
    sh_expect 1 "curl -L http://10.0.2.2:$NET_HTTP/redir-loop" '^curl: too many redirects$' '^sh: curl: exited with status 1$'
    sh_expect 1 "curl --cacert /TLS_CA.PEM -L http://10.0.2.2:$NET_HTTP/redir-https" '^hello-http$'
    sh_expect 1 "curl --cacert /TLS_CA.PEM https://fake.test:$NET_HTTPS/hello" '^hello-http$'
    sh_block "curl -s --cacert /NP.PEM https://10.0.2.2:$NET_HTTPS/hello" each '^sh: curl: exited with status 1$'
    sh_block "curl -s --cacert /NP.PEM https://10.0.2.2:$NET_HTTPS/hello" none '^curl:'
    sh_expect 1 "curl -n 10.0.2.2:$NET_P3 http://fake.test:$NET_HTTP/hello" '^hello-http$'
    sh_expect 1 "curl http://fake.test:$NET_HTTP/hello" '^hello-http$'
    sh_expect 2 "curl http://fake.test:$NET_HTTP/hello" '^hello-http$'
    sh_expect 1 "curl -T /tmp/up.txt http://10.0.2.2:$NET_HTTP/upload" '^ok$'
    sh_expect 1 "curl -d hello-post http://10.0.2.2:$NET_HTTP/upload" '^ok$'
    sh_block "curl --cacert /TLS_CA.PEM -i https://10.0.2.2:$NET_HTTPS/hello" order '^HTTP/1\.1 200 OK[[:space:]]*$' '^X-Test: basalt[[:space:]]*$' '^hello-http$'
    sh_block "curl --cacert /TLS_CA.PEM -I https://10.0.2.2:$NET_HTTPS/hello" each '^HTTP/1\.1 200 OK[[:space:]]*$' '^X-Test: basalt[[:space:]]*$'
    sh_block "curl --cacert /TLS_CA.PEM -I https://10.0.2.2:$NET_HTTPS/hello" none '^hello-http'
    sh_block "curl --cacert /TLS_CA.PEM -o /tmp/hs.bin https://10.0.2.2:$NET_HTTPS/big" none '^sh: curl:' '^curl:'
    sh_expect 1 "wc /tmp/hs.bin" '^512 512 32768 /tmp/hs\.bin$'
    sh_expect 1 "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/chunked" '^chunk-one$' '^chunk-two$'
    sh_expect 1 "curl --cacert /TLS_CA.PEM -L https://10.0.2.2:$NET_HTTPS/redirect" '^hello-http$'
    sh_expect 1 "curl --cacert /TLS_CA.PEM -L https://10.0.2.2:$NET_HTTPS/redir-abs" '^hello-http$'
    sh_expect 1 "curl --cacert /TLS_CA.PEM -T /tmp/up.txt https://10.0.2.2:$NET_HTTPS/upload" '^ok$'
    sh_expect 1 "curl --cacert /TLS_CA.PEM -d hello-post https://10.0.2.2:$NET_HTTPS/upload" '^ok$'
    sh_expect 1 "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/hello" '^curl: TLS certificate untrusted$' '^sh: curl: exited with status 1$'
    sh_expect 2 "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/hello" '^curl: TLS certificate hostname mismatch$' '^sh: curl: exited with status 1$'
    sh_expect 3 "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/hello" '^curl: TLS certificate expired$' '^sh: curl: exited with status 1$'
    sh_expect 4 "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/hello" '^curl: TLS 1\.3 required$' '^sh: curl: exited with status 1$'
    sh_expect 5 "curl --cacert /TLS_CA.PEM https://10.0.2.2:$NET_HTTPS/hello" '^hello-http$'
sh_expect 1 "curl --cacert /TLSP384.PEM https://10.0.2.2:$NET_HTTPS/hello" '^hello-http$'
    sh_block "curl -o /tmp/nf.txt http://10.0.2.2:$NET_HTTP/notfound" none '^sh: curl:' '^curl:'
    sh_expect 1 "cat /tmp/nf.txt" '^not-found$'
    sh_expect 1 "wr /tmp/curlf.txt old"
    sh_expect 1 "curl -o /tmp/curlf.txt http://10.0.2.2:$NET_HTTP/hello"
    sh_expect 1 "cat /tmp/curlf.txt" '^hello-http$'
    sh_expect 1 "ls /tmp/curlf.txt.tmp" '^ls: /tmp/curlf\.txt\.tmp: not found$' '^sh: ls: exited with status 1$'
    sh_expect 1 "curl -o /tmp/curlf.txt http://10.0.2.2:$NET_TCP_CLOSED/" '^curl: connect failed$' '^sh: curl: exited with status 1$'
    sh_expect 2 "cat /tmp/curlf.txt" '^hello-http$'
    sh_expect 2 "ls /tmp/curlf.txt.tmp" '^ls: /tmp/curlf\.txt\.tmp: not found$' '^sh: ls: exited with status 1$'
    sh_expect 1 "rm /tmp/curlf.txt"
    sh_expect 1 "curl http://10.0.2.2:$NET_TCP_CLOSED/" '^curl: connect failed$' '^sh: curl: exited with status 1$'
    sh_expect 1 "curl ftp://example.test/" '^curl: unsupported scheme$' '^sh: curl: exited with status 1$'
    sh_block "curl" each '^curl: usage: curl \[options\] URL$' '^sh: curl: exited with status 2$'
    if [ "${NET_CURL_OK:-0}" != 1 ] \
        || ! grep -q '^host: http ok$' build/http.out \
        || ! grep -q '^host: https ok$' build/https.out \
        || ! grep -q '^host: https ok$' build/https_ec.out \
        || ! grep -q '^host: https ok$' build/https_p384.out \
        || ! grep -q '^host: dns ok$' build/curl_dns.out \
        || grep -q '^host: FAIL' build/http.out build/https.out build/https_ec.out build/https_p384.out build/curl_dns.out \
        || grep -q '^host: FAIL' build/https_self.out build/https_wrong.out build/https_expired.out build/https_tls12.out; then
        echo "test: FAIL - host: curl DNS/HTTP/HTTPS helpers did not complete cleanly"
        status=1
    fi
    http_reqs=$(grep -c -E '^host: http (GET|HEAD|PUT|POST) ' build/http.out 2>/dev/null || true)
    if [ "$http_reqs" -ne 23 ] \
        || [ "$(grep -c '^host: http HEAD /hello 200$' build/http.out 2>/dev/null || true)" -ne 1 ] \
        || [ "$(grep -c '^host: http GET /redir-loop 302$' build/http.out 2>/dev/null || true)" -ne 6 ] \
        || [ "$(grep -c '^host: http PUT /upload 200$' build/http.out 2>/dev/null || true)" -ne 1 ] \
        || [ "$(grep -c '^host: http POST /upload 200$' build/http.out 2>/dev/null || true)" -ne 1 ] \
        || [ "$(grep -c '^host: http upload PUT 13$' build/http.out 2>/dev/null || true)" -ne 1 ] \
        || [ "$(grep -c '^host: http upload POST 10$' build/http.out 2>/dev/null || true)" -ne 1 ]; then
        echo "test: FAIL - host: HTTP server served $http_reqs requests (expected 23; 1 HEAD, 6 redir-loop, PUT/POST upload)"
        status=1
    fi
    printf 'hello-post' > "$D/http_upload.exp"
    if ! cmp -s "$D/http_upload.bin" "$D/http_upload.exp"; then
        echo "test: FAIL - host: upload file is not 'hello-post'"
        status=1
    fi
    https_reqs=$(grep -c -E '^host: https (GET|HEAD|PUT|POST) ' build/https.out 2>/dev/null || true)
    if [ "$https_reqs" -ne 12 ] \
        || [ "$(grep -c '^host: https HEAD /hello 200$' build/https.out 2>/dev/null || true)" -ne 1 ] \
        || [ "$(grep -c '^host: https GET /hello 200$' build/https.out 2>/dev/null || true)" -ne 5 ] \
        || [ "$(grep -c '^host: https PUT /upload 200$' build/https.out 2>/dev/null || true)" -ne 1 ] \
        || [ "$(grep -c '^host: https POST /upload 200$' build/https.out 2>/dev/null || true)" -ne 1 ] \
        || [ "$(grep -c '^host: https upload PUT 13$' build/https.out 2>/dev/null || true)" -ne 1 ] \
        || [ "$(grep -c '^host: https upload POST 10$' build/https.out 2>/dev/null || true)" -ne 1 ]; then
        echo "test: FAIL - host: HTTPS server served $https_reqs requests (expected 12; HEAD, 5 GET hello, PUT/POST)"
        status=1
    fi
    if ! cmp -s "$D/https_upload.bin" "$D/http_upload.exp"; then
        echo "test: FAIL - host: HTTPS upload file is not 'hello-post'"
        status=1
    fi
    if [ "$(log_count '^dns 10\.0\.2\.3$')" -lt 4 ] \
        || [ "$(log_count '^gw 10\.0\.2\.2$')" -lt 4 ] \
        || [ "$(log_count '^mask 255\.255\.255\.0$')" -lt 4 ] \
        || [ "$(log_count '^ip 10\.0\.2\.15$')" -lt 4 ] \
        || [ "$(log_count '^ok$')" -lt 4 ] \
        || [ "$(log_count '^netd: load ok$')" -lt 2 ] \
        || [ "$(log_count '^netd: load: invalid ip$')" -lt 2 ] \
        || [ "$(log_count '^hello-http$')" -lt 12 ] \
        || [ "$(log_count '^chunk-one$')" -lt 2 ] \
        || [ "$(log_count '^chunk-two$')" -lt 2 ] \
        || [ "$(log_count '^HTTP/1\.1 200 OK')" -lt 4 ] \
        || [ "$(log_count '^X-Test: basalt')" -lt 4 ] \
        || [ "$(log_count '^not-found$')" -lt 2 ] \
        || [ "$(log_count '^512 512 32768 /tmp/h\.bin$')" -lt 2 ] \
        || [ "$(log_count '^512 512 32768 /tmp/hs\.bin$')" -lt 2 ] \
        || [ "$(log_count '^curl: TLS certificate untrusted$')" -lt 2 ] \
        || [ "$(log_count '^curl: TLS certificate hostname mismatch$')" -lt 2 ] \
        || [ "$(log_count '^curl: TLS certificate expired$')" -lt 2 ] \
        || [ "$(log_count '^curl: TLS 1\.3 required$')" -lt 2 ] \
        || [ "$(log_count '^curl: unsupported scheme$')" -lt 2 ] \
        || [ "$(log_count '^curl: connect failed$')" -lt 2 ] \
        || [ "$(log_count '^curl: too many redirects$')" -lt 2 ] \
        || [ "$(log_count '^curl: usage: curl \[options\] URL$')" -lt 2 ] \
        || [ "$(log_count '^sh: curl: exited with status 1$')" -lt 12 ] \
        || [ "$(log_count '^sh: curl: exited with status 2$')" -lt 2 ]; then
        echo "test: FAIL - P13.1 curl markers missing from a warm-up or measured net session"
        status=1
    fi
    # P13.2 NTP: fixed epoch 1893456000 = 2030-01-01 00:00:00 UTC; literal
    # IPv4 and hostname (DNS via /tmp/net.cfg) each set the RTC. `date` runs
    # in a separate process after settime, so allow the RTC to tick over the
    # next second (00 or 01) between the NTP call and `date`.
    sh_expect 1 "ntp 10.0.2.2:$NET_P4" '^ntp: 1893456000$'
    sh_expect 1 "date" '^date: 2030-01-01 00:00:0[01]$'
    sh_expect 1 "ntp fake.test:$NET_P4" '^ntp: 1893456000$'
    if [ "${NET_NTP_OK:-0}" != 1 ] \
        || ! grep -q '^host: ntp ok$' build/ntp.out \
        || ! grep -q '^host: dns ok$' build/ntp_dns.out \
        || [ "$(grep -c '^host: ntp request$' build/ntp.out 2>/dev/null || true)" -ne 2 ] \
        || grep -q '^host: FAIL' build/ntp.out build/ntp_dns.out; then
        echo "test: FAIL - host: NTP DNS/responder helpers did not complete cleanly"
        status=1
    fi
    if [ "$(log_count '^ntp: 1893456000$')" -lt 4 ] \
        || [ "$(log_count '^date: 2030-01-01 00:00:0[01]$')" -lt 2 ]; then
        echo "test: FAIL - NTP output/date markers missing from warm-up or measured net session"
        status=1
    fi
    sh_expect 1 "ping -c 2 -W 1000 10.0.2.2" '^ping: 10\.0\.2\.2 rtt [0-9]+ ms$' '^ping: 10\.0\.2\.2 rtt [0-9]+ ms$' '^ping: sent 2 received 2$'
    if [ "$(log_count '^ping: 10\.0\.2\.2 rtt [0-9][0-9]* ms$')" -lt 4 ]; then
        echo "test: FAIL - slirp gateway ping replies missing from warm-up or measured net session"
        status=1
    fi
    sh_expect 1 "ping -c 1 -W 200 192.0.2.1" '^ping: timeout$' '^ping: sent 1 received 0$' '^sh: ping: exited with status 1$'
    if [ "${NET_PING_TIMEOUT_OK:-0}" != 1 ] \
        || [ "$(log_count '^ping: sent 1 received 0$')" -lt 2 ] \
        || [ "$(log_count '^sh: ping: exited with status 1$')" -lt 2 ]; then
        echo "test: FAIL - ping timeout path markers missing from warm-up or measured net session"
        status=1
    fi
    # Wave 2: MAC ABI/atomic config temp, DHCP daemon discovery/renewal,
    # supervisor restart/shutdown and supervised netd daemon.
    sh_expect 1 'cmp /NET.CFG /tmp/cfg.keep; echo cfg-$?' '^cfg-0$'
    sh_block "cat /NET.CFG" each '^lease 60$' '^t1 10$' '^t2 20$'
    sh_block "cat /tmp/net.cfg" each '^lease 60$' '^t1 10$' '^t2 20$'
    sh_block "cat /NET.TMP" none '^ip ' '^lease '
    if [ "$(log_count '^cat: /NET\.TMP: not found$')" -lt 6 ] \
        || [ "$(log_count '^netd: dhcp warn: /NET\.CFG$')" -lt 2 ] \
        || [ "$(log_count '^netd: daemon start$')" -lt 8 ] \
        || [ "$(log_count '^netd: lease 10\.0\.2\.15 t1 [0-9][0-9]* t2 [0-9][0-9]*$')" -lt 6 ] \
        || [ "$(log_count '^netd: renew 10\.0\.2\.15 t1 10 t2 20$')" -lt 2 ] \
        || [ "$(log_count '^netd: nak$')" -lt 2 ] \
        || [ "$(log_count '^netd: daemon load 10\.0\.2\.15$')" -lt 4 ] \
        || [ "$(log_count '^netd: daemon exit$')" -lt 8 ] \
        || [ "$(log_count '^supervisor: start BAD$')" -lt 2 ] \
        || [ "$(log_count '^supervisor: restart BAD (status 1)$')" -lt 2 ] \
        || [ "$(log_count '^supervisor: start NETD$')" -lt 2 ] \
        || [ "$(log_count '^supervisor: too many services (max 8)$')" -lt 2 ] \
        || [ "$(log_count '^supervisor: start S1$')" -lt 2 ] \
        || [ "$(log_count '^supervisor: start S8$')" -lt 2 ] \
        || [ "$(log_count '^supervisor: start S9$')" -ne 0 ] \
        || [ "$(log_count '^supervisor: exit$')" -lt 6 ]; then
        echo "test: FAIL - Wave 2 netd daemon/atomic-config/supervisor markers missing from warm-up or measured session"
        status=1
    fi
    if grep -q '^netd: daemon warn\|^netd: daemon config error\|^supervisor: spawn error' "$LOG"; then
        echo "test: FAIL - netd daemon or supervisor reported a warning/error marker"
        status=1
    fi
    if ! grep -q '^host: dhcp ok$' build/dhcp_renew.out \
        || ! grep -q '^host: dhcp request chaddr 52:54:00:12:34:56$' build/dhcp_renew.out \
        || grep -q '^host: FAIL' build/dhcp_renew.out \
        || ! grep -q '^host: dhcp ok$' build/dhcp_nak.out \
        || ! grep -q '^host: dhcp request chaddr 52:54:00:12:34:56$' build/dhcp_nak.out \
        || grep -q '^host: FAIL' build/dhcp_nak.out; then
        echo "test: FAIL - host: fake DHCP renewal/NAK helpers did not complete cleanly"
        status=1
    fi
    cat build/udp_echo.out build/udp_recv.out build/tcp_echo.out build/tcp_http.out build/tcp_connect.out build/http.out build/https.out build/https_ec.out build/https_p384.out build/https_self.out build/https_wrong.out build/https_expired.out build/https_tls12.out build/curl_dns.out build/ntp.out build/ntp_dns.out build/dhcp_renew.out build/dhcp_nak.out
fi

fi
if [ "$SHARD" = sh ]; then
# Shell language: quoting, variables, lists, glob (mount-aware case),
# history, quoted redirection and empty-expansion errors.
sh_expect 1 'echo config: $CONFIG' '^config: ok$'
sh_expect 1 "echo one" '^one$'
sh_expect 1 "history" '^1 echo one$'
sh_expect 1 "!!" '^one$'
sh_expect 1 "!1" '^one$'
sh_expect 1 "echo '!!'" '^!!$'
sh_expect 1 'echo "!!"' '^!!$'
sh_expect 1 "echo 'a b'" '^a b$'
sh_expect 1 'echo "a b"' '^a b$'
sh_expect 1 'echo a\ b' '^a b$'
sh_expect 1 'X=hello; echo $X' '^hello$'
sh_expect 1 'echo ${X}' '^hello$'
sh_expect 1 'echo $UNSET' '^$'
sh_expect 1 "echo ''" '^$'
sh_expect 1 'echo ""' '^$'
sh_expect 1 'CMD=hello; $CMD' '^hello from user mode$'
sh_expect 1 '$UNSET' '^sh: empty command$'
sh_expect 1 'echo hi > $UNSET' '^sh: empty redirection target$'
sh_expect 1 'true && echo yes' '^yes$'
sh_expect 1 'false && echo no; echo after' '^after$'
sh_expect 1 'false || echo alt' '^alt$'
sh_expect 1 'false; echo $?' '^1$'
sh_expect 1 'true; echo $?' '^0$'
sh_expect 1 'echo a; echo b' '^a$' '^b$'
sh_expect 1 'echo a&&echo b' '^a$' '^b$'
sh_expect 1 'echo a||echo b' '^a$'
sh_expect 1 "echo 'a&&b'" '^a&&b$'
sh_expect 1 'echo nope & && echo bad' '^sh: syntax error$'
sh_expect 1 'echo m*' '^MIXED\.TXT$'
sh_expect 1 'echo *.txt' '^NOTE\.TXT MIXED\.TXT$'
sh_expect 1 'echo a?' '^A1$'
sh_expect 1 'echo nomatch*.txt' '^nomatch\*\.txt$'
sh_expect 1 "echo '*.txt'" '^\*\.txt$'
sh_expect 1 'echo globdir/N*.TXT' '^globdir/NOTE\.TXT$'
sh_expect 1 'echo g*/N*.TXT' '^GLOBDIR/NOTE\.TXT$'
sh_expect 1 'echo C*.txt' '^Case\.txt$'
sh_expect 1 'echo c*.txt' '^case\.txt$'
sh_expect 1 'echo hi > "redir name.txt"'
sh_expect 1 'cat "redir name.txt"' '^hi$'
sh_expect 1 'false; X=keep; echo $?' '^1$'
sh_expect 1 'echo $abcdefghijklmnopqrstuvwxyzabcdefg' '^sh: variable name too long$'
sh_expect 1 'echo ${}' '^sh: bad variable name$'
sh_expect 1 'echo "${a b}"' '^sh: bad variable name$'
if ! grep -q '^s16$' "$LOG"; then
    echo "test: FAIL - sh: a 16-item list ending in ';' was rejected"
    status=1
fi
if ! grep -q '^a16$' "$LOG"; then
    echo "test: FAIL - sh: a 16-item list ending in '&' was rejected"
    status=1
fi
if ! awk '/^sh: too many list commands$/{e=1} /^after-list17$/{a=1} END{exit (e && a) ? 0 : 1}' "$LOG"; then
    echo "test: FAIL - sh: a 17-item list ending in ';' did not report too many list commands"
    status=1
fi
if grep -q '^tail-semi;$' "$LOG" || grep -q '^tail-amp &$' "$LOG"; then
    echo "test: FAIL - sh: a trailing separator reran the command"
    status=1
fi
sh_expect 1 'echo tail-semi;' '^tail-semi$'
sh_expect 1 'echo shell: glob/quote ok' '^shell: glob/quote ok$'
sh_expect 1 "echo interactive-comment # ignored" '^interactive-comment$'
sh_expect 1 "break" '^sh: break: not in a loop$'
sh_expect 1 'echo interactive-after-break-$?' '^interactive-after-break-1$'
sh_expect 1 "continue" '^sh: continue: not in a loop$'
sh_expect 1 'echo interactive-after-continue-$?' '^interactive-after-continue-1$'
sh_expect 1 "return" '^sh: return: not in a function$'
sh_expect 1 'echo interactive-after-return-$?' '^interactive-after-return-1$'
if ! grep -q '^>> echo interactive-multi$' "$LOG" || ! grep -q '^interactive-multi$' "$LOG"; then
    echo "test: FAIL - sh: interactive multi-line if did not use '>> ' and print interactive-multi"
    status=1
fi
if ! awk '
    BEGIN {
        n = split("if-true elif-true if-else nested-if if-and if-or or-list var-inner for-p for-q for-r forvar-r for-empty redir-one while-1 while-2 while-3 while-done-3 until-once until-done nest-1x break2-done cont-1x cont-2x continue2-done after-fi-1 after-done-1 ok comment quote-hash#ok word-hash#ok glob-globdir/NOTE.TXT glob-globdir/MIXED.TXT glob-globdir/A1 test-empty-1 test-bracket-empty-1 test-one-0 test-one-empty-1 test-z-empty-0 test-z-x-1 test-n-x-0 test-n-empty-1 test-eq-0 test-ne-0 test-ieq-0 test-ine-0 test-lt-0 test-le-0 test-gt-0 test-ge-0 test-bracket-true-0 test-e-0 test-d-0 test-f-0 test-s-0 test-f-dir-1 test-e-missing-1 test-s-dir-1 test-not-0 test-and-0 test-or-0 test-prec-0 test-paren-0 test-badnum-2 test-syntax-2 test-missingbr-2 test-if arith-mul-7 arith-paren-9 arith-unary--3 arith-plus-5 arith-var-4-3 arith-div-3-1 arith-cmp-1-1-0-1-1-0 arith-log-0-1-1-0 arith-bit-16-5-2-7-5 arith-quoted-5 arith-single-$((2+3)) arith-unset-7 arith-empty-4 arith-status-1 arith-while-0 arith-while-1 arith-while-2 arith-while-done-3 arith-for-done-6 arith-status1-1 arith-status0-0 arith-divzero-1 arith-x-9 arith-modzero-1 arith-badvar-1 arith-syntax-1 arith-missing-1 func-outer-status-3 func-top-pos-0-sh func-cont-done-0 func-rec-status-1 func-hello-0 func-hello-2 func-test-test--e-2 func-test-status-0 func-baddef-1 outer-before-outer-A-1 inner-inner-x-y-2 inner-redir outer-mid-7-A outer-bad-1-A loopfn-loopfn-break-1 outer-after-outer-A-1-7 loopfn-loopfn-cont-1 func-math-s-6 func-math-w-2 func-math-even func-math-args-3-mathfn", req, " ")
        nb = split("if-else-bad if-false-bad elif-else-bad if2-bad nested-bad for-empty-bad until-skip-bad nest-break-bad cont-bad outer-break-bad func-cont-bad-1 func-cont-bad-2 func-cont-bad-3 func-math-odd", bad, " ")
    }
    /^control: / { c[substr($0, 10)]++ }
    END {
        for (i = 1; i <= n; i++) if (c[req[i]] < 2) { print "missing control: " req[i]; fail = 1 }
        for (i = 1; i <= nb; i++) if (c[bad[i]] > 0) { print "unexpected control: " bad[i]; fail = 1 }
        exit fail ? 1 : 0
    }' "$LOG"; then
    echo "test: FAIL - sh: control-structure/comment markers missing or wrong in warm-up/measured sessions"
    status=1
fi
if [ "$(log_count '^sh: syntax error$')" -lt 14 ] || [ "$(log_count '^sh: sh: exited with status 1$')" -lt 6 ]; then
    echo "test: FAIL - sh: missing-fi/done and unexpected-keyword syntax errors did not appear in both sessions"
    status=1
fi
if [ "$(log_count '^sh: arithmetic: division by zero$')" -lt 4 ] \
    || [ "$(log_count '^sh: arithmetic: modulo by zero$')" -lt 2 ] \
    || [ "$(log_count '^sh: arithmetic: invalid variable value$')" -lt 2 ] \
    || [ "$(log_count '^sh: arithmetic: syntax error$')" -lt 2 ] \
    || [ "$(grep -cF "sh: arithmetic: missing '))'" "$LOG" || true)" -lt 2 ] \
    || [ "$(log_count '^sh: test: invalid number$')" -lt 2 ] \
    || [ "$(log_count '^sh: test: missing argument$')" -lt 2 ] \
    || [ "$(grep -cF "sh: test: missing ']'" "$LOG" || true)" -lt 2 ] \
    || [ "$(log_count '^sh: too deeply nested$')" -lt 2 ] \
    || [ "$(log_count '^sh: script tests/badfunc.sh done$')" -lt 2 ]; then
    echo "test: FAIL - sh: Wave 5 arithmetic/test/function error markers missing"
    status=1
fi
# /proc/dmesg + dmesg.elf: both sessions include boot/init diagnostics.
sh_expect 1 'echo dmesg-kernel-$?' '^dmesg-kernel-0$'
sh_expect 1 'echo dmesg-init-$?' '^dmesg-init-0$'
if [ "$(log_count '^dmesg-kernel-0$')" -lt 2 ] \
    || [ "$(log_count '^dmesg-init-0$')" -lt 2 ]; then
    echo "test: FAIL - sh: dmesg did not include boot/init diagnostics in both sessions"
    status=1
fi
if grep -q '^dmesg: ' "$LOG"; then
    echo "test: FAIL - dmesg reported an error"
    status=1
fi

fi
# Signals and background jobs (measured session).
if [ "$SHARD" = sh ]; then
if grep -q "sig: FAIL\|sigt: FAIL" "$LOG"; then
    echo "test: FAIL - sigt reported a failing check"
    status=1
fi
sh_expect 1 "sigt" '^sigt: in handler$' '^sig: ok$'
# `sigt int`: Ctrl-C runs the SIGINT handler and the program exits normally,
# so the shell reports no `exited with status` line before the next prompt.
if ! awk "$SHS"' ins && /^\$ sigt int$/{st=1; next} ins && st==1 && /^sigt: waiting$/{st=2; next} ins && st==2 && /^sigt: caught SIGINT$/{st=3; next} ins && st>=1 && /exited with status/{bad=1} ins && st==3 && /^\$ /{ok=1; st=0} END{exit (ok && !bad)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'sigt int' + Ctrl-C did not print 'sigt: caught SIGINT' and return to a prompt without an exit-status line"
    status=1
fi
# Background: `[N] <pid>`, jobs lists it, echo runs at once, the finished
# job is reported at a later prompt.
sh_expect 1 "sleep 4000 & echo bglist" '^\[[0-9]+\] [0-9]+$' '^bglist$'
if ! grep -q '^\[15\] [0-9]* running sleep$' "$LOG"; then
    echo "test: FAIL - sh: the empty job table did not number 15 live jobs 1..15 (MAX_PROCS=16 caps live jobs)"
    status=1
fi
sh_expect 2 "jobs" '^\[[0-9]+\] [0-9]+ running sleep$'
sh_expect 1 "echo still" '^still$'
if ! awk "$SHS"' ins && /^(\$ )?echo later$/{st=1; next} ins && st==1 && /^later$/{st=2; next} ins && st==2 && /^\[[0-9]+\] done \(status 0\)$/{st=3; next} ins && st==3 && /^\$ /{ok=1; st=0} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: a finished background job was not reported as '[N] done (status 0)' before the next prompt"
    status=1
fi
# `busy &` ended with `kill -15`: reported with status 143.
if ! awk "$SHS"' ins && /^\$ busy &$/{b=1} ins && b && /^(\$ )?kill -15 [0-9]+$/{k=1} ins && k && /^\[[0-9]+\] done \(status 143\)$/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'kill -15 <pid>' did not end the background job with '[N] done (status 143)'"
    status=1
fi
# `fg` waits for the sleeping job instead of returning at once.
if [ "${FG_MS:-0}" -lt 1000 ]; then
    echo "test: FAIL - sh: 'fg' returned after ${FG_MS:-0} ms (it must wait for the job)"
    status=1
fi

fi
if [ "$SHARD" = fs ]; then
if ! grep -q '^rename: not journaled$' "$LOG" || ! grep -q '^sync: ok$' "$LOG"; then
    echo "test: FAIL - vfst did not report rename/sync success"
    status=1
fi

# `sync` (SYNC.ELF) in the measured fs session: silent exit 0 followed by the
# prompt; the host-side fsck below must stay clean.
sh_expect 1 "sync"
if grep -q '^sync: failed$' "$LOG" || grep -q '^sh: sync: exited with status' "$LOG"; then
    echo "test: FAIL - sh: sync failed or exited non-zero"
    status=1
fi

# Host exchange and P9 time: a host-injected file is readable, the OS-written
# file is checked on the host below, and date -s is read back in this run.
sh_expect 1 "cat HOSTIN.TXT" '^host to os$'
if ! grep -q '^time: set 946684800$' "$LOG"; then
    echo "test: FAIL - date -s did not print 'time: set 946684800'"
    status=1
fi
if ! grep -Eq '^date: 2000-01-01 00:00:[0-5][0-9]$' "$LOG"; then
    echo "test: FAIL - date after -s did not read back 2000-01-01"
    status=1
fi

# Files over 1 MiB (measured session): BIG.BIN is exactly 3145728 bytes, a pipe
# carries all of it, the copy has the same size, and `wr -a` appends to a file
# over 1 MiB (5 more bytes). The kernel shell's `cat` no longer cuts at 1 MiB.
sh_expect 1 "ls big.bin" '^BIG\.BIN +3145728$'
sh_expect 1 "cat big.bin | wc" '^[0-9]+ [0-9]+ 3145728$'
sh_expect 1 "cp big.bin big2.bin"
sh_expect 1 "ls big2.bin" '^BIG2\.BIN +3145728$'
sh_expect 1 "wr -a big.bin tail"
sh_expect 2 "ls big.bin" '^BIG\.BIN +3145733$'
if ! awk '/^> cat big\.bin$/{c=NR} c && NR > c && /^\(binary, 3145728 bytes\):/{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - kernel shell: 'cat big.bin' did not report the full 3145728 bytes (still cut at 1 MiB?)"
    status=1
fi
# Heap boundedness. The kernel heap only grows (one logged page at a time), so
# the pages added during `cp big.bin heapchk.bin` + `rm` (a 3 MiB read and
# write) are exactly its growth. Streaming needs a few directory snapshots and
# FAT pre-images, well under 128 pages; any per-file buffer would add 768+
# pages for 3 MiB (the old whole-file design grew by about 1 MiB per buffer).
if [ -z "${HEAP_G0:-}" ] || [ -z "${HEAP_G1:-}" ] || [ $((HEAP_G1 - HEAP_G0)) -ge 128 ]; then
    echo "test: FAIL - the kernel heap grew by $((${HEAP_G1:-0} - ${HEAP_G0:-0})) pages (>= 128 = 512 KiB) while a 3 MiB file was copied: file data is buffered in the heap"
    status=1
fi
# `cat kernel.elf | wc` counts exactly the bytes `ls kernel.elf` reports.
if ! awk "$SHS"' ins && /^\$ ls kernel\.elf$/{k=1; next} ins && k && /^KERNEL\.ELF +[0-9]+$/{match($0, /[0-9]+$/); a=substr($0, RSTART)+0; k=0} ins && /^\$ cat kernel\.elf \| wc$/{w=1; next} ins && w && /^[0-9]+ [0-9]+ [0-9]+$/{b=$3+0; w=0} END{exit (a>131072 && a==b)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'cat kernel.elf | wc' did not count the byte size 'ls kernel.elf' shows (pipe full/EOF handling)"
    status=1
fi

# K2.ELF is a copy of KERNEL.ELF: equal sizes, and larger than 128 sectors
# (65536 bytes; the kernel image is >131072 bytes), i.e. at least one full
# 128-sector WRITE DMA command.
if ! awk "$SHS"' ins && /^\$ ls kernel\.elf$/{k=1; next} ins && k && /^KERNEL\.ELF +[0-9]+$/{match($0, /[0-9]+$/); a=substr($0, RSTART)+0; k=0} ins && /^\$ ls k2\.elf$/{j=1; next} ins && j && /^K2\.ELF +[0-9]+$/{match($0, /[0-9]+$/); b=substr($0, RSTART)+0; j=0} END{exit (a>131072 && a==b)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ls k2.elf' did not show the same size as 'ls kernel.elf' (> 131072 bytes)"
    status=1
fi

fi
if ! grep -q "^\[os\] fat: bounce buffer 128 sectors$" "$LOG"; then
    echo "test: FAIL - the FAT bounce buffer is not 128 sectors (16 consecutive frames): the 128-sector DMA path is not exercised"
    status=1
fi

if grep -q "flush at teardown failed\|^\[os\] ahci: cmd" "$LOG"; then
    echo "test: FAIL - an AHCI command or a teardown flush failed (see $LOG)"
    status=1
fi

# Kernel shell: `run wrnc.elf` (no close) is flushed by the batch-end cleanup.
if ! awk '/^> run wrnc\.elf$/{st=1; next} st==1 && /^run: loaded .wrnc\.elf./{st=2; next} st==2 && /^> cat wrnc\.txt$/{st=3; next} st==3 && /^teardown$/{st=4; next} st==4 && /^> /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - kernel shell: wrnc.elf's unclosed write did not reach the disk (cat wrnc.txt != teardown)"
    status=1
fi

if [ "$SHARD" = fs ]; then
# --- File tools (measured tools session). head/tail/sort stream; cp opens the
# source before truncating the destination; cp -r/rm -r recurse and clean up;
# mv is copy + unlink. CPR is left for the host-side mtools check below.
sh_expect 1 "head -n 2 demo.txt" '^hello from the ESP$' '^FAT read over AHCI polling works\.$'
sh_expect 1 "tail -n 2 demo.txt" '^FAT read over AHCI polling works\.$' '^This is line three\.$'
sh_expect 1 "cat demo.txt | head -n 1" '^hello from the ESP$'
sh_expect 1 "cat demo.txt | tail -n 2" '^FAT read over AHCI polling works\.$' '^This is line three\.$'
sh_expect 1 "sort demo.txt" '^FAT read over AHCI polling works\.$' '^This is line three\.$' '^hello from the ESP$'
sh_expect 1 "cat demo.txt | sort" '^FAT read over AHCI polling works\.$' '^This is line three\.$' '^hello from the ESP$'
sh_expect 1 "head demo.txt" '^hello from the ESP$' '^FAT read over AHCI polling works\.$' '^This is line three\.$'
sh_expect 1 "tail demo.txt" '^hello from the ESP$' '^FAT read over AHCI polling works\.$' '^This is line three\.$'
sh_expect 1 "head -n 0 demo.txt"
sh_expect 1 "tail -n 0 demo.txt"
sh_expect 1 "tail -n 1000000 big.bin" '^tail: too large -n$' '^sh: tail: exited with status 1$'
sh_expect 1 "tail -n 240 tests/lines.txt | wc" '^240 [0-9]+ [0-9]+$'
sh_expect 1 "tail -n 240 tests/lines.txt | head -n 1" '^line 61$'
sh_expect 1 "tail -n 240 tests/lines.txt | tail -n 1" '^line 300$'
sh_expect 1 "tail -n 241 big.bin" '^tail: too large -n$' '^sh: tail: exited with status 1$'
sh_expect 1 "sort efi" '^sort: efi: is a directory$' '^sh: sort: exited with status 1$'
sh_expect 1 "sort demo.txt extra" '^usage: sort \[-r\] \[-n\] \[-u\] \[file\]$' '^sh: sort: exited with status 2$'
sh_expect 1 "head -n 10 tests/nonl.txt > /tmp/nonl.head"
sh_expect 1 "wc < /tmp/nonl.head" '^0 1 16$'
sh_expect 1 "tail -n 10 tests/nonl.txt > /tmp/nonl.tail"
sh_expect 1 "wc < /tmp/nonl.tail" '^0 1 16$'
sh_expect 1 "head nosuch" '^head: nosuch: not found$' '^sh: head: exited with status 1$'
sh_expect 1 "tail -n 2 efi" '^tail: efi: is a directory$' '^sh: tail: exited with status 1$'
sh_expect 1 "sort nosuch" '^sort: nosuch: not found$' '^sh: sort: exited with status 1$'
sh_expect 1 "head -n" '^usage: head \[-n N\] \[-c N\] \[file\]$' '^sh: head: exited with status 2$'
sh_expect 1 "sort big.bin" '^sort: too large$' '^sh: sort: exited with status 1$'
sh_expect 1 "sort /tmp/s.txt" '^a$' '^b$' '^b$'

sh_expect 1 "cp /tmp/cp1.txt /tmp/cp2.txt"
sh_expect 1 "cat /tmp/cp2.txt" '^alpha$'
sh_expect 1 "cp /tmp/cp1.txt /tmp/cp1.txt" '^cp: /tmp/cp1.txt: source and destination are the same file$' '^sh: cp: exited with status 1$'
sh_expect 1 "cat /tmp/cp1.txt" '^alpha$'
sh_expect 1 "cp /tmp/cp1.txt /tmp/cpd"
sh_expect 1 "cat /tmp/cpd/cp1.txt" '^alpha$'

sh_expect 1 "cp -r cpsrc cpr"
sh_expect 1 "cat cpr/a.txt" '^alpha$'
sh_expect 1 "cat cpr/sub/b.txt" '^beta$'
sh_expect 1 "cp case.txt CASE.TXT" '^cp: case.txt: source and destination are the same file$' '^sh: cp: exited with status 1$'
sh_expect 1 "cat case.txt" '^keep$'
sh_expect 1 "mv case.txt CASE.TXT" '^mv: copy\+unlink ok$'
sh_expect 2 "cat case.txt" '^keep$'
sh_expect 1 "cp -r casedir CASEDIR" '^cp: casedir: cannot copy into itself$' '^sh: cp: exited with status 1$'
sh_expect 1 "cat casedir/a.txt" '^keep$'
sh_expect 1 "cp /tmp/case.txt /tmp/CASE.txt"
sh_expect 1 "cat /tmp/CASE.txt" '^lower$'
sh_expect 1 "cat /tmp/case.txt" '^lower$'
sh_expect 2 "cat /tmp/CASE.txt" '^upper$'
sh_expect 1 "cp -r cpsrc cpd"
sh_expect 1 "cat cpd/cpsrc/sub/b.txt" '^beta$'
sh_expect 1 "cp -r cpsrc cpsrc/sub" '^cp: cpsrc: cannot copy into itself$' '^sh: cp: exited with status 1$'
sh_expect 1 "cat cpsrc/a.txt" '^alpha$'
sh_expect 1 "cp -r cpsrc cpsrc" '^cp: cpsrc: cannot copy into itself$' '^sh: cp: exited with status 1$'
sh_expect 1 "cp -r cpsrc cpd/cpsrc"
sh_expect 1 "rm -r cpsrc"
sh_expect 1 "ls cpsrc" '^ls: cpsrc: not found$' '^sh: ls: exited with status 1$'
sh_expect 1 "rm -r cpd"
sh_expect 1 "rm -r /" '^rm: /: refusing to remove the root$' '^sh: rm: exited with status 1$'
sh_expect 1 "rm -r nosuch" '^rm: nosuch: not found$' '^sh: rm: exited with status 1$'
sh_expect 1 "rm -r /tmp/rms"
sh_expect 1 "ls /tmp/rms" '^ls: /tmp/rms: not found$' '^sh: ls: exited with status 1$'

sh_expect 1 "mv /tmp/mv1.txt /tmp/mv2.txt" '^mv: copy\+unlink ok$'
sh_expect 1 "cat /tmp/mv2.txt" '^one$'
sh_expect 1 "ls /tmp/mv1.txt" '^ls: /tmp/mv1.txt: not found$' '^sh: ls: exited with status 1$'
sh_expect 1 "mv /tmp/mv2.txt /tmp/mv2.txt" '^mv: copy\+unlink ok$'
sh_expect 1 "cat /tmp/mv2.txt" '^one$'
sh_expect 1 "mv /tmp/mv2.txt /tmp/mvd" '^mv: copy\+unlink ok$'
sh_expect 1 "cat /tmp/mvd/mv2.txt" '^one$'
sh_expect 1 "mv /tmp/mvdir /tmp/mvdir2" '^mv: copy\+unlink ok$'
sh_expect 1 "cat /tmp/mvdir2/a.txt" '^dir$'
sh_expect 1 "mv /tmp/mvdir2 /tmp/mvdir2/inside" '^mv: /tmp/mvdir2: cannot move into itself$' '^sh: mv: exited with status 1$'
sh_expect 1 "cat /tmp/mvdir2/a.txt" '^dir$'
sh_expect 1 "mv /tmp/mvdir2 /tmp/mvbad/nosuch" '^mv: /tmp/mvbad/nosuch: cannot create$' '^sh: mv: exited with status 1$'
sh_expect 1 "cat /tmp/mvdir2/a.txt" '^dir$'
sh_expect 1 "mv mvx.txt /tmp/mvx.txt" '^mv: copy\+unlink ok$'
sh_expect 1 "cat /tmp/mvx.txt" '^cross$'
sh_expect 1 "ls mvx.txt" '^ls: mvx.txt: not found$' '^sh: ls: exited with status 1$'
# FAT cross-directory and directory renames through mv (rename is tried
# first; the compatibility marker stays the same).
sh_expect 1 "mkdir rmv rdst"
sh_expect 1 "wr rmv/a.txt mvx"
sh_expect 1 "mv rmv/a.txt rdst/b.txt" '^mv: copy\+unlink ok$'
sh_expect 1 "cat rdst/b.txt" '^mvx$'
sh_expect 1 "ls rmv/a.txt" '^ls: rmv/a.txt: not found$' '^sh: ls: exited with status 1$'
sh_expect 1 "mv rmv rdst/movedd" '^mv: copy\+unlink ok$'
sh_expect 1 "rm -r rdst"
sh_expect 1 "ls rmv" '^ls: rmv: not found$' '^sh: ls: exited with status 1$'
sh_expect 1 "cat abcdefghij" '^x$'
sh_expect 1 "head abcdefghij" '^x$'
sh_expect 1 "tail abcdefghij" '^x$'
sh_expect 1 "sort abcdefghij" '^x$'
sh_expect 1 "cp abcdefghij copyfile"
sh_expect 1 "cat copyfile" '^x$'
sh_expect 1 "mv copyfile movedfile" '^mv: copy\+unlink ok$'
sh_expect 1 "cat movedfile" '^x$'
sh_expect 1 "cp abcdefghij dir"
sh_expect 1 "cat dir/abcdefghij" '^x$'
sh_expect 1 "mv abcdefghij dir" '^mv: copy\+unlink ok$'
sh_expect 2 "cat dir/abcdefghij" '^x$'
sh_expect 1 "rm -r src" '^rm: .*: path too long$' '^rm: .*: cannot remove$' '^sh: rm: exited with status 1$'

# --- New standalone tools (measured tools session; all scratch is /tmp and
# removed by the script so the FAT root stays clean).
sh_expect 1 "touch /tmp/mtouch"
sh_expect 1 "ls /tmp/mtouch" '^mtouch +0$'
sh_expect 1 "wr /tmp/mkeep abc"
sh_expect 1 "touch /tmp/mkeep"
sh_expect 1 "cat /tmp/mkeep" '^abc$'
sh_expect 1 "ls /tmp/mkeep" '^mkeep +4$'
sh_expect 1 "mkdir /tmp/mdir"
sh_expect 1 "touch /tmp/mdir" '^touch: /tmp/mdir: cannot create$' '^sh: touch: exited with status 1$'
sh_expect 1 "touch" '^usage: touch <path>\.\.\.$' '^sh: touch: exited with status 2$'
sh_expect 1 "rm /tmp/mtouch"
sh_expect 1 "rm /tmp/mkeep"
sh_expect 1 "rmdir /tmp/mdir"

sh_expect 1 "wr /tmp/mteesrc hello tee"
sh_expect 1 "cat /tmp/mteesrc | tee /tmp/mtee1" '^hello tee$'
sh_expect 1 "cat /tmp/mtee1" '^hello tee$'
sh_expect 1 "cat /tmp/mteesrc | tee -a /tmp/mtee1" '^hello tee$'
sh_expect 2 "cat /tmp/mtee1" '^hello tee$' '^hello tee$'
sh_expect 1 "cat /tmp/mteesrc | tee efi" '^tee: efi: cannot open$' '^hello tee$' '^sh: tee: exited with status 1$'
sh_expect 1 "rm /tmp/mteesrc"
sh_expect 1 "rm /tmp/mtee1"

sh_expect 1 "wr /tmp/mc1 abc"
sh_expect 1 "wr /tmp/mc2 abx"
sh_expect 1 "wr /tmp/mc3 abc"
sh_expect 1 "wr -a /tmp/mc3 d"
sh_expect 1 "cmp /tmp/mc1 /tmp/mc1"
sh_expect 1 "cmp /tmp/mc1 /tmp/mc2" '^/tmp/mc1 /tmp/mc2 differ: byte 3, line 1$' '^sh: cmp: exited with status 1$'
sh_expect 1 "cmp -s /tmp/mc1 /tmp/mc2" '^sh: cmp: exited with status 1$'
sh_expect 1 "cmp -l /tmp/mc1 /tmp/mc2" '^3 143 170$' '^sh: cmp: exited with status 1$'
sh_expect 1 "cmp /tmp/mc1 /tmp/mc3" '^EOF on /tmp/mc1$' '^sh: cmp: exited with status 1$'
sh_expect 1 "cmp /tmp/mc1 /tmp/mnosuch" '^cmp: /tmp/mnosuch: cannot open$' '^sh: cmp: exited with status 2$'
sh_expect 1 "cmp /tmp/mc1" '^usage: cmp \[-s\] \[-l\] file1 file2$' '^sh: cmp: exited with status 2$'
sh_expect 1 "rm /tmp/mc1 /tmp/mc2 /tmp/mc3"

sh_expect 1 "wr /tmp/md1 alpha"
sh_expect 1 "wr -a /tmp/md1 beta"
sh_expect 1 "wr /tmp/md2 alpha"
sh_expect 1 "wr -a /tmp/md2 gamma"
sh_expect 1 "cp /tmp/md1 /tmp/md3"
sh_expect 1 "diff /tmp/md1 /tmp/md3"
sh_expect 1 "diff /tmp/md1 /tmp/md2 > /tmp/mdout" '^sh: diff: exited with status 1$'
sh_expect 1 "cmp /tmp/mdout /tmp/mdexp"
sh_expect 1 "diff /tmp/mnosuch /tmp/md1" '^diff: /tmp/mnosuch: not found$' '^sh: diff: exited with status 2$'
sh_expect 1 "diff efi /tmp/md1" '^diff: efi: is a directory$' '^sh: diff: exited with status 2$'
sh_expect 1 "diff /tmp/md1" '^usage: diff file1 file2$' '^sh: diff: exited with status 2$'
sh_expect 1 "tail -n 240 tests/lines.txt > /tmp/m512"
sh_expect 1 "tail -n 240 tests/lines.txt >> /tmp/m512"
sh_expect 1 "head -n 32 tests/lines.txt >> /tmp/m512"
sh_expect 1 "diff /tmp/m512 /tmp/m512"
sh_expect 1 "head -n 511 /tmp/m512 > /tmp/m512b"
sh_expect 1 "echo changed >> /tmp/m512b"
sh_expect 1 "echo 512c512 > /tmp/mdexp512"
sh_expect 1 "echo '< line 32' >> /tmp/mdexp512"
sh_expect 1 "echo '> changed' >> /tmp/mdexp512"
sh_expect 1 "diff /tmp/m512 /tmp/m512b > /tmp/mdout512" '^sh: diff: exited with status 1$'
sh_expect 1 "cmp /tmp/mdout512 /tmp/mdexp512"
sh_expect 1 "tail -n 240 tests/lines.txt > /tmp/m513"
sh_expect 1 "tail -n 240 tests/lines.txt >> /tmp/m513"
sh_expect 1 "head -n 33 tests/lines.txt >> /tmp/m513"
sh_expect 1 "diff /tmp/m513 /tmp/m513" '^diff: /tmp/m513: too many lines$' '^sh: diff: exited with status 2$'
sh_expect 1 "rm /tmp/md1 /tmp/md2 /tmp/md3 /tmp/mdexp /tmp/mdout"
sh_expect 1 "rm /tmp/m512 /tmp/m512b /tmp/m513 /tmp/mdexp512 /tmp/mdout512"

sh_expect 1 "wr /tmp/mhx ABC"
sh_expect 1 "hexdump /tmp/mhx" '^00000000: 41 42 43 0a .*ABC\..*$'
sh_expect 1 "hexdump -C /tmp/mhx" '^00000000  41 42 43 0a .*ABC\..*$'
sh_expect 1 "cat /tmp/mhx | hexdump" '^00000000: 41 42 43 0a .*ABC\..*$'
sh_expect 1 "hexdump /tmp/mnosuch" '^hexdump: /tmp/mnosuch: not found$' '^sh: hexdump: exited with status 1$'
sh_expect 1 "hexdump efi" '^hexdump: efi: is a directory$' '^sh: hexdump: exited with status 1$'
sh_expect 1 "hexdump -C /tmp/mhx extra" '^usage: hexdump \[-C\] \[file\]$' '^sh: hexdump: exited with status 2$'
sh_expect 1 "rm /tmp/mhx"

sh_expect 1 "mkdir /tmp/mft"
sh_expect 1 "mkdir /tmp/mft/sub"
sh_expect 1 "wr /tmp/mft/a.txt a"
sh_expect 1 "wr /tmp/mft/b.txt b"
sh_expect 1 "wr /tmp/mft/sub/c.txt c"
sh_expect 1 "find /tmp/mft | sort" '^/tmp/mft$' '^/tmp/mft/a\.txt$' '^/tmp/mft/b\.txt$' '^/tmp/mft/sub$' '^/tmp/mft/sub/c\.txt$'
sh_expect 1 "find /tmp/mft -name '*.txt' | sort" '^/tmp/mft/a\.txt$' '^/tmp/mft/b\.txt$' '^/tmp/mft/sub/c\.txt$'
sh_expect 1 "find /tmp/mft -name 'b.txt'" '^/tmp/mft/b\.txt$'
sh_expect 1 "find /tmp/mft/a.txt" '^/tmp/mft/a\.txt$'
sh_expect 1 "find /tmp/mnosuch" '^find: /tmp/mnosuch: not found$' '^sh: find: exited with status 1$'
sh_expect 1 "find -name" '^usage: find \[path\.\.\.\] \[-name PATTERN\] \[-type f|d\] \[-maxdepth N\]$' '^sh: find: exited with status 2$'
sh_expect 1 "rm -r /tmp/mft"

sh_block "ps" "each" '^  PID  PPID  PGID STATE CPU NAME$' '^ +[0-9]+ +[0-9]+ +[0-9]+ B +[0-9-]+ +sh\.elf$' '^ +[0-9]+ +[0-9]+ +[0-9]+ R +[0-9-]+ +ps\.elf$'
sh_block "ps" "none" 'name \?$'

sh_expect 1 "wr /tmp/mb64 hi"
sh_expect 1 "base64 /tmp/mb64" '^aGkK$'
sh_expect 1 "cat /tmp/mb64 | base64" '^aGkK$'
sh_expect 1 "base64 -w 0 /tmp/mb64 | wc" '^0 1 4$'
sh_expect 1 "base64 /tmp/mb64 > /tmp/mb64e"
sh_expect 1 "base64 -d /tmp/mb64e > /tmp/mb64d"
sh_expect 1 "cmp /tmp/mb64 /tmp/mb64d"
sh_expect 1 "cat /tmp/mb64e | base64 -d" '^hi$'
sh_expect 1 "wr /tmp/mbad invalid"
sh_expect 1 "base64 -d /tmp/mbad" '^base64: invalid input$' '^sh: base64: exited with status 1$'
sh_expect 1 "base64 /tmp/mnosuch" '^base64: /tmp/mnosuch: not found$' '^sh: base64: exited with status 1$'
sh_expect 1 "base64 efi" '^base64: efi: is a directory$' '^sh: base64: exited with status 1$'
sh_expect 1 "base64 -w" '^usage: base64 \[-d\] \[-w N\] \[file\]$' '^sh: base64: exited with status 2$'
sh_expect 1 "rm /tmp/mb64 /tmp/mb64e /tmp/mb64d /tmp/mbad"

sh_expect 1 "mkdir mtsrc"
sh_expect 1 "wr mtsrc/a.txt alpha"
sh_expect 1 "mkdir mtsrc/sub"
sh_expect 1 "wr mtsrc/sub/b.txt beta"
sh_expect 1 "tar -cf mt.tar mtsrc"
sh_expect 1 "tar -tf mt.tar" '^mtsrc/$' '^mtsrc/a\.txt$' '^mtsrc/sub/$' '^mtsrc/sub/b\.txt$'
sh_expect 1 "mkdir mtx"
sh_expect 1 "tar -xf ../mt.tar"
sh_expect 1 "cat mtsrc/a.txt" '^alpha$'
sh_expect 1 "cat mtsrc/sub/b.txt" '^beta$'
sh_expect 1 "cmp ../mtsrc/a.txt mtsrc/a.txt"
sh_expect 1 "cmp ../mtsrc/sub/b.txt mtsrc/sub/b.txt"
sh_expect 1 "rm -r mtx"
sh_expect 1 "wr mnot.tar hello"
sh_expect 1 "tar -tf mnot.tar" '^tar: mnot\.tar: truncated archive$' '^sh: tar: exited with status 1$'
sh_expect 1 "tar -tf mtnosuch" '^tar: mtnosuch: cannot open$' '^sh: tar: exited with status 1$'
sh_expect 1 "tar -cf mbad.tar mtnosuch" '^tar: mtnosuch: not found$' '^sh: tar: exited with status 1$'
sh_expect 1 "tar -cf mroot.tar /" '^tar: /: cannot archive root$' '^sh: tar: exited with status 1$'
sh_expect 1 "base64 -d /tmp/mabs.b64 > /tmp/mabs.tar"
sh_expect 1 "tar -xf /tmp/mabs.tar" '^tar: /tmp/mabs\.tar: absolute path in archive$' '^sh: tar: exited with status 1$'
sh_expect 1 "base64 -d /tmp/mevil.b64 > /tmp/mevil.tar"
sh_expect 1 "tar -xf /tmp/mevil.tar" '^tar: /tmp/mevil\.tar: path escapes archive$' '^sh: tar: exited with status 1$'
sh_expect 1 "rm -r mtsrc"
sh_expect 1 "rm mt.tar mnot.tar mbad.tar mroot.tar mabs.b64 mabs.tar mevil.b64 mevil.tar"

sh_expect 1 "wr /tmp/mu.txt a"
sh_expect 1 "wr -a /tmp/mu.txt a"
sh_expect 1 "wr -a /tmp/mu.txt b"
sh_expect 1 "wr -a /tmp/mu.txt a"
sh_expect 1 "uniq /tmp/mu.txt" '^a$' '^b$' '^a$'
sh_expect 1 "cat /tmp/mu.txt | uniq" '^a$' '^b$' '^a$'
sh_expect 1 "uniq < /tmp/mu.txt" '^a$' '^b$' '^a$'
sh_expect 1 "uniq /tmp/mnosuch" '^uniq: /tmp/mnosuch: not found$' '^sh: uniq: exited with status 1$'
sh_expect 1 "uniq efi" '^uniq: efi: is a directory$' '^sh: uniq: exited with status 1$'
sh_expect 1 "uniq a b" '^usage: uniq \[file\]$' '^sh: uniq: exited with status 2$'
sh_expect 1 "rm /tmp/mu.txt"

# --- Wave 3 metadata/disk usage/atomic writes (measured tools session).
sh_expect 1 "date -s 1709210096" '^time: set 1709210096$'
sh_expect 1 "wr modmeta.txt abc"
sh_expect 1 "stat modmeta.txt" '^path: modmeta\.txt$' '^kind: file$' '^size: 4$' '^mtime: 2024-02-29 12:34:56 \(1709210096\)$'
sh_expect 1 "ls -l modmeta.txt" '^-rw-r--r-- +4 2024-02-29 12:34 MODMETA\.TXT$'
sh_expect 1 "date -s 1709210110" '^time: set 1709210110$'
sh_expect 1 "touch modmeta.txt"
sh_expect 2 "stat modmeta.txt" '^path: modmeta\.txt$' '^kind: file$' '^size: 4$' '^mtime: 2024-02-29 12:35:10 \(1709210110\)$'
sh_expect 1 "cat modmeta.txt" '^abc$'
sh_expect 1 "rm modmeta.txt"
sh_expect 1 "stat /tmp" '^path: /tmp$' '^kind: dir$' '^size: 0$' '^mtime: 1970-01-01 00:00:00 \(0\)$'
sh_expect 1 "stat /dev/null" '^path: /dev/null$' '^kind: file$' '^size: 0$' '^mtime: 1970-01-01 00:00:00 \(0\)$'
sh_expect 1 "stat nosuch" '^stat: nosuch: not found$' '^sh: stat: exited with status 1$'
sh_expect 1 "stat" '^usage: stat <path>$' '^sh: stat: exited with status 2$'
sh_expect 1 "wr /tmp/meta abc"
sh_expect 1 "stat /tmp/meta" '^path: /tmp/meta$' '^kind: file$' '^size: 4$' '^mtime: [0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2} \([0-9]+\)$'
sh_expect 1 "ls -l /tmp/meta" '^-rw-r--r-- +4 [0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2} meta$'
sh_expect 1 "ls -l /tmp" '^-rw-r--r-- +4 [0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2} meta$'
sh_expect 1 "touch /tmp/meta"
sh_expect 1 "cat /tmp/meta" '^abc$'
sh_expect 1 "rm /tmp/meta"
sh_expect 1 "ls -l /tmp/du" '^-rw-r--r-- +2 [0-9-]{10} [0-9:]{5} a\.txt$' '^-rw-r--r-- +2 [0-9-]{10} [0-9:]{5} b\.txt$' '^drwxr-xr-x +0 [0-9-]{10} [0-9:]{5} sub$'
sh_expect 1 "du /tmp/du" '^6 /tmp/du$'
sh_expect 1 "du /tmp/du/a.txt" '^2 /tmp/du/a\.txt$'
sh_expect 1 "du /tmp/mnosuch" '^du: /tmp/mnosuch: not found$' '^sh: du: exited with status 1$'
sh_expect 1 "du a b" '^usage: du \[path\]$' '^sh: du: exited with status 2$'
sh_expect 1 "du dudir" '^4 dudir$'
sh_expect 1 "df" '^Filesystem +Total +Used +Free$' '^/ +[0-9]+ +[0-9]+ +[0-9]+$'
sh_expect 2 "df" '^Filesystem +Total +Used +Free$' '^/ +[0-9]+ +[0-9]+ +[0-9]+$'
sh_expect 3 "df" '^Filesystem +Total +Used +Free$' '^/ +[0-9]+ +[0-9]+ +[0-9]+$'
if ! awk "$SHS"' ins && /^\$ df$/{d++; want=1; next}
    ins && want && /^\/[ ]+[0-9]+[ ]+[0-9]+[ ]+[0-9]+$/ {
        if (NF != 4) bad = 1
        tot = $2 + 0; used = $3 + 0; free = $4 + 0
        if (tot <= 0 || used + free != tot) bad = 1
        if (d == 1) f1 = free
        else if (d == 2) f2 = free
        else if (d == 3) f3 = free
        want = 0
        next
    }
    END { exit (!bad && d >= 3 && f1 > f2 && f3 == f1) ? 0 : 1 }' "$LOG"; then
    echo "test: FAIL - sh: df rows did not add up or free space did not fall on write and return on unlink"
    status=1
fi
sh_expect 1 "cp demo.txt atomic.txt"
sh_expect 1 "cmp demo.txt atomic.txt"
sh_expect 1 "ls atomic.txt.tmp" '^ls: atomic\.txt\.tmp: not found$' '^sh: ls: exited with status 1$'
sh_expect 1 "rm atomic.txt"
sh_expect 1 "wr /tmp/keep.bin old"
sh_expect 1 "cp big.bin /tmp/keep.bin" '^cp: /tmp/keep\.bin: write error$' '^sh: cp: exited with status 1$'
sh_expect 1 "cat /tmp/keep.bin" '^old$'
sh_expect 1 "ls /tmp/keep.bin.tmp" '^ls: /tmp/keep\.bin\.tmp: not found$' '^sh: ls: exited with status 1$'
sh_expect 1 "rm /tmp/keep.bin"
sh_expect 1 "mv mvsrc.txt mvdst.txt" '^mv: copy\+unlink ok$'
sh_expect 1 "cat mvdst.txt" '^new$'
sh_expect 1 "ls mvsrc.txt" '^ls: mvsrc\.txt: not found$' '^sh: ls: exited with status 1$'
sh_expect 1 "tar -xf ../mta.tar"
sh_expect 1 "cat mta/a.txt" '^new$'
sh_expect 1 "ls mta/a.txt.tmp" '^ls: mta/a\.txt\.tmp: not found$' '^sh: ls: exited with status 1$'
sh_expect 1 "tar -cf halftar.tar half.txt"
sh_expect 1 "tar -xf /halftar.tar" '^tar: half\.txt: write error$' '^sh: tar: exited with status 1$'
sh_expect 1 "cat /tmp/half.txt" '^old$'
sh_expect 1 "ls /tmp/half.txt.tmp" '^ls: /tmp/half\.txt\.tmp: not found$' '^sh: ls: exited with status 1$'

# --- Wave 5b shell automation + text tools (warm-up + measured fs sessions).
if [ "$(grep -c '^sh5b: ok$' "$LOG")" -ne 2 ] || [ "$(grep -c '^tools5b: ok$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: Wave 5b scripts did not finish in warm-up and measured sessions"
    status=1
fi
if ! awk '
    BEGIN {
        n = split("redir-pipe-0 redir-spaced-0 redir-file-0 redir-order-0 redir-stderr-0 redir-1to2-0 redir-bad-1 redir-missing-1 redir-bad2-1 redir-out sub-hello sub-nest-deep sub-pipe-1 sub-var-world sub-redir-data sub-fn-fn-arg sub-cd-/tmp sub-st-1-1 sub-st-0-0 sub-pair-0-1 sub-long-1 sub-nul-1 case-apple case-class case-quoted case-default case-paren case-var-inner case-nomatch-0 case-nosemi case-loop-a case-loop-b wait-fail-1 wait-job-0 wait-pid-0 wait-all-0 wait-unknown-127 eval-basic eval-var-7 eval-persist-7 eval-if eval-status-1 eval-empty-0 eval-loop-1 eval-loop-2 eval-long-1 src-line src-status-4 src-var-sourced src-fn-hi src-fn-status-0 dot-ok dot-status-6 src-missing-1 src-exit-status-9 src-rec-1", req, " ")
    }
    { c[$0]++ }
    END {
        bad = 0
        for (i = 1; i <= n; i++) if (c[req[i]] < 2) { print "missing Wave 5b marker: " req[i]; bad = 1 }
        exit bad ? 1 : 0
    }' "$LOG"; then
    echo "test: FAIL - sh: Wave 5b shell automation markers missing from warm-up/measured"
    status=1
fi
if [ "$(grep -F -x -c -- 'sub-single-$(echo no)' "$LOG" || true)" -ne 2 ] \
    || [ "$(grep -F -x -c -- 'sub-quote-a b' "$LOG" || true)" -ne 2 ] \
    || [ "$(grep -c '^sh: command substitution too long$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: command substitution: NUL byte$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: command substitution: too deeply nested$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: syntax error: bad file descriptor$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: syntax error: missing redirection target$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: eval: command too long$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: source: too deeply nested$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: source: /tmp/s5b_nosuch\.sh: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: sh: exited with status 9$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: Wave 5b error markers (subst/case/redir/eval/source) missing"
    status=1
fi
if [ "$(grep -c '^source-after-exit$' "$LOG")" -ne 0 ]; then
    echo "test: FAIL - sh: source file continued after exit"
    status=1
fi

# --- Wave 6 shell environment (warm-up + measured fs sessions).
if [ "$(grep -c '^sh6: ok$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: Wave 6 env script did not finish in warm-up and measured sessions"
    status=1
fi
if ! awk '
    BEGIN {
        n = split("env-child-fromparent env-missing-[] env-reexport-later env-second-second env-unset-[] env-unset-missing-0 env-plain-keep env-bare-[] env-usage-2 env-badname-1 unset-badname-1 path-direct-0 path-child-ok path-fallback-ok path-unset-ok cd-home-0 cd-bad-1 cd-nohome-/0 pos-a-one-two-2 pos-b-sh cmd-a-x-y cmd-b-myname cmd-c-0 cmd-usage-2 src-sarg1-2 src-after--0 src-dotarg-1 dot-after--0 shift-in-a-b-4 shift-one-b-c-3 shift-two-d--1 shift-none-args-0 shift-empty-1 shift-none- shift-zero-1 shift-bad-1", req, " ")
    }
    { c[$0]++ }
    END {
        bad = 0
        for (i = 1; i <= n; i++) if (c[req[i]] < 2) { print "missing Wave 6 marker: " req[i]; bad = 1 }
        exit bad ? 1 : 0
    }' "$LOG"; then
    echo "test: FAIL - sh: Wave 6 env/positional markers missing from warm-up/measured"
    status=1
fi
if [ "$(grep -c '^sh: cd: /nonexistent-home: not found$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: cd HOME error marker missing in warm-up/measured"
    status=1
fi
if [ "$(grep -c '^sh6b: ok$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: Wave 6b script did not finish in warm-up and measured sessions"
    status=1
fi
if ! awk '
    BEGIN {
        n = split("read-ok-0 read-eof-0 read-usage-2 read-badname-1 type-missing-1 type-usage-2 local-in-[inner] local-after-[outer] local-new-[created] local-new-after-[] local-nofn-1 local-two-[1][2] empty-at-[] empty-star-[] neg-true-1 neg-false-0 neg-and-ran neg-notfound-0 neg-if neg-while-done sub-var-[parent] sub-cwd-/ sub-st-0 sub-case-in sub-case-st-0 brace-var-[group] brace-cwd-/tmp brace-one brace-two brace-st-0", req, " ")
    }
    { c[$0]++ }
    END {
        bad = 0
        for (i = 1; i <= n; i++) if (c[req[i]] < 2) { print "missing Wave 6b marker: " req[i]; bad = 1 }
        exit bad ? 1 : 0
    }' "$LOG"; then
    echo "test: FAIL - sh: Wave 6b language markers missing from warm-up/measured"
    status=1
fi
if [ "$(grep -F -x -c -- 'read-a-[one]-b-[ two  three ]' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'sub-nested-[]' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'neg-semi-1' "$LOG" || true)" -lt 2 ]; then
    echo "test: FAIL - sh: Wave 6b space-containing markers missing"
    status=1
fi
if [ "$(grep -F -x -c -- 'ff FF' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'hd-negb-after-0' "$LOG" || true)" -lt 2 ]; then
    echo "test: FAIL - sh: Wave 6d space-containing markers missing"
    status=1
fi
if [ "$(grep -c '^sh: local: not in a function$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: type: nosuchcmd6: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: subshell stopped, killed$' "$LOG")" -ne 0 ]; then
    echo "test: FAIL - sh: Wave 6b error markers missing or unexpected"
    status=1
fi
if [ "$(grep -c '^tools6: ok$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: tools batch 1 script did not finish in warm-up and measured sessions"
    status=1
fi
if ! awk '
    BEGIN {
        n = split("env-mod-changed env-after-[parent-value] env-cmdnotfound-127 env-onlyassign-0 env-badcmd-127 ext-7 DEADBEEF printf-ext-badnum-1 seq-down-ok seq-usage-2 seq-badnum-1 seq-toomany-1 c.txt c.txt c.txt /a/b /a/b . / nohup-ok-0 timeout-fast-0 timeout-badsec-2 nl-missing-1 expr-divzero-1 expr-usage-2 md5-missing-1 md5-usage-2 dd-usage-2 basalt basalt x86_64 mktemp-dir-made-0 mktemp-dir-rm-0 mktemp-cleanup-0", req, " ")
    }
    { c[$0]++ }
    END {
        bad = 0
        for (i = 1; i <= n; i++) if (c[req[i]] < 2) { print "missing tools6 marker: " req[i]; bad = 1 }
        exit bad ? 1 : 0
    }' "$LOG"; then
    echo "test: FAIL - sh: tools batch 1 markers missing from warm-up/measured"
    status=1
fi
if [ "$(grep -c '^0bee89b07a248e27c83fc3d5951213c1  /tmp/t6m.txt$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^edeaaff3f1774ad2888673770c6d64097e391bc362d7d6fb34982ddf0efd18cb  /tmp/t6m.txt$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^0bee89b07a248e27c83fc3d5951213c1  -$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^edeaaff3f1774ad2888673770c6d64097e391bc362d7d6fb34982ddf0efd18cb  -$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^os 0.1.0 (x86_64, hobby kernel)$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^real [0-9]*ms$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c 'bytes in, [0-9]* bytes out$' "$LOG")" -lt 6 ]; then
    echo "test: FAIL - sh: tools batch 1 checksum/uname/time markers missing"
    status=1
fi
if [ "$(grep -c "^     1$(printf '\t')alpha$" "$LOG")" -lt 2 ] \
    || [ "$(grep -c "^     2$(printf '\t')beta$" "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: tools batch 1 nl markers missing"
    status=1
fi
if [ "$(grep -c '^timeout-killed-124$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^timeout-ok-0$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^up [0-9]*\.[0-9][0-9] s$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: tools batch 1 timeout markers missing"
    status=1
fi
if [ "$(grep -c '^3$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^20$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^basename-usage-2$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: tools batch 1 seq/printf markers missing"
    status=1
fi
if [ "$(grep -c '^sh: time: exited with status 127$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^time: command not found$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: tools batch 1 time error markers missing"
    status=1
fi
if [ "$(grep -c '^sh: env: exited with status 127$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: tools batch 1 env error marker missing"
    status=1
fi
if [ "$(grep -c 'bytes in, [0-9]* bytes out$' "$LOG")" -lt 6 ]; then
    echo "test: FAIL - sh: dd did not report byte counts"
    status=1
fi
if [ "$(grep -c '^env: cannot set variable$' "$LOG")" -ne 0 ] \
    || [ "$(grep -c '^env: bad NAME=value$' "$LOG")" -ne 0 ] \
    || [ "$(grep -c '^dd: bad number$' "$LOG")" -ne 0 ] \
    || [ "$(grep -c '^seq: invalid number$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: tools batch 1 usage-error markers wrong"
    status=1
fi

if [ "$(grep -c '^tools7: ok$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: tools batch 2 script did not finish in warm-up and measured sessions"
    status=1
fi
if ! awk '
    BEGIN {
        n = split("which-found-0 which-missing-1 which-usage-2 which-fallback-0 /ls.elf /sh.elf rev-missing-1 cba 語本日 ba dc fold-bad-2 fold-missing-1 abc def g 日本 語 paste-missing-1 a,1 b,2 ,3 a,b 1,2,3 1,2:3 x,a y,b a:1 b:2 :3 comm-usage-2 comm-missing-1 both1 both2 only1 only2 ::both1 :only2 split-bad-2 split-missing-1 efgh join-usage-2 join-missing-1 k1:p:q:r column-missing-1 column-rows-1 zz9", req, " ")
    }
    { c[$0]++ }
    END {
        bad = 0
        for (i = 1; i <= n; i++) if (c[req[i]] < 2) { print "missing tools7 marker: " req[i]; bad = 1 }
        exit bad ? 1 : 0
    }' "$LOG"; then
    echo "test: FAIL - sh: tools batch 2 markers missing from warm-up/measured"
    status=1
fi
if [ "$(grep -F -x -c -- 'k1 a x' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'k2 b y' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'a    bb  c' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'ddd  e   ffff' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- '日本  x' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'ab    y' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'hello world' "$LOG" || true)" -lt 4 ] \
    || [ "$(grep -F -x -c -- '2 /tmp/t7paa' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- '2 /tmp/t7pab' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- '1 /tmp/t7pac' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- '4 /tmp/t7qaa' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- '4 /tmp/t7qab' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- '1 /tmp/t7qac' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- '2 /tmp/xaa' "$LOG" || true)" -lt 2 ]; then
    echo "test: FAIL - sh: tools batch 2 space-containing markers missing"
    status=1
fi
if [ "$(grep -c '^zz9$' "$LOG")" -lt 6 ]; then
    echo "test: FAIL - sh: yes did not produce three default lines per session"
    status=1
fi
if [ "$(grep -c '^which: nosuchcmd7: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^usage: which NAME\.\.\.$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: which: exited with status 2$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^rev: /tmp/t7_nosuch: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^fold: /tmp/t7_nosuch: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^usage: fold \[-w N\] \[file\.\.\.\]$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: fold: exited with status 2$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^paste: /tmp/t7_nosuch: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^comm: /tmp/t7_nosuch: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^usage: comm \[-123\] file1 file2$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: comm: exited with status 2$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^split: /tmp/t7_nosuch: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^usage: split \[-l N\] \[-b N\] \[file \[prefix\]\]$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: split: exited with status 2$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^join: /tmp/t7_nosuch: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^usage: join \[-t CHAR\] \[-1 N\] \[-2 N\] file1 file2$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: join: exited with status 2$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^column: /tmp/t7_nosuch: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^column: too many rows$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: tools batch 2 error markers missing"
    status=1
fi

if [ "$(grep -c '^awk: ok$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: awk script did not finish in warm-up and measured sessions"
    status=1
fi
if ! awk '
    BEGIN {
        n = split("two beta 3:1 2:2 a-c d-f begin-mark one alpha end-2 match-one high:20 small big for-1 for-2 for-3 while-1 while-2 while-3 x=3 y=1 one:two alpha:beta 14-3-1-16 1-1-1 one=1 alpha=2 line-alpha awk-exit-3 2-1-0 日本語テスト こんにちは xtwo xbeta", req, " ")
    }
    { c[$0]++ }
    END {
        bad = 0
        for (i = 1; i <= n; i++) if (c[req[i]] < 2) { print "missing awk marker: " req[i]; bad = 1 }
        exit bad ? 1 : 0
    }' "$LOG"; then
    echo "test: FAIL - sh: awk markers missing from warm-up/measured"
    status=1
fi
if [ "$(grep -F -x -c -- 'alpha beta' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'one two three' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'one Z three' "$LOG" || true)" -lt 2 ] \
    || [ "$(grep -F -x -c -- 'alpha Z' "$LOG" || true)" -lt 2 ]; then
    echo "test: FAIL - sh: awk line-output markers missing"
    status=1
fi
if [ "$(grep -c '^awk-syntax-2$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^awk-divzero-1$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^awk-missing-1$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^awk-usage-2$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^awk-arrfull-1$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^awk-long-1$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^awk: missing }$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^awk: division by zero$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^awk: /tmp/tawk_nosuch: not found$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^usage: awk \[-F sep\] .program. \[file\.\.\.\]$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^awk: too many array entries$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^awk: line too long$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: awk error markers missing"
    status=1
fi
if [ "$(grep -c '^sh6d: ok$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: Wave 6d script did not finish in warm-up and measured sessions"
    status=1
fi
if ! awk '
    BEGIN {
        n = split("hd-h1 hd-h2 hd-read-[hd-read-value] hd-quoted-$notvar pf-val-42 pf-a-c pf-% hist-line-a hist-line-b hd-hist-prefix-0 hd-neg-plain", req, " ")
    }
    { c[$0]++ }
    END {
        bad = 0
        for (i = 1; i <= n; i++) if (c[req[i]] < 2) { print "missing Wave 6d marker: " req[i]; bad = 1 }
        exit bad ? 1 : 0
    }' "$LOG"; then
    echo "test: FAIL - sh: Wave 6d heredoc/glob/printf markers missing from warm-up/measured"
    status=1
fi
if [ "$(grep -c '^a1.txt b2.txt$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^a1.txt b2.txt c3.txt$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^q\[.txt$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: printf: invalid number$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: Wave 6d glob-class/printf error markers missing"
    status=1
fi
if [ "$(grep -c '^sh: kill: %99: no such job$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^usage: kill \[-SIG\] <pid>$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: kill: exited with status 2$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: Wave 6d kill error markers missing"
    status=1
fi
if [ "$(grep -c '^sh6c: ok$' "$LOG")" -ne 2 ]; then
    echo "test: FAIL - sh: Wave 6c script did not finish in warm-up and measured sessions"
    status=1
fi
if ! awk '
    BEGIN {
        n = split("trap-usr1-ran trap-alrm-ran e-status-1 u-status-1 e-or-ok e-if-ok e-neg-ok e-while-ok u-defined-ok u-pos-[]", req, " ")
    }
    { c[$0]++ }
    END {
        bad = 0
        for (i = 1; i <= n; i++) if (c[req[i]] < 2) { print "missing Wave 6c marker: " req[i]; bad = 1 }
        exit bad ? 1 : 0
    }' "$LOG"; then
    echo "test: FAIL - sh: Wave 6c trap/set markers missing from warm-up/measured"
    status=1
fi
if [ "$(grep -c '^trap-usr1-ran$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^trap-exit-ran$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^+ echo set-x-line$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: trap: NOSUCHSIG: bad signal$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^e=off, u=off, x=off$' "$LOG")" -lt 4 ] \
    || [ "$(grep -c '^e=on, u=on, x=off$' "$LOG")" -lt 2 ] \
    || [ "$(grep -c '^sh: unset variable$' "$LOG")" -lt 2 ]; then
    echo "test: FAIL - sh: Wave 6c trap/set error markers missing"
    status=1
fi
if ! awk '/^\[[0-9]+\] done \(status [01]\)$/ { n++ } END { exit n >= 10 ? 0 : 1 }' "$LOG"; then
    echo "test: FAIL - sh: wait did not report completed background jobs in warm-up/measured"
    status=1
fi
if [ "$(grep -c '^interactive-case$' "$LOG")" -ne 1 ] \
    || [ "$(grep -c '^interactive-source$' "$LOG")" -ne 1 ] \
    || [ "$(grep -c '^interactive-eval$' "$LOG")" -ne 1 ]; then
    echo "test: FAIL - sh: interactive case/source/eval markers missing or repeated"
    status=1
fi
sh_expect 1 "cut -d : -f 2 /tmp/t5b.txt" '^beta$' '^two$' '^noseparator$'
sh_expect 1 "cut -d: -f 1,3 /tmp/t5b.txt" '^alpha:gamma$' '^one$' '^noseparator$'
sh_expect 1 "cut -d : -f 2- /tmp/t5b.txt" '^beta:gamma$' '^two$' '^noseparator$'
sh_expect 1 "cut -c 1-5 /tmp/t5b.txt" '^alpha$' '^one:t$' '^nosep$'
sh_expect 1 "cut -c 2-4 /tmp/t5b.jp" '^本語a$'
sh_expect 1 "wc < /tmp/t5b.cut" '^0 1 2$'
sh_expect 1 "cut /tmp/t5b.txt" '^usage: cut' '^sh: cut: exited with status 2$'
sh_expect 1 "cut -d :: -f 1 /tmp/t5b.txt" '^cut: delimiter must be a single character$' '^sh: cut: exited with status 2$'
sh_expect 1 "cut -d : -f nope /tmp/t5b.txt" '^cut: bad list$' '^sh: cut: exited with status 2$'
sh_expect 1 "cut -d : -f 1 /tmp/t5b_nosuch" '^cut: /tmp/t5b_nosuch: not found$' '^sh: cut: exited with status 1$'
sh_expect 1 "tr a-z A-Z < /tmp/t5b.tr" '^HELLO WORLD$'
sh_expect 1 "tr -d ' ' < /tmp/t5b.tr" '^helloworld$'
sh_expect 1 "tr -s l < /tmp/t5b.tr" '^helo world$'
sh_expect 1 "tr -s 'a-c' 'x-z' < /tmp/t5b.tr2" '^xyz$'
sh_expect 1 "tr -ds '0-9' a < /tmp/t5b.tr3" '^abc$'
sh_expect 1 "tr -d '[:digit:]' < /tmp/t5b.tr4" '^abc$'
sh_expect 1 "tr" '^usage: tr \[-d\] \[-s\] SET1 \[SET2\]$' '^sh: tr: exited with status 2$'
sh_expect 1 "tr a" '^usage: tr' '^sh: tr: exited with status 2$'
sh_expect 1 "tr 'z-a' b < /tmp/t5b.tr" '^tr: bad range$' '^sh: tr: exited with status 2$'
sh_expect 1 "tr -d '[:bogus:]' < /tmp/t5b.tr" '^tr: bad character class$' '^sh: tr: exited with status 2$'
sh_expect 1 "echo /tmp/t5b.x1 | xargs cat" '^foo$'
sh_expect 1 "echo /tmp/t5b.x1 /tmp/t5b.x2 | xargs wc -l" '^1 /tmp/t5b\.x1$' '^1 /tmp/t5b\.x2$' '^2 total$'
sh_expect 1 "echo /tmp/t5b.x1 /tmp/t5b.x2 | xargs -n 1 wc -l" '^1 /tmp/t5b\.x1$' '^1 /tmp/t5b\.x2$'
sh_expect 1 "cat /tmp/t5b.list | xargs -I{} wc -l {}" '^1 /tmp/t5b\.x1$' '^1 /tmp/t5b\.x2$'
sh_expect 1 "echo \"'/tmp/t5b sp'\" | xargs cat" '^spaced-ok$'
sh_expect 1 "xargs -0 cat < /tmp/t5b.z" '^foo$' '^bar$'
sh_expect 1 "echo /tmp/t5b.x1 | xargs grep zzz" '^sh: xargs: exited with status 1$'
sh_expect 1 "echo xargs-fail-\$?" '^xargs-fail-1$'
sh_expect 1 "echo hi | xargs" '^usage: xargs \[-0\] \[-n N\] \[-I STR\] COMMAND \[ARGS\.\.\.\]$' '^sh: xargs: exited with status 2$'
sh_expect 1 "echo a | xargs nosuch" '^xargs: nosuch: not found$' '^sh: xargs: exited with status 127$'
sh_expect 1 "echo \"'a\" | xargs cat" '^xargs: unmatched quote$' '^sh: xargs: exited with status 1$'
sh_expect 1 "sed -n '2p' /tmp/t5b.sed" '^two$'
sh_expect 1 "sed -n '\$p' /tmp/t5b.sed" '^four$'
sh_expect 1 "sed '/three/d' /tmp/t5b.sed" '^one$' '^two$' '^four$'
sh_expect 1 "sed -n '/o/p' /tmp/t5b.sed" '^one$' '^two$' '^four$'
sh_expect 1 "sed 's/o/0/' /tmp/t5b.sed" '^0ne$' '^tw0$' '^three$' '^f0ur$'
sh_expect 1 "sed 's/e/E/g' /tmp/t5b.sed" '^onE$' '^two$' '^thrEE$' '^four$'
sh_expect 1 "sed 's/two/[&]/' /tmp/t5b.sed" '^one$' '^\[two\]$' '^three$' '^four$'
sh_expect 1 "sed -n -e '1p' -e '3p' /tmp/t5b.sed" '^one$' '^three$'
sh_expect 1 "sed '2q' /tmp/t5b.sed" '^one$' '^two$'
sh_expect 1 "sed -E 's/([a-z]+)([0-9]+)([a-z]+)/\\3-\\2-\\1/' /tmp/t5b.sed2" '^def-9-abc$'
sh_expect 1 "sed 's/\\([a-z]*\\):\\([a-z]*\\)/\\2=\\1/' /tmp/t5b.sed3" '^right=left$'
sh_expect 1 "sed -n '\$p' /tmp/t5b.sed /tmp/t5b.sed2" '^abc9def$'
sh_expect 1 "sed -i 's/one/ONE/' /tmp/t5b.inplace"
sh_expect 1 "cat /tmp/t5b.inplace" '^ONE$' '^two$' '^three$' '^four$'
sh_expect 1 "sed 's/a/b/' /tmp/t5b_nosuch" '^sed: /tmp/t5b_nosuch: not found$' '^sh: sed: exited with status 1$'
sh_expect 1 "sed x /tmp/t5b.sed" '^sed: script: unknown command$' '^sh: sed: exited with status 2$'
sh_expect 1 "sed 's/[/x/' /tmp/t5b.sed" '^sed: script: unmatched \[$' '^sh: sed: exited with status 2$'
sh_expect 1 "sort -u /tmp/t5b.sort" '^a$' '^b$' '^c$'
sh_expect 1 "sort -r /tmp/t5b.sort" '^c$' '^b$' '^a$' '^a$'
sh_expect 1 "sort -n /tmp/t5b.num" '^-1$' '^abc$' '^2$' '^10$'
sh_expect 1 "sort -nr /tmp/t5b.num" '^10$' '^2$' '^abc$' '^-1$'
sh_expect 1 "wc -l /tmp/t5b.txt" '^3 /tmp/t5b\.txt$'
sh_expect 1 "wc -c /tmp/t5b.txt" '^37 /tmp/t5b\.txt$'
sh_expect 1 "wc -m /tmp/t5b.jp" '^7 /tmp/t5b\.jp$'
sh_expect 1 "wc -lm /tmp/t5b.jp" '^1 7 /tmp/t5b\.jp$'
sh_expect 1 "echo hello | wc -m" '^6$'
sh_expect 1 "find /tmp/t5b.find -type f | sort" '^/tmp/t5b\.find/a\.txt$' '^/tmp/t5b\.find/sub/b\.txt$'
sh_expect 1 "find /tmp/t5b.find -type d | sort" '^/tmp/t5b\.find$' '^/tmp/t5b\.find/sub$'
sh_expect 1 "find /tmp/t5b.find -maxdepth 1 | sort" '^/tmp/t5b\.find$' '^/tmp/t5b\.find/a\.txt$' '^/tmp/t5b\.find/sub$'
sh_expect 1 "find /tmp/t5b.find -maxdepth 1 -type d | sort" '^/tmp/t5b\.find$' '^/tmp/t5b\.find/sub$'
sh_expect 1 "head -c 5 demo.txt | wc" '^0 1 5$'
sh_expect 1 "tail -c 6 demo.txt | wc" '^1 1 6$'
sh_expect 1 "head -c 2 tests/nonl.txt | wc" '^0 1 2$'
sh_expect 1 "tail -c 4 tests/nonl.txt | wc" '^0 1 4$'
sh_expect 1 "tail -c 100000 big.bin" '^tail: too large -c$' '^sh: tail: exited with status 1$'
sh_expect 1 "head -c" '^usage: head \[-n N\] \[-c N\] \[file\]$' '^sh: head: exited with status 2$'
sh_expect 1 "grep -E '^[A-Z][a-z]+ [0-9]+\$' /tmp/t5b.g" '^Banana 45$'
sh_expect 1 "grep -n apple /tmp/t5b.g" '^1:apple 123$'
sh_expect 1 "grep -i -n apple /tmp/t5b.g" '^1:apple 123$' '^5:APPLE$'
sh_expect 1 "grep -c -i e /tmp/t5b.g" '^3$'
sh_expect 1 "grep -v '[0-9]' /tmp/t5b.g" '^cherry$' '^no digits$' '^APPLE$'
sh_expect 1 "echo grep-q-\$?" '^grep-q-0$'
sh_expect 1 "echo grep-q0-\$?" '^grep-q0-1$'
sh_expect 1 "grep '^B.*a' /tmp/t5b.g" '^Banana 45$'
sh_expect 1 "grep 'e.*y\$' /tmp/t5b.g" '^cherry$'
sh_expect 1 "grep '^\\(Banana\\|apple\\)' /tmp/t5b.g" '^apple 123$' '^Banana 45$'
sh_expect 1 "grep -n apple /tmp/t5b.g /tmp/t5b.g2" '^/tmp/t5b\.g:1:apple 123$' '^/tmp/t5b\.g2:1:apple 456$'
sh_expect 1 "grep -F 'no digits' /tmp/t5b.g" '^no digits$'
sh_expect 1 "grep -F 'a.*e' /tmp/t5b.g" '^sh: grep: exited with status 1$'
sh_expect 1 "echo grep-fixed-\$?" '^grep-fixed-1$'
sh_expect 1 "echo abc | grep -E 'b+'" '^abc$'
sh_expect 1 "grep apple /tmp/t5b_nosuch" '^grep: /tmp/t5b_nosuch: not found$' '^sh: grep: exited with status 2$'
sh_expect 1 "grep '[' /tmp/t5b.g" '^grep: regex: unmatched \[$' '^sh: grep: exited with status 2$'

fi
if [ "$SHARD" = fs ]; then
# --- Host-side verification of build/os.img after QEMU exited (mtools from
# the devShell). Everything the guest wrote must be visible to an independent
# FAT implementation, and both FAT copies must agree.
IMG=$D/os.img
HOSTDIR=$D/hostchk
mkdir -p "$HOSTDIR"

printf 'hello disk\nmore\n' > "$HOSTDIR/note.exp"
if ! mtype -i "$IMG" ::NOTE.TXT > "$HOSTDIR/note.got" 2> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/note.exp" "$HOSTDIR/note.got"; then
    echo "test: FAIL - host: mtype ::NOTE.TXT is not 'hello disk' + 'more'"
    status=1
fi

printf 'teardown\n' > "$HOSTDIR/wrnc.exp"
if ! mtype -i "$IMG" ::WRNC.TXT > "$HOSTDIR/wrnc.got" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/wrnc.exp" "$HOSTDIR/wrnc.got"; then
    echo "test: FAIL - host: mtype ::WRNC.TXT is not 'teardown' (teardown flush)"
    status=1
fi

printf 'hello pipe\nmore\n' > "$HOSTDIR/p.exp"
if ! mtype -i "$IMG" ::P.TXT > "$HOSTDIR/p.got" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/p.exp" "$HOSTDIR/p.got"; then
    echo "test: FAIL - host: mtype ::P.TXT is not 'hello pipe' + 'more' (redirection)"
    status=1
fi

printf 'hi\n' > "$HOSTDIR/f.exp"
if ! mtype -i "$IMG" ::D1/F.TXT > "$HOSTDIR/f.got" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/f.exp" "$HOSTDIR/f.got"; then
    echo "test: FAIL - host: mtype ::D1/F.TXT is not 'hi' (relative create after cd)"
    status=1
fi

printf 'hello\nbase\n' > "$HOSTDIR/ed.exp"
if ! mtype -i "$IMG" ::ED.TXT > "$HOSTDIR/ed.got" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/ed.exp" "$HOSTDIR/ed.got"; then
    echo "test: FAIL - host: mtype ::ED.TXT is not the editor's 'hello' + 'base'"
    status=1
fi
printf 'abc\n' > "$HOSTDIR/new.exp"
if ! mtype -i "$IMG" ::NEW.TXT > "$HOSTDIR/new.got" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/new.exp" "$HOSTDIR/new.got"; then
    echo "test: FAIL - host: mtype ::NEW.TXT is not the editor's 'abc'"
    status=1
fi

if ! mtype -i "$IMG" ::CONFIG.TXT > "$HOSTDIR/config.got" 2>> "$HOSTDIR/mtools.err" || ! grep -qx 'CONFIG=ok' "$HOSTDIR/config.got"; then
    echo "test: FAIL - host: ::CONFIG.TXT is not 'CONFIG=ok'"
    status=1
fi
if ! mtype -i "$IMG" ::HOSTIN.TXT > "$HOSTDIR/hostin.got" 2>> "$HOSTDIR/mtools.err" || ! grep -qx 'host to os' "$HOSTDIR/hostin.got"; then
    echo "test: FAIL - host: ::HOSTIN.TXT was not the host-injected 'host to os'"
    status=1
fi
if ! mtype -i "$IMG" ::HOSTOUT.TXT > "$HOSTDIR/hostout.got" 2>> "$HOSTDIR/mtools.err" || ! grep -qx 'from os' "$HOSTDIR/hostout.got"; then
    echo "test: FAIL - host: ::HOSTOUT.TXT was not the OS-written 'from os'"
    status=1
fi
if mdir -b -i "$IMG" :: 2>> "$HOSTDIR/mtools.err" | grep -Eqi '^::/.*\.(TMP|BAK)$'; then
    echo "test: FAIL - host: editor left a TMP/BAK alias behind"
    status=1
fi
echo "host: CONFIG.TXT=CONFIG=ok; HOSTIN.TXT=host to os; HOSTOUT.TXT=from os; editor left no TMP/BAK alias"
mdir -b -i "$IMG" :: > "$HOSTDIR/root.txt" 2>> "$HOSTDIR/mtools.err" || true
for f in NOTE.TXT K2.ELF WRNC.TXT D1 BIG.BIN BIG2.BIN; do
    if ! grep -qiE "^::/$f/?\$" "$HOSTDIR/root.txt"; then
        echo "test: FAIL - host: mdir :: does not list $f"
        status=1
    fi
done
for f in COPY.TXT SUB LEAK.TXT FDT.TMP FDT.STR FDTD EXD W1.BIN HEAPCHK.BIN CASE.TXT CASEDIR RENDIR SAVE.HOLD MODMETA.TXT ATOMIC.TXT MVSRC.TXT MVDST.TXT HALFTAR.TAR DFPROBE.TXT DUDIR RMV RDST; do
    if grep -qiE "^::/$f/?\$" "$HOSTDIR/root.txt"; then
        echo "test: FAIL - host: mdir :: still lists $f"
        status=1
    fi
done

# Long names on the host side: mtools must see the LFN entries the guest
# wrote (and fsck.fat below validates their checksums and orphans).
printf 'kept\n' > "$HOSTDIR/kept.exp"
if ! mtype -i "$IMG" ::kept-long-name.txt > "$HOSTDIR/kept.got" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/kept.exp" "$HOSTDIR/kept.got"; then
    echo "test: FAIL - host: mtype ::kept-long-name.txt is not 'kept'"
    status=1
fi
printf 'y\n' > "$HOSTDIR/inner.exp"
if ! mtype -i "$IMG" ::long-dir-name/inner-file.txt > "$HOSTDIR/inner.got" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/inner.exp" "$HOSTDIR/inner.got"; then
    echo "test: FAIL - host: mtype ::long-dir-name/inner-file.txt is not 'y'"
    status=1
fi
mdir -i "$IMG" :: > "$HOSTDIR/root-long.txt" 2>> "$HOSTDIR/mtools.err" || true
for f in kept-long-name.txt long-dir-name long-file-name.txt; do
    if ! grep -q "$f" "$HOSTDIR/root-long.txt"; then
        echo "test: FAIL - host: mdir :: does not show $f"
        status=1
    fi
done
if grep -q "my-long-note" "$HOSTDIR/root-long.txt"; then
    echo "test: FAIL - host: mdir :: still shows my-long-note.txt"
    status=1
fi

rm -f "$HOSTDIR/k2.elf"
if ! mcopy -n -i "$IMG" ::K2.ELF "$HOSTDIR/k2.elf" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/k2.elf" build/esp/kernel.elf; then
    echo "test: FAIL - host: ::K2.ELF extracted with mcopy differs from build/esp/kernel.elf"
    status=1
fi

# BIG2.BIN is an exact copy of the generated 3 MiB file, and BIG.BIN is that
# file plus the appended "tail\n" (streamed over cluster boundaries, 3x
# the old 1 MiB cap).
rm -f "$HOSTDIR/big2.bin" "$HOSTDIR/big.got" "$HOSTDIR/big.exp"
if ! mcopy -n -i "$IMG" ::BIG2.BIN "$HOSTDIR/big2.bin" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/big2.bin" build/esp/big.bin; then
    echo "test: FAIL - host: ::BIG2.BIN extracted with mcopy differs from the generated build/esp/big.bin"
    status=1
fi
cat build/esp/big.bin > "$HOSTDIR/big.exp"
printf 'tail\n' >> "$HOSTDIR/big.exp"
if ! mcopy -n -i "$IMG" ::BIG.BIN "$HOSTDIR/big.got" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/big.got" "$HOSTDIR/big.exp"; then
    echo "test: FAIL - host: ::BIG.BIN is not the generated file plus 'tail'"
    status=1
fi

# cp -r (measured tools session): the guest copied cpsrc/a.txt and
# cpsrc/sub/b.txt to CPR, then removed the source; mtools must see both
# copies byte for byte. The tree is removed from the image here so the final
# image has no new root entries (the guest intentionally left it for this
# independent check).
printf 'alpha\n' > "$HOSTDIR/cpr_a.exp"
printf 'beta\n' > "$HOSTDIR/cpr_b.exp"
if ! mtype -i "$IMG" ::CPR/A.TXT > "$HOSTDIR/cpr_a.got" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/cpr_a.exp" "$HOSTDIR/cpr_a.got"; then
    echo "test: FAIL - host: mtype ::CPR/A.TXT is not 'alpha' (cp -r file content)"
    status=1
fi
if ! mtype -i "$IMG" ::CPR/SUB/B.TXT > "$HOSTDIR/cpr_b.got" 2>> "$HOSTDIR/mtools.err" || ! cmp -s "$HOSTDIR/cpr_b.exp" "$HOSTDIR/cpr_b.got"; then
    echo "test: FAIL - host: mtype ::CPR/SUB/B.TXT is not 'beta' (cp -r nested file content)"
    status=1
fi
if ! mdeltree -i "$IMG" ::CPR >> "$HOSTDIR/mtools.err" 2>&1; then
    echo "test: FAIL - host: mdeltree ::CPR failed (cp -r tree cleanup)"
    status=1
fi
if mdir -i "$IMG" ::CPR > /dev/null 2>> "$HOSTDIR/mtools.err"; then
    echo "test: FAIL - host: ::CPR still exists after mdeltree"
    status=1
fi

# FAT copies: offsets from the BPB (reserved sectors @14, FAT count @16,
# sectors per FAT @22 for FAT16 or @36 for FAT32).
bpb_num() { od -An -t "u$2" -j "$1" -N "$2" "$IMG" | tr -d ' '; }
rsvd=$(bpb_num 14 2)
nfats=$(bpb_num 16 1)
fsz=$(bpb_num 22 2)
if [ "$fsz" -eq 0 ]; then
    fsz=$(bpb_num 36 4)
fi
dd if="$IMG" of="$HOSTDIR/fat0.bin" bs=512 skip="$rsvd" count="$fsz" 2> /dev/null
k=1
while [ "$k" -lt "$nfats" ]; do
    dd if="$IMG" of="$HOSTDIR/fat$k.bin" bs=512 skip=$((rsvd + k * fsz)) count="$fsz" 2> /dev/null
    if ! cmp -s "$HOSTDIR/fat0.bin" "$HOSTDIR/fat$k.bin"; then
        echo "test: FAIL - host: FAT copy $k differs from FAT 0 (the guest must write every FAT copy)"
        status=1
    fi
    k=$((k + 1))
done
if [ "$nfats" -lt 2 ]; then
    echo "test: FAIL - host: the image has $nfats FAT copies (expected 2)"
    status=1
fi

echo "host: NOTE.TXT=$(wc -c < "$HOSTDIR/note.got" | tr -d ' ') bytes, K2.ELF=$(wc -c < "$HOSTDIR/k2.elf" | tr -d ' ') bytes (cmp with kernel.elf ok), $nfats FAT copies x $fsz sectors identical"
echo "host: BIG2.BIN=$(wc -c < "$HOSTDIR/big2.bin" | tr -d ' ') bytes (cmp with build/esp/big.bin: $(cmp -s "$HOSTDIR/big2.bin" build/esp/big.bin && echo identical || echo DIFFERENT)), BIG.BIN=$(wc -c < "$HOSTDIR/big.got" | tr -d ' ') bytes (cmp with big.bin + tail: $(cmp -s "$HOSTDIR/big.got" "$HOSTDIR/big.exp" && echo identical || echo DIFFERENT)), kernel heap growth during the 3 MiB copy: $((${HEAP_G1:-0} - ${HEAP_G0:-0})) pages"

if ! command -v fsck.fat > /dev/null 2>&1; then
    echo "test: FAIL - host fsck.fat not available (dosfstools required)"
    status=1
elif ! fsck.fat -n "$IMG" > "$HOSTDIR/fsck.out" 2>&1; then
    echo "test: FAIL - host: fsck.fat -n reports problems:"
    cat "$HOSTDIR/fsck.out"
    status=1
else
    echo "host: fsck.fat -n: clean"
fi

fi

# Deliberate crash diagnostics: the trigger must have produced a real
# backtrace, and offline symbolization must map it back to the shell.
if [ "$SHARD" = boot ] || [ "$SHARD" = kern ]; then
    if [ "$SHARD" = boot ]; then
        crash_marker="KERNEL PANIC"
        crash_cmd="crash panic"
    else
        crash_marker="^EXCEPTION 14 "
        crash_cmd="crash fault"
    fi
    if ! grep -q "$crash_marker" "$LOG" || ! grep -q "^> $crash_cmd$" "$LOG"; then
        echo "test: FAIL - shard $SHARD did not run '$crash_cmd' and log '$crash_marker'"
        status=1
    fi
    if [ "$(grep -c '^  bt #' "$LOG" || true)" -lt 2 ]; then
        echo "test: FAIL - shard $SHARD crash did not emit at least 2 'bt #' lines"
        status=1
    fi
    if ! scripts/symbolize.sh "$LOG" build/kernel.debug.elf > "$D/symbolized.log"; then
        echo "test: FAIL - shard $SHARD symbolization failed"
        status=1
    else
        if ! grep -q '^  bt #.*-> .*shell::' "$D/symbolized.log"; then
            echo "test: FAIL - shard $SHARD backtrace did not symbolize to a shell function"
            status=1
        fi
        # If addr2line gave a file:line, the adjusted return address must land
        # in shell.rs at the crash built-in's call site.
        if grep -q '^  bt #[0-9].* -> .*([^)]*:[0-9]' "$D/symbolized.log"; then
            if ! grep -q '^  bt #[0-9].* -> .*shell::exec.*kernel/src/shell\.rs:[0-9]' "$D/symbolized.log"; then
                echo "test: FAIL - shard $SHARD shell::exec frame did not resolve to kernel/src/shell.rs"
                status=1
            fi
        fi
    fi
fi

if [ "$status" -ne 0 ]; then
    echo "---- $LOG ----"
    cat "$LOG"
    exit 1
fi

echo "test: shard $SHARD OK"
: > "$D/pass"
exit 0
