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
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Kernel virtual address of the local APIC register page.
pub const LAPIC_VA: u64 = 0xffff_ffff_d000_0000;

const REG_ID: usize = 0x20;
const REG_TPR: usize = 0x80;
const REG_EOI: usize = 0xb0;
const REG_ICR_LO: usize = 0x300;
const REG_ICR_HI: usize = 0x310;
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

/// Calibration window: 50 ms of PIT channel 2 (1.193182 MHz), divided by this
/// many 10 ms ticks. The count remainder is below 1 us.
const CALIBRATION_PIT_COUNTS: u16 = 59_659;
const CALIBRATION_TICKS: u32 = 5;
const CALIBRATION_SAMPLES: u32 = 4;
/// A sample below this is a PIT/OUT2 artefact (e.g. an early terminal count),
/// not a real LAPIC rate. Reject it; if every sample is rejected the caller
/// falls back to the PIC/PIT path.
const CALIBRATION_MIN_PER_TICK: u32 = 100_000;

/// PIT channel 2 one-shot helpers (speaker gate off, no interrupt).
fn pit2_arm(count: u16) {
    let gate = crate::port::Port(0x61);
    let v = gate.inb();
    gate.outb(v & !0x03); // gate low, speaker off
    crate::port::Port(0x43).outb(0xb0); // ch2, lob/hib, mode 0, binary
    crate::port::Port(0x42).outb((count & 0xff) as u8);
    crate::port::Port(0x42).outb((count >> 8) as u8);
}

fn pit2_go() {
    let gate = crate::port::Port(0x61);
    let v = gate.inb();
    gate.outb((v & !0x02) | 0x01); // gate high, speaker off
}

fn pit2_out() -> bool {
    crate::port::Port(0x61).inb() & 0x20 != 0
}

/// Iteration cap for one calibration wait (see `spin_until`).
const CALIBRATION_SPIN_LIMIT: u64 = 400_000_000;

/// Mapped (virtual) register page, 0 until `enable` succeeded.
static BASE: AtomicU64 = AtomicU64::new(0);

/// LAPIC timer counts per `timer::HZ` tick, as calibrated on the boot CPU
/// (every CPU's timer runs from the same bus clock). 0 until the timer
/// started.
static PER_TICK: AtomicU32 = AtomicU32::new(0);

/// The register page is mapped (this CPU's own LAPIC is reached through it).
pub fn mapped() -> bool {
    BASE.load(Ordering::Relaxed) != 0
}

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
    LAPIC_PHYS.store(phys, Ordering::Relaxed);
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

/// Measure LAPIC timer counts per `timer::HZ` tick against PIT channel 2's
/// one-shot output. Each sample can spin up to `CALIBRATION_SPIN_LIMIT`
/// iterations; a broken PIT therefore costs at most ~4x that before the
/// caller falls back to the PIC/PIT path. Channel 0's IRQ is not used as the reference: under TCG
/// with several guests running a delayed/coalesced PIT interrupt inflates the
/// window (observed up to 3x). Channel 2 counts down in hardware and its OUT
/// bit is polled, so a descheduled vCPU pauses both clocks together.
pub fn calibrate() -> Result<u32, &'static str> {
    reg_write(REG_TIMER_DIV, DIV_16);
    // One-shot, masked: it only counts, never interrupts.
    reg_write(REG_LVT_TIMER, LVT_MASKED | crate::irq::VEC_TIMER);
    // Host scheduling can delay a sample but never make the virtual clocks
    // run backwards, so the minimum of several independent windows is the
    // cleanest estimate of the fixed LAPIC-vs-PIT ratio.
    let mut best = u32::MAX;
    let mut valid = 0;
    let mut sample = 0;
    while sample < CALIBRATION_SAMPLES {
        sample += 1;
        pit2_arm(CALIBRATION_PIT_COUNTS);
        reg_write(REG_TIMER_INIT, u32::MAX);
        pit2_go();
        if !spin_until(pit2_out) {
            reg_write(REG_TIMER_INIT, 0);
            continue;
        }
        let cur = reg_read(REG_TIMER_CUR);
        reg_write(REG_TIMER_INIT, 0); // stop
        if cur == 0 || cur == u32::MAX {
            continue;
        }
        let per_tick = (u32::MAX - cur) / CALIBRATION_TICKS;
        if per_tick < CALIBRATION_MIN_PER_TICK {
            continue;
        }
        if per_tick < best {
            best = per_tick;
        }
        valid += 1;
    }
    // Speaker gate off again.
    let gate = crate::port::Port(0x61);
    let v = gate.inb();
    gate.outb(v & !0x03);
    if valid == 0 {
        return Err("lapic timer calibration failed");
    }
    Ok(best)
}

/// Start the periodic timer on `VEC_TIMER` with `per_tick` counts per tick and
/// mask LINT0 (the PIC's virtual-wire input: the PIC is not used any more).
pub fn start_timer(per_tick: u32) {
    PER_TICK.store(per_tick, Ordering::Relaxed);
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

/// Application processor: software-enable ITS local APIC (same base the boot
/// CPU programmed, same spurious vector, TPR 0) and start its periodic timer
/// with the boot CPU's calibration. Runs on the AP, with the kernel CR3.
pub fn ap_init() {
    // SAFETY: IA32_APIC_BASE exists (the CPU has a local APIC); only the base
    // and global-enable bits are set, to the values the boot CPU used.
    unsafe {
        let msr = rdmsr(IA32_APIC_BASE);
        let want = (LAPIC_PHYS.load(Ordering::Relaxed) & !0xfff) | (msr & 0xfff) | APIC_BASE_ENABLE;
        if want != msr {
            wrmsr(IA32_APIC_BASE, want);
        }
    }
    reg_write(REG_TPR, 0);
    reg_write(REG_SVR, SVR_ENABLE | crate::irq::VEC_SPURIOUS);
    start_timer(PER_TICK.load(Ordering::Relaxed));
}

/// Physical address of the LAPIC page (from the MADT), for `ap_init`.
static LAPIC_PHYS: AtomicU64 = AtomicU64::new(0);

/// Wait (bounded) for the ICR's delivery-status bit to clear.
fn icr_idle() -> bool {
    for _ in 0..1_000_000 {
        if reg_read(REG_ICR_LO) & (1 << 12) == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

/// Send one IPI to local APIC `dest` (physical destination mode). `low` is
/// the ICR low dword (delivery mode, vector, level). Fire-and-forget: it
/// waits only until this CPU's ICR accepted the command, never for the
/// target to take the interrupt, so a target spinning with IF=0 cannot block
/// the sender.
fn send_icr(dest: u8, low: u32) -> bool {
    if !icr_idle() {
        return false;
    }
    reg_write(REG_ICR_HI, (dest as u32) << 24);
    reg_write(REG_ICR_LO, low);
    true
}

/// Fixed-vector IPI (edge, level-assert). False when the ICR stayed busy (the
/// IPI was NOT sent; the caller keeps its obligation and retries later).
pub fn send_ipi(dest: u8, vector: u32) -> bool {
    send_icr(dest, 0x4000 | vector)
}

/// Current count of this CPU's LAPIC timer (counts down from the per-tick
/// reload value; a rise between two reads means one tick elapsed). Needs no
/// interrupts, so it is a clock for IF=0 waits.
pub fn timer_current() -> u32 {
    reg_read(REG_TIMER_CUR)
}

/// INIT IPI (assert) to `dest`.
pub fn send_init(dest: u8) -> bool {
    send_icr(dest, 0x4500)
}

/// Startup IPI to `dest`: the AP starts in real mode at `page << 12`.
pub fn send_sipi(dest: u8, page: u8) -> bool {
    send_icr(dest, 0x4600 | page as u32)
}
