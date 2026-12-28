//! A minimal network stack: Ethernet II, ARP, IPv4 and UDP over the
//! virtio-net driver, plus UDP sockets for the syscall layer.
//!
//! Configuration starts at the QEMU slirp defaults (IP 10.0.2.15/24, gateway
//! 10.0.2.2; the MAC comes from the device) and can be changed by user-space
//! policy (`SYS_NET_CONFIG` 57, used by `netd dhcp`; an all-zero call marks
//! the interface unconfigured while a DHCP exchange runs). Off-subnet traffic
//! goes via the gateway. Datagrams addressed to our own IP or to 127.x.x.x
//! never reach the NIC: they are delivered to the local socket directly (so
//! the sockets work with no NIC at all, and only an off-host send needs one).
//! Broadcast destinations (255.255.255.255 and the configured subnet broadcast)
//! transmit to ff:ff:ff:ff:ff:ff without ARP and are also delivered locally to
//! sockets bound to the destination port; broadcast receive accepts both
//! addresses into the same per-port queue path.
//!
//! Receive path: the NIC is POLLED, never interrupt driven: `tick` runs from
//! the boot CPU's 100 Hz timer (under the BKL, also when it nests on the
//! kernel shell) and from `recvfrom` before it blocks, so a datagram is seen
//! within 10 ms (immediately for a call that finds it already queued).
//! Because that runs in interrupt context, NOTHING here allocates: the socket
//! table, every socket's receive queue (`RXQ` slots of one maximum datagram)
//! and the pending-ARP packet are static storage. A full queue drops the
//! datagram and counts it; nothing grows. An arriving datagram wakes the
//! process blocked on its socket (`process::wake_udp`).
//!
//! ARP: replies to requests for our IP, learns (ip, mac) from every ARP packet
//! addressed to us and from on-subnet IPv4 sources, and resolves the next hop
//! for a send with a request/retry (every 10 ticks, 5 tries). ONE packet may
//! wait for a resolution; a second one meanwhile is dropped and counted.
//!
//! IPv4: header checksum generated on TX (no options, DF set, TTL 64) and
//! verified on RX; fragments and bad checksums are dropped and counted. UDP:
//! checksum generated on TX, verified on RX when nonzero. ICMP: echo requests
//! (type 8/code 0) for our IP are answered with echo replies (type 0/code 0,
//! same id/seq/payload, recomputed checksum); echo replies match the pending
//! `SYS_PING` table (id/seq/ip/payload checked). Own-IP/127.x destinations are
//! looped back internally without touching the NIC. No ICMP errors/options.
//!
//! All state is protected by the BKL.

use crate::print;
use kcore::net::{be16, be32, csum_add, csum_fold, put16, put32, udp_sum};

const DEFAULT_IP: u32 = ip4(10, 0, 2, 15);
const DEFAULT_GATEWAY: u32 = ip4(10, 0, 2, 2);
const DEFAULT_NETMASK: u32 = ip4(255, 255, 255, 0);
const LIMITED_BROADCAST: u32 = 0xffff_ffff;

pub const MAX_SOCKETS: usize = 16;
/// Datagrams one socket queues before it drops.
pub const RXQ: usize = 8;
/// Largest UDP payload: 1500 (MTU) - 20 (IPv4) - 8 (UDP).
pub const MAX_DGRAM: usize = 1472;
const MAX_FRAME: usize = 1514;

const ETH_IP: u16 = 0x0800;
const ETH_ARP: u16 = 0x0806;
const BROADCAST_MAC: [u8; 6] = [0xff; 6];

const ARP_ENTRIES: usize = 4;
/// Ticks between ARP request retries, and how many tries.
const ARP_RETRY_TICKS: u64 = 10;
const ARP_TRIES: u8 = 5;

/// Ephemeral ports: 49152..=65535 (16384 of them).
const EPHEMERAL_BASE: u16 = 49152;
const EPHEMERAL_COUNT: u16 = 16384;

/// Pending ICMP echo requests (one outstanding ping per process).
pub const PING_SLOTS: usize = 4;
const PING_PAYLOAD: [u8; 8] = *b"basalt!!";

#[derive(Clone, Copy)]
struct PingSlot {
    used: bool,
    pid: u64,
    id: u16,
    seq: u16,
    ip: u32,
    sent_tick: u64,
    deadline: u64,
    done: bool,
    rtt_ticks: u64,
}

const EMPTY_PING: PingSlot = PingSlot {
    used: false,
    pid: 0,
    id: 0,
    seq: 0,
    ip: 0,
    sent_tick: 0,
    deadline: 0,
    done: false,
    rtt_ticks: 0,
};

/// Result of a `SYS_PING` step. `Pending` carries the fixed deadline tick so
/// the syscall can block in `Wait::Ping` and re-execute without resending.
pub enum PingOutcome {
    Reply(u64),
    Pending(u64),
    Timeout,
    Failed,
}

pub const fn ip4(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) << 24 | (b as u32) << 16 | (c as u32) << 8 | d as u32
}

#[derive(Clone, Copy)]
struct Slot {
    len: u16,
    src_port: u16,
    src_ip: u32,
    data: [u8; MAX_DGRAM],
}

struct Socket {
    used: bool,
    /// Bound port, 0 = not bound yet.
    port: u16,
    head: u8,
    count: u8,
    q: [Slot; RXQ],
}

#[derive(Clone, Copy)]
struct ArpEntry {
    ip: u32,
    mac: [u8; 6],
    valid: bool,
}

struct Pending {
    active: bool,
    hop: u32,
    len: usize,
    tries: u8,
    last: u64,
    frame: [u8; MAX_FRAME],
}

/// Counters (all drops are counted, none is silent). Read from a debugger or
/// a future shell command.
#[allow(dead_code)]
#[derive(Default)]
pub struct Stats {
    pub rx_frames: u64,
    pub rx_bad_ip: u64,
    pub rx_bad_csum: u64,
    pub rx_fragments: u64,
    pub rx_not_for_us: u64,
    pub rx_no_socket: u64,
    pub rx_queue_full: u64,
    pub rx_oversize: u64,
    pub rx_bad_src: u64,
    pub rx_port0: u64,
    pub rx_bad_udp_csum: u64,
    pub rx_bad_icmp: u64,
    pub rx_icmp_echo: u64,
    pub rx_icmp_reply: u64,
    pub rx_icmp_unmatched: u64,
    pub tx_frames: u64,
    pub tx_dropped: u64,
    pub tx_arp_dropped: u64,
}

pub(crate) struct Net {
    mac: [u8; 6],
    up: bool,
    /// Current interface address/netmask/gateway (host-order IPv4 numbers).
    ip: u32,
    mask: u32,
    gateway: u32,
    arp: [ArpEntry; ARP_ENTRIES],
    arp_next: usize,
    pending: Pending,
    ip_id: u16,
    /// Next ephemeral port, as an offset into the range.
    eph: u16,
    sockets: [Socket; MAX_SOCKETS],
    pings: [PingSlot; PING_SLOTS],
    ping_seq: u16,
    stats: Stats,
}

const EMPTY_SLOT: Slot = Slot {
    len: 0,
    src_port: 0,
    src_ip: 0,
    data: [0; MAX_DGRAM],
};
const EMPTY_SOCKET: Socket = Socket {
    used: false,
    port: 0,
    head: 0,
    count: 0,
    q: [EMPTY_SLOT; RXQ],
};

static mut NET: Net = Net {
    mac: [0; 6],
    up: false,
    ip: 0,
    mask: 0,
    gateway: 0,
    arp: [ArpEntry {
        ip: 0,
        mac: [0; 6],
        valid: false,
    }; ARP_ENTRIES],
    arp_next: 0,
    pending: Pending {
        active: false,
        hop: 0,
        len: 0,
        tries: 0,
        last: 0,
        frame: [0; MAX_FRAME],
    },
    // Every initializer is zero so the whole table stays in .bss.
    ip_id: 0,
    eph: 0,
    sockets: [EMPTY_SOCKET; MAX_SOCKETS],
    pings: [EMPTY_PING; PING_SLOTS],
    ping_seq: 0,
    stats: Stats {
        rx_frames: 0,
        rx_bad_ip: 0,
        rx_bad_csum: 0,
        rx_fragments: 0,
        rx_not_for_us: 0,
        rx_no_socket: 0,
        rx_queue_full: 0,
        rx_oversize: 0,
        rx_bad_src: 0,
        rx_port0: 0,
        rx_bad_udp_csum: 0,
        rx_bad_icmp: 0,
        rx_icmp_echo: 0,
        rx_icmp_reply: 0,
        rx_icmp_unmatched: 0,
        tx_frames: 0,
        tx_dropped: 0,
        tx_arp_dropped: 0,
    },
};

#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
fn net() -> &'static mut Net {
    crate::bkl::assert_held();
    // SAFETY: BKL held; callers keep the reference short and never nest it.
    unsafe { &mut *(&raw mut NET) }
}

/// Mutable access to the network state for sibling modules that run under the
/// BKL (TCP). Callers must not already hold a `&mut Net` borrow.
pub(crate) fn net_mut() -> &'static mut Net {
    net()
}

/// `(ip, netmask, gateway, nic_up)` for TCP route checks and checksums.
pub(crate) fn ip_config(n: &Net) -> (u32, u32, u32, bool) {
    (n.ip, n.mask, n.gateway, n.up)
}

/// Whether `ip` is the limited or configured-subnet broadcast address.
pub(crate) fn ip_is_broadcast(n: &Net, ip: u32) -> bool {
    is_broadcast(n, ip)
}

/// Whether `ip` is one of our local destinations: the configured interface
/// address or any 127.x.x.x loopback address (non-zero).
pub(crate) fn is_local_ip(n: &Net, ip: u32) -> bool {
    ip != 0 && (ip == n.ip || ip >> 24 == 127)
}

/// The configured interface IPv4 address in host order (0 when the
/// interface is unconfigured). Used by `SYS_GETSOCKNAME`.
pub fn local_ip() -> u32 {
    net().ip
}

/// The bound port of UDP socket slot `sock`, or `None` when the slot is not
/// an active socket. Unbound sockets report `Some(0)`.
pub fn socket_port(sock: usize) -> Option<u16> {
    let n = net();
    if sock >= MAX_SOCKETS || !n.sockets[sock].used {
        return None;
    }
    Some(n.sockets[sock].port)
}

/// The active NIC's MAC address, or `None` when no NIC came up (`NET=0`).
/// Runs under the BKL like every net path; no heap.
pub fn mac() -> Option<[u8; 6]> {
    let n = net();
    if n.up {
        Some(n.mac)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Boot
// ---------------------------------------------------------------------------

/// Scan PCI and bring up virtio-net if QEMU provided one (`NET=1`). Prints
/// the boot marker; with no device nothing is printed and the kernel is as
/// before (sockets still work for local delivery).
pub fn init() {
    // Keep NET's static initializer all-zero (so the whole table stays in
    // .bss) and install the default slirp configuration at runtime.
    {
        let n = net();
        n.ip = DEFAULT_IP;
        n.mask = DEFAULT_NETMASK;
        n.gateway = DEFAULT_GATEWAY;
    }
    crate::pci::scan();
    match crate::virtio_net::init() {
        None => {}
        Some(Ok(mac)) => {
            let n = net();
            n.mac = mac;
            n.up = true;
            print!(
                "[os] net: virtio-net {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ip 10.0.2.15\n",
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
            );
        }
        Some(Err(e)) => print!("[os] net: virtio-net init failed ({})\n", e),
    }
}

// ---------------------------------------------------------------------------
// ARP
// ---------------------------------------------------------------------------

fn arp_lookup(n: &Net, ip: u32) -> Option<[u8; 6]> {
    n.arp.iter().find(|e| e.valid && e.ip == ip).map(|e| e.mac)
}

fn arp_learn(n: &mut Net, ip: u32, mac: [u8; 6]) {
    if let Some(e) = n.arp.iter_mut().find(|e| e.valid && e.ip == ip) {
        e.mac = mac;
    } else {
        let i = n.arp_next;
        n.arp[i] = ArpEntry {
            ip,
            mac,
            valid: true,
        };
        n.arp_next = (i + 1) % ARP_ENTRIES;
    }
    // A packet waited for exactly this resolution: send it now.
    if n.pending.active && n.pending.hop == ip {
        n.pending.frame[0..6].copy_from_slice(&mac);
        n.pending.active = false;
        let len = n.pending.len;
        if crate::virtio_net::transmit(&n.pending.frame[..len]) {
            n.stats.tx_frames += 1;
        } else {
            n.stats.tx_dropped += 1;
        }
    }
}

/// Send an ARP packet: `op` 1 = request for `target_ip` (broadcast), 2 =
/// reply to `target_mac`.
fn send_arp(n: &mut Net, op: u16, target_mac: [u8; 6], target_ip: u32) {
    let mut f = [0u8; 60]; // padded to the Ethernet minimum
    let dst = if op == 1 { BROADCAST_MAC } else { target_mac };
    f[0..6].copy_from_slice(&dst);
    f[6..12].copy_from_slice(&n.mac);
    put16(&mut f, 12, ETH_ARP);
    put16(&mut f, 14, 1); // Ethernet
    put16(&mut f, 16, ETH_IP);
    f[18] = 6;
    f[19] = 4;
    put16(&mut f, 20, op);
    f[22..28].copy_from_slice(&n.mac);
    put32(&mut f, 28, n.ip);
    if op == 2 {
        f[32..38].copy_from_slice(&target_mac);
    }
    put32(&mut f, 38, target_ip);
    if crate::virtio_net::transmit(&f) {
        n.stats.tx_frames += 1;
    } else {
        n.stats.tx_dropped += 1;
    }
}

fn arp_in(n: &mut Net, f: &[u8]) {
    if f.len() < 42 || be16(f, 14) != 1 || be16(f, 16) != ETH_IP || f[18] != 6 || f[19] != 4 {
        return;
    }
    let op = be16(f, 20);
    let mut sha = [0u8; 6];
    sha.copy_from_slice(&f[22..28]);
    let spa = be32(f, 28);
    let tpa = be32(f, 38);
    if tpa != n.ip {
        return;
    }
    arp_learn(n, spa, sha);
    if op == 1 {
        send_arp(n, 2, sha, spa);
    }
}

// ---------------------------------------------------------------------------
// IPv4 / UDP receive
// ---------------------------------------------------------------------------

fn on_subnet(n: &Net, ip: u32) -> bool {
    n.mask != 0 && ip & n.mask == n.ip & n.mask
}

/// True for the limited broadcast or the configured subnet broadcast.
fn is_broadcast(n: &Net, ip: u32) -> bool {
    ip == LIMITED_BROADCAST || (n.mask != 0 && ip == (n.ip | !n.mask))
}

/// Frame handler for `virtio_net::poll`.
fn on_frame(f: &[u8]) {
    let n = net();
    n.stats.rx_frames += 1;
    if f.len() < 14 {
        return;
    }
    if f[0..6] != n.mac && f[0..6] != BROADCAST_MAC {
        n.stats.rx_not_for_us += 1;
        return;
    }
    match be16(f, 12) {
        ETH_ARP => arp_in(n, f),
        ETH_IP => ip_in(n, f),
        _ => {}
    }
}

fn ip_in(n: &mut Net, f: &[u8]) {
    if f.len() < 14 + 20 {
        n.stats.rx_bad_ip += 1;
        return;
    }
    let ip = &f[14..];
    let ihl = (ip[0] & 0xf) as usize * 4;
    let total = be16(ip, 2) as usize;
    if ip[0] >> 4 != 4 || ihl < 20 || total < ihl + 8 || total > ip.len() {
        n.stats.rx_bad_ip += 1;
        return;
    }
    if csum_fold(csum_add(0, &ip[..ihl])) != 0xffff {
        n.stats.rx_bad_csum += 1;
        return;
    }
    if be16(ip, 6) & 0x3fff != 0 {
        n.stats.rx_fragments += 1; // MF or a nonzero offset: no reassembly
        return;
    }
    let src = be32(ip, 12);
    let dst = be32(ip, 16);
    // Broadcast destinations are accepted into the normal per-port queue.
    // While the interface is unconfigured (netd DHCP bootstrap, own IP 0),
    // only broadcast destinations are accepted; the DHCP client sets the
    // BOOTP broadcast flag so slirp's OFFER/ACK replies arrive that way.
    if dst != n.ip && !is_broadcast(n, dst) {
        n.stats.rx_not_for_us += 1;
        return;
    }
    // A source that can never be a real peer: unspecified, ourselves (a
    // spoofed one would make `udpecho` answer itself through loopback
    // forever), loopback, multicast/broadcast/reserved (>= 224.0.0.0).
    if src == 0 || src == n.ip || src >> 24 == 127 || src >= 0xe000_0000 {
        n.stats.rx_bad_src += 1;
        return;
    }
    if on_subnet(n, src) {
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&f[6..12]);
        arp_learn(n, src, mac);
    }
    match ip[9] {
        1 => icmp_in(n, src, dst, &ip[ihl..total]),
        6 => crate::tcp::rx(n, src, dst, &ip[ihl..total]),
        17 => udp_in(n, src, dst, &ip[ihl..total]),
        _ => {}
    }
}

fn icmp_in(n: &mut Net, src: u32, dst: u32, icmp: &[u8]) {
    if icmp.len() < 8 || csum_fold(csum_add(0, icmp)) != 0xffff {
        n.stats.rx_bad_icmp += 1;
        return;
    }
    let ty = icmp[0];
    let code = icmp[1];
    if ty == 8 && code == 0 {
        if dst != n.ip && !is_broadcast(n, dst) {
            n.stats.rx_not_for_us += 1;
            return;
        }
        if icmp.len() > 1480 {
            n.stats.rx_oversize += 1;
            return;
        }
        let len = icmp.len();
        let mut rep = [0u8; 1480];
        rep[..len].copy_from_slice(icmp);
        rep[0] = 0;
        rep[1] = 0;
        put16(&mut rep, 2, 0);
        let c = !csum_fold(csum_add(0, &rep[..len]));
        put16(&mut rep, 2, c);
        let _ = ip_send(n, src, 1, &rep[..len]);
        n.stats.rx_icmp_echo += 1;
        return;
    }
    if ty == 0 && code == 0 {
        ping_handle_reply(n, src, icmp, crate::timer::ticks());
    }
}

fn ping_handle_reply(n: &mut Net, src: u32, icmp: &[u8], now: u64) {
    if icmp.len() != 16
        || icmp[0] != 0
        || icmp[1] != 0
        || csum_fold(csum_add(0, icmp)) != 0xffff
        || icmp[8..] != PING_PAYLOAD[..]
    {
        n.stats.rx_bad_icmp += 1;
        return;
    }
    let id = be16(icmp, 4);
    let seq = be16(icmp, 6);
    let mut hit = false;
    for p in n.pings.iter_mut() {
        if p.used && !p.done && p.ip == src && p.id == id && p.seq == seq {
            p.done = true;
            p.rtt_ticks = now.saturating_sub(p.sent_tick);
            hit = true;
            break;
        }
    }
    if hit {
        n.stats.rx_icmp_reply += 1;
        crate::process::wake_ping();
    } else {
        n.stats.rx_icmp_unmatched += 1;
    }
}

fn udp_in(n: &mut Net, src: u32, dst: u32, udp: &[u8]) {
    let ulen = be16(udp, 4) as usize;
    if ulen < 8 || ulen > udp.len() {
        n.stats.rx_bad_ip += 1;
        return;
    }
    let udp = &udp[..ulen];
    if be16(udp, 6) != 0 && udp_sum(src, dst, udp) != 0xffff {
        n.stats.rx_bad_udp_csum += 1;
        return;
    }
    let dport = be16(udp, 2);
    if dport == 0 {
        n.stats.rx_port0 += 1;
        return;
    }
    deliver(n, src, be16(udp, 0), dport, &udp[8..]);
}

/// Queue a datagram for the socket bound to `dport` and wake its receiver.
fn deliver(n: &mut Net, src_ip: u32, src_port: u16, dport: u16, data: &[u8]) {
    // Port 0 is "unbound", never a destination.
    let Some(i) = n
        .sockets
        .iter()
        .position(|s| s.used && dport != 0 && s.port == dport)
    else {
        n.stats.rx_no_socket += 1;
        return;
    };
    if data.len() > MAX_DGRAM {
        n.stats.rx_oversize += 1;
        return;
    }
    let s = &mut n.sockets[i];
    if s.count as usize == RXQ {
        n.stats.rx_queue_full += 1;
        return;
    }
    let tail = (s.head as usize + s.count as usize) % RXQ;
    let slot = &mut s.q[tail];
    slot.len = data.len() as u16;
    slot.src_port = src_port;
    slot.src_ip = src_ip;
    slot.data[..data.len()].copy_from_slice(data);
    s.count += 1;
    crate::process::wake_udp(i);
}

// ---------------------------------------------------------------------------
// UDP transmit
// ---------------------------------------------------------------------------

/// Transmit an already-built IPv4 frame through the ARP/broadcast path.
/// The destination MAC is filled in here; ARP-unresolved frames wait in the
/// single pending slot (UDP and TCP share it).
fn tx_ip_frame(n: &mut Net, f: &mut [u8; MAX_FRAME], len: usize, dst: u32) -> bool {
    if is_broadcast(n, dst) {
        f[0..6].copy_from_slice(&BROADCAST_MAC);
        if crate::virtio_net::transmit(&f[..len]) {
            n.stats.tx_frames += 1;
            return true;
        }
        n.stats.tx_dropped += 1;
        return false;
    }
    let hop = if on_subnet(n, dst) {
        dst
    } else if n.gateway != 0 {
        n.gateway
    } else {
        return false;
    };
    match arp_lookup(n, hop) {
        Some(m) => {
            f[0..6].copy_from_slice(&m);
            if crate::virtio_net::transmit(&f[..len]) {
                n.stats.tx_frames += 1;
                true
            } else {
                n.stats.tx_dropped += 1;
                false
            }
        }
        None => {
            if n.pending.active {
                n.stats.tx_arp_dropped += 1;
                return false;
            }
            n.pending.frame[..len].copy_from_slice(&f[..len]);
            n.pending.len = len;
            n.pending.hop = hop;
            n.pending.tries = 1;
            n.pending.last = crate::timer::ticks();
            n.pending.active = true;
            send_arp(n, 1, [0; 6], hop);
            true // accepted: sent when the ARP reply arrives
        }
    }
}

/// Build Ethernet + IPv4 around `payload` and transmit it.
pub(crate) fn ip_send(n: &mut Net, dst: u32, proto: u8, payload: &[u8]) -> bool {
    if payload.len() > 1500 - 20 {
        return false;
    }
    let mut f = [0u8; MAX_FRAME];
    f[6..12].copy_from_slice(&n.mac);
    put16(&mut f, 12, ETH_IP);
    let ip = 14;
    let total = 20 + payload.len();
    f[ip] = 0x45;
    f[ip + 1] = 0;
    put16(&mut f, ip + 2, total as u16);
    put16(&mut f, ip + 4, n.ip_id);
    n.ip_id = n.ip_id.wrapping_add(1);
    put16(&mut f, ip + 6, 0x4000); // DF
    f[ip + 8] = 64;
    f[ip + 9] = proto;
    put16(&mut f, ip + 10, 0);
    put32(&mut f, ip + 12, n.ip);
    put32(&mut f, ip + 16, dst);
    let c = !csum_fold(csum_add(0, &f[ip..ip + 20]));
    put16(&mut f, ip + 10, c);
    f[ip + 20..ip + 20 + payload.len()].copy_from_slice(payload);
    tx_ip_frame(n, &mut f, 14 + total, dst)
}

fn tx_udp(n: &mut Net, dst: u32, sport: u16, dport: u16, data: &[u8]) -> bool {
    if data.len() > MAX_DGRAM {
        return false;
    }
    let udp_len = 8 + data.len();
    let mut udp = [0u8; 8 + MAX_DGRAM];
    put16(&mut udp, 0, sport);
    put16(&mut udp, 2, dport);
    put16(&mut udp, 4, udp_len as u16);
    put16(&mut udp, 6, 0);
    udp[8..8 + data.len()].copy_from_slice(data);
    let mut c = !udp_sum(n.ip, dst, &udp[..udp_len]);
    if c == 0 {
        c = 0xffff;
    }
    put16(&mut udp, 6, c);
    ip_send(n, dst, 17, &udp[..udp_len])
}

// ---------------------------------------------------------------------------
// Polling hooks
// ---------------------------------------------------------------------------

/// Process everything the NIC has received. Never waits, never allocates.
pub fn rx_poll() {
    if !net().up {
        return;
    }
    crate::virtio_net::poll(on_frame);
}

/// Boot-CPU timer hook: receive, then drive the ARP retry timer and the TCP
/// retransmission/TIME_WAIT timers. TCP timers also run with no NIC so
/// loopback connections progress under NET=0.
pub fn tick() {
    if net().up {
        rx_poll();
    }
    let now = crate::timer::ticks();
    let n = net();
    if n.up && n.pending.active && now.wrapping_sub(n.pending.last) >= ARP_RETRY_TICKS {
        if n.pending.tries >= ARP_TRIES {
            n.pending.active = false;
            n.stats.tx_arp_dropped += 1;
        } else {
            n.pending.tries += 1;
            n.pending.last = now;
            let hop = n.pending.hop;
            send_arp(n, 1, [0; 6], hop);
        }
    }
    crate::tcp::tick(n, now);
}

// ---------------------------------------------------------------------------
// Socket API (used by the syscall layer)
// ---------------------------------------------------------------------------

/// A new unbound socket slot.
pub fn socket() -> Option<usize> {
    let n = net();
    let i = n.sockets.iter().position(|s| !s.used)?;
    let s = &mut n.sockets[i];
    s.used = true;
    s.port = 0;
    s.head = 0;
    s.count = 0;
    Some(i)
}

fn bad_ping_destination(n: &Net, ip: u32) -> bool {
    if ip == 0 || ip >= 0xe000_0000 || is_broadcast(n, ip) {
        return true;
    }
    if n.mask != 0 && on_subnet(n, ip) && ip & !n.mask == 0 {
        return true;
    }
    false
}

/// Abort any pending ping slot owned by `pid` (used when the syscall restarts
/// with an invalid output pointer; stale slots are also reclaimed lazily by
/// `pid_is_alive` in `ping`).
pub fn ping_abort(pid: u64) {
    let n = net();
    for p in n.pings.iter_mut() {
        if p.used && p.pid == pid {
            p.used = false;
        }
    }
}

/// One step of `SYS_PING`: on first call allocate a slot and send the
/// request (or synthesize a loopback reply); on restart after wake consume a
/// reply/timeout or block again without resending. `timeout_ms` is already
/// defaulted/clamped by the syscall layer.
pub fn ping(ip: u32, timeout_ms: u64, pid: u64) -> PingOutcome {
    let n = net();
    let now = crate::timer::ticks();
    if let Some(i) = n.pings.iter().position(|p| p.used && p.pid == pid) {
        let p = &mut n.pings[i];
        if p.done {
            let rtt = p.rtt_ticks.saturating_mul(1000) / crate::timer::HZ;
            p.used = false;
            return PingOutcome::Reply(rtt);
        }
        if now >= p.deadline {
            p.used = false;
            return PingOutcome::Timeout;
        }
        return PingOutcome::Pending(p.deadline);
    }
    if bad_ping_destination(n, ip) {
        return PingOutcome::Failed;
    }
    for p in n.pings.iter_mut() {
        if p.used && !crate::process::pid_is_alive(p.pid) {
            p.used = false;
        }
    }
    let Some(i) = n.pings.iter().position(|p| !p.used) else {
        return PingOutcome::Failed;
    };
    let ticks = timeout_ms
        .saturating_mul(crate::timer::HZ)
        .div_ceil(1000)
        .max(1);
    let seq = n.ping_seq;
    n.ping_seq = n.ping_seq.wrapping_add(1);
    let mut id = (pid & 0xffff) as u16;
    if id == 0 {
        id = 1;
    }
    let deadline = now.saturating_add(ticks);
    let local = is_local_ip(n, ip);
    n.pings[i] = PingSlot {
        used: true,
        pid,
        id,
        seq,
        ip,
        sent_tick: now,
        deadline,
        done: false,
        rtt_ticks: 0,
    };
    let mut req = [0u8; 16];
    req[0] = 8;
    req[1] = 0;
    put16(&mut req, 4, id);
    put16(&mut req, 6, seq);
    req[8..].copy_from_slice(&PING_PAYLOAD);
    let c = !csum_fold(csum_add(0, &req));
    put16(&mut req, 2, c);
    if local {
        let mut rep = req;
        rep[0] = 0;
        rep[1] = 0;
        put16(&mut rep, 2, 0);
        let c = !csum_fold(csum_add(0, &rep));
        put16(&mut rep, 2, c);
        ping_handle_reply(n, ip, &rep, now);
        let p = &mut n.pings[i];
        if p.done {
            let rtt = p.rtt_ticks.saturating_mul(1000) / crate::timer::HZ;
            p.used = false;
            return PingOutcome::Reply(rtt);
        }
        p.used = false;
        return PingOutcome::Failed;
    }
    if !n.up || !ip_send(n, ip, 1, &req) {
        n.pings[i].used = false;
        return PingOutcome::Failed;
    }
    PingOutcome::Pending(deadline)
}

/// Last reference to the socket's open file went away.
pub fn close(sock: usize) {
    let n = net();
    if sock < MAX_SOCKETS {
        n.sockets[sock].used = false;
        n.sockets[sock].port = 0;
        n.sockets[sock].count = 0;
    }
}

fn port_taken(n: &Net, port: u16) -> bool {
    n.sockets.iter().any(|s| s.used && s.port == port)
}

/// Bind to `port` (1..=65535). False for 0, an already bound socket or a port
/// another socket owns.
pub fn bind(sock: usize, port: u16) -> bool {
    let n = net();
    if port == 0 || sock >= MAX_SOCKETS || !n.sockets[sock].used || n.sockets[sock].port != 0 {
        return false;
    }
    if port_taken(n, port) {
        return false;
    }
    n.sockets[sock].port = port;
    true
}

/// Destinations `sendto` refuses up front: the unspecified address, multicast
/// and reserved ranges, and a configured subnet's network address. Broadcast
/// addresses (255.255.255.255 and the configured subnet broadcast) are
/// accepted and transmitted to ff:ff:ff:ff:ff:ff without ARP.
fn bad_destination(n: &Net, ip: u32) -> bool {
    if ip == 0 {
        return true;
    }
    if ip >= 0xe000_0000 && ip != LIMITED_BROADCAST {
        return true;
    }
    if n.mask != 0 && on_subnet(n, ip) && ip & !n.mask == 0 {
        return true;
    }
    false
}

/// Send one datagram (<= `MAX_DGRAM`). An unbound socket first gets an
/// ephemeral port. False when the datagram cannot be accepted: a refused
/// destination (`bad_destination`), no route (off-host with no NIC), a full
/// TX ring, or the ARP wait slot taken. A datagram accepted behind an
/// unresolved ARP lookup is still dropped later if nobody answers (UDP gives
/// no delivery report); that is counted in `tx_arp_dropped`.
pub fn sendto(sock: usize, ip: u32, port: u16, data: &[u8]) -> bool {
    if data.len() > MAX_DGRAM || sock >= MAX_SOCKETS || port == 0 {
        return false;
    }
    let n = net();
    if !n.sockets[sock].used || bad_destination(n, ip) {
        return false;
    }
    if n.sockets[sock].port == 0 {
        // Walk the ephemeral range from where the last send stopped.
        let mut found = false;
        for _ in 0..EPHEMERAL_COUNT {
            let p = EPHEMERAL_BASE + n.eph;
            n.eph = (n.eph + 1) % EPHEMERAL_COUNT;
            if !port_taken(n, p) {
                n.sockets[sock].port = p;
                found = true;
                break;
            }
        }
        if !found {
            return false;
        }
    }
    let sport = n.sockets[sock].port;
    if is_broadcast(n, ip) {
        // Broadcast is looped back to local sockets bound to the port even
        // with no NIC (NET=0); with a NIC it is also sent to ff:ff:... .
        deliver(n, n.ip, sport, port, data);
        if !n.up {
            return true;
        }
        return tx_udp(n, ip, sport, port, data);
    }
    if ip == n.ip || ip >> 24 == 127 {
        // Local delivery: the receiver sees the address it was sent to as
        // the source (127.0.0.1 stays 127.0.0.1).
        deliver(n, ip, sport, port, data);
        return true;
    }
    if !n.up {
        return false;
    }
    tx_udp(n, ip, sport, port, data)
}

/// A datagram is queued on `sock`.
pub fn recv_ready(sock: usize) -> bool {
    let n = net();
    sock < MAX_SOCKETS && n.sockets[sock].used && n.sockets[sock].count > 0
}

/// `SYS_POLL` readiness for UDP socket `sock`: readable when a datagram is
/// queued, writable whenever the socket exists (sendto never blocks).
pub fn poll_socket(sock: usize, events: i16) -> i16 {
    let n = net();
    if sock >= MAX_SOCKETS || !n.sockets[sock].used {
        return common::POLLNVAL;
    }
    let mut rev = 0i16;
    if events & common::POLLIN != 0 && n.sockets[sock].count > 0 {
        rev |= common::POLLIN;
    }
    if events & common::POLLOUT != 0 {
        rev |= common::POLLOUT;
    }
    rev
}

/// Whether an active `connect` to `ip:port` is allowed: the interface must be
/// configured and up, the destination a unicast host address, and a route
/// (same subnet or gateway) must exist. TCP loopback/self-connect is not
/// implemented in P13.
pub(crate) fn tcp_connect_allowed(n: &Net, ip: u32, port: u16) -> bool {
    if port == 0 || ip == 0 || ip >= 0xe000_0000 || is_broadcast(n, ip) {
        return false;
    }
    // Local loopback/own-IP destinations work without a NIC and bypass the
    // route/gateway checks; segments enter the local TCP input queue.
    if is_local_ip(n, ip) {
        return true;
    }
    if n.ip == 0 || !n.up {
        return false;
    }
    if n.mask != 0 && on_subnet(n, ip) && ip & !n.mask == 0 {
        return false;
    }
    on_subnet(n, ip) || n.gateway != 0
}

fn valid_mask(mask: u32) -> bool {
    let inv = !mask;
    inv & inv.wrapping_add(1) == 0
}

fn valid_host_ip(ip: u32) -> bool {
    ip != 0 && ip != LIMITED_BROADCAST && ip >> 24 != 0 && ip >> 24 != 127 && ip < 0xe000_0000
}

/// `SYS_NET_CONFIG` 57: set the interface address, netmask and gateway
/// (host-order IPv4 numbers as returned by `ip4`/`SockAddr.ip`). An all-zero
/// call (addr 0, mask 0, gateway 0) marks the interface unconfigured for the
/// DHCP bootstrap; otherwise the mask must be contiguous (/30 or broader), the
/// address a host address on that subnet, and the gateway 0 or a host address
/// on the same subnet. No pointers; invalid arguments leave the configuration
/// unchanged and return false.
pub fn configure(ip: u32, mask: u32, gateway: u32) -> bool {
    if !net_configure_valid(ip, mask, gateway) {
        return false;
    }
    let n = net();
    if n.ip != ip || n.mask != mask || n.gateway != gateway {
        n.ip = ip;
        n.mask = mask;
        n.gateway = gateway;
        n.pending.active = false;
        // Changing the interface invalidates every cached neighbor (and
        // forces a fresh ARP resolution of the gateway/reply path).
        n.arp = [ArpEntry {
            ip: 0,
            mac: [0; 6],
            valid: false,
        }; ARP_ENTRIES];
        n.arp_next = 0;
    }
    true
}

fn net_configure_valid(ip: u32, mask: u32, gateway: u32) -> bool {
    if ip == 0 {
        return mask == 0 && gateway == 0;
    }
    if !valid_host_ip(ip) || mask == 0 || !valid_mask(mask) {
        return false;
    }
    let host = ip & !mask;
    if host == 0 || host == !mask {
        return false; // subnet network or broadcast address
    }
    if gateway != 0 && (!valid_host_ip(gateway) || gateway == ip || gateway & mask != ip & mask) {
        return false;
    }
    true
}

/// Take the oldest queued datagram: (length, source ip, source port); the
/// payload goes to `out`.
pub fn recv(sock: usize, out: &mut [u8; MAX_DGRAM]) -> Option<(usize, u32, u16)> {
    let n = net();
    if sock >= MAX_SOCKETS || !n.sockets[sock].used {
        return None;
    }
    let s = &mut n.sockets[sock];
    if s.count == 0 {
        return None;
    }
    let slot = &s.q[s.head as usize];
    let len = slot.len as usize;
    out[..len].copy_from_slice(&slot.data[..len]);
    let r = (len, slot.src_ip, slot.src_port);
    s.head = ((s.head as usize + 1) % RXQ) as u8;
    s.count -= 1;
    Some(r)
}
