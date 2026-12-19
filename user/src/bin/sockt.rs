//! P10/P13 socket-type check: `SOCK_STREAM` (with and without `O_CLOEXEC`)
//! creates a closed TCP endpoint, and `SOCK_DGRAM` still creates a UDP socket.
//!
//! Prints `sock: stream ok`, then `sock: ok` (exit 0), or `sock: FAIL <n>`.

#![no_std]
#![no_main]

use ulib::{close, exit, raw_syscall, Line, O_CLOEXEC, SOCK_DGRAM, SOCK_STREAM, SYS_SOCKET};

fn fail(n: u32) -> ! {
    Line::new()
        .str("sock: FAIL ")
        .num(n as u64)
        .str("\n")
        .flush();
    exit(1)
}

fn check(ok: bool, n: u32) {
    if !ok {
        fail(n)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let s = unsafe { raw_syscall(SYS_SOCKET, SOCK_STREAM, 0, 0) } as i64;
    check(s >= 3, 1);
    check(close(s as u64) == 0, 1);
    let s = unsafe { raw_syscall(SYS_SOCKET, SOCK_STREAM | O_CLOEXEC, 0, 0) } as i64;
    check(s >= 3, 2);
    check(close(s as u64) == 0, 2);
    Line::new().str("sock: stream ok\n").flush();

    let d = unsafe { raw_syscall(SYS_SOCKET, SOCK_DGRAM, 0, 0) } as i64;
    check(d >= 3, 3);
    check(close(d as u64) == 0, 4);

    Line::new().str("sock: ok\n").flush();
    exit(0)
}
