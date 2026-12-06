//! A minimal network stack: Ethernet II, ARP, IPv4 and UDP over the
//! virtio-net driver, plus UDP sockets for the syscall layer.
//!
//! Configuration is static (QEMU slirp defaults): IP 10.0.2.15/24, gateway
//! 10.0.2.2, the MAC comes from the device. Off-subnet traffic goes via the
//! gateway. Datagrams addressed to our own IP or to 127.x.x.x never reach the
//! NIC: they are delivered to the local socket directly (so the sockets work
//! with no NIC at all, and only an off-host send needs one).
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
//! checksum generated on TX, verified on RX when nonzero. No ICMP.
//!
//! All state is protected by the BKL.

use crate::print;

pub const OUR_IP: u32 = ip4(10, 0, 2, 15);
pub const GATEWAY: u32 = ip4(10, 0, 2, 2);
const NETMASK: u32 = ip4(255, 255, 255, 0);

pub const MAX_SOCKETS: usize = 8;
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
    pub tx_frames: u64,
    pub tx_dropped: u64,
    pub tx_arp_dropped: u64,
}

struct Net {
    mac: [u8; 6],
    up: bool,
    arp: [ArpEntry; ARP_ENTRIES],
    arp_next: usize,
    pending: Pending,
    ip_id: u16,
    /// Next ephemeral port, as an offset into the range.
    eph: u16,
    sockets: [Socket; MAX_SOCKETS],
    stats: Stats,
}

const EMPTY_SLOT: Slot = Slot { len: 0, src_port: 0, src_ip: 0, data: [0; MAX_DGRAM] };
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
    arp: [ArpEntry { ip: 0, mac: [0; 6], valid: false }; ARP_ENTRIES],
    arp_next: 0,
    pending: Pending { active: false, hop: 0, len: 0, tries: 0, last: 0, frame: [0; MAX_FRAME] },
    // Every initializer is zero so the whole table stays in .bss.
    ip_id: 0,
    eph: 0,
    sockets: [EMPTY_SOCKET; MAX_SOCKETS],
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
        tx_frames: 0,
        tx_dropped: 0,
        tx_arp_dropped: 0,
    },
};

fn net() -> &'static mut Net {
    crate::bkl::assert_held();
    // SAFETY: BKL held; callers keep the reference short and never nest it.
    unsafe { &mut *(&raw mut NET) }
}

// ---------------------------------------------------------------------------
// Boot
// ---------------------------------------------------------------------------

/// Scan PCI and bring up virtio-net if QEMU provided one (`NET=1`). Prints
/// the boot marker; with no device nothing is printed and the kernel is as
/// before (sockets still work for local delivery).
pub fn init() {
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
// Checksums and byte helpers
// ---------------------------------------------------------------------------

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}

fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}

/// Add `data` (big-endian 16-bit words, an odd last byte padded with 0) to a
/// ones'-complement running sum.
fn csum_add(mut sum: u32, data: &[u8]) -> u32 {
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    sum
}

fn csum_fold(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

/// UDP checksum over the pseudo header and `udp` (header + payload, with the
/// checksum field as it stands). A received datagram is valid when the result
/// is 0xffff; for a sent one the field is zero and the result complemented.
fn udp_sum(src: u32, dst: u32, udp: &[u8]) -> u16 {
    let mut s = 0u32;
    s += src >> 16;
    s += src & 0xffff;
    s += dst >> 16;
    s += dst & 0xffff;
    s += 17;
    s += udp.len() as u32;
    csum_fold(csum_add(s, udp))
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
        n.arp[i] = ArpEntry { ip, mac, valid: true };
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
    put32(&mut f, 28, OUR_IP);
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
    if tpa != OUR_IP {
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

fn on_subnet(ip: u32) -> bool {
    ip & NETMASK == OUR_IP & NETMASK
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
    if dst != OUR_IP {
        n.stats.rx_not_for_us += 1;
        return;
    }
    // A source that can never be a real peer: unspecified, ourselves (a
    // spoofed one would make `udpecho` answer itself through loopback
    // forever), loopback, multicast/broadcast/reserved (>= 224.0.0.0).
    if src == 0 || src == OUR_IP || src >> 24 == 127 || src >= 0xe000_0000 {
        n.stats.rx_bad_src += 1;
        return;
    }
    if on_subnet(src) {
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&f[6..12]);
        arp_learn(n, src, mac);
    }
    if ip[9] != 17 {
        return; // only UDP
    }
    udp_in(n, src, dst, &ip[ihl..total]);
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
    let Some(i) = n.sockets.iter().position(|s| s.used && dport != 0 && s.port == dport) else {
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

/// Build Ethernet + IPv4 + UDP into `f` (destination MAC left zero); the
/// frame length.
fn build_udp(n: &mut Net, f: &mut [u8; MAX_FRAME], dst: u32, sport: u16, dport: u16, data: &[u8]) -> usize {
    let udp_len = 8 + data.len();
    let total = 20 + udp_len;
    f[6..12].copy_from_slice(&n.mac);
    put16(f, 12, ETH_IP);
    let ip = 14;
    f[ip] = 0x45;
    f[ip + 1] = 0;
    put16(f, ip + 2, total as u16);
    put16(f, ip + 4, n.ip_id);
    n.ip_id = n.ip_id.wrapping_add(1);
    put16(f, ip + 6, 0x4000); // DF
    f[ip + 8] = 64;
    f[ip + 9] = 17;
    put16(f, ip + 10, 0);
    put32(f, ip + 12, OUR_IP);
    put32(f, ip + 16, dst);
    let c = !csum_fold(csum_add(0, &f[ip..ip + 20]));
    put16(f, ip + 10, c);
    let u = ip + 20;
    put16(f, u, sport);
    put16(f, u + 2, dport);
    put16(f, u + 4, udp_len as u16);
    put16(f, u + 6, 0);
    f[u + 8..u + 8 + data.len()].copy_from_slice(data);
    let mut c = !udp_sum(OUR_IP, dst, &f[u..u + udp_len]);
    if c == 0 {
        c = 0xffff;
    }
    put16(f, u + 6, c);
    14 + total
}

fn tx_udp(n: &mut Net, dst: u32, sport: u16, dport: u16, data: &[u8]) -> bool {
    let mut f = [0u8; MAX_FRAME];
    let len = build_udp(n, &mut f, dst, sport, dport, data);
    let hop = if on_subnet(dst) { dst } else { GATEWAY };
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

/// Boot-CPU timer hook: receive, then drive the ARP retry timer.
pub fn tick() {
    if !net().up {
        return;
    }
    rx_poll();
    let n = net();
    if n.pending.active {
        let now = crate::timer::ticks();
        if now.wrapping_sub(n.pending.last) >= ARP_RETRY_TICKS {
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
    }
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

/// Destinations `sendto` refuses up front: the limited broadcast and the
/// subnet's network/broadcast addresses (no broadcast support: nobody would
/// answer an ARP request for them and the single ARP wait slot would be
/// tied up for ~0.5 s).
fn bad_destination(ip: u32) -> bool {
    ip == 0xffff_ffff || (on_subnet(ip) && matches!(ip & 0xff, 0 | 0xff))
}

/// Send one datagram (<= `MAX_DGRAM`). An unbound socket first gets an
/// ephemeral port. False when the datagram cannot be accepted: a refused
/// destination (`bad_destination`), no route (off-host with no NIC), a full
/// TX ring, or the ARP wait slot taken. A datagram accepted behind an
/// unresolved ARP lookup is still dropped later if nobody answers (UDP gives
/// no delivery report); that is counted in `tx_arp_dropped`.
pub fn sendto(sock: usize, ip: u32, port: u16, data: &[u8]) -> bool {
    if data.len() > MAX_DGRAM || sock >= MAX_SOCKETS || port == 0 || bad_destination(ip) {
        return false;
    }
    let n = net();
    if !n.sockets[sock].used {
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
    if ip == OUR_IP || ip >> 24 == 127 {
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
#[allow(dead_code)]
pub fn recv_ready(sock: usize) -> bool {
    let n = net();
    sock < MAX_SOCKETS && n.sockets[sock].used && n.sockets[sock].count > 0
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
