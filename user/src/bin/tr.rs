//! `tr [-d] [-s] [-ds] SET1 [SET2]`: translate, delete or squeeze bytes.
//!
//! Byte-oriented (ASCII/C-locale): UTF-8 bytes pass through unchanged unless
//! a byte is in a set. Sets support literal bytes, escapes (`\n`, `\t`, `\r`,
//! `\0` octal `\ooo`, `\\`, ...), ranges `a-z`, and the POSIX classes
//! `[:alnum:] [:alpha:] [:blank:] [:cntrl:] [:digit:] [:graph:] [:lower:]
//! [:print:] [:punct:] [:space:] [:upper:] [:xdigit:]`.
//!
//! - `tr SET1 SET2` maps SET1[i] to SET2[i]; if SET2 is shorter its last
//!   byte repeats. Duplicate bytes in SET1 keep the first mapping.
//! - `-d SET1` deletes bytes in SET1.
//! - `-s SET1` squeezes runs of bytes in SET1; with two sets `-s SET1 SET2`
//!   first translates SET1->SET2 and squeezes SET2.
//! - `-ds SET1 SET2` deletes SET1 then squeezes SET2.
//!
//! Input is streamed in 4 KiB chunks stdin->stdout. Sets expand to at most
//! 512 bytes (`tr: set too long`); bad sets/usage print a clear message on
//! stderr and exit 2; read/write errors exit 1.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::alloc::vec::Vec;
use ulib::{arg, exit, read, write_all, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO};

const MAX_SET: usize = 512;

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: tr [-d] [-s] SET1 [SET2]\n");
    exit(2)
}

fn set_err(msg: &str) -> ! {
    write_all(STDERR_FILENO, b"tr: ");
    write_all(STDERR_FILENO, msg.as_bytes());
    write_all(STDERR_FILENO, b"\n");
    exit(2)
}

fn push_byte(out: &mut Vec<u8>, b: u8) -> Result<(), &'static str> {
    if out.len() >= MAX_SET {
        return Err("set too long");
    }
    out.push(b);
    Ok(())
}

fn push_class(out: &mut Vec<u8>, name: &[u8]) -> Result<(), &'static str> {
    let mut add = |b: u8| -> Result<(), &'static str> { push_byte(out, b) };
    match name {
        b"alpha" => {
            for b in b'A'..=b'Z' {
                add(b)?;
            }
            for b in b'a'..=b'z' {
                add(b)?;
            }
        }
        b"digit" => {
            for b in b'0'..=b'9' {
                add(b)?;
            }
        }
        b"alnum" => {
            for b in b'A'..=b'Z' {
                add(b)?;
            }
            for b in b'a'..=b'z' {
                add(b)?;
            }
            for b in b'0'..=b'9' {
                add(b)?;
            }
        }
        b"upper" => {
            for b in b'A'..=b'Z' {
                add(b)?;
            }
        }
        b"lower" => {
            for b in b'a'..=b'z' {
                add(b)?;
            }
        }
        b"space" => {
            for b in [b' ', b'\t', b'\n', 0x0b, 0x0c, b'\r'] {
                add(b)?;
            }
        }
        b"blank" => {
            for b in *b" \t" {
                add(b)?;
            }
        }
        b"xdigit" => {
            for b in b'0'..=b'9' {
                add(b)?;
            }
            for b in b'A'..=b'F' {
                add(b)?;
            }
            for b in b'a'..=b'f' {
                add(b)?;
            }
        }
        b"print" => {
            for b in 0x20u8..=0x7e {
                add(b)?;
            }
        }
        b"graph" => {
            for b in 0x21u8..=0x7e {
                add(b)?;
            }
        }
        b"cntrl" => {
            for b in 0x00u8..=0x1f {
                add(b)?;
            }
            add(0x7f)?;
        }
        b"punct" => {
            for b in 0x21u8..=0x7e {
                if !b.is_ascii_alphanumeric() {
                    add(b)?;
                }
            }
        }
        _ => return Err("bad character class"),
    }
    Ok(())
}

/// Parse one character/escape at `*pos` (advances).
fn parse_char(s: &[u8], pos: &mut usize) -> Result<u8, &'static str> {
    if *pos >= s.len() {
        return Err("empty set");
    }
    let b = s[*pos];
    if b != b'\\' {
        *pos += 1;
        return Ok(b);
    }
    if *pos + 1 >= s.len() {
        return Err("trailing backslash");
    }
    let nx = s[*pos + 1];
    *pos += 2;
    let v = match nx {
        b'n' => b'\n',
        b't' => b'\t',
        b'r' => b'\r',
        b'b' => 0x08,
        b'f' => 0x0c,
        b'v' => 0x0b,
        b'a' => 0x07,
        b'\\' => b'\\',
        b'0'..=b'7' => {
            let mut v = (nx - b'0') as u32;
            let mut count = 1;
            while count < 3 && *pos < s.len() && (b'0'..=b'7').contains(&s[*pos]) {
                v = v * 8 + (s[*pos] - b'0') as u32;
                *pos += 1;
                count += 1;
            }
            if v > 255 {
                return Err("bad escape");
            }
            v as u8
        }
        other => other,
    };
    Ok(v)
}

fn parse_set(s: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i < s.len() {
        if s[i] == b'[' && i + 1 < s.len() && s[i + 1] == b':' {
            let mut j = i + 2;
            while j + 1 < s.len() && !(s[j] == b':' && s[j + 1] == b']') {
                j += 1;
            }
            if j + 1 < s.len() {
                push_class(&mut out, &s[i + 2..j])?;
                i = j + 2;
                continue;
            }
        }
        let a = parse_char(s, &mut i)?;
        if i < s.len() && s[i] == b'-' && i + 1 < s.len() {
            i += 1;
            let b = parse_char(s, &mut i)?;
            if b < a {
                return Err("bad range");
            }
            let mut c = a;
            loop {
                push_byte(&mut out, c)?;
                if c == b {
                    break;
                }
                c += 1;
            }
        } else {
            push_byte(&mut out, a)?;
        }
    }
    if out.is_empty() {
        return Err("empty set");
    }
    Ok(out)
}

fn in_set(set: &[u8], b: u8) -> bool {
    let mut i = 0usize;
    while i < set.len() {
        if set[i] == b {
            return true;
        }
        i += 1;
    }
    false
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut delete = false;
    let mut squeeze = false;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"--" {
            i += 1;
            break;
        }
        if a.len() > 1 && a[0] == b'-' {
            let mut k = 1usize;
            while k < a.len() {
                match a[k] {
                    b'd' => delete = true,
                    b's' => squeeze = true,
                    _ => usage(),
                }
                k += 1;
            }
            i += 1;
        } else {
            break;
        }
    }
    let sets = argc - i;
    let need_two =
        (!delete && !squeeze) || (delete && squeeze) || (squeeze && !delete && sets == 2);
    if !(1..=2).contains(&sets) || (need_two && sets != 2) || (!need_two && sets != 1) {
        usage();
    }
    let s1 = parse_set(unsafe { arg(argv, i) }.to_bytes()).unwrap_or_else(|e| set_err(e));
    let s2 = if sets == 2 {
        Some(parse_set(unsafe { arg(argv, i + 1) }.to_bytes()).unwrap_or_else(|e| set_err(e)))
    } else {
        None
    };
    let translate = !delete && sets == 2;
    let squeeze_set: Option<Vec<u8>> = if delete && squeeze {
        s2.clone()
    } else if squeeze {
        if sets == 2 {
            s2.clone()
        } else {
            Some(s1.clone())
        }
    } else {
        None
    };
    let mut map = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        map[b] = b as u8;
        b += 1;
    }
    if translate {
        let Some(s2v) = s2 else { usage() };
        if s2v.is_empty() {
            set_err("empty SET2");
        }
        let mut assigned = [false; 256];
        let mut k = 0usize;
        while k < s1.len() {
            let from = s1[k];
            if !assigned[from as usize] {
                let to = s2v[if k < s2v.len() { k } else { s2v.len() - 1 }];
                map[from as usize] = to;
                assigned[from as usize] = true;
            }
            k += 1;
        }
    }
    let del_set: &[u8] = if delete { &s1 } else { &[] };
    let sq_set: &[u8] = match &squeeze_set {
        Some(v) => v,
        None => &[],
    };
    let mut buf = [0u8; 4096];
    let mut out = [0u8; 4096];
    let mut olen = 0usize;
    let mut last: Option<u8> = None;
    loop {
        let n = read(STDIN_FILENO, &mut buf);
        if n < 0 {
            write_all(STDERR_FILENO, b"tr: stdin: read error\n");
            exit(1);
        }
        if n == 0 {
            break;
        }
        let mut k = 0usize;
        while k < n as usize {
            let mut ch = buf[k];
            k += 1;
            if delete && in_set(del_set, ch) {
                continue;
            }
            if translate {
                ch = map[ch as usize];
            }
            if squeeze && in_set(sq_set, ch) && last == Some(ch) {
                continue;
            }
            last = Some(ch);
            out[olen] = ch;
            olen += 1;
            if olen == out.len() {
                if !write_all(STDOUT_FILENO, &out[..olen]) {
                    write_all(STDERR_FILENO, b"tr: write error\n");
                    exit(1);
                }
                olen = 0;
            }
        }
    }
    if olen > 0 && !write_all(STDOUT_FILENO, &out[..olen]) {
        write_all(STDERR_FILENO, b"tr: write error\n");
        exit(1);
    }
    exit(0)
}
