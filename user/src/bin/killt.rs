//! `kill`/`setfg` test. Numbered checks:
//! 1. spawn `sleep 100000` (let it block), `kill` -> 0, `wait` -> status 137;
//! 2. spawn `busy`, one `yield_now()`, `kill` -> 0, `wait` -> status 137;
//! 3. `kill(9999, SIGKILL)` -> -1;
//! 4. `kill` of an already reaped pid -> -1;
//! 5. `set_foreground` of a pid that is not the caller or its child -> -1;
//! 6. `set_foreground(self)` and `set_foreground(0)` -> 0.
//!
//! Prints `killt: ok`, or `killt: FAIL <n>` and exits 1.

#![no_std]
#![no_main]

use ulib::{exit, getpid, kill, set_foreground, spawn, wait, yield_now, Line, SIGKILL};

fn fail(n: u64) -> ! {
    Line::new().str("killt: FAIL ").num(n).str("\n").flush();
    exit(1)
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let me = getpid();

    // (1) a sleeper: let it reach `sleep` (Blocked), then kill it.
    let sleeper = spawn(c"sleep.elf", &[c"sleep.elf", c"100000"]);
    if sleeper <= 0 {
        fail(1);
    }
    yield_now();
    if kill(sleeper as u64, SIGKILL) != 0 {
        fail(1);
    }
    let mut status = 0u64;
    if wait(sleeper as u64, Some(&mut status)) != sleeper || status != 137 {
        fail(1);
    }

    // (2) a CPU hog: runs until the timer preempts it, then is killed.
    let hog = spawn(c"busy.elf", &[c"busy.elf"]);
    if hog <= 0 {
        fail(2);
    }
    yield_now();
    if kill(hog as u64, SIGKILL) != 0 {
        fail(2);
    }
    status = 0;
    if wait(hog as u64, Some(&mut status)) != hog || status != 137 {
        fail(2);
    }

    // (3) unknown pid, (4) already reaped pid.
    if kill(9999, SIGKILL) != -1 {
        fail(3);
    }
    if kill(hog as u64, SIGKILL) != -1 {
        fail(4);
    }

    // (5) only the caller, its children and 0 may be the foreground.
    if set_foreground(me as u64 + 1000) != -1 {
        fail(5);
    }
    // (6) the caller itself and "none" are accepted.
    if set_foreground(me as u64) != 0 || set_foreground(0) != 0 {
        fail(6);
    }

    Line::new().str("killt: ok\n").flush();
    exit(0)
}
