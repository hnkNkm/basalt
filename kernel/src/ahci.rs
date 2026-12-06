//! ICH9 AHCI (QEMU q35 SATA, PCI 00:1f.2 vendor 8086 device 2922): MMIO init
//! via legacy PCI CF8/CFC config space + READ DMA / WRITE DMA / FLUSH CACHE (LBA28).
//!
//! Completion has two modes. In APIC mode, when the device has an MSI
//! capability, completions raise an MSI on `irq::VEC_AHCI` and the command
//! wait is `wait_done`: `sti; hlt` with the LAPIC TPR raised so that only the
//! AHCI vector and a watchdog tick can interrupt it (see `wait_done` for why
//! that is sound inside syscalls). Otherwise (PIC fallback, no MSI, or an MSI
//! that stops arriving) completion is polled, as before.
//!
//! The ABAR is NOT in the physmap: it is mapped into a fixed kernel virtual
//! range with PRESENT|WRITABLE|PCD|NX. DMA buffers are physical frames from
//! the frame allocator, read back through the physmap window.

use crate::frames::alloc_frame;
use crate::paging::{self, NX, PCD, PRESENT, WRITABLE};
use crate::port::{io_wait, Port};
use crate::print;
use common::PHYSMAP_BASE;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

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
/// Completion by MSI + hlt (true) or by polling (false).
static IRQ_MODE: AtomicBool = AtomicBool::new(false);
/// PxIS bits collected by `on_irq` since the last `issue` started.
static IS_ACCUM: AtomicU32 = AtomicU32::new(0);
/// Commands in a row that finished (after at least one idle wake) without an
/// MSI having arrived; `MSI_MISS_LIMIT` of them switch to polling for good.
static MSI_MISSES: AtomicU32 = AtomicU32::new(0);
const MSI_MISS_LIMIT: u32 = 8;

/// Hard limit for one command in interrupt mode, in 100 Hz ticks (10 s). The
/// watchdog tick keeps counting while TPR is raised, so this is wall time.
const WAIT_TIMEOUT_TICKS: u64 = 1000;
/// TPR value during the wait: priority classes 0..=3 (vectors 0..=63, i.e.
/// the timer 32 and the keyboard 33) are held pending; class 4 (0x40 AHCI,
/// 0x41 watchdog) gets through.
const WAIT_TPR: u8 = 0x30;

// Fatal PxIS error bits: IFS (27), HBDS (28), HBFS (29), TFES (30).
const IS_ERR: u32 = 0x7800_0000;
// PxIE: D2H register FIS (0), PIO setup (1), set device bits (3) + errors.
const PX_IE_MASK: u32 = (1 << 0) | (1 << 1) | (1 << 3) | IS_ERR;
static mut ABAR: u64 = 0; // virtual base of the mapped ABAR

// AHCI HBA register offsets.
const GHC: u32 = 0x04;
const HBA_IS: u32 = 0x08;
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

fn pci_addr(bus: u8, dev: u8, fun: u8, off: u8) -> u32 {
    (bus as u32) << 16 | (dev as u32) << 11 | (fun as u32) << 8 | (off as u32 & 0xfc) | 0x8000_0000
}

fn pci_read(bus: u8, dev: u8, fun: u8, off: u8) -> u32 {
    PCI_ADDR.outl(pci_addr(bus, dev, fun, off));
    io_wait();
    PCI_DATA.inl()
}

/// Write one config dword. Careful with offset 0x04: the upper half is the
/// RW1C status register, so callers write the command with 0 above it.
fn pci_write(bus: u8, dev: u8, fun: u8, off: u8, val: u32) {
    PCI_ADDR.outl(pci_addr(bus, dev, fun, off));
    io_wait();
    PCI_DATA.outl(val);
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

    // Global: enable AHCI, interrupts off until the MSI is set up (firmware
    // may have left GHC.IE on).
    wr(GHC, (rd(GHC) | (1 << 31)) & !(1 << 1)); // AE on, IE off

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
    // No port interrupts until `enable_irq` (after the engine is running).
    pwr(port, PX_IE, 0);
    clear_is(port);
    // Re-enable FIS receive (0->1 edge latches PX_FB), then start the
    // command engine (0->1 edge latches PX_CLB).
    pwr(port, PX_CMD, prd(port, PX_CMD) | (1 << 4)); // FRE
    spin(|| prd(port, PX_CMD) & (1 << 14) != 0); // FR
    pwr(port, PX_CMD, prd(port, PX_CMD) | 1); // ST

    // Park the command table address in the driver for issue().
    unsafe {
        CT = ct;
    }

    // Interrupt-driven completion if possible, before the first command.
    match enable_irq(port) {
        Ok(()) => print!("[os] ahci: msi vector {:#x}\n", crate::irq::VEC_AHCI),
        Err(reason) => print!("[os] ahci: polling ({})\n", reason),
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

/// Clear PxIS and the port's bit in the HBA IS register (both are RW1C; a
/// stale IS bit would suppress the next MSI on real hardware).
fn clear_is(port: u32) {
    pwr(port, PX_IS, u32::MAX);
    wr(HBA_IS, 1 << port);
}

/// Try to switch completion to MSI: find the MSI capability, program it for
/// `VEC_AHCI` aimed at this CPU's LAPIC, disable INTx, then enable the port
/// and HBA interrupts. `Err` leaves the polling path untouched.
fn enable_irq(port: u32) -> Result<(), &'static str> {
    if !crate::irq::apic_mode() {
        return Err("pic fallback");
    }
    const B: u8 = 0;
    const D: u8 = 0x1f;
    const F: u8 = 2;
    // Status bit 4: capability list present; pointer at 0x34.
    if pci_read(B, D, F, 0x04) >> 16 & (1 << 4) == 0 {
        return Err("no pci capability list");
    }
    let mut ptr = (pci_read(B, D, F, 0x34) & 0xfc) as u8;
    let mut cap = 0u8;
    // Bounded walk: a legal list has at most (256 - 0x40) / 4 entries.
    for _ in 0..48 {
        if ptr < 0x40 {
            break;
        }
        let hdr = pci_read(B, D, F, ptr);
        if hdr & 0xff == 0x05 {
            cap = ptr;
            break;
        }
        ptr = ((hdr >> 8) & 0xfc) as u8;
    }
    if cap == 0 {
        return Err("no msi capability");
    }
    let hdr = pci_read(B, D, F, cap);
    let ctrl = (hdr >> 16) as u16;
    let is64 = ctrl & (1 << 7) != 0;
    let maskable = ctrl & (1 << 8) != 0;
    // Highest config-space byte the layout touches (dword accesses): header,
    // address (+ upper half), data, optional mask. A capability near the end
    // of the 256-byte space (0xF0..=0xFC) could run past it, and the `u8`
    // offsets below would wrap into the header: skip MSI instead.
    let end = cap as usize
        + match (is64, maskable) {
            (false, false) => 12,
            (false, true) | (true, false) => 16,
            (true, true) => 20,
        };
    if end > 256 {
        return Err("msi capability runs past config space");
    }
    print!(
        "[os] ahci: msi capability at {:#x} ({}-bit address, per-vector masking {})\n",
        cap,
        if is64 { 64 } else { 32 },
        if maskable { "yes" } else { "no" }
    );
    // Message address: fixed destination = this CPU's LAPIC, physical mode.
    let addr = 0xfee0_0000u32 | (crate::apic::id() as u32) << 12;
    pci_write(B, D, F, cap + 4, addr);
    let data_off = if is64 {
        pci_write(B, D, F, cap + 8, 0); // address bits 63:32
        cap + 12
    } else {
        cap + 8
    };
    // Message data: vector, fixed delivery, edge (bits 15:8 and 16+ zero).
    pci_write(B, D, F, data_off, crate::irq::VEC_AHCI);
    if maskable {
        pci_write(B, D, F, data_off + 4, 0); // mask bits: vector 0 unmasked
    }
    // One message (MME = 0) and MSI enable; id/next in the low half are RO.
    let new_ctrl = (ctrl | 1) & !(0x7 << 4);
    pci_write(B, D, F, cap, (new_ctrl as u32) << 16 | (hdr & 0xffff));
    // Bus master and memory space stay on; INTx off (command bit 10). The
    // status half of this dword is RW1C: write zeros there.
    let cmd = pci_read(B, D, F, 0x04) & 0xffff;
    pci_write(B, D, F, 0x04, cmd | (1 << 1) | (1 << 2) | (1 << 10));

    clear_is(port);
    pwr(port, PX_IE, PX_IE_MASK);
    wr(GHC, rd(GHC) | (1 << 1)); // GHC.IE
    IRQ_MODE.store(true, Ordering::Relaxed);
    Ok(())
}

/// Stop using interrupts (the MSI stopped arriving): back to polling.
fn disable_irq(port: u32) {
    IRQ_MODE.store(false, Ordering::Relaxed);
    pwr(port, PX_IE, 0);
    wr(GHC, rd(GHC) & !(1 << 1));
    clear_is(port);
    print!("[os] ahci: msi not arriving, polling from now on\n");
}

/// MSI handler body (vector `VEC_AHCI`), IRQ context at any point where IF=1
/// (the command wait, or after a wait that already saw completion by
/// polling). Touches only AHCI MMIO and atomics: collect port 0's PxIS into
/// `IS_ACCUM`, then clear it and the HBA IS bit (write-1-to-clear). The EOI
/// is the caller's.
pub fn on_irq() {
    let is = prd(0, PX_IS);
    if is != 0 {
        IS_ACCUM.fetch_or(is, Ordering::Relaxed);
        pwr(0, PX_IS, is);
    }
    wr(HBA_IS, 1);
}

/// Wait until slot 0 has drained and the device is neither BSY nor DRQ.
/// True = completed; false = timed out.
///
/// Polling mode spins on the registers. Interrupt mode is `sti; hlt; cli`
/// (`irq::idle_once`) with the checks re-done after every wake, and is the
/// delicate part: `issue` runs inside syscalls with IF=0, usually under a live
/// `&mut` into `Sched`/the fd table, and the timer/keyboard handlers mutate
/// that state, so IF=1 is only acceptable if those two cannot run. So:
///
/// - TPR is raised to `WAIT_TPR` (0x30): classes 0..=3, hence timer 32 and
///   keyboard 33, stay pending in the IRR; only class 4 gets through.
/// - Class 4 holds exactly two vectors, both "pure" (`idt::pure_vector`: MMIO
///   and atomics only, no `Sched`, no `deliver_signals` tail): 0x40, the
///   AHCI MSI, and 0x41, a watchdog tick. The LAPIC timer is pointed at 0x41
///   for the duration of the wait, which gives the wait a clock that does not
///   depend on the masked vector 32: a timer tick is counted (none is lost)
///   but `wake_sleepers` runs only on the next normal tick. Without this, a
///   lost MSI would leave `hlt` with no wake-up source at all, and the
///   timeout could not be checked.
/// - TPR, the LVT vector and IF are restored before returning.
///
/// Held-back interrupts are delivered once the caller has IF=1 again. The
/// IRR keeps one bit per vector, so keystrokes arriving during a long command
/// are coalesced into one keyboard interrupt (as with any other IF=0
/// syscall window); timer ticks are not lost.
///
/// SMP: the MSI is routed to the boot CPU (`enable_irq`), and COMPLETION IS
/// ALWAYS DECIDED BY PxCI/PxTFD, on every CPU: the MSI is only a wake hint
/// (`on_irq` may even clear PxIS; the error decision in `issue_cmd` uses PxTFD
/// and the D2H FIS, not a PxIS the waiter happened to see). A stale MSI from
/// another CPU's earlier command, arriving during a later boot-CPU wait,
/// merely wakes the `hlt` and `done()` is re-checked. An AP never gets the
/// MSI, so an AP waiter polls with the same bounded `SPIN_LIMIT` and the same
/// recovery path; only the boot CPU uses the TPR-gated `sti; hlt` wait.
fn wait_done(port: u32) -> bool {
    let done = || prd(port, PX_CI) & 1 == 0 && prd(port, PX_TFD) & 0x89 == 0;
    if !crate::percpu::is_bsp() {
        return spin_timed(done);
    }
    if !IRQ_MODE.load(Ordering::Relaxed) {
        return spin(done);
    }
    if done() {
        return true;
    }
    let msi_before = crate::irq::AHCI_COUNT.load(Ordering::Relaxed);
    let old_tpr = crate::apic::tpr();
    crate::apic::set_tpr(WAIT_TPR);
    crate::apic::set_timer_vector(crate::irq::VEC_TIMER_WAIT);
    let deadline = crate::timer::ticks() + WAIT_TIMEOUT_TICKS;
    let mut idled = false;
    let ok = loop {
        if done() {
            break true;
        }
        if crate::timer::ticks() >= deadline {
            break false;
        }
        crate::irq::idle_once();
        idled = true;
    };
    crate::apic::set_timer_vector(crate::irq::VEC_TIMER);
    crate::apic::set_tpr(old_tpr);
    // A command that completed without any MSI after we had to idle means the
    // interrupt is not reaching us (the watchdog tick found it done). A few
    // in a row: give up on interrupts and poll.
    if ok && idled {
        if crate::irq::AHCI_COUNT.load(Ordering::Relaxed) == msi_before {
            if MSI_MISSES.fetch_add(1, Ordering::Relaxed) + 1 >= MSI_MISS_LIMIT {
                disable_irq(port);
            }
        } else {
            MSI_MISSES.store(0, Ordering::Relaxed);
        }
    }
    ok
}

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
    clear_is(port);
    let stuck = prd(port, PX_CI) & 1 != 0 || prd(port, PX_TFD) & 0x88 != 0;
    if !stopped || stuck {
        print!("[os] ahci: port 0 still busy after stop (CI={:#x} TFD={:#x}), COMRESET\n",
               prd(port, PX_CI), prd(port, PX_TFD));
        comreset(port);
        let back = spin(|| {
            prd(port, PX_SSTS) & 0xf == 3 && prd(port, PX_TFD) & 0x88 == 0
        });
        pwr(port, PX_SERR, u32::MAX);
        clear_is(port);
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

/// An AP's wait: poll with the same recovery path, bounded by the same ~10 s as
/// the boot CPU's (`WAIT_TIMEOUT_TICKS` ticks) on a clock that works with IF=0:
/// this CPU's own periodic LAPIC timer. Its current count falls from the
/// per-tick reload value, so a rise between two reads is one wrap = one tick;
/// a loop iteration is far shorter than a tick. `SPIN_LIMIT` stays as a second
/// bound in case the timer does not run.
fn spin_timed(done: impl Fn() -> bool) -> bool {
    let mut last = crate::apic::timer_current();
    let mut wraps = 0u64;
    for _ in 0..SPIN_LIMIT {
        if done() {
            return true;
        }
        let c = crate::apic::timer_current();
        if c > last {
            wraps += 1;
            if wraps >= WAIT_TIMEOUT_TICKS {
                return false;
            }
        }
        last = c;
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
    // The whole command runs with IF=0: only `wait_done` opens a controlled
    // interrupt window, so no AHCI MSI can land between building the command
    // and issuing it. The caller's IF (1 in the kernel shell, 0 in syscalls)
    // is restored afterwards.
    let was_enabled = crate::irq::save_and_disable();
    let ok = issue_cmd(port, cmd, lba, count, buf_phys, dir);
    crate::irq::restore(was_enabled);
    ok
}

fn issue_cmd(port: u32, cmd: u8, lba: u64, count: u16, buf_phys: u64, dir: Dir) -> bool {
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
    clear_is(port); // clear stale port status
    IS_ACCUM.store(0, Ordering::Relaxed);
    pwr(port, PX_CI, 1); // issue slot 0

    // Wait for completion: slot drained AND not BSY/DRQ.
    let ok = wait_done(port);
    let is_err = (prd(port, PX_IS) | IS_ACCUM.load(Ordering::Relaxed)) & IS_ERR != 0;
    if !ok || prd(port, PX_TFD) & 1 != 0 || is_err {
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
