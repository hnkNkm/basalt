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

// Syscall ABI v2 (`int 0x80`): rax = number, rdi/rsi/rdx = args 1/2/3,
// return value in rax. Errors are `u64::MAX` (-1); `SYS_READ` returns 0 at
// EOF. Kernel and user programs share these values so the ABI cannot drift.

/// Terminate the process; `rdi` = exit code.
pub const SYS_EXIT: u64 = 0;
/// `write(fd, buf, len)`; `rdi` = fd, `rsi` = user buffer, `rdx` = length.
pub const SYS_WRITE: u64 = 1;
/// `read(fd, buf, len)`; `rdi` = fd, `rsi` = user buffer, `rdx` = length.
pub const SYS_READ: u64 = 2;
/// `open(path, flags)`; `rdi` = NUL-terminated user string, `rsi` = flags.
pub const SYS_OPEN: u64 = 3;
/// `close(fd)`; `rdi` = fd.
pub const SYS_CLOSE: u64 = 4;
/// `lseek(fd, offset, whence)`; `rdi` = fd, `rsi` = offset, `rdx` = whence.
pub const SYS_LSEEK: u64 = 5;
/// `brk(addr)`; `rdi` = requested address (0 queries). Returns the new
/// page-aligned break, or `u64::MAX` when the address is out of range.
pub const SYS_BRK: u64 = 6;

/// Standard descriptors installed by `process::run`.
pub const STDIN_FILENO: u64 = 0;
pub const STDOUT_FILENO: u64 = 1;
pub const STDERR_FILENO: u64 = 2;

/// `open` flag: read-only (the only mode the FAT fd layer supports).
pub const O_RDONLY: u64 = 1;

/// `lseek` origins.
pub const SEEK_SET: u64 = 0;
pub const SEEK_CUR: u64 = 1;
pub const SEEK_END: u64 = 2;

/// UEFI memory-map type value for free, usable RAM (EfiConventionalMemory).
pub const MEMTYPE_CONVENTIONAL: u32 = 7;
/// UEFI memory-map types for boot-services code/data. They become ordinary
/// free RAM once `ExitBootServices` has returned.
pub const MEMTYPE_BOOT_SERVICES_CODE: u32 = 3;
pub const MEMTYPE_BOOT_SERVICES_DATA: u32 = 4;

/// Physical memory below this address is never handed to the frame
/// allocator: frame 0 must stay unusable (`0` means "none" in several
/// places, e.g. `Process::pml4`), and the legacy first MiB holds firmware
/// structures (real-mode IVT/BDA, EBDA, VGA/option ROMs, SMM-adjacent areas)
/// that firmware may type as boot-services data or conventional memory.
pub const FREE_RAM_FLOOR: u64 = 0x10_0000;

/// True for memory-map types the kernel frame allocator may own: conventional
/// RAM plus reclaimed boot-services code/data. Boot (bitmap + physmap sizing)
/// and kernel (`frames::init`) must agree on this set.
pub const fn memtype_is_free_ram(ty: u32) -> bool {
    ty == MEMTYPE_CONVENTIONAL
        || ty == MEMTYPE_BOOT_SERVICES_CODE
        || ty == MEMTYPE_BOOT_SERVICES_DATA
}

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
