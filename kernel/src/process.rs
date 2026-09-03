//! Ring-3 process support: user page tables, ELF loading, the ring-0 -> ring-3
//! trampoline and the syscall `exit` return path.
//!
//! Single user process at a time, no scheduler: the kernel call chain from the
//! shell down to the trampoline stays on the boot stack, so `exit` can unwind
//! straight back into the shell by restoring the saved rsp/cr3. User tables
//! are built by hand (kernel `paging::map_page` is bound to the *current* CR3
//! and cannot build tables that are not yet loaded).
use crate::print;

use crate::elf::Image;
use crate::frames::alloc_frame;
use crate::paging::{NX, PCD, PRESENT, WRITABLE};
use common::{BootInfo, PAGE_SIZE, PHYSMAP_BASE};
use core::arch::{asm, global_asm};

const USER: u64 = 1 << 2;
const HUGE: u64 = 1 << 7;

/// User stack: 8 pages with the top at this address.
const USER_STACK_TOP: u64 = 0x0000_0000_7fff_f000;
const USER_STACK_PAGES: u64 = 8;

/// Per-process kernel stack, also programmed into TSS.RSP0. Lives in a free
/// PML4[511] window of the *kernel* tables; the user PML4 copies kernel
/// PML4[511], so the stack is mapped while user tables are active (needed
/// because RSP0 fires before any CR3 switch).
const KERNEL_STACK_TOP: u64 = 0xffff_ffff_ff00_0000;
const KERNEL_STACK_PAGES: u64 = 8;

static mut SAVED_RSP: u64 = 0;
static mut SAVED_CR3: u64 = 0;
static mut KERNEL_STACK_MAPPED: bool = false;
static mut FB_ADDR: u64 = 0;
static mut FB_SIZE: u64 = 0;

/// Remember the framebuffer location so it can be mapped 1:1 (cache-disabled)
/// into every user address space; `print!` needs it while user tables are
/// active. Called once from kernel_main.
pub fn init(bi: &BootInfo) {
    unsafe {
        (*core::ptr::addr_of_mut!(FB_ADDR)) = bi.fb_addr;
        (*core::ptr::addr_of_mut!(FB_SIZE)) = bi.fb_size;
    }
}

pub fn current_cr3() -> u64 {
    let v: u64;
    unsafe {
        asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags));
    }
    v & !0xfff
}

/// Address of the page table living at physical address `phys` (physmap).
unsafe fn ptable(phys: u64) -> &'static mut [u64; 512] {
    &mut *((PHYSMAP_BASE + phys) as *mut [u64; 512])
}

fn new_user_pml4() -> Option<u64> {
    let pml4 = alloc_frame()?;
    let kcr3 = current_cr3();
    unsafe {
        ptable(pml4).fill(0);
        // Share the whole higher half: kernel image, physmap (slot 256) and
        // everything else in slot 511 (incl. the process kernel stack once it
        // is mapped into the kernel tables below).
        ptable(pml4)[256] = ptable(kcr3)[256];
        ptable(pml4)[511] = ptable(kcr3)[511];
    }
    Some(pml4)
}

/// Map one 4 KiB page into the table set rooted at `root`, creating
/// intermediate tables from fresh frames where needed.
unsafe fn map_user(root: u64, virt: u64, phys: u64, flags: u64) {
    let p4 = ((virt >> 39) & 0x1ff) as usize;
    let p3 = ((virt >> 30) & 0x1ff) as usize;
    let p2 = ((virt >> 21) & 0x1ff) as usize;
    let p1 = ((virt >> 12) & 0x1ff) as usize;

    let l4 = ptable(root);
    if l4[p4] & PRESENT == 0 {
        let np = alloc_frame().expect("process: out of frames for user page tables");
        ptable(np).fill(0);
        l4[p4] = np | PRESENT | WRITABLE | USER;
    }
    let l3 = ptable(l4[p4] & !0xfff);
    if l3[p3] & PRESENT == 0 {
        let np = alloc_frame().expect("process: out of frames for user page tables");
        ptable(np).fill(0);
        l3[p3] = np | PRESENT | WRITABLE | USER;
    }
    let l2 = ptable(l3[p3] & !0xfff);
    if l2[p2] & PRESENT == 0 {
        let np = alloc_frame().expect("process: out of frames for user page tables");
        ptable(np).fill(0);
        l2[p2] = np | PRESENT | WRITABLE | USER;
    }
    let l1 = ptable(l2[p2] & !0xfff);
    l1[p1] = (phys & !0xfff) | flags;
}

/// Map one 2 MiB page into the table set rooted at `root` (framebuffer).
unsafe fn map_user_2m(root: u64, virt: u64, phys: u64, flags: u64) {
    let p4 = ((virt >> 39) & 0x1ff) as usize;
    let p3 = ((virt >> 30) & 0x1ff) as usize;
    let p2 = ((virt >> 21) & 0x1ff) as usize;

    let l4 = ptable(root);
    if l4[p4] & PRESENT == 0 {
        let np = alloc_frame().expect("process: out of frames for user page tables");
        ptable(np).fill(0);
        l4[p4] = np | PRESENT | WRITABLE | USER;
    }
    let l3 = ptable(l4[p4] & !0xfff);
    if l3[p3] & PRESENT == 0 {
        let np = alloc_frame().expect("process: out of frames for user page tables");
        ptable(np).fill(0);
        l3[p3] = np | PRESENT | WRITABLE | USER;
    }
    let l2 = ptable(l3[p3] & !0xfff);
    l2[p2] = (phys & !0x1f_ffff) | flags | PRESENT | HUGE;
}

/// Translate a virtual address through a 4-level table set (accessed via the
/// physmap). Returns the physical address, or None if unmapped.
pub unsafe fn translate(root: u64, virt: u64) -> Option<u64> {
    let idx = |shift: u32| ((virt >> shift) & 0x1ff) as usize;
    let l4 = ptable(root);
    let e4 = l4[idx(39)];
    if e4 & PRESENT == 0 {
        return None;
    }
    let l3 = ptable(e4 & !0xfff);
    let e3 = l3[idx(30)];
    if e3 & PRESENT == 0 {
        return None;
    }
    if e3 & HUGE != 0 {
        return Some((e3 & 0x000f_ffff_c000_0000) | (virt & 0x3f_ffff_ffff));
    }
    let l2 = ptable(e3 & !0xfff);
    let e2 = l2[idx(21)];
    if e2 & PRESENT == 0 {
        return None;
    }
    if e2 & HUGE != 0 {
        return Some((e2 & 0x000f_ffff_ffff_e000) | (virt & 0x1f_ffff));
    }
    let l1 = ptable(e2 & !0xfff);
    let e1 = l1[idx(12)];
    if e1 & PRESENT == 0 {
        return None;
    }
    // Mask to physical address bits [51:12]: flag bits (NX at 63, etc.) must
    // not leak into the result, or PHYSMAP_BASE + phys overflows bit 63.
    Some((e1 & 0x000f_ffff_ffff_f000) | (virt & 0xfff))
}

/// Shell command `run <file>`: load the ELF from the mounted FAT volume,
/// build a fresh user address space and jump into ring 3.
pub fn run(path: &str) {
    if !crate::ahci::present() {
        print!("ahci: no disk\n");
        return;
    }
    if !crate::fat::mounted() {
        print!("fat: not mounted\n");
        return;
    }
    let data = match crate::fat::read_file(path) {
        Some(d) => d,
        None => {
            print!("run: no such file: '{}'\n", path);
            return;
        }
    };
    let img: Image = match crate::elf::parse(&data) {
        Ok(i) => i,
        Err(e) => {
            print!("run: invalid ELF ({}): '{}'\n", e, path);
            return;
        }
    };
    let pml4 = match new_user_pml4() {
        Some(p) => p,
        None => {
            print!("run: out of frames\n");
            return;
        }
    };

    // PT_LOAD segments: RX for code, RW|NX / R|NX for data, zero-filled tails.
    for seg in &img.segments {
        if (seg.file_offset & 0xfff) != (seg.vaddr & 0xfff) {
            print!("run: segment file/vaddr page offset mismatch\n");
            return;
        }
        let flags = if seg.flags & 1 != 0 {
            PRESENT | USER // PF_X: executable, read-only
        } else if seg.flags & 2 != 0 {
            PRESENT | WRITABLE | USER | NX
        } else {
            PRESENT | USER | NX
        };
        let pages = (seg.memsz + 0xfff) / 0x1000;
        for i in 0..pages {
            let Some(phys) = alloc_frame() else {
                print!("run: out of frames\n");
                return;
            };
            unsafe {
                ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
                map_user(pml4, seg.vaddr + i * 0x1000, phys, flags);
            }
        }
        let file_end = seg.file_offset + seg.filesz;
        if file_end as usize > data.len() {
            print!("run: segment out of file bounds\n");
            return;
        }
        let src = &data[seg.file_offset as usize..file_end as usize];
        for (i, chunk) in src.chunks(PAGE_SIZE as usize).enumerate() {
            let vpage = seg.vaddr + (i as u64) * 0x1000;
            let phys = match unsafe { translate(pml4, vpage) } {
                Some(p) => p & !0xfff,
                None => {
                    print!("run: internal error: unmapped segment page\n");
                    return;
                }
            };
            unsafe {
                ((PHYSMAP_BASE + phys) as *mut u8)
                    .copy_from_nonoverlapping(chunk.as_ptr(), chunk.len());
            }
        }
    }

    // User stack (grows down from USER_STACK_TOP).
    for i in 0..USER_STACK_PAGES {
        let Some(phys) = alloc_frame() else {
            print!("run: out of frames\n");
            return;
        };
        unsafe {
            ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
            map_user(
                pml4,
                USER_STACK_TOP - (i + 1) * 0x1000,
                phys,
                PRESENT | WRITABLE | USER | NX,
            );
        }
    }

    // Framebuffer 1:1, cache-disabled, NX: print! needs it while user tables
    // are active. Not USER-accessible: only the kernel handler writes it.
    let (fb_addr, fb_size) = unsafe { ((*core::ptr::addr_of!(FB_ADDR)), (*core::ptr::addr_of!(FB_SIZE))) };
    if fb_addr != 0 && fb_size != 0 {
        let fb_end = fb_addr + fb_size;
        let mut page = fb_addr & !0x1f_ffff;
        while page < fb_end {
            unsafe { map_user_2m(pml4, page, page, PRESENT | WRITABLE | PCD | NX) };
            page += 0x20_0000;
        }
    }

    // Per-process kernel stack in the kernel tables (shared via PML4[511])
    // plus TSS.RSP0. Mapped once, reused across runs.
    unsafe {
        if !*core::ptr::addr_of!(KERNEL_STACK_MAPPED) {
            for i in 0..KERNEL_STACK_PAGES {
                let phys = alloc_frame().expect("process: out of frames for kernel stack");
                ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
                crate::paging::map_page(
                    KERNEL_STACK_TOP - (i + 1) * 0x1000,
                    phys,
                    PRESENT | WRITABLE | NX,
                );
            }
            (*core::ptr::addr_of_mut!(KERNEL_STACK_MAPPED)) = true;
        }
        (*core::ptr::addr_of_mut!(SAVED_CR3)) = current_cr3();
        crate::gdt::set_rsp0(KERNEL_STACK_TOP);
    }

    print!("run: loaded '{}' entry={:#x}\n", path, img.entry);
    unsafe { process_trampoline(pml4, img.entry, USER_STACK_TOP) };
}

extern "sysv64" {
    fn process_trampoline(ucr3: u64, entry: u64, ustack: u64);
}

/// Syscall `exit`: abandon the user context and the process kernel stack,
/// restore the saved boot-stack rsp + kernel CR3 and unwind back into the
/// shell (the trampoline's caller). Callee-saved registers were pushed by the
/// trampoline before the context switch and are restored here, keeping the
/// Rust ABI contract with process::run.
pub unsafe fn exit_current() -> ! {
    let cr3 = *core::ptr::addr_of!(SAVED_CR3);
    let rsp = *core::ptr::addr_of!(SAVED_RSP);
    asm!(
        "mov cr3, {cr3}",
        "mov rsp, {rsp}",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        // The int 0x80 gate cleared IF on entry; the shell loop expects
        // interrupts enabled, so restore IF before unwinding into it.
        "sti",
        "ret",
        cr3 = in(reg) cr3,
        rsp = in(reg) rsp,
        options(noreturn)
    );
}

core::arch::global_asm!(
    ".intel_syntax noprefix",
    //
    // "Returns" via the syscall exit path: callee-saved registers are pushed
    // onto the boot stack and restored by exit_current, so the caller's Rust
    // ABI expectations hold when the process exits.
    "process_trampoline:",
    "    push rbx",
    "    push rbp",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    mov rax, cr3",
    "    mov qword ptr [rip+{saved_rsp}], rsp",
    "    mov qword ptr [rip+{saved_cr3}], rax",
    "    mov rsp, {kstack}",
    "    mov cr3, rdi",
    "    mov ax, 0x23",
    "    mov ds, ax",
    "    mov es, ax",
    "    mov fs, ax",
    "    mov gs, ax",
    "    push 0x23",  // SS = user data | RPL 3
    "    push rdx",   // user RSP
    "    push 0x202", // RFLAGS (IF on)
    "    push 0x1b",  // CS = user code | RPL 3
    "    push rsi",   // RIP = entry
    "    iretq",
    saved_rsp = sym SAVED_RSP,
    saved_cr3 = sym SAVED_CR3,
    kstack = const KERNEL_STACK_TOP,
);
