//! Kernel-side page table access: lazy 4 KiB mappings through the physmap
//! window (used to grow the heap and map the per-process kernel stacks).

use crate::frames::alloc_frame;
use common::{PAGE_SIZE, PHYSMAP_BASE};
use core::arch::asm;

pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
pub const PCD: u64 = 1 << 4;
pub const NX: u64 = 1 << 63;

fn cr3() -> u64 {
    let v: u64;
    unsafe {
        asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags));
    }
    v & !0xfff
}

unsafe fn pt(phys: u64) -> &'static mut [u64; 512] {
    &mut *((PHYSMAP_BASE + phys) as *mut [u64; 512])
}

/// Map one 4 KiB page, creating intermediate tables (from fresh frames)
/// where needed. Returns `Err` instead of panicking: out of frames, a huge
/// leaf where a table is required, or an already-present leaf PTE.
pub unsafe fn map_page(virt: u64, phys: u64, flags: u64) -> Result<(), &'static str> {
    let root = cr3();
    let p4 = ((virt >> 39) & 0x1ff) as usize;
    let p3 = ((virt >> 30) & 0x1ff) as usize;
    let p2 = ((virt >> 21) & 0x1ff) as usize;
    let p1 = ((virt >> 12) & 0x1ff) as usize;

    let l4 = pt(root);
    if l4[p4] & PRESENT == 0 {
        let np = alloc_frame().ok_or("paging: out of frames for a new page table")?;
        ((PHYSMAP_BASE + np) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
        l4[p4] = np | PRESENT | WRITABLE;
    } else if l4[p4] & (1 << 7) != 0 {
        return Err("paging: 2M leaf where a table is needed (PML4)");
    }
    let l3 = pt(l4[p4] & !0xfff);
    if l3[p3] & PRESENT == 0 {
        let np = alloc_frame().ok_or("paging: out of frames for a new page table")?;
        ((PHYSMAP_BASE + np) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
        l3[p3] = np | PRESENT | WRITABLE;
    } else if l3[p3] & (1 << 7) != 0 {
        return Err("paging: 2M leaf where a table is needed (PDPT)");
    }
    let l2 = pt(l3[p3] & !0xfff);
    if l2[p2] & PRESENT == 0 {
        let np = alloc_frame().ok_or("paging: out of frames for a new page table")?;
        ((PHYSMAP_BASE + np) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
        l2[p2] = np | PRESENT | WRITABLE;
    } else if l2[p2] & (1 << 7) != 0 {
        return Err("paging: 2M leaf where a table is needed (PD)");
    }
    let l1 = pt(l2[p2] & !0xfff);
    if l1[p1] & PRESENT != 0 {
        return Err("paging: remap of already-mapped page");
    }
    l1[p1] = (phys & !0xfff) | flags;
    Ok(())
}
