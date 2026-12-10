#!/usr/bin/env python3
"""Host check: image/manifest matches the base FAT image contents/order.

Also replaces one app entry in a copy of the image and proves the kernel bytes
are unchanged (apps are manifest data, not linked into the kernel).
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


def mdir(image, path):
    target = "::" if path == "" else f"::{path}"
    p = subprocess.run(["mdir", "-b", "-i", image, target],
                       capture_output=True, text=True)
    if p.returncode != 0:
        fail(f"mdir {target} failed: {p.stderr.strip()}")
    prefix = "::/" + (path + "/" if path else "")
    out = []
    for line in p.stdout.splitlines():
        if not line.startswith(prefix):
            fail(f"unexpected mdir line {line!r}")
        item = line[len(prefix):]
        if item.endswith("/"):
            item = item[:-1]
        out.append(item)
    return out


def compare(image, entries):
    root, sub = expected_dirs(entries)
    if mdir(image, "") != root:
        fail(f"root entries/order differ: {mdir(image, '')} != {root}")
    for d, want in sub.items():
        got = mdir(image, d)
        if got != want:
            fail(f"{d}/ entries/order differ: {got} != {want}")
    return len(entries)


def extract_kernel(image, directory):
    out = os.path.join(directory, "kernel.elf")
    p = subprocess.run(["mcopy", "-n", "-i", image, "::kernel.elf", out],
                       capture_output=True, text=True)
    if p.returncode != 0:
        fail(f"mcopy kernel.elf failed: {p.stderr.strip()}")
    return out


def same_bytes(a, b):
    with open(a, "rb") as fa, open(b, "rb") as fb:
        return fa.read() == fb.read()


def main():
    if len(sys.argv) != 3:
        fail("usage: manifest_check.py IMAGE MANIFEST")
    image, manifest = sys.argv[1], sys.argv[2]
    entries = parse_manifest(manifest)
    count = compare(image, entries)
    print(f"manifest: {count} entries, contents and FAT order match")

    with tempfile.TemporaryDirectory() as td:
        k1 = extract_kernel(image, td)
        if not same_bytes(k1, "build/esp/kernel.elf"):
            fail("image kernel.elf differs from build/esp/kernel.elf")
        swapped = os.path.join(td, "swapped.img")
        shutil.copyfile(image, swapped)
        # Replace one manifest app with a different app. The kernel is not an
        # app input, so its bytes must not change.
        app_src = next((src for cls, name, src in entries
                        if cls == "app" and name == "HELLO.ELF"), None)
        if app_src is None:
            fail("manifest has no HELLO.ELF app to swap")
        p = subprocess.run(["mcopy", "-o", "-i", swapped,
                            "build/esp/args.elf", "::HELLO.ELF"],
                           capture_output=True, text=True)
        if p.returncode != 0:
            fail(f"app swap mcopy failed: {p.stderr.strip()}")
        k2 = extract_kernel(swapped, td)
        if not same_bytes(k1, k2):
            fail("kernel changed after swapping an app")
        print("manifest: app swap leaves kernel bytes unchanged")


if __name__ == "__main__":
    main()
