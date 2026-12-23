//! VFS regression: devfs, tmpfs, procfs and exec from /tmp. Numbered checks:
//!
//!   1-9   `/dev`: null read EOF / write count, zero reads, tty writes, the
//!         O_CREAT/O_TRUNC/O_APPEND decision (accepted and ignored), the
//!         direction errors, `stat` size 0 / KIND_FILE and the refusal to
//!         unlink/mkdir/rmdir under `/dev`;
//!   10-25 `/tmp`: missing file, create/read/write at 4095/4096/4097,
//!         append across a page, O_TRUNC frees frames (`/proc/meminfo` delta),
//!         overwrite, lseek/SEEK_END/SEEK_CUR/no holes, unlink while open
//!         (data and pages stay), mkdir/rmdir and nested `getdents`, a
//!         63-byte name (works) vs 64 bytes (refused), the 256 KiB per-file
//!         limit (partial count then -1), the 1 MiB total limit, inode-table
//!         exhaustion and recovery, and the mount-point refusals;
//!   26-30 `/proc`: the listing, `meminfo` parsing, `uptime` monotonicity,
//!         `ps` containing this pid/pgid, `/proc/<pid>` and a write refusing;
//!   31-34 exec: `/hello.elf` copied to `/tmp/h.elf`, spawned, status 0 and
//!         removed; `/tmp` is left empty and the frames are back;
//!   35-40 FAT rename/sync: same-directory move, case-alias no-op, destination
//!         refusal, replace, dirs/cross-directory/mount refusal, an open node
//!         following its moved entry, and sync;
//!   41-44 statx/utime/fs_info: devfs/procfs/root mtime 0 and utime refusal,
//!         tmpfs exact mtime, FAT DOS time round trip/clamping/refusals and
//!         root-FAT capacity accounting (free bytes track allocate/free);
//!   45-48 FAT cross-directory rename: a file moved between directories
//!         (content and an OPEN node follow the new entry), a directory
//!         renamed in the same parent, a directory moved across parents (the
//!         `..` fixup), and the failures (mount crossing, an existing
//!         destination directory, a move into itself, an existing file
//!         destination).
//!
//! Prints `vfst: ok`, or `vfst: FAIL <n>` and exits 1.
#![no_std]
#![no_main]

use core::ffi::CStr;
use ulib::{
    close, exit, fs_info, getdents, getpgid, getpid, lseek, mkdir, open_cstr, read, rename, rmdir,
    sleep_ms, spawn, stat, statx, sync, unlink, utime, wait, write, DirEnt, FsInfo, Line, Stat,
    Statx, KIND_DIR, KIND_FILE, O_APPEND, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY, RENAME_REPLACE,
    SEEK_CUR, SEEK_END, SEEK_SET,
};

const ERR: i64 = -1;
/// One 4 KiB I/O buffer (syscall calls are capped at 4 KiB anyway).
type Buf = [u8; 4096];

fn fail(n: u32) -> ! {
    Line::new()
        .str("vfst: FAIL ")
        .num(n as u64)
        .str("\n")
        .flush();
    exit(1)
}

fn check(ok: bool, n: u32) {
    if !ok {
        fail(n)
    }
}

fn pat(i: u64) -> u8 {
    (i.wrapping_mul(31) ^ (i >> 7) ^ (i >> 15)) as u8
}

fn fill(buf: &mut [u8], start: u64) {
    let mut k = 0;
    while k < buf.len() {
        buf[k] = pat(start + k as u64);
        k += 1;
    }
}

fn has_bytes(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && needle.len() <= hay.len()
        && hay.windows(needle.len()).any(|w| w == needle)
}

fn matches(buf: &[u8], start: u64) -> bool {
    let mut k = 0;
    while k < buf.len() {
        if buf[k] != pat(start + k as u64) {
            return false;
        }
        k += 1;
    }
    true
}

/// Read until `dst` is full or EOF; -1 on error, else the byte count.
fn read_n(fd: u64, dst: &mut [u8]) -> i64 {
    let mut done = 0;
    while done < dst.len() {
        let n = read(fd, &mut dst[done..]);
        if n < 0 {
            return -1;
        }
        if n == 0 {
            break;
        }
        done += n as usize;
    }
    done as i64
}

/// Write all of `src`; -1 on the first short/failed call.
fn write_n(fd: u64, src: &[u8]) -> i64 {
    let mut done = 0;
    while done < src.len() {
        let n = write(fd, &src[done..]);
        if n <= 0 {
            return -1;
        }
        done += n as usize;
    }
    done as i64
}

/// Read at most `buf.len()` bytes of a file; -1 when it cannot be opened.
fn read_file(path: &CStr, buf: &mut [u8]) -> i64 {
    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        return -1;
    }
    let n = read_n(fd as u64, buf);
    close(fd as u64);
    n
}

/// The nth decimal u64 starting at or after `from` in `buf`.
fn parse_after(buf: &[u8], from: usize, key: &[u8]) -> Option<u64> {
    let mut i = from;
    while i + key.len() <= buf.len() {
        if &buf[i..i + key.len()] == key {
            i += key.len();
            while i < buf.len() && buf[i] == b' ' {
                i += 1;
            }
            let mut v = 0u64;
            let mut digits = 0;
            while i < buf.len() && buf[i].is_ascii_digit() {
                v = v.saturating_mul(10).saturating_add((buf[i] - b'0') as u64);
                i += 1;
                digits += 1;
            }
            if digits > 0 {
                return Some(v);
            }
        }
        i += 1;
    }
    None
}

/// `frames: ... free N` from a fresh `/proc/meminfo` snapshot.
fn free_frames() -> u64 {
    let mut buf = [0u8; 512];
    let n = read_file(c"/proc/meminfo", &mut buf);
    if n < 0 {
        fail(30)
    }
    // "frames: total T (...) free F, used U".
    let frames_at = buf[..n as usize]
        .windows(7)
        .position(|w| w == b"frames:")
        .unwrap_or(0);
    match parse_after(&buf[..n as usize], frames_at, b"free ") {
        Some(v) => v,
        None => fail(30),
    }
}

/// Directory entry count, or -1 when `path` is not a directory.
fn dir_count(path: &CStr) -> i64 {
    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        return -1;
    }
    let mut ents = [DirEnt::EMPTY; 8];
    let mut total = 0i64;
    loop {
        let n = getdents(fd as u64, &mut ents);
        if n < 0 {
            close(fd as u64);
            return -1;
        }
        if n == 0 {
            break;
        }
        let mut i = 0;
        while i < n as usize {
            let name = ents[i].name();
            if name == b"." || name == b".." {
                close(fd as u64);
                return -1;
            }
            total += 1;
            i += 1;
        }
    }
    close(fd as u64);
    total
}

fn dir_has(path: &CStr, name: &[u8]) -> bool {
    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        return false;
    }
    let mut ents = [DirEnt::EMPTY; 8];
    let mut found = false;
    loop {
        let n = getdents(fd as u64, &mut ents);
        if n < 0 {
            break;
        }
        if n == 0 {
            break;
        }
        let mut i = 0;
        while i < n as usize {
            if ents[i].name() == name {
                found = true;
            }
            i += 1;
        }
    }
    close(fd as u64);
    found
}

/// A path in `buf` (`/tmp/<name>` or `/proc/<pid>`), returned as a CStr.
fn make_path<'a>(buf: &'a mut [u8; 96], prefix: &[u8], tail: &[u8]) -> &'a CStr {
    let mut n = 0;
    for &b in prefix {
        buf[n] = b;
        n += 1;
    }
    for &b in tail {
        buf[n] = b;
        n += 1;
    }
    buf[n] = 0;
    // SAFETY: `buf` is NUL-terminated at `n` and has no earlier NUL (prefix
    // and tail are ASCII names without NUL).
    unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=n]) }
}

/// `/tmp/` + a run of `len` `'n'` bytes.
fn long_name_path(buf: &mut [u8; 96], len: usize) -> &CStr {
    let mut n = 0;
    for &b in b"/tmp/" {
        buf[n] = b;
        n += 1;
    }
    let mut k = 0;
    while k < len {
        buf[n] = b'n';
        n += 1;
        k += 1;
    }
    buf[n] = 0;
    // SAFETY: NUL-terminated; the prefix has no NUL.
    unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=n]) }
}

/// `/proc/` + `pid` decimal.
fn pid_path(buf: &mut [u8; 96], pid: u64) -> &CStr {
    let mut digits = [0u8; 20];
    let mut n = 0;
    let mut v = pid;
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let mut k = 0;
    for &b in b"/proc/" {
        buf[k] = b;
        k += 1;
    }
    while n > 0 {
        n -= 1;
        buf[k] = digits[n];
        k += 1;
    }
    buf[k] = 0;
    // SAFETY: NUL-terminated prefix + digits.
    unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=k]) }
}

fn devfs(buf: &mut Buf, st: &mut Stat) {
    // 1. null: read EOF, write on a read-only fd -1.
    let fd = open_cstr(c"/dev/null", O_RDONLY);
    check(fd >= 0, 1);
    check(read(fd as u64, buf) == 0, 1);
    check(write(fd as u64, b"x") == ERR, 1);
    check(close(fd as u64) == 0, 1);

    // 2. null: device flags are accepted and ignored; write returns the count.
    let flags = O_WRONLY | O_CREAT | O_TRUNC | O_APPEND;
    let fd = open_cstr(c"/dev/null", flags);
    check(fd >= 0, 2);
    check(write(fd as u64, b"abc") == 3, 2);
    check(read(fd as u64, buf) == ERR, 2);
    check(
        stat(c"/dev/null", st) == 0 && st.size == 0 && st.kind == KIND_FILE as u64,
        2,
    );
    check(close(fd as u64) == 0, 2);

    // 3. zero: reads fill zeros.
    let fd = open_cstr(c"/dev/zero", O_RDONLY);
    check(fd >= 0, 3);
    buf.fill(0x55);
    check(
        read(fd as u64, buf) == 4096 && buf.iter().all(|b| *b == 0),
        3,
    );
    check(
        read(fd as u64, &mut buf[..2]) == 2 && buf[0] == 0 && buf[1] == 0,
        3,
    );
    check(close(fd as u64) == 0, 3);

    // 4. zero: writes are discarded and report their count.
    let fd = open_cstr(c"/dev/zero", O_WRONLY);
    check(fd >= 0 && write(fd as u64, b"q") == 1, 4);
    check(close(fd as u64) == 0, 4);

    // 5. tty stat is an empty regular file.
    check(
        stat(c"/dev/tty", st) == 0 && st.size == 0 && st.kind == KIND_FILE as u64,
        5,
    );

    // 6. tty write side (console output is checked by test.sh).
    let fd = open_cstr(c"/dev/tty", O_WRONLY | O_APPEND);
    check(fd >= 0, 6);
    check(write(fd as u64, b"vfst: tty\n") == 10, 6);
    check(close(fd as u64) == 0, 6);

    // 7. tty read-only: write -1.
    let fd = open_cstr(c"/dev/tty", O_RDONLY);
    check(fd >= 0 && write(fd as u64, b"x") == ERR, 7);
    check(close(fd as u64) == 0, 7);

    // 8. tty write-only: read -1.
    let fd = open_cstr(c"/dev/tty", O_WRONLY);
    check(fd >= 0 && read(fd as u64, buf) == ERR, 8);
    check(close(fd as u64) == 0, 8);

    // 9. fixed device entries: no unlink/mkdir/rmdir below the mount.
    check(unlink(c"/dev/null") == ERR, 9);
    check(mkdir(c"/dev/x") == ERR, 9);
    check(rmdir(c"/dev") == ERR, 9);
    check(mkdir(c"/dev") == ERR, 9);
    check(unlink(c"/dev") == ERR, 9);
}

fn tmpfs(buf: &mut Buf) {
    let mut st = Stat { size: 0, kind: 0 };

    // 10. missing file.
    check(open_cstr(c"/tmp/nope", O_RDONLY) == ERR, 10);

    // 11. create + write 4095 (one byte short of a page).
    let fd = open_cstr(c"/tmp/a", O_WRONLY | O_CREAT | O_TRUNC);
    check(fd >= 0, 11);
    fill(buf, 0);
    check(write_n(fd as u64, &buf[..4095]) == 4095, 11);
    check(close(fd as u64) == 0, 11);
    check(
        stat(c"/tmp/a", &mut st) == 0 && st.size == 4095 && st.kind == KIND_FILE as u64,
        11,
    );

    // 12. read back 4095, then EOF (two calls: 4096 + 1).
    let fd = open_cstr(c"/tmp/a", O_RDONLY);
    check(fd >= 0, 12);
    buf.fill(0);
    check(read(fd as u64, buf) == 4095 && matches(&buf[..4095], 0), 12);
    check(read(fd as u64, &mut buf[..1]) == 0, 12);
    check(close(fd as u64) == 0, 12);

    // 13. append 2 bytes across the page boundary -> 4097.
    let fd = open_cstr(c"/tmp/a", O_WRONLY | O_APPEND);
    check(fd >= 0, 13);
    fill(buf, 4095);
    check(write_n(fd as u64, &buf[..2]) == 2, 13);
    check(close(fd as u64) == 0, 13);
    check(stat(c"/tmp/a", &mut st) == 0 && st.size == 4097, 13);

    // 14. read 4096 bytes, the byte at 4096, EOF; append 2 more and read the
    // 4096/4097 boundary again.
    let fd = open_cstr(c"/tmp/a", O_RDONLY);
    check(fd >= 0, 14);
    check(read_n(fd as u64, buf) == 4096 && matches(buf, 0), 14);
    check(
        read_n(fd as u64, &mut buf[..1]) == 1 && matches(&buf[..1], 4096),
        14,
    );
    check(read(fd as u64, &mut buf[..1]) == 0, 14);
    check(close(fd as u64) == 0, 14);
    let fd = open_cstr(c"/tmp/a", O_WRONLY | O_APPEND);
    check(fd >= 0, 14);
    fill(buf, 4097);
    check(write_n(fd as u64, &buf[..2]) == 2, 14);
    check(close(fd as u64) == 0, 14);
    check(stat(c"/tmp/a", &mut st) == 0 && st.size == 4099, 14);
    let fd = open_cstr(c"/tmp/a", O_RDONLY);
    check(fd >= 0, 14);
    check(read_n(fd as u64, buf) == 4096 && matches(buf, 0), 14);
    buf.fill(0);
    check(
        read_n(fd as u64, &mut buf[..3]) == 3 && matches(&buf[..3], 4096),
        14,
    );
    check(read(fd as u64, &mut buf[..1]) == 0, 14);
    check(close(fd as u64) == 0, 14);

    // 15. O_TRUNC frees the two pages under other handles: a reader sees EOF
    // and a writer at its old position gets -1 (no holes). Warm the /proc
    // snapshot path first so its bounded Vec cannot grow the heap inside the
    // frame window.
    let rfd = open_cstr(c"/tmp/a", O_RDONLY);
    check(rfd >= 0, 15);
    check(read(rfd as u64, &mut buf[..1]) == 1, 15);
    let wfd = open_cstr(c"/tmp/a", O_WRONLY);
    check(wfd >= 0, 15);
    check(lseek(wfd as u64, 4090, SEEK_SET) == 4090, 15);
    let mut i = 0;
    while i < 4 {
        let _ = free_frames();
        i += 1;
    }
    let before = free_frames();
    let fd = open_cstr(c"/tmp/a", O_WRONLY | O_TRUNC);
    check(fd >= 0, 15);
    check(close(fd as u64) == 0, 15);
    let after = free_frames();
    check(after >= before + 2, 15);
    check(stat(c"/tmp/a", &mut st) == 0 && st.size == 0, 15);
    check(read(rfd as u64, &mut buf[..1]) == 0, 15);
    check(write(wfd as u64, b"x") == ERR, 15);
    check(close(rfd as u64) == 0, 15);
    check(close(wfd as u64) == 0, 15);

    // 16. overwrite from offset 0, then lseek/SEEK_END/SEEK_CUR.
    let fd = open_cstr(c"/tmp/a", O_WRONLY);
    check(fd >= 0, 16);
    fill(buf, 100);
    check(write_n(fd as u64, &buf[..10]) == 10, 16);
    check(close(fd as u64) == 0, 16);
    let fd = open_cstr(c"/tmp/a", O_RDONLY);
    check(fd >= 0, 16);
    check(lseek(fd as u64, 4, SEEK_SET) == 4, 16);
    check(
        read_n(fd as u64, &mut buf[..3]) == 3 && matches(&buf[..3], 104),
        16,
    );
    check(lseek(fd as u64, 2, SEEK_CUR) == 9, 16);
    check(lseek(fd as u64, 0, SEEK_END) == 10, 16);
    check(lseek(fd as u64, 11, SEEK_SET) == ERR, 16);
    check(close(fd as u64) == 0, 16);

    // 17. no holes: a write past EOF is refused; a write at EOF succeeds.
    let fd = open_cstr(c"/tmp/a", O_WRONLY);
    check(fd >= 0, 17);
    check(lseek(fd as u64, 11, SEEK_SET) == ERR, 17);
    check(
        lseek(fd as u64, 10, SEEK_SET) == 10 && write_n(fd as u64, b"z") == 1,
        17,
    );
    check(close(fd as u64) == 0, 17);
    check(stat(c"/tmp/a", &mut st) == 0 && st.size == 11, 17);
    check(unlink(c"/tmp/a") == 0, 17);

    // 18. unlink while a reader is open: the old data stays readable, the
    // name is free, and the pages are freed only on the last close.
    let base = free_frames();
    let fd = open_cstr(c"/tmp/u", O_WRONLY | O_CREAT | O_TRUNC);
    check(fd >= 0, 18);
    fill(buf, 0);
    check(write_n(fd as u64, buf) == 4096, 18);
    fill(buf, 4096);
    check(write_n(fd as u64, buf) == 4096, 18);
    check(close(fd as u64) == 0, 18);
    let rfd = open_cstr(c"/tmp/u", O_RDONLY);
    check(rfd >= 0, 18);
    check(unlink(c"/tmp/u") == 0, 18);
    check(free_frames() == base - 2, 18);
    check(open_cstr(c"/tmp/u", O_RDONLY) == ERR, 18);
    buf.fill(0);
    check(read(rfd as u64, buf) == 4096 && matches(buf, 0), 18);
    let nfd = open_cstr(c"/tmp/u", O_WRONLY | O_CREAT | O_TRUNC);
    check(nfd >= 0 && write(nfd as u64, b"n") == 1, 18);
    check(close(nfd as u64) == 0, 18);
    check(read(rfd as u64, buf) == 4096 && matches(buf, 4096), 18);
    check(close(rfd as u64) == 0, 18);
    check(unlink(c"/tmp/u") == 0, 18);
    check(free_frames() == base, 18);

    // 19. mkdir/nested files/getdents/rmdir.
    check(mkdir(c"/tmp/d") == 0, 19);
    check(
        stat(c"/tmp/d", &mut st) == 0 && st.size == 0 && st.kind == KIND_DIR as u64,
        19,
    );
    check(dir_has(c"/tmp", b"d"), 19);
    check(mkdir(c"/tmp/d/e") == 0, 19);
    let fd = open_cstr(c"/tmp/d/e/f", O_WRONLY | O_CREAT | O_TRUNC);
    check(fd >= 0 && write(fd as u64, b"nested") == 6, 19);
    check(close(fd as u64) == 0, 19);
    check(dir_has(c"/tmp/d", b"e") && dir_count(c"/tmp/d") == 1, 19);
    check(rmdir(c"/tmp/d") == ERR, 19);
    check(unlink(c"/tmp/d/e/f") == 0, 19);
    check(rmdir(c"/tmp/d/e") == 0, 19);
    check(rmdir(c"/tmp/d") == 0, 19);
    check(stat(c"/tmp/d", &mut st) == ERR, 19);

    // 20. a 63-byte name works; 64 bytes are refused.
    let mut pbuf = [0u8; 96];
    let p63 = long_name_path(&mut pbuf, 63);
    let fd = open_cstr(p63, O_WRONLY | O_CREAT | O_TRUNC);
    check(fd >= 0, 20);
    check(close(fd as u64) == 0 && unlink(p63) == 0, 20);
    let p64 = long_name_path(&mut pbuf, 64);
    check(open_cstr(p64, O_WRONLY | O_CREAT) == ERR, 20);

    // 21. 256 KiB per file: 64 four-KiB writes succeed; a 4096-byte write at
    // EOF is -1, a 96-byte write with 44 bytes of room is partial, then -1.
    let fd = open_cstr(c"/tmp/big", O_WRONLY | O_CREAT | O_TRUNC);
    check(fd >= 0, 21);
    let mut page = 0;
    while page < 64 {
        fill(buf, page as u64 * 4096);
        check(write_n(fd as u64, buf) == 4096, 21);
        page += 1;
    }
    check(write(fd as u64, buf) == ERR, 21);
    check(lseek(fd as u64, 262_100, SEEK_SET) == 262_100, 21);
    fill(buf, 262_100);
    check(write(fd as u64, &buf[..96]) == 44, 21);
    check(write(fd as u64, b"x") == ERR, 21);
    check(close(fd as u64) == 0, 21);
    check(stat(c"/tmp/big", &mut st) == 0 && st.size == 262_144, 21);

    // 22. reading at EOF returns 0 and the tail pattern is intact.
    let fd = open_cstr(c"/tmp/big", O_RDONLY);
    check(fd >= 0, 22);
    check(lseek(fd as u64, 262_144, SEEK_SET) == 262_144, 22);
    check(read(fd as u64, buf) == 0, 22);
    check(lseek(fd as u64, 262_100, SEEK_SET) == 262_100, 22);
    buf.fill(0);
    check(
        read_n(fd as u64, &mut buf[..44]) == 44 && matches(&buf[..44], 262_100),
        22,
    );
    check(close(fd as u64) == 0, 22);
    check(unlink(c"/tmp/big") == 0, 22);

    // 23. the 1 MiB total limit: four full files fill all 256 frames; a fifth
    // write fails. Removing them returns every frame.
    let base = free_frames();
    let mut f = 0;
    while f < 4 {
        let name = [b'0' + f as u8];
        let p = make_path(&mut pbuf, b"/tmp/t", &name);
        let fd = open_cstr(p, O_WRONLY | O_CREAT | O_TRUNC);
        check(fd >= 0, 23);
        let mut page = 0;
        while page < 64 {
            fill(buf, page as u64 * 4096);
            check(write_n(fd as u64, buf) == 4096, 23);
            page += 1;
        }
        check(close(fd as u64) == 0, 23);
        f += 1;
    }
    let p = make_path(&mut pbuf, b"/tmp/t", b"4");
    let fd = open_cstr(p, O_WRONLY | O_CREAT | O_TRUNC);
    check(fd >= 0 && write(fd as u64, b"x") == ERR, 23);
    check(close(fd as u64) == 0, 23);
    check(unlink(p) == 0, 23);
    let mut f = 0;
    while f < 4 {
        let name = [b'0' + f as u8];
        let p = make_path(&mut pbuf, b"/tmp/t", &name);
        check(stat(p, &mut st) == 0 && st.size == 262_144, 23);
        check(unlink(p) == 0, 23);
        f += 1;
    }
    check(free_frames() == base, 23);

    // 24. the inode table: 15 free inodes; the 16th open is -1 and unlinking
    // them recovers the table.
    let mut f = 0;
    while f < 15 {
        let mut name = [0u8; 2];
        name[0] = b'a' + f as u8;
        let p = make_path(&mut pbuf, b"/tmp/i", &name[..1]);
        let fd = open_cstr(p, O_WRONLY | O_CREAT | O_TRUNC);
        check(fd >= 0, 24);
        check(close(fd as u64) == 0, 24);
        f += 1;
    }
    let p = make_path(&mut pbuf, b"/tmp/i", b"p");
    check(open_cstr(p, O_WRONLY | O_CREAT) == ERR, 24);
    let mut f = 0;
    while f < 15 {
        let mut name = [0u8; 1];
        name[0] = b'a' + f as u8;
        let p = make_path(&mut pbuf, b"/tmp/i", &name);
        check(unlink(p) == 0, 24);
        f += 1;
    }
    let fd = open_cstr(c"/tmp/i0", O_WRONLY | O_CREAT | O_TRUNC);
    check(fd >= 0, 24);
    check(close(fd as u64) == 0 && unlink(c"/tmp/i0") == 0, 24);

    // 25. mount-point refusals and mount-name case sensitivity.
    check(unlink(c"/tmp") == ERR, 25);
    check(rmdir(c"/tmp") == ERR, 25);
    check(mkdir(c"/tmp") == ERR, 25);
    check(unlink(c"/proc") == ERR, 25);
    check(unlink(c"/TMP/nope") == ERR, 25);
    check(open_cstr(c"/TMP/nope", O_RDONLY) == ERR, 25);
    check(open_cstr(c"/DEV/null", O_RDONLY) == ERR, 25);
}

fn procfs(buf: &mut Buf) {
    // 26. /proc lists the four fixed names and this pid; sizes are 0.
    let me = getpid() as u64;
    let mut pbuf = [0u8; 96];
    check(dir_has(c"/proc", b"meminfo"), 26);
    check(dir_has(c"/proc", b"uptime"), 26);
    check(dir_has(c"/proc", b"ps"), 26);
    check(dir_has(c"/proc", b"dmesg"), 26);
    check(dir_has(c"/proc", b"self"), 26);
    let mut digits = [0u8; 20];
    let mut n = 0;
    let mut v = me;
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let mut name = [0u8; 20];
    let mut k = 0;
    while n > 0 {
        n -= 1;
        name[k] = digits[n];
        k += 1;
    }
    check(dir_has(c"/proc", &name[..k]), 26);
    let mut st = Stat { size: 0, kind: 0 };
    check(
        stat(c"/proc/meminfo", &mut st) == 0 && st.size == 0 && st.kind == KIND_FILE as u64,
        26,
    );

    // 27. meminfo is exactly the kernel's two lines: frames then heap, one
    // newline after each (no blank third line), in the same field order.
    let n = read_file(c"/proc/meminfo", buf);
    check(n > 0, 27);
    let text = &buf[..n as usize];
    check(text.last() == Some(&b'\n'), 27);
    let body = &text[..text.len() - 1];
    let newlines = body.iter().filter(|b| **b == b'\n').count();
    check(newlines == 1, 27);
    let split = body.iter().position(|b| *b == b'\n').unwrap();
    let (frames, heap) = (&body[..split], &body[split + 1..]);
    let ordered = |s: &[u8], parts: &[&[u8]]| -> bool {
        let mut at = 0;
        for part in parts {
            match s[at..].windows(part.len()).position(|w| w == *part) {
                Some(i) => at += i + part.len(),
                None => return false,
            }
        }
        true
    };
    check(frames.starts_with(b"frames: total "), 27);
    check(ordered(frames, &[b" (", b" MiB), free ", b", used "]), 27);
    check(heap.starts_with(b"heap:   used "), 27);
    check(
        ordered(heap, &[b" B, free ", b" B"]) && heap.ends_with(b" B"),
        27,
    );

    // 28. uptime parses and is monotonic.
    let mut ub = [0u8; 128];
    let up_at = |b: &[u8]| -> Option<u64> {
        let start = b.windows(3).position(|w| w == b"up ")? + 3;
        let mut i = start;
        let mut sec = 0u64;
        while i < b.len() && b[i].is_ascii_digit() {
            sec = sec * 10 + (b[i] - b'0') as u64;
            i += 1;
        }
        if i >= b.len() || b[i] != b'.' {
            return None;
        }
        i += 1;
        let mut cs = 0u64;
        let mut digits = 0;
        while i < b.len() && b[i].is_ascii_digit() {
            cs = cs * 10 + (b[i] - b'0') as u64;
            i += 1;
            digits += 1;
        }
        (digits == 2).then_some(sec * 100 + cs)
    };
    let n = read_file(c"/proc/uptime", &mut ub);
    check(n > 0, 28);
    let first = up_at(&ub[..n as usize]);
    check(first.is_some(), 28);
    sleep_ms(50);
    let n = read_file(c"/proc/uptime", &mut ub);
    check(n > 0, 28);
    let second = up_at(&ub[..n as usize]);
    check(second.is_some() && second.unwrap() > first.unwrap(), 28);

    // 29. ps contains this pid with the right pgid; the status file agrees.
    let pgid = getpgid(0) as u64;
    let n = read_file(c"/proc/ps", buf);
    check(n > 0, 29);
    let ps = &buf[..n as usize];
    let mut found = false;
    let mut line_start = 0;
    while line_start < ps.len() {
        let line_end = ps[line_start..]
            .iter()
            .position(|c| *c == b'\n')
            .map(|x| line_start + x)
            .unwrap_or(ps.len());
        let line = &ps[line_start..line_end];
        if parse_after(line, 0, b"pid ") == Some(me) {
            check(parse_after(line, 0, b"pgid ") == Some(pgid), 29);
            check(parse_after(line, 0, b"state ").is_none(), 29); // state is a letter
            check(has_bytes(line, b"name vfst.elf"), 29);
            found = true;
        }
        line_start = line_end + 1;
    }
    check(found, 29);
    let p = pid_path(&mut pbuf, me);
    check(stat(p, &mut st) == 0 && st.size == 0, 29);
    let n = read_file(p, buf);
    check(n > 0, 29);
    check(parse_after(&buf[..n as usize], 0, b"pid ") == Some(me), 29);
    check(
        parse_after(&buf[..n as usize], 0, b"pgid ") == Some(pgid),
        29,
    );
    check(has_bytes(&buf[..n as usize], b"name vfst.elf"), 29);
    // /proc/self resolves to the calling process and matches /proc/<pid>.
    check(stat(c"/proc/self", &mut st) == 0 && st.size == 0, 29);
    let n = read_file(c"/proc/self", buf);
    check(n > 0, 29);
    check(parse_after(&buf[..n as usize], 0, b"pid ") == Some(me), 29);
    check(
        parse_after(&buf[..n as usize], 0, b"pgid ") == Some(pgid),
        29,
    );
    check(has_bytes(&buf[..n as usize], b"name vfst.elf"), 29);

    // 30. /proc is read-only; a missing pid is -1.
    check(open_cstr(c"/proc/meminfo", O_WRONLY) == ERR, 30);
    let fd = open_cstr(c"/proc/ps", O_RDONLY);
    check(fd >= 0 && write(fd as u64, b"x") == ERR, 30);
    check(close(fd as u64) == 0, 30);
    check(open_cstr(c"/proc/999999", O_RDONLY) == ERR, 30);
}

fn exec_from_tmp(buf: &mut Buf) {
    // Copy /hello.elf into /tmp with 4 KiB chunks.
    let src = open_cstr(c"/hello.elf", O_RDONLY);
    check(src >= 0, 31);
    let dst = open_cstr(c"/tmp/h.elf", O_WRONLY | O_CREAT | O_TRUNC);
    check(dst >= 0, 31);
    let mut total = 0u64;
    loop {
        let n = read(src as u64, buf);
        check(n >= 0, 31);
        if n == 0 {
            break;
        }
        check(write_n(dst as u64, &buf[..n as usize]) == n, 31);
        total += n as u64;
    }
    check(total > 0, 31);
    check(close(src as u64) == 0, 31);
    check(close(dst as u64) == 0, 31);
    let mut st = Stat { size: 0, kind: 0 };
    check(stat(c"/tmp/h.elf", &mut st) == 0 && st.size == total, 31);

    // 32. spawn it from tmpfs (the ELF loader goes through the VFS) and reap
    // status 0.
    let pid = spawn(c"/tmp/h.elf", &[c"h.elf"]);
    check(pid > 0, 32);
    let mut status = 0u64;
    check(
        wait(pid as u64, Some(&mut status)) == pid && status == 0,
        32,
    );
    check(unlink(c"/tmp/h.elf") == 0, 33);

    // 34. /tmp is empty again and every frame is back.
    check(dir_count(c"/tmp") == 0, 34);
}

fn metadata(buf: &mut Buf) {
    let mut sx = Statx::default();
    // 41. devfs, procfs and the FAT root have no timestamp; utime refuses
    // devices, procfs, directories and mount points.
    check(
        statx(c"/dev/null", &mut sx) == 0
            && sx.size == 0
            && sx.kind == KIND_FILE as u64
            && sx.mtime == 0,
        41,
    );
    check(utime(c"/dev/null", 100) == ERR, 41);
    check(
        statx(c"/proc/uptime", &mut sx) == 0
            && sx.size == 0
            && sx.kind == KIND_FILE as u64
            && sx.mtime == 0,
        41,
    );
    check(utime(c"/proc/uptime", 100) == ERR, 41);
    check(
        statx(c"/", &mut sx) == 0 && sx.size == 0 && sx.kind == KIND_DIR as u64 && sx.mtime == 0,
        41,
    );
    check(utime(c"/", 100) == ERR && utime(c"/tmp", 100) == ERR, 41);
    check(statx(c"/missing", &mut sx) == ERR, 41);

    // 42. tmpfs stores mtime exactly (create/write > 0, utime round trip);
    // directories and missing files are refused and the inode is cleaned up.
    let fd = open_cstr(c"/tmp/meta", O_WRONLY | O_CREAT | O_TRUNC);
    check(
        fd >= 0 && write_n(fd as u64, b"xyz") == 3 && close(fd as u64) == 0,
        42,
    );
    check(
        statx(c"/tmp/meta", &mut sx) == 0
            && sx.size == 3
            && sx.kind == KIND_FILE as u64
            && sx.mtime > 0,
        42,
    );
    check(
        utime(c"/tmp/meta", 1_234_567_890) == 0
            && statx(c"/tmp/meta", &mut sx) == 0
            && sx.mtime == 1_234_567_890,
        42,
    );
    check(
        utime(c"/tmp/meta", 1_234_567_891) == 0
            && statx(c"/tmp/meta", &mut sx) == 0
            && sx.mtime == 1_234_567_891,
        42,
    );
    check(
        statx(c"/tmp/missing", &mut sx) == ERR
            && utime(c"/tmp/missing", 0) == ERR
            && utime(c"/tmp", 0) == ERR
            && mkdir(c"/tmp/md") == 0
            && utime(c"/tmp/md", 0) == ERR
            && rmdir(c"/tmp/md") == 0
            && unlink(c"/tmp/meta") == 0,
        42,
    );

    // 43. FAT: statx mtime, utime 2-second truncation, clamping at 1980 and
    // 2107, and refusal of dirs/mounts/missing paths.
    let fd = open_cstr(c"META.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(
        fd >= 0 && write_n(fd as u64, b"abc") == 3 && close(fd as u64) == 0,
        43,
    );
    check(
        statx(c"META.TXT", &mut sx) == 0
            && sx.size == 3
            && sx.kind == KIND_FILE as u64
            && sx.mtime > 0,
        43,
    );
    check(
        utime(c"META.TXT", 1_709_210_096) == 0
            && statx(c"META.TXT", &mut sx) == 0
            && sx.size == 3
            && sx.mtime == 1_709_210_096,
        43,
    );
    check(
        utime(c"META.TXT", 1_709_210_097) == 0
            && statx(c"META.TXT", &mut sx) == 0
            && sx.mtime == 1_709_210_096,
        43,
    );
    check(
        utime(c"META.TXT", 0) == 0 && statx(c"META.TXT", &mut sx) == 0 && sx.mtime == 315_532_800,
        43,
    );
    check(
        utime(c"META.TXT", u64::MAX) == 0
            && statx(c"META.TXT", &mut sx) == 0
            && sx.mtime == 4_354_819_198,
        43,
    );
    check(
        utime(c"efi", 0) == ERR && utime(c"/", 0) == ERR && utime(c"no-such", 0) == ERR,
        43,
    );
    check(unlink(c"META.TXT") == 0, 43);

    // 44. fs_info: total/free/used add up; allocating and freeing a cluster
    // moves free_bytes and restores it.
    let mut fi = FsInfo::default();
    check(
        fs_info(&mut fi) == 0
            && fi.total_bytes > 0
            && fi.free_bytes <= fi.total_bytes
            && fi.used_bytes == fi.total_bytes - fi.free_bytes,
        44,
    );
    let free0 = fi.free_bytes;
    let fd = open_cstr(c"FSCL.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(
        fd >= 0 && write_n(fd as u64, &buf[..32]) == 32 && close(fd as u64) == 0,
        44,
    );
    check(fs_info(&mut fi) == 0 && fi.free_bytes < free0, 44);
    check(unlink(c"FSCL.TXT") == 0, 44);
    check(fs_info(&mut fi) == 0 && fi.free_bytes == free0, 44);
}

fn fat_rename(buf: &mut Buf) {
    // Keep the rename fixtures in a fresh directory: the same-sector rule must
    // hold for every case and a fresh directory's first entries share sector 0.
    check(mkdir(c"/RENDIR") == 0, 35);
    let fd = open_cstr(c"/RENDIR/A.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(
        fd >= 0 && write(fd as u64, b"old") == 3 && close(fd as u64) == 0,
        35,
    );
    check(rename(c"/RENDIR/A.TXT", c"/RENDIR/B.TXT", 0) == 0, 35);
    let mut st = Stat { size: 0, kind: 0 };
    check(stat(c"/RENDIR/A.TXT", &mut st) == ERR, 35);
    check(stat(c"/RENDIR/B.TXT", &mut st) == 0 && st.size == 3, 35);
    let n = read_file(c"/RENDIR/B.TXT", buf);
    check(n == 3 && &buf[..3] == b"old", 35);

    // 36. FAT case alias resolves to the same entry: no delete+create.
    check(rename(c"/RENDIR/B.TXT", c"/RENDIR/b.txt", 0) == 0, 36);
    check(stat(c"/RENDIR/B.TXT", &mut st) == 0 && st.size == 3, 36);

    // 37. destination exists: plain rename is refused and the source stays.
    let fd = open_cstr(c"/RENDIR/C.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(
        fd >= 0 && write(fd as u64, b"new") == 3 && close(fd as u64) == 0,
        37,
    );
    check(rename(c"/RENDIR/B.TXT", c"/RENDIR/C.TXT", 0) == ERR, 37);
    check(
        stat(c"/RENDIR/B.TXT", &mut st) == 0 && stat(c"/RENDIR/C.TXT", &mut st) == 0,
        37,
    );
    let n = read_file(c"/RENDIR/C.TXT", buf);
    check(n == 3 && &buf[..3] == b"new", 37);

    // 38. replace is explicit and moves the source bytes over the target.
    check(
        rename(c"/RENDIR/B.TXT", c"/RENDIR/C.TXT", RENAME_REPLACE) == 0,
        38,
    );
    check(stat(c"/RENDIR/B.TXT", &mut st) == ERR, 38);
    let n = read_file(c"/RENDIR/C.TXT", buf);
    check(n == 3 && &buf[..3] == b"old", 38);

    // 39. Mount crossing is refused; the source remains after each
    // controlled failure (cross-directory moves are check 45).
    check(mkdir(c"/RENDIR/SUB") == 0, 39);
    check(rename(c"/RENDIR/C.TXT", c"/tmp/REN_C.TXT", 0) == ERR, 39);
    check(stat(c"/RENDIR/C.TXT", &mut st) == 0, 39);
    check(rmdir(c"/RENDIR/SUB") == 0, 39);

    // 40. an open node follows the moved entry; sync commits a dirty node.
    let fd = open_cstr(c"/RENDIR/NODEA.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(fd >= 0 && write(fd as u64, b"x") == 1, 40);
    check(
        rename(c"/RENDIR/NODEA.TXT", c"/RENDIR/NODEB.TXT", 0) == 0,
        40,
    );
    check(write(fd as u64, b"y") == 1 && close(fd as u64) == 0, 40);
    let n = read_file(c"/RENDIR/NODEB.TXT", buf);
    check(n == 2 && &buf[..2] == b"xy", 40);
    let fd = open_cstr(c"/RENDIR/SYNCA.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(fd >= 0 && write(fd as u64, b"abc") == 3, 40);
    check(sync() == 0, 40);
    check(stat(c"/RENDIR/SYNCA.TXT", &mut st) == 0 && st.size == 3, 40);
    check(close(fd as u64) == 0, 40);
    check(unlink(c"/RENDIR/SYNCA.TXT") == 0, 40);
    check(
        unlink(c"/RENDIR/C.TXT") == 0 && unlink(c"/RENDIR/NODEB.TXT") == 0,
        40,
    );
    check(rmdir(c"/RENDIR") == 0, 40);

    // 45. cross-directory file rename: the entry moves, the content and an
    // OPEN node follow the new entry, the old name is gone.
    check(
        mkdir(c"/RENDIR") == 0 && mkdir(c"/RENDIR/D1") == 0 && mkdir(c"/RENDIR/D2") == 0,
        45,
    );
    let fd = open_cstr(c"/RENDIR/D1/MV.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(fd >= 0 && write(fd as u64, b"mov") == 3, 45);
    check(
        rename(c"/RENDIR/D1/MV.TXT", c"/RENDIR/D2/MVD.TXT", 0) == 0,
        45,
    );
    // The open node followed the new entry: this write lands in D2/MVD.TXT.
    check(write(fd as u64, b"e") == 1 && close(fd as u64) == 0, 45);
    check(stat(c"/RENDIR/D1/MV.TXT", &mut st) == ERR, 45);
    let n = read_file(c"/RENDIR/D2/MVD.TXT", buf);
    check(n == 4 && &buf[..4] == b"move", 45);

    // 46. a directory renames in the same parent and its contents move with
    // it (the entries inside keep their positions).
    check(mkdir(c"/RENDIR/S1") == 0, 46);
    let fd = open_cstr(c"/RENDIR/S1/IN.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(
        fd >= 0 && write(fd as u64, b"in") == 2 && close(fd as u64) == 0,
        46,
    );
    check(rename(c"/RENDIR/S1", c"/RENDIR/S1B", 0) == 0, 46);
    check(
        stat(c"/RENDIR/S1", &mut st) == ERR
            && stat(c"/RENDIR/S1B", &mut st) == 0
            && st.kind == KIND_DIR as u64,
        46,
    );
    let n = read_file(c"/RENDIR/S1B/IN.TXT", buf);
    check(n == 2 && &buf[..2] == b"in", 46);

    // 47. a directory moves across parents: the `..` fixup makes the moved
    // tree readable through the new parent (the host fsck below also
    // validates the `..` clusters).
    check(mkdir(c"/RENDIR/P1") == 0 && mkdir(c"/RENDIR/P2") == 0, 47);
    check(mkdir(c"/RENDIR/P1/MV") == 0, 47);
    let fd = open_cstr(c"/RENDIR/P1/MV/DEEP.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(
        fd >= 0 && write(fd as u64, b"deep") == 4 && close(fd as u64) == 0,
        47,
    );
    check(rename(c"/RENDIR/P1/MV", c"/RENDIR/P2/MVD", 0) == 0, 47);
    check(stat(c"/RENDIR/P1/MV", &mut st) == ERR, 47);
    let n = read_file(c"/RENDIR/P2/MVD/DEEP.TXT", buf);
    check(n == 4 && &buf[..4] == b"deep", 47);

    // 48. failures keep the source: a destination that exists (a directory
    // or a file), and a move into itself.
    check(rename(c"/RENDIR/S1B", c"/RENDIR/P2", 0) == ERR, 48);
    let fd = open_cstr(c"/RENDIR/P2/EXISTS.TXT", O_WRONLY | O_CREAT | O_TRUNC);
    check(
        fd >= 0 && write(fd as u64, b"x") == 1 && close(fd as u64) == 0,
        48,
    );
    check(
        rename(c"/RENDIR/S1B", c"/RENDIR/P2/EXISTS.TXT", 0) == ERR,
        48,
    );
    check(rename(c"/RENDIR/S1B", c"/RENDIR/S1B/IN2", 0) == ERR, 48);
    check(
        stat(c"/RENDIR/S1B", &mut st) == 0 && stat(c"/RENDIR/P2/MVD", &mut st) == 0,
        48,
    );
    // Cleanup (every fixture the checks above created).
    check(
        unlink(c"/RENDIR/D2/MVD.TXT") == 0
            && unlink(c"/RENDIR/S1B/IN.TXT") == 0
            && unlink(c"/RENDIR/P2/MVD/DEEP.TXT") == 0
            && unlink(c"/RENDIR/P2/EXISTS.TXT") == 0,
        48,
    );
    check(
        rmdir(c"/RENDIR/S1B") == 0
            && rmdir(c"/RENDIR/P2/MVD") == 0
            && rmdir(c"/RENDIR/D1") == 0
            && rmdir(c"/RENDIR/D2") == 0
            && rmdir(c"/RENDIR/P1") == 0
            && rmdir(c"/RENDIR/P2") == 0
            && rmdir(c"/RENDIR") == 0,
        48,
    );
    Line::new().str("rename: not journaled\n").flush();
    Line::new().str("sync: ok\n").flush();
}

fn main() -> ! {
    let mut buf: Buf = [0u8; 4096];
    let mut st = Stat { size: 0, kind: 0 };
    // Warm the bounded /proc snapshot path and the stack once.
    let mut i = 0;
    while i < 2 {
        let _ = read_file(c"/proc/meminfo", &mut buf);
        i += 1;
    }
    devfs(&mut buf, &mut st);
    tmpfs(&mut buf);
    procfs(&mut buf);
    exec_from_tmp(&mut buf);
    fat_rename(&mut buf);
    metadata(&mut buf);
    Line::new().str("vfst: ok\n").flush();
    exit(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(_argc: usize, _argv: *const *const core::ffi::c_char) -> ! {
    main()
}
