# Wave 6c trap/set regression (fs shard warm-up + measured; /tmp scratch
# only, cleaned up). trap fires at the next command boundary after the
# signal; set -e/-x/-u; EXIT trap runs at shell exit.
cd /
# --- trap: USR1 delivered to this shell runs at the next boundary.
trap 'echo trap-usr1-ran' USR1
P=$(pid)
kill -USR1 $P
echo trap-after-boundary
trap 'echo trap-alrm-ran' 14
kill -ALRM $P
echo trap-alrm-boundary
# trap list shows both armed traps.
trap
# disarm and list again.
trap - USR1 ALRM
trap
# bad signal name.
trap 'echo never' NOSUCHSIG
echo trap-badsig-$?
trap
echo trap-usage-$?
# --- EXIT trap (sh -c child exits after running it).
sh -c "trap 'echo trap-exit-ran' EXIT; true"
sh -c "trap 'echo trap-exit-code' EXIT; exit 3"
# trap - EXIT disarms.
sh -c "trap 'echo trap-exit-never' EXIT; trap - EXIT; true"
# --- set with no arguments prints the option state.
set
set -u
echo set-u-armed
set +u
set
set -x
echo set-x-line
set +x
echo set-x-off
set -eu
set
set +e +u
set
set -z
echo set-badopt-$?
# --- set -e exits on failure (through sh -c children).
sh -c 'set -e; true; echo e-never-after; false; echo e-never'
echo e-status-$?
sh -c 'set -e; false || echo e-or-ok'
sh -c 'set -e; if false; then echo e-if-never; fi; echo e-if-ok'
sh -c 'set -e; ! false; echo e-neg-ok'
sh -c 'set -e; while false; do echo e-while-never; done; echo e-while-ok'
# --- set -u rejects undefined variables.
sh -c 'set -u; echo [$NOPE6]'
echo u-status-$?
sh -c 'set -u; V6=ok; echo u-defined-$V6'
sh -c 'set -u; echo u-pos-[$1]' sh
echo sh6c: ok
