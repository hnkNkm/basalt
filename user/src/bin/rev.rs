//! `rev [FILE...]`: reverse each line's UTF-8 scalar units (a malformed byte
//! counts as one unit; byte reversal would corrupt UTF-8). Reads stdin when
//! no file is given or `-` names it. Lines are limited to 4 KiB
//! (`rev: line too long`, exit 1) and the final newline state is preserved.
//! Missing files print `rev: <f>: not found` and set exit 1; more than 16
//! file arguments prints usage and exits 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, open_cstr, read, stat, write_all, Stat, KIND_DIR, O_RDONLY, STDERR_FILENO,
    STDIN_FILENO, STDOUT_FILENO,
};

const LINE_MAX: usize = 4096;
const MAX_FILES: usize = 16;

fn error(msg: &[u8]) {
    write_all(STDERR_FILENO, b"rev: ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn error_file(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"rev: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: rev [file...]\n");
    exit(2)
}

/// Write one line (without its newline) reversed by UTF-8 scalar units.
fn emit(line: &[u8]) {
    let mut end = line.len();
    while end > 0 {
        let mut start = end - 1;
        while start > 0 && (line[start] & 0xC0) == 0x80 {
            start -= 1;
        }
        write_all(STDOUT_FILENO, &line[start..end]);
        end = start;
    }
}

fn process(fd: u64) -> bool {
    let mut line = [0u8; LINE_MAX];
    let mut len = 0usize;
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n < 0 {
            return false;
        }
        if n == 0 {
            break;
        }
        let mut k = 0usize;
        while k < n as usize {
            let b = buf[k];
            k += 1;
            if b == b'\n' {
                emit(&line[..len]);
                write_all(STDOUT_FILENO, b"\n");
                len = 0;
            } else {
                if len == LINE_MAX {
                    error(b"line too long");
                    exit(1);
                }
                line[len] = b;
                len += 1;
            }
        }
    }
    if len > 0 {
        emit(&line[..len]);
    }
    true
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc > MAX_FILES + 1 {
        usage();
    }
    let mut ok = true;
    if argc == 1 {
        if !process(STDIN_FILENO) {
            error_file(b"stdin", b"read error");
            ok = false;
        }
    } else {
        let mut i = 1usize;
        while i < argc {
            let name = unsafe { arg(argv, i) };
            if name.to_bytes() == b"-" {
                if !process(STDIN_FILENO) {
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
            if !process(fd as u64) {
                error_file(name.to_bytes(), b"read error");
                ok = false;
            }
            close(fd as u64);
            i += 1;
        }
    }
    exit(if ok { 0 } else { 1 })
}
