//! `ping [-c COUNT] [-W TIMEOUT_MS] HOST`: minimal ICMP echo client.
//!
//! HOST is an IPv4 literal or a hostname resolved by a compact stack DNS A
//! resolver with the same precedence as `curl`/`ntp`: `/tmp/net.cfg`'s
//! `dns <ipv4> [port]` line, then `/NET.CFG`, then QEMU slirp's default
//! `10.0.2.3:53`. Each echo request uses `SYS_PING` 62 (loopback to our own IP
//! or 127.x is answered internally; remote requests use ARP/IPv4). Per reply
//! prints `ping: <ip> rtt <ms> ms`; a timeout prints `ping: timeout` on stderr.
//! The final line is `ping: sent N received M`; exit status is 0 if received
//! is greater than 0, otherwise 1. Errors print `ping: <reason>` on stderr;
//! usage errors exit 2. COUNT ranges 1..=100 (default 4); TIMEOUT_MS ranges
//! 1..=10000 (default 1000; 10 ms tick granularity). No heap allocation;
//! stack buffers only.
#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, dns, exit, parse_num, ping, write_all, Line, STDERR_FILENO, STDOUT_FILENO};

const DNS_ID: u16 = 0x5049; // "PI"

const USAGE: &str = "usage: ping [-c COUNT] [-W TIMEOUT_MS] HOST\n\
  -c COUNT        number of echo requests (default 4, 1..=100)\n\
  -W TIMEOUT_MS   per-request timeout (default 1000, 1..=10000)\n\
  -h, --help      show this help\n\
HOST is an IPv4 literal or a hostname (DNS: /tmp/net.cfg, /NET.CFG, 10.0.2.3)\n";

fn fail(reason: &str) -> ! {
    let _ = write_all(STDERR_FILENO, b"ping: ");
    let _ = write_all(STDERR_FILENO, reason.as_bytes());
    let _ = write_all(STDERR_FILENO, b"\n");
    exit(1)
}

fn usage_error() -> ! {
    let _ = write_all(STDERR_FILENO, b"ping: ");
    let _ = write_all(STDERR_FILENO, USAGE.as_bytes());
    exit(2)
}

fn resolve_host(name: &[u8]) -> Result<u32, &'static str> {
    dns::resolve(name, None, DNS_ID).map_err(|e| match e {
        dns::Error::Socket => "socket failed",
        dns::Error::Failed => "dns failed",
    })
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut count = 4u64;
    let mut timeout_ms = 1000u64;
    let mut host: Option<&[u8]> = None;
    let mut opts = true;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if opts && a == b"--" {
            opts = false;
            i += 1;
            continue;
        }
        if opts && a.len() > 1 && a[0] == b'-' {
            match a {
                b"-h" | b"--help" => {
                    let _ = write_all(STDOUT_FILENO, USAGE.as_bytes());
                    exit(0);
                }
                b"-c" => {
                    i += 1;
                    if i >= argc {
                        usage_error();
                    }
                    match parse_num(unsafe { arg(argv, i) }.to_bytes(), 100) {
                        Some(v) if (1..=100).contains(&v) => count = v,
                        _ => usage_error(),
                    }
                }
                b"-W" => {
                    i += 1;
                    if i >= argc {
                        usage_error();
                    }
                    match parse_num(unsafe { arg(argv, i) }.to_bytes(), 10_000) {
                        Some(v) if (1..=10_000).contains(&v) => timeout_ms = v,
                        _ => usage_error(),
                    }
                }
                _ => usage_error(),
            }
        } else {
            if host.is_some() {
                usage_error();
            }
            host = Some(a);
        }
        i += 1;
    }
    let Some(host) = host else {
        usage_error();
    };
    let ip = match resolve_host(host) {
        Ok(ip) => ip,
        Err(e) => fail(e),
    };
    let mut received = 0u64;
    let mut k = 0u64;
    while k < count {
        let mut rtt = 0u64;
        if ping(ip, timeout_ms, Some(&mut rtt)) == 0 {
            received += 1;
            Line::new()
                .str("ping: ")
                .ip(ip)
                .str(" rtt ")
                .num(rtt)
                .str(" ms\n")
                .flush();
        } else {
            let _ = write_all(STDERR_FILENO, b"ping: timeout\n");
        }
        k += 1;
    }
    Line::new()
        .str("ping: sent ")
        .num(count)
        .str(" received ")
        .num(received)
        .str("\n")
        .flush();
    exit(if received > 0 { 0 } else { 1 })
}
