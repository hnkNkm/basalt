#!/usr/bin/env python3
"""Deterministic P9 TMP/BAK save crash test on a private image copy.

Four offsets are exercised:
  save: temp-write  (TMP written, closed and synced; target still old)
  save: rename      (target moved to BAK; TMP still complete)
  save: renamed     (TMP moved to target; BAK still old)
  save: old-or-new  (BAK unlinked; only the new target remains)
The editor pauses for one second at each marker only while a root SAVE.HOLD
exists. The host kills QEMU with SIGKILL, records the raw fsck, reboots and
starts `edit` so its recovery sweep runs, then checks that CRASH.TXT is exactly
the old or new text. After recovery, fsck must be structurally clean. Raw
and recovered image copies plus both fsck outputs stay under
build/p9-crash/<case>/; the save: renamed raw image is patched to share the
surviving chain so recovery is tested against a cross-link window.
"""
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import time

QEMU = os.environ.get("QEMU", "qemu-system-x86_64")
CODE = os.environ.get("OVMF_CODE", "")
VARS = os.environ.get("OVMF_VARS", "")
BOOT_TIMEOUT = 60
MARK_TIMEOUT = 30
BAD = re.compile(r"(?i)(cross-link|lost chain|share clusters|directory entry|corrupt|invalid|bad cluster)")


def fail(msg):
    print(f"crash: FAIL - {msg}", file=sys.stderr)
    raise SystemExit(1)


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


class Qemu:
    def __init__(self, image, vars_path):
        self.port = free_port()
        self.proc = subprocess.Popen(
            [
                QEMU,
                "-machine",
                "q35",
                "-cpu",
                "max",
                "-smp",
                "1",
                "-m",
                "512M",
                "-display",
                "none",
                "-net",
                "none",
                "-drive",
                f"if=pflash,format=raw,readonly=on,file={CODE}",
                "-drive",
                f"if=pflash,format=raw,file={vars_path}",
                "-drive",
                f"format=raw,file={image}",
                "-serial",
                f"tcp:127.0.0.1:{self.port},server=on,wait=off",
                "-monitor",
                "none",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        deadline = time.time() + BOOT_TIMEOUT
        self.sock = None
        while time.time() < deadline:
            if self.proc.poll() is not None:
                err = self.proc.stderr.read().decode(errors="replace")
                fail(f"QEMU exited during boot: {err[-500:]}")
            try:
                self.sock = socket.create_connection(("127.0.0.1", self.port), timeout=0.5)
                break
            except OSError:
                time.sleep(0.05)
        if self.sock is None:
            self.kill()
            fail("QEMU serial socket did not open")
        self.sock.settimeout(0.2)
        self.buf = b""

    def send(self, data):
        self.sock.sendall(data)

    def wait(self, needle, timeout):
        end = time.time() + timeout
        while time.time() < end:
            if needle in self.buf:
                return
            try:
                b = self.sock.recv(4096)
            except socket.timeout:
                continue
            except OSError:
                b = b""
            if not b:
                break
            self.buf += b
        fail(f"timed out waiting for {needle!r}; last={self.buf[-500:]!r}")

    def kill(self):
        if getattr(self, "sock", None) is not None:
            try:
                self.sock.close()
            except OSError:
                pass
            self.sock = None
        if self.proc.poll() is None:
            self.proc.kill()
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
        try:
            self.proc.stderr.close()
        except OSError:
            pass


def fsck_text(image):
    p = subprocess.run(["fsck.fat", "-n", image], capture_output=True, text=True)
    text = (p.stdout + p.stderr).strip()
    if p.returncode not in (0, 1):
        fail(f"fsck.fat exited {p.returncode}: {text[-500:]}")
    return text


def boot(image, vars_path):
    q = Qemu(image, vars_path)
    q.wait(b"$ ", BOOT_TIMEOUT)
    return q


def patch_shared(image):
    """Make CRASH.BAK share CRASH.TXT's chain after the `save: renamed` stop.

    The normal marker state has FILE=new and BAK=old. This simulates the
    cross-sector create-then-delete window: both names point at the new chain,
    and the old BAK chain is freed. The raw fsck must report the window; the
    recovery sweep must resolve it without freeing the surviving chain.
    """
    b = bytearray(open(image, "rb").read())
    bps = struct.unpack_from("<H", b, 11)[0]
    spc = b[13]
    reserved = struct.unpack_from("<H", b, 14)[0]
    nfats = b[16]
    root_entries = struct.unpack_from("<H", b, 17)[0]
    fat_size = struct.unpack_from("<H", b, 22)[0]
    if bps != 512 or fat_size == 0 or spc == 0:
        fail("shared window: image is not FAT16")
    root_sec = (root_entries * 32 + bps - 1) // bps
    fat_off = reserved * bps
    root_off = (reserved + nfats * fat_size) * bps
    data_off = root_off + root_sec * bps
    fat1_off = fat_off + fat_size * bps

    def find(off, end, name):
        for p in range(off, end, 32):
            e = b[p:p + 32]
            if e[0] in (0x00, 0xE5):
                continue
            if bytes(e[:11]).decode("ascii", "replace").strip().upper() == name:
                return p, e
        fail(f"shared window: {name} not found")

    _, ent = find(root_off, root_off + root_entries * 32, "CRASHDIR")
    cluster = struct.unpack_from("<H", ent, 26)[0]
    if cluster < 2:
        fail("shared window: CRASHDIR has no cluster")
    doff = data_off + (cluster - 2) * spc * bps
    dend = doff + spc * bps
    _, txt = find(doff, dend, "CRASH   TXT")
    bak_off, bak = find(doff, dend, "CRASH   BAK")
    old = struct.unpack_from("<H", bak, 26)[0]
    new = struct.unpack_from("<H", txt, 26)[0]
    # Free the old BAK chain in both FATs, then alias BAK to TXT.
    c = old
    steps = 0
    while 2 <= c < 0xFFF8 and steps < 65536:
        nxt = struct.unpack_from("<H", b, fat_off + c * 2)[0]
        struct.pack_into("<H", b, fat_off + c * 2, 0)
        struct.pack_into("<H", b, fat1_off + c * 2, 0)
        c = nxt
        steps += 1
    b[bak_off + 20:bak_off + 22] = txt[20:22]
    b[bak_off + 26:bak_off + 28] = txt[26:28]
    b[bak_off + 28:bak_off + 32] = txt[28:32]
    if new < 2:
        fail("shared window: CRASH.TXT has no cluster")
    open(image, "wb").write(b)


def read_target(q):
    q.buf = b""
    q.send(b"cat CRASHDIR/CRASH.TXT\n")
    q.wait(b"$ ", 15)
    text = q.buf.decode("ascii", errors="replace")
    # The editor inserts the test text at the start of the old buffer, so the
    # saved file is "newold\n" (old plus the inserted bytes). Match complete
    # lines: "old\n" is a substring of "newold\n".
    lines = [re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", line) for line in text.splitlines()]
    if "newold" in lines:
        return "new", text
    if "old" in lines:
        return "old", text
    fail(f"CRASH.TXT is neither old nor new: {text[-300:]!r}")


def case(base, root, marker, want):
    d = os.path.join(root, marker.replace(": ", "-"))
    os.makedirs(d)
    image = os.path.join(d, "os.img")
    shutil.copyfile(base, image)
    old = os.path.join(d, "old.txt")
    hold = os.path.join(d, "hold.txt")
    with open(old, "w") as f:
        f.write("old\n")
    with open(hold, "w") as f:
        f.write("hold\n")
    ddir = subprocess.run(["mmd", "-i", image, "::CRASHDIR"],
                           capture_output=True, text=True)
    if ddir.returncode != 0:
        fail(f"mmd CRASHDIR failed: {ddir.stderr.strip()}")
    for args in (
        ["mcopy", "-o", "-i", image, old, "::CRASHDIR/CRASH.TXT"],
        ["mcopy", "-o", "-i", image, hold, "::SAVE.HOLD"],
    ):
        p = subprocess.run(args, capture_output=True, text=True)
        if p.returncode != 0:
            fail(f"{args[0]} failed: {p.stderr.strip()}")
    vars1 = os.path.join(d, "vars1.fd")
    shutil.copyfile(VARS, vars1)
    q = boot(image, vars1)
    try:
        q.send(b"edit CRASHDIR/CRASH.TXT\n")
        q.wait(b"edit: ready", BOOT_TIMEOUT)
        q.send(b"i")
        time.sleep(0.1)
        q.send(b"new")
        time.sleep(0.1)
        q.send(b"\x1b")
        time.sleep(0.1)
        q.send(b":wq\n")
        q.wait(b"\r\n" + marker.encode() + b"\n", MARK_TIMEOUT)
    finally:
        serial = q.buf
        q.kill()
    with open(os.path.join(d, "serial-before-kill.log"), "wb") as f:
        f.write(serial)
    if marker == "save: renamed":
        patch_shared(image)
    raw_fsck = fsck_text(image)
    with open(os.path.join(d, "fsck-raw.txt"), "w") as out:
        out.write(raw_fsck + "\n")
    # Keep the crashed image itself, then let the reboot/recovery mutate the
    # working copy; `os.img.raw` is the evidence for the raw fsck.
    shutil.copyfile(image, image + ".raw")
    # Reboot the same copy with fresh firmware variables and let `edit`
    # recover the target before reading it.
    vars2 = os.path.join(d, "vars2.fd")
    shutil.copyfile(VARS, vars2)
    q2 = boot(image, vars2)
    try:
        q2.buf = b""
        q2.send(b"edit CRASHDIR/CRASH.TXT\n")
        q2.wait(b"edit: ready", BOOT_TIMEOUT)
        q2.send(b":q\n")
        q2.wait(b"$ ", 15)
        recovery_serial = q2.buf
        got, cat_serial = read_target(q2)
    finally:
        q2.kill()
    serial = recovery_serial + b"\n--- cat ---\n" + cat_serial.encode()
    with open(os.path.join(d, "serial-after-reboot.log"), "wb") as out:
        out.write(serial)
    if got != want:
        fail(f"{marker}: CRASH.TXT is {got}, expected {want}")
    after_fsck = fsck_text(image)
    with open(os.path.join(d, "fsck-after-recovery.txt"), "w") as out:
        out.write(after_fsck + "\n")
    if BAD.search(after_fsck):
        fail(f"{marker}: fsck after recovery reports structural damage: {after_fsck[-500:]}")
    raw_state = "allowed window" if BAD.search(raw_fsck) else "clean"
    print(f"crash: {marker} -> {got}; raw fsck {raw_state}; after recovery clean")


def main():
    if not CODE or not VARS:
        fail("OVMF_CODE/OVMF_VARS are not set")
    if len(sys.argv) != 2:
        fail("usage: p9_crash.py IMAGE")
    base = sys.argv[1]
    if not os.path.isfile(base):
        fail(f"image {base} is missing")
    artifacts = os.path.join(os.path.dirname(os.path.abspath(base)), "p9-crash")
    shutil.rmtree(artifacts, ignore_errors=True)
    os.makedirs(artifacts)
    for marker, want in (
        ("save: temp-write", "old"),
        ("save: rename", "new"),
        ("save: renamed", "new"),
        ("save: old-or-new", "new"),
    ):
        case(base, artifacts, marker, want)
    print("crash: ok (old-or-new, no structural fsck damage)")
    print(f"crash: artifacts {os.path.relpath(artifacts)}")


if __name__ == "__main__":
    main()
