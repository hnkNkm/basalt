//! `paste [-d LIST] [-s] [FILE...]`: merge lines of files side by side.
//!
//! Default delimiter is TAB; `-d LIST` sets a cyclic list of single-byte
//! delimiters (escapes `\t`, `\n`, `\r`, `\\` are recognized; an empty LIST
//! means no delimiter). `-s` joins all lines of each file into one output
//! line. Without `-s`, one line is read from each file per output row and
//! the columns are joined with the cycling delimiters; a file at EOF
//! contributes an empty column while any file still has lines. `-` is stdin
//! (several `-` share the stdin stream, so `paste - -` pairs lines).
//!
//! Limits: at most 8 files, 4 KiB per line (`paste: line too long`). Every
//! output row is newline-terminated (a final input line without a newline is
//! still emitted). Missing files print `paste: <f>: not found` and exit 1;
//! usage errors exit 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, open_cstr, read, stat, write_all, Stat, KIND_DIR, O_RDONLY, STDERR_FILENO,
    STDIN_FILENO, STDOUT_FILENO,
};

const MAX_FILES: usize = 8;
const LINE_MAX: usize = 4096;
const READ_MAX: usize = 512;
const MAX_DELIMS: usize = 32;

fn error(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"paste: ");
    if !name.is_empty() {
        write_all(STDERR_FILENO, name);
        write_all(STDERR_FILENO, b": ");
    }
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: paste [-d LIST] [-s] [file...]\n");
    exit(2)
}

struct FileIn {
    fd: u64,
    close: bool,
    rbuf: [u8; READ_MAX],
    rpos: usize,
    rlen: usize,
    line: [u8; LINE_MAX],
    llen: usize,
    eof: bool,
    too_long: bool,
}

impl FileIn {
    fn new(fd: u64, close: bool) -> FileIn {
        FileIn {
            fd,
            close,
            rbuf: [0; READ_MAX],
            rpos: 0,
            rlen: 0,
            line: [0; LINE_MAX],
            llen: 0,
            eof: false,
            too_long: false,
        }
    }

    /// Read the next line (without its newline) into `self.line`.
    /// `Ok(None)` at EOF; `Err(())` on a read error or an overlong line
    /// (`self.too_long` tells which).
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

fn parse_delims(list: &[u8], out: &mut [u8; MAX_DELIMS], n: &mut usize) -> bool {
    *n = 0;
    let mut i = 0usize;
    while i < list.len() {
        if *n == MAX_DELIMS {
            return false;
        }
        let b = list[i];
        if b == b'\\' && i + 1 < list.len() {
            let nx = list[i + 1];
            out[*n] = match nx {
                b't' => b'\t',
                b'n' => b'\n',
                b'r' => b'\r',
                b'\\' => b'\\',
                _ => nx,
            };
            *n += 1;
            i += 2;
        } else {
            out[*n] = b;
            *n += 1;
            i += 1;
        }
    }
    true
}

fn write_delim(delims: &[u8; MAX_DELIMS], n: usize, idx: usize) -> bool {
    if n == 0 {
        return true;
    }
    write_all(STDOUT_FILENO, &delims[idx % n..idx % n + 1])
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut delims = [b'\t'; MAX_DELIMS];
    let mut ndelims = 1usize;
    let mut serial = false;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"-s" {
            serial = true;
            i += 1;
        } else if a == b"-d" {
            if i + 1 >= argc {
                usage();
            }
            let list = unsafe { arg(argv, i + 1) }.to_bytes();
            if !parse_delims(list, &mut delims, &mut ndelims) {
                usage();
            }
            i += 2;
        } else if a.starts_with(b"-d") && a.len() > 2 {
            if !parse_delims(&a[2..], &mut delims, &mut ndelims) {
                usage();
            }
            i += 1;
        } else if a.len() > 1 && a[0] == b'-' && a != b"-" {
            usage();
        } else {
            break;
        }
    }
    let nfiles = if i < argc { argc - i } else { 1 };
    if nfiles > MAX_FILES {
        error(b"", b"too many files");
        exit(2);
    }
    let mut files: [FileIn; MAX_FILES] = core::array::from_fn(|_| FileIn::new(STDIN_FILENO, false));
    let mut names: [&'static [u8]; MAX_FILES] = [b"stdin"; MAX_FILES];
    let mut opened = 0usize;
    if i >= argc {
        files[0] = FileIn::new(STDIN_FILENO, false);
        names[0] = b"stdin";
        opened = 1;
    } else {
        while i < argc {
            let name = unsafe { arg(argv, i) };
            if name.to_bytes() == b"-" {
                files[opened] = FileIn::new(STDIN_FILENO, false);
                names[opened] = b"stdin";
                opened += 1;
                i += 1;
                continue;
            }
            let mut st = Stat { size: 0, kind: 0 };
            if stat(name, &mut st) < 0 {
                error(name.to_bytes(), b"not found");
                exit(1);
            }
            if st.kind == KIND_DIR as u64 {
                error(name.to_bytes(), b"is a directory");
                exit(1);
            }
            let fd = open_cstr(name, O_RDONLY);
            if fd < 0 {
                error(name.to_bytes(), b"cannot open");
                exit(1);
            }
            files[opened] = FileIn::new(fd as u64, true);
            names[opened] = name.to_bytes();
            opened += 1;
            i += 1;
        }
    }
    let mut ok = true;
    if serial {
        let mut c = 0usize;
        while c < opened {
            let mut line_no = 0usize;
            loop {
                match files[c].next_line() {
                    Ok(true) => {
                        if line_no > 0 && !write_delim(&delims, ndelims, line_no - 1) {
                            ok = false;
                        }
                        if !write_all(STDOUT_FILENO, &files[c].line[..files[c].llen]) {
                            ok = false;
                        }
                        line_no += 1;
                    }
                    Ok(false) => break,
                    Err(()) => {
                        if files[c].too_long {
                            error(names[c], b"line too long");
                        } else {
                            error(names[c], b"read error");
                        }
                        exit(1);
                    }
                }
            }
            if !write_all(STDOUT_FILENO, b"\n") {
                ok = false;
            }
            c += 1;
        }
    } else {
        let mut got = [false; MAX_FILES];
        loop {
            let mut any = false;
            for c in 0..opened {
                got[c] = false;
                if files[c].eof {
                    continue;
                }
                match files[c].next_line() {
                    Ok(true) => {
                        got[c] = true;
                        any = true;
                    }
                    Ok(false) => {}
                    Err(()) => {
                        if files[c].too_long {
                            error(names[c], b"line too long");
                        } else {
                            error(names[c], b"read error");
                        }
                        exit(1);
                    }
                }
            }
            if !any {
                break;
            }
            for c in 0..opened {
                if c > 0 && !write_delim(&delims, ndelims, c - 1) {
                    ok = false;
                }
                if got[c] && !write_all(STDOUT_FILENO, &files[c].line[..files[c].llen]) {
                    ok = false;
                }
            }
            if !write_all(STDOUT_FILENO, b"\n") {
                ok = false;
            }
        }
    }
    for f in files.iter().take(opened) {
        if f.close {
            close(f.fd);
        }
    }
    exit(if ok { 0 } else { 1 })
}
