//! UDP socket regression (needs no NIC: it uses the local delivery path).
//! Numbered checks, each failing as `net: FAIL <n>`:
//!
//!  1. `socket()` works, `SOCK_STREAM` creates a closed endpoint (and can be
//!     closed immediately);
//!  2. `bind` rules: port 0, a second bind, a port in use, a bad fd and a
//!     non-socket fd are all -1;
//!  3. `read`/`write` on a socket fd are -1;
//!  4. bad pointers (kernel/unmapped/NULL buffer or address, too long) are -1
//!     for `sendto` and `recvfrom`, and nothing is consumed;
//!  5. loopback to 10.0.2.15 and 127.0.0.1: payload, sender address, the
//!     implicit ephemeral bind, a reply back to the sender;
//!  6. `MSG_DONTWAIT` on an empty socket is -1; truncation keeps `len` bytes
//!     and discards the rest; an empty and a 1472-byte datagram work;
//!  7. a socket queues exactly 8 datagrams (in order) and drops the rest;
//!     a datagram to a port nobody owns is accepted and dropped;
//!  8. a forked child shares the socket (same port); the port is free again
//!     once every reference is closed;
//!  9. a receiver blocked in `recvfrom` survives a SIGUSR1 handler and then
//!     gets its datagram (a pipe synchronizes "handler installed"); 10. a blocked receiver dies of SIGINT (130);
//! 11. at most 16 sockets exist, and closing them frees the slots;
//! 12. limited broadcast (255.255.255.255) and subnet broadcast (10.0.2.255)
//!     are accepted, delivered to sockets bound to the UDP port with the
//!     sender address/port, while 0.0.0.0 and the subnet network address are
//!     still refused.
//!
//! Prints `net: ok` (exit 0) or `net: FAIL <n>` (exit 1).

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU64, Ordering};
use ulib::{
    bind, close, exit, fork, ip4, kill, pipe, raw_syscall, raw_syscall4, read, recvfrom, sendto,
    sigaction, sleep_ms, socket, wait, write, Line, SockAddr, MSG_DONTWAIT, SIGINT, SIGUSR1,
    SOCK_DGRAM, SOCK_STREAM, SYS_RECVFROM, SYS_SENDTO, SYS_SOCKET, UDP_MAX_PAYLOAD,
};

const KERNEL_PTR: u64 = 0xffff_ffff_8010_0000;
const UNMAPPED_PTR: u64 = 0x6000_0000;
const OUR_IP: u32 = ip4(10, 0, 2, 15);
const LOOPBACK: u32 = ip4(127, 0, 0, 1);
const LIMITED_BCAST: u32 = ip4(255, 255, 255, 255);
const SUBNET_BCAST: u32 = ip4(10, 0, 2, 255);
const NETWORK_ADDR: u32 = ip4(10, 0, 2, 0);
const NONBLOCK: u16 = MSG_DONTWAIT;

static USR1_RUNS: AtomicU64 = AtomicU64::new(0);

extern "C" fn on_usr1(_sig: u64) {
    USR1_RUNS.fetch_add(1, Ordering::SeqCst);
}

fn fail(n: u32) -> ! {
    Line::new()
        .str("net: FAIL ")
        .num(n as u64)
        .str("\n")
        .flush();
    exit(1)
}

fn check(cond: bool, n: u32) {
    if !cond {
        fail(n);
    }
}

fn sock() -> u64 {
    let s = socket();
    check(s >= 3, 1);
    s as u64
}

fn to(ip: u32, port: u16) -> SockAddr {
    SockAddr { ip, port, flags: 0 }
}

/// Non-blocking receive into `buf`: the length and sender, or None.
fn try_recv(fd: u64, buf: &mut [u8]) -> Option<(usize, SockAddr)> {
    let mut a = SockAddr {
        ip: 0,
        port: 0,
        flags: NONBLOCK,
    };
    let n = recvfrom(fd, buf, &mut a);
    if n < 0 {
        None
    } else {
        Some((n as usize, a))
    }
}

fn status_of(pid: i64) -> u64 {
    let mut st = 0u64;
    if pid <= 0 || wait(pid as u64, Some(&mut st)) != pid {
        return u64::MAX;
    }
    st
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // 1
    let a = sock();
    let b = sock();
    let st = unsafe { raw_syscall(SYS_SOCKET, SOCK_STREAM, 0, 0) } as i64;
    check(st >= 3, 1);
    check(close(st as u64) == 0, 1);
    check(
        unsafe { raw_syscall(SYS_SOCKET, SOCK_DGRAM, 0, 0) } as i64 >= 3,
        1,
    );
    // (that third socket leaks until exit on purpose: it is slot 3 of 16)

    // 2
    check(bind(a, 0) == -1, 2);
    check(bind(a, 9001) == 0, 2);
    check(bind(a, 9005) == -1, 2);
    check(bind(b, 9001) == -1, 2);
    check(bind(99, 9002) == -1, 2);
    check(bind(1, 9002) == -1, 2);
    check(bind(a + 7, 9002) == -1, 2); // an unused fd number

    // 3
    let mut buf = [0u8; UDP_MAX_PAYLOAD];
    check(read(a, &mut buf[..4]) == -1, 3);
    check(write(a, b"x") == -1, 3);

    // 4
    let dst = to(OUR_IP, 9001);
    let ok = unsafe {
        raw_syscall4(
            SYS_SENDTO,
            b,
            buf.as_ptr() as u64,
            4,
            &dst as *const _ as u64,
        )
    };
    check(ok == 4, 4); // baseline: this form works
    check(
        unsafe { raw_syscall4(SYS_SENDTO, b, KERNEL_PTR, 4, &dst as *const _ as u64) } as i64 == -1,
        4,
    );
    check(
        unsafe { raw_syscall4(SYS_SENDTO, b, UNMAPPED_PTR, 4, &dst as *const _ as u64) } as i64
            == -1,
        4,
    );
    check(
        unsafe { raw_syscall4(SYS_SENDTO, b, buf.as_ptr() as u64, 4, KERNEL_PTR) } as i64 == -1,
        4,
    );
    check(
        unsafe { raw_syscall4(SYS_SENDTO, b, buf.as_ptr() as u64, 4, 0) } as i64 == -1,
        4,
    );
    check(
        unsafe {
            raw_syscall4(
                SYS_SENDTO,
                b,
                buf.as_ptr() as u64,
                1473,
                &dst as *const _ as u64,
            )
        } as i64
            == -1,
        4,
    );
    check(sendto(b, b"x", &to(OUR_IP, 0)) == -1, 4);
    check(sendto(99, b"x", &dst) == -1, 4);
    let mut nb = SockAddr {
        ip: 0,
        port: 0,
        flags: NONBLOCK,
    };
    let nbp = &mut nb as *mut SockAddr as u64;
    check(
        unsafe { raw_syscall4(SYS_RECVFROM, a, KERNEL_PTR, 16, nbp) } as i64 == -1,
        4,
    );
    check(
        unsafe { raw_syscall4(SYS_RECVFROM, a, UNMAPPED_PTR, 16, nbp) } as i64 == -1,
        4,
    );
    check(
        unsafe { raw_syscall4(SYS_RECVFROM, a, buf.as_mut_ptr() as u64, 16, KERNEL_PTR) } as i64
            == -1,
        4,
    );
    // The 4 bytes sent above were not consumed by the failed receives.
    let Some((n, _)) = try_recv(a, &mut buf) else {
        fail(4)
    };
    check(n == 4, 4);
    check(try_recv(a, &mut buf).is_none(), 4);

    // 5
    check(sendto(b, b"ping", &dst) == 4, 5);
    let mut from = SockAddr::default();
    check(
        recvfrom(a, &mut buf, &mut from) == 4 && &buf[..4] == b"ping",
        5,
    );
    check(from.ip == OUR_IP && from.port >= 49152, 5);
    let b_port = from.port;
    check(sendto(a, b"pong", &to(from.ip, from.port)) == 4, 5);
    let mut from2 = SockAddr::default();
    check(
        recvfrom(b, &mut buf, &mut from2) == 4 && &buf[..4] == b"pong",
        5,
    );
    check(from2.ip == OUR_IP && from2.port == 9001, 5);
    check(sendto(b, b"lo", &to(LOOPBACK, 9001)) == 2, 5);
    check(
        recvfrom(a, &mut buf, &mut from) == 2 && &buf[..2] == b"lo" && from.ip == LOOPBACK,
        5,
    );

    // 6
    check(try_recv(a, &mut buf).is_none(), 6);
    check(sendto(b, b"0123456789", &dst) == 10, 6);
    let Some((n, _)) = try_recv(a, &mut buf[..4]) else {
        fail(6)
    };
    check(n == 4 && &buf[..4] == b"0123", 6);
    check(try_recv(a, &mut buf).is_none(), 6); // the rest was discarded
    check(sendto(b, b"", &dst) == 0, 6);
    let Some((n, _)) = try_recv(a, &mut buf) else {
        fail(6)
    };
    check(n == 0, 6);
    for (i, byte) in buf.iter_mut().enumerate() {
        *byte = (i % 251) as u8;
    }
    check(sendto(b, &buf, &dst) == UDP_MAX_PAYLOAD as i64, 6);
    let mut big = [0u8; UDP_MAX_PAYLOAD];
    let Some((n, _)) = try_recv(a, &mut big) else {
        fail(6)
    };
    check(n == UDP_MAX_PAYLOAD && big[..] == buf[..], 6);

    // 7
    for i in 0..12u8 {
        check(sendto(b, &[i], &dst) == 1, 7);
    }
    for i in 0..8u8 {
        let Some((n, _)) = try_recv(a, &mut buf) else {
            fail(7)
        };
        check(n == 1 && buf[0] == i, 7);
    }
    check(try_recv(a, &mut buf).is_none(), 7);
    check(sendto(b, b"nobody", &to(OUR_IP, 9999)) == 6, 7);

    // 8: a child uses the inherited socket `b`; the sender port is b's.
    let pid = fork();
    check(pid >= 0, 8);
    if pid == 0 {
        exit(if sendto(b, b"kid", &dst) == 3 { 0 } else { 1 });
    }
    check(status_of(pid) == 0, 8);
    let Some((n, f)) = try_recv(a, &mut buf) else {
        fail(8)
    };
    check(n == 3 && &buf[..3] == b"kid" && f.port == b_port, 8);
    check(close(a) == 0, 8);
    let a2 = sock();
    check(bind(a2, 9001) == 0, 8); // `a` was the last reference to 9001

    // 9: blocked receiver + handler + restart.
    let s = sock();
    check(bind(s, 9004) == 0, 9);
    // A pipe tells the parent the handler is installed before it signals.
    let Some((ready_r, ready_w)) = pipe() else {
        fail(9)
    };
    let pid = fork();
    check(pid >= 0, 9);
    if pid == 0 {
        if sigaction(SIGUSR1, on_usr1) != 0 {
            exit(2);
        }
        if write(ready_w, b"r") != 1 {
            exit(3);
        }
        let mut data = [0u8; 16];
        let mut who = SockAddr::default();
        let n = recvfrom(s, &mut data, &mut who);
        exit(
            if n == 5 && &data[..5] == b"hello" && USR1_RUNS.load(Ordering::SeqCst) == 1 {
                0
            } else {
                1
            },
        );
    }
    // Our copy of the write end must go, or a dead child would never give EOF.
    check(close(ready_w) == 0, 9);
    let mut ready = [0u8; 1];
    check(read(ready_r, &mut ready) == 1, 9);
    // Give the child time to reach `recvfrom` and block, so the signal
    // interrupts a blocked call (coverage only: the result is the same if it
    // has not blocked yet).
    sleep_ms(100);
    check(kill(pid as u64, SIGUSR1) == 0, 9);
    sleep_ms(100);
    check(sendto(b, b"hello", &to(OUR_IP, 9004)) == 5, 9);
    check(status_of(pid) == 0, 9);
    check(close(ready_r) == 0, 9);

    // 10: a blocked receiver with no handler dies of SIGINT.
    let pid = fork();
    check(pid >= 0, 10);
    if pid == 0 {
        let mut data = [0u8; 16];
        let mut who = SockAddr::default();
        let _ = recvfrom(s, &mut data, &mut who);
        exit(1);
    }
    sleep_ms(200);
    check(kill(pid as u64, SIGINT) == 0, 10);
    check(status_of(pid) == 130, 10);

    // 11: the table holds 16 sockets (a2, b, s, the leaked one + 12 more).
    let mut fds = [0u64; 16];
    let mut n = 0;
    loop {
        let f = socket();
        if f < 0 {
            break;
        }
        check(n < fds.len(), 11);
        fds[n] = f as u64;
        n += 1;
    }
    check(n == 12, 11);
    for &f in &fds[..n] {
        check(close(f) == 0, 11);
    }
    check(socket() >= 3, 11);

    // 12: broadcast send (no ARP; local loopback delivery to a bound port).
    let r = sock();
    check(bind(r, 9010) == 0, 12);
    check(sendto(b, b"bcast", &to(LIMITED_BCAST, 9010)) == 5, 12);
    let mut from3 = SockAddr::default();
    check(
        recvfrom(r, &mut buf, &mut from3) == 5
            && &buf[..5] == b"bcast"
            && from3.ip == OUR_IP
            && from3.port == b_port,
        12,
    );
    check(sendto(b, b"subb", &to(SUBNET_BCAST, 9010)) == 4, 12);
    check(
        recvfrom(r, &mut buf, &mut from3) == 4 && &buf[..4] == b"subb",
        12,
    );
    check(sendto(b, b"x", &to(NETWORK_ADDR, 9010)) == -1, 12);
    check(sendto(b, b"x", &to(ip4(0, 0, 0, 0), 9010)) == -1, 12);
    check(sendto(b, b"x", &to(LIMITED_BCAST, 0)) == -1, 12);

    Line::new().str("net: ok\n").flush();
    exit(0)
}
