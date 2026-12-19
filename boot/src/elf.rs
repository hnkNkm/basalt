//! Minimal ELF64 loader: streams the header, program headers and PT_LOAD
//! segment payloads directly from the UEFI file (no whole-file buffer).

use core::mem::{size_of, MaybeUninit};
use uefi::proto::media::file::RegularFile;

pub const PT_LOAD: u32 = 1;
pub const ET_EXEC: u16 = 2;
pub const EM_X86_64: u16 = 62;
/// Hard cap on program headers / PT_LOAD segments (the kernel image has a
/// handful of segments; 64 matches the kernel-side ELF parser).
pub const MAX_PHDRS: usize = 64;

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
pub struct KernelImage {
    pub entry: u64,
    segments: [Segment; MAX_PHDRS],
    count: usize,
}

#[derive(Clone, Copy)]
pub struct Segment {
    pub file_offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    /// Raw p_flags (PF_X=1, PF_W=2, PF_R=4). Used to map the kernel with
    /// W^X permissions instead of one RW span.
    pub flags: u32,
}

const EMPTY_SEGMENT: Segment = Segment {
    file_offset: 0,
    vaddr: 0,
    filesz: 0,
    memsz: 0,
    flags: 0,
};

fn read_exact_at(file: &mut RegularFile, offset: u64, buf: &mut [u8]) {
    file.set_position(offset)
        .expect("boot: cannot seek kernel.elf");
    let mut done = 0usize;
    while done < buf.len() {
        match file.read(&mut buf[done..]) {
            Ok(0) => panic!("boot: kernel.elf truncated"),
            Ok(n) => done += n,
            Err(e) => panic!("boot: read error: {}", e.status()),
        }
    }
}

pub fn parse(file: &mut RegularFile, file_size: u64) -> KernelImage {
    if file_size < size_of::<Elf64Ehdr>() as u64 {
        panic!("boot: kernel.elf too small");
    }
    let mut ehdr_raw = MaybeUninit::<Elf64Ehdr>::uninit();
    let ehdr_bytes = unsafe {
        core::slice::from_raw_parts_mut(ehdr_raw.as_mut_ptr() as *mut u8, size_of::<Elf64Ehdr>())
    };
    read_exact_at(file, 0, ehdr_bytes);
    let ehdr = unsafe { ehdr_raw.assume_init_ref() };
    if &ehdr.ident[0..4] != b"\x7fELF" || ehdr.ident[4] != 2 {
        panic!("boot: kernel.elf is not a 64-bit ELF");
    }
    if ehdr.etype != ET_EXEC || ehdr.machine != EM_X86_64 {
        panic!("boot: kernel.elf is not an x86_64 executable");
    }
    if ehdr.phnum as usize > MAX_PHDRS {
        panic!("boot: too many program headers");
    }
    if (ehdr.phentsize as usize) < size_of::<Elf64Phdr>() {
        panic!("boot: bad program header size");
    }
    let ph_table_size = ehdr.phnum as u64 * ehdr.phentsize as u64;
    if ehdr.phoff > file_size || ph_table_size > file_size - ehdr.phoff {
        panic!("boot: program header out of range");
    }

    let mut segments = [EMPTY_SEGMENT; MAX_PHDRS];
    let mut count = 0usize;
    for i in 0..ehdr.phnum as u64 {
        let off = ehdr.phoff + i * ehdr.phentsize as u64;
        let mut ph_raw = MaybeUninit::<Elf64Phdr>::uninit();
        let ph_bytes = unsafe {
            core::slice::from_raw_parts_mut(ph_raw.as_mut_ptr() as *mut u8, size_of::<Elf64Phdr>())
        };
        read_exact_at(file, off, ph_bytes);
        let ph = unsafe { ph_raw.assume_init_ref() };
        if ph.ptype == PT_LOAD {
            if ph.offset > file_size || ph.filesz > file_size - ph.offset {
                panic!("boot: PT_LOAD segment out of file bounds");
            }
            if ph.vaddr & 0xfff != 0 {
                // The image is mapped page by page at its link-time vaddr.
                panic!("boot: PT_LOAD segment is not page aligned");
            }
            if ph.filesz > ph.memsz {
                panic!("boot: PT_LOAD segment filesz > memsz");
            }
            if count >= MAX_PHDRS {
                panic!("boot: too many PT_LOAD segments");
            }
            segments[count] = Segment {
                file_offset: ph.offset,
                vaddr: ph.vaddr,
                filesz: ph.filesz,
                memsz: ph.memsz,
                flags: ph.flags,
            };
            count += 1;
        }
    }
    if count == 0 {
        panic!("boot: kernel.elf has no PT_LOAD segments");
    }
    KernelImage {
        entry: ehdr.entry,
        segments,
        count,
    }
}

impl KernelImage {
    pub fn segments(&self) -> &[Segment] {
        &self.segments[..self.count]
    }

    /// Lowest mapped virtual address (page aligned down).
    pub fn min_vaddr(&self) -> u64 {
        let mut m = u64::MAX;
        for s in self.segments() {
            m = m.min(s.vaddr);
        }
        m & !0xfff
    }

    /// Highest used virtual address (page aligned up).
    pub fn max_vaddr(&self) -> u64 {
        let mut m = 0u64;
        for s in self.segments() {
            m = m.max(s.vaddr + s.memsz);
        }
        (m + 0xfff) & !0xfff
    }
}
