//! `base64 [-d] [-w N] [file]`: base64 encode or decode a file (stdin by
//! default; `-` also means stdin).
//!
//! Encoding reads in 4 KiB chunks and writes the standard RFC 4648 alphabet
//! with `=` padding, wrapping output lines at 76 characters by default (each
//! full line ends with `\n`, and a non-empty final partial line gets a
//! trailing `\n`). `-w N` sets the wrap width: `-w 0` emits no newlines at
//! all; N in 1..=4096 wraps at N characters. `-d` decodes: ASCII whitespace
//! (space, `\t`, `\n`, `\r`, `\x0b`, `\x0c`) is ignored; invalid characters,
//! `=` in positions 0/1, a missing second `=` after a position-2 `=`,
//! trailing data after a padded group, and an incomplete final group are
//! rejected with `base64: invalid input` on stderr and exit 1. Decoding is
//! lenient about non-zero trailing pad bits. Input is streamed; no whole-file
//! buffer. Errors print `base64: <file>: not found` / `is a directory` /
//! `cannot open` / `read error` (or `base64: stdin: read error`), and
//! `base64: write error` for a failed stdout write, all on stderr, exit 1.
//! Bad usage exits 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, parse_num, read, stat, write_all, Stat, KIND_DIR, O_RDONLY,
    STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
};

const ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn error(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"base64: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, msg);
}

fn write_fail() -> ! {
    write_all(STDERR_FILENO, b"base64: write error\n");
    exit(1)
}

struct Out {
    buf: [u8; 4096],
    len: usize,
    col: usize,
    wrap: usize,
}

impl Out {
    fn new(wrap: usize) -> Out {
        Out {
            buf: [0u8; 4096],
            len: 0,
            col: 0,
            wrap,
        }
    }

    fn flush(&mut self) {
        if self.len > 0 {
            if !write_all(STDOUT_FILENO, &self.buf[..self.len]) {
                write_fail();
            }
            self.len = 0;
        }
    }

    fn raw(&mut self, b: u8) {
        if self.len == self.buf.len() {
            self.flush();
        }
        self.buf[self.len] = b;
        self.len += 1;
    }

    fn enc(&mut self, b: u8) {
        self.raw(b);
        if self.wrap > 0 {
            self.col += 1;
            if self.col == self.wrap {
                self.raw(b'\n');
                self.col = 0;
            }
        }
    }

    fn finish(&mut self) {
        if self.wrap > 0 && self.col > 0 {
            self.raw(b'\n');
            self.col = 0;
        }
        self.flush();
    }
}

fn read_input(fd: u64, name: &[u8], buf: &mut [u8]) -> usize {
    let n = read(fd, buf);
    if n < 0 {
        error(name, b": read error\n");
        exit(1);
    }
    n as usize
}

fn encode(fd: u64, name: &[u8], wrap: usize) {
    let mut out = Out::new(wrap);
    let mut buf = [0u8; 4096];
    let mut acc = [0u8; 3];
    let mut alen = 0usize;
    loop {
        let n = read_input(fd, name, &mut buf);
        if n == 0 {
            break;
        }
        let mut i = 0usize;
        while i < n {
            acc[alen] = buf[i];
            alen += 1;
            i += 1;
            if alen == 3 {
                let v = (acc[0] as u32) << 16 | (acc[1] as u32) << 8 | acc[2] as u32;
                out.enc(ENC[((v >> 18) & 63) as usize]);
                out.enc(ENC[((v >> 12) & 63) as usize]);
                out.enc(ENC[((v >> 6) & 63) as usize]);
                out.enc(ENC[(v & 63) as usize]);
                alen = 0;
            }
        }
    }
    if alen == 1 {
        let v = acc[0] as u32;
        out.enc(ENC[((v >> 2) & 63) as usize]);
        out.enc(ENC[((v << 4) & 63) as usize]);
        out.enc(b'=');
        out.enc(b'=');
    } else if alen == 2 {
        let v = (acc[0] as u32) << 8 | acc[1] as u32;
        out.enc(ENC[((v >> 10) & 63) as usize]);
        out.enc(ENC[((v >> 4) & 63) as usize]);
        out.enc(ENC[((v << 2) & 63) as usize]);
        out.enc(b'=');
    }
    out.finish();
}

fn decode_val(b: u8) -> Option<u8> {
    if b.is_ascii_uppercase() {
        Some(b - b'A')
    } else if b.is_ascii_lowercase() {
        Some(b - b'a' + 26)
    } else if b.is_ascii_digit() {
        Some(b - b'0' + 52)
    } else if b == b'+' {
        Some(62)
    } else if b == b'/' {
        Some(63)
    } else if b == b'=' {
        Some(64)
    } else {
        None
    }
}

fn invalid() -> ! {
    write_all(STDERR_FILENO, b"base64: invalid input\n");
    exit(1)
}

fn decode(fd: u64, name: &[u8]) {
    let mut out = Out::new(0);
    let mut buf = [0u8; 4096];
    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    let mut after_pad = false;
    loop {
        let n = read_input(fd, name, &mut buf);
        if n == 0 {
            break;
        }
        let mut i = 0usize;
        while i < n {
            let b = buf[i];
            i += 1;
            if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' || b == 0x0b || b == 0x0c {
                continue;
            }
            if after_pad {
                invalid();
            }
            let v = match decode_val(b) {
                Some(v) => v,
                None => invalid(),
            };
            quad[qlen] = v;
            qlen += 1;
            if qlen == 4 {
                if quad[0] >= 64 || quad[1] >= 64 {
                    invalid();
                }
                let a = quad[0];
                let b1 = quad[1];
                if quad[2] >= 64 {
                    if quad[3] != 64 {
                        invalid();
                    }
                    let x = (a << 2) | (b1 >> 4);
                    out.raw(x);
                    after_pad = true;
                } else if quad[3] >= 64 {
                    let x = (a << 2) | (b1 >> 4);
                    let y = (b1 << 4) | (quad[2] >> 2);
                    out.raw(x);
                    out.raw(y);
                    after_pad = true;
                } else {
                    let x = (a << 2) | (b1 >> 4);
                    let y = (b1 << 4) | (quad[2] >> 2);
                    let z = (quad[2] << 6) | quad[3];
                    out.raw(x);
                    out.raw(y);
                    out.raw(z);
                }
                qlen = 0;
            }
        }
    }
    if qlen != 0 {
        invalid();
    }
    out.flush();
}

fn open_input(p: &CStr) -> (u64, &[u8], bool) {
    if p.to_bytes() == b"-" {
        return (STDIN_FILENO, b"stdin", false);
    }
    let name = p.to_bytes();
    let mut st = Stat { size: 0, kind: 0 };
    if stat(p, &mut st) < 0 {
        error(name, b": not found\n");
        exit(1);
    }
    if st.kind == KIND_DIR as u64 {
        error(name, b": is a directory\n");
        exit(1);
    }
    let fd = open_cstr(p, O_RDONLY);
    if fd < 0 {
        error(name, b": cannot open\n");
        exit(1);
    }
    (fd as u64, name, true)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut dec = false;
    let mut wrap = 76usize;
    let mut file: Option<&CStr> = None;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) };
        let s = a.to_bytes();
        if s == b"-d" {
            dec = true;
        } else if s == b"-w" {
            if i + 1 >= argc {
                write_all(STDERR_FILENO, b"usage: base64 [-d] [-w N] [file]\n");
                exit(2);
            }
            i += 1;
            let w = unsafe { arg(argv, i) };
            match parse_num(w.to_bytes(), 4096) {
                Some(v) => wrap = v as usize,
                None => {
                    write_all(STDERR_FILENO, b"usage: base64 [-d] [-w N] [file]\n");
                    exit(2);
                }
            }
        } else if s == b"--" {
            i += 1;
            if i < argc {
                if file.is_some() {
                    write_all(STDERR_FILENO, b"usage: base64 [-d] [-w N] [file]\n");
                    exit(2);
                }
                file = Some(unsafe { arg(argv, i) });
            }
            i += 1;
            if i < argc {
                write_all(STDERR_FILENO, b"usage: base64 [-d] [-w N] [file]\n");
                exit(2);
            }
            break;
        } else if file.is_none() {
            file = Some(a);
        } else {
            write_all(STDERR_FILENO, b"usage: base64 [-d] [-w N] [file]\n");
            exit(2);
        }
        i += 1;
    }

    let (fd, name, close_fd) = match file {
        Some(f) => open_input(f),
        None => (STDIN_FILENO, &b"stdin"[..], false),
    };
    if dec {
        decode(fd, name);
    } else {
        encode(fd, name, wrap);
    }
    if close_fd {
        close(fd);
    }
    exit(0)
}
