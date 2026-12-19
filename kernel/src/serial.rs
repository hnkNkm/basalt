//! COM1 serial output — the kernel's primary debug channel.

use crate::port::Port;

const COM1: u16 = 0x3f8;

pub fn init() {
    Port(COM1 + 1).outb(0x00); // disable UART interrupts
    Port(COM1 + 3).outb(0x80); // DLAB on
    Port(COM1).outb(0x01); // 115200 baud
    Port(COM1 + 1).outb(0x00);
    Port(COM1 + 3).outb(0x03); // 8N1, DLAB off
    Port(COM1 + 2).outb(0x07); // FIFO enable + clear, 1-byte RX trigger
    Port(COM1 + 4).outb(0x0b); // DTR + RTS + OUT2 (OUT2 gates the IRQ)
}

/// Enable the "received data available" interrupt (IRQ4). Called by
/// `irq::init` after the PIC is remapped and before the first `sti`; the
/// I/O APIC route replaces the PIC one when the APIC path is committed.
pub fn enable_rx() {
    Port(COM1 + 1).outb(0x01);
}

/// Drain the UART receive FIFO into the stdin ring without waiting for an
/// interrupt. Also used once with IF=0 after the I/O APIC route goes live,
/// because a byte that arrived while both controllers were masked leaves the
/// UART line high and produces no new edge.
pub fn drain_rx() {
    while Port(COM1 + 5).inb() & 0x01 != 0 {
        let b = Port(COM1).inb();
        crate::keyboard::inject_serial(b);
    }
}

/// IRQ4 handler: drain every pending byte. IIR bit 0 = no interrupt; 0b010 /
/// 0b110 = RX data / FIFO timeout; 0b011 = line status (read LSR to clear).
pub fn on_irq() {
    // Bound the drain: a broken/misbehaving UART that keeps re-asserting a
    // status source must not spin with IF=0 and the BKL held. 64 iterations
    // cover four full 16-byte FIFOs plus status interrupts; the next IRQ (or
    // `drain_rx`) picks up anything left.
    for _ in 0..64 {
        let iir = Port(COM1 + 2).inb();
        if iir & 0x01 != 0 {
            return;
        }
        match (iir >> 1) & 0x07 {
            0b010 | 0b110 => drain_rx(),
            0b011 => {
                let _ = Port(COM1 + 5).inb();
            }
            _ => return,
        }
    }
}

fn uart_byte(b: u8) {
    let lsr = Port(COM1 + 5);
    while lsr.inb() & 0x20 == 0 {}
    Port(COM1).outb(b);
}

/// Kernel serial byte: also mirrors into the `/proc/dmesg` ring.
pub fn write_byte(b: u8) {
    uart_byte(b);
    crate::klog::push_byte(b);
}

/// User console byte: serial only, never recorded in the kernel log ring.
pub fn write_byte_user(b: u8) {
    uart_byte(b);
}

/// Kernel serial string: mirrors into the `/proc/dmesg` ring.
pub fn write_str(s: &str) {
    for b in s.bytes() {
        uart_byte(b);
    }
    crate::klog::push_str(s);
}

/// User console string: serial only, never recorded in the kernel log ring.
pub fn write_str_user(s: &str) {
    for b in s.bytes() {
        uart_byte(b);
    }
}

/// Write a u64 as hex, no allocator involved.
pub fn write_hex(mut v: u64) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 16];
    let mut i = buf.len();
    if v == 0 {
        write_byte(b'0');
        return;
    }
    while v > 0 {
        i -= 1;
        buf[i] = HEX[(v & 0xf) as usize];
        v >>= 4;
    }
    write_str(core::str::from_utf8(&buf[i..]).unwrap_or("?"));
}
