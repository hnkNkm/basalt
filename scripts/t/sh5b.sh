# Wave 5b shell automation regression (run in fs shard warm-up + measured;
# cleans all /tmp scratch). Covers fd duplication redirections, command
# substitution, case, wait, eval and source.
cd /
# --- fd duplication redirections (2>&1 / 1>&2 / >&).
base64 nosuch 2>&1 | grep 'base64: nosuch: not found'
echo redir-pipe-$?
base64 nosuch 2>& 1 | grep 'base64: nosuch: not found'
echo redir-spaced-$?
echo redir-out > /tmp/s5b.out 2>&1
cat /tmp/s5b.out
echo redir-file-$?
base64 nosuch 2>&1 > /tmp/s5b.empty
wc < /tmp/s5b.empty
echo redir-order-$?
echo redir-stderr >&2
echo redir-stderr-$?
echo pipe-one 1>&2 | wc
echo redir-1to2-$?
echo hi 2>&x
echo redir-bad-$?
echo hi 2>&
echo redir-missing-$?
echo hi 1>&9
echo redir-bad2-$?
rm /tmp/s5b.out /tmp/s5b.empty
# --- command substitution.
echo sub-$(echo hello)
echo sub-nest-$(echo $(echo deep))
echo sub-quote-$(echo "a b")
echo sub-pipe-$(echo hi | wc -w)
echo sub-single-'$(echo no)'
x=$(echo world); echo sub-var-$x
wr /tmp/s5b.in data
echo sub-redir-$(cat /tmp/s5b.in)
s5bf() { echo fn-$1; }
echo sub-fn-$(s5bf arg)
echo sub-cd-$(cd /tmp; pwd)
pwd
z=$(false); echo sub-st-1-$?
z=$(true); echo sub-st-0-$?
false; echo sub-pair-$(echo 0)-$?
z=$(cat tests/lines.txt); echo sub-long-$?
wr /tmp/s5b.nul.b64 AA==
base64 -d /tmp/s5b.nul.b64 > /tmp/s5b.nul
z=$(cat /tmp/s5b.nul); echo sub-nul-$?
echo sub-deep-$(echo $(echo $(echo x)))
echo sh5b-sub-ok
# --- case.
case apple in
orange) echo case-orange ;;
apple) echo case-apple ;;
*) echo case-star ;;
esac
case xyz in
  a*|x) echo case-bad ;;
  x[yz]z) echo case-class ;;
esac
case '*' in
  '*') echo case-quoted ;;
  *) echo case-bad2 ;;
esac
case zzz in
  a) echo case-bad3 ;;
  *) echo case-default ;;
esac
case hello in
  (h*) echo case-paren ;;
esac
cv=outer
case x in x) cv=inner ;; esac
echo case-var-$cv
case x in y) echo case-bad4 ;; esac
echo case-nomatch-$?
case z in
  z) echo case-nosemi
esac
for c in a b; do
  case $c in
    a) echo case-loop-a ;;
    *) echo case-loop-b ;;
  esac
done
echo sh5b-case-ok
# --- wait builtin.
base64 nosuch & wait %1
echo wait-fail-$?
sleep 30 & wait %1
echo wait-job-$?
sleep 30 & wp=$!; wait $wp; echo wait-pid-$?
sleep 30 & sleep 30 & wait
echo wait-all-$?
wait 999999
echo wait-unknown-$?
echo sh5b-wait-ok
# --- eval builtin.
eval echo eval-basic
eval 'EV=7; echo eval-var-$EV'
echo eval-persist-$EV
eval 'if true; then echo eval-if; fi'
eval false
echo eval-status-$?
eval
echo eval-empty-$?
for x in 1 2 3; do
  echo eval-loop-$x
  if [ "$x" = 2 ]; then eval break; fi
done
eval 'cd /tmp'; pwd; cd /
eval "$(head -n 150 tests/lines.txt)" "$(head -n 150 tests/lines.txt)"
echo eval-long-$?
echo sh5b-eval-ok
# --- source / . builtin.
wr /tmp/s5b_src.sh SV=sourced
wr -a /tmp/s5b_src.sh 's5bfn() { echo src-fn-$1; }'
wr -a /tmp/s5b_src.sh 'echo src-line'
wr -a /tmp/s5b_src.sh 'return 4'
wr -a /tmp/s5b_src.sh 'echo src-never'
source /tmp/s5b_src.sh
echo src-status-$?
echo src-var-$SV
s5bfn hi
echo src-fn-status-$?
wr /tmp/s5b_dot.sh 'echo dot-ok; return 6'
. /tmp/s5b_dot.sh
echo dot-status-$?
source /tmp/s5b_nosuch.sh
echo src-missing-$?
wr /tmp/s5b_exit.sh 'exit 9'
wr /tmp/s5b_exit_main.sh 'source /tmp/s5b_exit.sh; echo source-after-exit'
sh /tmp/s5b_exit_main.sh
echo src-exit-status-$?
wr /tmp/s5b_self.sh 'source /tmp/s5b_self.sh'
source /tmp/s5b_self.sh
echo src-rec-$?
rm /tmp/s5b.in /tmp/s5b.nul /tmp/s5b.nul.b64
rm /tmp/s5b_src.sh /tmp/s5b_dot.sh
rm /tmp/s5b_exit.sh /tmp/s5b_exit_main.sh /tmp/s5b_self.sh
echo sh5b: ok
