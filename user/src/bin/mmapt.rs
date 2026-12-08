//! Anonymous `mmap`/`munmap`/`mprotect` check. Numbered checks:
//!
//! 1. map 1 MiB RW; every page reads as zero; write a pattern, verify it
//! 2. `write(1, ...)` from a touched mmap page works
//! 3. `munmap` the middle 64 KiB: both remaining parts intact; unmapping the
//!    hole again is fine; the hole can be mapped again and is zero-filled
//! 4. `mprotect` part of it read-only: reads still work; back to RW: writes work
//! 5. bad arguments return -1 (PROT_EXEC, prot 0, len 0, misaligned or
//!    out-of-window addresses, kernel addresses, `mprotect` on unmapped ranges)
//! 6. 200 map/touch/unmap cycles: no failure, same first-fit address, stable
//!    `brk(0)`
//! 7. a full area table: a non-mergeable `mmap` and a splitting `munmap` fail
//!    and change nothing
//!
//! Prints `mmap: ok`, or `mmap: FAIL <n>` (exit 1). `mmapt hole` touches a
//! page inside an unmapped hole and `mmapt ro` writes to a page made
//! read-only: both must be killed by the kernel (status 142).

#![no_std]
#![no_main]

use core::ffi::c_char;
use core::ptr::{read_volatile, write_volatile};
use ulib::{
    arg, brk, exit, mmap, mmap_at, mprotect, munmap, puts, write, Line, MMAP_BASE, MMAP_END,
    MMAP_MAX_BYTES, PROT_EXEC, PROT_READ, PROT_WRITE,
};

const PAGE: u64 = 4096;
const RW: u64 = PROT_READ | PROT_WRITE;
const MIB: u64 = 1 << 20;
const KERNEL_PTR: u64 = 0xffff_ffff_8010_0000;

fn fail(n: u64) -> ! {
    Line::new().str("mmap: FAIL ").num(n).str("\n").flush();
    exit(1)
}

fn check(cond: bool, n: u64) {
    if !cond {
        fail(n);
    }
}

fn rd(addr: u64) -> u64 {
    unsafe { read_volatile(addr as *const u64) }
}

fn wr(addr: u64, v: u64) {
    unsafe { write_volatile(addr as *mut u64, v) }
}

/// Pattern for the word at `addr` (distinct per page and per word).
fn pat(addr: u64) -> u64 {
    (addr >> 3).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5a5a_5a5a
}

/// Write the pattern into every 64th word of `[lo, hi)` (touches every page).
fn fill(lo: u64, hi: u64) {
    let mut a = lo;
    while a < hi {
        wr(a, pat(a));
        a += 512;
    }
}

fn verify(lo: u64, hi: u64) -> bool {
    let mut a = lo;
    while a < hi {
        if rd(a) != pat(a) {
            return false;
        }
        a += 512;
    }
    true
}

fn is_zero(lo: u64, hi: u64) -> bool {
    let mut a = lo;
    while a < hi {
        // First and last word of the page.
        if rd(a) != 0 || rd(a + PAGE - 8) != 0 {
            return false;
        }
        a += PAGE;
    }
    true
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc > 1 {
        let mode = unsafe { arg(argv, 1) }.to_bytes();
        if mode == b"hole" {
            // Three pages, the middle one unmapped, then touch it.
            let base = mmap(3 * PAGE, RW);
            if base < 0 {
                fail(100);
            }
            let base = base as u64;
            wr(base, 1);
            wr(base + 2 * PAGE, 2);
            if munmap(base + PAGE, PAGE) != 0 {
                fail(101);
            }
            puts("mmapt: touching the hole\n");
            wr(base + PAGE, 3); // not mapped: fatal page fault
            fail(102);
        } else if mode == b"ro" {
            let base = mmap(2 * PAGE, RW);
            if base < 0 {
                fail(110);
            }
            let base = base as u64;
            wr(base, 1);
            wr(base + PAGE, 2);
            if mprotect(base, PAGE, PROT_READ) != 0 {
                fail(111);
            }
            if rd(base) != 1 {
                fail(112);
            }
            puts("mmapt: writing a read-only page\n");
            wr(base, 9); // present, read-only: fatal protection fault
            fail(113);
        }
        puts("mmapt: usage: mmapt [hole|ro]\n");
        exit(2);
    }

    // 1: 1 MiB RW, zero-filled, pattern round trip.
    let r = mmap(MIB, RW);
    check(r > 0, 1);
    let base = r as u64;
    check(
        base & 0xfff == 0 && base >= MMAP_BASE && base + MIB <= MMAP_END,
        2,
    );
    check(is_zero(base, base + MIB), 3);
    fill(base, base + MIB);
    check(verify(base, base + MIB), 4);

    // 2: a syscall can read a touched mmap page.
    let msg = b"mmapt: write from an mmap page\n";
    let buf = base + 3 * PAGE;
    let mut i = 0;
    while i < msg.len() {
        unsafe { write_volatile((buf + i as u64) as *mut u8, msg[i]) };
        i += 1;
    }
    let s = unsafe { core::slice::from_raw_parts(buf as *const u8, msg.len()) };
    check(write(1, s) == msg.len() as i64, 5);
    fill(base + 3 * PAGE, base + 4 * PAGE); // restore the pattern

    // 3: unmap the middle 64 KiB; the rest stays intact.
    let hole = base + 512 * 1024;
    check(munmap(hole, 64 * 1024) == 0, 6);
    check(verify(base, hole), 7);
    check(verify(hole + 64 * 1024, base + MIB), 8);
    check(munmap(hole, 64 * 1024) == 0, 9); // unmapping a hole is fine
    check(mmap_at(hole, 64 * 1024, RW) == hole as i64, 10);
    check(is_zero(hole, hole + 64 * 1024), 11); // fresh zero pages, not the old ones
    fill(hole, hole + 64 * 1024);
    check(verify(base, base + MIB), 12);

    // 4: part read-only, reads still work; back to RW, writes work.
    check(mprotect(base, 64 * 1024, PROT_READ) == 0, 13);
    check(verify(base, base + 64 * 1024), 14);
    check(mprotect(base, 64 * 1024, RW) == 0, 15);
    wr(base + 8, 0x1234);
    check(rd(base + 8) == 0x1234, 16);
    // A read-only range that was never touched: stays zero, reads work.
    let ro = mmap(2 * PAGE, PROT_READ);
    check(ro > 0, 17);
    check(rd(ro as u64) == 0 && rd(ro as u64 + PAGE) == 0, 18);
    check(munmap(ro as u64, 2 * PAGE) == 0, 19);

    // 5: bad arguments.
    check(mmap(PAGE, PROT_READ | PROT_EXEC) == -1, 20);
    check(mmap(PAGE, RW | PROT_EXEC) == -1, 21);
    check(mmap(PAGE, 0) == -1, 22);
    check(mmap(PAGE, PROT_WRITE) == -1, 23); // write-only is not supported either
    check(mmap(0, RW) == -1, 24);
    check(mmap(MMAP_MAX_BYTES + PAGE, RW) == -1, 25);
    check(mmap(u64::MAX, RW) == -1, 26);
    check(mmap_at(0x1000, PAGE, RW) == -1, 27);
    check(mmap_at(MMAP_BASE - PAGE, 2 * PAGE, RW) == -1, 28); // straddles the start
    check(mmap_at(MMAP_END, PAGE, RW) == -1, 29);
    check(mmap_at(MMAP_END - PAGE, 2 * PAGE, RW) == -1, 30); // straddles the end
    check(mmap_at(KERNEL_PTR, PAGE, RW) == -1, 31);
    check(mmap_at(base + 1, PAGE, RW) == -1, 32); // misaligned
    check(mmap_at(base, PAGE, RW) == -1, 33); // not free
    check(munmap(base + 1, PAGE) == -1, 34);
    check(munmap(base, 0) == -1, 35);
    check(munmap(0x40_0000, PAGE) == -1, 36); // the ELF image
    check(munmap(KERNEL_PTR, PAGE) == -1, 37);
    check(munmap(MMAP_END - PAGE, 2 * PAGE) == -1, 38);
    check(mprotect(MMAP_BASE + 32 * MIB, PAGE, PROT_READ) == -1, 39); // unmapped
    check(mprotect(base + MIB - PAGE, 2 * PAGE, PROT_READ) == -1, 40); // runs past the end
    check(mprotect(base, PAGE, PROT_READ | PROT_EXEC) == -1, 41);
    check(mprotect(base, PAGE, 0) == -1, 42);
    check(mprotect(base + 1, PAGE, PROT_READ) == -1, 43);
    check(mprotect(KERNEL_PTR, PAGE, PROT_READ) == -1, 44);
    check(verify(base + PAGE, base + MIB - PAGE * 2), 45); // nothing was disturbed

    // Unmap everything: the whole 1 MiB, in one call.
    check(munmap(base, MIB) == 0, 46);

    // 6: 200 map/touch/unmap cycles.
    let brk0 = brk(0);
    let mut c = 0u64;
    while c < 200 {
        let len = (1 + c % 17) * PAGE;
        let a = mmap(len, RW);
        check(a == base as i64, 47); // first fit reuses the same range
        let a = a as u64;
        check(is_zero(a, a + len), 48);
        let mut p = a;
        while p < a + len {
            wr(p, c + 1);
            p += PAGE;
        }
        let mut p = a;
        while p < a + len {
            check(rd(p) == c + 1, 49);
            p += PAGE;
        }
        check(munmap(a, len) == 0, 50);
        c += 1;
    }
    check(brk(0) == brk0, 51);

    // 7: a full area table. 16 areas of 3 pages with a 1-page gap each.
    let mut k = 0;
    while k < 16 {
        let a = base + k * 4 * PAGE;
        check(mmap_at(a, 3 * PAGE, RW) == a as i64, 52);
        wr(a, k + 1);
        wr(a + PAGE, k + 1);
        k += 1;
    }
    // A read-only page in a gap cannot merge with its RW neighbours: 17th area.
    check(mmap(PAGE, PROT_READ) == -1, 53);
    // Splitting the first area needs a free entry: refused, nothing changed.
    check(munmap(base + PAGE, PAGE) == -1, 54);
    check(rd(base) == 1 && rd(base + PAGE) == 1, 55);
    // Trimming does not need one.
    check(munmap(base + 2 * PAGE, PAGE) == 0, 56);
    // mprotect splitting is refused too.
    check(mprotect(base + PAGE, PAGE, PROT_READ) == -1, 57);
    check(munmap(base, 16 * 4 * PAGE) == 0, 58);

    puts("mmap: ok\n");
    exit(0)
}
