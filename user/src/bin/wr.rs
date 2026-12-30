//! `wr [-a] <file> <words...>`: write the words, joined by single spaces and
//! followed by a newline, to `<file>` (created if missing). Without `-a` the
//! file is truncated first; with `-a` the line is appended. Errors print
//! `wr: <file>: <reason>` and exit 1.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, hold_mark, open_cstr, puts, report, write, O_APPEND, O_CREAT, O_TRUNC,
    O_WRONLY,
};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut first = 1;
    let mut append = false;
    if argc > 1 && unsafe { arg(argv, 1) }.to_bytes() == b"-a" {
        append = true;
        first = 2;
    }
    if first >= argc {
        puts("usage: wr [-a] <file> <words...>\n");
        exit(2);
    }
    let file = unsafe { arg(argv, first) };
    let mode = if append { O_APPEND } else { O_TRUNC };
    let fd = open_cstr(file, O_WRONLY | O_CREAT | mode);
    if fd < 0 {
        report("wr", file, "cannot open");
        exit(1);
    }
    let fd = fd as u64;
    let mut ok = true;
    let mut i = first + 1;
    while i < argc {
        if i > first + 1 && write(fd, b" ") < 0 {
            ok = false;
        }
        if write(fd, unsafe { arg(argv, i) }.to_bytes()) < 0 {
            ok = false;
        }
        i += 1;
    }
    if write(fd, b"\n") < 0 {
        ok = false;
    }
    if ok {
        hold_mark("wr: written");
    }
    if close(fd) < 0 {
        ok = false;
    }
    if ok {
        hold_mark("wr: closed");
    }
    if !ok {
        report("wr", file, "write error");
        exit(1);
    }
    exit(0)
}
