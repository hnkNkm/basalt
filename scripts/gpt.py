#!/usr/bin/env python3
"""GPT + ESP FAT32 E2E test on a small private 42 MiB disk image.

Builds a GPT disk (protective MBR, primary header at LBA 1 with 128 128-byte
entries at LBA 2..33, backup entries/header at the end, all CRCs via Python
zlib.crc32) with one EFI System Partition (type GUID ESP) at LBA 2048, installs
a FAT32 filesystem (512-byte clusters via `mformat -F -c 1`), the UEFI loader,
kernel, user shell and tools, boots it headless under OVMF+QEMU and drives the
user shell over COM1:

  - boot log shows `[os] fat: GPT partition ESP at LBA 2048 (83935 sectors)`
    and `[os] fat: FAT32 mounted,`;
  - `df` total/free/used matches the FAT32 BPB and a host FAT scan;
  - `wr`/`cat`/`stat`/`ls -l`/`du`, mkdir/rmdir, an LFN file and `date -s` +
    `touch` mtime updates work through the GPT-mounted volume;
  - `sync`, exit to the kernel shell, `poweroff` (ACPI S5);
  - the extracted partition passes `fsck.fat -n` clean, mtype sees the LFN
    file, no *.tmp/*.bak remains, and the primary/backup GPT structures and
    their CRCs are byte-for-byte unchanged.

Prints `gpt: ok`; build outputs go under build/gpt/.
"""
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import time
import zlib

QEMU = os.environ.get("QEMU", "qemu-system-x86_64")
CODE = os.environ.get("OVMF_CODE", "")
VARS = os.environ.get("OVMF_VARS", "")
DIR = "build/gpt"
DISK = os.path.join(DIR, "os.img")
PART = os.path.join(DIR, "part.img")
VARS_COPY = os.path.join(DIR, "VARS.fd")
SERIAL = os.path.join(DIR, "serial.log")
START_LBA = 2048
DISK_SECTORS = 42 * 1024 * 1024 // 512  # 86016 sectors (42 MiB)
ENTRY_COUNT = 128
ENTRY_SIZE = 128
ENTRY_SECTORS = ENTRY_COUNT * ENTRY_SIZE // 512  # 32
FIRST_USABLE = 2 + ENTRY_SECTORS  # 34
DISK_GUID = "01234567-89AB-CDEF-0123-456789ABCDEF"
UNIQUE_GUID = "12345678-9ABC-DEF0-1234-56789ABCDEF0"
ESP_GUID = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
BOOT_TIMEOUT = 90
CMD_TIMEOUT = 30
ESP = "build/esp"
APPS = [
    "SH.ELF",
    "DF.ELF",
    "WR.ELF",
    "CAT.ELF",
    "LS.ELF",
    "STAT.ELF",
    "DU.ELF",
    "RM.ELF",
    "MKDIR.ELF",
    "RMDIR.ELF",
    "TOUCH.ELF",
    "DATE.ELF",
    "SYNC.ELF",
]


def fail(msg):
    print(f"gpt: FAIL - {msg}", file=sys.stderr)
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
        marker = f"__GPT{self.seq}__"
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


def guid_bytes(text):
    """Canonical GUID string -> UEFI on-disk mixed-endian 16 bytes."""
    fields = text.split("-")
    if len(fields) != 5:
        fail(f"bad GUID {text!r}")
    d1 = int(fields[0], 16).to_bytes(4, "little")
    d2 = int(fields[1], 16).to_bytes(2, "little")
    d3 = int(fields[2], 16).to_bytes(2, "little")
    d4 = bytes.fromhex(fields[3])
    d5 = bytes.fromhex(fields[4])
    if len(d4) != 2 or len(d5) != 6:
        fail(f"bad GUID {text!r}")
    return d1 + d2 + d3 + d4 + d5


def build_gpt(part_type_guid=ESP_GUID):
    """Return (mbr, primary_header, entries, backup_header)."""
    last_usable = DISK_SECTORS - 1 - ENTRY_SECTORS - 1
    part_sectors = last_usable - START_LBA + 1

    mbr = bytearray(512)
    struct.pack_into(
        "<B3sB3sII",
        mbr,
        446,
        0x00,
        b"\x00\x02\x00",
        0xEE,
        b"\xff\xff\xff",
        1,
        DISK_SECTORS - 1,
    )
    mbr[510] = 0x55
    mbr[511] = 0xAA

    entries = bytearray(ENTRY_COUNT * ENTRY_SIZE)
    ent = bytearray(ENTRY_SIZE)
    ent[0:16] = guid_bytes(part_type_guid)
    ent[16:32] = guid_bytes(UNIQUE_GUID)
    struct.pack_into("<QQQ", ent, 32, START_LBA, last_usable, 0)
    name = "EFI System Partition".encode("utf-16le")
    ent[56 : 56 + len(name)] = name
    entries[0:ENTRY_SIZE] = ent
    entries_crc = zlib.crc32(entries) & 0xFFFFFFFF

    def header(current_lba, backup_lba, entries_lba):
        hdr = bytearray(512)
        hdr[0:8] = b"EFI PART"
        struct.pack_into("<II", hdr, 8, 0x00010000, 92)  # revision 1.0, size
        struct.pack_into(
            "<QQQQ", hdr, 24, current_lba, backup_lba, FIRST_USABLE, last_usable
        )
        hdr[56:72] = guid_bytes(DISK_GUID)
        struct.pack_into(
            "<QIII", hdr, 72, entries_lba, ENTRY_COUNT, ENTRY_SIZE, entries_crc
        )
        crc = zlib.crc32(bytes(hdr[:92])) & 0xFFFFFFFF
        struct.pack_into("<I", hdr, 16, crc)
        return bytes(hdr)

    primary = header(1, DISK_SECTORS - 1, 2)
    backup = header(DISK_SECTORS - 1, 1, DISK_SECTORS - 1 - ENTRY_SECTORS)
    return bytes(mbr), primary, bytes(entries), backup, part_sectors


def parse_fat32(path):
    with open(path, "rb") as f:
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
    if total != DISK_SECTORS - ENTRY_SECTORS - START_LBA - 1:
        fail(f"unexpected FAT32 total sectors {total}")
    clusters = (total - (reserved + nfats * fatsz)) // spc
    fat_off = reserved * bps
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


def verify_gpt(disk, expected_mbr, expected_primary, expected_entries, expected_backup):
    with open(disk, "rb") as f:
        f.seek(0)
        mbr = f.read(512)
        primary = f.read(512)
        entries = f.read(ENTRY_COUNT * ENTRY_SIZE)
        backup_entries_off = (DISK_SECTORS - 1 - ENTRY_SECTORS) * 512
        f.seek(backup_entries_off)
        backup_entries = f.read(ENTRY_COUNT * ENTRY_SIZE)
        f.seek((DISK_SECTORS - 1) * 512)
        backup = f.read(512)

    if mbr != expected_mbr:
        fail("protective MBR changed")
    if primary != expected_primary:
        fail("primary GPT header changed")
    if entries != expected_entries:
        fail("primary GPT entries changed")
    if backup_entries != expected_entries:
        fail("backup GPT entries changed")
    if backup != expected_backup:
        fail("backup GPT header changed")

    if mbr[510:512] != b"\x55\xaa" or mbr[446 + 4] != 0xEE:
        fail("protective MBR entry/signature invalid")

    def check_header(hdr, binary_entries, current, backup_lba, entries_lba, what):
        if hdr[0:8] != b"EFI PART":
            fail(f"{what}: bad signature")
        if struct.unpack_from("<I", hdr, 8)[0] != 0x00010000:
            fail(f"{what}: bad revision")
        hs = struct.unpack_from("<I", hdr, 12)[0]
        if hs < 92 or hs > 512:
            fail(f"{what}: bad header size {hs}")
        stored = struct.unpack_from("<I", hdr, 16)[0]
        crc = zlib.crc32(bytes(hdr[:16]) + b"\0\0\0\0" + bytes(hdr[20:hs])) & 0xFFFFFFFF
        if crc != stored:
            fail(f"{what}: header CRC mismatch")
        cur, bak = struct.unpack_from("<QQ", hdr, 24)
        if (cur, bak) != (current, backup_lba):
            fail(f"{what}: current/backup LBA mismatch")
        elba = struct.unpack_from("<Q", hdr, 72)[0]
        if elba != entries_lba:
            fail(f"{what}: entries LBA mismatch")
        if struct.unpack_from("<I", hdr, 80)[0] != ENTRY_COUNT:
            fail(f"{what}: entry count mismatch")
        if struct.unpack_from("<I", hdr, 84)[0] != ENTRY_SIZE:
            fail(f"{what}: entry size mismatch")
        ecrc = struct.unpack_from("<I", hdr, 88)[0]
        if ecrc != (zlib.crc32(binary_entries) & 0xFFFFFFFF):
            fail(f"{what}: entries CRC mismatch")

    check_header(primary, entries, 1, DISK_SECTORS - 1, 2, "primary")
    check_header(
        backup,
        backup_entries,
        DISK_SECTORS - 1,
        1,
        DISK_SECTORS - 1 - ENTRY_SECTORS,
        "backup",
    )


def main():
    if not CODE or not VARS:
        fail("OVMF_CODE / OVMF_VARS must be set (run inside nix develop)")
    for app in ["EFI/BOOT/BOOTX64.EFI", "kernel.elf"] + [a.lower() for a in APPS]:
        if not os.path.exists(os.path.join(ESP, app)):
            fail(f"staged build/esp/{app} is missing (run scripts/build.sh)")
    shutil.rmtree(DIR, ignore_errors=True)
    os.makedirs(DIR)

    mbr, primary, entries, backup, part_sectors = build_gpt()
    part_bytes = part_sectors * 512
    with open(PART, "wb") as f:
        f.truncate(part_bytes)

    # FAT32 filesystem inside the ESP partition (file size = partition size,
    # so mformat's BPB total sectors matches the partition exactly).
    run(["mformat", "-i", PART, "-F", "-c", "1", "-t", "640", "-h", "16", "-s", "63", "::"])
    run(["mmd", "-i", PART, "::EFI", "::EFI/BOOT"])
    run(["mcopy", "-i", PART, os.path.join(ESP, "EFI/BOOT/BOOTX64.EFI"), "::EFI/BOOT/BOOTX64.EFI"])
    run(["mcopy", "-i", PART, os.path.join(ESP, "kernel.elf"), "::KERNEL.ELF"])
    for app in APPS:
        run(["mcopy", "-i", PART, os.path.join(ESP, app.lower()), "::" + app])
    clusters, cluster_bytes, free, root_cluster = parse_fat32(PART)
    total_bytes = clusters * cluster_bytes
    if root_cluster != 2:
        fail(f"unexpected root cluster {root_cluster}")

    # Assemble the GPT disk image.
    backup_entries_off = (DISK_SECTORS - 1 - ENTRY_SECTORS) * 512
    with open(DISK, "wb") as out:
        out.truncate(DISK_SECTORS * 512)
        out.seek(0)
        out.write(mbr)
        out.seek(512)
        out.write(primary)
        out.seek(2 * 512)
        out.write(entries)
        out.seek(START_LBA * 512)
        with open(PART, "rb") as p:
            shutil.copyfileobj(p, out)
        out.seek(backup_entries_off)
        out.write(entries)
        out.seek((DISK_SECTORS - 1) * 512)
        out.write(backup)
    verify_gpt(DISK, mbr, primary, entries, backup)

    shutil.copyfile(VARS, VARS_COPY)
    os.chmod(VARS_COPY, 0o644)
    open(SERIAL, "w").close()

    q = Qemu(DISK, VARS_COPY)
    try:
        q.begin()
        serial_boot = bytes(q.buf).decode("utf-8", errors="replace")
        want = f"[os] fat: GPT partition ESP at LBA {START_LBA} ({part_sectors} sectors)"
        if want not in serial_boot:
            fail(f"boot log lacks {want!r}")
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

        q.run("wr /gpt.txt hello")
        expect_line(q.run("cat /gpt.txt"), "hello", "GPT write/read")
        out = q.run("stat /gpt.txt")
        expect_line(out, "path: /gpt.txt", "stat path")
        expect_line(out, "kind: file", "stat kind")
        expect_line(out, "size: 6", "stat size")
        if not any(re.match(r"^mtime: [0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2} \([1-9][0-9]+\)$", l) for l in out):
            fail(f"stat mtime on GPT FAT32: {out!r}")
        if not any(re.match(r"^-rw-r--r-- +6 [0-9-]{10} [0-9:]{5} GPT\.TXT$", l) for l in q.run("ls -l /gpt.txt")):
            fail("ls -l on GPT FAT32 file")

        q.run("mkdir /GPTDIR")
        q.run("wr /GPTDIR/note.txt dir32")
        expect_line(q.run("cat /GPTDIR/note.txt"), "dir32", "GPT FAT32 subdir read")
        if not any(re.match(r"^NOTE\.TXT +6$", l) for l in q.run("ls /GPTDIR")):
            fail(f"ls /GPTDIR on GPT FAT32: {q.run('ls /GPTDIR')!r}")
        expect_line(q.run("du /GPTDIR"), "6 /GPTDIR", "du GPT FAT32 subdir")
        q.run("rm /GPTDIR/note.txt")
        q.run("rmdir /GPTDIR")

        q.run("wr /long-gpt-name.txt keptgpt")
        if not any(re.match(r"^long-gpt-name\.txt +8$", l) for l in q.run("ls /long-gpt-name.txt")):
            fail(f"ls LFN on GPT FAT32: {q.run('ls /long-gpt-name.txt')!r}")

        expect_line(q.run("date -s 1709210096"), "time: set 1709210096", "GPT FAT32 date -s")
        q.run("wr /mod.txt abc")
        out = q.run("stat /mod.txt")
        expect_line(out, "mtime: 2024-02-29 12:34:56 (1709210096)", "GPT FAT32 mtime")
        expect_line(q.run("date -s 1709210110"), "time: set 1709210110", "GPT FAT32 date -s 2")
        q.run("touch /mod.txt")
        out = q.run("stat /mod.txt")
        expect_line(out, "mtime: 2024-02-29 12:35:10 (1709210110)", "GPT FAT32 utime via touch")
        expect_line(out, "size: 4", "GPT FAT32 content preserved by touch")
        q.run("rm /mod.txt")
        q.run("rm /gpt.txt")
        sync_out = q.run("sync")
        if any("not found" in l or "failed" in l for l in sync_out):
            fail(f"sync failed on GPT FAT32: {sync_out!r}")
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
        fail("kernel exception/panic/fault during GPT test")

    # Extract the post-boot ESP partition (the guest wrote to DISK) for
    # fsck.fat/mtools, then check the GPT areas are still intact.
    with open(DISK, "rb") as src, open(PART, "wb") as dst:
        src.seek(START_LBA * 512)
        left = part_sectors * 512
        while left > 0:
            chunk = src.read(min(left, 1024 * 1024))
            if not chunk:
                fail("GPT disk image ends inside the ESP partition")
            dst.write(chunk)
            left -= len(chunk)

    p = run(["fsck.fat", "-n", PART], check=False)
    text = (p.stdout + p.stderr).strip()
    with open(os.path.join(DIR, "fsck.out"), "w") as f:
        f.write(text + "\n")
    if p.returncode != 0 or re.search(r"(?i)corrupt|bad cluster|cross-link|lost chain|orphan|differ", text):
        fail(f"fsck.fat -n reports problems (rc {p.returncode}): {text[-600:]}")
    m = run(["mtype", "-i", PART, "::long-gpt-name.txt"], check=False)
    if m.returncode != 0 or m.stdout != "keptgpt\n":
        fail(f"mtype long-gpt-name.txt: rc={m.returncode} out={m.stdout!r} err={m.stderr!r}")
    listing = run(["mdir", "-b", "-i", PART, "::"]).stdout.lower()
    if re.search(r"^::/.*\.(tmp|bak)$", listing, re.MULTILINE):
        fail("leftover *.tmp/*.bak entry on the GPT FAT32 image")

    verify_gpt(DISK, mbr, primary, entries, backup)
    print(
        f"gpt: ok (GPT protective MBR + ESP at LBA {START_LBA}, FAT32 "
        "write/read/mkdir/LFN/utime, host fsck clean, GPT intact)"
    )


if __name__ == "__main__":
    main()
