//! Framebuffer text console: 8x8 glyphs, cursor, scrolling, colors.

use common::BootInfo;
use font8x8::BASIC_FONTS;
use spin::Mutex;
use font8x8::unicode::UnicodeFonts;

const FG: (u8, u8, u8) = (220, 220, 220);
const BG: (u8, u8, u8) = (8, 8, 12);
const CURSOR_BG: (u8, u8, u8) = (90, 160, 220);

static CONSOLE: Mutex<Option<Console>> = Mutex::new(None);

pub struct Console {
    base: *mut u32,
    stride_px: u64,
    width: u64,
    height: u64,
    cols: u64,
    rows: u64,
    rshift: u32,
    gshift: u32,
    bshift: u32,
    cur_x: u64,
    cur_y: u64,
}


// Single-core kernel; the raw framebuffer pointer is valid for the whole run.
unsafe impl Send for Console {}
pub fn init(bi: &BootInfo) {
    if bi.fb_addr == 0 || bi.fb_width == 0 || bi.fb_stride_px < bi.fb_width {
        // No usable framebuffer: serial only.
        return;
    }
    let c = Console {
        base: bi.fb_addr as *mut u32,
        stride_px: bi.fb_stride_px,
        width: bi.fb_width,
        height: bi.fb_height,
        cols: bi.fb_width / 8,
        rows: bi.fb_height / 8,
        rshift: bi.fb_rshift,
        gshift: bi.fb_gshift,
        bshift: bi.fb_bshift,
        cur_x: 0,
        cur_y: 0,
    };
    c.clear();
    *CONSOLE.lock() = Some(c);
}

fn pixel(c: &Console, rgb: (u8, u8, u8)) -> u32 {
    ((rgb.0 as u32) << c.rshift) | ((rgb.1 as u32) << c.gshift) | ((rgb.2 as u32) << c.bshift)
}

impl Console {
    unsafe fn put_px(&self, x: u64, y: u64, p: u32) {
        (self.base.add((y * self.stride_px + x) as usize)).write_volatile(p);
    }

    fn draw_cell(&self, col: u64, row: u64, ch: u8) {
        let glyph: [u8; 8] = BASIC_FONTS.get(ch as char).unwrap_or([0; 8]);
        let fg = pixel(self, FG);
        let bg = pixel(self, BG);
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

    fn draw_cursor(&self) {
        if self.cur_x >= self.cols || self.cur_y >= self.rows {
            return;
        }
        let p = pixel(self, CURSOR_BG);
        unsafe {
            for gx in 0..8u64 {
                self.put_px(self.cur_x * 8 + gx, self.cur_y * 8 + 6, p);
                self.put_px(self.cur_x * 8 + gx, self.cur_y * 8 + 7, p);
            }
        }
    }

    fn erase_cursor(&self) {
        self.draw_cell(self.cur_x, self.cur_y, b' ');
    }
    fn advance(&mut self) {
        self.cur_x += 1;
        if self.cur_x >= self.cols {
            self.newline();
        }
        self.draw_cursor();
    }

    fn newline(&mut self) {
        self.cur_x = 0;
        self.cur_y += 1;
        if self.cur_y >= self.rows {
            self.scroll();
            self.cur_y = self.rows - 1;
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
            self.draw_cell(col, self.rows - 1, b' ');
        }
    }

    pub fn clear(&self) {
        let p = pixel(self, BG);
        unsafe {
            for y in 0..self.height {
                for x in 0..self.stride_px {
                    self.put_px(x, y, p);
                }
            }
        }
    }

    /// Write one logical byte of console text (handling control codes).
    fn putc(&mut self, ch: u8) {
        match ch {
            b'\n' => {
                self.erase_cursor();
                self.newline();
                self.draw_cursor();
            }
            0x08 => {
                if self.cur_x > 0 {
                    self.erase_cursor();
                    self.cur_x -= 1;
                    self.draw_cell(self.cur_x, self.cur_y, b' ');
                    self.draw_cursor();
                }
            }
            b'\r' => {}
            b if b >= 0x20 => {
                self.erase_cursor();
                self.draw_cell(self.cur_x, self.cur_y, b);
                self.advance();
            }
            _ => {}
        }
    }

    pub fn write_str(&mut self, s: &str) {
        for b in s.bytes() {
            self.putc(b);
        }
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
    if let Some(c) = guard.as_ref() {
        c.clear();
    }
    if let Some(mut c) = guard.as_mut() {
        c.cur_x = 0;
        c.cur_y = 0;
        c.draw_cursor();
    }
}
