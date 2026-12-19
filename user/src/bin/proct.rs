//! P11 process-table limit check: fill all 16 slots (the caller plus 15
//! spawned `sleep.elf` children), prove the next spawn fails, print
//! `procs: 16`, then kill and reap every child so all frames return.
//!
//! Prints `procs: 16` (exit 0), or `procs: FAIL <n>` (exit 1).

#![no_std]
#![no_main]

use ulib::{exit, kill, spawn_flags, wait, Line, SIGKILL};

fn cleanup(kids: &[u64; 16], n: usize) {
    let mut i = 0usize;
    while i < n {
        let _ = kill(kids[i], SIGKILL);
        i += 1;
    }
    i = 0;
    while i < n {
        let _ = wait(kids[i], None);
        i += 1;
    }
}

fn fail_after(kids: &[u64; 16], n: usize, code: u32) -> ! {
    cleanup(kids, n);
    Line::new()
        .str("procs: FAIL ")
        .num(code as u64)
        .str("\n")
        .flush();
    exit(1)
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut kids = [0u64; 16];
    let mut n = 0usize;
    while n < 15 {
        let pid = spawn_flags(c"/sleep.elf", &[c"/sleep.elf", c"100000"], 0);
        if pid <= 0 {
            fail_after(&kids, n, 1);
        }
        kids[n] = pid as u64;
        n += 1;
    }
    let extra = spawn_flags(c"/sleep.elf", &[c"/sleep.elf", c"100000"], 0);
    if extra != -1 {
        if extra > 0 {
            let _ = kill(extra as u64, SIGKILL);
            let _ = wait(extra as u64, None);
        }
        fail_after(&kids, n, 2);
    }
    Line::new()
        .str("procs: ")
        .num(1 + n as u64)
        .str("\n")
        .flush();
    cleanup(&kids, n);
    exit(0)
}
