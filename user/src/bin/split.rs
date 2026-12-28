//! `split [-l N] [-b N] [FILE [PREFIX]]`: split a file or stdin into
//! `PREFIXaa`, `PREFIXab`, ... (two lowercase letters, at most 676 files;
//! default prefix `x`). `-l N` (default 1000) writes N lines per file; `-b N`
//! writes N bytes per file, splitting mid-line. N is 1..=1000000 and the
//! last of `-l`/`-b` wins. `-` or an omitted FILE reads stdin; no output
//! file is created for empty input. More than 676 files prints
//! `split: too many files` and exits 1; a missing input prints
//! `split: <f>: not found` (exit 1); bad usage exits 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, parse_num, read, stat, write_all, Stat, KIND_DIR, O_CREAT,
    O_RDONLY, O_TRUNC, O_WRONLY, STDERR_FILENO, STDIN_FILENO,
};

const MAX_N: u64 = 1_000_000;
const MAX_FILES: usize = 26 * 26;
const PATH_MAX: usize = 255;

fn error_name(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"split: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn error_msg(msg: &[u8]) {
    write_all(STDERR_FILENO, b"split: ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn usage() -> ! {
    write_all(
        STDERR_FILENO,
        b"usage: split [-l N] [-b N] [file [prefix]]\n",
    );
    exit(2)
}

struct Out {
    fd: i64,
    idx: usize,
    count: u64,
    name: [u8; PATH_MAX + 1],
    name_len: usize,
}

impl Out {
    fn new() -> Out {
        Out {
            fd: -1,
            idx: 0,
            count: 0,
            name: [0; PATH_MAX + 1],
            name_len: 0,
        }
    }

    /// Open the next output file (`PREFIX` + two letters). Closes the
    /// current file first when one is open.
    fn open_next(&mut self, prefix: &[u8]) -> bool {
        if self.fd >= 0 {
            close(self.fd as u64);
            self.fd = -1;
        }
        if self.idx >= MAX_FILES {
            error_msg(b"too many files");
            return false;
        }
        let a = b'a' + (self.idx / 26) as u8;
        let b = b'a' + (self.idx % 26) as u8;
        let n = prefix.len() + 2;
        self.name[..prefix.len()].copy_from_slice(prefix);
        self.name[prefix.len()] = a;
        self.name[prefix.len() + 1] = b;
        self.name[n] = 0;
        // SAFETY: name[n] is NUL and the slice has no other NULs.
        let path = unsafe { CStr::from_bytes_with_nul_unchecked(&self.name[..=n]) };
        let fd = open_cstr(path, O_WRONLY | O_CREAT | O_TRUNC);
        if fd < 0 {
            error_name(&self.name[..n], b"cannot create");
            return false;
        }
        self.fd = fd;
        self.name_len = n;
        self.idx += 1;
        self.count = 0;
        true
    }

    fn write_chunk(&mut self, prefix: &[u8], bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        if self.fd < 0 && !self.open_next(prefix) {
            return false;
        }
        if !write_all(self.fd as u64, bytes) {
            error_name(&self.name[..self.name_len], b"write error");
            return false;
        }
        true
    }

    fn roll(&mut self) {
        if self.fd >= 0 {
            close(self.fd as u64);
            self.fd = -1;
        }
        self.count = 0;
    }

    fn finish(&mut self) {
        if self.fd >= 0 {
            close(self.fd as u64);
            self.fd = -1;
        }
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut lines_mode = true;
    let mut limit: u64 = 1000;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"-l" || a == b"-b" {
            if i + 1 >= argc {
                usage();
            }
            let Some(v) = parse_num(unsafe { arg(argv, i + 1) }.to_bytes(), MAX_N) else {
                usage();
            };
            if v == 0 {
                usage();
            }
            lines_mode = a == b"-l";
            limit = v;
            i += 2;
        } else if a.len() > 1 && a[0] == b'-' && a != b"-" {
            usage();
        } else {
            break;
        }
    }
    if argc - i > 2 {
        usage();
    }
    let mut in_fd = STDIN_FILENO;
    let mut in_close = false;
    let mut in_name: &[u8] = b"stdin";
    if i < argc {
        let name = unsafe { arg(argv, i) };
        if name.to_bytes() != b"-" {
            let mut st = Stat { size: 0, kind: 0 };
            if stat(name, &mut st) < 0 {
                error_name(name.to_bytes(), b"not found");
                exit(1);
            }
            if st.kind == KIND_DIR as u64 {
                error_name(name.to_bytes(), b"is a directory");
                exit(1);
            }
            let fd = open_cstr(name, O_RDONLY);
            if fd < 0 {
                error_name(name.to_bytes(), b"cannot open");
                exit(1);
            }
            in_fd = fd as u64;
            in_close = true;
            in_name = name.to_bytes();
        }
        i += 1;
    }
    let prefix: &[u8] = if i < argc {
        unsafe { arg(argv, i) }.to_bytes()
    } else {
        b"x"
    };
    if prefix.len() + 2 > PATH_MAX {
        error_msg(b"output name too long");
        exit(1);
    }
    let mut out = Out::new();
    let mut buf = [0u8; 4096];
    let mut ok = true;
    'read: loop {
        let got = read(in_fd, &mut buf);
        if got < 0 {
            error_name(in_name, b"read error");
            ok = false;
            break;
        }
        if got == 0 {
            break;
        }
        let n = got as usize;
        let mut k = 0usize;
        while k < n {
            if lines_mode {
                if out.count == limit {
                    out.roll();
                }
                let need = (limit - out.count) as usize;
                let mut j = k;
                let mut seen = 0usize;
                while j < n && seen < need {
                    if buf[j] == b'\n' {
                        seen += 1;
                    }
                    j += 1;
                }
                if !out.write_chunk(prefix, &buf[k..j]) {
                    ok = false;
                    break 'read;
                }
                out.count += seen as u64;
                k = j;
                if out.count == limit {
                    out.roll();
                }
            } else {
                let remain = (limit - out.count) as usize;
                let take = remain.min(n - k);
                if !out.write_chunk(prefix, &buf[k..k + take]) {
                    ok = false;
                    break 'read;
                }
                out.count += take as u64;
                k += take;
                if out.count == limit {
                    out.roll();
                }
            }
        }
    }
    out.finish();
    if in_close {
        close(in_fd);
    }
    exit(if ok { 0 } else { 1 })
}
