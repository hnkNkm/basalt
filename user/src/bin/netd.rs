//! P12 user-space network policy daemon.
//!
//! Modes:
//! - `netd dhcp`: unconfigures the kernel interface (0.0.0.0), performs a real
//!   DHCP DISCOVER/OFFER/REQUEST/ACK exchange over UDP broadcast with QEMU
//!   slirp (10.0.2.2:67), parses the offered address/subnet/router/DNS options,
//!   configures the kernel via `net_config`, and prints `netd: dhcp <ip>`,
//!   `netd: dhcp dns <ip>` and `netd: dhcp ok`. It also writes the persistent
//!   root config `/NET.CFG` and the session config `/tmp/net.cfg` (same
//!   `ip`/`gw`/`mask`/optional `dns` format); write failures only warn.
//! - `netd load`: configures the kernel from `/NET.CFG` (fallback
//!   `/tmp/net.cfg`), printing `netd: load <ip>`, optional `netd: load dns
//!   <ip>`, and `netd: load ok`. Missing/invalid configs exit 1 without
//!   changing the current kernel configuration.
//! - `netd dns <server_ip> <port> <name>`: sends a UDP DNS A query, parses the
//!   answer and prints `dns: ok <a.b.c.d>`.
//! - `netd wait_any`: answers one datagram via local loopback after proving
//!   both a `SYS_WAIT_ANY` socket timeout and readiness (`wait_any: sock`).
//!
//! All packet buffers are small stack arrays; no heap allocation.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, bind, close, exit, ip4, net_config, open_cstr, parse_ip4, parse_num, puts, read, recvfrom,
    sendto, socket, wait_any, write_all, Line, SockAddr, WaitSpec, MSG_DONTWAIT, O_CREAT, O_RDONLY,
    O_TRUNC, O_WRONLY, WAIT_ANY_SOCKET, WAIT_ANY_TIMEOUT,
};

const HELP: &str = "usage: netd <mode>\n\
  dhcp                     DHCP configure; write /tmp/net.cfg and /NET.CFG\n\
  load                     configure from /NET.CFG (fallback /tmp/net.cfg)\n\
  dns <ip> <port> <name>   UDP DNS A query\n\
  wait_any                 SYS_WAIT_ANY socket timeout/readiness check\n";

const DHCP_PORT: u16 = 68;
const DHCP_SERVER_PORT: u16 = 67;
const DHCP_PKT_LEN: usize = 300;
const DHCP_XID: u32 = 0x4261_7374;
/// A stable locally-administered DHCP client hardware address. The kernel
/// does not expose the NIC MAC in P12; slirp identifies the lease by this
/// option/chaddr, not by the Ethernet source.
const CLIENT_CHADDR: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];

fn fail_msg(msg: &str) -> ! {
    puts("netd: ");
    puts(msg);
    puts("\n");
    exit(1)
}

fn fail(mode: &str, n: u32) -> ! {
    let mut line = Line::new();
    line.str("netd: ")
        .str(mode)
        .str(" FAIL ")
        .num(n as u64)
        .str("\n")
        .flush();
    exit(1)
}

fn cfg_append(buf: &mut [u8], len: &mut usize, s: &[u8]) -> bool {
    if *len + s.len() > buf.len() {
        return false;
    }
    buf[*len..*len + s.len()].copy_from_slice(s);
    *len += s.len();
    true
}

fn cfg_ip(buf: &mut [u8], len: &mut usize, ip: u32) -> bool {
    let mut digits = [0u8; 3];
    let mut first = true;
    for shift in [24u32, 16, 8, 0] {
        if !first && !cfg_append(buf, len, b".") {
            return false;
        }
        first = false;
        let mut v = (ip >> shift) & 0xff;
        let mut n = 0usize;
        loop {
            digits[n] = b'0' + (v % 10) as u8;
            n += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while n > 0 {
            n -= 1;
            if !cfg_append(buf, len, &digits[n..n + 1]) {
                return false;
            }
        }
    }
    true
}

/// Write a network config (`ip`, `gw`, `mask`, and `dns` when DHCP supplied
/// one) to `path` with `O_WRONLY|O_CREAT|O_TRUNC` and close it. `/tmp/net.cfg`
/// is the volatile session copy and `/NET.CFG` is the persistent FAT root
/// copy; a failure is a warning, not a DHCP failure.
fn write_net_cfg(path: &CStr, ip: u32, gw: u32, mask: u32, dns: u32) -> bool {
    let mut buf = [0u8; 128];
    let mut len = 0usize;
    let mut ok = cfg_append(&mut buf, &mut len, b"ip ") && cfg_ip(&mut buf, &mut len, ip);
    ok = ok && cfg_append(&mut buf, &mut len, b"\ngw ") && cfg_ip(&mut buf, &mut len, gw);
    ok = ok && cfg_append(&mut buf, &mut len, b"\nmask ") && cfg_ip(&mut buf, &mut len, mask);
    if dns != 0 {
        ok = ok && cfg_append(&mut buf, &mut len, b"\ndns ") && cfg_ip(&mut buf, &mut len, dns);
    }
    ok = ok && cfg_append(&mut buf, &mut len, b"\n");
    if !ok {
        return false;
    }
    let fd = open_cstr(path, O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return false;
    }
    let wrote = write_all(fd as u64, &buf[..len]);
    let closed = close(fd as u64) == 0;
    wrote && closed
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

fn rest_blank(s: &[u8], i: usize) -> bool {
    skip_ws(s, i) == s.len()
}

fn read_cfg_file(path: &CStr, buf: &mut [u8]) -> Option<usize> {
    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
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
    Some(len)
}

fn cmd_load() -> ! {
    let mut buf = [0u8; 512];
    let len = match read_cfg_file(c"/NET.CFG", &mut buf) {
        Some(n) => n,
        None => match read_cfg_file(c"/tmp/net.cfg", &mut buf) {
            Some(n) => n,
            None => {
                puts("netd: load: no config\n");
                exit(1)
            }
        },
    };
    let data = &buf[..len];
    let mut ip: Option<u32> = None;
    let mut gw: Option<u32> = None;
    let mut mask: Option<u32> = None;
    let mut dns: Option<u32> = None;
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
        let mut i = 0usize;
        let key = take_token(line, &mut i);
        if !key.is_empty() {
            let value = take_token(line, &mut i);
            match key {
                b"ip" => {
                    if !rest_blank(line, i) {
                        fail_msg("load: invalid ip");
                    }
                    match parse_ip4(value) {
                        Some(v) => ip = Some(v),
                        None => fail_msg("load: invalid ip"),
                    }
                }
                b"gw" => {
                    if !rest_blank(line, i) {
                        fail_msg("load: invalid gw");
                    }
                    match parse_ip4(value) {
                        Some(v) => gw = Some(v),
                        None => fail_msg("load: invalid gw"),
                    }
                }
                b"mask" => {
                    if !rest_blank(line, i) {
                        fail_msg("load: invalid mask");
                    }
                    match parse_ip4(value) {
                        Some(v) => mask = Some(v),
                        None => fail_msg("load: invalid mask"),
                    }
                }
                b"dns" => {
                    // DNS is user-space policy for curl; optional port ignored.
                    if let Some(v) = parse_ip4(value) {
                        dns = Some(v);
                    }
                }
                _ => {}
            }
        }
        start = end + 1;
    }
    let Some(ipv) = ip else {
        fail_msg("load: missing ip");
    };
    let Some(gwv) = gw else {
        fail_msg("load: missing gw");
    };
    let maskv = mask.unwrap_or_else(|| ip4(255, 255, 255, 0));
    if net_config(ipv, maskv, gwv) != 0 {
        fail_msg("load: invalid config");
    }
    Line::new().str("netd: load ").ip(ipv).str("\n").flush();
    if let Some(d) = dns {
        Line::new().str("netd: load dns ").ip(d).str("\n").flush();
    }
    puts("netd: load ok\n");
    exit(0)
}

fn put16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_be_bytes());
}

fn put32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_be_bytes());
}

fn get16(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}

fn get32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[derive(Clone, Copy)]
struct Lease {
    msg_type: u8,
    yiaddr: u32,
    mask: u32,
    router: u32,
    dns: u32,
    server_id: u32,
}

fn base_dhcp(msg_type: u8, out: &mut [u8; DHCP_PKT_LEN]) {
    out.fill(0);
    out[0] = 1; // BOOTREQUEST
    out[1] = 1; // Ethernet
    out[2] = 6; // hardware address length
    put32(out, 4, DHCP_XID);
    put16(out, 10, 0x8000); // broadcast flag
    out[28..34].copy_from_slice(&CLIENT_CHADDR);
    out[236..240].copy_from_slice(&[99, 130, 83, 99]);
    let mut o = 240;
    out[o] = 53;
    out[o + 1] = 1;
    out[o + 2] = msg_type;
    o += 3;
    out[o] = 61;
    out[o + 1] = 7;
    out[o + 2] = 1;
    out[o + 3..o + 9].copy_from_slice(&CLIENT_CHADDR);
    o += 9;
    out[o] = 55;
    out[o + 1] = 3;
    out[o + 2] = 1; // subnet mask
    out[o + 3] = 3; // router
    out[o + 4] = 6; // DNS
    o += 5;
    out[o] = 255;
}

fn build_request(offer: &Lease, out: &mut [u8; DHCP_PKT_LEN]) {
    base_dhcp(3, out);
    let mut o = 240;
    // base_dhcp already wrote options 53(3), 61, 55, end; rebuild after 53.
    // Option 50: requested IP; option 54: server identifier; then repeating
    // the parameter list/client id keeps option order simple.
    out[o + 3] = 50;
    out[o + 4] = 4;
    put32(out, o + 5, offer.yiaddr);
    out[o + 9] = 54;
    out[o + 10] = 4;
    put32(out, o + 11, offer.server_id);
    o += 15;
    out[o] = 61;
    out[o + 1] = 7;
    out[o + 2] = 1;
    out[o + 3..o + 9].copy_from_slice(&CLIENT_CHADDR);
    o += 9;
    out[o] = 55;
    out[o + 1] = 3;
    out[o + 2] = 1;
    out[o + 3] = 3;
    out[o + 4] = 6;
    o += 5;
    out[o] = 255;
}

fn parse_dhcp(buf: &[u8]) -> Option<Lease> {
    if buf.len() < 240 || buf[0] != 2 || get32(buf, 4) != DHCP_XID {
        return None;
    }
    if buf[236..240] != [99, 130, 83, 99] {
        return None;
    }
    let mut le = Lease {
        msg_type: 0,
        yiaddr: get32(buf, 16),
        mask: 0,
        router: 0,
        dns: 0,
        server_id: 0,
    };
    let mut i = 240usize;
    while i < buf.len() {
        let opt = buf[i];
        i += 1;
        if opt == 0 {
            continue;
        }
        if opt == 255 {
            break;
        }
        if i >= buf.len() {
            break;
        }
        let len = buf[i] as usize;
        i += 1;
        if i + len > buf.len() {
            break;
        }
        let v = &buf[i..i + len];
        match opt {
            53 if len >= 1 => le.msg_type = v[0],
            1 if len >= 4 => le.mask = get32(v, 0),
            3 if len >= 4 => le.router = get32(v, 0),
            6 if len >= 4 => le.dns = get32(v, 0),
            54 if len >= 4 => le.server_id = get32(v, 0),
            _ => {}
        }
        i += len;
    }
    if le.msg_type == 0 {
        None
    } else {
        Some(le)
    }
}

fn recv_dhcp(fd: u64, want_type: u8, timeout_ms: u64) -> Option<(Lease, u32)> {
    let spec = [WaitSpec {
        kind: WAIT_ANY_SOCKET,
        id: fd,
    }];
    let mut buf = [0u8; 600];
    let mut from = SockAddr {
        ip: 0,
        port: 0,
        flags: MSG_DONTWAIT,
    };
    for _ in 0..4 {
        let r = wait_any(&spec, timeout_ms);
        if r != 0 {
            continue;
        }
        let n = recvfrom(fd, &mut buf, &mut from);
        if n < 240 {
            continue;
        }
        if let Some(le) = parse_dhcp(&buf[..n as usize]) {
            if le.msg_type == want_type && le.yiaddr != 0 {
                return Some((le, from.ip));
            }
        }
    }
    None
}

fn cmd_dhcp() -> ! {
    let fd = socket();
    if fd < 0 || bind(fd as u64, DHCP_PORT) != 0 {
        fail("dhcp", 1);
    }
    if net_config(0, 0, 0) != 0 {
        fail("dhcp", 2);
    }
    let to = SockAddr {
        ip: 0xffff_ffff,
        port: DHCP_SERVER_PORT,
        flags: 0,
    };
    let mut pkt = [0u8; DHCP_PKT_LEN];
    base_dhcp(1, &mut pkt);
    let mut offer_opt = None;
    for _ in 0..4 {
        if sendto(fd as u64, &pkt, &to) != DHCP_PKT_LEN as i64 {
            fail("dhcp", 3);
        }
        if let Some((le, src)) = recv_dhcp(fd as u64, 2, 1000) {
            offer_opt = Some((le, src));
            break;
        }
    }
    let Some((offer, offer_src)) = offer_opt else {
        fail("dhcp", 4);
    };
    // The server identifier option is preferred; fall back to the source IP of
    // the OFFER (both are real values from the exchange, not hardcoded).
    let server_id = if offer.server_id != 0 {
        offer.server_id
    } else {
        offer_src
    };
    let offer = Lease { server_id, ..offer };
    let mut req = [0u8; DHCP_PKT_LEN];
    build_request(&offer, &mut req);
    let mut ack_opt = None;
    for _ in 0..4 {
        if sendto(fd as u64, &req, &to) != DHCP_PKT_LEN as i64 {
            fail("dhcp", 5);
        }
        if let Some((le, _)) = recv_dhcp(fd as u64, 5, 1000) {
            ack_opt = Some(le);
            break;
        }
    }
    let Some(ack) = ack_opt else {
        fail("dhcp", 6);
    };
    let mask = if ack.mask != 0 { ack.mask } else { offer.mask };
    let router = if ack.router != 0 {
        ack.router
    } else {
        offer.router
    };
    let dns = if ack.dns != 0 { ack.dns } else { offer.dns };
    if mask == 0 || router == 0 || net_config(ack.yiaddr, mask, router) != 0 {
        fail("dhcp", 7);
    }
    let _ = close(fd as u64);
    let tmp_ok = write_net_cfg(c"/tmp/net.cfg", ack.yiaddr, router, mask, dns);
    let root_ok = write_net_cfg(c"/NET.CFG", ack.yiaddr, router, mask, dns);
    Line::new()
        .str("netd: dhcp ")
        .ip(ack.yiaddr)
        .str("\n")
        .flush();
    if dns != 0 {
        Line::new().str("netd: dhcp dns ").ip(dns).str("\n").flush();
    }
    if !tmp_ok {
        puts("netd: dhcp warn: /tmp/net.cfg\n");
    }
    if !root_ok {
        puts("netd: dhcp warn: /NET.CFG\n");
    }
    puts("netd: dhcp ok\n");
    exit(0)
}

fn cmd_dns(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 5 {
        fail("dns", 1);
    }
    let Some(server) = parse_ip4(unsafe { arg(argv, 2) }.to_bytes()) else {
        fail("dns", 2);
    };
    let Some(port) = parse_num(unsafe { arg(argv, 3) }.to_bytes(), 65535) else {
        fail("dns", 3);
    };
    if port == 0 {
        fail("dns", 3);
    }
    let name = unsafe { arg(argv, 4) }.to_bytes();
    if name.is_empty() || name.len() > 253 {
        fail("dns", 4);
    }
    let mut q = [0u8; 512];
    let id = 0x1234u16;
    put16(&mut q, 0, id);
    put16(&mut q, 2, 0x0100); // RD
    put16(&mut q, 4, 1); // QDCOUNT
    let mut off = 12usize;
    let mut labels = 0usize;
    for label in name.split(|&c| c == b'.') {
        if label.is_empty() || label.len() > 63 || off + 1 + label.len() + 6 > q.len() {
            fail("dns", 5);
        }
        q[off] = label.len() as u8;
        off += 1;
        q[off..off + label.len()].copy_from_slice(label);
        off += label.len();
        labels += 1;
    }
    if labels == 0 {
        fail("dns", 5);
    }
    q[off] = 0;
    off += 1;
    put16(&mut q, off, 1); // A
    put16(&mut q, off + 2, 1); // IN
    off += 4;
    let fd = socket();
    if fd < 0 {
        fail("dns", 6);
    }
    let to = SockAddr {
        ip: server,
        port: port as u16,
        flags: 0,
    };
    if sendto(fd as u64, &q[..off], &to) != off as i64 {
        fail("dns", 7);
    }
    let spec = [WaitSpec {
        kind: WAIT_ANY_SOCKET,
        id: fd as u64,
    }];
    if wait_any(&spec, 2000) != 0 {
        fail("dns", 8);
    }
    let mut rb = [0u8; 512];
    let mut from = SockAddr {
        ip: 0,
        port: 0,
        flags: MSG_DONTWAIT,
    };
    let n = recvfrom(fd as u64, &mut rb, &mut from);
    if n < 12 {
        fail("dns", 9);
    }
    let r = &rb[..n as usize];
    if get16(r, 0) != id || r[2] & 0x80 == 0 || get16(r, 2) & 0xf != 0 {
        fail("dns", 10);
    }
    let qd = get16(r, 4);
    let an = get16(r, 6);
    if qd == 0 || an == 0 {
        fail("dns", 11);
    }
    let mut p = 12usize;
    for _ in 0..qd {
        if !skip_name(r, &mut p) || p + 4 > r.len() {
            fail("dns", 12);
        }
        p += 4;
    }
    for _ in 0..an {
        if !skip_name(r, &mut p) || p + 10 > r.len() {
            fail("dns", 13);
        }
        let typ = get16(r, p);
        let class = get16(r, p + 2);
        let rdlen = get16(r, p + 8) as usize;
        p += 10;
        if p + rdlen > r.len() {
            fail("dns", 14);
        }
        if typ == 1 && class == 1 && rdlen == 4 {
            let ip = get32(r, p);
            let _ = close(fd as u64);
            Line::new().str("dns: ok ").ip(ip).str("\n").flush();
            exit(0);
        }
        p += rdlen;
    }
    fail("dns", 15)
}

/// Advance past a DNS name (labels or a compression pointer). Returns false
/// on malformed/truncated input.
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

fn cmd_wait_any() -> ! {
    let a = socket();
    if a < 0 {
        fail("wait_any", 1);
    }
    let spec = [WaitSpec {
        kind: WAIT_ANY_SOCKET,
        id: a as u64,
    }];
    if wait_any(&spec, 30) != WAIT_ANY_TIMEOUT {
        fail("wait_any", 2);
    }
    puts("wait_any: sock timeout\n");
    const PORT: u16 = 45732;
    if bind(a as u64, PORT) != 0 {
        fail("wait_any", 3);
    }
    let b = socket();
    if b < 0 {
        fail("wait_any", 4);
    }
    let to = SockAddr {
        ip: ip4(127, 0, 0, 1),
        port: PORT,
        flags: 0,
    };
    if sendto(b as u64, b"w", &to) != 1 {
        fail("wait_any", 5);
    }
    if wait_any(&spec, 1000) != 0 {
        fail("wait_any", 6);
    }
    let mut buf = [0u8; 8];
    let mut from = SockAddr {
        ip: 0,
        port: 0,
        flags: MSG_DONTWAIT,
    };
    if recvfrom(a as u64, &mut buf, &mut from) != 1 || buf[0] != b'w' {
        fail("wait_any", 7);
    }
    let _ = close(a as u64);
    let _ = close(b as u64);
    puts("wait_any: sock\n");
    exit(0)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        fail_msg("usage: netd dhcp | netd load | netd dns <ip> <port> <name> | netd wait_any");
    }
    let mode = unsafe { arg(argv, 1) }.to_bytes();
    if mode == b"--help" || mode == b"-h" {
        let _ = puts(HELP);
        exit(0);
    } else if mode == b"dhcp" {
        cmd_dhcp();
    } else if mode == b"load" {
        cmd_load();
    } else if mode == b"dns" {
        cmd_dns(argc, argv);
    } else if mode == b"wait_any" {
        cmd_wait_any();
    } else {
        fail_msg("unknown mode");
    }
}
