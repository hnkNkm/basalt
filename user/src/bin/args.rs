//! argv demo: prints `args: pid=N argc=M`, then each `argv[i]` on its own
//! line, and exits with status 7 (so a parent's `wait` can check the status).

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, getpid, Line};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    Line::new()
        .str("args: pid=")
        .num(getpid() as u64)
        .str(" argc=")
        .num(argc as u64)
        .str("\n")
        .flush();
    let mut i = 0;
    while i < argc {
        let a = unsafe { arg(argv, i) };
        // One write per line keeps each argument contiguous.
        let mut line = Line::new();
        line.bytes(a.to_bytes()).str("\n").flush();
        i += 1;
    }
    exit(7)
}
