//! ICH9 AHCI (QEMU q35 SATA, PCI 00:1f.2 vendor 8086 device 2922): MMIO init
//! via legacy PCI CF8/CFC config space + polled READ DMA / WRITE DMA / FLUSH CACHE (LBA28).
//!
//! The ABAR is NOT in the physmap: it is mapped into a fixed kernel virtual
//! range with PRESENT|WRITABLE|PCD|NX. DMA buffers are physical frames from
//! the frame allocator, read back through the physmap window.

use crate::frames::alloc_frame;
use crate::paging::{self, NX, PCD, PRESENT, WRITABLE};
use crate::port::{io_wait, Port};
use crate::print;
use common::PHYSMAP_BASE;
use core::sync::atomic::{AtomicBool, Ordering};

/// PCI config access (legacy CF8/CFC).
const PCI_ADDR: Port = Port(0xcf8);
const PCI_DATA: Port = Port(0xcfc);

/// Fixed kernel virtual window for the 4 KiB AHCI ABAR (above the heap).
const ABAR_VIRT: u64 = 0xffff_ffff_c000_0000;

/// Sector size and per-command limit (READ/WRITE DMA: 8-bit count field, 256 = 0).
const SECTOR: usize = 512;
const MAX_SECTORS: usize = 256;

/// Spin ceiling for busy-polls (TCG is slow; generous).
const SPIN_LIMIT: u64 = 50_000_000;

static READY: AtomicBool = AtomicBool::new(false);
static mut ABAR: u64 = 0; // virtual base of the mapped ABAR

// AHCI HBA register offsets.
const GHC: u32 = 0x04;
const PI: u32 = 0x0c;
// Port 0 register block starts at 0x100, 0x80 bytes per port.
const PORT0: u32 = 0x100;
// Register offsets inside a port block.
const PX_CLB: u32 = 0x00;
const PX_CLBU: u32 = 0x04;
const PX_FB: u32 = 0x08;
const PX_FBU: u32 = 0x0c;
const PX_CMD: u32 = 0x18;
const PX_IS: u32 = 0x10;
const PX_IE: u32 = 0x14;
const PX_TFD: u32 = 0x20;
const PX_SSTS: u32 = 0x28;
const PX_SCTL: u32 = 0x2c;
const PX_SERR: u32 = 0x30;
const PX_CI: u32 = 0x38;

#[inline]
fn rd(off: u32) -> u32 {
    unsafe { core::ptr::read_volatile((ABAR + off as u64) as *const u32) }
}

#[inline]
fn wr(off: u32, val: u32) {
    unsafe { core::ptr::write_volatile((ABAR + off as u64) as *mut u32, val) }
}

#[inline]
fn poff(port: u32, reg: u32) -> u32 {
    PORT0 + port * 0x80 + reg
}

#[inline]
fn prd(port: u32, reg: u32) -> u32 {
    rd(poff(port, reg))
}

#[inline]
fn pwr(port: u32, reg: u32, val: u32) {
    wr(poff(port, reg), val)
}

fn pci_read(bus: u8, dev: u8, fun: u8, off: u8) -> u32 {
    let addr = (bus as u32) << 16
        | (dev as u32) << 11
        | (fun as u32) << 8
        | (off as u32 & 0xfc)
        | 0x8000_0000;
    PCI_ADDR.outl(addr);
    io_wait();
    PCI_DATA.inl()
}

/// Physmap alias of a physical address.
#[inline]
fn alias(phys: u64) -> *mut u8 {
    (PHYSMAP_BASE + phys) as *mut u8
}

/// Public readiness for shell error messages.
pub fn present() -> bool {
    READY.load(Ordering::Relaxed)
}

/// Enumerate, map the ABAR, bring up port 0, run IDENTIFY once.
pub fn init() {
    let dword0 = pci_read(0, 0x1f, 2, 0x00);
    let vend = dword0 & 0xffff;
    let devid = (dword0 >> 16) & 0xffff;
    if vend != 0x8086 || devid != 0x2922 {
        print!("[os] ahci: no ICH9 controller (8086:2922) at 00:1f.2\n");
        return;
    }

    let bar5 = pci_read(0, 0x1f, 2, 0x24);
    if bar5 & 1 != 0 || bar5 == 0 {
        print!("[os] ahci: BAR5 is not a 32-bit MMIO base ({:#x})\n", bar5);
        return;
    }
    let abar_phys = (bar5 & !0xfff) as u64;
    unsafe {
        if let Err(e) = paging::map_page(ABAR_VIRT, abar_phys, PRESENT | WRITABLE | PCD | NX) {
            print!("[os] ahci: {}\n", e);
            return;
        }
        ABAR = ABAR_VIRT;
    }

    // Global: enable AHCI.
    wr(GHC, rd(GHC) | (1 << 31)); // GHC.AE

    let pi = rd(PI);
    if pi & 1 == 0 {
        print!("[os] ahci: port 0 not implemented (PI={:#x})\n", pi);
        return;
    }
    let port = 0u32;

    // Stop both engines unconditionally: real hardware (and QEMU) latch
    // PX_FB/PX_CLB only on the FRE/ST 0->1 edges, so the firmware's running
    // FIS-receive engine must be fully stopped before re-programming.
    let mut cmd = prd(port, PX_CMD);
    if cmd & 1 != 0 {
        pwr(port, PX_CMD, cmd & !1); // ST off
        spin(|| prd(port, PX_CMD) & (1 << 15) == 0); // CR off
    }
    cmd = prd(port, PX_CMD);
    if cmd & (1 << 4) != 0 {
        pwr(port, PX_CMD, cmd & !(1 << 4)); // FRE off
        spin(|| prd(port, PX_CMD) & (1 << 14) == 0); // FR off
    }
    pwr(port, PX_SERR, u32::MAX); // clear SERR

    // COMRESET: reset the device + IDE core — the firmware may have left
    // it mid-state, which makes later commands abort (ERR_STAT).
    comreset(port);

    // Wait for device detect (SSTS.DET = 3). FRE comes later, right
    // before ST, so the FIS receive base latches our buffer.
    pwr(port, PX_CMD, (1 << 1) | (1 << 2)); // SUD | POD
    if !spin(|| prd(port, PX_SSTS) & 0xf == 3) {
        print!(
            "[os] ahci: no device detect on port 0 (SSTS={:#x})\n",
            prd(port, PX_SSTS)
        );
        return;
    }

    // Command list (1024 B, frame-aligned), FIS receive, command table
    // (128-byte aligned) — all physical frames, zeroed via the physmap.
    let clb = alloc_frame().expect("ahci: out of frames for command list");
    let fb = alloc_frame().expect("ahci: out of frames for FIS receive");
    let ct = alloc_frame().expect("ahci: out of frames for command table");
    unsafe {
        alias(clb).write_bytes(0, 4096);
        alias(fb).write_bytes(0, 4096);
        alias(ct).write_bytes(0, 4096);
    }
    pwr(port, PX_CLB, clb as u32);
    pwr(port, PX_CLBU, 0); // DMA-safe: all frames < 4 GiB
    pwr(port, PX_FB, fb as u32);
    pwr(port, PX_FBU, 0);
    // Pure polling: no port interrupts.
    pwr(port, PX_IE, 0);
    pwr(port, PX_IS, u32::MAX);
    // Re-enable FIS receive (0->1 edge latches PX_FB), then start the
    // command engine (0->1 edge latches PX_CLB).
    pwr(port, PX_CMD, prd(port, PX_CMD) | (1 << 4)); // FRE
    spin(|| prd(port, PX_CMD) & (1 << 14) != 0); // FR
    pwr(port, PX_CMD, prd(port, PX_CMD) | 1); // ST

    // Park the command table address in the driver for issue().
    unsafe {
        CT = ct;
    }


    // IDENTIFY DEVICE once: log model + sector count.
    let id = alloc_frame().expect("ahci: out of frames for IDENTIFY");
    if !issue(port, 0xec, 0, 1, id, Dir::Read) {
        print!("[os] ahci: IDENTIFY failed\n");
    } else {
        READY.store(true, Ordering::Relaxed);
        let words =
            unsafe { core::slice::from_raw_parts(alias(id) as *const u16, 256) };
        let sectors = words[61] as u32 * 65536 + words[60] as u32;
        let mut model = alloc::string::String::new();
        for w in &words[27..47] {
            for b in w.to_be_bytes() {
                if b.is_ascii_graphic() || b == b' ' {
                    model.push(b as char);
                }
            }
        }
        print!(
            "[os] ahci: port 0 ready, disk \"{}\", {} sectors ({} MiB)\n",
            model.trim(),
            sectors,
            sectors / 2048
        );
    }
}

static mut CT: u64 = 0; // command table physical address

/// Hold PxSCTL.DET = 1 (COMRESET) for at least 1 ms, then release it. The
/// delay is a count of MMIO reads, not `timer::sleep_ms`: recovery runs inside
/// syscalls with interrupts masked, where the tick counter does not advance
/// and a halt would never wake. (An MMIO read takes well over 100 ns, so
/// 20 000 of them are well over the 1 ms the spec asks for.)
fn comreset(port: u32) {
    pwr(port, PX_SCTL, 1);
    for _ in 0..20_000 {
        prd(port, PX_SSTS);
    }
    pwr(port, PX_SCTL, 0);
}

/// Bring port `port` back to a state where a command can be issued, after a
/// failed command or a stale `PxCI` bit (AHCI 1.3.1, 10.1.2 "Error
/// recovery"): stop the command engine (clear ST, wait for CR to clear), clear
/// PxSERR and PxIS, and — when the stop did not drain the slot (CI still set,
/// the spec says the HBA clears it when ST goes 1 -> 0) or the device is still
/// BSY/DRQ — COMRESET the device and wait for it to come back; then set ST
/// again. All waits are bounded; false = the port is still unusable.
fn recover(port: u32) -> bool {
    pwr(port, PX_CMD, prd(port, PX_CMD) & !1); // ST off
    let stopped = spin(|| prd(port, PX_CMD) & (1 << 15) == 0); // CR off
    pwr(port, PX_SERR, u32::MAX);
    pwr(port, PX_IS, u32::MAX);
    let stuck = prd(port, PX_CI) & 1 != 0 || prd(port, PX_TFD) & 0x88 != 0;
    if !stopped || stuck {
        print!("[os] ahci: port 0 still busy after stop (CI={:#x} TFD={:#x}), COMRESET\n",
               prd(port, PX_CI), prd(port, PX_TFD));
        comreset(port);
        let back = spin(|| {
            prd(port, PX_SSTS) & 0xf == 3 && prd(port, PX_TFD) & 0x88 == 0
        });
        pwr(port, PX_SERR, u32::MAX);
        pwr(port, PX_IS, u32::MAX);
        if !back || prd(port, PX_CMD) & (1 << 15) != 0 {
            print!("[os] ahci: port 0 did not come back (SSTS={:#x} TFD={:#x})\n",
                   prd(port, PX_SSTS), prd(port, PX_TFD));
            return false;
        }
    }
    pwr(port, PX_CMD, prd(port, PX_CMD) | 1); // ST on
    true
}

/// Poll until `done` or timeout. True = condition observed.
fn spin(done: impl Fn() -> bool) -> bool {
    for _ in 0..SPIN_LIMIT {
        if done() {
            return true;
        }
    }
    false
}

/// Data direction of one command.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dir {
    /// Device to host (READ DMA, IDENTIFY): PRDT describes the destination.
    Read,
    /// Host to device (WRITE DMA): command-header W bit set, PRDT describes
    /// the source.
    Write,
    /// No data phase (FLUSH CACHE): PRDTL = 0, no PRDT entry.
    None,
}

/// Build command slot 0 and run one host-to-device FIS command.
/// `count` is the number of 512-byte sectors in the data phase, `1..=256`
/// (ignored for `Dir::None`). The PRDT byte count is always `count * 512`;
/// only the ATA sector-count field wraps (256 is encoded as 0), so a
/// 256-sector transfer DMAs exactly 128 KiB. `buf_phys` must be physically
/// contiguous for the whole transfer.
fn issue(port: u32, cmd: u8, lba: u64, count: u16, buf_phys: u64, dir: Dir) -> bool {
    let ct = unsafe { CT };
    if ct == 0 {
        return false;
    }
    // A previous command left the engine stopped or a slot busy (a recovery
    // that failed): try again instead of failing forever.
    if (prd(port, PX_CI) & 1 != 0 || prd(port, PX_CMD) & 1 == 0) && !recover(port) {
        return false;
    }
    // Command header 0: DW0 = CFL(5) | W(bit 6, host-to-device data) |
    // PRDTL<<16, DW1 = 0, DW2/3 = command table phys.
    unsafe {
        let hdr = alias(clb_phys(port)) as *mut u32;
        let prdtl: u32 = if dir == Dir::None { 0 } else { 1 };
        let w: u32 = if dir == Dir::Write { 1 << 6 } else { 0 };
        core::ptr::write_volatile(hdr, 5 | w | prdtl << 16);
        core::ptr::write_volatile(hdr.add(1), 0);
        core::ptr::write_volatile(hdr.add(2), ct as u32);
        core::ptr::write_volatile(hdr.add(3), 0);

        // Command table: 64-byte CFIS, then PRDT (16 bytes per entry).
        let table = alias(ct) as *mut u8;
        table.write_bytes(0, 128);
        table.add(0).write_volatile(0x27); // H2D FIS type
        table.add(1).write_volatile(0x80); // C bit: update command register
        table.add(2).write_volatile(cmd);
        table.add(3).write_volatile(0);
        table.add(4).write_volatile(lba as u8);
        table.add(5).write_volatile((lba >> 8) as u8);
        table.add(6).write_volatile((lba >> 16) as u8);
        table.add(7).write_volatile(0xe0 | ((lba >> 24) as u8 & 0x0f)); // LBA28 device reg
        // ATA sector count: meaningful for the DMA read/write commands only
        // (8 bits; 256 sectors encode as 0).
        let fis_count = if matches!(cmd, 0xc8 | 0xca) { count as u8 } else { 0 };
        table.add(12).write_volatile(fis_count);

        if dir != Dir::None {
            // PRDT entry 0: DW0/1 = buffer phys, DW2 reserved,
            // DW3 = zero-based byte count | interrupt bit.
            let prdt = table.add(128) as *mut u32;
            core::ptr::write_volatile(prdt, buf_phys as u32);
            core::ptr::write_volatile(prdt.add(1), 0);
            core::ptr::write_volatile(prdt.add(2), 0);
            let bytes = count as u32 * SECTOR as u32;
            core::ptr::write_volatile(prdt.add(3), (bytes - 1) | (1 << 31));
        }
    }
    pwr(port, PX_IS, u32::MAX); // clear stale port status
    pwr(port, PX_CI, 1); // issue slot 0

    // Poll for completion: slot drained AND not BSY/DRQ.
    let ok = spin(|| prd(port, PX_CI) & 1 == 0 && prd(port, PX_TFD) & 0x89 == 0);
    if !ok || prd(port, PX_TFD) & 1 != 0 {
        print!(
            "[os] ahci: cmd {:#04x} lba {} timeout/error (TFD={:#x})\n",
            cmd, lba, prd(port, PX_TFD)
        );
        recover(port);
        return false;
    }
    // D2H Register FIS completion check (type 0x34 at RFIS + 0x40).
    // FIS layout: [0]=type, [1]=flags, [2]=status, [3]=error.
    let fb = (prd(port, PX_FB) as u64) | ((prd(port, PX_FBU) as u64) << 32);
    let fis = alias(fb + 0x40);
    let ty = unsafe { fis.read_volatile() };
    let st = unsafe { fis.add(2).read_volatile() };
    if ty == 0x34 && st & 0x89 != 0 {
        print!(
            "[os] ahci: cmd {:#04x} device error (status {:#x} err {:#x})\n",
            cmd,
            st,
            unsafe { fis.add(3).read_volatile() }
        );
        recover(port); // TFES stops the engine until ST is cycled
        return false;
    }
    true
}

fn clb_phys(port: u32) -> u64 {
    (prd(port, PX_CLB) as u64) | ((prd(port, PX_CLBU) as u64) << 32)
}

/// Shared READ/WRITE DMA loop: `count` sectors at `lba` <-> `buf_phys`, in
/// commands of at most `MAX_SECTORS`. LBA28 only.
fn transfer(lba: u64, count: usize, buf_phys: u64, write: bool) -> bool {
    if !READY.load(Ordering::Relaxed) || lba + count as u64 > 1 << 28 {
        return false;
    }
    let (cmd, dir) = if write {
        (0xca, Dir::Write) // WRITE DMA
    } else {
        (0xc8, Dir::Read) // READ DMA
    };
    let mut done = 0usize;
    while done < count {
        let chunk = (count - done).min(MAX_SECTORS);
        if !issue(
            0,
            cmd,
            lba + done as u64,
            chunk as u16,
            buf_phys + (done * SECTOR) as u64,
            dir,
        ) {
            return false;
        }
        done += chunk;
    }
    true
}

/// READ DMA `count` sectors at `lba` into the physically contiguous buffer.
pub fn read_lba(lba: u64, count: usize, buf_phys: u64) -> bool {
    transfer(lba, count, buf_phys, false)
}

/// WRITE DMA `count` sectors at `lba` from the physically contiguous buffer.
/// The data may still sit in the device's write cache: `flush` makes it
/// durable.
pub fn write_lba(lba: u64, count: usize, buf_phys: u64) -> bool {
    transfer(lba, count, buf_phys, true)
}

/// FLUSH CACHE (0xE7): returns once everything written so far is on the
/// medium. No data phase (PRDTL = 0).
pub fn flush() -> bool {
    READY.load(Ordering::Relaxed) && issue(0, 0xe7, 0, 0, 0, Dir::None)
}
