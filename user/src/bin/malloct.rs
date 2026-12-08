//! User heap allocator test (`ulib`'s `#[global_allocator]` over `brk`):
//! `Vec`, `String`/`format!`, `Box`, a 4096-aligned allocation, a block over
//! 64 KiB, free/realloc reuse (the break must stop growing), coalescing, and
//! shrinking/growing `realloc` with contents preserved. Prints `malloc: ok`,
//! or `malloc: FAIL <n>` naming the first failed check, and exits 1.
//!
//! `malloct oom` instead asks for far more than the 64 MiB heap window: the
//! allocation fails and the default alloc-error path must panic, so the
//! process ends with the `ulib` panic handler's `panic` and status 101. Any
//! other argument prints a usage line and exits 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use core::hint::black_box;
use ulib::alloc::alloc::{alloc, dealloc, Layout};
use ulib::alloc::boxed::Box;
use ulib::alloc::string::String;
use ulib::alloc::vec::Vec;
use ulib::{arg, brk, exit, puts, Line};

fn fail(n: u64) -> ! {
    Line::new().str("malloc: FAIL ").num(n).str("\n").flush();
    exit(1)
}

fn check(cond: bool, n: u64) {
    if !cond {
        fail(n);
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc > 1 {
        if argc != 2 || unsafe { arg(argv, 1) }.to_bytes() != b"oom" {
            puts("malloc: usage: malloct [oom]\n");
            exit(2);
        }
        // Out-of-memory path: 256 MiB cannot fit the 64 MiB heap window.
        let v: Vec<u8> = Vec::with_capacity(black_box(256 << 20));
        black_box(&v);
        fail(99); // not reached: with_capacity must have panicked
    }

    // 1: a Vec growing through many reallocations.
    let mut v: Vec<u64> = Vec::new();
    for i in 0..10_000u64 {
        v.push(i);
    }
    check(v.len() == 10_000, 1);
    check(v.iter().sum::<u64>() == 10_000 * 9_999 / 2, 1);
    drop(v);

    // 2: core::fmt links and works.
    let s = ulib::alloc::format!("{}-{:>4}-{:#x}", 42u64, "ab", 255u32);
    check(s == "42-  ab-0xff", 2);
    let mut t = String::new();
    for _ in 0..100 {
        t.push_str("xyz");
    }
    check(t.len() == 300 && t.starts_with("xyzxyz"), 2);

    // 3: Box.
    let b = Box::new([7u64; 16]);
    check(b.iter().all(|&x| x == 7), 3);
    let b2 = Box::new(0xdead_beefu32);
    check(*b2 == 0xdead_beef, 3);
    drop(b);
    drop(b2);

    // 4: alignments up to 4096, each pointer checked and usable.
    let mut align = 16;
    while align <= 4096 {
        let layout = Layout::from_size_align(100, align).unwrap();
        let p = unsafe { alloc(layout) };
        check(!p.is_null() && (p as usize).is_multiple_of(align), 4);
        unsafe {
            for i in 0..100 {
                p.add(i).write(i as u8);
            }
            check(p.add(99).read() == 99, 4);
            dealloc(p, layout);
        }
        align *= 2;
    }

    // 5: one allocation over 64 KiB, written end to end.
    let mut big: Vec<u8> = Vec::with_capacity(100_000);
    for i in 0..100_000usize {
        big.push(i as u8);
    }
    check(big[99_999] == (99_999usize as u8) && big[256] == 0, 5);
    drop(big);

    // 6: free/realloc reuse: after the first round the break must not move.
    let mut after_first = 0;
    for round in 0..200 {
        let mut a: Vec<u8> = Vec::with_capacity(black_box(1000));
        let mut b: Vec<u8> = Vec::with_capacity(black_box(5000));
        let mut c: Vec<u8> = Vec::with_capacity(black_box(20_000));
        let mut d: Vec<u8> = Vec::with_capacity(black_box(70_000));
        a.push(1);
        b.push(2);
        c.push(3);
        d.push(4);
        drop(black_box((a, b, c, d)));
        if round == 0 {
            after_first = brk(0);
        }
    }
    check(brk(0) == after_first, 6);

    // 7: coalescing. Three adjacent 150 KB blocks, freed, must satisfy one
    // 440 KB request without moving the break (larger than any block above).
    let x: Vec<u8> = Vec::with_capacity(black_box(150_000));
    let y: Vec<u8> = Vec::with_capacity(black_box(150_000));
    let z: Vec<u8> = Vec::with_capacity(black_box(150_000));
    let top = brk(0);
    drop(black_box((x, y, z)));
    let w: Vec<u8> = Vec::with_capacity(black_box(440_000));
    check(brk(0) == top, 7);
    drop(w);

    // 8: realloc shrink and grow keep the contents.
    let mut r: Vec<u32> = Vec::with_capacity(1000);
    for i in 0..1000u32 {
        r.push(i * 3);
    }
    r.truncate(10);
    r.shrink_to_fit();
    check(r.capacity() >= 10 && r.capacity() < 1000, 8);
    check((0..10).all(|i| r[i] == i as u32 * 3), 8);
    r.reserve(50_000);
    check(r.capacity() >= 50_010 && r.len() == 10, 8);
    check((0..10).all(|i| r[i] == i as u32 * 3), 8);
    drop(r);

    Line::new().str("malloc: ok\n").flush();
    exit(0)
}
