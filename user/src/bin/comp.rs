//! P11 compositor service: owns two 640x400 shm surfaces (term1, term2) and
//! the small control shm object, spawns two `term.elf` instances (one pipe as
//! each terminal's fd 0 for keyboard bytes), routes mouse focus and keyboard
//! input from `SYS_INPUT`, and blits only reported damage rectangles to the
//! 1280x800 framebuffer.
//!
//! Tiles are side by side at (0, 0) and (640, 0). A 8-pixel focus bar is drawn
//! on the framebuffer above each tile (bright = focused). The initial cursor
//! is (0, 0); PS/2 mouse moves are relative, so tests walk it into term2.
//!
//! Diagnostics on stdout (serial console): `gfx: up`, `fb: WxH BYTES bytes`,
//! `surface 640x400 ×2`, `focus term1`, `focus term2` on click-to-focus, one
//! final `damage N` count and `gfx: fps N` (damage-driven blits per second
//! over the main loop: `damage * 1000 / elapsed_ms`, 0 when elapsed is 0 ms;
//! a diagnostic, not a deterministic gate value). `gfx: FAIL <n>` reports an
//! initialization failure.
//!
//! Quit path: when either terminal process exits (normally its shell got
//! `exit`), the compositor kills the other terminal's process group, reaps
//! both, prints the final damage count and exits 0.

#![no_std]
#![no_main]

use core::ptr::{read_volatile, write_volatile};
use ulib::gui;
use ulib::{
    close, dup, dup2, exit, fb_info, input, kill, kill_group, pipe, read, shm_close, shm_map,
    shm_open, sleep_ms, spawn_flags, tcgets, tcsets, uptime_ms, wait, wait_nohang, write_all,
    FbInfo, InputEvent, Line, Termios, INPUT_KEY, INPUT_MOUSE, INPUT_MOUSE_BUTTON,
    INPUT_MOUSE_MOVE, INPUT_NONBLOCK, SHM_CREATE, SIGKILL,
};

fn fail(n: u64) -> ! {
    Line::new().str("gfx: FAIL ").num(n).str("\n").flush();
    exit(1)
}

fn say(line: &str) {
    let _ = Line::new().str(line).flush();
}

fn say_focus(idx: usize) {
    let _ = Line::new()
        .str("focus ")
        .str(if idx == 0 { "term1" } else { "term2" })
        .str("\n")
        .flush();
}

fn draw_focus_bar(fb: &FbInfo, idx: usize, focused: usize) {
    let base = fb.addr as *mut u32;
    let rgb = if idx == focused {
        gui::COL_FOCUS
    } else {
        gui::COL_UNFOCUS
    };
    let color = gui::rgb(fb, rgb.0, rgb.1, rgb.2);
    let tx = gui::TILE_X[idx];
    let ty = gui::TILE_Y[idx];
    let mut y = 0u32;
    while y < gui::HEADER_H {
        let mut x = 0u32;
        while x < gui::SURF_W {
            let off = ((ty + y) * fb.stride_px as u32 + tx + x) as usize;
            unsafe {
                write_volatile(base.add(off), color);
            }
            x += 1;
        }
        y += 1;
    }
}

/// Blit the reported surface rectangle to the framebuffer tile. Returns true
/// when at least one pixel was copied.
fn blit_rect(fb: &FbInfo, surf: *const u32, tile: usize, x: u32, y: u32, w: u32, h: u32) -> bool {
    let x0 = core::cmp::min(x, gui::SURF_W);
    let y0 = core::cmp::min(y, gui::SURF_H);
    let x1 = core::cmp::min(x.saturating_add(w), gui::SURF_W);
    let y1 = core::cmp::min(y.saturating_add(h), gui::SURF_H);
    if x0 >= x1 || y0 >= y1 {
        return false;
    }
    let tx = gui::TILE_X[tile];
    let ty = gui::TILE_Y[tile];
    if tx >= fb.width || ty >= fb.height {
        return false;
    }
    // Clip against the framebuffer bounds in tile coordinates.
    let fbx1 = core::cmp::min(x1, fb.width - tx);
    let fby1 = core::cmp::min(y1, fb.height - ty);
    if x0 >= fbx1 || y0 >= fby1 {
        return false;
    }
    let base = fb.addr as *mut u32;
    let stride = fb.stride_px as usize;
    let mut yy = y0;
    while yy < fby1 {
        let srow = (yy * gui::SURF_W) as usize;
        let drow = ((ty + yy) as usize) * stride + (tx as usize);
        let mut xx = x0;
        while xx < fbx1 {
            let p = unsafe { read_volatile(surf.add(srow + xx as usize)) };
            unsafe {
                write_volatile(base.add(drow + xx as usize), p);
            }
            xx += 1;
        }
        yy += 1;
    }
    true
}

fn spawn_term(idx: usize) -> Option<(u64, u64)> {
    let (r, w) = pipe()?;
    let saved = dup(0);
    if saved < 0 {
        let _ = close(r);
        let _ = close(w);
        return None;
    }
    if dup2(r, 0) < 0 {
        let _ = close(saved as u64);
        let _ = close(r);
        let _ = close(w);
        return None;
    }
    let pid = spawn_flags(c"/term.elf", &[c"/term.elf", gui::NAMES[idx]], 0);
    let _ = dup2(saved as u64, 0);
    let _ = close(saved as u64);
    let _ = close(r);
    if pid <= 0 {
        let _ = close(w);
        return None;
    }
    Some((pid as u64, w))
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let Some(fb) = fb_info() else {
        fail(1);
    };
    if fb.width < gui::TILE_X[1] + gui::SURF_W || fb.height < gui::SURF_H {
        fail(2);
    }
    let fb_bytes = fb.stride_px * (fb.height as u64) * 4;
    say("gfx: up\n");
    let _ = Line::new()
        .str("fb: ")
        .num(fb.width as u64)
        .str("x")
        .num(fb.height as u64)
        .str(" ")
        .num(fb_bytes)
        .str(" bytes\n")
        .flush();
    let _ = Line::new()
        .str("surface ")
        .num(gui::SURF_W as u64)
        .str("x")
        .num(gui::SURF_H as u64)
        .str(" ×2\n")
        .flush();

    let mut handles = [0i64; 3];
    let mut surfs = [0u64; 2];
    for i in 0..2 {
        let h = shm_open(gui::NAMES[i], gui::SURF_BYTES, SHM_CREATE);
        if h < 0 {
            fail(3);
        }
        handles[i] = h;
        let a = shm_map(h as u64, 0);
        if a <= 0 {
            fail(4);
        }
        surfs[i] = a as u64;
    }
    let ch = shm_open(gui::CTL_NAME, gui::CTL_BYTES, SHM_CREATE);
    if ch < 0 {
        fail(5);
    }
    handles[2] = ch;
    let ctl = shm_map(ch as u64, 0);
    if ctl <= 0 {
        fail(6);
    }
    let ctl = ctl as *const u8;

    let mut focus = 0usize;
    say_focus(focus);
    draw_focus_bar(&fb, 0, focus);
    draw_focus_bar(&fb, 1, focus);

    let Some((pid1, key1)) = spawn_term(0) else {
        fail(7);
    };
    let Some((pid2, key2)) = spawn_term(1) else {
        let _ = kill_group(pid1, SIGKILL);
        let _ = wait(pid1, None);
        fail(8);
    };
    let pids = [pid1, pid2];
    let keys = [key1, key2];

    // While the GUI owns input, consume the console keyboard queue as well:
    // the PS/2 driver feeds both the console ring and SYS_INPUT, and leftover
    // console bytes would otherwise run as kernel-shell commands after exit.
    // Raw VMIN=0/VTIME=0 makes read(0) a nonblocking drain; the original
    // termios is restored on the normal shutdown path.
    let mut orig_tty = Termios::new();
    if tcgets(0, &mut orig_tty) != 0 {
        fail(9);
    }
    let mut raw_tty = Termios::raw();
    raw_tty.lflag = 0;
    if tcsets(0, &raw_tty) != 0 {
        fail(10);
    }

    let start_ms = uptime_ms();
    let mut last_seq = [0u64; 2];
    let mut damage: u64 = 0;
    let mut mx: i32 = 0;
    let mut my: i32 = 0;
    let mut buttons: u32 = 0;
    let mut events = [InputEvent {
        kind: 0,
        code: 0,
        value: 0,
        aux: 0,
    }; 16];
    loop {
        // Drain queued input events non-blocking.
        loop {
            let n = input(&mut events, INPUT_NONBLOCK);
            if n <= 0 {
                break;
            }
            let mut i = 0usize;
            while i < n as usize {
                let ev = events[i];
                if ev.kind == INPUT_MOUSE {
                    if ev.code == INPUT_MOUSE_MOVE {
                        mx = clamp_i32(mx + ev.value, 0, fb.width as i32 - 1);
                        my = clamp_i32(my + ev.aux, 0, fb.height as i32 - 1);
                    } else if ev.code == INPUT_MOUSE_BUTTON {
                        let nb = ev.value as u32;
                        if buttons & 1 == 0 && nb & 1 != 0 {
                            if let Some(t) = gui::tile_at(mx, my) {
                                if t != focus {
                                    focus = t;
                                    say_focus(focus);
                                    draw_focus_bar(&fb, 0, focus);
                                    draw_focus_bar(&fb, 1, focus);
                                }
                            }
                        }
                        buttons = nb;
                    }
                } else if ev.kind == INPUT_KEY && ev.value != 0 && ev.code != 0 && ev.code <= 0xff {
                    let ch = [ev.code as u8];
                    let _ = write_all(keys[focus], &ch);
                }
                i += 1;
            }
        }
        // Drain the console keyboard ring (raw, VMIN=0/VTIME=0).
        let mut drain = [0u8; 64];
        loop {
            let n = read(0, &mut drain);
            if n <= 0 {
                break;
            }
        }

        // Poll damage rectangles.
        let mut t = 0usize;
        while t < 2 {
            let (seq, x, y, w, h) = unsafe { gui::ctl_read(ctl, t) };
            if seq != last_seq[t] {
                // If the terminal coalesced several updates between polls, the
                // single rectangle only describes the newest one; fall back to
                // a full-surface blit for that tile so no pixels are missed.
                let full = seq != last_seq[t].wrapping_add(1);
                last_seq[t] = seq;
                let did = if full {
                    blit_rect(
                        &fb,
                        surfs[t] as *const u32,
                        t,
                        0,
                        0,
                        gui::SURF_W,
                        gui::SURF_H,
                    )
                } else {
                    blit_rect(&fb, surfs[t] as *const u32, t, x, y, w, h)
                };
                if did {
                    damage += 1;
                    if full || y < gui::HEADER_H {
                        draw_focus_bar(&fb, t, focus);
                    }
                }
            }
            t += 1;
        }

        // Either terminal exiting ends the GUI session; stop the other's
        // process group (the shell on the dead pty gets EOF when master closes).
        let mut st = 0u64;
        let exited = wait_nohang(0, Some(&mut st));
        if exited > 0 {
            let e = exited as u64;
            let other = if e == pids[0] { pids[1] } else { pids[0] };
            let _ = kill_group(other, SIGKILL);
            let _ = kill(other, SIGKILL);
            let mut st2 = 0u64;
            let _ = wait(other, Some(&mut st2));
            break;
        }
        let _ = sleep_ms(10);
    }

    let _ = tcsets(0, &orig_tty);
    let elapsed_ms = uptime_ms().saturating_sub(start_ms);
    let fps = damage
        .saturating_mul(1000)
        .checked_div(elapsed_ms)
        .unwrap_or(0);
    let _ = Line::new().str("damage ").num(damage).str("\n").flush();
    let _ = Line::new().str("gfx: fps ").num(fps).str("\n").flush();
    for h in handles {
        if h >= 0 {
            let _ = shm_close(h as u64);
        }
    }
    let _ = close(keys[0]);
    let _ = close(keys[1]);
    exit(0)
}

fn clamp_i32(v: i32, lo: i32, hi: i32) -> i32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}
