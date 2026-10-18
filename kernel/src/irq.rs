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

/// Enable interrupts (counterpart of `disable_interrupts`).
pub fn enable_interrupts() {
    unsafe {
        asm!("sti", options(nomem, nostack, preserves_flags));
    }
}

/// Sleep until the next interrupt.
#[inline]
pub fn hlt() {
    unsafe {
        asm!("hlt", options(nomem, nostack, preserves_flags));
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
