//! Interrupt bootstrap: PIC + PIT + sti, plus idle helper.

use core::arch::asm;

pub fn init() {
    crate::serial::write_str("[os] irq: pic\n");
    crate::pic::init();
    crate::serial::write_str("[os] irq: pit\n");
    crate::pit::init();
    crate::serial::write_str("[os] irq: on\n");
    unsafe {
        core::arch::asm!("sti", options(nomem, nostack, preserves_flags));
    }
    crate::serial::write_str("[os] irq: interrupts enabled\n");
}


/// Disable interrupts.
pub fn disable_interrupts() {
    unsafe {
        asm!("cli", options(nomem, nostack, preserves_flags));
    }
}

/// Sleep until the next interrupt.
#[inline]
pub fn hlt() {
    unsafe {
        asm!("hlt", options(nomem, nostack, preserves_flags));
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

/// Disable interrupts and spin forever.
pub fn halt_forever() -> ! {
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
