//! Framebuffer text console: 8x8 glyphs, cursor, scrolling, colors.
//!
//! Ordinary `print!` text goes through the same VT parser as escape
//! sequences: the parser is a pure `kcore::vt::Parser` whose state persists
//! across writes, and `kcore::vt::Screen` holds the cursor/reverse/visibility
//! state. This module only maps the parser's effects onto the framebuffer.

use common::BootInfo;
use font8x8::unicode::UnicodeFonts;
use font8x8::BASIC_FONTS;
use kcore::vt::{Action, Effect, Parser, Screen};
use spin::Mutex;

const FG: (u8, u8, u8) = (220, 220, 220);
const BG: (u8, u8, u8) = (8, 8, 12);
const CURSOR_BG: (u8, u8, u8) = (90, 160, 220);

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
    if bi.fb_addr == 0 || bi.fb_width == 0 || bi.fb_stride_px < bi.fb_width {
        // No usable framebuffer: serial only.
        return;
    }
    let cols = bi.fb_width / 8;
    let rows = bi.fb_height / 8;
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

impl Console {
    unsafe fn put_px(&self, x: u64, y: u64, p: u32) {
        (self.base.add((y * self.stride_px + x) as usize)).write_volatile(p);
    }

    /// Draw one glyph; reverse swaps the foreground and background colors.
    fn draw_cell(&self, col: u64, row: u64, ch: u8, reverse: bool) {
        let glyph: [u8; 8] = BASIC_FONTS.get(ch as char).unwrap_or([0; 8]);
        let (fg, bg) = if reverse { (BG, FG) } else { (FG, BG) };
        let fg = pixel(self, fg);
        let bg = pixel(self, bg);
        unsafe {
            for gy in 0..8u64 {
                let bits = glyph[gy as usize];
                for gx in 0..8u64 {
                    let p = if bits & (1 << gx) != 0 { fg } else { bg };
                    self.put_px(col * 8 + gx, row * 8 + gy, p);
                }
            }
        }
    }

    /// Restore a cell to a normal blank (used to remove the cursor bar).
    fn erase_cell(&self, col: u64, row: u64) {
        self.draw_cell(col, row, b' ', false);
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
            for gx in 0..8u64 {
                self.put_px(x * 8 + gx, y * 8 + 6, p);
                self.put_px(x * 8 + gx, y * 8 + 7, p);
            }
        }
    }

    fn erase_cursor_at(&self, x: u16, y: u16) {
        let (x, y) = (x as u64, y as u64);
        if x < self.cols && y < self.rows {
            self.erase_cell(x, y);
        }
    }

    fn clear_line(&self, row: u16, from: u16) {
        let row = row as u64;
        if row >= self.rows {
            return;
        }
        for col in (from as u64)..self.cols {
            self.erase_cell(col, row);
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
            for c in col..self.cols {
                self.erase_cell(c, row);
            }
            col = 0;
            row += 1;
        }
    }

    fn scroll(&mut self) {
        // Move every row up one; overlapping move is intentional.
        unsafe {
            for row in 1..self.rows {
                let dst = self.base.add((row - 1) as usize * self.stride_px as usize);
                let src = self.base.add(row as usize * self.stride_px as usize);
                core::ptr::copy(src, dst, self.stride_px as usize);
            }
        }
        for col in 0..self.cols {
            self.erase_cell(col, self.rows - 1);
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
        let applied = self.screen.apply(action);
        match applied.effect {
            Effect::None => {}
            Effect::Put { x, y, ch } => {
                self.erase_cursor_at(x, y);
                self.draw_cell(x as u64, y as u64, ch, self.screen.reverse);
                if applied.scrolled {
                    self.scroll();
                }
                self.draw_cursor();
            }
            Effect::Newline => {
                self.erase_cursor_at(old_x, old_y);
                if applied.scrolled {
                    self.scroll();
                }
                self.draw_cursor();
            }
            Effect::CarriageReturn => {
                self.erase_cursor_at(old_x, old_y);
                self.draw_cursor();
            }
            Effect::Backspace => {
                self.erase_cursor_at(old_x, old_y);
                self.erase_cursor_at(self.screen.x, self.screen.y);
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
                self.erase_cursor_at(old_x, old_y);
                self.draw_cursor();
            }
            Effect::Reverse(_) | Effect::CursorVisible(_) => {
                self.erase_cursor_at(old_x, old_y);
                self.draw_cursor();
            }
        }
    }

    pub fn write_str(&mut self, s: &str) {
        // The framebuffer is a USER leaf shared with user processes; SMAP
        // requires AC while the kernel's console draws into it.
        crate::cpu::with_user_access(|| {
            for b in s.bytes() {
                if let Some(action) = self.vt.feed(b) {
                    self.apply(action);
                }
            }
        });
    }
}

/// Write to the console if it is initialized. Used by `print!`.
pub fn write_str(s: &str) {
    let mut guard = CONSOLE.lock();
    if let Some(c) = guard.as_mut() {
        c.write_str(s);
    }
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
