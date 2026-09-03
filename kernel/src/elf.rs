//! Minimal ELF64 loader: header + program headers, PT_LOAD segments only.
//! Reports errors instead of panicking (unlike the boot loader's copy).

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

pub struct Segment {
    pub file_offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    /// Raw p_flags (PF_X=1, PF_W=2, PF_R=4).
    pub flags: u32,
}

pub struct Image<'a> {
    pub entry: u64,
    pub segments: Vec<Segment>,
    _img: core::marker::PhantomData<&'a [u8]>,
}

pub fn parse(img: &[u8]) -> Result<Image<'_>, &'static str> {
    if img.len() < core::mem::size_of::<Elf64Ehdr>() {
        return Err("too small");
    }
    let ehdr: Elf64Ehdr = unsafe { core::ptr::read_unaligned(img.as_ptr() as *const Elf64Ehdr) };
    if &ehdr.ident[0..4] != b"\x7fELF" || ehdr.ident[4] != 2 {
        return Err("not a 64-bit ELF");
    }
    if ehdr.etype != ET_EXEC || ehdr.machine != EM_X86_64 {
        return Err("not an x86_64 executable");
    }
    let mut segments = Vec::new();
    for i in 0..ehdr.phnum as u64 {
        let off = ehdr.phoff as usize + (i * ehdr.phentsize as u64) as usize;
        if off + core::mem::size_of::<Elf64Phdr>() > img.len() {
            return Err("program header out of range");
        }
        let ph: Elf64Phdr =
            unsafe { core::ptr::read_unaligned(img.as_ptr().add(off) as *const Elf64Phdr) };
        if ph.ptype == PT_LOAD {
            if ph.offset as usize + ph.filesz as usize > img.len() {
                return Err("PT_LOAD segment out of file bounds");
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
        return Err("no PT_LOAD segments");
    }
    Ok(Image {
        entry: ehdr.entry,
        segments,
        _img: core::marker::PhantomData,
    })
}
