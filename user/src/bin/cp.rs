//! `cp <src> <dst>`: copy one file. An existing directory `dst` receives the
//! copy under `src`'s basename; `cp a a` is refused before the destination is
//! opened, so it never truncates the source. Errors print
//! `cp: <path>: <reason>` and exit 1.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::path::Path;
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
    let (Some(sp), Some(mut dp)) = (Path::from_cstr(src), Path::from_cstr(dst)) else {
        report("cp", src, "cannot open");
        exit(1);
    };
    let mut st = Stat { size: 0, kind: 0 };
    if stat(sp.as_cstr(), &mut st) < 0 {
        report("cp", src, "not found");
        exit(1);
    }
    if st.kind == KIND_DIR as u64 {
        report("cp", src, "is a directory");
        exit(1);
    }
    if stat(dp.as_cstr(), &mut st) >= 0 && st.kind == KIND_DIR as u64 {
        let Some(target) = dp.join(sp.basename()) else {
            report("cp", dst, "cannot open");
            exit(1);
        };
        dp = target;
    }
    if sp.same(&dp) {
        report("cp", src, "source and destination are the same file");
        exit(1);
    }
    let from = open_cstr(sp.as_cstr(), O_RDONLY);
    if from < 0 {
        report("cp", src, "cannot open");
        exit(1);
    }
    let to = open_cstr(dp.as_cstr(), O_WRONLY | O_CREAT | O_TRUNC);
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
