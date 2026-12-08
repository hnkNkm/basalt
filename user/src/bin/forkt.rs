//! `fork` + copy-on-write check. Numbered checks:
//!
//! 1-3. `fork` returns 0 in the child and the child's pid in the parent; the
//!      child's `getpid()` (sent through a pipe) equals that pid; clean exit
//! 4-5. isolation: the child changes a static, a stack variable, a heap
//!      `Vec` element and an mmap RW page and sees its own values; the parent's
//!      stay unchanged
//! 6-7. parent-side CoW: the parent writes after the fork and then signals
//!      through a pipe; the child, blocked in `read` into a never-written
//!      (copy-on-write) page of its stack, then still sees the ORIGINAL values
//! 8-10. fd inheritance: a pipe made before the fork; the child writes `hello`
//!      through the inherited write end; the parent reads it, then EOF
//! 11-14. a read-only mmap page: the child `mprotect`s it RW and writes; the
//!      parent's copy is unchanged and the parent can still make it writable
//! 15-18. fork until -1 (slot exhaustion), reap every child, then fork again
//! 19-20. a grandchild (three owners of the shared frames)
//!
//! Prints `fork: ok`, or `fork: FAIL <n>` (exit 1). A child exits 0 when its
//! own checks pass and a non-zero code otherwise, which the parent turns into
//! a failure of the check that waited for it.

#![no_std]
#![no_main]

use core::hint::black_box;
use core::ptr::{read_volatile, write_volatile};
use ulib::alloc::vec::Vec;
use ulib::{
    close, exit, fork, getpid, mmap, mprotect, munmap, pipe, puts, read, wait, write, Line,
    PROT_READ, PROT_WRITE,
};

const PAGE: u64 = 4096;
const RW: u64 = PROT_READ | PROT_WRITE;

static mut STATIC_VAL: u64 = 1000;

fn fail(n: u64) -> ! {
    Line::new().str("fork: FAIL ").num(n).str("\n").flush();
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

fn sv() -> u64 {
    unsafe { read_volatile(&raw const STATIC_VAL) }
}

fn set_sv(v: u64) {
    unsafe { write_volatile(&raw mut STATIC_VAL, v) }
}

/// One value in each kind of writable memory: .data, stack, heap, mmap.
struct Vals {
    stack: u64,
    heap: Vec<u64>,
    page: u64,
}

impl Vals {
    fn new() -> Vals {
        let page = mmap(PAGE, RW);
        check(page > 0, 100);
        let mut v = Vals {
            stack: 2000,
            heap: Vec::with_capacity(8),
            page: page as u64,
        };
        v.heap.extend_from_slice(&[1, 3000, 5, 6]);
        set_sv(1000);
        wr(v.page, 4000);
        v
    }

    /// All four hold their initial values (`add` = 0) or those plus `add`.
    fn is(&self, add: u64) -> bool {
        sv() == 1000 + add
            && black_box(self.stack) == 2000 + add
            && self.heap[1] == 3000 + add
            && rd(self.page) == 4000 + add
    }

    fn bump(&mut self) {
        set_sv(sv() + 1);
        self.stack = black_box(self.stack) + 1;
        self.heap[1] += 1;
        wr(self.page, rd(self.page) + 1);
    }
}

/// Reap child `pid` and require exit status 0.
fn reap(pid: i64, n: u64) {
    let mut st = u64::MAX;
    check(wait(pid as u64, Some(&mut st)) == pid, n);
    check(st == 0, n);
}

fn child_exit(ok: bool, code: u64) -> ! {
    exit(if ok { 0 } else { code })
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // 1-3: return values, the child's own pid.
    let Some((r, w)) = pipe() else { fail(1) };
    let pid = fork();
    check(pid >= 0, 1);
    if pid == 0 {
        let me = (getpid() as u64).to_le_bytes();
        child_exit(write(w, &me) == 8, 11);
    }
    check(close(w) == 0, 2);
    let mut got = [0u8; 8];
    let mut have = 0;
    while have < 8 {
        let n = read(r, &mut got[have..]);
        check(n > 0, 2);
        have += n as usize;
    }
    check(u64::from_le_bytes(got) == pid as u64, 2);
    reap(pid, 3);
    check(close(r) == 0, 3);

    // 4-5: isolation.
    let mut v = Vals::new();
    check(v.is(0), 4);
    let pid = fork();
    check(pid >= 0, 4);
    if pid == 0 {
        v.bump();
        child_exit(v.is(1), 40);
    }
    reap(pid, 4);
    check(v.is(0), 5);

    // 6-7: the parent writes after the fork; the child still sees the
    // original. The child reads from a pipe into a page of a stack array that
    // neither side has written since the fork, so the kernel's write into the
    // buffer has to break copy-on-write itself.
    let Some((r, w)) = pipe() else { fail(6) };
    let mut big = [0u8; 16384];
    black_box(&mut big);
    let pid = fork();
    check(pid >= 0, 6);
    if pid == 0 {
        let n = read(r, &mut big[10000..10001]);
        child_exit(n == 1 && black_box(big[10000]) == b'x' && v.is(0), 60);
    }
    v.bump();
    check(write(w, b"x") == 1, 6);
    reap(pid, 6);
    check(v.is(1) && black_box(big[10000]) == 0, 7);
    check(close(r) == 0 && close(w) == 0, 7);

    // 8-10: every descriptor is inherited.
    let Some((r, w)) = pipe() else { fail(8) };
    let pid = fork();
    check(pid >= 0, 8);
    if pid == 0 {
        child_exit(write(w, b"hello") == 5, 80);
    }
    check(close(w) == 0, 8);
    let mut buf = [0u8; 8];
    check(read(r, &mut buf) == 5 && &buf[..5] == b"hello", 9);
    check(read(r, &mut buf) == 0, 9); // EOF: both write ends are closed
    reap(pid, 10);
    check(close(r) == 0, 10);

    // 11-14: a read-only mmap page shared with the child.
    let m = mmap(PAGE, RW);
    check(m > 0, 11);
    let m = m as u64;
    wr(m, 0x77);
    check(mprotect(m, PAGE, PROT_READ) == 0, 11);
    let pid = fork();
    check(pid >= 0, 11);
    if pid == 0 {
        if mprotect(m, PAGE, RW) != 0 {
            exit(110);
        }
        wr(m, 0x99);
        child_exit(rd(m) == 0x99, 111);
    }
    reap(pid, 11);
    check(rd(m) == 0x77, 12);
    check(mprotect(m, PAGE, RW) == 0, 13);
    wr(m, 0x55);
    check(rd(m) == 0x55, 14);
    check(munmap(m, PAGE) == 0, 14);

    // 15-18: slot exhaustion.
    let mut kids = 0u64;
    while kids < 64 {
        let pid = fork();
        if pid == 0 {
            exit(0);
        }
        if pid < 0 {
            break;
        }
        kids += 1;
    }
    check((1..64).contains(&kids), 15);
    let mut k = 0;
    while k < kids {
        let mut st = u64::MAX;
        check(wait(0, Some(&mut st)) > 0, 16);
        check(st == 0, 16);
        k += 1;
    }
    check(wait(0, None) == -1, 17);
    let pid = fork();
    if pid == 0 {
        exit(0);
    }
    check(pid > 0, 18);
    reap(pid, 18);

    // 19-20: a grandchild.
    let pid = fork();
    check(pid >= 0, 19);
    if pid == 0 {
        let gc = fork();
        if gc < 0 {
            exit(190);
        }
        if gc == 0 {
            v.bump();
            v.bump();
            child_exit(v.is(3), 191);
        }
        let mut st = u64::MAX;
        if wait(gc as u64, Some(&mut st)) != gc || st != 0 {
            exit(192);
        }
        child_exit(v.is(1), 193);
    }
    reap(pid, 19);
    check(v.is(1), 20);

    puts("fork: ok\n");
    exit(0)
}
