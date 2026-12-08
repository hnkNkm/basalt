//! `grep <pattern> [file...]`: print the lines containing `<pattern>` as a
//! plain substring (no regular expressions), from stdin or from each file
//! (`name:line` when there are several files). Lines are examined in pieces of
//! at most 512 bytes. Exit status 0 when something matched, 1 when nothing did
//! (also for a missing file: `grep: <f>: not found`), 2 on bad usage.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, open_cstr, puts, read, report, write_all, O_RDONLY, STDIN_FILENO,
    STDOUT_FILENO,
};

const LINE_MAX: usize = 512;

/// True when `hay` contains `pat` (an empty pattern matches everything).
fn contains(hay: &[u8], pat: &[u8]) -> bool {
    if pat.len() > hay.len() {
        return false;
    }
    let mut i = 0;
    while i + pat.len() <= hay.len() {
        if &hay[i..i + pat.len()] == pat {
            return true;
        }
        i += 1;
    }
    false
}

/// Print `prefix` (if any) and `line` + newline when it matches.
fn emit(line: &[u8], pat: &[u8], prefix: Option<&[u8]>, found: &mut bool) {
    if !contains(line, pat) {
        return;
    }
    *found = true;
    if let Some(p) = prefix {
        write_all(STDOUT_FILENO, p);
        write_all(STDOUT_FILENO, b":");
    }
    write_all(STDOUT_FILENO, line);
    write_all(STDOUT_FILENO, b"\n");
}

/// Scan everything readable from `fd`.
fn scan(fd: u64, pat: &[u8], prefix: Option<&[u8]>, found: &mut bool) {
    let mut line = [0u8; LINE_MAX];
    let mut len = 0;
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        let mut i = 0;
        while i < n as usize {
            let b = buf[i];
            if b == b'\n' {
                emit(&line[..len], pat, prefix, found);
                len = 0;
            } else {
                if len == LINE_MAX {
                    emit(&line[..len], pat, prefix, found); // overlong: in pieces
                    len = 0;
                }
                line[len] = b;
                len += 1;
            }
            i += 1;
        }
    }
    if len > 0 {
        emit(&line[..len], pat, prefix, found); // last line without newline
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        puts("usage: grep <pattern> [file...]\n");
        exit(2);
    }
    let pat = unsafe { arg(argv, 1) }.to_bytes();
    let mut found = false;
    if argc == 2 {
        scan(STDIN_FILENO, pat, None, &mut found);
    } else {
        let mut i = 2;
        while i < argc {
            let f = unsafe { arg(argv, i) };
            let fd = open_cstr(f, O_RDONLY);
            if fd < 0 {
                report("grep", f, "not found");
            } else {
                let prefix = if argc > 3 { Some(f.to_bytes()) } else { None };
                scan(fd as u64, pat, prefix, &mut found);
                close(fd as u64);
            }
            i += 1;
        }
    }
    exit(if found { 0 } else { 1 })
}
