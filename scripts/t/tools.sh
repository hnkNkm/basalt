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
# FAT cross-directory and directory renames through mv (rename is tried
# first; the compatibility marker stays the same).
mkdir rmv rdst
wr rmv/a.txt mvx
mv rmv/a.txt rdst/b.txt
cat rdst/b.txt
ls rmv/a.txt
mv rmv rdst/movedd
rm -r rdst
ls rmv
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
cd /
touch /tmp/mtouch
ls /tmp/mtouch
wr /tmp/mkeep abc
touch /tmp/mkeep
cat /tmp/mkeep
ls /tmp/mkeep
mkdir /tmp/mdir
touch /tmp/mdir
touch
rm /tmp/mtouch
rm /tmp/mkeep
rmdir /tmp/mdir
wr /tmp/mteesrc hello tee
cat /tmp/mteesrc | tee /tmp/mtee1
cat /tmp/mtee1
cat /tmp/mteesrc | tee -a /tmp/mtee1
cat /tmp/mtee1
cat /tmp/mteesrc | tee efi
rm /tmp/mteesrc
rm /tmp/mtee1
wr /tmp/mc1 abc
wr /tmp/mc2 abx
wr /tmp/mc3 abc
wr -a /tmp/mc3 d
cmp /tmp/mc1 /tmp/mc1
cmp /tmp/mc1 /tmp/mc2
cmp -s /tmp/mc1 /tmp/mc2
cmp -l /tmp/mc1 /tmp/mc2
cmp /tmp/mc1 /tmp/mc3
cmp /tmp/mc1 /tmp/mnosuch
cmp /tmp/mc1
rm /tmp/mc1 /tmp/mc2 /tmp/mc3
wr /tmp/md1 alpha
wr -a /tmp/md1 beta
wr /tmp/md2 alpha
wr -a /tmp/md2 gamma
cp /tmp/md1 /tmp/md3
diff /tmp/md1 /tmp/md3
echo 2c2 > /tmp/mdexp
echo '< beta' >> /tmp/mdexp
echo '> gamma' >> /tmp/mdexp
diff /tmp/md1 /tmp/md2 > /tmp/mdout
cmp /tmp/mdout /tmp/mdexp
diff /tmp/mnosuch /tmp/md1
diff efi /tmp/md1
diff /tmp/md1
tail -n 240 tests/lines.txt > /tmp/m512
tail -n 240 tests/lines.txt >> /tmp/m512
head -n 32 tests/lines.txt >> /tmp/m512
diff /tmp/m512 /tmp/m512
head -n 511 /tmp/m512 > /tmp/m512b
echo changed >> /tmp/m512b
echo 512c512 > /tmp/mdexp512
echo '< line 32' >> /tmp/mdexp512
echo '> changed' >> /tmp/mdexp512
diff /tmp/m512 /tmp/m512b > /tmp/mdout512
cmp /tmp/mdout512 /tmp/mdexp512
tail -n 240 tests/lines.txt > /tmp/m513
tail -n 240 tests/lines.txt >> /tmp/m513
head -n 33 tests/lines.txt >> /tmp/m513
diff /tmp/m513 /tmp/m513
rm /tmp/md1 /tmp/md2 /tmp/md3 /tmp/mdexp /tmp/mdout
rm /tmp/m512 /tmp/m512b /tmp/m513 /tmp/mdexp512 /tmp/mdout512
wr /tmp/mhx ABC
hexdump /tmp/mhx
hexdump -C /tmp/mhx
cat /tmp/mhx | hexdump
hexdump /tmp/mnosuch
hexdump efi
hexdump -C /tmp/mhx extra
rm /tmp/mhx
mkdir /tmp/mft
mkdir /tmp/mft/sub
wr /tmp/mft/a.txt a
wr /tmp/mft/b.txt b
wr /tmp/mft/sub/c.txt c
find /tmp/mft | sort
find /tmp/mft -name '*.txt' | sort
find /tmp/mft -name 'b.txt'
find /tmp/mft/a.txt
find /tmp/mnosuch
find -name
rm -r /tmp/mft
ps
wr /tmp/mb64 hi
base64 /tmp/mb64
cat /tmp/mb64 | base64
base64 -w 0 /tmp/mb64 | wc
base64 /tmp/mb64 > /tmp/mb64e
base64 -d /tmp/mb64e > /tmp/mb64d
cmp /tmp/mb64 /tmp/mb64d
cat /tmp/mb64e | base64 -d
wr /tmp/mbad invalid
base64 -d /tmp/mbad
base64 /tmp/mnosuch
base64 efi
base64 -w
rm /tmp/mb64 /tmp/mb64e /tmp/mb64d /tmp/mbad
cd /tmp
mkdir mtsrc
wr mtsrc/a.txt alpha
mkdir mtsrc/sub
wr mtsrc/sub/b.txt beta
tar -cf mt.tar mtsrc
tar -tf mt.tar
mkdir mtx
cd mtx
tar -xf ../mt.tar
cat mtsrc/a.txt
cat mtsrc/sub/b.txt
cmp ../mtsrc/a.txt mtsrc/a.txt
cmp ../mtsrc/sub/b.txt mtsrc/sub/b.txt
cd /tmp
rm -r mtx
wr mnot.tar hello
tar -tf mnot.tar
tar -tf mtnosuch
tar -cf mbad.tar mtnosuch
tar -cf mroot.tar /
wr /tmp/mabs.b64 L2V2aWwudHh0AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAADAwMDA2NDQAMDAwMDAwMAAwMDAwMDAwADAwMD
wr -a /tmp/mabs.b64 AwMDAwMDAwADAwMDAwMDAwMDAwADAwNzUxMgAgMAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA
wr -a /tmp/mabs.b64 AAB1c3RhcgAwMAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA
wr -a /tmp/mabs.b64 AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA
wr -a /tmp/mabs.b64 AAA=
base64 -d /tmp/mabs.b64 > /tmp/mabs.tar
tar -xf /tmp/mabs.tar
wr /tmp/mevil.b64 Li4vZXZpbC50eHQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAADAwMDA2NDQAMDAwMDAwMAAwMDAwMDAwADAwMD
wr -a /tmp/mevil.b64 AwMDAwMDAwADAwMDAwMDAwMDAwADAwNzY0NgAgMAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA
wr -a /tmp/mevil.b64 AAB1c3RhcgAwMAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA
wr -a /tmp/mevil.b64 AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA
wr -a /tmp/mevil.b64 AAA=
base64 -d /tmp/mevil.b64 > /tmp/mevil.tar
tar -xf /tmp/mevil.tar
cd /tmp
rm -r mtsrc
rm mt.tar mnot.tar mbad.tar mroot.tar mabs.b64 mabs.tar mevil.b64 mevil.tar
cd /
wr /tmp/mu.txt a
wr -a /tmp/mu.txt a
wr -a /tmp/mu.txt b
wr -a /tmp/mu.txt a
uniq /tmp/mu.txt
cat /tmp/mu.txt | uniq
uniq < /tmp/mu.txt
uniq /tmp/mnosuch
uniq efi
uniq a b
rm /tmp/mu.txt

# --- Wave 3: metadata (statx/utime), ls -l, stat, df, du and atomic writes.
date -s 1709210096
wr modmeta.txt abc
stat modmeta.txt
ls -l modmeta.txt
date -s 1709210110
touch modmeta.txt
stat modmeta.txt
cat modmeta.txt
rm modmeta.txt
stat /tmp
stat /dev/null
stat nosuch
stat
wr /tmp/meta abc
stat /tmp/meta
ls -l /tmp/meta
ls -l /tmp
touch /tmp/meta
cat /tmp/meta
rm /tmp/meta
mkdir /tmp/du
wr /tmp/du/a.txt a
wr /tmp/du/b.txt b
mkdir /tmp/du/sub
wr /tmp/du/sub/c.txt c
ls -l /tmp/du
du /tmp/du
du /tmp/du/a.txt
du /tmp/mnosuch
du a b
rm -r /tmp/du
mkdir dudir
wr dudir/a.txt abc
du dudir
rm -r dudir
df
wr dfprobe.txt x
df
rm dfprobe.txt
df
cp demo.txt atomic.txt
cmp demo.txt atomic.txt
ls atomic.txt.tmp
rm atomic.txt
wr /tmp/keep.bin old
cp big.bin /tmp/keep.bin
cat /tmp/keep.bin
ls /tmp/keep.bin.tmp
rm /tmp/keep.bin
wr mvdst.txt old
wr mvsrc.txt new
mv mvsrc.txt mvdst.txt
cat mvdst.txt
ls mvsrc.txt
rm mvdst.txt
cd /tmp
mkdir mta
wr mta/a.txt new
tar -cf mta.tar mta
mkdir mtx2
mkdir mtx2/mta
wr mtx2/mta/a.txt old
cd mtx2
tar -xf ../mta.tar
cat mta/a.txt
ls mta/a.txt.tmp
cd /tmp
rm -r mtx2 mta
rm mta.tar
cd /
tar -cf halftar.tar half.txt
cd /tmp
wr /tmp/half.txt old
tar -xf /halftar.tar
cat /tmp/half.txt
ls /tmp/half.txt.tmp
cd /
rm halftar.tar
rm /tmp/half.txt
cd /
