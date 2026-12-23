#!/usr/bin/env python3
"""Deterministic disk-full E2E test on a private FAT16 image copy.

Builds a near-full copy of build/os.img (host mcopy filler leaves a few free
clusters), boots it headless, then drives the user shell over COM1:

  1. `df` total/free/used matches the BPB cluster count and the FAT scan;
  2. a small `wr` allocates one cluster and `df` free drops by one cluster;
  3. `cp big.bin KEEP.TXT` fails with `cp: ... write error`, leaves the old
     KEEP.TXT intact, removes KEEP.TXT.tmp and restores free space;
  4. `wr` files consume the remaining clusters until `df` reports free 0;
  5. appending to a full-cluster file (`wr -a FULL.TXT`), `cp` to a new file
     and `wr` of a new file all fail cleanly without corrupting data;
  6. sync + exit + kernel `poweroff` (ACPI S5), then host fsck.fat -n must be
     clean and mtype must show the preserved files with no *.tmp leftovers.

Outputs build/diskfull/{os.img,serial.log,fsck.out,...}; prints
`diskfull: ok` on success and exits 1 on failure.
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
BASE = sys.argv[1] if len(sys.argv) > 1 else "build/os.img"
DIR = "build/diskfull"
IMG = os.path.join(DIR, "os.img")
VARS_COPY = os.path.join(DIR, "VARS.fd")
SERIAL = os.path.join(DIR, "serial.log")
BOOT_TIMEOUT = 90
CMD_TIMEOUT = 30
RESERVE_CLUSTERS = 5


def fail(msg):
    print(f"diskfull: FAIL - {msg}", file=sys.stderr)
    raise SystemExit(1)


def run(cmd, check=True):
    p = subprocess.run(cmd, capture_output=True, text=True)
    if check and p.returncode != 0:
        fail(f"{' '.join(cmd)} failed: {(p.stdout + p.stderr).strip()[-400:]}")
    return p


class Geometry:
    def __init__(self, path):
        b = open(path, "rb").read(512)
        if b[510] != 0x55 or b[511] != 0xAA:
            fail("not a FAT boot sector")
        self.bps = struct.unpack_from("<H", b, 11)[0]
        self.spc = b[13]
        self.reserved = struct.unpack_from("<H", b, 14)[0]
        self.nfats = b[16]
        self.root_entries = struct.unpack_from("<H", b, 17)[0]
        self.total = struct.unpack_from("<H", b, 19)[0] or struct.unpack_from("<I", b, 32)[0]
        self.fat_sectors = struct.unpack_from("<H", b, 22)[0]
        if self.bps != 512 or self.spc == 0 or self.fat_sectors == 0:
            fail("expected a FAT16 512-byte-sector image")
        self.root_sectors = (self.root_entries * 32 + self.bps - 1) // self.bps
        self.data_start = self.reserved + self.nfats * self.fat_sectors + self.root_sectors
        self.clusters = (self.total - self.data_start) // self.spc
        self.cluster_bytes = self.spc * self.bps
        self.fat_off = self.reserved * self.bps

    def free_clusters(self, path):
        with open(path, "rb") as f:
            f.seek(self.fat_off)
            fat = f.read(self.fat_sectors * 512)
        free = 0
        for c in range(2, self.clusters + 2):
            off = c * 2
            if off + 2 > len(fat):
                break
            if struct.unpack_from("<H", fat, off)[0] == 0:
                free += 1
        return free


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
        self.sock = None
        deadline = time.time() + BOOT_TIMEOUT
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
        self.buf = bytearray()
        self.seq = 0

    def close(self):
        if self.sock is not None:
            try:
                self.sock.close()
            except OSError:
                pass
            self.sock = None

    def kill(self):
        self.close()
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

    def send(self, data):
        self.sock.sendall(data)

    def pump(self, deadline):
        self.sock.settimeout(0.1)
        while time.time() < deadline:
            try:
                b = self.sock.recv(8192)
            except socket.timeout:
                if self.proc.poll() is not None:
                    return False
                continue
            except OSError:
                return False
            if not b:
                return False
            self.buf.extend(b)
            if len(self.buf) > 4 * 1024 * 1024:
                del self.buf[: len(self.buf) - 2 * 1024 * 1024]
            return True
        return True

    def wait_raw(self, needle, timeout, what):
        end = time.time() + timeout
        while time.time() < end:
            if needle in self.buf:
                return
            if not self.pump(min(end, time.time() + 0.2)):
                break
        self.kill()
        with open(SERIAL, "wb") as f:
            f.write(self.buf)
        tail = bytes(self.buf[-800:]).decode(errors="replace")
        fail(f"timed out waiting for {what}; last={tail!r}")

    def wait_line(self, marker, timeout, what):
        end = time.time() + timeout
        pat = ("\n" + marker + "\n").encode()
        while time.time() < end:
            norm = bytes(self.buf).replace(b"\r", b"").replace(b"\x1b[?25h", b"")
            if pat in norm:
                return
            if not self.pump(min(end, time.time() + 0.2)):
                break
        self.kill()
        with open(SERIAL, "wb") as f:
            f.write(self.buf)
        tail = bytes(self.buf[-800:]).decode(errors="replace")
        fail(f"timed out waiting for {what}; last={tail!r}")

    def begin(self):
        self.wait_raw(b"$ ", BOOT_TIMEOUT, "the user shell prompt")
        self.boot_end = len(self.buf)

    def run(self, line, timeout=CMD_TIMEOUT):
        self.seq += 1
        marker = f"__DF{self.seq}__"
        start = len(self.buf)
        self.send((line + "; echo " + marker + "\n").encode())
        self.wait_line(marker, timeout, f"marker after {line!r}")
        raw = (
            bytes(self.buf[start:])
            .decode("utf-8", errors="replace")
            .replace("\r", "")
            .replace("\x1b[?25h", "")
        )
        lines = raw.split("\n")
        # The echoed input line is the first line containing the marker
        # (the shell echoes `line; echo MARKER`).
        idx = None
        for i, l in enumerate(lines):
            if marker in l:
                idx = i
                break
        if idx is None:
            fail(f"marker {marker} not found in output for {line!r}")
        out = []
        for l in lines[idx + 1 :]:
            if l == marker:
                break
            out.append(l)
        with open(SERIAL, "a", encoding="utf-8") as f:
            f.write(f"$ {line}\n")
            for l in out:
                f.write(l + "\n")
        return out

    def finish_poweroff(self):
        # Leave the user shell, then use the kernel shell's `poweroff` builtin
        # (sync + ACPI S5). The shell script's last line `sync; echo ...`
        # already flushed; the kernel powers off and QEMU exits.
        self.send(b"exit\n")
        self.wait_raw(b"> ", CMD_TIMEOUT, "the kernel shell prompt")
        self.send(b"poweroff\n")
        try:
            rc = self.proc.wait(timeout=25)
        except subprocess.TimeoutExpired:
            self.kill()
            fail("QEMU did not exit within 25s after kernel `poweroff`")
        self.close()
        return rc


DF_ROW = re.compile(r"^/[ ]+(\d+)[ ]+(\d+)[ ]+(\d+)$")


def parse_df(lines):
    rows = [DF_ROW.match(l) for l in lines]
    rows = [m for m in rows if m]
    if len(rows) != 1:
        fail(f"expected one df row, got lines {lines!r}")
    m = rows[0]
    return int(m.group(1)), int(m.group(2)), int(m.group(3))


def expect_contains(lines, needle, what):
    if not any(needle in l for l in lines):
        fail(f"{what}: missing {needle!r} in {lines!r}")


def expect_line(lines, needle, what):
    if needle not in lines:
        fail(f"{what}: missing exact line {needle!r} in {lines!r}")


def fsck(path):
    p = run(["fsck.fat", "-n", path], check=False)
    text = (p.stdout + p.stderr).strip()
    with open(os.path.join(DIR, "fsck.out"), "w") as f:
        f.write(text + "\n")
    if p.returncode != 0 or re.search(r"(?i)corrupt|bad cluster|cross-link|lost chain|orphan|differ", text):
        fail(f"fsck.fat -n reports problems (rc {p.returncode}): {text[-600:]}")
    return text


def mtype(path, image):
    p = run(["mtype", "-i", image, path], check=False)
    if p.returncode != 0:
        fail(f"mtype {path} failed: {p.stderr.strip()}")
    return p.stdout


def main():
    if not CODE or not VARS:
        fail("OVMF_CODE / OVMF_VARS must be set (run inside nix develop)")
    if not os.path.exists(BASE):
        fail(f"base image {BASE} is missing")
    shutil.rmtree(DIR, ignore_errors=True)
    os.makedirs(DIR)
    shutil.copyfile(BASE, IMG)
    shutil.copyfile(VARS, VARS_COPY)
    os.chmod(VARS_COPY, 0o644)
    # VARS may be read-only; make the copy writable.
    try:
        os.chmod(VARS_COPY, 0o644)
    except OSError:
        pass
    open(SERIAL, "w").close()

    g = Geometry(IMG)
    free0 = g.free_clusters(IMG)
    reserve = RESERVE_CLUSTERS
    if free0 < reserve + 4:
        fail(f"base image has too little free space ({free0} clusters)")
    # Host fixtures: preserved old target, a full-cluster file for append
    # failure, and the near-full filler.
    keep = os.path.join(DIR, "keep.txt")
    with open(keep, "wb") as f:
        f.write(b"old-keep\n")
    full = os.path.join(DIR, "full.txt")
    with open(full, "wb") as f:
        f.write(b"F" * g.cluster_bytes)
    run(["mcopy", "-o", "-i", IMG, keep, "::KEEP.TXT"])
    run(["mcopy", "-o", "-i", IMG, full, "::FULL.TXT"])
    free_after_fixtures = g.free_clusters(IMG)
    filler_clusters = free_after_fixtures - reserve
    if filler_clusters <= 0:
        fail(f"not enough free clusters for filler (free {free_after_fixtures})")
    filler = os.path.join(DIR, "filler.bin")
    with open(filler, "wb") as f:
        f.truncate(filler_clusters * g.cluster_bytes)
    run(["mcopy", "-o", "-i", IMG, filler, "::BIGFILL.BIN"])
    free = g.free_clusters(IMG)
    if not (3 <= free <= reserve + 3):
        fail(f"filler left {free} free clusters (wanted about {reserve})")
    total_bytes = g.clusters * g.cluster_bytes
    cluster_bytes = g.cluster_bytes

    q = Qemu(IMG, VARS_COPY)
    try:
        q.begin()
        df_total, df_used, df_free = parse_df(q.run("df"))
        if df_total != total_bytes:
            fail(f"df total {df_total} != BPB total {total_bytes}")
        if df_used + df_free != df_total:
            fail(f"df used+free != total ({df_used}+{df_free}!={df_total})")
        if df_free != free * cluster_bytes:
            fail(f"df free {df_free} != FAT free {free * cluster_bytes}")
        if not (df_free > 0 and df_free <= reserve * cluster_bytes):
            fail(f"df free {df_free} is not near full")

        # A small write allocates exactly one cluster.
        out = q.run("wr /small.txt hello")
        if any("error" in l.lower() for l in out):
            fail(f"small wr failed: {out!r}")
        f1 = parse_df(q.run("df"))[2]
        if f1 != df_free - cluster_bytes:
            fail(f"small write changed free {df_free} -> {f1}, expected -{cluster_bytes}")

        # cp big.bin over an existing target fails on disk full: old target
        # intact, temp removed, free space restored.
        out = q.run("cp big.bin /KEEP.TXT")
        expect_contains(out, "cp: /KEEP.TXT: write error", "cp disk full")
        expect_line(out, "sh: cp: exited with status 1", "cp disk full status")
        expect_line(q.run("cat /KEEP.TXT"), "old-keep", "KEEP.TXT after failed cp")
        f2 = parse_df(q.run("df"))[2]
        if f2 != f1:
            fail(f"failed cp changed free {f1} -> {f2}")
        out = q.run("ls /KEEP.TXT.tmp")
        expect_contains(out, "ls: /KEEP.TXT.tmp: not found", "temp cleanup")
        expect_line(out, "sh: ls: exited with status 1", "temp cleanup status")

        # Fill every remaining cluster with small one-cluster files.
        left = f2 // cluster_bytes
        if left > 32:
            fail(f"unexpectedly many clusters left to fill ({left})")
        for i in range(left):
            out = q.run(f"wr /fill{i}.txt X")
            if any("error" in l.lower() for l in out):
                fail(f"fill{i} write failed with {left - i} clusters left: {out!r}")
        d_total, d_used, d_free = parse_df(q.run("df"))
        if d_free != 0 or d_used != d_total:
            fail(f"df at full is not zero-free: total={d_total} used={d_used} free={d_free}")

        # Appending to a file whose only cluster is full needs a new cluster.
        out = q.run("wr -a /FULL.TXT x")
        expect_contains(out, "wr: /FULL.TXT: write error", "append on full disk")
        expect_line(out, "sh: wr: exited with status 1", "append on full disk status")
        if not any(re.match(rf"^FULL\.TXT +{cluster_bytes}$", l) for l in q.run("ls /FULL.TXT")):
            fail(f"FULL.TXT size: {q.run('ls /FULL.TXT')!r}")
        # New-file cp and wr fail without leaving a target or temp behind.
        out = q.run("cp demo.txt /newcopy.txt")
        expect_contains(out, "cp: /newcopy.txt: write error", "cp new file full")
        expect_line(out, "sh: cp: exited with status 1", "cp new file full status")
        out = q.run("ls /newcopy.txt")
        expect_contains(out, "ls: /newcopy.txt: not found", "no newcopy.txt")
        out = q.run("ls /newcopy.txt.tmp")
        expect_contains(out, "ls: /newcopy.txt.tmp: not found", "no newcopy temp")
        out = q.run("wr /fullnew.txt hi")
        expect_contains(out, "wr: /fullnew.txt: write error", "wr new file full")
        expect_line(out, "sh: wr: exited with status 1", "wr new file full status")
        q.run("rm /fullnew.txt")
        out = q.run("cat /KEEP.TXT")
        expect_line(out, "old-keep", "KEEP.TXT still intact")
        out = q.run("sync")
        if any("failed" in l for l in out):
            fail(f"sync failed: {out!r}")
        rc = q.finish_poweroff()
        if rc != 0:
            fail(f"QEMU exited {rc} after poweroff")
    except SystemExit:
        q.kill()
        raise
    except Exception as e:
        q.kill()
        fail(f"unexpected error: {e}")
    q.close()

    with open(SERIAL, "rb") as f:
        serial = f.read().decode("utf-8", errors="replace")
    if "KERNEL PANIC" in serial or "EXCEPTION" in serial or "process: fault" in serial:
        fail("kernel exception/panic/process fault during disk-full test")

    text = fsck(IMG)
    kept = mtype("::KEEP.TXT", IMG)
    if kept != "old-keep\n":
        fail(f"::KEEP.TXT content changed: {kept!r}")
    full_got = mtype("::FULL.TXT", IMG)
    if full_got != "F" * cluster_bytes:
        fail("::FULL.TXT content changed")
    small_got = mtype("::small.txt", IMG)
    if small_got != "hello\n":
        fail(f"::small.txt content wrong: {small_got!r}")
    listing = run(["mdir", "-b", "-i", IMG, "::"]).stdout.lower()
    if re.search(r"^::/.*\.(tmp|bak)$", listing, re.MULTILINE):
        fail("leftover *.tmp/*.bak entry on the image")
    if "::/bigfill.bin" not in listing:
        fail("filler BIGFILL.BIN missing from the image")
    print("diskfull: ok (df matches BPB, near-full write/cp/wr failures clean, fsck clean)")


if __name__ == "__main__":
    main()
