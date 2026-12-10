#!/bin/sh
# Build boot.efi + kernel.elf and assemble the bootable FAT image build/os.img.
set -eu
cd "$(dirname "$0")/.."
export RUST_TARGET_PATH="$PWD/kernel:$PWD/user"
export RUSTC_BOOTSTRAP=1

HOST=$(rustc -vV | sed -n 's/^host: //p')
LLVM_TOOLS="$(rustc --print sysroot)/lib/rustlib/$HOST/bin"
LLVM_OBJCOPY="$LLVM_TOOLS/llvm-objcopy"
[ -x "$LLVM_OBJCOPY" ] || { echo "build: llvm-objcopy not found in $LLVM_TOOLS" >&2; exit 1; }

cargo build --release -p boot --target x86_64-unknown-uefi
cargo build --release -p kernel --target x86_64-os
cargo build --release -p user --target x86_64-user

rm -rf build
mkdir -p build/esp/EFI/BOOT
cp target/x86_64-unknown-uefi/release/boot.efi build/esp/EFI/BOOT/BOOTX64.EFI
cp target/x86_64-os/release/kernel build/kernel.debug.elf
cp target/x86_64-os/release/kernel build/esp/kernel.elf
cp target/x86_64-user/release/hello build/esp/hello.elf
cp target/x86_64-user/release/crash build/esp/crash.elf
cp target/x86_64-user/release/probe build/esp/probe.elf
cp target/x86_64-user/release/echo build/esp/echo.elf
cp target/x86_64-user/release/heap build/esp/heap.elf
cp target/x86_64-user/release/fdtest build/esp/fdtest.elf
cp target/x86_64-user/release/vfst build/esp/vfst.elf
cp target/x86_64-user/release/spin_a build/esp/spin_a.elf
cp target/x86_64-user/release/spin_b build/esp/spin_b.elf
cp target/x86_64-user/release/panic build/esp/panic.elf
cp target/x86_64-user/release/sleep build/esp/sleep.elf
cp target/x86_64-user/release/args build/esp/args.elf
cp target/x86_64-user/release/spawnt build/esp/spawnt.elf
cp target/x86_64-user/release/pipet build/esp/pipet.elf
cp target/x86_64-user/release/sh build/esp/sh.elf
cp target/x86_64-user/release/ls build/esp/ls.elf
cp target/x86_64-user/release/cat build/esp/cat.elf
cp target/x86_64-user/release/malloct build/esp/malloct.elf
cp target/x86_64-user/release/date build/esp/date.elf
cp target/x86_64-user/release/uptime build/esp/uptime.elf
cp target/x86_64-user/release/yieldt build/esp/yieldt.elf
cp target/x86_64-user/release/busy build/esp/busy.elf
cp target/x86_64-user/release/kill build/esp/kill.elf
cp target/x86_64-user/release/killt build/esp/killt.elf
cp target/x86_64-user/release/wr build/esp/wr.elf
cp target/x86_64-user/release/rm build/esp/rm.elf
cp target/x86_64-user/release/mkdir build/esp/mkdir.elf
cp target/x86_64-user/release/rmdir build/esp/rmdir.elf
cp target/x86_64-user/release/cp build/esp/cp.elf
cp target/x86_64-user/release/head build/esp/head.elf
cp target/x86_64-user/release/tail build/esp/tail.elf
cp target/x86_64-user/release/sort build/esp/sort.elf
cp target/x86_64-user/release/mv build/esp/mv.elf
cp target/x86_64-user/release/wrnc build/esp/wrnc.elf
cp target/x86_64-user/release/wc build/esp/wc.elf
cp target/x86_64-user/release/grep build/esp/grep.elf
cp target/x86_64-user/release/cpuhard build/esp/cpuhard.elf
cp target/x86_64-user/release/mmapt build/esp/mmapt.elf
cp target/x86_64-user/release/forkt build/esp/forkt.elf
cp target/x86_64-user/release/exect build/esp/exect.elf
cp target/x86_64-user/release/sigt build/esp/sigt.elf
cp target/x86_64-user/release/jobt build/esp/jobt.elf
cp target/x86_64-user/release/selfstop build/esp/selfstop.elf
cp target/x86_64-user/release/smpt build/esp/smpt.elf
cp target/x86_64-user/release/udpecho build/esp/udpecho.elf
cp target/x86_64-user/release/udpsend build/esp/udpsend.elf
cp target/x86_64-user/release/nett build/esp/nett.elf
cp target/x86_64-user/release/ttyt build/esp/ttyt.elf
cp target/x86_64-user/release/winsz build/esp/winsz.elf
cp target/x86_64-user/release/edit build/esp/edit.elf
cp target/x86_64-user/release/pager build/esp/pager.elf

# Install stripped copies: the image carries no debug sections, while
# build/kernel.debug.elf keeps the kernel's (and its deps') full DWARF for
# scripts/symbolize.sh. --strip-debug keeps .symtab, which the offline
# symbolizer uses even without addr2line.
for elf in build/esp/*.elf; do
    "$LLVM_OBJCOPY" --strip-debug "$elf"
done

# A 3 MiB test file (larger than the old 1 MiB cap): 786432 four-byte words,
# each unique (the word index in base 127, every digit +1, then a fixed byte), so
# any misplaced or repeated block shows up in a comparison, and the first
# bytes are control characters (the kernel `cat` prints a hex preview).
# Bytes stay in 1..127: no NUL, no multibyte output from awk.
LC_ALL=C awk 'BEGIN { for (i = 0; i < 786432; i++) printf "%c%c%c%c", i % 127 + 1, int(i / 127) % 127 + 1, int(i / 16129) % 127 + 1, 85 }' > build/esp/big.bin
[ "$(wc -c < build/esp/big.bin | tr -d ' ')" -eq 3145728 ] || { echo "build: big.bin has the wrong size" >&2; exit 1; }

# FAT image: 64 MiB, geometry C=130 H=16 S=63 (only mtools cares; OVMF boots
# it via block I/O).
rm -f build/os.img
truncate -s $((130 * 16 * 63 * 512)) build/os.img
mformat -i build/os.img -t 130 -h 16 -s 63 ::

# The base image contents and their order come from this one file. Each
# manifest line is `class in-image-name source`; parent directories are
# created at the first entry that needs them, so the FAT layout is
# deterministic and swap/class changes are declarative.
MANIFEST=${MANIFEST:-image/manifest}
[ -r "$MANIFEST" ] || { echo "build: manifest $MANIFEST is missing" >&2; exit 1; }
ensure_dir() {
    [ "$1" = "." ] && return 0
    parent=${1%/*}
    [ "$parent" = "$1" ] && parent=.
    [ "$parent" != "." ] && ensure_dir "$parent"
    if ! mdir -i build/os.img "::$1" >/dev/null 2>&1; then
        mmd -i build/os.img "::$1"
    fi
}
while IFS=' ' read -r class name source extra; do
    case $class in
        ''|'#'*) continue ;;
        kernel|app|service|data) ;;
        *) echo "build: bad manifest class '$class'" >&2; exit 1 ;;
    esac
    if [ -z "$name" ] || [ -z "$source" ] || [ -n "$extra" ]; then
        echo "build: bad manifest line: $class $name $source $extra" >&2
        exit 1
    fi
    [ -f "$source" ] || { echo "build: manifest source $source is missing" >&2; exit 1; }
    dir=${name%/*}
    [ "$dir" = "$name" ] && dir=.
    ensure_dir "$dir"
    mcopy -i build/os.img "$source" "::$name"
done < "$MANIFEST"

echo "build: OK (build/os.img)"
