//! Local APIC (xAPIC, MMIO): enable, EOI and the periodic timer.
//!
//! The register page is mapped uncached at `LAPIC_VA` in the kernel tables
//! (PML4[511], shared by every address space) from the physical base the MADT
//! gives. The timer is calibrated against the PIT: the PIT drives the tick
//! counter through the PIC until `irq::init` commits to the APIC path, so a
//! one-shot count started on a tick edge and read ten ticks later gives the
//! LAPIC counts per tick. The periodic timer then fires vector `VEC_TIMER`
//! at `timer::HZ`.

use crate::paging::{self, NX, PCD, PRESENT, WRITABLE};
use core::arch::asm;
use core::arch::x86_64::__cpuid;
use core::sync::atomic::{AtomicU64, Ordering};

/// Kernel virtual address of the local APIC register page.
pub const LAPIC_VA: u64 = 0xffff_ffff_d000_0000;

const REG_ID: usize = 0x20;
const REG_TPR: usize = 0x80;
const REG_EOI: usize = 0xb0;
const REG_SVR: usize = 0xf0;
const REG_LVT_TIMER: usize = 0x320;
const REG_LVT_LINT0: usize = 0x350;
const REG_TIMER_INIT: usize = 0x380;
const REG_TIMER_CUR: usize = 0x390;
const REG_TIMER_DIV: usize = 0x3e0;

const SVR_ENABLE: u32 = 1 << 8;
const LVT_MASKED: u32 = 1 << 16;
const LVT_PERIODIC: u32 = 1 << 17;
/// Divide configuration 0b0011 = divide by 16.
const DIV_16: u32 = 0x3;

const IA32_APIC_BASE: u32 = 0x1b;
const APIC_BASE_ENABLE: u64 = 1 << 11;
const APIC_BASE_X2APIC: u64 = 1 << 10;

/// Ticks the calibration waits (at `timer::HZ`): 10 ticks = 100 ms.
const CALIBRATION_TICKS: u64 = 10;

/// Iteration cap for one calibration wait (see `spin_until`).
const CALIBRATION_SPIN_LIMIT: u64 = 400_000_000;

/// Mapped (virtual) register page, 0 until `enable` succeeded.
static BASE: AtomicU64 = AtomicU64::new(0);

fn reg_read(off: usize) -> u32 {
    let base = BASE.load(Ordering::Relaxed);
    // SAFETY: `BASE` is only set after `LAPIC_VA` was mapped to the register
    // page; `off` is one of the 4-byte aligned register offsets above.
    unsafe { core::ptr::read_volatile((base + off as u64) as *const u32) }
}

fn reg_write(off: usize, v: u32) {
    let base = BASE.load(Ordering::Relaxed);
    // SAFETY: see `reg_read`.
    unsafe { core::ptr::write_volatile((base + off as u64) as *mut u32, v) }
}

unsafe fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    (hi as u64) << 32 | lo as u64
}

unsafe fn wrmsr(msr: u32, v: u64) {
    asm!("wrmsr", in("ecx") msr, in("eax") v as u32, in("edx") (v >> 32) as u32, options(nomem, nostack, preserves_flags));
}

/// CPUID.1:EDX bit 9: a local APIC is present.
pub fn supported() -> bool {
    // CPUID leaf 1 exists on every x86_64 CPU.
    __cpuid(1).edx & (1 << 9) != 0
}

/// Map the register page at `phys` and software-enable the APIC (spurious
/// vector `VEC_SPURIOUS`, TPR 0). The timer stays unprogrammed; LINT0 is left
/// as the firmware set it so the PIC keeps working until the switch.
pub fn enable(phys: u64) -> Result<(), &'static str> {
    // SAFETY: IA32_APIC_BASE exists whenever CPUID reports a local APIC.
    let msr = unsafe { rdmsr(IA32_APIC_BASE) };
    if msr & APIC_BASE_X2APIC != 0 {
        return Err("lapic is in x2apic mode");
    }
    // Make sure the APIC is globally enabled and sits where the MADT says.
    let want = (phys & !0xfff) | (msr & 0xfff) | APIC_BASE_ENABLE;
    if want != msr {
        // SAFETY: only the base address and the global-enable bit change.
        unsafe { wrmsr(IA32_APIC_BASE, want) };
    }
    // SAFETY: kernel CR3 is active (init time); the VA is unused.
    unsafe {
        paging::map_page(LAPIC_VA, phys & !0xfff, PRESENT | WRITABLE | PCD | NX)
            .map_err(|_| "cannot map the lapic page")?;
    }
    BASE.store(LAPIC_VA, Ordering::Relaxed);
    reg_write(REG_TPR, 0);
    reg_write(REG_SVR, SVR_ENABLE | crate::irq::VEC_SPURIOUS);
    Ok(())
}

/// This CPU's local APIC id (xAPIC: bits 31:24 of the ID register).
pub fn id() -> u8 {
    (reg_read(REG_ID) >> 24) as u8
}

/// Task priority register: external interrupts whose vector class
/// (`vector >> 4`) is not above `tpr >> 4` are held pending in the IRR.
pub fn tpr() -> u8 {
    reg_read(REG_TPR) as u8
}

pub fn set_tpr(v: u8) {
    reg_write(REG_TPR, v as u32);
}

/// Point the running periodic timer at `vector` (same rate, same phase).
pub fn set_timer_vector(vector: u32) {
    reg_write(REG_LVT_TIMER, LVT_PERIODIC | vector);
}

/// Acknowledge the interrupt in service.
pub fn eoi() {
    reg_write(REG_EOI, 0);
}

/// Spin until `done()` holds, at most `CALIBRATION_SPIN_LIMIT` iterations. The
/// calibration must not `hlt`: if the PIT never ticks, nothing would ever wake
/// it and boot would hang instead of falling back to the PIC path. (IF=1, so
/// the tick interrupt is taken between iterations.) A tick is 10 ms; the cap
/// is hundreds of times more than that even under TCG.
fn spin_until(done: impl Fn() -> bool) -> bool {
    for _ in 0..CALIBRATION_SPIN_LIMIT {
        if done() {
            return true;
        }
        // The tick counter is written by the interrupt handler: reload it.
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
        core::hint::spin_loop();
    }
    false
}

/// Measure LAPIC timer counts per `timer::HZ` tick against the PIT-driven tick
/// counter. Needs IF=1 and the PIT/PIC path running. `Err` if the PIT does not
/// tick, or the counter did not move or ran out within the window.
pub fn calibrate() -> Result<u32, &'static str> {
    reg_write(REG_TIMER_DIV, DIV_16);
    // One-shot, masked: it only counts, never interrupts.
    reg_write(REG_LVT_TIMER, LVT_MASKED | crate::irq::VEC_TIMER);
    // Start on a tick edge so the window is a whole number of ticks.
    let t0 = crate::timer::ticks();
    if !spin_until(|| crate::timer::ticks() != t0) {
        return Err("pit is not ticking");
    }
    let start = crate::timer::ticks();
    reg_write(REG_TIMER_INIT, u32::MAX);
    if !spin_until(|| crate::timer::ticks() >= start + CALIBRATION_TICKS) {
        reg_write(REG_TIMER_INIT, 0);
        return Err("pit stopped ticking during calibration");
    }
    let cur = reg_read(REG_TIMER_CUR);
    reg_write(REG_TIMER_INIT, 0); // stop
    if cur == 0 || cur == u32::MAX {
        return Err("lapic timer calibration failed");
    }
    Ok((u32::MAX - cur) / CALIBRATION_TICKS as u32)
}

/// Start the periodic timer on `VEC_TIMER` with `per_tick` counts per tick and
/// mask LINT0 (the PIC's virtual-wire input: the PIC is not used any more).
pub fn start_timer(per_tick: u32) {
    reg_write(REG_LVT_LINT0, LVT_MASKED);
    reg_write(REG_TIMER_DIV, DIV_16);
    reg_write(REG_LVT_TIMER, LVT_PERIODIC | crate::irq::VEC_TIMER);
    reg_write(REG_TIMER_INIT, per_tick);
}

/// Back out of `enable` after a failed bring-up: the APIC is software
/// disabled again and the PIC path carries on.
pub fn disable() {
    reg_write(REG_SVR, crate::irq::VEC_SPURIOUS);
}
