# Wave 6d here-document/glob-class/kill%/history-search/PS1/printf
# regression (fs shard warm-up + measured; /tmp scratch only, cleaned up).
cd /
# --- here-document.
cat << EOF
hd-line-one
hd-$USER-mark
EOF
HDX=expanded
cat << EOF
hd-expand-$HDX
EOF
cat << 'EOF'
hd-literal-$HDX
EOF
cat << EOF | wc
hd-pipe-line
EOF
read HDV << EOF
hd-read-value
EOF
echo hd-read-[$HDV]
sh -c 'cat << EOF
hd-shc-line
EOF'
# two heredocs on one line feed one concatenated stream (documented limit).
cat << A << B
first-body
A
second-body
B
# quoted tag: no expansion, `$` literal.
cat << 'Q'
hd-quoted-$notvar
Q
# --- glob bracket classes.
mkdir /tmp/hd6
cd /tmp/hd6
wr a1.txt one
wr b2.txt two
wr c3.txt three
echo [ab]*.txt
echo [!a-c]??.txt
echo [a-c][123].txt
echo '[a-c]*'
echo q[.txt
cd /
rm -r /tmp/hd6
# --- kill %N (builtin).
sleep 60 &
kill %1
echo kill-job-$?
sleep 60 &
kill -TERM %2
echo kill-sig-$?
kill %99
echo kill-nojob-$?
kill notapid
echo kill-badpid-$?
# --- history search (the script's own history ring).
echo hist-line-a
echo hist-line-b
!echo
echo hd-hist-prefix-$?
sh -c '! true; echo hd-neg-plain'
!echo
echo hd-negb-after
# --- PS1 (default stays exactly `$ `; a set PS1 expands $NAME/$?).
PS1=X-$?-ok
unset PS1
# --- printf builtin.
printf 'pf-%s-%d\n' val 42
printf '%x %X\n' 255 255
printf 'pf-%c-%c\n' ab cd
printf 'pf-%%\n'
printf 'pf-tab[\t]nl[\n]end\n'
printf '%d\n' notanumber
echo pf-badnum-$?
printf '%q\n' x
echo pf-badconv-$?
printf
echo pf-usage-$?
echo sh6d: ok
