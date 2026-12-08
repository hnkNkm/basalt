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
            .checked_add(
                i.checked_mul(ehdr.phentsize as u64)
                    .ok_or("program header offset overflow")?,
            )
            .ok_or("program header offset overflow")?;
        let off_end = off
            .checked_add(phdr_size as u64)
            .ok_or("program header out of range")?;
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
    let entry_ok = segments
        .iter()
        .any(|s| s.flags & 1 != 0 && ehdr.entry >= s.vaddr && ehdr.entry < s.vaddr + s.memsz);
    if !entry_ok {
        return Err("entry point not in an executable segment");
    }
    Ok(Image {
        entry: ehdr.entry,
        segments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p16(b: &mut [u8], o: usize, v: u16) {
        b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn p32(b: &mut [u8], o: usize, v: u32) {
        b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn p64(b: &mut [u8], o: usize, v: u64) {
        b[o..o + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn image() -> Vec<u8> {
        let mut f = vec![0u8; 0x101];
        f[0..4].copy_from_slice(b"\x7fELF");
        f[4] = 2; // 64-bit
        f[5] = 1; // little endian
        f[6] = 1;
        p16(&mut f, 16, ET_EXEC);
        p16(&mut f, 18, EM_X86_64);
        p32(&mut f, 20, 1);
        p64(&mut f, 24, 0x400100);
        p64(&mut f, 32, 64); // phoff
        p16(&mut f, 52, 64); // ehsize
        p16(&mut f, 54, 56); // phentsize
        p16(&mut f, 56, 1); // phnum
                            // phdr at 64
        p32(&mut f, 64, PT_LOAD);
        p32(&mut f, 68, 5); // R|X
        p64(&mut f, 72, 0x100); // offset
        p64(&mut f, 80, 0x400000); // vaddr
        p64(&mut f, 88, 0x400000); // paddr
        p64(&mut f, 96, 1); // filesz
        p64(&mut f, 104, 0x1000); // memsz
        p64(&mut f, 112, 0x1000);
        f[0x100] = 0xc3;
        f
    }

    fn parse_bytes(f: &[u8]) -> Result<Image, &'static str> {
        parse(f.len() as u64, &mut |off, buf| {
            let o = off as usize;
            if o + buf.len() > f.len() {
                return false;
            }
            buf.copy_from_slice(&f[o..o + buf.len()]);
            true
        })
    }

    #[test]
    fn accepts_a_minimal_executable() {
        let f = image();
        let img = parse_bytes(&f).unwrap();
        assert_eq!(img.entry, 0x400100);
        assert_eq!(img.segments.len(), 1);
        let s = &img.segments[0];
        assert_eq!(
            (s.file_offset, s.vaddr, s.filesz, s.memsz, s.flags),
            (0x100, 0x400000, 1, 0x1000, 5)
        );
    }

    #[test]
    fn rejects_wx() {
        let mut f = image();
        p32(&mut f, 68, 3);
        assert_eq!(
            parse_bytes(&f).err(),
            Some("writable and executable segment")
        );
    }

    #[test]
    fn rejects_misaligned_vaddr() {
        let mut f = image();
        p64(&mut f, 80, 0x400001);
        assert_eq!(parse_bytes(&f).err(), Some("segment not page aligned"));
    }

    #[test]
    fn rejects_overlapping_segments() {
        let mut f = image();
        f.resize(0x300, 0);
        p16(&mut f, 56, 2);
        let ph = f[64..64 + 56].to_vec();
        f[120..120 + 56].copy_from_slice(&ph);
        assert_eq!(parse_bytes(&f).err(), Some("overlapping PT_LOAD segments"));
    }

    #[test]
    fn rejects_entry_outside_exec_segment() {
        let mut f = image();
        p64(&mut f, 24, 0x500000);
        assert_eq!(
            parse_bytes(&f).err(),
            Some("entry point not in an executable segment")
        );
    }

    #[test]
    fn rejects_too_many_program_headers() {
        let mut f = image();
        p16(&mut f, 56, MAX_PHNUM + 1);
        assert_eq!(parse_bytes(&f).err(), Some("too many program headers"));
    }

    #[test]
    fn rejects_file_range_overflow_and_short_file() {
        let mut f = image();
        p64(&mut f, 72, u64::MAX);
        p64(&mut f, 96, 1);
        assert_eq!(parse_bytes(&f).err(), Some("segment file range overflow"));

        let mut f = image();
        p64(&mut f, 96, 2);
        assert_eq!(
            parse_bytes(&f).err(),
            Some("PT_LOAD segment out of file bounds")
        );
    }

    #[test]
    fn rejects_user_top_and_mmap_window() {
        let mut f = image();
        p64(&mut f, 80, USER_TOP - 0x1000);
        p64(&mut f, 104, 0x2000);
        assert_eq!(parse_bytes(&f).err(), Some("segment exceeds user space"));

        let mut f = image();
        p64(&mut f, 80, MMAP_BASE);
        assert_eq!(
            parse_bytes(&f).err(),
            Some("segment overlaps the mmap window")
        );
    }

    #[test]
    fn rejects_too_many_pages() {
        let mut f = image();
        p64(&mut f, 104, (MAX_IMAGE_PAGES + 1) * PAGE_SIZE);
        assert_eq!(parse_bytes(&f).err(), Some("image too large"));
    }

    #[test]
    fn rejects_missing_load_and_bad_header() {
        let mut f = image();
        p32(&mut f, 64, 2);
        assert_eq!(parse_bytes(&f).err(), Some("no PT_LOAD segments"));

        let mut f = image();
        f[0] = 0;
        assert_eq!(parse_bytes(&f).err(), Some("not a 64-bit ELF"));

        let mut f = image();
        f.truncate(32);
        assert_eq!(parse_bytes(&f).err(), Some("too small"));
    }
}
