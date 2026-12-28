# Wave 6b shell language regression (fs shard warm-up + measured; /tmp
# scratch only, cleaned up). Covers read, type, local, $@/$*, ! negation,
# subshells and brace groups. A subshell/brace group cannot be a pipeline
# stage (documented limit), so `read` is exercised through `sh -c` children.
cd /
# --- read (through sh -c children so stdin is a pipe, not this script).
echo 'one two  three ' | sh -c 'read A B; echo read-a-[$A]-b-[$B]'
echo 'x y' | sh -c 'read -r C D; echo read-plain-[$C]-[$D]'
echo 'back\slash cont' | sh -c 'read E; echo read-esc-[$E]'
wr /tmp/s6b_cont.txt 'a b\'
wr -a /tmp/s6b_cont.txt 'c d'
read F G < /tmp/s6b_cont.txt
echo read-cont-[$F]-[$G]
rm /tmp/s6b_cont.txt
echo hi | sh -c 'read H; echo read-ok-$?'
echo | sh -c 'read I; echo read-eof-$?'
sh -c 'read'
echo read-usage-$?
sh -c 'read -r 1bad'
echo read-badname-$?
sh -c 'read A; echo read-noargs-[$A]' < demo.txt
# --- type.
type echo
type cd
f6b() { echo fn; }
type f6b
type ls
type nosuchcmd6
echo type-missing-$?
sh -c 'type'
echo type-usage-$?
# --- local.
LV=outer
fl6() {
  local LV=inner
  echo local-in-[$LV]
}
fl6
echo local-after-[$LV]
fl6b() {
  local NEWL=created
  echo local-new-[$NEWL]
}
fl6b
echo local-new-after-[$NEWL]
sh -c 'local X'
echo local-nofn-$?
fl6c() {
  local A=1 B=2
  echo local-two-[$A][$B]
}
fl6c
# --- $@ / $* (join vs split).
sh -c 'echo star-[$*]' sh a "b c" d
sh -c 'echo at-[$@]' sh a "b c" d
sh -c 'for x in "$@"; do echo split-[$x]; done' sh a "b c" d
sh -c 'echo quote-[$@]' sh a b
sh -c 'echo empty-at-[$@]' sh
sh -c 'echo empty-star-[$*]' sh
# --- ! negation.
! true
echo neg-true-$?
! false
echo neg-false-$?
! true; echo neg-semi-$?
! false && echo neg-and-ran
! nosuchcmd6zz
echo neg-notfound-$?
if ! false; then echo neg-if; fi
while ! true; do echo neg-never; done
echo neg-while-done
# --- subshell (variable/cd do not propagate).
SS=parent
(SS=child)
echo sub-var-[$SS]
(cd /tmp)
pwd
echo sub-cwd-/
(SS2=x; echo sub-in-[$SS2])
echo sub-st-$?
((SS3=y))
echo sub-nested-[$SS3]
case ab in a*) echo sub-case-in; esac
(case ab in a*) echo sub-case; esac)
echo sub-case-st-$?
# --- brace group (runs in the current shell).
{ BS=group; }
echo brace-var-[$BS]
{ cd /tmp; }
pwd
echo brace-cwd-/tmp
cd /
{ echo brace-one; echo brace-two; }
{ true; }
echo brace-st-$?
echo sh6b: ok
