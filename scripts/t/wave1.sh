# Wave 1 shell UX regression: 2>/2>> stderr redirection (attached and spaced,
# external/builtin/functions, per-stage pipeline), forked pipeline stages for
# builtins/functions, and child-only side effects. Cleans up /tmp scratch.
base64 nosuch 2> /tmp/w1.err
echo w1-stderr-status-$?
cat /tmp/w1.err
base64 nosuch 2>>/tmp/w1.err
cat /tmp/w1.err
base64 nosuch 2>/tmp/w1.err2 > /tmp/w1.out
cat /tmp/w1.out
cat /tmp/w1.err2
echo w1-builtin-stderr 2> /tmp/w1.err3
wc /tmp/w1.err3
rm /tmp/w1.err /tmp/w1.err2 /tmp/w1.err3 /tmp/w1.out
echo hello | grep hello
echo hello | wc
echo a b c | wc
echo hello | grep hello | wc
wr /tmp/w1.f hello
cat /tmp/w1.f | wc
rm /tmp/w1.f
echo hi | grep missing
echo w1-pipe-fail-$?
f1() {
  echo w1-func-pipe
}
f1 | grep w1-func-pipe
f2() {
  grep w1-func-cat
}
echo w1-func-cat | f2
f3() {
  base64 nosuch
}
f3 2> /tmp/w1.fe
cat /tmp/w1.fe
rm /tmp/w1.fe
vset() {
  W1V=child
}
echo x | vset
echo w1-var-$W1V
mkdir /tmp/w1cd
cd /tmp/w1cd
cd / | true
pwd > /tmp/w1.pwd
cat /tmp/w1.pwd
rm /tmp/w1.pwd
cd /
rmdir /tmp/w1cd
base64 nosuch 2> /tmp/w1.pe | wc
cat /tmp/w1.pe
rm /tmp/w1.pe
echo hello | base64 nosuch 2> /tmp/w1.pe2
cat /tmp/w1.pe2
rm /tmp/w1.pe2
echo w1: ok
