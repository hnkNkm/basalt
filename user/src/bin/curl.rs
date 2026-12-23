//! `curl [options] URL`: minimal HTTP/1.1 + HTTPS (TLS 1.3) client.
//!
//! - URLs: `http://host[:port][/path[?query]]` and
//!   `https://host[:port][/path[?query]]` (a bare `host[:port][/path]` is
//!   treated as `http://`). A `#fragment` is stripped.
//! - Options: `-o FILE`, `-i`, `-I`, `-L`, `-T FILE`, `-d DATA`, `-n SERVER`,
//!   `--cacert FILE`, `-s`, `-h`/`--help`.
//! - DNS: an IPv4 literal skips DNS; otherwise a real DNS A query over a UDP
//!   socket goes to `-n`, else the `dns <ipv4> [port]` line of `/tmp/net.cfg`
//!   (session copy), else `/NET.CFG` (persistent FAT copy), else QEMU slirp's
//!   default resolver `10.0.2.3:53`. Unknown config lines (`ip`/`gw`/`mask`)
//!   are ignored. Up to 3 send attempts with a 1 s `wait_any` timeout each.
//!   The response skips questions and CNAMEs and returns the first A record.
//! - HTTP: GET/HEAD/POST/PUT over a `SOCK_STREAM` TCP socket with
//!   `Connection: close`, status line + case-insensitive headers (bounded
//!   line length/count), `Content-Length`, `Transfer-Encoding: chunked`
//!   (with trailers), or body-until-EOF. `-T FILE` sends a PUT body from a
//!   file (`Content-Type: application/octet-stream`) and `-d DATA` sends a
//!   POST body (`Content-Type: application/x-www-form-urlencoded`), both with
//!   `Content-Length`; `-T` and `-d` are mutually exclusive and cannot be
//!   combined with `-I` or `-L` (redirects are followed for GET/HEAD only).
//!   Request/response bodies are streamed with a 1 KiB buffer and never
//!   loaded whole. `-L` follows 301/302/303/307/308 (max 5), absolute
//!   `http(s)://` and root-relative `/...` Location.
//! - HTTPS: TLS 1.3 (ChaCha20-Poly1305-SHA256, X25519), certificate chain
//!   verification against the embedded root set or `--cacert FILE` (PEM or
//!   DER), hostname/IP SAN verification. SystemRng uses CPUID-checked
//!   RDRAND/RDSEED plus ChaCha20 DRBG and fails closed without hardware RNG.
//!
//! Every fd is closed on every path. Output/exit: 0 when a response was
//! processed (including 404), 1 for DNS/TCP/TLS/HTTP/unsupported-scheme/
//! redirect errors, 2 for usage errors. Errors print `curl: ...` on stderr
//! unless `-s`.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use tls::{TlsClient, Transport};
use ulib::alloc::boxed::Box;
use ulib::alloc::vec::Vec;
use ulib::atomic::AtomicFile;
use ulib::{
    arg, close, connect, exit, getpid, lseek, open_cstr, parse_ip4, parse_num, read, recvfrom,
    sendto, socket, socket_stream, time, uptime_ms, wait_any, write_all, SockAddr, WaitSpec,
    MSG_DONTWAIT, O_RDONLY, SEEK_END, SEEK_SET, WAIT_ANY_SOCKET,
};

const MAX_HOST: usize = 255;
const MAX_PATH: usize = 512;
const MAX_LINE: usize = 512;
const MAX_HEADER_BLOCK: usize = 2048;
const MAX_HEADERS: usize = 64;
const MAX_LOCATION: usize = 512;
const MAX_REDIRECTS: u32 = 5;
const HTTP_PORT: u16 = 80;
const HTTPS_PORT: u16 = 443;
const DNS_PORT: u16 = 53;
const MAX_CACERT_BYTES: usize = 64 * 1024;
// QEMU slirp's built-in resolver; matches the kernel default IP/gateway
// (10.0.2.15/24, gw 10.0.2.2) so hostnames work right after boot.
const DEFAULT_DNS: u32 = 0x0A00_0203; // 10.0.2.3
const DNS_ID: u16 = 0x4355;
const BUF_CAP: usize = 1024;
const REQ_CAP: usize = 1024;

const USAGE: &str = "usage: curl [options] URL\n\
  -o FILE      write output to FILE\n\
  -i           include response status line and headers\n\
  -I           HEAD request (headers only)\n\
  -L           follow redirects for GET/HEAD (max 5)\n\
  -T FILE      PUT FILE as the body (Content-Type: application/octet-stream)\n\
  -d DATA      POST DATA as the body (Content-Type: application/x-www-form-urlencoded)\n\
  -n SERVER    DNS server ip[:port] (default: /tmp/net.cfg, /NET.CFG, else 10.0.2.3 (QEMU slirp))\n\
  --cacert FILE  trust CA certificate(s) from FILE (PEM or DER) instead of embedded roots\n\
  -s           silent (no error diagnostics)\n\
  -h, --help   show this help\n\
HTTP/1.1 and HTTPS (TLS 1.3 only); -T and -d are mutually exclusive\n\
and cannot be combined with -I or -L\n";

fn append(buf: &mut [u8], len: &mut usize, s: &[u8]) -> Result<(), &'static str> {
    if *len + s.len() > buf.len() {
        return Err("request too long");
    }
    buf[*len..*len + s.len()].copy_from_slice(s);
    *len += s.len();
    Ok(())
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

fn eq_ci(a: &[u8], b: &[u8]) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn trim_ws(s: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = s.len();
    while start < end && (s[start] == b' ' || s[start] == b'\t') {
        start += 1;
    }
    while end > start && (s[end - 1] == b' ' || s[end - 1] == b'\t') {
        end -= 1;
    }
    &s[start..end]
}

fn print_err(msg: &str) {
    let mut buf = [0u8; 256];
    let mut n = 0usize;
    if append(&mut buf, &mut n, b"curl: ").is_ok()
        && append(&mut buf, &mut n, msg.as_bytes()).is_ok()
        && append(&mut buf, &mut n, b"\n").is_ok()
    {
        let _ = write_all(2, &buf[..n]);
    }
}

fn usage_error() -> ! {
    let _ = write_all(2, b"curl: ");
    let _ = write_all(2, USAGE.as_bytes());
    exit(2)
}

struct Url {
    host: [u8; MAX_HOST],
    host_len: usize,
    port: u16,
    path: [u8; MAX_PATH],
    path_len: usize,
    https: bool,
}

impl Url {
    fn new() -> Url {
        Url {
            host: [0; MAX_HOST],
            host_len: 0,
            port: HTTP_PORT,
            path: [0; MAX_PATH],
            path_len: 0,
            https: false,
        }
    }

    fn default_port(&self) -> u16 {
        if self.https {
            HTTPS_PORT
        } else {
            HTTP_PORT
        }
    }

    fn host(&self) -> &[u8] {
        &self.host[..self.host_len]
    }

    fn path(&self) -> &[u8] {
        &self.path[..self.path_len]
    }
}

/// If `s` starts with `scheme://`, return the index of the `:`.
fn scheme_end(s: &[u8]) -> Option<usize> {
    if s.is_empty() || !s[0].is_ascii_alphabetic() {
        return None;
    }
    let mut i = 1;
    while i < s.len() {
        let c = s[i];
        if c == b':' {
            if i + 2 < s.len() && s[i + 1] == b'/' && s[i + 2] == b'/' {
                return Some(i);
            }
            return None;
        }
        if c.is_ascii_alphanumeric() || c == b'+' || c == b'-' || c == b'.' {
            i += 1;
        } else {
            return None;
        }
    }
    None
}

fn parse_url_into(input: &[u8], out: &mut Url) -> Result<(), &'static str> {
    let end = input.iter().position(|&c| c == b'#').unwrap_or(input.len());
    let input = &input[..end];
    if input.is_empty() {
        return Err("invalid URL");
    }
    let mut rest = input;
    let mut https = false;
    if let Some(colon) = scheme_end(input) {
        let scheme = &input[..colon];
        if eq_ci(scheme, b"http") {
            rest = &input[colon + 3..];
        } else if eq_ci(scheme, b"https") {
            https = true;
            rest = &input[colon + 3..];
        } else {
            return Err("unsupported scheme");
        }
    }
    if rest.is_empty() {
        return Err("invalid URL");
    }
    let aend = rest
        .iter()
        .position(|&c| c == b'/' || c == b'?')
        .unwrap_or(rest.len());
    let authority = &rest[..aend];
    if authority.is_empty() {
        return Err("invalid URL");
    }
    let (host, port) = if let Some(colon) = authority.iter().position(|&c| c == b':') {
        let host = &authority[..colon];
        let p = &authority[colon + 1..];
        if p.contains(&b':') {
            return Err("invalid URL");
        }
        let port = parse_num(p, 65535).ok_or("invalid URL")?;
        if port == 0 {
            return Err("invalid URL");
        }
        (host, port as u16)
    } else {
        (authority, if https { HTTPS_PORT } else { HTTP_PORT })
    };
    if host.is_empty() || host.len() > MAX_HOST {
        return Err("invalid URL");
    }
    for &c in host {
        if !(c.is_ascii_alphanumeric() || c == b'.' || c == b'-' || c == b'_') {
            return Err("invalid URL");
        }
    }
    let path_part: &[u8] = if aend < rest.len() {
        &rest[aend..]
    } else {
        b"/"
    };
    let query_prefix = path_part[0] == b'?';
    let need = path_part.len() + usize::from(query_prefix);
    if need > MAX_PATH {
        return Err("invalid URL");
    }
    for &c in path_part {
        if c < 0x21 || c == 0x7f {
            return Err("invalid URL");
        }
    }
    out.host[..host.len()].copy_from_slice(host);
    out.host_len = host.len();
    out.port = port;
    out.https = https;
    if query_prefix {
        out.path[0] = b'/';
        out.path[1..need].copy_from_slice(path_part);
    } else {
        out.path[..need].copy_from_slice(path_part);
    }
    out.path_len = need;
    Ok(())
}

fn apply_redirect(url: &mut Url, location: &[u8]) -> Result<(), &'static str> {
    let loc = trim_ws(location);
    if loc.is_empty() {
        return Err("invalid redirect");
    }
    if loc[0] == b'/' {
        if loc.len() > 1 && loc[1] == b'/' {
            return Err("unsupported redirect");
        }
        let end = loc.iter().position(|&c| c == b'#').unwrap_or(loc.len());
        let p = &loc[..end];
        if p.is_empty() || p.len() > MAX_PATH {
            return Err("invalid redirect");
        }
        for &c in p {
            if c < 0x21 || c == 0x7f {
                return Err("invalid redirect");
            }
        }
        url.path[..p.len()].copy_from_slice(p);
        url.path_len = p.len();
        Ok(())
    } else {
        if scheme_end(loc).is_none() {
            return Err("unsupported redirect");
        }
        parse_url_into(loc, url)
    }
}

#[derive(Clone, Copy)]
enum RequestBody<'a> {
    None,
    Data(&'a [u8]),
    File(&'a CStr),
}

enum PreparedBody<'a> {
    None,
    Data(&'a [u8]),
    File { fd: u64, size: u64 },
}

struct Opts<'a> {
    output: Option<&'a CStr>,
    include: bool,
    head: bool,
    follow: bool,
    nameserver: Option<(u32, u16)>,
    body: RequestBody<'a>,
    cacert: Option<&'a CStr>,
}

fn append_u64(buf: &mut [u8], len: &mut usize, mut v: u64) -> Result<(), &'static str> {
    let mut digits = [0u8; 20];
    let mut n = 0usize;
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let mut out = [0u8; 20];
    let mut i = 0usize;
    while i < n {
        out[i] = digits[n - 1 - i];
        i += 1;
    }
    append(buf, len, &out[..n])
}

fn parse_server_arg(s: &[u8]) -> Option<(u32, u16)> {
    if s.is_empty() {
        return None;
    }
    if let Some(colon) = s.iter().position(|&c| c == b':') {
        let ip = parse_ip4(&s[..colon])?;
        let port = parse_num(&s[colon + 1..], 65535)?;
        if port == 0 {
            return None;
        }
        Some((ip, port as u16))
    } else {
        Some((parse_ip4(s)?, DNS_PORT))
    }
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
    if name.is_empty() || name.len() > 253 || buf.len() < 12 {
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

fn resolve_host(url: &Url, opts: &Opts) -> Result<u32, &'static str> {
    if let Some(ip) = parse_ip4(url.host()) {
        return Ok(ip);
    }
    let server = match opts.nameserver {
        Some(v) => v,
        None => match load_dns_config() {
            Some(v) => v,
            None => (DEFAULT_DNS, DNS_PORT),
        },
    };
    let fd = socket();
    if fd < 0 {
        return Err("dns socket failed");
    }
    let res = dns_lookup(fd as u64, server.0, server.1, url.host());
    let _ = close(fd as u64);
    res.map_err(|()| "dns failed")
}

struct FdTransport {
    fd: u64,
    open: bool,
}

impl FdTransport {
    fn close_fd(&mut self) {
        if self.open {
            let _ = close(self.fd);
            self.open = false;
        }
    }
}

impl Drop for FdTransport {
    fn drop(&mut self) {
        self.close_fd();
    }
}

impl Transport for FdTransport {
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, ()> {
        if !self.open {
            return Err(());
        }
        let n = read(self.fd, dst);
        if n < 0 {
            Err(())
        } else {
            Ok(n as usize)
        }
    }

    fn write_all(&mut self, src: &[u8]) -> Result<(), ()> {
        if !self.open {
            return Err(());
        }
        if ulib::write_all(self.fd, src) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn close(&mut self) {
        self.close_fd();
    }
}

enum ConnIo {
    Plain(u64),
    Tls(Box<TlsClient<FdTransport>>),
}

struct Conn {
    io: ConnIo,
    open: bool,
    buf: [u8; BUF_CAP],
    start: usize,
    end: usize,
    eof: bool,
    err: Option<&'static str>,
}

impl Conn {
    fn new_plain(fd: u64) -> Conn {
        Conn {
            io: ConnIo::Plain(fd),
            open: true,
            buf: [0; BUF_CAP],
            start: 0,
            end: 0,
            eof: false,
            err: None,
        }
    }

    fn new_tls(client: Box<TlsClient<FdTransport>>) -> Conn {
        Conn {
            io: ConnIo::Tls(client),
            open: true,
            buf: [0; BUF_CAP],
            start: 0,
            end: 0,
            eof: false,
            err: None,
        }
    }

    fn close(&mut self) {
        if self.open {
            match &mut self.io {
                ConnIo::Plain(fd) => {
                    let _ = close(*fd);
                }
                ConnIo::Tls(client) => client.close(),
            }
            self.open = false;
        }
    }

    fn write_data(&mut self, src: &[u8]) -> Result<(), &'static str> {
        match &mut self.io {
            ConnIo::Plain(fd) => {
                if write_all(*fd, src) {
                    Ok(())
                } else {
                    Err("send failed")
                }
            }
            ConnIo::Tls(client) => client.write_all(src).map_err(|e| e.message()),
        }
    }

    fn fill(&mut self) -> bool {
        if self.eof {
            return false;
        }
        let res = {
            let Conn { io, buf, .. } = self;
            match io {
                ConnIo::Plain(fd) => {
                    let n = read(*fd, buf);
                    if n < 0 {
                        Err("read failed")
                    } else {
                        Ok(n as usize)
                    }
                }
                ConnIo::Tls(client) => client.read(buf).map_err(|e| e.message()),
            }
        };
        match res {
            Ok(n) if n > 0 => {
                self.start = 0;
                self.end = n;
                true
            }
            Ok(_) => {
                self.eof = true;
                false
            }
            Err(e) => {
                self.err = Some(e);
                false
            }
        }
    }

    fn next_byte(&mut self) -> Option<u8> {
        if self.start >= self.end && !self.fill() {
            return None;
        }
        let b = self.buf[self.start];
        self.start += 1;
        Some(b)
    }

    fn read_line(&mut self, out: &mut [u8]) -> Result<usize, ()> {
        let mut n = 0usize;
        loop {
            let b = self.next_byte().ok_or(())?;
            if b == b'\n' {
                if n > 0 && out[n - 1] == b'\r' {
                    n -= 1;
                }
                return Ok(n);
            }
            if n >= out.len() {
                return Err(());
            }
            out[n] = b;
            n += 1;
        }
    }

    fn write_exact(&mut self, out_fd: u64, mut n: u64) -> Result<(), &'static str> {
        while n > 0 {
            if self.start >= self.end && !self.fill() {
                return Err(self.err.unwrap_or("unexpected end of response"));
            }
            let avail = (self.end - self.start) as u64;
            let take = avail.min(n) as usize;
            if !write_all(out_fd, &self.buf[self.start..self.start + take]) {
                return Err("write failed");
            }
            self.start += take;
            n -= take as u64;
        }
        Ok(())
    }

    fn write_to_eof(&mut self, out_fd: u64) -> Result<(), &'static str> {
        loop {
            if self.start < self.end {
                let take = self.end - self.start;
                if !write_all(out_fd, &self.buf[self.start..self.start + take]) {
                    return Err("write failed");
                }
                self.start = self.end;
            }
            if self.eof {
                return Ok(());
            }
            if !self.fill() {
                if let Some(e) = self.err {
                    return Err(e);
                }
                return Ok(());
            }
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.close();
    }
}

fn decode_base64(input: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut pad = 0usize;
    let mut chars = 0usize;
    for &c in input {
        if c.is_ascii_whitespace() {
            continue;
        }
        let v = match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a') as u32 + 26,
            b'0'..=b'9' => (c - b'0') as u32 + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pad += 1;
                chars += 1;
                continue;
            }
            _ => return Err("--cacert invalid PEM"),
        };
        if pad > 0 {
            return Err("--cacert invalid PEM");
        }
        chars += 1;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if pad > 2 || !chars.is_multiple_of(4) {
        return Err("--cacert invalid PEM");
    }
    if bits > 0 && (acc & ((1u32 << bits) - 1)) != 0 {
        return Err("--cacert invalid PEM");
    }
    Ok(())
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

fn load_cacert(path: &CStr) -> Result<Vec<Vec<u8>>, &'static str> {
    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        return Err("cannot open --cacert file");
    }
    let mut data: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 512];
    loop {
        let n = read(fd as u64, &mut tmp);
        if n < 0 {
            let _ = close(fd as u64);
            return Err("cannot read --cacert file");
        }
        if n == 0 {
            break;
        }
        if data.len() + n as usize > MAX_CACERT_BYTES {
            let _ = close(fd as u64);
            return Err("--cacert file too large");
        }
        data.extend_from_slice(&tmp[..n as usize]);
    }
    let _ = close(fd as u64);
    if data.is_empty() {
        return Err("--cacert file is empty");
    }
    let begin = b"-----BEGIN CERTIFICATE-----";
    let end = b"-----END CERTIFICATE-----";
    let mut certs: Vec<Vec<u8>> = Vec::new();
    if find_bytes(&data, begin).is_some() {
        let mut rest: &[u8] = &data;
        while let Some(bpos) = find_bytes(rest, begin) {
            let after = &rest[bpos + begin.len()..];
            let epos = find_bytes(after, end).ok_or("--cacert invalid PEM")?;
            let mut der: Vec<u8> = Vec::new();
            decode_base64(&after[..epos], &mut der)?;
            if der.is_empty() {
                return Err("--cacert invalid PEM");
            }
            certs.push(der);
            rest = &after[epos + end.len()..];
        }
    } else {
        certs.push(data);
    }
    if certs.is_empty() {
        return Err("--cacert has no certificate");
    }
    Ok(certs)
}

fn tcp_connect(url: &Url, ip: u32, opts: &Opts) -> Result<Conn, &'static str> {
    let owned_certs = if url.https {
        match opts.cacert {
            Some(path) => Some(load_cacert(path)?),
            None => None,
        }
    } else {
        None
    };
    let mut anchors_vec: Vec<&[u8]> = Vec::new();
    let anchors: &[&[u8]] = if let Some(certs) = &owned_certs {
        anchors_vec.reserve(certs.len());
        for c in certs {
            anchors_vec.push(c.as_slice());
        }
        &anchors_vec
    } else {
        tls::roots::ROOTS
    };
    let mut rng = if url.https {
        match tls::rng::SystemRng::new_with_env(time(), uptime_ms(), getpid() as u64) {
            Ok(r) => Some(r),
            Err(_) => return Err("TLS randomness unavailable"),
        }
    } else {
        None
    };
    let fd = socket_stream();
    if fd < 0 {
        return Err("socket failed");
    }
    let to = SockAddr {
        ip,
        port: url.port,
        flags: 0,
    };
    if connect(fd as u64, &to) != 0 {
        let _ = close(fd as u64);
        return Err("connect failed");
    }
    if !url.https {
        return Ok(Conn::new_plain(fd as u64));
    }
    let transport = FdTransport {
        fd: fd as u64,
        open: true,
    };
    let rng = rng.as_mut().ok_or("TLS randomness unavailable")?;
    let client = TlsClient::connect(url.host(), anchors, time() as i64, rng, transport)
        .map_err(|e| e.message())?;
    Ok(Conn::new_tls(Box::new(client)))
}

fn build_request(
    url: &Url,
    method: &[u8],
    body: &PreparedBody,
    buf: &mut [u8],
) -> Result<usize, &'static str> {
    let mut len = 0usize;
    append(buf, &mut len, method)?;
    append(buf, &mut len, b" ")?;
    append(buf, &mut len, url.path())?;
    append(buf, &mut len, b" HTTP/1.1\r\nHost: ")?;
    append(buf, &mut len, url.host())?;
    if url.port != url.default_port() {
        append(buf, &mut len, b":")?;
        let mut digits = [0u8; 5];
        let mut n = 0usize;
        let mut v = url.port;
        loop {
            digits[n] = b'0' + (v % 10) as u8;
            n += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        let mut out = [0u8; 5];
        let mut j = 0usize;
        while j < n {
            out[j] = digits[n - 1 - j];
            j += 1;
        }
        append(buf, &mut len, &out[..n])?;
    }
    append(
        buf,
        &mut len,
        b"\r\nUser-Agent: basalt-curl/1.0\r\nAccept: */*\r\nConnection: close\r\n",
    )?;
    match body {
        PreparedBody::None => {}
        PreparedBody::Data(d) => {
            append(
                buf,
                &mut len,
                b"Content-Type: application/x-www-form-urlencoded\r\nContent-Length: ",
            )?;
            append_u64(buf, &mut len, d.len() as u64)?;
            append(buf, &mut len, b"\r\n")?;
        }
        PreparedBody::File { size, .. } => {
            append(
                buf,
                &mut len,
                b"Content-Type: application/octet-stream\r\nContent-Length: ",
            )?;
            append_u64(buf, &mut len, *size)?;
            append(buf, &mut len, b"\r\n")?;
        }
    }
    append(buf, &mut len, b"\r\n")?;
    Ok(len)
}

fn send_body(conn: &mut Conn, body: &PreparedBody) -> Result<(), &'static str> {
    match body {
        PreparedBody::None => Ok(()),
        PreparedBody::Data(d) => conn.write_data(d),
        PreparedBody::File { fd, size } => {
            let mut buf = [0u8; BUF_CAP];
            let mut remaining = *size;
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                let n = read(*fd, &mut buf[..want]);
                if n <= 0 {
                    return Err("read upload file failed");
                }
                conn.write_data(&buf[..n as usize])?;
                remaining -= n as u64;
            }
            Ok(())
        }
    }
}

struct RespHead {
    status: u16,
    content_length: Option<u64>,
    chunked: bool,
    location: [u8; MAX_LOCATION],
    location_len: usize,
    has_location: bool,
}

impl RespHead {
    fn new() -> RespHead {
        RespHead {
            status: 0,
            content_length: None,
            chunked: false,
            location: [0; MAX_LOCATION],
            location_len: 0,
            has_location: false,
        }
    }
}

fn parse_status(line: &[u8]) -> Option<u16> {
    if line.len() < 12 {
        return None;
    }
    if &line[..7] != b"HTTP/1."
        || !line[7].is_ascii_digit()
        || line[8] != b' '
        || !line[9].is_ascii_digit()
        || !line[10].is_ascii_digit()
        || !line[11].is_ascii_digit()
    {
        return None;
    }
    if line.len() > 12 && line[12] != b' ' {
        return None;
    }
    Some((line[9] - b'0') as u16 * 100 + (line[10] - b'0') as u16 * 10 + (line[11] - b'0') as u16)
}

fn parse_decimal(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(v)
}

fn has_token_ci(value: &[u8], want: &[u8]) -> bool {
    for part in value.split(|&c| c == b',') {
        if eq_ci(trim_ws(part), want) {
            return true;
        }
    }
    false
}

fn append_raw(raw: &mut [u8], len: &mut usize, s: &[u8]) -> Result<(), &'static str> {
    if *len + s.len() > raw.len() {
        return Err("response headers too large");
    }
    raw[*len..*len + s.len()].copy_from_slice(s);
    *len += s.len();
    Ok(())
}

fn read_head(
    conn: &mut Conn,
    raw: &mut [u8],
    raw_len: &mut usize,
    head: &mut RespHead,
) -> Result<(), &'static str> {
    let mut line = [0u8; MAX_LINE];
    loop {
        *raw_len = 0;
        *head = RespHead::new();
        let n = conn
            .read_line(&mut line)
            .map_err(|()| conn.err.unwrap_or("bad HTTP response"))?;
        let status = parse_status(&line[..n]).ok_or("bad HTTP status line")?;
        append_raw(raw, raw_len, &line[..n])?;
        append_raw(raw, raw_len, b"\r\n")?;
        head.status = status;
        let mut count = 0usize;
        loop {
            let m = conn
                .read_line(&mut line)
                .map_err(|()| conn.err.unwrap_or("bad HTTP response"))?;
            let hline = &line[..m];
            append_raw(raw, raw_len, hline)?;
            append_raw(raw, raw_len, b"\r\n")?;
            if m == 0 {
                break;
            }
            count += 1;
            if count > MAX_HEADERS {
                return Err("too many headers");
            }
            let colon = hline
                .iter()
                .position(|&c| c == b':')
                .ok_or("bad HTTP header")?;
            let name = trim_ws(&hline[..colon]);
            let value = trim_ws(&hline[colon + 1..]);
            if eq_ci(name, b"content-length") {
                let v = parse_decimal(value).ok_or("bad content-length")?;
                if let Some(old) = head.content_length {
                    if old != v {
                        return Err("conflicting content-length");
                    }
                }
                head.content_length = Some(v);
            } else if eq_ci(name, b"transfer-encoding") {
                if has_token_ci(value, b"chunked") {
                    head.chunked = true;
                }
            } else if eq_ci(name, b"location") {
                if value.len() > MAX_LOCATION {
                    return Err("location too long");
                }
                head.location[..value.len()].copy_from_slice(value);
                head.location_len = value.len();
                head.has_location = true;
            }
        }
        if (100..200).contains(&status) {
            continue;
        }
        return Ok(());
    }
}

fn parse_chunk_size(line: &[u8]) -> Option<u64> {
    let end = line.iter().position(|&c| c == b';').unwrap_or(line.len());
    let mut s = &line[..end];
    while s.last().is_some_and(|&c| c == b' ' || c == b'\t') {
        s = &s[..s.len() - 1];
    }
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        let d = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => return None,
        };
        v = v.checked_mul(16)?.checked_add(d as u64)?;
    }
    Some(v)
}

fn read_chunked(conn: &mut Conn, out_fd: u64) -> Result<(), &'static str> {
    let mut line = [0u8; 256];
    loop {
        let n = conn
            .read_line(&mut line)
            .map_err(|()| conn.err.unwrap_or("bad chunked encoding"))?;
        let size = parse_chunk_size(&line[..n]).ok_or("bad chunk size")?;
        if size == 0 {
            let mut trailers = 0usize;
            loop {
                let m = conn
                    .read_line(&mut line)
                    .map_err(|()| conn.err.unwrap_or("bad chunk trailer"))?;
                if m == 0 {
                    return Ok(());
                }
                trailers += 1;
                if trailers > MAX_HEADERS {
                    return Err("too many trailers");
                }
            }
        }
        conn.write_exact(out_fd, size)?;
        let m = conn
            .read_line(&mut line)
            .map_err(|()| conn.err.unwrap_or("bad chunk ending"))?;
        if m != 0 {
            return Err("bad chunk ending");
        }
    }
}

fn read_body(conn: &mut Conn, head: &RespHead, out_fd: u64) -> Result<(), &'static str> {
    if head.chunked {
        read_chunked(conn, out_fd)
    } else if let Some(n) = head.content_length {
        conn.write_exact(out_fd, n)
    } else {
        conn.write_to_eof(out_fd)
    }
}

fn fetch_all(
    url: &mut Url,
    opts: &Opts,
    body: &PreparedBody,
    out_fd: u64,
) -> Result<(), &'static str> {
    let mut redirects = 0u32;
    let method: &[u8] = match body {
        PreparedBody::None => {
            if opts.head {
                b"HEAD"
            } else {
                b"GET"
            }
        }
        PreparedBody::Data(_) => b"POST",
        PreparedBody::File { .. } => b"PUT",
    };
    loop {
        let ip = resolve_host(url, opts)?;
        let mut conn = tcp_connect(url, ip, opts)?;
        let mut req = [0u8; REQ_CAP];
        let req_len = build_request(url, method, body, &mut req)?;
        conn.write_data(&req[..req_len])?;
        send_body(&mut conn, body)?;
        let mut raw = [0u8; MAX_HEADER_BLOCK];
        let mut raw_len = 0usize;
        let mut head = RespHead::new();
        read_head(&mut conn, &mut raw, &mut raw_len, &mut head)?;
        let headers_out = opts.include || opts.head;
        if headers_out && !write_all(out_fd, &raw[..raw_len]) {
            return Err("write failed");
        }
        let redirect = matches!(head.status, 301 | 302 | 303 | 307 | 308);
        if opts.follow && redirect && head.has_location && matches!(body, PreparedBody::None) {
            conn.close();
            if redirects >= MAX_REDIRECTS {
                return Err("too many redirects");
            }
            redirects += 1;
            let mut location = [0u8; MAX_LOCATION];
            let loc_len = head.location_len;
            location[..loc_len].copy_from_slice(&head.location[..loc_len]);
            apply_redirect(url, &location[..loc_len])?;
            continue;
        }
        if !opts.head && head.status != 204 && head.status != 304 {
            read_body(&mut conn, &head, out_fd)?;
        }
        conn.close();
        return Ok(());
    }
}

fn prepare_body<'a>(raw: RequestBody<'a>) -> Result<(PreparedBody<'a>, Option<u64>), &'static str> {
    match raw {
        RequestBody::None => Ok((PreparedBody::None, None)),
        RequestBody::Data(d) => Ok((PreparedBody::Data(d), None)),
        RequestBody::File(path) => {
            let fd = open_cstr(path, O_RDONLY);
            if fd < 0 {
                return Err("cannot open upload file");
            }
            let size = lseek(fd as u64, 0, SEEK_END);
            if size < 0 || lseek(fd as u64, 0, SEEK_SET) != 0 {
                let _ = close(fd as u64);
                return Err("cannot size upload file");
            }
            let fd = fd as u64;
            Ok((
                PreparedBody::File {
                    fd,
                    size: size as u64,
                },
                Some(fd),
            ))
        }
    }
}

fn run(url: &mut Url, opts: &Opts) -> Result<(), &'static str> {
    let (body, upload_fd) = prepare_body(opts.body)?;
    let mut atomic: Option<(AtomicFile, &CStr)> = None;
    let out_fd = match opts.output {
        Some(path) => match AtomicFile::create(path) {
            Ok(af) => {
                let fd = af.fd();
                atomic = Some((af, path));
                fd
            }
            Err(_) => {
                if let Some(upload) = upload_fd {
                    let _ = close(upload);
                }
                return Err("cannot open output file");
            }
        },
        None => 1,
    };
    let mut res = fetch_all(url, opts, &body, out_fd);
    if let Some((af, path)) = atomic {
        if res.is_ok() {
            if af.commit(path).is_err() {
                res = Err("cannot close output file");
            }
        } else {
            af.abort();
        }
    }
    if let Some(upload) = upload_fd {
        if close(upload) != 0 && res.is_ok() {
            res = Err("cannot close upload file");
        }
    }
    res
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut output: Option<&CStr> = None;
    let mut include = false;
    let mut head = false;
    let mut follow = false;
    let mut silent = false;
    let mut nameserver = None;
    let mut cacert = None;
    let mut body = RequestBody::None;
    let mut url_arg: Option<&CStr> = None;
    let mut allow_opts = true;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) };
        let b = a.to_bytes();
        if allow_opts && b == b"--" {
            allow_opts = false;
            i += 1;
            continue;
        }
        if allow_opts && b.len() > 1 && b[0] == b'-' {
            match b {
                b"-i" => include = true,
                b"-I" => head = true,
                b"-L" => follow = true,
                b"-s" => silent = true,
                b"-h" | b"--help" => {
                    let _ = write_all(1, USAGE.as_bytes());
                    exit(0);
                }
                b"-o" => {
                    i += 1;
                    if i >= argc {
                        usage_error();
                    }
                    output = Some(unsafe { arg(argv, i) });
                }
                b"-n" => {
                    i += 1;
                    if i >= argc {
                        usage_error();
                    }
                    let s = unsafe { arg(argv, i) }.to_bytes();
                    match parse_server_arg(s) {
                        Some(v) => nameserver = Some(v),
                        None => usage_error(),
                    }
                }
                b"--cacert" => {
                    i += 1;
                    if i >= argc {
                        usage_error();
                    }
                    cacert = Some(unsafe { arg(argv, i) });
                }
                b"-T" => {
                    i += 1;
                    if i >= argc || !matches!(body, RequestBody::None) {
                        usage_error();
                    }
                    body = RequestBody::File(unsafe { arg(argv, i) });
                }
                b"-d" => {
                    i += 1;
                    if i >= argc || !matches!(body, RequestBody::None) {
                        usage_error();
                    }
                    body = RequestBody::Data(unsafe { arg(argv, i) }.to_bytes());
                }
                _ => usage_error(),
            }
        } else {
            if url_arg.is_some() {
                usage_error();
            }
            url_arg = Some(a);
        }
        i += 1;
    }
    let Some(url_c) = url_arg else {
        usage_error();
    };
    if !matches!(body, RequestBody::None) && (head || follow) {
        usage_error();
    }
    let mut url = Url::new();
    if let Err(msg) = parse_url_into(url_c.to_bytes(), &mut url) {
        if !silent {
            print_err(msg);
        }
        exit(1);
    }
    let opts = Opts {
        output,
        include,
        head,
        follow,
        nameserver,
        body,
        cacert,
    };
    match run(&mut url, &opts) {
        Ok(()) => exit(0),
        Err(msg) => {
            if !silent {
                print_err(msg);
            }
            exit(1);
        }
    }
}
