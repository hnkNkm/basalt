//! `ps`: list live processes from `/proc/ps`.
//!
//! Reads `/proc/ps` (format `pid N ppid N pgid N state S cpu C|- name ?`)
//! and prints a table with the header
//! `PID PPID PGID STATE CPU NAME` (PID, PPID, PGID right-aligned in 5/5/5
//! columns, STATE left in 5, CPU right in 3, then NAME). The key/value pairs
//! are parsed from each line; any missing field (including NAME, which procfs
//! currently always reports as `?`) prints as `?`. Lines are bounded by a
//! 4 KiB read buffer. A failed open/read of `/proc/ps` prints
//! `ps: /proc/ps: cannot read` on stderr and exits 1; success exits 0.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{close, exit, open_cstr, read, write_all, Line, O_RDONLY, STDERR_FILENO, STDOUT_FILENO};

fn pad_left(l: &mut Line, s: &[u8], w: usize) {
    let mut p = w.saturating_sub(s.len());
    while p > 0 {
        l.str(" ");
        p -= 1;
    }
    l.bytes(s);
}

fn pad_right(l: &mut Line, s: &[u8], w: usize) {
    l.bytes(s);
    let mut p = w.saturating_sub(s.len());
    while p > 0 {
        l.str(" ");
        p -= 1;
    }
}

fn split_tokens<'a>(line: &'a [u8], out: &mut [&'a [u8]]) -> usize {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < line.len() {
        while i < line.len() && (line[i] == b' ' || line[i] == b'\t' || line[i] == b'\r') {
            i += 1;
        }
        if i >= line.len() {
            break;
        }
        let s = i;
        while i < line.len() && line[i] != b' ' && line[i] != b'\t' && line[i] != b'\r' {
            i += 1;
        }
        if n < out.len() {
            out[n] = &line[s..i];
            n += 1;
        }
    }
    n
}

fn print_row(pid: &[u8], ppid: &[u8], pgid: &[u8], state: &[u8], cpu: &[u8], name: &[u8]) {
    let mut l = Line::new();
    pad_left(&mut l, pid, 5);
    l.str(" ");
    pad_left(&mut l, ppid, 5);
    l.str(" ");
    pad_left(&mut l, pgid, 5);
    l.str(" ");
    pad_right(&mut l, state, 5);
    l.str(" ");
    pad_left(&mut l, cpu, 3);
    l.str(" ");
    l.bytes(name);
    l.str("\n").flush();
}

fn parse_line(line: &[u8]) {
    let empty: &[u8] = b"";
    let mut toks: [&[u8]; 16] = [empty; 16];
    let nt = split_tokens(line, &mut toks);
    let mut pid: &[u8] = b"?";
    let mut ppid: &[u8] = b"?";
    let mut pgid: &[u8] = b"?";
    let mut state: &[u8] = b"?";
    let mut cpu: &[u8] = b"?";
    let mut name: &[u8] = b"?";
    let q: &[u8] = b"?";
    let mut t = 0usize;
    while t < nt {
        let key = toks[t];
        let val: &[u8] = if t + 1 < nt { toks[t + 1] } else { q };
        if key == b"pid" {
            pid = val;
        } else if key == b"ppid" {
            ppid = val;
        } else if key == b"pgid" {
            pgid = val;
        } else if key == b"state" {
            state = val;
        } else if key == b"cpu" {
            cpu = val;
        } else if key == b"name" {
            name = val;
        }
        t += 1;
    }
    print_row(pid, ppid, pgid, state, cpu, name);
}

fn fail() -> ! {
    write_all(STDERR_FILENO, b"ps: /proc/ps: cannot read\n");
    exit(1)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(_argc: usize, _argv: *const *const c_char) -> ! {
    let fd = open_cstr(c"/proc/ps", O_RDONLY);
    if fd < 0 {
        fail();
    }
    let fd = fd as u64;
    let mut data = [0u8; 4096];
    let mut len = 0usize;
    loop {
        if len == data.len() {
            break;
        }
        let n = read(fd, &mut data[len..]);
        if n < 0 {
            close(fd);
            fail();
        }
        if n == 0 {
            break;
        }
        len += n as usize;
    }
    close(fd);

    write_all(STDOUT_FILENO, b"  PID  PPID  PGID STATE CPU NAME\n");
    let mut start = 0usize;
    let mut i = 0usize;
    while i <= len {
        if i == len || data[i] == b'\n' {
            if i > start {
                parse_line(&data[start..i]);
            }
            start = i + 1;
        }
        i += 1;
    }
    exit(0)
}
