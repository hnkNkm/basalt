//! PCI configuration space (legacy CF8/CFC) and a boot-time scan of bus 0.
//!
//! `scan` records every function on bus 0 (vendor, device, class, header
//! type, the decoded BARs and the capability list) in a fixed table; nothing
//! is allocated and nothing is printed. Bridges are not followed (QEMU q35
//! puts its devices on bus 0). BARs are only DECODED (type and address as
//! firmware left them), never sized: sizing needs decode switched off, which
//! would disturb the framebuffer device; a driver that needs a window knows
//! its length (virtio capabilities carry one).
//!
//! Memory BARs are mapped through `map_mmio` into a kernel virtual window of
//! their own (`MMIO_BASE`, supervisor-only, uncached `PCD`, `NX`, like the
//! AHCI ABAR and the LAPIC page): 64-bit BARs may sit above 4 GiB, where the
//! physmap does not reach.
//!
//! Config access is not reentrant (two port accesses); it only runs at boot
//! and from driver init, with the BKL held.

use crate::paging::{self, NX, PCD, PRESENT, WRITABLE};
use crate::port::{io_wait, Port};
use core::sync::atomic::{AtomicU64, Ordering};

const PCI_ADDR: Port = Port(0xcf8);
const PCI_DATA: Port = Port(0xcfc);

fn addr(bus: u8, dev: u8, fun: u8, off: u8) -> u32 {
    (bus as u32) << 16 | (dev as u32) << 11 | (fun as u32) << 8 | (off as u32 & 0xfc) | 0x8000_0000
}

/// One config dword.
pub fn read(bus: u8, dev: u8, fun: u8, off: u8) -> u32 {
    PCI_ADDR.outl(addr(bus, dev, fun, off));
    io_wait();
    PCI_DATA.inl()
}

/// Write one config dword. Careful with offset 0x04: the upper half is the
/// RW1C status register, so callers write the command with 0 above it.
pub fn write(bus: u8, dev: u8, fun: u8, off: u8, val: u32) {
    PCI_ADDR.outl(addr(bus, dev, fun, off));
    io_wait();
    PCI_DATA.outl(val);
}

/// A decoded BAR.
#[derive(Clone, Copy)]
pub struct Bar {
    /// 0 = unused, 1 = I/O, 2 = 32-bit memory, 3 = 64-bit memory.
    pub kind: u8,
    pub addr: u64,
}

pub const MAX_DEVICES: usize = 32;
pub const MAX_CAPS: usize = 16;

#[derive(Clone, Copy)]
pub struct Device {
    pub bus: u8,
    pub dev: u8,
    pub fun: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub header_type: u8,
    pub bars: [Bar; 6],
    /// (capability id, config offset), in list order.
    pub caps: [(u8, u8); MAX_CAPS],
    pub ncaps: usize,
}

const EMPTY: Device = Device {
    bus: 0,
    dev: 0,
    fun: 0,
    vendor: 0,
    device: 0,
    class: 0,
    subclass: 0,
    prog_if: 0,
    header_type: 0,
    bars: [Bar { kind: 0, addr: 0 }; 6],
    caps: [(0, 0); MAX_CAPS],
    ncaps: 0,
};

static mut DEVICES: [Device; MAX_DEVICES] = [EMPTY; MAX_DEVICES];
static mut COUNT: usize = 0;

/// Everything `scan` found.
#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
pub fn devices() -> &'static [Device] {
    crate::bkl::assert_held();
    // SAFETY: written only by `scan` at boot, BKL held.
    unsafe {
        core::slice::from_raw_parts((&raw const DEVICES).cast::<Device>(), *(&raw const COUNT))
    }
}

/// First device with this vendor/device id.
pub fn find(vendor: u16, device: u16) -> Option<&'static Device> {
    devices()
        .iter()
        .find(|d| d.vendor == vendor && d.device == device)
}

impl Device {
    /// Config offset of the `n`-th capability with id `id` (vendor-specific
    /// = 0x09 can occur several times).
    pub fn cap_offsets(&self, id: u8) -> impl Iterator<Item = u8> + '_ {
        self.caps[..self.ncaps]
            .iter()
            .filter(move |c| c.0 == id)
            .map(|c| c.1)
    }
}

/// Enumerate bus 0.
#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
pub fn scan() {
    crate::bkl::assert_held();
    let mut count = 0usize;
    'scan: for dev in 0..32u8 {
        let hdr0 = read(0, dev, 0, 0x0c) >> 16 & 0xff;
        let nfun = if hdr0 & 0x80 != 0 { 8 } else { 1 };
        for fun in 0..nfun {
            let id = read(0, dev, fun, 0x00);
            if id & 0xffff == 0xffff {
                continue;
            }
            if count == MAX_DEVICES {
                break 'scan; // table full: stop the whole scan
            }
            let class = read(0, dev, fun, 0x08);
            let header_type = (read(0, dev, fun, 0x0c) >> 16 & 0x7f) as u8;
            let mut d = EMPTY;
            d.bus = 0;
            d.dev = dev;
            d.fun = fun;
            d.vendor = (id & 0xffff) as u16;
            d.device = (id >> 16) as u16;
            d.class = (class >> 24) as u8;
            d.subclass = (class >> 16) as u8;
            d.prog_if = (class >> 8) as u8;
            d.header_type = header_type;
            if header_type == 0 {
                let mut i = 0usize;
                while i < 6 {
                    let v = read(0, dev, fun, 0x10 + 4 * i as u8);
                    if v & 1 != 0 {
                        d.bars[i] = Bar {
                            kind: 1,
                            addr: (v & !3) as u64,
                        };
                    } else if v != 0 && v & 6 == 4 && i < 5 {
                        let hi = read(0, dev, fun, 0x10 + 4 * (i as u8 + 1));
                        d.bars[i] = Bar {
                            kind: 3,
                            addr: (hi as u64) << 32 | (v & !0xf) as u64,
                        };
                        i += 1; // the upper half is not a BAR of its own
                    } else if v != 0 {
                        d.bars[i] = Bar {
                            kind: 2,
                            addr: (v & !0xf) as u64,
                        };
                    }
                    i += 1;
                }
                // Capability list (status bit 4): bounded walk.
                if read(0, dev, fun, 0x04) >> 16 & (1 << 4) != 0 {
                    let mut ptr = (read(0, dev, fun, 0x34) & 0xfc) as u8;
                    for _ in 0..48 {
                        if ptr < 0x40 || d.ncaps == MAX_CAPS {
                            break;
                        }
                        let h = read(0, dev, fun, ptr);
                        d.caps[d.ncaps] = ((h & 0xff) as u8, ptr);
                        d.ncaps += 1;
                        ptr = ((h >> 8) & 0xfc) as u8;
                    }
                }
            }
            // SAFETY: boot, BKL held.
            unsafe { (&raw mut DEVICES).cast::<Device>().add(count).write(d) };
            count += 1;
        }
    }
    unsafe { *(&raw mut COUNT) = count };
}

/// Switch on memory decoding and bus mastering, and switch INTx off (the
/// drivers poll or use MSI). The status half of the dword is RW1C: written 0.
pub fn enable_device(d: &Device) {
    let cmd = read(d.bus, d.dev, d.fun, 0x04) & 0xffff;
    write(
        d.bus,
        d.dev,
        d.fun,
        0x04,
        cmd | (1 << 1) | (1 << 2) | (1 << 10),
    );
}

/// Kernel virtual window for PCI memory BARs (above the I/O APIC pages).
pub const MMIO_BASE: u64 = 0xffff_ffff_d100_0000;
/// Window size: 1 MiB, 256 pages.
const MMIO_PAGES: u64 = 256;
static NEXT_PAGE: AtomicU64 = AtomicU64::new(0);

/// Map `len` bytes of physical MMIO at `phys` (page rounded) uncached into the
/// window; returns the virtual address of `phys` itself. Boot/driver init only
/// (the kernel CR3 is active); mappings are permanent.
pub fn map_mmio(phys: u64, len: u64) -> Result<u64, &'static str> {
    let first = phys & !0xfff;
    let pages = ((phys & 0xfff) + len).div_ceil(0x1000);
    let start = NEXT_PAGE.load(Ordering::Relaxed);
    if start + pages > MMIO_PAGES {
        return Err("pci: mmio window full");
    }
    for p in 0..pages {
        // SAFETY: kernel CR3 active; the VA is in our window and unused.
        unsafe {
            paging::map_page(
                MMIO_BASE + (start + p) * 0x1000,
                first + p * 0x1000,
                PRESENT | WRITABLE | PCD | NX,
            )?;
        }
    }
    NEXT_PAGE.store(start + pages, Ordering::Relaxed);
    Ok(MMIO_BASE + start * 0x1000 + (phys & 0xfff))
}
