//! Shared DNS A resolver for ring-3 programs (`curl`, `ntp`, `ping`).
//!
//! One implementation of the compact stack DNS A client: server precedence is
//! an explicit override (`-n` in `curl`), then the `dns <ipv4> [port]` line of
//! `/tmp/net.cfg`, then `/NET.CFG`, then QEMU slirp's default `10.0.2.3:53`
//! (unknown config lines such as `ip`/`gw`/`mask` are ignored). A query is
//! sent over a UDP socket up to 3 times with a 1 s `wait_any` timeout each; the
//! reply must be >= 12 bytes with the matching ID, QR=1 and RCODE=0, and the
//! first A record (type 1, class 1, rdlen 4) wins. No heap allocation: fixed
//! 512-byte stack buffers. IPv4 literals skip DNS entirely.

use core::ffi::CStr;

use crate::{
    close, open_cstr, parse_ip4, parse_num, read, recvfrom, sendto, socket, wait_any, SockAddr,
    WaitSpec, MSG_DONTWAIT, O_RDONLY, WAIT_ANY_SOCKET,
};

/// Default DNS port (RFC 1035).
pub const DNS_PORT: u16 = 53;
/// QEMU slirp's built-in resolver (matches the kernel default 10.0.2.15/24).
pub const DEFAULT_DNS: u32 = 0x0A00_0203; // 10.0.2.3
/// Maximum dotted-quad hostname length accepted by [`build_query`].
pub const MAX_DNS_NAME: usize = 253;

/// Why [`resolve`] failed. Callers keep their own user-facing error strings
/// (`curl` says `dns socket failed`, `ntp`/`ping` say `socket failed`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// `socket()` failed.
    Socket,
    /// The query, send, or reply parsing failed.
    Failed,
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

fn load_from(path: &CStr) -> Option<(u32, u16)> {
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

/// Load the configured DNS server: `/tmp/net.cfg` (session copy) first, then
/// `/NET.CFG` (persistent FAT copy). `None` means use [`DEFAULT_DNS`].
fn load_config() -> Option<(u32, u16)> {
    load_from(c"/tmp/net.cfg").or_else(|| load_from(c"/NET.CFG"))
}

/// Build a recursive A query for `name` with the given transaction `id`.
/// Returns the query length, or `None` for an invalid name or short buffer.
fn build_query(name: &[u8], buf: &mut [u8], id: u16) -> Option<usize> {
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
    put16(buf, 0, id);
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

/// Parse a DNS response, skipping questions and non-A records and returning
/// the first A record. `id` must match the query's transaction ID.
fn parse_response(r: &[u8], id: u16) -> Result<u32, ()> {
    if r.len() < 12 || get16(r, 0) != id || r[2] & 0x80 == 0 || r[3] & 0x0f != 0 {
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

/// Send a DNS A query on `fd` (a UDP socket) to `server:port`, retrying up to
/// 3 times with a 1 s `wait_any` timeout each, and return the first A record.
fn lookup(fd: u64, server: u32, port: u16, name: &[u8], id: u16) -> Result<u32, ()> {
    let mut q = [0u8; 512];
    let qlen = build_query(name, &mut q, id).ok_or(())?;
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
        if get16(resp, 0) != id {
            continue;
        }
        return parse_response(resp, id);
    }
    Err(())
}

/// Resolve `name`: an IPv4 literal returns immediately; otherwise the server is
/// `server` if given, else [`load_config`], else [`DEFAULT_DNS`]:53. The UDP
/// socket is closed on every path.
pub fn resolve(name: &[u8], server: Option<(u32, u16)>, id: u16) -> Result<u32, Error> {
    if let Some(ip) = parse_ip4(name) {
        return Ok(ip);
    }
    let (server, port) = server
        .or_else(load_config)
        .unwrap_or((DEFAULT_DNS, DNS_PORT));
    let fd = socket();
    if fd < 0 {
        return Err(Error::Socket);
    }
    let res = lookup(fd as u64, server, port, name, id);
    let _ = close(fd as u64);
    res.map_err(|()| Error::Failed)
}
