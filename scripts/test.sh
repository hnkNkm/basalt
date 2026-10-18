#!/bin/sh
# Headless end-to-end test: boot in QEMU (no display), type commands through
# the monitor's sendkey, then assert on the serial log.
#
# Determinism rules:
# - serial.log is deleted before boot, so a stale log can never pass.
# - Boot and every command are bounded polls, not fixed sleeps.
# - QEMU/timeout failures are surfaced, never swallowed.
set -eu
cd "$(dirname "$0")/.."

OVMF_CODE=${OVMF_CODE:?OVMF_CODE not set - run inside 'nix develop'}
OVMF_VARS=${OVMF_VARS:?OVMF_VARS not set - run inside 'nix develop'}
scripts/build.sh
if [ ! -f build/VARS.fd ]; then
    cp "$OVMF_VARS" build/VARS.fd
    chmod u+w build/VARS.fd
fi

LOG=serial.log
QEMU_LOG=build/qemu.log
MONITOR=build/monitor.fifo
BOOT_TIMEOUT=180   # seconds to reach the kernel banner + shell prompt
PROMPT_TIMEOUT=30  # seconds for one command to return to the prompt
SPIN_TIMEOUT=120  # seconds for the two-process round-robin run under TCG
KEY_DELAY=0.15     # seconds between emulated key presses
TOTAL_TIMEOUT=240  # hard cap for the whole QEMU run

rm -f "$LOG" "$QEMU_LOG" "$MONITOR"
mkfifo "$MONITOR"
trap 'rm -f "$MONITOR"' EXIT INT TERM

# Open the monitor FIFO read-write: the open never blocks (QEMU may have
# already died), and QEMU sees EOF only when fd 3 is closed.
exec 3<>"$MONITOR"

timeout "$TOTAL_TIMEOUT" qemu-system-x86_64 \
    -machine q35 -cpu max -m 512M -nic none \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file=build/VARS.fd \
    -drive format=raw,file=build/os.img \
    -display none \
    -serial "file:$LOG" \
    -monitor stdio <"$MONITOR" >"$QEMU_LOG" 2>&1 &
qemu_pid=$!

qemu_alive() {
    kill -0 "$qemu_pid" 2>/dev/null
}

# log_count PATTERN: number of lines in $LOG matching PATTERN.
log_count() {
    n=$(grep -c "$1" "$LOG" 2>/dev/null) || n=0
    printf '%s\n' "${n:-0}"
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
        sleep 0.2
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
        *) printf '%s\n' "$1" ;;
    esac
}

# Type a command through the emulated PS/2 keyboard, then press Enter.
# Keys need a little spacing so the IRQ-driven ring never overflows on TCG.
send_keys() {
    rest=$1
    while [ -n "$rest" ]; do
        ch=$(printf '%.1s' "$rest")
        rest=${rest#?}
        printf 'sendkey %s\n' "$(key_for "$ch")" >&3
        sleep "$KEY_DELAY"
    done
    printf 'sendkey ret\n' >&3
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
        sleep 0.2
    done
}

# run_cmd CMD [TIMEOUT]: type CMD and wait until the next prompt appears.
run_cmd() {
    before=$(prompt_count)
    send_keys "$1"
    wait_prompt $((before + 1)) "$1" "${2:-$PROMPT_TIMEOUT}"
}

# run_interactive CMD READY_PATTERN INPUT: type CMD, wait until READY_PATTERN
# has matched one more line (the program started and is blocked on stdin),
# type INPUT + Enter, then wait for the next prompt.
run_interactive() {
    before=$(prompt_count)
    ready_before=$(log_count "$2")
    send_keys "$1"
    wait_log_count "$2" $((ready_before + 1)) "'$1' to start" "$PROMPT_TIMEOUT" || return 1
    send_keys "$3"
    wait_prompt $((before + 1)) "$1"
}

drive_shell() {
    # Wait for the kernel banner, then the shell's ready line and its first
    # prompt; only then is the keyboard safe to use.
    wait_for_log "^\[os\] kernel 0\.1\.0 up" "the kernel banner" "$BOOT_TIMEOUT" || return 1
    wait_for_log "ready. Type" "the shell ready banner" "$BOOT_TIMEOUT" || return 1
    wait_for_log "^> " "the initial shell prompt" "$BOOT_TIMEOUT" || return 1

    run_cmd "echo hello" || return 1
    run_cmd "clear" || return 1
    run_cmd "uptime" || return 1
    run_cmd "ls" || return 1
    run_cmd "cat demo.txt" || return 1
    run_cmd "date" || return 1

    # Built-ins and negative paths.
    run_cmd "help" || return 1
    run_cmd "version" || return 1
    run_cmd "ls efi/boot" || return 1
    run_cmd "cat no-such-file" || return 1
    run_cmd "run no-such-file" || return 1
    run_cmd "bogus" || return 1
    run_cmd "cat /demo.txt" || return 1

    run_cmd "run hello.elf" || return 1
    run_cmd "uptime" || return 1

    # User-pointer hardening probe: sys_write must reject kernel text, the
    # physmap window and an unmapped user address.
    run_cmd "run probe.elf" || return 1

    # One-time heap warm-up: the first run of each larger ELF grows the kernel
    # heap (a retained frame, not a teardown leak). Warm up before the first
    # meminfo so the counts below isolate run/exit teardown.
    run_interactive "run echo.elf" "run: loaded .echo\.elf." "warmup" || return 1
    run_cmd "run heap.elf" || return 1
    run_cmd "run fdtest.elf" || return 1
    # The first two-process run grows the heap for both ELF snapshots; do it
    # before the baseline meminfo.
    run_cmd "run spin_a.elf spin_b.elf" "$SPIN_TIMEOUT" || return 1

    run_cmd "meminfo" || return 1

    # Interactive stdin: `run echo.elf` blocks in the kernel until a line is
    # typed; the program echoes the line and exits.
    run_interactive "run echo.elf" "run: loaded .echo\.elf." "hello" || return 1
    run_cmd "meminfo" || return 1

    # Demand paging (brk + first-touch faults): free frames must return after
    # the process exits.
    run_cmd "run heap.elf" || return 1
    run_cmd "meminfo" || return 1

    # FAT fd table: open/read/lseek/close plus the error paths.
    run_cmd "run fdtest.elf" || return 1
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

    # Ring-3 crash: null-pointer page fault must kill only the process and
    # leave the shell alive (next command must work).
    run_cmd "run crash.elf" || return 1
    run_cmd "echo alive" || return 1

    printf 'quit\n' >&3
}

controller_status=0
if drive_shell; then :; else controller_status=1; fi
if [ "$controller_status" -ne 0 ]; then
    # Do not leave a stuck QEMU behind; the monitor is still responsive.
    printf 'quit\n' >&3 2>/dev/null || true
fi
exec 3>&-

qemu_status=0
if wait "$qemu_pid"; then :; else qemu_status=$?; fi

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

status=0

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

if grep -q "EXCEPTION" "$LOG"; then
    echo "test: FAIL - kernel took an exception (see $LOG)"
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

if ! awk '/^> run echo\.elf$/{cmd=NR; loaded=0} /^run: loaded .echo\.elf./{if (cmd) loaded=NR} /^hello$/{if (loaded && NR > loaded) echoed=NR} /^> /{if (echoed && NR > echoed) prompt=1} END{exit (cmd && loaded && echoed && prompt)?0:1}' "$LOG"; then
    echo "test: FAIL - echo.elf did not print 'hello' and return to the prompt in order"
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

if [ "$status" -ne 0 ]; then
    echo "---- $LOG ----"
    cat "$LOG"
    exit 1
fi

echo "test: OK (boot + echo + clear + uptime + help/version + negative paths + probe + stdin/echo + heap/fdtest + scheduler + leak + crash recovery verified)"
