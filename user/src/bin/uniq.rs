//! `uniq [file]`: filter adjacent duplicate lines from `file` or stdin.
//!
//! Streaming: a line is kept in a 4096-byte buffer (including its trailing
//! `\n` if present) and compared byte-for-byte with the previous kept line;
//! only the first line of each run is written to stdout. A line longer than
//! 4096 bytes prints `uniq: line too long` on stderr and exits 1. A final
//! line without a newline is kept as-is (no newline is added). A missing file
//! prints `uniq: <file>: not found`, a directory `uniq: <file>: is a
//! directory`, open/read failures similarly, all on stderr, exit 1. Bad usage
//! exits 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, read, stat, write_all, Stat, KIND_DIR, O_RDONLY, STDERR_FILENO,
    STDIN_FILENO, STDOUT_FILENO,
};

const LINE_MAX: usize = 4096;

fn error(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"uniq: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, msg);
}

fn open_input(f: &CStr) -> (u64, bool) {
    let mut st = Stat { size: 0, kind: 0 };
    if stat(f, &mut st) < 0 {
        error(f.to_bytes(), b": not found\n");
        exit(1);
    }
    if st.kind == KIND_DIR as u64 {
        error(f.to_bytes(), b": is a directory\n");
        exit(1);
    }
    let fd = open_cstr(f, O_RDONLY);
    if fd < 0 {
        error(f.to_bytes(), b": cannot open\n");
        exit(1);
    }
    (fd as u64, true)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc > 2 {
        write_all(STDERR_FILENO, b"usage: uniq [file]\n");
        exit(2);
    }
    let mut fd = STDIN_FILENO;
    let mut name: &[u8] = b"stdin";
    let mut close_fd = false;
    if argc == 2 {
        let f = unsafe { arg(argv, 1) };
        if f.to_bytes() != b"-" {
            name = f.to_bytes();
            let (ofd, oc) = open_input(f);
            fd = ofd;
            close_fd = oc;
        }
    }

    let mut prev = [0u8; LINE_MAX];
    let mut prev_len = 0usize;
    let mut has_prev = false;
    let mut cur = [0u8; LINE_MAX];
    let mut cur_len = 0usize;
    let mut buf = [0u8; 4096];
    let mut status = 0u64;

    loop {
        let n = read(fd, &mut buf);
        if n < 0 {
            error(name, b": read error\n");
            status = 1;
            break;
        }
        if n == 0 {
            break;
        }
        let mut i = 0usize;
        while i < n as usize {
            let b = buf[i];
            if cur_len == LINE_MAX {
                error(name, b": line too long\n");
                if close_fd {
                    close(fd);
                }
                exit(1);
            }
            cur[cur_len] = b;
            cur_len += 1;
            if b == b'\n' {
                if !has_prev {
                    prev[..cur_len].copy_from_slice(&cur[..cur_len]);
                    prev_len = cur_len;
                    has_prev = true;
                } else if prev[..prev_len] != cur[..cur_len] {
                    if !write_all(STDOUT_FILENO, &prev[..prev_len]) {
                        if close_fd {
                            close(fd);
                        }
                        exit(1);
                    }
                    prev[..cur_len].copy_from_slice(&cur[..cur_len]);
                    prev_len = cur_len;
                }
                cur_len = 0;
            }
            i += 1;
        }
    }
    if cur_len > 0 {
        if !has_prev {
            prev[..cur_len].copy_from_slice(&cur[..cur_len]);
            prev_len = cur_len;
            has_prev = true;
        } else if prev[..prev_len] != cur[..cur_len] {
            if !write_all(STDOUT_FILENO, &prev[..prev_len]) {
                status = 1;
                has_prev = false;
            }
            if has_prev {
                prev[..cur_len].copy_from_slice(&cur[..cur_len]);
                prev_len = cur_len;
            }
        }
    }
    if has_prev && status == 0 && !write_all(STDOUT_FILENO, &prev[..prev_len]) {
        status = 1;
    }
    if close_fd {
        close(fd);
    }
    exit(status)
}
