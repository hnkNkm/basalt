head -n 1 demo.txt
tail -n 1 demo.txt
sort demo.txt
mkdir /tmp/tw
wr /tmp/tw/a.txt a
mkdir /tmp/tw/s
cp -r /tmp/tw /tmp/tc
mv /tmp/tc /tmp/td
rm -r /tmp/td
rm -r /tmp/tw
wr /tmp/ts.txt b
wr -a /tmp/ts.txt a
sort /tmp/ts.txt
rm /tmp/ts.txt
touch /tmp/wtouch
rm /tmp/wtouch
wr /tmp/wteesrc tee
cat /tmp/wteesrc | tee /tmp/wtee
cat /tmp/wteesrc | tee -a /tmp/wtee
rm /tmp/wteesrc
rm /tmp/wtee
wr /tmp/wc1 abc
wr /tmp/wc2 abd
cmp /tmp/wc1 /tmp/wc2
cmp -s /tmp/wc1 /tmp/wc2
cmp -l /tmp/wc1 /tmp/wc2
rm /tmp/wc1
rm /tmp/wc2
wr /tmp/wd1 one
wr /tmp/wd2 two
diff /tmp/wd1 /tmp/wd2 > /tmp/wdiff
rm /tmp/wdiff
rm /tmp/wd1
rm /tmp/wd2
tail -n 240 tests/lines.txt > /tmp/wm512
tail -n 240 tests/lines.txt >> /tmp/wm512
head -n 32 tests/lines.txt >> /tmp/wm512
diff /tmp/wm512 /tmp/wm512 > /tmp/wmdiff
rm /tmp/wmdiff
tail -n 240 tests/lines.txt > /tmp/wm513
tail -n 240 tests/lines.txt >> /tmp/wm513
head -n 33 tests/lines.txt >> /tmp/wm513
diff /tmp/wm513 /tmp/wm513
rm /tmp/wm512 /tmp/wm513
hexdump demo.txt
find demo.txt
find tests -name '*.sh' > /tmp/wfind
rm /tmp/wfind
ps
wr /tmp/wb64 hi
base64 /tmp/wb64
base64 /tmp/wb64 > /tmp/wb64e
base64 -d /tmp/wb64e > /tmp/wb64d
cmp /tmp/wb64 /tmp/wb64d
rm /tmp/wb64 /tmp/wb64e /tmp/wb64d
cd /tmp
mkdir wtar
wr wtar/a.txt a
tar -cf w.tar wtar
tar -tf w.tar
mkdir wtmpl
cd wtmpl
tar -xf ../w.tar
cat wtar/a.txt
cd /tmp
rm -r wtmpl
rm -r wtar
rm w.tar
cd /
wr /tmp/wu a
wr -a /tmp/wu a
uniq /tmp/wu
cat /tmp/wu | uniq
rm /tmp/wu
touch /tmp/wmeta
stat /tmp/wmeta
ls -l /tmp/wmeta
ls -l /tmp
du /tmp/wmeta
du /tmp
df
rm /tmp/wmeta
