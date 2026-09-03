//! UEFI boot loader: loads `\kernel.elf` from the ESP, builds the final
//! address space (higher-half kernel, physmap, framebuffer, boot stack,
//! boot info) and jumps into the kernel after `ExitBootServices`.

#![no_std]
#![no_main]

extern crate alloc;

mod elf;
mod page;
mod serial;

use core::arch::asm;
use core::mem::size_of;
use uefi::boot::{
    self, open_protocol_exclusive, AllocateType, MemoryType,
};
use uefi::prelude::*;
use uefi::proto::console::gop::{GraphicsOutput, PixelFormat};
use uefi::proto::loaded_image::LoadedImage;
use uefi::proto::media::file::{
    File, FileAttribute, FileMode, FileInfo, FileType,
};
use uefi::mem::memory_map::MemoryMap;

use common::{
    BootInfo, MemEntry, BOOTINFO_VIRT, BOOT_STACK_TOP, MEMTYPE_CONVENTIONAL, PAGE_SIZE,
    PHYSMAP_BASE,
};

const BOOT_STACK_PAGES: u64 = 64; // 256 KiB
const BOOTINFO_PAGES: u64 = 16; // 64 KiB (struct + compacted memory map)

#[entry]
fn efi_main() -> Status {
    // Disable the 5-minute UEFI watchdog.
    boot::set_watchdog_timer(0, 0, None).expect("boot: watchdog");

    serial::init();
    serial::write_str("boot: os loader starting\n");

    // ---------------------------------------------------------------- GOP
    let gop_handle = boot::get_handle_for_protocol::<GraphicsOutput>()
        .expect("boot: no GOP (no framebuffer available)");
    let mut gop = open_protocol_exclusive::<GraphicsOutput>(gop_handle)
        .expect("boot: cannot open GOP");
    let mut info = gop.current_mode_info();
    if info.pixel_format() == PixelFormat::BltOnly {
        // Pick the first mode that allows direct framebuffer access.
        let mut switched = false;
        for m in gop.modes() {
            if m.info().pixel_format() != PixelFormat::BltOnly {
                gop.set_mode(&m).expect("boot: cannot switch GOP mode");
                info = gop.current_mode_info();
                switched = true;
                break;
            }
        }
        if !switched {
            panic!("boot: GOP offers no linear framebuffer mode");
        }
    }
    let (fb_width, fb_height) = info.resolution();
    let fb_stride_px = info.stride();
    let mut fb = gop.frame_buffer();
    let fb_addr = fb.as_mut_ptr() as u64;
    let fb_size = fb.size() as u64;
    let (rs, gs, bs) = match info.pixel_format() {
        PixelFormat::Rgb => (0u32, 8, 16),
        PixelFormat::Bgr => (16, 8, 0),
        PixelFormat::Bitmask => {
            let m = info.pixel_bitmask().expect("boot: Bitmask without masks");
            (m.red.trailing_zeros(), m.green.trailing_zeros(), m.blue.trailing_zeros())
        }
        PixelFormat::BltOnly => panic!("boot: unreachable"),
    };
    boot_print!("boot: GOP {}x{} fmt shifts r{}g{}b{} fb={:#x} size={:#x}\n",
        fb_width, fb_height, rs, gs, bs, fb_addr, fb_size);

    // --------------------------------------------------------- kernel ELF
    let mut sfs = boot::get_image_file_system(boot::image_handle())
        .expect("boot: no filesystem on the boot device");
    let mut volume = sfs.open_volume().expect("boot: cannot open ESP volume");
    let handle = volume
        .open(cstr16!("\\kernel.elf"), FileMode::Read, FileAttribute::READ_ONLY)
        .expect("boot: \\kernel.elf not found on ESP");
    let mut kernel_file = match handle.into_type().expect("boot: file type") {
        FileType::Regular(r) => r,
        FileType::Dir(_) => panic!("boot: \\kernel.elf is a directory"),
    };
    let file_size = kernel_file
        .get_boxed_info::<FileInfo>()
        .expect("boot: cannot stat kernel.elf")
        .file_size();
    kernel_file.set_position(0).expect("boot: rewind");

    // Read the whole kernel image into a pool allocation.
    let img = alloc_vec_read(&mut kernel_file, file_size as usize);
    boot_print!("boot: kernel.elf {} bytes\n", img.len());

    let image = elf::parse(&img);
    let min_v = image.min_vaddr();
    let max_v = image.max_vaddr();
    let span_pages = (max_v - min_v) / PAGE_SIZE;
    let kernel_phys = boot::allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, span_pages as usize)
        .expect("boot: cannot allocate kernel image")
        .as_ptr() as u64;
    boot_print!("boot: kernel vbase {:#x} phys {:#x} pages {}\n", min_v, kernel_phys, span_pages);

    // Copy segments through the firmware's identity map. Explicitly zero the
    // BSS (memsz > filesz) tail even though UEFI allocations are zeroed.
    unsafe {
        for seg in &image.segments {
            let dst = (kernel_phys + (seg.vaddr - min_v)) as *mut u8;
            let src = img.as_ptr().add(seg.file_offset as usize);
            core::ptr::copy_nonoverlapping(src, dst, seg.filesz as usize);
            core::ptr::write_bytes(
                dst.add(seg.filesz as usize),
                0,
                (seg.memsz - seg.filesz) as usize,
            );
        }
    }

    // -------------------------------------------------------- memory plan
    let pre_map = boot::memory_map(MemoryType::LOADER_DATA).expect("boot: memory map");
    let mut max_ram: u64 = 0;
    let mut ram_pages: u64 = 0;
    let mut map_entries = 0usize;
    for d in pre_map.entries() {
        map_entries += 1;
        if d.ty.0 == MEMTYPE_CONVENTIONAL {
            let end = d.phys_start + d.page_count * PAGE_SIZE;
            max_ram = max_ram.max(end);
            ram_pages += d.page_count;
        }
    }
    boot_print!("boot: max ram {:#x}, conventional {} pages, {} regions\n",
        max_ram, ram_pages, map_entries);

    // Frame bitmap: one bit per 4 KiB frame below max_ram.
    let total_frames = max_ram / PAGE_SIZE;
    let bitmap_bytes = (total_frames + 7) / 8;
    let bitmap_pages = (bitmap_bytes + PAGE_SIZE - 1) / PAGE_SIZE;
    let bitmap_addr = boot::allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, bitmap_pages as usize)
        .expect("boot: cannot allocate frame bitmap")
        .as_ptr() as u64;
    unsafe {
        core::ptr::write_bytes(bitmap_addr as *mut u8, 0xff, bitmap_bytes as usize);
    }

    // Boot info + memory map staging area.
    let bi_pages = BOOTINFO_PAGES;
    let bi_phys = boot::allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, bi_pages as usize)
        .expect("boot: cannot allocate boot info")
        .as_ptr() as u64;
    unsafe { core::ptr::write_bytes(bi_phys as *mut u8, 0, (bi_pages * PAGE_SIZE) as usize) };

    // Boot stack (with a one-page guard hole below it, left unmapped).
    let stack_phys = boot::allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, BOOT_STACK_PAGES as usize)
        .expect("boot: cannot allocate boot stack")
        .as_ptr() as u64;

    // ------------------------------------------------------------ tables
    let tables = page::new_tables();

    // Physical-memory window over all RAM.
    page::map_physmap(&tables, max_ram);

    // Kernel image at the higher half (RW; the whole image is executable —
    // a per-segment NX split isn't worth the extra table pressure here).
    for i in 0..span_pages {
        page::map_4k(
            &tables,
            min_v + i * PAGE_SIZE,
            kernel_phys + i * PAGE_SIZE,
            page::PRESENT | page::WRITABLE,
        );
    }
    for i in 0..bi_pages {
        page::map_4k(
            &tables,
            BOOTINFO_VIRT + i * PAGE_SIZE,
            bi_phys + i * PAGE_SIZE,
            page::PRESENT | page::WRITABLE | page::NX,
        );
    }

    // Boot stack (guard page below remains unmapped).
    for i in 0..BOOT_STACK_PAGES {
        page::map_4k(
            &tables,
            BOOT_STACK_TOP - (i + 1) * PAGE_SIZE,
            stack_phys + i * PAGE_SIZE,
            page::PRESENT | page::WRITABLE | page::NX,
        );
    }

    // Framebuffer, cache-disabled.
    let fb_end = fb_addr + fb_size;
    if fb_addr & 0x1f_ffff == 0 && fb_end & 0x1f_ffff == 0 && fb_end - fb_addr >= 0x20_0000 {
        let mut off = fb_addr;
        while off < fb_end {
            page::map_2m(
                &tables,
                off,
                off,
                page::PRESENT | page::WRITABLE | page::PCD | page::NX,
            );
            off += 0x20_0000;
        }
    } else {
        let start = fb_addr & !0xfff;
        let end = (fb_end + 0xfff) & !0xfff;
        let mut off = start;
        while off < end {
            page::map_4k(
                &tables,
                off,
                off,
                page::PRESENT | page::WRITABLE | page::PCD | page::NX,
            );
            off += PAGE_SIZE;
        }
    }

    // Keep the loader's own image mapped 1:1 so it can keep executing after
    // the CR3 switch.
    let li = open_protocol_exclusive::<LoadedImage>(boot::image_handle())
        .expect("boot: cannot open LoadedImage");
    let (li_base, li_size) = li.info();
    let img_base = (li_base as u64) & !0x1f_ffff;
    let img_end = ((li_base as u64) + li_size + 0x1f_ffff) & !0x1f_ffff;
    let mut off = img_base;
    while off < img_end {
        page::map_2m(&tables, off, off, page::PRESENT | page::WRITABLE);
        off += 0x20_0000;
    }
    boot_print!("boot: loader image mapped {:#x}..{:#x}\n", img_base, img_end);

    // --------------------------------------------------------- boot info
    // RSDP from the EFI configuration table.
    let mut rsdp: u64 = 0;
    system::with_config_table(|entries| {
        for e in entries {
            if e.guid == uefi::table::cfg::ConfigTableEntry::ACPI2_GUID {
                rsdp = e.address as u64;
            } else if e.guid == uefi::table::cfg::ConfigTableEntry::ACPI_GUID && rsdp == 0 {
                rsdp = e.address as u64;
            }
        }
    });
    let bi = bi_phys as *mut BootInfo;
    unsafe {
        (*bi).fb_addr = fb_addr;
        (*bi).fb_size = fb_size;
        (*bi).fb_stride_px = fb_stride_px as u64;
        (*bi).fb_width = fb_width as u64;
        (*bi).fb_height = fb_height as u64;
        (*bi).fb_rshift = rs;
        (*bi).fb_gshift = gs;
        (*bi).fb_bshift = bs;
        (*bi).rsdp_addr = rsdp;
        (*bi).physmap_base = PHYSMAP_BASE;
        (*bi).kernel_phys = kernel_phys;
        (*bi).bitmap_addr = bitmap_addr;
        (*bi).bitmap_bytes = bitmap_bytes;
        (*bi).memmap_count = 0;
        (*bi).memmap_phys = bi_phys + align_up(size_of::<BootInfo>() as u64, 8);
    }
    boot_print!("boot: rsdp {:#x}\n", rsdp);

    // ------------------------------------------------- exit boot services
    let final_map = unsafe { boot::exit_boot_services(None) };
    let mut n: u64 = 0;
    for d in final_map.entries() {
        if n >= bi_pages * PAGE_SIZE / size_of::<MemEntry>() as u64 - 4 {
            break;
        }
        let slot = unsafe {
            &mut *(((*bi).memmap_phys + n * size_of::<MemEntry>() as u64) as *mut MemEntry)
        };
        slot.ty = d.ty.0;
        slot._pad = 0;
        slot.phys = d.phys_start;
        slot.pages = d.page_count;
        n += 1;
    }
    unsafe {
        (*bi).memmap_count = n;
    }
    core::mem::forget(final_map);

    // --------------------------------------------------------------- jump
    let entry_virt = image.entry;
    serial::write_str("boot: jumping to kernel\n");
    unsafe {
        asm!(
            "cli",
            "mov cr3, {pml4}",
            "mov rsp, {stack}",
            "xor ebp, ebp",
            "mov rdi, {bi}",
            "mov rcx, {bi}",
            "jmp {entry}",
            pml4 = in(reg) tables.pml4_phys,
            stack = in(reg) BOOT_STACK_TOP,
            bi = in(reg) BOOTINFO_VIRT,
            entry = in(reg) entry_virt,
            options(noreturn)
        );
    }
}

fn align_up(v: u64, a: u64) -> u64 {
    (v + a - 1) & !(a - 1)
}

/// Read `size` bytes from `file` into a growable buffer.
fn alloc_vec_read(file: &mut uefi::proto::media::file::RegularFile, size: usize) -> alloc::vec::Vec<u8> {
    let mut v = alloc::vec::Vec::with_capacity(size);

    let mut chunk = [0u8; 16384];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => v.extend_from_slice(&chunk[..n]),
            Err(e) => panic!("boot: read error: {}", e.status()),
        }
    }
    v
}
