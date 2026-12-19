//! UEFI boot loader: loads `\kernel.elf` from the ESP, builds the final
//! address space (higher-half kernel, physmap, framebuffer, boot stack,
//! boot info) and jumps into the kernel after `ExitBootServices`.

#![no_std]
#![no_main]

mod elf;
mod page;
mod serial;

use core::arch::asm;
use core::mem::size_of;
use uefi::boot::{self, open_protocol_exclusive, AllocateType, MemoryType};
use uefi::mem::memory_map::MemoryMap;
use uefi::prelude::*;
use uefi::proto::console::gop::{GraphicsOutput, PixelFormat};
use uefi::proto::loaded_image::LoadedImage;
use uefi::proto::media::file::{File, FileAttribute, FileInfo, FileMode, FileType};

use common::{
    memtype_is_free_ram, BootInfo, MemEntry, BOOTINFO_VIRT, BOOT_STACK_SIZE, BOOT_STACK_TOP,
    MEMTYPE_BOOT_SERVICES_CODE, MEMTYPE_BOOT_SERVICES_DATA, MEMTYPE_CONVENTIONAL, PAGE_SIZE,
    PHYSMAP_BASE,
};

const BOOT_STACK_PAGES: u64 = BOOT_STACK_SIZE / PAGE_SIZE; // 64 KiB
const BOOTINFO_PAGES: u64 = 4; // 16 KiB (struct + compacted memory map)

/// MSR + control-register bits needed before the final page tables are used.
const IA32_EFER: u32 = 0xc000_0080;
const EFER_NXE: u64 = 1 << 11;
const CR0_WP: u64 = 1 << 16;

/// Enable IA32_EFER.NXE. The kernel tables below set NX on the physmap,
/// framebuffer, boot stack and read-only data; do not rely on OVMF having
/// left the bit enabled.
unsafe fn enable_nxe() {
    let lo: u32;
    let hi: u32;
    asm!(
        "rdmsr",
        in("ecx") IA32_EFER,
        out("eax") lo,
        out("edx") hi,
        options(nomem, nostack, preserves_flags)
    );
    let efer = (((hi as u64) << 32) | lo as u64) | EFER_NXE;
    asm!(
        "wrmsr",
        in("ecx") IA32_EFER,
        in("eax") efer as u32,
        in("edx") (efer >> 32) as u32,
        options(nomem, nostack, preserves_flags)
    );
}

/// Enable CR0.WP so supervisor writes honour read-only PTEs. Once the
/// kernel's CR3 is active this makes kernel `.text`/`.rodata` genuinely
/// read-only (see the W^X contract at the kernel mapping below).
unsafe fn enable_write_protect() {
    let cr0: u64;
    asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
    asm!("mov cr0, {}", in(reg) cr0 | CR0_WP, options(nomem, nostack, preserves_flags));
}

#[entry]
fn efi_main() -> Status {
    // Disable the 5-minute UEFI watchdog.
    boot::set_watchdog_timer(0, 0, None).expect("boot: watchdog");

    serial::init();
    serial::write_str("boot: os loader starting\n");
    // The kernel tables set NX bits; make sure the CPU honours them before
    // the final CR3 (and every NX PTE) is used.
    unsafe { enable_nxe() };

    // ---------------------------------------------------------------- GOP
    let gop_handle = boot::get_handle_for_protocol::<GraphicsOutput>()
        .expect("boot: no GOP (no framebuffer available)");
    let mut gop =
        open_protocol_exclusive::<GraphicsOutput>(gop_handle).expect("boot: cannot open GOP");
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
            (
                m.red.trailing_zeros(),
                m.green.trailing_zeros(),
                m.blue.trailing_zeros(),
            )
        }
        PixelFormat::BltOnly => panic!("boot: unreachable"),
    };
    boot_print!(
        "boot: GOP {}x{} fmt shifts r{}g{}b{} fb={:#x} size={:#x}\n",
        fb_width,
        fb_height,
        rs,
        gs,
        bs,
        fb_addr,
        fb_size
    );

    // --------------------------------------------------------- kernel ELF
    let mut sfs = boot::get_image_file_system(boot::image_handle())
        .expect("boot: no filesystem on the boot device");
    let mut volume = sfs.open_volume().expect("boot: cannot open ESP volume");
    let handle = volume
        .open(
            cstr16!("\\kernel.elf"),
            FileMode::Read,
            FileAttribute::READ_ONLY,
        )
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

    // Parse the ELF header/phdrs directly from the file; segment payloads are
    // streamed below so the whole kernel.elf never lives in a loader buffer.
    let image = elf::parse(&mut kernel_file, file_size);
    boot_print!("boot: kernel.elf {} bytes\n", file_size);
    let min_v = image.min_vaddr();
    let max_v = image.max_vaddr();
    let span_pages = (max_v - min_v) / PAGE_SIZE;
    let kernel_phys = boot::allocate_pages(
        AllocateType::AnyPages,
        MemoryType::LOADER_DATA,
        span_pages as usize,
    )
    .expect("boot: cannot allocate kernel image")
    .as_ptr() as u64;
    boot_print!(
        "boot: kernel vbase {:#x} phys {:#x} pages {}\n",
        min_v,
        kernel_phys,
        span_pages
    );

    // Stream segment payloads from the UEFI file through the firmware's
    // identity map into the kernel frames. Explicitly zero the BSS
    // (memsz > filesz) tail even though UEFI allocations are zeroed.
    {
        let mut chunk = [0u8; 16384];
        for seg in image.segments() {
            let dst = (kernel_phys + (seg.vaddr - min_v)) as *mut u8;
            let mut done = 0u64;
            if seg.filesz > 0 {
                kernel_file
                    .set_position(seg.file_offset)
                    .expect("boot: cannot seek kernel segment");
                while done < seg.filesz {
                    let want = core::cmp::min((seg.filesz - done) as usize, chunk.len());
                    let n = match kernel_file.read(&mut chunk[..want]) {
                        Ok(0) => panic!("boot: kernel.elf truncated"),
                        Ok(n) => n,
                        Err(e) => panic!("boot: read error: {}", e.status()),
                    };
                    unsafe {
                        core::ptr::copy_nonoverlapping(chunk.as_ptr(), dst.add(done as usize), n);
                    }
                    done += n as u64;
                }
            }
            unsafe {
                core::ptr::write_bytes(
                    dst.add(seg.filesz as usize),
                    0,
                    (seg.memsz - seg.filesz) as usize,
                );
            }
        }
    }

    // -------------------------------------------------------- memory plan
    let pre_map = boot::memory_map(MemoryType::LOADER_DATA).expect("boot: memory map");
    // The bitmap and physmap must cover every region the kernel will free:
    // conventional RAM plus boot-services code/data (reclaimed after
    // ExitBootServices), which can sit above the last conventional region.
    let mut max_ram: u64 = 0;
    let mut ram_pages: u64 = 0;
    let mut bs_pages: u64 = 0;
    let mut map_entries = 0usize;
    for d in pre_map.entries() {
        map_entries += 1;
        if memtype_is_free_ram(d.ty.0) {
            let end = d.phys_start + d.page_count * PAGE_SIZE;
            max_ram = max_ram.max(end);
            match d.ty.0 {
                MEMTYPE_CONVENTIONAL => ram_pages += d.page_count,
                MEMTYPE_BOOT_SERVICES_CODE | MEMTYPE_BOOT_SERVICES_DATA => bs_pages += d.page_count,
                _ => {}
            }
        }
    }
    boot_print!(
        "boot: max ram {:#x}, conventional {} pages, boot-services {} pages, {} regions\n",
        max_ram,
        ram_pages,
        bs_pages,
        map_entries
    );

    // Frame bitmap: one bit per 4 KiB frame below max_ram.
    let total_frames = max_ram / PAGE_SIZE;
    let bitmap_bytes = total_frames.div_ceil(8);
    let bitmap_pages = bitmap_bytes.div_ceil(PAGE_SIZE);
    let bitmap_addr = boot::allocate_pages(
        AllocateType::AnyPages,
        MemoryType::LOADER_DATA,
        bitmap_pages as usize,
    )
    .expect("boot: cannot allocate frame bitmap")
    .as_ptr() as u64;
    unsafe {
        core::ptr::write_bytes(bitmap_addr as *mut u8, 0xff, bitmap_bytes as usize);
    }

    // Boot info + memory map staging area.
    let bi_pages = BOOTINFO_PAGES;
    if align_up(size_of::<BootInfo>() as u64, 8) > bi_pages * PAGE_SIZE {
        panic!("boot: BootInfo does not fit in BOOTINFO_PAGES");
    }
    let bi_phys = boot::allocate_pages(
        AllocateType::AnyPages,
        MemoryType::LOADER_DATA,
        bi_pages as usize,
    )
    .expect("boot: cannot allocate boot info")
    .as_ptr() as u64;
    unsafe { core::ptr::write_bytes(bi_phys as *mut u8, 0, (bi_pages * PAGE_SIZE) as usize) };

    // Boot stack (with a one-page guard hole below it, left unmapped).
    let stack_phys = boot::allocate_pages(
        AllocateType::AnyPages,
        MemoryType::LOADER_DATA,
        BOOT_STACK_PAGES as usize,
    )
    .expect("boot: cannot allocate boot stack")
    .as_ptr() as u64;

    // ------------------------------------------------------------ tables
    let tables = page::new_tables();

    // Physical-memory window over all RAM.
    page::map_physmap(&tables, max_ram);

    // Kernel image: one mapping per PT_LOAD, with permissions taken from the
    // segment flags rust-lld derives from kernel/linker.ld. W^X contract:
    //   .text            PF_R|PF_X -> PRESENT            (RX, no NX)
    //   .rodata          PF_R      -> PRESENT|NX         (read-only)
    //   .data/.bss/.got  PF_R|PF_W -> PRESENT|WRITABLE|NX
    // Padding inside a section's last page inherits that section's
    // permissions; no page is ever both writable and executable.
    for seg in image.segments() {
        let mut flags = page::PRESENT;
        if seg.flags & 2 != 0 {
            flags |= page::WRITABLE;
        }
        if seg.flags & 1 == 0 {
            flags |= page::NX;
        }
        let pages = seg.memsz.div_ceil(PAGE_SIZE);
        for i in 0..pages {
            let virt = seg.vaddr + i * PAGE_SIZE;
            page::map_4k(&tables, virt, kernel_phys + (virt - min_v), flags);
        }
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
    boot_print!(
        "boot: loader image mapped {:#x}..{:#x}\n",
        img_base,
        img_end
    );

    // --------------------------------------------------------- boot info
    // RSDP from the EFI configuration table.
    let mut rsdp: u64 = 0;
    system::with_config_table(|entries| {
        for e in entries {
            if e.guid == uefi::table::cfg::ConfigTableEntry::ACPI2_GUID
                || (e.guid == uefi::table::cfg::ConfigTableEntry::ACPI_GUID && rsdp == 0)
            {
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
    let bi_used = align_up(size_of::<BootInfo>() as u64, 8);
    let memmap_cap = (bi_pages * PAGE_SIZE - bi_used) / size_of::<MemEntry>() as u64;
    for d in final_map.entries() {
        if n >= memmap_cap {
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
    // From here on supervisor writes to read-only pages fault. All image and
    // page-table writes are done, so this is the last possible moment.
    unsafe { enable_write_protect() };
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
