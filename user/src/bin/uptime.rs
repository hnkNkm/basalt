//! `uptime`: prints the time since boot as `up S.CC s` (the kernel shell's
//! format), from `uptime_ms()`.

#![no_std]
#![no_main]

use ulib::{exit, uptime_ms, Line};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let ms = uptime_ms();
    Line::new()
        .str("up ")
        .num(ms / 1000)
        .str(".")
        .num_pad(ms % 1000 / 10, 2)
        .str(" s\n")
        .flush();
    exit(0)
}
