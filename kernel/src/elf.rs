//! Minimal ELF64 loader: header + program headers, PT_LOAD segments only.
//! Reports errors instead of panicking (unlike the boot loader's copy).
//!
//! `parse` is the trust boundary for user images. It never sees the whole
//! file: it reads the 64-byte header and each 56-byte program header through
//! a `read(offset, buf)` callback and knows the file length, so segment file
//! ranges are checked against the real size. Addresses, W^X, overlap, entry
//! point and total size are validated here so `process::build_user_as` can
//! assume a well-formed image and stream each segment's bytes straight into
//! its frames.

extern crate alloc;

use alloc::vec::Vec;
use common::{MMAP_BASE, MMAP_END, PAGE_SIZE, USER_TOP};

pub const PT_LOAD: u32 = 1;
pub const ET_EXEC: u16 = 2;
pub const EM_X86_64: u16 = 62;

/// Upper bound on the total mapped image size: 64 MiB (16384 pages). Far
/// beyond the demos, yet small enough that a hostile image cannot exhaust the
/// frame bitmap before the loader notices.
pub const MAX_IMAGE_PAGES: u64 = 16_384;

#[repr(C)]
pub struct Elf64Ehdr {
    pub ident: [u8; 16],
    pub etype: u16,
    pub machine: u16,
    pub version: u32,
    pub entry: u64,
    pub phoff: u64,
    pub shoff: u64,
    pub flags: u32,
    pub ehsize: u16,
    pub phentsize: u16,
    pub phnum: u16,
    pub shentsize: u16,
    pub shnum: u16,
    pub shstrndx: u16,
}

#[repr(C)]
pub struct Elf64Phdr {
    pub ptype: u32,
    pub flags: u32,
    pub offset: u64,
    pub vaddr: u64,
    pub paddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}

pub struct Segment {
    pub file_offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    /// Raw p_flags (PF_X=1, PF_W=2, PF_R=4).
    pub flags: u32,
    /// First page of the segment (inclusive), for the overlap check.
    page_start: u64,
    /// One past the last page of the segment, for the overlap check.
    page_end: u64,
}

pub struct Image {
    pub entry: u64,
    pub segments: Vec<Segment>,
}

/// Most program headers `parse` looks at (a hostile header could claim
/// 65535 of them; every one costs a disk read).
pub const MAX_PHNUM: u16 = 64;

/// Validate the ELF image of `file_len` bytes that `read(offset, buf)` fills
/// (true when all of `buf` was read).
pub fn parse(
    file_len: u64,
    read: &mut dyn FnMut(u64, &mut [u8]) -> bool,
) -> Result<Image, &'static str> {
    let ehdr_size = core::mem::size_of::<Elf64Ehdr>();
    if file_len < ehdr_size as u64 {
        return Err("too small");
    }
    let mut hdr = [0u8; core::mem::size_of::<Elf64Ehdr>()];
    if !read(0, &mut hdr) {
        return Err("read error");
    }
    let ehdr: Elf64Ehdr = unsafe { core::ptr::read_unaligned(hdr.as_ptr() as *const Elf64Ehdr) };
    if &ehdr.ident[0..4] != b"\x7fELF" || ehdr.ident[4] != 2 {
        return Err("not a 64-bit ELF");
    }
    if ehdr.etype != ET_EXEC || ehdr.machine != EM_X86_64 {
        return Err("not an x86_64 executable");
    }
    let phdr_size = core::mem::size_of::<Elf64Phdr>();
    if (ehdr.phentsize as usize) < phdr_size {
        return Err("program header entry too small");
    }
    if ehdr.phnum > MAX_PHNUM {
        return Err("too many program headers");
    }

    let mut segments: Vec<Segment> = Vec::new();
    let mut total_pages: u64 = 0;
    for i in 0..ehdr.phnum as u64 {
        let off = ehdr
            .phoff
            .checked_add(i.checked_mul(ehdr.phentsize as u64).ok_or("program header offset overflow")?)
            .ok_or("program header offset overflow")?;
        let off_end = off.checked_add(phdr_size as u64).ok_or("program header out of range")?;
        if off_end > file_len {
            return Err("program header out of range");
        }
        let mut raw = [0u8; core::mem::size_of::<Elf64Phdr>()];
        if !read(off, &mut raw) {
            return Err("read error");
        }
        let ph: Elf64Phdr = unsafe { core::ptr::read_unaligned(raw.as_ptr() as *const Elf64Phdr) };
        if ph.ptype != PT_LOAD {
            continue;
        }

        // W^X: a segment is never both writable and executable.
        if ph.flags & 3 == 3 {
            return Err("writable and executable segment");
        }
        if ph.filesz > ph.memsz {
            return Err("segment filesz > memsz");
        }
        if ph.memsz == 0 {
            return Err("empty PT_LOAD segment");
        }
        // build_user_as maps segment pages as seg.vaddr + i * PAGE_SIZE and
        // cannot express a segment whose first page is partially mapped.
        if ph.vaddr & (PAGE_SIZE - 1) != 0 {
            return Err("segment not page aligned");
        }
        let file_end = ph
            .offset
            .checked_add(ph.filesz)
            .ok_or("segment file range overflow")?;
        if file_end > file_len {
            return Err("PT_LOAD segment out of file bounds");
        }
        // Strictly below the lower canonical half: never kernel space.
        if ph.vaddr >= USER_TOP {
            return Err("segment above user space");
        }
        let vaddr_end = ph
            .vaddr
            .checked_add(ph.memsz)
            .ok_or("segment address overflow")?;
        if vaddr_end > USER_TOP {
            return Err("segment exceeds user space");
        }

        // The mmap window belongs to `mmap`: an image page there would be
        // handed out (and could be re-protected or unmapped) as anonymous memory.
        if ph.vaddr < MMAP_END && vaddr_end > MMAP_BASE {
            return Err("segment overlaps the mmap window");
        }

        let pages = (ph.memsz + PAGE_SIZE - 1) / PAGE_SIZE;
        total_pages = total_pages.checked_add(pages).ok_or("image too large")?;
        if total_pages > MAX_IMAGE_PAGES {
            return Err("image too large");
        }

        // Page-granular overlap: two segments must never map the same PTE.
        let page_start = ph.vaddr & !(PAGE_SIZE - 1);
        let page_end = (vaddr_end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        for prev in &segments {
            if page_start < prev.page_end && prev.page_start < page_end {
                return Err("overlapping PT_LOAD segments");
            }
        }

        segments.push(Segment {
            file_offset: ph.offset,
            vaddr: ph.vaddr,
            filesz: ph.filesz,
            memsz: ph.memsz,
            flags: ph.flags,
            page_start,
            page_end,
        });
    }
    if segments.is_empty() {
        return Err("no PT_LOAD segments");
    }
    if ehdr.entry >= USER_TOP {
        return Err("entry point above user space");
    }
    let entry_ok = segments.iter().any(|s| {
        s.flags & 1 != 0 && ehdr.entry >= s.vaddr && ehdr.entry < s.vaddr + s.memsz
    });
    if !entry_ok {
        return Err("entry point not in an executable segment");
    }
    Ok(Image {
        entry: ehdr.entry,
        segments,
    })
}
