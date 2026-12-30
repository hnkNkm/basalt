//! Per-CPU state and the CPU index.
//!
//! A CPU finds its index from its local APIC id (`apic::id()`, one MMIO
//! read) through `APIC_TO_INDEX`; no GS base, no `swapgs`, nothing a user
//! process can influence. Index 0 is the boot CPU, and it is also what every
//! caller gets while the LAPIC is not up yet (early boot, the PIC/PIT
//! fallback), so a one-CPU system never looks anything else up.
//!
//! Each CPU owns:
//! - its GDT copy + TSS (`gdt.rs`; identical selector values on every CPU),
//! - an idle stack (permanent, in the kernel half) carrying a synthetic
//!   ring-0 `InterruptFrame` that runs `idle_loop`: when nothing is runnable
//!   `process::schedule` returns that frame, so the CPU idles on its OWN
//!   stack with the kernel CR3 and never on a dead process's kernel stack,
//! - a #DF IST stack (APs; the boot CPU keeps `process::DF_STACK_TOP`),
//! - the flags below. `holds` and `current` are only touched by their CPU;
//!   `idle`, `kick` and `online` are atomics other CPUs read.

use crate::idt::InterruptFrame;
use crate::paging::{self, NX, PRESENT, WRITABLE};
use common::{PAGE_SIZE, PHYSMAP_BASE};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};

/// Most CPUs the kernel manages (static tables).
pub const MAX_CPUS: usize = 8;

/// `Sched::current` while a CPU is idle in the scheduler (the shell uses
/// `process::NO_CURRENT`, which is `MAX_PROCS` (16); both are >= `MAX_PROCS`).
pub const CUR_IDLE: usize = 17;

pub struct Cpu {
    /// Local APIC id.
    pub apic_id: AtomicU8,
    /// The CPU finished its bring-up (set by the CPU itself; the boot CPU is
    /// online from the start).
    pub online: AtomicBool,
    /// Running its idle frame (or about to): another CPU may send it a
    /// reschedule IPI when work appears.
    pub idle: AtomicBool,
    /// A reschedule IPI is owed (a signal was posted to the process running
    /// here, or the batch ended and this is the boot CPU).
    pub kick: AtomicBool,
    /// This CPU holds the BKL.
    pub holds: AtomicBool,
    /// Value of `Sched::current` for this CPU, saved while it does not hold
    /// the BKL (`process::bkl_release` stores it, `idt::handle_interrupt`
    /// loads it right after taking the lock).
    pub current: AtomicUsize,
    /// Last `KGEN` this CPU flushed for (see `KGEN`).
    pub kgen: AtomicU64,
    /// Address of this CPU's idle frame (0 = not set up).
    pub idle_frame: AtomicU64,
    /// Timer ticks that interrupted ring 3 on this CPU (statistics).
    pub ring3_ticks: AtomicU64,
    /// Bring-up state (`CPU_*`): the AP and the boot CPU race for it with a
    /// CAS when the AP is late, so exactly one of them wins.
    pub state: AtomicU8,
    /// A reschedule IPI was sent to this idle CPU and it has not entered the
    /// kernel since: the sender picks another idle CPU for the next Runnable
    /// slot.
    pub woken: AtomicBool,
    /// Last `TLB_GEN` this CPU flushed for (P15 TLB shootdown).
    pub tlb_gen: AtomicU64,
    /// This CPU is spinning for the BKL: a shootdown sender must not wait for
    /// its IPI (IF=0); it will flush in `sync_kgen` after acquiring the lock.
    pub bkl_waiting: AtomicBool,
}

/// `Cpu::state`: not started / SIPI sent, AP not yet in / AP running / the
/// boot CPU gave up on it (a late AP finds this and halts).
pub const CPU_OFF: u8 = 0;
pub const CPU_STARTING: u8 = 1;
pub const CPU_ONLINE: u8 = 2;
pub const CPU_FAILED: u8 = 3;

impl Cpu {
    const fn new(boot: bool) -> Cpu {
        Cpu {
            apic_id: AtomicU8::new(0),
            online: AtomicBool::new(boot),
            idle: AtomicBool::new(false),
            kick: AtomicBool::new(false),
            holds: AtomicBool::new(boot),
            current: AtomicUsize::new(CUR_IDLE),
            kgen: AtomicU64::new(0),
            idle_frame: AtomicU64::new(0),
            ring3_ticks: AtomicU64::new(0),
            state: AtomicU8::new(if boot { CPU_ONLINE } else { CPU_OFF }),
            woken: AtomicBool::new(false),
            tlb_gen: AtomicU64::new(0),
            bkl_waiting: AtomicBool::new(false),
        }
    }
}

static CPUS: [Cpu; MAX_CPUS] = [
    Cpu::new(true),
    Cpu::new(false),
    Cpu::new(false),
    Cpu::new(false),
    Cpu::new(false),
    Cpu::new(false),
    Cpu::new(false),
    Cpu::new(false),
];

const NO_INDEX: u8 = 0xff;
static APIC_TO_INDEX: [AtomicU8; 256] = [const { AtomicU8::new(NO_INDEX) }; 256];

/// Kernel-half generation: bumped (under the BKL) by every kernel-half unmap
/// (`process::unmap_stack_pages`; the unmapping CPU also does its own
/// `invlpg`). Every CPU compares its `Cpu::kgen` right after taking the BKL
/// and reloads CR3 (a full flush: nothing is mapped global) when it differs,
/// so no CPU keeps a translation for a kernel-half page that was freed since
/// it last looked. See AGENTS.md invariant 18 for why nothing earlier than
/// the lock can touch such a page.
pub static KGEN: AtomicU64 = AtomicU64::new(0);

/// User-address-space TLB generation (P15). Bumped by `tlb_shootdown` when a
/// shared page table changes; every other CPU either takes the `VEC_TLB` IPI
/// (pure, no BKL) or is waiting for the BKL (`bkl_waiting`) and flushes in
/// `sync_kgen` right after acquiring it. Both paths update `Cpu::tlb_gen`.
pub static TLB_GEN: AtomicU64 = AtomicU64::new(0);

/// The kernel's own PML4 (physical), recorded once by `init_bsp`.
static KERNEL_CR3: AtomicU64 = AtomicU64::new(0);

/// Right after taking the BKL: when a kernel-half page was unmapped since this
/// CPU last looked (`KGEN` moved), reload CR3 (full flush) and note the new
/// generation.
pub fn sync_kgen(cpu: &Cpu) {
    let g = KGEN.load(Ordering::Acquire);
    let tg = TLB_GEN.load(Ordering::Acquire);
    if cpu.kgen.load(Ordering::Relaxed) != g || cpu.tlb_gen.load(Ordering::Relaxed) < tg {
        // SAFETY: rewriting CR3 with its own value only flushes the TLB
        // (nothing is mapped global).
        unsafe { reload_cr3() };
        cpu.kgen.store(g, Ordering::Relaxed);
        cpu.tlb_gen.store(tg, Ordering::Relaxed);
    }
}

/// Reload CR3 with its current value: a full TLB + paging-structure flush
/// (no PCID, nothing mapped global).
pub unsafe fn reload_cr3() {
    core::arch::asm!(
        "mov {t}, cr3",
        "mov cr3, {t}",
        t = out(reg) _,
        options(nostack)
    );
}

/// Flush the local TLB (used by the `VEC_TLB` pure vector).
pub fn flush_local_tlb() {
    // SAFETY: reloading CR3 with its own value has no side effects beyond the
    // flush.
    unsafe { reload_cr3() };
}

/// TLB shootdown for a user address-space change (P15 threads: the same PML4
/// may be active on several CPUs). Under the BKL: bump `TLB_GEN`, send the
/// pure `VEC_TLB` IPI to every other online CPU, flush this CPU, then wait
/// for each target to record the generation. A target spinning for the BKL
/// has IF=0 and cannot take the IPI; it sets `bkl_waiting`, which lets us
/// stop waiting because `sync_kgen` flushes it before it touches user memory
/// after acquiring the BKL. Frames freed by the caller cannot be reused
/// before the BKL is released, so every stale translation is gone before any
/// reuse.
pub fn tlb_shootdown() {
    if !crate::smp::active() {
        flush_local_tlb();
        return;
    }
    let gen = TLB_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let me = this_index();
    let n = crate::smp::online_count();
    for i in 0..n {
        if i == me {
            continue;
        }
        let dest = CPUS[i].apic_id.load(Ordering::Relaxed);
        while !crate::apic::send_ipi(dest, crate::irq::VEC_TLB) {
            core::hint::spin_loop();
        }
    }
    flush_local_tlb();
    CPUS[me].tlb_gen.store(gen, Ordering::SeqCst);
    for i in 0..n {
        if i == me {
            continue;
        }
        let c = &CPUS[i];
        while c.tlb_gen.load(Ordering::SeqCst) < gen {
            if c.bkl_waiting.load(Ordering::SeqCst) {
                break;
            }
            core::hint::spin_loop();
        }
    }
}

pub fn kernel_cr3() -> u64 {
    KERNEL_CR3.load(Ordering::Relaxed)
}

/// Stop this CPU for good (IF=0).
pub fn halt_this_cpu() -> ! {
    loop {
        // SAFETY: `cli; hlt` has no memory effects.
        unsafe { core::arch::asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

/// This CPU's index. 0 while the LAPIC is not mapped (early boot, the PIC/PIT
/// fallback). Once it is mapped every CPU that gets here MUST be registered
/// (the boot CPU in `irq::switch_to_apic`, right after mapping, with
/// interrupts off; an AP in `ap_entry`): an unknown APIC id fails closed and
/// halts the CPU instead of borrowing the boot CPU's state.
pub fn this_index() -> usize {
    if !crate::apic::mapped() {
        return 0;
    }
    match APIC_TO_INDEX[crate::apic::id() as usize].load(Ordering::Relaxed) {
        NO_INDEX => halt_this_cpu(),
        i => i as usize,
    }
}

pub fn cpu() -> &'static Cpu {
    &CPUS[this_index()]
}

pub fn cpu_at(i: usize) -> &'static Cpu {
    &CPUS[i]
}

pub fn is_bsp() -> bool {
    this_index() == 0
}

/// Record that local APIC id `apic_id` is CPU `index`.
pub fn register(index: usize, apic_id: u8) {
    CPUS[index].apic_id.store(apic_id, Ordering::Relaxed);
    APIC_TO_INDEX[apic_id as usize].store(index as u8, Ordering::Relaxed);
}

/// Note CPU `index`'s APIC id (for IPIs) without making it resolvable: the
/// AP registers itself only after it won the `CPU_STARTING -> CPU_ONLINE`
/// race.
pub fn set_apic_id(index: usize, apic_id: u8) {
    CPUS[index].apic_id.store(apic_id, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Per-CPU stack windows (kernel half, next to the process kernel stacks).
// ---------------------------------------------------------------------------

const CPU_WINDOW_BASE: u64 = 0xffff_ffff_ff20_0000;
const CPU_WINDOW_STRIDE: u64 = 0x4_0000;
const IDLE_PAGES: u64 = 8;
const DF_PAGES: u64 = 4;

/// Top of CPU `i`'s idle stack (grows down, `IDLE_PAGES` pages mapped).
pub fn idle_top(i: usize) -> u64 {
    CPU_WINDOW_BASE + i as u64 * CPU_WINDOW_STRIDE + 0x2_0000
}

/// Top of CPU `i`'s #DF stack (`DF_PAGES` pages mapped).
pub fn df_top(i: usize) -> u64 {
    CPU_WINDOW_BASE + i as u64 * CPU_WINDOW_STRIDE + 0x4_0000
}

/// Virtual range of CPU `i`'s idle stack.
pub fn idle_stack_range(i: usize) -> (u64, u64) {
    (idle_top(i) - IDLE_PAGES * PAGE_SIZE, idle_top(i))
}

/// Virtual range of CPU `i`'s #DF IST stack.
pub fn df_stack_range(i: usize) -> (u64, u64) {
    (df_top(i) - DF_PAGES * PAGE_SIZE, df_top(i))
}

fn map_stack(top: u64, pages: u64) -> Result<(), &'static str> {
    for p in 0..pages {
        let phys = crate::frames::alloc_frame().ok_or("out of frames")?;
        // SAFETY: a fresh frame reached through the physmap; the VA below is
        // in the per-CPU window nothing else maps.
        unsafe {
            ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
            paging::map_page(top - (p + 1) * PAGE_SIZE, phys, PRESENT | WRITABLE | NX)?;
        }
    }
    Ok(())
}

/// Map CPU `i`'s idle and #DF stacks and write its idle frame. Needs the
/// kernel CR3 active. Returns the idle frame's address; a CPU that boots on
/// this stack starts with `rsp` below it (`ap_stack_top`).
pub fn setup_stacks(i: usize) -> Result<u64, &'static str> {
    map_stack(idle_top(i), IDLE_PAGES)?;
    // The boot CPU's #DF IST stack is mapped by `process::init` at
    // `DF_STACK_TOP` and installed as IST1 there; only APs use this window.
    if i != 0 {
        map_stack(df_top(i), DF_PAGES)?;
    }
    let size = core::mem::size_of::<InterruptFrame>() as u64;
    let f = (idle_top(i) - 0x200 - size) & !0xf;
    // SAFETY: the page was just mapped writable and is not used by anyone.
    unsafe {
        let frame = f as *mut InterruptFrame;
        frame.write_bytes(0, 1);
        (*frame).rip = idle_loop as *const () as usize as u64;
        (*frame).cs = crate::gdt::KERNEL_CODE_SEL as u64;
        (*frame).rflags = 0x202; // IF=1, reserved bit 1
                                 // After the iretq the CPU stands on the frame's own address: later
                                 // interrupts push below it and never touch it.
        (*frame).rsp = f;
        (*frame).ss = crate::gdt::KERNEL_DATA_SEL as u64;
    }
    CPUS[i].idle_frame.store(f, Ordering::Relaxed);
    Ok(f)
}

/// Where a CPU that boots on CPU `i`'s idle stack starts its `rsp`: the SysV
/// entry state of a function (`rsp` = 8 mod 16, as right after a `call`).
pub fn ap_stack_top(i: usize) -> u64 {
    CPUS[i].idle_frame.load(Ordering::Relaxed) - 0x100 - 8
}

/// Boot CPU: remember the kernel CR3 and give it an idle stack + frame. Call
/// once, after the heap (frames) is up and before the first process runs.
pub fn init_bsp() {
    KERNEL_CR3.store(crate::process::current_cr3(), Ordering::Relaxed);
    setup_stacks(0).expect("percpu: cannot set up the boot CPU's idle stack");
}

/// What an idle CPU runs: wait for interrupts forever (IF=1 comes from the
/// frame's RFLAGS or the AP's `sti`).
pub extern "C" fn idle_loop() -> ! {
    loop {
        // SAFETY: `hlt` has no memory effects; interrupts wake it.
        unsafe { core::arch::asm!("hlt", options(nomem, nostack, preserves_flags)) };
    }
}
