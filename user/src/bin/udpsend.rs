//! `udpsend <ip> <port> <message>`: send the message as one UDP datagram.
//! Prints `udpsend: <n> bytes to <ip>:<port>`; exits 1 with a message on a
//! bad argument or a failed send.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, parse_ip4, parse_num, puts, sendto, socket, Line, SockAddr};

fn fail(msg: &str) -> ! {
    puts("udpsend: ");
    puts(msg);
    puts("\n");
    exit(1)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 4 {
        fail("usage: udpsend <ip> <port> <message>");
    }
    let Some(ip) = parse_ip4(unsafe { arg(argv, 1) }.to_bytes()) else {
        fail("bad ip");
    };
    let port = match parse_num(unsafe { arg(argv, 2) }.to_bytes(), 65535) {
        Some(p) if p > 0 => p as u16,
        _ => fail("bad port"),
    };
    let msg = unsafe { arg(argv, 3) }.to_bytes();
    let fd = socket();
    if fd < 0 {
        fail("socket failed");
    }
    let to = SockAddr { ip, port, flags: 0 };
    let n = sendto(fd as u64, msg, &to);
    if n < 0 {
        fail("send failed");
    }
    Line::new()
        .str("udpsend: ")
        .num(n as u64)
        .str(" bytes to ")
        .ip(ip)
        .str(":")
        .num(port as u64)
        .str("\n")
        .flush();
    exit(0)
}
