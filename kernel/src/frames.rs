//! Physical frame allocator: bitmap over the UEFI memory map, accessed
//! through the physmap window. Bit set = frame in use.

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
}

struct FramesCell(UnsafeCell<Option<Frames>>);
// SAFETY: single-core kernel. The bitmap is touched from normal kernel code
// and from the ring-3 page-fault demand-paging path, both with IF=0, so no
// other context can allocate concurrently. Every access goes through this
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
    let mut f = Frames {
        bitmap,
        total_frames: bi.bitmap_bytes * 8,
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

/// Return a frame to the free pool.
pub fn free_frame(phys: u64) {
    let f = frames().as_mut().expect("frames: not initialized");
    let frame = phys / PAGE_SIZE;
    f.set(frame, false);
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
