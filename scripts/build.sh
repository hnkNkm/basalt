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
mkdir -p build/esp
# The image carries stripped copies; build/kernel.debug.elf keeps the kernel's
# (and its deps') full DWARF for scripts/symbolize.sh. --strip-debug keeps
# .symtab, which the offline symbolizer uses even without addr2line.
cp target/x86_64-os/release/kernel build/kernel.debug.elf

# A 3 MiB test file (larger than the old 1 MiB cap): 786432 four-byte words,
# each unique (the word index in base 127, every digit +1, then a fixed byte), so
# any misplaced or repeated block shows up in a comparison, and the first
# bytes are control characters (the kernel `cat` prints a hex preview).
# Bytes stay in 1..127: no NUL, no multibyte output from awk. This generated
# input and scripts/t/*.sh are data sources, not staged build outputs.
LC_ALL=C awk 'BEGIN { for (i = 0; i < 786432; i++) printf "%c%c%c%c", i % 127 + 1, int(i / 127) % 127 + 1, int(i / 16129) % 127 + 1, 85 }' > build/esp/big.bin
[ "$(wc -c < build/esp/big.bin | tr -d ' ')" -eq 3145728 ] || { echo "build: big.bin has the wrong size" >&2; exit 1; }

# The base image contents, their order, and the host staging paths all come
# from this one file. Each manifest line is `class in-image-name source`;
# parents are created at the first entry that needs them. The source column
# names both the image input and the path that build.sh stages it to. Kernel
# and app build outputs are copied from their cargo target here, so adding an
# app needs a manifest entry (and its source binary), not another list below.
MANIFEST=${MANIFEST:-image/manifest}
[ -r "$MANIFEST" ] || { echo "build: manifest $MANIFEST is missing" >&2; exit 1; }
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
    case $class in
        kernel)
            case $source in
                build/esp/EFI/BOOT/BOOTX64.EFI) built=target/x86_64-unknown-uefi/release/boot.efi ;;
                build/esp/kernel.elf) built=target/x86_64-os/release/kernel ;;
                *) echo "build: kernel source $source has no build output" >&2; exit 1 ;;
            esac
            ;;
        app|service)
            case $source in
                build/esp/*.elf) ;;
                *) echo "build: $class source $source is not a build/esp/*.elf" >&2; exit 1 ;;
            esac
            bin=${source##*/}
            bin=${bin%.elf}
            built=target/x86_64-user/release/$bin
            ;;
        data) continue ;;
    esac
    [ -f "$built" ] || { echo "build: build output $built is missing for $class $name" >&2; exit 1; }
    mkdir -p "${source%/*}"
    cp "$built" "$source"
done < "$MANIFEST"

for elf in build/esp/*.elf; do
    "$LLVM_OBJCOPY" --strip-debug "$elf"
done

# FAT image: 64 MiB, geometry C=130 H=16 S=63 (only mtools cares; OVMF boots
# it via block I/O).
rm -f build/os.img
truncate -s $((130 * 16 * 63 * 512)) build/os.img
mformat -i build/os.img -t 130 -h 16 -s 63 ::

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
