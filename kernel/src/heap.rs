//! Hand-rolled kernel heap: first-fit linked-list allocator over lazily
//! mapped heap pages, backed by the frame allocator. Powers `alloc`.

use crate::frames::alloc_frame;
use crate::paging;
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

/// Heap grows upward from here (well above the kernel image).
const HEAP_BASE: u64 = 0xffff_ffff_9000_0000;
const HEAP_LIMIT: u64 = 0xffff_ffff_a000_0000; // 256 MiB of virtual heap space

#[repr(C)]
struct Block {
    /// Total size of this block, including the header.
    size: usize,
    next: *mut Block,
}

const HDR: usize = core::mem::size_of::<Block>();
const MIN_BLOCK: usize = 32; // smallest block we keep when splitting
const MAX_ALIGN: usize = 4096;

pub struct Heap {
    head: *mut Block,
    used: u64,
    free: u64,
}

// Single-core kernel; the heap is guarded by the spin lock in the Mutex.
unsafe impl Send for Heap {}

static HEAP: Mutex<Heap> = Mutex::new(Heap {
    head: core::ptr::null_mut(),
    used: 0,
    free: 0,
});

static HEAP_TOP: AtomicU64 = AtomicU64::new(HEAP_BASE);

/// Map the first heap pages; called once after the frame allocator is up.
pub fn init() {
    for _ in 0..4 {
        grow();
    }
}

/// Map one more heap page and add it to the free list.
fn grow() {
    unsafe {
        let top = HEAP_TOP.load(Ordering::Relaxed);
        crate::serial::write_str("[os] heap: grow ");
        crate::serial::write_hex(top);
        crate::serial::write_str("\n");
        if top >= HEAP_LIMIT {
            panic!("heap: virtual heap space exhausted");
        }
        let phys = alloc_frame().expect("heap: out of physical frames");
        crate::serial::write_str("[os] heap: frame ok\n");
        paging::map_page(top, phys, paging::PRESENT | paging::WRITABLE | paging::NX);
        crate::serial::write_str("[os] heap: mapped\n");
        let h = &mut *HEAP.lock();
        let b = top as *mut Block;
        (*b).size = common::PAGE_SIZE as usize;
        (*b).next = core::ptr::null_mut();
        // Pages map upward, so the new page is the highest block: insert it
        // address-sorted (dealloc keeps the list ascending) and coalesce with
        // the block immediately below it, keeping grown pages contiguous.
        let mut prev: *mut Block = core::ptr::null_mut();
        let mut cur = h.head;
        while !cur.is_null() && (cur as usize) < (b as usize) {
            prev = cur;
            cur = (*cur).next;
        }
        (*b).next = cur;
        if prev.is_null() {
            h.head = b;
        } else {
            (*prev).next = b;
            if (prev as usize + (*prev).size) == b as usize {
                (*prev).size += (*b).size;
                (*prev).next = cur;
            }
        }
        h.free += (*b).size as u64;
        HEAP_TOP.store(top + common::PAGE_SIZE, Ordering::Relaxed);
    }
}
pub fn stats() -> (u64, u64) {
    let h = HEAP.lock();
    (h.used, h.free)
}

unsafe fn fit(size: usize, align: usize) -> *mut u8 {
    let h = &mut *HEAP.lock();
    let mut prev: *mut Block = core::ptr::null_mut();
    let mut cur = h.head;
    while !cur.is_null() {
        let b = &mut *cur;
        let start = cur as usize + HDR;
        let usable = b.size - HDR;
        if usable >= size && start % align == 0 {
            let taken: usize;
            if usable >= size + MIN_BLOCK {
                // Split the tail if the remainder can still hold a block.
                let nb = (cur as usize + HDR + size) as *mut Block;
                (*nb).size = usable - size;
                (*nb).next = b.next;
                if prev.is_null() {
                    h.head = nb;
                } else {
                    (*prev).next = nb;
                }
                // Shrink the old header to the handed-out portion so that
                // dealloc finds the real block size at ptr - HDR.
                (*b).size = HDR + size;
                taken = size;
            } else {
                // Consume the whole block; the slack is accounted as used.
                if prev.is_null() {
                    h.head = b.next;
                } else {
                    (*prev).next = b.next;
                }
                taken = usable;
            }
            h.used += taken as u64;
            h.free -= (HDR + taken) as u64;
            return start as *mut u8;
        }
        if usable >= size && start % align != 0 {
            // Front-split to restore alignment: park the misaligned head of
            // the block as a (smaller) free block and retry.
            let pad = (align - (start % align)) % align;
            if pad >= HDR && pad + MIN_BLOCK <= usable {
                let nb = (cur as usize + pad) as *mut Block;
                (*nb).size = b.size - pad;
                (*nb).next = b.next;
                (*b).size = pad;
                (*b).next = nb;
                if prev.is_null() {
                    h.head = cur;
                } else {
                    (*prev).next = cur;
                }
                // The remainder block is now in the list; the scan continues
                // and will match it on the next iteration.
                prev = cur;
                cur = nb;
                continue;
            }
        }
        prev = cur;
        cur = b.next;
    }
    core::ptr::null_mut()
}

pub struct KernelAlloc;

unsafe impl GlobalAlloc for KernelAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() > MAX_ALIGN {
            return core::ptr::null_mut();
        }
        let size = core::cmp::max(align_up(layout.size(), 8), 8);
        let mut grew = 0;
        loop {
            let p = fit(size, layout.align());
            if !p.is_null() {
                return p;
            }
            if HEAP_TOP.load(Ordering::Relaxed) >= HEAP_LIMIT || grew > 64 {
                return core::ptr::null_mut();
            }
            grew += 1;
            grow();
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        let h = &mut *HEAP.lock();
        // fit() hands out `block + HDR`; the real header lives at `block`,
        // so recover it instead of fabricating a new one over user data.
        let b = (ptr as usize - HDR) as *mut Block;
        h.used -= ((*b).size - HDR) as u64;
        h.free += (*b).size as u64;
        // Insert sorted by address, then coalesce with both neighbours.
        let mut prev: *mut Block = core::ptr::null_mut();
        let mut cur = h.head;
        while !cur.is_null() && (cur as usize) < (b as usize) {
            prev = cur;
            cur = (*cur).next;
        }
        (*b).next = cur;
        if prev.is_null() {
            h.head = b;
        } else {
            (*prev).next = b;
        }
        // Coalesce forward.
        if !cur.is_null() && (b as usize + (*b).size) == cur as usize {
            (*b).size += (*cur).size;
            (*b).next = (*cur).next;
        }
        // Coalesce backward.
        if !prev.is_null() && (prev as usize + (*prev).size) == b as usize {
            (*prev).size += (*b).size;
            (*prev).next = (*b).next;
        }
    }
}

fn align_up(v: usize, a: usize) -> usize {
    (v + a - 1) & !(a - 1)
}
