//! `yes [STRING...]`: write the arguments joined by single spaces (default
//! `y`) followed by a newline, forever. The line is built once in a fixed
//! 4 KiB buffer (`yes: line too long`, exit 1); output stops with exit 1 if a
//! write fails (the default SIGPIPE disposition terminates the process with
//! status 141 when the reader closes the pipe).

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, write_all, STDERR_FILENO, STDOUT_FILENO};

const LINE_MAX: usize = 4096;

fn too_long() -> ! {
    write_all(STDERR_FILENO, b"yes: line too long\n");
    exit(1)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut line = [0u8; LINE_MAX];
    let mut n = 0usize;
    if argc == 1 {
        line[0] = b'y';
        line[1] = b'\n';
        n = 2;
    } else {
        let mut i = 1usize;
        while i < argc {
            if i > 1 {
                if n >= LINE_MAX - 1 {
                    too_long();
                }
                line[n] = b' ';
                n += 1;
            }
            let a = unsafe { arg(argv, i) }.to_bytes();
            if n + a.len() >= LINE_MAX {
                too_long();
            }
            line[n..n + a.len()].copy_from_slice(a);
            n += a.len();
            i += 1;
        }
        line[n] = b'\n';
        n += 1;
    }
    loop {
        if !write_all(STDOUT_FILENO, &line[..n]) {
            exit(1);
        }
    }
}
