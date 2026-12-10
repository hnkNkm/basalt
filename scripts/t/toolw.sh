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
