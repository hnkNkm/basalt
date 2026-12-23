//! `cut (-d DELIM -f LIST | -c LIST) [file...]`: select fields or UTF-8
//! characters from lines of files or stdin.
//!
//! - `-f LIST` prints 1-based fields separated by `-d DELIM` (a single
//!   UTF-8 scalar; default TAB). A line with no delimiter is printed
//!   unchanged (POSIX). Selected fields are joined with DELIM.
//! - `-c LIST` selects 1-based UTF-8 scalar units (a malformed byte counts
//!   as one unit), concatenated with no separator.
//! - `LIST` is comma-separated `N`, `N-M`, `N-`, `-M` ranges (1-based,
//!   inclusive; at most 16 ranges, overlaps printed once).
//!
//! Lines are buffered up to 8 KiB (`cut: <file>: line too long`, status 1);
//! the final newline state is preserved. Missing files print
//! `cut: <f>: not found` (or `is a directory`/`cannot open`) on stderr and
//! make the exit status 1; bad usage/list exits 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, open_cstr, read, stat, utf8_decode, utf8_unit_len, write_all, Stat, KIND_DIR,
    O_RDONLY, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
};

const LINE_MAX: usize = 8192;
const MAX_RANGES: usize = 16;

fn error(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"cut: ");
    if !name.is_empty() {
        write_all(STDERR_FILENO, name);
        write_all(STDERR_FILENO, b": ");
    }
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn usage() -> ! {
    write_all(
        STDERR_FILENO,
        b"usage: cut (-d DELIM -f LIST | -c LIST) [file...]\n",
    );
    exit(2)
}

#[derive(Clone, Copy)]
struct Range {
    start: u64,
    end: u64,
}

fn parse_list(s: &[u8], out: &mut [Range; MAX_RANGES]) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut n = 0usize;
    for part in s.split(|&b| b == b',') {
        if n >= MAX_RANGES || part.is_empty() {
            return None;
        }
        let parse_u = |b: &[u8]| -> Option<u64> {
            if b.is_empty() {
                return None;
            }
            let mut v = 0u64;
            for &c in b {
                if !c.is_ascii_digit() {
                    return None;
                }
                v = v.checked_mul(10)?.checked_add((c - b'0') as u64)?;
            }
            Some(v)
        };
        let dash = part.iter().position(|&b| b == b'-');
        let (start, end) = match dash {
            None => {
                let v = parse_u(part)?;
                if v == 0 {
                    return None;
                }
                (v, v)
            }
            Some(pos) => {
                let a = &part[..pos];
                let b = &part[pos + 1..];
                if a.is_empty() && b.is_empty() {
                    return None;
                }
                let start = if a.is_empty() { 1 } else { parse_u(a)? };
                let end = if b.is_empty() { u64::MAX } else { parse_u(b)? };
                if start == 0 || end == 0 || end < start {
                    return None;
                }
                (start, end)
            }
        };
        out[n] = Range { start, end };
        n += 1;
    }
    Some(n)
}

fn selected(ranges: &[Range], idx: u64) -> bool {
    let mut i = 0usize;
    while i < ranges.len() {
        if idx >= ranges[i].start && idx <= ranges[i].end {
            return true;
        }
        i += 1;
    }
    false
}

fn write_out(bytes: &[u8]) -> bool {
    write_all(STDOUT_FILENO, bytes)
}

fn find_delim(line: &[u8], delim: &[u8], from: usize) -> Option<usize> {
    if delim.is_empty() {
        return None;
    }
    let mut i = from;
    while i + delim.len() <= line.len() {
        if &line[i..i + delim.len()] == delim {
            return Some(i);
        }
        i += 1;
    }
    None
}

struct Cutter {
    chars: bool,
    delim: [u8; 4],
    delim_len: usize,
    ranges: [Range; MAX_RANGES],
    nranges: usize,
}

impl Cutter {
    fn emit_line(&mut self, line: &[u8], had_nl: bool) -> bool {
        if self.chars {
            let mut i = 0usize;
            let mut idx = 1u64;
            while i < line.len() {
                let step = utf8_unit_len(&line[i..]).max(1);
                let end = (i + step).min(line.len());
                if selected(&self.ranges[..self.nranges], idx) && !write_out(&line[i..end]) {
                    return false;
                }
                i = end;
                idx += 1;
            }
        } else if find_delim(line, &self.delim[..self.delim_len], 0).is_none() {
            if !write_out(line) {
                return false;
            }
        } else {
            let mut pos = 0usize;
            let mut field = 1u64;
            let mut wrote = false;
            loop {
                let end =
                    find_delim(line, &self.delim[..self.delim_len], pos).unwrap_or(line.len());
                if selected(&self.ranges[..self.nranges], field) {
                    if wrote && !write_out(&self.delim[..self.delim_len]) {
                        return false;
                    }
                    if !write_out(&line[pos..end]) {
                        return false;
                    }
                    wrote = true;
                }
                if end >= line.len() {
                    break;
                }
                pos = end + self.delim_len;
                field += 1;
            }
        }
        if had_nl && !write_out(b"\n") {
            return false;
        }
        true
    }
}

fn scan_fd(c: &mut Cutter, fd: u64, name: &[u8], status: &mut u64) {
    let mut line = [0u8; LINE_MAX];
    let mut len = 0usize;
    let mut overlong = false;
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n < 0 {
            error(name, b"read error");
            *status = 1;
            return;
        }
        if n == 0 {
            break;
        }
        let mut i = 0usize;
        while i < n as usize {
            let b = buf[i];
            if b == b'\n' {
                if overlong {
                    error(name, b"line too long");
                    *status = 1;
                    overlong = false;
                } else if !c.emit_line(&line[..len], true) {
                    *status = 1;
                    return;
                }
                len = 0;
            } else if !overlong {
                if len == LINE_MAX {
                    overlong = true;
                } else {
                    line[len] = b;
                    len += 1;
                }
            }
            i += 1;
        }
    }
    if overlong {
        error(name, b"line too long");
        *status = 1;
    } else if len > 0 && !c.emit_line(&line[..len], false) {
        *status = 1;
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut delim = [b'\t', 0, 0, 0];
    let mut delim_len = 1usize;
    let mut list: [u8; 128] = [0; 128];
    let mut list_len = 0usize;
    let mut have_f = false;
    let mut have_c = false;
    let mut have_d = false;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"--" {
            i += 1;
            break;
        }
        if a.len() > 1 && a[0] == b'-' {
            let opt = a[1];
            let val: Option<&[u8]> = if a.len() > 2 {
                Some(&a[2..])
            } else if matches!(opt, b'd' | b'f' | b'c') {
                if i + 1 >= argc {
                    usage();
                }
                i += 1;
                Some(unsafe { arg(argv, i) }.to_bytes())
            } else {
                usage();
            };
            match opt {
                b'd' => {
                    let v = match val {
                        Some(v) => v,
                        None => usage(),
                    };
                    if v.is_empty()
                        || v.len() > 4
                        || utf8_unit_len(v) != v.len()
                        || utf8_decode(v).is_none()
                    {
                        error(b"", b"delimiter must be a single character");
                        exit(2);
                    }
                    delim[..v.len()].copy_from_slice(v);
                    delim_len = v.len();
                    have_d = true;
                }
                b'f' => {
                    let v = match val {
                        Some(v) => v,
                        None => usage(),
                    };
                    if v.len() > list.len() {
                        error(b"", b"bad list");
                        exit(2);
                    }
                    list[..v.len()].copy_from_slice(v);
                    list_len = v.len();
                    have_f = true;
                }
                b'c' => {
                    let v = match val {
                        Some(v) => v,
                        None => usage(),
                    };
                    if v.len() > list.len() {
                        error(b"", b"bad list");
                        exit(2);
                    }
                    list[..v.len()].copy_from_slice(v);
                    list_len = v.len();
                    have_c = true;
                }
                _ => usage(),
            }
            i += 1;
        } else {
            break;
        }
    }
    if (have_f && have_c) || (!have_f && !have_c) || (have_c && have_d) {
        usage();
    }
    let chars = have_c;
    let mut ranges = [Range { start: 0, end: 0 }; MAX_RANGES];
    let nranges = match parse_list(&list[..list_len], &mut ranges) {
        Some(n) => n,
        None => {
            error(b"", b"bad list");
            exit(2);
        }
    };
    let mut c = Cutter {
        chars,
        delim,
        delim_len,
        ranges,
        nranges,
    };
    let mut status = 0u64;
    if i >= argc {
        scan_fd(&mut c, STDIN_FILENO, b"stdin", &mut status);
    } else {
        let mut saw_stdin = false;
        while i < argc {
            let p = unsafe { arg(argv, i) };
            let name = p.to_bytes();
            if name == b"-" {
                if !saw_stdin {
                    saw_stdin = true;
                    scan_fd(&mut c, STDIN_FILENO, b"stdin", &mut status);
                }
                i += 1;
                continue;
            }
            let mut st = Stat { size: 0, kind: 0 };
            if stat(p, &mut st) < 0 {
                error(name, b"not found");
                status = 1;
                i += 1;
                continue;
            }
            if st.kind == KIND_DIR as u64 {
                error(name, b"is a directory");
                status = 1;
                i += 1;
                continue;
            }
            let fd = open_cstr(p, O_RDONLY);
            if fd < 0 {
                error(name, b"cannot open");
                status = 1;
                i += 1;
                continue;
            }
            scan_fd(&mut c, fd as u64, name, &mut status);
            close(fd as u64);
            i += 1;
        }
    }
    exit(status)
}
