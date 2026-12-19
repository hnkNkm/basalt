//! `cmp [-s] [-l] file1 file2`: compare two files byte by byte.
//!
//! Both files are streamed in 4 KiB chunks (no whole-file buffers).
//! Default: on the first difference print
//! `<file1> <file2> differ: byte <N>, line <L>` (1-based byte and line, the
//! line counted in file1) on stdout and exit 1; if one file is a prefix of the
//! other print `EOF on <shorter file>` on stdout and exit 1. `-s` (silent)
//! prints nothing and only sets the exit status. `-l` lists every differing
//! byte as `<offset> <octal1> <octal2>` (1-based offset, 3-digit octal byte
//! values), then reports EOF if the lengths differ. Exit status: 0 identical,
//! 1 differ (or length mismatch), 2 error (bad usage, open/read failure).
//! If both `-s` and `-l` are given, `-s` wins (no output).

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, read, write_all, Line, O_RDONLY, STDERR_FILENO, STDOUT_FILENO,
};

const CHUNK: usize = 4096;

fn fill(fd: u64, buf: &mut [u8]) -> Result<usize, ()> {
    let mut got = 0usize;
    while got < buf.len() {
        let n = read(fd, &mut buf[got..]);
        if n < 0 {
            return Err(());
        }
        if n == 0 {
            break;
        }
        got += n as usize;
    }
    Ok(got)
}

fn open_or_exit(p: &CStr) -> u64 {
    let fd = open_cstr(p, O_RDONLY);
    if fd < 0 {
        write_all(STDERR_FILENO, b"cmp: ");
        write_all(STDERR_FILENO, p.to_bytes());
        write_all(STDERR_FILENO, b": cannot open\n");
        exit(2);
    }
    fd as u64
}

fn read_or_exit(fd: u64, p: &CStr, buf: &mut [u8]) -> usize {
    match fill(fd, buf) {
        Ok(n) => n,
        Err(()) => {
            write_all(STDERR_FILENO, b"cmp: ");
            write_all(STDERR_FILENO, p.to_bytes());
            write_all(STDERR_FILENO, b": read error\n");
            exit(2);
        }
    }
}

/// Append `v` as three octal digits with no leading zeros (right aligned in 3).
fn push_oct(line: &mut Line, v: u8) {
    let d0 = b'0' + (v >> 6);
    let d1 = b'0' + ((v >> 3) & 7);
    let d2 = b'0' + (v & 7);
    let out = if v >= 64 {
        [d0, d1, d2]
    } else if v >= 8 {
        [b' ', d1, d2]
    } else {
        [b' ', b' ', d2]
    };
    line.bytes(&out);
}

fn eof(name: &[u8]) {
    write_all(STDOUT_FILENO, b"EOF on ");
    write_all(STDOUT_FILENO, name);
    write_all(STDOUT_FILENO, b"\n");
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut silent = false;
    let mut list = false;
    let mut files: [Option<&CStr>; 2] = [None, None];
    let mut nfiles = 0usize;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) };
        if a.to_bytes() == b"-s" {
            silent = true;
        } else if a.to_bytes() == b"-l" {
            list = true;
        } else if nfiles < 2 {
            files[nfiles] = Some(a);
            nfiles += 1;
        } else {
            nfiles += 1;
        }
        i += 1;
    }
    if nfiles != 2 {
        write_all(STDERR_FILENO, b"usage: cmp [-s] [-l] file1 file2\n");
        exit(2);
    }
    let f1 = match files[0] {
        Some(f) => f,
        None => exit(2),
    };
    let f2 = match files[1] {
        Some(f) => f,
        None => exit(2),
    };
    let fd1 = open_or_exit(f1);
    let fd2 = open_or_exit(f2);

    let mut b1 = [0u8; CHUNK];
    let mut b2 = [0u8; CHUNK];
    let mut off = 0u64;
    let mut line_no = 1u64;
    let mut differ = false;

    loop {
        let n1 = read_or_exit(fd1, f1, &mut b1);
        let n2 = read_or_exit(fd2, f2, &mut b2);
        let n = n1.min(n2);
        let mut k = 0usize;
        while k < n {
            let a = b1[k];
            let b = b2[k];
            if a != b {
                differ = true;
                if !silent {
                    if list {
                        let mut line = Line::new();
                        line.num(off + k as u64 + 1).str(" ");
                        push_oct(&mut line, a);
                        line.str(" ");
                        push_oct(&mut line, b);
                        line.str("\n").flush();
                    } else {
                        write_all(STDOUT_FILENO, f1.to_bytes());
                        write_all(STDOUT_FILENO, b" ");
                        write_all(STDOUT_FILENO, f2.to_bytes());
                        let mut line = Line::new();
                        line.str(" differ: byte ")
                            .num(off + k as u64 + 1)
                            .str(", line ")
                            .num(line_no)
                            .str("\n")
                            .flush();
                        close(fd1);
                        close(fd2);
                        exit(1);
                    }
                }
            } else if a == b'\n' {
                line_no += 1;
            }
            k += 1;
        }
        off += n as u64;
        if n1 != n2 {
            if !silent {
                if n1 < n2 {
                    eof(f1.to_bytes());
                } else {
                    eof(f2.to_bytes());
                }
            }
            close(fd1);
            close(fd2);
            exit(1);
        }
        if n1 == 0 {
            break;
        }
    }
    close(fd1);
    close(fd2);
    exit(if differ { 1 } else { 0 })
}
