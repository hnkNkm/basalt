//! P10 shared-memory regression: argument rejection, creation, two mappings
//! sharing every page, open-by-name, handle close while mapped, munmap,
//! object destruction/re-creation, the 31-byte name and 1 MiB limits, and
//! a `/proc/meminfo` frame-free check after all cleanup.
//!
//! Prints `shm: ok` (exit 0), or `shm: FAIL <n>` (exit 1).

#![no_std]
#![no_main]

use common::{SHM_CREATE, SYS_SHM_CLOSE, SYS_SHM_MAP, SYS_SHM_OPEN};
use core::ptr::{read_volatile, write_volatile};
use ulib::{
    close, exit, munmap, open_cstr, raw_syscall, read, Line, MMAP_BASE, MMAP_END, O_RDONLY,
};

const PAGE: u64 = 4096;
const MAX_SHM: u64 = 1024 * 1024;

fn fail(n: u32) -> ! {
    Line::new()
        .str("shm: FAIL ")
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

/// `shm_open(name, size, flags)`; `name` includes its trailing NUL.
fn shm_open_bytes(name: &[u8], size: u64, flags: u64) -> i64 {
    unsafe { raw_syscall(SYS_SHM_OPEN, name.as_ptr() as u64, size, flags) as i64 }
}

fn shm_map(id: u64, hint: u64) -> i64 {
    unsafe { raw_syscall(SYS_SHM_MAP, id, hint, 0) as i64 }
}

fn shm_close(id: u64) -> i64 {
    unsafe { raw_syscall(SYS_SHM_CLOSE, id, 0, 0) as i64 }
}

fn pat(i: u64) -> u8 {
    (i.wrapping_mul(31) ^ (i >> 7) ^ (i >> 15)) as u8
}

fn rd(addr: u64) -> u8 {
    unsafe { read_volatile(addr as *const u8) }
}

fn wr(addr: u64, v: u8) {
    unsafe { write_volatile(addr as *mut u8, v) }
}

/// `frames: ... free N` from a fresh `/proc/meminfo` snapshot.
fn free_frames() -> u64 {
    let fd = open_cstr(c"/proc/meminfo", O_RDONLY);
    if fd < 0 {
        fail(99)
    }
    let mut buf = [0u8; 512];
    let n = read(fd as u64, &mut buf);
    let _ = close(fd as u64);
    if n <= 0 {
        fail(99)
    }
    let s = &buf[..n as usize];
    let mut frames_at = 0usize;
    while frames_at + 7 <= s.len() && &s[frames_at..frames_at + 7] != b"frames:" {
        frames_at += 1;
    }
    if frames_at + 7 > s.len() {
        fail(99)
    }
    let mut i = frames_at + 7;
    while i + 5 <= s.len() {
        if &s[i..i + 5] == b"free " {
            i += 5;
            let mut v = 0u64;
            let mut digits = 0;
            while i < s.len() && s[i].is_ascii_digit() {
                v = v * 10 + (s[i] - b'0') as u64;
                i += 1;
                digits += 1;
            }
            if digits > 0 {
                return v;
            }
            fail(99)
        }
        i += 1;
    }
    fail(99)
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // Invalid arguments.
    let mut n32 = [b'a'; 33];
    n32[32] = 0;
    check(shm_open_bytes(&n32, 4096, SHM_CREATE) == -1, 1);
    check(shm_open_bytes(b"\0", 4096, SHM_CREATE) == -1, 2);
    check(shm_open_bytes(b"missing\0", 0, 0) == -1, 3);
    check(shm_open_bytes(b"z0\0", 0, SHM_CREATE) == -1, 4);
    check(shm_open_bytes(b"big\0", MAX_SHM + 1, SHM_CREATE) == -1, 5);
    check(
        shm_open_bytes(b"big\0", MAX_SHM + PAGE, SHM_CREATE) == -1,
        5,
    );
    check(shm_map(999_999, 0) == -1, 6);
    check(shm_close(999_999) == -1, 6);
    check(shm_map(u64::MAX, 0) == -1, 6);
    check(shm_close(u64::MAX) == -1, 6);
    check(
        unsafe { raw_syscall(SYS_SHM_OPEN, 0, 4096, SHM_CREATE) } as i64 == -1,
        7,
    );

    let _ = free_frames();
    let base = free_frames();

    // Create "t1" (16 KiB) and prove a duplicate create is refused.
    const T1_SIZE: u64 = 16 * 1024;
    let h1 = shm_open_bytes(b"t1\0", T1_SIZE, SHM_CREATE);
    check(h1 >= 0, 10);
    check(shm_open_bytes(b"t1\0", PAGE, SHM_CREATE) == -1, 11);

    // Map it twice and check every page through both mappings.
    let a1 = shm_map(h1 as u64, 0);
    check(
        a1 > 0
            && (a1 as u64).is_multiple_of(PAGE)
            && (a1 as u64) >= MMAP_BASE
            && (a1 as u64) + T1_SIZE <= MMAP_END,
        12,
    );
    let a2 = shm_map(h1 as u64, 0);
    check(a2 > 0 && a2 != a1 && (a2 as u64).is_multiple_of(PAGE), 13);
    let a1 = a1 as u64;
    let a2 = a2 as u64;

    let pages = T1_SIZE / PAGE;
    let mut p = 0u64;
    while p < pages {
        let off = p * PAGE;
        wr(a1 + off, pat(off));
        wr(a1 + off + 1234, pat(off + 1234));
        wr(a1 + off + PAGE - 1, pat(off + PAGE - 1));
        p += 1;
    }
    p = 0;
    while p < pages {
        let off = p * PAGE;
        check(
            rd(a2 + off) == pat(off)
                && rd(a2 + off + 1234) == pat(off + 1234)
                && rd(a2 + off + PAGE - 1) == pat(off + PAGE - 1),
            14,
        );
        p += 1;
    }
    wr(a2 + 17, 0xA5);
    check(rd(a1 + 17) == 0xA5, 15);

    // Open the existing object by name and map it a third time.
    let h2 = shm_open_bytes(b"t1\0", 0, 0);
    check(h2 >= 0 && h2 != h1, 16);
    let a3 = shm_map(h2 as u64, 0);
    check(a3 > 0 && (a3 as u64) != a1 && (a3 as u64) != a2, 17);
    let a3 = a3 as u64;
    check(rd(a3 + 17) == 0xA5, 18);
    p = 0;
    while p < pages {
        let off = p * PAGE;
        check(rd(a3 + off) == pat(off), 18);
        p += 1;
    }
    wr(a3 + 8192, 0x5A);
    check(rd(a1 + 8192) == 0x5A && rd(a2 + 8192) == 0x5A, 19);

    // Closing one handle leaves all mappings valid.
    check(shm_close(h1 as u64) == 0, 20);
    check(
        rd(a1 + 17) == 0xA5 && rd(a2 + 17) == 0xA5 && rd(a3 + 17) == 0xA5,
        21,
    );
    wr(a1 + 4096, 0x3C);
    check(rd(a2 + 4096) == 0x3C && rd(a3 + 4096) == 0x3C, 22);

    // Unmap every mapping, close the remaining handle, then recreate: the
    // new object must succeed and be zero-filled (the old one was destroyed).
    check(munmap(a1, T1_SIZE) == 0, 23);
    check(munmap(a2, T1_SIZE) == 0, 24);
    check(munmap(a3, T1_SIZE) == 0, 25);
    check(shm_close(h2 as u64) == 0, 26);
    let h3 = shm_open_bytes(b"t1\0", PAGE, SHM_CREATE);
    check(h3 >= 0, 27);
    let a4 = shm_map(h3 as u64, 0);
    check(a4 > 0, 28);
    check(rd(a4 as u64) == 0, 29);
    check(munmap(a4 as u64, PAGE) == 0, 30);
    check(shm_close(h3 as u64) == 0, 31);

    // Name-length boundary: 31 bytes works.
    let mut n31 = [b'a'; 32];
    n31[31] = 0;
    let hn = shm_open_bytes(&n31, PAGE, SHM_CREATE);
    check(hn >= 0, 32);
    let an = shm_map(hn as u64, 0);
    check(an > 0, 33);
    wr(an as u64, 0x77);
    check(rd(an as u64) == 0x77, 34);
    check(munmap(an as u64, PAGE) == 0, 35);
    check(shm_close(hn as u64) == 0, 36);

    // Size boundary: exactly 1 MiB, first and last page.
    let hm = shm_open_bytes(b"max\0", MAX_SHM, SHM_CREATE);
    check(hm >= 0, 37);
    let am = shm_map(hm as u64, 0);
    check(am > 0, 38);
    let am = am as u64;
    wr(am, 0x11);
    wr(am + MAX_SHM - 1, 0x22);
    check(rd(am) == 0x11 && rd(am + MAX_SHM - 1) == 0x22, 39);
    check(munmap(am, MAX_SHM) == 0, 40);
    check(shm_close(hm as u64) == 0, 41);

    // Every object is destroyed and every mapping unmapped: frames are back.
    let after = free_frames();
    check(after == base, 42);

    Line::new().str("shm: ok\n").flush();
    exit(0)
}
