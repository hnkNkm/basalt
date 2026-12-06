//! Regression test for "descriptors close at process exit, not at reap": the
//! parent reads a child's output through a pipe until EOF BEFORE it calls
//! `wait`. EOF can only arrive if the exited child's write end was closed at
//! exit (a zombie that is not reaped yet must not keep the pipe open).
//! Prints `pipet: ok`, or `pipet: FAIL <n>` and exits 1.

#![no_std]
#![no_main]

use ulib::{close, dup, dup2, exit, pipe, read, spawn, wait, Line};

fn fail(check: u64) -> ! {
    Line::new().str("pipet: FAIL ").num(check).str("\n").flush();
    exit(1)
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let Some((r, w)) = pipe() else { fail(1) };
    let saved = dup(1);
    if saved < 0 {
        fail(2);
    }
    let saved = saved as u64;
    if dup2(w, 1) != 1 {
        fail(3);
    }
    let child = spawn(c"args.elf", &[c"args.elf", c"x"]);
    // Restore stdout and drop our own write end: the child's inherited fd 1 is
    // the only writer left.
    if dup2(saved, 1) != 1 {
        fail(4);
    }
    close(saved);
    close(w);
    if child <= 0 {
        fail(5);
    }

    // Read to EOF first; `wait` comes afterwards.
    let mut buf = [0u8; 256];
    let mut len = 0;
    loop {
        let n = read(r, &mut buf[len..]);
        if n < 0 {
            fail(6);
        }
        if n == 0 {
            break;
        }
        len += n as usize;
        if len == buf.len() {
            fail(7);
        }
    }
    close(r);

    let want = b"args: pid=";
    if !buf[..len].windows(want.len()).any(|w| w == want) {
        fail(8);
    }
    let mut status = 0u64;
    if wait(child as u64, Some(&mut status)) != child {
        fail(9);
    }
    if status != 7 {
        fail(10);
    }
    Line::new().str("pipet: ok\n").flush();
    exit(0)
}
