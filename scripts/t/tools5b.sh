# Wave 5b text-tool regression (fs shard warm-up + measured; /tmp scratch
# only, cleaned up section by section to stay within tmpfs's 16 inodes).
cd /
# --- cut.
wr /tmp/t5b.txt alpha:beta:gamma
wr -a /tmp/t5b.txt one:two
wr -a /tmp/t5b.txt noseparator
cut -d : -f 2 /tmp/t5b.txt
cut -d: -f 1,3 /tmp/t5b.txt
cut -d : -f 2- /tmp/t5b.txt
cut -c 1-5 /tmp/t5b.txt
cat /tmp/t5b.txt | cut -d : -f 1
wr /tmp/t5b.jp 日本語abc
cut -c 2-4 /tmp/t5b.jp
cut -c 1-2 tests/nonl.txt > /tmp/t5b.cut
wc < /tmp/t5b.cut
cut /tmp/t5b.txt
echo cut-usage-$?
cut -d :: -f 1 /tmp/t5b.txt
echo cut-delim-$?
cut -d : -f nope /tmp/t5b.txt
echo cut-list-$?
cut -d : -f 1 /tmp/t5b_nosuch
echo cut-missing-$?
rm /tmp/t5b.cut
# --- tr.
wr /tmp/t5b.tr 'hello world'
tr a-z A-Z < /tmp/t5b.tr
tr -d ' ' < /tmp/t5b.tr
tr -s l < /tmp/t5b.tr
wr /tmp/t5b.tr2 aabbcc
tr -s 'a-c' 'x-z' < /tmp/t5b.tr2
wr /tmp/t5b.tr3 a1b22c333
tr -ds '0-9' a < /tmp/t5b.tr3
wr /tmp/t5b.tr4 abc123
tr -d '[:digit:]' < /tmp/t5b.tr4
tr
echo tr-usage-$?
tr a
echo tr-args-$?
tr -d
echo tr-dargs-$?
tr 'z-a' b < /tmp/t5b.tr
echo tr-range-$?
tr -d '[:bogus:]' < /tmp/t5b.tr
echo tr-class-$?
rm /tmp/t5b.tr /tmp/t5b.tr2 /tmp/t5b.tr3 /tmp/t5b.tr4
# --- xargs.
wr /tmp/t5b.x1 foo
wr -a /tmp/t5b.x2 bar
echo /tmp/t5b.x1 | xargs cat
echo /tmp/t5b.x1 /tmp/t5b.x2 | xargs wc -l
echo /tmp/t5b.x1 /tmp/t5b.x2 | xargs -n 1 wc -l
wr /tmp/t5b.list /tmp/t5b.x1
wr -a /tmp/t5b.list /tmp/t5b.x2
cat /tmp/t5b.list | xargs -I{} wc -l {}
wr "/tmp/t5b sp" spaced-ok
echo "'/tmp/t5b sp'" | xargs cat
wr /tmp/t5b.z.b64 L3RtcC90NWIueDEAL3RtcC90NWIueDIA
base64 -d /tmp/t5b.z.b64 > /tmp/t5b.z
xargs -0 cat < /tmp/t5b.z
echo /tmp/t5b.x1 | xargs grep zzz
echo xargs-fail-$?
echo hi | xargs
echo xargs-nocmd-$?
echo a | xargs nosuch
echo xargs-nf-$?
echo "'a" | xargs cat
echo xargs-quote-$?
rm /tmp/t5b.x1 /tmp/t5b.x2 /tmp/t5b.list /tmp/t5b.z /tmp/t5b.z.b64 "/tmp/t5b sp"
# --- sed.
wr /tmp/t5b.sed one
wr -a /tmp/t5b.sed two
wr -a /tmp/t5b.sed three
wr -a /tmp/t5b.sed four
sed -n '2p' /tmp/t5b.sed
sed -n '$p' /tmp/t5b.sed
sed '/three/d' /tmp/t5b.sed
sed -n '/o/p' /tmp/t5b.sed
sed 's/o/0/' /tmp/t5b.sed
sed 's/e/E/g' /tmp/t5b.sed
sed 's/two/[&]/' /tmp/t5b.sed
sed -n -e '1p' -e '3p' /tmp/t5b.sed
sed '2q' /tmp/t5b.sed
cat /tmp/t5b.sed | sed -n '2p'
wr /tmp/t5b.sed2 abc9def
sed -E 's/([a-z]+)([0-9]+)([a-z]+)/\3-\2-\1/' /tmp/t5b.sed2
wr /tmp/t5b.sed3 left:right
sed 's/\([a-z]*\):\([a-z]*\)/\2=\1/' /tmp/t5b.sed3
sed -n '$p' /tmp/t5b.sed /tmp/t5b.sed2
cp /tmp/t5b.sed /tmp/t5b.inplace
sed -i 's/one/ONE/' /tmp/t5b.inplace
cat /tmp/t5b.inplace
sed 's/a/b/' /tmp/t5b_nosuch
echo sed-missing-$?
sed x /tmp/t5b.sed
echo sed-script-$?
sed 's/[/x/' /tmp/t5b.sed
echo sed-regex-$?
rm /tmp/t5b.sed /tmp/t5b.sed2 /tmp/t5b.sed3 /tmp/t5b.inplace
# --- sort options.
wr /tmp/t5b.sort b
wr -a /tmp/t5b.sort a
wr -a /tmp/t5b.sort c
wr -a /tmp/t5b.sort a
sort -u /tmp/t5b.sort
sort -r /tmp/t5b.sort
rm /tmp/t5b.sort
wr /tmp/t5b.num 10
wr -a /tmp/t5b.num 2
wr -a /tmp/t5b.num -1
wr -a /tmp/t5b.num abc
sort -n /tmp/t5b.num
sort -nr /tmp/t5b.num
rm /tmp/t5b.num
# --- wc options.
wc -l /tmp/t5b.txt
wc -c /tmp/t5b.txt
wc -m /tmp/t5b.jp
wc -lm /tmp/t5b.jp
echo hello | wc -m
rm /tmp/t5b.txt /tmp/t5b.jp
# --- find options.
mkdir /tmp/t5b.find
mkdir /tmp/t5b.find/sub
wr /tmp/t5b.find/a.txt a
wr /tmp/t5b.find/sub/b.txt b
find /tmp/t5b.find -type f | sort
find /tmp/t5b.find -type d | sort
find /tmp/t5b.find -maxdepth 1 | sort
find /tmp/t5b.find -maxdepth 1 -type d | sort
rm /tmp/t5b.find/a.txt /tmp/t5b.find/sub/b.txt
rmdir /tmp/t5b.find/sub
rmdir /tmp/t5b.find
# --- head/tail -c.
head -c 5 demo.txt | wc
tail -c 6 demo.txt | wc
head -c 2 tests/nonl.txt | wc
tail -c 4 tests/nonl.txt | wc
tail -c 100000 big.bin
echo tail-c-$?
head -c
echo head-c-usage-$?
# --- grep regex.
wr /tmp/t5b.g apple 123
wr -a /tmp/t5b.g 'Banana 45'
wr -a /tmp/t5b.g cherry
wr -a /tmp/t5b.g no digits
wr -a /tmp/t5b.g APPLE
wr /tmp/t5b.g2 apple 456
grep -E '^[A-Z][a-z]+ [0-9]+$' /tmp/t5b.g
grep -n apple /tmp/t5b.g
grep -i -n apple /tmp/t5b.g
grep -c -i e /tmp/t5b.g
grep -v '[0-9]' /tmp/t5b.g
grep -q apple /tmp/t5b.g
echo grep-q-$?
grep -q zzz /tmp/t5b.g
echo grep-q0-$?
grep '^B.*a' /tmp/t5b.g
grep 'e.*y$' /tmp/t5b.g
grep '^\(Banana\|apple\)' /tmp/t5b.g
grep -n apple /tmp/t5b.g /tmp/t5b.g2
grep -F 'no digits' /tmp/t5b.g
grep -F 'a.*e' /tmp/t5b.g
echo grep-fixed-$?
echo abc | grep -E 'b+'
grep apple /tmp/t5b_nosuch
echo grep-missing-$?
grep '[' /tmp/t5b.g
echo grep-regex-$?
rm /tmp/t5b.g /tmp/t5b.g2
echo tools5b: ok
