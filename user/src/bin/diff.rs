//! `diff file1 file2`: normal-format line diff of two files.
//!
//! Reads both files into bounded `Vec<u8>` buffers (at most 64 KiB each and
//! 512 lines each; larger input fails with `diff: <file>: file too large` or
//! `diff: <file>: too many lines`). Lines are split on `\n` (a final line
//! without `\n` is still a line; no `\ No newline at end of file` marker is
//! printed). An LCS dynamic-programming table (`Vec<u16>`, at most
//! 513 x 513 entries, about 0.51 MiB transient while diff runs) yields a
//! deterministic normal diff:
//! `NaM` append, `NdM` delete, `NcM` change (1-based line ranges) followed by
//! `< ` lines from file1 and `> ` lines from file2. No unified/context
//! output and no options are supported. Exit status: 0 identical, 1 differ,
//! 2 error (bad usage, `diff: <file>: not found` / `is a directory` /
//! `cannot open` / `read error` / `file too large` / `too many lines` on
//! stderr). A write error on stdout exits 1.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, exit, open_cstr, read, stat, write_all, Line, Stat, KIND_DIR, O_RDONLY,
    STDERR_FILENO, STDOUT_FILENO,
};

const MAX_BYTES: usize = 64 * 1024;
const MAX_LINES: usize = 512;

fn error(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"diff: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn load(name: &CStr) -> Vec<u8> {
    let nb = name.to_bytes();
    let mut st = Stat { size: 0, kind: 0 };
    if stat(name, &mut st) < 0 {
        error(nb, b"not found");
        exit(2);
    }
    if st.kind == KIND_DIR as u64 {
        error(nb, b"is a directory");
        exit(2);
    }
    let fd = open_cstr(name, O_RDONLY);
    if fd < 0 {
        error(nb, b"cannot open");
        exit(2);
    }
    let fd = fd as u64;
    let mut data: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n < 0 {
            close(fd);
            error(nb, b"read error");
            exit(2);
        }
        if n == 0 {
            break;
        }
        if data.len() + n as usize > MAX_BYTES {
            close(fd);
            error(nb, b"file too large");
            exit(2);
        }
        let mut i = 0usize;
        while i < n as usize {
            data.push(buf[i]);
            i += 1;
        }
    }
    close(fd);
    data
}

/// Line ranges as (start, end) byte offsets without the newline.
fn split_lines(data: &[u8], name: &[u8]) -> Vec<(usize, usize)> {
    let mut v: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < data.len() {
        if data[i] == b'\n' {
            v.push((start, i));
            start = i + 1;
        }
        i += 1;
    }
    if start < data.len() {
        v.push((start, data.len()));
    }
    if v.len() > MAX_LINES {
        error(name, b"too many lines");
        exit(2);
    }
    v
}

fn eq_line(a: &[u8], ar: (usize, usize), b: &[u8], br: (usize, usize)) -> bool {
    a[ar.0..ar.1] == b[br.0..br.1]
}

fn emit_range(line: &mut Line, lo: usize, hi: usize) {
    // lo/hi are 0-based inclusive indices of lines from one file; print 1-based.
    if lo == hi {
        line.num(lo as u64 + 1);
    } else {
        line.num(lo as u64 + 1).str(",").num(hi as u64 + 1);
    }
}

fn out_line(prefix: &[u8], data: &[u8], range: (usize, usize)) -> bool {
    if !write_all(STDOUT_FILENO, prefix) {
        return false;
    }
    if !write_all(STDOUT_FILENO, &data[range.0..range.1]) {
        return false;
    }
    write_all(STDOUT_FILENO, b"\n")
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc != 3 {
        write_all(STDERR_FILENO, b"usage: diff file1 file2\n");
        exit(2);
    }
    let f1 = unsafe { arg(argv, 1) };
    let f2 = unsafe { arg(argv, 2) };
    let d1 = load(f1);
    let d2 = load(f2);
    let l1 = split_lines(&d1, f1.to_bytes());
    let l2 = split_lines(&d2, f2.to_bytes());
    let n = l1.len();
    let m = l2.len();
    let w = m + 1;
    let mut dp: Vec<u16> = Vec::new();
    let total = (n + 1) * w;
    dp.resize(total, 0);
    let mut i = n;
    while i > 0 {
        i -= 1;
        let mut j = m;
        while j > 0 {
            j -= 1;
            let val = if eq_line(&d1, l1[i], &d2, l2[j]) {
                dp[(i + 1) * w + (j + 1)] + 1
            } else {
                let a = dp[(i + 1) * w + j];
                let b = dp[i * w + (j + 1)];
                if a >= b {
                    a
                } else {
                    b
                }
            };
            dp[i * w + j] = val;
        }
    }

    let mut changed = false;
    let mut ok = true;
    let mut i = 0usize;
    let mut j = 0usize;
    while i < n || j < m {
        if i < n && j < m && eq_line(&d1, l1[i], &d2, l2[j]) {
            i += 1;
            j += 1;
            continue;
        }
        let i0 = i;
        let j0 = j;
        while i < n || j < m {
            if i < n && j < m && eq_line(&d1, l1[i], &d2, l2[j]) {
                break;
            }
            if i < n && (j == m || dp[(i + 1) * w + j] >= dp[i * w + (j + 1)]) {
                i += 1;
            } else {
                j += 1;
            }
        }
        changed = true;
        let del = i > i0;
        let ins = j > j0;
        let mut cmd = Line::new();
        if del && ins {
            emit_range(&mut cmd, i0, i - 1);
            cmd.str("c");
            emit_range(&mut cmd, j0, j - 1);
        } else if del {
            emit_range(&mut cmd, i0, i - 1);
            cmd.str("d").num(j0 as u64);
        } else {
            cmd.num(i0 as u64).str("a");
            emit_range(&mut cmd, j0, j - 1);
        }
        cmd.str("\n");
        if cmd.flush() < 0 {
            ok = false;
            break;
        }
        let mut k = i0;
        while k < i {
            if !out_line(b"< ", &d1, l1[k]) {
                ok = false;
                break;
            }
            k += 1;
        }
        if !ok {
            break;
        }
        let mut k = j0;
        while k < j {
            if !out_line(b"> ", &d2, l2[k]) {
                ok = false;
                break;
            }
            k += 1;
        }
        if !ok {
            break;
        }
    }
    if !ok {
        exit(1)
    }
    exit(if changed { 1 } else { 0 })
}
