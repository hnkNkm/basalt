//! `int 0x80` syscall interface for the single ring-3 process.
//!
//! ABI: rax = syscall number, rdi/rsi = arguments, return value in rax.
//! The return value is written into the saved register block, so the stub's
//! pops deliver it back to user mode.

use crate::idt::CpuRegs;
use crate::print;

pub const SYS_EXIT: u64 = 0;
pub const SYS_WRITE: u64 = 1;

const MAX_WRITE_LEN: u64 = 1 << 20;

/// Called from the IDT common handler for vector 0x80. `regs` points into the
/// stub's saved register block on the process kernel stack.
pub fn on_syscall(regs: *mut CpuRegs) {
    let regs = unsafe { &mut *regs };
    match regs.rax {
        SYS_WRITE => regs.rax = sys_write(regs.rdi, regs.rsi),
        SYS_EXIT => unsafe { crate::process::exit_current() },
        n => {
            print!("syscall: unknown syscall {}\n", n);
            regs.rax = u64::MAX; // -1
        }
    }
}

/// SYS_WRITE(buf, len): copy bytes out of user memory and print them. User
/// virtual addresses are not dereferenceable directly; walk the active (user)
/// page tables through the physmap to translate, then copy page-sized chunks.
fn sys_write(ptr: u64, len: u64) -> u64 {
    if len == 0 {
        return 0;
    }
    if len > MAX_WRITE_LEN {
        return u64::MAX;
    }
    let cr3 = crate::process::current_cr3();
    let mut copied = 0u64;
    let mut va = ptr;
    let mut rest = len;
    while rest > 0 {
        let page_off = va & 0xfff;
        let chunk = core::cmp::min(rest, 0x1000 - page_off);
        let phys = match unsafe { crate::process::translate(cr3, va) } {
            Some(p) => p,
            None => break, // unmapped user pointer: stop early
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (common::PHYSMAP_BASE + phys) as *const u8,
                chunk as usize,
            )
        };
        print_bytes(bytes);
        va += chunk;
        rest -= chunk;
        copied += chunk;
    }
    copied
}

/// Print raw bytes via print! (serial + console) when the chunk is valid
/// UTF-8; otherwise fall back to serial-only so binary output cannot garble
/// the framebuffer.
fn print_bytes(bytes: &[u8]) {
    match core::str::from_utf8(bytes) {
        Ok(s) => print!("{}", s),
        Err(_) => {
            for &b in bytes {
                crate::serial::write_byte(b);
            }
        }
    }
}
