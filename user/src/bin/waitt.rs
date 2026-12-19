//! P10 `SYS_WAIT_ANY` regression: timeout and poll, child exit, pipe data and
//! EOF, UDP loopback readiness, lowest-ready-index ordering, and the input
//! ring timeout on an empty queue.
//!
//! Prints `wait_any: timeout` after the first timeout check and
//! `wait_any: ok` at the end (exit 0), or `wait_any: FAIL <n>` (exit 1).

#![no_std]
#![no_main]

use ulib::{
    bind, close, exit, fork, ip4, pipe, raw_syscall, read, recvfrom, sendto, sleep_ms, socket,
    wait, write, Line, SockAddr, WaitSpec, INPUT_NONBLOCK, SYS_INPUT, SYS_WAIT_ANY, WAIT_ANY_CHILD,
    WAIT_ANY_INPUT, WAIT_ANY_PIPE, WAIT_ANY_SOCKET, WAIT_ANY_TIMEOUT,
};

const PORT: u16 = 45731;
const OUR_IP: u32 = ip4(10, 0, 2, 15);

fn fail(n: u32) -> ! {
    Line::new()
        .str("wait_any: FAIL ")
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

fn spec(kind: u64, id: u64) -> WaitSpec {
    WaitSpec { kind, id }
}

fn wait_any(entries: &[WaitSpec], timeout_ms: u64) -> i64 {
    unsafe {
        raw_syscall(
            SYS_WAIT_ANY,
            entries.as_ptr() as u64,
            entries.len() as u64,
            timeout_ms,
        ) as i64
    }
}

/// Drain any stale events so the input ring is empty before the timeout check.
fn drain_input() {
    let mut ev = [0u8; 16 * 16];
    let mut i = 0;
    while i < 64 {
        let n = unsafe {
            raw_syscall(
                SYS_INPUT,
                ev.as_mut_ptr() as u64,
                (ev.len() / 16) as u64,
                INPUT_NONBLOCK,
            )
        } as i64;
        if n <= 0 {
            break;
        }
        i += 1;
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut buf = [0u8; 64];

    // Invalid argument checks: count 0, null entries pointer, count 9.
    let empty = [spec(WAIT_ANY_PIPE, 0)];
    check(
        unsafe { raw_syscall(SYS_WAIT_ANY, empty.as_ptr() as u64, 0, 0) } as i64 == -1,
        1,
    );
    check(
        unsafe { raw_syscall(SYS_WAIT_ANY, 0, 1, 0) } as i64 == -1,
        2,
    );
    let nine = [spec(WAIT_ANY_PIPE, 0); 9];
    check(
        unsafe { raw_syscall(SYS_WAIT_ANY, nine.as_ptr() as u64, 9, 0) } as i64 == -1,
        3,
    );

    // Timeout (30 ms) and poll (0 ms) on an empty pipe with its writer open.
    let (pr, pw) = match pipe() {
        Some(p) => p,
        None => fail(4),
    };
    let pipe_rd = [spec(WAIT_ANY_PIPE, pr)];
    check(wait_any(&pipe_rd, 30) == WAIT_ANY_TIMEOUT, 5);
    check(wait_any(&pipe_rd, 0) == WAIT_ANY_TIMEOUT, 6);
    Line::new().str("wait_any: timeout\n").flush();

    // Child exact pid: notify and reap with the expected status.
    let pid = fork();
    check(pid >= 0, 7);
    if pid == 0 {
        exit(7)
    }
    let child = [spec(WAIT_ANY_CHILD, pid as u64)];
    check(wait_any(&child, 1000) == 0, 8);
    let mut st = 0u64;
    check(wait(pid as u64, Some(&mut st)) == pid && st == 7, 9);

    // Child any-pid: the child sleeps first, so an early poll times out and a
    // later blocking wait returns the ready index; wait() reaps it.
    let pid2 = fork();
    check(pid2 >= 0, 10);
    if pid2 == 0 {
        sleep_ms(60);
        exit(5)
    }
    let child_delay = [spec(WAIT_ANY_CHILD, pid2 as u64)];
    check(wait_any(&child_delay, 10) == WAIT_ANY_TIMEOUT, 11);
    let child_any = [spec(WAIT_ANY_CHILD, 0)];
    check(wait_any(&child_any, 1000) == 0, 12);
    let mut st2 = 0u64;
    check(wait(pid2 as u64, Some(&mut st2)) == pid2 && st2 == 5, 13);

    // Pipe: poll empty -> timeout; one byte -> ready; EOF -> ready and read 0.
    check(wait_any(&pipe_rd, 0) == WAIT_ANY_TIMEOUT, 14);
    check(write(pw, b"x") == 1, 15);
    check(wait_any(&pipe_rd, 0) == 0, 16);
    check(read(pr, &mut buf[..1]) == 1 && buf[0] == b'x', 17);
    check(close(pw) == 0, 18);
    check(wait_any(&pipe_rd, 100) == 0, 19);
    check(read(pr, &mut buf[..1]) == 0, 20);
    check(close(pr) == 0, 21);

    // UDP socket: loopback datagram to our own port.
    let s = socket();
    check(s >= 3, 22);
    check(bind(s as u64, PORT) == 0, 23);
    let sock_rd = [spec(WAIT_ANY_SOCKET, s as u64)];
    check(wait_any(&sock_rd, 0) == WAIT_ANY_TIMEOUT, 24);
    let dst = SockAddr {
        ip: OUR_IP,
        port: PORT,
        flags: 0,
    };
    check(sendto(s as u64, b"ping", &dst) == 4, 25);
    check(wait_any(&sock_rd, 100) == 0, 26);
    let mut from = SockAddr {
        ip: 0,
        port: 0,
        flags: 0,
    };
    let n = recvfrom(s as u64, &mut buf, &mut from);
    check(
        n == 4 && &buf[..4] == b"ping" && from.ip == OUR_IP && from.port == PORT,
        27,
    );

    // Multi-entry ordering: socket at index 0, a second pipe at index 1.
    let (pr2, pw2) = match pipe() {
        Some(p) => p,
        None => fail(28),
    };
    let both = [spec(WAIT_ANY_SOCKET, s as u64), spec(WAIT_ANY_PIPE, pr2)];
    check(write(pw2, b"y") == 1, 29);
    check(wait_any(&both, 0) == 1, 30); // only the later entry is ready
    check(sendto(s as u64, b"z", &dst) == 1, 31);
    check(wait_any(&both, 0) == 0, 32); // both ready: the lower index wins
    check(read(pr2, &mut buf[..1]) == 1 && buf[0] == b'y', 33);
    let mut from2 = SockAddr {
        ip: 0,
        port: 0,
        flags: 0,
    };
    check(
        recvfrom(s as u64, &mut buf, &mut from2) == 1 && buf[0] == b'z',
        34,
    );
    check(close(pw2) == 0, 35);
    check(close(pr2) == 0, 36);
    check(close(s as u64) == 0, 37);

    // Input ring: drain stale events, then an empty ring times out.
    drain_input();
    let input_rd = [spec(WAIT_ANY_INPUT, 0)];
    check(wait_any(&input_rd, 30) == WAIT_ANY_TIMEOUT, 38);

    Line::new().str("wait_any: ok\n").flush();
    exit(0)
}
