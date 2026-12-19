//! `edit`: a small vi-like full-screen text editor.
//!
//! Normal mode: `h/j/k/l`, `0`, `$`, `gg`, `G`, `x`, `i`, `a`, `o`, `O`,
//! `yy` (yank current line), `dd` (yank + delete current line), `p` (paste
//! the yanked line after the current line), `u` (one-level undo), `n`
//! (repeat the last search), and `/pattern` (search forward from the cursor
//! for a plain, case-sensitive ASCII substring; Enter runs it, Esc/Ctrl-C
//! cancels, backspace edits, up to 63 chars). A failed search shows
//! `not found` on the message line.
//! Insert mode: printable ASCII, Enter, Backspace (0x08/0x7f) and Esc.
//! Command mode: `:w`, `:q`, `:wq`, `:q!`, and `:N` (go to 1-based line N,
//! clamped to 1..line count; `:0` also goes to line 1).
//!
//! Undo is one level: a full-buffer snapshot (a second `Vec<u8>` of at most
//! 64 KiB, allocated on the first modifying command) is taken before `x`,
//! before entering insert mode (`i`/`a`/`o`/`O`, so one `u` undoes the whole
//! insert session), before `dd`, and before a successful `p`. `u` restores the
//! buffer, cursor and dirty flag once and then clears the snapshot (no redo).
//!
//! Yank/paste is single-line: `yy` stores the current line's bytes without
//! its newline; `p` inserts a new line with those bytes after the current
//! line (creating a newline separator when the current line is the last
//! unterminated line) and puts the cursor at its start. `dd` yanks the line
//! and deletes it. Paste refuses a result over 64 KiB (or a yanked line over
//! 1024 bytes, which cannot occur because edits enforce the line limit).
//! No arrow-key parsing (the console emits no decoded arrows and ESC is the
//! mode key); search is ASCII substring only, no regex or backward search.
//!
//! The editor puts the console tty in raw mode itself, draws with the P8.0
//! VT subset (`ESC[2J`, CUP, EL, SGR reverse, DECTCEM), and restores the
//! original `Termios` for every path after raw mode starts. Files are limited
//! to 64 KiB and lines to 1024 bytes. A save writes the target's 8.3 alias
//! `FILE.TMP`, closes/commits it, and `sync`s; if `FILE` exists it moves
//! `FILE` to `FILE.BAK`, moves `FILE.TMP` to `FILE`, then unlinks `FILE.BAK`
//! (P9). The startup recovery sweep resolves TMP/BAK after a crash. A
//! non-empty buffer is written with a final newline; a failed save removes the
//! temp where possible and keeps the buffer.
//!
//! Lines: the empty buffer has one line; otherwise the line count is the
//! number of newlines plus one if the buffer does not end in a newline. A
//! trailing newline terminates the last line and does not add an empty line.
//!
//! Rendering keeps a page x cols shadow of the visible text rows and rewrites
//! only rows that changed. After the first clear, a keystroke that only moves
//! the cursor emits just CUP + DECTCEM show.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};

use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, exit, open_cstr, puts, read, rename, report, sleep_ms, stat, sync, tcgets, tcsets,
    tiocgwinsz, unlink, write_all, Line, Stat, Termios, ECHO, ECHOE, ICANON, ISIG, KIND_DIR,
    O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY, RENAME_REPLACE, STDIN_FILENO, VMIN, VTIME,
};

/// Largest file the editor accepts, and the capacity reserved for it.
const MAX_BUF: usize = 64 * 1024;
/// Longest line accepted from an insert or a join.
const MAX_LINE: usize = 1024;
/// `winsize` fallback when the console cannot report a size.
const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Insert,
    Command,
    Search,
}

#[derive(Clone, Copy)]
enum LoadError {
    CannotOpen,
    TooLarge,
}

enum Outcome {
    Quit,
    SavedQuit(usize),
}

struct Editor {
    buf: Vec<u8>,
    /// Byte offset of the cursor (a character in normal mode, an insertion
    /// point in insert mode).
    pos: usize,
    /// Desired display column for `j`/`k`, with tabs expanded to 4.
    want_col: usize,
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
    pending_y: bool,
    pending_d: bool,
    /// One-level undo snapshot (allocated on first modifying command).
    undo_buf: Vec<u8>,
    undo_pos: usize,
    undo_dirty: bool,
    undo_valid: bool,
    /// Last search pattern (fixed buffer, no per-key allocation).
    last_search: [u8; 64],
    last_len: usize,
    /// Single-line yank buffer, reused.
    yank: Vec<u8>,
    yank_valid: bool,
    /// Last rendered text rows, page x cols, space-filled.
    shadow: Vec<u8>,
    /// Scratch row expansion, cols bytes.
    rowbuf: Vec<u8>,
    /// Visible row starts, reused across renders (capacity page).
    starts: Vec<usize>,
    /// Current/last status text (no escapes), compared to avoid redraws.
    status_buf: Vec<u8>,
    status_shadow: Vec<u8>,
    /// Current/last command/message-line text.
    cmd_buf: Vec<u8>,
    cmd_shadow: Vec<u8>,
    needs_clear: bool,
    /// Set after `:w` writes its marker (which can scroll the screen): force
    /// every text/status/command row to be rewritten in place, no ESC[2J.
    repaint: bool,
}

/// A save alias stem derived from the target: `NOTE` for an 8.3 target, or a
/// deterministic 8.3-safe `E` + 7 hex digits for an LFN. The same stem is used
/// for `.TMP` and `.BAK`, and it never equals the target's own name.
fn alias_stem(path: &[u8], out: &mut [u8; 8]) -> usize {
    let slash = path.iter().rposition(|&b| b == b'/');
    let dir_len = slash.map(|i| i + 1).unwrap_or(0);
    let base = &path[dir_len..];
    let dot = base.iter().rposition(|&b| b == b'.');
    let (stem, ext) = match dot {
        Some(i) => (&base[..i], &base[i + 1..]),
        None => (base, &[][..]),
    };
    let valid = !stem.is_empty()
        && stem.len() <= 8
        && ext.len() <= 3
        && stem
            .iter()
            .chain(ext)
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_');
    if valid {
        for (i, &b) in stem.iter().enumerate() {
            out[i] = b.to_ascii_uppercase();
        }
        let mut candidate = [0u8; 12];
        candidate[..stem.len()].copy_from_slice(&out[..stem.len()]);
        candidate[stem.len()..stem.len() + 4].copy_from_slice(b".TMP");
        let tmp_len = stem.len() + 4;
        let tmp_collides = candidate[..tmp_len].eq_ignore_ascii_case(base);
        candidate[stem.len()..stem.len() + 4].copy_from_slice(b".BAK");
        let bak_len = stem.len() + 4;
        let bak_collides = candidate[..bak_len].eq_ignore_ascii_case(base);
        if !tmp_collides && !bak_collides {
            return stem.len();
        }
    }
    let mut h = 0x811c9dc5u32;
    for &b in base {
        h ^= b.to_ascii_uppercase() as u32;
        h = h.wrapping_mul(0x01000193);
    }
    out[0] = b'E';
    for (i, slot) in out[1..].iter_mut().enumerate() {
        *slot = b"0123456789ABCDEF"[((h >> (24 - i * 4)) & 0xf) as usize];
    }
    8
}

/// Build `<dir>/<stem><ext>` where `ext` is `.TMP` or `.BAK`.
fn alias_path<'a>(path: &[u8], ext: &[u8], out: &'a mut [u8; 256]) -> Option<&'a CStr> {
    let slash = path.iter().rposition(|&b| b == b'/');
    let dir_len = slash.map(|i| i + 1).unwrap_or(0);
    let mut stem = [0u8; 8];
    let stem_len = alias_stem(path, &mut stem);
    let len = dir_len + stem_len + ext.len();
    if len >= out.len() {
        return None;
    }
    out[..dir_len].copy_from_slice(&path[..dir_len]);
    out[dir_len..dir_len + stem_len].copy_from_slice(&stem[..stem_len]);
    out[dir_len + stem_len..len].copy_from_slice(ext);
    out[len] = 0;
    CStr::from_bytes_with_nul(&out[..=len]).ok()
}

fn save_test_mode() -> bool {
    let mut st = Stat { size: 0, kind: 0 };
    stat(c"/SAVE.HOLD", &mut st) == 0
}

fn same_contents(a: &CStr, b: &CStr) -> bool {
    let fa = open_cstr(a, O_RDONLY);
    if fa < 0 {
        return false;
    }
    let fb = open_cstr(b, O_RDONLY);
    if fb < 0 {
        let _ = close(fa as u64);
        return false;
    }
    let (fa, fb) = (fa as u64, fb as u64);
    let mut ba = [0u8; 512];
    let mut bb = [0u8; 512];
    loop {
        let na = read(fa, &mut ba);
        let nb = read(fb, &mut bb);
        if na < 0 || nb < 0 || na != nb {
            let _ = close(fa);
            let _ = close(fb);
            return false;
        }
        if na == 0 {
            let _ = close(fa);
            let _ = close(fb);
            return true;
        }
        let n = na as usize;
        if ba[..n] != bb[..n] {
            let _ = close(fa);
            let _ = close(fb);
            return false;
        }
    }
}

fn recovery_unresolved(path: &CStr) {
    if save_test_mode() {
        puts("recovery: unresolved ");
        let _ = write_all(1, path.to_bytes());
        puts("\n");
    } else {
        report("edit", path, "recovery unresolved");
    }
}

/// Apply the target's TMP/BAK recovery rules before loading it. Returns false
/// when a same-sector rename or unlink fails; the files are left in place.
fn recover(path: &CStr) -> bool {
    let pb = path.to_bytes();
    let mut tmpbuf = [0u8; 256];
    let mut bakbuf = [0u8; 256];
    let (Some(tmp), Some(bak)) = (
        alias_path(pb, b".TMP", &mut tmpbuf),
        alias_path(pb, b".BAK", &mut bakbuf),
    ) else {
        recovery_unresolved(path);
        return false;
    };
    let mut st = Stat { size: 0, kind: 0 };
    let file = stat(path, &mut st) == 0;
    let tmp_exists = stat(tmp, &mut st) == 0;
    let bak_exists = stat(bak, &mut st) == 0;
    let mut ok = true;
    if file {
        if bak_exists {
            // Same bytes means the crash left two names on one chain: replace
            // through rename so no chain is freed under the survivor.
            if same_contents(path, bak) {
                if rename(bak, path, RENAME_REPLACE) != 0 {
                    ok = false;
                }
            } else if unlink(bak) != 0 {
                ok = false;
            }
        }
        if ok && tmp_exists {
            if same_contents(path, tmp) {
                if rename(tmp, path, RENAME_REPLACE) != 0 {
                    ok = false;
                }
            } else if unlink(tmp) != 0 {
                ok = false;
            }
        }
    } else if tmp_exists {
        if rename(tmp, path, 0) != 0 || (bak_exists && unlink(bak) != 0) {
            ok = false;
        }
    } else if bak_exists && rename(bak, path, 0) != 0 {
        ok = false;
    }
    if !ok {
        recovery_unresolved(path);
    }
    ok
}

impl Editor {
    fn new(buf: Vec<u8>, path: &CStr, cols: usize, rows: usize) -> Editor {
        let bytes = path.to_bytes();
        let mut p = [0u8; 256];
        let n = bytes.len().min(255);
        p[..n].copy_from_slice(&bytes[..n]);
        let cols = cols.max(1);
        let rows = rows.max(3);
        let page = rows - 2;
        let mut shadow = Vec::new();
        shadow.resize(page * cols, b' ');
        let mut rowbuf = Vec::new();
        rowbuf.resize(cols, b' ');
        let starts = Vec::with_capacity(page);
        Editor {
            buf,
            pos: 0,
            want_col: 0,
            mode: Mode::Normal,
            path: p,
            path_len: n,
            cols,
            rows,
            top: 0,
            left: 0,
            dirty: false,
            cmd: Vec::new(),
            msg: Vec::new(),
            pending_g: false,
            pending_y: false,
            pending_d: false,
            undo_buf: Vec::new(),
            undo_pos: 0,
            undo_dirty: false,
            undo_valid: false,
            last_search: [0u8; 64],
            last_len: 0,
            yank: Vec::new(),
            yank_valid: false,
            shadow,
            rowbuf,
            starts,
            status_buf: Vec::new(),
            status_shadow: Vec::new(),
            cmd_buf: Vec::new(),
            cmd_shadow: Vec::new(),
            needs_clear: true,
            repaint: false,
        }
    }

    fn page(&self) -> usize {
        self.rows.saturating_sub(2).max(1)
    }

    fn cpath(&self) -> &CStr {
        CStr::from_bytes_with_nul(&self.path[..=self.path_len]).unwrap()
    }

    fn line_count(&self) -> usize {
        if self.buf.is_empty() {
            return 1;
        }
        let newlines = self.buf.iter().filter(|&&b| b == b'\n').count();
        if self.buf.ends_with(b"\n") {
            newlines
        } else {
            newlines + 1
        }
    }

    fn row_of(&self, pos: usize) -> usize {
        let end = pos.min(self.buf.len());
        let newlines = self.buf[..end].iter().filter(|&&b| b == b'\n').count();
        newlines.min(self.line_count() - 1)
    }

    fn line_start(&self, pos: usize) -> usize {
        let end = pos.min(self.buf.len());
        match self.buf[..end].iter().rposition(|&b| b == b'\n') {
            Some(i) => i + 1,
            None => 0,
        }
    }

    fn line_end(&self, start: usize) -> usize {
        let start = start.min(self.buf.len());
        match self.buf[start..].iter().position(|&b| b == b'\n') {
            Some(i) => start + i,
            None => self.buf.len(),
        }
    }

    fn row_start(&self, row: usize) -> usize {
        if row == 0 {
            return 0;
        }
        let mut r = 0;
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

    fn clamp_normal(&mut self) {
        let start = self.line_start(self.pos);
        let end = self.line_end(start);
        if end > start {
            self.pos = self.pos.min(end - 1).max(start);
        } else {
            self.pos = start;
        }
    }

    fn display_col(&self, pos: usize) -> usize {
        let start = self.line_start(pos);
        let end = self.line_end(start).min(pos);
        let mut col = 0;
        for &b in &self.buf[start..end] {
            col += if b == b'\t' { 4 } else { 1 };
        }
        col
    }

    /// Map a display column on the line starting at `start` to a byte offset.
    /// A column inside a tab maps to the tab; a past-the-end column maps to
    /// the last byte (or the start of an empty line).
    fn pos_for_display_col(&self, start: usize, want: usize) -> usize {
        let end = self.line_end(start);
        if end == start {
            return start;
        }
        let mut col = 0;
        let mut i = start;
        while i < end {
            let w = if self.buf[i] == b'\t' { 4 } else { 1 };
            if want < col + w {
                return i;
            }
            col += w;
            i += 1;
            if col == want && i < end {
                return i;
            }
        }
        end - 1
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
        let start = self.row_start(want);
        self.pos = self.pos_for_display_col(start, self.want_col);
    }

    fn insert_byte(&mut self, b: u8) {
        let start = self.line_start(self.pos);
        let end = self.line_end(start);
        if end - start >= MAX_LINE || self.buf.len() >= MAX_BUF {
            return;
        }
        self.buf.insert(self.pos, b);
        self.pos += 1;
        self.dirty = true;
        self.want_col = self.display_col(self.pos);
    }

    fn delete_char(&mut self) {
        let end = self.line_end(self.pos);
        if self.pos >= end {
            return;
        }
        self.buf.remove(self.pos);
        let start = self.line_start(self.pos);
        let end = self.line_end(start);
        if end > start {
            self.pos = self.pos.min(end - 1).max(start);
        } else {
            self.pos = start;
        }
        self.dirty = true;
        self.want_col = self.display_col(self.pos);
    }

    fn open_below(&mut self) {
        let end = self.line_end(self.pos);
        if self.buf.len() >= MAX_BUF {
            return;
        }
        if end == self.buf.len() && !self.buf.ends_with(b"\n") {
            // Two newlines: the first terminates the last content line, the
            // second creates the new empty line (a single trailing newline
            // is not an extra line).
            if self.buf.len() + 2 > MAX_BUF {
                return;
            }
            self.buf.extend_from_slice(b"\n\n");
        } else {
            self.buf.insert(end, b'\n');
        }
        self.pos = end + 1;
        self.dirty = true;
        self.mode = Mode::Insert;
        self.msg.clear();
        self.want_col = 0;
    }

    /// Save the full buffer/cursor/dirty state for the one-level undo.
    fn snapshot(&mut self) {
        self.undo_buf.clear();
        self.undo_buf.extend_from_slice(&self.buf);
        self.undo_pos = self.pos;
        self.undo_dirty = self.dirty;
        self.undo_valid = true;
    }

    fn undo(&mut self) {
        if !self.undo_valid {
            self.show_error("nothing to undo");
            return;
        }
        self.buf.clear();
        self.buf.extend_from_slice(&self.undo_buf);
        self.pos = self.undo_pos.min(self.buf.len());
        self.dirty = self.undo_dirty;
        self.undo_valid = false;
        self.mode = Mode::Normal;
        self.clamp_normal();
        self.want_col = self.display_col(self.pos);
    }

    fn yank_line(&mut self) {
        let start = self.line_start(self.pos);
        let end = self.line_end(start);
        self.yank.clear();
        self.yank.extend_from_slice(&self.buf[start..end]);
        self.yank_valid = true;
        self.msg.clear();
    }

    fn delete_current_line(&mut self) {
        let len = self.buf.len();
        if len == 0 {
            return;
        }
        let start = self.line_start(self.pos);
        let end = self.line_end(start);
        let (rstart, rend) = if end < len {
            (start, end + 1)
        } else if start > 0 {
            (start - 1, end)
        } else {
            (0, end)
        };
        if rend <= rstart {
            return;
        }
        self.yank.clear();
        self.yank.extend_from_slice(&self.buf[start..end]);
        self.yank_valid = true;
        self.snapshot();
        let _ = self.buf.drain(rstart..rend);
        self.pos = rstart.min(self.buf.len());
        self.clamp_normal();
        self.dirty = true;
        self.want_col = self.display_col(self.pos);
        self.msg.clear();
    }

    fn paste_after(&mut self) {
        if !self.yank_valid {
            return;
        }
        let ylen = self.yank.len();
        if ylen > MAX_LINE {
            return;
        }
        let start = self.line_start(self.pos);
        let end = self.line_end(start);
        let len = self.buf.len();
        if len == 0 && ylen == 0 {
            return;
        }
        if len + ylen + 1 > MAX_BUF {
            return;
        }
        let terminated = end < len;
        self.snapshot();
        let at = if terminated {
            let at0 = end + 1;
            self.buf.insert(at0, b'\n');
            at0
        } else {
            self.buf.push(b'\n');
            self.buf.len()
        };
        let mut k = 0usize;
        while k < ylen {
            let b = self.yank[k];
            self.buf.insert(at + k, b);
            k += 1;
        }
        self.pos = at.min(self.buf.len());
        self.clamp_normal();
        self.dirty = true;
        self.want_col = self.display_col(self.pos);
        self.msg.clear();
    }

    fn search(&mut self, pattern: &[u8], from: usize) {
        if pattern.is_empty() {
            return;
        }
        let n = pattern.len().min(self.last_search.len());
        self.last_search[..n].copy_from_slice(&pattern[..n]);
        self.last_len = n;
        let start = from.min(self.buf.len());
        let mut found: Option<usize> = None;
        let mut i = start;
        while i + n <= self.buf.len() {
            if self.buf[i..i + n] == self.last_search[..n] {
                found = Some(i);
                break;
            }
            i += 1;
        }
        match found {
            Some(p) => {
                self.pos = p;
                self.want_col = self.display_col(self.pos);
                self.msg.clear();
            }
            None => self.show_error("not found"),
        }
    }

    fn repeat_search(&mut self) {
        if self.last_len == 0 {
            return;
        }
        let pat = self.last_search;
        let n = self.last_len;
        let start = (self.pos + 1).min(self.buf.len());
        let mut found: Option<usize> = None;
        let mut i = start;
        while i + n <= self.buf.len() {
            if self.buf[i..i + n] == pat[..n] {
                found = Some(i);
                break;
            }
            i += 1;
        }
        match found {
            Some(p) => {
                self.pos = p;
                self.want_col = self.display_col(self.pos);
                self.msg.clear();
            }
            None => self.show_error("not found"),
        }
    }

    fn temp_path<'a>(&self, buf: &'a mut [u8; 256]) -> Option<&'a CStr> {
        alias_path(&self.path[..self.path_len], b".TMP", buf)
    }

    fn bak_path<'a>(&self, buf: &'a mut [u8; 256]) -> Option<&'a CStr> {
        alias_path(&self.path[..self.path_len], b".BAK", buf)
    }

    /// Test hook used by the crash shard: a root `SAVE.HOLD` makes each save
    /// marker pause long enough for the host to kill QEMU. `marker` is printed
    /// only in that test mode, so a normal save stays quiet.
    fn save_mark(marker: &str) -> bool {
        if save_test_mode() {
            puts(marker);
            sleep_ms(1000);
            return true;
        }
        false
    }

    fn save(&self) -> Result<usize, ()> {
        let mut tmpbuf = [0u8; 256];
        let mut bakbuf = [0u8; 256];
        let tmp = self.temp_path(&mut tmpbuf).ok_or(())?;
        let bak = self.bak_path(&mut bakbuf).ok_or(())?;
        let fd = open_cstr(tmp, O_WRONLY | O_CREAT | O_TRUNC);
        if fd < 0 {
            return Err(());
        }
        let fd = fd as u64;
        // A non-empty buffer is written with a final newline (vi's rule), so
        // a new file created by `:wq` ends on a complete line. The buffer
        // itself keeps no phantom newline; the marker counts written bytes.
        let needs_newline = !self.buf.is_empty() && !self.buf.ends_with(b"\n");
        let ok = write_all(fd, &self.buf) && (!needs_newline || write_all(fd, b"\n"));
        let closed = close(fd) == 0;
        if !ok || !closed || sync() != 0 {
            let _ = unlink(tmp);
            return Err(());
        }
        Self::save_mark("\r\nsave: temp-write\n");

        let mut st = Stat { size: 0, kind: 0 };
        let target_exists = stat(self.cpath(), &mut st) == 0;
        // A stale backup cannot be replaced by FAT rename; target existence
        // decides whether the backup is old data or a leftover.
        if stat(bak, &mut st) == 0 && unlink(bak) != 0 {
            let _ = unlink(tmp);
            return Err(());
        }
        if target_exists {
            if rename(self.cpath(), bak, 0) != 0 {
                let _ = unlink(tmp);
                return Err(());
            }
            Self::save_mark("\r\nsave: rename\n");
        }
        if rename(tmp, self.cpath(), 0) != 0 {
            // Restore the old target when possible. If the restore also fails,
            // leave TMP and BAK for recovery; never delete the only copy.
            let _ = rename(bak, self.cpath(), 0);
            if stat(self.cpath(), &mut st) == 0 {
                let _ = unlink(tmp);
            }
            return Err(());
        }
        Self::save_mark("\r\nsave: renamed\n");
        if stat(bak, &mut st) == 0 && (unlink(bak) != 0 || sync() != 0) {
            return Err(());
        }
        Self::save_mark("\r\nsave: old-or-new\n");
        Ok(self.buf.len() + usize::from(needs_newline))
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

    /// Refill `starts` with the visible row starts (`top..top+page`) in one
    /// pass over the buffer. The Vec is reused, so a render allocates nothing.
    fn fill_starts(&mut self, page: usize) {
        let total = self.line_count();
        self.starts.clear();
        if self.top == 0 {
            self.starts.push(0);
        }
        let mut row = 0;
        for (i, &b) in self.buf.iter().enumerate() {
            if b == b'\n' {
                row += 1;
                if row >= self.top && row < total && self.starts.len() < page {
                    self.starts.push(i + 1);
                }
                if row >= self.top + page {
                    break;
                }
            }
        }
    }

    /// Expand one line into `rowbuf` (cols bytes, space-padded, tabs to 4).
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
                        b'?'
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

    fn build_status(&mut self, row: usize, lines: usize, bytes: usize) {
        let mode = match self.mode {
            Mode::Normal => "normal",
            Mode::Insert => "insert",
            Mode::Command => "command",
            Mode::Search => "search",
        };
        self.status_buf.clear();
        let max_path = self.cols.saturating_sub(32);
        let n = self.path_len.min(max_path);
        self.status_buf.extend_from_slice(&self.path[..n]);
        self.status_buf.push(b' ');
        push_num(&mut self.status_buf, row);
        self.status_buf.push(b'/');
        push_num(&mut self.status_buf, lines);
        self.status_buf.push(b' ');
        push_num(&mut self.status_buf, bytes);
        self.status_buf.extend_from_slice(b"B ");
        self.status_buf.extend_from_slice(mode.as_bytes());
    }

    fn build_command(&mut self) {
        self.cmd_buf.clear();
        if self.mode == Mode::Command {
            self.cmd_buf.push(b':');
            self.cmd_buf.extend_from_slice(&self.cmd);
        } else if self.mode == Mode::Search {
            self.cmd_buf.push(b'/');
            self.cmd_buf.extend_from_slice(&self.cmd);
        } else {
            self.cmd_buf.extend_from_slice(&self.msg);
        }
    }

    fn render(&mut self) {
        let lines = self.line_count();
        if self.top >= lines {
            self.top = lines - 1;
        }
        let row = self.row_of(self.pos);
        let page = self.page();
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

        if self.needs_clear {
            let mut out = Line::new();
            out.str("\x1b[?25l\x1b[2J").flush();
            self.shadow.fill(b' ');
            self.status_shadow.clear();
            self.cmd_shadow.clear();
            self.needs_clear = false;
        }

        self.fill_starts(page);
        for i in 0..page {
            // Copy the start before the mutable borrow of expand_row.
            match self.starts.get(i).copied() {
                Some(start) => self.expand_row(start),
                None => self.rowbuf.fill(b' '),
            }
            let off = i * self.cols;
            if !self.repaint && self.rowbuf[..] == self.shadow[off..off + self.cols] {
                continue;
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
            self.shadow[off..off + self.cols].copy_from_slice(&self.rowbuf);
        }
        self.repaint = false;

        self.build_status(row + 1, lines, self.buf.len());
        if self.status_buf != self.status_shadow {
            let mut out = Line::new();
            out.str("\x1b[")
                .num((self.rows - 1) as u64)
                .str(";1H\x1b[7m")
                .bytes(&self.status_buf)
                .str("\x1b[0m\x1b[K")
                .flush();
            self.status_shadow.clear();
            self.status_shadow.extend_from_slice(&self.status_buf);
        }

        self.build_command();
        if self.cmd_buf != self.cmd_shadow {
            let mut out = Line::new();
            out.str("\x1b[")
                .num(self.rows as u64)
                .str(";1H")
                .bytes(&self.cmd_buf)
                .str("\x1b[K")
                .flush();
            self.cmd_shadow.clear();
            self.cmd_shadow.extend_from_slice(&self.cmd_buf);
        }

        let (crow, ccol) = if self.mode == Mode::Command {
            (self.rows, (2 + self.cmd.len()).min(self.cols))
        } else if self.mode == Mode::Search {
            (self.rows, (1 + self.cmd.len()).min(self.cols))
        } else {
            (1 + row - self.top, 1 + dcol - self.left)
        };
        let mut cursor = Line::new();
        cursor
            .str("\x1b[")
            .num(crow as u64)
            .str(";")
            .num(ccol as u64)
            .str("H\x1b[?25h")
            .flush();
    }

    fn handle(&mut self, b: u8) -> Option<Outcome> {
        let key = if b == 0x03 { 0x1b } else { b };
        match self.mode {
            Mode::Normal => self.normal_key(key),
            Mode::Insert => self.insert_key(key),
            Mode::Command => self.command_key(key),
            Mode::Search => self.search_key(key),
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
                self.want_col = 0;
            }
            return None;
        }
        if self.pending_y {
            self.pending_y = false;
            if key == b'y' {
                self.yank_line();
            }
            return None;
        }
        if self.pending_d {
            self.pending_d = false;
            if key == b'd' {
                self.delete_current_line();
            }
            return None;
        }
        match key {
            b'h' => {
                let start = self.line_start(self.pos);
                if self.pos > start {
                    self.pos -= 1;
                }
                self.want_col = self.display_col(self.pos);
            }
            b'l' => {
                let end = self.line_end(self.line_start(self.pos));
                if self.pos + 1 < end {
                    self.pos += 1;
                }
                self.want_col = self.display_col(self.pos);
            }
            b'j' => self.move_vertical(true),
            b'k' => self.move_vertical(false),
            b'0' => {
                self.pos = self.line_start(self.pos);
                self.want_col = 0;
            }
            b'$' => {
                let start = self.line_start(self.pos);
                let end = self.line_end(start);
                self.pos = if end > start { end - 1 } else { start };
                self.want_col = self.display_col(self.pos);
            }
            b'g' => self.pending_g = true,
            b'G' => {
                self.pos = self.row_start(self.line_count() - 1);
                self.want_col = self.display_col(self.pos);
            }
            b'x' => {
                self.snapshot();
                self.delete_char();
            }
            b'i' => {
                self.snapshot();
                self.mode = Mode::Insert;
                self.want_col = self.display_col(self.pos);
            }
            b'a' => {
                self.snapshot();
                let end = self.line_end(self.line_start(self.pos));
                if self.pos < end {
                    self.pos += 1;
                }
                self.mode = Mode::Insert;
                self.want_col = self.display_col(self.pos);
            }
            b'o' => {
                self.snapshot();
                self.open_below();
            }
            b'O' => {
                if self.buf.len() < MAX_BUF {
                    self.snapshot();
                    let start = self.line_start(self.pos);
                    self.buf.insert(start, b'\n');
                    self.pos = start;
                    self.dirty = true;
                    self.mode = Mode::Insert;
                    self.msg.clear();
                    self.want_col = 0;
                }
            }
            b'y' => self.pending_y = true,
            b'd' => self.pending_d = true,
            b'p' => self.paste_after(),
            b'u' => self.undo(),
            b'n' => self.repeat_search(),
            b'/' => {
                self.mode = Mode::Search;
                self.cmd.clear();
                self.msg.clear();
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
                self.want_col = self.display_col(self.pos);
            }
            b'\r' | b'\n' => {
                if self.buf.len() >= MAX_BUF {
                    return None;
                }
                if self.pos == self.buf.len() && self.buf.ends_with(b"\n") {
                    // After a trailing newline: insert the separator for the
                    // new line and keep the cursor at its start (old len).
                    self.buf.insert(self.pos, b'\n');
                } else if self.pos == self.buf.len() {
                    // End of a line with no trailing newline: the first
                    // newline terminates it, the second starts the new line.
                    if self.buf.len() + 2 > MAX_BUF {
                        return None;
                    }
                    self.buf.extend_from_slice(b"\n\n");
                    self.pos += 1;
                } else {
                    self.buf.insert(self.pos, b'\n');
                    self.pos += 1;
                }
                self.dirty = true;
                self.want_col = 0;
            }
            0x7f | 0x08 => {
                if self.pos == 0 {
                    return None;
                }
                if self.buf[self.pos - 1] == b'\n' {
                    let prev_start = self.line_start(self.pos - 1);
                    let prev_len = (self.pos - 1) - prev_start;
                    let cur_len = self.line_end(self.pos) - self.pos;
                    if prev_len + cur_len > MAX_LINE {
                        // Refuse the join rather than create a line that can
                        // no longer accept inserts.
                        return None;
                    }
                }
                self.buf.remove(self.pos - 1);
                self.pos -= 1;
                self.dirty = true;
                self.want_col = self.display_col(self.pos);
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

    fn search_key(&mut self, key: u8) -> Option<Outcome> {
        match key {
            0x1b => {
                self.mode = Mode::Normal;
                self.cmd.clear();
            }
            b'\r' | b'\n' => {
                let cmd = core::mem::take(&mut self.cmd);
                self.mode = Mode::Normal;
                let from = self.pos.min(self.buf.len());
                self.search(&cmd, from);
            }
            0x7f | 0x08 => {
                if self.cmd.pop().is_none() {
                    self.mode = Mode::Normal;
                }
            }
            b if (0x20..=0x7e).contains(&b) && self.cmd.len() < 63 => {
                self.cmd.push(b);
            }
            _ => {}
        }
        None
    }

    fn execute(&mut self, cmd: &[u8]) -> Option<Outcome> {
        if !cmd.is_empty() && cmd.iter().all(|b| b.is_ascii_digit()) {
            let mut v = 0usize;
            for &b in cmd {
                v = v.saturating_mul(10).saturating_add((b - b'0') as usize);
            }
            let lines = self.line_count();
            let line = if v < 1 {
                0
            } else if v > lines {
                lines - 1
            } else {
                v - 1
            };
            self.pos = self.row_start(line);
            self.clamp_normal();
            self.want_col = self.display_col(self.pos);
            self.msg.clear();
            return None;
        }
        match cmd {
            b"" => None,
            b"w" => match self.save() {
                Ok(n) => {
                    self.dirty = false;
                    self.msg.clear();
                    self.msg.extend_from_slice(b"saved ");
                    push_num(&mut self.msg, n);
                    self.announce_saved(n);
                    // The marker is printed at the cursor (often the bottom
                    // row) and can scroll the screen. Repaint every row and
                    // the status/command lines in place; do not clear.
                    self.repaint = true;
                    self.status_shadow.clear();
                    self.cmd_shadow.clear();
                    None
                }
                Err(()) => {
                    self.show_error("edit: cannot write");
                    None
                }
            },
            b"wq" => match self.save() {
                Ok(n) => {
                    self.dirty = false;
                    Some(Outcome::SavedQuit(n))
                }
                Err(()) => {
                    self.show_error("edit: cannot write");
                    None
                }
            },
            b"q" => {
                if self.dirty {
                    self.show_error("edit: unsaved changes");
                    None
                } else {
                    Some(Outcome::Quit)
                }
            }
            b"q!" => Some(Outcome::Quit),
            _ => {
                self.show_error("edit: unknown command");
                None
            }
        }
    }

    fn show_error(&mut self, text: &str) {
        self.msg.clear();
        self.msg.extend_from_slice(text.as_bytes());
    }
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

fn load(path: &CStr, exists: bool) -> Result<Vec<u8>, LoadError> {
    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        if exists {
            return Err(LoadError::CannotOpen);
        }
        // A path that does not exist starts as an empty buffer.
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

    // Raw mode needs a real tty. Check before reading the file so a pipe or a
    // regular file on stdin is never parsed as keystrokes.
    let mut orig = Termios::new();
    if tcgets(STDIN_FILENO, &mut orig) != 0 {
        report("edit", path, "not a tty");
        exit(1)
    }

    // stat distinguishes a missing path (new buffer) from an existing path
    // that open/read refuses (for example a directory); the latter must not
    // silently become an empty buffer that a later :wq would truncate.
    let mut st = Stat { size: 0, kind: 0 };
    let exists = stat(path, &mut st) == 0;
    if exists && st.kind == KIND_DIR as u64 {
        report("edit", path, "cannot open");
        exit(1)
    }
    if !recover(path) {
        exit(1)
    }
    let exists = stat(path, &mut st) == 0;
    let buf = match load(path, exists) {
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

    let mut raw = orig;
    raw.lflag &= !(ICANON | ECHO | ECHOE | ISIG);
    raw.cc[VMIN] = 1;
    raw.cc[VTIME] = 0;
    if tcsets(STDIN_FILENO, &raw) != 0 {
        report("edit", path, "not a tty");
        exit(1)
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
    // `edit: ready` is a serial/test marker; the first render below clears
    // the screen and draws the editor.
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

    let _ = tcsets(STDIN_FILENO, &orig);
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
    }
}
