//! Keyboard input: PS/2 scancode set 1 (US layout, shift handling) and the
//! COM1 serial receiver, feeding one lock-free ring (IRQ pushes, shell
//! polls). IRQ1 and IRQ4 both target the boot CPU and run with IF=0 under the
//! BKL, so their `push` calls never interleave.

use crate::port::Port;
use core::sync::atomic::{AtomicUsize, Ordering};

const KBD_DATA: Port = Port(0x60);
const KBD_STATUS: Port = Port(0x64);

/// Ring capacity. A serial command line is at most 130 bytes (the shells cap
/// a line at 128); the test driver keeps at most one line in flight, so the
/// producer cannot overrun this.
const RING_SIZE: usize = 256;
const RING_MASK: usize = RING_SIZE - 1;

static RING: Ring = Ring::new();

struct Ring {
    buf: core::cell::UnsafeCell<[u8; RING_SIZE]>,
    head: AtomicUsize, // written by the IRQ handlers
    tail: AtomicUsize, // written by the consumer
}

// Producers are the IRQ1 and IRQ4 handlers (both on the boot CPU, IF=0, under
// the BKL); the consumer is the shell or a `read(0)` (also under the BKL).
unsafe impl Sync for Ring {}

impl Ring {
    const fn new() -> Self {
        Ring {
            buf: core::cell::UnsafeCell::new([0; RING_SIZE]),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    fn push(&self, b: u8) {
        let h = self.head.load(Ordering::Relaxed);
        let t = self.tail.load(Ordering::Relaxed);
        let next = (h + 1) & RING_MASK;
        if next == t {
            return; // full: drop
        }
        unsafe {
            (*self.buf.get())[h] = b;
        }
        self.head.store(next, Ordering::Release);
    }

    fn input_ready(&self, len: usize, isig: bool) -> bool {
        let t = self.tail.load(Ordering::Relaxed);
        let h = self.head.load(Ordering::Acquire);
        let count = h.wrapping_sub(t) & RING_MASK;
        if count == 0 {
            return false;
        }
        if count >= len || count == RING_MASK {
            return true;
        }
        let buf = unsafe { &*self.buf.get() };
        (0..count).any(|i| {
            let b = buf[(t + i) & RING_MASK];
            b == b'\n' || (isig && b == CTRL_C)
        })
    }

    fn flush(&self) {
        let h = self.head.load(Ordering::Acquire);
        self.tail.store(h, Ordering::Relaxed);
    }

    fn pop(&self) -> Option<u8> {
        let t = self.tail.load(Ordering::Relaxed);
        let h = self.head.load(Ordering::Acquire);
        if t == h {
            return None;
        }
        let b = unsafe { (*self.buf.get())[t] };
        self.tail.store((t + 1) & RING_MASK, Ordering::Relaxed);
        Some(b)
    }
}

static SHIFT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static EXTENDED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static CTRL_L: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static CTRL_R: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// ETX, the byte Ctrl-C delivers to stdin when no foreground process claims
/// the interrupt. Like a newline it completes a blocking `read(0)`.
pub const CTRL_C: u8 = 0x03;

/// Ctrl-C from any source: SIGINT to the console foreground process group,
/// or queue ETX for stdin when no process claims it (the shells treat ETX
/// like a cancelled line).
fn ctrl_c() {
    if !crate::process::console_isig() || !crate::process::on_ctrl_c() {
        RING.push(CTRL_C);
    }
}

/// Ctrl-Z from any source: SIGTSTP to the console foreground process group.
/// With `ISIG` clear it is ordinary input (`0x1a`); without a claiming
/// foreground process nothing is queued, as before.
fn ctrl_z() {
    if crate::process::console_isig() {
        crate::process::on_ctrl_z();
    } else {
        RING.push(0x1a);
    }
}

/// Drop every queued input byte (Ctrl-C/Ctrl-Z discard the partial line).
pub fn flush() {
    RING.flush();
}

/// Feed one byte received on COM1 through the same path as a translated
/// scancode. CR/LF both complete a line, DEL and BS both delete, ETX goes
/// through `process::on_interrupt_key`, and all other control bytes are
/// dropped. Producer side only (IRQ4, IF=0).
pub fn inject_serial(b: u8) {
    match b {
        0x03 => ctrl_c(),
        0x1a => ctrl_z(),
        0x0d | 0x0a => RING.push(b'\n'),
        0x08 | 0x7f => RING.push(0x08),
        // ESC is data for a raw tty (and is ignored by both shells).
        0x1b => RING.push(0x1b),
        b if b == b' ' || b.is_ascii_graphic() => RING.push(b),
        _ => {}
    }
}

/// Discard whatever the 8042 output buffer holds (called once, IF=0, when the
/// keyboard interrupt moves to the I/O APIC).
pub fn drain_controller() {
    while KBD_STATUS.inb() & 1 != 0 {
        KBD_DATA.inb();
    }
}

/// IRQ1 handler: translate scancodes to characters and queue them.
pub fn on_irq() {
    if KBD_STATUS.inb() & 1 == 0 {
        return;
    }
    let sc = KBD_DATA.inb();
    if sc == 0xe0 {
        EXTENDED.store(true, Ordering::Relaxed);
        return;
    }
    if EXTENDED.swap(false, Ordering::Relaxed) {
        // Only right Ctrl (E0 1D / E0 9D) matters; other extended keys
        // (arrows etc.) are ignored for now.
        match sc {
            0x1d => CTRL_R.store(true, Ordering::Relaxed),
            0x9d => CTRL_R.store(false, Ordering::Relaxed),
            _ => {}
        }
        return;
    }
    if sc & 0x80 != 0 {
        match sc {
            0xaa | 0xb6 => SHIFT.store(false, Ordering::Relaxed),
            0x9d => CTRL_L.store(false, Ordering::Relaxed),
            _ => {}
        }
        return;
    }
    let ctrl = CTRL_L.load(Ordering::Relaxed) || CTRL_R.load(Ordering::Relaxed);
    match sc {
        0x2a | 0x36 => SHIFT.store(true, Ordering::Relaxed),
        0x1d => CTRL_L.store(true, Ordering::Relaxed),
        0x0e => {
            RING.push(0x08);
            crate::input::key(0x08);
        }
        0x1c => {
            RING.push(b'\n');
            crate::input::key(b'\n' as u32);
        }
        // Ctrl+C: interrupt the foreground process, or queue ETX as input.
        0x2e if ctrl => ctrl_c(),
        // Ctrl+Z: stop the foreground process group (SIGTSTP).
        0x2c if ctrl => ctrl_z(),
        _ => {
            if let Some(c) = lookup(sc, SHIFT.load(Ordering::Relaxed)) {
                // Other Ctrl+letter combinations are dropped.
                if !(ctrl && c.is_ascii_alphabetic()) {
                    RING.push(c);
                    crate::input::key(c as u32);
                }
            }
        }
    }
}

/// Non-consuming readiness query for a blocking byte-oriented read of up to
/// `len` bytes: true when the ring holds a newline, at least `len` bytes, or
/// is full (a full ring drops further input, so waiting longer would never
/// help). `isig` makes ETX a terminator too; with `ISIG` off it is data.
/// Consumer side only (IF=0 syscall context).
pub fn input_ready(len: usize, isig: bool) -> bool {
    RING.input_ready(len, isig)
}

/// Poll for the next translated character (shell side).
pub fn pop() -> Option<u8> {
    RING.pop()
}

fn lookup(sc: u8, shift: bool) -> Option<u8> {
    let (base, upper): (u8, u8) = match sc {
        0x01 => (0x1b, 0x1b),
        0x02 => (b'1', b'!'),
        0x03 => (b'2', b'@'),
        0x04 => (b'3', b'#'),
        0x05 => (b'4', b'$'),
        0x06 => (b'5', b'%'),
        0x07 => (b'6', b'^'),
        0x08 => (b'7', b'&'),
        0x09 => (b'8', b'*'),
        0x0a => (b'9', b'('),
        0x0b => (b'0', b')'),
        0x0c => (b'-', b'_'),
        0x0d => (b'=', b'+'),
        0x0f => (b'\t', b'\t'),
        0x10 => (b'q', b'Q'),
        0x11 => (b'w', b'W'),
        0x12 => (b'e', b'E'),
        0x13 => (b'r', b'R'),
        0x14 => (b't', b'T'),
        0x15 => (b'y', b'Y'),
        0x16 => (b'u', b'U'),
        0x17 => (b'i', b'I'),
        0x18 => (b'o', b'O'),
        0x19 => (b'p', b'P'),
        0x1a => (b'[', b'{'),
        0x1b => (b']', b'}'),
        0x1e => (b'a', b'A'),
        0x1f => (b's', b'S'),
        0x20 => (b'd', b'D'),
        0x21 => (b'f', b'F'),
        0x22 => (b'g', b'G'),
        0x23 => (b'h', b'H'),
        0x24 => (b'j', b'J'),
        0x25 => (b'k', b'K'),
        0x26 => (b'l', b'L'),
        0x27 => (b';', b':'),
        0x28 => (b'\'', b'"'),
        0x29 => (b'`', b'~'),
        0x2b => (b'\\', b'|'),
        0x2c => (b'z', b'Z'),
        0x2d => (b'x', b'X'),
        0x2e => (b'c', b'C'),
        0x2f => (b'v', b'V'),
        0x30 => (b'b', b'B'),
        0x31 => (b'n', b'N'),
        0x32 => (b'm', b'M'),
        0x33 => (b',', b'<'),
        0x34 => (b'.', b'>'),
        0x35 => (b'/', b'?'),
        0x39 => (b' ', b' '),
        _ => return None,
    };
    Some(if shift { upper } else { base })
}
