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

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, parse_ip4, parse_num, ping, read, recvfrom, sendto, socket,
    wait_any, write_all, Line, SockAddr, WaitSpec, MSG_DONTWAIT, O_RDONLY, STDERR_FILENO,
    STDOUT_FILENO, WAIT_ANY_SOCKET,
};

const DNS_PORT: u16 = 53;
/// QEMU slirp's built-in resolver (matches the kernel default 10.0.2.15/24).
const DEFAULT_DNS: u32 = 0x0A00_0203; // 10.0.2.3
const DNS_ID: u16 = 0x5049; // "PI"
const MAX_DNS_NAME: usize = 253;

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

fn put16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_be_bytes());
}

fn get16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([buf[off], buf[off + 1]])
}

fn get32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn skip_ws(s: &[u8], mut i: usize) -> usize {
    while i < s.len() && (s[i] == b' ' || s[i] == b'\t') {
        i += 1;
    }
    i
}

fn take_token<'a>(s: &'a [u8], i: &mut usize) -> &'a [u8] {
    *i = skip_ws(s, *i);
    let start = *i;
    while *i < s.len() && s[*i] != b' ' && s[*i] != b'\t' {
        *i += 1;
    }
    &s[start..*i]
}

/// Parse one `dns <ipv4> [port]` line; other keys and blank lines are ignored.
fn parse_cfg_line(line: &[u8]) -> Option<(u32, u16)> {
    let mut i = 0;
    let key = take_token(line, &mut i);
    if key != b"dns" {
        return None;
    }
    let ip_tok = take_token(line, &mut i);
    if ip_tok.is_empty() {
        return None;
    }
    let ip = parse_ip4(ip_tok)?;
    let port_tok = take_token(line, &mut i);
    let port = if port_tok.is_empty() {
        DNS_PORT
    } else {
        let p = parse_num(port_tok, 65535)?;
        if p == 0 {
            return None;
        }
        p as u16
    };
    if skip_ws(line, i) != line.len() {
        return None;
    }
    Some((ip, port))
}

fn load_dns_from(path: &CStr) -> Option<(u32, u16)> {
    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut buf = [0u8; 512];
    let mut len = 0usize;
    loop {
        if len >= buf.len() {
            break;
        }
        let n = read(fd as u64, &mut buf[len..]);
        if n <= 0 {
            break;
        }
        len += n as usize;
    }
    let _ = close(fd as u64);
    let data = &buf[..len];
    let mut start = 0usize;
    while start < data.len() {
        let mut end = start;
        while end < data.len() && data[end] != b'\n' {
            end += 1;
        }
        let mut line = &data[start..end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if let Some(v) = parse_cfg_line(line) {
            return Some(v);
        }
        start = end + 1;
    }
    None
}

fn load_dns_config() -> Option<(u32, u16)> {
    load_dns_from(c"/tmp/net.cfg").or_else(|| load_dns_from(c"/NET.CFG"))
}

fn build_dns_query(name: &[u8], buf: &mut [u8]) -> Option<usize> {
    if name.is_empty() || name.len() > MAX_DNS_NAME || buf.len() < 12 {
        return None;
    }
    let mut name = name;
    if name.last() == Some(&b'.') {
        name = &name[..name.len() - 1];
    }
    if name.is_empty() {
        return None;
    }
    let mut off = 12usize;
    for label in name.split(|&c| c == b'.') {
        if label.is_empty() || label.len() > 63 || off + 1 + label.len() + 5 > buf.len() {
            return None;
        }
        buf[off] = label.len() as u8;
        off += 1;
        buf[off..off + label.len()].copy_from_slice(label);
        off += label.len();
    }
    if off + 5 > buf.len() {
        return None;
    }
    buf[off] = 0;
    off += 1;
    put16(buf, off, 1);
    put16(buf, off + 2, 1);
    off += 4;
    buf[..12].fill(0);
    put16(buf, 0, DNS_ID);
    put16(buf, 2, 0x0100);
    put16(buf, 4, 1);
    Some(off)
}

fn skip_name(msg: &[u8], p: &mut usize) -> bool {
    let mut i = *p;
    let mut steps = 0usize;
    while i < msg.len() && steps < 128 {
        let b = msg[i];
        if b == 0 {
            *p = i + 1;
            return true;
        }
        if b & 0xc0 == 0xc0 {
            if i + 1 >= msg.len() {
                return false;
            }
            *p = i + 2;
            return true;
        }
        if b & 0xc0 != 0 {
            return false;
        }
        let len = b as usize;
        if i + 1 + len > msg.len() {
            return false;
        }
        i += 1 + len;
        steps += 1;
    }
    false
}

fn parse_dns_response(r: &[u8]) -> Result<u32, ()> {
    if r.len() < 12 || get16(r, 0) != DNS_ID || r[2] & 0x80 == 0 || r[3] & 0x0f != 0 {
        return Err(());
    }
    let qd = get16(r, 4) as usize;
    let an = get16(r, 6) as usize;
    if qd == 0 || qd > 16 || an > 64 {
        return Err(());
    }
    let mut p = 12usize;
    for _ in 0..qd {
        if !skip_name(r, &mut p) || p + 4 > r.len() {
            return Err(());
        }
        p += 4;
    }
    for _ in 0..an {
        if !skip_name(r, &mut p) || p + 10 > r.len() {
            return Err(());
        }
        let typ = get16(r, p);
        let class = get16(r, p + 2);
        let rdlen = get16(r, p + 8) as usize;
        p += 10;
        if p + rdlen > r.len() {
            return Err(());
        }
        if typ == 1 && class == 1 && rdlen == 4 {
            return Ok(get32(r, p));
        }
        p += rdlen;
    }
    Err(())
}

fn dns_lookup(fd: u64, server: u32, port: u16, name: &[u8]) -> Result<u32, ()> {
    let mut q = [0u8; 512];
    let qlen = build_dns_query(name, &mut q).ok_or(())?;
    let to = SockAddr {
        ip: server,
        port,
        flags: 0,
    };
    let spec = [WaitSpec {
        kind: WAIT_ANY_SOCKET,
        id: fd,
    }];
    let mut rb = [0u8; 512];
    let mut from = SockAddr {
        ip: 0,
        port: 0,
        flags: MSG_DONTWAIT,
    };
    for _ in 0..3 {
        if sendto(fd, &q[..qlen], &to) != qlen as i64 {
            return Err(());
        }
        if wait_any(&spec, 1000) != 0 {
            continue;
        }
        from.flags = MSG_DONTWAIT;
        let n = recvfrom(fd, &mut rb, &mut from);
        if n < 12 {
            continue;
        }
        let resp = &rb[..n as usize];
        if get16(resp, 0) != DNS_ID {
            continue;
        }
        return parse_dns_response(resp);
    }
    Err(())
}

fn resolve_host(name: &[u8]) -> Result<u32, &'static str> {
    if let Some(ip) = parse_ip4(name) {
        return Ok(ip);
    }
    let (server, port) = load_dns_config().unwrap_or((DEFAULT_DNS, DNS_PORT));
    let fd = socket();
    if fd < 0 {
        return Err("socket failed");
    }
    let res = dns_lookup(fd as u64, server, port, name);
    let _ = close(fd as u64);
    res.map_err(|()| "dns failed")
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
