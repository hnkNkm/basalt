//! Minimal VT100/ANSI subset for the framebuffer console.
//!
//! [`Parser`] is a byte-stream state machine that can be fed one byte at a
//! time across `write` calls: a sequence split between two writes keeps its
//! state. It emits one [`Action`] per byte (or none while a sequence is
//! incomplete), and knows nothing about the screen.
//!
//! [`Screen`] is the small, pure state the console keeps in step with its
//! framebuffer grid: cursor column/row, reverse-video and cursor visibility.
//! It applies actions and returns an [`Effect`] describing the pixels the
//! caller must update, so ED/EL/CUP can be tested without a framebuffer.
//!
//! Supported: CUP (`ESC[r;cH`), ED (`ESC[2J`, `ESC[J`), EL (`ESC[K`,
//! `ESC[2K`), SGR reverse (`ESC[7m`, `ESC[0m`, `ESC[m`), DECTCEM
//! (`ESC[?25h/l`), CR, LF and backspace. Every other CSI sequence is consumed
//! and ignored; incomplete input is retained for the next feed.

/// Number of parameters retained for one CSI sequence. More are consumed but
/// dropped (only the first few are meaningful to this subset).
const MAX_PARAMS: usize = 8;

/// One terminal action produced by [`Parser::feed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Draw this byte at the cursor, then advance.
    Print(u8),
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
    /// No framebuffer change (unknown sequence or no-op move).
    None,
    /// Draw `ch` at (`x`, `y`) in the screen's current reverse state. The
    /// cursor has already advanced past it.
    Put { x: u16, y: u16, ch: u8 },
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
    pub scrolled: bool,
}

impl Applied {
    const fn new(effect: Effect) -> Applied {
        Applied {
            effect,
            scrolled: false,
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
/// next.
#[derive(Clone, Debug)]
pub struct Parser {
    state: State,
    params: [u16; MAX_PARAMS],
    present: [bool; MAX_PARAMS],
    nparams: usize,
    current: u16,
    current_present: bool,
    private: bool,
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
        }
    }

    /// Feed one byte. Returns the action it completed, if any.
    pub fn feed(&mut self, b: u8) -> Option<Action> {
        match self.state {
            State::Ground => self.ground(b),
            State::Escape => self.escape(b),
            State::Csi => self.csi(b),
        }
    }

    /// Feed a slice, calling `out` for every completed action. The parser
    /// keeps its state across calls, so a sequence may be split anywhere.
    pub fn feed_all(&mut self, bytes: &[u8], mut out: impl FnMut(Action)) {
        for &b in bytes {
            if let Some(a) = self.feed(b) {
                out(a);
            }
        }
    }

    fn ground(&mut self, b: u8) -> Option<Action> {
        match b {
            0x1b => {
                self.state = State::Escape;
                None
            }
            b'\n' => Some(Action::Newline),
            b'\r' => Some(Action::CarriageReturn),
            0x08 => Some(Action::Backspace),
            b if b >= 0x20 => Some(Action::Print(b)),
            // Other C0 controls (tab included) stay inert, as before VT.
            _ => None,
        }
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

/// Cursor/attribute state for a `width` x `height` character grid.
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
        }
    }

    /// Put the cursor at the top left (screen clear semantics).
    pub fn home(&mut self) {
        self.x = 0;
        self.y = 0;
    }

    fn advance(&mut self) -> bool {
        if self.width == 0 || self.height == 0 {
            return false;
        }
        self.x += 1;
        if self.x >= self.width {
            self.x = 0;
            self.y += 1;
            if self.y >= self.height {
                self.y = self.height - 1;
                return true;
            }
        }
        false
    }

    /// Apply one action, returning what the caller must draw. ED/CUP clamp to
    /// the screen; CR, LF and backspace move the cursor.
    pub fn apply(&mut self, action: Action) -> Applied {
        match action {
            Action::Print(ch) => {
                if self.width == 0 || self.height == 0 {
                    return Applied::new(Effect::None);
                }
                let (x, y) = (self.x, self.y);
                let scrolled = self.advance();
                Applied {
                    effect: Effect::Put { x, y, ch },
                    scrolled,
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
                }
                Applied {
                    effect: Effect::Newline,
                    scrolled,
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
                    Applied::new(Effect::ClearToEnd {
                        x: self.x,
                        y: self.y,
                    })
                }
            }
            Action::EraseLine { all } => {
                let from = if all { 0 } else { self.x };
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

    #[test]
    fn cup_parses_params_and_defaults() {
        let mut p = Parser::new();
        assert_eq!(
            actions(&mut p, b"a\x1b[3;5Hb"),
            [
                Action::Print(b'a'),
                Action::Cup { row: 3, col: 5 },
                Action::Print(b'b')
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
        assert_eq!(actions(&mut p, b"X\x1b[5n"), [Action::Print(b'X')]);
        assert_eq!(actions(&mut p, b"\x1b[1J\x1b[1K"), []);
        // An unknown ESC consumes the following byte; a bare ESC is retained.
        assert_eq!(
            actions(&mut p, b"\x1bZok"),
            [Action::Print(b'o'), Action::Print(b'k')]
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
                        ch: b'a'
                    },
                    false
                ),
                (
                    Effect::Put {
                        x: 1,
                        y: 0,
                        ch: b'b'
                    },
                    false
                ),
                (
                    Effect::Put {
                        x: 2,
                        y: 0,
                        ch: b'c'
                    },
                    false
                ),
                (
                    Effect::Put {
                        x: 0,
                        y: 1,
                        ch: b'd'
                    },
                    false
                ),
                (
                    Effect::Put {
                        x: 1,
                        y: 1,
                        ch: b'e'
                    },
                    false
                ),
                (
                    Effect::Put {
                        x: 2,
                        y: 1,
                        ch: b'f'
                    },
                    true
                ),
                (
                    Effect::Put {
                        x: 0,
                        y: 1,
                        ch: b'g'
                    },
                    false
                ),
            ]
        );
        assert_eq!((s.x, s.y), (1, 1));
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
    }
}
