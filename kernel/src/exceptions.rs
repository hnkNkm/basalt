//! CPU exception reporting: log registers and halt (no recovery).

use crate::idt::CpuRegs;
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

/// Called from the IDT common handler; never returns.
pub fn on_exception(regs: *const CpuRegs, vector: u32) -> ! {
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
            "\nEXCEPTION {} ({}) err={:#x} cr2={:#x}\n  rip={:#x} rflags={:#x} rsp={:#x}\n  rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x}\n  rsi={:#x} rdi={:#x} rbp={:#x} r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x}\n",
            vector, name, err, cr2, rip, rflags, rsp,
            r.rax, r.rbx, r.rcx, r.rdx,
            r.rsi, r.rdi, r.rbp, r.r8, r.r9, r.r10, r.r11, r.r12, r.r13, r.r14, r.r15
        );
    }
    crate::irq::halt_forever();
}
