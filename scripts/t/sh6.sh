# Wave 6 shell environment regression (fs shard warm-up + measured; /tmp
# scratch only, cleaned up). Covers the environment import/export/unset,
# PATH search, cd HOME, positional parameters of scripts/`sh -c`/source and
# shift.
cd /
# --- import + export round trip through a child sh.
export E2A=fromparent
sh -c 'echo env-child-$E2A'
sh -c 'echo env-missing-[$E2B]'
E2A=later
sh -c 'echo env-reexport-$E2A'
export E2B=second
sh -c 'echo env-second-$E2B'
unset E2B
sh -c 'echo env-unset-[$E2B]'
unset NOSUCHVAR
echo env-unset-missing-$?
# export of an existing plain variable keeps its value.
V=keep
export V
sh -c 'echo env-plain-$V'
# a bare export of an unknown name becomes an empty exported variable.
export E2C
sh -c 'echo env-bare-[$E2C]'
# errors.
export
echo env-usage-$?
export 1bad=x
echo env-badname-$?
unset 1bad
echo unset-badname-$?
# --- PATH search.
export PATH=/bin
echo path-direct-$?
sh -c 'echo path-child-ok'
export PATH=/nonexistent
sh -c 'echo path-fallback-ok'
unset PATH
echo path-unset-ok
# --- cd HOME.
export HOME=/tmp
cd
pwd
echo cd-home-$?
cd /nonexistent-home
echo cd-bad-$?
unset HOME
cd
pwd
echo cd-nohome-/$?
# --- script positional parameters.
wr /tmp/s6_pos.sh 'echo pos-a-$1-$2-$#'
wr -a /tmp/s6_pos.sh 'echo pos-b-$0'
sh /tmp/s6_pos.sh one two
# --- sh -c positional parameters.
sh -c 'echo cmd-a-$1-$2' sh x y
sh -c 'echo cmd-b-$0' myname
sh -c 'echo cmd-c-$#'
sh -c
echo cmd-usage-$?
# --- source positional parameters.
wr /tmp/s6_src.sh 'echo src-$1-$#'
source /tmp/s6_src.sh sarg1 sarg2
echo src-after-$1-$#
. /tmp/s6_src.sh dotarg
echo dot-after-$1-$#
# --- shift.
f6() {
  echo shift-in-$1-$2-$#
  shift
  echo shift-one-$1-$2-$#
  shift 2
  echo shift-two-$1-$2-$#
}
f6 a b c d
echo shift-none-args-$?
sh -c 'shift; echo shift-empty-$?'
sh -c 'shift 2; echo shift-none-$1'
sh -c 'shift 0; echo shift-zero-$?'
sh -c 'shift x; echo shift-bad-$?'
rm /tmp/s6_pos.sh /tmp/s6_src.sh
echo sh6: ok
