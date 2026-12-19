#!/usr/bin/env python3
# Generate assets/jfont.bin: compact Japanese bitmap font subset (JF16 v1).
#
# Source: GNU Unifont 17.0.05, font/precompiled/unifont_jp-17.0.05.hex
# (16x16 bitmap font; narrow glyphs are 8x16, wide glyphs 16x16).
#
# Regenerate from a Nix checkout of the repo:
#   src=$(nix build --inputs-from . --no-link --print-out-paths 'nixpkgs#unifont.src')
#   python3 scripts/gen_jfont.py "$src"        # accepts .tar.gz or extracted .hex
#   # or directly:
#   python3 scripts/gen_jfont.py /path/to/unifont_jp-17.0.05.hex
#
# Subset:
#   - narrow 8x16: ASCII U+0020..U+007E (95 glyphs)
#   - wide 16x16: fullwidth ASCII U+FF01..U+FF5E, CJK punctuation
#     U+3000..U+303F, hiragana U+3040..U+309F, katakana U+30A0..U+30FF,
#     JIS X 0208 rows 1..8 (symbols/kana) and level-1 kanji rows 16..47.
#     Only codepoints with an actual 16x16 glyph (64 hex digits) in the
#     source are emitted; missing/narrow-only glyphs are omitted.
#
# Binary layout (all integers little-endian), header 32 bytes:
#   0..4   magic "JF16"
#   4..6   u16 version = 1
#   6..8   u16 narrow_count = 95
#   8..12  u32 wide_count
#   12..16 u32 index_off   (4-byte aligned)
#   16..20 u32 glyph_off   (4-byte aligned)
#   20..32 12 zero bytes
#   32..    narrow glyphs: narrow_count * 16 bytes, row-major top-down,
#           MSB = leftmost pixel (glyph i = codepoint 0x20 + i)
#   index_off: wide_count * 4 bytes: (u16 codepoint, u16 glyph_index),
#              strictly ascending by codepoint, glyph_index dense 0..n-1
#   glyph_off: wide_count * 32 bytes: 16 rows of u16 LE
#              (bit 15 = leftmost pixel), row-major top-down
#
# Stdlib only; deterministic.

import os
import struct
import sys
import tarfile
from pathlib import Path

MAGIC = b"JF16"
VERSION = 1
HEADER_SIZE = 32
NARROW_FIRST = 0x20
NARROW_LAST = 0x7E
NARROW_COUNT = NARROW_LAST - NARROW_FIRST + 1  # 95

WIDE_RANGES = (
    (0xFF01, 0xFF5E),  # fullwidth ASCII
    (0x3000, 0x303F),  # CJK symbols and punctuation
    (0x3040, 0x309F),  # hiragana
    (0x30A0, 0x30FF),  # katakana
)

JIS_SYMBOL_ROWS = range(1, 9)     # rows 1..8: symbols, kana, Greek, Cyrillic...
JIS_LEVEL1_ROWS = range(16, 48)   # rows 16..47: JIS X 0208 level-1 kanji


def repo_root():
    return Path(__file__).resolve().parent.parent


def read_hex_from_tar(path):
    """Read the unifont_jp precompiled .hex from a source tarball."""
    with tarfile.open(path, "r:*") as tf:
        names = tf.getnames()
        for want in ("unifont_jp-", "unifont-"):
            matches = sorted(
                n for n in names
                if "/font/precompiled/" in n
                and Path(n).name.startswith(want)
                and n.endswith(".hex")
                and "_sample" not in n
            )
            if matches:
                f = tf.extractfile(matches[0])
                return f.read().decode("ascii"), f"{path}!{matches[0]}"
    raise SystemExit(f"error: no precompiled Unifont .hex found in {path}")


def find_source(arg):
    if arg:
        p = Path(arg)
        if not p.exists():
            raise SystemExit(f"error: source not found: {arg}")
        if p.is_dir():
            for pat in ("font/precompiled/unifont_jp-*.hex", "precompiled/unifont_jp-*.hex",
                        "font/precompiled/unifont-*.hex", "precompiled/unifont-*.hex"):
                hits = sorted(p.glob(pat))
                hits = [h for h in hits if "_sample" not in h.name]
                if hits:
                    return str(hits[0])
            raise SystemExit(f"error: no unifont .hex under {p}")
        if str(p).endswith(".hex"):
            return str(p)
        if tarfile.is_tarfile(p):
            return read_hex_from_tar(p)
        return str(p)

    env = os.environ.get("UNIFONT_HEX")
    if env:
        if not Path(env).exists():
            raise SystemExit(f"error: UNIFONT_HEX not found: {env}")
        return find_source(env)

    # Deterministic default search.
    candidates = []
    root = repo_root()
    for base in (Path.cwd(), root):
        candidates.extend(sorted(base.glob("unifont_jp-*.hex")))
        candidates.extend(sorted((base / "font/precompiled").glob("unifont_jp-*.hex")))
    candidates.extend(sorted(Path("/nix/store").glob("*-unifont-*/font/precompiled/unifont_jp-*.hex")))
    candidates.extend(sorted(Path("/nix/store").glob("*-unifont-*.tar.gz")))
    for c in candidates:
        if c.name.endswith(".drv"):
            continue
        if c.is_file():
            if c.name.endswith(".tar.gz"):
                return read_hex_from_tar(c)
            return str(c)
    raise SystemExit(
        "error: no Unifont source found. Pass the .hex or .tar.gz path, or set "
        "UNIFONT_HEX. Example:\n"
        "  src=$(nix build --inputs-from . --no-link --print-out-paths 'nixpkgs#unifont.src')\n"
        "  python3 scripts/gen_jfont.py \"$src\""
    )


def parse_hex_text(text, label):
    glyphs = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        cp_s, bits = line.split(":", 1)
        cp = int(cp_s, 16)
        bits = bits.strip()
        if cp in glyphs:
            continue  # deduplicate; first occurrence wins
        glyphs[cp] = bits
    if not glyphs:
        raise SystemExit(f"error: empty hex data in {label}")
    return glyphs, label


def jis_x0208_rows(rows):
    cps = set()
    for row in rows:
        for cell in range(1, 95):
            try:
                ch = bytes([0xA0 + row, 0xA0 + cell]).decode("euc_jp")
            except UnicodeDecodeError:
                continue
            cps.add(ord(ch))
    return cps


def build_wide_codepoints():
    cps = set()
    for lo, hi in WIDE_RANGES:
        cps.update(range(lo, hi + 1))
    cps.update(jis_x0208_rows(JIS_SYMBOL_ROWS))
    cps.update(jis_x0208_rows(JIS_LEVEL1_ROWS))
    # Narrow ASCII belongs in the narrow table only.
    cps.difference_update(range(NARROW_FIRST, NARROW_LAST + 1))
    return cps


def main(argv):
    src_arg = argv[1] if len(argv) > 1 else None
    out_path = Path(argv[2]) if len(argv) > 2 else repo_root() / "assets" / "jfont.bin"

    resolved = find_source(src_arg)
    if isinstance(resolved, tuple):
        glyphs, label = parse_hex_text(*resolved)
    else:
        label = resolved
        glyphs, label = parse_hex_text(Path(resolved).read_text(encoding="ascii"), label)

    # Narrow ASCII.
    narrow = bytearray()
    missing_narrow = []
    for cp in range(NARROW_FIRST, NARROW_LAST + 1):
        bits = glyphs.get(cp)
        if bits is None or len(bits) != 32:
            missing_narrow.append(cp)
            continue
        narrow.extend(bytes.fromhex(bits))
    if missing_narrow:
        raise SystemExit(
            "error: missing/non-8x16 ASCII glyphs: "
            + ", ".join(f"U+{c:04X}" for c in missing_narrow)
        )
    assert len(narrow) == NARROW_COUNT * 16

    # Wide subset: require a real 16x16 (64 hex digit) glyph.
    candidates = build_wide_codepoints()
    wide_cps = []
    skipped_missing = []
    skipped_narrow_glyph = []
    for cp in sorted(candidates):
        bits = glyphs.get(cp)
        if bits is None:
            skipped_missing.append(cp)
        elif len(bits) != 64:
            skipped_narrow_glyph.append(cp)
        else:
            wide_cps.append(cp)

    wide_count = len(wide_cps)
    index_off = HEADER_SIZE + len(narrow)
    if index_off % 4:
        index_off += 4 - (index_off % 4)
    glyph_off = index_off + wide_count * 4
    assert index_off % 4 == 0 and glyph_off % 4 == 0

    index = bytearray()
    wide_glyphs = bytearray()
    for idx, cp in enumerate(wide_cps):
        index.extend(struct.pack("<HH", cp, idx))
        bits = glyphs[cp]
        for row in range(16):
            val = int(bits[row * 4: row * 4 + 4], 16)
            wide_glyphs.extend(struct.pack("<H", val))

    header = struct.pack(
        "<4sHHIII", MAGIC, VERSION, NARROW_COUNT, wide_count, index_off, glyph_off
    ) + b"\x00" * 12
    assert len(header) == HEADER_SIZE

    data = bytearray(header)
    data.extend(narrow)
    data.extend(b"\x00" * (index_off - len(data)))
    data.extend(index)
    assert len(data) == glyph_off
    data.extend(wide_glyphs)

    total = len(data)
    expected = glyph_off + wide_count * 32
    assert total == expected

    # Self-validation of the binary before writing.
    assert data[0:4] == MAGIC
    ver, ncnt, wcnt, ioff, goff = struct.unpack_from("<HHIII", data, 4)
    assert (ver, ncnt, wcnt, ioff, goff) == (
        VERSION, NARROW_COUNT, wide_count, index_off, glyph_off
    )
    prev = -1
    for i in range(wide_count):
        cp, gi = struct.unpack_from("<HH", data, ioff + i * 4)
        assert 0 <= cp < NARROW_FIRST or cp > NARROW_LAST
        assert cp > prev, "wide index not strictly sorted/unique"
        assert gi == i, "glyph index not dense"
        prev = cp
    assert all(b == 0 for b in data[20:32])

    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(data)
    try:
        os.chmod(out_path, 0o644)
    except OSError:
        pass

    pages = (total + 4095) // 4096
    print(f"source: {label}")
    print(f"output: {out_path}")
    print(f"narrow: {NARROW_COUNT} glyphs (U+{NARROW_FIRST:04X}..U+{NARROW_LAST:04X}), {len(narrow)} bytes")
    print(f"wide:   {wide_count} glyphs, index_off={index_off}, glyph_off={glyph_off}")
    if wide_cps:
        print(f"wide range: U+{wide_cps[0]:04X}..U+{wide_cps[-1]:04X}")
    print(f"skipped wide: {len(skipped_narrow_glyph)} narrow-width glyphs, {len(skipped_missing)} missing")
    if skipped_narrow_glyph:
        # Print a compact list; these are in-range codepoints lacking 16x16 data.
        print("  narrow-width omitted: "
              + " ".join(f"U+{c:04X}" for c in skipped_narrow_glyph[:32])
              + (" ..." if len(skipped_narrow_glyph) > 32 else ""))
    if skipped_missing:
        print("  missing omitted: "
              + " ".join(f"U+{c:04X}" for c in skipped_missing[:32])
              + (" ..." if len(skipped_missing) > 32 else ""))
    print(f"total: {total} bytes ({total / 1024:.2f} KiB, {pages} 4KiB pages)")


if __name__ == "__main__":
    main(sys.argv)
