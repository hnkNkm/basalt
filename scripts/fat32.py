#!/usr/bin/env python3
"""FAT32 + MBR partition E2E test on a small private image (40-42 MiB).

Builds an MBR-partitioned FAT32 image (partition 1 at LBA 2048, type 0x0c,
512-byte clusters via `mformat -F -c 1`), installs the UEFI loader, kernel,
user shell and the tools used by the test, boots it headless and drives the
user shell over COM1:

  - boot log shows `[os] fat: MBR partition type 0x0c at LBA 2048` and
    `[os] fat: FAT32 mounted,` (root cluster, FSInfo invalidation path);
  - `df` total/free/used matches the FAT32 BPB and a host FAT scan;
  - `wr`/`cat`/`stat`/`ls -l`/`du`, mkdir/rmdir with files in a subdirectory,
    a long file name, and `date -s` + `touch` mtime update on FAT32;
  - `sync`, exit to the kernel shell, `poweroff` (ACPI S5);
  - the extracted partition passes `fsck.fat -n` clean, mtype sees the LFN
    file, and no *.tmp remains.

Prints `fat32: ok`; build outputs go under build/fat32/.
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
DIR = "build/fat32"
IMG = os.path.join(DIR, "os.img")
PART = os.path.join(DIR, "part.img")
VARS_COPY = os.path.join(DIR, "VARS.fd")
SERIAL = os.path.join(DIR, "serial.log")
START_LBA = 2048
PART_BYTES = 42 * 1024 * 1024
BOOT_TIMEOUT = 90
CMD_TIMEOUT = 30
ESP = "build/esp"
APPS = ["SH.ELF", "DF.ELF", "WR.ELF", "CAT.ELF", "LS.ELF", "STAT.ELF", "DU.ELF", "RM.ELF", "MKDIR.ELF", "RMDIR.ELF", "TOUCH.ELF", "DATE.ELF"]


def fail(msg):
    print(f"fat32: FAIL - {msg}", file=sys.stderr)
    raise SystemExit(1)


def run(cmd, check=True):
    p = subprocess.run(cmd, capture_output=True, text=True)
    if check and p.returncode != 0:
        fail(f"{' '.join(cmd)} failed: {(p.stdout + p.stderr).strip()[-400:]}")
    return p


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

    def run(self, line, timeout=CMD_TIMEOUT):
        self.seq += 1
        marker = f"__F32{self.seq}__"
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
        idx = None
        for i, l in enumerate(lines):
            if marker in l:
                idx = i
                break
        if idx is None:
            fail(f"marker {marker} not found for {line!r}")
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

    def poweroff(self):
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
    rows = [m for m in (DF_ROW.match(l) for l in lines) if m]
    if len(rows) != 1:
        fail(f"expected one df row, got {lines!r}")
    m = rows[0]
    return int(m.group(1)), int(m.group(2)), int(m.group(3))


def expect_line(lines, needle, what):
    if needle not in lines:
        fail(f"{what}: missing {needle!r} in {lines!r}")


def expect_contains(lines, needle, what):
    if not any(needle in l for l in lines):
        fail(f"{what}: missing {needle!r} in {lines!r}")


def parse_fat32(path):
    with open(path, "rb") as f:
        f.seek(START_LBA * 512)
        b = f.read(512)
    bps = struct.unpack_from("<H", b, 11)[0]
    spc = b[13]
    reserved = struct.unpack_from("<H", b, 14)[0]
    nfats = b[16]
    total = struct.unpack_from("<I", b, 32)[0]
    fatsz = struct.unpack_from("<I", b, 36)[0]
    root_cluster = struct.unpack_from("<I", b, 44)[0]
    if bps != 512 or spc == 0 or total == 0 or fatsz == 0 or b[0x52:0x57] != b"FAT32":
        fail("expected a FAT32 BPB")
    clusters = (total - (reserved + nfats * fatsz)) // spc
    fat_off = (START_LBA + reserved) * bps
    img = open(path, "rb")
    img.seek(fat_off)
    fat = img.read(fatsz * bps)
    free = 0
    for c in range(2, clusters + 2):
        off = c * 4
        if off + 4 > len(fat):
            break
        if (struct.unpack_from("<I", fat, off)[0] & 0x0FFFFFFF) == 0:
            free += 1
    return clusters, spc * bps, free, root_cluster


def main():
    if not CODE or not VARS:
        fail("OVMF_CODE / OVMF_VARS must be set (run inside nix develop)")
    for app in ["EFI/BOOT/BOOTX64.EFI", "kernel.elf"] + [a.lower() for a in APPS]:
        if not os.path.exists(os.path.join(ESP, app)):
            fail(f"staged build/esp/{app} is missing (run scripts/build.sh)")
    shutil.rmtree(DIR, ignore_errors=True)
    os.makedirs(DIR)
    with open(IMG, "wb") as f:
        f.truncate(PART_BYTES)
    # MBR: partition 1 bootable, type 0x0c (FAT32 LBA), start 2048.
    part_sectors = PART_BYTES // 512 - START_LBA
    with open(IMG, "r+b") as f:
        f.seek(446)
        f.write(struct.pack("<B3sB3sII", 0x80, b"\0\0\0", 0x0C, b"\0\0\0", START_LBA, part_sectors))
        f.seek(510)
        f.write(b"\x55\xaa")
    off = f"{IMG}@@{START_LBA * 512}"
    run(["mformat", "-i", off, "-F", "-c", "1", "-t", "640", "-h", "16", "-s", "63", "::"])
    run(["mmd", "-i", off, "::EFI", "::EFI/BOOT"])
    run(["mcopy", "-i", off, os.path.join(ESP, "EFI/BOOT/BOOTX64.EFI"), "::EFI/BOOT/BOOTX64.EFI"])
    run(["mcopy", "-i", off, os.path.join(ESP, "kernel.elf"), "::KERNEL.ELF"])
    for app in APPS:
        run(["mcopy", "-i", off, os.path.join(ESP, app.lower()), "::" + app])
    clusters, cluster_bytes, free, root_cluster = parse_fat32(IMG)
    total_bytes = clusters * cluster_bytes
    if root_cluster != 2:
        fail(f"unexpected root cluster {root_cluster}")
    shutil.copyfile(VARS, VARS_COPY)
    os.chmod(VARS_COPY, 0o644)
    open(SERIAL, "w").close()

    q = Qemu(IMG, VARS_COPY)
    try:
        q.begin()
        serial_boot = bytes(q.buf).decode("utf-8", errors="replace")
        if "[os] fat: MBR partition type 0x0c at LBA 2048" not in serial_boot:
            fail("boot log lacks the MBR partition line")
        if "[os] fat: FAT32 mounted," not in serial_boot:
            fail("boot log lacks the FAT32 mounted line")
        df_total, df_used, df_free = parse_df(q.run("df"))
        if df_total != total_bytes:
            fail(f"df total {df_total} != FAT32 total {total_bytes}")
        if df_free != free * cluster_bytes:
            fail(f"df free {df_free} != FAT32 free {free * cluster_bytes}")
        if df_used + df_free != df_total:
            fail("df used+free != total on FAT32")
        if not (df_free > 0 and df_used > 0):
            fail(f"unexpected FAT32 free/used {df_free}/{df_used}")

        q.run("wr /fat32.txt hello")
        expect_line(q.run("cat /fat32.txt"), "hello", "FAT32 write/read")
        out = q.run("stat /fat32.txt")
        expect_line(out, "path: /fat32.txt", "stat path")
        expect_line(out, "kind: file", "stat kind")
        expect_line(out, "size: 6", "stat size")
        if not any(re.match(r"^mtime: [0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2} \([1-9][0-9]+\)$", l) for l in out):
            fail(f"stat mtime on FAT32: {out!r}")
        if not any(re.match(r"^-rw-r--r-- +6 [0-9-]{10} [0-9:]{5} FAT32\.TXT$", l) for l in q.run("ls -l /fat32.txt")):
            fail("ls -l on FAT32 file")

        q.run("mkdir /DIRA")
        q.run("wr /DIRA/note.txt dir32")
        expect_line(q.run("cat /DIRA/note.txt"), "dir32", "FAT32 subdir read")
        if not any(re.match(r"^NOTE\.TXT +6$", l) for l in q.run("ls /DIRA")):
            fail(f"ls /DIRA on FAT32: {q.run('ls /DIRA')!r}")
        expect_line(q.run("du /DIRA"), "6 /DIRA", "du FAT32 subdir")
        q.run("rm /DIRA/note.txt")
        q.run("rmdir /DIRA")

        q.run("wr /long-fat32-name.txt kept32")
        if not any(re.match(r"^long-fat32-name\.txt +7$", l) for l in q.run("ls /long-fat32-name.txt")):
            fail(f"ls LFN on FAT32: {q.run('ls /long-fat32-name.txt')!r}")

        expect_line(q.run("date -s 1709210096"), "time: set 1709210096", "FAT32 date -s")
        q.run("wr /mod.txt abc")
        out = q.run("stat /mod.txt")
        expect_line(out, "mtime: 2024-02-29 12:34:56 (1709210096)", "FAT32 mtime")
        expect_line(q.run("date -s 1709210110"), "time: set 1709210110", "FAT32 date -s 2")
        q.run("touch /mod.txt")
        out = q.run("stat /mod.txt")
        expect_line(out, "mtime: 2024-02-29 12:35:10 (1709210110)", "FAT32 utime via touch")
        expect_line(out, "size: 4", "FAT32 content preserved by touch")
        q.run("rm /mod.txt")
        q.run("sync")
        rc = q.poweroff()
        if rc != 0:
            fail(f"QEMU exited {rc} after poweroff")
    except SystemExit:
        q.kill()
        raise
    except Exception as e:
        q.kill()
        fail(f"unexpected error: {e}")
    q.close()

    with open(SERIAL, "r", encoding="utf-8", errors="replace") as f:
        serial = f.read()
    if "KERNEL PANIC" in serial or "EXCEPTION" in serial or "process: fault" in serial:
        fail("kernel exception/panic/fault during FAT32 test")

    # Extract the partition for fsck.fat (dosfstools expects the filesystem
    # itself, not the MBR disk) and check the host view via mtools offsets.
    with open(IMG, "rb") as src, open(PART, "wb") as dst:
        src.seek(START_LBA * 512)
        shutil.copyfileobj(src, dst)
    p = run(["fsck.fat", "-n", PART], check=False)
    text = (p.stdout + p.stderr).strip()
    with open(os.path.join(DIR, "fsck.out"), "w") as f:
        f.write(text + "\n")
    if p.returncode != 0 or re.search(r"(?i)corrupt|bad cluster|cross-link|lost chain|orphan|differ", text):
        fail(f"fsck.fat -n reports problems (rc {p.returncode}): {text[-600:]}")
    m = run(["mtype", "-i", off, "::long-fat32-name.txt"], check=False)
    if m.returncode != 0 or m.stdout != "kept32\n":
        fail(f"mtype long-fat32-name.txt: rc={m.returncode} out={m.stdout!r} err={m.stderr!r}")
    listing = run(["mdir", "-b", "-i", off, "::"]).stdout.lower()
    if re.search(r"^::/.*\.(tmp|bak)$", listing, re.MULTILINE):
        fail("leftover *.tmp/*.bak entry on the FAT32 image")
    print("fat32: ok (MBR partition, FAT32 write/read/mkdir/LFN/utime, host fsck clean)")


if __name__ == "__main__":
    main()
