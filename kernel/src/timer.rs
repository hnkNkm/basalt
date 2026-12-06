//! Kernel tick counter: one monotonic counter at `HZ`, advanced by the timer
//! interrupt on vector 32. The tick source is the local APIC timer when the
//! APIC path is up (`apic.rs`) and the PIT otherwise (`pit.rs`); everything
//! above this module (sleep deadlines, uptime, the shell) is source-agnostic.

use core::sync::atomic::{AtomicU64, Ordering};

/// Ticks per second.
pub const HZ: u64 = 100;

static UPTIME_TICKS: AtomicU64 = AtomicU64::new(0);

/// Timer interrupt handler hook: one uptime tick.
pub fn on_tick() {
    UPTIME_TICKS.fetch_add(1, Ordering::Relaxed);
}

/// Ticks since kernel start (monotonic, `HZ` per second).
pub fn ticks() -> u64 {
    UPTIME_TICKS.load(Ordering::Relaxed)
}

/// Seconds since kernel start (fractional).
pub fn uptime_secs() -> (u64, u32) {
    let t = ticks();
    (t / HZ, ((t % HZ) * 100 / HZ) as u32)
}

/// Busy-halt wait for `ms` milliseconds (tick granularity, ~10 ms).
pub fn sleep_ms(ms: u64) {
    let target = ticks() + ms * HZ / 1000;
    while ticks() < target {
        crate::irq::hlt();
    }
}
