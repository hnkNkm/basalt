//! User-space network policy daemon.
//!
//! Modes:
//! - `netd dhcp`: unconfigures the kernel interface (0.0.0.0), performs a real
//!   DHCP DISCOVER/OFFER/REQUEST/ACK exchange over UDP broadcast with QEMU
//!   slirp (10.0.2.2:67), parses the offered address/subnet/router/DNS and
//!   lease options (51/58/59), configures the kernel via `net_config`, and
//!   prints `netd: dhcp <ip>`, `netd: dhcp dns <ip>` and `netd: dhcp ok`. It
//!   writes the session config `/tmp/net.cfg` and the persistent root config
//!   `/NET.CFG` atomically through `/NET.TMP` + `rename`; write failures only
//!   warn. The DHCP chaddr/client-id (option 61) use the real NIC MAC from
//!   `net_mac` when available, falling back to a synthetic locally
//!   administered address when there is no NIC (`NET=0`).
//! - `netd load`: configures the kernel from `/NET.CFG` (fallback
//!   `/tmp/net.cfg`), printing `netd: load <ip>`, optional `netd: load dns
//!   <ip>`, and `netd: load ok`. Parses `ip`/`gw`/`mask`/`dns` and the
//!   optional `lease`/`t1`/`t2` lines. Missing/invalid configs exit 1
//!   without changing the current kernel configuration.
//! - `netd daemon [server_ip port]`: DHCP client daemon: loads a saved config
//!   when present, runs discovery when there is no lease, renews at T1 with a
//!   REQUEST carrying ciaddr, handles NAK/timeouts by restarting discovery
//!   with bounded backoff while keeping the old config, writes `/NET.CFG`
//!   atomically on every lease/renewal, and exits cleanly on SIGTERM/SIGINT
//!   (`netd: daemon start`, `netd: lease <ip> t1 <s> t2 <s>`, `netd: renew
//!   <ip> t1 <s> t2 <s>`, `netd: nak`, `netd: daemon exit`). An optional
//!   server_ip port` pair overrides the unicast renewal target for a known
//!   DHCP server (used by the host fake DHCP server tests); initial and
//!   post-NAK discovery always broadcast to 255.255.255.255:67.
//! - `netd mac`: print `netd: mac <xx:xx:xx:xx:xx:xx>` from `SYS_NET_MAC`,
//!   or `netd: mac none` when there is no NIC (`NET=0`).
//! - `netd dns <server_ip> <port> <name>`: sends a UDP DNS A query, parses the
//!   answer and prints `dns: ok <a.b.c.d>`.
//! - `netd wait_any`: answers one datagram via local loopback after proving
//!   both a `SYS_WAIT_ANY` socket timeout and readiness (`wait_any: sock`).
//!
//! All packet buffers are small stack arrays; no heap allocation.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use core::sync::atomic::{AtomicBool, Ordering};
use ulib::{
    arg, bind, close, dhcp_lease_timers, exit, hold_mark, ip4, net_config, net_mac, open_cstr,
    parse_ip4, parse_num, puts, read, recvfrom, rename, sendto, sigaction, sleep_ms, socket, sync,
    unlink, uptime_ms, wait_any, write_all, Line, SockAddr, WaitSpec, DHCP_DEFAULT_LEASE_SECS,
    MSG_DONTWAIT, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY, RENAME_REPLACE, SIGINT, SIGTERM,
    WAIT_ANY_SOCKET, WAIT_ANY_TIMEOUT,
};

const HELP: &str = "usage: netd <mode>\n\
  dhcp                     DHCP configure; write /tmp/net.cfg and /NET.CFG\n\
  load                     configure from /NET.CFG (fallback /tmp/net.cfg)\n\
  daemon [server port]     DHCP daemon: load/renew/NAK; optional unicast renew server\n\
  mac                      print the active NIC MAC (or none)\n\
  dns <ip> <port> <name>   UDP DNS A query\n\
  wait_any                 SYS_WAIT_ANY socket timeout/readiness check\n";

const DHCP_PORT: u16 = 68;
const DHCP_SERVER_PORT: u16 = 67;
const DHCP_PKT_LEN: usize = 300;
const DHCP_XID: u32 = 0x4261_7374;
/// Fallback locally-administered DHCP client hardware address used only when
/// `SYS_NET_MAC` reports no NIC (`NET=0`); real NICs use the device MAC for
/// both chaddr and option 61 (client-id = 1 + MAC).
const CLIENT_CHADDR_FALLBACK: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
const DAEMON_SLICE_MS: u64 = 100;
const DISCOVER_TIMEOUT_MS: u64 = 1000;
const RENEW_TIMEOUT_MS: u64 = 1000;
const RETRY_BACKOFF_MIN_MS: u64 = 1000;
const RETRY_BACKOFF_MAX_MS: u64 = 2000;

static STOP: AtomicBool = AtomicBool::new(false);

fn stop_requested() -> bool {
    STOP.load(Ordering::Relaxed)
}

extern "C" fn on_stop(_sig: u64) {
    STOP.store(true, Ordering::SeqCst);
}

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

/// Parsed `/NET.CFG` / `/tmp/net.cfg` contents.
#[derive(Clone, Copy, Default)]
struct NetCfg {
    ip: u32,
    gw: u32,
    mask: u32,
    dns: u32,
    lease: u32,
    t1: u32,
    t2: u32,
}

fn cfg_num(buf: &mut [u8], len: &mut usize, mut v: u32) -> bool {
    let mut digits = [0u8; 10];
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
    true
}

fn build_cfg(cfg: &NetCfg, buf: &mut [u8; 256], len: &mut usize) -> bool {
    let mut ok = cfg_append(buf, len, b"ip ") && cfg_ip(buf, len, cfg.ip);
    ok = ok && cfg_append(buf, len, b"\ngw ") && cfg_ip(buf, len, cfg.gw);
    ok = ok && cfg_append(buf, len, b"\nmask ") && cfg_ip(buf, len, cfg.mask);
    if cfg.dns != 0 {
        ok = ok && cfg_append(buf, len, b"\ndns ") && cfg_ip(buf, len, cfg.dns);
    }
    if cfg.lease != 0 {
        ok = ok && cfg_append(buf, len, b"\nlease ") && cfg_num(buf, len, cfg.lease);
        ok = ok && cfg_append(buf, len, b"\nt1 ") && cfg_num(buf, len, cfg.t1);
        ok = ok && cfg_append(buf, len, b"\nt2 ") && cfg_num(buf, len, cfg.t2);
    }
    ok && cfg_append(buf, len, b"\n")
}

/// Volatile session copy (`/tmp/net.cfg`, tmpfs): direct truncating write.
fn write_session_cfg(data: &[u8]) -> bool {
    let fd = open_cstr(c"/tmp/net.cfg", O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return false;
    }
    let wrote = write_all(fd as u64, data);
    let closed = close(fd as u64) == 0;
    wrote && closed
}

/// Persistent root config (`/NET.CFG`, FAT): write `/NET.TMP` (8.3 name),
/// close/commit, sync, rename-replace, sync. A failure removes the temp and
/// leaves the old `/NET.CFG` intact.
fn write_root_cfg_atomic(data: &[u8]) -> bool {
    let fd = open_cstr(c"/NET.TMP", O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return false;
    }
    let wrote = write_all(fd as u64, data);
    let closed = close(fd as u64) == 0;
    if !(wrote && closed) {
        let _ = unlink(c"/NET.TMP");
        let _ = sync();
        return false;
    }
    if sync() != 0 {
        let _ = unlink(c"/NET.TMP");
        let _ = sync();
        return false;
    }
    hold_mark("netd: temp-synced");
    if rename(c"/NET.TMP", c"/NET.CFG", RENAME_REPLACE) != 0 {
        let _ = unlink(c"/NET.TMP");
        let _ = sync();
        return false;
    }
    hold_mark("netd: renamed");
    sync() == 0
}

/// Write both config files; returns `(tmp_ok, root_ok)`.
fn write_net_cfg_all(cfg: &NetCfg) -> (bool, bool) {
    let mut buf = [0u8; 256];
    let mut len = 0usize;
    if !build_cfg(cfg, &mut buf, &mut len) {
        return (false, false);
    }
    let data = &buf[..len];
    (write_session_cfg(data), write_root_cfg_atomic(data))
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

fn parse_config(data: &[u8]) -> Result<NetCfg, &'static str> {
    let mut ip: Option<u32> = None;
    let mut gw: Option<u32> = None;
    let mut mask: Option<u32> = None;
    let mut dns: Option<u32> = None;
    let mut lease: Option<u32> = None;
    let mut t1: Option<u32> = None;
    let mut t2: Option<u32> = None;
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
                        return Err("load: invalid ip");
                    }
                    ip = Some(parse_ip4(value).ok_or("load: invalid ip")?);
                }
                b"gw" => {
                    if !rest_blank(line, i) {
                        return Err("load: invalid gw");
                    }
                    gw = Some(parse_ip4(value).ok_or("load: invalid gw")?);
                }
                b"mask" => {
                    if !rest_blank(line, i) {
                        return Err("load: invalid mask");
                    }
                    mask = Some(parse_ip4(value).ok_or("load: invalid mask")?);
                }
                b"dns" => {
                    // DNS is user-space policy for curl; optional port ignored.
                    if let Some(v) = parse_ip4(value) {
                        dns = Some(v);
                    }
                }
                b"lease" => {
                    if !rest_blank(line, i) {
                        return Err("load: invalid lease");
                    }
                    lease = Some(
                        parse_num(value, u32::MAX as u64).ok_or("load: invalid lease")? as u32,
                    );
                }
                b"t1" => {
                    if !rest_blank(line, i) {
                        return Err("load: invalid t1");
                    }
                    t1 = Some(parse_num(value, u32::MAX as u64).ok_or("load: invalid t1")? as u32);
                }
                b"t2" => {
                    if !rest_blank(line, i) {
                        return Err("load: invalid t2");
                    }
                    t2 = Some(parse_num(value, u32::MAX as u64).ok_or("load: invalid t2")? as u32);
                }
                _ => {}
            }
        }
        start = end + 1;
    }
    let ipv = ip.ok_or("load: missing ip")?;
    let gwv = gw.ok_or("load: missing gw")?;
    let maskv = mask.unwrap_or_else(|| ip4(255, 255, 255, 0));
    let leasev = lease.unwrap_or(0);
    let (t1v, t2v) = if leasev != 0 {
        dhcp_lease_timers(leasev, t1.unwrap_or(0), t2.unwrap_or(0))
    } else {
        (t1.unwrap_or(0), t2.unwrap_or(0))
    };
    Ok(NetCfg {
        ip: ipv,
        gw: gwv,
        mask: maskv,
        dns: dns.unwrap_or(0),
        lease: leasev,
        t1: t1v,
        t2: t2v,
    })
}

enum CfgSource {
    Ok(NetCfg),
    Missing,
    Invalid(&'static str),
}

fn load_config() -> CfgSource {
    let mut buf = [0u8; 512];
    let len = match read_cfg_file(c"/NET.CFG", &mut buf) {
        Some(n) => n,
        None => match read_cfg_file(c"/tmp/net.cfg", &mut buf) {
            Some(n) => n,
            None => return CfgSource::Missing,
        },
    };
    match parse_config(&buf[..len]) {
        Ok(cfg) => CfgSource::Ok(cfg),
        Err(msg) => CfgSource::Invalid(msg),
    }
}

fn cmd_load() -> ! {
    let cfg = match load_config() {
        CfgSource::Ok(c) => c,
        CfgSource::Missing => fail_msg("load: no config"),
        CfgSource::Invalid(msg) => fail_msg(msg),
    };
    if net_config(cfg.ip, cfg.mask, cfg.gw) != 0 {
        fail_msg("load: invalid config");
    }
    Line::new().str("netd: load ").ip(cfg.ip).str("\n").flush();
    if cfg.dns != 0 {
        Line::new()
            .str("netd: load dns ")
            .ip(cfg.dns)
            .str("\n")
            .flush();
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
    lease: u32,
    t1_opt: u32,
    t2_opt: u32,
}

fn client_hw() -> ([u8; 6], bool) {
    let mut mac = [0u8; 6];
    if net_mac(&mut mac) == 0 {
        (mac, true)
    } else {
        (CLIENT_CHADDR_FALLBACK, false)
    }
}

fn mac_hex(mac: &[u8; 6], out: &mut [u8; 17]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut i = 0usize;
    while i < 6 {
        if i != 0 {
            out[i * 3 - 1] = b':';
        }
        out[i * 3] = HEX[(mac[i] >> 4) as usize];
        out[i * 3 + 1] = HEX[(mac[i] & 0xf) as usize];
        i += 1;
    }
}

fn print_mac_line(mac: Option<&[u8; 6]>) {
    let mut line = Line::new();
    line.str("netd: mac ");
    match mac {
        Some(m) => {
            let mut h = [0u8; 17];
            mac_hex(m, &mut h);
            line.bytes(&h);
        }
        None => {
            line.str("none");
        }
    }
    line.str("\n").flush();
}

fn cmd_mac() -> ! {
    let mut mac = [0u8; 6];
    if net_mac(&mut mac) == 0 {
        print_mac_line(Some(&mac));
    } else {
        print_mac_line(None);
    }
    exit(0)
}

#[allow(clippy::too_many_arguments)]
fn build_dhcp(
    msg_type: u8,
    client: &[u8; 6],
    broadcast: bool,
    ciaddr: u32,
    requested_ip: u32,
    server_id: u32,
    out: &mut [u8; DHCP_PKT_LEN],
) {
    out.fill(0);
    out[0] = 1; // BOOTREQUEST
    out[1] = 1; // Ethernet
    out[2] = 6; // hardware address length
    put32(out, 4, DHCP_XID);
    put16(out, 10, if broadcast { 0x8000 } else { 0 });
    put32(out, 12, ciaddr);
    out[28..34].copy_from_slice(client);
    out[236..240].copy_from_slice(&[99, 130, 83, 99]);
    let mut o = 240;
    out[o] = 53;
    out[o + 1] = 1;
    out[o + 2] = msg_type;
    o += 3;
    if requested_ip != 0 {
        out[o] = 50;
        out[o + 1] = 4;
        put32(out, o + 2, requested_ip);
        o += 6;
    }
    if server_id != 0 {
        out[o] = 54;
        out[o + 1] = 4;
        put32(out, o + 2, server_id);
        o += 6;
    }
    out[o] = 61;
    out[o + 1] = 7;
    out[o + 2] = 1;
    out[o + 3..o + 9].copy_from_slice(client);
    o += 9;
    out[o] = 55;
    out[o + 1] = 6;
    out[o + 2] = 1; // subnet mask
    out[o + 3] = 3; // router
    out[o + 4] = 6; // DNS
    out[o + 5] = 51; // lease time
    out[o + 6] = 58; // T1
    out[o + 7] = 59; // T2
    o += 9;
    out[o] = 255;
}

fn build_request(offer: &Lease, client: &[u8; 6], out: &mut [u8; DHCP_PKT_LEN]) {
    build_dhcp(3, client, true, 0, offer.yiaddr, offer.server_id, out);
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
        lease: 0,
        t1_opt: 0,
        t2_opt: 0,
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
            51 if len >= 4 => le.lease = get32(v, 0),
            54 if len >= 4 => le.server_id = get32(v, 0),
            58 if len >= 4 => le.t1_opt = get32(v, 0),
            59 if len >= 4 => le.t2_opt = get32(v, 0),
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

fn recv_dhcp_once(fd: u64, timeout_ms: u64) -> Option<(Lease, u32)> {
    let deadline = uptime_ms().saturating_add(timeout_ms);
    let mut buf = [0u8; 600];
    loop {
        if stop_requested() {
            return None;
        }
        let now = uptime_ms();
        if now >= deadline {
            return None;
        }
        let slice = (deadline - now).min(DAEMON_SLICE_MS);
        let spec = [WaitSpec {
            kind: WAIT_ANY_SOCKET,
            id: fd,
        }];
        if wait_any(&spec, slice) != 0 {
            continue;
        }
        let mut from = SockAddr {
            ip: 0,
            port: 0,
            flags: MSG_DONTWAIT,
        };
        loop {
            let n = recvfrom(fd, &mut buf, &mut from);
            if n < 0 {
                break;
            }
            if n >= 240 {
                if let Some(le) = parse_dhcp(&buf[..n as usize]) {
                    let reply_type = le.msg_type == 2 || le.msg_type == 5 || le.msg_type == 6;
                    if reply_type && (le.msg_type == 6 || le.yiaddr != 0) {
                        return Some((le, from.ip));
                    }
                }
            }
        }
    }
}

enum Reply {
    Lease(Lease, u32),
    Nak,
    Timeout,
}

fn recv_reply(fd: u64, want_type: u8, timeout_ms: u64) -> Reply {
    let deadline = uptime_ms().saturating_add(timeout_ms);
    loop {
        if stop_requested() {
            return Reply::Timeout;
        }
        let now = uptime_ms();
        if now >= deadline {
            return Reply::Timeout;
        }
        match recv_dhcp_once(fd, deadline - now) {
            Some((le, _)) if le.msg_type == 6 => return Reply::Nak,
            Some((le, src)) if le.msg_type == want_type => return Reply::Lease(le, src),
            Some(_) => {}
            None => return Reply::Timeout,
        }
    }
}

fn lease_cfg(
    ack: &Lease,
    offer: Option<&Lease>,
    prev: Option<&NetCfg>,
    ciaddr: u32,
) -> Option<NetCfg> {
    let base = prev.copied().unwrap_or_default();
    let ip = if ack.yiaddr != 0 { ack.yiaddr } else { ciaddr };
    let (off_mask, off_gw, off_dns) = match offer {
        Some(o) => (o.mask, o.router, o.dns),
        None => (0, 0, 0),
    };
    let mask = if ack.mask != 0 {
        ack.mask
    } else if off_mask != 0 {
        off_mask
    } else {
        base.mask
    };
    let gw = if ack.router != 0 {
        ack.router
    } else if off_gw != 0 {
        off_gw
    } else {
        base.gw
    };
    let dns = if ack.dns != 0 {
        ack.dns
    } else if off_dns != 0 {
        off_dns
    } else {
        base.dns
    };
    if ip == 0 || mask == 0 || gw == 0 {
        return None;
    }
    let (lease, t1, t2) = if ack.lease == 0 && ack.t1_opt == 0 && ack.t2_opt == 0 && base.lease != 0
    {
        (base.lease, base.t1, base.t2)
    } else {
        let lease = if ack.lease != 0 {
            ack.lease
        } else if let Some(o) = offer {
            if o.lease != 0 {
                o.lease
            } else {
                DHCP_DEFAULT_LEASE_SECS
            }
        } else {
            DHCP_DEFAULT_LEASE_SECS
        };
        let t1_opt = if ack.t1_opt != 0 {
            ack.t1_opt
        } else {
            offer.map_or(0, |o| o.t1_opt)
        };
        let t2_opt = if ack.t2_opt != 0 {
            ack.t2_opt
        } else {
            offer.map_or(0, |o| o.t2_opt)
        };
        let (t1, t2) = dhcp_lease_timers(lease, t1_opt, t2_opt);
        (lease, t1, t2)
    };
    Some(NetCfg {
        ip,
        gw,
        mask,
        dns,
        lease,
        t1,
        t2,
    })
}

fn server_from(ack: &Lease, offer: Option<&Lease>, prev: u32, src: u32) -> u32 {
    if ack.server_id != 0 {
        ack.server_id
    } else if let Some(o) = offer {
        if o.server_id != 0 {
            o.server_id
        } else if src != 0 {
            src
        } else {
            prev
        }
    } else if src != 0 {
        src
    } else {
        prev
    }
}

fn cmd_dhcp() -> ! {
    let fd = socket();
    if fd < 0 || bind(fd as u64, DHCP_PORT) != 0 {
        fail("dhcp", 1);
    }
    if net_config(0, 0, 0) != 0 {
        fail("dhcp", 2);
    }
    let (client, _have_mac) = client_hw();
    let to = SockAddr {
        ip: 0xffff_ffff,
        port: DHCP_SERVER_PORT,
        flags: 0,
    };
    let mut offer_opt = None;
    for _ in 0..4 {
        let mut pkt = [0u8; DHCP_PKT_LEN];
        build_dhcp(1, &client, true, 0, 0, 0, &mut pkt);
        if sendto(fd as u64, &pkt, &to) != DHCP_PKT_LEN as i64 {
            fail("dhcp", 3);
        }
        match recv_reply(fd as u64, 2, DISCOVER_TIMEOUT_MS) {
            Reply::Lease(le, src) => {
                offer_opt = Some((le, src));
                break;
            }
            Reply::Nak | Reply::Timeout => {}
        }
    }
    let Some((offer, offer_src)) = offer_opt else {
        fail("dhcp", 4);
    };
    // The server identifier option is preferred; fall back to the source IP of
    // the OFFER (both are real values from the exchange, not hardcoded).
    let server_id = server_from(&offer, None, 0, offer_src);
    let offer = Lease { server_id, ..offer };
    let mut req = [0u8; DHCP_PKT_LEN];
    build_request(&offer, &client, &mut req);
    let mut ack_opt = None;
    for _ in 0..4 {
        if sendto(fd as u64, &req, &to) != DHCP_PKT_LEN as i64 {
            fail("dhcp", 5);
        }
        match recv_reply(fd as u64, 5, DISCOVER_TIMEOUT_MS) {
            Reply::Lease(le, _) => {
                ack_opt = Some(le);
                break;
            }
            Reply::Nak => fail("dhcp", 6),
            Reply::Timeout => {}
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
    let lease = if ack.lease != 0 {
        ack.lease
    } else if offer.lease != 0 {
        offer.lease
    } else {
        DHCP_DEFAULT_LEASE_SECS
    };
    let t1_opt = if ack.t1_opt != 0 {
        ack.t1_opt
    } else {
        offer.t1_opt
    };
    let t2_opt = if ack.t2_opt != 0 {
        ack.t2_opt
    } else {
        offer.t2_opt
    };
    let (t1, t2) = dhcp_lease_timers(lease, t1_opt, t2_opt);
    let cfg = NetCfg {
        ip: ack.yiaddr,
        gw: router,
        mask,
        dns,
        lease,
        t1,
        t2,
    };
    let _ = close(fd as u64);
    let (tmp_ok, root_ok) = write_net_cfg_all(&cfg);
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

enum DiscoverOutcome {
    Leased(NetCfg, u32),
    Nak,
    Timeout,
    Stopped,
}

enum RenewOutcome {
    Renewed(NetCfg, u32),
    Nak,
    Timeout,
    Stopped,
}

fn discovery_target(_override_srv: Option<(u32, u16)>) -> (u32, u16, bool) {
    // DHCP INIT state always broadcasts; the optional CLI override is only
    // for unicast renewal requests.
    (0xffff_ffff, DHCP_SERVER_PORT, true)
}

fn renew_target(override_srv: Option<(u32, u16)>, server_id: u32) -> (u32, u16, bool) {
    if let Some((ip, port)) = override_srv {
        (ip, port, false)
    } else if server_id != 0 {
        (server_id, DHCP_SERVER_PORT, false)
    } else {
        (0xffff_ffff, DHCP_SERVER_PORT, true)
    }
}

fn log_cfg_result(tmp_ok: bool, root_ok: bool) {
    if !tmp_ok {
        puts("netd: daemon warn: /tmp/net.cfg\n");
    }
    if !root_ok {
        puts("netd: daemon warn: /NET.CFG\n");
    }
}

fn log_lease(kind: &str, cfg: &NetCfg) {
    Line::new()
        .str("netd: ")
        .str(kind)
        .str(" ")
        .ip(cfg.ip)
        .str(" t1 ")
        .num(cfg.t1 as u64)
        .str(" t2 ")
        .num(cfg.t2 as u64)
        .str("\n")
        .flush();
}

fn sleep_until(deadline_ms: u64) -> bool {
    loop {
        if stop_requested() {
            return true;
        }
        let now = uptime_ms();
        if now >= deadline_ms {
            return false;
        }
        let d = (deadline_ms - now).min(DAEMON_SLICE_MS);
        let _ = sleep_ms(d);
    }
}

fn daemon_discover_attempt(
    fd: u64,
    client: &[u8; 6],
    override_srv: Option<(u32, u16)>,
    prev: Option<&NetCfg>,
    server_id: u32,
) -> DiscoverOutcome {
    let (dip, dport, bcast) = discovery_target(override_srv);
    let to = SockAddr {
        ip: dip,
        port: dport,
        flags: 0,
    };
    let mut pkt = [0u8; DHCP_PKT_LEN];
    build_dhcp(1, client, bcast, 0, 0, 0, &mut pkt);
    if sendto(fd, &pkt, &to) != DHCP_PKT_LEN as i64 {
        return if stop_requested() {
            DiscoverOutcome::Stopped
        } else {
            DiscoverOutcome::Timeout
        };
    }
    let (offer_le, offer_src) = match recv_reply(fd, 2, DISCOVER_TIMEOUT_MS) {
        Reply::Lease(le, src) => (le, src),
        Reply::Nak => {
            puts("netd: nak\n");
            return DiscoverOutcome::Nak;
        }
        Reply::Timeout => {
            return if stop_requested() {
                DiscoverOutcome::Stopped
            } else {
                DiscoverOutcome::Timeout
            }
        }
    };
    let sid = server_from(&offer_le, None, server_id, offer_src);
    let mut offer = offer_le;
    offer.server_id = sid;
    let mut req = [0u8; DHCP_PKT_LEN];
    build_dhcp(3, client, bcast, 0, offer.yiaddr, sid, &mut req);
    if sendto(fd, &req, &to) != DHCP_PKT_LEN as i64 {
        return if stop_requested() {
            DiscoverOutcome::Stopped
        } else {
            DiscoverOutcome::Timeout
        };
    }
    match recv_reply(fd, 5, DISCOVER_TIMEOUT_MS) {
        Reply::Lease(ack, src) => {
            let Some(newcfg) = lease_cfg(&ack, Some(&offer), prev, 0) else {
                puts("netd: daemon warn: invalid ACK\n");
                return DiscoverOutcome::Timeout;
            };
            if net_config(newcfg.ip, newcfg.mask, newcfg.gw) != 0 {
                puts("netd: daemon warn: config apply\n");
                return DiscoverOutcome::Timeout;
            }
            let (tmp_ok, root_ok) = write_net_cfg_all(&newcfg);
            log_cfg_result(tmp_ok, root_ok);
            log_lease("lease", &newcfg);
            let new_sid = server_from(&ack, Some(&offer), server_id, src);
            DiscoverOutcome::Leased(newcfg, new_sid)
        }
        Reply::Nak => {
            puts("netd: nak\n");
            DiscoverOutcome::Nak
        }
        Reply::Timeout => {
            if stop_requested() {
                DiscoverOutcome::Stopped
            } else {
                DiscoverOutcome::Timeout
            }
        }
    }
}

fn daemon_renew_attempt(
    fd: u64,
    cfg: &NetCfg,
    client: &[u8; 6],
    override_srv: Option<(u32, u16)>,
    server_id: u32,
) -> RenewOutcome {
    let (dip, dport, bcast) = renew_target(override_srv, server_id);
    let to = SockAddr {
        ip: dip,
        port: dport,
        flags: 0,
    };
    let mut pkt = [0u8; DHCP_PKT_LEN];
    build_dhcp(3, client, bcast, cfg.ip, 0, 0, &mut pkt);
    if sendto(fd, &pkt, &to) != DHCP_PKT_LEN as i64 {
        return if stop_requested() {
            RenewOutcome::Stopped
        } else {
            RenewOutcome::Timeout
        };
    }
    match recv_reply(fd, 5, RENEW_TIMEOUT_MS) {
        Reply::Lease(ack, src) => {
            let Some(newcfg) = lease_cfg(&ack, None, Some(cfg), cfg.ip) else {
                puts("netd: daemon warn: invalid ACK\n");
                return RenewOutcome::Timeout;
            };
            if net_config(newcfg.ip, newcfg.mask, newcfg.gw) != 0 {
                puts("netd: daemon warn: config apply\n");
                return RenewOutcome::Timeout;
            }
            let (tmp_ok, root_ok) = write_net_cfg_all(&newcfg);
            log_cfg_result(tmp_ok, root_ok);
            log_lease("renew", &newcfg);
            let new_sid = server_from(&ack, None, server_id, src);
            RenewOutcome::Renewed(newcfg, new_sid)
        }
        Reply::Nak => {
            puts("netd: nak\n");
            RenewOutcome::Nak
        }
        Reply::Timeout => {
            if stop_requested() {
                RenewOutcome::Stopped
            } else {
                RenewOutcome::Timeout
            }
        }
    }
}

fn cmd_daemon(argc: usize, argv: *const *const c_char) -> ! {
    let mut override_srv: Option<(u32, u16)> = None;
    if argc == 4 {
        let Some(ip) = parse_ip4(unsafe { arg(argv, 2) }.to_bytes()) else {
            fail_msg("usage: netd daemon [server_ip port]");
        };
        let Some(port) = parse_num(unsafe { arg(argv, 3) }.to_bytes(), 65535) else {
            fail_msg("usage: netd daemon [server_ip port]");
        };
        if port == 0 {
            fail_msg("usage: netd daemon [server_ip port]");
        }
        override_srv = Some((ip, port as u16));
    } else if argc != 2 {
        fail_msg("usage: netd daemon [server_ip port]");
    }
    let _ = sigaction(SIGTERM, on_stop);
    let _ = sigaction(SIGINT, on_stop);
    puts("netd: daemon start\n");
    let (client, have_mac) = client_hw();
    if have_mac {
        print_mac_line(Some(&client));
    } else {
        print_mac_line(None);
    }
    let fd = socket();
    if fd < 0 || bind(fd as u64, DHCP_PORT) != 0 {
        puts("netd: daemon FAIL 1\n");
        exit(1)
    }
    let fd = fd as u64;
    let mut current: Option<NetCfg> = None;
    let mut server_id = 0u32;
    match load_config() {
        CfgSource::Ok(cfg) => {
            if net_config(cfg.ip, cfg.mask, cfg.gw) == 0 {
                Line::new()
                    .str("netd: daemon load ")
                    .ip(cfg.ip)
                    .str("\n")
                    .flush();
                current = Some(cfg);
            } else {
                puts("netd: daemon config invalid\n");
            }
        }
        CfgSource::Invalid(msg) => {
            puts("netd: daemon config error: ");
            puts(msg);
            puts("\n");
        }
        CfgSource::Missing => {}
    }
    if current.is_none() && net_config(0, 0, 0) != 0 {
        puts("netd: daemon FAIL 2\n");
        exit(1)
    }
    let mut must_discover = match current {
        Some(cfg) => cfg.lease == 0 || cfg.t1 == 0,
        None => true,
    };
    let mut unconfigured = current.is_none();
    let mut backoff_ms = RETRY_BACKOFF_MIN_MS;
    while !stop_requested() {
        if !must_discover {
            if let Some(cfg) = current {
                let base = uptime_ms();
                let t1_ms = (cfg.t1 as u64).saturating_mul(1000);
                let t2_ms = (cfg.t2 as u64).saturating_mul(1000);
                if sleep_until(base.saturating_add(t1_ms)) {
                    break;
                }
                let renew_window = t2_ms.saturating_sub(t1_ms).max(RENEW_TIMEOUT_MS);
                let deadline = base.saturating_add(t1_ms).saturating_add(renew_window);
                let mut renewed = false;
                let mut nak = false;
                while !stop_requested() && uptime_ms() < deadline && !renewed && !nak {
                    match daemon_renew_attempt(fd, &cfg, &client, override_srv, server_id) {
                        RenewOutcome::Renewed(newcfg, new_sid) => {
                            current = Some(newcfg);
                            server_id = new_sid;
                            backoff_ms = RETRY_BACKOFF_MIN_MS;
                            renewed = true;
                        }
                        RenewOutcome::Nak => nak = true,
                        RenewOutcome::Timeout => {}
                        RenewOutcome::Stopped => break,
                    }
                }
                if stop_requested() {
                    break;
                }
                if renewed {
                    continue;
                }
                must_discover = true;
                if !nak {
                    puts("netd: lease expired\n");
                }
                if sleep_until(uptime_ms().saturating_add(backoff_ms)) {
                    break;
                }
                backoff_ms = (backoff_ms.saturating_mul(2)).min(RETRY_BACKOFF_MAX_MS);
            } else {
                must_discover = true;
            }
        }
        // Discovery phase: one attempt per outer iteration, with backoff.
        // DHCP DISCOVER is sent from 0.0.0.0 (INIT state), so drop the
        // interface address first when one was still loaded; a failed
        // discovery keeps the old /NET.CFG on disk untouched and retries.
        if !unconfigured && net_config(0, 0, 0) == 0 {
            unconfigured = true;
        }
        match daemon_discover_attempt(fd, &client, override_srv, current.as_ref(), server_id) {
            DiscoverOutcome::Leased(cfg, sid) => {
                current = Some(cfg);
                server_id = sid;
                must_discover = false;
                unconfigured = false;
                backoff_ms = RETRY_BACKOFF_MIN_MS;
                continue;
            }
            DiscoverOutcome::Stopped => break,
            DiscoverOutcome::Nak => {}
            DiscoverOutcome::Timeout => {
                puts("netd: daemon dhcp timeout\n");
            }
        }
        if stop_requested() {
            break;
        }
        if sleep_until(uptime_ms().saturating_add(backoff_ms)) {
            break;
        }
        backoff_ms = (backoff_ms.saturating_mul(2)).min(RETRY_BACKOFF_MAX_MS);
    }
    let _ = close(fd);
    puts("netd: daemon exit\n");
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
        fail_msg("usage: netd dhcp | netd load | netd daemon [server port] | netd mac | netd dns <ip> <port> <name> | netd wait_any");
    }
    let mode = unsafe { arg(argv, 1) }.to_bytes();
    if mode == b"--help" || mode == b"-h" {
        let _ = puts(HELP);
        exit(0);
    } else if mode == b"dhcp" {
        cmd_dhcp();
    } else if mode == b"load" {
        cmd_load();
    } else if mode == b"daemon" {
        cmd_daemon(argc, argv);
    } else if mode == b"mac" {
        cmd_mac();
    } else if mode == b"dns" {
        cmd_dns(argc, argv);
    } else if mode == b"wait_any" {
        cmd_wait_any();
    } else {
        fail_msg("unknown mode");
    }
}
