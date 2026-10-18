//! Scheduler demo B: same marker/delay loop as spin_a, tagged B.

#![no_std]
#![no_main]

use ulib::{exit, puts};

const MARKERS: u32 = 64;
const SPIN: u32 = 200_000;

fn delay() {
    let mut i = 0u32;
    while i < SPIN {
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
        puts("B\n");
        delay();
        n += 1;
    }
    puts("spin B done\n");
    exit(0)
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
