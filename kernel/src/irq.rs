//! Interrupt bootstrap and bookkeeping: controller selection, vector numbers,
//! EOI routing, per-source counters, plus idle helpers.
//!
//! Two modes, one dispatch path. The default is the APIC mode: the local APIC
//! timer (vector 32), the I/O APIC (ISA IRQ1 -> vector 33) and COM1 RX
//! (ISA IRQ4 -> vector 36), found through the ACPI MADT, with the 8259
//! remapped to 32..47 and fully masked. If the CPU has no local APIC or the
//! RSDP/MADT cannot be used, the PIC + PIT path stays: the same vectors,
//! with the PIC unmasking IRQ0/IRQ1/IRQ4. Handlers never care which one is
//! active; they acknowledge through `eoi`.

use common::BootInfo;
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Timer interrupt (PIC IRQ0 in the fallback, LAPIC timer otherwise).
pub const VEC_TIMER: u32 = 32;
/// Keyboard interrupt (PIC IRQ1 in the fallback, I/O APIC route otherwise).
pub const VEC_KEYBOARD: u32 = 33;
/// COM1 receive interrupt (PIC IRQ4 in the fallback, I/O APIC route otherwise).
pub const VEC_SERIAL: u32 = 36;
/// PS/2 mouse interrupt (PIC IRQ12 in the fallback, I/O APIC route otherwise).
pub const VEC_MOUSE: u32 = 44;
/// Reserved for the AHCI MSI (APIC mode only; the dispatch arm EOIs the LAPIC).
pub const VEC_AHCI: u32 = 0x40;
/// Watchdog tick used only while an AHCI command is awaited (see `ahci.rs`):
/// the LAPIC timer is pointed at this vector so that, with TPR raised, the
/// wait still gets a clock (and the tick counter loses no ticks). Its handler
/// touches atomics only.
pub const VEC_TIMER_WAIT: u32 = 0x41;
/// Reschedule IPI (SMP): sent fire-and-forget to a CPU that should enter the
/// kernel to look for work or act on a posted signal. Class 4 like the AHCI
/// vectors, so it also passes the raised TPR of an AHCI wait; on a CPU that
/// already holds the BKL it is handled as a pure vector.
pub const VEC_RESCHED: u32 = 0x42;
/// TLB shootdown IPI (SMP, P15): a pure vector that reloads CR3 (full flush,
/// nothing is mapped global) and records the global TLB generation. Sent by
/// `percpu::tlb_shootdown` when a shared address space (threads) changes a
/// PTE; handled without the BKL because the sender holds it while waiting.
pub const VEC_TLB: u32 = 0x43;
/// LAPIC spurious-interrupt vector: delivered without an in-service bit, so
/// it must NOT be acknowledged.
pub const VEC_SPURIOUS: u32 = 0xff;

/// True once the APIC path is committed (set with IF=0, before the final `sti`).
static APIC_MODE: AtomicBool = AtomicBool::new(false);

/// Per-source interrupt counters (`irqs` built-in). Plain atomics: bumped in
/// IRQ context, read from the shell.
pub static TIMER_COUNT: AtomicU64 = AtomicU64::new(0);
pub static KEYBOARD_COUNT: AtomicU64 = AtomicU64::new(0);
pub static MOUSE_COUNT: AtomicU64 = AtomicU64::new(0);
pub static SERIAL_COUNT: AtomicU64 = AtomicU64::new(0);
pub static AHCI_COUNT: AtomicU64 = AtomicU64::new(0);
pub static SPURIOUS_COUNT: AtomicU64 = AtomicU64::new(0);
pub static UNKNOWN_COUNT: AtomicU64 = AtomicU64::new(0);

/// True once the APIC path is committed (the PIC fallback returns false).
pub fn apic_mode() -> bool {
    APIC_MODE.load(Ordering::Relaxed)
}

/// Disable interrupts and report whether they were enabled (RFLAGS.IF).
pub fn save_and_disable() -> bool {
    let flags: u64;
    unsafe {
        asm!("pushfq", "pop {}", "cli", out(reg) flags, options(preserves_flags));
    }
    flags & (1 << 9) != 0
}

/// Undo `save_and_disable`: re-enable interrupts only if they were enabled.
pub fn restore(was_enabled: bool) {
    if was_enabled {
        unsafe {
            asm!("sti", options(nomem, nostack, preserves_flags));
        }
    }
}

/// Acknowledge the interrupt on `vector` (32..47 for the PIC path). Never
/// called for spurious vectors.
pub fn eoi(vector: u32) {
    if APIC_MODE.load(Ordering::Relaxed) {
        crate::apic::eoi();
    } else {
        crate::pic::send_eoi(vector - 32);
    }
}

/// Remap the PIC, start the PIT, enable interrupts, then try to switch to the
/// APIC path. Returns with IF=1.
pub fn init(bi: &BootInfo) {
    crate::pic::init();
    crate::pit::init();
    // RX is on before the first `sti`; IRQ4 is masked in the PIC if the APIC
    // path is committed and unmasked if setup instead falls back to the PIC.
    crate::serial::enable_rx();
    crate::serial::write_str("[os] irq: pic remapped to 32..47, pit 100 Hz\n");
    unsafe {
        asm!("sti", options(nomem, nostack, preserves_flags));
    }
    match switch_to_apic(bi) {
        Ok(()) => crate::serial::write_str("[os] irq: apic mode, pic masked, interrupts enabled\n"),
        Err(reason) => crate::print!("[os] irq: pic/pit fallback ({})\n", reason),
    }
}

/// Bring up the local APIC and I/O APIC. Everything fallible happens before
/// anything is switched over, so `Err` leaves the PIC+PIT path running (the
/// APIC is software-disabled again); the commit step cannot fail.
fn switch_to_apic(bi: &BootInfo) -> Result<(), &'static str> {
    if !crate::apic::supported() {
        return Err("no local apic");
    }
    let madt = crate::acpi::parse(bi)?;
    crate::acpi::log(&madt);
    // Interrupts off from the moment the LAPIC page is mapped until the boot
    // CPU is registered: `percpu::this_index` fails closed for an unknown id.
    let was_enabled = save_and_disable();
    let enabled = crate::apic::enable(madt.lapic_addr);
    if enabled.is_ok() {
        crate::percpu::register(0, crate::apic::id());
    }
    restore(was_enabled);
    enabled?;
    let prepared = (|| {
        let per_tick = crate::apic::calibrate()?;
        let chips = crate::ioapic::init(&madt)?;
        let route = chips.route_isa(&madt, 1, VEC_KEYBOARD, crate::apic::id())?;
        let serial = chips.route_isa(&madt, 4, VEC_SERIAL, crate::apic::id())?;
        let mouse = chips.route_isa(&madt, 12, VEC_MOUSE, crate::apic::id())?;
        Ok::<_, &'static str>((per_tick, chips, route, serial, mouse))
    })();
    let (per_tick, chips, route, serial, mouse) = match prepared {
        Ok(p) => p,
        Err(e) => {
            crate::apic::disable();
            return Err(e);
        }
    };

    // Commit, IF=0: LAPIC timer on, keyboard route live, PIC silenced.
    unsafe {
        asm!("cli", options(nomem, nostack, preserves_flags));
    }
    crate::apic::start_timer(per_tick);
    chips.unmask(&route);
    chips.unmask(&serial);
    chips.unmask(&mouse);
    crate::pic::mask_all();
    // A scancode already latched in the 8042 holds its output line high, so
    // the IOAPIC would never see the edge of the next key: empty it. A byte
    // already latched in the UART has the same problem: drain it into stdin
    // without waiting for an edge.
    crate::keyboard::drain_controller();
    crate::serial::drain_rx();
    APIC_MODE.store(true, Ordering::Relaxed);
    crate::smp::set_madt(&madt);
    crate::print!(
        "[os] apic: lapic id {}, timer {} Hz ({} counts/tick)\n",
        crate::apic::id(),
        crate::timer::HZ,
        per_tick
    );
    crate::print!(
        "[os] ioapic: irq1 -> gsi {} (pin {} of ioapic id {}) vector {}, fixed, physical dest {}, {}, {}\n",
        route.gsi,
        route.pin,
        route.ioapic_id,
        route.vector,
        crate::apic::id(),
        if route.level { "level" } else { "edge" },
        if route.active_low { "active low" } else { "active high" }
    );
    crate::print!(
        "[os] ioapic: irq4 -> gsi {} (pin {} of ioapic id {}) vector {}, fixed, physical dest {}, {}, {}\n",
        serial.gsi,
        serial.pin,
        serial.ioapic_id,
        serial.vector,
        crate::apic::id(),
        if serial.level { "level" } else { "edge" },
        if serial.active_low { "active low" } else { "active high" }
    );
    crate::print!("[os] serial: rx irq4 -> vector {}\n", serial.vector);
    crate::print!(
        "[os] ioapic: irq12 -> gsi {} (pin {} of ioapic id {}) vector {}, fixed, physical dest {}\n",
        mouse.gsi,
        mouse.pin,
        mouse.ioapic_id,
        mouse.vector,
        crate::apic::id()
    );
    unsafe {
        asm!("sti", options(nomem, nostack, preserves_flags));
    }
    Ok(())
}

/// Disable interrupts.
pub fn disable_interrupts() {
    unsafe {
        asm!("cli", options(nomem, nostack, preserves_flags));
    }
}

/// Sleep until the next interrupt.
///
/// Deliberately *not* `nomem`, like `idle_once`: callers loop on state that
/// the interrupt handlers write (`timer::ticks()`, the keyboard ring), and
/// with `nomem` LLVM would be free to hoist those loads out of the loop and
/// spin forever on a stale value. Without it the asm is a compiler memory
/// barrier, so every iteration reloads.
#[inline]
pub fn hlt() {
    unsafe {
        asm!("hlt", options(nostack, preserves_flags));
    }
}

/// Scheduler idle step: `sti; hlt; cli` as one asm block so the one-instruction
/// `sti` shadow guarantees an IRQ that arrives between the caller's check and
/// the `hlt` cannot be lost. Returns with IF=0 after the interrupt was handled.
///
/// Deliberately *not* `nomem`: the IRQ handlers that run inside this block
/// (`wake_stdin`, `wake_sleepers`) write scheduler state in memory. Without
/// `nomem` the asm is a compiler memory barrier, so the caller's loop must
/// reload that state after every idle step instead of hoisting the loads.
#[inline]
pub fn idle_once() {
    unsafe {
        asm!("sti", "hlt", "cli", options(nostack));
    }
}

/// Disable interrupts and spin forever. Also tells the other CPUs (spinning
/// on the BKL) that the kernel is dead, so they stop too.
pub fn halt_forever() -> ! {
    crate::bkl::PANICKING.store(true, Ordering::Relaxed);
    unsafe {
        asm!(
            "cli",
            "2:",
            "hlt",
            "jmp 2b",
            options(noreturn, nomem, nostack)
        );
    }
}
