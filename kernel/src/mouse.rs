//! PS/2 auxiliary device (mouse) init and IRQ12 packet decoding.
//! The 8042 controller is shared with the keyboard; all accesses run with the
//! BKL and interrupts disabled, so they never interleave with IRQ1/IRQ12.

use crate::port::{io_wait, Port};
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

const DATA: Port = Port(0x60);
const STATUS: Port = Port(0x64);
const CMD: Port = Port(0x64);

fn wait_input() {
    for _ in 0..100_000 {
        if STATUS.inb() & 2 == 0 {
            return;
        }
        io_wait();
    }
}

fn wait_output() -> bool {
    for _ in 0..100_000 {
        if STATUS.inb() & 1 != 0 {
            return true;
        }
        io_wait();
    }
    false
}

fn write_cmd(c: u8) {
    wait_input();
    CMD.outb(c);
}

fn write_data(d: u8) {
    wait_input();
    DATA.outb(d);
    let _ = wait_output();
    let _ = DATA.inb();
}

/// Enable the auxiliary device and its IRQ12. The IRQ route must already be
/// programmed (APIC or PIC fallback). Called once from kernel_main.
pub fn init() {
    let was = crate::irq::save_and_disable();
    write_cmd(0xa8); // enable auxiliary device
    write_cmd(0x20); // read configuration byte
    let mut cfg = if wait_output() { DATA.inb() } else { 0x47 };
    cfg |= 0x03; // auxiliary IRQ + auxiliary clock
    cfg &= !0x20; // keep the auxiliary clock enabled
    write_cmd(0x60);
    write_data(cfg);
    write_cmd(0xd4);
    write_data(0xf6); // defaults
    write_cmd(0xd4);
    write_data(0xf4); // enable data reporting
    crate::irq::restore(was);
    crate::serial::write_str("[os] input: ps/2 mouse irq12\n");
}

static IDX: AtomicUsize = AtomicUsize::new(0);
static P0: AtomicU8 = AtomicU8::new(0);
static P1: AtomicU8 = AtomicU8::new(0);
static P2: AtomicU8 = AtomicU8::new(0);
static BUTTONS: AtomicU8 = AtomicU8::new(0);

/// IRQ12: drain the auxiliary byte(s) and emit decoded input events.
pub fn on_irq() {
    let status = STATUS.inb();
    // Bit 5 is AUX data (mouse); a keyboard byte (bit 5 clear) is left in
    // the controller for IRQ1 rather than consumed here.
    if status & 1 == 0 || status & 0x20 == 0 {
        return;
    }
    let byte = DATA.inb();
    let i = IDX.load(Ordering::Relaxed);
    match i {
        0 => {
            if byte & 0x08 == 0 {
                return; // out of sync
            }
            P0.store(byte, Ordering::Relaxed);
            IDX.store(1, Ordering::Relaxed);
        }
        1 => {
            P1.store(byte, Ordering::Relaxed);
            IDX.store(2, Ordering::Relaxed);
        }
        _ => {
            P2.store(byte, Ordering::Relaxed);
            IDX.store(0, Ordering::Relaxed);
            let flags = P0.load(Ordering::Relaxed);
            let dx = P1.load(Ordering::Relaxed) as i8 as i32;
            // PS/2 Y is positive up; report screen-style coordinates (+y down).
            let dy = -(P2.load(Ordering::Relaxed) as i8 as i32);
            if dx != 0 || dy != 0 {
                crate::input::mouse_move(dx, dy);
            }
            let buttons = flags & 0x07;
            if BUTTONS.swap(buttons, Ordering::Relaxed) != buttons {
                crate::input::mouse_buttons(buttons as u32);
            }
        }
    }
}
