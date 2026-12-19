//! `sync`: flush dirty FAT nodes/copies and the AHCI write cache.

#![no_std]
#![no_main]

use ulib::{exit, sync, write, STDERR_FILENO};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    if sync() == 0 {
        exit(0)
    }
    let _ = write(STDERR_FILENO, b"sync: failed\n");
    exit(1)
}
