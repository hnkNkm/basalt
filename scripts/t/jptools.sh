# Japanese shell/filename/text-tool smoke (run in sh warm-up + measured; cleans up).
x=日本語
echo "var $x"
for f in あ い う; do
    echo "for $f"
done
mkdir /tmp/日本語
wr /tmp/日本語/あ.txt こんにちは
wr /tmp/日本語/ファイル.txt 日本語テスト
ls /tmp/日本語
cat /tmp/日本語/ファイル.txt
cp /tmp/日本語/あ.txt /tmp/日本語/コピー.txt
mv /tmp/日本語/コピー.txt /tmp/日本語/移動.txt
cat /tmp/日本語/移動.txt
grep こんにちは /tmp/日本語/あ.txt
head -n 1 /tmp/日本語/ファイル.txt
tail -n 1 /tmp/日本語/あ.txt
sort jp.txt
uniq jp.txt
wc /tmp/日本語/あ.txt
find /tmp/日本語 -name '?.txt'
ls /tmp/日本語/?.txt
rm /tmp/日本語/あ.txt
rm /tmp/日本語/ファイル.txt
rm /tmp/日本語/移動.txt
rmdir /tmp/日本語
mkdir 日本語
wr 日本語/ファイル.txt こんにちは
ls 日本語
cat 日本語/ファイル.txt
cp 日本語/ファイル.txt 日本語/コピー.txt
mv 日本語/コピー.txt 日本語/移動.txt
cat 日本語/移動.txt
rm 日本語/ファイル.txt
rm 日本語/移動.txt
rmdir 日本語
echo jptools: done
