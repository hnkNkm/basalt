echo one
history
!!
!1
echo '!!'
echo "!!"
echo 'a b'
echo "a b"
echo a\ b
X=hello; echo $X
echo ${X}
echo $UNSET
echo ''
echo ""
CMD=hello; $CMD
$UNSET
echo hi > $UNSET
true && echo yes
false && echo no; echo after
false || echo alt
false; echo $?
true; echo $?
echo a; echo b
echo a&&echo b
echo a||echo b
echo 'a&&b'
echo nope & && echo bad
mkdir globdir
cd globdir
wr Note.TXT note
wr a1 one
wr Mixed.txt mixed
echo m*
echo *.txt
echo a?
echo nomatch*.txt
echo '*.txt'
cd ..
echo globdir/N*.TXT
echo g*/N*.TXT
for f in globdir/*; do
  echo control: glob-$f
done
rm -r globdir
cd /tmp
mkdir gtmp
cd gtmp
wr Case.txt upper
wr case.txt lower
echo C*.txt
echo c*.txt
cd /
rm -r /tmp/gtmp
echo hi > "redir name.txt"
cat "redir name.txt"
rm "redir name.txt"
echo tail-semi;
echo tail-amp &
sleep 100
false; X=keep; echo $?
echo $abcdefghijklmnopqrstuvwxyzabcdefg
echo ${}
echo "${a b}"
true; true; true; true; true; true; true; true; true; true; true; true; true; true; true; echo s16;
true; true; true; true; true; true; true; true; true; true; true; true; true; true; true; echo a16 &
true; true; true; true; true; true; true; true; true; true; true; true; true; true; true; true; echo s17;
echo after-list17
# Comments: whole-line comments are skipped by the script reader; inline
# comments start at the beginning of an unquoted word; '#' inside words and
# quotes is literal.
# control: comment-only line must not execute
echo control: comment # trailing comment ignored
echo 'control: quote-hash#ok'
echo control: word-hash#ok
# if / elif / else / fi, nested if.
if true; then
  echo control: if-true
else
  echo control: if-else-bad
fi
if false; then
  echo control: if-false-bad
elif true; then
  echo control: elif-true
else
  echo control: elif-else-bad
fi
if false; then
  echo control: if2-bad
else
  echo control: if-else
fi
if true; then
  if false; then
    echo control: nested-bad
  else
    echo control: nested-if
  fi
fi
# Conditions and bodies use &&, ||, pipeline and redirection.
if true && true; then
  echo control: if-and
fi
if false || true; then
  echo control: if-or
fi
false || echo control: or-list
if true; then
  cat /demo.txt | grep ESP
fi
# Variables and cd persist across if/for bodies (current shell).
X=outer
if true; then
  X=inner
fi
echo control: var-$X
for X in p q r; do
  echo control: for-$X
done
echo control: forvar-$X
for Y in; do
  echo control: for-empty-bad
done
echo control: for-empty
for t in one; do
  echo control: redir-$t > /tmp/ctl.out
  cat /tmp/ctl.out
  rm /tmp/ctl.out
done
mkdir /tmp/ctlcd
cd /tmp/ctlcd
for d in 1; do
  cd /
done
pwd
rmdir /tmp/ctlcd
# while with a variable counter plus continue/break (historical grep-based
# comparison; Wave 5 also adds test/[/arithmetic below).
wr /tmp/ctl.var 1
i=1
while true; do
  echo control: while-$i
  if grep 3 /tmp/ctl.var > /dev/null; then
    break
  fi
  if grep 1 /tmp/ctl.var > /dev/null; then
    i=2
    wr /tmp/ctl.var $i
    continue
  fi
  i=3
  wr /tmp/ctl.var $i
done
rm /tmp/ctl.var
echo control: while-done-$i
# until runs while the condition is nonzero.
until false; do
  echo control: until-once
  break
done
until true; do
  echo control: until-skip-bad
done
echo control: until-done
# Nested break N / continue N.
for a in 1 2; do
  for b in x y; do
    echo control: nest-$a$b
    break 2
  done
  echo control: nest-break-bad
done
echo control: break2-done
for a in 1 2; do
  for b in x y; do
    echo control: cont-$a$b
    continue 2
  done
  echo control: cont-bad
done
echo control: continue2-done
# Unexpected keywords are syntax errors, set $?=1, and the script continues.
fi
echo control: after-fi-$?
done
echo control: after-done-$?
# --- Wave 5: test / [ builtin ------------------------------------------------
test
echo control: test-empty-$?
[ ]
echo control: test-bracket-empty-$?
test x
echo control: test-one-$?
test ""
echo control: test-one-empty-$?
test -z ""
echo control: test-z-empty-$?
test -z x
echo control: test-z-x-$?
test -n x
echo control: test-n-x-$?
test -n ""
echo control: test-n-empty-$?
test a = a
echo control: test-eq-$?
test a != b
echo control: test-ne-$?
test 5 -eq 5
echo control: test-ieq-$?
test 5 -ne 6
echo control: test-ine-$?
test -5 -lt 3
echo control: test-lt-$?
test 5 -le 5
echo control: test-le-$?
test 6 -gt 5
echo control: test-gt-$?
test 5 -ge 5
echo control: test-ge-$?
[ -f demo.txt ]
echo control: test-bracket-true-$?
test -e tests
echo control: test-e-$?
test -d tests
echo control: test-d-$?
test -f demo.txt
echo control: test-f-$?
test -s demo.txt
echo control: test-s-$?
test -f tests
echo control: test-f-dir-$?
test -e nosuch
echo control: test-e-missing-$?
test -s tests
echo control: test-s-dir-$?
test ! -e nosuch
echo control: test-not-$?
test 1 -eq 1 -a 2 -eq 2
echo control: test-and-$?
test 1 -eq 1 -o 2 -eq 3
echo control: test-or-$?
test ! 1 -eq 2 -a 3 -eq 3
echo control: test-prec-$?
test '(' 1 -eq 2 -o 2 -eq 2 ')' -a ! -z x
echo control: test-paren-$?
test 1 -eq x
echo control: test-badnum-$?
test x =
echo control: test-syntax-$?
[ x = x
echo control: test-missingbr-$?
if test 2 -gt 1 -a -f demo.txt; then
  echo control: test-if
fi
# --- Wave 5: arithmetic expansion $((...)) ----------------------------------
echo control: arith-mul-$((1+2*3))
echo control: arith-paren-$(((1+2)*3))
echo control: arith-unary-$((-5+2))
echo control: arith-plus-$((+5))
x=3
y=$((x+1))
echo control: arith-var-$y-$x
echo control: arith-div-$((10/3))-$((10%3))
echo control: arith-cmp-$((1<2))-$((2<=2))-$((2>3))-$((3>=3))-$((2==2))-$((2!=2))
echo control: arith-log-$((1 && 0))-$((1 || 0))-$((!0))-$((!5))
echo control: arith-bit-$((1 << 4))-$((20 >> 2))-$((6 & 3))-$((6 | 1))-$((6 ^ 3))
echo control: arith-quoted-"$((2+3))"
echo control: arith-single-'$((2+3))'
echo control: arith-unset-$((missingvar + 7))
e=
echo control: arith-empty-$((e + 4))
echo control: arith-status-$((1 == 1))
i=0
while [ "$i" -lt 3 ]; do
  echo control: arith-while-$i
  i=$((i+1))
done
echo control: arith-while-done-$i
for z in a b c; do
  i=$((i+1))
done
echo control: arith-for-done-$i
false; echo control: arith-status1-$?
true; echo control: arith-status0-$?
x=9
x=$((1/0))
echo control: arith-divzero-$?
echo control: arith-x-$x
echo $((1%0))
echo control: arith-modzero-$?
v=abc
echo $((v+1))
echo control: arith-badvar-$?
echo $((1+))
echo control: arith-syntax-$?
echo $((1+2)
echo control: arith-missing-$?
# --- Wave 5: functions, positional params, return ----------------------------
inner() {
  echo control: inner-$0-$1-$2-$#
  echo control: inner-redir > /tmp/ctl.out
  cat /tmp/ctl.out
  rm /tmp/ctl.out
  return 7
}
badfn() {
  echo $((1/0))
}
loopfn() {
  echo control: loopfn-$0-$1-$#
  if [ "$1" = break ]; then
    break
  fi
  if [ "$1" = cont ]; then
    continue
  fi
}
outer() {
  echo control: outer-before-$0-$1-$#
  inner x y
  r=$?
  echo control: outer-mid-$r-$1
  badfn
  b=$?
  echo control: outer-bad-$b-$1
  for z in a b; do
    loopfn break
    echo control: outer-break-bad
  done
  echo control: outer-after-$0-$1-$#-$r
  return 3
}
mathfn() {
  total=0
  for n in $1 $2 $3; do
    total=$((total + n))
  done
  echo control: func-math-s-$total
  i=0
  while [ "$i" -lt 2 ]; do
    i=$((i+1))
  done
  echo control: func-math-w-$i
  if [ $((total % 2)) -eq 0 ]; then
    echo control: func-math-even
  else
    echo control: func-math-odd
  fi
  echo control: func-math-args-$#-$0
}
outer A
echo control: func-outer-status-$?
echo control: func-top-pos-$#-$0
for z in 1 2 3; do
  loopfn cont
  echo control: func-cont-bad-$z
done
echo control: func-cont-done-$#
mathfn 1 2 3
rec() { rec; }
rec
echo control: func-rec-status-$?
hello() { echo control: func-hello-$#; }
hello
hello A B
f() echo bad
echo control: func-baddef-$?
test() { echo control: func-test-$0-$1-$#; }
test -e nosuch
echo control: func-test-status-$?
echo control: ok
echo shell: glob/quote ok
echo config: $CONFIG
