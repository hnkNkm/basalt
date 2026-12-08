//! Process-management test: getpid, spawn (with argv), wait (specific and
//! any child), spawn/wait error paths, and an orphaned child that outlives its
//! parent. Prints `spawntest: ok`, or `spawntest: FAIL <n>` and exits 1.

#![no_std]
#![no_main]

use ulib::{exit, getpid, raw_syscall, spawn, wait, Line, SYS_SPAWN};

fn fail(check: u64) -> ! {
    Line::new()
        .str("spawntest: FAIL ")
        .num(check)
        .str("\n")
        .flush();
    exit(1)
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // (a) own pid.
    let me = getpid();
    if me <= 0 {
        fail(1);
    }
    Line::new()
        .str("spawntest: pid=")
        .num(me as u64)
        .str("\n")
        .flush();

    // (b) spawn args.elf with argv, wait for exactly that pid.
    let argv = [c"args.elf", c"foo", c"bar"];
    let child = spawn(c"args.elf", &argv);
    if child <= 0 || child == me {
        fail(2);
    }
    let mut status = 0u64;
    if wait(child as u64, Some(&mut status)) != child {
        fail(3);
    }
    if status != 7 {
        fail(4);
    }
    Line::new()
        .str("spawntest: child pid=")
        .num(child as u64)
        .str(" status=")
        .num(status)
        .str("\n")
        .flush();

    // (c) a panicking child, reaped through "any child".
    let child = spawn(c"panic.elf", &[c"panic.elf"]);
    if child <= 0 {
        fail(5);
    }
    status = 0;
    if wait(0, Some(&mut status)) != child {
        fail(6);
    }
    if status != 101 {
        fail(7);
    }

    // (d) missing file.
    if spawn(c"nosuch.elf", &[c"nosuch.elf"]) != -1 {
        fail(8);
    }

    // (e) a kernel-space path pointer is rejected, not dereferenced.
    let r = unsafe { raw_syscall(SYS_SPAWN, 0xffff_ffff_8000_0000, 0, 0) } as i64;
    if r != -1 {
        fail(9);
    }

    // (f) no children left (both reaped), and a pid that is not a child.
    if wait(0, None) != -1 {
        fail(10);
    }
    if wait(me as u64, None) != -1 {
        fail(11);
    }

    // (g) orphan: spawn a sleeper and exit without waiting. The kernel must
    // keep running the child to completion and free it without a reaper.
    if spawn(c"sleep.elf", &[c"sleep.elf"]) <= 0 {
        fail(12);
    }
    Line::new().str("spawntest: ok\n").flush();
    exit(0)
}
