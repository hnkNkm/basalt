//! 8259 PIC remapping, masking and EOI. The PIC is the interrupt controller
//! only on the fallback path; with the APIC up it stays remapped (so its
//! spurious vectors land in 32..47, never on CPU exception vectors) but fully
//! masked.

use crate::port::{io_wait, Port};

const MASTER_CMD: Port = Port(0x20);
const MASTER_DATA: Port = Port(0x21);
const SLAVE_CMD: Port = Port(0xa0);
const SLAVE_DATA: Port = Port(0xa1);

/// Remap both PICs to vectors 32..47, enable IRQ0/1/2/4 (timer, keyboard,
/// cascade, COM1 RX), mask everything else.
pub fn init() {
    MASTER_CMD.outb(0x11);
    io_wait();
    SLAVE_CMD.outb(0x11);
    io_wait();
    MASTER_DATA.outb(0x20); // vector offset 32
    io_wait();
    SLAVE_DATA.outb(0x28); // vector offset 40
    io_wait();
    MASTER_DATA.outb(0x04); // slave on IRQ2
    io_wait();
    SLAVE_DATA.outb(0x02); // cascade identity
    io_wait();
    MASTER_DATA.outb(0x01); // 8086 mode
    io_wait();
    SLAVE_DATA.outb(0x01);
    io_wait();
    // Unmask 0 (timer), 1 (keyboard), 2 (cascade), 4 (COM1 RX).
    MASTER_DATA.outb(!0b0001_0111);
    SLAVE_DATA.outb(!0b0001_0000); // IRQ12 = mouse
}

/// Mask every line of both PICs.
pub fn mask_all() {
    MASTER_DATA.outb(0xff);
    SLAVE_DATA.outb(0xff);
}

pub fn send_eoi(irq: u32) {
    if irq >= 8 {
        SLAVE_CMD.outb(0x20);
    }
    MASTER_CMD.outb(0x20);
}
