//! Hand-rolled x86_64 port I/O.

use core::arch::asm;

pub struct Port(pub u16);

impl Port {
    #[inline]
    pub fn outb(&self, value: u8) {
        unsafe {
            asm!(
                "out dx, al",
                in("dx") self.0,
                in("al") value,
                options(nomem, nostack, preserves_flags)
            );
        }
    }

    #[inline]
    pub fn inb(&self) -> u8 {
        let value: u8;
        unsafe {
            asm!(
                "in al, dx",
                out("al") value,
                in("dx") self.0,
                options(nomem, nostack, preserves_flags)
            );
        }
        value
    }

    #[inline]
    pub fn outw(&self, value: u16) {
        unsafe {
            asm!(
                "out dx, ax",
                in("dx") self.0,
                in("ax") value,
                options(nomem, nostack, preserves_flags)
            );
        }
    }

    #[inline]
    pub fn inl(&self) -> u32 {
        let value: u32;
        unsafe {
            asm!(
                "in eax, dx",
                out("eax") value,
                in("dx") self.0,
                options(nomem, nostack, preserves_flags)
            );
        }
        value
    }
    #[inline]
    pub fn outl(&self, value: u32) {
        unsafe {
            asm!(
                "out dx, eax",
                in("dx") self.0,
                in("eax") value,
                options(nomem, nostack, preserves_flags)
            );
        }
    }
}

/// Small I/O delay used during PIC/PIT programming.
#[inline]
pub fn io_wait() {
    Port(0x80).outb(0);
}
