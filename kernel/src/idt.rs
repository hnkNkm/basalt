//! Interrupt descriptor table + hand-written entry stubs.
//!
//! Stubs push all general-purpose registers, pass a pointer to the saved
//! register block plus the vector number to a Rust handler, restore registers
//! and `iretq`. Ring-0 exceptions never return (log + halt); ring-3 faults
//! kill the process and unwind back into the shell (process::abandon).

use core::arch::asm;
/// Register block as pushed by the stubs (ascending addresses from `rsp`).
#[repr(C)]
pub struct CpuRegs {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
}

const IDT_ENTRIES: usize = 129;

#[inline(always)]
fn entry(offset: u64, dpl: u64, ist: u64) -> u64 {
    (offset & 0xffff)
        | (0x08u64 << 16) // selector
        | (1u64 << 47) // present
        | (0x0e << 40) // 64-bit interrupt gate
        | (dpl << 45) // DPL 3 makes vector 0x80 callable from ring 3
        | ((ist & 7) << 32) // IST index (1-based); 1 = double-fault stack
        | ((offset >> 16 & 0xffff) << 48) // offset bits 16-31
}

/// Saved CS from the iretq frame that follows the register block (and the
/// error-code slot) on the stub stack. Low 2 bits = RPL of the interrupted
/// code, i.e. 3 when the exception came from ring 3.
pub fn saved_cs(regs: *const CpuRegs) -> u64 {
    unsafe { *(regs as *const u64).add(17) }
}

static mut IDT: [u64; IDT_ENTRIES * 2] = [0; IDT_ENTRIES * 2];
// lidt expects a 10-byte operand: [limit: u16][base: u64 contiguous at +2].
#[repr(C, packed)]
struct Descriptor {
    limit: u16,
    base: u64,
}

pub fn init() {
    unsafe {
        for v in 0..IDT_ENTRIES {
            // Vectors 48..=0x7f have no stubs: leave their gates non-present.
            if v > 47 && v != 0x80 {
                continue;
            }
            let offset = stub_addr(v);
            // Vector 8 (double fault) runs on IST1: a dedicated stack that is
            // reachable from any CR3, so the handler survives a broken RSP0
            // or a fault while switching to the process kernel stack.
            let ist = if v == 8 { 1 } else { 0 };
            // Long-mode gates are 16 bytes: the 32-bit-style dword pair plus
            // a second dword with the handler's high 32 address bits.
            IDT[v * 2] = entry(offset, if v == 0x80 { 3 } else { 0 }, ist);
            IDT[v * 2 + 1] = (offset >> 32) & 0xffffffff;
        }
        let d = Descriptor {
            limit: (IDT_ENTRIES * 16 - 1) as u16,
            base: IDT.as_ptr() as u64,
        };
        asm!("lidt [{}]", in(reg) &d, options(nostack));
    }
}

/// Physical (link-time) addresses of the stub symbols; the stubs are defined
/// in the `global_asm!` block below.
extern "sysv64" {
    fn isr0();
    fn isr1();
    fn isr2();
    fn isr3();
    fn isr4();
    fn isr5();
    fn isr6();
    fn isr7();
    fn isr8();
    fn isr9();
    fn isr10();
    fn isr11();
    fn isr12();
    fn isr13();
    fn isr14();
    fn isr15();
    fn isr16();
    fn isr17();
    fn isr18();
    fn isr19();
    fn isr20();
    fn isr21();
    fn isr22();
    fn isr23();
    fn isr24();
    fn isr25();
    fn isr26();
    fn isr27();
    fn isr28();
    fn isr29();
    fn isr30();
    fn isr31();
    fn irq0();
    fn irq1();
    fn irq2();
    fn irq3();
    fn irq4();
    fn irq5();
    fn irq6();
    fn irq7();
    fn irq8();
    fn irq9();
    fn irq10();
    fn irq11();
    fn irq12();
    fn irq13();
    fn irq14();
    fn irq15();
    fn isr128();
}

unsafe fn stub_addr(v: usize) -> u64 {
    let f: unsafe extern "sysv64" fn() = match v {
        0 => isr0,
        1 => isr1,
        2 => isr2,
        3 => isr3,
        4 => isr4,
        5 => isr5,
        6 => isr6,
        7 => isr7,
        8 => isr8,
        9 => isr9,
        10 => isr10,
        11 => isr11,
        12 => isr12,
        13 => isr13,
        14 => isr14,
        15 => isr15,
        16 => isr16,
        17 => isr17,
        18 => isr18,
        19 => isr19,
        20 => isr20,
        21 => isr21,
        22 => isr22,
        23 => isr23,
        24 => isr24,
        25 => isr25,
        26 => isr26,
        27 => isr27,
        28 => isr28,
        29 => isr29,
        30 => isr30,
        31 => isr31,
        32 => irq0,
        33 => irq1,
        34 => irq2,
        35 => irq3,
        36 => irq4,
        37 => irq5,
        38 => irq6,
        39 => irq7,
        40 => irq8,
        41 => irq9,
        42 => irq10,
        43 => irq11,
        44 => irq12,
        45 => irq13,
        46 => irq14,
        47 => irq15,
        128 => isr128,
        _ => panic!("idt: no stub for vector {}", v),
    };
    f as u64
}

/// Rust-side common handler called by every stub.
#[unsafe(no_mangle)]
extern "sysv64" fn handle_interrupt(regs: *mut CpuRegs, vector: u32) {
    if vector == 0x80 {
        crate::syscall::on_syscall(regs);
    } else if vector == 14 {
        // Page fault: kept resumable. A future demand-paging resolve that
        // maps the faulting page and simply returns makes the stub's epilogue
        // iretq re-execute the faulting instruction. Today every fault is
        // fatal: ring-3 faults kill the process, ring-0 faults halt.
        crate::exceptions::on_page_fault(regs);
    } else if vector < 32 {
        if saved_cs(regs) & 3 == 3 {
            // Fault from ring 3: kill the process, keep the shell alive.
            crate::process::kill_current(regs, vector);
        } else {
            // Fault in the kernel: log and halt.
            crate::exceptions::on_exception(regs, vector);
        }
    } else {
        let irq = vector - 32;
        match irq {
            0 => crate::pit::on_tick(),
            1 => crate::keyboard::on_irq(),
            _ => {}
        }
        crate::pic::send_eoi(irq);
    }
}

core::arch::global_asm!(
    ".intel_syntax noprefix",
    // One stub per vector. `has_err=1` vectors already have the CPU-pushed
    // error code on the stack; the others get a synthetic 0 so the register
    // block and the stack frame shape stay identical.
    ".macro def_isr num has_err=0",
    "isr\\num:",
    ".if \\has_err == 0",
    "    push 0",
    ".endif",
    "    push rax",
    "    push rbx",
    "    push rcx",
    "    push rdx",
    "    push rsi",
    "    push rdi",
    "    push rbp",
    "    push r8",
    "    push r9",
    "    push r10",
    "    push r11",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    mov rdi, rsp",
    "    mov esi, \\num",
    "    call handle_interrupt",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop r11",
    "    pop r10",
    "    pop r9",
    "    pop r8",
    "    pop rbp",
    "    pop rdi",
    "    pop rsi",
    "    pop rdx",
    "    pop rcx",
    "    pop rbx",
    "    pop rax",
    "    add rsp, 8",
    "    iretq",
    ".endm",
    "def_isr 0",
    "def_isr 1",
    "def_isr 2",
    "def_isr 3",
    "def_isr 4",
    "def_isr 5",
    "def_isr 6",
    "def_isr 7",
    "def_isr 9",
    "def_isr 8, has_err=1",
    "def_isr 10, has_err=1",
    "def_isr 11, has_err=1",
    "def_isr 12, has_err=1",
    "def_isr 13, has_err=1",
    "def_isr 15",
    "def_isr 14, has_err=1",
    "def_isr 16",
    "def_isr 17, has_err=1",
    "def_isr 18",
    "def_isr 19",
    "def_isr 20",
    "def_isr 21",
    "def_isr 22",
    "def_isr 23",
    "def_isr 24",
    "def_isr 25",
    "def_isr 26",
    "def_isr 27",
    "def_isr 28, has_err=1",
    "def_isr 29, has_err=1",
    "def_isr 30, has_err=1",
    "def_isr 31",
    "def_isr 32",
    "def_isr 33",
    "def_isr 34",
    "def_isr 35",
    "def_isr 36",
    "def_isr 37",
    "def_isr 38",
    "def_isr 39",
    "def_isr 40",
    "def_isr 41",
    "def_isr 42",
    "def_isr 43",
    "def_isr 44",
    "def_isr 45",
    "def_isr 46",
    "def_isr 47",
    "def_isr 128",
    ".set irq0, isr32",
    ".set irq1, isr33",
    ".set irq2, isr34",
    ".set irq3, isr35",
    ".set irq4, isr36",
    ".set irq5, isr37",
    ".set irq6, isr38",
    ".set irq7, isr39",
    ".set irq8, isr40",
    ".set irq9, isr41",
    ".set irq10, isr42",
    ".set irq11, isr43",
    ".set irq12, isr44",
    ".set irq13, isr45",
    ".set irq14, isr46",
    ".set irq15, isr47",
);
