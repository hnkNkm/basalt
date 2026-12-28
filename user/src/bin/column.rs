//! `column [-t] [-s SEPS] [FILE...]`: format input as an aligned table.
//!
//! Each line is split into cells by any byte in SEPS; the default splits on
//! runs of spaces and tabs with leading/trailing blanks dropped, while `-s`
//! splits on every separator byte (empty cells are kept). Every column is
//! padded to the widest cell's display width (UTF-8 aware via
//! `display_unit_width`) and columns are separated by two spaces; the last
//! cell of a row has no trailing padding. Empty lines are skipped. `-t` is
//! accepted (table mode is the only mode; vertical fill is not implemented).
//!
//! Limits: 512 rows, 16 columns, 256-byte cells (`column: too many rows` /
//! `too many cols` / `cell too long`, exit 1), 4 KiB input lines. stdin when
//! no file or `-`; missing files print `column: <f>: not found` (exit 1);
//! bad usage exits 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, exit, open_cstr, read, stat, text_width, write_all, Stat, KIND_DIR, O_RDONLY,
    STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
};

const MAX_ROWS: usize = 512;
const MAX_COLS: usize = 16;
const CELL_MAX: usize = 256;
const LINE_MAX: usize = 4096;
const MAX_SEPS: usize = 32;

fn error_file(name: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"column: ");
    write_all(STDERR_FILENO, name);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn error_msg(msg: &[u8]) {
    write_all(STDERR_FILENO, b"column: ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: column [-t] [-s SEPS] [file...]\n");
    exit(2)
}

struct Cell {
    start: u32,
    len: u16,
}

struct Row {
    cells: Vec<Cell>,
}

struct Table {
    data: Vec<u8>,
    rows: Vec<Row>,
    widths: [usize; MAX_COLS],
    max_cols: usize,
}

impl Table {
    fn new() -> Table {
        Table {
            data: Vec::new(),
            rows: Vec::new(),
            widths: [0; MAX_COLS],
            max_cols: 0,
        }
    }

    fn push_cell(&mut self, cell: &[u8], row: &mut Row, col: usize) -> bool {
        if cell.len() > CELL_MAX {
            error_msg(b"cell too long");
            return false;
        }
        if col >= MAX_COLS {
            error_msg(b"too many cols");
            return false;
        }
        let start = self.data.len() as u32;
        self.data.extend_from_slice(cell);
        row.cells.push(Cell {
            start,
            len: cell.len() as u16,
        });
        let w = text_width(cell);
        if w > self.widths[col] {
            self.widths[col] = w;
        }
        if col + 1 > self.max_cols {
            self.max_cols = col + 1;
        }
        true
    }

    fn add_line(
        &mut self,
        line: &[u8],
        seps: &[u8; MAX_SEPS],
        nseps: usize,
        explicit: bool,
    ) -> bool {
        if line.is_empty() {
            return true;
        }
        if self.rows.len() >= MAX_ROWS {
            error_msg(b"too many rows");
            return false;
        }
        let mut row = Row { cells: Vec::new() };
        if !explicit {
            // Default whitespace mode: runs of spaces/tabs, blanks dropped.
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
                let col = row.cells.len();
                if !self.push_cell(&line[start..i], &mut row, col) {
                    return false;
                }
            }
        } else if nseps == 0 {
            // `-s ""`: no separator byte, the whole line is one cell.
            if !self.push_cell(line, &mut row, 0) {
                return false;
            }
        } else {
            // Explicit separator set: every separator byte splits, empty
            // cells are kept.
            let mut start = 0usize;
            let mut i = 0usize;
            loop {
                let is_sep = i < line.len() && seps[..nseps].contains(&line[i]);
                if i == line.len() || is_sep {
                    let col = row.cells.len();
                    if !self.push_cell(&line[start..i], &mut row, col) {
                        return false;
                    }
                    if i == line.len() {
                        break;
                    }
                    start = i + 1;
                }
                i += 1;
            }
        }
        if row.cells.is_empty() {
            return true;
        }
        self.rows.push(row);
        true
    }

    fn emit(&self) -> bool {
        let mut ok = true;
        for row in &self.rows {
            let n = row.cells.len();
            for (i, cell) in row.cells.iter().enumerate() {
                let bytes =
                    &self.data[cell.start as usize..cell.start as usize + cell.len as usize];
                if !write_all(STDOUT_FILENO, bytes) {
                    ok = false;
                }
                if i + 1 < n {
                    let w = text_width(bytes);
                    let mut pad = self.widths[i].saturating_sub(w) + 2;
                    while pad > 0 {
                        let take = pad.min(32);
                        if !write_all(STDOUT_FILENO, &b"                                "[..take]) {
                            ok = false;
                        }
                        pad -= take;
                    }
                }
            }
            if !write_all(STDOUT_FILENO, b"\n") {
                ok = false;
            }
        }
        ok
    }
}

struct LineReader {
    fd: u64,
    close: bool,
    rbuf: [u8; 4096],
    rpos: usize,
    rlen: usize,
    eof: bool,
    too_long: bool,
}

impl LineReader {
    fn new(fd: u64, close: bool) -> LineReader {
        LineReader {
            fd,
            close,
            rbuf: [0; 4096],
            rpos: 0,
            rlen: 0,
            eof: false,
            too_long: false,
        }
    }

    /// Read one line into `out` (without the newline). `Ok(false)` at EOF.
    fn next_line(&mut self, out: &mut Vec<u8>) -> Result<bool, ()> {
        out.clear();
        loop {
            if self.rpos == self.rlen {
                let n = read(self.fd, &mut self.rbuf);
                if n < 0 {
                    return Err(());
                }
                if n == 0 {
                    self.eof = true;
                    return Ok(!out.is_empty());
                }
                self.rpos = 0;
                self.rlen = n as usize;
            }
            let b = self.rbuf[self.rpos];
            self.rpos += 1;
            if b == b'\n' {
                return Ok(true);
            }
            if out.len() == LINE_MAX {
                self.too_long = true;
                return Err(());
            }
            out.push(b);
        }
    }
}

fn open_reader(name: &CStr) -> LineReader {
    if name.to_bytes() == b"-" {
        return LineReader::new(STDIN_FILENO, false);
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
    LineReader::new(fd as u64, true)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut seps = [0u8; MAX_SEPS];
    let mut nseps = 0usize;
    let mut explicit = false;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if a == b"-t" {
            i += 1;
        } else if a == b"-s" {
            if i + 1 >= argc {
                usage();
            }
            let s = unsafe { arg(argv, i + 1) }.to_bytes();
            if s.len() > MAX_SEPS {
                error_msg(b"too many separators");
                exit(2);
            }
            seps[..s.len()].copy_from_slice(s);
            nseps = s.len();
            explicit = true;
            i += 2;
        } else if a.starts_with(b"-s") && a.len() > 2 {
            let s = &a[2..];
            if s.len() > MAX_SEPS {
                error_msg(b"too many separators");
                exit(2);
            }
            seps[..s.len()].copy_from_slice(s);
            nseps = s.len();
            explicit = true;
            i += 1;
        } else if a.len() > 1 && a[0] == b'-' && a != b"-" {
            usage();
        } else {
            break;
        }
    }
    let mut table = Table::new();
    let mut line: Vec<u8> = Vec::new();
    let mut ok = true;
    if i >= argc {
        let mut r = open_reader(c"-");
        loop {
            match r.next_line(&mut line) {
                Ok(true) => {
                    if !table.add_line(&line, &seps, nseps, explicit) {
                        exit(1);
                    }
                }
                Ok(false) => break,
                Err(()) => {
                    if r.too_long {
                        error_file(b"stdin", b"line too long");
                    } else {
                        error_file(b"stdin", b"read error");
                    }
                    exit(1);
                }
            }
        }
    } else {
        while i < argc {
            let name = unsafe { arg(argv, i) };
            let mut r = open_reader(name);
            loop {
                match r.next_line(&mut line) {
                    Ok(true) => {
                        if !table.add_line(&line, &seps, nseps, explicit) {
                            exit(1);
                        }
                    }
                    Ok(false) => break,
                    Err(()) => {
                        if r.too_long {
                            error_file(name.to_bytes(), b"line too long");
                        } else {
                            error_file(name.to_bytes(), b"read error");
                        }
                        exit(1);
                    }
                }
            }
            if r.close {
                close(r.fd);
            }
            i += 1;
        }
    }
    if !table.emit() {
        ok = false;
    }
    exit(if ok { 0 } else { 1 })
}
