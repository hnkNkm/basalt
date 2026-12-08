//! `kill`/process-group test. Numbered checks:
//! 1. spawn `sleep 100000` (let it block), `kill` -> 0, `wait` -> status 137;
//! 2. spawn `busy`, one `yield_now()`, `kill` -> 0, `wait` -> status 137;
//! 3. `kill(9999, SIGKILL)` -> -1;
//! 4. `kill` of an already reaped pid -> -1;
//! 5. `setpgid` of an unknown pid -> -1;
//! 6. `setpgid(0, 0)` and `getpgid(0)` name the caller's own group.
//!
//! Prints `killt: ok`, or `killt: FAIL <n>` and exits 1.

#![no_std]
#![no_main]

use ulib::{exit, getpgid, getpid, kill, setpgid, spawn, wait, yield_now, Line, SIGKILL};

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

    // (5) an unknown pid cannot be moved.
    if setpgid(me as u64 + 1000, 0) != -1 {
        fail(5);
    }
    // (6) the caller may (re)join its own group; pgid 0 means its own pid.
    let pid = me as u64;
    if setpgid(0, 0) != 0 || getpgid(0) != pid as i64 || getpgid(pid) != pid as i64 {
        fail(6);
    }

    Line::new().str("killt: ok\n").flush();
    exit(0)
}
