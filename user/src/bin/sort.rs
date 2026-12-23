//! `sort [-r] [-n] [-u] [file]`: stable line sort of stdin or a file.
//!
//! Options (combinable, e.g. `-rn`): `-r` reverse order, `-n` numeric
//! comparison (leading blanks, optional sign, decimal digits; non-numeric
//! lines compare as 0, ties fall back to byte comparison), `-u` remove
//! duplicate adjacent lines (exact byte equality after sorting). Default is
//! stable byte-wise order. Input is bounded to 64 KiB/1024 lines; larger
//! input prints `sort: too large` and exits 1. The final-newline state and
//! duplicate lines (without -u) are preserved. Missing files print
//! `sort: <f>: not found`; bad usage exits 2.

#![no_std]
#![no_main]

use core::cmp::Ordering;
use core::ffi::c_char;
use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, exit, open_cstr, puts, read, report, stat, write_all, Stat, KIND_DIR, O_RDONLY,
    STDERR_FILENO, STDIN_FILENO,
};

const SORT_MAX: usize = 64 * 1024;
const SORT_LINES: usize = 1024;

fn numeric_key(line: &[u8]) -> i64 {
    let mut i = 0usize;
    while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
        i += 1;
    }
    let mut neg = false;
    if i < line.len() && (line[i] == b'+' || line[i] == b'-') {
        neg = line[i] == b'-';
        i += 1;
    }
    let mut v: i64 = 0;
    let mut any = false;
    while i < line.len() && line[i].is_ascii_digit() {
        any = true;
        v = v.saturating_mul(10).saturating_add((line[i] - b'0') as i64);
        i += 1;
    }
    if !any {
        return 0;
    }
    if neg {
        v.saturating_neg()
    } else {
        v
    }
}

fn cmp_lines(a: &[u8], b: &[u8], numeric: bool) -> Ordering {
    if numeric {
        let na = numeric_key(a);
        let nb = numeric_key(b);
        if na != nb {
            return na.cmp(&nb);
        }
    }
    a.cmp(b)
}

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: sort [-r] [-n] [-u] [file]\n");
    exit(2)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut reverse = false;
    let mut numeric = false;
    let mut unique = false;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"--" {
            i += 1;
            break;
        }
        if a.len() > 1 && a[0] == b'-' && a != b"-" {
            let mut k = 1usize;
            while k < a.len() {
                match a[k] {
                    b'r' => reverse = true,
                    b'n' => numeric = true,
                    b'u' => unique = true,
                    _ => usage(),
                }
                k += 1;
            }
            i += 1;
        } else {
            break;
        }
    }
    if argc - i > 1 {
        usage();
    }
    let mut fd = STDIN_FILENO;
    let mut close_fd = false;
    let mut input_name = c"stdin";
    if i < argc {
        let name = unsafe { arg(argv, i) };
        if name.to_bytes() == b"-" {
            input_name = c"stdin";
        } else {
            input_name = name;
            let mut st = Stat { size: 0, kind: 0 };
            if stat(name, &mut st) < 0 {
                report("sort", name, "not found");
                exit(1);
            }
            if st.kind == KIND_DIR as u64 {
                report("sort", name, "is a directory");
                exit(1);
            }
            let f = open_cstr(name, O_RDONLY);
            if f < 0 {
                report("sort", name, "cannot open");
                exit(1);
            }
            fd = f as u64;
            close_fd = true;
        }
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
    for (idx, &b) in data.iter().enumerate() {
        if b == b'\n' {
            lines.push((start, idx - start));
            start = idx + 1;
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

    // Stable insertion sort (bounded input; avoids extra allocations).
    for idx in 1..lines.len() {
        let mut j = idx;
        while j > 0 {
            let a = &data[lines[j - 1].0..lines[j - 1].0 + lines[j - 1].1];
            let b = &data[lines[j].0..lines[j].0 + lines[j].1];
            let ord = cmp_lines(a, b, numeric);
            let swap = if reverse {
                ord == Ordering::Less
            } else {
                ord == Ordering::Greater
            };
            if !swap {
                break;
            }
            lines.swap(j - 1, j);
            j -= 1;
        }
    }

    let mut prev: Option<(usize, usize)> = None;
    let mut emitted = 0usize;
    let mut total = lines.len();
    if unique {
        // Count unique lines first so the final-newline decision matches the
        // old behavior only on the emitted set (we still print one newline
        // between emitted lines, plus the input's final newline state).
        total = 0;
        let mut k = 0usize;
        while k < lines.len() {
            let (off, len) = lines[k];
            let same = match prev {
                Some((po, pl)) => pl == len && data[po..po + pl] == data[off..off + len],
                None => false,
            };
            if !same {
                total += 1;
                prev = Some((off, len));
            }
            k += 1;
        }
        prev = None;
    }
    for &(off, len) in lines.iter() {
        let line = &data[off..off + len];
        if unique {
            let same = match prev {
                Some((po, pl)) => pl == len && &data[po..po + pl] == line,
                None => false,
            };
            if same {
                continue;
            }
            prev = Some((off, len));
        }
        if !write_all(1, line) {
            ok = false;
            break;
        }
        let is_last_emitted = emitted + 1 == total;
        if (!is_last_emitted || final_newline) && !write_all(1, b"\n") {
            ok = false;
            break;
        }
        emitted += 1;
    }
    exit(if ok { 0 } else { 1 })
}
