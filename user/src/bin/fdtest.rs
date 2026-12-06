//! Ring-3 fd table regression: FAT snapshot read/seek/close semantics and the
//! error paths (bad flags, missing files, std fds that are not readable,
//! writable or seekable), plus directory fds (`getdents`) and `stat`,
//! including their user-pointer hardening (kernel and unmapped buffers), and
//! the write path: writable descriptors (create/truncate/append/overwrite,
//! write-only, seek within the buffer, unlink while open), `unlink`, `mkdir`
//! and `rmdir` with their error cases and bad pointers, long file names
//! (create/lookup/list/remove, aliases, invalid names), and `dup`, `dup2` and
//! `pipe` (bad fds and pointers, round trip, partial writes, EOF after the
//! last writer closed, a write with no reader, `dup2` closing its target).
//! Leaves no file behind.
//! Prints `fdtest: ok`, or `fdtest: FAIL <n>` naming the first failed check,
//! then exits.
#![no_std]
#![no_main]

use ulib::{
    close, dup, dup2, exit, getdents, lseek, mkdir, open_cstr, pipe, raw_syscall, read, rmdir, stat,
    unlink, write, DirEnt, Stat, KIND_DIR, KIND_FILE, O_APPEND, O_CREAT, O_RDONLY, O_TRUNC,
    O_WRONLY, SEEK_CUR, SEEK_END, SEEK_SET, STDIN_FILENO, STDOUT_FILENO, SYS_GETDENTS, SYS_MKDIR,
    SYS_OPEN, SYS_PIPE, SYS_READ, SYS_RMDIR, SYS_STAT, SYS_UNLINK, SYS_WRITE, SYS_CHDIR, SYS_EXEC,
    SYS_GETCWD, chdir,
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
    check(unsafe { raw_syscall(SYS_GETDENTS, root, KERNEL_PTR, ent) } == ERR, 19);
    check(unsafe { raw_syscall(SYS_GETDENTS, root, UNMAPPED_PTR, ent) } == ERR, 20);
    // A length below one record is an error, not "end of directory".
    check(unsafe { raw_syscall(SYS_GETDENTS, root, ents.as_mut_ptr() as u64, ent - 1) } == ERR, 21);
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
    check(unsafe { raw_syscall(SYS_STAT, KERNEL_PTR, out, 0) } == ERR, 41);
    check(unsafe { raw_syscall(SYS_STAT, UNMAPPED_PTR, out, 0) } == ERR, 42);
    let path = c"demo.txt".as_ptr() as u64;
    check(unsafe { raw_syscall(SYS_STAT, path, KERNEL_PTR, 0) } == ERR, 43);
    check(unsafe { raw_syscall(SYS_STAT, path, UNMAPPED_PTR, 0) } == ERR, 44);

    // Writable descriptors: invalid flag combinations and open errors.
    check(open_cstr(c"demo.txt", O_RDONLY | O_WRONLY) == -1, 45);
    check(open_cstr(c"demo.txt", O_RDONLY | O_CREAT) == -1, 46);
    check(open_cstr(c"demo.txt", O_WRONLY | 32) == -1, 47);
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
    check(unsafe { raw_syscall(SYS_WRITE, w, KERNEL_PTR, 4) } == ERR, 60);
    check(unsafe { raw_syscall(SYS_WRITE, w, UNMAPPED_PTR, 4) } == ERR, 61);
    check(close(w) == 0, 62);
    check(stat(c"fdt.tmp", &mut st) == 0 && st.size == 6 && st.kind == KIND_FILE as u64, 63);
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
    check(unsafe { raw_syscall(SYS_UNLINK, KERNEL_PTR, 0, 0) } == ERR, 88);
    check(unsafe { raw_syscall(SYS_UNLINK, UNMAPPED_PTR, 0, 0) } == ERR, 89);
    check(unsafe { raw_syscall(SYS_MKDIR, KERNEL_PTR, 0, 0) } == ERR, 90);
    check(unsafe { raw_syscall(SYS_MKDIR, UNMAPPED_PTR, 0, 0) } == ERR, 91);
    check(unsafe { raw_syscall(SYS_RMDIR, KERNEL_PTR, 0, 0) } == ERR, 92);
    check(unsafe { raw_syscall(SYS_RMDIR, UNMAPPED_PTR, 0, 0) } == ERR, 93);

    // mkdir -> file inside -> rmdir refused while non-empty -> cleanup.
    check(mkdir(c"fdtd") == 0, 94);
    check(stat(c"fdtd", &mut st) == 0 && st.kind == KIND_DIR as u64, 95);
    let f = open_cstr(c"fdtd/f.tmp", O_WRONLY | O_CREAT | O_TRUNC);
    check(f >= 3, 96);
    check(write(f as u64, b"1") == 1 && close(f as u64) == 0, 97);
    check(rmdir(c"fdtd") == -1, 98);
    check(unlink(c"fdtd/f.tmp") == 0, 99);
    check(rmdir(c"fdtd") == 0, 100);
    check(stat(c"fdtd", &mut st) == -1, 101);
    check(rmdir(c"fdtd") == -1, 102);

    // The 1 MiB write buffer: filled in 4 KiB writes (the kernel heap must
    // grow far beyond a few pages), one more byte is refused, the file reads
    // back at its full size.
    let big = open_cstr(c"fdt.tmp", O_WRONLY | O_CREAT | O_TRUNC);
    check(big >= 3, 103);
    let chunk = [0x5au8; 4096];
    let mut i = 0;
    while i < 256 {
        check(write(big as u64, &chunk) == 4096, 104);
        i += 1;
    }
    check(write(big as u64, b"x") == -1, 105);
    check(lseek(big as u64, 0, SEEK_END) == 1 << 20, 106);
    check(close(big as u64) == 0, 107);
    check(stat(c"fdt.tmp", &mut st) == 0 && st.size == 1 << 20, 108);
    let r = open_cstr(c"fdt.tmp", O_RDONLY);
    check(r >= 3, 109);
    check(lseek(r as u64, (1 << 20) - 1, SEEK_SET) == (1 << 20) - 1, 110);
    let mut last = [0u8; 2];
    check(read(r as u64, &mut last) == 1 && last[0] == 0x5a, 111);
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
    check(stat(c"my long.file name.txt", &mut st) == 0 && st.size == 2, 122);
    check(stat(c"MYLONG~1.TXT", &mut st) == 0 && st.size == 2, 123);
    check(listed(b"My Long.File Name.TXT"), 124);
    check(!listed(b"MYLONG~1.TXT"), 125); // the alias is not listed
    check(unlink(c"MY LONG.FILE NAME.TXT") == 0, 126);
    check(stat(c"my long.file name.txt", &mut st) == -1, 127);
    check(stat(c"MYLONG~1.TXT", &mut st) == -1, 128);
    check(!listed(b"My Long.File Name.TXT"), 129);

    // A long directory name with a file inside.
    check(mkdir(c"A Long Directory") == 0, 130);
    check(stat(c"a long directory", &mut st) == 0 && st.kind == KIND_DIR as u64, 131);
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
    check(open_cstr(c"ctrl\x01name.txt", O_WRONLY | O_CREAT) == -1, 143);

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
    check(unsafe { raw_syscall(SYS_PIPE, KERNEL_PTR, 0, 0) } == ERR, 156);
    check(unsafe { raw_syscall(SYS_PIPE, UNMAPPED_PTR, 0, 0) } == ERR, 157);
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
    // No reader left: write fails instead of blocking.
    let Some((pr2, pw3)) = pipe() else { fail(174) };
    check(close(pr2) == 0, 175);
    check(write(pw3, b"x") == -1, 176);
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
    let text = _start as usize as u64;
    let before = unsafe { core::ptr::read_volatile(text as *const u32) };
    let fr = open_cstr(c"demo.txt", O_RDONLY);
    check(fr >= 3, 194);
    check(unsafe { raw_syscall(SYS_READ, fr as u64, text, 4) } == ERR, 195);
    check(unsafe { raw_syscall(SYS_STAT, c"demo.txt".as_ptr() as u64, text, 0) } == ERR, 196);
    check(unsafe { raw_syscall(SYS_PIPE, text, 0, 0) } == ERR, 197);
    check(read(fr as u64, &mut buf) == 4, 198); // the fd was not consumed by the refusal
    check(unsafe { core::ptr::read_volatile(text as *const u32) } == before, 199);
    check(close(fr as u64) == 0, 200);

    // exec / chdir / getcwd: kernel and unmapped pointers are rejected, the
    // kernel never writes `getcwd` output into read-only text, and a bad
    // argv pointer fails with a valid path (nothing is exec'd: we are still
    // here). Relative paths resolve against `/`; `..` stops there.
    check(unsafe { raw_syscall(SYS_EXEC, KERNEL_PTR, 0, 0) } == ERR, 201);
    check(unsafe { raw_syscall(SYS_EXEC, UNMAPPED_PTR, 0, 0) } == ERR, 202);
    check(unsafe { raw_syscall(SYS_CHDIR, KERNEL_PTR, 0, 0) } == ERR, 203);
    check(unsafe { raw_syscall(SYS_CHDIR, UNMAPPED_PTR, 0, 0) } == ERR, 204);
    check(unsafe { raw_syscall(SYS_GETCWD, KERNEL_PTR, 64, 0) } == ERR, 205);
    check(unsafe { raw_syscall(SYS_GETCWD, UNMAPPED_PTR, 64, 0) } == ERR, 206);
    check(unsafe { raw_syscall(SYS_GETCWD, text, 64, 0) } == ERR, 207);
    check(unsafe { core::ptr::read_volatile(text as *const u32) } == before, 208);
    check(
        unsafe { raw_syscall(SYS_EXEC, c"hello.elf".as_ptr() as u64, KERNEL_PTR, 1) } == ERR,
        209,
    );
    check(stat(c"../demo.txt", &mut st) == 0 && st.kind == KIND_FILE as u64, 210);
    check(stat(c"efi/../demo.txt", &mut st) == 0 && st.size == 73, 211);
    check(chdir(c"demo.txt") == -1 && chdir(c"nosuch") == -1, 212);
    check(chdir(c"efi/boot/../..") == 0 && stat(c"demo.txt", &mut st) == 0, 213);

    write(STDOUT_FILENO, b"fdtest: ok\n");
    exit(0)
}
