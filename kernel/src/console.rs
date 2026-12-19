//! Framebuffer text console: 8x16 cells, cursor, scrolling, colors.
//!
//! Ordinary `print!` text goes through the same UTF-8/VT parser as escape
//! sequences: the parser is a pure `kcore::vt::Parser` whose state persists
//! across writes, and `kcore::vt::Screen` holds the cursor/reverse/visibility
//! state plus the wide-cell map. This module only maps the parser's effects
//! onto the framebuffer using the embedded `JF16` asset: ASCII narrow glyphs
//! are 8x16, kana/fullwidth/JIS level-1 kanji are 16x16 (two 8x16 columns),
//! reverse video swaps fg/bg for both, and a missing glyph draws a box
//! outline (wide codepoints advance two columns). The cursor is an 8x2 bar at
//! the bottom of the cell. On a 1280x800 framebuffer the grid is 160x50.

use common::{char_width, jfont_narrow, jfont_wide, BootInfo};
use kcore::vt::{Action, Effect, Parser, Screen};
use spin::Mutex;

const FG: (u8, u8, u8) = (220, 220, 220);
const BG: (u8, u8, u8) = (8, 8, 12);
const CURSOR_BG: (u8, u8, u8) = (90, 160, 220);

const CELL_W: u64 = 8;
const CELL_H: u64 = 16;

/// Embedded `JF16` font asset (ASCII 8x16 + wide 16x16 kana/fullwidth/JIS
/// level-1 kanji; see assets/UNIFONT-LICENSE and scripts/gen_jfont.py).
const JFONT: &[u8] = include_bytes!("../../assets/jfont.bin");

static CONSOLE: Mutex<Option<Console>> = Mutex::new(None);

pub struct Console {
    base: *mut u32,
    stride_px: u64,
    height: u64,
    cols: u64,
    rows: u64,
    rshift: u32,
    gshift: u32,
    bshift: u32,
    vt: Parser,
    screen: Screen,
}

// The raw framebuffer pointer is valid for the whole run (all CPUs map it).
unsafe impl Send for Console {}

pub fn init(bi: &BootInfo) {
    if bi.fb_addr == 0 || bi.fb_width == 0 || bi.fb_height < CELL_H || bi.fb_stride_px < bi.fb_width
    {
        // No usable framebuffer: serial only.
        return;
    }
    let cols = bi.fb_width / CELL_W;
    let rows = bi.fb_height / CELL_H;
    let c = Console {
        base: bi.fb_addr as *mut u32,
        stride_px: bi.fb_stride_px,
        height: bi.fb_height,
        cols,
        rows,
        rshift: bi.fb_rshift,
        gshift: bi.fb_gshift,
        bshift: bi.fb_bshift,
        vt: Parser::new(),
        screen: Screen::new(cols as u16, rows as u16),
    };
    crate::cpu::with_user_access(|| c.clear_pixels());
    *CONSOLE.lock() = Some(c);
}

/// Text size of the console in character cells, or `None` before the
/// framebuffer is initialized. Used by `TIOCGWINSZ`.
pub fn size() -> Option<(u16, u16)> {
    CONSOLE
        .lock()
        .as_ref()
        .map(|c| (c.screen.width, c.screen.height))
}

fn pixel(c: &Console, rgb: (u8, u8, u8)) -> u32 {
    ((rgb.0 as u32) << c.rshift) | ((rgb.1 as u32) << c.gshift) | ((rgb.2 as u32) << c.bshift)
}

/// Fallback box outline row for a missing 8x16 narrow glyph (bit 7 = left).
fn fallback_narrow_row(gy: u64) -> u8 {
    if gy == 2 || gy == 13 {
        0x7E
    } else if (3..=12).contains(&gy) {
        0x42
    } else {
        0
    }
}

/// Fallback box outline row for a missing 16x16 wide glyph (bit 15 = left).
fn fallback_wide_row(gy: u64) -> u16 {
    if gy == 2 || gy == 13 {
        0x3FFC
    } else if (3..=12).contains(&gy) {
        0x2004
    } else {
        0
    }
}

impl Console {
    unsafe fn put_px(&self, x: u64, y: u64, p: u32) {
        (self.base.add((y * self.stride_px + x) as usize)).write_volatile(p);
    }

    fn colors(&self, reverse: bool) -> (u32, u32) {
        let (fg, bg) = if reverse { (BG, FG) } else { (FG, BG) };
        (pixel(self, fg), pixel(self, bg))
    }

    /// Draw one narrow 8x16 glyph (ASCII from the asset, otherwise a box
    /// outline) at pixel cell `(col, row)`.
    fn draw_narrow(&self, col: u64, row: u64, cp: u32, reverse: bool) {
        let (fg, bg) = self.colors(reverse);
        let glyph = jfont_narrow(JFONT, cp);
        let bx = col * CELL_W;
        let by = row * CELL_H;
        unsafe {
            for gy in 0..16u64 {
                let bits = match glyph {
                    Some(g) => g[gy as usize],
                    None => fallback_narrow_row(gy),
                };
                for gx in 0..8u64 {
                    let on = bits & (0x80u8 >> gx) != 0;
                    self.put_px(bx + gx, by + gy, if on { fg } else { bg });
                }
            }
        }
    }

    /// Draw one wide 16x16 glyph (two columns) at pixel cell `(col, row)`.
    fn draw_wide(&self, col: u64, row: u64, cp: u32, reverse: bool) {
        let (fg, bg) = self.colors(reverse);
        let glyph = jfont_wide(JFONT, cp);
        let bx = col * CELL_W;
        let by = row * CELL_H;
        unsafe {
            for gy in 0..16u64 {
                let bits = match glyph {
                    Some(g) => {
                        let r = gy as usize * 2;
                        u16::from_le_bytes([g[r], g[r + 1]])
                    }
                    None => fallback_wide_row(gy),
                };
                for gx in 0..16u64 {
                    let on = bits & (0x8000u16 >> gx) != 0;
                    self.put_px(bx + gx, by + gy, if on { fg } else { bg });
                }
            }
        }
    }

    /// Draw a scalar at cell `(col, row)`; wide scalars occupy two columns.
    fn draw_cell(&self, col: u64, row: u64, ch: u32, reverse: bool) {
        if col >= self.cols || row >= self.rows {
            return;
        }
        let w = char_width(ch);
        if w >= 2 && col + 1 < self.cols {
            self.draw_wide(col, row, ch, reverse);
        } else {
            self.draw_narrow(col, row, ch, reverse);
        }
    }

    /// Blank one 8x16 cell (used to clear pixels; wide halves are cleared
    /// explicitly by the caller/wide map).
    fn erase_cell(&self, col: u64, row: u64) {
        if col < self.cols && row < self.rows {
            self.draw_narrow(col, row, b' ' as u32, false);
        }
    }

    /// Restore a cell to a normal blank, including the other half of a wide
    /// glyph when `wide` marks this cell as its lead (1) or trail (2).
    fn erase_cursor_at(&self, x: u16, y: u16, wide: u8) {
        if x as u64 >= self.cols || y as u64 >= self.rows {
            return;
        }
        match wide {
            1 => {
                self.erase_cell(x as u64, y as u64);
                if x as u64 + 1 < self.cols {
                    self.erase_cell(x as u64 + 1, y as u64);
                }
            }
            2 => {
                if x > 0 {
                    self.erase_cell(x as u64 - 1, y as u64);
                }
                self.erase_cell(x as u64, y as u64);
            }
            _ => self.erase_cell(x as u64, y as u64),
        }
    }

    fn draw_cursor(&self) {
        if !self.screen.cursor_visible {
            return;
        }
        let (x, y) = (self.screen.x as u64, self.screen.y as u64);
        if x >= self.cols || y >= self.rows {
            return;
        }
        // Under reverse video the cell is light, so the cursor bar uses the
        // dark background; otherwise it keeps the blue accent.
        let rgb = if self.screen.reverse { BG } else { CURSOR_BG };
        let p = pixel(self, rgb);
        unsafe {
            for gx in 0..CELL_W {
                self.put_px(x * CELL_W + gx, y * CELL_H + 14, p);
                self.put_px(x * CELL_W + gx, y * CELL_H + 15, p);
            }
        }
    }

    fn clear_line(&self, row: u16, from: u16) {
        let row = row as u64;
        if row >= self.rows {
            return;
        }
        let mut col = from as u64;
        while col < self.cols {
            self.erase_cell(col, row);
            col += 1;
        }
    }

    fn clear_to_end(&self, x: u16, y: u16) {
        let (mut col, mut row) = (x as u64, y as u64);
        if row >= self.rows {
            return;
        }
        if col >= self.cols {
            col = 0;
            row += 1;
        }
        while row < self.rows {
            let mut c = col;
            while c < self.cols {
                self.erase_cell(c, row);
                c += 1;
            }
            col = 0;
            row += 1;
        }
    }

    fn scroll(&mut self) {
        // Move every cell row (16 scanlines) up one; overlapping move is
        // intentional.
        unsafe {
            for row in 1..self.rows {
                for dy in 0..CELL_H {
                    let dst_y = (row - 1) * CELL_H + dy;
                    let src_y = row * CELL_H + dy;
                    let dst = self.base.add((dst_y * self.stride_px) as usize);
                    let src = self.base.add((src_y * self.stride_px) as usize);
                    core::ptr::copy(src, dst, self.stride_px as usize);
                }
            }
        }
        let last = self.rows - 1;
        let mut col = 0;
        while col < self.cols {
            self.erase_cell(col, last);
            col += 1;
        }
    }

    fn clear_pixels(&self) {
        let p = pixel(self, BG);
        unsafe {
            for y in 0..self.height {
                for x in 0..self.stride_px {
                    self.put_px(x, y, p);
                }
            }
        }
    }

    fn apply(&mut self, action: Action) {
        let old_x = self.screen.x;
        let old_y = self.screen.y;
        let old_wide = self.screen.cell_wide(old_x, old_y);
        let applied = self.screen.apply(action);
        match applied.effect {
            Effect::None => {}
            Effect::Put { x, y, ch } => {
                let w = char_width(ch);
                if applied.scroll_before {
                    // Wide char wrapped before being placed at the bottom:
                    // clear the old cursor, scroll the pixels, then draw.
                    self.erase_cursor_at(old_x, old_y, old_wide);
                    self.scroll();
                    self.draw_cell(x as u64, y as u64, ch, self.screen.reverse);
                } else {
                    // The target was the old cursor cell; erase it and any
                    // wide halves it owned, plus a wide half sticking out of
                    // the new glyph's span.
                    self.erase_cursor_at(old_x, old_y, old_wide);
                    if applied.clear_left && x > 0 {
                        self.erase_cell(x as u64 - 1, y as u64);
                    }
                    if applied.clear_right {
                        let span = if w >= 2 { 2 } else { 1 };
                        let end = x as u64 + span;
                        if end < self.cols {
                            self.erase_cell(end, y as u64);
                        }
                    }
                    self.draw_cell(x as u64, y as u64, ch, self.screen.reverse);
                    if applied.scrolled {
                        self.scroll();
                    }
                }
                self.draw_cursor();
            }
            Effect::Newline => {
                self.erase_cursor_at(old_x, old_y, old_wide);
                if applied.scrolled {
                    self.scroll();
                }
                self.draw_cursor();
            }
            Effect::CarriageReturn => {
                self.erase_cursor_at(old_x, old_y, old_wide);
                self.draw_cursor();
            }
            Effect::Backspace => {
                self.erase_cursor_at(old_x, old_y, old_wide);
                let nx = self.screen.x;
                let ny = self.screen.y;
                let new_wide = self.screen.cell_wide(nx, ny);
                self.erase_cursor_at(nx, ny, new_wide);
                self.draw_cursor();
            }
            Effect::ClearScreen => {
                self.clear_pixels();
                self.draw_cursor();
            }
            Effect::ClearToEnd { x, y } => {
                self.clear_to_end(x, y);
                self.draw_cursor();
            }
            Effect::ClearLine { y, from } => {
                self.clear_line(y, from);
                self.draw_cursor();
            }
            Effect::CursorTo { .. } => {
                self.erase_cursor_at(old_x, old_y, old_wide);
                self.draw_cursor();
            }
            Effect::Reverse(_) | Effect::CursorVisible(_) => {
                self.erase_cursor_at(old_x, old_y, old_wide);
                self.draw_cursor();
            }
        }
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) {
        // The framebuffer is a USER leaf shared with user processes; SMAP
        // requires AC while the kernel's console draws into it.
        crate::cpu::with_user_access(|| {
            // Move the parser out so the closure can borrow the rest of
            // `self` for drawing.
            let mut vt = core::mem::replace(&mut self.vt, Parser::new());
            vt.feed_all(bytes, |action| self.apply(action));
            self.vt = vt;
        });
    }

    pub fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
    }
}

/// Write bytes to the console if it is initialized. The VT parser handles
/// UTF-8 split across writes and replaces malformed bytes with U+FFFD.
pub fn write_bytes(bytes: &[u8]) {
    let mut guard = CONSOLE.lock();
    if let Some(c) = guard.as_mut() {
        c.write_bytes(bytes);
    }
}

/// Write a string to the console if it is initialized. Used by `print!`.
pub fn write_str(s: &str) {
    write_bytes(s.as_bytes());
}

/// Like `write_str`, but gives up instead of deadlocking if the console lock
/// is already held (panic path while a write is in progress).
pub fn try_write_str(s: &str) {
    if let Some(mut guard) = CONSOLE.try_lock() {
        if let Some(c) = guard.as_mut() {
            c.write_str(s);
        }
    }
}

pub fn clear() {
    let mut guard = CONSOLE.lock();
    if let Some(c) = guard.as_mut() {
        crate::cpu::with_user_access(|| {
            c.clear_pixels();
            c.screen.home();
            c.draw_cursor();
        });
    }
}
