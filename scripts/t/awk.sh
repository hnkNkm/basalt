# Wave 6 awk minimal regression (fs shard warm-up + measured; /tmp scratch
# only, cleaned up). Uses /jp.txt for UTF-8 passthrough.
cd /
printf 'one two three\nalpha beta\n' > /tmp/tawk1.txt
awk '{ print $2 }' /tmp/tawk1.txt
awk '{ print NF ":" NR }' /tmp/tawk1.txt
printf 'a:b:c\nd:e:f\n' > /tmp/tawk2.txt
awk -F: '{ print $1 "-" $3 }' /tmp/tawk2.txt
awk -F : '{ print NF }' /tmp/tawk2.txt
awk 'BEGIN { print "begin-mark" } { print $1 } END { print "end-" NR }' /tmp/tawk1.txt
awk '/al/ { print $0 }' /tmp/tawk1.txt
awk '$1 == "one" { print "match-one" }' /tmp/tawk1.txt
printf '5 low\n15 high\n3 low\n' > /tmp/tawk3.txt
awk '$1 > 10 { print $2 ":" $1 + 5 }' /tmp/tawk3.txt
awk '{ if ($1 > 10) print "big"; else print "small" }' /tmp/tawk3.txt
awk 'BEGIN { for (i = 1; i <= 3; i++) print "for-" i }'
awk 'BEGIN { i = 0; while (i < 3) { i++; print "while-" i } }'
printf 'x a\nx b\ny c\nx d\n' > /tmp/tawk4.txt
awk '{ count[$1]++ } END { for (k in count) print k "=" count[k] }' /tmp/tawk4.txt
awk '{ print $1 ":" $2 }' /tmp/tawk1.txt
awk 'BEGIN { print (2 + 3 * 4) "-" (10 / 3) "-" (10 % 3) "-" (1 << 4) }'
awk 'BEGIN { print ((1 < 2) && (2 < 3)) "-" ("a" == "a") "-" ("10" == 10) }'
awk '{ printf "%s=%d\n", $1, NR }' /tmp/tawk1.txt
awk 'NR == 1 { next } { print "line-" $1 }' /tmp/tawk1.txt
awk 'BEGIN { exit 3 }'
echo awk-exit-$?
awk 'BEGIN { a["k"] = 1; a["k"]++; print a["k"] "-" ("k" in a) "-" ("z" in a) }'
awk '{ $2 = "Z"; print $0 }' /tmp/tawk1.txt
awk '{ print $0 }' jp.txt
awk '{ print "x" $2 }' /tmp/tawk1.txt
awk '{ print }' /tmp/tawk1.txt
awk 'BEGIN {'
echo awk-syntax-$?
awk 'BEGIN { print 1 / 0 }'
echo awk-divzero-$?
awk '{ print $1 }' /tmp/tawk_nosuch
echo awk-missing-$?
awk
echo awk-usage-$?
seq 1 20 | awk '{ a[$1] = 1 }'
echo awk-arrfull-$?
dd if=/dev/zero of=/tmp/tawkline bs=9000 count=1
awk '{ print }' /tmp/tawkline
echo awk-long-$?
rm /tmp/tawk1.txt /tmp/tawk2.txt /tmp/tawk3.txt /tmp/tawk4.txt /tmp/tawkline
echo awk: ok
