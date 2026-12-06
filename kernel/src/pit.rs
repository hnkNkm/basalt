//! PIT channel 0: IRQ0 at 100 Hz, driving the uptime counter.

use crate::port::Port;

const PIT_CMD: Port = Port(0x43);
const PIT_CH0: Port = Port(0x40);

/// Ticks per second.
pub const HZ: u64 = 100;

static UPTIME_TICKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Program the timer and (via PIC masks) enable IRQ0.
pub fn init() {
    let divisor = 1_193_182u32 / HZ as u32;
    PIT_CMD.outb(0x36); // channel 0, lo/hi, mode 3 (square wave)
    PIT_CH0.outb((divisor & 0xff) as u8);
    PIT_CH0.outb((divisor >> 8) as u8);
}

/// IRQ0 handler: one uptime tick.
pub fn on_tick() {
    UPTIME_TICKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Ticks since kernel start (monotonic, 100 Hz).
pub fn ticks() -> u64 {
    UPTIME_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// Seconds since kernel start (fractional).
pub fn uptime_secs() -> (u64, u32) {
    let t = UPTIME_TICKS.load(core::sync::atomic::Ordering::Relaxed);
    (t / HZ, ((t % HZ) * 100 / HZ) as u32)
}

/// Busy-halt wait for `ms` milliseconds (tick granularity, ~10 ms).
pub fn sleep_ms(ms: u64) {
    let start = UPTIME_TICKS.load(core::sync::atomic::Ordering::Relaxed);
    let target = start + ms * HZ / 1000;
    while UPTIME_TICKS.load(core::sync::atomic::Ordering::Relaxed) < target {
        crate::irq::hlt();
    }
}
