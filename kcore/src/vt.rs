//! Minimal VT100/ANSI subset for the framebuffer console and GUI terminal.
//!
//! [`Parser`] is a byte-stream state machine that can be fed one byte at a
//! time across `write` calls: a sequence split between two writes keeps its
//! state. UTF-8 sequences are accumulated across feeds too, so a multibyte
//! scalar split between writes decodes once and prints as one
//! [`Action::Print`] carrying the Unicode scalar. Malformed UTF-8 emits
//! `U+FFFD`: a bad lead/continuation byte is replaced immediately, and an
//! incomplete sequence interrupted by a non-continuation byte emits one
//! replacement and then reprocesses the interrupting byte. C1 controls
//! (`U+0080..=U+009F`) are consumed without an action.
//!
//! [`Screen`] is the small, pure state the console keeps in step with its
//! framebuffer grid: cursor column/row, reverse-video, cursor visibility and
//! two bits per cell for wide-glyph occupancy (lead/trail). Wide scalars
//! occupy two columns; a wide char with only one column left wraps to the
//! next row before being placed. It applies actions and returns an [`Effect`]
//! describing the pixels the caller must update (plus adjacent-half clear
//! hints when a wide glyph is partially overwritten), so ED/EL/CUP and wide
//! cell bookkeeping can be tested without a framebuffer.
//!
//! Supported: CUP (`ESC[r;cH`), ED (`ESC[2J`, `ESC[J`), EL (`ESC[K`,
//! `ESC[2K`), SGR reverse (`ESC[7m`, `ESC[0m`, `ESC[m`), DECTCEM
//! (`ESC[?25h/l`), CR, LF, backspace and UTF-8 text. Every other CSI sequence
//! is consumed and ignored; incomplete input is retained for the next feed.

use common::{char_width, utf8_decode, UTF8_REPLACEMENT};

/// Number of parameters retained for one CSI sequence. More are consumed but
/// dropped (only the first few are meaningful to this subset).
const MAX_PARAMS: usize = 8;

/// Maximum cell grid whose wide-cell flags are tracked: the kernel console's
/// 160x50 framebuffer grid. Screens larger than this still move/print, but
/// [`Screen::cell_wide`] reports 0 and wide halves are not tracked.
const WIDE_MAX_CELLS: usize = 160 * 50;
/// Two bits per cell (0 normal, 1 wide lead, 2 wide trail): 2000 bytes.
const WIDE_BYTES: usize = WIDE_MAX_CELLS.div_ceil(4);

/// One terminal action produced by [`Parser::feed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Draw this Unicode scalar at the cursor, then advance by its width.
    Print(u32),
    /// Move to column 0 of the next row, scrolling at the bottom.
    Newline,
    /// Move to column 0 of the current row.
    CarriageReturn,
    /// Move one column left (`0x08`), if possible.
    Backspace,
    /// Move the cursor to a 1-based position; [`Screen`] clamps it.
    Cup { row: u16, col: u16 },
    /// ED: `all` is `ESC[2J`, otherwise erase from the cursor to the end.
    EraseDisplay { all: bool },
    /// EL: `all` is `ESC[2K`, otherwise erase from the cursor to the end.
    EraseLine { all: bool },
    /// SGR 7 (`true`) / 0 or empty (`false`); other parameters are ignored.
    Reverse(bool),
    /// DECTCEM: show (`true`) or hide (`false`) the cursor.
    CursorVisible(bool),
}

/// What the caller must draw after [`Screen::apply`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// No framebuffer change (unknown sequence, no-op move or zero-width
    /// scalar).
    None,
    /// Draw `ch` at (`x`, `y`) in the screen's current reverse state. Narrow
    /// scalars occupy one 8x16 cell (8 columns); wide ones occupy two cells
    /// (16 columns). The cursor has already advanced past it.
    Put { x: u16, y: u16, ch: u32 },
    /// The cursor moved to a new row; no cell is written.
    Newline,
    /// The cursor went to column 0 of the current row.
    CarriageReturn,
    /// The cursor moved one column left.
    Backspace,
    /// ED 2: clear the whole screen; the cursor is home.
    ClearScreen,
    /// ED 0: clear from (`x`, `y`) to the end of the screen.
    ClearToEnd { x: u16, y: u16 },
    /// EL: clear row `y` from column `from` to the end.
    ClearLine { y: u16, from: u16 },
    /// CUP moved the cursor.
    CursorTo { x: u16, y: u16 },
    /// SGR changed reverse video.
    Reverse(bool),
    /// DECTCEM changed cursor visibility.
    CursorVisible(bool),
}

/// Result of applying one action: the pixels to draw and whether the bottom
/// row scrolled up (the caller must scroll before drawing the cursor).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Applied {
    pub effect: Effect,
    /// The bottom row scrolled after this action (typical print at the
    /// bottom-right): scroll the pixels after drawing a `Put`, or after a
    /// `Newline`, before drawing the cursor.
    pub scrolled: bool,
    /// A wide char did not fit in the last column and wrapped before being
    /// placed on the bottom row: scroll the pixels BEFORE drawing the `Put`.
    pub scroll_before: bool,
    /// For `Put`: the cell at `x - 1` is the leading half of a wide glyph
    /// that the new glyph does not cover and must be blanked (only when
    /// `x > 0`).
    pub clear_left: bool,
    /// For `Put`: the cell at `x + width` is the trailing half of a wide
    /// glyph that the new glyph does not cover and must be blanked (only
    /// when that column is on the screen).
    pub clear_right: bool,
}

impl Applied {
    const fn new(effect: Effect) -> Applied {
        Applied {
            effect,
            scrolled: false,
            scroll_before: false,
            clear_left: false,
            clear_right: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    Csi,
}

/// Persistent byte-stream parser. Feed every byte exactly once; the state
/// survives between calls, so `ESC[3;` may end one write and `7H` start the
/// next, and a UTF-8 scalar may be split across any boundary.
///
/// [`Parser::feed_all`] emits every completed action in order. The single-byte
/// [`Parser::feed`] returns at most one action; if an invalid interrupted
/// UTF-8 sequence emits both `U+FFFD` and an action for the interrupting
/// byte, the second action is deferred to the next `feed` call. Use
/// `feed_all` for a whole write (it never defers).
#[derive(Clone, Debug)]
pub struct Parser {
    state: State,
    params: [u16; MAX_PARAMS],
    present: [bool; MAX_PARAMS],
    nparams: usize,
    current: u16,
    current_present: bool,
    private: bool,
    utf8: [u8; 4],
    utf8_len: u8,
    utf8_need: u8,
    deferred: Option<Action>,
}

impl Default for Parser {
    fn default() -> Self {
        Parser::new()
    }
}

impl Parser {
    pub const fn new() -> Parser {
        Parser {
            state: State::Ground,
            params: [0; MAX_PARAMS],
            present: [false; MAX_PARAMS],
            nparams: 0,
            current: 0,
            current_present: false,
            private: false,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            deferred: None,
        }
    }

    /// Feed one byte. Returns the action it completed, if any.
    pub fn feed(&mut self, b: u8) -> Option<Action> {
        let mut acts: [Option<Action>; 2] = [None, None];
        let mut n = 0usize;
        self.step(b, &mut |a| {
            if n < acts.len() {
                acts[n] = Some(a);
                n += 1;
            }
        });
        let old = self.deferred.take();
        match old {
            Some(o) => {
                // After an interrupted UTF-8 sequence the accumulator is
                // empty, so this byte can complete at most one action.
                debug_assert!(n <= 1);
                self.deferred = acts[0];
                Some(o)
            }
            None => {
                self.deferred = acts[1];
                acts[0]
            }
        }
    }

    /// Feed a slice, calling `out` for every completed action. The parser
    /// keeps its state across calls, so a sequence or a UTF-8 scalar may be
    /// split anywhere.
    pub fn feed_all(&mut self, bytes: &[u8], mut out: impl FnMut(Action)) {
        for &b in bytes {
            self.step(b, &mut out);
        }
    }

    fn step(&mut self, b: u8, out: &mut impl FnMut(Action)) {
        match self.state {
            State::Ground => self.ground(b, out),
            State::Escape => {
                if let Some(a) = self.escape(b) {
                    out(a);
                }
            }
            State::Csi => {
                if let Some(a) = self.csi(b) {
                    out(a);
                }
            }
        }
    }

    fn ground(&mut self, b: u8, out: &mut impl FnMut(Action)) {
        if self.utf8_len > 0 {
            if b & 0xC0 == 0x80 {
                self.utf8[self.utf8_len as usize] = b;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_need {
                    let len = self.utf8_len as usize;
                    let decoded = utf8_decode(&self.utf8[..len]);
                    self.utf8_len = 0;
                    self.utf8_need = 0;
                    match decoded {
                        Some((cp, _)) => emit_scalar(cp, out),
                        None => out(Action::Print(UTF8_REPLACEMENT)),
                    }
                }
                return;
            }
            // Incomplete sequence interrupted by another byte: replace it
            // and reprocess this byte as fresh ground input.
            self.utf8_len = 0;
            self.utf8_need = 0;
            out(Action::Print(UTF8_REPLACEMENT));
        }
        if b < 0x80 {
            match b {
                0x1b => self.state = State::Escape,
                b'\n' => out(Action::Newline),
                b'\r' => out(Action::CarriageReturn),
                0x08 => out(Action::Backspace),
                b if b >= 0x20 => out(Action::Print(b as u32)),
                // Other C0 controls (tab included) stay inert, as before VT.
                _ => {}
            }
            return;
        }
        let need = match b {
            0xC2..=0xDF => 2u8,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            // Stray continuation bytes, overlong leads (C0/C1), F5..FF and
            // the legacy 5/6-byte leads are invalid immediately.
            _ => {
                out(Action::Print(UTF8_REPLACEMENT));
                return;
            }
        };
        self.utf8[0] = b;
        self.utf8_len = 1;
        self.utf8_need = need;
    }

    fn escape(&mut self, b: u8) -> Option<Action> {
        match b {
            b'[' => {
                self.begin_csi();
                None
            }
            // Unknown escape: consume it (and re-arm on a nested ESC).
            0x1b => None,
            _ => {
                self.state = State::Ground;
                None
            }
        }
    }

    fn begin_csi(&mut self) {
        self.state = State::Csi;
        self.params = [0; MAX_PARAMS];
        self.present = [false; MAX_PARAMS];
        self.nparams = 0;
        self.current = 0;
        self.current_present = false;
        self.private = false;
    }

    fn csi(&mut self, b: u8) -> Option<Action> {
        match b {
            b'0'..=b'9' => {
                self.current = self
                    .current
                    .saturating_mul(10)
                    .saturating_add((b - b'0') as u16);
                self.current_present = true;
                None
            }
            b';' => {
                self.push_param();
                None
            }
            b'?' => {
                self.private = true;
                None
            }
            // Parameter/intermediate bytes we do not support; keep consuming.
            0x20..=0x2f => None,
            // A nested ESC restarts the sequence; other C0 bytes are ignored.
            0x1b => {
                self.state = State::Escape;
                None
            }
            0x00..=0x1f => None,
            // A final byte completes the sequence (0x40..=0x7e).
            0x40..=0x7e => {
                self.push_current();
                let action = self.dispatch(b);
                self.state = State::Ground;
                action
            }
            // DEL and high bytes cannot appear in a CSI; abandon it.
            _ => {
                self.state = State::Ground;
                None
            }
        }
    }

    fn push_param(&mut self) {
        if self.nparams < MAX_PARAMS {
            self.params[self.nparams] = self.current;
            self.present[self.nparams] = self.current_present;
            self.nparams += 1;
        }
        self.current = 0;
        self.current_present = false;
    }

    /// A final byte with no trailing `;` still closes the parameter in
    /// progress. An empty parameter list (`ESC[m`) stays empty.
    fn push_current(&mut self) {
        if self.current_present {
            self.push_param();
        } else {
            self.current = 0;
            self.current_present = false;
        }
    }

    /// Parameter `i`, or `default` when it was omitted.
    fn param(&self, i: usize, default: u16) -> u16 {
        if i < self.nparams && self.present[i] {
            self.params[i]
        } else {
            default
        }
    }

    fn dispatch(&mut self, final_byte: u8) -> Option<Action> {
        if self.private {
            if self.nparams == 1 && self.present[0] && self.params[0] == 25 {
                return match final_byte {
                    b'h' => Some(Action::CursorVisible(true)),
                    b'l' => Some(Action::CursorVisible(false)),
                    _ => None,
                };
            }
            return None;
        }
        match final_byte {
            b'H' => {
                // Missing/zero parameters mean 1; the screen clamps.
                let row = self.param(0, 1).max(1);
                let col = self.param(1, 1).max(1);
                Some(Action::Cup { row, col })
            }
            b'J' => match self.param(0, 0) {
                0 => Some(Action::EraseDisplay { all: false }),
                2 => Some(Action::EraseDisplay { all: true }),
                _ => None,
            },
            b'K' => match self.param(0, 0) {
                0 => Some(Action::EraseLine { all: false }),
                2 => Some(Action::EraseLine { all: true }),
                _ => None,
            },
            b'm' => {
                let mut reverse = None;
                if self.nparams == 0 {
                    reverse = Some(false);
                }
                for i in 0..self.nparams {
                    if !self.present[i] || self.params[i] == 0 {
                        reverse = Some(false);
                    } else if self.params[i] == 7 {
                        reverse = Some(true);
                    }
                }
                reverse.map(Action::Reverse)
            }
            _ => None,
        }
    }
}

fn emit_scalar(cp: u32, out: &mut impl FnMut(Action)) {
    // C1 controls (encoded as 2-byte UTF-8) are consumed silently.
    if (0x80..=0x9F).contains(&cp) {
        return;
    }
    out(Action::Print(cp));
}

/// Cursor/attribute state for a `width` x `height` character grid.
///
/// Wide-cell state is two bits per cell (normal / lead / trail) in a fixed
/// 2,000-byte array, enough for the kernel console's 160x50 grid; no heap.
/// Grids larger than 8,000 cells still work but do not track wide halves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Screen {
    pub width: u16,
    pub height: u16,
    /// 0-based cursor column.
    pub x: u16,
    /// 0-based cursor row.
    pub y: u16,
    pub reverse: bool,
    pub cursor_visible: bool,
    wide: [u8; WIDE_BYTES],
}

impl Screen {
    pub const fn new(width: u16, height: u16) -> Screen {
        Screen {
            width,
            height,
            x: 0,
            y: 0,
            reverse: false,
            cursor_visible: true,
            wide: [0; WIDE_BYTES],
        }
    }

    /// Put the cursor at the top left (screen clear semantics) and forget
    /// the wide-cell map.
    pub fn home(&mut self) {
        self.x = 0;
        self.y = 0;
        self.wide = [0; WIDE_BYTES];
    }

    fn cell_idx(&self, x: u16, y: u16) -> Option<usize> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let i = y as usize * self.width as usize + x as usize;
        if i < WIDE_MAX_CELLS {
            Some(i)
        } else {
            None
        }
    }

    fn flag(&self, i: usize) -> u8 {
        (self.wide[i >> 2] >> ((i & 3) * 2)) & 3
    }

    fn set_flag(&mut self, i: usize, v: u8) {
        let shift = (i & 3) * 2;
        let mask = 3u8 << shift;
        self.wide[i >> 2] = (self.wide[i >> 2] & !mask) | ((v & 3) << shift);
    }

    /// Wide-cell state at `(x, y)`: 0 = normal (or off-grid), 1 = leading
    /// half of a wide glyph, 2 = trailing half.
    pub fn cell_wide(&self, x: u16, y: u16) -> u8 {
        match self.cell_idx(x, y) {
            Some(i) => self.flag(i),
            None => 0,
        }
    }

    fn clear_row_wide(&mut self, y: u16, from: u16) {
        let width = self.width;
        let mut x = from;
        while x < width {
            if let Some(i) = self.cell_idx(x, y) {
                self.set_flag(i, 0);
            }
            x += 1;
        }
    }

    fn clear_from_wide(&mut self, x: u16, y: u16) {
        if self.width == 0 || self.height == 0 || y >= self.height {
            return;
        }
        self.clear_row_wide(y, x);
        let mut row = y + 1;
        while row < self.height {
            self.clear_row_wide(row, 0);
            row += 1;
        }
    }

    fn shift_up_wide(&mut self) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        if w * h > WIDE_MAX_CELLS {
            return;
        }
        let mut y = 0usize;
        while y + 1 < h {
            let mut x = 0usize;
            while x < w {
                let v = self.flag((y + 1) * w + x);
                self.set_flag(y * w + x, v);
                x += 1;
            }
            y += 1;
        }
        let mut x = 0usize;
        while x < w {
            self.set_flag((h - 1) * w + x, 0);
            x += 1;
        }
    }

    /// Update the wide-cell map for a new glyph of width `w` (1 or 2) at
    /// `(x, y)`, reporting whether an old wide glyph's half sticks out to the
    /// left or right and must be blanked by the renderer.
    fn place_wide(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        clear_left: &mut bool,
        clear_right: &mut bool,
    ) {
        if self.cell_idx(x, y).is_none() {
            return;
        }
        if w >= 2 {
            // Old trailing half at x: its lead is x-1, outside the new span.
            if x > 0 && self.cell_wide(x, y) == 2 {
                *clear_left = true;
                if let Some(i) = self.cell_idx(x - 1, y) {
                    self.set_flag(i, 0);
                }
            }
            // Old lead at x+1: its trail is x+2 = x+w, outside the new span.
            if x + 2 < self.width && self.cell_wide(x + 1, y) == 1 {
                *clear_right = true;
                if let Some(i) = self.cell_idx(x + 2, y) {
                    self.set_flag(i, 0);
                }
            }
            if let Some(i) = self.cell_idx(x, y) {
                self.set_flag(i, 1);
            }
            if let Some(i) = self.cell_idx(x + 1, y) {
                self.set_flag(i, 2);
            }
        } else {
            let old = self.cell_wide(x, y);
            if old == 2 && x > 0 {
                *clear_left = true;
                if let Some(i) = self.cell_idx(x - 1, y) {
                    self.set_flag(i, 0);
                }
            } else if old == 1 && x + 1 < self.width {
                *clear_right = true;
                if let Some(i) = self.cell_idx(x + 1, y) {
                    self.set_flag(i, 0);
                }
            }
            if let Some(i) = self.cell_idx(x, y) {
                self.set_flag(i, 0);
            }
        }
    }

    /// Apply one action, returning what the caller must draw. ED/CUP clamp to
    /// the screen; CR, LF and backspace move the cursor; UTF-8 scalars are
    /// placed by display width (zero-width scalars are ignored).
    pub fn apply(&mut self, action: Action) -> Applied {
        match action {
            Action::Print(ch) => {
                if self.width == 0 || self.height == 0 {
                    return Applied::new(Effect::None);
                }
                let cw = char_width(ch);
                if cw == 0 {
                    return Applied::new(Effect::None);
                }
                let w: u16 = if cw >= 2 && self.width >= 2 { 2 } else { 1 };
                let mut scroll_before = false;
                if self.x.saturating_add(w) > self.width {
                    // A wide char with only one column left wraps before
                    // being placed.
                    self.x = 0;
                    self.y = self.y.saturating_add(1);
                    if self.y >= self.height {
                        self.y = self.height - 1;
                        scroll_before = true;
                        self.shift_up_wide();
                    }
                }
                let (x, y) = (self.x, self.y);
                let mut clear_left = false;
                let mut clear_right = false;
                self.place_wide(x, y, w, &mut clear_left, &mut clear_right);
                self.x = self.x.saturating_add(w);
                let mut scrolled = false;
                if self.x >= self.width {
                    self.x = 0;
                    self.y = self.y.saturating_add(1);
                    if self.y >= self.height {
                        self.y = self.height - 1;
                        scrolled = true;
                        self.shift_up_wide();
                    }
                }
                Applied {
                    effect: Effect::Put { x, y, ch },
                    scrolled,
                    scroll_before,
                    clear_left,
                    clear_right,
                }
            }
            Action::Newline => {
                if self.height == 0 {
                    return Applied::new(Effect::None);
                }
                self.x = 0;
                self.y += 1;
                let mut scrolled = false;
                if self.y >= self.height {
                    self.y = self.height - 1;
                    scrolled = true;
                    self.shift_up_wide();
                }
                Applied {
                    effect: Effect::Newline,
                    scrolled,
                    scroll_before: false,
                    clear_left: false,
                    clear_right: false,
                }
            }
            Action::CarriageReturn => {
                self.x = 0;
                Applied::new(Effect::CarriageReturn)
            }
            Action::Backspace => {
                self.x = self.x.saturating_sub(1);
                Applied::new(Effect::Backspace)
            }
            Action::Cup { row, col } => {
                self.x = col.saturating_sub(1).min(self.width.saturating_sub(1));
                self.y = row.saturating_sub(1).min(self.height.saturating_sub(1));
                Applied::new(Effect::CursorTo {
                    x: self.x,
                    y: self.y,
                })
            }
            Action::EraseDisplay { all } => {
                if all {
                    self.home();
                    Applied::new(Effect::ClearScreen)
                } else {
                    let mut x = self.x;
                    if self.width > 0
                        && self.height > 0
                        && self.x > 0
                        && self.cell_wide(self.x, self.y) == 2
                    {
                        x -= 1;
                    }
                    self.clear_from_wide(x, self.y);
                    Applied::new(Effect::ClearToEnd { x, y: self.y })
                }
            }
            Action::EraseLine { all } => {
                let mut from = if all { 0 } else { self.x };
                if !all
                    && self.width > 0
                    && self.height > 0
                    && from > 0
                    && self.cell_wide(from, self.y) == 2
                {
                    from -= 1;
                    // The lead half is inside the cleared range now; clear
                    // its flag too (clear_row_wide covers from..width).
                }
                self.clear_row_wide(self.y, from);
                Applied::new(Effect::ClearLine { y: self.y, from })
            }
            Action::Reverse(on) => {
                self.reverse = on;
                Applied::new(Effect::Reverse(on))
            }
            Action::CursorVisible(visible) => {
                self.cursor_visible = visible;
                Applied::new(Effect::CursorVisible(visible))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn actions(parser: &mut Parser, bytes: &[u8]) -> Vec<Action> {
        let mut out = Vec::new();
        parser.feed_all(bytes, |a| out.push(a));
        out
    }

    fn print(cp: u32) -> Action {
        Action::Print(cp)
    }

    #[test]
    fn cup_parses_params_and_defaults() {
        let mut p = Parser::new();
        assert_eq!(
            actions(&mut p, b"a\x1b[3;5Hb"),
            [
                Action::Print(b'a' as u32),
                Action::Cup { row: 3, col: 5 },
                Action::Print(b'b' as u32)
            ]
        );
        assert_eq!(actions(&mut p, b"\x1b[H"), [Action::Cup { row: 1, col: 1 }]);
        assert_eq!(
            actions(&mut p, b"\x1b[;7H"),
            [Action::Cup { row: 1, col: 7 }]
        );
        assert_eq!(
            actions(&mut p, b"\x1b[0;0H"),
            [Action::Cup { row: 1, col: 1 }]
        );
    }

    #[test]
    fn cup_clamps_to_the_screen() {
        let mut s = Screen::new(10, 4);
        s.apply(Action::Cup { row: 99, col: 99 });
        assert_eq!((s.x, s.y), (9, 3));
        s.apply(Action::Cup { row: 2, col: 4 });
        assert_eq!((s.x, s.y), (3, 1));
    }

    #[test]
    fn ed_variants_move_the_cursor_and_return_ranges() {
        let mut p = Parser::new();
        let mut s = Screen::new(5, 3);
        s.apply(Action::Cup { row: 2, col: 3 });
        assert_eq!(
            actions(&mut p, b"\x1b[J"),
            [Action::EraseDisplay { all: false }]
        );
        let applied = s.apply(Action::EraseDisplay { all: false });
        assert_eq!(applied.effect, Effect::ClearToEnd { x: 2, y: 1 });
        assert_eq!((s.x, s.y), (2, 1));
        let applied = s.apply(Action::EraseDisplay { all: true });
        assert_eq!(applied.effect, Effect::ClearScreen);
        assert_eq!((s.x, s.y), (0, 0));
        assert_eq!(
            actions(&mut p, b"\x1b[2J"),
            [Action::EraseDisplay { all: true }]
        );
        assert_eq!(actions(&mut p, b"\x1b[1J"), []);
    }

    #[test]
    fn el_variants_cover_current_and_whole_line() {
        let mut p = Parser::new();
        let mut s = Screen::new(5, 3);
        s.apply(Action::Cup { row: 2, col: 3 });
        assert_eq!(
            actions(&mut p, b"\x1b[K"),
            [Action::EraseLine { all: false }]
        );
        assert_eq!(
            s.apply(Action::EraseLine { all: false }).effect,
            Effect::ClearLine { y: 1, from: 2 }
        );
        assert_eq!(
            s.apply(Action::EraseLine { all: true }).effect,
            Effect::ClearLine { y: 1, from: 0 }
        );
        assert_eq!(
            actions(&mut p, b"\x1b[2K"),
            [Action::EraseLine { all: true }]
        );
        assert_eq!(actions(&mut p, b"\x1b[1K"), []);
        assert_eq!((s.x, s.y), (2, 1));
    }

    #[test]
    fn sgr_and_dectcem_change_screen_flags() {
        let mut p = Parser::new();
        let mut s = Screen::new(5, 3);
        assert_eq!(actions(&mut p, b"\x1b[7m"), [Action::Reverse(true)]);
        s.apply(Action::Reverse(true));
        assert!(s.reverse);
        // Other SGR parameters are ignored; 0 in a list clears reverse.
        assert_eq!(actions(&mut p, b"\x1b[1;31m"), []);
        assert_eq!(actions(&mut p, b"\x1b[1;7m"), [Action::Reverse(true)]);
        assert_eq!(actions(&mut p, b"\x1b[0m"), [Action::Reverse(false)]);
        assert_eq!(actions(&mut p, b"\x1b[m"), [Action::Reverse(false)]);
        assert_eq!(
            actions(&mut p, b"\x1b[?25l"),
            [Action::CursorVisible(false)]
        );
        s.apply(Action::CursorVisible(false));
        assert!(!s.cursor_visible);
        assert_eq!(actions(&mut p, b"\x1b[?25h"), [Action::CursorVisible(true)]);
        assert_eq!(actions(&mut p, b"\x1b[?12h"), []);
    }

    #[test]
    fn split_sequences_keep_their_state() {
        let mut p = Parser::new();
        assert_eq!(p.feed(0x1b), None);
        assert_eq!(p.feed(b'['), None);
        assert_eq!(p.feed(b'1'), None);
        assert_eq!(p.feed(b';'), None);
        assert_eq!(p.feed(b'2'), None);
        assert_eq!(p.feed(b'H'), Some(Action::Cup { row: 1, col: 2 }));
        // Every byte boundary of a longer stream.
        let seq = b"\x1b[3;4Hx\x1b[2J\x1b[7m\x1b[?25l\x1b[K";
        let mut expected = Vec::new();
        Parser::new().feed_all(seq, |a| expected.push(a));
        for split in 1..seq.len() {
            let mut p = Parser::new();
            let mut got = Vec::new();
            p.feed_all(&seq[..split], |a| got.push(a));
            p.feed_all(&seq[split..], |a| got.push(a));
            assert_eq!(got, expected, "split at {split}");
        }
    }

    #[test]
    fn utf8_scalars_decode_and_split_across_feeds() {
        let mut p = Parser::new();
        // "aあ漢b" across every possible split.
        let mut bytes = Vec::new();
        bytes.push(b'a');
        bytes.extend_from_slice("あ".as_bytes());
        bytes.extend_from_slice("漢".as_bytes());
        bytes.push(b'b');
        let expected = [
            Action::Print(0x61),
            Action::Print(0x3042),
            Action::Print(0x6F22),
            Action::Print(0x62),
        ];
        let mut all = Vec::new();
        p.feed_all(&bytes, |a| all.push(a));
        assert_eq!(all, expected);
        for split in 1..bytes.len() {
            let mut p = Parser::new();
            let mut got = Vec::new();
            p.feed_all(&bytes[..split], |a| got.push(a));
            p.feed_all(&bytes[split..], |a| got.push(a));
            assert_eq!(got, expected, "split at {split}");
        }
        // Incremental feed() resumes a partial scalar.
        let mut p = Parser::new();
        assert_eq!(p.feed(0xE3), None);
        assert_eq!(p.feed(0x81), None);
        assert_eq!(p.feed(0x82), Some(Action::Print(0x3042)));
        // 4-byte scalar.
        let mut p = Parser::new();
        assert_eq!(
            actions(&mut p, &[0xF0, 0x9F, 0x98, 0x80]),
            [Action::Print(0x1F600)]
        );
    }

    #[test]
    fn invalid_utf8_emits_replacement_and_resumes() {
        // Stray continuation, overlong lead, invalid lead (5-byte F8) and
        // too-large lead.
        assert_eq!(
            actions(&mut Parser::new(), &[0x80, 0x41]),
            [Action::Print(UTF8_REPLACEMENT), Action::Print(0x41)]
        );
        assert_eq!(
            actions(&mut Parser::new(), &[0xC0, 0x80, 0x42]),
            [
                Action::Print(UTF8_REPLACEMENT),
                Action::Print(UTF8_REPLACEMENT),
                Action::Print(0x42)
            ]
        );
        assert_eq!(
            actions(&mut Parser::new(), &[0xF8, 0x88, 0x80, 0x80, 0x80, 0x43]),
            [
                Action::Print(UTF8_REPLACEMENT),
                Action::Print(UTF8_REPLACEMENT),
                Action::Print(UTF8_REPLACEMENT),
                Action::Print(UTF8_REPLACEMENT),
                Action::Print(UTF8_REPLACEMENT),
                Action::Print(0x43)
            ]
        );
        // Overlong 3-byte, surrogate and >U+10FFFF complete sequences.
        assert_eq!(
            actions(&mut Parser::new(), &[0xE0, 0x80, 0x80, b'x']),
            [Action::Print(UTF8_REPLACEMENT), Action::Print(b'x' as u32)]
        );
        assert_eq!(
            actions(&mut Parser::new(), &[0xED, 0xA0, 0x80]),
            [Action::Print(UTF8_REPLACEMENT)]
        );
        assert_eq!(
            actions(&mut Parser::new(), &[0xF4, 0x90, 0x80, 0x80]),
            [Action::Print(UTF8_REPLACEMENT)]
        );
        // Truncated sequence interrupted by ASCII: replacement, then ASCII.
        let mut p = Parser::new();
        assert_eq!(
            actions(&mut p, &[0xE3, 0x81, b'a']),
            [Action::Print(UTF8_REPLACEMENT), Action::Print(b'a' as u32)]
        );
        // Truncated sequence interrupted by newline.
        let mut p = Parser::new();
        assert_eq!(
            actions(&mut p, &[0xE3, b'\n']),
            [Action::Print(UTF8_REPLACEMENT), Action::Newline]
        );
        // Truncated sequence at the end of a feed stays pending.
        let mut p = Parser::new();
        assert_eq!(actions(&mut p, &[0xE3, 0x81]), []);
        assert_eq!(p.feed(0x82), Some(Action::Print(0x3042)));
        // Single-byte feed also recovers, deferring the interrupting byte.
        let mut p = Parser::new();
        assert_eq!(p.feed(0xE3), None);
        assert_eq!(p.feed(b'a'), Some(Action::Print(UTF8_REPLACEMENT)));
        assert_eq!(p.feed(b'b'), Some(Action::Print(b'a' as u32)));
        assert_eq!(p.feed(b'\n'), Some(Action::Print(b'b' as u32)));
        assert_eq!(p.feed(b' '), Some(Action::Newline));
    }

    #[test]
    fn c1_controls_are_dropped() {
        // U+0085 (NEL, C1) encoded as C2 85 produces no action.
        assert_eq!(
            actions(&mut Parser::new(), &[0xC2, 0x85, b'z']),
            [Action::Print(b'z' as u32)]
        );
    }

    #[test]
    fn carriage_return_moves_to_column_zero() {
        let mut p = Parser::new();
        let mut s = Screen::new(5, 3);
        for a in actions(&mut p, b"abc\rZ") {
            s.apply(a);
        }
        // `abc` moved the cursor to column 3, CR to 0, then Z at 0 and advance.
        assert_eq!((s.x, s.y), (1, 0));
        assert_eq!(actions(&mut p, b"\r"), [Action::CarriageReturn]);
    }

    #[test]
    fn unknown_and_incomplete_sequences() {
        let mut p = Parser::new();
        assert_eq!(actions(&mut p, b"\x1b[1;2;3q"), []);
        assert_eq!(actions(&mut p, b"\x1b[?1049h"), []);
        assert_eq!(actions(&mut p, b"X\x1b[5n"), [Action::Print(b'X' as u32)]);
        assert_eq!(actions(&mut p, b"\x1b[1J\x1b[1K"), []);
        // An unknown ESC consumes the following byte; a bare ESC is retained.
        assert_eq!(
            actions(&mut p, b"\x1bZok"),
            [Action::Print(b'o' as u32), Action::Print(b'k' as u32)]
        );
        assert_eq!(p.feed(0x1b), None);
        assert_eq!(p.feed(b'['), None);
        assert_eq!(p.feed(b'9'), None);
        assert_eq!(p.feed(b';'), None);
        assert_eq!(p.feed(b'9'), None);
        assert_eq!(p.feed(b'H'), Some(Action::Cup { row: 9, col: 9 }));
    }

    #[test]
    fn print_wraps_and_scrolls_at_the_bottom() {
        let mut p = Parser::new();
        let mut s = Screen::new(3, 2);
        let mut got = Vec::new();
        p.feed_all(b"abcdefg", |a| {
            let applied = s.apply(a);
            got.push((applied.effect, applied.scrolled));
        });
        assert_eq!(
            got,
            [
                (
                    Effect::Put {
                        x: 0,
                        y: 0,
                        ch: b'a' as u32
                    },
                    false
                ),
                (
                    Effect::Put {
                        x: 1,
                        y: 0,
                        ch: b'b' as u32
                    },
                    false
                ),
                (
                    Effect::Put {
                        x: 2,
                        y: 0,
                        ch: b'c' as u32
                    },
                    false
                ),
                (
                    Effect::Put {
                        x: 0,
                        y: 1,
                        ch: b'd' as u32
                    },
                    false
                ),
                (
                    Effect::Put {
                        x: 1,
                        y: 1,
                        ch: b'e' as u32
                    },
                    false
                ),
                (
                    Effect::Put {
                        x: 2,
                        y: 1,
                        ch: b'f' as u32
                    },
                    true
                ),
                (
                    Effect::Put {
                        x: 0,
                        y: 1,
                        ch: b'g' as u32
                    },
                    false
                ),
            ]
        );
        assert_eq!((s.x, s.y), (1, 1));
    }

    #[test]
    fn wide_glyph_occupies_two_cells_and_wraps_before_last_column() {
        let mut s = Screen::new(4, 2);
        let a = s.apply(Action::Print(0x3042)); // あ
        assert_eq!(
            a.effect,
            Effect::Put {
                x: 0,
                y: 0,
                ch: 0x3042
            }
        );
        assert!(!a.scrolled && !a.scroll_before && !a.clear_left && !a.clear_right);
        assert_eq!((s.x, s.y), (2, 0));
        assert_eq!(s.cell_wide(0, 0), 1);
        assert_eq!(s.cell_wide(1, 0), 2);
        // Print ASCII at col 2, then a wide char at col 3 (only one column
        // left): the wide char wraps to (0, row 1) before being placed.
        s.apply(Action::Print(0x41));
        assert_eq!((s.x, s.y), (3, 0));
        let a = s.apply(Action::Print(0x6F22)); // 漢
        assert_eq!(
            a.effect,
            Effect::Put {
                x: 0,
                y: 1,
                ch: 0x6F22
            }
        );
        assert!(!a.scrolled && !a.scroll_before);
        assert_eq!((s.x, s.y), (2, 1));
        assert_eq!(s.cell_wide(0, 1), 1);
        assert_eq!(s.cell_wide(1, 1), 2);
        // Wrapping before a wide char on the bottom row scrolls first.
        s.apply(Action::Cup { row: 2, col: 4 });
        let a = s.apply(Action::Print(0x3042));
        assert_eq!(
            a.effect,
            Effect::Put {
                x: 0,
                y: 1,
                ch: 0x3042
            }
        );
        assert!(a.scroll_before);
        assert!(!a.scrolled);
        assert_eq!(s.cell_wide(0, 0), 1);
        assert_eq!(s.cell_wide(1, 0), 2);
        assert_eq!(s.cell_wide(0, 1), 1);
        assert_eq!(s.cell_wide(1, 1), 2);
    }

    #[test]
    fn wide_overwrite_and_erase_clear_both_halves() {
        let mut s = Screen::new(6, 3);
        s.apply(Action::Print(0x3042)); // あ at cols 0,1; cursor 2
                                        // Backspace moves one column (onto the trailing half).
        let a = s.apply(Action::Backspace);
        assert_eq!(a.effect, Effect::Backspace);
        assert_eq!((s.x, s.y), (1, 0));
        assert_eq!(s.cell_wide(0, 0), 1);
        assert_eq!(s.cell_wide(1, 0), 2);
        // EL 0 from the trailing half starts at the leading half and clears
        // both flags.
        let a = s.apply(Action::EraseLine { all: false });
        assert_eq!(a.effect, Effect::ClearLine { y: 0, from: 0 });
        assert_eq!(s.cell_wide(0, 0), 0);
        assert_eq!(s.cell_wide(1, 0), 0);

        // ED 0 while the cursor is on a trailing half also includes the lead.
        s.apply(Action::Cup { row: 1, col: 1 });
        s.apply(Action::Print(0x6F22)); // 漢 at 0,1
        s.apply(Action::Cup { row: 1, col: 2 });
        let a = s.apply(Action::EraseDisplay { all: false });
        assert_eq!(a.effect, Effect::ClearToEnd { x: 0, y: 0 });
        assert_eq!(s.cell_wide(0, 0), 0);
        assert_eq!(s.cell_wide(1, 0), 0);
        assert_eq!((s.x, s.y), (1, 0)); // cursor column is unchanged

        // Overwriting the leading half with a narrow glyph clears the trail.
        s.apply(Action::Cup { row: 1, col: 1 });
        s.apply(Action::Print(0x3042));
        s.apply(Action::Cup { row: 1, col: 1 });
        let a = s.apply(Action::Print(b'X' as u32));
        assert!(a.clear_right);
        assert!(!a.clear_left);
        assert_eq!(
            a.effect,
            Effect::Put {
                x: 0,
                y: 0,
                ch: b'X' as u32
            }
        );
        assert_eq!(s.cell_wide(0, 0), 0);
        assert_eq!(s.cell_wide(1, 0), 0);

        // Overwriting the trailing half with a narrow glyph clears the lead.
        s.apply(Action::Cup { row: 1, col: 1 });
        s.apply(Action::Print(0x3042));
        s.apply(Action::Cup { row: 1, col: 2 });
        let a = s.apply(Action::Print(b'Y' as u32));
        assert!(a.clear_left);
        assert!(!a.clear_right);
        assert_eq!(
            a.effect,
            Effect::Put {
                x: 1,
                y: 0,
                ch: b'Y' as u32
            }
        );
        assert_eq!(s.cell_wide(0, 0), 0);
        assert_eq!(s.cell_wide(1, 0), 0);

        // A wide glyph over a trailing half clears the outside lead; a wide
        // glyph over a lead whose trail sticks out clears the outside trail.
        s.apply(Action::Cup { row: 1, col: 1 });
        s.apply(Action::Print(0x3042)); // cols 0,1
        s.apply(Action::Cup { row: 1, col: 2 });
        let a = s.apply(Action::Print(0x6F22)); // cols 1,2
        assert!(a.clear_left);
        assert!(!a.clear_right);
        assert_eq!(s.cell_wide(0, 0), 0);
        assert_eq!(s.cell_wide(1, 0), 1);
        assert_eq!(s.cell_wide(2, 0), 2);
        // New wide at cols 0,1 overwrites the lead at col 1; the old trail
        // at col 2 sticks out and must be cleared.
        s.apply(Action::EraseLine { all: true });
        s.apply(Action::Cup { row: 1, col: 2 });
        s.apply(Action::Print(0x6F22)); // cols 1,2
        s.apply(Action::Cup { row: 1, col: 1 });
        let a = s.apply(Action::Print(0x3042)); // cols 0,1
        assert!(a.clear_right);
        assert!(!a.clear_left);
        assert_eq!(s.cell_wide(0, 0), 1);
        assert_eq!(s.cell_wide(1, 0), 2);
        assert_eq!(s.cell_wide(2, 0), 0);
    }

    #[test]
    fn wide_scroll_moves_and_clears_the_flag_map() {
        let mut s = Screen::new(4, 2);
        s.apply(Action::Cup { row: 2, col: 1 });
        s.apply(Action::Print(0x3042)); // bottom row cols 0,1
        assert_eq!(s.cell_wide(0, 1), 1);
        assert_eq!(s.cell_wide(1, 1), 2);
        s.apply(Action::Cup { row: 2, col: 1 });
        s.apply(Action::Newline); // scrolls at the bottom
        assert_eq!(s.cell_wide(0, 0), 1);
        assert_eq!(s.cell_wide(1, 0), 2);
        assert_eq!(s.cell_wide(0, 1), 0);
        assert_eq!(s.cell_wide(1, 1), 0);
        s.apply(Action::EraseDisplay { all: true });
        assert_eq!(s.cell_wide(0, 0), 0);
        assert_eq!(s.cell_wide(1, 0), 0);
    }

    #[test]
    fn mixed_ascii_and_japanese_grid() {
        let mut s = Screen::new(8, 2);
        let mut p = Parser::new();
        let mut out = Vec::new();
        p.feed_all("AあB漢".as_bytes(), |a| {
            let applied = s.apply(a);
            out.push(applied.effect);
        });
        assert_eq!(
            out,
            [
                Effect::Put {
                    x: 0,
                    y: 0,
                    ch: 0x41
                },
                Effect::Put {
                    x: 1,
                    y: 0,
                    ch: 0x3042
                },
                Effect::Put {
                    x: 3,
                    y: 0,
                    ch: 0x42
                },
                Effect::Put {
                    x: 4,
                    y: 0,
                    ch: 0x6F22
                }
            ]
        );
        assert_eq!((s.x, s.y), (6, 0));
        // Zero-width combining mark is ignored (no cursor move, no Put).
        let a = s.apply(Action::Print(0x0301));
        assert_eq!(a.effect, Effect::None);
        assert_eq!((s.x, s.y), (6, 0));
    }

    #[test]
    fn long_stream_is_stable() {
        let mut p = Parser::new();
        let mut s = Screen::new(80, 25);
        let mut printed = 0usize;
        for i in 0..20_000u32 {
            let chunk = match i % 4 {
                0 => b"\x1b[12;34Hhello".as_slice(),
                1 => b"world\r\n".as_slice(),
                2 => b"\x1b[7m\x1b[2K\x1b[0m".as_slice(),
                _ => b"\x1b[?25l\x1b[?25h\x1b[J".as_slice(),
            };
            p.feed_all(chunk, |a| {
                if let Action::Print(_) = a {
                    printed += 1;
                }
                s.apply(a);
            });
        }
        assert_eq!(printed, 20_000 / 4 * 10);
        assert_eq!((s.x, s.y), (0, 12));
        assert!(!s.reverse);
        assert!(s.cursor_visible);
        assert_eq!(print(0x3042), Action::Print(0x3042));
    }
}
