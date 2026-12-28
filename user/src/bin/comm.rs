//! `comm [-123] FILE1 FILE2`: compare two sorted files line by line and print
//! three TAB-separated columns: lines only in FILE1, lines only in FILE2, and
//! common lines. `-1`/`-2`/`-3` suppress that column; a printed line is
//! prefixed by one TAB for each unsuppressed column before it. Inputs must
//! be sorted (unsorted input is undefined and is not checked). Lines are
//! limited to 4 KiB; `-` names stdin and at most one input may be `-`.
//! Missing files print `comm: <f>: not found` and exit 1; usage errors exit 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, read, stat, write_all, Stat, KIND_DIR, O_RDONLY, STDERR_FILENO,
    STDIN_FILENO, STDOUT_FILENO,
};

const LINE_MAX: usize = 4096;

fn error_file(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"comm: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: comm [-123] file1 file2\n");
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

fn next(r: &mut Reader, name: &[u8]) -> bool {
    match r.next_line() {
        Ok(v) => v,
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

fn emit(s1: bool, s2: bool, s3: bool, col: u8, line: &[u8]) -> bool {
    let suppressed = match col {
        1 => s1,
        2 => s2,
        _ => s3,
    };
    if suppressed {
        return true;
    }
    let mut tabs = 0usize;
    if col > 1 && !s1 {
        tabs += 1;
    }
    if col > 2 && !s2 {
        tabs += 1;
    }
    let mut i = 0usize;
    while i < tabs {
        if !write_all(STDOUT_FILENO, b"\t") {
            return false;
        }
        i += 1;
    }
    write_all(STDOUT_FILENO, line) && write_all(STDOUT_FILENO, b"\n")
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut s1 = false;
    let mut s2 = false;
    let mut s3 = false;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a.len() > 1 && a[0] == b'-' && a != b"-" {
            let mut k = 1usize;
            while k < a.len() {
                match a[k] {
                    b'1' => s1 = true,
                    b'2' => s2 = true,
                    b'3' => s3 = true,
                    _ => usage(),
                }
                k += 1;
            }
            i += 1;
        } else {
            break;
        }
    }
    if argc - i != 2 {
        usage();
    }
    let n1 = unsafe { arg(argv, i) };
    let n2 = unsafe { arg(argv, i + 1) };
    if n1.to_bytes() == b"-" && n2.to_bytes() == b"-" {
        write_all(STDERR_FILENO, b"comm: both inputs are stdin\n");
        exit(2);
    }
    let mut r1 = open_reader(n1);
    let mut r2 = open_reader(n2);
    let mut has1 = next(&mut r1, n1.to_bytes());
    let mut has2 = next(&mut r2, n2.to_bytes());
    let mut ok = true;
    while has1 || has2 {
        let ord = if !has2 {
            core::cmp::Ordering::Less
        } else if !has1 {
            core::cmp::Ordering::Greater
        } else {
            r1.line[..r1.llen].cmp(&r2.line[..r2.llen])
        };
        match ord {
            core::cmp::Ordering::Less => {
                if !emit(s1, s2, s3, 1, &r1.line[..r1.llen]) {
                    ok = false;
                }
                has1 = next(&mut r1, n1.to_bytes());
            }
            core::cmp::Ordering::Greater => {
                if !emit(s1, s2, s3, 2, &r2.line[..r2.llen]) {
                    ok = false;
                }
                has2 = next(&mut r2, n2.to_bytes());
            }
            core::cmp::Ordering::Equal => {
                if !emit(s1, s2, s3, 3, &r1.line[..r1.llen]) {
                    ok = false;
                }
                has1 = next(&mut r1, n1.to_bytes());
                has2 = next(&mut r2, n2.to_bytes());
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
