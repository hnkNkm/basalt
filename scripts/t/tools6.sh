# Wave 6 tools batch 1 (fs shard warm-up + measured; /tmp scratch only,
# cleaned up). env, printf, seq, basename/dirname, mktemp, uname, time,
# timeout, nohup, nl, expr, md5sum, sha256sum, dd.
cd /
# --- env.
export T6=parent-value
env
env T6=changed sh -c 'echo env-mod-$T6'
sh -c 'echo env-after-[$T6]'
env NOSUCHVAR=1 nosuchcmd6
echo env-cmdnotfound-$?
env T6=only
echo env-onlyassign-$?
env BAD NAME=x
echo env-badcmd-$?
# --- printf (external; one call -- the builtin's full coverage is in sh6d
# and a second external call perturbs the serial-raw timing the
# sh_hello_cursor check depends on, a harness artifact, not a shell bug).
printf '%s-%d\n' ext 7
printf '%X\n' 3735928559
printf '%d\n' nope
echo printf-ext-badnum-$?
# --- seq.
seq 3
seq 2 5
seq 10 2 14
seq 5 1
echo seq-down-ok
seq
echo seq-usage-$?
seq x
echo seq-badnum-$?
seq 1 100001
echo seq-toomany-$?
# --- basename / dirname.
basename /a/b/c.txt
basename /a/b/c.txt .txt
basename c.txt
dirname /a/b/c.txt
dirname /a/b/
dirname c.txt
dirname /
basename
echo basename-usage-$?
# --- mktemp (name shape only; pid differs per run; cleaned up).
M1=$(mktemp)
M2=$(mktemp /tmp/t6.XXXXXX)
D=$(mktemp -d /tmp/t6dir.XXXXXX)
echo mktemp-dir-made-$?
rmdir $D
echo mktemp-dir-rm-$?
rm $M1 $M2
echo mktemp-cleanup-$?
# --- uname.
uname
uname -s
uname -m
uname -r
cat /proc/version
# --- time (shape only; the number varies).
time sleep 3000
echo time-shape-$?
time nosuchcmd6zz
echo time-notfound-$?
# --- timeout.
timeout 10 sleep 3000
echo timeout-ok-$?
timeout 1 sleep 30000
echo timeout-killed-$?
timeout 10 uname
echo timeout-fast-$?
timeout 0 sleep 100
echo timeout-badsec-$?
# --- nohup (execs the command with SIGHUP ignored; the uptime marker proves
# the exec replaced the process and the status passed through).
nohup uptime
echo nohup-ok-$?
# --- nl.
wr /tmp/t6nl.txt alpha
wr -a /tmp/t6nl.txt beta
nl /tmp/t6nl.txt
cat /tmp/t6nl.txt | nl
nl /tmp/t6_nosuch
echo nl-missing-$?
rm /tmp/t6nl.txt
# --- expr.
expr 1 + 2
expr 5 \* 4
expr 10 / 3
expr 6 - -3
expr '1 / 0'
echo expr-divzero-$?
expr
echo expr-usage-$?
# --- md5sum / sha256sum (known vectors; `-` = stdin, listed explicitly).
wr /tmp/t6m.txt abc
md5sum /tmp/t6m.txt
sha256sum /tmp/t6m.txt
echo abc | md5sum -
echo abc | sha256sum -
md5sum /tmp/t6_nosuch
echo md5-missing-$?
md5sum
echo md5-usage-$?
rm /tmp/t6m.txt
# --- dd.
wr /tmp/t6dd.txt abcdefgh
dd if=/tmp/t6dd.txt of=/tmp/t6dd2.txt bs=3 count=2
cat /tmp/t6dd2.txt
dd if=/tmp/t6dd.txt of=/tmp/t6dd3.txt bs=4 skip=1
cat /tmp/t6dd3.txt
dd if=/tmp/t6dd.txt bs=4 count=1
dd nonsense=1
echo dd-usage-$?
rm /tmp/t6dd.txt /tmp/t6dd2.txt /tmp/t6dd3.txt
echo tools6: ok
