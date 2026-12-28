//! `nl [FILE...]`: number every line as `%6ld\t` (GNU's default style; all
//! lines numbered, no options). Files or stdin; a missing file prints
//! `nl: <f>: not found` and exits 1, a directory likewise, usage 2. The
//! missing final newline of the last line is preserved (numbered without a
//! trailing newline). 4 KiB streaming read, no whole-file buffer.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, open_cstr, puts, read, report, stat, write_all, Stat, KIND_DIR, O_RDONLY,
    STDIN_FILENO,
};

fn usage() -> ! {
    puts("usage: nl [file...]\n");
    exit(2)
}

/// Emit the `%6d\t` number for the next line.
fn emit_number(number: u64) {
    let mut digits = [0u8; 20];
    let mut v = number;
    let mut d = digits.len();
    loop {
        d -= 1;
        digits[d] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let num_len = digits.len() - d;
    let mut line = [0u8; 8];
    let mut len = 0usize;
    let pad = 6usize.saturating_sub(num_len);
    let mut p = 0usize;
    while p < pad {
        line[len] = b' ';
        len += 1;
        p += 1;
    }
    line[len..len + num_len].copy_from_slice(&digits[d..]);
    len += num_len;
    line[len] = b'\t';
    len += 1;
    let _ = write_all(ulib::STDOUT_FILENO, &line[..len]);
}

/// Process one stream: number every line (the number precedes each line's
/// first byte; a final partial line is numbered too).
fn process(fd: u64) -> bool {
    let mut number = 0u64;
    let mut at_line_start = true;
    let mut buf = [0u8; 4096];
    let mut ok = true;
    loop {
        let n = read(fd, &mut buf);
        if n < 0 {
            return false;
        }
        if n == 0 {
            return ok;
        }
        let mut k = 0usize;
        while k < n as usize {
            if at_line_start {
                number += 1;
                emit_number(number);
                at_line_start = false;
            }
            let start = k;
            while k < n as usize && buf[k] != b'\n' {
                k += 1;
            }
            let had_nl = k < n as usize;
            if had_nl {
                k += 1;
            }
            if !write_all(ulib::STDOUT_FILENO, &buf[start..k]) {
                ok = false;
            }
            if had_nl {
                at_line_start = true;
            }
        }
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc > 17 {
        usage();
    }
    let mut ok = true;
    let mut i = 1usize;
    while i < argc {
        let name = unsafe { arg(argv, i) };
        if name.to_bytes() == b"-" {
            if !process(STDIN_FILENO) {
                report("nl", name, "read error");
                ok = false;
            }
            i += 1;
            continue;
        }
        let mut st = Stat { size: 0, kind: 0 };
        if stat(name, &mut st) < 0 {
            report("nl", name, "not found");
            ok = false;
            i += 1;
            continue;
        }
        if st.kind == KIND_DIR as u64 {
            report("nl", name, "is a directory");
            ok = false;
            i += 1;
            continue;
        }
        let fd = open_cstr(name, O_RDONLY);
        if fd < 0 {
            report("nl", name, "cannot open");
            ok = false;
            i += 1;
            continue;
        }
        if !process(fd as u64) {
            report("nl", name, "read error");
            ok = false;
        }
        close(fd as u64);
        i += 1;
    }
    // No arguments reads stdin (a pipeline stage gets the pipe; a direct
    // interactive call blocks on the tty, the documented behavior).
    if argc == 1 && !process(STDIN_FILENO) {
        ok = false;
    }
    exit(if ok { 0 } else { 1 })
}
