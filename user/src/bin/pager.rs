//! `pager [file]`: read-only full-screen pager (file or stdin).
//!
//! Source: `pager <file>` reads a file (missing -> `pager: <path>: not found`,
//! directory -> `is a directory`; a non-tty stdin prints `not a tty` for the
//! keys, after the file checks). `pager` with no argument or `pager -` reads
//! stdin to EOF (piped/redirected input), keeping at most 512 KiB in the
//! buffer and counting the full length so truncation is still reported
//! (`pager: truncated <shown>/<total>`); keys then come from `/dev/tty` (the
//! controlling terminal, put in raw mode and restored on exit). A file is
//! read into one buffer of at most 512 KiB (allocated on demand in this
//! read-only process); a larger file is shown truncated, not rejected. `stat`
//! distinguishes missing paths and directories first.
//!
//! Keys: `f`/space next page, `b` previous, `j`/`k` one line, `g`/`G`
//! first/last, `h`/`l` horizontal scroll, ANSI arrows Left/Right (horizontal)
//! and Up/Down (line), Home/End (`ESC[H`/`ESC[F`, `ESC[1~`/`ESC[4~`,
//! `ESC[7~`/`ESC[8~`) first/last, PgUp/PgDn (`ESC[5~`/`ESC[6~`) page, Delete
//! ignored, `/pattern` search forward from the current top line (plain
//! case-sensitive substring, read until Enter; Esc or Ctrl-C cancels,
//! backspace edits, patterns up to 128 bytes; CSI keys in the search prompt
//! are ignored), `n` repeat the last search from the next line after the
//! current top, `q`/Ctrl-C/Esc quit (a lone Esc quits; an `ESC [ ...` sequence
//! is a key and does not quit). A failed search shows ` not found` appended to
//! the status line. Search input is not echoed while typed and the tty stays
//! in raw mode (ESC disambiguation polls for 100 ms with VMIN=0/VTIME=1,
//! restoring VMIN=1/VTIME=0). No regex or backward search. The pager has no
//! kana/kanji IME conversion: search text is raw UTF-8 byte input (invalid
//! sequences become U+FFFD); reading and search are read-only.
//!
//! Lines are rendered as valid UTF-8 in visual columns: tabs are four spaces,
//! wide glyphs occupy two columns, zero-width scalars are skipped, and
//! controls/malformed bytes display as `?`. A wide glyph that does not fit in
//! the last visible column is omitted (EL clears the tail); horizontal scroll
//! (`h`/`l`/arrows) moves in visual columns. When the 512 KiB buffer cap cuts a valid
//! UTF-8 scalar, the incomplete trailing bytes are trimmed so the shown buffer
//! ends on a scalar boundary; the truncation marker reports the trimmed shown
//! count over the true total size. A trailing newline adds no phantom line and
//! an empty file is one line.
//!
//! The tty is put in raw mode by the pager and restored on every exit after
//! raw. The first render emits one `ESC[2J`; later renders repaint every text
//! row with CUP+EL (no heap allocation per key; search buffers are fixed and
//! UTF-8 decoding is streaming).
//! The status line is reverse video on the bottom row and shows
//! `<file> <line>/<lines>` (stdin mode shows `-`) plus ` truncated` when the
//! buffer was capped. `pager: ready`/`truncated` are serial markers;
//! `pager: ok` is printed visibly after the tty is restored.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};

use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, display_unit_width, exit, open_cstr, puts, read, render_text_line, report, stat,
    tcgets, tcsets, text_width, tiocgwinsz, utf8_trim_incomplete_len, utf8_unit_len, Line, Stat,
    Termios, Utf8Accumulator, Utf8Feed, ECHO, ECHOE, ICANON, ISIG, KIND_DIR, O_RDONLY,
    STDIN_FILENO, VMIN, VTIME,
};

/// Largest file buffer (512 KiB, allocated on demand in this process).
/// Larger files are shown truncated.
const MAX_BUF: usize = 512 * 1024;
const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;

/// One decoded raw-mode key. ANSI CSI sequences (split across reads or not)
/// are distinguished from a lone Esc so `ESC [ A` never quits the pager.
#[derive(Clone, Copy)]
enum Key {
    Byte(u8),
    Esc,
    Seq(u8, u16),
    Ignore,
}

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
    /// One-shot status message (e.g. `not found`), empty normally.
    msg: [u8; 32],
    msg_len: usize,
    /// Last search pattern, reused.
    last: [u8; 128],
    last_len: usize,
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
        let rowbuf = Vec::with_capacity(cols.saturating_mul(4).saturating_add(4));
        let status = Vec::with_capacity(cols.saturating_mul(4).saturating_add(64));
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
            msg: [0u8; 32],
            msg_len: 0,
            last: [0u8; 128],
            last_len: 0,
            rowbuf,
            starts: Vec::with_capacity(text_rows),
            status,
            first: true,
        }
    }

    fn set_msg(&mut self, m: &[u8]) {
        let n = m.len().min(self.msg.len());
        self.msg[..n].copy_from_slice(&m[..n]);
        self.msg_len = n;
    }

    fn row_start(&self, row: usize) -> usize {
        if row == 0 {
            return 0;
        }
        let mut r = 0usize;
        for (i, &b) in self.buf.iter().enumerate() {
            if b == b'\n' {
                r += 1;
                if r == row {
                    return i + 1;
                }
            }
        }
        self.buf.len()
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
        if start >= self.buf.len() {
            self.rowbuf.clear();
            return;
        }
        let end = self.line_end(start);
        let start = start.min(end);
        render_text_line(
            &self.buf[start..end],
            self.left,
            self.cols,
            &mut self.rowbuf,
        );
    }

    fn build_status(&mut self) {
        self.status.clear();
        let max_path = self.cols.saturating_sub(32);
        let mut pi = 0usize;
        let mut used = 0usize;
        while pi < self.path_len {
            let n = utf8_unit_len(&self.path[pi..self.path_len]);
            if n == 0 {
                break;
            }
            let w = display_unit_width(&self.path[pi..pi + n]);
            if used + w > max_path {
                break;
            }
            self.status.extend_from_slice(&self.path[pi..pi + n]);
            used += w;
            pi += n;
        }
        self.status.push(b' ');
        push_num(&mut self.status, self.top + 1);
        self.status.push(b'/');
        push_num(&mut self.status, self.lines);
        if self.truncated {
            self.status.extend_from_slice(b" truncated");
        }
        if self.msg_len > 0 {
            self.status.push(b' ');
            self.status.extend_from_slice(&self.msg[..self.msg_len]);
        }
    }

    /// Search forward from line `start_row` for the last pattern.
    fn search_from(&mut self, start_row: usize) -> bool {
        if self.last_len == 0 || start_row >= self.lines {
            return false;
        }
        let mut row = start_row;
        while row < self.lines {
            let start = self.row_start(row);
            let end = self.line_end(start);
            let line = &self.buf[start..end];
            let pat = &self.last[..self.last_len];
            if pat.len() <= line.len() {
                let mut i = 0usize;
                while i + pat.len() <= line.len() {
                    if !is_continuation(line[i]) && &line[i..i + pat.len()] == pat {
                        self.top = row;
                        return true;
                    }
                    i += 1;
                }
            }
            row += 1;
        }
        false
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
                None => self.rowbuf.clear(),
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

    /// Apply one key. Returns true to quit. `keys` is needed by the search
    /// prompt so split escape sequences inside search input are consumed as
    /// keys instead of cancelling the prompt.
    fn key(&mut self, key: Key, keys: &mut KeyReader) -> bool {
        self.msg_len = 0;
        let max_top = self.lines.saturating_sub(self.text_rows);
        let b = match key {
            Key::Byte(b) => b,
            Key::Esc => return true,
            Key::Ignore => return false,
            Key::Seq(final_byte, param) => {
                match final_byte {
                    b'A' => self.top = self.top.saturating_sub(1),
                    b'B' => self.top = (self.top + 1).min(max_top),
                    b'C' => {
                        let max_left = self.max_width.saturating_sub(self.cols);
                        self.left = (self.left + 1).min(max_left);
                    }
                    b'D' => self.left = self.left.saturating_sub(1),
                    b'H' => self.top = 0,
                    b'F' => self.top = max_top,
                    b'~' => match param {
                        1 | 7 => self.top = 0,
                        4 | 8 => self.top = max_top,
                        5 => self.top = self.top.saturating_sub(self.text_rows),
                        6 => self.top = (self.top + self.text_rows).min(max_top),
                        _ => {}
                    },
                    _ => {}
                }
                return false;
            }
        };
        match b {
            b'q' | 0x03 | 0x1b => return true,
            b'/' => {
                let mut pat = [0u8; 128];
                let mut plen = 0usize;
                let mut acc = Utf8Accumulator::new();
                loop {
                    let Some(k) = keys.next_key() else {
                        return false;
                    };
                    let c = match k {
                        Key::Byte(c) => c,
                        Key::Esc => return false,
                        Key::Ignore | Key::Seq(..) => continue,
                    };
                    if c == b'\r' || c == b'\n' {
                        acc.reset();
                        break;
                    }
                    if c == 0x03 {
                        return false;
                    }
                    if c == 0x7f || c == 0x08 {
                        if acc.pending() {
                            acc.reset();
                        } else if plen > 0 {
                            plen = prev_scalar_start(&pat[..plen]);
                        }
                        continue;
                    }
                    if c < 0x80 {
                        if acc.pending() {
                            acc.reset();
                            if plen + 3 <= pat.len() {
                                pat[plen..plen + 3].copy_from_slice(&FFFD_BYTES);
                                plen += 3;
                            }
                        }
                        if (0x20..=0x7e).contains(&c) && plen < pat.len() {
                            pat[plen] = c;
                            plen += 1;
                        }
                        continue;
                    }
                    loop {
                        match acc.feed(c) {
                            Utf8Feed::Pending => break,
                            Utf8Feed::Scalar(bytes, len, cp) => {
                                let n = len as usize;
                                if !(0x80..=0x9F).contains(&cp) && plen + n <= pat.len() {
                                    pat[plen..plen + n].copy_from_slice(&bytes[..n]);
                                    plen += n;
                                }
                                break;
                            }
                            Utf8Feed::Invalid { retry } => {
                                if plen + 3 <= pat.len() {
                                    pat[plen..plen + 3].copy_from_slice(&FFFD_BYTES);
                                    plen += 3;
                                }
                                if !retry {
                                    break;
                                }
                            }
                        }
                    }
                }
                if plen > 0 {
                    self.last[..plen].copy_from_slice(&pat[..plen]);
                    self.last_len = plen;
                    if !self.search_from(self.top) {
                        self.set_msg(b"not found");
                    }
                }
            }
            b'n' => {
                if self.last_len > 0 && !self.search_from(self.top + 1) {
                    self.set_msg(b"not found");
                }
            }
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

/// U+FFFD replacement bytes for malformed search input.
const FFFD_BYTES: [u8; 3] = [0xEF, 0xBF, 0xBD];

fn is_continuation(b: u8) -> bool {
    (b & 0xC0) == 0x80
}

/// Start of the last scalar/unit in valid UTF-8 search bytes.
fn prev_scalar_start(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let mut p = bytes.len() - 1;
    while p > 0 && is_continuation(bytes[p]) {
        p -= 1;
    }
    p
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
    for line in buf.split(|&b| b == b'\n') {
        max = max.max(text_width(line));
    }
    max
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
    if capped && buf.len() == MAX_BUF {
        let keep = utf8_trim_incomplete_len(&buf);
        buf.truncate(keep);
    }
    Ok((buf, capped))
}

/// Raw-mode key reader with a short poll window after ESC so a lone Esc is
/// still the quit key while a split CSI sequence is decoded as one key.
/// Blocking reads use VMIN=1/VTIME=0; only ESC disambiguation and CSI
/// continuation polls switch to VMIN=0/VTIME=1 (100 ms) and restore.
struct KeyReader {
    fd: u64,
    wait: Termios,
    poll: Termios,
    pushback: Option<u8>,
}

impl KeyReader {
    fn new(fd: u64, wait: Termios, poll: Termios) -> Self {
        KeyReader {
            fd,
            wait,
            poll,
            pushback: None,
        }
    }

    fn read_blocking(&self) -> Option<u8> {
        let mut b = [0u8; 1];
        if read(self.fd, &mut b) == 1 {
            Some(b[0])
        } else {
            None
        }
    }

    fn read_poll(&self) -> Option<u8> {
        if tcsets(self.fd, &self.poll) != 0 {
            return None;
        }
        let mut b = [0u8; 1];
        let n = read(self.fd, &mut b);
        let _ = tcsets(self.fd, &self.wait);
        if n == 1 {
            Some(b[0])
        } else {
            None
        }
    }

    fn next_key(&mut self) -> Option<Key> {
        let b = match self.pushback.take() {
            Some(b) => b,
            None => self.read_blocking()?,
        };
        if b != 0x1b {
            return Some(Key::Byte(b));
        }
        let Some(n) = self.read_poll() else {
            return Some(Key::Esc);
        };
        if n != b'[' {
            self.pushback = Some(n);
            return Some(Key::Esc);
        }
        let mut num: u32 = 0;
        let mut has = false;
        let mut valid = true;
        loop {
            let Some(c) = self.read_poll() else {
                return Some(Key::Ignore);
            };
            if c.is_ascii_digit() {
                num = num.saturating_mul(10).saturating_add((c - b'0') as u32);
                has = true;
            } else if c == b';' || c == b'?' {
                valid = false;
            } else if c == 0x1b {
                self.pushback = Some(0x1b);
                return Some(Key::Ignore);
            } else if (0x40..=0x7e).contains(&c) {
                if !valid {
                    return Some(Key::Ignore);
                }
                let param = if has {
                    num.min(u16::MAX as u32) as u16
                } else {
                    0
                };
                return Some(Key::Seq(c, param));
            } else if !(0x20..0x7f).contains(&c) {
                return Some(Key::Ignore);
            }
        }
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc > 2 {
        puts("pager: usage: pager [file]\n");
        exit(1)
    }
    let mut stdin_mode = argc < 2;
    let mut path: &CStr = c"-";
    if argc == 2 {
        let p = unsafe { arg(argv, 1) };
        if p.to_bytes() == b"-" {
            stdin_mode = true;
        } else {
            path = p;
        }
    }

    let mut buf: Vec<u8>;
    let truncated: bool;
    let mut size: u64;
    if stdin_mode {
        buf = Vec::with_capacity(MAX_BUF);
        let mut chunk = [0u8; 4096];
        size = 0;
        loop {
            let n = read(STDIN_FILENO, &mut chunk);
            if n < 0 {
                report("pager", c"-", "read error");
                exit(1)
            }
            if n == 0 {
                break;
            }
            size += n as u64;
            if buf.len() < MAX_BUF {
                let take = (MAX_BUF - buf.len()).min(n as usize);
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        truncated = size > MAX_BUF as u64;
        if truncated && buf.len() == MAX_BUF {
            let keep = utf8_trim_incomplete_len(&buf);
            buf.truncate(keep);
        }
    } else {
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
        match load_file(path, st.size) {
            Ok((b, t)) => {
                buf = b;
                truncated = t;
                size = st.size;
            }
            Err(()) => {
                report("pager", path, "cannot open");
                exit(1)
            }
        }
    }

    // File mode keeps the original contract: a non-tty stdin is refused before
    // any raw-mode change. Stdin mode reads content from fd 0 and keys from
    // the controlling terminal (/dev/tty), which must be openable.
    let tty = if stdin_mode {
        let t = open_cstr(c"/dev/tty", O_RDONLY);
        if t < 0 {
            report("pager", path, "not a tty");
            exit(1)
        }
        t as u64
    } else {
        STDIN_FILENO
    };
    let mut orig = Termios::new();
    if tcgets(tty, &mut orig) != 0 {
        if stdin_mode {
            let _ = close(tty);
        }
        report("pager", path, "not a tty");
        exit(1)
    }

    let mut raw = orig;
    raw.lflag &= !(ICANON | ECHO | ECHOE | ISIG);
    raw.cc[VMIN] = 1;
    raw.cc[VTIME] = 0;
    if tcsets(tty, &raw) != 0 {
        if stdin_mode {
            let _ = close(tty);
        }
        report("pager", path, "not a tty");
        exit(1)
    }
    let mut raw_poll = raw;
    raw_poll.cc[VMIN] = 0;
    raw_poll.cc[VTIME] = 1;
    let mut keys = KeyReader::new(tty, raw, raw_poll);

    let mut ws = ulib::Winsize::default();
    let (cols, rows) =
        if tiocgwinsz(tty, &mut ws) == 0 && ws.cols as usize > 0 && ws.rows as usize >= 2 {
            (ws.cols as usize, ws.rows as usize)
        } else {
            (DEFAULT_COLS, DEFAULT_ROWS)
        };

    let mut pager = Pager::new(buf, path, cols, rows, truncated, size);
    if truncated {
        pager.truncated_marker();
    }
    pager.ready_marker();
    pager.render();

    while let Some(key) = keys.next_key() {
        if pager.key(key, &mut keys) {
            break;
        }
        pager.render();
    }

    let _ = tcsets(tty, &orig);
    if stdin_mode {
        let _ = close(tty);
    }
    puts("\x1b[?25h\r\npager: ok\n");
    exit(0)
}
