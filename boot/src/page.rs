//! Hand-rolled x86_64 page tables for the final (post-UEFI) address space.
//!
//! Everything is built *before* `ExitBootServices`, while the firmware still
//! runs on its own identity-mapped page tables. UEFI firmware (OVMF included)
//! identity-maps all RAM below 4 GiB, so page-table pages and kernel-image
//! pages are written through their physical addresses.
//!
//! After the CR3 switch the loader keeps executing from its own image, which
//! is mapped 1:1 in the new tables.

use uefi::boot::{allocate_pages, AllocateType, MemoryType};

use common::PHYSMAP_BASE;

pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
pub const PCD: u64 = 1 << 4; // cache-disable (framebuffer)
pub const HUGE: u64 = 1 << 7; // 2 MiB page
pub const NX: u64 = 1 << 63;


pub struct Tables {
    pub pml4_phys: u64,
}

/// Allocate and zero one page-table page. The returned value is a physical
/// address, dereferenceable thanks to the firmware's identity mapping.
fn new_pt_page() -> u64 {
    let ptr = allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, 1)
        .expect("boot: page-table allocation failed");
    let phys = ptr.as_ptr() as u64;
    unsafe {
        let t = &mut *(phys as *mut [u64; 512]);
        *t = [0; 512];
    }
    phys
}

/// Address of the page table living at physical address `phys`.
unsafe fn pt(phys: u64) -> &'static mut [u64; 512] {
    &mut *(phys as *mut [u64; 512])
}

fn split(virt: u64) -> (usize, usize, usize, usize) {
    (
        ((virt >> 39) & 0x1ff) as usize,
        ((virt >> 30) & 0x1ff) as usize,
        ((virt >> 21) & 0x1ff) as usize,
        ((virt >> 12) & 0x1ff) as usize,
    )
}

/// Walk/create one 4 KiB mapping. Returns nothing; panics on allocation
/// failure.
pub fn map_4k(t: &Tables, virt: u64, phys: u64, flags: u64) {
    let (p4, p3, p2, p1) = split(virt);
    let flags = flags & !HUGE;
    unsafe {
        let l4 = pt(t.pml4_phys);
        if l4[p4] & PRESENT == 0 {
            let np = new_pt_page();
            l4[p4] = np | PRESENT | WRITABLE;
        }
        let l3 = pt(l4[p4] & !0xfff);
        if l3[p3] & PRESENT == 0 {
            let np = new_pt_page();
            l3[p3] = np | PRESENT | WRITABLE;
        } else if l3[p3] & HUGE != 0 {
            panic!("boot: attempted 4K map over an existing 2M mapping");
        }
        let l2 = pt(l3[p3] & !0xfff);
        if l2[p2] & PRESENT == 0 {
            let np = new_pt_page();
            l2[p2] = np | PRESENT | WRITABLE;
        } else if l2[p2] & HUGE != 0 {
            panic!("boot: attempted 4K map over an existing 2M mapping (PD level)");
        }
        let l1 = pt(l2[p2] & !0xfff);
        l1[p1] = (phys & !0xfff) | flags;
    }
}

/// Walk/create one 2 MiB mapping.
pub fn map_2m(t: &Tables, virt: u64, phys: u64, flags: u64) {
    let (p4, p3, p2, _) = split(virt);
    unsafe {
        let l4 = pt(t.pml4_phys);
        if l4[p4] & PRESENT == 0 {
            let np = new_pt_page();
            l4[p4] = np | PRESENT | WRITABLE;
        }
        let l3 = pt(l4[p4] & !0xfff);
        if l3[p3] & PRESENT == 0 {
            let np = new_pt_page();
            l3[p3] = np | PRESENT | WRITABLE;
        } else if l3[p3] & HUGE != 0 {
            panic!("boot: attempted 2M map over an existing 2M mapping");
        }
        let l2 = pt(l3[p3] & !0xfff);
        l2[p2] = (phys & !0x1f_ffff) | flags | PRESENT | HUGE;
    }
}

pub fn new_tables() -> Tables {
    Tables {
        pml4_phys: new_pt_page(),
    }
}

/// Map `[phys, phys + size)` into the physical-memory window starting at
/// `PHYSMAP_BASE`, using 2 MiB pages.
pub fn map_physmap(t: &Tables, max_ram: u64) {
    let span = (max_ram + 0x1f_ffff) & !0x1f_ffff;
    let mut off = 0u64;
    while off < span {
        map_2m(
            t,
            PHYSMAP_BASE + off,
            off,
            PRESENT | WRITABLE | NX,
        );
        off += 0x20_0000;
    }
}
