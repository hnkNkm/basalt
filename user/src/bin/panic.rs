//! Panic demo: panics on purpose. The shared `ulib` panic handler must print
//! `panic` on stderr and exit with status 101, so `run panic.elf` ends with
//! `run: 'panic.elf' exited with status 101` instead of hanging.

#![no_std]
#![no_main]

use ulib as _;

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    panic!()
}
