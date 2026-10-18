//! `int 0x80` syscall interface for the single ring-3 process.
//!
//! ABI v2: rax = syscall number, rdi/rsi/rdx = arguments 1/2/3, return value
//! in rax. Errors are `u64::MAX` (-1); `read` returns 0 at EOF. The syscall
//! stubs save rdx in `CpuRegs`, and the return value is written into the saved
//! register block so the stub's pops deliver it back to user mode.
//!
//! User pointers are never dereferenced directly: the process helpers validate
//! the whole range through the active user page tables (`PRESENT|USER` at every
//! level) before the first byte is copied. A rejected pointer therefore cannot
//! emit a single kernel/physmap byte.

use crate::idt::InterruptFrame;
use crate::print;
use crate::process;
use common::{
    O_RDONLY, SYS_BRK, SYS_CLOSE, SYS_EXIT, SYS_LSEEK, SYS_OPEN, SYS_READ, SYS_WRITE,
    STDERR_FILENO, STDOUT_FILENO,
};

const SYSCALL_ERR: u64 = u64::MAX;

/// Upper bound for one `write` (same as the old sys_write limit).
const MAX_WRITE_LEN: u64 = 1 << 20;

/// One `read` returns at most this many bytes; user programs loop for more.
const MAX_READ_LEN: u64 = 4096;

/// Longest path accepted by `open`, including the terminating NUL.
const MAX_PATH_LEN: usize = 256;

/// Called from the IDT common handler for vector 0x80. `frame` points at the
/// stub's saved register block on the process kernel stack. Returns true when
/// the same frame should resume; false means SYS_EXIT, so the dispatcher
/// terminates the slot and switches to the next process (or the shell).
pub fn on_syscall(frame: *mut InterruptFrame) -> bool {
    let regs = unsafe { &mut (*frame).regs };
    match regs.rax {
        SYS_EXIT => return false,
        SYS_WRITE => regs.rax = sys_write(regs.rdi, regs.rsi, regs.rdx),
        SYS_READ => regs.rax = sys_read(regs.rdi, regs.rsi, regs.rdx),
        SYS_OPEN => regs.rax = sys_open(regs.rdi, regs.rsi),
        SYS_CLOSE => regs.rax = sys_close(regs.rdi),
        SYS_LSEEK => regs.rax = sys_lseek(regs.rdi, regs.rsi, regs.rdx),
        SYS_BRK => regs.rax = sys_brk(regs.rdi),
        n => {
            print!("syscall: unknown syscall {}\n", n);
            regs.rax = SYSCALL_ERR;
        }
    }
    true
}

/// `write(fd, buf, len)`: only stdout/stderr are writable (FAT is read-only).
/// The whole user range is validated first, then copied page-by-page through
/// the physmap and emitted via the fd layer.
fn sys_write(fd: u64, ptr: u64, len: u64) -> u64 {
    if fd != STDOUT_FILENO && fd != STDERR_FILENO {
        return SYSCALL_ERR;
    }
    if len == 0 {
        return 0;
    }
    if len > MAX_WRITE_LEN {
        return SYSCALL_ERR;
    }
    if process::validate_user_range(ptr, len).is_err() {
        return SYSCALL_ERR;
    }

    let mut buf = [0u8; MAX_READ_LEN as usize];
    let mut done = 0u64;
    while done < len {
        let chunk = core::cmp::min(len - done, buf.len() as u64) as usize;
        if process::copy_from_user(&mut buf[..chunk], ptr + done).is_err() {
            return SYSCALL_ERR;
        }
        match process::fds().write(fd, &buf[..chunk]) {
            Ok(n) => done += n as u64,
            Err(_) => return SYSCALL_ERR,
        }
    }
    done
}

/// `read(fd, buf, len)`: descriptor 0 blocks until a newline/full buffer; FAT
/// descriptors return file bytes and 0 at EOF. Requests are capped at 4096
/// bytes per call (documented in the README); the user loops for more.
fn sys_read(fd: u64, ptr: u64, len: u64) -> u64 {
    let len = core::cmp::min(len, MAX_READ_LEN);
    if len == 0 {
        return 0;
    }
    if process::validate_user_range(ptr, len).is_err() {
        return SYSCALL_ERR;
    }

    let mut buf = [0u8; MAX_READ_LEN as usize];
    let dst = &mut buf[..len as usize];
    let n = match process::fds().read(fd, dst) {
        Ok(n) => n,
        Err(_) => return SYSCALL_ERR,
    };
    if n == 0 {
        return 0; // FAT EOF
    }
    if process::copy_to_user(ptr, &dst[..n]).is_err() {
        return SYSCALL_ERR;
    }
    n as u64
}

/// `open(path, flags)`: copy a NUL-terminated path (max 256 bytes) and open a
/// read-only FAT snapshot. Only `O_RDONLY` is accepted today.
fn sys_open(ptr: u64, flags: u64) -> u64 {
    if flags != O_RDONLY {
        return SYSCALL_ERR;
    }
    let bytes = match process::copy_cstr_from_user(ptr, MAX_PATH_LEN) {
        Ok(b) => b,
        Err(_) => return SYSCALL_ERR,
    };
    let Ok(path) = core::str::from_utf8(&bytes) else {
        return SYSCALL_ERR;
    };
    match process::fds().open_fat(path) {
        Ok(fd) => fd,
        Err(_) => SYSCALL_ERR,
    }
}

/// `close(fd)`; closing 0/1/2 is allowed and later operations fail.
fn sys_close(fd: u64) -> u64 {
    match process::fds().close(fd) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `lseek(fd, offset, whence)` for FAT descriptors.
fn sys_lseek(fd: u64, offset: u64, whence: u64) -> u64 {
    match process::fds().lseek(fd, offset, whence) {
        Ok(pos) => pos,
        Err(_) => SYSCALL_ERR,
    }
}

/// `brk(addr)`: move the page-aligned break inside the fixed heap window.
/// 0 queries; invalid addresses return -1. Mapping is demand-driven.
fn sys_brk(addr: u64) -> u64 {
    match process::brk(addr) {
        Ok(brk) => brk,
        Err(_) => SYSCALL_ERR,
    }
}
