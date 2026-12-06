//! `yield` test. The parent spawns a copy of itself as the child (`yieldt.elf
//! child`); parent and child each print a marker line (`P` / `C`) and call
//! `yield_now()` 20 times. Every yield hands the CPU to the other process, so
//! the markers alternate even without a timer tick in between. The parent
//! then reaps the child and prints `yield: ok`, or `yield: FAIL <n>`.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{exit, puts, spawn, wait, yield_now, Line};

const ROUNDS: usize = 20;

fn fail(n: u64) -> ! {
    Line::new().str("yield: FAIL ").num(n).str("\n").flush();
    exit(1)
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, _argv: *const *const c_char) -> ! {
    if argc > 1 {
        for _ in 0..ROUNDS {
            puts("C\n");
            if yield_now() != 0 {
                exit(2);
            }
        }
        exit(0);
    }

    let child = spawn(c"yieldt.elf", &[c"yieldt.elf", c"child"]);
    if child <= 0 {
        fail(1);
    }
    for _ in 0..ROUNDS {
        puts("P\n");
        if yield_now() != 0 {
            fail(2);
        }
    }
    let mut status = 99u64;
    if wait(child as u64, Some(&mut status)) != child {
        fail(3);
    }
    if status != 0 {
        fail(4);
    }
    puts("yield: ok\n");
    exit(0)
}
