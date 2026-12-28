//! Minimal TCP (P13): STREAM sockets, listen/accept, retransmission, graceful
//! FIN/RST handling and TIME_WAIT. All state is a fixed static table in .bss;
//! no heap, allocation or locks on RX/TX/timer paths (BKL only).
//!
//! Subset: MSS option only (advertised 1460, peer MSS parsed), no window
//! scale/timestamps/SACK, in-order delivery only (out-of-order/duplicates are
//! dropped and ACKed with rcv_nxt), stop-and-wait data transmission limited
//! to min(peer MSS, peer window, 1460), deterministic ISN counter, TIME_WAIT
//! 750 ms, and a small static local loopback queue (4 x 1480 B) for
//! connections to our own IP or 127.x (works with no NIC).
//!
//! Retransmission uses a per-connection RFC 6298-style SRTT/RTTVAR estimator
//! (`kcore::net::RttState`, 1/8-tick fixed point, initial RTO 300 ms, clamped
//! to 100 ms..4 s). Samples come from SYN/SYN-ACK/data/FIN acknowledgements;
//! retransmitted segments clear the sample (Karn), and retransmission timeouts
//! double per attempt up to the 4 s cap with 3 retransmissions total. No new
//! heap, lock or ABI.

use crate::fd::Io;
use crate::net::Net;
use crate::process::Wait;
use kcore::net::{be16, be32, put16, put32, tcp_backoff_ticks, tcp_sum, RttState};

pub const MAX_TCP_CONNS: usize = 16;
pub const MAX_TCP_LISTENERS: usize = 4;
pub const TCP_BUF_CAP: usize = 4096;
const TCP_RX_CAP: usize = TCP_BUF_CAP;
const TCP_TX_CAP: usize = TCP_BUF_CAP;
const TCP_MSS: u16 = 1460;
const TCP_SEG_MAX: usize = 1480;
const LB_SLOTS: usize = 4;
const TCP_DEFAULT_PEER_MSS: u16 = 536;
const TCP_MAX_BACKLOG: u8 = 8;
const MAX_RETRIES: u8 = 3; // initial + 3 retransmissions
const TIME_WAIT_TICKS: u64 = 75; // 750 ms
const FIN_WAIT2_TICKS: u64 = 1000; // 10 s safety cap for a lone FIN_WAIT_2
const LISTENER_NONE: u8 = 255;
const EPHEMERAL_BASE: u16 = 49152;
const EPHEMERAL_COUNT: u16 = 16384;

const FLAG_FIN: u8 = 0x01;
const FLAG_SYN: u8 = 0x02;
const FLAG_RST: u8 = 0x04;
const FLAG_PSH: u8 = 0x08;
const FLAG_ACK: u8 = 0x10;

const CONNECT_NONE: u8 = 0;
const CONNECT_PENDING: u8 = 1;
const CONNECT_OK: u8 = 2;
const CONNECT_ERR: u8 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
enum TcpState {
    #[default]
    Closed = 0,
    SynSent = 1,
    SynRcvd = 2,
    Established = 3,
    FinWait1 = 4,
    FinWait2 = 5,
    CloseWait = 6,
    Closing = 7,
    LastAck = 8,
    TimeWait = 9,
}

#[derive(Clone, Copy)]
struct Tcb {
    used: bool,
    has_fd: bool,
    state: TcpState,
    connect_result: u8,
    error: bool,
    /// Listener that owns this unaccepted connection (`LISTENER_NONE` once
    /// accepted or for active opens).
    listener: u8,
    local_port: u16,
    remote_ip: u32,
    remote_port: u16,
    snd_una: u32,
    rcv_nxt: u32,
    snd_wnd: u16,
    peer_mss: u16,
    tx_sent: u16,
    tx_head: u16,
    tx_len: u16,
    rx_head: u16,
    rx_len: u16,
    fin_sent: bool,
    peer_fin: bool,
    retries: u8,
    rto_deadline: u64,
    expire_deadline: u64,
    rtt: RttState,
    rtt_active: bool,
    rtt_start: u64,
    tx_buf: [u8; TCP_TX_CAP],
    rx_buf: [u8; TCP_RX_CAP],
}

const EMPTY_TCB: Tcb = Tcb {
    used: false,
    has_fd: false,
    state: TcpState::Closed,
    connect_result: CONNECT_NONE,
    error: false,
    listener: LISTENER_NONE,
    local_port: 0,
    remote_ip: 0,
    remote_port: 0,
    snd_una: 0,
    rcv_nxt: 0,
    snd_wnd: 0,
    peer_mss: 0,
    tx_sent: 0,
    tx_head: 0,
    tx_len: 0,
    rx_head: 0,
    rx_len: 0,
    fin_sent: false,
    peer_fin: false,
    retries: 0,
    rto_deadline: 0,
    expire_deadline: 0,
    rtt: RttState::new(),
    rtt_active: false,
    rtt_start: 0,
    tx_buf: [0; TCP_TX_CAP],
    rx_buf: [0; TCP_RX_CAP],
};

#[derive(Clone, Copy)]
struct Listener {
    used: bool,
    port: u16,
    backlog: u8,
    head: u8,
    count: u8,
    q: [u8; TCP_MAX_BACKLOG as usize],
}

const EMPTY_LISTENER: Listener = Listener {
    used: false,
    port: 0,
    backlog: 0,
    head: 0,
    count: 0,
    q: [0; TCP_MAX_BACKLOG as usize],
};

struct TcpStateTable {
    conns: [Tcb; MAX_TCP_CONNS],
    listeners: [Listener; MAX_TCP_LISTENERS],
    next_isn: u32,
    eph: u16,
}

// The whole table (16 * 8 KiB buffers plus metadata) must stay in .bss.
// `zeroed()` also clears struct padding; a field-by-field const initializer
// can leave padding undef and make LLVM emit a file-backed `.data` table.
static mut TCP: TcpStateTable = unsafe { core::mem::zeroed() };

#[allow(clippy::deref_addrof)]
fn table() -> &'static mut TcpStateTable {
    crate::bkl::assert_held();
    // SAFETY: BKL held; callers keep the reference short and never re-enter.
    unsafe { &mut *(&raw mut TCP) }
}

struct LbSeg {
    len: u16,
    src: u32,
    dst: u32,
    data: [u8; TCP_SEG_MAX],
}

struct LbQueue {
    head: u8,
    count: u8,
    segs: [LbSeg; LB_SLOTS],
}

// Small all-zero .bss loopback queue (4 * 1480 B + metadata ~= 6 KiB). It
// decouples send_segment from the TCP input path so a segment generated while
// a Tcb/TcpStateTable borrow is live is delivered after the borrow ends.
static mut LOOPBACK: LbQueue = unsafe { core::mem::zeroed() };
static mut LB_PUMPING: bool = false;

#[allow(clippy::deref_addrof)]
fn lbq() -> &'static mut LbQueue {
    crate::bkl::assert_held();
    // SAFETY: BKL held; short borrow only, no nested table access.
    unsafe { &mut *(&raw mut LOOPBACK) }
}

fn enqueue_loopback(src: u32, dst: u32, seg: &[u8]) -> bool {
    if seg.len() > TCP_SEG_MAX {
        return false;
    }
    let q = lbq();
    if q.count as usize >= LB_SLOTS {
        return false;
    }
    let tail = (q.head as usize + q.count as usize) % LB_SLOTS;
    let slot = &mut q.segs[tail];
    slot.len = seg.len() as u16;
    slot.src = src;
    slot.dst = dst;
    slot.data[..seg.len()].copy_from_slice(seg);
    q.count += 1;
    true
}

fn pop_loopback(out: &mut [u8; TCP_SEG_MAX]) -> Option<(u32, u32, usize)> {
    let q = lbq();
    if q.count == 0 {
        return None;
    }
    let slot = &q.segs[q.head as usize];
    let len = slot.len as usize;
    out[..len].copy_from_slice(&slot.data[..len]);
    let r = (slot.src, slot.dst, len);
    q.head = ((q.head as usize + 1) % LB_SLOTS) as u8;
    q.count -= 1;
    Some(r)
}

/// Drain queued local loopback segments through the normal TCP input path.
/// Must be called only after any Tcb/TcpStateTable borrow has ended; the
/// PUMPING guard prevents re-entrant draining.
pub fn pump_loopback(n: &mut Net) {
    if unsafe { core::ptr::read(&raw const LB_PUMPING) } {
        return;
    }
    unsafe { core::ptr::write(&raw mut LB_PUMPING, true) };
    let mut buf = [0u8; TCP_SEG_MAX];
    while let Some((src, dst, len)) = pop_loopback(&mut buf) {
        rx_deliver(n, src, dst, &buf[..len]);
    }
    unsafe { core::ptr::write(&raw mut LB_PUMPING, false) };
}

pub enum ConnectOutcome {
    Established,
    Pending,
    Failed,
}

fn seq_ge(a: u32, b: u32) -> bool {
    a == b || (a.wrapping_sub(b) as i32) > 0
}

fn seq_gt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

fn snd_nxt(c: &Tcb) -> u32 {
    match c.state {
        TcpState::SynSent | TcpState::SynRcvd => c.snd_una.wrapping_add(1),
        _ => {
            if c.tx_sent > 0 {
                c.snd_una.wrapping_add(c.tx_sent as u32)
            } else if c.fin_sent {
                c.snd_una.wrapping_add(1)
            } else {
                c.snd_una
            }
        }
    }
}

fn rx_window(c: &Tcb) -> u16 {
    (TCP_RX_CAP - c.rx_len as usize) as u16
}

fn parse_mss(opts: &[u8]) -> u16 {
    let mut i = 0;
    while i < opts.len() {
        let kind = opts[i];
        if kind == 0 {
            break;
        }
        if kind == 1 {
            i += 1;
            continue;
        }
        if i + 1 >= opts.len() {
            break;
        }
        let len = opts[i + 1] as usize;
        if len < 2 || i + len > opts.len() {
            break;
        }
        if kind == 2 && len == 4 {
            let m = be16(opts, i + 2);
            if m > 0 {
                return m.min(TCP_MSS);
            }
        }
        i += len;
    }
    TCP_DEFAULT_PEER_MSS
}

#[allow(clippy::too_many_arguments)]
fn send_segment(
    n: &mut Net,
    remote_ip: u32,
    local_port: u16,
    remote_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    payload: &[u8],
    mss_option: bool,
) -> bool {
    let hlen = if mss_option { 24 } else { 20 };
    let total = hlen + payload.len();
    if total > 1480 {
        return false;
    }
    let mut seg = [0u8; 1480];
    put16(&mut seg, 0, local_port);
    put16(&mut seg, 2, remote_port);
    put32(&mut seg, 4, seq);
    put32(&mut seg, 8, ack);
    seg[12] = ((hlen / 4) as u8) << 4;
    seg[13] = flags;
    put16(&mut seg, 14, window);
    put16(&mut seg, 16, 0);
    put16(&mut seg, 18, 0);
    if mss_option {
        seg[20..24].copy_from_slice(&[2, 4, 0x05, 0xb4]);
    }
    seg[hlen..hlen + payload.len()].copy_from_slice(payload);
    let local = crate::net::is_local_ip(n, remote_ip);
    let src_ip = if local {
        remote_ip
    } else {
        crate::net::ip_config(n).0
    };
    let c = !tcp_sum(src_ip, remote_ip, &seg[..total]);
    put16(&mut seg, 16, c);
    if local {
        enqueue_loopback(src_ip, remote_ip, &seg[..total])
    } else {
        crate::net::ip_send(n, remote_ip, 6, &seg[..total])
    }
}

fn send_ack(n: &mut Net, c: &Tcb) -> bool {
    send_segment(
        n,
        c.remote_ip,
        c.local_port,
        c.remote_port,
        snd_nxt(c),
        c.rcv_nxt,
        FLAG_ACK,
        rx_window(c),
        &[],
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn send_rst_for_incoming(
    n: &mut Net,
    src: u32,
    sport: u16,
    dport: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    payload_len: usize,
) {
    let mut seg_len = payload_len as u32;
    if flags & FLAG_SYN != 0 {
        seg_len = seg_len.wrapping_add(1);
    }
    if flags & FLAG_FIN != 0 {
        seg_len = seg_len.wrapping_add(1);
    }
    if flags & FLAG_ACK != 0 {
        send_segment(n, src, dport, sport, ack, 0, FLAG_RST, 0, &[], false);
    } else {
        send_segment(
            n,
            src,
            dport,
            sport,
            0,
            seq.wrapping_add(seg_len),
            FLAG_RST | FLAG_ACK,
            0,
            &[],
            false,
        );
    }
}

fn free_conn(t: &mut TcpStateTable, idx: usize) {
    if idx >= MAX_TCP_CONNS {
        return;
    }
    if t.conns[idx].listener != LISTENER_NONE {
        listener_remove(t, t.conns[idx].listener, idx as u8);
    }
    t.conns[idx] = EMPTY_TCB;
}

fn listener_remove(t: &mut TcpStateTable, li: u8, conn: u8) {
    let Some(l) = t.listeners.get_mut(li as usize) else {
        return;
    };
    let n = l.count as usize;
    let mut w = 0usize;
    for r in 0..n {
        let v = l.q[(l.head as usize + r) % l.q.len()];
        if v != conn {
            l.q[w] = v;
            w += 1;
        }
    }
    l.head = 0;
    l.count = w as u8;
}

fn listener_enqueue(t: &mut TcpStateTable, li: u8, conn: u8) -> bool {
    let Some(l) = t.listeners.get_mut(li as usize) else {
        return false;
    };
    if !l.used || l.count >= l.backlog || l.count as usize >= l.q.len() {
        return false;
    }
    let tail = (l.head as usize + l.count as usize) % l.q.len();
    l.q[tail] = conn;
    l.count += 1;
    true
}

fn port_in_use(t: &TcpStateTable, port: u16) -> bool {
    if port == 0 {
        return true;
    }
    if t.listeners.iter().any(|l| l.used && l.port == port) {
        return true;
    }
    t.conns.iter().any(|c| c.used && c.local_port == port)
}

fn alloc_conn(t: &mut TcpStateTable) -> Option<usize> {
    t.conns.iter().position(|c| !c.used)
}

fn next_isn(t: &mut TcpStateTable) -> u32 {
    t.next_isn = t.next_isn.wrapping_add(0x0101_0101);
    if t.next_isn == 0 {
        t.next_isn = 1;
    }
    t.next_isn
}

fn alloc_ephemeral(t: &mut TcpStateTable) -> Option<u16> {
    for _ in 0..EPHEMERAL_COUNT {
        let p = EPHEMERAL_BASE + t.eph;
        t.eph = (t.eph + 1) % EPHEMERAL_COUNT;
        if !port_in_use(t, p) {
            return Some(p);
        }
    }
    None
}

/// Allocate a closed TCP endpoint for `socket(SOCK_STREAM)`.
pub fn socket() -> Option<u8> {
    let t = table();
    let i = alloc_conn(t)?;
    t.conns[i] = EMPTY_TCB;
    t.conns[i].used = true;
    t.conns[i].has_fd = true;
    Some(i as u8)
}

/// Bind a stream endpoint to a local port before connect/listen.
pub fn bind(conn: u8, port: u16) -> bool {
    let t = table();
    let idx = conn as usize;
    if idx >= MAX_TCP_CONNS || !t.conns[idx].used || !t.conns[idx].has_fd {
        return false;
    }
    {
        let c = &t.conns[idx];
        if port == 0 || c.state != TcpState::Closed || c.error || c.local_port != 0 {
            return false;
        }
    }
    if port_in_use(t, port) {
        return false;
    }
    t.conns[idx].local_port = port;
    true
}

/// Local port of stream endpoint `conn` (0 when unbound/closed), or `None`
/// when the TCB slot is not an active endpoint with an fd.
pub fn conn_local_port(conn: u8) -> Option<u16> {
    let t = table();
    let idx = conn as usize;
    if idx >= MAX_TCP_CONNS || !t.conns[idx].used || !t.conns[idx].has_fd {
        return None;
    }
    Some(t.conns[idx].local_port)
}

/// Listening port of `listener`, or `None` when the slot is not active.
pub fn listener_local_port(listener: u8) -> Option<u16> {
    let t = table();
    let li = listener as usize;
    if li >= MAX_TCP_LISTENERS || !t.listeners[li].used {
        return None;
    }
    Some(t.listeners[li].port)
}

/// Turn a bound, unconnected stream endpoint into a listener. The original
/// TCB slot is released so accepted/connected endpoints can use all 16 slots.
pub fn listen(conn: u8, backlog: u8) -> Option<u8> {
    let t = table();
    let idx = conn as usize;
    if idx >= MAX_TCP_CONNS || !t.conns[idx].used || !t.conns[idx].has_fd {
        return None;
    }
    let c = &t.conns[idx];
    if c.state != TcpState::Closed || c.error || c.local_port == 0 {
        return None;
    }
    let port = c.local_port;
    let li = t.listeners.iter().position(|l| !l.used)?;
    t.listeners[li] = Listener {
        used: true,
        port,
        backlog: backlog.clamp(1, TCP_MAX_BACKLOG),
        head: 0,
        count: 0,
        q: [0; TCP_MAX_BACKLOG as usize],
    };
    t.conns[idx] = EMPTY_TCB;
    Some(li as u8)
}

fn init_tcb_common(c: &mut Tcb, local_port: u16, remote_ip: u32, remote_port: u16, has_fd: bool) {
    *c = EMPTY_TCB;
    c.used = true;
    c.has_fd = has_fd;
    c.local_port = local_port;
    c.remote_ip = remote_ip;
    c.remote_port = remote_port;
    c.listener = LISTENER_NONE;
    c.rtt = RttState::new();
    c.rtt_active = false;
    c.rtt_start = 0;
}

/// Start (or re-check after a syscall restart) an active open.
pub fn connect(conn: u8, ip: u32, port: u16) -> ConnectOutcome {
    let idx = conn as usize;
    if idx >= MAX_TCP_CONNS {
        return ConnectOutcome::Failed;
    }
    let n = crate::net::net_mut();
    let t = table();
    if !t.conns[idx].used || !t.conns[idx].has_fd {
        return ConnectOutcome::Failed;
    }
    match t.conns[idx].connect_result {
        CONNECT_OK => {
            t.conns[idx].connect_result = CONNECT_NONE;
            return ConnectOutcome::Established;
        }
        CONNECT_ERR => {
            t.conns[idx].connect_result = CONNECT_NONE;
            return ConnectOutcome::Failed;
        }
        CONNECT_PENDING => {}
        _ => {
            let state = t.conns[idx].state;
            if state != TcpState::Closed {
                return ConnectOutcome::Failed;
            }
        }
    }
    if t.conns[idx].state == TcpState::SynSent {
        return ConnectOutcome::Pending;
    }
    if t.conns[idx].state != TcpState::Closed || !crate::net::tcp_connect_allowed(n, ip, port) {
        return ConnectOutcome::Failed;
    }
    let local_port = if t.conns[idx].local_port != 0 {
        t.conns[idx].local_port
    } else {
        let Some(p) = alloc_ephemeral(t) else {
            return ConnectOutcome::Failed;
        };
        p
    };
    let isn = next_isn(t);
    let c = &mut t.conns[idx];
    c.has_fd = true;
    c.state = TcpState::SynSent;
    c.connect_result = CONNECT_PENDING;
    c.error = false;
    c.listener = LISTENER_NONE;
    c.local_port = local_port;
    c.remote_ip = ip;
    c.remote_port = port;
    c.snd_una = isn;
    c.rcv_nxt = 0;
    c.snd_wnd = 0;
    c.peer_mss = TCP_DEFAULT_PEER_MSS;
    c.tx_sent = 0;
    c.tx_len = 0;
    c.tx_head = 0;
    c.rx_len = 0;
    c.rx_head = 0;
    c.fin_sent = false;
    c.peer_fin = false;
    c.retries = 0;
    let now = crate::timer::ticks();
    c.rtt = RttState::new();
    c.rtt_active = true;
    c.rtt_start = now;
    c.rto_deadline = now + c.rtt.rto_ticks as u64;
    c.expire_deadline = 0;
    let seq = isn;
    let local = crate::net::is_local_ip(n, ip);
    let _ = send_segment(
        n,
        ip,
        local_port,
        port,
        seq,
        0,
        FLAG_SYN,
        TCP_RX_CAP as u16,
        &[],
        true,
    );
    if local {
        pump_loopback(n);
        let t = table();
        match t.conns[idx].connect_result {
            CONNECT_OK => {
                t.conns[idx].connect_result = CONNECT_NONE;
                return ConnectOutcome::Established;
            }
            CONNECT_ERR => {
                t.conns[idx].connect_result = CONNECT_NONE;
                return ConnectOutcome::Failed;
            }
            _ => {
                return ConnectOutcome::Pending;
            }
        }
    }
    ConnectOutcome::Pending
}

/// Pop one established connection from a listener's accept queue.
pub fn accept(listener: u8) -> Option<(u8, u32, u16)> {
    let t = table();
    let li = listener as usize;
    if li >= MAX_TCP_LISTENERS || !t.listeners[li].used {
        return None;
    }
    loop {
        let conn = {
            let l = &mut t.listeners[li];
            if l.count == 0 {
                return None;
            }
            let c = l.q[l.head as usize];
            l.head = ((l.head as usize + 1) % l.q.len()) as u8;
            l.count -= 1;
            c
        };
        let ci = conn as usize;
        if ci >= MAX_TCP_CONNS || !t.conns[ci].used {
            continue;
        }
        let c = &mut t.conns[ci];
        if c.state != TcpState::Established && c.state != TcpState::CloseWait {
            continue;
        }
        c.listener = LISTENER_NONE;
        c.has_fd = true;
        c.connect_result = CONNECT_NONE;
        return Some((conn, c.remote_ip, c.remote_port));
    }
}

pub fn accept_ready(listener: u8) -> bool {
    let t = table();
    let li = listener as usize;
    li < MAX_TCP_LISTENERS && t.listeners[li].used && t.listeners[li].count > 0
}

pub fn read_ready(conn: u8) -> bool {
    let t = table();
    let idx = conn as usize;
    if idx >= MAX_TCP_CONNS || !t.conns[idx].used || !t.conns[idx].has_fd {
        return false;
    }
    let c = &t.conns[idx];
    c.rx_len > 0 || c.peer_fin || c.error
}

/// `SYS_POLL` readiness for a TCP listener: readable while the accept queue
/// holds a connection; an invalid/closed listener reports error+hup.
pub fn poll_listener(listener: u8, events: i16) -> i16 {
    let t = table();
    let li = listener as usize;
    if li >= MAX_TCP_LISTENERS || !t.listeners[li].used {
        return common::POLLERR | common::POLLHUP;
    }
    let mut rev = 0i16;
    if events & common::POLLIN != 0 && t.listeners[li].count > 0 {
        rev |= common::POLLIN;
    }
    rev
}

/// `SYS_POLL` readiness for a connected TCP endpoint: readable with queued
/// data or peer EOF, writable while the TX ring has room, and error+hup after
/// a reset/close. Connecting endpoints report nothing yet.
pub fn poll_conn(conn: u8, events: i16) -> i16 {
    let t = table();
    let idx = conn as usize;
    if idx >= MAX_TCP_CONNS || !t.conns[idx].used || !t.conns[idx].has_fd {
        return common::POLLERR | common::POLLHUP;
    }
    let c = &t.conns[idx];
    if c.error || c.state == TcpState::Closed {
        return common::POLLERR | common::POLLHUP;
    }
    match c.state {
        TcpState::Established | TcpState::CloseWait => {
            let mut rev = 0i16;
            if events & common::POLLIN != 0 && (c.rx_len > 0 || c.peer_fin) {
                rev |= common::POLLIN;
            }
            if events & common::POLLOUT != 0 && (c.tx_len as usize) < TCP_TX_CAP {
                rev |= common::POLLOUT;
            }
            rev
        }
        _ => 0,
    }
}

fn send_rst_conn(n: &mut Net, c: &Tcb) -> bool {
    send_segment(
        n,
        c.remote_ip,
        c.local_port,
        c.remote_port,
        snd_nxt(c),
        c.rcv_nxt,
        FLAG_RST | FLAG_ACK,
        0,
        &[],
        false,
    )
}

/// Last reference to a stream endpoint's open file dropped.
pub fn close_conn(conn: u8) {
    let idx = conn as usize;
    if idx >= MAX_TCP_CONNS {
        return;
    }
    let n = crate::net::net_mut();
    let t = table();
    if !t.conns[idx].used {
        return;
    }
    let mut free_now = false;
    let mut start_close = false;
    {
        let c = &mut t.conns[idx];
        c.has_fd = false;
        match c.state {
            TcpState::Closed | TcpState::SynSent | TcpState::SynRcvd => free_now = true,
            TcpState::Established => {
                c.state = TcpState::FinWait1;
                c.fin_sent = false;
                start_close = true;
            }
            TcpState::CloseWait => {
                c.state = TcpState::LastAck;
                c.fin_sent = false;
                start_close = true;
            }
            _ => {}
        }
    }
    if free_now {
        free_conn(t, idx);
    } else if start_close {
        try_send(n, t, idx);
    }
    pump_loopback(n);
    crate::process::wake_tcp();
}

/// Last reference to a listener open file dropped: close all unaccepted
/// children and free the listener slot.
pub fn close_listener(listener: u8) {
    let li = listener as usize;
    if li >= MAX_TCP_LISTENERS {
        return;
    }
    let n = crate::net::net_mut();
    let t = table();
    if !t.listeners[li].used {
        return;
    }
    let mut i = 0;
    while i < MAX_TCP_CONNS {
        if t.conns[i].used && t.conns[i].listener == listener {
            let c = &t.conns[i];
            if c.state != TcpState::SynSent && c.state != TcpState::Closed {
                let _ = send_rst_conn(n, c);
            }
            free_conn(t, i);
        }
        i += 1;
    }
    t.listeners[li] = EMPTY_LISTENER;
    pump_loopback(n);
    crate::process::wake_tcp();
}

fn abort_conn(n: &mut Net, t: &mut TcpStateTable, idx: usize) {
    let _ = n;
    if idx >= MAX_TCP_CONNS || !t.conns[idx].used {
        return;
    }
    let state = t.conns[idx].state;
    let has_fd = t.conns[idx].has_fd;
    let listener = t.conns[idx].listener;
    if state == TcpState::SynSent {
        let c = &mut t.conns[idx];
        c.state = TcpState::Closed;
        c.error = true;
        c.connect_result = CONNECT_ERR;
        c.rto_deadline = 0;
        c.retries = 0;
        c.rtt_active = false;
        c.tx_sent = 0;
        c.fin_sent = false;
        crate::process::wake_tcp();
        return;
    }
    if listener != LISTENER_NONE || !has_fd {
        free_conn(t, idx);
        crate::process::wake_tcp();
        return;
    }
    let c = &mut t.conns[idx];
    c.state = TcpState::Closed;
    c.error = true;
    if c.connect_result == CONNECT_PENDING {
        c.connect_result = CONNECT_ERR;
    }
    c.rto_deadline = 0;
    c.retries = 0;
    c.rtt_active = false;
    c.tx_sent = 0;
    c.fin_sent = false;
    crate::process::wake_tcp();
}

fn try_send(n: &mut Net, t: &mut TcpStateTable, idx: usize) {
    if idx >= MAX_TCP_CONNS || !t.conns[idx].used {
        return;
    }
    let now = crate::timer::ticks();
    let mut payload = [0u8; TCP_MSS as usize];
    let (chunk_len, send_fin, seq, ack, win, ip, lport, rport) = {
        let c = &mut t.conns[idx];
        if c.tx_sent > 0 || c.fin_sent || c.error {
            return;
        }
        if !matches!(
            c.state,
            TcpState::Established
                | TcpState::CloseWait
                | TcpState::FinWait1
                | TcpState::Closing
                | TcpState::LastAck
        ) {
            return;
        }
        if c.tx_len > 0 {
            if c.snd_wnd == 0 {
                return;
            }
            let mss = (c.peer_mss.max(1) as usize).min(TCP_MSS as usize);
            let wnd = c.snd_wnd as usize;
            let chunk = (c.tx_len as usize).min(mss).min(wnd).min(TCP_MSS as usize);
            if chunk == 0 {
                return;
            }
            let head = c.tx_head as usize;
            let first = chunk.min(TCP_TX_CAP - head);
            payload[..first].copy_from_slice(&c.tx_buf[head..head + first]);
            if first < chunk {
                payload[first..chunk].copy_from_slice(&c.tx_buf[..chunk - first]);
            }
            c.tx_sent = chunk as u16;
            c.retries = 0;
            c.rtt_active = true;
            c.rtt_start = now;
            c.rto_deadline = now + c.rtt.rto_ticks as u64;
            (
                chunk,
                false,
                c.snd_una,
                c.rcv_nxt,
                rx_window(c),
                c.remote_ip,
                c.local_port,
                c.remote_port,
            )
        } else if matches!(
            c.state,
            TcpState::FinWait1 | TcpState::Closing | TcpState::LastAck
        ) {
            c.fin_sent = true;
            c.retries = 0;
            c.rtt_active = true;
            c.rtt_start = now;
            c.rto_deadline = now + c.rtt.rto_ticks as u64;
            (
                0,
                true,
                c.snd_una,
                c.rcv_nxt,
                rx_window(c),
                c.remote_ip,
                c.local_port,
                c.remote_port,
            )
        } else {
            return;
        }
    };
    if chunk_len > 0 {
        let _ = send_segment(
            n,
            ip,
            lport,
            rport,
            seq,
            ack,
            FLAG_ACK | FLAG_PSH,
            win,
            &payload[..chunk_len],
            false,
        );
    } else if send_fin {
        let _ = send_segment(
            n,
            ip,
            lport,
            rport,
            seq,
            ack,
            FLAG_FIN | FLAG_ACK,
            win,
            &[],
            false,
        );
    }
}

fn retransmit_conn(n: &mut Net, t: &mut TcpStateTable, idx: usize) {
    if idx >= MAX_TCP_CONNS || !t.conns[idx].used {
        return;
    }
    let state = t.conns[idx].state;
    let c = &t.conns[idx];
    if state == TcpState::SynSent {
        let _ = send_segment(
            n,
            c.remote_ip,
            c.local_port,
            c.remote_port,
            c.snd_una,
            0,
            FLAG_SYN,
            rx_window(c),
            &[],
            true,
        );
        return;
    }
    if state == TcpState::SynRcvd {
        let _ = send_segment(
            n,
            c.remote_ip,
            c.local_port,
            c.remote_port,
            c.snd_una,
            c.rcv_nxt,
            FLAG_SYN | FLAG_ACK,
            rx_window(c),
            &[],
            true,
        );
        return;
    }
    if c.tx_sent > 0 {
        let len = (c.tx_sent as usize).min(TCP_MSS as usize);
        let mut payload = [0u8; TCP_MSS as usize];
        let head = c.tx_head as usize;
        let first = len.min(TCP_TX_CAP - head);
        payload[..first].copy_from_slice(&c.tx_buf[head..head + first]);
        if first < len {
            payload[first..len].copy_from_slice(&c.tx_buf[..len - first]);
        }
        let _ = send_segment(
            n,
            c.remote_ip,
            c.local_port,
            c.remote_port,
            c.snd_una,
            c.rcv_nxt,
            FLAG_ACK | FLAG_PSH,
            rx_window(c),
            &payload[..len],
            false,
        );
    } else if c.fin_sent {
        let _ = send_segment(
            n,
            c.remote_ip,
            c.local_port,
            c.remote_port,
            c.snd_una,
            c.rcv_nxt,
            FLAG_FIN | FLAG_ACK,
            rx_window(c),
            &[],
            false,
        );
    }
}

/// Periodic timer: retransmission, TIME_WAIT and FIN_WAIT_2 expiry.
pub fn tick(n: &mut Net, now: u64) {
    let t = table();
    for i in 0..MAX_TCP_CONNS {
        if !t.conns[i].used {
            continue;
        }
        let mut retransmit = false;
        let mut abort = false;
        let mut expire = false;
        {
            let c = &mut t.conns[i];
            if matches!(c.state, TcpState::TimeWait | TcpState::FinWait2)
                && c.expire_deadline != 0
                && now >= c.expire_deadline
            {
                expire = true;
            }
            if !expire && c.rto_deadline != 0 && now >= c.rto_deadline {
                if c.retries >= MAX_RETRIES {
                    abort = true;
                } else {
                    c.retries += 1;
                    c.rtt_active = false; // Karn: retransmitted, discard sample
                    c.rto_deadline = now + tcp_backoff_ticks(c.rtt.rto_ticks, c.retries) as u64;
                    retransmit = true;
                }
            }
        }
        if expire {
            free_conn(t, i);
            crate::process::wake_tcp();
        } else if abort {
            abort_conn(n, t, i);
        } else if retransmit {
            retransmit_conn(n, t, i);
        }
    }
    pump_loopback(n);
}

fn handle_rst(t: &mut TcpStateTable, idx: usize) {
    if idx >= MAX_TCP_CONNS || !t.conns[idx].used {
        return;
    }
    let state = t.conns[idx].state;
    let has_fd = t.conns[idx].has_fd;
    let listener = t.conns[idx].listener;
    if state == TcpState::SynSent {
        let c = &mut t.conns[idx];
        c.state = TcpState::Closed;
        c.error = true;
        c.connect_result = CONNECT_ERR;
        c.rto_deadline = 0;
        c.retries = 0;
        c.rtt_active = false;
        c.tx_sent = 0;
        c.fin_sent = false;
        crate::process::wake_tcp();
        return;
    }
    if listener != LISTENER_NONE || !has_fd {
        free_conn(t, idx);
        crate::process::wake_tcp();
        return;
    }
    let c = &mut t.conns[idx];
    c.state = TcpState::Closed;
    c.error = true;
    if c.connect_result == CONNECT_PENDING {
        c.connect_result = CONNECT_ERR;
    }
    c.rto_deadline = 0;
    c.retries = 0;
    c.rtt_active = false;
    c.tx_sent = 0;
    c.fin_sent = false;
    crate::process::wake_tcp();
}

#[allow(clippy::too_many_arguments)]
fn handle_syn(
    n: &mut Net,
    t: &mut TcpStateTable,
    li: u8,
    src: u32,
    sport: u16,
    dport: u16,
    seq: u32,
    window: u16,
    opts: &[u8],
) {
    let listener_ok = {
        let l = &t.listeners[li as usize];
        l.used && l.port == dport && l.backlog > 0 && l.count < l.backlog
    };
    if !listener_ok {
        send_rst_for_incoming(n, src, sport, dport, seq, 0, FLAG_SYN, 0);
        return;
    }
    let Some(ci) = alloc_conn(t) else {
        send_rst_for_incoming(n, src, sport, dport, seq, 0, FLAG_SYN, 0);
        return;
    };
    let isn = next_isn(t);
    let peer_mss = parse_mss(opts);
    {
        let c = &mut t.conns[ci];
        init_tcb_common(c, dport, src, sport, false);
        c.state = TcpState::SynRcvd;
        c.listener = li;
        c.snd_una = isn;
        c.rcv_nxt = seq.wrapping_add(1);
        c.snd_wnd = window;
        c.peer_mss = peer_mss;
        c.retries = 0;
        let now = crate::timer::ticks();
        c.rtt = RttState::new();
        c.rtt_active = true;
        c.rtt_start = now;
        c.rto_deadline = now + c.rtt.rto_ticks as u64;
    }
    let c = &t.conns[ci];
    let _ = send_segment(
        n,
        src,
        dport,
        sport,
        isn,
        c.rcv_nxt,
        FLAG_SYN | FLAG_ACK,
        rx_window(c),
        &[],
        true,
    );
}

#[allow(clippy::too_many_arguments)]
fn handle_syn_sent(
    n: &mut Net,
    t: &mut TcpStateTable,
    idx: usize,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    opts: &[u8],
) {
    let c = &t.conns[idx];
    let expected = c.snd_una.wrapping_add(1);
    if flags & FLAG_ACK == 0 || flags & FLAG_SYN == 0 || ack != expected {
        return;
    }
    let peer_mss = parse_mss(opts);
    {
        let c = &mut t.conns[idx];
        if c.rtt_active {
            let now = crate::timer::ticks();
            let sample = now.saturating_sub(c.rtt_start).min(u32::MAX as u64) as u32;
            c.rtt.update(sample);
        }
        c.rtt_active = false;
        c.rcv_nxt = seq.wrapping_add(1);
        c.snd_una = ack;
        c.snd_wnd = window;
        c.peer_mss = peer_mss;
        c.state = TcpState::Established;
        c.connect_result = CONNECT_OK;
        c.rto_deadline = 0;
        c.retries = 0;
        c.tx_sent = 0;
    }
    let c = &t.conns[idx];
    let _ = send_ack(n, c);
    crate::process::wake_tcp();
}

#[allow(clippy::too_many_arguments)]
fn handle_syn_rcvd(
    n: &mut Net,
    t: &mut TcpStateTable,
    idx: usize,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    _opts: &[u8],
) {
    let state = t.conns[idx].state;
    if state != TcpState::SynRcvd {
        return;
    }
    let (expected_ack, rcv_nxt, listener) = {
        let c = &t.conns[idx];
        (c.snd_una.wrapping_add(1), c.rcv_nxt, c.listener)
    };
    if flags & FLAG_SYN != 0 && flags & FLAG_ACK == 0 {
        let c = &mut t.conns[idx];
        if seq.wrapping_add(1) == rcv_nxt {
            c.rtt_active = false;
            c.rto_deadline = crate::timer::ticks() + c.rtt.rto_ticks as u64;
            let c = &*c;
            let _ = send_segment(
                n,
                c.remote_ip,
                c.local_port,
                c.remote_port,
                c.snd_una,
                c.rcv_nxt,
                FLAG_SYN | FLAG_ACK,
                rx_window(c),
                &[],
                true,
            );
        }
        return;
    }
    if flags & FLAG_ACK == 0 || ack != expected_ack {
        return;
    }
    {
        let c = &mut t.conns[idx];
        if c.rtt_active {
            let now = crate::timer::ticks();
            let sample = now.saturating_sub(c.rtt_start).min(u32::MAX as u64) as u32;
            c.rtt.update(sample);
        }
        c.rtt_active = false;
        c.snd_una = ack;
        c.snd_wnd = window;
        c.state = TcpState::Established;
        c.rto_deadline = 0;
        c.retries = 0;
    }
    if !listener_enqueue(t, listener, idx as u8) {
        let c = &t.conns[idx];
        let _ = send_rst_conn(n, c);
        free_conn(t, idx);
    }
    crate::process::wake_tcp();
}

fn process_ack(n: &mut Net, t: &mut TcpStateTable, idx: usize, ack: u32, now: u64) -> bool {
    let mut free_now = false;
    let mut try_after = false;
    {
        let c = &mut t.conns[idx];
        let mut adv = ack.wrapping_sub(c.snd_una);
        if c.tx_sent > 0 && adv > 0 {
            if c.rtt_active {
                let sample = now.saturating_sub(c.rtt_start).min(u32::MAX as u64) as u32;
                c.rtt.update(sample);
            }
            c.rtt_active = false;
            let acked = adv.min(c.tx_sent as u32) as usize;
            c.tx_head = ((c.tx_head as usize + acked) % TCP_TX_CAP) as u16;
            c.tx_len -= acked as u16;
            c.tx_sent = 0;
            c.snd_una = c.snd_una.wrapping_add(acked as u32);
            adv -= acked as u32;
            c.rto_deadline = 0;
            c.retries = 0;
            crate::process::wake_tcp();
        }
        if adv > 0 && c.fin_sent && c.tx_len == 0 && c.tx_sent == 0 && adv == 1 {
            if c.rtt_active {
                let sample = now.saturating_sub(c.rtt_start).min(u32::MAX as u64) as u32;
                c.rtt.update(sample);
            }
            c.rtt_active = false;
            c.snd_una = c.snd_una.wrapping_add(1);
            c.fin_sent = false;
            c.rto_deadline = 0;
            c.retries = 0;
            match c.state {
                TcpState::FinWait1 => {
                    c.state = TcpState::FinWait2;
                    c.expire_deadline = now + FIN_WAIT2_TICKS;
                }
                TcpState::Closing => {
                    c.state = TcpState::TimeWait;
                    c.expire_deadline = now + TIME_WAIT_TICKS;
                }
                TcpState::LastAck => {
                    c.state = TcpState::Closed;
                    free_now = true;
                }
                _ => {}
            }
            adv = 0;
        }
        if adv != 0 {
            return true;
        }
        if !free_now
            && c.tx_sent == 0
            && (c.tx_len > 0
                || (!c.fin_sent
                    && matches!(
                        c.state,
                        TcpState::FinWait1 | TcpState::Closing | TcpState::LastAck
                    )))
        {
            try_after = true;
        }
    }
    if free_now {
        free_conn(t, idx);
        crate::process::wake_tcp();
        return false;
    }
    if try_after {
        try_send(n, t, idx);
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn process_conn(
    n: &mut Net,
    t: &mut TcpStateTable,
    idx: usize,
    src: u32,
    dst: u32,
    sport: u16,
    dport: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    data: &[u8],
    opts: &[u8],
) {
    let _ = dst;
    let now = crate::timer::ticks();
    let state = t.conns[idx].state;
    if flags & FLAG_RST != 0 {
        handle_rst(t, idx);
        return;
    }
    match state {
        TcpState::SynSent => {
            handle_syn_sent(n, t, idx, seq, ack, flags, window, opts);
            return;
        }
        TcpState::SynRcvd => {
            handle_syn_rcvd(n, t, idx, seq, ack, flags, window, opts);
            return;
        }
        _ => {}
    }
    if flags & FLAG_SYN != 0 {
        let c = &t.conns[idx];
        let _ = send_ack(n, c);
        return;
    }
    if t.conns[idx].state == TcpState::TimeWait {
        if flags & (FLAG_FIN | FLAG_ACK) != 0 {
            let c = &t.conns[idx];
            let _ = send_ack(n, c);
        }
        return;
    }
    let mut try_after = false;
    if flags & FLAG_ACK != 0 {
        let (snd_una, snd_nxt_val) = {
            let c = &t.conns[idx];
            (c.snd_una, snd_nxt(c))
        };
        if !seq_ge(ack, snd_una) || seq_gt(ack, snd_nxt_val) {
            let c = &t.conns[idx];
            let _ = send_ack(n, c);
            return;
        }
        {
            let c = &mut t.conns[idx];
            c.snd_wnd = window;
        }
        if ack != snd_una {
            if !process_ack(n, t, idx, ack, now) {
                return;
            }
            try_after = true;
        } else {
            let c = &t.conns[idx];
            if c.tx_len > 0 && c.tx_sent == 0 && c.snd_wnd > 0 {
                try_after = true;
            }
        }
    }
    if !t.conns[idx].used {
        return;
    }
    let state = t.conns[idx].state;
    let can_receive = matches!(
        state,
        TcpState::Established
            | TcpState::FinWait1
            | TcpState::FinWait2
            | TcpState::CloseWait
            | TcpState::Closing
            | TcpState::LastAck
    );
    if !can_receive {
        if try_after {
            try_send(n, t, idx);
        }
        return;
    }
    let mut need_ack = false;
    if !data.is_empty() {
        let (rcv_nxt, free, err) = {
            let c = &t.conns[idx];
            (c.rcv_nxt, rx_window(c) as usize, c.error)
        };
        if err || seq != rcv_nxt || data.len() > free {
            let c = &t.conns[idx];
            let _ = send_ack(n, c);
            if try_after {
                try_send(n, t, idx);
            }
            return;
        }
        let c = &mut t.conns[idx];
        let write_pos = (c.rx_head as usize + c.rx_len as usize) % TCP_RX_CAP;
        let first = data.len().min(TCP_RX_CAP - write_pos);
        c.rx_buf[write_pos..write_pos + first].copy_from_slice(&data[..first]);
        if first < data.len() {
            c.rx_buf[..data.len() - first].copy_from_slice(&data[first..]);
        }
        c.rx_len += data.len() as u16;
        c.rcv_nxt = c.rcv_nxt.wrapping_add(data.len() as u32);
        need_ack = true;
        crate::process::wake_tcp();
    }
    if flags & FLAG_FIN != 0 {
        let fin_seq = seq.wrapping_add(data.len() as u32);
        let rcv = t.conns[idx].rcv_nxt;
        if fin_seq == rcv {
            let c = &mut t.conns[idx];
            c.rcv_nxt = rcv.wrapping_add(1);
            c.peer_fin = true;
            match c.state {
                TcpState::Established => c.state = TcpState::CloseWait,
                TcpState::FinWait1 => {
                    c.state = TcpState::Closing;
                    // The peer's FIN beat our FIN (e.g. close() had pending
                    // TX data). Send our FIN once the data is acknowledged.
                    try_after = true;
                }
                TcpState::FinWait2 | TcpState::Closing => {
                    c.state = TcpState::TimeWait;
                    c.expire_deadline = now + TIME_WAIT_TICKS;
                    c.rto_deadline = 0;
                    c.rtt_active = false;
                }
                TcpState::TimeWait => {
                    c.expire_deadline = now + TIME_WAIT_TICKS;
                }
                TcpState::CloseWait | TcpState::LastAck => {}
                _ => {}
            }
            need_ack = true;
            crate::process::wake_tcp();
        } else {
            need_ack = true;
        }
    }
    if need_ack {
        let c = &t.conns[idx];
        let _ = send_ack(n, c);
    }
    if try_after && t.conns[idx].used {
        try_send(n, t, idx);
    }
    let _ = (src, sport, dport);
}

/// IPv4 protocol-6 receive entry (called with `&mut Net` from `net::ip_in`):
/// deliver one segment, then drain any local loopback segments it generated.
pub fn rx(n: &mut Net, src: u32, dst: u32, seg: &[u8]) {
    rx_deliver(n, src, dst, seg);
    pump_loopback(n);
}

fn rx_deliver(n: &mut Net, src: u32, dst: u32, seg: &[u8]) {
    let (ip, _, _, _) = crate::net::ip_config(n);
    let local_dst = (ip != 0 && dst == ip) || dst >> 24 == 127;
    if !local_dst || crate::net::ip_is_broadcast(n, dst) {
        return;
    }
    if seg.len() < 20 {
        return;
    }
    let off = ((seg[12] >> 4) as usize) * 4;
    if off < 20 || off > seg.len() {
        return;
    }
    if tcp_sum(src, dst, seg) != 0xffff {
        return;
    }
    let sport = be16(seg, 0);
    let dport = be16(seg, 2);
    if sport == 0 || dport == 0 {
        return;
    }
    let seq = be32(seg, 4);
    let ack = be32(seg, 8);
    let flags = seg[13];
    let window = be16(seg, 14);
    let data = &seg[off..];
    let opts = &seg[20..off];
    let t = table();
    let mut found = None;
    for i in 0..MAX_TCP_CONNS {
        let c = &t.conns[i];
        if c.used && c.local_port == dport && c.remote_ip == src && c.remote_port == sport {
            found = Some(i);
            break;
        }
    }
    if let Some(idx) = found {
        process_conn(
            n, t, idx, src, dst, sport, dport, seq, ack, flags, window, data, opts,
        );
        return;
    }
    if flags & FLAG_RST != 0 {
        return;
    }
    if flags & FLAG_SYN != 0 && flags & FLAG_ACK == 0 {
        if let Some(li) = t.listeners.iter().position(|l| l.used && l.port == dport) {
            handle_syn(n, t, li as u8, src, sport, dport, seq, window, opts);
            return;
        }
    }
    send_rst_for_incoming(n, src, sport, dport, seq, ack, flags, data.len());
}

/// Read from a connected stream: queued bytes, 0 at peer EOF, or block.
pub fn read(conn: u8, dst: &mut [u8]) -> Result<Io, &'static str> {
    let idx = conn as usize;
    if idx >= MAX_TCP_CONNS {
        return Err("tcp: bad connection");
    }
    let t = table();
    let n = crate::net::net_mut();
    let out: usize;
    {
        let c = &mut t.conns[idx];
        if !c.used || !c.has_fd {
            return Err("tcp: closed");
        }
        if c.error {
            return Err("tcp: reset");
        }
        if !matches!(c.state, TcpState::Established | TcpState::CloseWait) {
            return Err("tcp: not connected");
        }
        if c.rx_len == 0 {
            if c.peer_fin {
                return Ok(Io::Done(0));
            }
            return Ok(Io::Block(Wait::TcpRead(conn as u64)));
        }
        let count = dst.len().min(c.rx_len as usize);
        let head = c.rx_head as usize;
        let first = count.min(TCP_RX_CAP - head);
        dst[..first].copy_from_slice(&c.rx_buf[head..head + first]);
        if first < count {
            dst[first..count].copy_from_slice(&c.rx_buf[..count - first]);
        }
        c.rx_head = ((head + count) % TCP_RX_CAP) as u16;
        c.rx_len -= count as u16;
        out = count;
    }
    let c = &t.conns[idx];
    let _ = send_ack(n, c);
    pump_loopback(n);
    Ok(Io::Done(out))
}

/// Write to a connected stream: accepts a partial chunk; blocks only when the
/// 4 KiB TX ring is full.
pub fn write(conn: u8, src: &[u8]) -> Result<Io, &'static str> {
    let idx = conn as usize;
    if idx >= MAX_TCP_CONNS {
        return Err("tcp: bad connection");
    }
    let n = crate::net::net_mut();
    let t = table();
    let accepted: usize;
    {
        let c = &mut t.conns[idx];
        if !c.used || !c.has_fd {
            return Err("tcp: closed");
        }
        if c.error {
            return Err("tcp: reset");
        }
        if !matches!(c.state, TcpState::Established | TcpState::CloseWait) {
            return Err("tcp: not connected");
        }
        if src.is_empty() {
            return Ok(Io::Done(0));
        }
        let space = TCP_TX_CAP - c.tx_len as usize;
        if space == 0 {
            return Ok(Io::Block(Wait::TcpWrite(conn as u64)));
        }
        accepted = space.min(src.len());
        let tail = (c.tx_head as usize + c.tx_len as usize) % TCP_TX_CAP;
        let first = accepted.min(TCP_TX_CAP - tail);
        c.tx_buf[tail..tail + first].copy_from_slice(&src[..first]);
        if first < accepted {
            c.tx_buf[..accepted - first].copy_from_slice(&src[first..accepted]);
        }
        c.tx_len += accepted as u16;
    }
    if accepted > 0 {
        try_send(n, t, idx);
    }
    pump_loopback(n);
    Ok(Io::Done(accepted))
}
