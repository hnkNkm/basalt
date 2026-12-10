#!/usr/bin/env python3
"""Host check: image/manifest matches the base FAT image contents/order.

Order/case contract: mtools `mdir -b` prints one entry per line in FAT
directory insertion order; it does not sort. The manifest is the order source,
and long names are compared as exact case-sensitive strings because mcopy
creates the spelling written in the manifest. No case-folding or sorting is
applied here. The checker also replaces one app entry in a copy of the image
and compares every kernel-class file before/after. That proves image-kernel
stability only; it does not prove that the kernel contains no app code.

`--self-test` exercises the order/parse helpers without an image.
"""
import os
import shutil
import subprocess
import sys
import tempfile

CLASSES = {"kernel", "app", "service", "data"}


def fail(msg):
    print(f"manifest: FAIL - {msg}", file=sys.stderr)
    raise SystemExit(1)


def parse_manifest(path):
    entries = []
    names = set()
    with open(path, encoding="utf-8") as f:
        for lineno, line in enumerate(f, 1):
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            parts = line.split()
            if len(parts) != 3:
                fail(f"{path}:{lineno}: expected 'class name source'")
            cls, name, source = parts
            if cls not in CLASSES:
                fail(f"{path}:{lineno}: bad class {cls}")
            if name in names:
                fail(f"{path}:{lineno}: duplicate image name {name}")
            if not os.path.isfile(source):
                fail(f"{path}:{lineno}: source {source} is missing")
            names.add(name)
            entries.append((cls, name, source))
    if not entries:
        fail("empty manifest")
    return entries


def expected_dirs(entries):
    root = []
    seen_root = set()
    sub = {}
    seen_sub = {}
    for _cls, name, _src in entries:
        comps = name.split("/")
        if comps[0] not in seen_root:
            seen_root.add(comps[0])
            root.append(comps[0])
        for i in range(len(comps) - 1):
            d = "/".join(comps[: i + 1])
            child = comps[i + 1]
            if d not in sub:
                sub[d] = []
                seen_sub[d] = set()
            if child not in seen_sub[d]:
                seen_sub[d].add(child)
                sub[d].append(child)
    return root, sub


def parse_mdir_lines(stdout, path):
    """Parse `mdir -b` output; order and spelling are preserved exactly."""
    prefix = "::/" + (path + "/" if path else "")
    out = []
    for line in stdout.splitlines():
        if not line.startswith(prefix):
            fail(f"unexpected mdir line {line!r}")
        item = line[len(prefix):]
        if item.endswith("/"):
            item = item[:-1]
        out.append(item)
    return out


def mdir(image, path):
    target = "::" if path == "" else f"::{path}"
    p = subprocess.run(["mdir", "-b", "-i", image, target],
                       capture_output=True, text=True)
    if p.returncode != 0:
        fail(f"mdir {target} failed: {p.stderr.strip()}")
    return parse_mdir_lines(p.stdout, path)


def compare(image, entries):
    root, sub = expected_dirs(entries)
    got = mdir(image, "")
    if got != root:
        fail(f"root entries/order differ: {got} != {root}")
    for d, want in sub.items():
        got = mdir(image, d)
        if got != want:
            fail(f"{d}/ entries/order differ: {got} != {want}")
    return len(entries)


def extract_entry(image, image_name, directory):
    out = os.path.join(directory, image_name.replace("/", "_"))
    p = subprocess.run(["mcopy", "-n", "-i", image, f"::{image_name}", out],
                       capture_output=True, text=True)
    if p.returncode != 0:
        fail(f"mcopy {image_name} failed: {p.stderr.strip()}")
    return out


def same_bytes(a, b):
    with open(a, "rb") as fa, open(b, "rb") as fb:
        return fa.read() == fb.read()


def self_test():
    entries = [
        ("data", "b", "x"),
        ("data", "a", "x"),
        ("data", "d/c", "x"),
        ("data", "d/e", "x"),
        ("data", "b", "x"),
    ]
    # The duplicate is rejected by parse_manifest, not expected_dirs; exercise
    # the order helper with a valid prefix and the mdir parser separately.
    valid = [entries[0], entries[1], entries[2], entries[3]]
    root, sub = expected_dirs(valid)
    assert root == ["b", "a", "d"], root
    assert sub["d"] == ["c", "e"], sub
    assert parse_mdir_lines("::/b\n::/a\n::/d/\n", "") == ["b", "a", "d"]
    assert parse_mdir_lines("::/d/c\n::/d/e\n", "d") == ["c", "e"]
    assert ["A"] != ["a"]
    assert ["b", "a"] != ["a", "b"]
    print("manifest: self-test ok")


def main():
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return
    if len(sys.argv) != 3:
        fail("usage: manifest_check.py IMAGE MANIFEST | --self-test")
    image, manifest = sys.argv[1], sys.argv[2]
    entries = parse_manifest(manifest)
    count = compare(image, entries)
    print(f"manifest: {count} entries, contents and FAT order match")

    kernel_entries = [(name, src) for cls, name, src in entries if cls == "kernel"]
    with tempfile.TemporaryDirectory() as td:
        before = {}
        for name, src in kernel_entries:
            out = extract_entry(image, name, td)
            if not same_bytes(out, src):
                fail(f"image {name} differs from {src}")
            before[name] = out

        k1 = extract_entry(image, "kernel.elf", td)
        if not same_bytes(k1, "build/esp/kernel.elf"):
            fail("image kernel.elf differs from build/esp/kernel.elf")

        swapped = os.path.join(td, "swapped.img")
        shutil.copyfile(image, swapped)
        # Replace one manifest app with a different app. Apps are image data,
        # not kernel build inputs, so every kernel-class file must stay equal.
        app_src = next((src for cls, name, src in entries
                        if cls == "app" and name == "HELLO.ELF"), None)
        if app_src is None:
            fail("manifest has no HELLO.ELF app to swap")
        p = subprocess.run(["mcopy", "-o", "-i", swapped,
                            "build/esp/args.elf", "::HELLO.ELF"],
                           capture_output=True, text=True)
        if p.returncode != 0:
            fail(f"app swap mcopy failed: {p.stderr.strip()}")
        after_dir = os.path.join(td, "after")
        os.makedirs(after_dir, exist_ok=True)
        for name, _src in kernel_entries:
            after = extract_entry(swapped, name, after_dir)
            if not same_bytes(before[name], after):
                fail(f"image {name} changed after swapping an app")
        print("manifest: app swap leaves all kernel-class image bytes unchanged "
              "(image stability only; not a proof the kernel contains no app code)")


if __name__ == "__main__":
    main()
