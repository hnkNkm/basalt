//! Spins forever in ring 3 without a single syscall after announcing itself.
//! Only the timer (preemption) or a kill (Ctrl-C, `kill`) ends it: the target
//! for the deferred-kill tests.

#![no_std]
#![no_main]

use ulib::puts;

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    puts("busy: start\n");
    loop {
        core::hint::spin_loop();
    }
}
