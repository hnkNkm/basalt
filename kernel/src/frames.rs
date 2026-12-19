//! Physical frame allocator: bitmap over the UEFI memory map, accessed
//! through the physmap window. Bit set = frame in use.
//!
//! Frame sharing (fork + copy-on-write). A second table holds one `u8` per
//! frame: the number of EXTRA references beyond the first (0 = exactly one
//! owner, which is what every freshly allocated frame is, so no allocation
//! site needs to know about it). `share` adds an owner, `release` drops one
//! and frees the frame only when the last owner is gone; plain `free_frame`
//! is for frames that are never shared (page tables, kernel stacks, DMA
//! buffers, a frame that was just allocated and never mapped). Every user
//! leaf goes through `release`. The table is carved out of one contiguous run
//! of frames at `init` and reached through the physmap, so it never moves,
//! needs no heap and no lock, and is as usable from the IF=0 page-fault path
//! as the bitmap itself.

use common::{
    memtype_is_free_ram, BootInfo, FREE_RAM_FLOOR, MEMTYPE_BOOT_SERVICES_CODE,
    MEMTYPE_BOOT_SERVICES_DATA, PAGE_SIZE, PHYSMAP_BASE,
};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

static NEXT_HINT: AtomicU64 = AtomicU64::new(0);

pub struct Frames {
    bitmap: &'static mut [u8],
    total_frames: u64,
    /// Extra references per frame (see the module docs), `total_frames` long.
    refs: &'static mut [u8],
}

struct FramesCell(UnsafeCell<Option<Frames>>);
// SAFETY: every access holds the big kernel lock (`bkl.rs`: normal kernel code
// and the ring-3 page-fault demand-paging path alike; the boot CPU holds it
// from boot), so no other CPU or context can allocate concurrently. Every access goes through this
// cell's raw pointer.
unsafe impl Sync for FramesCell {}
static FRAMES: FramesCell = FramesCell(UnsafeCell::new(None));

/// Raw access to the global allocator state (initialized once by `init`).
fn frames() -> &'static mut Option<Frames> {
    unsafe { &mut *FRAMES.0.get() }
}

/// Initialize from the boot-info memory map + preallocated bitmap.
pub fn init(bi: &BootInfo) {
    let bitmap = unsafe {
        core::slice::from_raw_parts_mut(
            (PHYSMAP_BASE + bi.bitmap_addr) as *mut u8,
            bi.bitmap_bytes as usize,
        )
    };
    // Everything is in use by default (boot filled the bitmap with 0xff).
    let total_frames = bi.bitmap_bytes * 8;
    let mut f = Frames {
        bitmap,
        total_frames,
        refs: &mut [],
    };
    // Free conventional RAM and reclaim UEFI boot-services code/data (the
    // firmware is gone after ExitBootServices; the loader allocated
    // everything the kernel still needs as LOADER_DATA, which stays used, and
    // `gdt::init`/`idt::init` already replaced the firmware descriptor tables
    // with IF=0 until `irq::init`). Frames below FREE_RAM_FLOOR are never
    // freed. Runtime services, ACPI, MMIO, reserved and loader types stay used.
    let floor_frame = FREE_RAM_FLOOR / PAGE_SIZE;
    let mut reclaimed: u64 = 0;
    for i in 0..bi.memmap_count {
        let e = unsafe {
            &*((PHYSMAP_BASE + bi.memmap_phys + i * core::mem::size_of::<common::MemEntry>() as u64)
                as *const common::MemEntry)
        };
        if memtype_is_free_ram(e.ty) {
            let start = (e.phys / PAGE_SIZE).max(floor_frame);
            let end = (e.phys + e.pages * PAGE_SIZE) / PAGE_SIZE;
            let boot_services =
                e.ty == MEMTYPE_BOOT_SERVICES_CODE || e.ty == MEMTYPE_BOOT_SERVICES_DATA;
            for frame in start..end.min(f.total_frames) {
                f.set(frame, false);
                if boot_services {
                    reclaimed += 1;
                }
            }
        }
    }
    // Reference-count table: one contiguous run of free frames, zeroed.
    // One byte per frame: 32 frames at 512 MiB (128 KiB), half the old u16
    // table; the counter saturates at 255 extra owners.
    let table_frames = total_frames.div_ceil(PAGE_SIZE);
    let mut run = 0u64;
    let mut start = None;
    for frame in floor_frame..total_frames {
        if f.get(frame) {
            run = 0;
        } else {
            run += 1;
            if run == table_frames {
                start = Some(frame + 1 - table_frames);
                break;
            }
        }
    }
    let start = start.expect("frames: no contiguous run for the refcount table");
    for frame in start..start + table_frames {
        f.set(frame, true);
    }
    // SAFETY: the run is free RAM inside the physmap, now owned by this table
    // for the life of the kernel; zeroed = every frame has no extra owner.
    f.refs = unsafe {
        let p = (PHYSMAP_BASE + start * PAGE_SIZE) as *mut u8;
        core::ptr::write_bytes(p, 0, (table_frames * PAGE_SIZE) as usize);
        core::slice::from_raw_parts_mut(p, total_frames as usize)
    };

    crate::serial::write_str("[os] frames: reclaimed ");
    crate::write_u64(reclaimed);
    crate::serial::write_str(" boot-services pages\n");
    *frames() = Some(f);
}

impl Frames {
    fn set(&mut self, frame: u64, used: bool) {
        let idx = (frame / 8) as usize;
        let bit = frame % 8;
        if used {
            self.bitmap[idx] |= 1 << bit;
        } else {
            self.bitmap[idx] &= !(1 << bit);
        }
    }

    fn get(&self, frame: u64) -> bool {
        let idx = (frame / 8) as usize;
        let bit = frame % 8;
        self.bitmap[idx] & (1 << bit) != 0
    }
}

/// Allocate one physical frame, returning its physical address.
pub fn alloc_frame() -> Option<u64> {
    let f = frames().as_mut().expect("frames: not initialized");
    let start = NEXT_HINT.load(Ordering::Relaxed).min(f.total_frames);
    for i in 0..f.total_frames {
        let frame = (start + i) % f.total_frames;
        if !f.get(frame) {
            f.set(frame, true);
            NEXT_HINT.store(frame + 1, Ordering::Relaxed);
            return Some(frame * PAGE_SIZE);
        }
    }
    None
}

/// Return a frame to the free pool, unconditionally. Only for frames that are
/// not shared: use `release` for anything that can be a user data leaf.
pub fn free_frame(phys: u64) {
    let f = frames().as_mut().expect("frames: not initialized");
    let frame = phys / PAGE_SIZE;
    f.set(frame, false);
}

/// Add an owner to a user data frame (fork). False when the counter is
/// saturated (nothing changed); callers treat that as out of resources.
pub fn share(phys: u64) -> bool {
    let f = frames().as_mut().expect("frames: not initialized");
    let r = &mut f.refs[(phys / PAGE_SIZE) as usize];
    if *r == u8::MAX {
        return false;
    }
    *r += 1;
    true
}

/// Drop one owner of a user data frame; the last owner frees it.
pub fn release(phys: u64) {
    let f = frames().as_mut().expect("frames: not initialized");
    let frame = phys / PAGE_SIZE;
    let r = &mut f.refs[frame as usize];
    if *r == 0 {
        f.set(frame, false);
    } else {
        *r -= 1;
    }
}

/// True when more than one owner holds the frame (a write needs a private copy).
pub fn is_shared(phys: u64) -> bool {
    let f = frames().as_ref().expect("frames: not initialized");
    f.refs[(phys / PAGE_SIZE) as usize] != 0
}

/// (free, used, total frames) for `meminfo`.
pub fn stats() -> (u64, u64, u64) {
    let f = frames().as_ref().expect("frames: not initialized");
    let mut free = 0u64;
    for frame in 0..f.total_frames {
        if !f.get(frame) {
            free += 1;
        }
    }
    (free, f.total_frames - free, f.total_frames)
}
