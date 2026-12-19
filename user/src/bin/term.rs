//! P11 terminal emulator: runs `sh.elf` on a pty slave, renders its output
//! into a 640x400 32-bpp shm surface (8x8 font, 80x49 cell grid below the
//! 8-pixel focus bar), and forwards keyboard bytes from the compositor's
//! control pipe to the pty master.
//!
//! A tiny helper child (`fork`) blocks reading the control pipe (fd 0) and
//! writes keys to the pty master; this process blocks reading pty output and
//! renders it, so neither direction needs polling. Shell output is mirrored as
//! clean text lines to stdout (serial console) for scripted assertions; the
//! surface damage is published through the shared `ctl` object last so the
//! compositor's blit covers the console text.
//!
//! Prints `term: ready` once, or `term: FAIL <n>` (exit 1).

#![no_std]
#![no_main]

use core::ffi::c_char;
use core::ptr::write_volatile;
use font8x8::unicode::UnicodeFonts;
use font8x8::BASIC_FONTS;
use ulib::gui;
use ulib::{
    arg, close, dup, dup2, exit, fork, kill, pty_open, read, setsid, shm_map, shm_open, spawn,
    tiocsctty, wait, write_all, FbInfo, Line, SIGKILL,
};

const CELLS: usize = (gui::COLS as usize) * (gui::ROWS as usize);
const CELL_PX: u32 = 8;

fn fail(code: u64, n: u64) -> ! {
    Line::new().str("term: FAIL ").num(n).str("\n").flush();
    exit(code)
}

struct Term {
    idx: usize,
    surf: *mut u32,
    ctl: *mut u8,
    bg: u32,
    fg: u32,
    cells: [u8; CELLS],
    cx: u32,
    cy: u32,
    cursor_visible: bool,
    // VT parser: 0 = normal, 1 = ESC, 2 = CSI.
    pstate: u8,
    priv_flag: bool,
    params: [u32; 4],
    nparams: usize,
    cur_param: u32,
    has_param: bool,
    // Dirty pixel rectangle.
    dirty: bool,
    dx0: u32,
    dy0: u32,
    dx1: u32,
    dy1: u32,
    seq: u64,
    // Line mirror to stdout (serial diagnostic).
    mirror: [u8; 256],
    mlen: usize,
    mesc: bool,
    mcsi: bool,
}

impl Term {
    fn new(idx: usize, surf: *mut u32, ctl: *mut u8, fb: &FbInfo) -> Self {
        Term {
            idx,
            surf,
            ctl,
            bg: gui::rgb(fb, gui::COL_BG.0, gui::COL_BG.1, gui::COL_BG.2),
            fg: gui::rgb(fb, gui::COL_FG.0, gui::COL_FG.1, gui::COL_FG.2),
            cells: [b' '; CELLS],
            cx: 0,
            cy: 0,
            cursor_visible: true,
            pstate: 0,
            priv_flag: false,
            params: [0; 4],
            nparams: 0,
            cur_param: 0,
            has_param: false,
            dirty: false,
            dx0: 0,
            dy0: 0,
            dx1: 0,
            dy1: 0,
            seq: 0,
            mirror: [0; 256],
            mlen: 0,
            mesc: false,
            mcsi: false,
        }
    }

    fn mark_rect(&mut self, x: u32, y: u32, w: u32, h: u32) {
        if w == 0 || h == 0 {
            return;
        }
        let x0 = core::cmp::min(x, gui::SURF_W);
        let y0 = core::cmp::min(y, gui::SURF_H);
        let x1 = core::cmp::min(x.saturating_add(w), gui::SURF_W);
        let y1 = core::cmp::min(y.saturating_add(h), gui::SURF_H);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        if !self.dirty {
            self.dirty = true;
            self.dx0 = x0;
            self.dy0 = y0;
            self.dx1 = x1;
            self.dy1 = y1;
        } else {
            self.dx0 = core::cmp::min(self.dx0, x0);
            self.dy0 = core::cmp::min(self.dy0, y0);
            self.dx1 = core::cmp::max(self.dx1, x1);
            self.dy1 = core::cmp::max(self.dy1, y1);
        }
    }

    fn mark_cell(&mut self, cx: u32, cy: u32) {
        if cx < gui::COLS && cy < gui::ROWS {
            self.mark_rect(cx * CELL_PX, gui::HEADER_H + cy * CELL_PX, CELL_PX, CELL_PX);
        }
    }

    fn put_px(&self, x: u32, y: u32, color: u32) {
        if x < gui::SURF_W && y < gui::SURF_H {
            unsafe {
                write_volatile(self.surf.add((y * gui::SURF_W + x) as usize), color);
            }
        }
    }

    fn fill_rect(&self, x: u32, y: u32, w: u32, h: u32, color: u32) {
        let x1 = core::cmp::min(x.saturating_add(w), gui::SURF_W);
        let y1 = core::cmp::min(y.saturating_add(h), gui::SURF_H);
        let mut yy = y;
        while yy < y1 {
            let mut xx = x;
            while xx < x1 {
                self.put_px(xx, yy, color);
                xx += 1;
            }
            yy += 1;
        }
    }

    fn fill_initial(&mut self) {
        for i in 0..gui::SURF_PIXELS {
            unsafe {
                write_volatile(self.surf.add(i), self.bg);
            }
        }
        self.mark_rect(0, 0, gui::SURF_W, gui::SURF_H);
    }

    fn render_cell(&mut self, cx: u32, cy: u32) {
        if cx >= gui::COLS || cy >= gui::ROWS {
            return;
        }
        let ch = self.cells[(cy * gui::COLS + cx) as usize];
        let inverse = self.cursor_visible && cx == self.cx && cy == self.cy;
        let (fg, bg) = if inverse {
            (self.bg, self.fg)
        } else {
            (self.fg, self.bg)
        };
        let glyph: [u8; 8] = BASIC_FONTS.get(ch as char).unwrap_or([0; 8]);
        let bx = cx * CELL_PX;
        let by = gui::HEADER_H + cy * CELL_PX;
        for gy in 0..8u32 {
            let bits = glyph[gy as usize];
            for gx in 0..8u32 {
                let color = if bits & (1 << gx) != 0 { fg } else { bg };
                self.put_px(bx + gx, by + gy, color);
            }
        }
        self.mark_cell(cx, cy);
    }

    fn render_all(&mut self) {
        for cy in 0..gui::ROWS {
            for cx in 0..gui::COLS {
                self.render_cell(cx, cy);
            }
        }
    }

    fn move_to(&mut self, nx: u32, ny: u32) {
        if nx >= gui::COLS || ny >= gui::ROWS {
            return;
        }
        let ox = self.cx;
        let oy = self.cy;
        self.cx = nx;
        self.cy = ny;
        self.render_cell(ox, oy);
        self.render_cell(nx, ny);
    }

    fn scroll_up(&mut self) {
        let cols = gui::COLS as usize;
        let rows = gui::ROWS as usize;
        let mut y = 0usize;
        while y + 1 < rows {
            let (src, dst) = (y * cols, (y + 1) * cols);
            let mut x = 0usize;
            while x < cols {
                self.cells[src + x] = self.cells[dst + x];
                x += 1;
            }
            y += 1;
        }
        let last = (rows - 1) * cols;
        for c in &mut self.cells[last..last + cols] {
            *c = b' ';
        }
        self.fill_rect(0, gui::HEADER_H, gui::SURF_W, gui::ROWS * CELL_PX, self.bg);
        self.render_all();
    }

    fn line_feed(&mut self) {
        if self.cy + 1 < gui::ROWS {
            let (x, y) = (self.cx, self.cy);
            self.move_to(x, y + 1);
        } else {
            self.scroll_up();
            self.render_cell(self.cx, self.cy);
        }
    }

    fn put_char(&mut self, b: u8) {
        let x = self.cx;
        let y = self.cy;
        self.cells[(y * gui::COLS + x) as usize] = b;
        self.render_cell(x, y);
        if x + 1 < gui::COLS {
            self.move_to(x + 1, y);
        } else {
            self.move_to(0, y);
            self.line_feed();
        }
    }

    fn clear_all(&mut self) {
        self.cells.fill(b' ');
        self.fill_rect(0, 0, gui::SURF_W, gui::SURF_H, self.bg);
        self.cx = 0;
        self.cy = 0;
        self.mark_rect(0, 0, gui::SURF_W, gui::SURF_H);
        self.render_cell(0, 0);
    }

    fn clear_line(&mut self, mode: u32) {
        let (start, end) = match mode {
            0 => (self.cx, gui::COLS),
            1 => (0, self.cx + 1),
            2 => (0, gui::COLS),
            _ => return,
        };
        let mut x = start;
        while x < end && x < gui::COLS {
            self.cells[(self.cy * gui::COLS + x) as usize] = b' ';
            self.render_cell(x, self.cy);
            x += 1;
        }
    }

    fn clear_display(&mut self, mode: u32) {
        match mode {
            2 => self.clear_all(),
            0 => {
                self.clear_line(0);
                let mut y = self.cy + 1;
                while y < gui::ROWS {
                    let mut x = 0;
                    while x < gui::COLS {
                        self.cells[(y * gui::COLS + x) as usize] = b' ';
                        x += 1;
                    }
                    let y0 = gui::HEADER_H + y * CELL_PX;
                    self.fill_rect(0, y0, gui::SURF_W, CELL_PX, self.bg);
                    self.mark_rect(0, y0, gui::SURF_W, CELL_PX);
                    y += 1;
                }
                self.render_cell(self.cx, self.cy);
            }
            1 => {
                let mut y = 0;
                while y < self.cy {
                    let mut x = 0;
                    while x < gui::COLS {
                        self.cells[(y * gui::COLS + x) as usize] = b' ';
                        x += 1;
                    }
                    let y0 = gui::HEADER_H + y * CELL_PX;
                    self.fill_rect(0, y0, gui::SURF_W, CELL_PX, self.bg);
                    self.mark_rect(0, y0, gui::SURF_W, CELL_PX);
                    y += 1;
                }
                let (start, end) = (0u32, (self.cx + 1).min(gui::COLS));
                let mut x = start;
                while x < end {
                    self.cells[(self.cy * gui::COLS + x) as usize] = b' ';
                    self.render_cell(x, self.cy);
                    x += 1;
                }
            }
            _ => {}
        }
    }

    fn csi(&mut self, final_byte: u8) {
        let p0 = self.params[0];
        let p1 = self.params[1];
        match final_byte {
            b'H' | b'f' => {
                let row = if p0 == 0 { 1 } else { p0 };
                let col = if p1 == 0 { 1 } else { p1 };
                self.move_to(col.min(gui::COLS) - 1, row.min(gui::ROWS) - 1);
            }
            b'J' => self.clear_display(p0),
            b'K' => self.clear_line(p0),
            b'm' => {}
            b'h' | b'l' if self.priv_flag && p0 == 25 => {
                self.cursor_visible = final_byte == b'h';
                self.render_cell(self.cx, self.cy);
            }
            _ => {}
        }
    }

    fn feed_byte(&mut self, b: u8) {
        match self.pstate {
            0 => match b {
                0x1b => {
                    self.pstate = 1;
                }
                b'\r' => {
                    let y = self.cy;
                    self.move_to(0, y);
                }
                b'\n' => self.line_feed(),
                0x08 => {
                    if self.cx > 0 {
                        let (x, y) = (self.cx - 1, self.cy);
                        self.move_to(x, y);
                    }
                }
                b'\t' => {
                    let mut n = 8 - (self.cx % 8);
                    while n > 0 {
                        self.put_char(b' ');
                        n -= 1;
                    }
                }
                0x20..=0x7e => self.put_char(b),
                _ => {}
            },
            1 => match b {
                b'[' => {
                    self.pstate = 2;
                    self.priv_flag = false;
                    self.params = [0; 4];
                    self.nparams = 0;
                    self.cur_param = 0;
                    self.has_param = false;
                }
                _ => {
                    self.pstate = 0;
                }
            },
            2 => {
                if b.is_ascii_digit() {
                    self.cur_param = self
                        .cur_param
                        .saturating_mul(10)
                        .saturating_add((b - b'0') as u32);
                    self.has_param = true;
                } else if b == b';' {
                    if self.nparams < self.params.len() {
                        self.params[self.nparams] = self.cur_param;
                        self.nparams += 1;
                    }
                    self.cur_param = 0;
                    self.has_param = false;
                } else if b == b'?' && self.nparams == 0 && !self.has_param {
                    self.priv_flag = true;
                } else if (0x40..=0x7e).contains(&b) {
                    if self.nparams < self.params.len() {
                        self.params[self.nparams] = self.cur_param;
                        self.nparams += 1;
                    }
                    self.csi(b);
                    self.pstate = 0;
                }
            }
            _ => {
                self.pstate = 0;
            }
        }
    }

    fn push_mirror(&mut self, b: u8) {
        if self.mlen < self.mirror.len() {
            self.mirror[self.mlen] = b;
            self.mlen += 1;
        }
    }

    fn mirror_byte(&mut self, b: u8) {
        if self.mesc {
            if b == b'[' {
                self.mcsi = true;
                self.mesc = false;
            } else if b == 0x1b {
                // Stay in ESC.
            } else if (0x40..=0x7e).contains(&b) {
                self.mesc = false;
            }
            return;
        }
        if self.mcsi {
            if (0x40..=0x7e).contains(&b) {
                self.mcsi = false;
            }
            return;
        }
        if b == 0x1b {
            self.mesc = true;
        } else if b == b'\n' {
            self.push_mirror(b'\n');
            if self.mlen > 0 {
                let n = self.mlen;
                let _ = write_all(1, &self.mirror[..n]);
                self.mlen = 0;
            }
        } else if b == b'\t' || (0x20..=0x7e).contains(&b) {
            self.push_mirror(b);
        }
    }

    /// Publish the pending damage rectangle (if any) to the shared control
    /// block. Called after mirroring console writes so the compositor's blit
    /// covers any console pixels written into the tile.
    fn flush(&mut self) {
        if !self.dirty {
            return;
        }
        self.seq = self.seq.wrapping_add(1);
        let w = self.dx1 - self.dx0;
        let h = self.dy1 - self.dy0;
        unsafe {
            gui::ctl_publish(self.ctl, self.idx, self.seq, self.dx0, self.dy0, w, h);
        }
        self.dirty = false;
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        fail(2, 1);
    }
    let name = unsafe { arg(argv, 1) };
    let idx = if name.to_bytes() == b"term1" {
        0usize
    } else if name.to_bytes() == b"term2" {
        1usize
    } else {
        fail(2, 2);
    };
    let Some(fb) = ulib::fb_info() else {
        fail(2, 3);
    };
    let Some((master, slave)) = pty_open() else {
        fail(2, 7);
    };
    if setsid() != 0 {
        fail(2, 8);
    }
    if tiocsctty(slave) != 0 {
        fail(2, 9);
    }
    // Run sh.elf on the pty slave; keep our control pipe on saved fds.
    let saved0 = dup(0);
    let saved1 = dup(1);
    let saved2 = dup(2);
    if saved0 < 0 || saved1 < 0 || saved2 < 0 {
        fail(2, 10);
    }
    if dup2(slave, 0) < 0 || dup2(slave, 1) < 0 || dup2(slave, 2) < 0 {
        fail(2, 11);
    }
    let sh = spawn(c"/sh.elf", &[c"/sh.elf"]);
    let _ = dup2(saved0 as u64, 0);
    let _ = dup2(saved1 as u64, 1);
    let _ = dup2(saved2 as u64, 2);
    let _ = close(saved0 as u64);
    let _ = close(saved1 as u64);
    let _ = close(saved2 as u64);
    let _ = close(slave);
    if sh <= 0 {
        fail(2, 12);
    }

    // Helper: blocks reading the control pipe (fd 0) and writes keys to the
    // pty master. Fork BEFORE mapping shm: fork marks writable mappings
    // copy-on-write, so a later fork would break the shared surfaces/control
    // into private copies and the compositor would stop seeing damage.
    let helper = fork();
    if helper < 0 {
        fail(2, 13);
    }
    if helper == 0 {
        let mut kbuf = [0u8; 128];
        loop {
            let n = read(0, &mut kbuf);
            if n <= 0 {
                exit(0);
            }
            if !write_all(master, &kbuf[..n as usize]) {
                exit(0);
            }
        }
    }
    // Only the helper reads the control pipe from here on.
    let _ = close(0);

    let surf_h = shm_open(gui::NAMES[idx], 0, 0);
    if surf_h < 0 {
        let _ = kill(helper as u64, SIGKILL);
        fail(2, 4);
    }
    let surf = shm_map(surf_h as u64, 0);
    if surf <= 0 {
        let _ = kill(helper as u64, SIGKILL);
        fail(2, 5);
    }
    let ctl_h = shm_open(gui::CTL_NAME, 0, 0);
    if ctl_h < 0 {
        let _ = kill(helper as u64, SIGKILL);
        fail(2, 5);
    }
    let ctl = shm_map(ctl_h as u64, 0);
    if ctl <= 0 {
        let _ = kill(helper as u64, SIGKILL);
        fail(2, 6);
    }
    let mut term = Term::new(idx, surf as *mut u32, ctl as *mut u8, &fb);
    term.fill_initial();

    // Diagnostic line first, then publish the initial full-surface damage so
    // the compositor's first blit covers the console pixels it wrote.
    Line::new().str("term: ready\n").flush();
    unsafe {
        gui::ctl_mark_ready(term.ctl, idx);
    }
    term.flush();

    let mut buf = [0u8; 1024];
    loop {
        let n = read(master, &mut buf);
        if n <= 0 {
            break;
        }
        let mut i = 0usize;
        let len = n as usize;
        while i < len {
            let b = buf[i];
            term.feed_byte(b);
            term.mirror_byte(b);
            i += 1;
        }
        term.flush();
    }

    // The pty slave side is gone: reap the shell, stop the helper, release the
    // master (the pair slot is freed once both OpenFile ends are closed).
    let mut st = 0u64;
    let _ = wait(sh as u64, Some(&mut st));
    let _ = kill(helper as u64, SIGKILL);
    let _ = wait(helper as u64, Some(&mut st));
    let _ = close(master);
    let _ = close(surf_h as u64);
    let _ = close(ctl_h as u64);
    exit(0)
}
