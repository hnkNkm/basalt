//! Minimal ELF64 loader: header + program headers, PT_LOAD segments only.

extern crate alloc;

use alloc::vec::Vec;

pub const PT_LOAD: u32 = 1;
pub const ET_EXEC: u16 = 2;
pub const EM_X86_64: u16 = 62;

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

/// Parsed loadable segments plus the entry point.
pub struct KernelImage<'a> {
    pub entry: u64,
    pub segments: Vec<Segment>,
    _img: core::marker::PhantomData<&'a [u8]>,
}

pub struct Segment {
    pub file_offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    /// Raw p_flags (PF_X=1, PF_W=2, PF_R=4). Used to map the kernel with
    /// W^X permissions instead of one RW span.
    pub flags: u32,
}

pub fn parse(img: &[u8]) -> KernelImage<'_> {
    if img.len() < core::mem::size_of::<Elf64Ehdr>() {
        panic!("boot: kernel.elf too small");
    }
    let ehdr: &Elf64Ehdr = unsafe { &*(img.as_ptr() as *const Elf64Ehdr) };
    if &ehdr.ident[0..4] != b"\x7fELF" || ehdr.ident[4] != 2 {
        panic!("boot: kernel.elf is not a 64-bit ELF");
    }
    if ehdr.etype != ET_EXEC || ehdr.machine != EM_X86_64 {
        panic!("boot: kernel.elf is not an x86_64 executable");
    }
    let mut segments = Vec::new();
    for i in 0..ehdr.phnum as u64 {
        let off = ehdr.phoff as usize + (i * ehdr.phentsize as u64) as usize;
        if off + core::mem::size_of::<Elf64Phdr>() > img.len() {
            panic!("boot: program header out of range");
        }
        let ph: &Elf64Phdr = unsafe { &*(img.as_ptr().add(off) as *const Elf64Phdr) };
        if ph.ptype == PT_LOAD {
            if ph.offset as usize + ph.filesz as usize > img.len() {
                panic!("boot: PT_LOAD segment out of file bounds");
            }
            if ph.vaddr & 0xfff != 0 {
                // The image is mapped page by page at its link-time vaddr.
                panic!("boot: PT_LOAD segment is not page aligned");
            }
            if ph.filesz > ph.memsz {
                panic!("boot: PT_LOAD segment filesz > memsz");
            }
            segments.push(Segment {
                file_offset: ph.offset,
                vaddr: ph.vaddr,
                filesz: ph.filesz,
                memsz: ph.memsz,
                flags: ph.flags,
            });
        }
    }
    if segments.is_empty() {
        panic!("boot: kernel.elf has no PT_LOAD segments");
    }
    KernelImage {
        entry: ehdr.entry,
        segments,
        _img: core::marker::PhantomData,
    }
}

impl KernelImage<'_> {
    /// Lowest mapped virtual address (page aligned down).
    pub fn min_vaddr(&self) -> u64 {
        let mut m = u64::MAX;
        for s in &self.segments {
            m = m.min(s.vaddr);
        }
        m & !0xfff
    }

    /// Highest used virtual address (page aligned up).
    pub fn max_vaddr(&self) -> u64 {
        let mut m = 0u64;
        for s in &self.segments {
            m = m.max(s.vaddr + s.memsz);
        }
        (m + 0xfff) & !0xfff
    }
}
