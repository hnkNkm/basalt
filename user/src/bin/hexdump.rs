//! `hexdump [-C] [file]`: dump a file (stdin when no file or `-`) in 16-byte
//! lines, streamed in 4 KiB reads.
//!
//! Default format: `<8-hex-offset>: <16 bytes in two 8-byte groups>  |ascii|`
//! e.g. `00000010: 41 42 43 44 45 46 47 48  49 4a 4b 4c 4d 4e 4f 50  |ABCDEFGHIJKLMNOP|`.
//! With `-C` the canonical hex+ASCII form uses two spaces after the offset
//! instead of `: `: `00000010  41 42 ... 50  |ABCDEFGHIJKLMNOP|`.
//! Missing bytes on the last line are spaces in both the hex and ASCII
//! columns; non-printable bytes (outside 0x20..=0x7e) show as `.` in ASCII.
//! Offsets are lowercase hex, at least 8 digits. No `-s` skip option.
//! Errors print `hexdump: <file>: not found` / `is a directory` / `cannot
//! open` / `read error` on stderr and exit 1; bad usage exits 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, read, stat, write_all, Stat, KIND_DIR, O_RDONLY, STDERR_FILENO,
    STDIN_FILENO, STDOUT_FILENO,
};

const HEX: &[u8; 16] = b"0123456789abcdef";

fn error(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"hexdump: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, msg);
}

/// Write `v` in lowercase hex, at least 8 digits, into `out`; returns length.
fn hex_u64(v: u64, out: &mut [u8; 16]) -> usize {
    let mut digits = [0u8; 16];
    let mut n = 0usize;
    let mut x = v;
    loop {
        digits[n] = HEX[(x & 0xf) as usize];
        n += 1;
        x >>= 4;
        if x == 0 || n == 16 {
            break;
        }
    }
    let width = if n < 8 { 8 } else { n };
    let mut p = 0usize;
    while p < width - n {
        out[p] = b'0';
        p += 1;
    }
    let mut k = 0usize;
    while k < n {
        out[p] = digits[n - 1 - k];
        p += 1;
        k += 1;
    }
    p
}

fn dump_line(buf: &mut [u8; 128], off: u64, data: &[u8], canonical: bool) {
    let mut pos = 0usize;
    let mut hb = [0u8; 16];
    let hn = hex_u64(off, &mut hb);
    buf[pos..pos + hn].copy_from_slice(&hb[..hn]);
    pos += hn;
    if canonical {
        buf[pos] = b' ';
        buf[pos + 1] = b' ';
    } else {
        buf[pos] = b':';
        buf[pos + 1] = b' ';
    }
    pos += 2;
    let n = data.len().min(16);
    let mut i = 0usize;
    while i < 16 {
        if i == 8 {
            buf[pos] = b' ';
            pos += 1;
        }
        if i < n {
            let b = data[i];
            buf[pos] = HEX[(b >> 4) as usize];
            buf[pos + 1] = HEX[(b & 0xf) as usize];
            buf[pos + 2] = b' ';
            pos += 3;
        } else {
            buf[pos] = b' ';
            buf[pos + 1] = b' ';
            buf[pos + 2] = b' ';
            pos += 3;
        }
        i += 1;
    }
    buf[pos] = b' ';
    pos += 1;
    buf[pos] = b'|';
    pos += 1;
    i = 0;
    while i < 16 {
        if i < n {
            let b = data[i];
            buf[pos] = if (0x20..=0x7e).contains(&b) { b } else { b'.' };
        } else {
            buf[pos] = b' ';
        }
        pos += 1;
        i += 1;
    }
    buf[pos] = b'|';
    pos += 1;
    buf[pos] = b'\n';
    pos += 1;
    write_all(STDOUT_FILENO, &buf[..pos]);
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut canonical = false;
    let mut file: Option<&CStr> = None;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) };
        if a.to_bytes() == b"-C" && !canonical {
            canonical = true;
        } else if file.is_none() {
            file = Some(a);
        } else {
            write_all(STDERR_FILENO, b"usage: hexdump [-C] [file]\n");
            exit(2);
        }
        i += 1;
    }
    let mut fd = STDIN_FILENO;
    let mut name: &[u8] = b"stdin";
    let mut close_fd = false;
    if let Some(f) = file {
        if f.to_bytes() != b"-" {
            name = f.to_bytes();
            let mut st = Stat { size: 0, kind: 0 };
            if stat(f, &mut st) < 0 {
                error(name, b": not found\n");
                exit(1);
            }
            if st.kind == KIND_DIR as u64 {
                error(name, b": is a directory\n");
                exit(1);
            }
            let fdx = open_cstr(f, O_RDONLY);
            if fdx < 0 {
                error(name, b": cannot open\n");
                exit(1);
            }
            fd = fdx as u64;
            close_fd = true;
        }
    }

    let mut buf = [0u8; 4096];
    let mut line = [0u8; 128];
    let mut off = 0u64;
    loop {
        let n = read(fd, &mut buf);
        if n < 0 {
            error(name, b": read error\n");
            if close_fd {
                close(fd);
            }
            exit(1);
        }
        if n == 0 {
            break;
        }
        let mut p = 0usize;
        while p < n as usize {
            let end = (p + 16).min(n as usize);
            dump_line(&mut line, off, &buf[p..end], canonical);
            off += (end - p) as u64;
            p = end;
        }
    }
    if close_fd {
        close(fd);
    }
    exit(0)
}
