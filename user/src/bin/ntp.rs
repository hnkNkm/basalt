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

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, open_cstr, parse_ip4, parse_num, read, recvfrom, sendto, settime, socket,
    wait_any, write_all, Line, SockAddr, WaitSpec, MSG_DONTWAIT, O_RDONLY, STDERR_FILENO,
    STDOUT_FILENO, WAIT_ANY_SOCKET,
};

const NTP_PORT: u16 = 123;
const DNS_PORT: u16 = 53;
/// QEMU slirp's built-in resolver (matches the kernel default 10.0.2.15/24).
const DEFAULT_DNS: u32 = 0x0A00_0203; // 10.0.2.3
const DNS_ID: u16 = 0x4E54; // "NT"
const NTP_EPOCH_OFFSET: u64 = 2_208_988_800;
/// 2000-01-01 00:00:00 UTC; earlier transmit timestamps are rejected.
const MIN_UNIX: u64 = 946_684_800;
const MAX_DNS_NAME: usize = 253;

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
