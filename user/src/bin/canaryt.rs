//! `canaryt`: stack-protector regression (P15-A).
//!
//! Calls a normal stack-buffer function (must return the right value: no false
//! positive), then a function that writes one byte past a local buffer into the
//! saved stack canary. The canary check must reach `__stack_chk_fail`, which
//! prints `stack smashing detected` on stderr and exits with status 101.
//! `canary: FAIL` is printed only if the corrupted function returns.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{exit, puts};

#[inline(never)]
fn normal(seed: u8) -> u8 {
    let mut buf = [0u8; 16];
    let mut i = 0usize;
    while i < buf.len() {
        buf[i] = seed.wrapping_add(i as u8);
        i += 1;
    }
    // Read through an opaque pointer so the array stays on the stack and the
    // function is genuinely canary-instrumented; returning proves the check
    // passes on the normal path.
    let p = core::hint::black_box(buf.as_ptr());
    let mut sum = 0u8;
    let mut i = 0usize;
    while i < buf.len() {
        sum = sum.wrapping_add(unsafe { core::ptr::read_volatile(p.add(i)) });
        i += 1;
    }
    sum
}

#[inline(never)]
fn smash() -> u8 {
    let mut buf = [0u8; 16];
    buf[0] = 0x11;
    // `black_box` keeps the out-of-bounds index opaque so the compiler cannot
    // fold the store away; with the 16-byte `buf` at rbp-0x20 and the canary
    // at rbp-0x8, offset 24 lands on the saved canary.
    let idx = core::hint::black_box(24usize);
    unsafe {
        core::ptr::write_volatile(buf.as_mut_ptr().add(idx), 0xAA);
    }
    buf[0]
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(_argc: usize, _argv: *const *const c_char) -> ! {
    // Keep the seed opaque so the call cannot be constant-folded away: the
    // normal path must really run a canary-instrumented function and return.
    let seed = core::hint::black_box(7u8);
    if normal(seed) != 232 {
        puts("canary: FAIL normal\n");
        exit(1)
    }
    puts("canary: normal ok\n");
    let _ = smash();
    puts("canary: FAIL\n");
    exit(1)
}
