//! PIT channel 0 at `timer::HZ`: the tick source of the PIC fallback path and
//! the reference clock the local APIC timer is calibrated against.

use crate::port::Port;

const PIT_CMD: Port = Port(0x43);
const PIT_CH0: Port = Port(0x40);

/// Program channel 0 for `timer::HZ` interrupts per second (it fires IRQ0
/// once the PIC unmasks the line).
pub fn init() {
    let divisor = 1_193_182u32 / crate::timer::HZ as u32;
    PIT_CMD.outb(0x36); // channel 0, lo/hi, mode 3 (square wave)
    PIT_CH0.outb((divisor & 0xff) as u8);
    PIT_CH0.outb((divisor >> 8) as u8);
}
