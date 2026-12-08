//! Application-processor (AP) bring-up.
//!
//! Every enabled / online-capable processor the MADT lists (`acpi`, type 0)
//! is started once, after the filesystem is up and before the first process
//! runs: `start` walks them one at a time (so the trampoline's parameter
//! block is never shared), and a CPU that does not report in within a second
//! is skipped (log line, no hang; bring-up stops there and nothing the late
//! CPU might still read is freed). One CPU in the MADT, or no APIC mode, or
//! no suitable low page: `start` returns silently and the system is exactly
//! the single-CPU kernel.
//!
//! The path of one AP:
//! 1. INIT IPI, 10 ms (`timer::sleep_ms`: the BSP's LAPIC timer is running
//!    and IF=1), SIPI with the trampoline page number, 10 ms, SIPI again, then
//!    wait (bounded, 1 s of ticks) for `Cpu::online`.
//! 2. The CPU wakes in real mode at `page << 12` (`ap_tramp_start`, copied
//!    there by the BSP). The page lies below 1 MiB (SIPI vector < 0x100), is
//!    not page 0 and is taken from a `MEMTYPE_CONVENTIONAL` memory-map entry:
//!    the frame allocator never owns anything below `FREE_RAM_FLOOR`, so
//!    nothing else uses it, and no loader change is needed.
//! 3. real -> protected -> long mode in that one page: a tiny GDT, then CR4,
//!    a TEMPORARY CR3, EFER (the BSP's value minus LMA: LME and NXE), CR0
//!    (the BSP's: PG|PE|WP|...). The temporary PML4/PDPT/PD/PT (4 frames, all
//!    below 4 GiB because the 32-bit code loads CR3) identity-map the
//!    trampoline page; their PML4[511] is a copy of the kernel's, so the
//!    kernel half (code, per-CPU stacks) is visible. The AP jumps to
//!    `ap_entry` at its high address on its own idle stack.
//! 4. `ap_entry`: kernel CR3, `fninit`, its GDT/TSS and the shared IDT, its
//!    LAPIC (enable, spurious vector, the boot CPU's calibrated periodic
//!    timer), `online`, then `sti` and the idle loop. CR4 (PAE, PGE, SMEP,
//!    SMAP, UMIP, OSFXSR, ...) was copied from the BSP in step 3.
//! 5. After the last AP the BSP frees the four temporary table frames (only
//!    those: PML4[511]'s subtree is the kernel's) and logs
//!    `smp: N cpus online`. If any AP timed out the frames stay allocated:
//!    the late AP may still be running on them.

use crate::acpi::Madt;
use crate::percpu::{self, MAX_CPUS};
use common::{BootInfo, MemEntry, MEMTYPE_CONVENTIONAL, PAGE_SIZE, PHYSMAP_BASE};
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

/// Local APIC ids from the MADT (the BSP's is among them) and how many.
static MADT_IDS: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
static MADT_COUNT: AtomicUsize = AtomicUsize::new(0);
/// CPUs online (the boot CPU counts); they are the indices `0..ONLINE`.
static ONLINE: AtomicUsize = AtomicUsize::new(1);
/// Index of the AP being started (written before its SIPI).
static AP_INDEX: AtomicUsize = AtomicUsize::new(0);

static MADT_IGNORED: AtomicUsize = AtomicUsize::new(0);

/// Remember the MADT's processors (called when the APIC path commits).
pub fn set_madt(m: &Madt) {
    for i in 0..m.cpu_count {
        MADT_IDS[i].store(m.cpus[i], Ordering::Relaxed);
    }
    MADT_COUNT.store(m.cpu_count, Ordering::Relaxed);
    MADT_IGNORED.store(m.cpus_ignored, Ordering::Relaxed);
}

/// More than one CPU is running.
pub fn active() -> bool {
    ONLINE.load(Ordering::Relaxed) > 1
}

/// Number of online CPUs (indices `0..online_count()`).
pub fn online_count() -> usize {
    ONLINE.load(Ordering::Relaxed)
}

// The trampoline: real mode at `base`, long mode at `ap_entry`. Assembled as
// if it started at 0; the BSP copies it to `base` and adds `base` to the three
// absolute fields (`ap_t_fix_*`).
global_asm!(
    ".global ap_tramp_start",
    ".global ap_tramp_end",
    ".global ap_t_fix_c32",
    ".global ap_t_fix_c64",
    ".global ap_t_fix_gdt",
    ".global ap_t_cr0",
    ".global ap_t_cr3",
    ".global ap_t_cr4",
    ".global ap_t_efer",
    ".global ap_t_entry",
    ".global ap_t_stack",
    // Offsets inside the page (an operand may name only one symbol).
    ".set ap_o_gdtptr, ap_t_gdtptr - ap_tramp_start",
    ".set ap_o_cr0, ap_t_cr0 - ap_tramp_start",
    ".set ap_o_cr3, ap_t_cr3 - ap_tramp_start",
    ".set ap_o_cr4, ap_t_cr4 - ap_tramp_start",
    ".set ap_o_efer, ap_t_efer - ap_tramp_start",
    ".set ap_o_entry, ap_t_entry - ap_tramp_start",
    ".set ap_o_stack, ap_t_stack - ap_tramp_start",
    ".code16",
    "ap_tramp_start:",
    "    cli",
    "    cld",
    "    mov ax, cs",
    "    mov ds, ax",
    // esi = linear base of this page (no stack is needed anywhere below).
    "    movzx esi, ax",
    "    shl esi, 4",
    "    lgdt [ap_o_gdtptr]",
    "    mov eax, cr0",
    "    or eax, 1",
    "    mov cr0, eax",
    // jmp ptr16:32 0x08:ap_t_code32 (offset patched with the base)
    "    .byte 0x66, 0xea",
    "ap_t_fix_c32:",
    "    .long ap_t_code32 - ap_tramp_start",
    "    .word 0x08",
    ".code32",
    "ap_t_code32:",
    "    mov ax, 0x10",
    "    mov ds, ax",
    "    mov es, ax",
    "    mov ss, ax",
    "    mov fs, ax",
    "    mov gs, ax",
    "    mov eax, [esi + ap_o_cr4]",
    "    mov cr4, eax",
    "    mov eax, [esi + ap_o_cr3]",
    "    mov cr3, eax",
    "    mov ecx, 0xc0000080",
    "    mov eax, [esi + ap_o_efer]",
    "    mov edx, [esi + ap_o_efer + 4]",
    "    wrmsr",
    "    mov eax, [esi + ap_o_cr0]",
    "    mov cr0, eax",
    // jmp ptr16:32 0x18:ap_t_code64
    "    .byte 0xea",
    "ap_t_fix_c64:",
    "    .long ap_t_code64 - ap_tramp_start",
    "    .word 0x18",
    ".code64",
    "ap_t_code64:",
    "    mov rax, [rsi + ap_o_entry]",
    "    mov rsp, [rsi + ap_o_stack]",
    "    jmp rax",
    ".balign 8",
    "ap_t_gdt:",
    "    .quad 0",
    "    .quad 0x00cf9a000000ffff", // 0x08 code32
    "    .quad 0x00cf92000000ffff", // 0x10 data32
    "    .quad 0x00af9a000000ffff", // 0x18 code64
    "ap_t_gdt_end:",
    "ap_t_gdtptr:",
    "    .word ap_t_gdt_end - ap_t_gdt - 1",
    "ap_t_fix_gdt:",
    "    .long ap_t_gdt - ap_tramp_start",
    ".balign 8",
    "ap_t_cr0:   .quad 0",
    "ap_t_cr3:   .quad 0",
    "ap_t_cr4:   .quad 0",
    "ap_t_efer:  .quad 0",
    "ap_t_entry: .quad 0",
    "ap_t_stack: .quad 0",
    "ap_tramp_end:",
    ".code64",
);

unsafe extern "C" {
    static ap_tramp_start: u8;
    static ap_tramp_end: u8;
    static ap_t_fix_c32: u8;
    static ap_t_fix_c64: u8;
    static ap_t_fix_gdt: u8;
    static ap_t_cr0: u8;
    static ap_t_cr3: u8;
    static ap_t_cr4: u8;
    static ap_t_efer: u8;
    static ap_t_entry: u8;
    static ap_t_stack: u8;
}

fn addr_of(s: &u8) -> u64 {
    s as *const u8 as u64
}

fn off(s: &u8) -> usize {
    (addr_of(s) - addr_of(unsafe { &ap_tramp_start })) as usize
}

fn read_cr(which: u8) -> u64 {
    let v: u64;
    unsafe {
        match which {
            0 => asm!("mov {}, cr0", out(reg) v, options(nomem, nostack, preserves_flags)),
            _ => asm!("mov {}, cr4", out(reg) v, options(nomem, nostack, preserves_flags)),
        }
    }
    v
}

fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    unsafe {
        asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags))
    };
    (hi as u64) << 32 | lo as u64
}

/// Highest 4 KiB page below 640 KiB (and not page 0) that lies completely
/// inside a conventional-memory entry of the UEFI memory map. Conventional
/// only: that excludes the EBDA and every reserved/ROM range.
fn pick_page(bi: &BootInfo) -> Option<u64> {
    const LOW_LIMIT: u64 = 0xa_0000;
    let mut best: Option<u64> = None;
    for i in 0..bi.memmap_count {
        let e = unsafe {
            &*((PHYSMAP_BASE + bi.memmap_phys + i * core::mem::size_of::<MemEntry>() as u64)
                as *const MemEntry)
        };
        if e.ty != MEMTYPE_CONVENTIONAL {
            continue;
        }
        let start = e.phys.max(PAGE_SIZE);
        let end = (e.phys + e.pages * PAGE_SIZE).min(LOW_LIMIT);
        if end < start + PAGE_SIZE {
            continue;
        }
        let page = (end - PAGE_SIZE) & !(PAGE_SIZE - 1);
        if page >= start && best.map_or(true, |b| page > b) {
            best = Some(page);
        }
    }
    best
}

/// Temporary tables for the AP's trip through the trampoline.
struct Temp {
    frames: [u64; 4],
    pml4: u64,
}

fn zeroed_frame() -> Option<u64> {
    let f = crate::frames::alloc_frame()?;
    // The 32-bit trampoline loads CR3 with a 32-bit move.
    if f >= 1 << 32 {
        crate::frames::free_frame(f);
        return None;
    }
    unsafe { ((PHYSMAP_BASE + f) as *mut u8).write_bytes(0, PAGE_SIZE as usize) };
    Some(f)
}

fn build_temp(base: u64) -> Option<Temp> {
    let mut fr = [0u64; 4];
    for i in 0..4 {
        match zeroed_frame() {
            Some(f) => fr[i] = f,
            None => {
                for &g in &fr[..i] {
                    crate::frames::free_frame(g);
                }
                return None;
            }
        }
    }
    let [pml4, pdpt, pd, pt] = fr;
    let tbl = |p: u64| (PHYSMAP_BASE + p) as *mut u64;
    unsafe {
        tbl(pt).add(((base >> 12) & 0x1ff) as usize).write(base | 3);
        tbl(pd).write(pt | 3);
        tbl(pdpt).write(pd | 3);
        tbl(pml4).write(pdpt | 3);
        // Kernel half: share the kernel's PML4[511] (its subtree is NOT ours).
        let k = tbl(percpu::kernel_cr3()).add(511).read();
        tbl(pml4).add(511).write(k);
    }
    Some(Temp { frames: fr, pml4 })
}

fn wait_ticks(n: u64) {
    let until = crate::timer::ticks() + n;
    while crate::timer::ticks() < until {
        crate::irq::hlt();
    }
}

/// Start every AP the MADT lists. Call with the BKL held (boot), IF=1, after
/// `percpu::init_bsp` and `fat::init`.
pub fn start(bi: &BootInfo) {
    let n = MADT_COUNT.load(Ordering::Relaxed);
    if !crate::irq::apic_mode() {
        return;
    }
    let ignored = MADT_IGNORED.load(Ordering::Relaxed);
    if ignored != 0 {
        crate::print!(
            "[os] smp: {} online-capable but not enabled cpu(s) ignored\n",
            ignored
        );
    }
    if n <= 1 {
        return;
    }
    let bsp_id = percpu::cpu_at(0).apic_id.load(Ordering::Relaxed);
    let mut aps = [0u8; MAX_CPUS];
    let mut nap = 0;
    for i in 0..n {
        let id = MADT_IDS[i].load(Ordering::Relaxed);
        if id != bsp_id && nap < MAX_CPUS - 1 {
            aps[nap] = id;
            nap += 1;
        }
    }
    if nap == 0 {
        return;
    }
    let Some(base) = pick_page(bi) else {
        crate::print!("[os] smp: no low memory page for the trampoline, staying on 1 cpu\n");
        return;
    };
    let len = unsafe { addr_of(&ap_tramp_end) - addr_of(&ap_tramp_start) } as usize;
    assert!(
        len <= PAGE_SIZE as usize,
        "smp: trampoline larger than a page"
    );
    let Some(temp) = build_temp(base) else {
        crate::print!("[os] smp: no frame below 4 GiB for the AP page tables, staying on 1 cpu\n");
        return;
    };

    // Copy the trampoline and patch the absolute fields.
    let page = (PHYSMAP_BASE + base) as *mut u8;
    unsafe {
        core::ptr::copy_nonoverlapping(&raw const ap_tramp_start, page, len);
        for f in [&ap_t_fix_c32, &ap_t_fix_c64, &ap_t_fix_gdt] {
            let p = page.add(off(f)) as *mut u32;
            p.write_unaligned(p.read_unaligned() + base as u32);
        }
        let put = |s: &u8, v: u64| (page.add(off(s)) as *mut u64).write_unaligned(v);
        put(&ap_t_cr0, read_cr(0));
        put(&ap_t_cr3, temp.pml4);
        put(&ap_t_cr4, read_cr(4));
        put(&ap_t_efer, rdmsr(0xc000_0080) & !(1 << 10)); // not LMA (read-only)
        put(&ap_t_entry, ap_entry as *const () as usize as u64);
    }

    let mut all_ok = true;
    for k in 0..nap {
        let idx = ONLINE.load(Ordering::Relaxed);
        let apic_id = aps[k];
        // The AP registers itself (`percpu::register`) only after it won the
        // Starting -> Online race below; here only the id IPIs need.
        percpu::set_apic_id(idx, apic_id);
        if let Err(e) = percpu::setup_stacks(idx) {
            crate::print!(
                "[os] smp: cpu {} (apic id {}) skipped: {}\n",
                idx,
                apic_id,
                e
            );
            all_ok = false;
            break;
        }
        crate::gdt::prepare_cpu(idx);
        crate::gdt::set_ist0_cpu(idx, percpu::df_top(idx));
        AP_INDEX.store(idx, Ordering::Release);
        unsafe {
            ((page.add(off(&ap_t_stack))) as *mut u64).write_unaligned(percpu::ap_stack_top(idx));
        }
        let cpu = percpu::cpu_at(idx);
        cpu.online.store(false, Ordering::Release);
        cpu.state.store(percpu::CPU_STARTING, Ordering::Release);

        let sipi = (base >> 12) as u8;
        let mut ok = crate::apic::send_init(apic_id);
        wait_ticks(2); // >= 10 ms: INIT settles
        let deadline = crate::timer::ticks() + 300; // 3 s (costs time only on failure)
        let mut sent = 0;
        while ok && !cpu.online.load(Ordering::Acquire) && crate::timer::ticks() < deadline {
            if sent < 2 {
                ok = crate::apic::send_sipi(apic_id, sipi);
                sent += 1;
                wait_ticks(2);
            } else {
                crate::irq::hlt();
            }
        }
        let mut up = cpu.online.load(Ordering::Acquire);
        if !up {
            // Timeout (or a failed IPI): race a late AP for the state. The
            // winner decides: if the BSP wins (Starting -> Failed) a late AP
            // finds Failed and halts, unregistered; if the AP won in the
            // meantime it is finishing its init (nothing in it waits), so
            // give it a moment.
            if cpu
                .state
                .compare_exchange(
                    percpu::CPU_STARTING,
                    percpu::CPU_FAILED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                let until = crate::timer::ticks() + 100;
                while !cpu.online.load(Ordering::Acquire) && crate::timer::ticks() < until {
                    crate::irq::hlt();
                }
                up = cpu.online.load(Ordering::Acquire);
            }
        }
        if !up {
            crate::print!(
                "[os] smp: cpu {} (apic id {}) did not start\n",
                idx,
                apic_id
            );
            all_ok = false;
            break;
        }
        ONLINE.fetch_add(1, Ordering::Release);
    }

    if all_ok {
        // Every AP is past the trampoline: the identity tables are ours alone. (When
        // any AP failed they stay allocated: it may still run on them.)
        for &f in &temp.frames {
            crate::frames::free_frame(f);
        }
    }
    crate::print!("[os] smp: {} cpus online\n", ONLINE.load(Ordering::Relaxed));
}

/// First Rust code of an AP, on its own idle stack, with the temporary CR3.
#[unsafe(no_mangle)]
extern "sysv64" fn ap_entry() -> ! {
    // SAFETY: the kernel CR3 maps this code and stack (same kernel half).
    unsafe { asm!("mov cr3, {}", in(reg) percpu::kernel_cr3(), options(nostack)) };
    let idx = AP_INDEX.load(Ordering::Acquire);
    let cpu = percpu::cpu_at(idx);
    // Race the boot CPU's timeout for the state BEFORE anything observable
    // (registering, the LAPIC timer, IF): the loser halts, unregistered.
    if cpu
        .state
        .compare_exchange(
            percpu::CPU_STARTING,
            percpu::CPU_ONLINE,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        percpu::halt_this_cpu();
    }
    percpu::register(idx, cpu.apic_id.load(Ordering::Relaxed));
    unsafe { asm!("fninit", options(nomem, nostack)) };
    crate::gdt::load_cpu(idx);
    crate::idt::load();
    crate::apic::ap_init();
    cpu.current.store(percpu::CUR_IDLE, Ordering::Relaxed);
    cpu.idle.store(true, Ordering::Relaxed);
    cpu.kgen
        .store(percpu::KGEN.load(Ordering::Acquire), Ordering::Relaxed);
    cpu.online.store(true, Ordering::Release);
    unsafe { asm!("sti", options(nomem, nostack)) };
    percpu::idle_loop()
}
