//! `join [-t CHAR] [-1 N] [-2 N] FILE1 FILE2`: relational join of two sorted
//! files on a common field (default field 1, whitespace-separated; `-1 N`
//! and `-2 N` select the field, 1..=32). `-t CHAR` uses one byte as the field
//! separator (exact, no blank collapsing) and as the output separator;
//! otherwise fields split on runs of spaces/tabs and output fields are
//! separated by one space. Each output line is the join key followed by the
//! remaining fields of FILE1 and then of FILE2. Inputs must be sorted on the
//! key (unsorted input is undefined and is not checked); duplicate keys are
//! paired one-to-one in order (no cross-product expansion). Lines are
//! limited to 4 KiB and 32 fields; `-` names stdin. Missing files print
//! `join: <f>: not found` (exit 1); bad usage/delimiter/field exits 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, parse_num, read, stat, write_all, Stat, KIND_DIR, O_RDONLY,
    STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
};

const LINE_MAX: usize = 4096;
const MAX_FIELDS: usize = 32;
const MAX_KEY_FIELD: u64 = 32;

fn error_file(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"join: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn error_msg(msg: &[u8]) {
    write_all(STDERR_FILENO, b"join: ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn usage() -> ! {
    write_all(
        STDERR_FILENO,
        b"usage: join [-t CHAR] [-1 N] [-2 N] file1 file2\n",
    );
    exit(2)
}

struct Reader {
    fd: u64,
    close: bool,
    rbuf: [u8; 4096],
    rpos: usize,
    rlen: usize,
    line: [u8; LINE_MAX],
    llen: usize,
    eof: bool,
    too_long: bool,
}

impl Reader {
    fn new(fd: u64, close: bool) -> Reader {
        Reader {
            fd,
            close,
            rbuf: [0; 4096],
            rpos: 0,
            rlen: 0,
            line: [0; LINE_MAX],
            llen: 0,
            eof: false,
            too_long: false,
        }
    }

    fn next_line(&mut self) -> Result<bool, ()> {
        if self.eof {
            return Ok(false);
        }
        self.llen = 0;
        loop {
            if self.rpos == self.rlen {
                let n = read(self.fd, &mut self.rbuf);
                if n < 0 {
                    return Err(());
                }
                if n == 0 {
                    self.eof = true;
                    return Ok(self.llen > 0);
                }
                self.rpos = 0;
                self.rlen = n as usize;
            }
            let b = self.rbuf[self.rpos];
            self.rpos += 1;
            if b == b'\n' {
                return Ok(true);
            }
            if self.llen == LINE_MAX {
                self.too_long = true;
                return Err(());
            }
            self.line[self.llen] = b;
            self.llen += 1;
        }
    }
}

#[derive(Clone, Copy)]
struct Field {
    start: usize,
    len: usize,
}

struct Fields {
    f: [Field; MAX_FIELDS],
    n: usize,
}

fn parse_fields(line: &[u8], delim: Option<u8>, out: &mut Fields) -> Result<(), ()> {
    out.n = 0;
    match delim {
        None => {
            let mut i = 0usize;
            while i < line.len() {
                while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
                    i += 1;
                }
                if i >= line.len() {
                    break;
                }
                let start = i;
                while i < line.len() && line[i] != b' ' && line[i] != b'\t' {
                    i += 1;
                }
                if out.n == MAX_FIELDS {
                    return Err(());
                }
                out.f[out.n] = Field {
                    start,
                    len: i - start,
                };
                out.n += 1;
            }
        }
        Some(c) => {
            let mut start = 0usize;
            let mut i = 0usize;
            loop {
                if i == line.len() || line[i] == c {
                    if out.n == MAX_FIELDS {
                        return Err(());
                    }
                    out.f[out.n] = Field {
                        start,
                        len: i - start,
                    };
                    out.n += 1;
                    if i == line.len() {
                        break;
                    }
                    start = i + 1;
                }
                i += 1;
            }
        }
    }
    Ok(())
}

fn field_at<'a>(line: &'a [u8], fields: &Fields, idx: usize) -> &'a [u8] {
    if idx < fields.n {
        let f = fields.f[idx];
        &line[f.start..f.start + f.len]
    } else {
        b""
    }
}

fn write_field(line: &[u8], fields: &Fields, idx: usize, sep: &[u8]) -> bool {
    if !sep.is_empty() && !write_all(STDOUT_FILENO, sep) {
        return false;
    }
    let f = fields.f[idx];
    write_all(STDOUT_FILENO, &line[f.start..f.start + f.len])
}

fn open_reader(name: &CStr) -> Reader {
    if name.to_bytes() == b"-" {
        return Reader::new(STDIN_FILENO, false);
    }
    let mut st = Stat { size: 0, kind: 0 };
    if stat(name, &mut st) < 0 {
        error_file(name.to_bytes(), b"not found");
        exit(1);
    }
    if st.kind == KIND_DIR as u64 {
        error_file(name.to_bytes(), b"is a directory");
        exit(1);
    }
    let fd = open_cstr(name, O_RDONLY);
    if fd < 0 {
        error_file(name.to_bytes(), b"cannot open");
        exit(1);
    }
    Reader::new(fd as u64, true)
}

fn next(r: &mut Reader, name: &[u8], delim: Option<u8>, fields: &mut Fields) -> bool {
    match r.next_line() {
        Ok(true) => {
            if parse_fields(&r.line[..r.llen], delim, fields).is_err() {
                error_file(name, b"too many fields");
                exit(1);
            }
            true
        }
        Ok(false) => false,
        Err(()) => {
            if r.too_long {
                error_file(name, b"line too long");
            } else {
                error_file(name, b"read error");
            }
            exit(1);
        }
    }
}

fn decode_delim(s: &[u8]) -> Option<u8> {
    if s == b"\\t" {
        return Some(b'\t');
    }
    if s == b"\\n" {
        return Some(b'\n');
    }
    if s.len() == 1 {
        return Some(s[0]);
    }
    None
}

fn emit(
    line1: &[u8],
    f1: &Fields,
    k1: usize,
    line2: &[u8],
    f2: &Fields,
    k2: usize,
    delim: Option<u8>,
) -> bool {
    let cbuf = [delim.unwrap_or(0)];
    let sep: &[u8] = match delim {
        Some(_) => &cbuf[..1],
        None => b" ",
    };
    if !write_all(STDOUT_FILENO, field_at(line1, f1, k1)) {
        return false;
    }
    let mut j = 0usize;
    while j < f1.n {
        if j != k1 && !write_field(line1, f1, j, sep) {
            return false;
        }
        j += 1;
    }
    j = 0;
    while j < f2.n {
        if j != k2 && !write_field(line2, f2, j, sep) {
            return false;
        }
        j += 1;
    }
    write_all(STDOUT_FILENO, b"\n")
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut delim: Option<u8> = None;
    let mut key1: usize = 0;
    let mut key2: usize = 0;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"-t" {
            if i + 1 >= argc {
                usage();
            }
            let Some(c) = decode_delim(unsafe { arg(argv, i + 1) }.to_bytes()) else {
                error_msg(b"delimiter must be a single byte");
                exit(2);
            };
            delim = Some(c);
            i += 2;
        } else if a == b"-1" || a == b"-2" {
            if i + 1 >= argc {
                usage();
            }
            let Some(v) = parse_num(unsafe { arg(argv, i + 1) }.to_bytes(), MAX_KEY_FIELD) else {
                usage();
            };
            if v == 0 {
                usage();
            }
            if a == b"-1" {
                key1 = v as usize - 1;
            } else {
                key2 = v as usize - 1;
            }
            i += 2;
        } else if a.len() > 1 && a[0] == b'-' && a != b"-" {
            usage();
        } else {
            break;
        }
    }
    if argc - i != 2 {
        usage();
    }
    let n1 = unsafe { arg(argv, i) };
    let n2 = unsafe { arg(argv, i + 1) };
    let mut r1 = open_reader(n1);
    let mut r2 = open_reader(n2);
    let mut f1 = Fields {
        f: [Field { start: 0, len: 0 }; MAX_FIELDS],
        n: 0,
    };
    let mut f2 = Fields {
        f: [Field { start: 0, len: 0 }; MAX_FIELDS],
        n: 0,
    };
    let mut has1 = next(&mut r1, n1.to_bytes(), delim, &mut f1);
    let mut has2 = next(&mut r2, n2.to_bytes(), delim, &mut f2);
    let mut ok = true;
    while has1 && has2 {
        let k1 = field_at(&r1.line[..r1.llen], &f1, key1);
        let k2 = field_at(&r2.line[..r2.llen], &f2, key2);
        match k1.cmp(k2) {
            core::cmp::Ordering::Less => {
                has1 = next(&mut r1, n1.to_bytes(), delim, &mut f1);
            }
            core::cmp::Ordering::Greater => {
                has2 = next(&mut r2, n2.to_bytes(), delim, &mut f2);
            }
            core::cmp::Ordering::Equal => {
                if !emit(
                    &r1.line[..r1.llen],
                    &f1,
                    key1,
                    &r2.line[..r2.llen],
                    &f2,
                    key2,
                    delim,
                ) {
                    ok = false;
                }
                has1 = next(&mut r1, n1.to_bytes(), delim, &mut f1);
                has2 = next(&mut r2, n2.to_bytes(), delim, &mut f2);
            }
        }
    }
    if r1.close {
        close(r1.fd);
    }
    if r2.close {
        close(r2.fd);
    }
    exit(if ok { 0 } else { 1 })
}
