//! Teardown-flush check: `wrnc [file text]` (default `wrnc.txt` / `teardown`)
//! opens `file` for writing, writes `text` plus a newline and exits WITHOUT
//! closing the descriptor. The kernel must still write the data to disk when
//! it tears the process down.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, open_cstr, report, write, O_CREAT, O_TRUNC, O_WRONLY};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let (file, text) = if argc >= 3 {
        (unsafe { arg(argv, 1) }, unsafe { arg(argv, 2) }.to_bytes())
    } else {
        (c"wrnc.txt", &b"teardown"[..])
    };
    let fd = open_cstr(file, O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        report("wrnc", file, "cannot open");
        exit(1);
    }
    if write(fd as u64, text) < 0 || write(fd as u64, b"\n") < 0 {
        report("wrnc", file, "write error");
        exit(1);
    }
    exit(0) // no close: the kernel flushes at teardown
}
