//! `tail [-n N] [-c N] [file]`: print the last N lines (default 10) or last
//! N bytes (`-c N`) of a file or stdin using bounded in-memory rings (no
//! seek, so pipes work).
//!
//! Lines: ring of at most 128 KiB (240 lines of at most 512 bytes); N above
//! that is rejected with `tail: too large -n`. Bytes: bounded 64 KiB ring;
//! N above that is rejected with `tail: too large -c`. The final newline
//! state is preserved.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, exit, open_cstr, parse_num, read, report, stat, write_all, Stat, KIND_DIR,
    O_RDONLY, STDERR_FILENO, STDIN_FILENO,
};

const LINE_MAX: usize = 512;
const TAIL_RING_BYTES: usize = 128 * 1024;
const TAIL_MAX_N: usize = 240;
const BYTE_MAX: u64 = 64 * 1024;
const _: () = assert!(TAIL_MAX_N * core::mem::size_of::<Line>() <= TAIL_RING_BYTES);

#[derive(Clone, Copy)]
struct Line {
    buf: [u8; LINE_MAX],
    len: usize,
    newline: bool,
}

impl Line {
    fn new() -> Line {
        Line {
            buf: [0u8; LINE_MAX],
            len: 0,
            newline: false,
        }
    }
}

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: tail [-n N] [-c N] [file]\n");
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
            if a == b"-n" && v as usize > TAIL_MAX_N {
                write_all(STDERR_FILENO, b"tail: too large -n\n");
                exit(1);
            }
            if a == b"-c" && v > BYTE_MAX {
                write_all(STDERR_FILENO, b"tail: too large -c\n");
                exit(1);
            }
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
            report("tail", name, "not found");
            exit(1);
        }
        if st.kind == KIND_DIR as u64 {
            report("tail", name, "is a directory");
            exit(1);
        }
        let f = open_cstr(name, O_RDONLY);
        if f < 0 {
            report("tail", name, "cannot open");
            exit(1);
        }
        fd = f as u64;
        close_fd = true;
    }

    let mut ok = true;
    let mut buf = [0u8; 4096];
    if bytes_mode {
        let cap = n as usize;
        let mut ring: Vec<u8> = Vec::with_capacity(cap);
        let mut pos = 0usize;
        let mut filled = 0usize;
        loop {
            let got = read(fd, &mut buf);
            if got < 0 {
                report("tail", input_name, "read error");
                ok = false;
                break;
            }
            if got == 0 {
                break;
            }
            if cap == 0 {
                continue;
            }
            let mut i = 0usize;
            while i < got as usize {
                let b = buf[i];
                if filled < cap {
                    ring.push(b);
                    filled += 1;
                    if filled == cap {
                        pos = 0;
                    }
                } else {
                    ring[pos] = b;
                    pos = (pos + 1) % cap;
                }
                i += 1;
            }
        }
        if close_fd {
            close(fd);
        }
        if ok && filled > 0 {
            let start = if filled < cap { 0 } else { pos };
            let first = &ring[start..];
            if !write_all(1, first) {
                ok = false;
            }
            if ok && start > 0 && !write_all(1, &ring[..start]) {
                ok = false;
            }
        }
        exit(if ok { 0 } else { 1 })
    }

    let n = n as usize;
    let mut ring: Vec<Line> = Vec::with_capacity(n);
    let mut head = 0usize;
    let mut cur = Line::new();
    loop {
        let got = read(fd, &mut buf);
        if got < 0 {
            report("tail", input_name, "read error");
            ok = false;
            break;
        }
        if got == 0 {
            break;
        }
        for &b in &buf[..got as usize] {
            if b == b'\n' {
                cur.newline = true;
                if n > 0 {
                    if ring.len() < n {
                        ring.push(cur);
                    } else {
                        ring[head] = cur;
                        head = (head + 1) % n;
                    }
                }
                cur = Line::new();
            } else if cur.len < LINE_MAX {
                cur.buf[cur.len] = b;
                cur.len += 1;
            }
        }
    }
    if ok && cur.len > 0 {
        cur.newline = false;
        if n > 0 {
            if ring.len() < n {
                ring.push(cur);
            } else {
                ring[head] = cur;
                head = (head + 1) % n;
            }
        }
    }
    if close_fd {
        close(fd);
    }
    if ok && n > 0 {
        let count = ring.len();
        let ordered = count == n;
        for k in 0..count {
            let idx = if ordered { (head + k) % n } else { k };
            let line = &ring[idx];
            if !write_all(1, &line.buf[..line.len]) {
                ok = false;
                break;
            }
            if line.newline && !write_all(1, b"\n") {
                ok = false;
                break;
            }
        }
    }
    exit(if ok { 0 } else { 1 })
}
