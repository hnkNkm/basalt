//! `ntp [-p PORT] [--] SERVER[:PORT]`: minimal SNTP (NTP v3 client).
//!
//! Sends a 48-byte NTP v3 client request (LI=0, VN=3, mode=3) over a UDP
//! socket to SERVER:PORT (default port 123), retrying twice with a 2 s
//! `wait_any` timeout per attempt. A reply must be at least 48 bytes, version
//! 3/4, mode 4 (server), stratum 1..15, with a transmit timestamp (offset 40)
//! at or after 2000-01-01; it is converted with Unix = NTP - 2208988800 and
//! written to the CMOS RTC (UTC) via `settime` (`SYS_SETTIME`). Prints
//! `ntp: <unix>` and exits 0. Errors print `ntp: <reason>` on stderr and exit
//! 1; usage errors exit 2.
//!
//! SERVER may be an IPv4 literal or a hostname. Hostnames use a compact DNS A
//! resolver with the same precedence as `curl`: the `dns <ipv4> [port]` line
//! of `/tmp/net.cfg`, then `/NET.CFG`, then QEMU slirp's default
//! `10.0.2.3:53`. Unknown config lines (`ip`/`gw`/`mask`) are ignored. No
//! authentication, drift correction, IPv6, or 2036 era rollover handling;
//! timestamps are interpreted as UTC.
#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, dns, exit, parse_num, recvfrom, sendto, settime, socket, wait_any, write_all, Line,
    SockAddr, WaitSpec, MSG_DONTWAIT, STDERR_FILENO, STDOUT_FILENO, WAIT_ANY_SOCKET,
};

const NTP_PORT: u16 = 123;
const DNS_ID: u16 = 0x4E54; // "NT"
const NTP_EPOCH_OFFSET: u64 = 2_208_988_800;
/// 2000-01-01 00:00:00 UTC; earlier transmit timestamps are rejected.
const MIN_UNIX: u64 = 946_684_800;

const USAGE: &str = "usage: ntp [-p PORT] [--] SERVER[:PORT]\n\
  -p PORT      UDP port (default 123; SERVER:PORT overrides it)\n\
  -h, --help   show this help\n\
SNTP v3 client: sets the RTC (UTC) from an NTP v3/v4 server reply\n\
SERVER may be an IPv4 literal or a hostname (DNS: /tmp/net.cfg, /NET.CFG, 10.0.2.3)\n";

fn fail(reason: &str) -> ! {
    let _ = write_all(STDERR_FILENO, b"ntp: ");
    let _ = write_all(STDERR_FILENO, reason.as_bytes());
    let _ = write_all(STDERR_FILENO, b"\n");
    exit(1)
}

fn usage_error() -> ! {
    let _ = write_all(STDERR_FILENO, b"ntp: ");
    let _ = write_all(STDERR_FILENO, USAGE.as_bytes());
    exit(2)
}

fn get32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn resolve_host(name: &[u8]) -> Result<u32, &'static str> {
    dns::resolve(name, None, DNS_ID).map_err(|e| match e {
        dns::Error::Socket => "socket failed",
        dns::Error::Failed => "dns failed",
    })
}

fn query(server: u32, port: u16) -> Result<u64, &'static str> {
    let fd = socket();
    if fd < 0 {
        return Err("socket failed");
    }
    let mut req = [0u8; 48];
    req[0] = 0x1b; // LI=0, VN=3, mode=3 (client)
    let to = SockAddr {
        ip: server,
        port,
        flags: 0,
    };
    let spec = [WaitSpec {
        kind: WAIT_ANY_SOCKET,
        id: fd as u64,
    }];
    let mut rb = [0u8; 512];
    let mut from = SockAddr {
        ip: 0,
        port: 0,
        flags: MSG_DONTWAIT,
    };
    let mut result: Result<u64, &'static str> = Err("timeout");
    for _ in 0..2 {
        if sendto(fd as u64, &req, &to) != 48 {
            result = Err("send failed");
            break;
        }
        if wait_any(&spec, 2000) != 0 {
            continue;
        }
        from.flags = MSG_DONTWAIT;
        let n = recvfrom(fd as u64, &mut rb, &mut from);
        if n < 0 {
            result = Err("recv failed");
            break;
        }
        if n < 48 {
            result = Err("bad reply");
            break;
        }
        let reply = &rb[..n as usize];
        let b0 = reply[0];
        let vn = (b0 >> 3) & 0x07;
        let mode = b0 & 0x07;
        if mode != 4 || !(vn == 3 || vn == 4) {
            result = Err("bad reply");
            break;
        }
        let stratum = reply[1];
        if stratum == 0 || stratum > 15 {
            result = Err("bad reply");
            break;
        }
        let ntp_secs = get32(reply, 40) as u64;
        if ntp_secs < NTP_EPOCH_OFFSET {
            result = Err("bad reply");
            break;
        }
        let unix = ntp_secs - NTP_EPOCH_OFFSET;
        if unix < MIN_UNIX {
            result = Err("bad reply");
            break;
        }
        result = Ok(unix);
        break;
    }
    let _ = close(fd as u64);
    result
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut i = 1usize;
    let mut port_opt: Option<u16> = None;
    let mut server_arg: Option<&[u8]> = None;
    let mut opts = true;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        if opts && a == b"--" {
            opts = false;
            i += 1;
            continue;
        }
        if opts && a.len() > 1 && a[0] == b'-' {
            if a == b"-h" || a == b"--help" {
                let _ = write_all(STDOUT_FILENO, USAGE.as_bytes());
                exit(0);
            } else if a == b"-p" {
                i += 1;
                if i >= argc {
                    usage_error();
                }
                let Some(v) = parse_num(unsafe { arg(argv, i) }.to_bytes(), 65535) else {
                    usage_error();
                };
                if v == 0 {
                    usage_error();
                }
                port_opt = Some(v as u16);
            } else {
                usage_error();
            }
        } else {
            if server_arg.is_some() {
                usage_error();
            }
            server_arg = Some(a);
        }
        i += 1;
    }
    let Some(server) = server_arg else {
        usage_error();
    };
    let (host, port) = if let Some(colon) = server.iter().position(|&c| c == b':') {
        if server[colon + 1..].contains(&b':') {
            usage_error();
        }
        let Some(v) = parse_num(&server[colon + 1..], 65535) else {
            usage_error();
        };
        if v == 0 {
            usage_error();
        }
        (&server[..colon], v as u16)
    } else {
        (server, port_opt.unwrap_or(NTP_PORT))
    };
    if host.is_empty() {
        usage_error();
    }
    let ip = match resolve_host(host) {
        Ok(ip) => ip,
        Err(reason) => fail(reason),
    };
    let unix = match query(ip, port) {
        Ok(unix) => unix,
        Err(reason) => fail(reason),
    };
    if settime(unix) != 0 {
        fail("settime failed");
    }
    Line::new().str("ntp: ").num(unix).str("\n").flush();
    exit(0)
}
