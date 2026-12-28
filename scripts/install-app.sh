#!/bin/sh
# Install an external ring-3 ELF into an existing build/os.img.
# Usage: scripts/install-app.sh <elf-path> [in-image-name]
#
# The ELF header is sanity-checked here (64-bit little-endian ET_EXEC
# EM_X86_64, plus a coarse W^X check of PT_LOAD segments); the kernel loader
# remains the full validator when the program runs.
set -eu
cd "$(dirname "$0")/.."

die() {
    echo "install-app: $*" >&2
    exit 1
}

usage() {
    echo "usage: scripts/install-app.sh <elf-path> [in-image-name]" >&2
    exit 2
}

[ $# -eq 1 ] || [ $# -eq 2 ] || usage
case $1 in
    -h|--help) usage ;;
esac

elf=$1
[ -f "$elf" ] || die "ELF file not found: $elf"

check_elf() {
    file=$1
    bytes=$(od -An -tu1 -N 64 "$file" | tr '\n' ' ')
    set -- $bytes
    [ $# -ge 64 ] || die "not an ELF file (too small): $file"
    [ "$1 $2 $3 $4" = "127 69 76 70" ] || die "not an ELF file (bad magic): $file"
    [ "$5" -eq 2 ] || die "not a 64-bit ELF: $file"
    [ "$6" -eq 1 ] || die "not a little-endian ELF: $file"
    etype=$(( ${17} + ${18} * 256 ))
    machine=$(( ${19} + ${20} * 256 ))
    [ "$etype" -eq 2 ] || die "not an ET_EXEC ELF: $file"
    [ "$machine" -eq 62 ] || die "not an x86_64 ELF: $file"
    # ELF64 program header table: e_phoff (u64 at 32), e_phentsize (u16 at 54),
    # e_phnum (u16 at 56). Reject more than 64 headers like kcore::elf::parse.
    phoff=$(( ${33} + ${34} * 256 + ${35} * 65536 + ${36} * 16777216 ))
    [ $(( ${37} + ${38} + ${39} + ${40} )) -eq 0 ] || die "program header offset out of range: $file"
    phentsize=$(( ${55} + ${56} * 256 ))
    phnum=$(( ${57} + ${58} * 256 ))
    [ "$phentsize" -ge 56 ] || die "program header entry too small: $file"
    [ "$phnum" -le 64 ] || die "too many program headers (max 64): $file"
    i=0
    while [ "$i" -lt "$phnum" ]; do
        off=$(( phoff + i * phentsize ))
        ph=$(dd if="$file" bs=1 skip="$off" count=8 2>/dev/null | od -An -tu1 | tr '\n' ' ')
        set -- $ph
        [ $# -ge 8 ] || die "truncated program header: $file"
        ptype=$(( $1 + $2 * 256 + $3 * 65536 + $4 * 16777216 ))
        flags=$(( $5 + $6 * 256 + $7 * 65536 + $8 * 16777216 ))
        if [ "$ptype" -eq 1 ] && [ $(( flags & 3 )) -eq 3 ]; then
            die "writable and executable PT_LOAD segment (W^X): $file"
        fi
        i=$(( i + 1 ))
    done
}

check_elf "$elf"

if [ $# -eq 2 ]; then
    name=$2
else
    base=${elf##*/}
    name=$(printf '%s' "$base" | LC_ALL=C tr 'a-z' 'A-Z')
    case $name in
        *.ELF) ;;
        *) name="${name}.ELF" ;;
    esac
fi

[ -n "$name" ] || die "in-image name is empty"
case $name in
    */*) die "in-image name must not contain '/': $name" ;;
    .|..) die "invalid in-image name: $name" ;;
esac
bad=$(printf '%s' "$name" | LC_ALL=C tr -d '\040-\176\200-\377' | LC_ALL=C wc -c | tr -d ' ')
[ "$bad" -eq 0 ] || die "in-image name contains a control character"
len=$(printf '%s' "$name" | LC_ALL=C wc -c | tr -d ' ')
[ "$len" -le 255 ] || die "in-image name is too long (max 255 bytes): $name"

[ -f build/os.img ] || die "build/os.img is missing; run scripts/build.sh first"

mcopy -o -i build/os.img "$elf" "::$name"
mdir -i build/os.img "::$name" >/dev/null 2>&1 || die "mcopy did not create ::$name"
mdir -b -i build/os.img :: | grep -Fx "::/$name" >/dev/null 2>&1 || die "::/$name is missing from the image root"

echo "install-app: installed '$name' from $elf into build/os.img"
echo "install-app: run from guest sh: /$name"
echo "install-app: or from kernel shell: > run $name"
echo "install-app: note: scripts/build.sh recreates build/os.img and removes installed files"
