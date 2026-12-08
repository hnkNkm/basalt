#!/bin/sh
# Annotate kernel/user backtrace addresses in a serial log.
#
# Usage: scripts/symbolize.sh [log [elf]]
#   log  serial log file, or "-"/omitted for stdin
#   elf  ELF with symbols; defaults to build/kernel.debug.elf, then the
#        installed kernel. The kernel's sidecar is unstripped, so addr2line
#        can add file:line when an addr2line implementation is installed.
#
# Every `  bt #N 0x...` / `  ubt #N 0x...` line and every `rip=0x...` line of
# an exception dump gets `  -> function+0xoffset` appended. Symbols come from
# `llvm-nm -n` in the rust sysroot (llvm-tools); no debug info is required for
# function+offset, but addr2line is used for file:line when it works.
#
# A frame pointer's saved RIP is a RETURN address: it points AFTER the call.
# Look it up at addr-1 (but print the original address) so the line maps to
# the call site. The exception's faulting RIP is exact: `bt #0` after an
# EXCEPTION, `ubt #0`, and every `rip=` line. Panic `bt #0` is the panic
# handler's return address, so it is adjusted like all frames >= 1.
set -eu
cd "$(dirname "$0")/.."

LOG=
ELF=
if [ $# -ge 1 ] && [ "$1" != "-" ]; then
    LOG=$1
fi
if [ $# -ge 2 ]; then
    ELF=$2
fi
if [ $# -gt 2 ]; then
    echo "usage: scripts/symbolize.sh [log [elf]]" >&2
    exit 2
fi
if [ -n "$LOG" ] && [ ! -f "$LOG" ]; then
    echo "symbolize: no such log: $LOG" >&2
    exit 1
fi

if [ -z "$ELF" ]; then
    for f in build/kernel.debug.elf build/esp/kernel.elf target/x86_64-os/release/kernel; do
        if [ -f "$f" ]; then
            ELF=$f
            break
        fi
    done
fi
if [ -z "$ELF" ] || [ ! -f "$ELF" ]; then
    echo "symbolize: no ELF (build one with scripts/build.sh)" >&2
    exit 1
fi

SYSROOT=$(rustc --print sysroot)
HOST=$(rustc -vV | sed -n 's/^host: //p')
NM=
for f in "$SYSROOT/lib/rustlib/$HOST/bin/llvm-nm" "$SYSROOT/bin/llvm-nm"; do
    if [ -x "$f" ]; then
        NM=$f
        break
    fi
done
if [ -z "$NM" ]; then
    NM=$(command -v llvm-nm || true)
fi
if [ -z "$NM" ]; then
    echo "symbolize: llvm-nm not found (install the rust llvm-tools component)" >&2
    exit 1
fi

ADDR2LINE=
if command -v addr2line >/dev/null 2>&1; then
    ADDR2LINE=$(command -v addr2line)
elif command -v llvm-addr2line >/dev/null 2>&1; then
    ADDR2LINE=$(command -v llvm-addr2line)
fi

SYMS=$(mktemp "${TMPDIR:-/tmp}/symbolize.XXXXXX")
trap 'rm -f "$SYMS"' EXIT INT TERM
"$NM" -n --defined-only --demangle "$ELF" |
    awk '$2 ~ /^[tTwW]$/ { print }' > "$SYMS"
if [ ! -s "$SYMS" ]; then
    echo "symbolize: no text symbols in $ELF" >&2
    exit 1
fi

pad16() {
    printf '%016s' "$1" | tr ' ' 0
}

# symbol_for ADDRESS: print "symbol+0xoffset [file:line]" or "?".
symbol_for() {
    hex=$(printf '%s' "$1" | sed 's/^0[xX]//' | tr 'A-F' 'a-f')
    hex=$(pad16 "$hex")
    found=$(awk -v a="$hex" '
        {
            addr = $1
            while (length(addr) < 16) addr = "0" addr
            if ((addr "") <= (a "")) {
                sym = $3
                for (i = 4; i <= NF; i++) sym = sym " " $i
                line = addr " " sym
            } else {
                exit
            }
        }
        END { if (line != "") print line }
    ' "$SYMS")
    if [ -z "$found" ]; then
        printf '?'
        return
    fi
    sym_addr=${found%% *}
    sym=${found#* }
    # Shell arithmetic is not portable here: dash clamps hex literals above
    # 2^63-1 to LLONG_MAX, and kernel addresses are above that. Do both the
    # subtraction and the formatting in Python.
    off_hex=$(python3 - "$hex" "$sym_addr" <<'PY'
import sys
print(f"{int(sys.argv[1], 16) - int(sys.argv[2], 16):x}")
PY
)
    annot="$sym+0x$off_hex"
    if [ -n "$ADDR2LINE" ]; then
        loc=$("$ADDR2LINE" -e "$ELF" -f -C "0x$hex" 2>/dev/null | tail -n 1 || true)
        case $loc in
            ''|'??:0'|'??:?'|'0:0') ;;
            *) annot="$annot ($loc)" ;;
        esac
    fi
    printf '%s' "$annot"
}

adjust_for_return() {
    hex=$(printf '%s' "$1" | sed 's/^0[xX]//' | tr 'A-F' 'a-f')
    python3 - "$hex" <<'PY'
import sys
print(f"0x{int(sys.argv[1], 16) - 1:016x}")
PY
}

annotate() {
    line=$1
    addr=$2
    printf '%s  -> %s\n' "$line" "$(symbol_for "$addr")"
}

if [ -n "$LOG" ]; then
    exec 3<"$LOG"
else
    exec 3<&0
fi
fault_kind=
while IFS= read -r line <&3; do
    case $line in
        'KERNEL PANIC'*) fault_kind=panic ;;
        'EXCEPTION'*) fault_kind=exception ;;
        'process: fault'*) fault_kind=user ;;
    esac
    addr=
    kind=
    num=
    case $line in
        '  bt #'*)
            kind=bt
            num=$(printf '%s\n' "$line" | sed -n 's/.*#[0-9][0-9]* .*/&/p' | sed 's/.*#\([0-9][0-9]*\).*/\1/')
            addr=$(printf '%s\n' "$line" | sed -n 's/.*#[0-9][0-9]* \(0x[0-9a-fA-F]*\).*/\1/p')
            ;;
        '  ubt #'*)
            kind=ubt
            num=$(printf '%s\n' "$line" | sed -n 's/.*#[0-9][0-9]* .*/&/p' | sed 's/.*#\([0-9][0-9]*\).*/\1/')
            addr=$(printf '%s\n' "$line" | sed -n 's/.*#[0-9][0-9]* \(0x[0-9a-fA-F]*\).*/\1/p')
            ;;
        *'rip=0x'*)
            addr=$(printf '%s\n' "$line" | sed -n 's/.*rip=\(0x[0-9a-fA-F]*\).*/\1/p')
            ;;
    esac
    if [ -n "$addr" ]; then
        lookup=$addr
        if [ "$kind" = bt ] && [ "$num" != 0 ]; then
            lookup=$(adjust_for_return "$addr")
        elif [ "$kind" = bt ] && [ "$num" = 0 ] && [ "$fault_kind" != exception ]; then
            # Panic (or an unknown kernel stop): the handler's saved RIP is a
            # return address. An EXCEPTION's #0 is the faulting instruction.
            lookup=$(adjust_for_return "$addr")
        elif [ "$kind" = ubt ] && [ "$num" != 0 ]; then
            lookup=$(adjust_for_return "$addr")
        fi
        annotate "$line" "$lookup"
    else
        printf '%s\n' "$line"
    fi
done
