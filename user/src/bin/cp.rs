//! `cp <src> <dst>`: copy one file (`dst` is created or truncated). Errors
//! print `cp: <path>: <reason>` and exit 1.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, open_cstr, puts, read, report, stat, write, Stat, KIND_DIR, O_CREAT,
    O_RDONLY, O_TRUNC, O_WRONLY,
};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc != 3 {
        puts("usage: cp <src> <dst>\n");
        exit(2);
    }
    let src = unsafe { arg(argv, 1) };
    let dst = unsafe { arg(argv, 2) };
    let mut st = Stat { size: 0, kind: 0 };
    if stat(src, &mut st) < 0 {
        report("cp", src, "not found");
        exit(1);
    }
    if st.kind == KIND_DIR as u64 {
        report("cp", src, "is a directory");
        exit(1);
    }
    let from = open_cstr(src, O_RDONLY);
    if from < 0 {
        report("cp", src, "cannot open");
        exit(1);
    }
    let to = open_cstr(dst, O_WRONLY | O_CREAT | O_TRUNC);
    if to < 0 {
        report("cp", dst, "cannot open");
        exit(1);
    }
    let (from, to) = (from as u64, to as u64);
    let mut buf = [0u8; 4096];
    let mut ok = true;
    loop {
        let n = read(from, &mut buf);
        if n < 0 {
            report("cp", src, "read error");
            ok = false;
            break;
        }
        if n == 0 {
            break;
        }
        if write(to, &buf[..n as usize]) != n {
            report("cp", dst, "write error");
            ok = false;
            break;
        }
    }
    close(from);
    if close(to) < 0 && ok {
        report("cp", dst, "write error");
        ok = false;
    }
    exit(if ok { 0 } else { 1 })
}
