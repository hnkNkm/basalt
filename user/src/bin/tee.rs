//! `tee [-a] [file...]`: copy stdin to stdout and to each file.
//!
//! Input is read in 4 KiB chunks and every chunk is written to stdout and to
//! all opened files. Without `-a` each file is created/truncated
//! (`O_WRONLY | O_CREAT | O_TRUNC`); with `-a` it is created/appended
//! (`O_WRONLY | O_CREAT | O_APPEND`). A file argument of `-` is skipped
//! (stdout already receives the stream). A file that cannot be opened prints
//! `tee: <file>: cannot open` on stderr and is ignored; a write failure prints
//! `tee: <file>: write error` and stops writes to that file; the other outputs
//! continue and the exit status is 1. A stdin read error prints
//! `tee: stdin: read error` on stderr and exits 1. At most 63 files are
//! opened (extra arguments print `tee: too many files` and set exit 1); bad
//! usage exits 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, read, write_all, O_APPEND, O_CREAT, O_TRUNC, O_WRONLY,
    STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
};

const MAX_FILES: usize = 63;

fn error(path: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"tee: ");
    write_all(STDERR_FILENO, path);
    write_all(STDERR_FILENO, msg);
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut append = false;
    let mut first = 1usize;
    if argc > 1 && unsafe { arg(argv, 1) }.to_bytes() == b"-a" {
        append = true;
        first = 2;
    }
    let mut fds = [-1i64; MAX_FILES];
    let mut idxs = [0usize; MAX_FILES];
    let mut n_out = 0usize;
    let mut status = 0u64;
    let flags = if append {
        O_WRONLY | O_CREAT | O_APPEND
    } else {
        O_WRONLY | O_CREAT | O_TRUNC
    };
    let mut i = first;
    while i < argc {
        let p = unsafe { arg(argv, i) };
        if p.to_bytes() != b"-" {
            if n_out >= MAX_FILES {
                error(p.to_bytes(), b": too many files\n");
                status = 1;
            } else {
                let fd = open_cstr(p, flags);
                if fd < 0 {
                    error(p.to_bytes(), b": cannot open\n");
                    status = 1;
                } else {
                    fds[n_out] = fd;
                    idxs[n_out] = i;
                    n_out += 1;
                }
            }
        }
        i += 1;
    }

    let mut buf = [0u8; 4096];
    loop {
        let n = read(STDIN_FILENO, &mut buf);
        if n < 0 {
            error(b"stdin", b": read error\n");
            status = 1;
            break;
        }
        if n == 0 {
            break;
        }
        let chunk = &buf[..n as usize];
        if !write_all(STDOUT_FILENO, chunk) {
            status = 1;
        }
        let mut k = 0;
        while k < n_out {
            let fd = fds[k];
            if fd >= 0 && !write_all(fd as u64, chunk) {
                let name = unsafe { arg(argv, idxs[k]) };
                error(name.to_bytes(), b": write error\n");
                status = 1;
                close(fd as u64);
                fds[k] = -1;
            }
            k += 1;
        }
    }

    let mut k = 0;
    while k < n_out {
        if fds[k] >= 0 && close(fds[k] as u64) < 0 {
            let name: &CStr = unsafe { arg(argv, idxs[k]) };
            error(name.to_bytes(), b": write error\n");
            status = 1;
        }
        k += 1;
    }
    exit(status)
}
