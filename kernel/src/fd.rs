//! Per-process file descriptor table.
//!
//! Standard descriptors 0/1/2 are installed by `process::run`. `read(0)`
//! blocks until at least one byte arrives: it polls the keyboard IRQ ring and
//! sleeps with `sti`/`hlt` when empty. No lock is held across that wait, and
//! the only interrupt-side producer (the keyboard IRQ) never allocates, so a
//! blocking read cannot deadlock the heap or the console. FAT descriptors are
//! read-only snapshots loaded through `fat::read_file` (1 MiB cap) and own
//! their `Vec`; closing (or `reset` on exit) frees it in syscall/teardown
//! context, never in an interrupt handler.
//!
//! Errors are `&'static str`; the syscall layer maps them to `u64::MAX` (-1).

use alloc::vec::Vec;
use common::{
    SEEK_CUR, SEEK_END, SEEK_SET, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
};

/// Largest descriptor number the table can hold (0..MAX_FDS).
pub const MAX_FDS: usize = 16;

/// First descriptor handed out by `open_fat` (0/1/2 are the std fds).
const FIRST_FILE_FD: usize = STDERR_FILENO as usize + 1;

pub enum FileKind {
    Stdin,
    Stdout,
    Stderr,
    Fat { data: Vec<u8>, pos: usize },
}

pub struct FdTable {
    slots: [Option<FileKind>; MAX_FDS],
}

impl FdTable {
    /// Empty table; usable in the `Process` static initializer.
    pub const fn new() -> Self {
        FdTable {
            slots: [const { None }; MAX_FDS],
        }
    }

    /// Drop every descriptor (and the FAT file buffers behind them).
    pub fn reset(&mut self) {
        for slot in self.slots.iter_mut() {
            *slot = None;
        }
    }

    /// Install the standard descriptors. Existing entries are replaced.
    pub fn open_std(&mut self) {
        self.slots[STDIN_FILENO as usize] = Some(FileKind::Stdin);
        self.slots[STDOUT_FILENO as usize] = Some(FileKind::Stdout);
        self.slots[STDERR_FILENO as usize] = Some(FileKind::Stderr);
    }

    /// Open a FAT file read-only and return its descriptor. The whole file is
    /// snapshotted into the heap (`fat::read_file` caps it at 1 MiB).
    pub fn open_fat(&mut self, path: &str) -> Result<u64, &'static str> {
        let data = crate::fat::read_file(path).ok_or("fd: cannot open file")?;
        for i in FIRST_FILE_FD..MAX_FDS {
            if self.slots[i].is_none() {
                self.slots[i] = Some(FileKind::Fat { data, pos: 0 });
                return Ok(i as u64);
            }
        }
        Err("fd: no free descriptor")
    }

    /// Read up to `dst.len()` bytes. Descriptor 0 blocks until a newline or a
    /// full buffer; FAT descriptors return a short count at EOF (0).
    pub fn read(&mut self, fd: u64, dst: &mut [u8]) -> Result<usize, &'static str> {
        if dst.is_empty() {
            return Ok(0);
        }
        match self.slots.get_mut(fd as usize) {
            Some(Some(FileKind::Stdin)) => {
                let mut n = 0;
                loop {
                    match crate::keyboard::pop() {
                        Some(b) => {
                            dst[n] = b;
                            n += 1;
                            if b == b'\n' || n == dst.len() {
                                return Ok(n);
                            }
                        }
                        None => {
                            // Sleep for the next IRQ, then poll again. The
                            // syscall gate entered with IF=0; restore that
                            // before returning to the stub.
                            crate::irq::enable_interrupts();
                            crate::irq::hlt();
                            crate::irq::disable_interrupts();
                        }
                    }
                }
            }
            Some(Some(FileKind::Fat { data, pos })) => {
                let n = core::cmp::min(dst.len(), data.len() - *pos);
                dst[..n].copy_from_slice(&data[*pos..*pos + n]);
                *pos += n;
                Ok(n)
            }
            Some(Some(FileKind::Stdout)) | Some(Some(FileKind::Stderr)) => {
                Err("fd: not readable")
            }
            Some(None) => Err("fd: closed descriptor"),
            None => Err("fd: bad descriptor"),
        }
    }

    /// Write bytes to stdout/stderr through the serial + console path.
    /// FAT and stdin descriptors are not writable.
    pub fn write(&mut self, fd: u64, src: &[u8]) -> Result<usize, &'static str> {
        match self.slots.get_mut(fd as usize) {
            Some(Some(FileKind::Stdout)) | Some(Some(FileKind::Stderr)) => {
                print_bytes(src);
                Ok(src.len())
            }
            Some(Some(FileKind::Fat { .. })) => Err("fd: file is read-only"),
            Some(Some(FileKind::Stdin)) => Err("fd: not writable"),
            Some(None) => Err("fd: closed descriptor"),
            None => Err("fd: bad descriptor"),
        }
    }

    /// Reposition a FAT descriptor. `offset` is an unsigned byte count added
    /// to the chosen origin; the result must lie within the file.
    pub fn lseek(
        &mut self,
        fd: u64,
        offset: u64,
        whence: u64,
    ) -> Result<u64, &'static str> {
        match self.slots.get_mut(fd as usize) {
            Some(Some(FileKind::Fat { data, pos })) => {
                let base = match whence {
                    SEEK_SET => 0u64,
                    SEEK_CUR => *pos as u64,
                    SEEK_END => data.len() as u64,
                    _ => return Err("fd: bad whence"),
                };
                let new = base.checked_add(offset).ok_or("fd: seek overflow")?;
                if new > data.len() as u64 {
                    return Err("fd: seek out of range");
                }
                *pos = new as usize;
                Ok(new)
            }
            Some(_) => Err("fd: not seekable"),
            None => Err("fd: bad descriptor"),
        }
    }

    /// Close a descriptor, dropping any FAT buffer. Closing 0/1/2 succeeds;
    /// later operations on the slot fail as a closed descriptor.
    pub fn close(&mut self, fd: u64) -> Result<(), &'static str> {
        let Some(slot) = self.slots.get_mut(fd as usize) else {
            return Err("fd: bad descriptor");
        };
        if slot.take().is_none() {
            return Err("fd: closed descriptor");
        }
        Ok(())
    }
}

/// Emit raw bytes. Valid UTF-8 goes through `print!` (serial + console);
/// binary data falls back to serial-only so it cannot garble the framebuffer.
fn print_bytes(bytes: &[u8]) {
    match core::str::from_utf8(bytes) {
        Ok(s) => crate::print!("{}", s),
        Err(_) => {
            for &b in bytes {
                crate::serial::write_byte(b);
            }
        }
    }
}
