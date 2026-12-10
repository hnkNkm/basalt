head -n 2 demo.txt
tail -n 2 demo.txt
cat demo.txt | head -n 1
sort demo.txt
head nosuch
tail -n 2 efi
sort nosuch
head -n
sort big.bin
wr /tmp/s.txt b
wr -a /tmp/s.txt a
wr -a /tmp/s.txt b
sort /tmp/s.txt
rm /tmp/s.txt
head demo.txt
tail demo.txt
cat demo.txt | tail -n 2
cat demo.txt | sort
head -n 0 demo.txt
tail -n 0 demo.txt
tail -n 1000000 big.bin
tail -n 240 tests/lines.txt | wc
tail -n 240 tests/lines.txt | head -n 1
tail -n 240 tests/lines.txt | tail -n 1
tail -n 241 big.bin
sort efi
sort demo.txt extra
head -n 10 tests/nonl.txt > /tmp/nonl.head
wc < /tmp/nonl.head
tail -n 10 tests/nonl.txt > /tmp/nonl.tail
wc < /tmp/nonl.tail
rm /tmp/nonl.head
rm /tmp/nonl.tail
wr /tmp/cp1.txt alpha
cp /tmp/cp1.txt /tmp/cp2.txt
cat /tmp/cp2.txt
cp /tmp/cp1.txt /tmp/cp1.txt
cat /tmp/cp1.txt
mkdir /tmp/cpd
cp /tmp/cp1.txt /tmp/cpd
cat /tmp/cpd/cp1.txt
rm -r /tmp/cpd
rm /tmp/cp1.txt
rm /tmp/cp2.txt
mkdir cpsrc
wr cpsrc/a.txt alpha
mkdir cpsrc/sub
wr cpsrc/sub/b.txt beta
cp -r cpsrc cpr
cat cpr/a.txt
cat cpr/sub/b.txt
mkdir cpd
cp -r cpsrc cpd
cat cpd/cpsrc/sub/b.txt
cp -r cpsrc cpsrc/sub
cat cpsrc/a.txt
cp -r cpsrc cpsrc
cp -r cpsrc cpd/cpsrc
rm -r cpsrc
ls cpsrc
rm -r cpd
rm -r /
rm -r nosuch
mkdir /tmp/rms
mkdir /tmp/rms/sub
wr /tmp/rms/sub/x.txt x
rm -r /tmp/rms
ls /tmp/rms
wr /tmp/mv1.txt one
mv /tmp/mv1.txt /tmp/mv2.txt
cat /tmp/mv2.txt
ls /tmp/mv1.txt
mv /tmp/mv2.txt /tmp/mv2.txt
cat /tmp/mv2.txt
mkdir /tmp/mvd
mv /tmp/mv2.txt /tmp/mvd
cat /tmp/mvd/mv2.txt
mkdir /tmp/mvdir
wr /tmp/mvdir/a.txt dir
mv /tmp/mvdir /tmp/mvdir2
cat /tmp/mvdir2/a.txt
mv /tmp/mvdir2 /tmp/mvdir2/inside
cat /tmp/mvdir2/a.txt
mv /tmp/mvdir2 /tmp/mvbad/nosuch
cat /tmp/mvdir2/a.txt
wr mvx.txt cross
mv mvx.txt /tmp/mvx.txt
cat /tmp/mvx.txt
ls mvx.txt
rm /tmp/mvx.txt
rm -r /tmp/mvdir2
rm -r /tmp/mvd
wr case.txt keep
cp case.txt CASE.TXT
cat case.txt
mv case.txt CASE.TXT
cat case.txt
rm case.txt
mkdir casedir
wr casedir/a.txt keep
cp -r casedir CASEDIR
cat casedir/a.txt
rm -r casedir
wr /tmp/case.txt lower
cp /tmp/case.txt /tmp/CASE.txt
cat /tmp/CASE.txt
wr /tmp/CASE.txt upper
cat /tmp/case.txt
cat /tmp/CASE.txt
rm /tmp/case.txt
rm /tmp/CASE.txt
cd /tmp
mkdir aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
cd aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
mkdir bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
cd bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
mkdir ccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc
cd ccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc
mkdir ddddddddddddddddddddddddddddddddddddddddddddddddddddddd
cd ddddddddddddddddddddddddddddddddddddddddddddddddddddddd
wr abcdefghij x
cat abcdefghij
head abcdefghij
tail abcdefghij
sort abcdefghij
cp abcdefghij copyfile
cat copyfile
mv copyfile movedfile
cat movedfile
rm movedfile
mkdir dir
cp abcdefghij dir
cat dir/abcdefghij
mv abcdefghij dir
cat dir/abcdefghij
rm dir/abcdefghij
rmdir dir
mkdir src
wr src/a y
rm -r src
rm src/a
rmdir src
cd /tmp
rm -r aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
