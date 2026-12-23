//! `printf FORMAT [ARGS...]`: format and print. The shared engine lives in
//! `ulib::printf` (the shell builtin and awk use the same code):
//! `%s %c %d %i %u %x %X %%` plus the escapes `\n \t \r \\` in FORMAT only.
//! No width, precision or flags (documented limit). A non-numeric argument
//! for a numeric conversion is an error (`printf: invalid number`, exit 1);
//! an unknown conversion is `printf: bad conversion` (exit 1); missing
//! arguments expand empty/0, extra arguments are ignored. Exit 0 on success,
//! 1 on an I/O error, usage 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, write_all, STDOUT_FILENO};

fn usage() -> ! {
    ulib::puts("usage: printf FORMAT [ARGS...]\n");
    exit(2)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        usage();
    }
    let fmt = unsafe { arg(argv, 1) }.to_bytes();
    // The engine consumes args left to right; one pass (no format re-use).
    let mut args: [&[u8]; 15] = [&b""[..]; 15];
    let mut na = 0usize;
    let mut i = 2usize;
    while i < argc && na < args.len() {
        args[na] = unsafe { arg(argv, i) }.to_bytes();
        na += 1;
        i += 1;
    }
    let mut ok = true;
    let r = ulib::printf::format_write(fmt, &args[..na], &mut |chunk| {
        if !write_all(STDOUT_FILENO, chunk) {
            ok = false;
        }
    });
    match r {
        Ok(()) => exit(if ok { 0 } else { 1 }),
        Err(ulib::printf::PrintfError::InvalidNumber) => {
            ulib::puts("printf: invalid number\n");
            exit(1)
        }
        Err(_) => {
            ulib::puts("printf: bad conversion\n");
            exit(1)
        }
    }
}
