//! Ring-3 process support: the single process's control block, user page
//! tables, ELF loading, the ring-0 -> ring-3 trampoline, the syscall `exit`
//! return path and the ring-3 fault kill path.
//!
//! Single user process at a time, no scheduler: the kernel call chain from the
//! shell down to the trampoline stays on the boot stack, so both `exit` and a
//! ring-3 fault can unwind straight back into the shell by restoring the
//! saved rsp/cr3 (see `abandon`). User tables are built by hand (kernel
//! `paging::map_page` is bound to the *current* CR3 and cannot build tables
//! that are not yet loaded) and destroyed by `destroy` through the physmap.
use crate::print;

use alloc::vec::Vec;
use crate::elf::Image;
use crate::fd::FdTable;
use crate::frames::{alloc_frame, free_frame};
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

/// Per-process kernel stack, also programmed into TSS.RSP0. Lives in a free
/// PML4[511] window of the *kernel* tables; the user PML4 copies kernel
/// PML4[511], so the stack is mapped while user tables are active (needed
/// because RSP0 fires before any CR3 switch). Fresh frames are allocated and
/// mapped for every `run` and freed again on exit / kill.
const KERNEL_STACK_TOP: u64 = 0xffff_ffff_ff00_0000;
const KERNEL_STACK_PAGES: u64 = 8;

/// Double-fault handler stack (IST1): 4 pages just above the kernel stack
/// window. Mapped once into the kernel tables and shared with every user
/// space via PML4[511], so the #DF handler runs no matter which CR3 is active
/// when the double fault fires — including with a broken RSP0.
const DF_STACK_TOP: u64 = 0xffff_ffff_ff10_0000;
const DF_STACK_PAGES: u64 = 4;

/// Process control block for the single ring-3 process. `#[repr(C)]` and the
/// two leading fields are pinned because the trampoline assembly stores the
/// boot-stack rsp and kernel CR3 at fixed offsets 0/8 of this struct.
#[repr(C)]
struct Process {
    /// Boot-stack rsp saved by the trampoline before the context switch.
    tramp_saved_rsp: u64, // offset 0
    /// Kernel CR3 saved by the trampoline before the context switch.
    tramp_saved_cr3: u64, // offset 8
    /// Per-process file descriptors (std fds are installed by `run`).
    fds: FdTable, // offset 16
    /// Physical address of the running user PML4; 0 = no process.
    pml4: u64,
    /// User heap window base and current page-aligned break (0 = no process).
    heap_base: u64,
    brk: u64,
    /// Lowest currently mapped user-stack page; lowered by demand growth.
    stack_low: u64,
    /// Physical frames of the per-run process kernel stack.
    kstack: [u64; KERNEL_STACK_PAGES as usize],
    /// True between `run` and `abandon`: the kernel-stack PTEs exist and must
    /// be torn down (cleared + invlpg'd) before the next run remaps the VAs.
    kstack_mapped: bool,
    /// A process is loaded and running (guards a nested `run`).
    active: bool,
    /// Framebuffer location (boot constant, set once by `init`).
    fb_addr: u64,
    fb_size: u64,
}

#[repr(transparent)]
struct ProcessCell(UnsafeCell<Process>);
// SAFETY: single-core kernel. The trampoline and the interrupt stubs keep IF
// off while process state is touched, so there is no concurrent access.
// repr(transparent) keeps the cell's address identical to the Process, which
// the trampoline below writes at fixed offsets 0/8.
unsafe impl Sync for ProcessCell {}

static PROCESS: ProcessCell = ProcessCell(UnsafeCell::new(Process {
    tramp_saved_rsp: 0,
    tramp_saved_cr3: 0,
    fds: FdTable::new(),
    pml4: 0,
    heap_base: 0,
    brk: 0,
    stack_low: 0,
    kstack: [0; KERNEL_STACK_PAGES as usize],
    kstack_mapped: false,
    active: false,
    fb_addr: 0,
    fb_size: 0,
}));

// ABI pinning: the trampoline assembly stores the boot-stack rsp and kernel
// CR3 at fixed offsets 0/8 of the PCB.
const _: () = {
    assert!(core::mem::offset_of!(Process, tramp_saved_rsp) == 0);
    assert!(core::mem::offset_of!(Process, tramp_saved_cr3) == 8);
    assert!(core::mem::offset_of!(Process, fds) == 16);
};

/// Sole access point for the PCB (single-threaded kernel; the stubs keep IF
/// off, so there is no concurrency around process state). The UnsafeCell
/// pointer avoids creating references to a `static mut`.
fn pcb() -> &'static mut Process {
    unsafe { &mut *PROCESS.0.get() }
}

/// Set boot constants and allocate the permanent double-fault IST stack.
/// Called once from kernel_main, after the frame allocator is up and while
/// the kernel CR3 is active.
pub fn init(bi: &BootInfo) {
    let p = pcb();
    p.fb_addr = bi.fb_addr;
    p.fb_size = bi.fb_size;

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
// switch to the kernel CR3 first (see `abandon`).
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

/// Shell command `run <file>`: load the ELF from the mounted FAT volume,
/// build a fresh user address space and jump into ring 3.
pub fn run(path: &str) {
    let p = pcb();
    if p.active {
        print!("run: a process is already running\n");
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

    if let Err(e) = unsafe { build_user_as(pml4, &img, &data) } {
        print!("run: {}\n", e);
        unsafe { destroy(pml4) };
        return;
    }

    // Per-run kernel stack: fresh frames every run (zero-filled, so nothing
    // leaks between runs), mapped at the fixed KERNEL_STACK_TOP window in the
    // kernel tables and therefore visible from the user tables via PML4[511].
    // The previous run's mapping was cleared + invlpg'd by cleanup_kstack, so
    // paging::map_page cannot hit its already-mapped error.
    let mut kstack = [0u64; KERNEL_STACK_PAGES as usize];
    let mut mapped = 0usize;
    for i in 0..KERNEL_STACK_PAGES as usize {
        let Some(phys) = alloc_frame() else {
            // Roll back the frames mapped so far (otherwise the leftover PTEs
            // would trip map_page's already-mapped error on the next run).
            unsafe { unmap_kstack(&kstack, mapped) };
            print!("run: out of frames\n");
            unsafe { destroy(pml4) };
            return;
        };
        unsafe {
            ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
            if let Err(e) = crate::paging::map_page(
                KERNEL_STACK_TOP - (i as u64 + 1) * 0x1000,
                phys,
                PRESENT | WRITABLE | NX,
            ) {
                free_frame(phys);
                unmap_kstack(&kstack, mapped);
                print!("run: {}\n", e);
                destroy(pml4);
                return;
            }
        }
        kstack[i] = phys;
        mapped += 1;
    }
    p.kstack = kstack;
    p.kstack_mapped = true;
    p.pml4 = pml4;
    p.active = true;
    crate::gdt::set_rsp0(KERNEL_STACK_TOP);
    // Fresh descriptor table for this run: the previous run's FAT buffers
    // were dropped by abandon, and fs 0/1/2 are re-installed here.
    p.fds.reset();
    p.fds.open_std();
    // Per-run demand-paging state: an empty heap at the fixed window base and
    // the initial 8-page stack bottom. No frame is mapped until touched.
    p.heap_base = USER_HEAP_BASE;
    p.brk = USER_HEAP_BASE;
    p.stack_low = USER_STACK_INITIAL_LOW;

    print!("run: loaded '{}' entry={:#x}\n", path, img.entry);
    unsafe { process_trampoline(pml4, img.entry, USER_STACK_TOP) };
}

/// Build the user address space (ELF segments, user stack, framebuffer).
/// Returns a `run:` error string instead of printing/panicking; the caller
/// always destroys the partially built space. A frame allocated here but not
/// yet linked into the tables is freed before returning an error.
unsafe fn build_user_as(pml4: u64, img: &Image, data: &[u8]) -> Result<(), &'static str> {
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
    let p = pcb();
    let (fb_addr, fb_size) = (p.fb_addr, p.fb_size);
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
    fn process_trampoline(ucr3: u64, entry: u64, ustack: u64);
}

/// Syscall `exit`: abandon the user context and return into the shell's call
/// chain (the trampoline's caller). See `abandon` for the ordering contract.
pub unsafe fn exit_current() -> ! {
    abandon()
}

/// Ring-3 fault: log it and abandon the process. Never returns to the
/// interrupt stub — the whole stub frame (register block, error code, iretq
/// frame) is discarded along with the process kernel stack.
pub fn kill_current(frame: *const crate::idt::InterruptFrame, vector: u32) -> ! {
    crate::exceptions::log_fault(frame, vector, "process: fault");
    unsafe { abandon() }
}

/// Common tail of `exit` and the ring-3 fault kill path: tear down the user
/// address space and the process kernel stack, then restore the boot-stack
/// rsp + kernel CR3 saved by the trampoline and unwind back into the shell.
///
/// Call contract (both `int 0x80` exit and ring-3 faults): running on the
/// process kernel stack, user CR3 active, IF cleared by the interrupt gate.
/// Ordering constraints:
///  1. CR3 is switched to the kernel FIRST. The kernel stack is visible from
///     both CR3s (shared PML4[511]), so the switch is safe mid-stack, and the
///     active PML4 must not be freed while running on it. The write also
///     flushes all non-global TLB entries, so no stale user translations
///     survive the free.
///  2. `destroy` runs while we are still on the kernel stack. After the rsp
///     switch, the six callee-saved words the trampoline pushed sit directly
///     below the restored rsp — any Rust call before the pops would clobber
///     them, so nothing may run in between except the pops themselves.
///  3. Nobody allocates frames during the teardown: IF is off and no IRQ
///     handler touches the frame bitmap.
pub unsafe fn abandon() -> ! {
    let p = pcb();
    let pml4 = p.pml4;
    assert!(pml4 != 0, "process: abandon without a running process");
    p.pml4 = 0;
    p.active = false;
    // Drop FAT file buffers before the CR3/rsp teardown. Still on the kernel
    // stack with the user CR3 active; `Vec::drop` only takes the heap lock and
    // frees blocks (it never allocates). Safe point: before the asm below.
    p.fds.reset();
    let cr3 = p.tramp_saved_cr3;
    let rsp = p.tramp_saved_rsp;

    asm!("mov cr3, {0}", in(reg) cr3, options(nostack));
    destroy(pml4);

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
        // The int 0x80 gate cleared IF on entry; the shell loop expects
        // interrupts enabled, so restore IF before unwinding into it.
        "sti",
        "ret",
        rsp = in(reg) rsp,
        cleanup = sym cleanup_kstack,
        options(noreturn)
    );
}

/// Tear down `count` kernel-stack PTEs (clear + `invlpg` + free_frame) for
/// the frames in `frames`. The kernel CR3 must be active and nothing may be
/// executing on the stack anymore. The `invlpg` is required because the same
/// VAs get fresh frames on the next run: a stale translation would redirect
/// kernel-stack writes into a reused user frame.
unsafe fn unmap_kstack(frames: &[u64; KERNEL_STACK_PAGES as usize], count: usize) {
    let kcr3 = current_cr3();
    for i in 0..count {
        let va = KERNEL_STACK_TOP - (i as u64 + 1) * 0x1000;
        clear_pte(kcr3, va);
        asm!("invlpg [{0}]", in(reg) va, options(nostack, preserves_flags));
        free_frame(frames[i]);
    }
}

/// Free the per-run process kernel stack. Called from `abandon`'s asm after
/// the rsp switch and pops — safe because everything below the restored rsp
/// on the boot stack is scratch, and the kernel CR3 is active.
unsafe extern "sysv64" fn cleanup_kstack() {
    let p = pcb();
    if !p.kstack_mapped {
        return;
    }
    p.kstack_mapped = false;
    unmap_kstack(&p.kstack, KERNEL_STACK_PAGES as usize);
}

core::arch::global_asm!(
    ".intel_syntax noprefix",
    //
    // "Returns" via the syscall exit path: callee-saved registers are pushed
    // onto the boot stack and restored by abandon(), so the caller's Rust
    // ABI expectations hold when the process exits. The boot-stack rsp and
    // kernel CR3 are stored at offsets 0/8 of PROCESS (repr(C) pins them).
    "process_trampoline:",
    "    push rbx",
    "    push rbp",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    mov rax, cr3",
    "    lea rcx, [rip+{pcb}]",
    "    mov [rcx], rsp",
    "    mov [rcx+8], rax",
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
    pcb = sym PROCESS,
    kstack = const KERNEL_STACK_TOP,
);
