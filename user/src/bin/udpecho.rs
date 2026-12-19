//! UDP echo server: `udpecho [port [count]]` (default port 7). Binds, then
//! echoes every datagram back to its sender; prints `udpecho: listening on
//! <port>` once and `udpecho: <n> bytes from <ip>:<port>` per datagram. With
//! `count` it exits 0 after that many datagrams (so a test can run it as a
//! background job that finishes) and prints `udp: echo` first; without a
//! count, it serves until killed.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, bind, exit, parse_num, puts, recvfrom, sendto, socket, Line, SockAddr, UDP_MAX_PAYLOAD,
};

fn fail(msg: &str) -> ! {
    puts("udpecho: ");
    puts(msg);
    puts("\n");
    exit(1)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut port = 7u64;
    let mut count = 0u64; // 0 = forever
    if argc >= 2 {
        port = match parse_num(unsafe { arg(argv, 1) }.to_bytes(), 65535) {
            Some(p) if p > 0 => p,
            _ => fail("bad port"),
        };
    }
    if argc >= 3 {
        count = match parse_num(unsafe { arg(argv, 2) }.to_bytes(), 1 << 32) {
            Some(c) => c,
            None => fail("bad count"),
        };
    }
    let fd = socket();
    if fd < 0 {
        fail("socket failed");
    }
    let fd = fd as u64;
    if bind(fd, port as u16) != 0 {
        fail("bind failed");
    }
    Line::new()
        .str("udpecho: listening on ")
        .num(port)
        .str("\n")
        .flush();
    let mut buf = [0u8; UDP_MAX_PAYLOAD];
    let mut served = 0u64;
    loop {
        let mut from = SockAddr::default();
        let n = recvfrom(fd, &mut buf, &mut from);
        if n < 0 {
            fail("recvfrom failed");
        }
        Line::new()
            .str("udpecho: ")
            .num(n as u64)
            .str(" bytes from ")
            .ip(from.ip)
            .str(":")
            .num(from.port as u64)
            .str("\n")
            .flush();
        if sendto(fd, &buf[..n as usize], &from) < 0 {
            fail("sendto failed");
        }
        served += 1;
        if count != 0 && served >= count {
            Line::new().str("udp: echo\n").flush();
            exit(0);
        }
    }
}
