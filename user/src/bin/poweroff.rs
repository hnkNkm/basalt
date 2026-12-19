//! `poweroff`: sync all filesystem state and power off through ACPI S5.

#![no_std]
#![no_main]

use ulib::{exit, poweroff, puts, write, STDERR_FILENO};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    puts("poweroff: shutting down\n");
    if poweroff() == 0 {
        exit(0)
    }
    let _ = write(STDERR_FILENO, b"poweroff: ACPI poweroff not supported\n");
    exit(1)
}
