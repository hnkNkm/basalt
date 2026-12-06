#!/bin/sh
# Build boot.efi + kernel.elf and assemble the bootable FAT image build/os.img.
set -eu
cd "$(dirname "$0")/.."
export RUST_TARGET_PATH="$PWD/kernel:$PWD/user"
export RUSTC_BOOTSTRAP=1

cargo build --release -p boot --target x86_64-unknown-uefi
cargo build --release -p kernel --target x86_64-os
cargo build --release -p user --target x86_64-user

rm -rf build
mkdir -p build/esp/EFI/BOOT
cp target/x86_64-unknown-uefi/release/boot.efi build/esp/EFI/BOOT/BOOTX64.EFI
cp target/x86_64-os/release/kernel build/esp/kernel.elf
cp target/x86_64-user/release/hello build/esp/hello.elf
cp target/x86_64-user/release/crash build/esp/crash.elf
cp target/x86_64-user/release/probe build/esp/probe.elf
cp target/x86_64-user/release/echo build/esp/echo.elf
cp target/x86_64-user/release/heap build/esp/heap.elf
cp target/x86_64-user/release/fdtest build/esp/fdtest.elf
cp target/x86_64-user/release/spin_a build/esp/spin_a.elf
cp target/x86_64-user/release/spin_b build/esp/spin_b.elf
cp target/x86_64-user/release/panic build/esp/panic.elf
cp target/x86_64-user/release/sleep build/esp/sleep.elf
cp target/x86_64-user/release/args build/esp/args.elf
cp target/x86_64-user/release/spawnt build/esp/spawnt.elf
cp target/x86_64-user/release/sh build/esp/sh.elf
cp target/x86_64-user/release/ls build/esp/ls.elf
cp target/x86_64-user/release/cat build/esp/cat.elf
cp target/x86_64-user/release/malloct build/esp/malloct.elf
cp target/x86_64-user/release/date build/esp/date.elf
cp target/x86_64-user/release/uptime build/esp/uptime.elf
cp target/x86_64-user/release/yieldt build/esp/yieldt.elf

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
mcopy -i build/os.img build/esp/crash.elf ::CRASH.ELF
mcopy -i build/os.img build/esp/hello.elf ::HELLO.ELF
mcopy -i build/os.img build/esp/probe.elf ::PROBE.ELF
mcopy -i build/os.img build/esp/echo.elf ::ECHO.ELF
mcopy -i build/os.img build/esp/heap.elf ::HEAP.ELF
mcopy -i build/os.img build/esp/fdtest.elf ::FDTEST.ELF
mcopy -i build/os.img build/esp/spin_a.elf ::SPIN_A.ELF
mcopy -i build/os.img build/esp/spin_b.elf ::SPIN_B.ELF
mcopy -i build/os.img build/esp/panic.elf ::PANIC.ELF
mcopy -i build/os.img build/esp/sleep.elf ::SLEEP.ELF
mcopy -i build/os.img build/esp/args.elf ::ARGS.ELF
mcopy -i build/os.img build/esp/spawnt.elf ::SPAWNT.ELF
mcopy -i build/os.img build/esp/sh.elf ::SH.ELF
mcopy -i build/os.img build/esp/ls.elf ::LS.ELF
mcopy -i build/os.img build/esp/cat.elf ::CAT.ELF
mcopy -i build/os.img build/esp/malloct.elf ::MALLOCT.ELF
mcopy -i build/os.img build/esp/date.elf ::DATE.ELF
mcopy -i build/os.img build/esp/uptime.elf ::UPTIME.ELF
mcopy -i build/os.img build/esp/yieldt.elf ::YIELDT.ELF

echo "build: OK (build/os.img)"
