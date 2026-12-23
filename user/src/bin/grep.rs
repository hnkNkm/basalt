//! `grep [-E] [-F] [-i] [-v] [-n] [-c] [-q] <pattern> [file...]`: print
//! lines matching a POSIX BRE (default) or ERE (`-E`) pattern, from stdin or
//! from each file (prefixing `name:` when several files are given).
//!
//! `-F` matches a literal substring (`-i` folds ASCII case). `-i`
//! case-folds ASCII letters only; `-v` inverts the match; `-n` prefixes the
//! 1-based line number; `-c` prints only the count of matching lines per
//! file; `-q` prints nothing and exits 0 as soon as a line matches. Regex
//! syntax/limits are those of the shared small engine (`user/src/regex.rs`):
//! 256-byte patterns, UTF-8 scalar `.`, classes ([...]/[:alpha:] etc.),
//! anchors, BRE `\(..\)`/`\|` and ERE `()`, `|`, `+`, `?`. Lines are limited
//! to 8 KiB (`grep: <file>: line too long`).
//!
//! Exit status: 0 if a line matched (or `-q` found one), 1 if none matched,
//! 2 for bad usage/pattern or an input error (missing file prints
//! `grep: <f>: not found`, a directory `is a directory`).

#![no_std]
#![no_main]

#[path = "../regex.rs"]
mod regex;

use core::ffi::c_char;
use regex::{compile, Regex};
use ulib::{
    arg, close, exit, open_cstr, read, stat, write_all, Line, Stat, KIND_DIR, O_RDONLY,
    STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
};

const LINE_MAX: usize = 8192;
const PAT_MAX: usize = 256;

fn error(name: &[u8], msg: &str) {
    write_all(STDERR_FILENO, b"grep: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, msg.as_bytes());
}

fn contains_fold(hay: &[u8], pat: &[u8], fold: bool) -> bool {
    if pat.is_empty() {
        return true;
    }
    if pat.len() > hay.len() {
        return false;
    }
    let mut i = 0usize;
    while i + pat.len() <= hay.len() {
        let mut k = 0usize;
        let mut ok = true;
        while k < pat.len() {
            let a = hay[i + k];
            let b = pat[k];
            let eq = if fold {
                a.eq_ignore_ascii_case(&b)
            } else {
                a == b
            };
            if !eq {
                ok = false;
                break;
            }
            k += 1;
        }
        if ok {
            return true;
        }
        i += 1;
    }
    false
}

struct Grep<'a> {
    re: Option<Regex>,
    pat: &'a [u8],
    fold: bool,
    invert: bool,
    number: bool,
    count: bool,
    quiet: bool,
    any: bool,
    err: bool,
}

impl<'a> Grep<'a> {
    fn matches(&self, line: &[u8]) -> bool {
        let m = match &self.re {
            Some(r) => r.is_match(line),
            None => contains_fold(line, self.pat, self.fold),
        };
        if self.invert {
            !m
        } else {
            m
        }
    }

    fn emit_line(&self, line: &[u8], lineno: u64, prefix: Option<&[u8]>) {
        let mut head = Line::new();
        if let Some(p) = prefix {
            head.bytes(p).str(":");
        }
        if self.number {
            head.num(lineno).str(":");
        }
        head.flush();
        write_all(STDOUT_FILENO, line);
        write_all(STDOUT_FILENO, b"\n");
    }

    fn scan_fd(&mut self, fd: u64, name: &[u8], prefix: Option<&[u8]>) {
        let mut line = [0u8; LINE_MAX];
        let mut len = 0usize;
        let mut lineno = 0u64;
        let mut count = 0u64;
        let mut buf = [0u8; 4096];
        let mut ok = true;
        'read: loop {
            let n = read(fd, &mut buf);
            if n < 0 {
                error(name, ": read error\n");
                self.err = true;
                break;
            }
            if n == 0 {
                break;
            }
            let mut i = 0usize;
            while i < n as usize {
                let b = buf[i];
                if b == b'\n' {
                    lineno += 1;
                    if self.matches(&line[..len]) {
                        self.any = true;
                        if self.quiet {
                            exit(0);
                        }
                        count += 1;
                        if !self.count {
                            self.emit_line(&line[..len], lineno, prefix);
                        }
                    }
                    len = 0;
                } else {
                    if len == LINE_MAX {
                        error(name, ": line too long\n");
                        self.err = true;
                        ok = false;
                        break 'read;
                    }
                    line[len] = b;
                    len += 1;
                }
                i += 1;
            }
        }
        if ok && len > 0 {
            lineno += 1;
            if self.matches(&line[..len]) {
                self.any = true;
                if self.quiet {
                    exit(0);
                }
                count += 1;
                if !self.count {
                    self.emit_line(&line[..len], lineno, prefix);
                }
            }
        }
        if self.count && !self.quiet {
            let mut out = Line::new();
            if let Some(p) = prefix {
                out.bytes(p).str(":");
            }
            out.num(count).str("\n").flush();
        }
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut extended = false;
    let mut fixed = false;
    let mut fold = false;
    let mut invert = false;
    let mut number = false;
    let mut count = false;
    let mut quiet = false;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"--" {
            i += 1;
            break;
        }
        if a.len() > 1 && a[0] == b'-' {
            let mut k = 1usize;
            while k < a.len() {
                match a[k] {
                    b'E' => extended = true,
                    b'F' => fixed = true,
                    b'i' => fold = true,
                    b'v' => invert = true,
                    b'n' => number = true,
                    b'c' => count = true,
                    b'q' => quiet = true,
                    _ => {
                        write_all(
                            STDERR_FILENO,
                            b"usage: grep [-E] [-F] [-i] [-v] [-n] [-c] [-q] <pattern> [file...]\n",
                        );
                        exit(2);
                    }
                }
                k += 1;
            }
            i += 1;
        } else {
            break;
        }
    }
    if i >= argc {
        write_all(
            STDERR_FILENO,
            b"usage: grep [-E] [-F] [-i] [-v] [-n] [-c] [-q] <pattern> [file...]\n",
        );
        exit(2);
    }
    let pat = unsafe { arg(argv, i) }.to_bytes();
    if pat.len() > PAT_MAX {
        write_all(STDERR_FILENO, b"grep: pattern too long\n");
        exit(2);
    }
    let re = if fixed {
        None
    } else {
        match compile(pat, extended, fold) {
            Ok(r) => Some(r),
            Err(e) => {
                error(b"", "regex: ");
                write_all(STDERR_FILENO, e.msg().as_bytes());
                write_all(STDERR_FILENO, b"\n");
                exit(2);
            }
        }
    };
    let mut g = Grep {
        re,
        pat,
        fold,
        invert,
        number,
        count,
        quiet,
        any: false,
        err: false,
    };
    let first_file = i + 1;
    let nfiles = argc - first_file;
    if nfiles == 0 {
        g.scan_fd(STDIN_FILENO, b"stdin", None);
    } else {
        let mut f = first_file;
        while f < argc {
            let path = unsafe { arg(argv, f) };
            let name = path.to_bytes();
            let prefix = if nfiles > 1 { Some(name) } else { None };
            if name == b"-" {
                let pre = if nfiles > 1 {
                    Some(b"-".as_slice())
                } else {
                    None
                };
                g.scan_fd(STDIN_FILENO, b"stdin", pre);
                f += 1;
                continue;
            }
            let mut st = Stat { size: 0, kind: 0 };
            if stat(path, &mut st) < 0 {
                error(name, ": not found\n");
                g.err = true;
                f += 1;
                continue;
            }
            if st.kind == KIND_DIR as u64 {
                error(name, ": is a directory\n");
                g.err = true;
                f += 1;
                continue;
            }
            let fd = open_cstr(path, O_RDONLY);
            if fd < 0 {
                error(name, ": cannot open\n");
                g.err = true;
                f += 1;
                continue;
            }
            g.scan_fd(fd as u64, name, prefix);
            close(fd as u64);
            f += 1;
        }
    }
    if g.err {
        exit(2)
    }
    exit(if g.any { 0 } else { 1 })
}
