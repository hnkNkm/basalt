//! `kill <pid>`: terminate a process (exit status 137). Prints
//! `kill: <pid>: no such process` and exits 1 when the kernel rejects the pid.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, kill, puts, Line};

#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc != 2 {
        puts("usage: kill <pid>\n");
        exit(2);
    }
    let a = unsafe { arg(argv, 1) }.to_bytes();
    let mut pid = 0u64;
    let mut ok = !a.is_empty();
    for &c in a {
        if !c.is_ascii_digit() {
            ok = false;
            break;
        }
        pid = pid.saturating_mul(10).saturating_add((c - b'0') as u64);
    }
    if !ok {
        puts("usage: kill <pid>\n");
        exit(2);
    }
    if kill(pid) < 0 {
        Line::new()
            .str("kill: ")
            .num(pid)
            .str(": no such process\n")
            .flush();
        exit(1);
    }
    exit(0)
}
