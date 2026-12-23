//! `wc [-l] [-w] [-c] [-m] [file...]`: count lines (newlines), words (runs
//! of bytes separated by ASCII whitespace space/0x09..=0x0D), bytes and
//! UTF-8 scalar units (`-m`) of stdin or each file.
//!
//! With no count options all of lines, words and bytes are printed as
//! `L W B` (and `L W B name` per file, plus a `total` line for several
//! files). Any explicit option prints only the requested counts, always in
//! the order lines, words, chars, bytes. `-m` counts valid UTF-8 scalars
//! (malformed bytes count as individual units) across 4 KiB read
//! boundaries. A missing file prints `wc: <f>: not found` and sets exit 1;
//! bad usage exits 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, read, report, utf8_decode, write_all, Line, O_RDONLY,
    STDERR_FILENO, STDIN_FILENO,
};

#[derive(Clone, Copy)]
struct Counts {
    lines: u64,
    words: u64,
    chars: u64,
    bytes: u64,
}

#[derive(Clone, Copy)]
struct Show {
    lines: bool,
    words: bool,
    chars: bool,
    bytes: bool,
}

fn utf8_lead_need(b: u8) -> usize {
    match b {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => 0,
    }
}

struct CharCounter {
    carry: [u8; 4],
    clen: usize,
    chars: u64,
}

impl CharCounter {
    fn new() -> CharCounter {
        CharCounter {
            carry: [0; 4],
            clen: 0,
            chars: 0,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let mut i = 0usize;
        while i < bytes.len() {
            if self.clen == 0 {
                let b = bytes[i];
                if b < 0x80 {
                    self.chars += 1;
                    i += 1;
                    continue;
                }
                let need = utf8_lead_need(b);
                if need == 0 {
                    self.chars += 1;
                    i += 1;
                    continue;
                }
                let avail = bytes.len() - i;
                let take = need.min(avail);
                let mut cont = true;
                let mut k = 1usize;
                while k < take {
                    if (bytes[i + k] & 0xC0) != 0x80 {
                        cont = false;
                        break;
                    }
                    k += 1;
                }
                if cont && avail < need {
                    self.carry[..avail].copy_from_slice(&bytes[i..i + avail]);
                    self.clen = avail;
                    i += avail;
                    continue;
                }
                if cont && avail >= need {
                    if let Some((_, n)) = utf8_decode(&bytes[i..i + need]) {
                        if n == need {
                            self.chars += 1;
                            i += need;
                            continue;
                        }
                    }
                }
                self.chars += 1;
                i += 1;
            } else {
                let b = bytes[i];
                if (b & 0xC0) != 0x80 {
                    self.chars += 1;
                    self.clen = 0;
                    continue;
                }
                self.carry[self.clen] = b;
                self.clen += 1;
                i += 1;
                let need = utf8_lead_need(self.carry[0]);
                if need != 0 && self.clen == need {
                    match utf8_decode(&self.carry[..need]) {
                        Some((_, n)) if n == need => self.chars += 1,
                        _ => self.chars += 1,
                    }
                    self.clen = 0;
                }
            }
        }
    }

    fn finish(&mut self) -> u64 {
        if self.clen > 0 {
            self.chars += 1;
            self.clen = 0;
        }
        self.chars
    }
}

/// Count everything readable from `fd` (to EOF).
fn count(fd: u64) -> Counts {
    let mut c = Counts {
        lines: 0,
        words: 0,
        chars: 0,
        bytes: 0,
    };
    let mut cc = CharCounter::new();
    let mut in_word = false;
    let mut buf = [0u8; 4096];
    loop {
        let n = read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        let slice = &buf[..n as usize];
        let mut i = 0usize;
        while i < slice.len() {
            let b = slice[i];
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
        cc.feed(slice);
        c.bytes += n as u64;
    }
    c.chars = cc.finish();
    c
}

fn print(c: Counts, name: Option<&CStr>, show: Show) {
    let mut line = Line::new();
    let mut first = true;
    if show.lines {
        line.num(c.lines);
        first = false;
    }
    if show.words {
        if !first {
            line.str(" ");
        }
        line.num(c.words);
        first = false;
    }
    if show.chars {
        if !first {
            line.str(" ");
        }
        line.num(c.chars);
        first = false;
    }
    if show.bytes {
        if !first {
            line.str(" ");
        }
        line.num(c.bytes);
    }
    if let Some(n) = name {
        line.str(" ").bytes(n.to_bytes());
    }
    line.str("\n").flush();
}

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: wc [-l] [-w] [-c] [-m] [file...]\n");
    exit(2)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut show = Show {
        lines: false,
        words: false,
        chars: false,
        bytes: false,
    };
    let mut any_opt = false;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"--" {
            i += 1;
            break;
        }
        if a.len() > 1 && a[0] == b'-' && a != b"-" {
            any_opt = true;
            let mut k = 1usize;
            while k < a.len() {
                match a[k] {
                    b'l' => show.lines = true,
                    b'w' => show.words = true,
                    b'c' => show.bytes = true,
                    b'm' => show.chars = true,
                    _ => usage(),
                }
                k += 1;
            }
            i += 1;
        } else {
            break;
        }
    }
    if !any_opt {
        show = Show {
            lines: true,
            words: true,
            chars: false,
            bytes: true,
        };
    }
    if i >= argc {
        print(count(STDIN_FILENO), None, show);
        exit(0);
    }
    let mut status = 0u64;
    let mut total = Counts {
        lines: 0,
        words: 0,
        chars: 0,
        bytes: 0,
    };
    let mut nfiles = 0usize;
    let mut saw_stdin = false;
    while i < argc {
        let f = unsafe { arg(argv, i) };
        i += 1;
        nfiles += 1;
        if f.to_bytes() == b"-" {
            if saw_stdin {
                continue;
            }
            saw_stdin = true;
            let c = count(STDIN_FILENO);
            print(c, Some(f), show);
            total.lines += c.lines;
            total.words += c.words;
            total.chars += c.chars;
            total.bytes += c.bytes;
            continue;
        }
        let fd = open_cstr(f, O_RDONLY);
        if fd < 0 {
            report("wc", f, "not found");
            status = 1;
        } else {
            let c = count(fd as u64);
            close(fd as u64);
            print(c, Some(f), show);
            total.lines += c.lines;
            total.words += c.words;
            total.chars += c.chars;
            total.bytes += c.bytes;
        }
    }
    if nfiles > 1 {
        let mut line = Line::new();
        let mut first = true;
        if show.lines {
            line.num(total.lines);
            first = false;
        }
        if show.words {
            if !first {
                line.str(" ");
            }
            line.num(total.words);
            first = false;
        }
        if show.chars {
            if !first {
                line.str(" ");
            }
            line.num(total.chars);
            first = false;
        }
        if show.bytes {
            if !first {
                line.str(" ");
            }
            line.num(total.bytes);
            first = false;
        }
        let _ = first;
        line.str(" total\n").flush();
    }
    exit(status)
}
