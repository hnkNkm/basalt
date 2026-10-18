//! Ring-3 demo program: writes a greeting through the shared `ulib` syscall
//! wrappers and exits.

#![no_std]
#![no_main]

use ulib::{exit, puts};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    puts("hello from user mode\n");
    exit(0)
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
