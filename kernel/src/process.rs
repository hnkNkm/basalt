//! Ring-3 process slots, the round-robin scheduler and the ring-0 -> ring-3
//! entry path.
//!
//! Up to `MAX_PROCS` processes share the single CPU. Each slot owns its user
//! PML4, kernel stack, fds and demand-paging state. Every IDT stub saves a
//! full frame on the current slot's kernel stack; `handle_interrupt` returns
//! the frame RSP to resume from, so the scheduler can switch frames by
//! returning another slot's saved RSP. Slot kernel stacks live in the shared
//! PML4[511] window and are visible from every user address space, so a CR3
//! switch never unmaps the stack the switch runs on. A slot's resources are
//! freed only after switching back to the boot stack and kernel CR3
//! (`cleanup_all_dead`), never while its stack is still in use.
use crate::print;

use alloc::vec::Vec;
use crate::elf::Image;
use crate::fd::FdTable;
use crate::frames::{alloc_frame, free_frame};
use crate::gdt::{USER_CODE_SEL, USER_DATA_SEL};
use crate::idt::InterruptFrame;
use crate::paging::{NX, PCD, PRESENT, WRITABLE};
use common::{BootInfo, PAGE_SIZE, PHYSMAP_BASE};
use core::arch::asm;
use core::cell::UnsafeCell;

const USER: u64 = 1 << 2;
const HUGE: u64 = 1 << 7;

/// Software PTE bit (bits 52-58 are ignored by hardware) marking a 2 MiB leaf
/// that maps *device* memory. `destroy` must never return such a leaf's frame
/// to the allocator: the framebuffer was never allocated from it, and freeing
/// it would hand out device memory as RAM.
const DEV_NOFREE: u64 = 1 << 52;

/// User stack: 8 pages with the top at this address.
const USER_STACK_TOP: u64 = 0x0000_0000_7fff_f000;
const USER_STACK_PAGES: u64 = 8;

/// User heap window: 64 MiB starting at 512 MiB, well clear of the ELF image
/// (0x400000) and the user stack (top 0x7ffff000). `brk` only moves the break;
/// pages are mapped on first touch by the page-fault path.
const USER_HEAP_BASE: u64 = 0x0000_0000_2000_0000;
const USER_HEAP_MAX: u64 = 64 << 20;

/// Initial user-stack mapping: 8 pages below `USER_STACK_TOP`.
const USER_STACK_INITIAL_LOW: u64 = USER_STACK_TOP - USER_STACK_PAGES * 0x1000;
/// Demand stack growth is capped at 64 additional pages (256 KiB).
const USER_STACK_MAX_GROWTH: u64 = 64 * 0x1000;
const USER_STACK_FLOOR: u64 = USER_STACK_INITIAL_LOW - USER_STACK_MAX_GROWTH;

/// Per-slot kernel stacks in the shared PML4[511] window. Slot `i` occupies
/// `[stack_top(i) - 8*4KiB, stack_top(i))`; the 0x20000 stride leaves a
/// 96 KiB guard gap below each stack. The stacks are mapped in the *kernel*
/// tables, so every user PML4 sees them through the shared slot 511.
const KERNEL_STACK_TOP: u64 = 0xffff_ffff_ff00_0000;
const KERNEL_STACK_PAGES: u64 = 8;
const KERNEL_STACK_STRIDE: u64 = 0x2_0000;

/// Number of process slots (and the `run` argument limit).
const MAX_PROCS: usize = 4;
/// `Sched::current` sentinel: no process owns the CPU (shell context).
const NO_CURRENT: usize = MAX_PROCS;

/// Double-fault handler stack (IST1): 4 pages just above the kernel stack
/// window. Mapped once into the kernel tables and shared with every user
/// space via PML4[511], so the #DF handler runs no matter which CR3 is active
/// when the double fault fires — including with a broken RSP0.
const DF_STACK_TOP: u64 = 0xffff_ffff_ff10_0000;
const DF_STACK_PAGES: u64 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Free,
    Runnable,
    Running,
    Dead,
}

struct Process {
    state: State,
    /// Physical address of the user PML4 (0 when the slot is free).
    pml4: u64,
    /// Per-process file descriptors (std fds are installed on creation).
    fds: FdTable,
    /// User heap window base and current page-aligned break.
    heap_base: u64,
    brk: u64,
    /// Lowest currently mapped user-stack page; lowered by demand growth.
    stack_low: u64,
    /// Physical frames of the slot's kernel stack.
    kstack: [u64; KERNEL_STACK_PAGES as usize],
    kstack_mapped: bool,
    /// Saved IDT-frame RSP to resume from: a synthetic iretq frame before the
    /// first run, then the frame captured on every preemptive switch.
    frame_rsp: u64,
}

impl Process {
    const fn new() -> Self {
        Process {
            state: State::Free,
            pml4: 0,
            fds: FdTable::new(),
            heap_base: 0,
            brk: 0,
            stack_low: 0,
            kstack: [0; KERNEL_STACK_PAGES as usize],
            kstack_mapped: false,
            frame_rsp: 0,
        }
    }
}

struct Sched {
    slots: [Process; MAX_PROCS],
    /// Index of the Running slot, or `NO_CURRENT` while the shell runs.
    current: usize,
    /// Framebuffer location (boot constant, set once by `init`).
    fb_addr: u64,
    fb_size: u64,
}

struct SchedCell(UnsafeCell<Sched>);
// SAFETY: single-core kernel. Interrupt gates keep IF off while scheduler
// state is touched, and every access goes through this cell's raw pointer.
unsafe impl Sync for SchedCell {}
static SCHED: SchedCell = SchedCell(UnsafeCell::new(Sched {
    slots: [const { Process::new() }; MAX_PROCS],
    current: NO_CURRENT,
    fb_addr: 0,
    fb_size: 0,
}));

/// Boot-stack rsp / kernel CR3 saved by `scheduler_start` and consumed by
/// `finish_scheduler` (written from assembly, read via raw pointers).
static mut SHELL_RSP: u64 = 0;
static mut SHELL_CR3: u64 = 0;

fn sched() -> &'static mut Sched {
    // SAFETY: sole accessor; the caller runs with schedulable contexts frozen
    // (IF off or current == NO_CURRENT).
    unsafe { &mut *SCHED.0.get() }
}

/// Sole access point for the running PCB.
fn pcb() -> &'static mut Process {
    let s = sched();
    assert!(s.current < MAX_PROCS, "process: no current process");
    &mut s.slots[s.current]
}

/// Top of `slot`'s kernel stack.
fn stack_top(slot: usize) -> u64 {
    KERNEL_STACK_TOP - slot as u64 * KERNEL_STACK_STRIDE
}

/// Set boot constants and allocate the permanent double-fault IST stack.
/// Called once from kernel_main, after the frame allocator is up and while
/// the kernel CR3 is active.
pub fn init(bi: &BootInfo) {
    let s = sched();
    s.fb_addr = bi.fb_addr;
    s.fb_size = bi.fb_size;
    s.current = NO_CURRENT;

    for i in 0..DF_STACK_PAGES {
        let phys = alloc_frame().expect("process: out of frames for the DF stack");
        unsafe {
            ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
            if let Err(e) = crate::paging::map_page(
                DF_STACK_TOP - (i + 1) * 0x1000,
                phys,
                PRESENT | WRITABLE | NX,
            ) {
                panic!("process: {}", e);
            }
        }
    }
    crate::gdt::set_ist0(DF_STACK_TOP);
}

pub fn current_cr3() -> u64 {
    let v: u64;
    unsafe {
        asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags));
    }
    v & !0xfff
}

/// The running process's descriptor table. Sole mutable accessor (the syscall
/// path runs with IF off except inside fd::read's blocking wait, which never
/// touches the table from interrupt context).
pub fn fds() -> &'static mut FdTable {
    &mut pcb().fds
}

/// `SYS_BRK`: move the page-aligned heap break inside the fixed window.
/// `addr == 0` queries. No page is mapped here; first touches fault and are
/// resolved by `try_demand_page`, so an untouched break costs no frames.
pub fn brk(addr: u64) -> Result<u64, &'static str> {
    let p = pcb();
    if addr == 0 {
        return Ok(p.brk);
    }
    let new = addr.checked_add(0xfff).ok_or("brk: address overflow")? & !0xfff;
    let limit = USER_HEAP_BASE + USER_HEAP_MAX;
    if new < USER_HEAP_BASE || new > limit {
        return Err("brk: address outside the user heap window");
    }
    p.brk = new;
    Ok(new)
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
/// intermediate tables from fresh frames where needed. Returns Err on OOM or
/// when the leaf is already present; an existing leaf PTE is never
/// overwritten. `virt` is guaranteed to be in the lower half by the ELF/user
pub(crate) unsafe fn map_user(root: u64, virt: u64, phys: u64, flags: u64) -> Result<(), &'static str> {
    let p4 = ((virt >> 39) & 0x1ff) as usize;
    let p3 = ((virt >> 30) & 0x1ff) as usize;
    let p2 = ((virt >> 21) & 0x1ff) as usize;
    let p1 = ((virt >> 12) & 0x1ff) as usize;
    // Slots 256 (physmap) and 511 (kernel) are shared with the kernel tables
    // and must never be modified from the user-space builder.
    assert!(
        p4 != 256 && p4 != 511,
        "process: user map touched a shared PML4 slot"
    );

    let l4 = ptable(root);
    if l4[p4] & PRESENT == 0 {
        let np = alloc_frame().ok_or("out of frames for user page tables")?;
        ptable(np).fill(0);
        l4[p4] = np | PRESENT | WRITABLE | USER;
    }
    let l3 = ptable(l4[p4] & !0xfff);
    if l3[p3] & PRESENT == 0 {
        let np = alloc_frame().ok_or("out of frames for user page tables")?;
        ptable(np).fill(0);
        l3[p3] = np | PRESENT | WRITABLE | USER;
    }
    let l2 = ptable(l3[p3] & !0xfff);
    if l2[p2] & PRESENT == 0 {
        let np = alloc_frame().ok_or("out of frames for user page tables")?;
        ptable(np).fill(0);
        l2[p2] = np | PRESENT | WRITABLE | USER;
    }
    let l1 = ptable(l2[p2] & !0xfff);
    if l1[p1] & PRESENT != 0 {
        return Err("user page already mapped");
    }
    l1[p1] = (phys & !0xfff) | flags;
    Ok(())
}

/// Map one 2 MiB page into the table set rooted at `root` (framebuffer).
/// Device memory: the leaf gets DEV_NOFREE so `destroy` never frees it.
unsafe fn map_user_2m(root: u64, virt: u64, phys: u64, flags: u64) -> Result<(), &'static str> {
    let p4 = ((virt >> 39) & 0x1ff) as usize;
    let p3 = ((virt >> 30) & 0x1ff) as usize;
    let p2 = ((virt >> 21) & 0x1ff) as usize;
    assert!(
        p4 != 256 && p4 != 511,
        "process: user map touched a shared PML4 slot"
    );

    let l4 = ptable(root);
    if l4[p4] & PRESENT == 0 {
        let np = alloc_frame().ok_or("out of frames for user page tables")?;
        ptable(np).fill(0);
        l4[p4] = np | PRESENT | WRITABLE | USER;
    }
    let l3 = ptable(l4[p4] & !0xfff);
    if l3[p3] & PRESENT == 0 {
        let np = alloc_frame().ok_or("out of frames for user page tables")?;
        ptable(np).fill(0);
        l3[p3] = np | PRESENT | WRITABLE | USER;
    }
    let l2 = ptable(l3[p3] & !0xfff);
    if l2[p2] & PRESENT != 0 {
        return Err("user 2M page already mapped");
    }
    l2[p2] = (phys & !0x1f_ffff) | flags | PRESENT | HUGE | DEV_NOFREE;
    Ok(())
}

/// Page-fault error-code bits.
const PF_PRESENT: u64 = 1 << 0;
const PF_USER: u64 = 1 << 2;

fn read_cr2() -> u64 {
    let v: u64;
    unsafe {
        asm!("mov {}, cr2", out(reg) v, options(nomem, nostack, preserves_flags));
    }
    v
}

/// Resolve a ring-3 page fault by demand-mapping one zeroed page.
///
/// Called from the page-fault stub with IF=0, on the process kernel stack and
/// with the user PML4 active (so `map_user` operates on the right tables).
/// Returns `Ok(true)` when the page was mapped and the stub can `iretq` to
/// re-execute the instruction, `Ok(false)` when the fault is not a demand
/// candidate (the caller keeps the fatal `process: fault` path), and `Err`
/// when the candidate's mapping/OOM allocation failed.
pub unsafe fn try_demand_page(
    frame: *const crate::idt::InterruptFrame,
) -> Result<bool, &'static str> {
    let f = &*frame;
    // Only ring-3 not-present faults are demand candidates. Protection
    // faults, supervisor accesses and address 0 stay fatal.
    if f.cs & 3 != 3 || f.error & PF_USER == 0 || f.error & PF_PRESENT != 0 {
        return Ok(false);
    }
    let cr2 = read_cr2();
    if cr2 == 0 {
        return Ok(false);
    }
    let p = pcb();
    if p.pml4 == 0 {
        return Ok(false);
    }
    let page = cr2 & !0xfff;
    let heap = cr2 >= p.heap_base && cr2 < p.brk;
    let stack = cr2 < p.stack_low && page >= USER_STACK_FLOOR;
    if !heap && !stack {
        return Ok(false);
    }

    let phys = alloc_frame().ok_or("out of frames for a demand page")?;
    ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
    if let Err(e) = map_user(p.pml4, page, phys, PRESENT | WRITABLE | USER | NX) {
        free_frame(phys);
        return Err(e);
    }
    if stack {
        p.stack_low = page;
    }
    asm!("invlpg [{0}]", in(reg) page, options(nostack, preserves_flags));
    Ok(true)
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
        return Some((e3 & 0x000f_ffff_c000_0000) | (virt & 0x3fff_ffff));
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

/// Translate a *user* virtual address through the table set rooted at `root`.
/// Unlike `translate`, every level must be present **and** user-accessible:
/// the kernel, physmap and other supervisor mappings are invisible to ring 3,
/// so a user-supplied pointer can never be used to read them. Huge (1 GiB and
/// 2 MiB) leaves are handled; addresses at or above `USER_TOP` are rejected
/// before the walk (the lower half is canonical by construction).
pub unsafe fn translate_user(root: u64, virt: u64) -> Option<u64> {
    if virt >= common::USER_TOP {
        return None;
    }
    let idx = |shift: u32| ((virt >> shift) & 0x1ff) as usize;
    let need = PRESENT | USER;
    let l4 = ptable(root);
    let e4 = l4[idx(39)];
    if e4 & need != need {
        return None;
    }
    let l3 = ptable(e4 & !0xfff);
    let e3 = l3[idx(30)];
    if e3 & need != need {
        return None;
    }
    if e3 & HUGE != 0 {
        // 1 GiB leaf: physical bits [51:30] + offset bits [29:0].
        return Some((e3 & 0x000f_ffff_c000_0000) | (virt & 0x3fff_ffff));
    }
    let l2 = ptable(e3 & !0xfff);
    let e2 = l2[idx(21)];
    if e2 & need != need {
        return None;
    }
    if e2 & HUGE != 0 {
        // 2 MiB leaf: physical bits [51:21] + offset bits [20:0].
        return Some((e2 & 0x000f_ffff_ffff_e000) | (virt & 0x1f_ffff));
    }
    let l1 = ptable(e2 & !0xfff);
    let e1 = l1[idx(12)];
    if e1 & need != need {
        return None;
    }
    // Mask to physical bits [51:12] so NX and software bits cannot leak.
    Some((e1 & 0x000f_ffff_ffff_f000) | (virt & 0xfff))
}

//
// User pointer copying.
//
// User virtual addresses are never dereferenced directly. Every helper first
// validates the complete range through `translate_user` (which requires
// PRESENT|USER at every level), then copies via the physmap. Because the
// whole range is checked before the first byte moves, a rejected pointer can
// never leak a kernel/physmap byte, and a partially valid buffer fails as a
// whole.
//

/// Validate that `[ptr, ptr+len)` is entirely user-accessible in the active
/// address space. Zero-length ranges are accepted (nothing is read).
pub fn validate_user_range(ptr: u64, len: u64) -> Result<(), &'static str> {
    if len == 0 {
        return Ok(());
    }
    let end = ptr.checked_add(len).ok_or("user: range overflow")?;
    if end > common::USER_TOP {
        return Err("user: range outside user space");
    }
    let cr3 = current_cr3();
    let mut va = ptr;
    while va < end {
        if unsafe { translate_user(cr3, va) }.is_none() {
            return Err("user: unmapped user page");
        }
        // Jump to the next page boundary, or to `end` within this page.
        va += core::cmp::min(end - va, 0x1000 - (va & 0xfff));
    }
    Ok(())
}

/// Copy `src` to the user address `ptr`.
pub fn copy_to_user(ptr: u64, src: &[u8]) -> Result<(), &'static str> {
    validate_user_range(ptr, src.len() as u64)?;
    let cr3 = current_cr3();
    let mut off = 0usize;
    while off < src.len() {
        let va = ptr + off as u64;
        let page_left = (0x1000 - (va & 0xfff)) as usize;
        let chunk = core::cmp::min(src.len() - off, page_left);
        let phys = unsafe { translate_user(cr3, va) }.ok_or("user: unmapped user page")?;
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr().add(off),
                (PHYSMAP_BASE + phys) as *mut u8,
                chunk,
            );
        }
        off += chunk;
    }
    Ok(())
}

/// Copy `dst.len()` bytes from the user address `ptr`.
pub fn copy_from_user(dst: &mut [u8], ptr: u64) -> Result<(), &'static str> {
    validate_user_range(ptr, dst.len() as u64)?;
    let cr3 = current_cr3();
    let mut off = 0usize;
    while off < dst.len() {
        let va = ptr + off as u64;
        let page_left = (0x1000 - (va & 0xfff)) as usize;
        let chunk = core::cmp::min(dst.len() - off, page_left);
        let phys = unsafe { translate_user(cr3, va) }.ok_or("user: unmapped user page")?;
        unsafe {
            core::ptr::copy_nonoverlapping(
                (PHYSMAP_BASE + phys) as *const u8,
                dst.as_mut_ptr().add(off),
                chunk,
            );
        }
        off += chunk;
    }
    Ok(())
}

/// Copy a NUL-terminated user string, stopping at the NUL (which is not
/// returned). At most `max` bytes are examined; a missing NUL is an error.
pub fn copy_cstr_from_user(ptr: u64, max: usize) -> Result<Vec<u8>, &'static str> {
    let cr3 = current_cr3();
    let mut out = Vec::with_capacity(core::cmp::min(max, 64));
    for i in 0..max {
        let va = ptr.checked_add(i as u64).ok_or("user: string address overflow")?;
        let phys = unsafe { translate_user(cr3, va) }.ok_or("user: unmapped user string")?;
        let b = unsafe { *((PHYSMAP_BASE + phys) as *const u8) };
        if b == 0 {
            return Ok(out);
        }
        out.push(b);
    }
    Err("user: unterminated string")
}

//
// Address-space destruction.
//
// `destroy` mirrors the construction: `new_user_pml4` shares exactly two PML4
// entries with the kernel tables — slot 256 (physmap) and slot 511 (high
// half). Everything else was built by `map_user`/`map_user_2m` and belongs to
// the process. Tables are reached through the physmap, which is visible from
// any CR3, but the *active* PML4 must never be the one being freed: callers
// switch to the kernel CR3 first (see `finish_scheduler` and `destroy_slot`).
//

/// Free the whole user address space rooted at `pml4` back to the frame
/// allocator: leaf frames, intermediate table frames, then the PML4 itself.
unsafe fn destroy(pml4: u64) {
    let l4 = ptable(pml4);
    for p4 in 0..512usize {
        if p4 == 256 || p4 == 511 {
            continue; // shared kernel entries: kernel image, physmap, stacks
        }
        if l4[p4] & PRESENT == 0 {
            continue;
        }
        let pdpt = l4[p4] & !0xfff;
        destroy_pdpt(pdpt);
        free_frame(pdpt);
    }
    free_frame(pml4);
}

unsafe fn destroy_pdpt(pdpt: u64) {
    let l3 = ptable(pdpt);
    for p3 in 0..512usize {
        if l3[p3] & PRESENT == 0 {
            continue;
        }
        let pd = l3[p3] & !0xfff;
        destroy_pd(pd);
        free_frame(pd);
    }
}

unsafe fn destroy_pd(pd: u64) {
    let l2 = ptable(pd);
    for p2 in 0..512usize {
        if l2[p2] & PRESENT == 0 {
            continue;
        }
        if l2[p2] & HUGE != 0 {
            // 2 MiB leaf. Device maps (framebuffer) carry DEV_NOFREE and are
            // never returned to the allocator; plain RAM leafs are.
            if l2[p2] & DEV_NOFREE == 0 {
                free_frame(l2[p2] & 0x000f_ffff_ffff_e000);
            }
            continue;
        }
        let pt = l2[p2] & !0xfff;
        destroy_pt(pt);
        free_frame(pt);
    }
}

unsafe fn destroy_pt(pt: u64) {
    let l1 = ptable(pt);
    for p1 in 0..512usize {
        if l1[p1] & PRESENT == 0 {
            continue;
        }
        free_frame(l1[p1] & 0x000f_ffff_ffff_f000);
    }
}

/// Zero the leaf PTE for `virt` in the table set rooted at `root` (no-op when
/// any level is missing).
unsafe fn clear_pte(root: u64, virt: u64) {
    let idx = |shift: u32| ((virt >> shift) & 0x1ff) as usize;
    let l4 = ptable(root);
    let e4 = l4[idx(39)];
    if e4 & PRESENT == 0 {
        return;
    }
    let l3 = ptable(e4 & !0xfff);
    let e3 = l3[idx(30)];
    if e3 & PRESENT == 0 {
        return;
    }
    let l2 = ptable(e3 & !0xfff);
    let e2 = l2[idx(21)];
    if e2 & PRESENT == 0 || e2 & HUGE != 0 {
        return;
    }
    let l1 = ptable(e2 & !0xfff);
    l1[idx(12)] = 0;
}

/// Shell command `run <file>...`: load one process per path into a free slot
/// and run them round-robin until every one is dead. With one path this is
/// the same blocking `run` as before; the shell call resumes after the last
/// process exits or faults.
pub fn run(paths: &[&str]) {
    if paths.is_empty() {
        print!("usage: run <file>\n");
        return;
    }
    if paths.len() > MAX_PROCS {
        print!("run: too many processes (max {})\n", MAX_PROCS);
        return;
    }
    if !crate::ahci::present() {
        print!("ahci: no disk\n");
        return;
    }
    if !crate::fat::mounted() {
        print!("fat: not mounted\n");
        return;
    }
    if sched().slots.iter().any(|p| p.state != State::Free) {
        print!("run: a process is already running\n");
        return;
    }

    for &path in paths {
        if !load_one(path) {
            destroy_all_slots();
            return;
        }
    }

    // Start the lowest-numbered slot. IF is kept off from just before the
    // Running state is published until scheduler_start's iretq loads the
    // process's own RFLAGS (IF=1), so a timer cannot observe a half-armed
    // slot whose saved frame still lives on the shell stack.
    crate::irq::disable_interrupts();
    let first = (0..MAX_PROCS)
        .find(|&i| sched().slots[i].state == State::Runnable)
        .expect("process: no runnable slot after load");
    let (pml4, frame) = {
        let s = sched();
        s.current = first;
        s.slots[first].state = State::Running;
        crate::gdt::set_rsp0(stack_top(first));
        (s.slots[first].pml4, s.slots[first].frame_rsp)
    };
    unsafe { scheduler_start(pml4, frame) };
    // scheduler_start returns only after finish_scheduler's cleanup restored
    // the shell context and reset every slot to Free.
}

/// Load `path` into the first free slot. Prints the same `run:` diagnostics
/// as the old single-process loader; on failure no slot state is published.
fn load_one(path: &str) -> bool {
    let data = match crate::fat::read_file(path) {
        Some(d) => d,
        None => {
            print!("run: no such file: '{}'\n", path);
            return false;
        }
    };
    let img: Image = match crate::elf::parse(&data) {
        Ok(i) => i,
        Err(e) => {
            print!("run: invalid ELF ({}): '{}'\n", e, path);
            return false;
        }
    };
    let slot = match sched().slots.iter().position(|p| p.state == State::Free) {
        Some(i) => i,
        None => {
            print!("run: no free process slot\n");
            return false;
        }
    };
    let pml4 = match new_user_pml4() {
        Some(p) => p,
        None => {
            print!("run: out of frames\n");
            return false;
        }
    };
    let (fb_addr, fb_size) = {
        let s = sched();
        (s.fb_addr, s.fb_size)
    };
    if let Err(e) = unsafe { build_user_as(pml4, &img, &data, fb_addr, fb_size) } {
        print!("run: {}\n", e);
        unsafe { destroy(pml4) };
        return false;
    }
    let kstack = match unsafe { map_slot_kstack(slot) } {
        Ok(frames) => frames,
        Err(e) => {
            print!("run: {}\n", e);
            unsafe { destroy(pml4) };
            return false;
        }
    };

    // Synthetic user iretq frame at the top of the slot's kernel stack:
    // zeroed registers, user CS/SS with RPL 3, IF on, user stack top.
    let frame = (stack_top(slot) - core::mem::size_of::<InterruptFrame>() as u64)
        as *mut InterruptFrame;
    unsafe {
        core::ptr::write_bytes(
            frame as *mut u8,
            0,
            core::mem::size_of::<InterruptFrame>(),
        );
        (*frame).rip = img.entry;
        (*frame).cs = USER_CODE_SEL as u64 | 3;
        (*frame).rflags = 0x202;
        (*frame).rsp = USER_STACK_TOP;
        (*frame).ss = USER_DATA_SEL as u64 | 3;
    }

    let p = &mut sched().slots[slot];
    p.pml4 = pml4;
    p.kstack = kstack;
    p.kstack_mapped = true;
    p.frame_rsp = frame as u64;
    p.heap_base = USER_HEAP_BASE;
    p.brk = USER_HEAP_BASE;
    p.stack_low = USER_STACK_INITIAL_LOW;
    p.fds.reset();
    p.fds.open_std();
    p.state = State::Runnable;
    print!("run: loaded '{}' entry={:#x}\n", path, img.entry);
    true
}

/// Map `slot`'s 32 KiB kernel stack into the kernel tables. Frames are
/// zero-filled so no kernel data leaks between runs. On failure the pages
/// mapped so far are cleared and freed; intermediate page tables stay.
unsafe fn map_slot_kstack(
    slot: usize,
) -> Result<[u64; KERNEL_STACK_PAGES as usize], &'static str> {
    let top = stack_top(slot);
    let mut frames = [0u64; KERNEL_STACK_PAGES as usize];
    let mut mapped = 0usize;
    for i in 0..KERNEL_STACK_PAGES as usize {
        let Some(phys) = alloc_frame() else {
            unmap_stack_pages(top, &frames, mapped);
            return Err("out of frames");
        };
        ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
        if let Err(e) = crate::paging::map_page(
            top - (i as u64 + 1) * 0x1000,
            phys,
            PRESENT | WRITABLE | NX,
        ) {
            free_frame(phys);
            unmap_stack_pages(top, &frames, mapped);
            return Err(e);
        }
        frames[i] = phys;
        mapped += 1;
    }
    Ok(frames)
}

/// Clear + invlpg + free `count` kernel-stack pages at `top`. The kernel CR3
/// must be active and nothing may be executing on the stack.
unsafe fn unmap_stack_pages(
    top: u64,
    frames: &[u64; KERNEL_STACK_PAGES as usize],
    count: usize,
) {
    let kcr3 = current_cr3();
    for i in 0..count {
        let va = top - (i as u64 + 1) * 0x1000;
        clear_pte(kcr3, va);
        asm!("invlpg [{0}]", in(reg) va, options(nostack, preserves_flags));
        free_frame(frames[i]);
    }
}

/// Release one slot's user address space, kernel stack and fds. Must run with
/// the kernel CR3 active and not on that slot's kernel stack.
unsafe fn destroy_slot(slot: usize) {
    let (pml4, frames, mapped) = {
        let p = &sched().slots[slot];
        (p.pml4, p.kstack, p.kstack_mapped)
    };
    if pml4 != 0 {
        destroy(pml4);
    }
    if mapped {
        unmap_stack_pages(stack_top(slot), &frames, KERNEL_STACK_PAGES as usize);
    }
    let p = &mut sched().slots[slot];
    p.fds.reset();
    p.state = State::Free;
    p.pml4 = 0;
    p.kstack_mapped = false;
    p.frame_rsp = 0;
    p.heap_base = 0;
    p.brk = 0;
    p.stack_low = 0;
}

/// Roll back a partially loaded batch (no slot ever ran).
fn destroy_all_slots() {
    for i in 0..MAX_PROCS {
        if sched().slots[i].state != State::Free {
            unsafe { destroy_slot(i) };
        }
    }
    sched().current = NO_CURRENT;
}

/// Build the user address space (ELF segments, user stack, framebuffer).
/// Returns a `run:` error string instead of printing/panicking; the caller
/// always destroys the partially built space. A frame allocated here but not
/// yet linked into the tables is freed before returning an error.
unsafe fn build_user_as(
    pml4: u64,
    img: &Image,
    data: &[u8],
    fb_addr: u64,
    fb_size: u64,
) -> Result<(), &'static str> {
    // PT_LOAD segments: RX for code, RW|NX / R|NX for data, zero-filled tails.
    for seg in &img.segments {
        if (seg.file_offset & 0xfff) != (seg.vaddr & 0xfff) {
            return Err("segment file/vaddr page offset mismatch");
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
                return Err("out of frames");
            };
            ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
            if let Err(e) = map_user(pml4, seg.vaddr + i * 0x1000, phys, flags) {
                free_frame(phys);
                return Err(e);
            }
        }
        let file_end = seg.file_offset + seg.filesz;
        if file_end as usize > data.len() {
            return Err("segment out of file bounds");
        }
        let src = &data[seg.file_offset as usize..file_end as usize];
        for (i, chunk) in src.chunks(PAGE_SIZE as usize).enumerate() {
            let vpage = seg.vaddr + (i as u64) * 0x1000;
            let Some(phys) = translate(pml4, vpage) else {
                return Err("internal error: unmapped segment page");
            };
            ((PHYSMAP_BASE + (phys & !0xfff)) as *mut u8)
                .copy_from_nonoverlapping(chunk.as_ptr(), chunk.len());
        }
    }

    // User stack (grows down from USER_STACK_TOP).
    for i in 0..USER_STACK_PAGES {
        let Some(phys) = alloc_frame() else {
            return Err("out of frames");
        };
        ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
        if let Err(e) = map_user(
            pml4,
            USER_STACK_TOP - (i + 1) * 0x1000,
            phys,
            PRESENT | WRITABLE | USER | NX,
        ) {
            free_frame(phys);
            return Err(e);
        }
    }

    // Framebuffer 1:1, cache-disabled, NX: print! needs it while user tables
    // are active. Not USER-accessible: only the kernel handler writes it.
    if fb_addr != 0 && fb_size != 0 {
        let Some(fb_end) = fb_addr.checked_add(fb_size) else {
            return Err("framebuffer address overflow");
        };
        let mut page = fb_addr & !0x1f_ffff;
        while page < fb_end {
            map_user_2m(pml4, page, page, PRESENT | WRITABLE | PCD | NX)?;
            page += 0x20_0000;
        }
    }
    Ok(())
}

extern "sysv64" {
    /// Save the shell context, switch to the first process's CR3 and iretq
    /// into its synthetic/saved frame. Returns (via `finish_scheduler`) after
    /// the last process dies and cleanup has restored the shell context.
    fn scheduler_start(ucr3: u64, frame_rsp: u64);
}

/// Round-robin search for the next Runnable slot after `cur`.
fn pick_next(s: &Sched, cur: usize) -> Option<usize> {
    for step in 1..=MAX_PROCS {
        let i = (cur + step) % MAX_PROCS;
        if s.slots[i].state == State::Runnable {
            return Some(i);
        }
    }
    None
}

/// Make `next` the running slot: publish it, point TSS.RSP0 at its kernel
/// stack, switch CR3 and return the frame RSP the IDT stub must resume from.
/// Runs with IF=0 on the old slot's kernel stack, which stays mapped in the
/// new address space through the shared PML4[511].
fn activate(next: usize) -> *mut InterruptFrame {
    let (pml4, frame_rsp) = {
        let s = sched();
        s.current = next;
        s.slots[next].state = State::Running;
        crate::gdt::set_rsp0(stack_top(next));
        (s.slots[next].pml4, s.slots[next].frame_rsp)
    };
    unsafe {
        asm!("mov cr3, {0}", in(reg) pml4, options(nostack));
    }
    frame_rsp as *mut InterruptFrame
}

/// IRQ0 hook: user-mode round-robin. Called after the EOI and tick accounting.
///
/// Only ring-3 frames are switched. A ring-0 frame may hold global locks
/// (heap/console, FAT cache/bounce, AHCI command state) or a per-slot
/// `&mut FdTable`/`Sched` borrow, so preempting it could deadlock or corrupt
/// state. A process blocked in `fd::read` therefore keeps the CPU until the
/// read returns (or the process exits); it does not yield to other slots.
/// Returns the frame unchanged for ring 0 and when no other Runnable slot
/// exists, preserving the single-process behavior.
pub fn on_timer(frame: *mut InterruptFrame) -> *mut InterruptFrame {
    if crate::idt::saved_cs(frame) & 3 != 3 {
        return frame;
    }
    let cur = sched().current;
    if cur >= MAX_PROCS {
        return frame;
    }
    let next = {
        let s = sched();
        if s.slots[cur].state != State::Running {
            return frame;
        }
        let Some(next) = pick_next(s, cur) else {
            return frame;
        };
        s.slots[cur].frame_rsp = frame as u64;
        s.slots[cur].state = State::Runnable;
        next
    };
    activate(next)
}

/// Mark the current slot Dead and switch to the next Runnable slot, or return
/// to the shell when none is left. The dead slot's AS/kstack/fds are freed
/// later by `cleanup_all_dead`, never while its stack is in use.
pub fn terminate_current(_frame: *mut InterruptFrame) -> *mut InterruptFrame {
    let cur = sched().current;
    assert!(
        cur < MAX_PROCS,
        "process: terminate without a current process"
    );
    let next = {
        let s = sched();
        s.slots[cur].state = State::Dead;
        pick_next(s, cur)
    };
    match next {
        Some(next) => activate(next),
        None => finish_scheduler(),
    }
}

/// Ring-3 fault: log it, then terminate the slot. Returns the next slot's
/// frame RSP, or unwinds to the shell through `finish_scheduler`.
pub fn kill_current(frame: *const InterruptFrame, vector: u32) -> *mut InterruptFrame {
    crate::exceptions::log_fault(frame, vector, "process: fault");
    terminate_current(frame as *mut InterruptFrame)
}

/// No Runnable slot remains: restore the shell's boot-stack rsp and kernel
/// CR3, free every dead slot on the boot stack, enable interrupts and ret
/// back into `process::run`.
///
/// Ordering: CR3 is switched first (the current kernel stack is visible from
/// both CR3s); the rsp switch follows immediately, so no Rust call runs on a
/// stack that cleanup is about to free. `cleanup_all_dead` runs with IF=0 and
/// only deallocates; kernel DS/ES/FS/GS are restored (the scheduler entered
/// user mode with selector 0x23) and then `sti` restores the shell's
/// expectation.
fn finish_scheduler() -> ! {
    let cr3 = unsafe { (&raw const SHELL_CR3).read() };
    let rsp = unsafe { (&raw const SHELL_RSP).read() };
    unsafe {
        asm!("mov cr3, {0}", in(reg) cr3, options(nostack));
        asm!(
            "mov rsp, {rsp}",
            "pop r15",
            "pop r14",
            "pop r13",
            "pop r12",
            "pop rbp",
            "pop rbx",
            // rsp is ≡ 8 (mod 16) after the pops; realign for the call.
            "sub rsp, 8",
            "call {cleanup}",
            "add rsp, 8",
            "mov ax, 0x10", // kernel data selector; shell must not run on 0x23
            "mov ds, ax",
            "mov es, ax",
            "mov fs, ax",
            "mov gs, ax",
            "sti",
            "ret",
            rsp = in(reg) rsp,
            cleanup = sym cleanup_all_dead,
            options(noreturn)
        );
    }
}

/// Free every slot left behind by the finished batch. Runs on the boot stack
/// with the kernel CR3 active and IF=0.
unsafe extern "sysv64" fn cleanup_all_dead() {
    for i in 0..MAX_PROCS {
        if sched().slots[i].state != State::Free {
            destroy_slot(i);
        }
    }
    sched().current = NO_CURRENT;
}

core::arch::global_asm!(
    ".intel_syntax noprefix",
    //
    // Save the shell's callee-saved registers and boot-stack rsp, remember
    // the kernel CR3, then enter the first process through its synthetic
    // user frame. finish_scheduler restores exactly this context, so the
    // caller's Rust ABI expectations hold when `run` resumes.
    "scheduler_start:",
    "    push rbx",
    "    push rbp",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    lea rcx, [rip+{shell_rsp}]",
    "    mov [rcx], rsp",
    "    mov rax, cr3",
    "    lea rcx, [rip+{shell_cr3}]",
    "    mov [rcx], rax",
    "    mov ax, 0x23", // user data selector | RPL 3
    "    mov ds, ax",
    "    mov es, ax",
    "    mov fs, ax",
    "    mov gs, ax",
    "    mov cr3, rdi",
    "    mov rsp, rsi",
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
    "    add rsp, 8", // synthetic error code
    "    iretq",
    shell_rsp = sym SHELL_RSP,
    shell_cr3 = sym SHELL_CR3,
);
