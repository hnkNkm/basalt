//! `fold [-w N] [FILE...]`: wrap each input line at N UTF-8 scalar units
//! (default 80; 1..=1024). Counting is by scalar, not by bytes or display
//! columns, and there is no `-b`/`-s` (documented limits). Reads stdin when
//! no file is given or `-` names it; the final newline state is preserved.
//! Missing files print `fold: <f>: not found` and set exit 1; bad options or
//! a bad width print usage and exit 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, open_cstr, parse_num, read, stat, utf8_unit_len, write_all, Stat, KIND_DIR,
    O_RDONLY, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
};

const WIDTH_MAX: u64 = 1024;
const OUT_BUF: usize = 4096;

fn error_file(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"fold: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: fold [-w N] [file...]\n");
    exit(2)
}

struct Out {
    buf: [u8; OUT_BUF],
    len: usize,
    ok: bool,
}

impl Out {
    fn new() -> Out {
        Out {
            buf: [0; OUT_BUF],
            len: 0,
            ok: true,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if !self.ok {
            return;
        }
        if bytes.len() > OUT_BUF - self.len {
            self.flush();
        }
        if bytes.len() > OUT_BUF {
            self.ok = write_all(STDOUT_FILENO, bytes) && self.ok;
            return;
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }

    fn flush(&mut self) {
        if self.len > 0 {
            if !write_all(STDOUT_FILENO, &self.buf[..self.len]) {
                self.ok = false;
            }
            self.len = 0;
        }
    }
}

/// Expected UTF-8 sequence length for the first byte of a unit; 1 for ASCII
/// and for bytes that cannot start a multi-byte scalar.
fn expected_len(b: u8) -> usize {
    match b {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => 1,
    }
}

/// True when `bytes` is a valid but incomplete prefix of a UTF-8 scalar
/// (the sequence continues in the next read chunk).
fn incomplete_prefix(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let need = expected_len(bytes[0]);
    if need <= 1 || bytes.len() >= need {
        return false;
    }
    bytes[1..].iter().all(|&c| (c & 0xC0) == 0x80)
}

fn emit_unit(unit: &[u8], width: usize, out: &mut Out, col: &mut usize) {
    if *col == width {
        out.push(b"\n");
        *col = 0;
    }
    out.push(unit);
    *col += 1;
}

fn process(fd: u64, width: usize, out: &mut Out) -> bool {
    let mut buf = [0u8; 4096];
    let mut carry = [0u8; 4];
    let mut carry_len = 0usize;
    let mut col = 0usize;
    loop {
        let n = read(fd, &mut buf);
        if n < 0 {
            return false;
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        let mut k = 0usize;
        if carry_len > 0 {
            let need = expected_len(carry[0]);
            while carry_len < need && k < n && (buf[k] & 0xC0) == 0x80 {
                carry[carry_len] = buf[k];
                carry_len += 1;
                k += 1;
            }
            if carry_len >= need || k < n {
                // Complete, or a non-continuation byte ended a malformed unit.
                emit_unit(&carry[..carry_len], width, out, &mut col);
                carry_len = 0;
            } else {
                // Still incomplete at the end of this chunk.
                continue;
            }
        }
        while k < n {
            let b = buf[k];
            if b == b'\n' {
                out.push(b"\n");
                col = 0;
                k += 1;
                continue;
            }
            if incomplete_prefix(&buf[k..n]) {
                let rem = n - k;
                carry[..rem].copy_from_slice(&buf[k..n]);
                carry_len = rem;
                break;
            }
            let unit = utf8_unit_len(&buf[k..n]).clamp(1, 4).min(n - k);
            emit_unit(&buf[k..k + unit], width, out, &mut col);
            k += unit;
        }
    }
    if carry_len > 0 {
        emit_unit(&carry[..carry_len], width, out, &mut col);
    }
    true
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut width = 80usize;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"-w" {
            if i + 1 >= argc {
                usage();
            }
            let Some(v) = parse_num(unsafe { arg(argv, i + 1) }.to_bytes(), WIDTH_MAX) else {
                usage();
            };
            if v == 0 {
                usage();
            }
            width = v as usize;
            i += 2;
        } else if a.len() > 1 && a[0] == b'-' && a != b"-" {
            usage();
        } else {
            break;
        }
    }
    let mut out = Out::new();
    let mut ok = true;
    if i >= argc {
        if !process(STDIN_FILENO, width, &mut out) {
            error_file(b"stdin", b"read error");
            ok = false;
        }
    } else {
        while i < argc {
            let name = unsafe { arg(argv, i) };
            if name.to_bytes() == b"-" {
                if !process(STDIN_FILENO, width, &mut out) {
                    error_file(b"stdin", b"read error");
                    ok = false;
                }
                i += 1;
                continue;
            }
            let mut st = Stat { size: 0, kind: 0 };
            if stat(name, &mut st) < 0 {
                error_file(name.to_bytes(), b"not found");
                ok = false;
                i += 1;
                continue;
            }
            if st.kind == KIND_DIR as u64 {
                error_file(name.to_bytes(), b"is a directory");
                ok = false;
                i += 1;
                continue;
            }
            let fd = open_cstr(name, O_RDONLY);
            if fd < 0 {
                error_file(name.to_bytes(), b"cannot open");
                ok = false;
                i += 1;
                continue;
            }
            if !process(fd as u64, width, &mut out) {
                error_file(name.to_bytes(), b"read error");
                ok = false;
            }
            close(fd as u64);
            i += 1;
        }
    }
    out.flush();
    if !out.ok {
        ok = false;
    }
    exit(if ok { 0 } else { 1 })
}
