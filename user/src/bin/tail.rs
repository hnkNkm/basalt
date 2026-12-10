//! `tail [-n N] [file]`: print the last N lines (default 10) of a file or
//! stdin using a bounded in-memory ring (no seek, so pipes work). The ring is
//! at most 128 KiB (240 lines of at most 512 bytes); N above that is rejected
//! with `tail: too large -n`. The final newline state is preserved.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, exit, open_cstr, parse_num, puts, read, report, stat, write_all, Stat, KIND_DIR,
    O_RDONLY, STDIN_FILENO,
};

const LINE_MAX: usize = 512;
const TAIL_RING_BYTES: usize = 128 * 1024;
const TAIL_MAX_N: usize = 240;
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

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut n = 10usize;
    let mut next = 1usize;
    if argc > 1 && unsafe { arg(argv, 1) }.to_bytes() == b"-n" {
        if argc < 3 {
            puts("usage: tail [-n N] [file]\n");
            exit(2);
        }
        let Some(v) = parse_num(unsafe { arg(argv, 2) }.to_bytes(), usize::MAX as u64) else {
            puts("usage: tail [-n N] [file]\n");
            exit(2);
        };
        n = v as usize;
        if n > TAIL_MAX_N {
            puts("tail: too large -n\n");
            exit(1);
        }
        next = 3;
    }
    if next < argc && next + 1 != argc {
        puts("usage: tail [-n N] [file]\n");
        exit(2);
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
        fd = open_cstr(name, O_RDONLY) as u64;
        if (fd as i64) < 0 {
            report("tail", name, "cannot open");
            exit(1);
        }
        close_fd = true;
    } else if next != argc {
        puts("usage: tail [-n N] [file]\n");
        exit(2);
    }

    let mut ring: Vec<Line> = Vec::with_capacity(n);
    let mut head = 0usize;
    let mut cur = Line::new();
    let mut buf = [0u8; 4096];
    let mut ok = true;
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
