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

# CPUs of the guest: `SMP=1 scripts/test.sh` proves the one-CPU path.
SMP=${SMP:-4}

# NIC of the guest: NET=1 (default) attaches a virtio-net device behind QEMU's
# user-mode network, forwarding host UDP port NET_P1 to the guest's port 7 and
# letting the guest reach a host listener on NET_P2 via 10.0.2.2.
# `NET=0 scripts/test.sh` runs with no NIC at all (`-nic none`): the kernel
# must boot as before and only the local socket checks apply.
NET=${NET:-1}
if [ "$NET" = 1 ]; then
    set -- $(python3 scripts/udp_host.py ports 2)
    NET_P1=$1
    NET_P2=$2
    NETARGS="-netdev user,id=n0,hostfwd=udp:127.0.0.1:$NET_P1-:7 -device virtio-net-pci,netdev=n0,disable-legacy=on"
else
    NETARGS="-nic none"
fi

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
SERIAL_IN=build/serial.in
SERIAL_OUT=build/serial.out
BOOT_TIMEOUT=180   # seconds to reach the kernel banner + shell prompt
PROMPT_TIMEOUT=30  # seconds for one command to return to the prompt
SPIN_TIMEOUT=120  # seconds for the two-process round-robin run under TCG
KEY_DELAY=0.1      # seconds between emulated PS/2 key presses
POLL=0.02          # seconds between log polls
TOTAL_TIMEOUT=600  # hard cap for the whole QEMU run

rm -f "$LOG" "$QEMU_LOG" "$MONITOR" "$SERIAL_IN" "$SERIAL_OUT"
mkfifo "$MONITOR" "$SERIAL_IN" "$SERIAL_OUT"
trap 'rm -f "$MONITOR"' EXIT INT TERM
serial_pid=

# Open the monitor FIFO read-write: the open never blocks (QEMU may have
# already died), and QEMU sees EOF only when fd 3 is closed.
exec 3<>"$MONITOR"
# Serial RX/TX: QEMU opens both FIFOs O_RDWR itself, so this never blocks.
# The reader is started BEFORE QEMU so the guest can never fill the FIFO and
# stall on a serial write; it appends every byte as it arrives.
exec 4<>"$SERIAL_IN"
: > "$LOG"
cat "$SERIAL_OUT" > "$LOG" &
serial_pid=$!

timeout "$TOTAL_TIMEOUT" qemu-system-x86_64 \
    -machine q35 -cpu max -smp "$SMP" -m 512M $NETARGS \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file=build/VARS.fd \
    -drive format=raw,file=build/os.img \
    -display none \
    -chardev pipe,id=serial0,path=build/serial \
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

# --- User-space shell (sh.elf) helpers -------------------------------------
# Inside sh the kernel's `^> ` prompt is gone; sh prints `$ ` instead. Every
# prompt line starts with `$ ` (the typed command follows on the same line),
# so counting `^\$ ` lines counts prompts.
sh_prompt_count() {
    log_count '^\$ '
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
    sh_cmd "killt" || return 1
    sh_cmd "kill 9999" || return 1
}

# sh_cpuhard_session: SMAP/UMIP user checks (run in the warm-up and the
# measured session). `cpuhard` sets RFLAGS.AC and makes a syscall; `cpuhard
# umip` runs sgdt in ring 3, which UMIP turns into #GP (process killed).
sh_cpuhard_session() {
    sh_cmd "cpuhard" || return 1
    sh_cmd "cpuhard umip" || return 1
}

# sh_mmap_session: anonymous mmap/munmap/mprotect from the user shell (the
# warm-up and the measured session): the full check program, then the two
# programs the kernel must kill (touch an unmapped hole, write a read-only
# page).
sh_mmap_session() {
    sh_cmd "mmapt" "$SPIN_TIMEOUT" || return 1
    sh_cmd "mmapt hole" || return 1
    sh_cmd "mmapt ro" || return 1
}

# sh_fork_session: fork + copy-on-write from the user shell (warm-up and
# measured session): forkt forks, shares/breaks CoW pages, exhausts the slot
# table with forks and reaps every child.
sh_fork_session() {
    sh_cmd "forkt" "$SPIN_TIMEOUT" || return 1
}

# sh_write_warmup: the write-path programs once, in the warm-up session, so
# the large `cp` and the directory snapshots have grown the
# kernel heap before the measured session's baseline.
sh_write_warmup() {
    sh_cmd "wr note.txt hello disk" || return 1
    sh_cmd "wr -a note.txt more" || return 1
    sh_cmd "cp note.txt copy.txt" || return 1
    sh_cmd "mkdir sub" || return 1
    sh_cmd "wr sub/a.txt x" || return 1
    sh_cmd "rm sub/a.txt" || return 1
    sh_cmd "rmdir sub" || return 1
    sh_cmd "rm copy.txt" || return 1
    sh_cmd "wrnc leak.txt gone" || return 1
    sh_cmd "rm leak.txt" || return 1
    # Long names (LFN create/delete paths, long directory names).
    sh_cmd "wr my-long-note.txt hi" || return 1
    sh_cmd "mkdir long-dir-name" || return 1
    sh_cmd "wr long-dir-name/inner-file.txt y" || return 1
    sh_cmd "rm long-dir-name/inner-file.txt" || return 1
    sh_cmd "rmdir long-dir-name" || return 1
    sh_cmd "rm my-long-note.txt" || return 1
    sh_cmd "cat long-file-name.txt" || return 1
    # Redirection and pipes (program snapshots, pipe buffers, the pipe-full
    # writer blocking of a big `cat`, the abort path).
    sh_cmd "echo hello pipe > p.txt" || return 1
    sh_cmd "cat p.txt | wc" || return 1
    sh_cmd "cat demo.txt | grep ll | wc" || return 1
    sh_cmd "cat kernel.elf | wc" "$SPIN_TIMEOUT" || return 1
    sh_cmd "pipet" 40 || return 1
    sh_cmd "nosuch | wc" || return 1
    sh_cmd "cp kernel.elf k2.elf" "$SPIN_TIMEOUT" || return 1
}

# sh_write_session: the measured write session. Ends with NOTE.TXT (two
# lines), K2.ELF (a copy of the 130+ KB kernel image: more than 256 sectors)
# and no COPY.TXT / SUB / LEAK.TXT; the host-side checks after QEMU exits
# verify exactly that state on the disk image.
sh_write_session() {
    sh_cmd "wr note.txt hello disk" || return 1
    sh_cmd "cat note.txt" || return 1
    sh_cmd "wr -a note.txt more" || return 1
    sh_cmd "cat note.txt" || return 1
    sh_cmd "ls note.txt" || return 1
    sh_cmd "cp note.txt copy.txt" || return 1
    sh_cmd "cat copy.txt" || return 1
    sh_cmd "mkdir sub" || return 1
    sh_cmd "wr sub/a.txt x" || return 1
    sh_cmd "ls sub" || return 1
    sh_cmd "rmdir sub" || return 1
    sh_cmd "rm sub/a.txt" || return 1
    sh_cmd "rmdir sub" || return 1
    sh_cmd "ls sub" || return 1
    sh_cmd "rm copy.txt" || return 1
    sh_cmd "rm nosuch" || return 1
    # Data written but never closed must still reach the disk when the
    # process is torn down.
    sh_cmd "wrnc leak.txt gone" || return 1
    sh_cmd "cat leak.txt" || return 1
    sh_cmd "rm leak.txt" || return 1
    sh_cmd "cp kernel.elf k2.elf" "$SPIN_TIMEOUT" || return 1
    sh_cmd "ls kernel.elf" || return 1
    sh_cmd "ls k2.elf" || return 1
    # Long file names. build.sh put demo.txt on the image as
    # `long-file-name.txt` (mtools writes the LFN entries); create and remove
    # long names and a long directory; `kept-long-name.txt` and `long-dir-name`
    # (with `inner-file.txt`) stay for the host-side checks.
    sh_cmd "cat long-file-name.txt" || return 1
    sh_cmd "wr my-long-note.txt hi" || return 1
    sh_cmd "cat my-long-note.txt" || return 1
    sh_cmd "ls my-long-note.txt" || return 1
    sh_cmd "mkdir long-dir-name" || return 1
    sh_cmd "wr long-dir-name/inner-file.txt y" || return 1
    sh_cmd "ls long-dir-name" || return 1
    sh_cmd "rm my-long-note.txt" || return 1
    sh_cmd "ls my-long-note.txt" || return 1
    sh_cmd "wr kept-long-name.txt kept" || return 1
    sh_cmd "ls kept-long-name.txt" || return 1
    # fd inheritance, redirection and pipelines. `p.txt` stays (two lines)
    # for the host-side checks.
    sh_cmd "echo hello pipe > p.txt" || return 1
    sh_cmd "cat p.txt" || return 1
    sh_cmd "echo more >> p.txt" || return 1
    sh_cmd "cat p.txt" || return 1
    sh_cmd "cat p.txt | wc" || return 1
    sh_cmd "cat demo.txt | grep line" || return 1
    sh_cmd "wc < demo.txt" || return 1
    sh_cmd "cat demo.txt | grep ll | wc" || return 1
    # ~160 KB through a 4 KiB pipe: the writer blocks on a full pipe, the
    # reader on an empty one, then EOF.
    sh_cmd "cat kernel.elf | wc" "$SPIN_TIMEOUT" || return 1
    # Hardening regression: the parent reads a child's pipe output to EOF
    # BEFORE it waits, so the exited child's write end must be closed at exit,
    # not at reap. Without it, pipet blocks until the timeout.
    sh_cmd "pipet" 40 || return 1
    # Ctrl-C kills every stage (busy's output goes into the pipe, so there is
    # no marker: sh_interrupt waits 1 s), nothing may leak.
    sh_interrupt "busy | wc" || return 1
    sh_cmd "nosuch | wc" || return 1
    sh_cmd "echo after pipes" || return 1
}

# sh_cwd_session [cleanup]: current directory, relative paths and `exec` from
# the user shell. `d1` and `d1/f.txt` are created; with `cleanup` (the
# warm-up) they are removed again, without it (the measured session) they stay
# for the host-side checks. `exect` runs the exec/chdir/getcwd checks.
sh_cwd_session() {
    sh_cmd "pwd" || return 1
    sh_cmd "mkdir d1" || return 1
    sh_cmd "cd d1" || return 1
    sh_cmd "pwd" || return 1
    sh_cmd "wr f.txt hi" || return 1
    sh_cmd "cat f.txt" || return 1
    sh_cmd "ls" || return 1
    # PATH-style lookup: hello.elf lives in /, the cwd is /d1.
    sh_cmd "hello" || return 1
    sh_cmd "cd .." || return 1
    sh_cmd "pwd" || return 1
    sh_cmd "cat d1/f.txt" || return 1
    sh_cmd "cd nosuch" || return 1
    sh_cmd "exect" "$SPIN_TIMEOUT" || return 1
    if [ "${1:-}" = cleanup ]; then
        sh_cmd "rm d1/f.txt" || return 1
        sh_cmd "rmdir d1" || return 1
    fi
}

# sh_sig_session: `sigt` (handlers, masks, kill, sigreturn validation, ...)
# and `sigt int` (a handler for SIGINT survives Ctrl-C: it prints
# `sigt: caught SIGINT` and exits normally).
sh_sig_session() {
    sh_cmd "sigt" "$SPIN_TIMEOUT" || return 1
    sh_interrupt "sigt int" '^sigt: waiting$' || return 1
}

# sh_smp_session: `smpt` spawns 4 spinning children that report which CPUs
# they ran on (`smp: cpus seen N of M`, `smp: ok`).
sh_smp_session() {
    sh_cmd "smpt" "$SPIN_TIMEOUT" || return 1
}

# sh_net_session: `nett` (UDP sockets, loopback delivery; needs no NIC). With
# a NIC: `udpecho 7 3 &` serves three datagrams the host sends to the forwarded
# port (NET_ECHO_OK once the host got all three back byte for byte), then a
# host listener receives what the guest's `udpsend` sends to 10.0.2.2
# (NET_RECV_OK). The host side is scripts/udp_host.py.
sh_net_session() {
    sh_cmd "nett" "$SPIN_TIMEOUT" || return 1
    if [ "$NET" != 1 ]; then
        return 0
    fi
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
    NET_RECV_OK=1
}

# sh_jobs_session: background jobs. `sleep 4000 &` must not block the shell
# (jobs and echo run at once; the job's own output and its `[N] done` line
# come later), `busy &` is ended with `kill -15 <pid>` (status 143), `fg`
# waits for a sleeping job (its duration lands in FG_MS).
sh_jobs_session() {
    ok_before=$(log_count 'sleep: ok$')
    sh_cmd "sleep 4000 &" || return 1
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

# sh_big_warmup: the >1 MiB paths once in the warm-up session (copy, append,
# read through a pipe, delete), on a scratch copy so BIG.BIN stays pristine.
sh_big_warmup() {
    sh_cmd "cp big.bin w1.bin" "$SPIN_TIMEOUT" || return 1
    sh_cmd "wr -a w1.bin x" || return 1
    sh_cmd "cat w1.bin | wc" "$SPIN_TIMEOUT" || return 1
    sh_cmd "rm w1.bin" || return 1
}

# sh_big_session: the measured >1 MiB session. BIG.BIN is 3145728 bytes (build.sh);
# BIG2.BIN stays as an exact copy and BIG.BIN gets "tail\n" appended, both for
# the host-side checks.
sh_big_session() {
    sh_cmd "ls big.bin" || return 1
    sh_cmd "cat big.bin | wc" "$SPIN_TIMEOUT" || return 1
    sh_cmd "cp big.bin big2.bin" "$SPIN_TIMEOUT" || return 1
    sh_cmd "ls big2.bin" || return 1
    sh_cmd "wr -a big.bin tail" || return 1
    sh_cmd "ls big.bin" || return 1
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

drive_shell() {
    # Boot order: kernel banner -> init line -> sh greeting -> sh's first `$ `
    # (the auto-started user shell) -> a short session -> `exit` -> the
    # kernel's ready banner and first `> `; only then is the kernel shell's
    # keyboard use safe.
    wait_for_log "^\[os\] kernel 0\.1\.0 up" "the kernel banner" "$BOOT_TIMEOUT" || return 1
    wait_for_log "^\[os\] init: starting sh\.elf$" "the init line" "$BOOT_TIMEOUT" || return 1
    wait_for_log "^sh: type 'help'" "the sh greeting" "$BOOT_TIMEOUT" || return 1
    wait_sh_prompt 1 "boot (auto-started sh)" "$BOOT_TIMEOUT" || return 1
    sh_cmd "echo booted" || return 1
    # Heap bound for big files: the kernel heap never shrinks and logs one
    # `[os] heap: grow` line per 4 KiB page, so the lines added while a 3 MiB
    # file is copied (read + write path) and removed are the heap growth.
    HEAP_G0=$(log_count 'heap: grow ')
    sh_cmd "cp big.bin heapchk.bin" "$SPIN_TIMEOUT" || return 1
    sh_cmd "rm heapchk.bin" || return 1
    HEAP_G1=$(log_count 'heap: grow ')
    send_keys "exit"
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
    run_cmd "cat long-file-name.txt" || return 1
    # Streaming read: `cat` of the 3 MiB BIG.BIN is not cut at 1 MiB (binary:
    # the hex preview shows the true size).
    run_cmd "cat big.bin" || return 1

    # Timer calibration against real time: guest uptime across a 3 s kernel
    # `sleep` must advance like the host clock (see the assertions at the end).
    # Typing time is inside both windows, so it cancels out.
    run_cmd "uptime" || return 1
    TIME_H1=$(now_ms)
    run_cmd "sleep 3000" || return 1
    run_cmd "uptime" || return 1
    TIME_H2=$(now_ms)
    run_cmd "irqs" || return 1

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
    # panic.elf is warmed up here for the same reason (new ELF snapshot).
    run_cmd "run panic.elf" || return 1
    # mmapt.elf: new ELF snapshot (same reason).
    run_cmd "run mmapt.elf" "$SPIN_TIMEOUT" || return 1
    run_cmd "run forkt.elf" "$SPIN_TIMEOUT" || return 1
    # The first two-process run grows the heap for both ELF snapshots; do it
    # before the baseline meminfo.
    run_cmd "run spin_a.elf spin_b.elf" "$SPIN_TIMEOUT" || return 1
    # Warm up the new ELFs and the blocking paths (echo blocked on stdin while
    # spin_b runs; sleep alone idles the CPU; sleep next to a busy process).
    run_interactive "run echo.elf spin_b.elf" "^spin B done$" "ok2" "$SPIN_TIMEOUT" || return 1
    run_cmd "run sleep.elf" || return 1
    run_cmd "run sleep.elf spin_a.elf" "$SPIN_TIMEOUT" || return 1
    # Warm up spawn/wait (loads args.elf, panic.elf and sleep.elf from inside a
    # process; the orphaned sleep child outlives spawnt).
    run_cmd "run spawnt.elf" "$SPIN_TIMEOUT" || return 1
    # Warm up the user shell (sh.elf's own ELF snapshot, spawn from a shell
    # with an orphan outliving its parent, the exit-status path). This session
    # ends with `exit 3` so the kernel's `run:` status line covers the batch
    # status of a process whose children were reaped lazily.
    sh_start || return 1
    sh_cmd "echo hi" || return 1
    sh_cmd "ls" || return 1
    sh_cmd "cat demo.txt" || return 1
    sh_cmd "malloct" "$SPIN_TIMEOUT" || return 1
    sh_cmd "date" || return 1
    sh_cmd "uptime" || return 1
    sh_cmd "yieldt" "$SPIN_TIMEOUT" || return 1
    sh_cpuhard_session || return 1
    sh_mmap_session || return 1
    sh_fork_session || return 1
    sh_ctrl_c_session || return 1
    sh_write_warmup || return 1
    sh_cwd_session cleanup || return 1
    sh_sig_session || return 1
    sh_smp_session || return 1
    sh_net_session || return 1
    sh_jobs_session || return 1
    sh_big_warmup || return 1
    sh_cmd_orphan "spawnt" 'sleep: ok$' "$SPIN_TIMEOUT" || return 1
    before=$(prompt_count)
    send_keys "exit 3"
    wait_prompt $((before + 1)) "exit 3 (sh)" || return 1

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

    # User-space shell (measured session, between meminfo pairs): builtins,
    # external programs (`<word>.elf`) with argv and exit statuses, a missing
    # program, a panicking one, a stdin reader (the child owns stdin while sh
    # waits), ls/cat as external programs, then spawnt repeatedly in one
    # session (see the slot arithmetic at the loop).
    sh_start || return 1
    sh_cmd "echo hi" || return 1
    sh_cmd "pid" || return 1
    sh_cmd "help" || return 1
    sh_cmd "hello" || return 1
    sh_cmd "args x y" || return 1
    sh_cmd "nosuch" || return 1
    sh_cmd "panic" || return 1
    sh_cmd_input "echo.elf" "zz" || return 1
    sh_cmd "ls" || return 1
    sh_cmd "ls efi/boot" || return 1
    sh_cmd "ls demo.txt" || return 1
    sh_cmd "ls nosuch" || return 1
    sh_cmd "cat demo.txt" || return 1
    sh_cmd "cat nosuch" || return 1
    # User heap allocator (brk-backed `alloc`) and its out-of-memory path.
    sh_cmd "malloct" "$SPIN_TIMEOUT" || return 1
    sh_cmd "malloct oom" || return 1
    # Time and yield syscalls: wall clock, uptime before/after `sleep 50`, and
    # two processes alternating through `yield`.
    sh_cmd "date" || return 1
    sh_cmd "uptime" || return 1
    sh_cmd "sleep 50" || return 1
    sh_cmd "uptime" || return 1
    sh_cmd "yieldt" "$SPIN_TIMEOUT" || return 1
    # CPU hardening: RFLAGS.AC cleared on kernel entry, UMIP #GP.
    sh_cpuhard_session || return 1
    # Anonymous mmap: see sh_mmap_session.
    sh_mmap_session || return 1
    # fork + copy-on-write: see sh_fork_session.
    sh_fork_session || return 1
    # Ctrl-C and kill: see sh_ctrl_c_session.
    sh_ctrl_c_session || return 1
    sh_write_session || return 1
    sh_cwd_session || return 1
    sh_sig_session || return 1
    sh_smp_session || return 1
    sh_net_session || return 1
    sh_jobs_session || return 1
    sh_big_session || return 1
    # Dead-slot reaping proof. 8 slots - 1 (sh) = 7 usable. spawnt itself
    # needs 1 and, at its peak, one live child (args, panic, then the sleep
    # orphan) = 2 free slots. Every run leaves one orphaned sleep.elf that
    # ends up Dead; without reaping that slot leaks (sh reaps spawnt, the
    # orphan has no parent). Run n starts with n-1 leaked slots, so it needs
    # 7 - (n-1) >= 2, i.e. n <= 6: run 7 is the first that fails (its child
    # spawn gets no slot -> `spawntest: FAIL`). With reaping all 7 pass.
    i=0
    while [ "$i" -lt 7 ]; do
        sh_cmd_orphan "spawnt" 'sleep: ok$' "$SPIN_TIMEOUT" || return 1
        i=$((i + 1))
    done
    sh_exec_hello || return 1
    run_cmd "meminfo" || return 1
    # Interrupt counters after the whole sh session incl. the FAT write path.
    run_cmd "irqs" || return 1

    # Kernel shell: Ctrl-C cancels a typed line (`^C`), and interrupts the
    # foreground `run` process (status 130). Every frame must come back.
    before=$(prompt_count)
    echo_before=$(log_count '^> ech$')
    send_text "ech"
    wait_log_count '^> ech$' $((echo_before + 1)) "the partial kernel line 'ech'" "$PROMPT_TIMEOUT" || return 1
    send_ctrl_c
    wait_prompt $((before + 1)) "ech + Ctrl-C (kernel)" || return 1
    run_cmd "echo cancelled" || return 1
    before=$(prompt_count)
    busy_before=$(log_count '^busy: start$')
    send_keys "run busy.elf"
    wait_log_count '^busy: start$' $((busy_before + 1)) "run busy.elf to start" "$PROMPT_TIMEOUT" || return 1
    send_ctrl_c
    wait_prompt $((before + 1)) "run busy.elf + Ctrl-C" || return 1
    run_cmd "meminfo" || return 1

    # Teardown flush on the boot stack: `run wrnc.elf` writes WRNC.TXT and
    # exits without close; the batch-end cleanup must flush it.
    run_cmd "run wrnc.elf" || return 1
    run_cmd "cat wrnc.txt" || return 1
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
exec 4>&-

qemu_status=0
if wait "$qemu_pid"; then :; else qemu_status=$?; fi
# QEMU closed the write end of serial.out: the reader has flushed and exits.
if [ -n "$serial_pid" ]; then
    wait "$serial_pid" 2>/dev/null || true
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

if ! grep -Eq '^\[os\] serial: rx irq4 -> vector 34$' "$LOG"; then
    echo "test: FAIL - boot log lacks the COM1 receive route ('[os] serial: rx irq4 -> vector 34')"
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
if ! awk '/^> irqs$/{c=NR} c && NR > c && /^irqs: timer [0-9]+, keyboard [0-9]+, serial [0-9]+, ahci [0-9]+, spurious [0-9]+, unknown [0-9]+$/{if ($3+0 > 0 && $5+0 > 0 && $7+0 > 0 && $13+0 == 0) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - 'irqs' did not show timer > 0, keyboard > 0, serial > 0 and unknown 0"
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

if ! awk '/^> irqs$/{n++; next} n==2 && /^irqs: timer [0-9]+, keyboard [0-9]+, serial [0-9]+, ahci [0-9]+, spurious/{if ($9+0 > 1000) ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - 'irqs' after the FAT write session did not show ahci > 1000"
    status=1
fi

# Timer rate against the host clock: guest uptime across `uptime; sleep 3000;
# uptime` (typed keys included) must track the host's wall-clock delta between
# the same two prompts within 15% + 0.5 s. A mis-calibrated LAPIC timer
# (e.g. 2x fast) fails; the slack covers 0.1 s prompt polling at both ends and
# TCG scheduling jitter.
if ! awk -v h1="$TIME_H1" -v h2="$TIME_H2" '/^> sleep 3000$/{armed=1; next} /^up [0-9]+\.[0-9][0-9] s$/{if (!armed) prev=$2+0; else if (!t2) t2=$2+0} END{dt=t2-prev; dh=(h2-h1)/1000; exit (armed && t2 && dt >= 3.0 && dt >= dh*0.85-0.5 && dt <= dh*1.15+0.5)?0:1}' "$LOG"; then
    echo "test: FAIL - guest uptime across 'sleep 3000' ($TIME_H1 -> $TIME_H2 host ms) does not track the host clock (timer rate)"
    status=1
fi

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

if grep -q "mmap: FAIL\|probe: mmap FAIL\|probe: path FAIL" "$LOG"; then
    echo "test: FAIL - mmapt or probe reported a failing mmap check"
    status=1
fi

# The measured kernel-shell `run mmapt.elf` (second one): it prints `mmap: ok`
# and the free-frame count after it equals the one before it.
if ! awk '/^> run mmapt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^mmap: ok$/{if (runs==2) done=1} END{exit (done && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed around the measured run mmapt.elf (mmap pages leaked?)"
    status=1
fi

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

if ! awk '/^> run forkt\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs==2 && done && after=="") after=v} /^fork: ok$/{if (runs==2) done=1} END{exit (done && before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed around the measured run forkt.elf (shared frame leaked or double-freed?)"
    status=1
fi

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

# Dead-slot reaping: seven spawnt runs in one sh session (see the arithmetic
# at the loop in drive_shell), all ok. The only other legitimate "not found"
# lines in the session are the write session's `ls sub` after `rmdir sub` and
# `ls my-long-note.txt` after `rm my-long-note.txt`.
if ! awk "$SHS"' ins && /^spawntest: ok$/{n++} ins && /spawntest: FAIL/{bad=1} ins && /not found/ && !/nosuch/ && !/^ls: sub: not found$/ && !/^ls: my-long-note\.txt: not found$/{bad=1} END{exit (n==7 && !bad)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: seven spawnt runs in one session did not all print 'spawntest: ok' (Dead slots not reaped?) or a program other than 'nosuch' was 'not found'"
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

if ! awk '/^> run sh\.elf$/{runs++; if (runs==2) before=last} /^frames:/{match($0, /free [0-9]+/); v=substr($0, RSTART+5, RLENGTH-5); last=v; if (runs>=2 && after=="") after=v} END{exit (before!="" && after!="" && before==after)?0:1}' "$LOG"; then
    echo "test: FAIL - free frame count changed around the measured sh.elf session"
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

if ! awk "$SHS"' ins && /^\$ kill 9999$/{st=1; next} ins && st==1 && /^kill: 9999: no such process$/{st=2; next} ins && st==2 && /^sh: kill: exited with status 1$/{st=3; next} ins && st==3 && /^\$ /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'kill 9999' did not print 'kill: 9999: no such process' then 'exited with status 1'"
    status=1
fi

if ! awk '/^> ech\^C$/{st=1; next} st==1 && /^> echo cancelled$/{st=2; next} st==2 && /^cancelled$/{st=3; next} st==3 && /^> /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - kernel shell: Ctrl-C did not print '^C' and cancel the typed line"
    status=1
fi

if ! awk '/^> run busy\.elf$/{st=1; next} st==1 && /^run: loaded .busy\.elf./{st=2; next} st==2 && /^busy: start$/{st=3; next} st==3 && /^run: .busy\.elf. exited with status 130$/{st=4; next} st==4 && /^> /{ok=1} END{exit ok?0:1}' "$LOG"; then
    echo "test: FAIL - kernel shell: Ctrl-C did not end 'run busy.elf' with 'exited with status 130' and a prompt"
    status=1
fi

# --- Write path (measured sh session): sh_expect OCC CMD PATTERN...: the OCC-th
# prompt line `$ CMD` of the measured session is followed by exactly one line per
# PATTERN (anchored regexes), then the next prompt line. Patterns travel through
# the environment so awk does not mangle their backslashes.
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
            else { if ($0 ~ /^\$ /) ok = 1; st = 0 }
        }
        END { exit ok ? 0 : 1 }' "$LOG"; then
        echo "test: FAIL - sh: occurrence $occ of '$cmd' did not print the expected lines ($*) followed by a prompt"
        status=1
    fi
}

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
sh_expect 2 "hello" '^hello from user mode$'
sh_expect 1 "cd .."
sh_expect 3 "pwd" '^/$'
sh_expect 1 "cat d1/f.txt" '^hi$'
sh_expect 1 "cd nosuch" '^sh: cd: nosuch: not found$'
sh_expect 1 "exect" '^args: pid=[0-9]+ argc=3$' '^args\.elf$' '^p$' '^q$' '^exec: ok$'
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
sh_expect 1 "smpt" "^smp: cpus seen [0-9]+ of $SMP\$" '^smp: ok$'
if grep -q "smp: FAIL" "$LOG"; then
    echo "test: FAIL - smpt reported a failing check"
    status=1
fi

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
fi
if grep -q "net: FAIL\|udpecho: .*failed\|udpsend: .*failed" "$LOG"; then
    echo "test: FAIL - a network program reported a failure"
    status=1
fi
sh_expect 1 "nett" '^net: ok$'
if [ "$NET" = 1 ]; then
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
    cat build/udp_echo.out build/udp_recv.out
fi

# Signals and background jobs (measured session).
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
sh_expect 1 "sleep 4000 &" '^\[[0-9]+\] [0-9]+$'
sh_expect 1 "jobs" '^\[[0-9]+\] [0-9]+ running sleep$'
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

# K2.ELF is a copy of KERNEL.ELF: equal sizes, and larger than 256 sectors
# (131072 bytes), i.e. at least one full 256-sector WRITE DMA command.
if ! awk "$SHS"' ins && /^\$ ls kernel\.elf$/{k=1; next} ins && k && /^KERNEL\.ELF +[0-9]+$/{match($0, /[0-9]+$/); a=substr($0, RSTART)+0; k=0} ins && /^\$ ls k2\.elf$/{j=1; next} ins && j && /^K2\.ELF +[0-9]+$/{match($0, /[0-9]+$/); b=substr($0, RSTART)+0; j=0} END{exit (a>131072 && a==b)?0:1}' "$LOG"; then
    echo "test: FAIL - sh: 'ls k2.elf' did not show the same size as 'ls kernel.elf' (> 131072 bytes)"
    status=1
fi

if ! grep -q "^\[os\] fat: bounce buffer 256 sectors$" "$LOG"; then
    echo "test: FAIL - the FAT bounce buffer is not 256 sectors (32 consecutive frames): the 256-sector DMA path is not exercised"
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

# --- Host-side verification of build/os.img after QEMU exited (mtools from
# the devShell). Everything the guest wrote must be visible to an independent
# FAT implementation, and both FAT copies must agree.
IMG=build/os.img
HOSTDIR=build/hostchk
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

mdir -b -i "$IMG" :: > "$HOSTDIR/root.txt" 2>> "$HOSTDIR/mtools.err" || true
for f in NOTE.TXT K2.ELF WRNC.TXT D1 BIG.BIN BIG2.BIN; do
    if ! grep -qiE "^::/$f/?\$" "$HOSTDIR/root.txt"; then
        echo "test: FAIL - host: mdir :: does not list $f"
        status=1
    fi
done
for f in COPY.TXT SUB LEAK.TXT FDT.TMP FDT.STR FDTD EXD W1.BIN HEAPCHK.BIN; do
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

if command -v fsck.fat > /dev/null 2>&1; then
    if ! fsck.fat -n "$IMG" > "$HOSTDIR/fsck.out" 2>&1; then
        echo "test: FAIL - host: fsck.fat -n reports problems:"
        cat "$HOSTDIR/fsck.out"
        status=1
    else
        echo "host: fsck.fat -n: clean"
    fi
else
    echo "host: fsck.fat not available (dosfstools not in this devShell); skipped"
fi

if [ "$status" -ne 0 ]; then
    echo "---- $LOG ----"
    cat "$LOG"
    exit 1
fi

echo "test: OK (boot + echo + clear + uptime + help/version + negative paths + probe + stdin/echo + heap/fdtest + scheduler + leak + crash recovery + panic exit status + blocking stdin/sleep/idle + interrupt controllers + CPU hardening + anonymous mmap + fork and copy-on-write + files over 1 MiB + spawn/wait/argv verified + user-space shell and dead-slot reaping + Ctrl-C and kill + FAT write/unlink/mkdir/rmdir with host-side mtools verification + long file names + fd inheritance, dup/dup2, pipes, redirection and pipelines + exec, current directory and PATH-style lookup + signals and background jobs + SMP bring-up and smpt + networking: virtio-net, ARP/IPv4/UDP, sockets, host echo and receive)"
