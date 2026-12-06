//! The user heap: the `#[global_allocator]` behind `alloc` in every program
//! that links `ulib`.
//!
//! A first-fit free list over memory obtained only through `brk`. The kernel
//! maps heap pages on first touch, so growing the break costs no frames until
//! the memory is used, and every page is returned when the process exits.
//!
//! Layout. Every block, free or allocated, starts with a 16-byte `Block`
//! header (`size` = whole block size including the header, a multiple of 16;
//! `next` = next free block, unused while allocated). The pointer handed out
//! is `block + 16`, so `dealloc` finds the header at `ptr - 16` whatever the
//! alignment. The free list is ordered by address and `free` merges a block
//! with free neighbours, so adjacent frees coalesce. Blocks are 16-aligned
//! (the break is page-aligned, sizes are multiples of 16).
//!
//! Alignment. Up to 16 is free. A larger `align` (up to 4096) carves the
//! allocation out of a free block at the first suitable address: the block's
//! leading gap stays on the free list as its own block (a gap smaller than
//! `MIN_BLOCK` cannot hold a header, so the next aligned address is used),
//! the tail is split off when at least `MIN_BLOCK` remains.
//!
//! Growth. When nothing fits, the break moves up by whole pages: at least
//! `MIN_GROW`, and enough for the request plus worst-case alignment slack.
//! If that `brk` fails, the exact amount is tried; if that fails `alloc`
//! returns null and the default alloc-error path panics (the `ulib` panic
//! handler then exits 101). The heap never shrinks.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::null_mut;

#[repr(C)]
struct Block {
    size: usize,
    next: *mut Block,
}

const HDR: usize = core::mem::size_of::<Block>();
/// Smallest block: a header plus a little payload; also the smallest
/// remainder worth keeping on the free list.
const MIN_BLOCK: usize = 32;
const PAGE: usize = 4096;
const MIN_GROW: usize = 64 * 1024;
const MAX_ALIGN: usize = 4096;

struct Heap {
    /// Free blocks in ascending address order.
    free: *mut Block,
    /// Current break (0 until the first allocation queries it).
    top: usize,
}

fn align_up(v: usize, a: usize) -> usize {
    (v + a - 1) & !(a - 1)
}

impl Heap {
    /// Find room in the free list; null when nothing fits.
    unsafe fn fit(&mut self, need: usize, align: usize) -> *mut u8 {
        let mut link: *mut *mut Block = &mut self.free;
        let mut b = self.free;
        while !b.is_null() {
            let a = b as usize;
            let end = a + (*b).size;
            let mut p = align_up(a + HDR, align);
            let mut lead = p - HDR - a;
            if lead != 0 && lead < MIN_BLOCK {
                // The gap cannot hold a free-block header: use the next
                // aligned address instead.
                p += align;
                lead += align;
            }
            let start = a + lead; // allocated block = [start, start + size)
            if start + need <= end {
                let rest = end - (start + need);
                let next = (*b).next;
                let (size, after) = if rest >= MIN_BLOCK {
                    let t = (start + need) as *mut Block;
                    (*t).size = rest;
                    (*t).next = next;
                    (need, t)
                } else {
                    (end - start, next)
                };
                if lead != 0 {
                    (*b).size = lead; // stays on the list as the leading gap
                    (*b).next = after;
                } else {
                    *link = after;
                }
                let h = start as *mut Block;
                (*h).size = size;
                (*h).next = null_mut();
                return p as *mut u8;
            }
            link = &mut (*b).next;
            b = (*b).next;
        }
        null_mut()
    }

    /// Return `[addr, addr + size)` to the free list, merging neighbours.
    unsafe fn insert_free(&mut self, addr: usize, size: usize) {
        let mut prev: *mut Block = null_mut();
        let mut cur = self.free;
        while !cur.is_null() && (cur as usize) < addr {
            prev = cur;
            cur = (*cur).next;
        }
        let blk = addr as *mut Block;
        (*blk).size = size;
        (*blk).next = cur;
        if !cur.is_null() && addr + size == cur as usize {
            (*blk).size += (*cur).size;
            (*blk).next = (*cur).next;
        }
        if prev.is_null() {
            self.free = blk;
        } else if prev as usize + (*prev).size == addr {
            (*prev).size += (*blk).size;
            (*prev).next = (*blk).next;
        } else {
            (*prev).next = blk;
        }
    }

    /// Move the break up by at least `want` bytes (page-rounded) and add the
    /// new memory to the free list.
    unsafe fn grow(&mut self, want: usize) -> bool {
        if self.top == 0 {
            let cur = crate::brk(0);
            if cur == u64::MAX {
                return false;
            }
            self.top = cur as usize;
        }
        let exact = align_up(want, PAGE);
        let mut amount = core::cmp::max(exact, MIN_GROW);
        loop {
            let Some(new_top) = self.top.checked_add(amount) else {
                return false;
            };
            if crate::brk(new_top as u64) == new_top as u64 {
                self.insert_free(self.top, amount);
                self.top = new_top;
                return true;
            }
            if amount == exact {
                return false;
            }
            amount = exact;
        }
    }

    unsafe fn alloc(&mut self, layout: Layout) -> *mut u8 {
        let align = core::cmp::max(layout.align(), 16);
        if align > MAX_ALIGN {
            return null_mut();
        }
        let Some(raw) = layout.size().checked_add(HDR + 15) else {
            return null_mut();
        };
        let need = core::cmp::max(raw & !15, MIN_BLOCK);
        loop {
            let p = self.fit(need, align);
            if !p.is_null() {
                return p;
            }
            // Room for the block plus the worst-case leading gap.
            let Some(want) = need.checked_add(2 * align) else {
                return null_mut();
            };
            if !self.grow(want) {
                return null_mut();
            }
        }
    }
}

struct UserAlloc(UnsafeCell<Heap>);

// SAFETY: user programs are single-threaded (one task per process, no signals
// or async callbacks), so the heap is never accessed concurrently.
unsafe impl Sync for UserAlloc {}

unsafe impl GlobalAlloc for UserAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        (*self.0.get()).alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        let h = ptr.sub(HDR) as *mut Block;
        (*self.0.get()).insert_free(h as usize, (*h).size);
    }
}

#[global_allocator]
static ALLOCATOR: UserAlloc = UserAlloc(UnsafeCell::new(Heap {
    free: null_mut(),
    top: 0,
}));
