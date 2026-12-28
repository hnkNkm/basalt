//! Shared P11 GUI constants and the tiny shared-memory control protocol used
//! by the compositor (`comp.elf`) and the terminal (`term.elf`).
//!
//! Two 640x400 32-bpp shm surfaces are tiled side by side on the 1280x800
//! framebuffer: term1 at `(0, 0)`, term2 at `(640, 0)`. Each surface has an
//! 8-pixel focus bar at the top (drawn by the compositor on the framebuffer)
//! and a 80x24 text grid below it at 8x16 pixels per cell (the bottom 8
//! pixels of the surface stay background).
//!
//! Damage is reported through one small `ctl` shm object: per-terminal block
//! of 64 bytes holding a sequence counter followed by a pixel rectangle
//! `(x, y, w, h)`. The terminal writes the rectangle, fences, then bumps the
//! sequence; the compositor polls the sequence and blits only that rectangle.

use common::FbInfo;
use core::ffi::CStr;
use core::sync::atomic::{fence, Ordering};

pub const SURF_W: u32 = 640;
pub const SURF_H: u32 = 400;
pub const SURF_PIXELS: usize = (SURF_W as usize) * (SURF_H as usize);
pub const SURF_BYTES: usize = SURF_PIXELS * 4;

/// Top focus-bar height on the framebuffer (the terminal leaves it blank).
pub const HEADER_H: u32 = 8;
pub const COLS: u32 = 80;
pub const ROWS: u32 = 24;

pub const TILE_X: [u32; 2] = [0, 640];
pub const TILE_Y: [u32; 2] = [0, 0];
pub const NAMES: [&CStr; 2] = [c"term1", c"term2"];

pub const CTL_NAME: &CStr = c"ctl";
pub const CTL_BYTES: usize = 4096;
/// Bytes reserved per terminal in the control object.
pub const CTL_STRIDE: usize = 64;
const CTL_SEQ: usize = 0;
const CTL_X: usize = 8;
const CTL_Y: usize = 12;
const CTL_W: usize = 16;
const CTL_H: usize = 20;
const CTL_READY: usize = 24;
pub const READY_MAGIC: u32 = 0x4755_4931; // "GUI1"

pub const COL_BG: (u8, u8, u8) = (16, 20, 28);
pub const COL_FG: (u8, u8, u8) = (224, 228, 236);
pub const COL_FOCUS: (u8, u8, u8) = (60, 170, 255);
pub const COL_UNFOCUS: (u8, u8, u8) = (48, 54, 66);

/// Encode an RGB triple using the framebuffer's channel shifts.
pub fn rgb(fb: &FbInfo, r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << fb.rshift) | ((g as u32) << fb.gshift) | ((b as u32) << fb.bshift)
}

fn block(base: *mut u8, idx: usize) -> *mut u8 {
    base.wrapping_add(idx * CTL_STRIDE)
}

/// Publish one damage rectangle for terminal `idx` with sequence `seq`.
///
/// # Safety
/// `ctl` must point at a writable `CTL_BYTES` mapping and `idx < 2`.
pub unsafe fn ctl_publish(base: *mut u8, idx: usize, seq: u64, x: u32, y: u32, w: u32, h: u32) {
    let b = block(base, idx);
    b.add(CTL_X).cast::<u32>().write_volatile(x);
    b.add(CTL_Y).cast::<u32>().write_volatile(y);
    b.add(CTL_W).cast::<u32>().write_volatile(w);
    b.add(CTL_H).cast::<u32>().write_volatile(h);
    fence(Ordering::SeqCst);
    b.add(CTL_SEQ).cast::<u64>().write_volatile(seq);
}

/// Mark terminal `idx` ready in the control object (diagnostic flag).
///
/// # Safety
/// Same as [`ctl_publish`].
pub unsafe fn ctl_mark_ready(base: *mut u8, idx: usize) {
    let b = block(base, idx);
    b.add(CTL_READY).cast::<u32>().write_volatile(READY_MAGIC);
    fence(Ordering::SeqCst);
}

/// Read `(seq, x, y, w, h)` for terminal `idx`.
///
/// # Safety
/// `ctl` must point at a readable `CTL_BYTES` mapping and `idx < 2`.
pub unsafe fn ctl_read(base: *const u8, idx: usize) -> (u64, u32, u32, u32, u32) {
    let b = block(base as *mut u8, idx);
    let seq = b.add(CTL_SEQ).cast::<u64>().read_volatile();
    fence(Ordering::SeqCst);
    let x = b.add(CTL_X).cast::<u32>().read_volatile();
    let y = b.add(CTL_Y).cast::<u32>().read_volatile();
    let w = b.add(CTL_W).cast::<u32>().read_volatile();
    let h = b.add(CTL_H).cast::<u32>().read_volatile();
    (seq, x, y, w, h)
}

/// Which terminal tile contains framebuffer pixel `(x, y)`, if any.
pub fn tile_at(x: i32, y: i32) -> Option<usize> {
    if x < 0 || y < 0 {
        return None;
    }
    let (x, y) = (x as u32, y as u32);
    for (i, (&tx, &ty)) in TILE_X.iter().zip(TILE_Y.iter()).enumerate() {
        if x >= tx && x < tx + SURF_W && y >= ty && y < ty + SURF_H {
            return Some(i);
        }
    }
    None
}
