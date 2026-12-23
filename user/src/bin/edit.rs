//! `edit`: a small vi-like full-screen text editor.
//!
//! Normal mode: `h/j/k/l`, `0`, `$`, `gg`, `G`, `x`, `i`, `a`, `o`, `O`,
//! `yy` (yank current line), `dd` (yank + delete current line), `p` (paste
//! the yanked line after the current line), `u` (one-level undo), `n`
//! (repeat the last search), and `/pattern` (search forward from the cursor
//! for a plain, case-sensitive UTF-8 byte substring; Enter runs it,
//! Esc/Ctrl-C cancels, backspace deletes one scalar, up to 63 bytes). A
//! failed search shows `not found` on the message line. ANSI CSI arrow keys
//! also work: Up/Down = `k`/`j`, Left/Right = `h`/`l`, Home/End (`ESC[H`/
//! `ESC[F`, `ESC[1~`/`ESC[4~`, `ESC[7~`/`ESC[8~`) = `0`/`$`, PgUp/PgDn move
//! by one text page, and Delete (`ESC[3~`) deletes at the cursor.
//! Insert mode: printable ASCII, UTF-8 scalars (accumulated across bytes;
//! invalid bytes become U+FFFD; C1 controls are ignored), Enter, Backspace
//! (0x08/0x7f; deletes one full scalar/tail) and Esc. CSI Left/Right move by
//! UTF-8 scalar (crossing line boundaries), Up/Down move vertically, Home/End
//! go to the line start/end, PgUp/PgDn move by a page, and Delete deletes at
//! the cursor (joining a newline when it fits MAX_LINE). With kana mode on
//! (`TIOCGKANA` on fd 0), Tab converts the longest JDIC dictionary reading in
//! the trailing hiragana/ー run before the cursor (bounded to 8 scalars / 24
//! bytes); Tab cycles candidates, Enter commits and stays in Insert mode
//! without inserting a newline, Backspace cancels and restores the reading,
//! Esc commits then exits Insert, and any other input commits first and then
//! processes normally. CSI keys while a candidate is active are ignored (they
//! never cancel/commit the candidate or leave Insert). Kana off or no match
//! inserts a literal tab. The 48 KiB JDIC asset is embedded only in this
//! binary; conversion state is fixed offsets/arrays and adds no heap
//! allocation (the 512 KiB / 4096-byte line limits below apply).
//! Command mode: `:w`, `:q`, `:wq`, `:q!`, and `:N` (go to 1-based line N,
//! clamped to 1..line count; `:0` also goes to line 1).
//!
//! Undo is one level: a full-buffer snapshot (a second `Vec<u8>` of at most
//! 512 KiB, allocated lazily on the first modifying command) is taken before
//! `x`/Delete, before entering insert mode (`i`/`a`/`o`/`O`, so one `u`
//! undoes the whole insert session), before `dd`, and before a successful
//! `p`. `u` restores the buffer, cursor and dirty flag once and then clears
//! the snapshot (no redo). The buffer grows geometrically on demand up to
//! 512 KiB, so opening a small file stays small; the worst-case transient
//! heap is ~1 MiB (buffer + snapshot).
//!
//! Yank/paste is single-line: `yy` stores the current line's bytes without
//! its newline; `p` inserts a new line with those bytes after the current
//! line (creating a newline separator when the current line is the last
//! unterminated line) and puts the cursor at its start. `dd` yanks the line
//! and deletes it. Paste refuses a result over 512 KiB (or a yanked line over
//! 4096 bytes, which cannot occur because edits enforce the line limit).
//! Raw-mode input parses ANSI CSI sequences across reads: a lone Esc (not
//! followed by `[`) is still the mode key, while `ESC [ ...` is a key sequence
//! and never switches mode; Esc in Insert mode commits an active kana
//! candidate and exits Insert as before. Search is a plain byte substring over
//! UTF-8 text (matches start on scalar boundaries), no regex or backward
//! search.
//!
//! All movement, insertion, delete, backspace, search and display use UTF-8
//! scalar units (valid scalars or malformed byte units) and visual columns
//! (`char_width`: wide=2, combining/zero-width=0, TAB=4, controls/invalid
//! render as `?` width 1). A wide glyph that does not fit in the last visible
//! column is omitted (never split; EL clears the rest of the row). Horizontal
//! scroll is in visual columns. The 512 KiB buffer and 4096-byte line limit
//! remain byte limits. The line limit applies to inserts, joins, pastes and
//! kana conversion (a line could previously be loaded longer than 4096 bytes,
//! but cannot be grown).
//!
//! The editor puts the console tty in raw mode itself, draws with the P8.0
//! VT subset (`ESC[2J`, CUP, EL, SGR reverse, DECTCEM), and restores the
//! original `Termios` for every path after raw mode starts. Files are limited
//! to 512 KiB (exactly 512 KiB is accepted; 512 KiB + 1 prints `too large`
//! before raw mode) and lines to 4096 bytes. A save writes the target's 8.3 alias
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
//! Rendering keeps one shadow byte string per visible text row (the exact
//! rendered UTF-8 row, trailing spaces trimmed) and rewrites only rows that
//! changed. After the first clear, a keystroke that only moves the cursor
//! emits just CUP + DECTCEM show.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};

use ulib::alloc::vec::Vec;
use ulib::{
    arg, close, display_unit_width, exit, jdict_candidate, jdict_find_match, jdict_lookup,
    open_cstr, puts, read, rename, render_text_line, report, sleep_ms, stat, sync, tcgets, tcsets,
    text_width, tiocgkana, tiocgwinsz, unlink, utf8_unit_len, write_all, Line, Stat, Termios,
    Utf8Accumulator, Utf8Feed, ECHO, ECHOE, ICANON, ISIG, JDICT_MAX_CANDIDATES, JDICT_MAX_READING,
    JDICT_MAX_SUFFIX_BYTES, KIND_DIR, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY, RENAME_REPLACE,
    STDIN_FILENO, VMIN, VTIME,
};

/// Largest file the editor accepts (512 KiB). The buffer grows on demand up
/// to this cap; the one-level undo snapshot is allocated lazily on the first
/// modifying command (transient max ~1 MiB for a full buffer + snapshot).
const MAX_BUF: usize = 512 * 1024;
/// Longest line accepted from an insert, join, paste, or kana conversion
/// (4096 bytes). Pre-existing longer lines still load but cannot be grown.
const MAX_LINE: usize = 4096;
/// `winsize` fallback when the console cannot report a size.
const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;
/// JDIC v1 dictionary for Insert-mode kana conversion (only this binary).
const EDIT_JDICT: &[u8] = include_bytes!("../../../assets/jdict.bin");
/// U+FFFD replacement bytes for malformed input.
const FFFD_BYTES: [u8; 3] = [0xEF, 0xBF, 0xBD];

fn is_continuation(b: u8) -> bool {
    (b & 0xC0) == 0x80
}

/// Start of the last UTF-8 unit before `pos` within `floor..pos`.
fn prev_unit_start(buf: &[u8], pos: usize, floor: usize) -> usize {
    if pos <= floor || floor >= buf.len() {
        return floor;
    }
    let pos = pos.min(buf.len());
    let p = pos - 1;
    if !is_continuation(buf[p]) {
        return p.max(floor);
    }
    let mut s = p;
    while s > floor && is_continuation(buf[s - 1]) {
        s -= 1;
    }
    if s > floor {
        let lead = s - 1;
        if buf[lead] >= 0xC0 && utf8_unit_len(&buf[lead..pos]) == pos - lead {
            return lead;
        }
    }
    // Fallback scan for stray continuation runs / malformed groups.
    let mut i = floor;
    let mut last = floor;
    while i < pos {
        let n = utf8_unit_len(&buf[i..pos]);
        if n == 0 {
            break;
        }
        if i + n > pos {
            return last;
        }
        last = i;
        i += n;
        if i == pos {
            return last;
        }
    }
    last
}

/// Start of the next UTF-8 unit at or after `pos`, clamped to `end`.
fn next_unit_start(buf: &[u8], pos: usize, end: usize) -> usize {
    if pos >= end {
        return end;
    }
    let n = utf8_unit_len(&buf[pos..end]);
    if n == 0 {
        pos + 1
    } else {
        (pos + n).min(end)
    }
}

/// The unit start containing `pos` (or the previous unit start at/after end)
/// within a line.
fn unit_start_at_or_before(buf: &[u8], start: usize, end: usize, pos: usize) -> usize {
    if end <= start || pos <= start {
        return start;
    }
    if pos >= end {
        return prev_unit_start(buf, end, start);
    }
    let mut i = start;
    while i < end {
        let n = utf8_unit_len(&buf[i..end]);
        if i == pos {
            return i;
        }
        if n == 0 || i + n > pos {
            return i;
        }
        i += n;
    }
    prev_unit_start(buf, end, start)
}

#[derive(Clone, Copy)]
struct EditConversion {
    active: bool,
    start: usize,
    orig_len: u8,
    orig: [u8; JDICT_MAX_READING],
    tail_len: u8,
    tail: [u8; JDICT_MAX_SUFFIX_BYTES],
    cand_index: u8,
    cand_count: u8,
}

impl EditConversion {
    const fn new() -> Self {
        EditConversion {
            active: false,
            start: 0,
            orig_len: 0,
            orig: [0; JDICT_MAX_READING],
            tail_len: 0,
            tail: [0; JDICT_MAX_SUFFIX_BYTES],
            cand_index: 0,
            cand_count: 0,
        }
    }
}

fn kana_mode_on() -> bool {
    let mut v = 0u64;
    tiocgkana(STDIN_FILENO, &mut v) == 0 && v == 1
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Insert,
    Command,
    Search,
}

/// One decoded raw-mode key. ANSI CSI sequences (split across reads or not)
/// are distinguished from a lone Esc so `ESC [ A` never switches mode.
#[derive(Clone, Copy)]
enum Key {
    Byte(u8),
    Esc,
    Seq(u8, u16),
    Ignore,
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
    /// Last rendered text rows (trimmed UTF-8 bytes), compared per row.
    shadow: Vec<Vec<u8>>,
    /// Scratch row expansion (rendered UTF-8 bytes, reused).
    rowbuf: Vec<u8>,
    /// Visible row starts, reused across renders (capacity page).
    starts: Vec<usize>,
    /// Current/last status text (no escapes), compared to avoid redraws.
    status_buf: Vec<u8>,
    status_shadow: Vec<u8>,
    /// Current/last command/message-line text.
    cmd_buf: Vec<u8>,
    cmd_shadow: Vec<u8>,
    /// Streaming input decoder for Insert/Search UTF-8 bytes.
    raw_utf8: Utf8Accumulator,
    /// Active Insert-mode kana conversion state (fixed size, no heap).
    conv: EditConversion,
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
        let mut shadow: Vec<Vec<u8>> = Vec::with_capacity(page);
        let mut si = 0;
        while si < page {
            shadow.push(Vec::new());
            si += 1;
        }
        let rowbuf = Vec::with_capacity(cols.saturating_mul(4).saturating_add(4));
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
            raw_utf8: Utf8Accumulator::new(),
            conv: EditConversion::new(),
            needs_clear: true,
            repaint: false,
        }
    }

    fn page(&self) -> usize {
        self.rows.saturating_sub(2).max(1)
    }

    /// Grow the buffer geometrically on demand, never past `MAX_BUF`.
    fn ensure_cap(&mut self, need: usize) {
        if need > MAX_BUF || self.buf.capacity() >= need {
            return;
        }
        let cap = self.buf.capacity();
        let mut target = if cap == 0 {
            4096
        } else {
            cap.saturating_mul(2)
        };
        if target < need {
            target = need;
        }
        if target > MAX_BUF {
            target = MAX_BUF;
        }
        if target > self.buf.capacity() {
            let extra = target - self.buf.len();
            self.buf.reserve_exact(extra);
        }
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
            self.pos = unit_start_at_or_before(&self.buf, start, end, self.pos);
        } else {
            self.pos = start;
        }
    }

    fn display_col(&self, pos: usize) -> usize {
        let start = self.line_start(pos);
        let end = self.line_end(start).min(pos);
        let mut col = 0;
        let mut i = start;
        while i < end {
            let n = utf8_unit_len(&self.buf[i..end]);
            if n == 0 {
                break;
            }
            let upto = (i + n).min(end);
            col += display_unit_width(&self.buf[i..upto]);
            i = upto;
        }
        col
    }

    /// Map a visual column on the line starting at `start` to a unit start.
    /// A column inside a tab/wide unit maps to that unit's start; a
    /// past-the-end column maps to the last unit (or an empty line start).
    fn pos_for_display_col(&self, start: usize, want: usize) -> usize {
        let end = self.line_end(start);
        if end == start {
            return start;
        }
        let mut col = 0usize;
        let mut i = start;
        let mut last = start;
        while i < end {
            let n = utf8_unit_len(&self.buf[i..end]);
            if n == 0 {
                break;
            }
            let w = display_unit_width(&self.buf[i..i + n]);
            if want < col + w {
                return i;
            }
            last = i;
            col += w;
            i += n;
            if col == want && i < end {
                return i;
            }
        }
        last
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
        self.insert_bytes(&[b]);
    }

    fn insert_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let start = self.line_start(self.pos);
        let end = self.line_end(start);
        if end - start + bytes.len() > MAX_LINE || self.buf.len() + bytes.len() > MAX_BUF {
            return;
        }
        self.ensure_cap(self.buf.len() + bytes.len());
        let mut i = 0usize;
        while i < bytes.len() {
            self.buf.insert(self.pos, bytes[i]);
            self.pos += 1;
            i += 1;
        }
        self.dirty = true;
        self.want_col = self.display_col(self.pos);
    }

    fn delete_char(&mut self) {
        let end = self.line_end(self.pos);
        if self.pos >= end {
            return;
        }
        let n = utf8_unit_len(&self.buf[self.pos..end]).max(1);
        let n = n.min(end - self.pos);
        let _ = self.buf.drain(self.pos..self.pos + n);
        self.clamp_normal();
        self.dirty = true;
        self.want_col = self.display_col(self.pos);
    }

    fn open_below(&mut self) {
        self.raw_utf8.reset();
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
            self.ensure_cap(self.buf.len() + 2);
            self.buf.extend_from_slice(b"\n\n");
        } else {
            self.ensure_cap(self.buf.len() + 1);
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
        let len = self.buf.len();
        self.undo_buf.clear();
        if self.undo_buf.capacity() < len {
            self.undo_buf.reserve_exact(len);
        }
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
        self.conv.active = false;
        self.raw_utf8.reset();
        let undo_len = self.undo_buf.len();
        self.ensure_cap(undo_len);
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
        self.ensure_cap(len + ylen + 1);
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

    fn find_from(&self, pat: &[u8], start: usize) -> Option<usize> {
        if pat.is_empty() || start >= self.buf.len() {
            return None;
        }
        let n = pat.len();
        let mut i = start;
        while i + n <= self.buf.len() {
            if !is_continuation(self.buf[i]) && self.buf[i..i + n] == *pat {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    fn search(&mut self, pattern: &[u8], from: usize) {
        if pattern.is_empty() {
            return;
        }
        let mut n = pattern.len().min(self.last_search.len());
        // Never truncate the stored pattern inside a UTF-8 scalar.
        while n > 0 && n < pattern.len() && is_continuation(pattern[n]) {
            n -= 1;
        }
        self.last_search[..n].copy_from_slice(&pattern[..n]);
        self.last_len = n;
        let start = from.min(self.buf.len());
        let found = self.find_from(&self.last_search[..n], start);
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
        let mut start = (self.pos + 1).min(self.buf.len());
        while start < self.buf.len() && is_continuation(self.buf[start]) {
            start += 1;
        }
        match self.find_from(&pat[..n], start) {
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

    /// Expand one line into `rowbuf` as valid UTF-8 for the visible columns.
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

    fn build_status(&mut self, row: usize, lines: usize, bytes: usize) {
        let mode = match self.mode {
            Mode::Normal => "normal",
            Mode::Insert => "insert",
            Mode::Command => "command",
            Mode::Search => "search",
        };
        self.status_buf.clear();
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
            self.status_buf.extend_from_slice(&self.path[pi..pi + n]);
            used += w;
            pi += n;
        }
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
        let cursor_w = {
            let start = self.line_start(self.pos);
            let end = self.line_end(start);
            if self.pos < end {
                let n = utf8_unit_len(&self.buf[self.pos..end]);
                display_unit_width(&self.buf[self.pos..self.pos + n])
            } else {
                0
            }
        };
        let need_cols = cursor_w.max(1);
        if dcol < self.left {
            self.left = dcol;
        }
        if dcol + need_cols > self.left + self.cols {
            self.left = dcol + need_cols - self.cols;
        }

        if self.needs_clear {
            let mut out = Line::new();
            out.str("\x1b[?25l\x1b[2J").flush();
            let mut si = 0;
            while si < self.shadow.len() {
                self.shadow[si].clear();
                si += 1;
            }
            self.status_shadow.clear();
            self.cmd_shadow.clear();
            self.needs_clear = false;
        }

        self.fill_starts(page);
        for i in 0..page {
            // Copy the start before the mutable borrow of expand_row.
            match self.starts.get(i).copied() {
                Some(start) => self.expand_row(start),
                None => self.rowbuf.clear(),
            }
            if !self.repaint && self.shadow[i].as_slice() == self.rowbuf.as_slice() {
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
            self.shadow[i].clear();
            self.shadow[i].extend_from_slice(&self.rowbuf[..n]);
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
            (self.rows, (1 + text_width(&self.cmd)).min(self.cols))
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

    fn handle_key(&mut self, key: Key) -> Option<Outcome> {
        match key {
            Key::Byte(b) => self.handle(b),
            Key::Esc => self.handle(0x1b),
            Key::Seq(final_byte, param) => self.handle_seq(final_byte, param),
            Key::Ignore => None,
        }
    }

    fn handle_seq(&mut self, final_byte: u8, param: u16) -> Option<Outcome> {
        match self.mode {
            Mode::Normal => {
                self.normal_seq(final_byte, param);
                None
            }
            Mode::Insert => {
                self.insert_seq(final_byte, param);
                None
            }
            // Command/Search text input ignores CSI keys (in particular
            // `ESC [ ...` must not cancel the command/search prompt).
            Mode::Command | Mode::Search => None,
        }
    }

    fn normal_seq(&mut self, final_byte: u8, param: u16) {
        self.msg.clear();
        if self.pending_g || self.pending_y || self.pending_d {
            self.pending_g = false;
            self.pending_y = false;
            self.pending_d = false;
            return;
        }
        match final_byte {
            b'D' => {
                let start = self.line_start(self.pos);
                if self.pos > start {
                    self.pos = prev_unit_start(&self.buf, self.pos, start);
                }
                self.want_col = self.display_col(self.pos);
            }
            b'C' => {
                let start = self.line_start(self.pos);
                let end = self.line_end(start);
                let next = next_unit_start(&self.buf, self.pos, end);
                if next < end {
                    self.pos = next;
                }
                self.want_col = self.display_col(self.pos);
            }
            b'B' => self.move_vertical(true),
            b'A' => self.move_vertical(false),
            b'H' => {
                self.pos = self.line_start(self.pos);
                self.want_col = 0;
            }
            b'F' => {
                let start = self.line_start(self.pos);
                let end = self.line_end(start);
                self.pos = if end > start {
                    prev_unit_start(&self.buf, end, start)
                } else {
                    start
                };
                self.want_col = self.display_col(self.pos);
            }
            b'~' => match param {
                1 | 7 => {
                    self.pos = self.line_start(self.pos);
                    self.want_col = 0;
                }
                4 | 8 => {
                    let start = self.line_start(self.pos);
                    let end = self.line_end(start);
                    self.pos = if end > start {
                        prev_unit_start(&self.buf, end, start)
                    } else {
                        start
                    };
                    self.want_col = self.display_col(self.pos);
                }
                3 => {
                    let end = self.line_end(self.pos);
                    if self.pos < end {
                        self.snapshot();
                        self.delete_char();
                    }
                }
                5 => self.move_page(false),
                6 => self.move_page(true),
                _ => {}
            },
            _ => {}
        }
    }

    fn move_page(&mut self, down: bool) {
        let page = self.page();
        let row = self.row_of(self.pos);
        let lines = self.line_count();
        let target = if down {
            (row + page).min(lines - 1)
        } else {
            row.saturating_sub(page)
        };
        if target == row {
            return;
        }
        let start = self.row_start(target);
        self.pos = self.pos_for_display_col(start, self.want_col);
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
                    self.pos = prev_unit_start(&self.buf, self.pos, start);
                }
                self.want_col = self.display_col(self.pos);
            }
            b'l' => {
                let start = self.line_start(self.pos);
                let end = self.line_end(start);
                let next = next_unit_start(&self.buf, self.pos, end);
                if next < end {
                    self.pos = next;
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
                self.pos = if end > start {
                    prev_unit_start(&self.buf, end, start)
                } else {
                    start
                };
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
                self.raw_utf8.reset();
                self.mode = Mode::Insert;
                self.want_col = self.display_col(self.pos);
            }
            b'a' => {
                self.snapshot();
                let start = self.line_start(self.pos);
                let end = self.line_end(start);
                if self.pos < end {
                    self.pos = next_unit_start(&self.buf, self.pos, end);
                }
                self.raw_utf8.reset();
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
                    self.raw_utf8.reset();
                    let start = self.line_start(self.pos);
                    self.ensure_cap(self.buf.len() + 1);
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
                self.raw_utf8.reset();
                self.mode = Mode::Search;
                self.cmd.clear();
                self.msg.clear();
            }
            b':' => {
                self.raw_utf8.reset();
                self.mode = Mode::Command;
                self.cmd.clear();
                self.msg.clear();
            }
            _ => {}
        }
        None
    }

    fn conv_fits(&self, start: usize, old_seg_len: usize, new_seg_len: usize) -> bool {
        let line_start = self.line_start(start);
        let line_end = self.line_end(line_start);
        let line_len = line_end.saturating_sub(line_start);
        line_len.saturating_sub(old_seg_len) + new_seg_len <= MAX_LINE
            && self.buf.len().saturating_sub(old_seg_len) + new_seg_len <= MAX_BUF
    }

    fn replace_segment(&mut self, start: usize, end: usize, cand: &[u8], tail: &[u8]) {
        let new_len = self.buf.len() - (end - start) + cand.len() + tail.len();
        self.ensure_cap(new_len);
        let _ = self.buf.drain(start..end);
        let mut i = 0usize;
        let mut k = 0usize;
        while k < cand.len() {
            self.buf.insert(start + i, cand[k]);
            i += 1;
            k += 1;
        }
        k = 0;
        while k < tail.len() {
            self.buf.insert(start + i, tail[k]);
            i += 1;
            k += 1;
        }
    }

    fn edit_convert(&mut self) -> bool {
        let cursor = self.pos;
        if cursor == 0 {
            return false;
        }
        let Some((start, end, entry)) = jdict_find_match(EDIT_JDICT, &self.buf[..cursor], cursor)
        else {
            return false;
        };
        let Some(cand) = jdict_candidate(EDIT_JDICT, entry, 0) else {
            return false;
        };
        let orig_len = end - start;
        let tail_len = cursor - end;
        if orig_len == 0
            || orig_len > JDICT_MAX_READING
            || tail_len > JDICT_MAX_SUFFIX_BYTES
            || entry.cand_count == 0
            || entry.cand_count > JDICT_MAX_CANDIDATES
        {
            return false;
        }
        let old_seg_len = cursor - start;
        let new_seg_len = cand.len() + tail_len;
        if !self.conv_fits(start, old_seg_len, new_seg_len) {
            return false;
        }
        let mut orig = [0u8; JDICT_MAX_READING];
        orig[..orig_len].copy_from_slice(&self.buf[start..end]);
        let mut tail = [0u8; JDICT_MAX_SUFFIX_BYTES];
        tail[..tail_len].copy_from_slice(&self.buf[end..cursor]);
        self.replace_segment(start, cursor, cand, &tail[..tail_len]);
        self.pos = start + new_seg_len;
        self.conv = EditConversion {
            active: true,
            start,
            orig_len: orig_len as u8,
            orig,
            tail_len: tail_len as u8,
            tail,
            cand_index: 0,
            cand_count: entry.cand_count as u8,
        };
        self.dirty = true;
        self.want_col = self.display_col(self.pos);
        self.raw_utf8.reset();
        true
    }

    fn edit_cycle(&mut self) {
        if !self.conv.active {
            return;
        }
        let start = self.conv.start;
        let orig_len = self.conv.orig_len as usize;
        let tail_len = self.conv.tail_len as usize;
        let idx = self.conv.cand_index as usize;
        let mut orig = [0u8; JDICT_MAX_READING];
        orig[..orig_len].copy_from_slice(&self.conv.orig[..orig_len]);
        let mut tail = [0u8; JDICT_MAX_SUFFIX_BYTES];
        tail[..tail_len].copy_from_slice(&self.conv.tail[..tail_len]);
        let Some(entry) = jdict_lookup(EDIT_JDICT, &orig[..orig_len]) else {
            self.conv.active = false;
            return;
        };
        let count = entry.cand_count;
        if count == 0 {
            self.conv.active = false;
            return;
        }
        self.conv.cand_count = count as u8;
        let old_seg_len = self.pos.saturating_sub(start);
        let mut step = 1usize;
        while step <= count {
            let next = (idx + step) % count;
            if let Some(cand) = jdict_candidate(EDIT_JDICT, entry, next) {
                let new_seg_len = cand.len() + tail_len;
                if self.conv_fits(start, old_seg_len, new_seg_len) {
                    self.replace_segment(start, self.pos, cand, &tail[..tail_len]);
                    self.pos = start + new_seg_len;
                    self.conv.cand_index = next as u8;
                    self.dirty = true;
                    self.want_col = self.display_col(self.pos);
                    self.raw_utf8.reset();
                    return;
                }
            }
            step += 1;
        }
    }

    fn edit_cancel(&mut self) {
        if !self.conv.active {
            return;
        }
        let start = self.conv.start;
        let orig_len = self.conv.orig_len as usize;
        let tail_len = self.conv.tail_len as usize;
        let mut orig = [0u8; JDICT_MAX_READING];
        orig[..orig_len].copy_from_slice(&self.conv.orig[..orig_len]);
        let mut tail = [0u8; JDICT_MAX_SUFFIX_BYTES];
        tail[..tail_len].copy_from_slice(&self.conv.tail[..tail_len]);
        self.replace_segment(start, self.pos, &orig[..orig_len], &tail[..tail_len]);
        self.pos = start + orig_len + tail_len;
        self.conv.active = false;
        self.dirty = true;
        self.want_col = self.display_col(self.pos);
        self.raw_utf8.reset();
    }

    fn insert_utf8(&mut self, key: u8) {
        loop {
            match self.raw_utf8.feed(key) {
                Utf8Feed::Pending => return,
                Utf8Feed::Scalar(bytes, len, cp) => {
                    if !(0x80..=0x9F).contains(&cp) {
                        self.insert_bytes(&bytes[..len as usize]);
                    }
                    return;
                }
                Utf8Feed::Invalid { retry } => {
                    self.insert_bytes(&FFFD_BYTES);
                    if !retry {
                        return;
                    }
                    // Reprocess the interrupting byte as a fresh lead/error.
                }
            }
        }
    }

    fn insert_key(&mut self, key: u8) -> Option<Outcome> {
        self.msg.clear();
        if self.conv.active {
            match key {
                b'\t' => {
                    if kana_mode_on() {
                        self.edit_cycle();
                        return None;
                    }
                    // Kana off: commit and let Tab insert normally below.
                    self.conv.active = false;
                }
                b'\r' | b'\n' => {
                    // Commit the candidate; stay in Insert mode, no newline.
                    self.conv.active = false;
                    return None;
                }
                0x7f | 0x08 => {
                    self.edit_cancel();
                    return None;
                }
                0x1b => {
                    // Esc commits the candidate, then exits Insert mode below.
                    self.conv.active = false;
                }
                _ => {
                    // Any other input commits and is processed normally.
                    self.conv.active = false;
                }
            }
        }
        if key < 0x80 && self.raw_utf8.pending() {
            self.raw_utf8.reset();
            self.insert_bytes(&FFFD_BYTES);
        }
        match key {
            0x1b => {
                self.raw_utf8.reset();
                self.mode = Mode::Normal;
                self.clamp_normal();
                self.want_col = self.display_col(self.pos);
            }
            b'\r' | b'\n' => {
                self.raw_utf8.reset();
                if self.buf.len() >= MAX_BUF {
                    return None;
                }
                if self.pos == self.buf.len() && self.buf.ends_with(b"\n") {
                    // After a trailing newline: insert the separator for the
                    // new line and keep the cursor at its start (old len).
                    self.ensure_cap(self.buf.len() + 1);
                    self.buf.insert(self.pos, b'\n');
                } else if self.pos == self.buf.len() {
                    // End of a line with no trailing newline: the first
                    // newline terminates it, the second starts the new line.
                    if self.buf.len() + 2 > MAX_BUF {
                        return None;
                    }
                    self.ensure_cap(self.buf.len() + 2);
                    self.buf.extend_from_slice(b"\n\n");
                    self.pos += 1;
                } else {
                    self.ensure_cap(self.buf.len() + 1);
                    self.buf.insert(self.pos, b'\n');
                    self.pos += 1;
                }
                self.dirty = true;
                self.want_col = 0;
            }
            0x7f | 0x08 => {
                self.raw_utf8.reset();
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
                    self.buf.remove(self.pos - 1);
                    self.pos -= 1;
                } else {
                    let floor = self.line_start(self.pos);
                    let prev = prev_unit_start(&self.buf, self.pos, floor);
                    if prev < self.pos {
                        let _ = self.buf.drain(prev..self.pos);
                        self.pos = prev;
                    }
                }
                self.dirty = true;
                self.want_col = self.display_col(self.pos);
            }
            b'\t' => {
                if kana_mode_on() && self.edit_convert() {
                    return None;
                }
                self.insert_byte(b'\t');
            }
            b if (0x20..=0x7e).contains(&b) => self.insert_byte(b),
            b if b >= 0x80 => self.insert_utf8(b),
            _ => {}
        }
        None
    }

    fn insert_delete(&mut self) {
        if self.pos >= self.buf.len() {
            return;
        }
        if self.buf[self.pos] == b'\n' {
            let prev_start = self.line_start(self.pos);
            let prev_len = self.pos - prev_start;
            let next_end = self.line_end(self.pos + 1);
            let next_len = next_end - (self.pos + 1);
            if prev_len + next_len <= MAX_LINE {
                self.buf.remove(self.pos);
                self.dirty = true;
                self.want_col = self.display_col(self.pos);
            }
        } else {
            let end = self.line_end(self.pos);
            let n = utf8_unit_len(&self.buf[self.pos..end])
                .max(1)
                .min(end - self.pos);
            let _ = self.buf.drain(self.pos..self.pos + n);
            self.dirty = true;
            self.want_col = self.display_col(self.pos);
        }
    }

    fn insert_seq(&mut self, final_byte: u8, param: u16) {
        self.msg.clear();
        if self.conv.active {
            // ANSI CSI keys never cancel/commit an active candidate or leave
            // Insert mode; they are inert until the candidate is committed.
            return;
        }
        if self.raw_utf8.pending() {
            self.raw_utf8.reset();
            self.insert_bytes(&FFFD_BYTES);
        }
        match final_byte {
            b'D' => {
                if self.pos > 0 {
                    let start = self.line_start(self.pos);
                    if self.pos == start {
                        self.pos -= 1;
                    } else {
                        self.pos = prev_unit_start(&self.buf, self.pos, start);
                    }
                    self.want_col = self.display_col(self.pos);
                }
            }
            b'C' => {
                if self.pos < self.buf.len() {
                    if self.buf[self.pos] == b'\n' {
                        self.pos += 1;
                    } else {
                        let end = self.line_end(self.pos);
                        let next = next_unit_start(&self.buf, self.pos, end);
                        if next > self.pos {
                            self.pos = next;
                        }
                    }
                    self.want_col = self.display_col(self.pos);
                }
            }
            b'A' => self.move_vertical(false),
            b'B' => self.move_vertical(true),
            b'H' => {
                self.pos = self.line_start(self.pos);
                self.want_col = 0;
            }
            b'F' => {
                let start = self.line_start(self.pos);
                self.pos = self.line_end(start);
                self.want_col = self.display_col(self.pos);
            }
            b'~' => match param {
                1 | 7 => {
                    self.pos = self.line_start(self.pos);
                    self.want_col = 0;
                }
                4 | 8 => {
                    let start = self.line_start(self.pos);
                    self.pos = self.line_end(start);
                    self.want_col = self.display_col(self.pos);
                }
                3 => self.insert_delete(),
                5 => self.move_page(false),
                6 => self.move_page(true),
                _ => {}
            },
            _ => {}
        }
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

    fn search_append(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() && self.cmd.len() + bytes.len() <= 63 {
            self.cmd.extend_from_slice(bytes);
        }
    }

    fn search_utf8(&mut self, key: u8) {
        loop {
            match self.raw_utf8.feed(key) {
                Utf8Feed::Pending => return,
                Utf8Feed::Scalar(bytes, len, cp) => {
                    if !(0x80..=0x9F).contains(&cp) {
                        self.search_append(&bytes[..len as usize]);
                    }
                    return;
                }
                Utf8Feed::Invalid { retry } => {
                    self.search_append(&FFFD_BYTES);
                    if !retry {
                        return;
                    }
                }
            }
        }
    }

    fn search_key(&mut self, key: u8) -> Option<Outcome> {
        if key < 0x80 && self.raw_utf8.pending() {
            self.raw_utf8.reset();
            self.search_append(&FFFD_BYTES);
        }
        match key {
            0x1b => {
                self.raw_utf8.reset();
                self.mode = Mode::Normal;
                self.cmd.clear();
            }
            b'\r' | b'\n' => {
                self.raw_utf8.reset();
                let cmd = core::mem::take(&mut self.cmd);
                self.mode = Mode::Normal;
                let from = self.pos.min(self.buf.len());
                self.search(&cmd, from);
            }
            0x7f | 0x08 => {
                self.raw_utf8.reset();
                if self.cmd.is_empty() {
                    self.mode = Mode::Normal;
                } else {
                    let prev = prev_unit_start(&self.cmd, self.cmd.len(), 0);
                    self.cmd.truncate(prev);
                }
            }
            b if (0x20..=0x7e).contains(&b) && self.cmd.len() < 63 => {
                self.cmd.push(b);
            }
            b if b >= 0x80 => self.search_utf8(b),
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

fn load(path: &CStr, exists: bool, size_hint: usize) -> Result<Vec<u8>, LoadError> {
    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        if exists {
            return Err(LoadError::CannotOpen);
        }
        // A path that does not exist starts as an empty buffer.
        return Ok(Vec::new());
    }
    let fd = fd as u64;
    let mut buf = Vec::with_capacity(size_hint.min(MAX_BUF));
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

/// Raw-mode key reader with a short poll window after ESC so a lone Esc is
/// still a mode key while a split CSI sequence is decoded as one key.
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
    let size_hint = if exists { st.size as usize } else { 0 };
    let buf = match load(path, exists, size_hint) {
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
    let mut raw_poll = raw;
    raw_poll.cc[VMIN] = 0;
    raw_poll.cc[VTIME] = 1;
    let mut keys = KeyReader::new(STDIN_FILENO, raw, raw_poll);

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
        let Some(key) = keys.next_key() else {
            break Outcome::Quit;
        };
        if let Some(outcome) = ed.handle_key(key) {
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
