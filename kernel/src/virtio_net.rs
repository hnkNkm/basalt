//! virtio-net, virtio 1.x ("modern") over PCI. No legacy interface, no MSI-X:
//! the queues are polled (see `net::tick`).
//!
//! Features: only `VIRTIO_F_VERSION_1` and `VIRTIO_NET_F_MAC` are negotiated,
//! so there are no offloads, no mergeable buffers and no control queue, and
//! every frame carries the 12-byte `virtio_net_hdr` (all zero on TX, ignored
//! on RX). Init order (virtio 1.x 3.1): reset, ACKNOWLEDGE, DRIVER, read and
//! write features, FEATURES_OK (and check it stuck), queues, DRIVER_OK.
//!
//! Queues: queue 0 = receiveq, queue 1 = transmitq, split virtqueues of
//! `QSIZE` = 32 entries. With the modern interface the descriptor table, the
//! available ring and the used ring have independent physical addresses, and
//! each is far smaller than a frame (16*32 = 512 B, 4 + 2*32 + 2, 4 + 8*32 +
//! 2), so each gets one frame of its own and no contiguous allocation is
//! needed. All DMA memory is frames that are never freed: 3 per queue, 16
//! frames of 32 RX buffers (2 KiB each, one descriptor each, device-writable)
//! and 8 frames of 16 TX buffers. A descriptor belongs to the device from the
//! moment its index is published in the available ring until it shows up in
//! the used ring; the driver touches the buffer only outside that window. Two
//! bitmasks (`rx_posted`, `tx_inflight`) enforce it: a used entry for an id
//! that is not outstanding (or of an impossible length) is ignored and
//! counted, so a misbehaving device cannot make a buffer be posted twice or
//! reused while in flight. Queue size is exactly `QSIZE`; a device offering
//! fewer entries, a notify offset outside the notify capability or a
//! capability that is too short fails init (no NIC; boot continues).
//! `poll` hands up at most `RX_BUDGET` frames per call.
//! Both queues suppress device interrupts (`VRING_AVAIL_F_NO_INTERRUPT`).
//!
//! Memory ordering: descriptor and ring writes are volatile and followed by a
//! `SeqCst` fence before the index that publishes them (and before the
//! notification); the used index is read, then an `Acquire` fence, then the
//! used element.
//!
//! Everything here runs under the BKL and never waits for the device: init
//! has bounded polls, `transmit` drops the frame when no buffer is free.

use crate::frames::alloc_frame;
use crate::pci;
use common::PHYSMAP_BASE;
use core::mem::MaybeUninit;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};

const VENDOR: u16 = 0x1af4;
/// Modern transitional-free virtio-net: 0x1040 + device type 1.
const DEVICE_NET: u16 = 0x1041;

const QSIZE: u16 = 32;
const RX_BUFS: usize = 32;
const TX_BUFS: usize = 16;
const BUF_SIZE: usize = 2048;
const NET_HDR: usize = 12;
/// Frames `poll` hands up per call: a flood cannot hold the boot CPU (IF=0,
/// BKL held) for longer than this; the rest waits for the next tick.
const RX_BUDGET: usize = 32;

const CAP_VENDOR: u8 = 0x09;
const CFG_COMMON: u8 = 1;
const CFG_NOTIFY: u8 = 2;
const CFG_DEVICE: u8 = 4;

const ST_ACK: u8 = 1;
const ST_DRIVER: u8 = 2;
const ST_DRIVER_OK: u8 = 4;
const ST_FEATURES_OK: u8 = 8;
const ST_FAILED: u8 = 0x80;

const F_NET_MAC_LO: u32 = 1 << 5;
const F_VERSION_1_HI: u32 = 1;

const DESC_F_WRITE: u16 = 2;
const AVAIL_F_NO_INTERRUPT: u16 = 1;

// virtio_pci_common_cfg offsets.
const C_DEV_FEAT_SEL: usize = 0x00;
const C_DEV_FEAT: usize = 0x04;
const C_DRV_FEAT_SEL: usize = 0x08;
const C_DRV_FEAT: usize = 0x0c;
const C_STATUS: usize = 0x14;
const C_Q_SELECT: usize = 0x16;
const C_Q_SIZE: usize = 0x18;
const C_Q_MSIX: usize = 0x1a;
const C_Q_ENABLE: usize = 0x1c;
const C_Q_NOTIFY_OFF: usize = 0x1e;
const C_Q_DESC: usize = 0x20;
const C_Q_AVAIL: usize = 0x28;
const C_Q_USED: usize = 0x30;

struct Queue {
    size: u16,
    desc: u64,
    avail: u64,
    used: u64,
    /// Virtual address of this queue's notify register.
    notify: u64,
    last_used: u16,
    avail_idx: u16,
}

struct Nic {
    mac: [u8; 6],
    rx: Queue,
    tx: Queue,
    rx_buf: [u64; RX_BUFS],
    tx_buf: [u64; TX_BUFS],
    /// Bit i set = RX buffer i is posted (owned by the device). A used entry
    /// for any other id is bogus and ignored, so a buffer is never posted
    /// twice.
    rx_posted: u32,
    /// Bit i set = TX buffer i is in flight (owned by the device); clear =
    /// free. A completion for a clear bit is bogus and ignored.
    tx_inflight: u32,
    stats: NicStats,
}

/// Driver-level drop counters.
#[allow(dead_code)]
#[derive(Clone, Copy, Default)]
pub struct NicStats {
    /// Used entries for a buffer not outstanding, or of an impossible length.
    pub rx_bad_completion: u64,
    pub tx_bad_completion: u64,
    /// Frames dropped because every TX buffer was in flight.
    pub tx_ring_full: u64,
}

/// Counters of the NIC (None without one). For a debugger; no consumer yet.
#[allow(dead_code)]
pub fn stats() -> Option<NicStats> {
    nic().map(|n| n.stats)
}

static mut NIC: Option<Nic> = None;

#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
fn nic() -> Option<&'static mut Nic> {
    crate::bkl::assert_held();
    // SAFETY: BKL held; one accessor at a time (callers do not nest it).
    unsafe { (*(&raw mut NIC)).as_mut() }
}

fn va(pa: u64) -> u64 {
    PHYSMAP_BASE + pa
}

unsafe fn r8(a: u64) -> u8 {
    read_volatile(a as *const u8)
}
unsafe fn w8(a: u64, v: u8) {
    write_volatile(a as *mut u8, v)
}
unsafe fn r16(a: u64) -> u16 {
    read_volatile(a as *const u16)
}
unsafe fn w16(a: u64, v: u16) {
    write_volatile(a as *mut u16, v)
}
unsafe fn r32(a: u64) -> u32 {
    read_volatile(a as *const u32)
}
unsafe fn w32(a: u64, v: u32) {
    write_volatile(a as *mut u32, v)
}

/// A zeroed DMA frame.
fn dma_frame() -> Result<u64, &'static str> {
    let f = alloc_frame().ok_or("out of frames")?;
    // SAFETY: a fresh frame reached through the physmap.
    unsafe { (va(f) as *mut u8).write_bytes(0, 4096) };
    Ok(f)
}

/// Program queue `index` and return it enabled, with the device told where
/// everything is. `notify_base`/`mult`/`notify_len` locate its notify register
/// and bound the offset the device reports. The queue size is exactly
/// `QSIZE`: the rings are laid out for it, so a device offering fewer entries
/// is refused instead of being driven past its limit.
fn setup_queue(
    common: u64,
    index: u16,
    notify_base: u64,
    mult: u32,
    notify_len: u64,
) -> Result<Queue, &'static str> {
    // SAFETY: `common` maps the device's common configuration structure.
    unsafe {
        w16(common + C_Q_SELECT as u64, index);
        let max = r16(common + C_Q_SIZE as u64);
        if max < QSIZE {
            return Err("queue smaller than 32 entries");
        }
        let noff = r16(common + C_Q_NOTIFY_OFF as u64) as u64;
        if noff * mult as u64 + 2 > notify_len {
            return Err("queue notify offset outside the notify capability");
        }
        w16(common + C_Q_SIZE as u64, QSIZE);
        let desc = dma_frame()?;
        let avail = dma_frame()?;
        let used = dma_frame()?;
        // No interrupts from the device for this queue (we poll).
        w16(va(avail), AVAIL_F_NO_INTERRUPT);
        w32(common + C_Q_DESC as u64, desc as u32);
        w32(common + C_Q_DESC as u64 + 4, (desc >> 32) as u32);
        w32(common + C_Q_AVAIL as u64, avail as u32);
        w32(common + C_Q_AVAIL as u64 + 4, (avail >> 32) as u32);
        w32(common + C_Q_USED as u64, used as u32);
        w32(common + C_Q_USED as u64 + 4, (used >> 32) as u32);
        w16(common + C_Q_MSIX as u64, 0xffff); // NO_VECTOR
        w16(common + C_Q_ENABLE as u64, 1);
        Ok(Queue {
            size: QSIZE,
            desc,
            avail,
            used,
            notify: notify_base + noff * mult as u64,
            last_used: 0,
            avail_idx: 0,
        })
    }
}

/// Descriptor `i` of `q`: address, length, flags (next = 0).
unsafe fn set_desc(q: &Queue, i: usize, addr: u64, len: u32, flags: u16) {
    let d = va(q.desc) + 16 * i as u64;
    write_volatile(d as *mut u64, addr);
    write_volatile((d + 8) as *mut u32, len);
    write_volatile((d + 12) as *mut u16, flags);
    write_volatile((d + 14) as *mut u16, 0);
}

/// Publish descriptor `id` in the available ring and bump the index.
unsafe fn publish(q: &mut Queue, id: u16) {
    let slot = (q.avail_idx % q.size) as u64;
    w16(va(q.avail) + 4 + 2 * slot, id);
    fence(Ordering::SeqCst); // the entry before the index that exposes it
    q.avail_idx = q.avail_idx.wrapping_add(1);
    w16(va(q.avail) + 2, q.avail_idx);
    fence(Ordering::SeqCst); // the index before the notification
}

unsafe fn notify(q: &Queue, index: u16) {
    w16(q.notify, index);
}

fn fail(common: u64, why: &'static str) -> Result<[u8; 6], &'static str> {
    // SAFETY: best-effort FAILED status; `common` is mapped.
    unsafe { w8(common + C_STATUS as u64, ST_FAILED) };
    Err(why)
}

/// Find and initialize the virtio-net device. `None` = there is none (the
/// normal `NET=0` case: nothing is printed); `Some(Err)` = there is one and
/// it could not be brought up.
pub fn init() -> Option<Result<[u8; 6], &'static str>> {
    let d = pci::find(VENDOR, DEVICE_NET)?;
    Some(init_device(d))
}

#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
fn init_device(d: &pci::Device) -> Result<[u8; 6], &'static str> {
    // Vendor capabilities: where the structures live.
    let (mut common, mut notify_c, mut devcfg) = (None, None, None);
    let mut mult = 0u32;
    for off in d.cap_offsets(CAP_VENDOR) {
        // The fields are read at off+4..off+16 (dwords): off+16 must stay a
        // valid config offset (<= 0xfc), and the capability must be long
        // enough to hold what is read from it.
        if off > 0xec {
            continue;
        }
        let h = pci::read(d.bus, d.dev, d.fun, off);
        let cap_len = (h >> 16) & 0xff;
        let cfg_type = (h >> 24) as u8;
        if cap_len < 16 || (cfg_type == CFG_NOTIFY && cap_len < 20) {
            continue;
        }
        let bar = (pci::read(d.bus, d.dev, d.fun, off + 4) & 0xff) as usize;
        let offset = pci::read(d.bus, d.dev, d.fun, off + 8) as u64;
        let length = pci::read(d.bus, d.dev, d.fun, off + 12) as u64;
        let entry = (bar, offset, length);
        match cfg_type {
            CFG_COMMON => common = Some(entry),
            CFG_NOTIFY => {
                notify_c = Some(entry);
                mult = pci::read(d.bus, d.dev, d.fun, off + 16);
            }
            CFG_DEVICE => devcfg = Some(entry),
            _ => {}
        }
    }
    let (Some(common), Some(notify_c), Some(devcfg)) = (common, notify_c, devcfg) else {
        return Err("missing virtio capabilities");
    };
    if common.2 < 0x38 || devcfg.2 < 6 || notify_c.2 < 2 {
        return Err("virtio capability too short");
    }
    // The three structures live in one BAR (QEMU: BAR 4): map their union.
    let bar = common.0;
    if notify_c.0 != bar || devcfg.0 != bar || bar >= 6 || d.bars[bar].kind < 2 {
        return Err("virtio structures not in one memory BAR");
    }
    let lo = common.1.min(notify_c.1).min(devcfg.1);
    let hi = (common.1 + common.2)
        .max(notify_c.1 + notify_c.2)
        .max(devcfg.1 + devcfg.2);
    pci::enable_device(d);
    let base = pci::map_mmio(d.bars[bar].addr + lo, hi - lo)?;
    let at = |c: (usize, u64, u64)| base + (c.1 - lo);
    let (common_va, notify_va, dev_va) = (at(common), at(notify_c), at(devcfg));

    // SAFETY: the three addresses are mapped uncached MMIO of the device.
    unsafe {
        let st = common_va + C_STATUS as u64;
        // Reset, then wait (bounded) for the device to report 0.
        w8(st, 0);
        let mut n = 0;
        while r8(st) != 0 {
            n += 1;
            if n > 1_000_000 {
                return Err("device did not reset");
            }
        }
        w8(st, ST_ACK);
        w8(st, ST_ACK | ST_DRIVER);
        // Features: VERSION_1 (bit 32) and MAC (bit 5), nothing else.
        w32(common_va + C_DEV_FEAT_SEL as u64, 0);
        let lo_f = r32(common_va + C_DEV_FEAT as u64);
        w32(common_va + C_DEV_FEAT_SEL as u64, 1);
        let hi_f = r32(common_va + C_DEV_FEAT as u64);
        if hi_f & F_VERSION_1_HI == 0 {
            return fail(common_va, "device is not virtio 1.x");
        }
        if lo_f & F_NET_MAC_LO == 0 {
            return fail(common_va, "device has no MAC feature");
        }
        w32(common_va + C_DRV_FEAT_SEL as u64, 0);
        w32(common_va + C_DRV_FEAT as u64, F_NET_MAC_LO);
        w32(common_va + C_DRV_FEAT_SEL as u64, 1);
        w32(common_va + C_DRV_FEAT as u64, F_VERSION_1_HI);
        w8(st, ST_ACK | ST_DRIVER | ST_FEATURES_OK);
        if r8(st) & ST_FEATURES_OK == 0 {
            return fail(common_va, "device rejected the features");
        }

        let rx = match setup_queue(common_va, 0, notify_va, mult, notify_c.2) {
            Ok(q) => q,
            Err(e) => return fail(common_va, e),
        };
        let tx = match setup_queue(common_va, 1, notify_va, mult, notify_c.2) {
            Ok(q) => q,
            Err(e) => return fail(common_va, e),
        };
        let mut nic = Nic {
            mac: [0; 6],
            rx,
            tx,
            rx_buf: [0; RX_BUFS],
            tx_buf: [0; TX_BUFS],
            rx_posted: u32::MAX, // all RX_BUFS (32) get posted below
            tx_inflight: 0,
            stats: NicStats::default(),
        };
        // Buffers: two 2 KiB buffers per frame.
        let mut i = 0;
        while i < RX_BUFS {
            let f = match dma_frame() {
                Ok(f) => f,
                Err(e) => return fail(common_va, e),
            };
            nic.rx_buf[i] = f;
            nic.rx_buf[i + 1] = f + BUF_SIZE as u64;
            i += 2;
        }
        let mut i = 0;
        while i < TX_BUFS {
            let f = match dma_frame() {
                Ok(f) => f,
                Err(e) => return fail(common_va, e),
            };
            nic.tx_buf[i] = f;
            nic.tx_buf[i + 1] = f + BUF_SIZE as u64;
            i += 2;
        }
        for i in 0..RX_BUFS {
            set_desc(&nic.rx, i, nic.rx_buf[i], BUF_SIZE as u32, DESC_F_WRITE);
            publish(&mut nic.rx, i as u16);
        }
        for i in 0..TX_BUFS {
            set_desc(&nic.tx, i, nic.tx_buf[i], 0, 0);
        }
        for i in 0..6 {
            nic.mac[i] = r8(dev_va + i as u64);
        }
        w8(st, ST_ACK | ST_DRIVER | ST_FEATURES_OK | ST_DRIVER_OK);
        notify(&nic.rx, 0);
        let mac = nic.mac;
        *(&raw mut NIC) = Some(nic);
        Ok(mac)
    }
}

/// Move received frames (header stripped) to `on_frame`, at most `RX_BUDGET`
/// per call, reposting each buffer first. The frame is copied to a stack
/// buffer so no driver borrow is live while `on_frame` (which may transmit)
/// runs. A used entry is trusted only for a buffer the driver has posted
/// (`rx_posted`); anything else is counted and ignored. Never waits.
pub fn poll(mut on_frame: impl FnMut(&[u8])) {
    // Uninitialized on purpose: an empty ring must not cost a 2 KiB memset.
    let mut frame = MaybeUninit::<[u8; BUF_SIZE]>::uninit();
    let mut handled = 0;
    while handled < RX_BUDGET {
        let got = {
            let Some(n) = nic() else { return };
            // SAFETY: ring memory is ours; the device wrote the used entry
            // before the index we read.
            unsafe {
                let used = va(n.rx.used);
                if r16(used + 2) == n.rx.last_used {
                    return;
                }
                fence(Ordering::Acquire);
                let slot = (n.rx.last_used % n.rx.size) as u64;
                let id = r32(used + 4 + 8 * slot) as usize;
                let len = r32(used + 8 + 8 * slot) as usize;
                n.rx.last_used = n.rx.last_used.wrapping_add(1);
                handled += 1;
                if id >= RX_BUFS || n.rx_posted & (1 << id) == 0 {
                    n.stats.rx_bad_completion += 1;
                    continue;
                }
                n.rx_posted &= !(1 << id);
                let mut got = None;
                if len > NET_HDR && len <= BUF_SIZE {
                    core::ptr::copy_nonoverlapping(
                        (va(n.rx_buf[id]) + NET_HDR as u64) as *const u8,
                        frame.as_mut_ptr() as *mut u8,
                        len - NET_HDR,
                    );
                    got = Some(len - NET_HDR);
                } else {
                    n.stats.rx_bad_completion += 1;
                }
                // The buffer goes back to the device.
                publish(&mut n.rx, id as u16);
                n.rx_posted |= 1 << id;
                notify(&n.rx, 0);
                got
            }
        };
        if let Some(len) = got {
            // SAFETY: the first `len` bytes were just written above.
            let f = unsafe { core::slice::from_raw_parts(frame.as_ptr() as *const u8, len) };
            on_frame(f);
        }
    }
}

/// Queue one Ethernet frame (<= 1514 bytes) for transmission. False = dropped
/// (no NIC, too long, or every TX buffer is still owned by the device); never
/// waits.
pub fn transmit(frame: &[u8]) -> bool {
    let Some(n) = nic() else { return false };
    if frame.len() > BUF_SIZE - NET_HDR {
        return false;
    }
    // SAFETY: as in `poll`; a TX buffer is written only while the driver
    // owns it (in-flight bit clear).
    unsafe {
        // Reclaim buffers the device finished (at most one ring's worth per
        // call): only ids that are really in flight count.
        let used = va(n.tx.used);
        let mut reclaimed = 0;
        while r16(used + 2) != n.tx.last_used && reclaimed < QSIZE {
            fence(Ordering::Acquire);
            let slot = (n.tx.last_used % n.tx.size) as u64;
            let id = r32(used + 4 + 8 * slot) as usize;
            n.tx.last_used = n.tx.last_used.wrapping_add(1);
            reclaimed += 1;
            if id < TX_BUFS && n.tx_inflight & (1 << id) != 0 {
                n.tx_inflight &= !(1 << id);
            } else {
                n.stats.tx_bad_completion += 1;
            }
        }
        let free = !n.tx_inflight & ((1u32 << TX_BUFS) - 1);
        if free == 0 {
            n.stats.tx_ring_full += 1;
            return false;
        }
        let id = free.trailing_zeros() as usize;
        n.tx_inflight |= 1 << id;
        let buf = va(n.tx_buf[id]) as *mut u8;
        buf.write_bytes(0, NET_HDR);
        core::ptr::copy_nonoverlapping(frame.as_ptr(), buf.add(NET_HDR), frame.len());
        set_desc(&n.tx, id, n.tx_buf[id], (NET_HDR + frame.len()) as u32, 0);
        publish(&mut n.tx, id as u16);
        notify(&n.tx, 1);
    }
    true
}
