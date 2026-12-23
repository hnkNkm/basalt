//! `head [-n N] [-c N] [file]`: print the first N lines (default 10) or the
//! first N bytes (`-c N`) of a file or stdin. Missing final newlines are
//! preserved; N=0 prints nothing.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, open_cstr, parse_num, read, report, stat, write_all, Stat, KIND_DIR,
    O_RDONLY, STDERR_FILENO, STDIN_FILENO,
};

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: head [-n N] [-c N] [file]\n");
    exit(2)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut n = 10u64;
    let mut bytes_mode = false;
    let mut next = 1usize;
    while next < argc {
        let a = unsafe { arg(argv, next) }.to_bytes();
        if a == b"-n" || a == b"-c" {
            if next + 1 >= argc {
                usage();
            }
            let Some(v) = parse_num(unsafe { arg(argv, next + 1) }.to_bytes(), u64::MAX) else {
                usage();
            };
            n = v;
            bytes_mode = a == b"-c";
            next += 2;
        } else {
            break;
        }
    }
    if next < argc && next + 1 != argc {
        usage();
    }
    let mut fd = STDIN_FILENO;
    let mut close_fd = false;
    let mut input_name = c"stdin";
    if next < argc {
        let name = unsafe { arg(argv, next) };
        input_name = name;
        let mut st = Stat { size: 0, kind: 0 };
        if stat(name, &mut st) < 0 {
            report("head", name, "not found");
            exit(1);
        }
        if st.kind == KIND_DIR as u64 {
            report("head", name, "is a directory");
            exit(1);
        }
        let f = open_cstr(name, O_RDONLY);
        if f < 0 {
            report("head", name, "cannot open");
            exit(1);
        }
        fd = f as u64;
        close_fd = true;
    }
    let mut buf = [0u8; 4096];
    let mut ok = true;
    if bytes_mode {
        let mut remaining = n;
        while remaining > 0 {
            let got = read(fd, &mut buf);
            if got < 0 {
                report("head", input_name, "read error");
                ok = false;
                break;
            }
            if got == 0 {
                break;
            }
            let take = (got as u64).min(remaining) as usize;
            if !write_all(1, &buf[..take]) {
                ok = false;
                break;
            }
            remaining -= take as u64;
            if take < got as usize {
                break;
            }
        }
    } else {
        let mut lines = 0u64;
        loop {
            if n == 0 {
                break;
            }
            let got = read(fd, &mut buf);
            if got < 0 {
                report("head", input_name, "read error");
                ok = false;
                break;
            }
            if got == 0 {
                break;
            }
            let mut end = got as usize;
            let mut done = false;
            for (i, &b) in buf[..end].iter().enumerate() {
                if b == b'\n' {
                    lines += 1;
                    if lines == n {
                        end = i + 1;
                        done = true;
                        break;
                    }
                }
            }
            if !write_all(1, &buf[..end]) {
                ok = false;
                break;
            }
            if done {
                break;
            }
        }
    }
    if close_fd {
        close(fd);
    }
    exit(if ok { 0 } else { 1 })
}
