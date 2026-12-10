//! `edit`: a small vi-like full-screen text editor.
//!
//! Normal mode: `h/j/k/l`, `0`, `$`, `gg`, `G`, `x`, `i`, `a`, `o`, `O`.
//! Insert mode: printable ASCII, Enter, Backspace (0x08/0x7f) and Esc.
//! Command mode: `:w`, `:q`, `:wq`, `:q!`.
//!
//! The editor puts the console tty in raw mode itself, draws with the P8.0
//! VT subset (`ESC[2J`, CUP, EL, SGR reverse, DECTCEM), and restores the
//! original `Termios` on every exit path. Files are limited to 64 KiB and
//! lines to 1024 bytes; saves are in place (`O_WRONLY|O_CREAT|O_TRUNC`), not
//! atomic temp+rename (that is P9).

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};

use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, exit, open_cstr, puts, read, report, tcgets, tcsets, tiocgwinsz, write_all, Line,
    Termios, ECHO, ECHOE, ICANON, ISIG, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY, STDIN_FILENO, VMIN,
    VTIME,
};

/// Largest file the editor accepts, and the capacity reserved for it.
const MAX_BUF: usize = 64 * 1024;
/// Longest line accepted from an insert.
const MAX_LINE: usize = 1024;
/// `winsize` fallback when the console cannot report a size.
const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Insert,
    Command,
}

#[derive(Clone, Copy)]
enum LoadError {
    CannotOpen,
    TooLarge,
}

enum Outcome {
    Quit,
    SavedQuit(usize),
    Fatal(&'static str),
}

struct Editor {
    buf: Vec<u8>,
    /// Byte offset of the cursor (a character in normal mode, an insertion
    /// point in insert mode).
    pos: usize,
    mode: Mode,
    path: [u8; 256],
    path_len: usize,
    cols: usize,
    rows: usize,
    top: usize,
    left: usize,
    dirty: bool,
    cmd: Vec<u8>,
    msg: Vec<u8>,
    pending_g: bool,
}

impl Editor {
    fn new(buf: Vec<u8>, path: &CStr, cols: usize, rows: usize) -> Editor {
        let bytes = path.to_bytes();
        let mut p = [0u8; 256];
        let n = bytes.len().min(255);
        p[..n].copy_from_slice(&bytes[..n]);
        Editor {
            buf,
            pos: 0,
            mode: Mode::Normal,
            path: p,
            path_len: n,
            cols: cols.max(1),
            rows: rows.max(3),
            top: 0,
            left: 0,
            dirty: false,
            cmd: Vec::new(),
            msg: Vec::new(),
            pending_g: false,
        }
    }

    fn cpath(&self) -> &CStr {
        CStr::from_bytes_with_nul(&self.path[..=self.path_len]).unwrap()
    }

    fn line_count(&self) -> usize {
        // Every newline opens a following line; the empty buffer is one line.
        1 + self.buf.iter().filter(|&&b| b == b'\n').count()
    }

    fn row_of(&self, pos: usize) -> usize {
        self.buf[..pos.min(self.buf.len())]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
    }

    fn line_start(&self, pos: usize) -> usize {
        let end = pos.min(self.buf.len());
        match self.buf[..end].iter().rposition(|&b| b == b'\n') {
            Some(i) => i + 1,
            None => 0,
        }
    }

    fn line_end(&self, pos: usize) -> usize {
        let start = pos.min(self.buf.len());
        match self.buf[start..].iter().position(|&b| b == b'\n') {
            Some(i) => start + i,
            None => self.buf.len(),
        }
    }

    fn row_start(&self, row: usize) -> usize {
        let mut r = 0;
        let mut i = 0;
        while i < self.buf.len() {
            if r == row {
                return i;
            }
            if self.buf[i] == b'\n' {
                r += 1;
            }
            i += 1;
        }
        self.buf.len()
    }

    fn clamp_normal(&mut self) {
        let start = self.line_start(self.pos);
        let end = self.line_end(self.pos);
        if end > start {
            self.pos = self.pos.min(end - 1).max(start);
        } else {
            self.pos = start;
        }
    }

    fn display_col(&self, pos: usize) -> usize {
        let start = self.line_start(pos);
        let end = pos.min(self.buf.len());
        let mut col = 0;
        for &b in &self.buf[start..end] {
            col += if b == b'\t' { 4 } else { 1 };
        }
        col
    }

    fn move_vertical(&mut self, down: bool) {
        let row = self.row_of(self.pos);
        let lines = self.line_count();
        let want = if down {
            if row + 1 >= lines {
                return;
            }
            row + 1
        } else {
            if row == 0 {
                return;
            }
            row - 1
        };
        let old_col = self.pos - self.line_start(self.pos);
        let start = self.row_start(want);
        let end = self.line_end(start);
        let len = end - start;
        self.pos = start + old_col.min(len.saturating_sub(1));
    }

    fn insert_byte(&mut self, b: u8) {
        let start = self.line_start(self.pos);
        let end = self.line_end(self.pos);
        if end - start >= MAX_LINE || self.buf.len() >= MAX_BUF {
            return;
        }
        self.buf.insert(self.pos, b);
        self.pos += 1;
        self.dirty = true;
    }

    fn delete_char(&mut self) {
        let end = self.line_end(self.pos);
        if self.pos >= end {
            return;
        }
        self.buf.remove(self.pos);
        let start = self.line_start(self.pos);
        let end = self.line_end(self.pos);
        if end > start {
            self.pos = self.pos.min(end - 1).max(start);
        } else {
            self.pos = start;
        }
        self.dirty = true;
    }

    fn save(&self) -> Result<usize, ()> {
        let fd = open_cstr(self.cpath(), O_WRONLY | O_CREAT | O_TRUNC);
        if fd < 0 {
            return Err(());
        }
        let fd = fd as u64;
        // A non-empty buffer is written with a final newline (vi's rule), so a
        // new file created by `:wq` ends on a complete line and `cat` leaves
        // the shell prompt at column 0. The buffer itself keeps no phantom
        // newline; the marker counts the bytes actually written.
        let needs_newline = !self.buf.is_empty() && self.buf.last() != Some(&b'\n');
        let ok = write_all(fd, &self.buf) && (!needs_newline || write_all(fd, b"\n"));
        let closed = close(fd) == 0;
        if ok && closed {
            Ok(self.buf.len() + usize::from(needs_newline))
        } else {
            Err(())
        }
    }

    fn announce_saved(&self, n: usize) {
        puts("\r\n");
        Line::new()
            .str("edit: saved ")
            .num(n as u64)
            .str("\n")
            .flush();
    }

    fn ready_marker(&self) {
        let mut line = Line::new();
        line.str("\r\nedit: ready ")
            .num(self.cols as u64)
            .str("x")
            .num(self.rows as u64)
            .str("\n")
            .flush();
    }

    fn draw_line(&self, row: usize, screen_row: usize) {
        let start = self.row_start(row);
        if start >= self.buf.len() {
            return;
        }
        let end = self.line_end(start);
        let mut line = Line::new();
        line.str("\x1b[").num(screen_row as u64).str(";1H");
        let mut col = 0usize;
        let mut emitted = 0usize;
        for &b in &self.buf[start..end] {
            let width = if b == b'\t' { 4 } else { 1 };
            if width == 4 {
                for _ in 0..4 {
                    if col >= self.left && emitted < self.cols {
                        line.bytes(b" ");
                        emitted += 1;
                    }
                    col += 1;
                }
            } else {
                if col >= self.left && emitted < self.cols {
                    let ch = if b.is_ascii_graphic() || b == b' ' {
                        b
                    } else {
                        b'?'
                    };
                    line.bytes(&[ch]);
                    emitted += 1;
                }
                col += 1;
            }
            if emitted >= self.cols {
                break;
            }
        }
        line.str("\x1b[K").flush();
    }

    fn draw_status(&self, row: usize, col: usize, lines: usize, bytes: usize) {
        let mode = match self.mode {
            Mode::Normal => "normal",
            Mode::Insert => "insert",
            Mode::Command => "command",
        };
        let mut line = Line::new();
        line.str("\x1b[").num(row as u64).str(";1H\x1b[7m");
        let max_path = self.cols.saturating_sub(32);
        let n = self.path_len.min(max_path);
        line.bytes(&self.path[..n])
            .str(" ")
            .num(col as u64)
            .str("/")
            .num(lines as u64)
            .str(" ")
            .num(bytes as u64)
            .str("B ")
            .str(mode)
            .str("\x1b[0m\x1b[K")
            .flush();
    }

    fn draw_command(&self, row: usize) {
        let mut line = Line::new();
        line.str("\x1b[").num(row as u64).str(";1H");
        if self.mode == Mode::Command {
            line.str(":").bytes(&self.cmd);
        } else {
            line.bytes(&self.msg);
        }
        line.str("\x1b[K").flush();
    }

    fn render(&mut self) {
        let row = self.row_of(self.pos);
        let lines = self.line_count();
        let page = self.rows.saturating_sub(2).max(1);
        if row < self.top {
            self.top = row;
        }
        if row >= self.top + page {
            self.top = row + 1 - page;
        }
        let dcol = self.display_col(self.pos);
        if dcol < self.left {
            self.left = dcol;
        }
        if dcol >= self.left + self.cols {
            self.left = dcol + 1 - self.cols;
        }

        let mut out = Line::new();
        out.str("\x1b[?25l\x1b[2J").flush();
        for i in 0..page {
            let r = self.top + i;
            if r >= lines {
                break;
            }
            self.draw_line(r, i + 1);
        }
        self.draw_status(self.rows - 1, row + 1, lines, self.buf.len());
        self.draw_command(self.rows);

        let (crow, ccol) = if self.mode == Mode::Command {
            (self.rows, (2 + self.cmd.len()).min(self.cols))
        } else {
            (1 + row - self.top, 1 + dcol - self.left)
        };
        let mut cursor = Line::new();
        cursor
            .str("\x1b[?25h\x1b[")
            .num(crow as u64)
            .str(";")
            .num(ccol as u64)
            .str("H")
            .flush();
    }

    fn handle(&mut self, b: u8) -> Option<Outcome> {
        let key = if b == 0x03 { 0x1b } else { b };
        match self.mode {
            Mode::Normal => self.normal_key(key),
            Mode::Insert => self.insert_key(key),
            Mode::Command => self.command_key(key),
        }
    }

    fn normal_key(&mut self, key: u8) -> Option<Outcome> {
        self.msg.clear();
        if self.pending_g {
            self.pending_g = false;
            if key == b'g' {
                self.pos = 0;
                self.top = 0;
                self.left = 0;
            }
            return None;
        }
        match key {
            b'h' => {
                let start = self.line_start(self.pos);
                if self.pos > start {
                    self.pos -= 1;
                }
            }
            b'l' => {
                let end = self.line_end(self.pos);
                if self.pos + 1 < end {
                    self.pos += 1;
                }
            }
            b'j' => self.move_vertical(true),
            b'k' => self.move_vertical(false),
            b'0' => self.pos = self.line_start(self.pos),
            b'$' => {
                let start = self.line_start(self.pos);
                let end = self.line_end(self.pos);
                self.pos = if end > start { end - 1 } else { start };
            }
            b'g' => self.pending_g = true,
            b'G' => {
                self.pos = self.row_start(self.line_count() - 1);
                self.top = self.row_of(self.pos);
            }
            b'x' => self.delete_char(),
            b'i' => {
                self.mode = Mode::Insert;
                self.msg.clear();
            }
            b'a' => {
                if self.pos < self.line_end(self.pos) {
                    self.pos += 1;
                }
                self.mode = Mode::Insert;
                self.msg.clear();
            }
            b'o' => {
                if self.buf.len() < MAX_BUF {
                    let end = self.line_end(self.pos);
                    self.buf.insert(end, b'\n');
                    self.pos = end + 1;
                    self.dirty = true;
                    self.mode = Mode::Insert;
                    self.msg.clear();
                }
            }
            b'O' => {
                if self.buf.len() < MAX_BUF {
                    let start = self.line_start(self.pos);
                    self.buf.insert(start, b'\n');
                    self.pos = start;
                    self.dirty = true;
                    self.mode = Mode::Insert;
                    self.msg.clear();
                }
            }
            b':' => {
                self.mode = Mode::Command;
                self.cmd.clear();
                self.msg.clear();
            }
            _ => {}
        }
        None
    }

    fn insert_key(&mut self, key: u8) -> Option<Outcome> {
        self.msg.clear();
        match key {
            0x1b => {
                self.mode = Mode::Normal;
                self.clamp_normal();
            }
            b'\r' | b'\n' => {
                if self.buf.len() < MAX_BUF {
                    self.buf.insert(self.pos, b'\n');
                    self.pos += 1;
                    self.dirty = true;
                }
            }
            0x7f | 0x08 => {
                if self.pos > 0 {
                    self.buf.remove(self.pos - 1);
                    self.pos -= 1;
                    self.dirty = true;
                }
            }
            b'\t' => self.insert_byte(b'\t'),
            b if (0x20..=0x7e).contains(&b) => self.insert_byte(b),
            _ => {}
        }
        None
    }

    fn command_key(&mut self, key: u8) -> Option<Outcome> {
        match key {
            0x1b => {
                self.mode = Mode::Normal;
                self.cmd.clear();
            }
            b'\r' | b'\n' => {
                let cmd = core::mem::take(&mut self.cmd);
                self.mode = Mode::Normal;
                return self.execute(&cmd);
            }
            0x7f | 0x08 => {
                if self.cmd.pop().is_none() {
                    self.mode = Mode::Normal;
                }
            }
            b if (0x20..=0x7e).contains(&b) && self.cmd.len() < 16 => {
                self.cmd.push(b);
            }
            _ => {}
        }
        None
    }

    fn execute(&mut self, cmd: &[u8]) -> Option<Outcome> {
        match cmd {
            b"" => None,
            b"w" => match self.save() {
                Ok(n) => {
                    self.dirty = false;
                    self.announce_saved(n);
                    None
                }
                Err(()) => Some(Outcome::Fatal("cannot write")),
            },
            b"wq" => match self.save() {
                Ok(n) => {
                    self.dirty = false;
                    Some(Outcome::SavedQuit(n))
                }
                Err(()) => Some(Outcome::Fatal("cannot write")),
            },
            b"q" => {
                if self.dirty {
                    self.msg.clear();
                    self.msg.extend_from_slice(b"edit: unsaved changes");
                    None
                } else {
                    Some(Outcome::Quit)
                }
            }
            b"q!" => Some(Outcome::Quit),
            _ => {
                self.msg.clear();
                self.msg.extend_from_slice(b"edit: unknown command");
                None
            }
        }
    }
}

fn load(path: &CStr) -> Result<Vec<u8>, LoadError> {
    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        // A missing file is an empty buffer.
        return Ok(Vec::with_capacity(MAX_BUF));
    }
    let fd = fd as u64;
    let mut buf = Vec::with_capacity(MAX_BUF);
    let mut chunk = [0u8; 4096];
    loop {
        let n = read(fd, &mut chunk);
        if n < 0 {
            let _ = close(fd);
            return Err(LoadError::CannotOpen);
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        if buf.len() + n > MAX_BUF {
            let _ = close(fd);
            return Err(LoadError::TooLarge);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let _ = close(fd);
    Ok(buf)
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
        puts("edit: usage: edit <file>\n");
        exit(1)
    }
    let path = unsafe { arg(argv, 1) };
    if path.to_bytes().len() > 255 {
        report("edit", path, "cannot open");
        exit(1)
    }

    let buf = match load(path) {
        Ok(b) => b,
        Err(LoadError::TooLarge) => {
            report("edit", path, "too large");
            exit(1)
        }
        Err(LoadError::CannotOpen) => {
            report("edit", path, "cannot open");
            exit(1)
        }
    };

    let mut orig = Termios::new();
    let saved_termios = tcgets(STDIN_FILENO, &mut orig) == 0;
    if saved_termios {
        let mut raw = orig;
        raw.lflag &= !(ICANON | ECHO | ECHOE | ISIG);
        raw.cc[VMIN] = 1;
        raw.cc[VTIME] = 0;
        let _ = tcsets(STDIN_FILENO, &raw);
    }

    let mut ws = ulib::Winsize::default();
    let (cols, rows) = if tiocgwinsz(STDIN_FILENO, &mut ws) == 0
        && ws.cols as usize > 0
        && ws.rows as usize >= 3
    {
        (ws.cols as usize, ws.rows as usize)
    } else {
        (DEFAULT_COLS, DEFAULT_ROWS)
    };

    let mut ed = Editor::new(buf, path, cols, rows);
    ed.render();
    ed.ready_marker();
    ed.render();
    let outcome = loop {
        let Some(key) = read_key() else {
            break Outcome::Quit;
        };
        if let Some(outcome) = ed.handle(key) {
            break outcome;
        }
        ed.render();
    };

    if saved_termios {
        let _ = tcsets(STDIN_FILENO, &orig);
    }
    puts("\r\n");
    match outcome {
        Outcome::Quit => {
            puts("edit: quit\n");
            exit(0)
        }
        Outcome::SavedQuit(n) => {
            Line::new()
                .str("edit: saved ")
                .num(n as u64)
                .str("\n")
                .flush();
            puts("edit: quit\n");
            exit(0)
        }
        Outcome::Fatal(reason) => {
            report("edit", path, reason);
            exit(1)
        }
    }
}
