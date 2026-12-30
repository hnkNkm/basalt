//! Pure, host-testable kernel logic.
//!
//! This crate is `no_std` (with `alloc`) and depends only on `common`: paths,
//! VMAs, the user-ELF trust boundary, network checksum/byte helpers, FAT
//! name/BPB logic, tmpfs names/page math, signal-mask arithmetic, the
//! per-process environment tables, VFS mount
//! resolution and the tty termios/line-editor policy. It is compiled into the
//! kernel and can be tested on the
//! host with `scripts/unit.sh`; nothing here touches hardware, locks or the
//! scheduler.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod elf;
pub mod env;
pub mod fat;
pub mod gpt;
pub mod ime;
pub mod net;
pub mod path;
pub mod sig;
pub mod thread;
pub mod tmpfs;
pub mod tty;
pub mod vfs;
pub mod vma;
pub mod vt;

#[cfg(test)]
mod common_tests;
