//! P13 TCP STREAM regression. Modes (each runs under a bounded watchdog and
//! cleans up its fds/child before exiting):
//!
//! - `tcpt checks <closed_port>`: 16 stream sockets succeed and the 17th
//!   fails; a connect to 10.0.2.2:<closed_port> fails with -1.
//! - `tcpt outbound <ip> <port>`: connect to a host echo server, send
//!   `basalt-tcp\n`, receive the echo, observe EOF, close.
//! - `tcpt http <ip> <port>`: small HTTP/1.0 GET against a host responder.
//! - `tcpt listen <port>`: listen, accept a host connection, echo one line,
//!   observe EOF, close.
//! - `tcpt loopback <port>`: no host/NIC needed: listener + client on
//!   127.0.0.1:<port> and on our own IP 10.0.2.15:<port+1> exchange a line,
//!   reach EOF on close, and a connect to closed 127.0.0.1:<port+2> is refused.
//! - `tcpt closeburst <ip> <port> <count>`: COUNT connect -> write -> close
//!   cycles against a host peer that sends FIN before ACKing the data; after
//!   the legitimate TIME_WAIT expires, all 16 stream slots must be free
//!   again (a TCB stuck in CLOSING without sending FIN would fail).
//!
//! Markers: `tcp: limit`, `tcp: refused`, `tcp: connect`, `tcp: listen`,
//! `tcp: accept`, `tcp: echo`, `tcp: eof`, `tcp: http`, `tcp: close`,
//! `tcp: loopback`, `tcp: closeburst`.
//! Failure is `tcp: FAIL <n>` (exit 1).

#![no_std]
#![no_main]

use core::ffi::c_char;
use core::sync::atomic::{AtomicI64, Ordering};
use ulib::{
    accept, arg, bind, close, connect, exit, fork, getpid, ip4, kill, listen, parse_ip4, parse_num,
    read, socket_stream, wait, wait_any, write, write_all, Line, SockAddr, WaitSpec, SIGKILL,
    WAIT_ANY_SOCKET,
};

const WATCHDOG_MS: u64 = 12000;
static WATCHDOG: AtomicI64 = AtomicI64::new(0);

fn stop_watchdog() {
    let wd = WATCHDOG.swap(0, Ordering::SeqCst);
    if wd > 0 {
        let _ = kill(wd as u64, SIGKILL);
        let mut st = 0u64;
        let _ = wait(wd as u64, Some(&mut st));
    }
}

fn fail(n: u32) -> ! {
    stop_watchdog();
    Line::new()
        .str("tcp: FAIL ")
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

fn parse_port(argc: usize, argv: *const *const c_char, idx: usize, fail_n: u32) -> u16 {
    if argc <= idx {
        fail(fail_n);
    }
    match parse_num(unsafe { arg(argv, idx) }.to_bytes(), 65535) {
        Some(p) if p > 0 => p as u16,
        _ => fail(fail_n),
    }
}

fn parse_ip(argc: usize, argv: *const *const c_char, idx: usize, fail_n: u32) -> u32 {
    if argc <= idx {
        fail(fail_n);
    }
    match parse_ip4(unsafe { arg(argv, idx) }.to_bytes()) {
        Some(ip) => ip,
        None => fail(fail_n),
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    let mut i = 0;
    while i + needle.len() <= haystack.len() {
        let mut j = 0;
        while j < needle.len() && haystack[i + j] == needle[j] {
            j += 1;
        }
        if j == needle.len() {
            return true;
        }
        i += 1;
    }
    false
}

fn close_ok(fd: u64, n: u32) {
    check(close(fd) == 0, n);
}

fn mode_checks(port: u16) -> ! {
    let mut fds = [0i64; 16];
    for (i, slot) in fds.iter_mut().enumerate() {
        let fd = socket_stream();
        check(fd >= 3, 10 + i as u32);
        *slot = fd;
    }
    let extra = socket_stream();
    if extra >= 3 {
        let _ = close(extra as u64);
        fail(30);
    }
    check(extra == -1, 30);
    for (i, &fd) in fds.iter().enumerate() {
        close_ok(fd as u64, 31 + i as u32);
    }
    Line::new().str("tcp: limit\n").flush();

    let fd = socket_stream();
    check(fd >= 3, 50);
    let to = SockAddr {
        ip: ip4(10, 0, 2, 2),
        port,
        flags: 0,
    };
    let r = connect(fd as u64, &to);
    let _ = close(fd as u64);
    check(r == -1, 51);
    Line::new().str("tcp: refused\n").flush();
    stop_watchdog();
    exit(0)
}

fn mode_outbound(ip: u32, port: u16) -> ! {
    let fd = socket_stream();
    check(fd >= 3, 1);
    let to = SockAddr { ip, port, flags: 0 };
    check(connect(fd as u64, &to) == 0, 2);
    Line::new().str("tcp: connect\n").flush();

    let msg = b"basalt-tcp\n";
    check(write_all(fd as u64, msg), 3);
    check(
        wait_any(
            &[WaitSpec {
                kind: WAIT_ANY_SOCKET,
                id: fd as u64,
            }],
            5000,
        ) == 0,
        9,
    );
    let mut buf = [0u8; 128];
    let mut got = 0usize;
    while got < msg.len() {
        let n = read(fd as u64, &mut buf[got..]);
        if n <= 0 {
            fail(4);
        }
        got += n as usize;
    }
    if &buf[..msg.len()] != msg {
        fail(5);
    }
    Line::new().str("tcp: echo\n").flush();
    let mut eof = false;
    let mut spins = 0u32;
    while spins < 1000 {
        let n = read(fd as u64, &mut buf[..1]);
        if n < 0 {
            fail(6);
        }
        if n == 0 {
            eof = true;
            break;
        }
        spins += 1;
    }
    check(eof, 7);
    Line::new().str("tcp: eof\n").flush();
    close_ok(fd as u64, 8);
    Line::new().str("tcp: close\n").flush();
    stop_watchdog();
    exit(0)
}

fn mode_http(ip: u32, port: u16) -> ! {
    let fd = socket_stream();
    check(fd >= 3, 1);
    let to = SockAddr { ip, port, flags: 0 };
    check(connect(fd as u64, &to) == 0, 2);
    Line::new().str("tcp: connect\n").flush();
    let req = b"GET / HTTP/1.0\r\nHost: basalt\r\n\r\n";
    check(write_all(fd as u64, req), 3);
    let mut resp = [0u8; 512];
    let mut got = 0usize;
    loop {
        if got == resp.len() {
            break;
        }
        let n = read(fd as u64, &mut resp[got..]);
        if n < 0 {
            fail(4);
        }
        if n == 0 {
            break;
        }
        got += n as usize;
    }
    let head = contains(&resp[..got], b"HTTP/1.0 200 OK");
    let body = contains(&resp[..got], b"hello-tcp");
    if !head || !body {
        fail(5);
    }
    Line::new().str("tcp: http\n").flush();
    close_ok(fd as u64, 6);
    Line::new().str("tcp: close\n").flush();
    stop_watchdog();
    exit(0)
}

fn mode_listen(port: u16) -> ! {
    let lfd = socket_stream();
    check(lfd >= 3, 1);
    check(bind(lfd as u64, port) == 0, 2);
    check(listen(lfd as u64, 1) == 0, 3);
    Line::new().str("tcp: listen\n").flush();
    check(
        wait_any(
            &[WaitSpec {
                kind: WAIT_ANY_SOCKET,
                id: lfd as u64,
            }],
            10000,
        ) == 0,
        12,
    );
    let mut peer = SockAddr {
        ip: 0,
        port: 0,
        flags: 0,
    };
    let cfd = accept(lfd as u64, Some(&mut peer));
    check(cfd >= 3, 4);
    check(peer.ip != 0 && peer.port != 0 && peer.flags == 0, 5);
    Line::new().str("tcp: accept\n").flush();

    let mut buf = [0u8; 128];
    let mut n = 0usize;
    loop {
        if n == buf.len() {
            fail(6);
        }
        let r = read(cfd as u64, &mut buf[n..]);
        if r <= 0 {
            fail(6);
        }
        n += r as usize;
        if buf[..n].contains(&b'\n') {
            break;
        }
    }
    check(write_all(cfd as u64, &buf[..n]), 7);
    Line::new().str("tcp: echo\n").flush();

    let mut eof = false;
    let mut spins = 0u32;
    while spins < 1000 {
        let r = read(cfd as u64, &mut buf[..1]);
        if r < 0 {
            fail(8);
        }
        if r == 0 {
            eof = true;
            break;
        }
        spins += 1;
    }
    check(eof, 9);
    Line::new().str("tcp: eof\n").flush();
    close_ok(cfd as u64, 10);
    close_ok(lfd as u64, 11);
    Line::new().str("tcp: close\n").flush();
    stop_watchdog();
    exit(0)
}

fn loopback_pair(lport: u16, dest_ip: u32, expect_peer_ip: u32, base: u32) {
    let lfd = socket_stream();
    check(lfd >= 3, base);
    check(bind(lfd as u64, lport) == 0, base + 1);
    check(listen(lfd as u64, 1) == 0, base + 2);
    let cfd = socket_stream();
    check(cfd >= 3, base + 3);
    let to = SockAddr {
        ip: dest_ip,
        port: lport,
        flags: 0,
    };
    check(connect(cfd as u64, &to) == 0, base + 4);
    let mut peer = SockAddr {
        ip: 0,
        port: 0,
        flags: 0,
    };
    let afd = accept(lfd as u64, Some(&mut peer));
    check(afd >= 3, base + 5);
    check(
        peer.ip == expect_peer_ip && peer.port != 0 && peer.flags == 0,
        base + 6,
    );
    let msg = b"loopback\n";
    check(write_all(cfd as u64, msg), base + 7);
    let mut buf = [0u8; 64];
    let mut n = 0usize;
    loop {
        if n == buf.len() {
            fail(base + 8);
        }
        let r = read(afd as u64, &mut buf[n..]);
        if r <= 0 {
            fail(base + 8);
        }
        n += r as usize;
        if buf[..n].contains(&b'\n') {
            break;
        }
    }
    check(&buf[..n] == msg, base + 9);
    check(write_all(afd as u64, &buf[..n]), base + 10);
    let mut got = 0usize;
    while got < n {
        let r = read(cfd as u64, &mut buf[got..]);
        if r <= 0 {
            fail(base + 11);
        }
        got += r as usize;
    }
    check(&buf[..got] == msg, base + 12);
    Line::new().str("tcp: echo\n").flush();
    close_ok(cfd as u64, base + 13);
    let mut spins = 0u32;
    let mut eof = false;
    while spins < 1000 {
        let r = read(afd as u64, &mut buf[..1]);
        if r < 0 {
            fail(base + 14);
        }
        if r == 0 {
            eof = true;
            break;
        }
        spins += 1;
    }
    check(eof, base + 15);
    Line::new().str("tcp: eof\n").flush();
    close_ok(afd as u64, base + 16);
    close_ok(lfd as u64, base + 17);
    Line::new().str("tcp: close\n").flush();
}

fn mode_loopback(port: u16) -> ! {
    check(port < 65533, 100);
    loopback_pair(port, ip4(127, 0, 0, 1), ip4(127, 0, 0, 1), 101);
    loopback_pair(port + 1, ip4(10, 0, 2, 15), ip4(10, 0, 2, 15), 121);
    let fd = socket_stream();
    check(fd >= 3, 141);
    let to = SockAddr {
        ip: ip4(127, 0, 0, 1),
        port: port + 2,
        flags: 0,
    };
    check(connect(fd as u64, &to) == -1, 142);
    close_ok(fd as u64, 143);
    Line::new().str("tcp: refused\n").flush();
    // Let both loopback clients' TIME_WAIT TCBs expire (750 ms) so a later
    // `tcpt checks` can allocate all 16 stream slots on the same boot.
    ulib::sleep_ms(900);
    Line::new().str("tcp: loopback\n").flush();
    stop_watchdog();
    exit(0)
}

fn mode_closeburst(ip: u32, port: u16, count: u16) -> ! {
    let to = SockAddr { ip, port, flags: 0 };
    let mut i = 0u16;
    while i < count {
        let fd = socket_stream();
        check(fd >= 3, 10);
        check(connect(fd as u64, &to) == 0, 11);
        check(write(fd as u64, b"x") == 1, 12);
        close_ok(fd as u64, 13);
        i += 1;
    }
    // Let the legitimate post-close TCBs (TIME_WAIT 750 ms) expire; only a
    // leaked slot can keep one of the 16 stream slots busy afterwards.
    ulib::sleep_ms(900);
    let mut fds = [0i64; 16];
    for (j, slot) in fds.iter_mut().enumerate() {
        let fd = socket_stream();
        check(fd >= 3, 20 + j as u32);
        *slot = fd;
    }
    for (j, &fd) in fds.iter().enumerate() {
        close_ok(fd as u64, 40 + j as u32);
    }
    Line::new().str("tcp: closeburst\n").flush();
    stop_watchdog();
    exit(0)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        fail(1);
    }
    let mode = unsafe { arg(argv, 1) }.to_bytes();
    let parent = getpid();
    let wd = fork();
    if wd < 0 {
        fail(2);
    }
    if wd == 0 {
        ulib::sleep_ms(WATCHDOG_MS);
        let _ = kill(parent as u64, SIGKILL);
        exit(0)
    }
    WATCHDOG.store(wd, Ordering::SeqCst);

    if mode == b"checks" {
        let port = parse_port(argc, argv, 2, 3);
        mode_checks(port);
    } else if mode == b"outbound" {
        let ip = parse_ip(argc, argv, 2, 3);
        let port = parse_port(argc, argv, 3, 3);
        mode_outbound(ip, port);
    } else if mode == b"http" {
        let ip = parse_ip(argc, argv, 2, 3);
        let port = parse_port(argc, argv, 3, 3);
        mode_http(ip, port);
    } else if mode == b"listen" {
        let port = parse_port(argc, argv, 2, 3);
        mode_listen(port);
    } else if mode == b"loopback" {
        let port = parse_port(argc, argv, 2, 3);
        mode_loopback(port);
    } else if mode == b"closeburst" {
        let ip = parse_ip(argc, argv, 2, 3);
        let port = parse_port(argc, argv, 3, 3);
        let count = parse_port(argc, argv, 4, 3);
        mode_closeburst(ip, port, count);
    }
    fail(4)
}
