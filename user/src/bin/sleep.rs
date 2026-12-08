//! Sleep demo: blocks in `sleep_ms(ms)` (the kernel idles or runs other
//! processes meanwhile), then prints `sleep: ok`. `ms` is the optional first
//! argument (`sleep 50`) and defaults to 300.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, puts, sleep_ms};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut ms = 300u64;
    if argc >= 2 {
        let a = unsafe { arg(argv, 1) }.to_bytes();
        let mut v = 0u64;
        let mut ok = !a.is_empty();
        for &c in a {
            if !c.is_ascii_digit() {
                ok = false;
                break;
            }
            v = v.saturating_mul(10).saturating_add((c - b'0') as u64);
        }
        if ok {
            ms = v;
        }
    }
    sleep_ms(ms);
    puts("sleep: ok\n");
    exit(0)
}
