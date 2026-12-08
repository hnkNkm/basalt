//! Global descriptor table: kernel + user segments and a 64-bit TSS, one copy
//! of each PER CPU.
//!
//! Selector values are kept stable (0x08/0x10/0x18/0x20/0x28) and every CPU's
//! GDT is built from the same template, so a selector means the same thing on
//! every CPU (`sigreturn` and the iretq frames validate against 0x1b/0x23).

use crate::percpu::MAX_CPUS;
use core::arch::asm;
use core::cell::UnsafeCell;

const KERNEL_CODE: u64 = 0x00af_9a00_0000_ffff;
const KERNEL_DATA: u64 = 0x00af_9200_0000_ffff;
// Long-mode user segments: L=1, D=0, DPL=3.
const USER_CODE: u64 = 0x00af_fa00_0000_ffff;
const USER_DATA: u64 = 0x00af_f200_0000_ffff;

pub const KERNEL_CODE_SEL: u16 = 0x08;
pub const KERNEL_DATA_SEL: u16 = 0x10;
pub const USER_CODE_SEL: u16 = 0x18;
pub const USER_DATA_SEL: u16 = 0x20;
pub const TSS_SEL: u16 = 0x28;

/// 104-byte 64-bit TSS. Two fields matter here: RSP0, the stack the CPU
/// switches to on a ring 3 -> ring 0 transition (int 0x80 or an interrupt;
/// the frame is pushed there), and `ist[0]` = IST1, the double-fault stack
/// vector 8 uses (set via `set_ist0`). Field offsets are the unaligned
/// hardware layout (RSP0 at byte 4).
#[repr(C, packed)]
pub struct TaskStateSegment {
    _reserved0: u32,      // 0
    pub rsp0: u64,        // 4
    pub rsp1: u64,        // 12
    pub rsp2: u64,        // 20
    _reserved1: u64,      // 28
    pub ist: [u64; 7],    // 36..92 (ist[0] = IST1: #DF stack; others unused)
    _reserved2: [u8; 10], // 92..102
    pub iopb: u16,        // 102
}

struct TssCell(UnsafeCell<TaskStateSegment>);
// SAFETY: each CPU's TSS is written by that CPU (RSP0 on every dispatch) or,
// before the CPU starts, by the boot CPU (IST1); the CPU reads it on ring
// transitions. Every access goes through a raw pointer.
unsafe impl Sync for TssCell {}

#[allow(clippy::declare_interior_mutable_const)] // per-CPU template copy, never a shared instance
const TSS_INIT: TssCell = TssCell(UnsafeCell::new(TaskStateSegment {
    _reserved0: 0,
    rsp0: 0,
    rsp1: 0,
    rsp2: 0,
    _reserved1: 0,
    ist: [0; 7],
    _reserved2: [0; 10],
    iopb: 104, // beyond the TSS limit: I/O bitmap disabled
}));
static TSS: [TssCell; MAX_CPUS] = [const { TSS_INIT }; MAX_CPUS];

// 0x00 null | 0x08 kcode | 0x10 kdata | 0x18 ucode | 0x20 udata | 0x28 TSS (16B)
struct GdtCell(UnsafeCell<[u64; 7]>);
// SAFETY: a CPU's GDT is written once (TSS descriptor) before its `lgdt`,
// then only read by that CPU.
unsafe impl Sync for GdtCell {}

const GDT_TEMPLATE: [u64; 7] = [
    0,
    KERNEL_CODE, // 0x08
    KERNEL_DATA, // 0x10
    USER_CODE,   // 0x18
    USER_DATA,   // 0x20
    0,           // TSS descriptor low dword pair, filled in per CPU
    0,           // TSS descriptor high dword
];
static GDT: [GdtCell; MAX_CPUS] = [const { GdtCell(UnsafeCell::new(GDT_TEMPLATE)) }; MAX_CPUS];

// The selectors other code hard-codes (sigreturn validates 0x1b/0x23, the
// idle frame uses 0x08/0x10, the IDT gates 0x08): pin them.
const _: () = {
    assert!(KERNEL_CODE_SEL == 0x08 && KERNEL_DATA_SEL == 0x10);
    assert!(USER_CODE_SEL | 3 == 0x1b && USER_DATA_SEL | 3 == 0x23);
    assert!(TSS_SEL == 0x28);
    // Index = selector / 8 in the template.
    assert!(GDT_TEMPLATE[(KERNEL_CODE_SEL / 8) as usize] == KERNEL_CODE);
    assert!(GDT_TEMPLATE[(KERNEL_DATA_SEL / 8) as usize] == KERNEL_DATA);
    assert!(GDT_TEMPLATE[(USER_CODE_SEL / 8) as usize] == USER_CODE);
    assert!(GDT_TEMPLATE[(USER_DATA_SEL / 8) as usize] == USER_DATA);
};

// lgdt expects a 10-byte operand: [limit: u16][base: u64 contiguous at +2].
#[repr(C, packed)]
struct Descriptor {
    limit: u16,
    base: u64,
}

fn tss_desc(base: u64, limit: u64) -> (u64, u64) {
    // 16-byte system descriptor: [0..16) limit, [16..40) base[23:0],
    // [40..48) type fields, [48..56) G/AVL/L/D (all 0 for the TSS),
    // [56..64) base[31:24], second qword = base[63:32].
    let low = (limit & 0xffff)
        | ((base & 0xffffff) << 16)
        | (0x89u64 << 40) // available 64-bit TSS, S=0, DPL=0
        | (((base >> 24) & 0xff) << 56);
    (low, (base >> 32) & 0xffffffff)
}

/// Boot CPU: build and load its GDT + TSS.
pub fn init() {
    prepare_cpu(0);
    load_cpu(0);
}

/// Fill CPU `i`'s TSS descriptor. Done by the boot CPU before `i` starts (and
/// by `init`); touches no hardware state.
pub fn prepare_cpu(i: usize) {
    let tss = TSS[i].0.get();
    let gdt = GDT[i].0.get();
    unsafe {
        let (low, high) = tss_desc(
            tss as u64,
            core::mem::size_of::<TaskStateSegment>() as u64 - 1,
        );
        (*gdt)[5] = low;
        (*gdt)[6] = high;
    }
}

/// Load CPU `i`'s GDT, reload the segment registers and the task register.
/// Runs on CPU `i` itself.
pub fn load_cpu(i: usize) {
    let gdt = GDT[i].0.get();
    unsafe {
        let descriptor = Descriptor {
            limit: (7 * 8 - 1) as u16,
            base: gdt as u64,
        };
        asm!(
            "lgdt [{}]",
            "push 0x08",
            "lea rax, [rip+2f]",
            "push rax",
            "retfq",
            "2:",
            "mov ax, 0x10",
            "mov ds, ax",
            "mov es, ax",
            "mov fs, ax",
            "mov gs, ax",
            "mov ss, ax",
            in(reg) &descriptor,
            out("ax") _,
            options(nostack)
        );
        asm!("ltr ax", in("ax") TSS_SEL, options(nomem, nostack));
    }
}

/// Set the ring-0 stack the CPU switches to on ring 3 -> ring 0 transitions,
/// on the CALLING CPU. The CPU reads RSP0 from memory on every switch, so no
/// reload is needed.
pub fn set_rsp0(v: u64) {
    // RSP0 is at byte 4 of the packed TSS: addr_of_mut keeps the reference
    // unaligned-safe.
    unsafe {
        core::ptr::addr_of_mut!((*TSS[crate::percpu::this_index()].0.get()).rsp0).write(v);
    }
}

/// Set CPU `i`'s IST1 stack (the double-fault gate's). Like RSP0, the CPU
/// re-reads IST entries from the TSS on every gate entry.
pub fn set_ist0_cpu(i: usize, v: u64) {
    unsafe {
        core::ptr::addr_of_mut!((*TSS[i].0.get()).ist[0]).write(v);
    }
}

/// Boot CPU's #DF stack.
pub fn set_ist0(v: u64) {
    set_ist0_cpu(0, v);
}
