//! Scheduler demo A: print 64 markers with a busy delay between them so a
//! second process gets PIT-preempted in, then announce completion.

#![no_std]
#![no_main]

use ulib::{exit, puts};

const MARKERS: u32 = 64;
const SPIN: u32 = 200_000;

fn delay() {
    let mut i = 0u32;
    while i < SPIN {
        // Volatile read keeps the loop (and the 10 ms preemption window).
        unsafe {
            core::ptr::read_volatile(&i);
        }
        i += 1;
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut n = 0u32;
    while n < MARKERS {
        puts("A\n");
        delay();
        n += 1;
    }
    puts("spin A done\n");
    exit(0)
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
