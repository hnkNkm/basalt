//! Interactive stdin demo: read from fd 0 in 128-byte chunks, echo each chunk
//! to fd 1, and stop after a newline (or EOF). `run echo.elf` blocks inside
//! the kernel until the user types something.

#![no_std]
#![no_main]

use ulib::{exit, read, write, STDIN_FILENO, STDOUT_FILENO};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut buf = [0u8; 128];
    loop {
        let n = read(STDIN_FILENO, &mut buf);
        if n <= 0 {
            break; // EOF or error
        }
        let n = n as usize;
        if write(STDOUT_FILENO, &buf[..n]) < 0 {
            break;
        }
        if buf[..n].contains(&b'\n') {
            break;
        }
    }
    exit(0)
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
