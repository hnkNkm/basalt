//! Interactive stdin demo: read from fd 0 in 128-byte chunks, echo each chunk
//! to fd 1, and stop after a newline (or EOF). `run echo.elf` blocks inside
//! the kernel until the user types something.

#![no_std]
#![no_main]

use ulib::{exit, read, tcgets, tcsets, write, Termios, ECHO, STDIN_FILENO, STDOUT_FILENO};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // The console default echoes input for the shell. This program prints what
    // it reads, so turn ECHO off while it runs (a pipe/script fd simply fails
    // the ioctl and keeps the default). Restore it before exiting.
    let mut orig = Termios::new();
    let saved = tcgets(STDIN_FILENO, &mut orig) == 0;
    if saved {
        let mut t = orig;
        t.lflag &= !ECHO;
        let _ = tcsets(STDIN_FILENO, &t);
    }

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
    if saved {
        let _ = tcsets(STDIN_FILENO, &orig);
    }
    exit(0)
}
