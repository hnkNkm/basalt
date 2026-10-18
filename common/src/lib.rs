//! Shared constants and boot-info ABI between the UEFI boot loader and the
//! kernel. Kept tiny and layout-stable (`#[repr(C)]`).

#![no_std]

/// 4 KiB page size.
pub const PAGE_SIZE: u64 = 0x1000;

/// Kernel is linked (and mapped) at this virtual base.
pub const KERNEL_VBASE: u64 = 0xffff_ffff_8000_0000;

/// Direct physical-memory window (2 MiB pages over all of RAM).
pub const PHYSMAP_BASE: u64 = 0xffff_8000_0000_0000;

/// Virtual address the boot loader maps the `BootInfo` structure at.
pub const BOOTINFO_VIRT: u64 = 0xffff_ffff_7ff0_0000;

/// Virtual top of the boot stack handed to the kernel (grows downward).
pub const BOOT_STACK_TOP: u64 = 0xffff_ffff_7fe0_0000;

/// Top of the lower canonical half. Every user virtual address must be
/// strictly below this; addresses at or above it belong to the kernel.
pub const USER_TOP: u64 = 0x0000_8000_0000_0000;

/// UEFI memory-map type value for free, usable RAM (EfiConventionalMemory).
pub const MEMTYPE_CONVENTIONAL: u32 = 7;

#[repr(C)]
pub struct BootInfo {
    /// Physical == virtual address of the linear framebuffer (mapped 1:1).
    pub fb_addr: u64,
    /// Framebuffer size in bytes.
    pub fb_size: u64,
    /// Pixels per scan line (stride in pixels, 32 bpp).
    pub fb_stride_px: u64,
    /// Visible resolution.
    pub fb_width: u64,
    pub fb_height: u64,
    /// Bit shifts of the red/green/blue components within a 32-bit pixel.
    pub fb_rshift: u32,
    pub fb_gshift: u32,
    pub fb_bshift: u32,
    /// Physical address of the ACPI RSDP (0 if unknown).
    pub rsdp_addr: u64,
    /// Base of the physical-memory window.
    pub physmap_base: u64,
    /// Physical base of the copied kernel image.
    pub kernel_phys: u64,
    /// Physical address of the frame-allocator bitmap.
    pub bitmap_addr: u64,
    /// Size of the frame-allocator bitmap in bytes.
    pub bitmap_bytes: u64,
    /// Number of memory-map entries (filled right before ExitBootServices).
    pub memmap_count: u64,
    /// Physical address of the first compacted memory-map entry.
    pub memmap_phys: u64,
}

/// Compacted UEFI memory-map entry.
#[repr(C)]
pub struct MemEntry {
    /// UEFI memory type (raw value).
    pub ty: u32,
    pub _pad: u32,
    /// Physical start address.
    pub phys: u64,
    /// Number of 4 KiB pages.
    pub pages: u64,
}
