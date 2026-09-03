//! Tiny hand-rolled COM1 driver for boot-time diagnostics (plain port I/O).

use core::arch::asm;

#[inline]
pub fn outb(port: u16, value: u8) {
    unsafe {
        asm!(
            "out dx, al",
            in("dx") port,
            in("al") value,
            options(nomem, nostack, preserves_flags)
        );
    }
}

#[inline]
pub fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe {
        asm!(
            "in al, dx",
            out("al") value,
            in("dx") port,
            options(nomem, nostack, preserves_flags)
        );
    }
    value
}

const COM1: u16 = 0x3f8;

pub fn init() {
    outb(COM1 + 1, 0x00); // disable UART interrupts
    outb(COM1 + 3, 0x80); // DLAB on
    outb(COM1 + 0, 0x01); // divisor low (115200 baud)
    outb(COM1 + 1, 0x00); // divisor high
    outb(COM1 + 3, 0x03); // 8N1, DLAB off
    outb(COM1 + 2, 0xc7); // FIFO enabled, cleared, 14-byte threshold
    outb(COM1 + 4, 0x0b); // DTR + RTS + OUT2
}

pub fn write_byte(b: u8) {
    // Wait for the transmit holding register to be empty (LSR bit 5).
    let mut tries = 1_000_000u32;
    while tries > 0 && inb(COM1 + 5) & 0x20 == 0 {
        tries -= 1;
    }
    outb(COM1, b);
}

pub fn write_str(s: &str) {
    for b in s.bytes() {
        write_byte(b);
    }
}

#[macro_export]
macro_rules! boot_print {
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        struct BootOut;
        impl Write for BootOut {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                $crate::serial::write_str(s);
                Ok(())
            }
        }
        let _ = write!(BootOut, $($arg)*);
    }};
}
