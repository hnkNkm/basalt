//! Fixed-size kernel diagnostic log ring (`/proc/dmesg`).
//!
//! Every byte written to the kernel serial sink (boot/`[os]` diagnostics,
//! panic/exception/backtrace output) is mirrored into a 16 KiB static ring in
//! `.bss`; user console output goes through `serial::write_*_user` and is not
//! recorded. The ring overwrites the oldest byte when full and is not line
//! buffered.
//!
//! Serial writes can happen from IRQ and panic paths, so `push_byte`/
//! `push_str` use `try_lock`: if another CPU is inside the ring, the serial
//! output is still emitted and that fragment is omitted from the ring rather
//! than ever blocking. `snapshot` (procfs open, BKL/syscall context) takes the
//! lock normally; the critical section is a short bounded memory copy.
use alloc::vec::Vec;
use spin::Mutex;

/// Ring capacity (16 KiB = 4 frames of static `.bss`; keeps boot/init
/// diagnostics across the full shard session).
pub const CAP: usize = 16 * 1024;

struct Ring {
    buf: [u8; CAP],
    head: usize,
    len: usize,
}

const fn new_ring() -> Ring {
    Ring {
        buf: [0; CAP],
        head: 0,
        len: 0,
    }
}

impl Ring {
    fn push(&mut self, b: u8) {
        if self.len < CAP {
            let tail = (self.head + self.len) % CAP;
            self.buf[tail] = b;
            self.len += 1;
        } else {
            self.buf[self.head] = b;
            self.head = (self.head + 1) % CAP;
        }
    }
}

static LOG: Mutex<Ring> = Mutex::new(new_ring());

/// Best-effort append of one kernel serial byte (never blocks).
pub fn push_byte(b: u8) {
    if let Some(mut g) = LOG.try_lock() {
        g.push(b);
    }
}

/// Best-effort append of one kernel serial string (never blocks).
pub fn push_str(s: &str) {
    if let Some(mut g) = LOG.try_lock() {
        for &b in s.as_bytes() {
            g.push(b);
        }
    }
}

/// Copy the current ring contents oldest-to-newest into a fresh bounded Vec.
/// Returns `None` if the allocation fails.
pub fn snapshot() -> Option<Vec<u8>> {
    let g = LOG.lock();
    let len = g.len;
    let mut out = Vec::new();
    out.try_reserve_exact(len).ok()?;
    for i in 0..len {
        out.push(g.buf[(g.head + i) % CAP]);
    }
    Some(out)
}
