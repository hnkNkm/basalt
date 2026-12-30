#!/usr/bin/env python3
"""Deterministic P14 power-cut test across broader write paths.

Every case runs on a private FAT16 image copy with a root `SAVE.HOLD` gate.
The gate makes the program under test print a serial marker and sleep 1 s at
a deterministic write point; the host waits for that marker and SIGKILLs QEMU
(no ACPI shutdown, no guest cooperation). Cases:

  cp-temp      ulib::AtomicFile via `cp`: temp file closed+synced, target old
  cp-renamed   ulib::AtomicFile via `cp`: rename done, target new
  tar-temp     ulib::AtomicFile via `tar -xf`: temp synced, target old
  mv-renamed   `mv` FAT rename: rename done, target new
  wr-written   `wr` direct write: data written, fd not closed, target old
  netd-temp    `netd dhcp` `/NET.CFG` update: `/NET.TMP` synced, old kept
  netd-renamed `netd dhcp` `/NET.CFG` update: rename done, new config

For every case the raw image's `fsck.fat -n` output is recorded (leftover
`*.TMP`/`*.BAK` and FSInfo hints are allowed), then the same image is booted
again and the target file is read back through the guest shell: it must be
exactly the old or new version (never mixed/corrupt). The post-reboot host
`fsck.fat -n` must report no structural damage (cross-link, lost chain,
directory entry/corruption, bad cluster). Evidence for each case stays under
build/p14-crash/<case>/: os.img (after reboot), os.img.raw (crashed image),
serial-before-kill.log, serial-after-reboot.log, fsck-raw.txt and
fsck-after-recovery.txt.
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
BAD = re.compile(
    r"(?i)(cross-link|lost chain|share clusters|directory entry|corrupt|invalid|bad cluster)"
)
NET_ARGS = ["-netdev", "user,id=n0", "-device", "virtio-net-pci,netdev=n0,disable-legacy=on"]


def fail(msg):
    print(f"p14-crash: FAIL - {msg}", file=sys.stderr)
    raise SystemExit(1)


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


class Qemu:
    def __init__(self, image, vars_path, net=False):
        self.port = free_port()
        netargs = NET_ARGS if net else ["-net", "none"]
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
                *netargs,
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


def boot(image, vars_path, net=False):
    q = Qemu(image, vars_path, net=net)
    q.wait(b"$ ", BOOT_TIMEOUT)
    return q


def put_file(image, rootname, data, workdir):
    src = os.path.join(workdir, "in-" + rootname.replace("/", "_"))
    with open(src, "wb") as f:
        f.write(data)
    p = subprocess.run(["mcopy", "-o", "-i", image, src, f"::{rootname}"],
                       capture_output=True, text=True)
    if p.returncode != 0:
        fail(f"mcopy {rootname} failed: {p.stderr.strip()}")


def ustar_member(name, data):
    """Minimal ustar file member accepted by user/src/bin/tar.rs."""
    nb = name.encode()
    hdr = bytearray(512)
    hdr[0:len(nb)] = nb
    hdr[100:108] = b"0000644\0"
    hdr[108:116] = b"0000000\0"
    hdr[116:124] = b"0000000\0"
    hdr[124:136] = f"{len(data):011o}\0".encode()
    hdr[136:148] = b"00000000000\0"
    hdr[156] = ord("0")
    hdr[257:263] = b"ustar\0"
    hdr[263:265] = b"00"
    hdr[148:156] = b"        "
    chk = sum(hdr)
    hdr[148:156] = f"{chk:06o}\0 ".encode()
    pad = (512 - (len(data) % 512)) % 512
    return bytes(hdr) + data + b"\0" * pad


def ustar_archive(members):
    out = b"".join(ustar_member(n, d) for n, d in members)
    return out + b"\0" * 1024


def clean_lines(text):
    return [re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", line) for line in text.splitlines()]


def cat_file(q, name):
    q.buf = b""
    q.send(f"cat {name}\n".encode())
    q.wait(b"$ ", 15)
    text = q.buf.decode("ascii", errors="replace")
    return clean_lines(text), text


def single_line(s):
    return lambda lines: s in lines


def classify(lines, old_fn, new_fn, label):
    is_old = old_fn(lines)
    is_new = new_fn(lines)
    if is_old and is_new:
        fail(f"{label}: target is neither old nor new (mixed): {lines[-20:]!r}")
    if is_old:
        return "old"
    if is_new:
        return "new"
    fail(f"{label}: target is neither old nor new: {lines[-20:]!r}")


def run_case(base, root, name, files, command, target, marker, want, old_fn, new_fn, net=False):
    d = os.path.join(root, name)
    os.makedirs(d)
    image = os.path.join(d, "os.img")
    shutil.copyfile(base, image)
    for rootname, data in files.items():
        put_file(image, rootname, data, d)
    put_file(image, "SAVE.HOLD", b"hold\n", d)
    vars1 = os.path.join(d, "vars1.fd")
    shutil.copyfile(VARS, vars1)
    q = boot(image, vars1, net=net)
    try:
        q.send(command.encode())
        q.wait(b"\r\n" + marker.encode() + b"\n", MARK_TIMEOUT)
    finally:
        serial = q.buf
        q.kill()
    with open(os.path.join(d, "serial-before-kill.log"), "wb") as f:
        f.write(serial)
    raw_fsck = fsck_text(image)
    with open(os.path.join(d, "fsck-raw.txt"), "w") as f:
        f.write(raw_fsck + "\n")
    shutil.copyfile(image, image + ".raw")
    vars2 = os.path.join(d, "vars2.fd")
    shutil.copyfile(VARS, vars2)
    q2 = boot(image, vars2)
    try:
        lines, cat_serial = cat_file(q2, target)
    finally:
        q2.kill()
    with open(os.path.join(d, "serial-after-reboot.log"), "wb") as f:
        f.write(cat_serial.encode())
    got = classify(lines, old_fn, new_fn, name)
    if got != want:
        fail(f"{name}: {target} is {got}, expected {want}")
    after_fsck = fsck_text(image)
    with open(os.path.join(d, "fsck-after-recovery.txt"), "w") as f:
        f.write(after_fsck + "\n")
    if BAD.search(after_fsck):
        fail(f"{name}: fsck after reboot reports structural damage: {after_fsck[-500:]}")
    raw_state = "allowed window" if BAD.search(raw_fsck) else "clean"
    print(f"p14-crash: {name} ({marker}) -> {got}; raw fsck {raw_state}; after reboot clean")


def main():
    if not CODE or not VARS:
        fail("OVMF_CODE/OVMF_VARS are not set")
    if len(sys.argv) != 2:
        fail("usage: p14_crash.py IMAGE")
    base = sys.argv[1]
    if not os.path.isfile(base):
        fail(f"image {base} is missing")
    artifacts = os.path.join(os.path.dirname(os.path.abspath(base)), "p14-crash")
    shutil.rmtree(artifacts, ignore_errors=True)
    os.makedirs(artifacts)

    old_cp = b"old-cp\n"
    new_cp = b"new-cp\n"
    old_tar = b"old-tar\n"
    new_tar = b"new-tar\n"
    old_wr = b"old-wr\n"
    old_mv = b"old-mv\n"
    new_mv = b"new-mv\n"
    old_net = b"ip 10.0.2.99\ngw 10.0.2.2\nmask 255.255.255.0\n"

    def net_old(lines):
        return "ip 10.0.2.99" in lines

    def net_new(lines):
        return (
            "ip 10.0.2.15" in lines
            and "gw 10.0.2.2" in lines
            and "mask 255.255.255.0" in lines
        )

    cp_files = {"CPSRC.TXT": new_cp, "CPDST.TXT": old_cp}
    run_case(
        base, artifacts, "cp-temp", cp_files,
        "cp CPSRC.TXT CPDST.TXT\n", "CPDST.TXT",
        "atomic: temp-synced", "old",
        single_line("old-cp"), single_line("new-cp"),
    )
    run_case(
        base, artifacts, "cp-renamed", cp_files,
        "cp CPSRC.TXT CPDST.TXT\n", "CPDST.TXT",
        "atomic: renamed", "new",
        single_line("old-cp"), single_line("new-cp"),
    )
    tar_files = {
        "P14TAR.TAR": ustar_archive([("TARDST.TXT", new_tar)]),
        "TARDST.TXT": old_tar,
    }
    run_case(
        base, artifacts, "tar-temp", tar_files,
        "tar -xf P14TAR.TAR\n", "TARDST.TXT",
        "atomic: temp-synced", "old",
        single_line("old-tar"), single_line("new-tar"),
    )
    run_case(
        base, artifacts, "mv-renamed", {"MVSRC.TXT": new_mv, "MVDST.TXT": old_mv},
        "mv MVSRC.TXT MVDST.TXT\n", "MVDST.TXT",
        "mv: renamed", "new",
        single_line("old-mv"), single_line("new-mv"),
    )
    run_case(
        base, artifacts, "wr-written", {"WRDST.TXT": old_wr},
        "wr WRDST.TXT new-wr\n", "WRDST.TXT",
        "wr: written", "old",
        single_line("old-wr"), single_line("new-wr"),
    )
    net_files = {"NET.CFG": old_net}
    run_case(
        base, artifacts, "netd-temp", net_files,
        "netd dhcp\n", "NET.CFG",
        "netd: temp-synced", "old",
        net_old, net_new, net=True,
    )
    run_case(
        base, artifacts, "netd-renamed", net_files,
        "netd dhcp\n", "NET.CFG",
        "netd: renamed", "new",
        net_old, net_new, net=True,
    )
    print(f"p14-crash: artifacts {os.path.relpath(artifacts)}")
    print("p14-crash: ok (old-or-new, no structural fsck damage)")


if __name__ == "__main__":
    main()
