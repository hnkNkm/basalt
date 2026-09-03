//! COM1 serial output — the kernel's primary debug channel.

use crate::port::Port;

const COM1: u16 = 0x3f8;

pub fn init() {
    Port(COM1 + 1).outb(0x00); // disable UART interrupts
    Port(COM1 + 3).outb(0x80); // DLAB on
    Port(COM1 + 0).outb(0x01); // 115200 baud
    Port(COM1 + 1).outb(0x00);
    Port(COM1 + 3).outb(0x03); // 8N1, DLAB off
    Port(COM1 + 2).outb(0xc7); // FIFO enable + clear
    Port(COM1 + 4).outb(0x0b); // DTR + RTS + OUT2
}

pub fn write_byte(b: u8) {
    let lsr = Port(COM1 + 5);
    while lsr.inb() & 0x20 == 0 {}
    Port(COM1).outb(b);
}

pub fn write_str(s: &str) {
    for b in s.bytes() {
        write_byte(b);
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