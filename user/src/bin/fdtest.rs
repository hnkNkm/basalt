//! Ring-3 fd table regression: FAT file read/seek/close semantics and the
//! error paths (bad flags, missing files, std fds that are not readable,
//! writable or seekable), plus directory fds (`getdents`) and `stat`,
//! including their user-pointer hardening (kernel and unmapped buffers), and
//! the write path: writable descriptors (create/truncate/append/overwrite,
//! write-only, seek within the file, unlink while open), `unlink`, `mkdir`
//! and `rmdir` with their error cases and bad pointers, long file names
//! (create/lookup/list/remove, aliases, invalid names), and `dup`, `dup2` and
//! `pipe` (bad fds and pointers, round trip, partial writes, EOF after the
//! last writer closed, a write with no reader, `dup2` closing its target), and
//! streaming I/O (no 1 MiB cap: 1 MiB + 1 byte; reads at sector/cluster
//! boundaries, in the middle and after seeking back; in-place overwrites and
//! appends across clusters; two descriptors on one file; unlink while open),
//! per-descriptor `FD_CLOEXEC` (297-315: the `open`/`pipe`/`socket` flags,
//! `fcntl` `F_GETFD`/`F_SETFD`, `dup`/`dup2` clearing, `fork` copying; the
//! exec/spawn behaviour lives in `exect cloexec`), a zero-length `read` on a
//! closed fd (316: -1, not 0) and invalid flag combinations that `O_CLOEXEC`
//! must not legitimise (317-318); sessions (319-325: `getsid(0)`/self,
//! unknown pid, `setsid` refusal for a group leader, a forked child's new
//! session visible to the parent while the child is a Zombie, and a session
//! leader that cannot `setpgid` itself or be moved back to the parent's
//! group), the console winsize (333-335: `TIOCGWINSZ` on fd 0 reports
//! 160x50, a non-console/invalid fd and kernel/unmapped pointers are -1),
//! the global kana-mode ioctl (341-343: default off, on/off round trip,
//! non-tty fd, bad value and hostile pointers rejected), the 64-slot fd
//! table (336-338: fill 0..63, the next open/dup fails,
//! closing one slot frees it again; fd 99 stays invalid from 306).
//! O_RDWR (347: one shared position across read/write/lseek, O_APPEND at
//! the live end, and the strictness that stays), FAT rename across
//! directories (348), and the environment ABI (349-352: set/get/replace/
//! empty-delete round trip, the 16-entry table limit with 32-byte names and
//! 256-byte values refused, '=' in a name, hostile pointers and read-only
//! pages, dump in slot order with the 0 terminator, and `fork` copying the
//! table), `O_EXCL` (353: requires `O_CREAT`, creates only a missing name on
//! FAT/tmpfs without touching an existing target, rejected on devfs/procfs/
//! directories), `fstatx` (354-355: matches `statx(path)` on FAT and
//! tmpfs, procfs snapshot length, devfs/directory size 0/mtime 0, unlinked
//! open FAT file live size, non-file kinds and closed fds -1, hostile/
//! read-only output pointers rejected), and the ABI extension (356-362:
//! `getppid` direct/child/orphan, FAT and tmpfs `truncate`/`ftruncate` with
//! zero-filled growth and limits, `fsync`, `fcntl` `F_GETFL`/`F_SETFL`,
//! `getsockname` UDP/TCP, and `getrandom` length/pointer validation).
//! Leaves no file behind.
//! Prints `fdtest: ok`, or `fdtest: FAIL <n>` naming the first failed check,
//! then exits.
#![no_std]
#![no_main]

use core::arch::asm;
use ulib::{
    accept, bind, chdir, close, connect, dup, dup2, env_dump, env_get, env_set, exit, fcntl_getfd,
    fcntl_getfl, fcntl_setfd, fcntl_setfl, fork, fs_info, fstatx, fsync, ftruncate, getdents,
    getpgid, getpid, getppid, getrandom, getsid, getsockname, ip4, kill, listen, lseek, mkdir,
    mmap, munmap, open_cstr, pipe, pipe_flags, raw_syscall, read, rmdir, setpgid, setsid, sig_bit,
    sig_default, sig_ignore, sigaction_raw, sigprocmask, socket, socket_stream, spawn, stat, statx,
    tcgetpgrp, tcgets, tcsets, tiocgkana, tiocgpgrp, tiocgwinsz, tiocskana, tiocspgrp, truncate,
    unlink, utime, wait, wait_nohang, write, yield_now, DirEnt, FsInfo, SockAddr, Stat, Statx,
    Termios, Winsize, ECHO, ECHOE, ENV_MAX, ENV_NAME_MAX, ENV_VALUE_MAX, FD_CLOEXEC, F_SETFD,
    ICANON, ISIG, KIND_DIR, KIND_FILE, O_APPEND, O_CLOEXEC, O_CREAT, O_EXCL, O_RDONLY, O_RDWR,
    O_TRUNC, O_WRONLY, PROT_READ, PROT_WRITE, RENAME_REPLACE, SEEK_CUR, SEEK_END, SEEK_SET,
    SIGKILL, SIGPIPE, SIGQUIT, SIGTTOU, SIGUSR1, SIG_BLOCK, SIG_UNBLOCK, SOCK_DGRAM, STDIN_FILENO,
    STDOUT_FILENO, SYS_CHDIR, SYS_ENV_DUMP, SYS_ENV_GET, SYS_ENV_SET, SYS_EXEC, SYS_FCNTL,
    SYS_FSTATX, SYS_FS_INFO, SYS_GETCWD, SYS_GETDENTS, SYS_GETRANDOM, SYS_GETSOCKNAME, SYS_IOCTL,
    SYS_MKDIR, SYS_OPEN, SYS_PIPE, SYS_READ, SYS_RENAME, SYS_RMDIR, SYS_SIGRETURN, SYS_SOCKET,
    SYS_STAT, SYS_STATX, SYS_SYNC, SYS_TRUNCATE, SYS_UNLINK, SYS_UTIME, SYS_WAIT, SYS_WRITE,
    TCGETS, TCSETS, TIOCGKANA, TIOCGPGRP, TIOCGWINSZ, TIOCSKANA, TIOCSPGRP, VEOF, VERASE, VKILL,
    VMIN, VTIME,
};

/// A kernel-text pointer and an address no user mapping covers.
const KERNEL_PTR: u64 = 0xffff_ffff_8010_0000;
const UNMAPPED_PTR: u64 = 0x6000_0000;
const ERR: u64 = u64::MAX;

/// Drain directory `fd` through `ents`; returns the entry count, or -1 if a
/// `.`/`..` entry shows up or the directory never ends.
fn drain(fd: u64, ents: &mut [DirEnt]) -> i64 {
    let mut total = 0i64;
    let mut calls = 0;
    loop {
        let n = getdents(fd, ents);
        if n < 0 {
            return -1;
        }
        if n == 0 {
            return total;
        }
        let mut i = 0;
        while i < n as usize {
            if ents[i].name_len == 0 || ents[i].name[0] == b'.' {
                return -1;
            }
            i += 1;
        }
        total += n;
        calls += 1;
        if calls > 64 {
            return -1;
        }
    }
}

/// Neither `O_RDONLY` nor `O_WRONLY`: `SYS_OPEN` must reject it (`O_WRONLY` is
/// valid since the write path exists).
const BAD_FLAGS: u64 = 0;

fn fail(check: u32) -> ! {
    // Allocation-free: build the message byte by byte.
    let mut line = [0u8; 32];
    let prefix = b"fdtest: FAIL ";
    let mut i = 0;
    while i < prefix.len() {
        line[i] = prefix[i];
        i += 1;
    }
    let mut digits = [0u8; 10];
    let mut n = 0;
    let mut v = check;
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while n > 0 {
        n -= 1;
        line[i] = digits[n];
        i += 1;
    }
    line[i] = b'\n';
    write(STDOUT_FILENO, &line[..i]);
    exit(1)
}

fn check(cond: bool, n: u32) {
    if !cond {
        fail(n);
    }
}

/// Byte `i` of the streaming test files: deterministic and not periodic over
/// sector, cluster or page sizes, so a misplaced block shows up.
fn pat(i: u64) -> u8 {
    (i.wrapping_mul(31) ^ (i >> 7) ^ (i >> 15)) as u8
}

/// Fill `buf` with the pattern bytes starting at file offset `start`.
fn fill(buf: &mut [u8], start: u64) {
    let mut k = 0;
    while k < buf.len() {
        buf[k] = pat(start + k as u64);
        k += 1;
    }
}

/// Whether `buf` holds the pattern bytes of file offset `start`, except where
/// `patched(offset)` says the byte was overwritten with `0xee`.
fn matches(buf: &[u8], start: u64, patched: impl Fn(u64) -> bool) -> bool {
    let mut k = 0;
    while k < buf.len() {
        let o = start + k as u64;
        let want = if patched(o) { 0xee } else { pat(o) };
        if buf[k] != want {
            return false;
        }
        k += 1;
    }
    true
}

/// Write `n` as six decimal digits into `name[2..8]` (`RFnnnnnn`).
fn set_digits(name: &mut [u8; 9], mut n: usize) {
    let mut i = 8;
    while i > 2 {
        i -= 1;
        name[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
}

/// `name` is `RFnnnnnn` plus a NUL.
fn cstr(name: &[u8; 9]) -> &core::ffi::CStr {
    // SAFETY: the last byte is the only NUL and it terminates the slice.
    unsafe { core::ffi::CStr::from_bytes_with_nul_unchecked(name) }
}

/// A C string over `bytes`, whose last byte is the only NUL.
fn cstr_n(bytes: &[u8]) -> &core::ffi::CStr {
    // SAFETY: callers pass fixed arrays that end in one NUL byte.
    unsafe { core::ffi::CStr::from_bytes_with_nul_unchecked(bytes) }
}

/// True when the root directory lists an entry named exactly `name`.
fn listed(name: &[u8]) -> bool {
    let fd = open_cstr(c"/", O_RDONLY);
    if fd < 0 {
        return false;
    }
    let mut ents = [DirEnt::EMPTY; 3];
    let mut found = false;
    loop {
        let n = getdents(fd as u64, &mut ents);
        if n <= 0 {
            break;
        }
        let mut k = 0;
        while k < n as usize {
            if ents[k].name() == name {
                found = true;
            }
            k += 1;
        }
    }
    close(fd as u64);
    found
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut buf = [0u8; 4];

    let fd = open_cstr(c"demo.txt", O_RDONLY);
    check(fd >= 3, 1);
    let fd = fd as u64;

    check(read(fd, &mut buf) == 4, 2);
    check(buf == *b"hell", 3);

    check(lseek(fd, 0, SEEK_SET) == 0, 4);
    check(read(fd, &mut buf) == 4, 5);
    check(buf == *b"hell", 6);

    let end = lseek(fd, 0, SEEK_END);
    check(end > 0, 7);
    check(lseek(fd, 0, SEEK_CUR) == end, 8);
    check(read(fd, &mut buf) == 0, 9);
    check(lseek(fd, end as u64 + 1, SEEK_SET) == -1, 10);

    check(close(fd) == 0, 11);
    check(close(fd) == -1, 12);
    check(open_cstr(c"no-such-file", O_RDONLY) == -1, 13);
    check(open_cstr(c"demo.txt", BAD_FLAGS) == -1, 14);

    check(read(STDOUT_FILENO, &mut buf) == -1, 15);
    check(write(STDIN_FILENO, b"x") == -1, 16);
    check(lseek(STDIN_FILENO, 0, SEEK_SET) == -1, 17);

    // Directory fds and stat. The kernel snapshots a directory without `.`
    // and `..`; the root has several entries, so `ents` (3) takes >1 call.
    let ents = &mut [DirEnt::EMPTY; 3];
    let root = open_cstr(c"/", O_RDONLY);
    check(root >= 3, 18);
    let root = root as u64;
    // Bad destinations are rejected and consume nothing.
    let ent = core::mem::size_of::<DirEnt>() as u64;
    check(
        unsafe { raw_syscall(SYS_GETDENTS, root, KERNEL_PTR, ent) } == ERR,
        19,
    );
    check(
        unsafe { raw_syscall(SYS_GETDENTS, root, UNMAPPED_PTR, ent) } == ERR,
        20,
    );
    // A length below one record is an error, not "end of directory".
    check(
        unsafe { raw_syscall(SYS_GETDENTS, root, ents.as_mut_ptr() as u64, ent - 1) } == ERR,
        21,
    );
    check(drain(root, ents) >= 2, 22); // all entries were still there
    check(getdents(root, ents) == 0, 23); // and the end stays the end
    check(read(root, &mut buf) == -1, 24);
    check(lseek(root, 0, SEEK_SET) == -1, 25);
    check(write(root, b"x") == -1, 26);
    check(close(root) == 0, 27);
    check(getdents(root, ents) == -1, 28); // closed descriptor

    let efi = open_cstr(c"efi", O_RDONLY);
    check(efi >= 3, 29);
    check(drain(efi as u64, ents) >= 1, 30);
    check(close(efi as u64) == 0, 31);

    // getdents on a non-directory fd.
    check(getdents(STDIN_FILENO, ents) == -1, 32);
    let file = open_cstr(c"demo.txt", O_RDONLY);
    check(file >= 3, 33);
    check(getdents(file as u64, ents) == -1, 34);
    check(close(file as u64) == 0, 35);

    // stat: file, directories, missing path, then hostile pointers.
    let mut st = Stat { size: 0, kind: 0 };
    check(stat(c"demo.txt", &mut st) == 0, 36);
    check(st.kind == KIND_FILE as u64 && st.size > 0, 37);
    check(stat(c"/", &mut st) == 0 && st.kind == KIND_DIR as u64, 38);
    check(stat(c"efi", &mut st) == 0 && st.kind == KIND_DIR as u64, 39);
    check(stat(c"no-such-file", &mut st) == -1, 40);
    let out = &mut st as *mut Stat as u64;
    check(
        unsafe { raw_syscall(SYS_STAT, KERNEL_PTR, out, 0) } == ERR,
        41,
    );
    check(
        unsafe { raw_syscall(SYS_STAT, UNMAPPED_PTR, out, 0) } == ERR,
        42,
    );
    let path = c"demo.txt".as_ptr() as u64;
    check(
        unsafe { raw_syscall(SYS_STAT, path, KERNEL_PTR, 0) } == ERR,
        43,
    );
    check(
        unsafe { raw_syscall(SYS_STAT, path, UNMAPPED_PTR, 0) } == ERR,
        44,
    );

    // Writable descriptors: invalid flag combinations and open errors.
    // `O_RDONLY | O_WRONLY` is the `O_RDWR` bit pattern (value 3): it now
    // opens read-write. `O_RDONLY` still accepts no other bit.
    let rw = open_cstr(c"demo.txt", O_RDONLY | O_WRONLY);
    check(rw >= 3 && close(rw as u64) == 0, 45);
    check(open_cstr(c"demo.txt", O_RDONLY | O_CREAT) == -1, 46);
    check(open_cstr(c"demo.txt", O_WRONLY | 64) == -1, 47);
    check(open_cstr(c"fdt.tmp", O_WRONLY) == -1, 48); // missing, no O_CREAT
    check(open_cstr(c"efi", O_WRONLY) == -1, 49); // a directory
    check(open_cstr(c"nodir/x.txt", O_WRONLY | O_CREAT) == -1, 50);
    check(open_cstr(c"bad*name.txt", O_WRONLY | O_CREAT) == -1, 51); // forbidden character
    let kpath = unsafe { raw_syscall(SYS_OPEN, KERNEL_PTR, O_WRONLY | O_CREAT, 0) };
    check(kpath == ERR, 52);

    // Create, write, read back, seek within the buffer.
    let w = open_cstr(c"fdt.tmp", O_WRONLY | O_CREAT | O_TRUNC);
    check(w >= 3, 53);
    let w = w as u64;
    check(write(w, b"abcdef") == 6, 54);
    check(read(w, &mut buf) == -1, 55); // write-only
    check(lseek(w, 2, SEEK_SET) == 2, 56);
    check(write(w, b"X") == 1, 57);
    check(lseek(w, 0, SEEK_END) == 6, 58);
    check(lseek(w, 7, SEEK_SET) == -1, 59); // past the end of the buffer
    check(
        unsafe { raw_syscall(SYS_WRITE, w, KERNEL_PTR, 4) } == ERR,
        60,
    );
    check(
        unsafe { raw_syscall(SYS_WRITE, w, UNMAPPED_PTR, 4) } == ERR,
        61,
    );
    check(close(w) == 0, 62);
    check(
        stat(c"fdt.tmp", &mut st) == 0 && st.size == 6 && st.kind == KIND_FILE as u64,
        63,
    );
    let mut big = [0u8; 8];
    let r = open_cstr(c"fdt.tmp", O_RDONLY);
    check(r >= 3, 64);
    check(read(r as u64, &mut big) == 6 && big[..6] == *b"abXdef", 65);
    check(write(r as u64, b"x") == -1, 66); // read-only
    check(close(r as u64) == 0, 67);

    // Append, then overwrite from the start (no O_TRUNC: contents preloaded).
    let a = open_cstr(c"fdt.tmp", O_WRONLY | O_APPEND);
    check(a >= 3, 68);
    check(write(a as u64, b"gh") == 2 && close(a as u64) == 0, 69);
    let o = open_cstr(c"fdt.tmp", O_WRONLY);
    check(o >= 3, 70);
    check(write(o as u64, b"AB") == 2 && close(o as u64) == 0, 71);
    let r = open_cstr(c"fdt.tmp", O_RDONLY);
    check(r >= 3, 72);
    check(read(r as u64, &mut big) == 8 && big == *b"ABXdefgh", 73);
    check(close(r as u64) == 0, 74);

    // A file unlinked while open: the flush drops the data, nothing returns.
    let u = open_cstr(c"fdt.tmp", O_WRONLY | O_TRUNC);
    check(u >= 3, 75);
    check(write(u as u64, b"zzzz") == 4, 76);
    check(unlink(c"fdt.tmp") == 0, 77);
    check(close(u as u64) == 0, 78);
    check(stat(c"fdt.tmp", &mut st) == -1, 79);
    check(unlink(c"fdt.tmp") == -1, 80);

    // unlink/rmdir/mkdir error cases and hostile path pointers.
    check(unlink(c"efi") == -1, 81); // a directory
    check(rmdir(c"efi") == -1, 82); // not empty
    check(rmdir(c"demo.txt") == -1, 83); // not a directory
    check(rmdir(c"/") == -1, 84);
    check(mkdir(c"efi") == -1, 85); // exists
    check(mkdir(c"nodir/x") == -1, 86);
    check(mkdir(c"bad?dir") == -1, 87); // forbidden character
    check(
        unsafe { raw_syscall(SYS_UNLINK, KERNEL_PTR, 0, 0) } == ERR,
        88,
    );
    check(
        unsafe { raw_syscall(SYS_UNLINK, UNMAPPED_PTR, 0, 0) } == ERR,
        89,
    );
    check(
        unsafe { raw_syscall(SYS_MKDIR, KERNEL_PTR, 0, 0) } == ERR,
        90,
    );
    check(
        unsafe { raw_syscall(SYS_MKDIR, UNMAPPED_PTR, 0, 0) } == ERR,
        91,
    );
    check(
        unsafe { raw_syscall(SYS_RMDIR, KERNEL_PTR, 0, 0) } == ERR,
        92,
    );
    check(
        unsafe { raw_syscall(SYS_RMDIR, UNMAPPED_PTR, 0, 0) } == ERR,
        93,
    );

    // mkdir -> file inside -> rmdir refused while non-empty -> cleanup.
    check(mkdir(c"fdtd") == 0, 94);
    check(
        stat(c"fdtd", &mut st) == 0 && st.kind == KIND_DIR as u64,
        95,
    );
    let f = open_cstr(c"fdtd/f.tmp", O_WRONLY | O_CREAT | O_TRUNC);
    check(f >= 3, 96);
    check(write(f as u64, b"1") == 1 && close(f as u64) == 0, 97);
    check(rmdir(c"fdtd") == -1, 98);
    check(unlink(c"fdtd/f.tmp") == 0, 99);
    check(rmdir(c"fdtd") == 0, 100);
    check(stat(c"fdtd", &mut st) == -1, 101);
    check(rmdir(c"fdtd") == -1, 102);

    // Files are not capped any more (no whole-file buffer): 1 MiB written in
    // 4 KiB chunks, then one more byte, and the file reads back at its full
    // size.
    let big = open_cstr(c"fdt.tmp", O_WRONLY | O_CREAT | O_TRUNC);
    check(big >= 3, 103);
    let chunk = [0x5au8; 4096];
    let mut i = 0;
    while i < 256 {
        check(write(big as u64, &chunk) == 4096, 104);
        i += 1;
    }
    check(write(big as u64, b"x") == 1, 105);
    check(lseek(big as u64, 0, SEEK_END) == (1 << 20) + 1, 106);
    check(close(big as u64) == 0, 107);
    check(
        stat(c"fdt.tmp", &mut st) == 0 && st.size == (1 << 20) + 1,
        108,
    );
    let r = open_cstr(c"fdt.tmp", O_RDONLY);
    check(r >= 3, 109);
    check(
        lseek(r as u64, (1 << 20) - 1, SEEK_SET) == (1 << 20) - 1,
        110,
    );
    let mut last = [0u8; 4];
    check(
        read(r as u64, &mut last) == 2 && last[0] == 0x5a && last[1] == b'x',
        111,
    );
    check(close(r as u64) == 0, 112);
    check(unlink(c"fdt.tmp") == 0, 113);

    // FAT16 fixed root (512 slots, assumed by this test image): creating
    // files must start failing cleanly with -1 once it is full, and succeed
    // again after the files are removed. Names `RF000000`.. (valid 8.3).
    let mut name = *b"RF000000\0";
    let mut made = 0usize;
    while made < 600 {
        set_digits(&mut name, made);
        let f = open_cstr(cstr(&name), O_WRONLY | O_CREAT);
        if f < 0 {
            break;
        }
        check(close(f as u64) == 0, 114);
        made += 1;
    }
    check(made > 100 && made < 600, 115); // it filled up, after many creates
    set_digits(&mut name, made);
    check(open_cstr(cstr(&name), O_WRONLY | O_CREAT) == -1, 116); // still full
    let mut k = 0;
    while k < made {
        set_digits(&mut name, k);
        check(unlink(cstr(&name)) == 0, 117);
        k += 1;
    }
    set_digits(&mut name, made);
    let f = open_cstr(cstr(&name), O_WRONLY | O_CREAT);
    check(f >= 3 && close(f as u64) == 0, 118); // room again
    check(unlink(cstr(&name)) == 0, 119);

    // Long file names (VFAT): created with LFN entries and a `~1` alias,
    // found by long name (any ASCII case) and by alias, listed under the
    // exact long name, removed again.
    let lf = open_cstr(c"My Long.File Name.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(lf >= 3, 120);
    check(write(lf as u64, b"L1") == 2 && close(lf as u64) == 0, 121);
    check(
        stat(c"my long.file name.txt", &mut st) == 0 && st.size == 2,
        122,
    );
    check(stat(c"MYLONG~1.TXT", &mut st) == 0 && st.size == 2, 123);
    check(listed(b"My Long.File Name.TXT"), 124);
    check(!listed(b"MYLONG~1.TXT"), 125); // the alias is not listed
    check(unlink(c"MY LONG.FILE NAME.TXT") == 0, 126);
    check(stat(c"my long.file name.txt", &mut st) == -1, 127);
    check(stat(c"MYLONG~1.TXT", &mut st) == -1, 128);
    check(!listed(b"My Long.File Name.TXT"), 129);

    // A long directory name with a file inside.
    check(mkdir(c"A Long Directory") == 0, 130);
    check(
        stat(c"a long directory", &mut st) == 0 && st.kind == KIND_DIR as u64,
        131,
    );
    let inner = open_cstr(c"a long directory/inner file.txt", O_WRONLY | O_CREAT);
    check(inner >= 3 && close(inner as u64) == 0, 132);
    check(rmdir(c"A Long Directory") == -1, 133); // not empty
    check(unlink(c"a long directory/INNER FILE.TXT") == 0, 134);
    check(rmdir(c"a long directory") == 0, 135);
    check(stat(c"A Long Directory", &mut st) == -1, 136);

    // The longest name: 255 characters (21 slots in the root).
    let mut longest = [b'n'; 256];
    longest[251..255].copy_from_slice(b".txt");
    longest[255] = 0;
    // SAFETY: only the last byte is NUL.
    let longest = unsafe { core::ffi::CStr::from_bytes_with_nul_unchecked(&longest) };
    let lf = open_cstr(longest, O_WRONLY | O_CREAT);
    check(lf >= 3 && close(lf as u64) == 0, 137);
    check(stat(longest, &mut st) == 0 && st.size == 0, 138);
    check(unlink(longest) == 0, 139);

    // Invalid long names are refused.
    check(open_cstr(c"a:b.txt", O_WRONLY | O_CREAT) == -1, 140);
    check(open_cstr(c"trailing dot.", O_WRONLY | O_CREAT) == -1, 141);
    check(open_cstr(c"pipe|name.txt", O_WRONLY | O_CREAT) == -1, 142);
    check(
        open_cstr(c"ctrl\x01name.txt", O_WRONLY | O_CREAT) == -1,
        143,
    );

    // Alias uniqueness: twelve names with the same basis `COLLIS`; the
    // first nine take `~1`..`~9`, the rest the hash fallback. All must exist
    // side by side and be removable.
    let mut cname = *b"collision-00.dat\0";
    let mut c = 0;
    while c < 12 {
        cname[10] = b'0' + (c / 10) as u8;
        cname[11] = b'0' + (c % 10) as u8;
        let f = open_cstr(cstr_n(&cname), O_WRONLY | O_CREAT);
        check(f >= 3 && close(f as u64) == 0, 144);
        c += 1;
    }
    check(stat(c"COLLIS~1.DAT", &mut st) == 0, 145);
    check(stat(c"COLLIS~9.DAT", &mut st) == 0, 146);
    c = 0;
    while c < 12 {
        cname[10] = b'0' + (c / 10) as u8;
        cname[11] = b'0' + (c % 10) as u8;
        check(stat(cstr_n(&cname), &mut st) == 0, 147);
        check(unlink(cstr_n(&cname)) == 0, 148);
        c += 1;
    }
    check(stat(c"COLLIS~1.DAT", &mut st) == -1, 149);

    // dup / dup2: bad descriptors, the no-op case, aliases sharing one file.
    check(dup(99) == -1, 150);
    check(dup(9) == -1, 151); // not open
    check(dup2(99, 5) == -1, 152);
    check(dup2(1, 99) == -1, 153);
    check(dup2(9, 5) == -1, 154);
    check(dup2(STDOUT_FILENO, STDOUT_FILENO) == 1, 155); // no-op

    // pipe: hostile pointers first, then a round trip within this process.
    check(
        unsafe { raw_syscall(SYS_PIPE, KERNEL_PTR, 0, 0) } == ERR,
        156,
    );
    check(
        unsafe { raw_syscall(SYS_PIPE, UNMAPPED_PTR, 0, 0) } == ERR,
        157,
    );
    let Some((pr, pw)) = pipe() else { fail(158) };
    check(pr >= 3 && pw >= 3 && pr != pw, 159);
    check(write(pw, b"abc") == 3, 160);
    check(read(pw, &mut buf) == -1, 161); // the write end is not readable
    check(write(pr, b"x") == -1, 162); // the read end is not writable
    check(lseek(pr, 0, SEEK_SET) == -1, 163); // pipes do not seek
    let mut pbuf = [0u8; 4096];
    check(read(pr, &mut pbuf) == 3 && pbuf[..3] == *b"abc", 164);
    // A write takes what fits: 4096 of 5000 bytes, then the ring is drained.
    let data = [7u8; 5000];
    check(write(pw, &data) == 4096, 165);
    check(read(pr, &mut pbuf) == 4096 && pbuf[4095] == 7, 166);
    // The same write end through a dup: the object lives until BOTH close,
    // then the reader sees the data followed by EOF.
    let pw2 = dup(pw);
    check(pw2 >= 3 && pw2 as u64 != pw, 167);
    check(close(pw) == 0, 168);
    check(write(pw2 as u64, b"z") == 1, 169); // still open through the dup
    check(close(pw2 as u64) == 0, 170);
    check(read(pr, &mut pbuf) == 1 && pbuf[0] == b'z', 171);
    check(read(pr, &mut pbuf) == 0, 172); // EOF: no writer left
    check(close(pr) == 0, 173);
    // No reader left: write fails instead of blocking. A pipe write with no
    // reader raises SIGPIPE; with SIGPIPE ignored it reports -1 (the default
    // terminates with 141, covered by sigt).
    let Some((pr2, pw3)) = pipe() else { fail(174) };
    check(close(pr2) == 0, 175);
    check(sig_ignore(SIGPIPE) == 0, 176);
    check(write(pw3, b"x") == -1, 176);
    check(sig_default(SIGPIPE) == 0, 176);
    check(close(pw3) == 0, 177);

    // dup2 onto an open descriptor closes it first: a file descriptor
    // replaced by a pipe write end, and a writable file flushed by the
    // replacement.
    let Some((pr3, pw4)) = pipe() else { fail(178) };
    let fx = open_cstr(c"demo.txt", O_RDONLY);
    check(fx >= 3, 179);
    check(dup2(pw4, fx as u64) == fx, 180);
    check(read(fx as u64, &mut buf) == -1, 181); // no longer the file
    check(write(fx as u64, b"q") == 1, 182);
    check(close(pw4) == 0, 183); // the alias keeps the pipe open
    check(read(pr3, &mut pbuf) == 1 && pbuf[0] == b'q', 184);
    check(close(fx as u64) == 0, 185);
    check(read(pr3, &mut pbuf) == 0, 186); // last writer gone: EOF
    check(close(pr3) == 0, 187);
    let fw = open_cstr(c"fdt.tmp", O_WRONLY | O_CREAT | O_TRUNC);
    check(fw >= 3 && write(fw as u64, b"dd") == 2, 188);
    check(stat(c"fdt.tmp", &mut st) == 0 && st.size == 0, 189); // not flushed yet
    check(dup2(STDOUT_FILENO, fw as u64) == fw, 190); // drops the file: flush
    check(stat(c"fdt.tmp", &mut st) == 0 && st.size == 2, 191);
    check(close(fw as u64) == 0, 192);
    check(unlink(c"fdt.tmp") == 0, 193);

    // The kernel must not write through read-only user pages: this program's
    // own text (PRESENT|USER, not writable) as the destination of `read`,
    // `stat` and `pipe` is refused, and the text is intact afterwards.
    let text = _start as *const () as usize as u64;
    let before = unsafe { core::ptr::read_volatile(text as *const u32) };
    let fr = open_cstr(c"demo.txt", O_RDONLY);
    check(fr >= 3, 194);
    check(
        unsafe { raw_syscall(SYS_READ, fr as u64, text, 4) } == ERR,
        195,
    );
    check(
        unsafe { raw_syscall(SYS_STAT, c"demo.txt".as_ptr() as u64, text, 0) } == ERR,
        196,
    );
    check(unsafe { raw_syscall(SYS_PIPE, text, 0, 0) } == ERR, 197);
    check(read(fr as u64, &mut buf) == 4, 198); // the fd was not consumed by the refusal
    check(
        unsafe { core::ptr::read_volatile(text as *const u32) } == before,
        199,
    );
    check(close(fr as u64) == 0, 200);

    // exec / chdir / getcwd: kernel and unmapped pointers are rejected, the
    // kernel never writes `getcwd` output into read-only text, and a bad
    // argv pointer fails with a valid path (nothing is exec'd: we are still
    // here). Relative paths resolve against `/`; `..` stops there.
    check(
        unsafe { raw_syscall(SYS_EXEC, KERNEL_PTR, 0, 0) } == ERR,
        201,
    );
    check(
        unsafe { raw_syscall(SYS_EXEC, UNMAPPED_PTR, 0, 0) } == ERR,
        202,
    );
    check(
        unsafe { raw_syscall(SYS_CHDIR, KERNEL_PTR, 0, 0) } == ERR,
        203,
    );
    check(
        unsafe { raw_syscall(SYS_CHDIR, UNMAPPED_PTR, 0, 0) } == ERR,
        204,
    );
    check(
        unsafe { raw_syscall(SYS_GETCWD, KERNEL_PTR, 64, 0) } == ERR,
        205,
    );
    check(
        unsafe { raw_syscall(SYS_GETCWD, UNMAPPED_PTR, 64, 0) } == ERR,
        206,
    );
    check(unsafe { raw_syscall(SYS_GETCWD, text, 64, 0) } == ERR, 207);
    check(
        unsafe { core::ptr::read_volatile(text as *const u32) } == before,
        208,
    );
    check(
        unsafe { raw_syscall(SYS_EXEC, c"hello.elf".as_ptr() as u64, KERNEL_PTR, 1) } == ERR,
        209,
    );
    check(
        stat(c"../demo.txt", &mut st) == 0 && st.kind == KIND_FILE as u64,
        210,
    );
    check(stat(c"efi/../demo.txt", &mut st) == 0 && st.size == 73, 211);
    check(chdir(c"demo.txt") == -1 && chdir(c"nosuch") == -1, 212);
    check(
        chdir(c"efi/boot/../..") == 0 && stat(c"demo.txt", &mut st) == 0,
        213,
    );

    // Streaming I/O. A 100 000-byte file is written in 777-byte chunks (the
    // chunk edges fall inside sectors and clusters) and read back in
    // 1000-byte chunks; reads at sector/cluster boundaries, in the middle and
    // after seeking backwards; an in-place overwrite across boundaries; an
    // append that crosses clusters; the view of a second descriptor.
    const N: u64 = 100_000;
    let sf = open_cstr(c"fdt.str", O_WRONLY | O_CREAT | O_TRUNC);
    check(sf >= 3, 214);
    let mut wb = [0u8; 777];
    let mut o = 0u64;
    while o < N {
        let n = core::cmp::min(777, N - o) as usize;
        fill(&mut wb[..n], o);
        check(write(sf as u64, &wb[..n]) == n as i64, 215);
        o += n as u64;
    }
    check(lseek(sf as u64, 0, SEEK_END) == N as i64, 216);
    check(close(sf as u64) == 0, 217);
    check(stat(c"fdt.str", &mut st) == 0 && st.size == N, 218);
    let sr = open_cstr(c"fdt.str", O_RDONLY);
    check(sr >= 3, 219);
    let sr = sr as u64;
    let mut rb = [0u8; 1000];
    o = 0;
    while o < N {
        let n = read(sr, &mut rb);
        check(n > 0 && matches(&rb[..n as usize], o, |_| false), 220);
        o += n as u64;
    }
    check(o == N && read(sr, &mut rb) == 0, 221);
    let spots = [
        0u64,
        1,
        507,
        508,
        511,
        512,
        513,
        1020,
        1023,
        1024,
        1025,
        2047,
        2048,
        4091,
        4095,
        4096,
        50_001,
        N - 10,
    ];
    let mut s = 0;
    while s < spots.len() {
        let at = spots[s];
        check(lseek(sr, at, SEEK_SET) == at as i64, 222);
        let want = core::cmp::min(20, N - at) as usize;
        let n = read(sr, &mut rb[..20]);
        check(n == want as i64 && matches(&rb[..want], at, |_| false), 223);
        s += 1;
    }
    let mut page = [0u8; 4096];
    check(lseek(sr, 1000, SEEK_SET) == 1000, 224);
    check(
        read(sr, &mut page) == 4096 && matches(&page, 1000, |_| false),
        225,
    );
    check(close(sr) == 0, 226);

    // Overwrite in place: three runs across sector/cluster boundaries and the
    // very end; the size does not change.
    let ow = open_cstr(c"fdt.str", O_WRONLY);
    check(ow >= 3, 227);
    let ow = ow as u64;
    check(
        lseek(ow, 1020, SEEK_SET) == 1020 && write(ow, &[0xee; 20]) == 20,
        228,
    );
    check(
        lseek(ow, 4090, SEEK_SET) == 4090 && write(ow, &[0xee; 12]) == 12,
        229,
    );
    check(
        lseek(ow, N - 3, SEEK_SET) == (N - 3) as i64 && write(ow, &[0xee; 3]) == 3,
        230,
    );
    check(close(ow) == 0, 231);
    let patched = |o: u64| (1020..1040).contains(&o) || (4090..4102).contains(&o) || o >= N - 3;
    check(stat(c"fdt.str", &mut st) == 0 && st.size == N, 232);
    let sr = open_cstr(c"fdt.str", O_RDONLY) as u64;
    o = 0;
    while o < N {
        let n = read(sr, &mut rb);
        check(n > 0 && matches(&rb[..n as usize], o, patched), 233);
        o += n as u64;
    }
    check(o == N, 234);
    check(close(sr) == 0, 235);

    // Append 5000 bytes in two writes: the file grows across clusters, the old
    // tail stays.
    let ap = open_cstr(c"fdt.str", O_WRONLY | O_APPEND);
    check(ap >= 3, 236);
    let mut ab = [0u8; 2500];
    fill(&mut ab, N);
    check(write(ap as u64, &ab) == 2500, 237);
    fill(&mut ab, N + 2500);
    check(write(ap as u64, &ab) == 2500, 238);
    check(close(ap as u64) == 0, 239);
    check(stat(c"fdt.str", &mut st) == 0 && st.size == N + 5000, 240);
    let sr = open_cstr(c"fdt.str", O_RDONLY) as u64;
    check(lseek(sr, N - 8, SEEK_SET) == (N - 8) as i64, 241);
    let n = read(sr, &mut page[..20]);
    check(n == 20, 242);
    let patched = |o: u64| (N - 3..N).contains(&o);
    check(matches(&page[..20], N - 8, patched), 243);
    check(lseek(sr, N + 4990, SEEK_SET) == (N + 4990) as i64, 244);
    check(
        read(sr, &mut page) == 10 && matches(&page[..10], N + 4990, |_| false),
        245,
    );
    check(read(sr, &mut page) == 0, 246);
    check(close(sr) == 0, 247);

    // Two descriptors on one file. A truncating writer empties the file for
    // everybody at once and what it wrote is visible to a reader before it
    // closes; `stat` (the directory entry) keeps the old size until the
    // writer's commit.
    let tw = open_cstr(c"fdt.str", O_WRONLY | O_TRUNC);
    check(tw >= 3, 248);
    let tr = open_cstr(c"fdt.str", O_RDONLY);
    check(tr >= 3, 249);
    check(read(tr as u64, &mut rb) == 0, 250);
    check(write(tw as u64, b"0123456789") == 10, 251);
    check(
        read(tr as u64, &mut rb) == 10 && rb[..10] == *b"0123456789",
        252,
    );
    check(stat(c"fdt.str", &mut st) == 0 && st.size == N + 5000, 253);
    check(close(tw as u64) == 0, 254);
    check(stat(c"fdt.str", &mut st) == 0 && st.size == 10, 255);
    // Unlinked while a reader has it open: the reader keeps working, the
    // name is gone at once, and the space returns at the last close.
    check(lseek(tr as u64, 0, SEEK_SET) == 0, 256);
    check(unlink(c"fdt.str") == 0, 257);
    check(stat(c"fdt.str", &mut st) == -1, 258);
    check(
        read(tr as u64, &mut rb) == 10 && rb[..10] == *b"0123456789",
        259,
    );
    check(close(tr as u64) == 0, 260);
    check(open_cstr(c"fdt.str", O_RDONLY) == -1, 261);

    // Signal ABI: kernel-address handlers/restorers, SIGKILL, unsupported
    // numbers are rejected; `wait` takes only WNOHANG/WUNTRACED/WCONTINUED; a
    // forked child whose
    // `sigreturn` frame pointer is a kernel or unmapped address is killed
    // (status 139), the kernel keeps running.
    check(sigaction_raw(SIGUSR1, KERNEL_PTR, KERNEL_PTR) == -1, 262);
    check(sigaction_raw(SIGUSR1, 0x40_0000, KERNEL_PTR) == -1, 263);
    check(sigaction_raw(SIGKILL, 0x40_0000, 0x40_0000) == -1, 264);
    check(sigaction_raw(0, 0x40_0000, 0x40_0000) == -1, 265);
    check(sigaction_raw(64, 0x40_0000, 0x40_0000) == -1, 266);
    check(kill(getpid() as u64, 4) == -1, 267); // not a supported signal
                                                // Signal 3 (SIGQUIT) is supported: its mask bit blocks and unblocks.
    check(sigprocmask(SIG_BLOCK, sig_bit(SIGQUIT)) == 0, 267);
    check(
        sigprocmask(SIG_UNBLOCK, sig_bit(SIGQUIT)) == sig_bit(SIGQUIT) as i64,
        267,
    );
    check(unsafe { raw_syscall(SYS_WAIT, 0, 0, 8) } == ERR, 268); // unknown flag
    check(wait_nohang(0, None) == -1, 269); // no child at all
    let mut sst = 0u64;
    let bad_rsp = [KERNEL_PTR, UNMAPPED_PTR];
    let mut s = 0;
    while s < bad_rsp.len() {
        let child = fork();
        check(child >= 0, 270);
        if child == 0 {
            unsafe {
                asm!(
                    "mov rsp, {sp}",
                    "mov eax, {nr}",
                    "int 0x80",
                    sp = in(reg) bad_rsp[s],
                    nr = const SYS_SIGRETURN,
                    options(noreturn)
                )
            }
        }
        check(
            wait(child as u64, Some(&mut sst)) == child && sst == 139,
            271,
        );
        s += 1;
    }

    // One `write` call of 2 MiB to a file and to a pipe is not capped: the
    // file takes all of it (a position-independent pattern, spot-checked after
    // reopening); a pipe end takes one 4096-byte chunk per call; stdout is
    // still capped at 1 MiB per call (rejected, nothing printed). A FAT error
    // half-way (partial count) needs fault injection and is not tested.
    const TWO_MIB: usize = 2 << 20;
    let mbuf = mmap(TWO_MIB as u64, PROT_READ | PROT_WRITE);
    check(mbuf > 0, 272);
    let mb = unsafe { core::slice::from_raw_parts_mut(mbuf as *mut u8, TWO_MIB) };
    let mut k = 0;
    while k < TWO_MIB {
        mb[k] = (k ^ (k >> 12)) as u8;
        k += 1;
    }
    let wf = open_cstr(c"fdt.two", O_WRONLY | O_CREAT | O_TRUNC);
    check(wf >= 3, 273);
    check(write(wf as u64, mb) == TWO_MIB as i64, 274);
    check(lseek(wf as u64, 0, SEEK_END) == TWO_MIB as i64, 275);
    check(close(wf as u64) == 0, 276);
    check(
        stat(c"fdt.two", &mut st) == 0 && st.size == TWO_MIB as u64,
        277,
    );
    let rf = open_cstr(c"fdt.two", O_RDONLY);
    check(rf >= 3, 278);
    let offs = [0usize, (1 << 20) + 13, TWO_MIB - 4096];
    let mut oi = 0;
    while oi < offs.len() {
        let mut spot = [0u8; 4096];
        check(
            lseek(rf as u64, offs[oi] as u64, SEEK_SET) == offs[oi] as i64,
            279,
        );
        check(read(rf as u64, &mut spot) == 4096, 280);
        check(spot[..] == mb[offs[oi]..offs[oi] + 4096], 281);
        oi += 1;
    }
    check(close(rf as u64) == 0, 282);
    check(unlink(c"fdt.two") == 0, 283);
    let (pr, pw) = pipe().unwrap_or((0, 0));
    check(pr >= 3 && pw >= 3, 284);
    check(write(pw, mb) == 4096, 285);
    check(close(pr) == 0 && close(pw) == 0, 286);
    check(
        unsafe { raw_syscall(SYS_WRITE, STDOUT_FILENO, mbuf as u64, TWO_MIB as u64) } == ERR,
        287,
    );
    check(munmap(mbuf as u64, TWO_MIB as u64) == 0, 288);

    // `kill(pid, 0)` is the existence probe: it posts nothing. A sleeping
    // child is live (0) and keeps running (no status yet); once killed with
    // SIGKILL (137) and reaped, the probe says -1.
    let kid = fork();
    check(kid >= 0, 289);
    if kid == 0 {
        ulib::sleep_ms(100_000);
        exit(0);
    }
    check(kill(kid as u64, 0) == 0, 290);
    ulib::yield_now();
    check(wait_nohang(kid as u64, None) == 0, 291); // still running
    check(kill(kid as u64, 0) == 0, 292); // the probe did not kill it
    check(kill(kid as u64, SIGKILL) == 0, 293);
    let mut kst = 0u64;
    check(wait(kid as u64, Some(&mut kst)) == kid && kst == 137, 294);
    check(kill(kid as u64, 0) == -1, 295);
    check(kill(0, 0) == -1, 296);

    // Close-on-exec: `FD_CLOEXEC` belongs to the descriptor SLOT (not the
    // shared open file). `open`/`pipe`/`socket` set it at creation, `fcntl`
    // reads and changes it, `dup`/`dup2` clear it on the new fd and `fork`
    // copies it. What `exec` and `spawn` do with it is `exect cloexec`.
    let cf = open_cstr(c"demo.txt", O_RDONLY | O_CLOEXEC);
    check(cf >= 3 && fcntl_getfd(cf as u64) == FD_CLOEXEC as i64, 297);
    check(
        fcntl_setfd(cf as u64, 0) == 0 && fcntl_getfd(cf as u64) == 0,
        298,
    );
    check(
        fcntl_setfd(cf as u64, FD_CLOEXEC) == 0 && fcntl_getfd(cf as u64) == FD_CLOEXEC as i64,
        299,
    );
    check(read(cf as u64, &mut buf) == 4, 300); // the flag does not affect I/O
    let dfd = dup(cf as u64);
    check(
        dfd >= 3 && fcntl_getfd(dfd as u64) == 0 && fcntl_getfd(cf as u64) == FD_CLOEXEC as i64,
        301,
    );
    let cw = open_cstr(c"fdt.co", O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC);
    check(cw >= 3 && fcntl_getfd(cw as u64) == FD_CLOEXEC as i64, 302);
    check(write(cw as u64, b"x") == 1 && close(cw as u64) == 0, 303);
    check(unlink(c"fdt.co") == 0, 303);
    check(
        dup2(dfd as u64, cf as u64) == cf && fcntl_getfd(cf as u64) == 0,
        304,
    );
    check(close(cf as u64) == 0 && close(dfd as u64) == 0, 305);
    check(fcntl_getfd(99) == -1 && fcntl_setfd(99, 0) == -1, 306);
    let nf = open_cstr(c"demo.txt", O_RDONLY);
    check(nf >= 3 && fcntl_setfd(nf as u64, FD_CLOEXEC) == 0, 306);
    check(
        unsafe { raw_syscall(SYS_FCNTL, nf as u64, 99, 0) } == ERR,
        307,
    );
    check(
        unsafe { raw_syscall(SYS_FCNTL, nf as u64, F_SETFD, 2) } == ERR
            && fcntl_getfd(nf as u64) == FD_CLOEXEC as i64,
        308,
    );
    check(close(nf as u64) == 0, 308);

    // `pipe` flags: both ends flagged; an unknown flag bit is rejected before
    // any descriptor exists.
    let (cr, cwp) = pipe_flags(O_CLOEXEC).unwrap_or((0, 0));
    check(
        cr >= 3
            && cwp >= 3
            && fcntl_getfd(cr) == FD_CLOEXEC as i64
            && fcntl_getfd(cwp) == FD_CLOEXEC as i64,
        309,
    );
    check(close(cr) == 0 && close(cwp) == 0, 310);
    let mut junk = [0u64; 2];
    check(
        unsafe { raw_syscall(SYS_PIPE, junk.as_mut_ptr() as u64, 1, 0) } == ERR,
        311,
    );

    // `fork` copies each slot's flag; the parent's slot is unchanged.
    let ff = open_cstr(c"demo.txt", O_RDONLY | O_CLOEXEC);
    check(ff >= 3, 312);
    let fk = fork();
    check(fk >= 0, 312);
    if fk == 0 {
        exit(if fcntl_getfd(ff as u64) == FD_CLOEXEC as i64 {
            0
        } else {
            1
        });
    }
    let mut fst = 0u64;
    check(wait(fk as u64, Some(&mut fst)) == fk && fst == 0, 313);
    check(close(ff as u64) == 0, 313);

    // `socket` takes the flag as a type bit (like Linux `SOCK_CLOEXEC`) and
    // still rejects an unknown type bit.
    let sk = unsafe { raw_syscall(SYS_SOCKET, SOCK_DGRAM | O_CLOEXEC, 0, 0) } as i64;
    check(sk >= 3 && fcntl_getfd(sk as u64) == FD_CLOEXEC as i64, 314);
    check(close(sk as u64) == 0, 314);
    check(
        unsafe { raw_syscall(SYS_SOCKET, SOCK_DGRAM | 32, 0, 0) } == ERR,
        315,
    );

    // A zero-length `read` still validates the descriptor: a closed one is -1
    // (as `write` reports), never a silent 0.
    let zf = open_cstr(c"demo.txt", O_RDONLY);
    check(zf >= 3 && close(zf as u64) == 0, 316);
    check(read(zf as u64, &mut buf[..0]) == -1, 316);

    // `O_CLOEXEC` combines with the access mode but must not make an invalid
    // combination valid: `O_TRUNC` on a read-only open and an unknown bit.
    check(
        open_cstr(c"demo.txt", O_RDONLY | O_CLOEXEC | O_TRUNC) == -1,
        317,
    );
    check(open_cstr(c"demo.txt", O_WRONLY | O_CLOEXEC | 64) == -1, 318);

    // Sessions: the caller is in the boot session (0) and is a group leader
    // (spawned with its own group), so `setsid` must fail. A forked child is
    // not a leader: it creates its own session, and the parent can still read
    // that sid while the child is a Zombie.
    let me = getpid() as u64;
    let my_sid = getsid(0);
    check(my_sid >= 0 && my_sid == getsid(me), 319);
    check(getsid(me + 10_000) == -1, 320);
    check(setsid() == -1, 321);

    let (pr, pw) = match pipe() {
        Some(p) => p,
        None => fail(322),
    };
    let sk = fork();
    if sk == 0 {
        close(pr);
        let ok = setsid() == 0 && getsid(0) == getpid();
        write(pw, &[ok as u8]);
        exit(if ok { 0 } else { 1 });
    }
    check(sk > 0, 322);
    close(pw);
    let mut ready = [0u8; 1];
    let n = read(pr, &mut ready);
    close(pr);
    check(n == 1 && ready[0] == 1, 322);
    let mut tries = 0;
    while kill(sk as u64, 0) == 0 && tries < 100_000 {
        yield_now();
        tries += 1;
    }
    check(kill(sk as u64, 0) == -1 && getsid(sk as u64) == sk, 323);
    let mut sst = 0u64;
    check(wait(sk as u64, Some(&mut sst)) == sk && sst == 0, 324);

    // A child that calls setsid is a session leader and leaves the parent's
    // session: setpgid(0,0) and moving it back to the parent's group are -1.
    let my_pgid = getpgid(0) as u64;
    let (sr, sw) = match pipe() {
        Some(p) => p,
        None => fail(325),
    };
    let sg = fork();
    if sg == 0 {
        close(sw);
        let mut raw = [0u8; 8];
        let n = read(sr, &mut raw);
        close(sr);
        let parent_pgid = u64::from_le_bytes(raw);
        let ok = setsid() == 0 && n == 8 && setpgid(0, 0) == -1 && setpgid(0, parent_pgid) == -1;
        exit(if ok { 0 } else { 1 });
    }
    check(sg > 0, 325);
    close(sr);
    write(sw, &my_pgid.to_le_bytes());
    close(sw);
    let mut gst = 0u64;
    check(wait(sg as u64, Some(&mut gst)) == sg && gst == 0, 325);

    // Default termios is cooked: ISIG|ICANON|ECHO|ECHOE, standard
    // erase/kill/EOF, no raw timing. TCSETS/TCGETS round-trip.
    let mut t0 = Termios::new();
    check(
        tcgets(0, &mut t0) == 0
            && t0.lflag & (ISIG | ICANON | ECHO | ECHOE) == ISIG | ICANON | ECHO | ECHOE
            && t0.cc[VERASE] == 0x08
            && t0.cc[VKILL] == 0x15
            && t0.cc[VEOF] == 0x04
            && t0.cc[VMIN] == 0
            && t0.cc[VTIME] == 0,
        326,
    );
    check(tcsets(0, &t0) == 0, 326);
    let mut rt = Termios::new();
    check(tcgets(0, &mut rt) == 0 && rt == t0, 326);

    // Wrong fd, unknown request and hostile pointers.
    let mut bad = Termios::new();
    check(
        tcgets(1, &mut bad) == -1
            && tcsets(1, &t0) == -1
            && tcgets(99, &mut bad) == -1
            && unsafe { raw_syscall(SYS_IOCTL, 0, 0xdead, 0) } == ERR,
        327,
    );
    check(
        unsafe { raw_syscall(SYS_IOCTL, 0, TCGETS, KERNEL_PTR) } == ERR
            && unsafe { raw_syscall(SYS_IOCTL, 0, TCSETS, UNMAPPED_PTR) } == ERR,
        327,
    );

    // Whole-block validation: an unknown flag, a reserved cc slot and a
    // non-zero VMIN are all -1 with the attributes unchanged.
    let mut bad = t0;
    bad.lflag |= 1 << 31;
    check(tcsets(0, &bad) == -1, 328);
    let mut bad = t0;
    bad.cc[5] = 1;
    check(tcsets(0, &bad) == -1, 328);
    let mut bad = t0;
    bad.cc[VMIN] = 1;
    check(tcsets(0, &bad) == -1, 328);
    let mut now = Termios::new();
    check(tcgets(0, &mut now) == 0 && now == t0, 328);

    // A readable `/dev/tty` shares the attributes; a write-only one is not a
    // console input handle.
    let tr = open_cstr(c"/dev/tty", O_RDONLY);
    check(
        tr >= 3 && tcgets(tr as u64, &mut rt) == 0 && tcsets(tr as u64, &t0) == 0,
        329,
    );
    let mut pg = 0u64;
    check(
        tiocgpgrp(tr as u64, &mut pg) == 0 && pg as i64 == tcgetpgrp(0),
        329,
    );
    check(close(tr as u64) == 0, 329);
    let tw = open_cstr(c"/dev/tty", O_WRONLY);
    check(
        tw >= 3 && tcgets(tw as u64, &mut rt) == -1 && tcsets(tw as u64, &t0) == -1,
        329,
    );
    check(close(tw as u64) == 0, 329);

    // TIOCGPGRP/TIOCSPGRP match tcgetpgrp/tcsetpgrp: current group, pgrp 0
    // and an unknown group, plus bad pointers.
    let mut pg = 0u64;
    check(tiocgpgrp(0, &mut pg) == 0 && pg as i64 == tcgetpgrp(0), 330);
    check(tiocgpgrp(1, &mut pg) == -1, 330);
    check(
        unsafe { raw_syscall(SYS_IOCTL, 0, TIOCGPGRP, KERNEL_PTR) } == ERR
            && unsafe { raw_syscall(SYS_IOCTL, 0, TIOCSPGRP, KERNEL_PTR) } == ERR,
        330,
    );
    let my_pg = getpgid(0) as u64;
    check(
        tiocspgrp(0, my_pg) == 0 && tiocspgrp(0, 0) == -1 && tiocspgrp(0, my_pg + 10_000) == -1,
        330,
    );

    // A background child that ignores SIGTTOU may take the tty with
    // TIOCSPGRP; after it exits the parent (also ignoring SIGTTOU) takes it
    // back because the old foreground group has no alive member.
    check(sig_ignore(SIGTTOU) == 0, 331);
    let bg = fork();
    if bg == 0 {
        if setpgid(0, 0) != 0 {
            exit(1)
        }
        exit(if tiocspgrp(0, getpid() as u64) == 0 {
            0
        } else {
            1
        });
    }
    check(bg > 0, 331);
    let mut bgst = 0u64;
    check(wait(bg as u64, Some(&mut bgst)) == bg && bgst == 0, 331);
    check(tiocspgrp(0, getpgid(0) as u64) == 0, 331);
    check(tcgetpgrp(0) == getpgid(0), 331);

    // A zero-length console read must not touch the buffer (raw mode used to
    // index dst[0]).
    let mut empty = [0u8; 0];
    check(read(0, &mut empty) == 0, 332);

    // Console text size: the 1280x800 framebuffer is 160x50 8x16 cells.
    let mut ws = Winsize::default();
    check(
        tiocgwinsz(0, &mut ws) == 0
            && ws.cols == 160
            && ws.rows == 50
            && ws.xpixel == 0
            && ws.ypixel == 0,
        333,
    );
    check(
        tiocgwinsz(1, &mut ws) == -1 && tiocgwinsz(99, &mut ws) == -1,
        334,
    );
    check(
        unsafe { raw_syscall(SYS_IOCTL, 0, TIOCGWINSZ, KERNEL_PTR) } == ERR
            && unsafe { raw_syscall(SYS_IOCTL, 0, TIOCGWINSZ, UNMAPPED_PTR) } == ERR,
        335,
    );

    // Global PS/2 kana-mode ioctl: default off, on/off round trip, bad value,
    // non-tty handles and hostile pointers.
    let mut kana = 1u64;
    check(tiocgkana(0, &mut kana) == 0 && kana == 0, 341);
    check(
        tiocskana(0, true) == 0 && tiocgkana(0, &mut kana) == 0 && kana == 1,
        341,
    );
    check(
        tiocskana(0, false) == 0 && tiocgkana(0, &mut kana) == 0 && kana == 0,
        341,
    );
    check(
        tiocgkana(1, &mut kana) == -1 && tiocskana(1, true) == -1 && tiocgkana(99, &mut kana) == -1,
        342,
    );
    let bad_kana = 2u64;
    check(
        unsafe { raw_syscall(SYS_IOCTL, 0, TIOCGKANA, KERNEL_PTR) } == ERR
            && unsafe { raw_syscall(SYS_IOCTL, 0, TIOCGKANA, UNMAPPED_PTR) } == ERR
            && unsafe { raw_syscall(SYS_IOCTL, 0, TIOCSKANA, KERNEL_PTR) } == ERR
            && unsafe { raw_syscall(SYS_IOCTL, 0, TIOCSKANA, UNMAPPED_PTR) } == ERR
            && unsafe { raw_syscall(SYS_IOCTL, 0, TIOCSKANA, &bad_kana as *const u64 as u64) }
                == ERR,
        343,
    );

    // The table has 64 slots (0..63). Fill every one: 0/1/2 are open, the
    // first file gets fd 3, and 60 dups fill 4..63. The 65th open/dup fails,
    // but closing one slot makes it available again.
    let base = open_cstr(c"demo.txt", O_RDONLY);
    check(base == 3, 336);
    let mut fds = [-1i64; 64];
    fds[0] = base;
    let mut nfds = 1usize;
    while nfds < 61 {
        let d = dup(base as u64);
        check(d >= 0, 336);
        fds[nfds] = d;
        nfds += 1;
    }
    check(fcntl_getfd(63) == 0, 337);
    check(
        open_cstr(c"demo.txt", O_RDONLY) == -1 && dup(base as u64) == -1,
        337,
    );
    check(close(fds[60] as u64) == 0, 338);
    let reopened = open_cstr(c"demo.txt", O_RDONLY);
    check(reopened == 63, 338);
    fds[60] = reopened;
    let mut i = 0;
    while i < nfds {
        check(close(fds[i] as u64) == 0, 338);
        i += 1;
    }

    // 339. sync has no arguments and reports success.
    check(unsafe { raw_syscall(SYS_SYNC, 0, 0, 0) } == 0, 339);

    // 340. rename validates both pointers and flags before touching the FAT.
    check(
        unsafe {
            raw_syscall(SYS_RENAME, KERNEL_PTR, UNMAPPED_PTR, 0) == ERR
                && raw_syscall(SYS_RENAME, c"demo.txt".as_ptr() as u64, UNMAPPED_PTR, 0) == ERR
                && raw_syscall(
                    SYS_RENAME,
                    c"demo.txt".as_ptr() as u64,
                    c"demo.txt".as_ptr() as u64,
                    2,
                ) == ERR
        },
        340,
    );

    // 344. statx: size/kind/mtime of a FAT file and the root, missing path,
    // and hostile/read-only pointers rejected before filesystem work.
    let mut sx = Statx::default();
    check(
        statx(c"demo.txt", &mut sx) == 0
            && sx.size == 73
            && sx.kind == KIND_FILE as u64
            && sx.mtime > 0,
        344,
    );
    check(
        statx(c"/", &mut sx) == 0 && sx.size == 0 && sx.kind == KIND_DIR as u64 && sx.mtime == 0,
        344,
    );
    check(statx(c"no-such-file", &mut sx) == -1, 344);
    check(
        unsafe {
            raw_syscall(SYS_STATX, KERNEL_PTR, &mut sx as *mut Statx as u64, 0) == ERR
                && raw_syscall(SYS_STATX, UNMAPPED_PTR, &mut sx as *mut Statx as u64, 0) == ERR
                && raw_syscall(SYS_STATX, c"demo.txt".as_ptr() as u64, KERNEL_PTR, 0) == ERR
                && raw_syscall(SYS_STATX, c"demo.txt".as_ptr() as u64, UNMAPPED_PTR, 0) == ERR
                && raw_syscall(SYS_STATX, c"demo.txt".as_ptr() as u64, text, 0) == ERR
        },
        344,
    );

    // 345. utime: FAT 2-second granularity, clamping, rejection of dirs and
    // mounts, hostile path pointers, and an existing file updated in place.
    let fd = open_cstr(c"fdt.ut", O_WRONLY | O_CREAT | O_TRUNC);
    check(
        fd >= 0 && write(fd as u64, b"z") == 1 && close(fd as u64) == 0,
        345,
    );
    check(utime(c"fdt.ut", 1_709_210_096) == 0, 345);
    check(
        statx(c"fdt.ut", &mut sx) == 0 && sx.size == 1 && sx.mtime == 1_709_210_096,
        345,
    );
    check(
        utime(c"fdt.ut", 1_709_210_097) == 0
            && statx(c"fdt.ut", &mut sx) == 0
            && sx.mtime == 1_709_210_096,
        345,
    );
    check(
        utime(c"fdt.ut", 0) == 0 && statx(c"fdt.ut", &mut sx) == 0 && sx.mtime == 315_532_800,
        345,
    );
    check(
        utime(c"fdt.ut", u64::MAX) == 0
            && statx(c"fdt.ut", &mut sx) == 0
            && sx.mtime == 4_354_819_198,
        345,
    );
    check(
        utime(c"no-such-file", 0) == -1
            && utime(c"efi", 0) == -1
            && utime(c"/", 0) == -1
            && utime(c"/tmp", 0) == -1,
        345,
    );
    check(
        unsafe {
            raw_syscall(SYS_UTIME, KERNEL_PTR, 0, 0) == ERR
                && raw_syscall(SYS_UTIME, UNMAPPED_PTR, 0, 0) == ERR
        },
        345,
    );
    check(unlink(c"fdt.ut") == 0, 345);

    // 346. fs_info: capacity adds up and hostile/read-only output pointers
    // are rejected.
    let mut fi = FsInfo::default();
    check(
        fs_info(&mut fi) == 0
            && fi.total_bytes > 0
            && fi.free_bytes <= fi.total_bytes
            && fi.used_bytes == fi.total_bytes - fi.free_bytes,
        346,
    );
    check(
        unsafe {
            raw_syscall(SYS_FS_INFO, KERNEL_PTR, 0, 0) == ERR
                && raw_syscall(SYS_FS_INFO, UNMAPPED_PTR, 0, 0) == ERR
                && raw_syscall(SYS_FS_INFO, text, 0, 0) == ERR
        },
        346,
    );

    // 347. O_RDWR: one descriptor reads, writes and seeks through one shared
    // position; O_APPEND writes at the live end; strictness is unchanged
    // (no access mode / unknown bit / O_RDONLY stays bare / procfs is
    // read-only / directories have no read-write fd).
    let mut rbuf = [0u8; 8];
    let fd = open_cstr(c"fdt.rw", O_RDWR | O_CREAT | O_TRUNC);
    check(fd >= 3 && write(fd as u64, b"abc") == 3, 347);
    check(
        lseek(fd as u64, 0, SEEK_SET) == 0
            && read(fd as u64, &mut rbuf) == 3
            && &rbuf[..3] == b"abc",
        347,
    );
    check(
        lseek(fd as u64, 1, SEEK_SET) == 1 && write(fd as u64, b"X") == 1,
        347,
    );
    // The write moved the shared position to 2: the read continues there.
    check(read(fd as u64, &mut rbuf[..1]) == 1 && rbuf[0] == b'c', 347);
    check(
        lseek(fd as u64, 0, SEEK_SET) == 0
            && read(fd as u64, &mut rbuf) == 3
            && &rbuf[..3] == b"aXc",
        347,
    );
    check(close(fd as u64) == 0, 347);
    let fd = open_cstr(c"fdt.rw", O_RDWR | O_APPEND);
    check(fd >= 3 && lseek(fd as u64, 0, SEEK_SET) == 0, 347);
    // O_APPEND writes at the live end despite the seek to 0.
    check(write(fd as u64, b"!") == 1 && close(fd as u64) == 0, 347);
    let fd = open_cstr(c"fdt.rw", O_RDONLY);
    check(
        fd >= 3 && read(fd as u64, &mut rbuf) == 4 && &rbuf[..4] == b"aXc!",
        347,
    );
    check(close(fd as u64) == 0, 347);
    check(open_cstr(c"fdt.rw", 0) == -1, 347);
    check(open_cstr(c"fdt.rw", O_RDWR | 64) == -1, 347);
    check(open_cstr(c"demo.txt", O_RDONLY | O_TRUNC) == -1, 347);
    check(open_cstr(c"/proc/uptime", O_RDWR) == -1, 347);
    check(open_cstr(c"efi", O_RDWR) == -1, 347);
    check(unlink(c"fdt.rw") == 0, 347);

    // 348. rename validates flags before any filesystem work on the
    // cross-directory path too, and a FAT file moves across directories
    // (content preserved) and back.
    check(mkdir(c"FDT.RD") == 0, 348);
    check(
        unsafe {
            raw_syscall(
                SYS_RENAME,
                c"demo.txt".as_ptr() as u64,
                c"FDT.RD/X".as_ptr() as u64,
                2,
            ) == ERR
        },
        348,
    );
    check(
        unsafe {
            raw_syscall(
                SYS_RENAME,
                c"demo.txt".as_ptr() as u64,
                c"FDT.RD/X".as_ptr() as u64,
                0,
            ) == 0
        },
        348,
    );
    check(
        stat(c"demo.txt", &mut st) == -1 && stat(c"FDT.RD/X", &mut st) == 0 && st.size == 73,
        348,
    );
    check(
        unsafe {
            raw_syscall(
                SYS_RENAME,
                c"FDT.RD/X".as_ptr() as u64,
                c"demo.txt".as_ptr() as u64,
                RENAME_REPLACE,
            ) == 0
        },
        348,
    );
    check(stat(c"demo.txt", &mut st) == 0 && st.size == 73, 348);
    check(rmdir(c"FDT.RD") == 0, 348);

    // 349. env_set/env_get round trip, in-place replace, empty-value delete
    // and strict missing-delete.
    let mut vbuf = [0u8; ENV_VALUE_MAX + 1];
    check(
        env_set(c"FDT_A", c"one") == 0 && env_get(c"FDT_A", &mut vbuf) == 3,
        349,
    );
    check(&vbuf[..3] == b"one", 349);
    check(
        env_set(c"FDT_A", c"two") == 0 && env_get(c"FDT_A", &mut vbuf) == 3,
        349,
    );
    check(&vbuf[..3] == b"two", 349);
    check(
        env_set(c"FDT_A", c"") == 0 && env_get(c"FDT_A", &mut vbuf) == -1,
        349,
    );
    check(env_set(c"FDT_MISSING", c"") == -1, 349);
    check(env_get(c"FDT_MISSING", &mut vbuf) == -1, 349);

    // 350. limits and hostile pointers: a too-small env_get length, a
    // 32-byte name, a 256-byte value, '=' in a name, kernel/unmapped
    // pointers, a read-only output page and the 17th distinct name are -1
    // and change nothing.
    let name32 = *b"0123456789abcdef0123456789abcdef";
    let value256 = [b'v'; 256];
    let mut name_buf = [0u8; 33];
    name_buf[..32].copy_from_slice(&name32);
    let mut value_buf = [0u8; 257];
    value_buf[..256].copy_from_slice(&value256);
    // A too-small env_get length writes nothing (before the table fills).
    check(
        env_set(c"FDT_S", c"abc") == 0 && env_get(c"FDT_S", &mut vbuf[..3]) == -1,
        350,
    );
    check(env_get(c"FDT_S", &mut vbuf) == 3, 350); // the full buffer works
    check(env_set(c"FDT_S", c"") == 0, 350);
    for i in 0..ENV_MAX as u8 {
        let mut nb = [0u8; 4];
        nb[0] = b'E';
        nb[1] = b'0' + i / 10;
        nb[2] = b'0' + i % 10;
        check(env_set(from_nul(&nb, 3), c"v") == 0, 350);
    }
    check(env_set(c"FDT_FULL", c"v") == -1, 350); // table full
    check(
        env_set(
            core::ffi::CStr::from_bytes_until_nul(&name_buf).unwrap(),
            c"v",
        ) == -1,
        350,
    ); // 32-byte name
    check(
        env_set(
            c"FDT_LONG",
            core::ffi::CStr::from_bytes_until_nul(&value_buf).unwrap(),
        ) == -1,
        350,
    ); // 256-byte value
    check(env_set(c"A=B", c"v") == -1, 350); // '=' in a name
    check(
        unsafe {
            raw_syscall(SYS_ENV_SET, KERNEL_PTR, c"x".as_ptr() as u64, 0) == ERR
                && raw_syscall(SYS_ENV_SET, UNMAPPED_PTR, c"x".as_ptr() as u64, 0) == ERR
                && raw_syscall(SYS_ENV_SET, c"X".as_ptr() as u64, KERNEL_PTR, 0) == ERR
                && raw_syscall(SYS_ENV_SET, c"X".as_ptr() as u64, UNMAPPED_PTR, 0) == ERR
        },
        350,
    );
    check(
        unsafe {
            raw_syscall(SYS_ENV_GET, KERNEL_PTR, vbuf.as_mut_ptr() as u64, 8) == ERR
                && raw_syscall(SYS_ENV_GET, UNMAPPED_PTR, vbuf.as_mut_ptr() as u64, 8) == ERR
                && raw_syscall(SYS_ENV_GET, c"X".as_ptr() as u64, KERNEL_PTR, 8) == ERR
                && raw_syscall(SYS_ENV_GET, c"X".as_ptr() as u64, UNMAPPED_PTR, 8) == ERR
                && raw_syscall(SYS_ENV_GET, c"X".as_ptr() as u64, text, 8) == ERR
        },
        350,
    );
    check(
        unsafe {
            raw_syscall(SYS_ENV_DUMP, 0, KERNEL_PTR, 8) == ERR
                && raw_syscall(SYS_ENV_DUMP, 0, UNMAPPED_PTR, 8) == ERR
                && raw_syscall(SYS_ENV_DUMP, 0, text, 8) == ERR
                && raw_syscall(SYS_ENV_DUMP, 999, vbuf.as_mut_ptr() as u64, 8) == ERR
        },
        350,
    );
    // The refusals above changed nothing: the table holds the E00..E15
    // entries of this check only.
    check(env_dump(ENV_MAX as u64, &mut vbuf) == 0, 350);
    check(env_dump(ENV_MAX as u64 + 1, &mut vbuf) == -1, 350);

    // 351. dump enumerates "NAME=value" lines in slot order and ends with 0.
    let mut line = [0u8; ENV_NAME_MAX + ENV_VALUE_MAX + 1];
    // Free the first E slot; the next insert reuses it, so FDT_A is the
    // FIRST entry of the enumeration.
    check(env_set(c"E00", c"") == 0, 351);
    check(env_set(c"FDT_A", c"one") == 0, 351);
    let n = env_dump(0, &mut line);
    check(n == 9 && &line[..9] == b"FDT_A=one", 351);
    check(line[9] == 0, 351);
    let n = env_dump(1, &mut line);
    check(n == 5 && &line[..5] == b"E01=v", 351);
    check(line[5] == 0, 351);
    check(env_dump(ENV_MAX as u64, &mut line) == 0, 351); // terminator
    check(env_dump(0, &mut line[..5]) == -1, 351); // 9 bytes + NUL do not fit

    // 352. fork copies the table and the copy is independent (the child
    // reports the parent's value through a pipe); a spawned child (empty
    // table) cannot see the parent's entry.
    let Some((r, w)) = pipe() else { fail(352) };
    let kid = fork();
    check(kid >= 0, 352);
    if kid == 0 {
        let mut b = [0u8; 16];
        let n = env_get(c"FDT_A", &mut b);
        let _ = write(w, &(n as u64).to_le_bytes());
        exit(0);
    }
    let mut got = [0u8; 8];
    check(read(r, &mut got) == 8, 352);
    check(u64::from_le_bytes(got) == 3, 352); // "one" copied to the child
    check(wait(kid as u64, None) == kid, 352);
    check(close(r) == 0 && close(w) == 0, 352);
    let kid = spawn(c"/args.elf", &[c"args.elf", c"x"]);
    check(kid > 0 && wait(kid as u64, None) == kid, 352); // a clean exit
    check(env_get(c"FDT_A", &mut vbuf) == 3, 352); // parent unchanged
                                                   // Cleanup: FDT_A and E01..E15 (E00 was already removed by check 351).
    check(env_set(c"FDT_A", c"") == 0, 352);
    for i in 1..ENV_MAX as u8 {
        let mut nb = [0u8; 4];
        nb[0] = b'E';
        nb[1] = b'0' + i / 10;
        nb[2] = b'0' + i % 10;
        check(env_set(from_nul(&nb, 3), c"") == 0, 352);
    }
    check(env_dump(0, &mut vbuf) == 0, 352); // the table is empty again

    // 353. O_EXCL requires O_CREAT and creates only a missing name: a second
    // create with O_WRONLY/O_RDWR (even with O_TRUNC) is -1 and leaves the
    // file untouched; without O_CREAT (or with O_RDONLY) it is -1; FAT and
    // tmpfs create once, devfs/procfs/directories reject it.
    let fd = open_cstr(c"fdt.ex", O_WRONLY | O_CREAT | O_EXCL);
    check(
        fd >= 3 && write(fd as u64, b"keep") == 4 && close(fd as u64) == 0,
        353,
    );
    check(open_cstr(c"fdt.ex", O_WRONLY | O_CREAT | O_EXCL) == -1, 353);
    check(
        open_cstr(c"fdt.ex", O_WRONLY | O_CREAT | O_TRUNC | O_EXCL) == -1,
        353,
    );
    check(open_cstr(c"fdt.ex", O_RDWR | O_CREAT | O_EXCL) == -1, 353);
    let fd = open_cstr(c"fdt.ex", O_RDONLY);
    check(
        fd >= 3
            && read(fd as u64, &mut rbuf) == 4
            && &rbuf[..4] == b"keep"
            && close(fd as u64) == 0,
        353,
    );
    check(open_cstr(c"fdt.ex", O_WRONLY | O_EXCL) == -1, 353);
    check(open_cstr(c"fdt.ex", O_RDWR | O_EXCL) == -1, 353);
    check(open_cstr(c"fdt.ex", O_RDONLY | O_EXCL) == -1, 353);
    check(open_cstr(c"fdt.ex", O_RDONLY | O_CREAT | O_EXCL) == -1, 353);
    check(
        open_cstr(c"fdt.ex", O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC) == -1,
        353,
    );
    check(unlink(c"fdt.ex") == 0, 353);
    let fd = open_cstr(c"fdt.ex", O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC);
    check(
        fd >= 3 && write(fd as u64, b"rw") == 2 && close(fd as u64) == 0,
        353,
    );
    check(open_cstr(c"fdt.ex", O_WRONLY | O_CREAT | O_EXCL) == -1, 353);
    check(unlink(c"fdt.ex") == 0, 353);
    let fd = open_cstr(c"/tmp/fdt.ex", O_WRONLY | O_CREAT | O_EXCL);
    check(
        fd >= 3 && write(fd as u64, b"tmp") == 3 && close(fd as u64) == 0,
        353,
    );
    check(
        open_cstr(c"/tmp/fdt.ex", O_WRONLY | O_CREAT | O_EXCL) == -1,
        353,
    );
    check(
        open_cstr(c"/tmp/fdt.ex", O_RDWR | O_CREAT | O_EXCL) == -1,
        353,
    );
    check(unlink(c"/tmp/fdt.ex") == 0, 353);
    check(mkdir(c"/tmp/fdt.exd") == 0, 353);
    check(
        open_cstr(c"/tmp/fdt.exd", O_WRONLY | O_CREAT | O_EXCL) == -1,
        353,
    );
    check(rmdir(c"/tmp/fdt.exd") == 0, 353);
    check(open_cstr(c"efi", O_WRONLY | O_CREAT | O_EXCL) == -1, 353);
    check(
        open_cstr(c"/dev/null", O_WRONLY | O_CREAT | O_EXCL) == -1,
        353,
    );
    check(
        open_cstr(c"/proc/version", O_WRONLY | O_CREAT | O_EXCL) == -1,
        353,
    );
    check(
        open_cstr(c"/proc/version", O_RDWR | O_CREAT | O_EXCL) == -1,
        353,
    );

    // 354. fstatx reports the same 24-byte Statx for an open descriptor as
    // statx(path) on FAT (committed entry size/mtime; before close the entry
    // still has the old size) and tmpfs (live inode), the snapshot length for
    // procfs, size 0/mtime 0 for devfs and directory fds, live size/mtime 0
    // for an unlinked open FAT file, and -1 for non-file kinds and closed or
    // bad fds.
    let mut sx2 = Statx::default();
    let fd = open_cstr(c"fdt.fs", O_RDWR | O_CREAT | O_TRUNC);
    check(fd >= 3 && write(fd as u64, b"fstatx") == 6, 354);
    check(
        statx(c"fdt.fs", &mut sx) == 0
            && fstatx(fd as u64, &mut sx2) == 0
            && sx == sx2
            && sx.size == 0
            && sx.kind == KIND_FILE as u64,
        354,
    );
    check(close(fd as u64) == 0, 354);
    let fd = open_cstr(c"fdt.fs", O_RDONLY);
    check(
        fd >= 3
            && statx(c"fdt.fs", &mut sx) == 0
            && fstatx(fd as u64, &mut sx2) == 0
            && sx == sx2
            && sx.size == 6
            && sx.kind == KIND_FILE as u64
            && sx.mtime > 0,
        354,
    );
    check(close(fd as u64) == 0, 354);
    check(unlink(c"fdt.fs") == 0, 354);
    let fd = open_cstr(c"fdt.un", O_RDWR | O_CREAT | O_TRUNC);
    check(
        fd >= 3 && write(fd as u64, b"gone") == 4 && unlink(c"fdt.un") == 0,
        354,
    );
    check(
        fstatx(fd as u64, &mut sx2) == 0
            && sx2.size == 4
            && sx2.kind == KIND_FILE as u64
            && sx2.mtime == 0,
        354,
    );
    check(close(fd as u64) == 0, 354);
    let fd = open_cstr(c"/tmp/fdt.fs", O_RDWR | O_CREAT | O_TRUNC);
    check(fd >= 3 && write(fd as u64, b"tmpfs") == 5, 354);
    check(
        fstatx(fd as u64, &mut sx2) == 0
            && sx2.size == 5
            && sx2.kind == KIND_FILE as u64
            && statx(c"/tmp/fdt.fs", &mut sx) == 0
            && sx == sx2,
        354,
    );
    check(close(fd as u64) == 0, 354);
    check(unlink(c"/tmp/fdt.fs") == 0, 354);
    let fd = open_cstr(c"/proc/version", O_RDONLY);
    let mut pbuf = [0u8; 256];
    check(
        fd >= 3
            && fstatx(fd as u64, &mut sx2) == 0
            && sx2.kind == KIND_FILE as u64
            && sx2.mtime == 0
            && sx2.size > 0
            && sx2.size < pbuf.len() as u64,
        354,
    );
    let n = read(fd as u64, &mut pbuf);
    check(n > 0 && n as u64 == sx2.size, 354);
    check(close(fd as u64) == 0, 354);
    let fd = open_cstr(c"/dev/null", O_RDONLY);
    check(
        fd >= 3
            && fstatx(fd as u64, &mut sx2) == 0
            && sx2.size == 0
            && sx2.kind == KIND_FILE as u64
            && sx2.mtime == 0
            && close(fd as u64) == 0,
        354,
    );
    let fd = open_cstr(c"/", O_RDONLY);
    check(
        fd >= 3
            && fstatx(fd as u64, &mut sx2) == 0
            && sx2.size == 0
            && sx2.kind == KIND_DIR as u64
            && sx2.mtime == 0
            && close(fd as u64) == 0,
        354,
    );
    check(fstatx(STDIN_FILENO, &mut sx2) == -1, 354);
    let Some((pr, pw)) = pipe() else { fail(354) };
    check(
        fstatx(pr, &mut sx2) == -1
            && fstatx(pw, &mut sx2) == -1
            && close(pr) == 0
            && close(pw) == 0,
        354,
    );
    let closed = open_cstr(c"demo.txt", O_RDONLY);
    check(closed >= 3 && close(closed as u64) == 0, 354);
    check(
        fstatx(closed as u64, &mut sx2) == -1 && fstatx(99, &mut sx2) == -1,
        354,
    );

    // 355. fstatx validates the 24-byte output pointer before filesystem work
    // and rejects kernel/unmapped/read-only addresses and bad fds.
    let fd = open_cstr(c"demo.txt", O_RDONLY);
    check(fd >= 3, 355);
    check(
        unsafe {
            raw_syscall(SYS_FSTATX, fd as u64, KERNEL_PTR, 0) == ERR
                && raw_syscall(SYS_FSTATX, fd as u64, UNMAPPED_PTR, 0) == ERR
                && raw_syscall(SYS_FSTATX, fd as u64, text, 0) == ERR
                && raw_syscall(SYS_FSTATX, 99, &mut sx as *mut Statx as u64, 0) == ERR
                && raw_syscall(SYS_FSTATX, STDIN_FILENO, &mut sx as *mut Statx as u64, 0) == ERR
        },
        355,
    );
    check(close(fd as u64) == 0, 355);

    // 356. getppid: a direct kernel `run` child has ppid 0; a fork child sees
    // its parent's pid; once that parent exits the orphan's ppid becomes 0.
    check(getppid() == 0, 356);
    let parent_pid = getpid() as u64;
    let pkid = fork();
    check(pkid >= 0, 356);
    if pkid == 0 {
        exit(if getppid() == parent_pid as i64 { 0 } else { 1 });
    }
    let mut pst = 0u64;
    check(wait(pkid as u64, Some(&mut pst)) == pkid && pst == 0, 356);
    let (init_r, init_w) = match pipe() {
        Some(p) => p,
        None => fail(356),
    };
    let (done_r, done_w) = match pipe() {
        Some(p) => p,
        None => fail(356),
    };
    let mid = fork();
    check(mid >= 0, 356);
    if mid == 0 {
        let mid_pid = getpid() as i64;
        let grand = fork();
        if grand < 0 {
            exit(2);
        }
        if grand == 0 {
            let b = if getppid() == mid_pid { 1u8 } else { 0u8 };
            let _ = write(init_w, &[b]);
            let mut spins = 0u32;
            while getppid() != 0 && spins < 200_000 {
                yield_now();
                spins += 1;
            }
            let b2 = if getppid() == 0 { 1u8 } else { 0u8 };
            let _ = write(done_w, &[b2]);
            exit(if b2 == 1 { 0 } else { 1 });
        }
        let _ = close(done_r);
        let _ = close(done_w);
        let _ = close(init_w);
        let mut b = [0u8; 1];
        let n = read(init_r, &mut b);
        let ok = n == 1 && b[0] == 1;
        exit(if ok { 0 } else { 1 });
    }
    let _ = close(init_r);
    let _ = close(init_w);
    let _ = close(done_w);
    let mut mst = 0u64;
    check(wait(mid as u64, Some(&mut mst)) == mid && mst == 0, 356);
    let mut orphan = [0u8; 1];
    check(read(done_r, &mut orphan) == 1 && orphan[0] == 1, 356);
    let _ = close(done_r);

    // 357. truncate/ftruncate on FAT: shrink/grow, zero fill across a
    // cluster boundary, committed size visible via statx, and error paths.
    let mut tsx = Statx::default();
    let mut tb = [0u8; 512];
    let fd = open_cstr(c"fdt.tr", O_RDWR | O_CREAT | O_TRUNC);
    check(
        fd >= 3 && write(fd as u64, b"abcdefghij") == 10 && close(fd as u64) == 0,
        357,
    );
    check(truncate(c"fdt.tr", 4) == 0, 357);
    check(
        statx(c"fdt.tr", &mut tsx) == 0 && tsx.size == 4 && tsx.kind == KIND_FILE as u64,
        357,
    );
    let r = open_cstr(c"fdt.tr", O_RDONLY);
    check(
        r >= 3
            && read(r as u64, &mut tb[..4]) == 4
            && &tb[..4] == b"abcd"
            && read(r as u64, &mut tb[..1]) == 0
            && close(r as u64) == 0,
        357,
    );
    check(truncate(c"fdt.tr", 8) == 0, 357);
    let r = open_cstr(c"fdt.tr", O_RDONLY);
    check(
        r >= 3
            && read(r as u64, &mut tb[..8]) == 8
            && &tb[..8] == b"abcd\0\0\0\0"
            && close(r as u64) == 0,
        357,
    );
    check(
        truncate(c"fdt.tr", u32::MAX as u64 + 1) == -1
            && truncate(c"efi", 0) == -1
            && truncate(c"/", 0) == -1
            && truncate(c"/tmp", 0) == -1
            && truncate(c"/dev/null", 0) == -1
            && truncate(c"/proc/version", 0) == -1
            && truncate(c"no-such-file", 0) == -1,
        357,
    );
    check(
        unsafe {
            raw_syscall(SYS_TRUNCATE, KERNEL_PTR, 0, 0) == ERR
                && raw_syscall(SYS_TRUNCATE, UNMAPPED_PTR, 0, 0) == ERR
        },
        357,
    );
    let fd = open_cstr(c"fdt.tr", O_RDWR | O_TRUNC);
    check(
        fd >= 3 && write(fd as u64, b"0123456789") == 10 && ftruncate(fd as u64, 3) == 0,
        357,
    );
    check(
        statx(c"fdt.tr", &mut tsx) == 0 && tsx.size == 3 && tsx.kind == KIND_FILE as u64,
        357,
    );
    check(
        lseek(fd as u64, 0, SEEK_SET) == 0
            && read(fd as u64, &mut tb[..6]) == 3
            && &tb[..3] == b"012",
        357,
    );
    check(ftruncate(fd as u64, 5000) == 0, 357);
    check(statx(c"fdt.tr", &mut tsx) == 0 && tsx.size == 5000, 357);
    let mut off = 0usize;
    let mut grown_ok = lseek(fd as u64, 0, SEEK_SET) == 0;
    while grown_ok && off < 5000 {
        let want = core::cmp::min(tb.len(), 5000 - off);
        let n = read(fd as u64, &mut tb[..want]);
        if n != want as i64 {
            grown_ok = false;
            break;
        }
        if off == 0 {
            if &tb[..3] != b"012" || tb[3..want].iter().any(|&b| b != 0) {
                grown_ok = false;
            }
        } else if tb[..want].iter().any(|&b| b != 0) {
            grown_ok = false;
        }
        off += want;
    }
    check(grown_ok, 357);
    check(ftruncate(fd as u64, 4) == 0, 357);
    check(
        lseek(fd as u64, 0, SEEK_SET) == 0
            && read(fd as u64, &mut tb[..8]) == 4
            && &tb[..4] == b"012\0",
        357,
    );
    check(ftruncate(fd as u64, u32::MAX as u64 + 1) == -1, 357);
    check(close(fd as u64) == 0, 357);
    let rofd = open_cstr(c"fdt.tr", O_RDONLY);
    let devfd = open_cstr(c"/dev/null", O_WRONLY);
    let procfd = open_cstr(c"/proc/version", O_RDONLY);
    let dirfd = open_cstr(c"/", O_RDONLY);
    check(
        rofd >= 3
            && devfd >= 3
            && procfd >= 3
            && dirfd >= 3
            && ftruncate(rofd as u64, 0) == -1
            && ftruncate(devfd as u64, 0) == -1
            && ftruncate(procfd as u64, 0) == -1
            && ftruncate(dirfd as u64, 0) == -1
            && ftruncate(99, 0) == -1
            && ftruncate(STDIN_FILENO, 0) == -1,
        357,
    );
    check(
        close(rofd as u64) == 0
            && close(devfd as u64) == 0
            && close(procfd as u64) == 0
            && close(dirfd as u64) == 0,
        357,
    );
    check(unlink(c"fdt.tr") == 0, 357);

    // 358. truncate/ftruncate on tmpfs: shrink/grow, zero fill, the 256 KiB
    // page limit, and error paths.
    let fd = open_cstr(c"/tmp/fdt.tr", O_RDWR | O_CREAT | O_TRUNC);
    check(
        fd >= 3 && write(fd as u64, b"abcdef") == 6 && close(fd as u64) == 0,
        358,
    );
    check(truncate(c"/tmp/fdt.tr", 2) == 0, 358);
    check(statx(c"/tmp/fdt.tr", &mut tsx) == 0 && tsx.size == 2, 358);
    check(truncate(c"/tmp/fdt.tr", 5000) == 0, 358);
    check(
        statx(c"/tmp/fdt.tr", &mut tsx) == 0 && tsx.size == 5000,
        358,
    );
    let r = open_cstr(c"/tmp/fdt.tr", O_RDONLY);
    let mut zok = r >= 3;
    if zok {
        let n = read(r as u64, &mut tb[..512]);
        zok = n == 512 && &tb[..2] == b"ab" && tb[2..512].iter().all(|&b| b == 0);
        let mut left = 5000usize - 512;
        while zok && left > 0 {
            let want = core::cmp::min(tb.len(), left);
            let n = read(r as u64, &mut tb[..want]);
            if n != want as i64 || tb[..want].iter().any(|&b| b != 0) {
                zok = false;
                break;
            }
            left -= want;
        }
    }
    check(zok && close(r as u64) == 0, 358);
    check(
        truncate(c"/tmp/fdt.tr", 262_145) == -1
            && statx(c"/tmp/fdt.tr", &mut tsx) == 0
            && tsx.size == 5000,
        358,
    );
    check(
        truncate(c"/tmp/fdt.tr", 0) == 0 && statx(c"/tmp/fdt.tr", &mut tsx) == 0 && tsx.size == 0,
        358,
    );
    let fd = open_cstr(c"/tmp/fdt.tr", O_RDWR);
    check(fd >= 3 && ftruncate(fd as u64, 4097) == 0, 358);
    check(
        statx(c"/tmp/fdt.tr", &mut tsx) == 0 && tsx.size == 4097,
        358,
    );
    check(
        lseek(fd as u64, 0, SEEK_SET) == 0
            && read(fd as u64, &mut tb[..512]) == 512
            && tb.iter().all(|&b| b == 0),
        358,
    );
    check(ftruncate(fd as u64, 262_144) == 0, 358);
    check(
        statx(c"/tmp/fdt.tr", &mut tsx) == 0 && tsx.size == 262_144,
        358,
    );
    check(ftruncate(fd as u64, 262_145) == -1, 358);
    check(ftruncate(fd as u64, 1) == 0 && close(fd as u64) == 0, 358);
    let rofd = open_cstr(c"/tmp/fdt.tr", O_RDONLY);
    let devfd = open_cstr(c"/dev/null", O_WRONLY);
    let dirfd = open_cstr(c"/tmp", O_RDONLY);
    check(
        rofd >= 3
            && devfd >= 3
            && dirfd >= 3
            && ftruncate(rofd as u64, 0) == -1
            && ftruncate(devfd as u64, 0) == -1
            && ftruncate(dirfd as u64, 0) == -1,
        358,
    );
    check(
        close(rofd as u64) == 0 && close(devfd as u64) == 0 && close(dirfd as u64) == 0,
        358,
    );
    check(
        truncate(c"/tmp", 0) == -1
            && truncate(c"/dev/null", 0) == -1
            && truncate(c"/proc/version", 0) == -1
            && truncate(c"/tmp/no-such", 0) == -1
            && unlink(c"/tmp/fdt.tr") == 0,
        358,
    );

    // 359. fsync: a FAT write is committed and its size becomes visible
    // before close; other open descriptors are no-ops and bad/closed fds -1.
    let fd = open_cstr(c"fdt.fsy", O_RDWR | O_CREAT | O_TRUNC);
    check(fd >= 3 && write(fd as u64, b"sync") == 4, 359);
    check(statx(c"fdt.fsy", &mut tsx) == 0 && tsx.size == 0, 359);
    check(fsync(fd as u64) == 0, 359);
    check(statx(c"fdt.fsy", &mut tsx) == 0 && tsx.size == 4, 359);
    check(close(fd as u64) == 0 && unlink(c"fdt.fsy") == 0, 359);
    let fd = open_cstr(c"demo.txt", O_RDONLY);
    check(
        fd >= 3 && fsync(fd as u64) == 0 && close(fd as u64) == 0,
        359,
    );
    let fd = open_cstr(c"/tmp/fdt.fsy", O_RDWR | O_CREAT | O_TRUNC);
    check(
        fd >= 3
            && write(fd as u64, b"t") == 1
            && fsync(fd as u64) == 0
            && close(fd as u64) == 0
            && unlink(c"/tmp/fdt.fsy") == 0,
        359,
    );
    let fd = open_cstr(c"/proc/version", O_RDONLY);
    check(
        fd >= 3 && fsync(fd as u64) == 0 && close(fd as u64) == 0,
        359,
    );
    let fd = open_cstr(c"/dev/null", O_WRONLY);
    check(
        fd >= 3 && fsync(fd as u64) == 0 && close(fd as u64) == 0,
        359,
    );
    let fd = open_cstr(c"/", O_RDONLY);
    check(
        fd >= 3 && fsync(fd as u64) == 0 && close(fd as u64) == 0,
        359,
    );
    let fd = open_cstr(c"demo.txt", O_RDONLY);
    check(
        fd >= 3 && close(fd as u64) == 0 && fsync(fd as u64) == -1,
        359,
    );
    check(fsync(99) == -1, 359);

    // 360. fcntl F_GETFL/F_SETFL: access mode plus O_APPEND, append toggling
    // shared across dup, and strict rejection of other bits/commands/fds.
    let fd = open_cstr(c"fdt.fl", O_RDWR | O_CREAT | O_TRUNC);
    check(fd >= 3 && fcntl_getfl(fd as u64) == O_RDWR as i64, 360);
    check(
        write(fd as u64, b"abc") == 3
            && lseek(fd as u64, 0, SEEK_SET) == 0
            && fcntl_setfl(fd as u64, O_APPEND) == 0
            && fcntl_getfl(fd as u64) == (O_RDWR | O_APPEND) as i64,
        360,
    );
    check(
        write(fd as u64, b"d") == 1
            && fcntl_setfl(fd as u64, 0) == 0
            && fcntl_getfl(fd as u64) == O_RDWR as i64
            && lseek(fd as u64, 0, SEEK_SET) == 0
            && write(fd as u64, b"X") == 1,
        360,
    );
    check(
        fcntl_setfl(fd as u64, O_RDONLY) == -1
            && fcntl_setfl(fd as u64, O_WRONLY) == -1
            && fcntl_setfl(fd as u64, O_RDWR) == -1
            && fcntl_setfl(fd as u64, 64) == -1
            && fcntl_setfl(fd as u64, O_APPEND | 64) == -1
            && fcntl_getfl(fd as u64) == O_RDWR as i64,
        360,
    );
    check(fcntl_setfl(fd as u64, O_APPEND) == 0, 360);
    let d = dup(fd as u64);
    check(
        d >= 3
            && fcntl_getfl(d as u64) == (O_RDWR | O_APPEND) as i64
            && close(d as u64) == 0
            && fcntl_setfl(fd as u64, 0) == 0,
        360,
    );
    check(close(fd as u64) == 0, 360);
    let r = open_cstr(c"fdt.fl", O_RDONLY);
    check(
        r >= 3 && read(r as u64, &mut tb[..4]) == 4 && &tb[..4] == b"Xbcd",
        360,
    );
    check(close(r as u64) == 0, 360);
    let w = open_cstr(c"fdt.fl", O_WRONLY);
    check(w >= 3 && fcntl_getfl(w as u64) == O_WRONLY as i64, 360);
    check(close(w as u64) == 0, 360);
    let wa = open_cstr(c"fdt.fl", O_WRONLY | O_APPEND);
    check(
        wa >= 3 && fcntl_getfl(wa as u64) == (O_WRONLY | O_APPEND) as i64,
        360,
    );
    check(close(wa as u64) == 0, 360);
    check(
        fcntl_getfl(99) == -1 && fcntl_setfl(99, O_APPEND) == -1,
        360,
    );
    let f = open_cstr(c"fdt.fl", O_RDONLY);
    check(
        f >= 3 && unsafe { raw_syscall(SYS_FCNTL, f as u64, 99, 0) } == ERR && close(f as u64) == 0,
        360,
    );
    let (pr, pw) = match pipe() {
        Some(p) => p,
        None => fail(360),
    };
    check(
        fcntl_getfl(pr) == O_RDONLY as i64
            && fcntl_getfl(pw) == O_WRONLY as i64
            && close(pr) == 0
            && close(pw) == 0,
        360,
    );
    check(unlink(c"fdt.fl") == 0, 360);

    // 361. getsockname: UDP unbound/bound, TCP unbound/bound/listener/
    // connected/accepted, non-socket/bad fds and hostile pointers.
    let mut sa = SockAddr::default();
    let u = socket();
    check(
        u >= 3
            && getsockname(u as u64, &mut sa) == 0
            && sa.port == 0
            && sa.flags == 0
            && sa.ip == ip4(10, 0, 2, 15),
        361,
    );
    check(
        bind(u as u64, 45_751) == 0
            && getsockname(u as u64, &mut sa) == 0
            && sa.port == 45_751
            && sa.flags == 0
            && sa.ip == ip4(10, 0, 2, 15),
        361,
    );
    check(close(u as u64) == 0, 361);
    let s = socket_stream();
    check(
        s >= 3 && getsockname(s as u64, &mut sa) == 0 && sa.port == 0 && sa.flags == 0,
        361,
    );
    check(
        bind(s as u64, 45_752) == 0 && getsockname(s as u64, &mut sa) == 0 && sa.port == 45_752,
        361,
    );
    check(
        listen(s as u64, 1) == 0
            && getsockname(s as u64, &mut sa) == 0
            && sa.port == 45_752
            && sa.ip == ip4(10, 0, 2, 15),
        361,
    );
    let c = socket_stream();
    let to = SockAddr {
        ip: ip4(127, 0, 0, 1),
        port: 45_752,
        flags: 0,
    };
    check(
        c >= 3 && connect(c as u64, &to) == 0 && getsockname(c as u64, &mut sa) == 0,
        361,
    );
    let client_port = sa.port;
    check(
        client_port != 0 && client_port != 45_752 && sa.flags == 0,
        361,
    );
    let mut peer = SockAddr::default();
    let a = accept(s as u64, Some(&mut peer));
    check(
        a >= 3
            && getsockname(a as u64, &mut sa) == 0
            && sa.port == 45_752
            && sa.flags == 0
            && peer.port == client_port,
        361,
    );
    check(
        close(a as u64) == 0 && close(c as u64) == 0 && close(s as u64) == 0,
        361,
    );
    let f = open_cstr(c"demo.txt", O_RDONLY);
    let mut sa2 = SockAddr::default();
    check(
        f >= 3
            && getsockname(f as u64, &mut sa2) == -1
            && getsockname(99, &mut sa2) == -1
            && getsockname(STDIN_FILENO, &mut sa2) == -1
            && close(f as u64) == 0,
        361,
    );
    let s = socket();
    check(
        s >= 3
            && unsafe {
                raw_syscall(SYS_GETSOCKNAME, s as u64, KERNEL_PTR, 0) == ERR
                    && raw_syscall(SYS_GETSOCKNAME, s as u64, UNMAPPED_PTR, 0) == ERR
                    && raw_syscall(SYS_GETSOCKNAME, s as u64, text, 0) == ERR
            }
            && close(s as u64) == 0,
        361,
    );

    // 362. getrandom: length return, zero length, and hostile/read-only
    // destination pointers rejected before any byte is written.
    let mut rnd = [0u8; 32];
    check(getrandom(&mut rnd) == 32, 362);
    check(getrandom(&mut []) == 0, 362);
    check(
        unsafe {
            raw_syscall(SYS_GETRANDOM, KERNEL_PTR, 16, 0) == ERR
                && raw_syscall(SYS_GETRANDOM, UNMAPPED_PTR, 16, 0) == ERR
                && raw_syscall(SYS_GETRANDOM, text, 16, 0) == ERR
                && raw_syscall(SYS_GETRANDOM, rnd.as_mut_ptr() as u64, u64::MAX, 0) == ERR
        },
        362,
    );

    write(STDOUT_FILENO, b"fdtest: ok\n");
    exit(0)
}

/// `buf[..n]` as a NUL-terminated `&CStr` (the buffer has a zero tail).
fn from_nul(buf: &[u8; 4], n: usize) -> &core::ffi::CStr {
    core::ffi::CStr::from_bytes_until_nul(&buf[..n + 1]).unwrap()
}
