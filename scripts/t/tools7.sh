# Wave 6 tools batch 2 (fs shard warm-up + measured; /tmp scratch only,
# cleaned up section by section for the tmpfs 16-inode limit). Covers which,
# rev, fold, paste, comm, split, join, column, yes.
cd /
# --- which (exported kernel PATH, default / then /bin).
export PATH=/nonexistent:/
which ls
echo which-found-$?
which ls sh
which nosuchcmd7
echo which-missing-$?
which
echo which-usage-$?
unset PATH
which ls
echo which-fallback-$?
# --- rev (UTF-8 scalar reversal, 4 KiB line limit).
wr /tmp/t7r.txt abc
wr -a /tmp/t7r.txt 日本語
rev /tmp/t7r.txt
printf 'ab\ncd\n' | rev
rev /tmp/t7_nosuch
echo rev-missing-$?
rm /tmp/t7r.txt
# --- fold (scalar count wrapping, default 80).
printf 'abcdefg\n' > /tmp/t7f.txt
fold -w 3 /tmp/t7f.txt
printf '日本語\n' | fold -w 2
fold -w 0 /tmp/t7f.txt
echo fold-bad-$?
fold /tmp/t7_nosuch
echo fold-missing-$?
rm /tmp/t7f.txt
# --- paste (default TAB, cyclic delimiters, -s serial).
printf 'a\nb\n' > /tmp/t7p1.txt
printf '1\n2\n3\n' > /tmp/t7p2.txt
paste /tmp/t7p1.txt /tmp/t7p2.txt | tr '\t' ':'
paste -d , /tmp/t7p1.txt /tmp/t7p2.txt
paste -s -d , /tmp/t7p1.txt /tmp/t7p2.txt
paste -s -d ',:' /tmp/t7p2.txt
printf 'x\ny\n' | paste -d , - /tmp/t7p1.txt
paste /tmp/t7_nosuch /tmp/t7p1.txt
echo paste-missing-$?
rm /tmp/t7p1.txt /tmp/t7p2.txt
# --- comm (sorted inputs, TAB columns, -1/-2/-3).
printf 'both1\nboth2\nonly1\n' > /tmp/t7c1.txt
printf 'both1\nboth2\nonly2\n' > /tmp/t7c2.txt
comm -12 /tmp/t7c1.txt /tmp/t7c2.txt
comm -23 /tmp/t7c1.txt /tmp/t7c2.txt
comm -13 /tmp/t7c1.txt /tmp/t7c2.txt
comm -3 /tmp/t7c1.txt /tmp/t7c2.txt | tr '\t' ':'
comm /tmp/t7c1.txt /tmp/t7c2.txt | tr '\t' ':'
comm /tmp/t7c1.txt
echo comm-usage-$?
comm /tmp/t7_nosuch /tmp/t7c2.txt
echo comm-missing-$?
rm /tmp/t7c1.txt /tmp/t7c2.txt
# --- split (-l lines, -b bytes, PREFIXaa..zz, default prefix x).
printf '1\n2\n3\n4\n5\n' > /tmp/t7s.txt
split -l 2 /tmp/t7s.txt /tmp/t7p
wc -l /tmp/t7paa /tmp/t7pab /tmp/t7pac
rm /tmp/t7paa /tmp/t7pab /tmp/t7pac
printf 'abcdefgh\n' > /tmp/t7b.txt
split -b 4 /tmp/t7b.txt /tmp/t7q
wc -c /tmp/t7qaa /tmp/t7qab /tmp/t7qac
cat /tmp/t7qab; echo
rm /tmp/t7qaa /tmp/t7qab /tmp/t7qac
cd /tmp
split -l 2 /tmp/t7s.txt
wc -l /tmp/xaa
rm /tmp/xaa /tmp/xab /tmp/xac
cd /
split -l 0 /tmp/t7s.txt /tmp/t7z
echo split-bad-$?
split -l 2 /tmp/t7_nosuch /tmp/t7z
echo split-missing-$?
rm /tmp/t7s.txt /tmp/t7b.txt
# --- join (sorted key files, -t, -1/-2).
printf 'k1 a\nk2 b\n' > /tmp/t7j1.txt
printf 'k1 x\nk2 y\n' > /tmp/t7j2.txt
join /tmp/t7j1.txt /tmp/t7j2.txt
printf 'k1:p:q\n' > /tmp/t7j3.txt
printf 'k1:r\n' > /tmp/t7j4.txt
join -t : /tmp/t7j3.txt /tmp/t7j4.txt
printf 'a k1\nb k2\n' > /tmp/t7j5.txt
printf 'x k1\ny k2\n' > /tmp/t7j6.txt
join -1 2 -2 2 /tmp/t7j5.txt /tmp/t7j6.txt
join /tmp/t7j1.txt
echo join-usage-$?
join /tmp/t7_nosuch /tmp/t7j2.txt
echo join-missing-$?
rm /tmp/t7j1.txt /tmp/t7j2.txt /tmp/t7j3.txt /tmp/t7j4.txt /tmp/t7j5.txt /tmp/t7j6.txt
# --- column (aligned table, -s separators, UTF-8 width, 512-row limit).
printf 'a bb c\nddd e ffff\n' > /tmp/t7col.txt
column -t /tmp/t7col.txt
printf 'a:bb:c\nddd:e:ffff\n' > /tmp/t7col2.txt
column -t -s : /tmp/t7col2.txt
printf '日本 x\nab y\n' | column -t
column /tmp/t7_nosuch
echo column-missing-$?
seq 513 > /tmp/t7rows.txt
column -t /tmp/t7rows.txt
echo column-rows-$?
rm /tmp/t7col.txt /tmp/t7col2.txt /tmp/t7rows.txt
# --- yes (infinite output, SIGPIPE ends it; head is the last stage).
yes zz9 | head -n 3
yes hello world | head -n 2
echo tools7: ok
