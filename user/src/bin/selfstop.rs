//! SIGSTOP itself. Run as the only process of a kernel `run` batch, nothing
//! can ever send SIGCONT, so `schedule`'s deadlock breaker SIGKILLs it: `run`
//! reports status 137 and returns to the prompt. If a shell `fg` continues it
//! (where a live shell can send SIGCONT), it prints and exits 0.

#![no_std]
#![no_main]

use ulib::{exit, getpid, kill, Line, SIGSTOP};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    Line::new().str("selfstop: stopping\n").flush();
    let _ = kill(getpid() as u64, SIGSTOP);
    Line::new().str("selfstop: resumed\n").flush();
    exit(0)
}
