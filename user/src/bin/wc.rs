//! `wc [file...]`: count lines (newlines), words (runs of bytes separated by
//! ASCII whitespace: space or 0x09..=0x0D) and bytes of stdin, or of each
//! file, and print them as `L W B` (`L W B name` per file, plus a `total` line
//! for several files). UTF-8 text is counted as bytes, so each Japanese word
//! is one word; there is no `-m` codepoint-count option. A missing file prints
//! `wc: <f>: not found` and the exit status is 1.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{arg, close, exit, open_cstr, read, report, Line, O_RDONLY, STDIN_FILENO};

#[derive(Clone, Copy)]
struct Counts {
    lines: u64,
    words: u64,
    bytes: u64,
}

/// Count everything readable from `fd` (to EOF).
fn count(fd: u64) -> Counts {
    let mut c = Counts {
        lines: 0,
        words: 0,
        bytes: 0,
    };
    let mut in_word = false;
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
                c.lines += 1;
            }
            if b == b' ' || (9..=13).contains(&b) {
                in_word = false;
            } else if !in_word {
                in_word = true;
                c.words += 1;
            }
            i += 1;
        }
        c.bytes += n as u64;
    }
    c
}

fn print(c: Counts, name: Option<&CStr>) {
    let mut line = Line::new();
    line.num(c.lines)
        .str(" ")
        .num(c.words)
        .str(" ")
        .num(c.bytes);
    if let Some(n) = name {
        line.str(" ").bytes(n.to_bytes());
    }
    line.str("\n").flush();
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        print(count(STDIN_FILENO), None);
        exit(0);
    }
    let mut status = 0;
    let mut total = Counts {
        lines: 0,
        words: 0,
        bytes: 0,
    };
    let mut i = 1;
    while i < argc {
        let f = unsafe { arg(argv, i) };
        let fd = open_cstr(f, O_RDONLY);
        if fd < 0 {
            report("wc", f, "not found");
            status = 1;
        } else {
            let c = count(fd as u64);
            close(fd as u64);
            print(c, Some(f));
            total.lines += c.lines;
            total.words += c.words;
            total.bytes += c.bytes;
        }
        i += 1;
    }
    if argc > 2 {
        let mut line = Line::new();
        line.num(total.lines)
            .str(" ")
            .num(total.words)
            .str(" ")
            .num(total.bytes)
            .str(" total\n")
            .flush();
    }
    exit(status)
}
