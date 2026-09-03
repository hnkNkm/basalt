//! CPU exception reporting. Ring-0 faults log and halt (unchanged behavior).
//! Ring-3 faults log with the `process: fault` prefix and kill the process,
//! unwinding back into the shell via `process::abandon`. Page faults (vector
//! 14) are routed through `on_page_fault`, kept resumable for demand paging.

use crate::idt::{CpuRegs, saved_cs};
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

/// Log a fault. `regs` points at the stub's saved register block; the error
/// code (real or synthetic) and the iretq frame follow it, so the frame
/// layout is identical for every vector. `prefix` distinguishes the fatal
/// kernel path ("EXCEPTION") from the process kill path ("process: fault").
pub fn log_fault(regs: *const CpuRegs, vector: u32, prefix: &str) {
    unsafe {
        let r = &*regs;
        let err = *(regs as *const u64).add(15);
        let rip = *(regs as *const u64).add(16);
        let rflags = *(regs as *const u64).add(18);
        let rsp = *(regs as *const u64).add(19);
        let name = NAMES.get(vector as usize).copied().unwrap_or("?");
        let cr2: u64;
        core::arch::asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
        print!(
            "\n{} {} ({}) err={:#x} cr2={:#x}\n  rip={:#x} rflags={:#x} rsp={:#x}\n  rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x}\n  rsi={:#x} rdi={:#x} rbp={:#x} r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x}\n",
            prefix, vector, name, err, cr2, rip, rflags, rsp,
            r.rax, r.rbx, r.rcx, r.rdx,
            r.rsi, r.rdi, r.rbp, r.r8, r.r9, r.r10, r.r11, r.r12, r.r13, r.r14, r.r15
        );
    }
}

/// Ring-0 exception: log and halt (no recovery).
pub fn on_exception(regs: *const CpuRegs, vector: u32) -> ! {
    log_fault(regs, vector, "EXCEPTION");
    crate::irq::halt_forever();
}

/// Page fault (vector 14). Resumable by construction: the stub's epilogue
/// restores every register and iretqs, so mapping the faulting page and
/// plainly returning re-executes the faulting instruction. That demand-paging
/// resolve is future work; today every fault is fatal. Ring-3 faults kill the
/// process (the stub's register block, error code and iretq frame are
/// discarded with the process kernel stack), ring-0 faults halt.
pub fn on_page_fault(regs: *mut CpuRegs) {
    let user = saved_cs(regs) & 3 == 3;
    log_fault(regs, 14, if user { "process: fault" } else { "EXCEPTION" });
    if user {
        // The CPU pushed the fault frame at TSS.RSP0, exactly like int 0x80:
        // the exit path's CR3/rsp restore applies unchanged.
        unsafe { crate::process::abandon() }
    }
    crate::irq::halt_forever();
}
