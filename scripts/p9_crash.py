#!/usr/bin/env python3
"""Deterministic P9 save crash test on a private copy of the built image.

Three offsets are exercised:
  save: temp-write  (temp entry created, before/while writing it)
  save: rename      (temp complete/durable, before the one-sector rename)
  save: renamed     (rename durable, old chain freed)
The editor pauses for one second at each marker only while a root SAVE.HOLD
exists. The host kills QEMU with SIGKILL at the marker, runs fsck.fat -n, boots
the same copy again, and checks that CRASH.TXT is exactly the old or new text.
The production image is never modified: every case gets its own copy.
"""
import os
import re
import shutil
import socket
import subprocess
import sys
import time

QEMU = os.environ.get("QEMU", "qemu-system-x86_64")
CODE = os.environ.get("OVMF_CODE", "")
VARS = os.environ.get("OVMF_VARS", "")
BOOT_TIMEOUT = 60
MARK_TIMEOUT = 30
BAD = re.compile(r"(?i)(cross-link|lost chain|directory entry|corrupt|invalid|bad cluster)")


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


def fsck(image):
    p = subprocess.run(["fsck.fat", "-n", image], capture_output=True, text=True)
    text = (p.stdout + p.stderr).strip()
    if p.returncode not in (0, 1):
        fail(f"fsck.fat exited {p.returncode}: {text[-500:]}")
    if BAD.search(text):
        fail(f"fsck.fat structural error: {text[-500:]}")
    return text


def boot(image, vars_path):
    q = Qemu(image, vars_path)
    q.wait(b"$ ", BOOT_TIMEOUT)
    return q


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
        return "new"
    if "old" in lines:
        return "old"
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
    f = fsck(image)
    with open(os.path.join(d, "fsck.txt"), "w") as out:
        out.write(f + "\n")
    # Reboot the same copy with fresh firmware variables.
    vars2 = os.path.join(d, "vars2.fd")
    shutil.copyfile(VARS, vars2)
    q2 = boot(image, vars2)
    try:
        got = read_target(q2)
    finally:
        serial = q2.buf
        q2.kill()
    with open(os.path.join(d, "serial-after-reboot.log"), "wb") as out:
        out.write(serial)
    if got != want:
        fail(f"{marker}: CRASH.TXT is {got}, expected {want}")
    print(f"crash: {marker} -> {got}; fsck clean (allowed temp/FSInfo)")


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
        ("save: rename", "old"),
        ("save: renamed", "new"),
    ):
        case(base, artifacts, marker, want)
    print("crash: ok (old-or-new, no structural fsck damage)")
    print(f"crash: artifacts {os.path.relpath(artifacts)}")


if __name__ == "__main__":
    main()
