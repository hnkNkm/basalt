//! Freestanding x86_64 kernel. Entry ABI: `rdi` = &BootInfo (the boot loader
//! also sets `rcx` to the same pointer as a belt-and-suspenders measure for
//! the win64/SysV difference).

#![no_std]
#![no_main]
#![allow(clippy::needless_range_loop)] // hardware table walks index parallel arrays explicitly

extern crate alloc;

mod acpi;
mod ahci;
mod apic;
mod backtrace;
mod bkl;
mod console;
mod cpu;
mod devfs;
mod exceptions;
mod fat;
mod fd;
mod frames;
mod gdt;
mod heap;
mod idt;
mod input;
mod ioapic;
mod irq;
mod keyboard;
mod klog;
mod memfuncs;
mod mouse;
mod net;
mod paging;
mod pci;
mod percpu;
mod pic;
mod pit;
mod port;
mod print;
mod process;
mod procfs;
mod pty;
mod rng;
mod rtc;
mod serial;
mod shell;
mod shm;
mod smp;
mod stack_chk;
mod syscall;
mod tcp;
mod timer;
mod tmpfs;
mod tty;
mod vfs;
mod virtio_net;

use common::BootInfo;

#[global_allocator]
static ALLOC: heap::KernelAlloc = heap::KernelAlloc;

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI: BootInfo pointer is validated here
#[unsafe(no_mangle)]
pub extern "sysv64" fn _start(bi: *const BootInfo) -> ! {
    if bi.is_null() {
        serial::init();
        serial::write_str("kernel: null boot info\n");
        irq::halt_forever();
    }
    let bi = unsafe { &*bi };
    kernel_main(bi)
}

fn kernel_main(bi: &BootInfo) -> ! {
    serial::init();
    serial::write_str("[os] kernel: serial up\n");

    console::init(bi);
    serial::write_str("[os] kernel: console up\n");

    gdt::init();
    idt::init();
    serial::write_str("[os] kernel: gdt+idt up\n");

    frames::init(bi);
    serial::write_str("[os] kernel: frames up\n");
    heap::init();
    process::init(bi);
    percpu::init_bsp(); // idle stack + frame of the boot CPU (it holds the BKL since boot)
    cpu::init(); // SMEP/SMAP/UMIP before any user process exists

    irq::init(bi); // PIC remap + PIT, sti, then LAPIC timer + IOAPIC (PIC/PIT fallback)
    acpi::init_power(bi); // FADT/DSDT _S5_ for SYS_POWEROFF / kernel `poweroff`
    mouse::init();

    print!(
        "[os] kernel 0.1.0 up ({}x{} fb, rsdp {:#x}, {} KiB frame map)\n",
        bi.fb_width,
        bi.fb_height,
        bi.rsdp_addr,
        bi.bitmap_bytes / 1024
    );
    ahci::init();
    vfs::init();
    net::init(); // PCI scan + virtio-net (silent without a NIC)
    smp::start(bi); // application processors (silent with one CPU)
    shell::run()
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    irq::disable_interrupts();
    let rbp: u64;
    let rsp: u64;
    unsafe {
        core::arch::asm!("mov {}, rbp", out(reg) rbp, options(nomem, nostack, preserves_flags));
        core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags));
    }
    serial::write_str("\nKERNEL PANIC: ");
    if let Some(loc) = info.location() {
        serial::write_str(loc.file());
        serial::write_str(":");
        write_u64(loc.line() as u64);
        serial::write_str(": ");
    }
    let _ = core::fmt::write(&mut SerialSink, format_args!("{}", info.message()));
    serial::write_str("\n");
    backtrace::kernel(None, rbp, rsp);
    console::try_write_str("\nKERNEL PANIC - see serial output; halting.\n");
    irq::halt_forever()
}

struct SerialSink;
impl core::fmt::Write for SerialSink {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        serial::write_str(s);
        Ok(())
    }
}

fn write_u64(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    if v == 0 {
        serial::write_byte(b'0');
        return;
    }
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    serial::write_str(core::str::from_utf8(&buf[i..]).unwrap_or("?"));
}
