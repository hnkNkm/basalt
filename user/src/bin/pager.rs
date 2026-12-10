//! `pager`: read-only full-screen file pager.
//!
//! File only (no stdin or `/dev/tty` input yet). A file is read into one
//! buffer of at most 128 KiB; a larger file is shown truncated, not rejected.
//! `stat` distinguishes missing paths and directories before `open`.
//!
//! Keys: `f`/space next page, `b` previous, `j`/`k` one line, `g`/`G`
//! first/last, `h`/`l` horizontal scroll, `q`/Ctrl-C/Esc quit. No arrows.
//! Tabs are four spaces, non-printables display as `.`, a trailing newline
//! adds no phantom line and an empty file is one line.
//!
//! The tty is put in raw mode by the pager and restored on every exit after
//! raw. The first render emits one `ESC[2J`; later renders repaint every text
//! row with CUP+EL (no heap allocation per key). The status line is reverse
//! video on the bottom row and shows `<file> <line>/<lines>` plus
//! ` truncated` when the buffer was capped. `pager: ready`/`truncated` are
//! serial markers; `pager: ok` is printed visibly after the tty is restored.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};

use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, exit, open_cstr, puts, read, report, stat, tcgets, tcsets, tiocgwinsz, Line, Stat,
    Termios, ECHO, ECHOE, ICANON, ISIG, KIND_DIR, O_RDONLY, STDIN_FILENO, VMIN, VTIME,
};

/// Largest file buffer. Larger files are shown truncated.
const MAX_BUF: usize = 128 * 1024;
const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;

struct Pager {
    buf: Vec<u8>,
    path: [u8; 256],
    path_len: usize,
    cols: usize,
    rows: usize,
    text_rows: usize,
    top: usize,
    left: usize,
    max_width: usize,
    lines: usize,
    truncated: bool,
    size: u64,
    /// Scratch row expansion, cols bytes, reused.
    rowbuf: Vec<u8>,
    /// Visible row starts, reused (capacity text_rows).
    starts: Vec<usize>,
    /// Status text, reused (capacity cols + 64).
    status: Vec<u8>,
    first: bool,
}

impl Pager {
    fn new(
        buf: Vec<u8>,
        path: &CStr,
        cols: usize,
        rows: usize,
        truncated: bool,
        size: u64,
    ) -> Pager {
        let bytes = path.to_bytes();
        let mut p = [0u8; 256];
        let n = bytes.len().min(255);
        p[..n].copy_from_slice(&bytes[..n]);
        let cols = cols.max(1);
        let rows = rows.max(2);
        let text_rows = rows - 1;
        let mut rowbuf = Vec::new();
        rowbuf.resize(cols, b' ');
        let status = Vec::with_capacity(cols + 64);
        Pager {
            lines: line_count(&buf),
            max_width: max_display_width(&buf),
            buf,
            path: p,
            path_len: n,
            cols,
            rows,
            text_rows,
            top: 0,
            left: 0,
            truncated,
            size,
            rowbuf,
            starts: Vec::with_capacity(text_rows),
            status,
            first: true,
        }
    }

    fn line_end(&self, start: usize) -> usize {
        let start = start.min(self.buf.len());
        match self.buf[start..].iter().position(|&b| b == b'\n') {
            Some(i) => start + i,
            None => self.buf.len(),
        }
    }

    fn fill_starts(&mut self) {
        let total = self.lines;
        self.starts.clear();
        if self.top == 0 {
            self.starts.push(0);
        }
        let mut row = 0;
        for (i, &b) in self.buf.iter().enumerate() {
            if b == b'\n' {
                row += 1;
                if row >= self.top && row < total && self.starts.len() < self.text_rows {
                    self.starts.push(i + 1);
                }
                if row >= self.top + self.text_rows {
                    break;
                }
            }
        }
    }

    fn expand_row(&mut self, start: usize) {
        self.rowbuf.fill(b' ');
        if start >= self.buf.len() {
            return;
        }
        let end = self.line_end(start);
        let left = self.left;
        let cols = self.cols;
        let mut col = 0usize;
        let mut out = 0usize;
        for &b in &self.buf[start..end] {
            if b == b'\t' {
                for _ in 0..4 {
                    if col >= left && out < cols {
                        self.rowbuf[out] = b' ';
                        out += 1;
                    }
                    col += 1;
                }
            } else {
                if col >= left && out < cols {
                    self.rowbuf[out] = if b.is_ascii_graphic() || b == b' ' {
                        b
                    } else {
                        b'.'
                    };
                    out += 1;
                }
                col += 1;
            }
            if out >= cols {
                break;
            }
        }
    }

    fn build_status(&mut self) {
        self.status.clear();
        let max_path = self.cols.saturating_sub(32);
        let n = self.path_len.min(max_path);
        self.status.extend_from_slice(&self.path[..n]);
        self.status.push(b' ');
        push_num(&mut self.status, self.top + 1);
        self.status.push(b'/');
        push_num(&mut self.status, self.lines);
        if self.truncated {
            self.status.extend_from_slice(b" truncated");
        }
    }

    fn render(&mut self) {
        let max_top = self.lines.saturating_sub(self.text_rows);
        if self.top > max_top {
            self.top = max_top;
        }
        if self.first {
            let mut out = Line::new();
            out.str("\x1b[?25l\x1b[2J").flush();
            self.first = false;
        }
        self.fill_starts();
        for i in 0..self.text_rows {
            match self.starts.get(i).copied() {
                Some(start) => self.expand_row(start),
                None => self.rowbuf.fill(b' '),
            }
            let mut n = self.rowbuf.len();
            while n > 0 && self.rowbuf[n - 1] == b' ' {
                n -= 1;
            }
            let mut out = Line::new();
            out.str("\x1b[")
                .num((i + 1) as u64)
                .str(";1H")
                .bytes(&self.rowbuf[..n])
                .str("\x1b[K")
                .flush();
        }
        self.build_status();
        let mut out = Line::new();
        out.str("\x1b[")
            .num(self.rows as u64)
            .str(";1H\x1b[7m")
            .bytes(&self.status)
            .str("\x1b[0m\x1b[K")
            .flush();
    }

    /// Apply one key. Returns true to quit.
    fn key(&mut self, b: u8) -> bool {
        let max_top = self.lines.saturating_sub(self.text_rows);
        match b {
            b'q' | 0x03 | 0x1b => return true,
            b'f' | b' ' => self.top = (self.top + self.text_rows).min(max_top),
            b'b' => self.top = self.top.saturating_sub(self.text_rows),
            b'j' => self.top = (self.top + 1).min(max_top),
            b'k' => self.top = self.top.saturating_sub(1),
            b'g' => self.top = 0,
            b'G' => self.top = max_top,
            b'h' => self.left = self.left.saturating_sub(1),
            b'l' => {
                let max_left = self.max_width.saturating_sub(self.cols);
                self.left = (self.left + 1).min(max_left);
            }
            _ => {}
        }
        false
    }

    fn truncated_marker(&self) {
        puts("\r\n");
        Line::new()
            .str("pager: truncated ")
            .num(self.buf.len() as u64)
            .str("/")
            .num(self.size)
            .str("\n")
            .flush();
    }

    fn ready_marker(&self) {
        puts("\r\n");
        Line::new()
            .str("pager: ready ")
            .num(self.cols as u64)
            .str("x")
            .num(self.rows as u64)
            .str("\n")
            .flush();
    }
}

fn line_count(buf: &[u8]) -> usize {
    if buf.is_empty() {
        return 1;
    }
    let newlines = buf.iter().filter(|&&b| b == b'\n').count();
    if buf.ends_with(b"\n") {
        newlines
    } else {
        newlines + 1
    }
}

fn max_display_width(buf: &[u8]) -> usize {
    let mut max = 0usize;
    let mut cur = 0usize;
    for &b in buf {
        if b == b'\n' {
            max = max.max(cur);
            cur = 0;
        } else {
            cur += if b == b'\t' { 4 } else { 1 };
        }
    }
    max.max(cur)
}

fn push_num(out: &mut Vec<u8>, mut v: usize) {
    let mut digits = [0u8; 20];
    let mut n = 0;
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while n > 0 {
        n -= 1;
        out.push(digits[n]);
    }
}

/// Read at most `MAX_BUF` bytes. `capped` reflects the stat size, so the
/// truncated marker is shown even if a short read hit EOF early.
fn load_file(path: &CStr, size: u64) -> Result<(Vec<u8>, bool), ()> {
    let capped = size > MAX_BUF as u64;
    let limit = if capped { MAX_BUF } else { size as usize };
    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        return Err(());
    }
    let fd = fd as u64;
    let mut buf = Vec::with_capacity(limit);
    let mut chunk = [0u8; 4096];
    while buf.len() < limit {
        let want = (limit - buf.len()).min(chunk.len());
        let n = read(fd, &mut chunk[..want]);
        if n < 0 {
            let _ = close(fd);
            return Err(());
        }
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
    }
    let _ = close(fd);
    Ok((buf, capped))
}

fn read_key() -> Option<u8> {
    let mut b = [0u8; 1];
    if read(STDIN_FILENO, &mut b) == 1 {
        Some(b[0])
    } else {
        None
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        puts("pager: usage: pager <file>\n");
        exit(1)
    }
    let path = unsafe { arg(argv, 1) };
    if path.to_bytes().len() > 255 {
        report("pager", path, "cannot open");
        exit(1)
    }

    let mut st = Stat { size: 0, kind: 0 };
    if stat(path, &mut st) != 0 {
        report("pager", path, "not found");
        exit(1)
    }
    if st.kind == KIND_DIR as u64 {
        report("pager", path, "is a directory");
        exit(1)
    }
    let (buf, truncated) = match load_file(path, st.size) {
        Ok(v) => v,
        Err(()) => {
            report("pager", path, "cannot open");
            exit(1)
        }
    };

    // File-only for now: no stdin or /dev/tty source. Refuse a non-tty stdin
    // before any raw-mode change.
    let mut orig = Termios::new();
    if tcgets(STDIN_FILENO, &mut orig) != 0 {
        report("pager", path, "not a tty");
        exit(1)
    }

    let mut raw = orig;
    raw.lflag &= !(ICANON | ECHO | ECHOE | ISIG);
    raw.cc[VMIN] = 1;
    raw.cc[VTIME] = 0;
    if tcsets(STDIN_FILENO, &raw) != 0 {
        report("pager", path, "not a tty");
        exit(1)
    }

    let mut ws = ulib::Winsize::default();
    let (cols, rows) = if tiocgwinsz(STDIN_FILENO, &mut ws) == 0
        && ws.cols as usize > 0
        && ws.rows as usize >= 2
    {
        (ws.cols as usize, ws.rows as usize)
    } else {
        (DEFAULT_COLS, DEFAULT_ROWS)
    };

    let mut pager = Pager::new(buf, path, cols, rows, truncated, st.size);
    if truncated {
        pager.truncated_marker();
    }
    pager.ready_marker();
    pager.render();

    while let Some(key) = read_key() {
        if pager.key(key) {
            break;
        }
        pager.render();
    }

    let _ = tcsets(STDIN_FILENO, &orig);
    puts("\x1b[?25h\r\npager: ok\n");
    exit(0)
}
