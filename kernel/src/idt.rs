//! Interrupt descriptor table + hand-written entry stubs.
//!
//! Stubs push all general-purpose registers, call the Rust handler and resume
//! from the frame RSP it returns (normally the same frame; the scheduler may
//! return another slot's). Ring-0 exceptions never return (log + halt); ring-3
//! faults kill only the current slot and the scheduler either continues with
//! another process or unwinds back into the shell.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};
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

/// Complete stack frame left by every IDT stub: the saved general registers,
/// the error code (CPU-pushed, or synthetic 0 for vectors without one) and
/// the iretq frame. For ring-0 entries the CPU pushes no RSP/SS, so those two
/// fields are only meaningful for privilege-change frames; only `cs` is read
/// when routing a fault that may have come from ring 0.
#[repr(C)]
pub struct InterruptFrame {
    pub regs: CpuRegs,
    pub error: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

// The entry stubs hard-code this layout. Keep the field offsets pinned: a
// change here must be mirrored in the `global_asm!` push order below.
const _: () = {
    assert!(core::mem::offset_of!(CpuRegs, rax) == 14 * 8);
    assert!(core::mem::offset_of!(InterruptFrame, regs) == 0);
    assert!(core::mem::offset_of!(InterruptFrame, error) == 15 * 8);
    assert!(core::mem::offset_of!(InterruptFrame, rip) == 16 * 8);
    assert!(core::mem::offset_of!(InterruptFrame, cs) == 17 * 8);
    assert!(core::mem::offset_of!(InterruptFrame, rflags) == 18 * 8);
    assert!(core::mem::offset_of!(InterruptFrame, rsp) == 19 * 8);
    assert!(core::mem::offset_of!(InterruptFrame, ss) == 20 * 8);
};

const IDT_ENTRIES: usize = 256;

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

/// Saved CS from the iretq frame. Low 2 bits = RPL of the interrupted code,
/// i.e. 3 when the exception came from ring 3.
pub fn saved_cs(frame: *const InterruptFrame) -> u64 {
    // SAFETY: callers pass the frame pointer produced by the IDT stubs.
    unsafe { (*frame).cs }
}

struct IdtCell(UnsafeCell<[u64; IDT_ENTRIES * 2]>);
// SAFETY: the IDT is written once in `init` before `lidt` and afterwards is
// only read by the CPUs (every CPU loads the same table; no mutation).
unsafe impl Sync for IdtCell {}
static IDT: IdtCell = IdtCell(UnsafeCell::new([0; IDT_ENTRIES * 2]));
// lidt expects a 10-byte operand: [limit: u16][base: u64 contiguous at +2].
#[repr(C, packed)]
struct Descriptor {
    limit: u16,
    base: u64,
}

/// Load the (shared) IDT on the calling CPU.
pub fn load() {
    let d = Descriptor {
        limit: (IDT_ENTRIES * 16 - 1) as u16,
        base: IDT.0.get() as u64,
    };
    unsafe { asm!("lidt [{}]", in(reg) &d, options(nostack)) };
}

pub fn init() {
    let idt = IDT.0.get();
    unsafe {
        for v in 0..IDT_ENTRIES {
            // Only vectors with a stub get a gate; the rest stay non-present.
            if !has_stub(v) {
                continue;
            }
            let offset = stub_addr(v);
            // Vector 8 (double fault) runs on IST1: a dedicated stack that is
            // reachable from any CR3, so the handler survives a broken RSP0
            // or a fault while switching to the process kernel stack.
            let ist = if v == 8 { 1 } else { 0 };
            // Long-mode gates are 16 bytes: the 32-bit-style dword pair plus
            // a second dword with the handler's high 32 address bits.
            (*idt)[v * 2] = entry(offset, if v == 0x80 { 3 } else { 0 }, ist);
            (*idt)[v * 2 + 1] = (offset >> 32) & 0xffffffff;
        }
        let d = Descriptor {
            limit: (IDT_ENTRIES * 16 - 1) as u16,
            base: idt as u64,
        };
        asm!("lidt [{}]", in(reg) &d, options(nostack));
    }
}

// Physical (link-time) addresses of the stub symbols; the stubs are defined
// in the `global_asm!` block below.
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
    fn isr64();
    fn isr65();
    fn isr66();
    fn isr67();
    fn isr128();
    fn isr255();
}

/// Vectors with an entry stub: CPU exceptions 0..=31, the 8259's 32..=47
/// (timer, keyboard, spurious IRQ7/15, ...), the AHCI MSI vector, the syscall
/// gate and the LAPIC spurious vector.
fn has_stub(v: usize) -> bool {
    v <= 47
        || v == crate::irq::VEC_AHCI as usize
        || v == crate::irq::VEC_TIMER_WAIT as usize
        || v == crate::irq::VEC_RESCHED as usize
        || v == crate::irq::VEC_TLB as usize
        || v == 0x80
        || v == crate::irq::VEC_SPURIOUS as usize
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
        64 => isr64,
        65 => isr65,
        66 => isr66,
        67 => isr67,
        128 => isr128,
        255 => isr255,
        _ => panic!("idt: no stub for vector {}", v),
    };
    f as *const () as u64
}

/// Vectors that may be taken while kernel code holds a live `&mut` into the
/// scheduler/fd state (the AHCI wait enables IF with TPR raised, see
/// `ahci.rs`): they touch only MMIO and atomics, and return the incoming frame
/// WITHOUT the `deliver_signals` tail (which reads `Sched`).
fn pure_vector(vector: u32, frame: *mut InterruptFrame) -> u64 {
    match vector {
        // AHCI MSI (APIC mode): collect and clear the port status, then EOI.
        crate::irq::VEC_AHCI => {
            crate::irq::AHCI_COUNT.fetch_add(1, Ordering::Relaxed);
            crate::ahci::on_irq();
            crate::apic::eoi();
        }
        // Watchdog tick during an AHCI wait: the LAPIC timer is temporarily
        // pointed here; it counts the tick but wakes nobody (the sleepers are
        // woken by the next normal tick).
        crate::irq::VEC_TIMER_WAIT => {
            crate::irq::TIMER_COUNT.fetch_add(1, Ordering::Relaxed);
            crate::apic::eoi();
            crate::timer::on_tick();
        }
        // Spurious: the LAPIC's own vector, and the 8259's IRQ7/IRQ15 (a line
        // that dropped before the CPU's INTA). None of them has an in-service
        // bit, so none is acknowledged.
        // TLB shootdown IPI (P15): full local flush (nothing is mapped
        // global) and publish the generation; handled without the BKL because
        // the sender holds it while waiting for this ack.
        crate::irq::VEC_TLB => {
            crate::percpu::flush_local_tlb();
            let gen = crate::percpu::TLB_GEN.load(Ordering::Acquire);
            crate::percpu::cpu().tlb_gen.store(gen, Ordering::Release);
            crate::apic::eoi();
        }
        crate::irq::VEC_SPURIOUS | 39 | 47 => {
            crate::irq::SPURIOUS_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // No handler: no EOI (we cannot know which controller owns it),
        // counted and logged once per vector. Serial only: this can be IRQ
        // context where the console lock is held.
        _ => {
            crate::irq::UNKNOWN_COUNT.fetch_add(1, Ordering::Relaxed);
            log_unknown_once(vector);
        }
    }
    frame as u64
}

/// Bitmap of vectors already reported by `log_unknown_once`.
static UNKNOWN_SEEN: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

fn log_unknown_once(vector: u32) {
    let bit = 1u64 << (vector & 63);
    if UNKNOWN_SEEN[(vector >> 6) as usize & 3].fetch_or(bit, Ordering::Relaxed) & bit == 0 {
        crate::serial::write_str("[os] irq: unexpected vector 0x");
        crate::serial::write_hex(vector as u64);
        crate::serial::write_str(" (ignored, no EOI)\n");
    }
}

/// What `handle_interrupt` hands back to the stub (returned in `rax:rdx`).
#[repr(C)]
pub struct Resume {
    /// Frame RSP to restore and `iretq` from.
    pub frame: u64,
    /// Non-zero: this entry took the BKL; the stub must call `bkl_release`
    /// AFTER it switched `rsp` to `frame` (see `bkl.rs`).
    pub release: u64,
}

/// Vectors handled WITHOUT the BKL: they touch only MMIO and atomics (the
/// AHCI MSI, the AHCI watchdog tick, spurious and unknown vectors; see
/// `pure_vector`). Everything else (exceptions, syscall, timer, keyboard,
/// serial RX, reschedule IPI) is a kernel entry that takes the lock.
fn is_pure(vector: u32) -> bool {
    !(vector < 32
        || vector == 0x80
        || vector == crate::irq::VEC_TIMER
        || vector == crate::irq::VEC_KEYBOARD
        || vector == crate::irq::VEC_SERIAL
        || vector == crate::irq::VEC_MOUSE
        || vector == crate::irq::VEC_RESCHED)
}

/// Rust-side common handler called by every stub. Returns the RSP of the
/// frame the stub should restore and `iretq` from (normally the incoming
/// `frame`; the scheduler returns another slot's saved frame or the CPU's
/// idle frame, and `finish_scheduler` never returns here: it unwinds into the
/// shell) and whether the stub must release the BKL afterwards.
///
/// Entry rules (see `bkl.rs`): ring-3 and idle-context entries take the BKL
/// (a ring-3 entry never holds it); an interrupt nested on the CPU that already
/// holds it (the kernel shell with IF=1, an AHCI wait) does not. Before the
/// lock this function touches only per-CPU data, the LAPIC and atomics. A
/// CPU idling with nothing to do skips the lock for its own timer ticks and
/// for reschedule IPIs only: the boot CPU's tick always takes the lock (it
/// wakes sleepers) and device IRQs always do.
#[unsafe(no_mangle)]
extern "sysv64" fn handle_interrupt(frame: *mut InterruptFrame, vector: u32) -> Resume {
    if is_pure(vector) {
        return Resume {
            frame: pure_vector(vector, frame),
            release: 0,
        };
    }
    if vector == 2 || vector == 18 {
        crate::exceptions::on_fatal_nobkl(vector);
    }
    let idx = crate::percpu::this_index();
    let cpu = crate::percpu::cpu_at(idx);
    let bsp = idx == 0;
    let ring3 = saved_cs(frame) & 3 == 3;
    let holds = cpu.holds.load(Ordering::Relaxed);
    if vector == crate::irq::VEC_TIMER {
        crate::irq::TIMER_COUNT.fetch_add(1, Ordering::Relaxed);
        // EOI first so a preempted process can still receive timer
        // interrupts after the switch. The uptime tick is an atomic: it
        // advances before any BKL spin (boot CPU only: one 100 Hz clock).
        crate::irq::eoi(vector);
        if bsp {
            crate::timer::on_tick();
        }
    } else if vector == crate::irq::VEC_RESCHED {
        crate::apic::eoi();
        if holds {
            // Nested on the lock holder (an AHCI wait): nothing to do, the
            // holder looks at the scheduler when it is done.
            return Resume {
                frame: frame as u64,
                release: 0,
            };
        }
    }
    let idle_entry = !ring3 && !holds && cpu.idle.load(Ordering::Relaxed);
    if idle_entry && (vector == crate::irq::VEC_RESCHED || vector == crate::irq::VEC_TIMER) {
        cpu.woken.store(false, Ordering::Relaxed);
    }
    if idle_entry
        && (vector == crate::irq::VEC_RESCHED || (vector == crate::irq::VEC_TIMER && !bsp))
        && !crate::process::work_pending()
    {
        return Resume {
            frame: frame as u64,
            release: 0,
        };
    }
    let took = !holds;
    if took {
        if idle_entry && !bsp {
            // An idle AP never queues for the lock: it could end up spinning
            // (IF=0) behind a boot CPU that holds it for the whole time the
            // kernel shell runs. On failure it just resumes its idle frame;
            // no wake-up is lost: the holder recomputes the hints and kicks
            // an idle CPU at its release (`bkl_release`), and this CPU's own
            // next 10 ms tick retries.
            if !crate::bkl::try_lock() {
                return Resume {
                    frame: frame as u64,
                    release: 0,
                };
            }
        } else {
            cpu.bkl_waiting.store(true, Ordering::SeqCst);
            crate::bkl::lock();
            cpu.bkl_waiting.store(false, Ordering::SeqCst);
        }
        cpu.holds.store(true, Ordering::Relaxed);
        crate::percpu::sync_kgen(cpu);
        crate::process::bkl_acquired(cpu.current.load(Ordering::Relaxed));
        if bsp && !ring3 && cpu.idle.load(Ordering::Relaxed) && crate::process::batch_done() {
            // The last process ended on another CPU: back to the shell.
            crate::process::finish_scheduler();
        }
    } else {
        assert!(!ring3, "bkl: ring-3 entry on a CPU that holds the lock");
    }
    let resumed: *mut InterruptFrame = if vector == 0x80 {
        match crate::syscall::on_syscall(frame) {
            crate::syscall::Flow::Resume => frame,
            crate::syscall::Flow::Exit(code) => crate::process::terminate_current(code),
            crate::syscall::Flow::Block(wait) => crate::process::block_current(frame, wait),
            crate::syscall::Flow::Yield => crate::process::yield_current(frame),
        }
    } else if vector == 14 {
        crate::exceptions::on_page_fault(frame)
    } else if vector < 32 {
        if ring3 {
            // Fault from ring 3: kill the slot, keep the shell alive.
            crate::process::kill_current(frame, vector)
        } else {
            // Fault in the kernel: log and halt.
            crate::exceptions::on_exception(frame, vector)
        }
    } else {
        match vector {
            crate::irq::VEC_TIMER => {
                if bsp {
                    crate::process::wake_sleepers();
                    crate::net::tick(); // poll the NIC (no allocation)
                }
                if ring3 {
                    cpu.ring3_ticks.fetch_add(1, Ordering::Relaxed);
                }
                crate::process::on_timer(frame)
            }
            crate::irq::VEC_KEYBOARD => {
                crate::irq::KEYBOARD_COUNT.fetch_add(1, Ordering::Relaxed);
                crate::keyboard::on_irq();
                crate::process::wake_stdin();
                crate::irq::eoi(vector);
                crate::process::on_resched(frame)
            }
            crate::irq::VEC_SERIAL => {
                crate::irq::SERIAL_COUNT.fetch_add(1, Ordering::Relaxed);
                crate::serial::on_irq();
                crate::process::wake_stdin();
                crate::irq::eoi(vector);
                crate::process::on_resched(frame)
            }
            crate::irq::VEC_MOUSE => {
                crate::irq::MOUSE_COUNT.fetch_add(1, Ordering::Relaxed);
                crate::mouse::on_irq();
                crate::irq::eoi(vector);
                crate::process::on_resched(frame)
            }
            // The reschedule IPI: its job was to get here (deliver signals,
            // let an idle CPU pick work).
            _ => crate::process::on_resched(frame),
        }
    };
    Resume {
        frame: crate::process::deliver_signals(resumed) as u64,
        release: took as u64,
    }
}

core::arch::global_asm!(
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
    // An interrupt gate clears IF but not DF, and `memmove` (kernel and
    // ulib) runs `std; rep movsb; cld`, so an IRQ landing inside that window
    // arrives with DF=1. The SysV ABI requires DF=0 at every call, and the
    // handler's `rep movsb`/`stosb` (memcpy/memset) would run backwards.
    // `cld` touches no frame state: the interrupted context's DF is saved in
    // the pushed RFLAGS and restored by `iretq`.
    "    cld",
    // RFLAGS.AC: ring 3 can set it, and an interrupt/trap gate does not
    // clear it. With SMAP on, AC=1 lets ring 0 touch user pages, so clear it
    // here, before any Rust code. `pushfq; btr; popfq` works on every CPU
    // (`clac` is #UD without SMAP) and needs no init-time flag; it only
    // changes the live RFLAGS: the user's AC stays in the saved frame and
    // `iretq` restores it. IF is already 0 and `popfq` restores it as-is.
    "    pushfq",
    "    btr qword ptr [rsp], 18",
    "    popfq",
    "    call handle_interrupt",
    "    mov rsp, rax", // frame to resume (same slot or the scheduler's pick)
    // rdx != 0: this entry holds the BKL. Release it only now, on the stack
    // of the frame we resume (another CPU may resume the slot we just left
    // the moment the lock opens). Every register is dead here (the frame
    // pops follow), so rbx can carry rsp across the call.
    "    test rdx, rdx",
    "    jz 3f",
    "    mov rbx, rsp",
    "    and rsp, -16",
    "    call bkl_release",
    "    mov rsp, rbx",
    "3:",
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
    "def_isr 64",
    "def_isr 65",
    "def_isr 66",
    "def_isr 67",
    "def_isr 128",
    "def_isr 255",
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
