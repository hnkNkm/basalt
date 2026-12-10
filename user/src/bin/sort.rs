//! `sort [file]`: stable byte-wise sort of the input lines (no options).
//! Input is bounded to 64 KiB/1024 lines; larger input prints `sort: too
//! large` and exits 1. The final-newline state and duplicate lines are
//! preserved.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::alloc::vec::Vec;
use ulib::path::Path;
use ulib::{
    arg, close, exit, open_cstr, puts, read, report, stat, write_all, Stat, KIND_DIR, O_RDONLY,
    STDIN_FILENO,
};

const SORT_MAX: usize = 64 * 1024;
const SORT_LINES: usize = 1024;

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc > 2 {
        puts("usage: sort [file]\n");
        exit(2);
    }
    let mut fd = STDIN_FILENO;
    let mut close_fd = false;
    let mut input_name = c"stdin";
    if argc == 2 {
        let name = unsafe { arg(argv, 1) };
        input_name = name;
        let Some(path) = Path::from_cstr(name) else {
            report("sort", name, "cannot open");
            exit(1);
        };
        let mut st = Stat { size: 0, kind: 0 };
        if stat(path.as_cstr(), &mut st) < 0 {
            report("sort", name, "not found");
            exit(1);
        }
        if st.kind == KIND_DIR as u64 {
            report("sort", name, "is a directory");
            exit(1);
        }
        fd = open_cstr(path.as_cstr(), O_RDONLY) as u64;
        if (fd as i64) < 0 {
            report("sort", name, "cannot open");
            exit(1);
        }
        close_fd = true;
    }

    let mut data: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    let mut ok = true;
    loop {
        let got = read(fd, &mut buf);
        if got < 0 {
            report("sort", input_name, "read error");
            ok = false;
            break;
        }
        if got == 0 {
            break;
        }
        if data.len() + got as usize > SORT_MAX {
            puts("sort: too large\n");
            ok = false;
            break;
        }
        data.extend_from_slice(&buf[..got as usize]);
    }
    if close_fd {
        close(fd);
    }
    if !ok {
        exit(1);
    }

    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' {
            lines.push((start, i - start));
            start = i + 1;
            if lines.len() > SORT_LINES {
                puts("sort: too large\n");
                exit(1);
            }
        }
    }
    if start < data.len() {
        lines.push((start, data.len() - start));
        if lines.len() > SORT_LINES {
            puts("sort: too large\n");
            exit(1);
        }
    }
    let final_newline = data.last() == Some(&b'\n');

    // Stable insertion sort: equal lines are identical, and this avoids the
    // temporary allocation of `slice::sort_by` (the input is bounded anyway).
    for i in 1..lines.len() {
        let mut j = i;
        while j > 0 {
            let a = &data[lines[j - 1].0..lines[j - 1].0 + lines[j - 1].1];
            let b = &data[lines[j].0..lines[j].0 + lines[j].1];
            if a <= b {
                break;
            }
            lines.swap(j - 1, j);
            j -= 1;
        }
    }

    let last = lines.len().saturating_sub(1);
    for (i, &(off, len)) in lines.iter().enumerate() {
        if !write_all(1, &data[off..off + len]) {
            ok = false;
            break;
        }
        if (i < last || final_newline) && !write_all(1, b"\n") {
            ok = false;
            break;
        }
    }
    exit(if ok { 0 } else { 1 })
}
