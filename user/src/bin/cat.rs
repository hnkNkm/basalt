//! `cat <file>...`: copy each file to stdout with an `open`/`read`/`write`
//! loop. A missing file prints `cat: <f>: not found`, a directory
//! `cat: <f>: is a directory`; either way `cat` goes on with the remaining
//! files and exits 1 at the end.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, read, stat, write, write_all, Stat, KIND_DIR, O_RDONLY,
    STDOUT_FILENO,
};

fn error(file: &CStr, msg: &[u8]) {
    write(STDOUT_FILENO, b"cat: ");
    write(STDOUT_FILENO, file.to_bytes());
    write(STDOUT_FILENO, msg);
}

/// Copy `file` to stdout; false (after printing a message) on failure.
fn cat_one(file: &CStr) -> bool {
    let mut st = Stat { size: 0, kind: 0 };
    if stat(file, &mut st) < 0 {
        error(file, b": not found\n");
        return false;
    }
    if st.kind == KIND_DIR as u64 {
        error(file, b": is a directory\n");
        return false;
    }
    let fd = open_cstr(file, O_RDONLY);
    if fd < 0 {
        error(file, b": cannot open\n");
        return false;
    }
    let mut buf = [0u8; 1024];
    let mut ok = true;
    loop {
        let n = read(fd as u64, &mut buf);
        if n < 0 {
            error(file, b": read error\n");
            ok = false;
            break;
        }
        if n == 0 {
            break;
        }
        if !write_all(STDOUT_FILENO, &buf[..n as usize]) {
            ok = false;
            break;
        }
    }
    close(fd as u64);
    ok
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        write(STDOUT_FILENO, b"usage: cat <file>...\n");
        exit(1);
    }
    let mut status = 0;
    let mut i = 1;
    while i < argc {
        if !cat_one(unsafe { arg(argv, i) }) {
            status = 1;
        }
        i += 1;
    }
    exit(status)
}
