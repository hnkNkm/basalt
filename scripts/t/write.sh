ls
wr note.txt hello disk
cat note.txt
wr -a note.txt more
cat note.txt
ls note.txt
cp note.txt copy.txt
cat copy.txt
mkdir sub
wr sub/a.txt x
ls sub
rmdir sub
rm sub/a.txt
rmdir sub
ls sub
rm copy.txt
rm nosuch
wrnc leak.txt gone
cat leak.txt
rm leak.txt
cp kernel.elf k2.elf
ls kernel.elf
ls k2.elf
cat long-file-name.txt
wr my-long-note.txt hi
cat my-long-note.txt
ls my-long-note.txt
mkdir long-dir-name
wr long-dir-name/inner-file.txt y
ls long-dir-name
rm my-long-note.txt
ls my-long-note.txt
wr kept-long-name.txt kept
ls kept-long-name.txt
echo hello pipe > p.txt
cat p.txt
echo more >> p.txt
cat p.txt
cat p.txt | wc
cat demo.txt | grep line
wc < demo.txt
cat demo.txt | grep ll | wc
cat kernel.elf | wc
pipet
nosuch | wc
echo after pipes
