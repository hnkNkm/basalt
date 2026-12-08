//! The big kernel lock (BKL): one ticket lock that serializes ALL kernel work.
//!
//! Every CPU that enters the kernel from ring 3 (syscall, fault, timer, IPI,
//! keyboard) or from its idle context takes the BKL in `idt::handle_interrupt`
//! and gives it back in the IDT stub AFTER `rsp` was switched to the frame
//! that will resume (`process::bkl_release`): releasing earlier would let
//! another CPU resume the slot just parked on the very kernel stack the old
//! CPU is still returning on. Everything the kernel keeps in `static mut` or
//! `UnsafeCell` (`Sched`, the frame bitmap, the FAT cache, AHCI command
//! state, the heap and console behind their leaf `spin::Mutex`es, the keyboard
//! ring consumer) relies on it, exactly as it relied on "one CPU, IF=0"
//! before.
//!
//! Who holds it:
//! - The boot CPU holds it from the first instruction (the static starts
//!   locked, ticket 0 belongs to CPU 0) through boot and the kernel shell. The
//!   shell runs with IF=1; interrupts that nest on a CPU that already holds
//!   the lock (`percpu::Cpu::holds`) do not take it again and touch only what
//!   they always touched.
//! - `process::run` gives it up in `scheduler_start` (the boot CPU becomes an
//!   ordinary worker) and takes it back in `finish_scheduler`, which the boot
//!   CPU runs when the last process is gone.
//! - Pure vectors (`idt::pure_vector`: AHCI MSI, the AHCI watchdog tick,
//!   spurious) never take it: they touch only MMIO and atomics.
//!
//! Lock order: BKL, then the leaf locks (heap, console). Only BKL holders
//! take the leaf locks, so they never contend; the panic path takes neither.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Next ticket to hand out / ticket being served. The lock starts HELD (by
/// the boot CPU): ticket 0 is served and not yet released.
static NEXT: AtomicU32 = AtomicU32::new(1);
static SERVING: AtomicU32 = AtomicU32::new(0);

/// Set by the panic handler (and the fatal exception path): spinners halt
/// instead of waiting for a CPU that will never release.
pub static PANICKING: AtomicBool = AtomicBool::new(false);

/// Take the lock (FIFO). Must be called with IF=0.
pub fn lock() {
    let t = NEXT.fetch_add(1, Ordering::Relaxed);
    while SERVING.load(Ordering::Acquire) != t {
        if PANICKING.load(Ordering::Relaxed) {
            crate::irq::halt_forever();
        }
        core::hint::spin_loop();
    }
}

/// Take the lock only if it is free right now; no ticket is taken on failure
/// (a ticket nobody serves would wedge every later `lock()` behind a CPU that
/// went back to idling). CAS of `NEXT` from the value `SERVING` shows: it
/// succeeds only when no ticket is outstanding. Must be called with IF=0.
pub fn try_lock() -> bool {
    let s = SERVING.load(Ordering::Relaxed);
    NEXT.compare_exchange(s, s.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

/// Release the lock; the caller holds it.
pub fn unlock() {
    SERVING.store(
        SERVING.load(Ordering::Relaxed).wrapping_add(1),
        Ordering::Release,
    );
}

/// Somebody holds the lock. Cheap (two loads); used by the accessor asserts
/// to catch kernel state touched with no lock at all.
pub fn is_locked() -> bool {
    NEXT.load(Ordering::Relaxed) != SERVING.load(Ordering::Relaxed)
}

/// Assert the lock is held (by anybody; the accessors cannot afford a CPU
/// lookup). Silent while the kernel is already panicking.
#[inline]
pub fn assert_held() {
    if !is_locked() && !PANICKING.load(Ordering::Relaxed) {
        panic!("bkl: kernel state touched without the big kernel lock");
    }
}
