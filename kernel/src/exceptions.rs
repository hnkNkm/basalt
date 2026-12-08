//! CPU exception reporting. Ring-0 faults log and halt (unchanged behavior).
//! Ring-3 faults log with the `process: fault` prefix and mark the slot Dead;
//! the scheduler switches to the next process or unwinds to the shell. Page
//! faults (vector 14) are routed through `on_page_fault`, kept resumable for
//! demand paging.

use crate::idt::{saved_cs, InterruptFrame};
use crate::print;

const NAMES: [&str; 32] = [
    "divide-by-zero",
    "debug",
    "nmi",
    "breakpoint",
    "overflow",
    "bound-range",
    "invalid-opcode",
    "device-not-available",
    "double-fault",
    "coproc-segment",
    "invalid-tss",
    "segment-not-present",
    "stack-segment",
    "general-protection",
    "page-fault",
    "reserved-15",
    "x87-fp",
    "alignment-check",
    "machine-check",
    "simd-fp",
    "virtualization",
    "control-protection",
    "reserved-22",
    "reserved-23",
    "reserved-24",
    "reserved-25",
    "reserved-26",
    "reserved-27",
    "hypervisor-injection",
    "vmm-communication",
    "security",
    "reserved-31",
];

/// Log a fault. `frame` is the complete frame left by the IDT stub; the
/// error code and iretq fields are read through `InterruptFrame` so their
/// offsets live in exactly one place. `prefix` distinguishes the fatal
/// kernel path ("EXCEPTION") from the process kill path ("process: fault").
pub fn log_fault(frame: *const InterruptFrame, vector: u32, prefix: &str) {
    let user = saved_cs(frame) & 3 == 3;
    let (rip, rbp) = unsafe { ((*frame).rip, (*frame).regs.rbp) };
    unsafe {
        let f = &*frame;
        let r = &f.regs;
        let name = NAMES.get(vector as usize).copied().unwrap_or("?");
        let cr2: u64;
        core::arch::asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
        // This path may interrupt code that holds the console lock, so never
        // block on it: serial always, framebuffer only with try_lock.
        crate::print::print_args_try(format_args!(
            "\n{} {} ({}) err={:#x} cr2={:#x}\n  rip={:#x} rflags={:#x} rsp={:#x}\n  rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x}\n  rsi={:#x} rdi={:#x} rbp={:#x} r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x}\n",
            prefix, vector, name, f.error, cr2, f.rip, f.rflags, f.rsp,
            r.rax, r.rbx, r.rcx, r.rdx,
            r.rsi, r.rdi, r.rbp, r.r8, r.r9, r.r10, r.r11, r.r12, r.r13, r.r14, r.r15
        ));
    }
    if user {
        crate::backtrace::user(rip, rbp);
    } else {
        crate::backtrace::kernel(Some(rip), rbp, frame as u64);
    }
}

/// NMI (2) and machine check (18): fatal, and handled WITHOUT the BKL. They
/// can land while this CPU is queued in `bkl::lock()`; taking a second ticket
/// behind its own would deadlock, and the lock holder may be the dead CPU. Serial
/// output only plus a best-effort console line (`try_lock`); `halt_forever`
/// also tells the other CPUs.
pub fn on_fatal_nobkl(vector: u32) -> ! {
    crate::bkl::PANICKING.store(true, core::sync::atomic::Ordering::Relaxed);
    crate::serial::write_str("\nKERNEL FATAL: ");
    crate::serial::write_str(if vector == 2 { "NMI" } else { "machine check" });
    crate::serial::write_str(" (vector ");
    crate::serial::write_hex(vector as u64);
    crate::serial::write_str("), halting\n");
    crate::console::try_write_str("\nKERNEL FATAL: NMI/machine check - halting.\n");
    crate::irq::halt_forever()
}

/// Ring-0 exception: log and halt (no recovery).
pub fn on_exception(frame: *const InterruptFrame, vector: u32) -> ! {
    log_fault(frame, vector, "EXCEPTION");
    crate::irq::halt_forever();
}

/// Page fault (vector 14). Resumable by construction: the stub's epilogue
/// restores every register and iretqs, so a demand-paging resolve returns the
/// incoming frame and re-executes the faulting instruction. Ring-3 heap/stack
/// growth is handled by `process::try_demand_page`; anything else is fatal
/// (the slot is marked Dead and the scheduler picks the next process, or the
/// shell resumes). Ring-0 faults log and halt.
pub fn on_page_fault(frame: *mut InterruptFrame) -> *mut InterruptFrame {
    let user = saved_cs(frame) & 3 == 3;
    if user {
        match unsafe { crate::process::try_demand_page(frame) } {
            Ok(true) => return frame,
            Ok(false) => {}
            Err(e) => print!("process: demand page failed: {}\n", e),
        }
    }
    log_fault(frame, 14, if user { "process: fault" } else { "EXCEPTION" });
    if user {
        // The CPU pushed the fault frame at TSS.RSP0 on this slot's kernel
        // stack; the scheduler either switches to another frame or unwinds
        // to the shell when this was the last process.
        crate::process::terminate_current(crate::process::fault_status(14))
    } else {
        crate::irq::halt_forever()
    }
}
