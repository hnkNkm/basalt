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
echo shell: glob/quote ok
echo config: $CONFIG
