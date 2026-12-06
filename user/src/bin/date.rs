//! `date`: prints the wall clock as `date: YYYY-MM-DD HH:MM:SS` (UTC), the
//! same format as the kernel shell's `date`. `time()` returns Unix epoch
//! seconds; `civil_from_epoch` converts back with the kernel's own routines.

#![no_std]
#![no_main]

use ulib::{civil_from_epoch, exit, time, Line};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let (y, mo, d, h, mi, s) = civil_from_epoch(time());
    Line::new()
        .str("date: ")
        .num_pad(y as u64, 4)
        .str("-")
        .num_pad(mo as u64, 2)
        .str("-")
        .num_pad(d as u64, 2)
        .str(" ")
        .num_pad(h as u64, 2)
        .str(":")
        .num_pad(mi as u64, 2)
        .str(":")
        .num_pad(s as u64, 2)
        .str("\n")
        .flush();
    exit(0)
}
