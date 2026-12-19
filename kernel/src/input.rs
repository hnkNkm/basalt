//! Generic input event ring (keyboard + PS/2 mouse). One fixed 2 KiB ring;
//! producers are IRQ1/IRQ12 (IF=0 under the BKL), consumers are `SYS_INPUT`.
//! The console keyboard byte ring is separate: this ring never steals a key
//! from the shell, it only mirrors events for `/dev/input`-style readers.

use common::{InputEvent, INPUT_MOUSE, INPUT_MOUSE_BUTTON, INPUT_MOUSE_MOVE};
use core::sync::atomic::{AtomicUsize, Ordering};

const CAP: usize = 128; // 128 * 16 = 2048 bytes
const MASK: usize = CAP - 1;

struct Ring {
    buf: core::cell::UnsafeCell<[InputEvent; CAP]>,
    head: AtomicUsize,
    tail: AtomicUsize,
}
unsafe impl Sync for Ring {}
static RING: Ring = Ring {
    buf: core::cell::UnsafeCell::new(
        [const {
            InputEvent {
                kind: 0,
                code: 0,
                value: 0,
                aux: 0,
            }
        }; CAP],
    ),
    head: AtomicUsize::new(0),
    tail: AtomicUsize::new(0),
};

fn push(ev: InputEvent) {
    // A full ring drops the newest event; no allocation and no blocking in IRQ.
    let h = RING.head.load(Ordering::Relaxed);
    let t = RING.tail.load(Ordering::Acquire);
    let next = (h + 1) & MASK;
    if next == t {
        return;
    }
    unsafe { (*RING.buf.get())[h] = ev };
    RING.head.store(next, Ordering::Release);
    crate::process::wake_input();
}

/// Mirror a translated keyboard character into the event ring. The console
/// byte ring remains the authoritative keyboard path.
pub fn key(code: u32) {
    push(InputEvent {
        kind: common::INPUT_KEY,
        code,
        value: 1,
        aux: 0,
    });
}

pub fn mouse_move(dx: i32, dy: i32) {
    push(InputEvent {
        kind: INPUT_MOUSE,
        code: INPUT_MOUSE_MOVE,
        value: dx,
        aux: dy,
    });
}

pub fn mouse_buttons(mask: u32) {
    push(InputEvent {
        kind: INPUT_MOUSE,
        code: INPUT_MOUSE_BUTTON,
        value: mask as i32,
        aux: 0,
    });
}

/// True when the event ring holds at least one event. Lock-free, callable
/// from syscall and IRQ context under the BKL.
pub fn ready() -> bool {
    let t = RING.tail.load(Ordering::Relaxed);
    let h = RING.head.load(Ordering::Acquire);
    t != h
}

/// Copy up to `out.len()` queued events. IRQ-safe (single consumer under BKL).
pub fn read(out: &mut [InputEvent]) -> usize {
    let mut n = 0;
    while n < out.len() {
        let t = RING.tail.load(Ordering::Relaxed);
        let h = RING.head.load(Ordering::Acquire);
        if t == h {
            break;
        }
        out[n] = unsafe { (*RING.buf.get())[t] };
        RING.tail.store((t + 1) & MASK, Ordering::Release);
        n += 1;
    }
    n
}
