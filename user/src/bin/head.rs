//! `head [-n N] [file]`: print the first N lines (default 10) of a file or
//! stdin. Missing final newlines are preserved; `-n 0` prints nothing.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::path::Path;
use ulib::{
    arg, close, exit, open_cstr, parse_num, puts, read, report, stat, write_all, Stat, KIND_DIR,
    O_RDONLY, STDIN_FILENO,
};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut n = 10u64;
    let mut next = 1usize;
    if argc > 1 && unsafe { arg(argv, 1) }.to_bytes() == b"-n" {
        if argc < 3 {
            puts("usage: head [-n N] [file]\n");
            exit(2);
        }
        let Some(v) = parse_num(unsafe { arg(argv, 2) }.to_bytes(), u64::MAX) else {
            puts("usage: head [-n N] [file]\n");
            exit(2);
        };
        n = v;
        next = 3;
    }
    if next < argc && next + 1 != argc {
        puts("usage: head [-n N] [file]\n");
        exit(2);
    }
    let mut fd = STDIN_FILENO;
    let mut close_fd = false;
    let mut input_name = c"stdin";
    if next < argc {
        let name = unsafe { arg(argv, next) };
        input_name = name;
        let Some(path) = Path::from_cstr(name) else {
            report("head", name, "cannot open");
            exit(1);
        };
        let mut st = Stat { size: 0, kind: 0 };
        if stat(path.as_cstr(), &mut st) < 0 {
            report("head", name, "not found");
            exit(1);
        }
        if st.kind == KIND_DIR as u64 {
            report("head", name, "is a directory");
            exit(1);
        }
        fd = open_cstr(path.as_cstr(), O_RDONLY) as u64;
        if (fd as i64) < 0 {
            report("head", name, "cannot open");
            exit(1);
        }
        close_fd = true;
    } else if next != argc {
        puts("usage: head [-n N] [file]\n");
        exit(2);
    }
    let mut buf = [0u8; 4096];
    let mut lines = 0u64;
    let mut ok = true;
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
    if close_fd {
        close(fd);
    }
    exit(if ok { 0 } else { 1 })
}
