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
mmd -i build/os.img ::EFI
mmd -i build/os.img ::EFI/BOOT
mcopy -i build/os.img build/esp/EFI/BOOT/BOOTX64.EFI ::EFI/BOOT/BOOTX64.EFI
mcopy -i build/os.img build/esp/kernel.elf ::kernel.elf
mcopy -i build/os.img scripts/demo.txt ::demo.txt
# A long file name: mtools stores LFN entries plus a LONG-F~1.TXT alias.
mcopy -i build/os.img scripts/demo.txt ::long-file-name.txt
# Guest-side sh scripts used by test.sh (8.3 names; sh opens tests/<name>.sh).
mmd -i build/os.img ::TESTS
mcopy -i build/os.img scripts/t/core.sh ::TESTS/CORE.SH
mcopy -i build/os.img scripts/t/ext.sh ::TESTS/EXT.SH
mcopy -i build/os.img scripts/t/kill.sh ::TESTS/KILL.SH
mcopy -i build/os.img scripts/t/write.sh ::TESTS/WRITE.SH
mcopy -i build/os.img scripts/t/wcln.sh ::TESTS/WCLN.SH
mcopy -i build/os.img scripts/t/cwd.sh ::TESTS/CWD.SH
mcopy -i build/os.img scripts/t/dcln.sh ::TESTS/DCLN.SH
mcopy -i build/os.img scripts/t/bigw.sh ::TESTS/BIGW.SH
mcopy -i build/os.img scripts/t/big.sh ::TESTS/BIG.SH
mcopy -i build/os.img scripts/t/stdin.sh ::TESTS/STDIN.SH
mcopy -i build/os.img scripts/t/vfs.sh ::TESTS/VFS.SH
mcopy -i build/os.img scripts/t/tools.sh ::TESTS/TOOLS.SH
mcopy -i build/os.img scripts/t/toolw.sh ::TESTS/TOOLW.SH
mcopy -i build/os.img scripts/t/nonl.txt ::TESTS/NONL.TXT
mcopy -i build/os.img scripts/t/lines.txt ::TESTS/LINES.TXT
mcopy -i build/os.img build/esp/crash.elf ::CRASH.ELF
mcopy -i build/os.img build/esp/hello.elf ::HELLO.ELF
mcopy -i build/os.img build/esp/probe.elf ::PROBE.ELF
mcopy -i build/os.img build/esp/echo.elf ::ECHO.ELF
mcopy -i build/os.img build/esp/heap.elf ::HEAP.ELF
mcopy -i build/os.img build/esp/fdtest.elf ::FDTEST.ELF
mcopy -i build/os.img build/esp/vfst.elf ::VFST.ELF
mcopy -i build/os.img build/esp/spin_a.elf ::SPIN_A.ELF
mcopy -i build/os.img build/esp/spin_b.elf ::SPIN_B.ELF
mcopy -i build/os.img build/esp/panic.elf ::PANIC.ELF
mcopy -i build/os.img build/esp/sleep.elf ::SLEEP.ELF
mcopy -i build/os.img build/esp/args.elf ::ARGS.ELF
mcopy -i build/os.img build/esp/spawnt.elf ::SPAWNT.ELF
mcopy -i build/os.img build/esp/pipet.elf ::PIPET.ELF
mcopy -i build/os.img build/esp/sh.elf ::SH.ELF
mcopy -i build/os.img build/esp/ls.elf ::LS.ELF
mcopy -i build/os.img build/esp/cat.elf ::CAT.ELF
mcopy -i build/os.img build/esp/malloct.elf ::MALLOCT.ELF
mcopy -i build/os.img build/esp/date.elf ::DATE.ELF
mcopy -i build/os.img build/esp/uptime.elf ::UPTIME.ELF
mcopy -i build/os.img build/esp/yieldt.elf ::YIELDT.ELF
mcopy -i build/os.img build/esp/busy.elf ::BUSY.ELF
mcopy -i build/os.img build/esp/kill.elf ::KILL.ELF
mcopy -i build/os.img build/esp/killt.elf ::KILLT.ELF
mcopy -i build/os.img build/esp/wr.elf ::WR.ELF
mcopy -i build/os.img build/esp/rm.elf ::RM.ELF
mcopy -i build/os.img build/esp/mkdir.elf ::MKDIR.ELF
mcopy -i build/os.img build/esp/rmdir.elf ::RMDIR.ELF
mcopy -i build/os.img build/esp/cp.elf ::CP.ELF
mcopy -i build/os.img build/esp/head.elf ::HEAD.ELF
mcopy -i build/os.img build/esp/tail.elf ::TAIL.ELF
mcopy -i build/os.img build/esp/sort.elf ::SORT.ELF
mcopy -i build/os.img build/esp/mv.elf ::MV.ELF
mcopy -i build/os.img build/esp/wrnc.elf ::WRNC.ELF
mcopy -i build/os.img build/esp/wc.elf ::WC.ELF
mcopy -i build/os.img build/esp/grep.elf ::GREP.ELF
mcopy -i build/os.img build/esp/cpuhard.elf ::CPUHARD.ELF
mcopy -i build/os.img build/esp/mmapt.elf ::MMAPT.ELF
mcopy -i build/os.img build/esp/forkt.elf ::FORKT.ELF
mcopy -i build/os.img build/esp/exect.elf ::EXECT.ELF
mcopy -i build/os.img build/esp/sigt.elf ::SIGT.ELF
mcopy -i build/os.img build/esp/jobt.elf ::JOBT.ELF
mcopy -i build/os.img build/esp/selfstop.elf ::SELFSTOP.ELF
mcopy -i build/os.img build/esp/smpt.elf ::SMPT.ELF
mcopy -i build/os.img build/esp/udpecho.elf ::UDPECHO.ELF
mcopy -i build/os.img build/esp/udpsend.elf ::UDPSEND.ELF
mcopy -i build/os.img build/esp/nett.elf ::NETT.ELF
mcopy -i build/os.img build/esp/ttyt.elf ::TTYT.ELF
mcopy -i build/os.img build/esp/winsz.elf ::WINSZ.ELF
mcopy -i build/os.img build/esp/edit.elf ::EDIT.ELF
mcopy -i build/os.img build/esp/pager.elf ::PAGER.ELF
mcopy -i build/os.img build/esp/big.bin ::BIG.BIN

echo "build: OK (build/os.img)"
